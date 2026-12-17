//! Local MP4 derivative exporter. Native recording files stay untouched.
use crate::record::{cluster, mkv_header};
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread::{self, JoinHandle},
};

pub struct Export(Option<JoinHandle<Result<PathBuf, String>>>);
impl Export {
    pub fn start(source: PathBuf, ffmpeg_override: Option<PathBuf>) -> Result<Self, String> {
        thread::Builder::new()
            .name("uvc-mp4-export".into())
            .spawn(move || run(&source, ffmpeg_override.as_deref()).map_err(|e| e.to_string()))
            .map(|job| Self(Some(job)))
            .map_err(|e| e.to_string())
    }
    pub fn poll(&mut self) -> Option<Result<PathBuf, String>> {
        if !self.0.as_ref()?.is_finished() {
            return None;
        }
        Some(
            self.0
                .take()?
                .join()
                .unwrap_or_else(|_| Err("MP4 export worker panicked".into())),
        )
    }
}

fn bad(s: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s)
}
fn run(source: &Path, ffmpeg: Option<&Path>) -> io::Result<PathBuf> {
    let source = source.canonicalize()?;
    if !source.is_file() {
        return Err(bad("Select a finalized native recording file."));
    }
    let root = source
        .parent()
        .ok_or_else(|| bad("No recording directory."))?;
    if root.extension().and_then(|ext| ext.to_str()) == Some("partial") {
        return Err(bad("Export requires a finalized recording"));
    }
    let raw = match source.extension().and_then(|s| s.to_str()) {
        Some("yuv") => true,
        Some("mkv") => false,
        _ => return Err(bad("Select a native .mkv or .yuv file.")),
    };
    // Reserve a private staging directory, atomically publishing it after success.
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let (part, done) = (1..1000)
        .find_map(|i| {
            let done = root.join(format!("{stem}-mp4-{i}"));
            let part = done.with_extension("partial");
            match done.try_exists() {
                Ok(true) => return None,
                Err(e) => return Some(Err(e)),
                _ => {}
            }
            match fs::create_dir(&part) {
                Ok(()) => Some(Ok((part, done))),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e)),
            }
        })
        .ok_or_else(|| io::Error::other("No available MP4 export path"))??;
    let output = part.join(format!("{stem}.mp4"));
    let result = transcode(&source, raw, ffmpeg, &output);
    if let Err(e) = result {
        let _ = fs::remove_file(&output);
        let _ = fs::remove_dir(&part);
        return Err(e);
    }
    File::options().write(true).open(&output)?.sync_all()?;
    if done.try_exists()? {
        return Err(io::Error::other(
            "Output folder already exists; MP4 left in .partial folder",
        ));
    }
    fs::rename(part, &done)?;
    Ok(done.join(output.file_name().unwrap()))
}

fn transcode(source: &Path, raw: bool, ffmpeg: Option<&Path>, output: &Path) -> io::Result<()> {
    let mut cmd = Command::new(ffmpeg.unwrap_or_else(|| Path::new("ffmpeg")));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-n"]);
    if raw {
        cmd.args(["-f", "matroska", "-i", "pipe:0"])
            .stdin(Stdio::piped());
    } else {
        cmd.arg("-i").arg(source).stdin(Stdio::null());
    }
    let mut child = cmd
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "fast",
            "-crf",
            "18",
            "-fps_mode",
            "passthrough",
            "-enc_time_base",
            "1:1000000",
            "-video_track_timescale",
            "1000000",
            "-movflags",
            "+faststart",
        ])
        .arg(output)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            io::Error::other(format!(
                "Cannot start FFmpeg; install it or select ffmpeg.exe explicitly: {e}"
            ))
        })?;
    let mut err = child.stderr.take().unwrap();
    let errors = thread::spawn(move || {
        let mut tail = vec![];
        let mut buf = [0u8; 4096];
        loop {
            let n = match err.read(&mut buf) {
                Ok(n) if n > 0 => n,
                _ => break,
            };
            tail.extend_from_slice(&buf[..n]);
            if tail.len() > 8192 {
                tail.drain(..tail.len() - 8192);
            }
        }
        tail
    });
    let feed = if raw {
        bridge(source, child.stdin.take().unwrap())
    } else {
        Ok(())
    };
    if feed
        .as_ref()
        .is_err_and(|e| e.kind() != io::ErrorKind::BrokenPipe)
    {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let stderr = errors.join().unwrap_or_default();
    if let Err(e) = &feed {
        if e.kind() != io::ErrorKind::BrokenPipe {
            return feed;
        }
    }
    if !status.success() {
        return Err(io::Error::other(format!(
            "FFmpeg failed ({status}): {}",
            String::from_utf8_lossy(&stderr)
        )));
    }
    feed?;
    if fs::metadata(output)?.len() == 0 {
        return Err(bad("FFmpeg made an empty MP4"));
    }
    Ok(())
}

fn bridge(source: &Path, mut out: impl Write) -> io::Result<()> {
    let mut rows = BufReader::new(File::open(source.with_extension("csv"))?).lines();
    let header = rows
        .next()
        .transpose()?
        .ok_or_else(|| bad("Missing recording CSV header"))?;
    let cols = header.split(',').collect::<Vec<_>>();
    let idx = |name| {
        cols.iter()
            .position(|x| *x == name)
            .ok_or_else(|| bad("Recording CSV missing required columns"))
    };
    let [index, time, offset, bytes, fmt, width, height] = [
        idx("index")?,
        idx("elapsed_100ns")?,
        idx("offset_bytes")?,
        idx("size_bytes")?,
        idx("format")?,
        idx("width")?,
        idx("height")?,
    ];
    let mut input = File::open(source)?;
    let expected_len = input.metadata()?.len();
    input.seek(SeekFrom::Start(0))?;
    let mut layout = None;
    let mut prev = None;
    let mut pos = 0;
    for (i, line) in rows.enumerate() {
        let line = line?;
        let row = line.split(',').collect::<Vec<_>>();
        let get = |x: usize| {
            row.get(x)
                .copied()
                .ok_or_else(|| bad("Short recording CSV row"))
        };
        let n = |x| -> io::Result<u64> {
            get(x)?
                .parse()
                .map_err(|_| bad("Invalid value in recording CSV"))
        };
        let w = n(width)?;
        let h = n(height)?;
        if !(2..=16384).contains(&w) || !(1..=16384).contains(&h) || w % 2 != 0 {
            return Err(bad("Invalid native dimensions"));
        }
        let (code, len) = match get(fmt)? {
            "NV12" if h % 2 == 0 => (*b"NV12", w * h * 3 / 2),
            "YUY2" => (*b"YUY2", w * h * 2),
            "I420" if h % 2 == 0 => (*b"I420", w * h * 3 / 2),
            "YV12" if h % 2 == 0 => (*b"YV12", w * h * 3 / 2),
            _ => return Err(bad("Unsupported raw format in recording CSV")),
        };
        let pts = n(time)?;
        if n(index)? != i as u64
            || prev.is_some_and(|p| p >= pts)
            || n(offset)? != pos
            || n(bytes)? != len
            || pos + len > expected_len
        {
            return Err(bad(
                "Invalid timestamp or truncated/inconsistent raw recording",
            ));
        }
        let current = (w, h, code);
        if let Some(first) = layout {
            if first != current {
                return Err(bad("Raw recording changes format mid-stream"));
            }
        } else {
            out.write_all(&mkv_header(w as u32, h as u32, Some(code)))?;
            layout = Some(current);
        }
        out.write_all(&cluster(pts, len as usize))?;
        if io::copy(&mut (&mut input).take(len), &mut out)? != len {
            return Err(bad("Truncated raw video"));
        }
        pos += len;
        prev = Some(pts);
    }
    if layout.is_none() || pos != expected_len {
        return Err(bad("Empty or unindexed raw recording"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Format, Recorder};
    use std::{
        sync::Arc,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    #[ignore = "requires ffmpeg and ffprobe"]
    fn exports_native_sources_as_vfr_h264() {
        let root = Scratch(std::env::temp_dir().join(format!(
                "uvc-export-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
        fs::create_dir(&root.0).unwrap();
        let jpeg = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=64x48",
                "-frames:v",
                "1",
                "-c:v",
                "mjpeg",
                "-f",
                "mjpeg",
                "pipe:1",
            ])
            .output()
            .unwrap()
            .stdout;
        for fmt in [
            Format::Mjpg,
            Format::Nv12,
            Format::Yuy2,
            Format::I420,
            Format::Yv12,
        ] {
            let mut recorder = Recorder::start(root.0.clone(), fmt, 64, 48, 30, 1).unwrap();
            for (i, t) in [0, 333333, 981246].into_iter().enumerate() {
                let data = if fmt == Format::Mjpg {
                    jpeg.clone()
                } else {
                    vec![96; 64 * 48 * if fmt == Format::Yuy2 { 4 } else { 3 } / 2]
                };
                recorder.push(i as u64, t, false, Arc::new(data)).unwrap();
            }
            recorder.stop();
            let start = Instant::now();
            let input = loop {
                if let Some(r) = recorder.poll() {
                    break r.unwrap().path;
                }
                assert!(start.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(10));
            };
            let before = fs::read(&input).unwrap();
            let mut export = Export::start(input.clone(), None).unwrap();
            let start = Instant::now();
            let target = loop {
                if let Some(result) = export.poll() {
                    break result.unwrap_or_else(|e| panic!("{fmt:?}: {e}"));
                }
                assert!(start.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(10));
            };
            let target2 = run(&input, None).unwrap();
            assert_ne!(target, target2);
            assert_eq!(fs::read(&input).unwrap(), before);
            assert!(run(&input, Some(&root.0.join("does-not-exist.exe"))).is_err());
            assert!(
                fs::read_dir(input.parent().unwrap()).unwrap().all(|e| e
                    .unwrap()
                    .path()
                    .extension()
                    .is_none_or(|s| s != "partial"))
            );
            let probe = Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "frame=pts:stream=codec_name,width,height,time_base,nb_frames",
                    "-of",
                    "default=nw=1",
                ])
                .arg(&target)
                .output()
                .unwrap();
            assert!(probe.status.success(), "{:?}", probe);
            let info = String::from_utf8(probe.stdout).unwrap();
            eprintln!("{fmt:?}: {info}");
            for key in [
                "codec_name=h264",
                "width=64",
                "height=48",
                "nb_frames=3",
                "pts=0",
                "pts=33333",
                "pts=98125",
                "time_base=1/1000000",
            ] {
                assert!(
                    info.lines().any(|s| s == key),
                    "{fmt:?} missing {key}: {info}"
                );
            }
        }
    }
}
