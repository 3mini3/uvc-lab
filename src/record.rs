//! Camera-side packets, never preview pixels. The writer alone touches the filesystem.
use std::{
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Mjpg,
    Nv12,
    Yuy2,
    Yv12,
    I420,
}
impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Self::Mjpg => "MJPG",
            Self::Nv12 => "NV12",
            Self::Yuy2 => "YUY2",
            Self::Yv12 => "YV12",
            Self::I420 => "I420",
        }
    }
    fn layout(self) -> &'static str {
        match self {
            Self::Mjpg => "JPEG bitstream",
            Self::Nv12 => "Y + interleaved UV",
            Self::Yuy2 => "Y0 U Y1 V",
            Self::Yv12 => "Y + V + U",
            Self::I420 => "Y + U + V",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Report {
    pub path: PathBuf,
    pub frames: u64,
    pub dropped: u64,
    pub bytes: u64,
}
#[derive(Clone, Copy)]
struct Spec {
    format: Format,
    w: u32,
    h: u32,
    num: u32,
    den: u32,
}
impl Spec {
    fn size(self) -> usize {
        let pixels = self.w as usize * self.h as usize;
        match self.format {
            Format::Mjpg => pixels * 4 + 65536,
            Format::Yuy2 => pixels * 2,
            _ => pixels * 3 / 2,
        }
    }
    fn period(self) -> u64 {
        (10_000_000 * self.den as u64 + self.num as u64 / 2) / self.num as u64
    }
}

struct Packet {
    reject: Option<&'static str>,
    ordinal: u64,
    pts: i64,
    discontinuity: bool,
    data: Arc<Vec<u8>>,
    drops: u64,
}
#[derive(Default)]
struct Counts {
    rejected: AtomicU64,
    invalid: AtomicU64,
    written: AtomicU64,
    dropped: AtomicU64,
}
#[derive(Clone, Copy, Debug)]
pub struct TimedCapture {
    limit: i64,
    armed_at: Instant,
    period: i64,
    first: Option<i64>,
    last: Option<i64>,
    pub last_progress: Option<Instant>,
    pub boundary_seen: bool,
    pub irregular: bool,
}
impl TimedCapture {
    fn new(duration: Duration, period: u64) -> Self {
        Self {
            armed_at: Instant::now(),
            limit: duration.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64,
            period: period.min(i64::MAX as u64) as i64,
            first: None,
            last: None,
            last_progress: None,
            boundary_seen: false,
            irregular: false,
        }
    }
    pub fn elapsed(self) -> Duration {
        Duration::from_nanos(self.first.zip(self.last)
            .map_or(0, |(a, b)| (b.saturating_sub(a).max(0) as u64).saturating_mul(100)))
    }
}
pub struct Recorder {
    tx: Option<SyncSender<Packet>>,
    worker: Option<JoinHandle<Result<Report, String>>>,
    counts: Arc<Counts>,
    accepted: u64,
    max_bytes: usize,
    timed: Option<TimedCapture>,
}
impl Recorder {
    pub fn start(
        directory: PathBuf,
        format: Format,
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
    ) -> Result<Self, String> {
        Self::start_inner(directory, format, width, height, fps_num, fps_den, None)
    }
    pub fn start_timed(
        directory: PathBuf,
        source: crate::preview::RecordingSource,
        duration: Duration,
    ) -> Result<Self, String> {
        Self::start_inner(directory, source.format, source.width, source.height,
            source.fps_num, source.fps_den, Some(duration))
    }
    fn start_inner(
        directory: PathBuf,
        format: Format,
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
        duration: Option<Duration>,
    ) -> Result<Self, String> {
        if width == 0
            || height == 0
            || fps_num == 0
            || fps_den == 0
            || width > 16384
            || height > 16384
            || (format != Format::Mjpg
                && (width % 2 != 0 || (format != Format::Yuy2 && height % 2 != 0)))
        {
            return Err("Unsupported dimensions or invalid frame rate".into());
        }
        let spec = Spec {
            format,
            w: width,
            h: height,
            num: fps_num,
            den: fps_den,
        };
        let max_bytes = spec.size();
        let (tx, rx) = mpsc::sync_channel((96 * 1024 * 1024 / max_bytes).clamp(1, 16));
        let counts = Arc::new(Counts::default());
        let stats = counts.clone();
        let worker = thread::Builder::new()
            .name("uvc-writer".into())
            .spawn(move || {
                let (tmp, dest) = reserve(&directory, spec)
                    .map_err(|e| format!("{}: {e}", directory.display()))?;
                let report =
                    save(&tmp, spec, rx, &stats).map_err(|e| format!("{}: {e}", tmp.display()))?;
                fs::rename(&tmp, &dest)
                    .map_err(|e| format!("Cannot publish {}: {e}", tmp.display()))?;
                Ok(Report {
                    path: dest.join(report.path),
                    ..report
                })
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
            counts,
            accepted: 0,
            max_bytes,
            timed: duration.map(|t| TimedCapture::new(t, spec.period())),
        })
    }

    #[cfg(test)]
    pub fn push(
        &mut self,
        ordinal: u64,
        pts_100ns: i64,
        discontinuity: bool,
        data: Arc<Vec<u8>>,
    ) -> Result<(), String> {
        self.push_at(ordinal, pts_100ns, discontinuity, data, Instant::now())
    }
    pub fn push_at(
        &mut self, ordinal: u64, pts_100ns: i64, discontinuity: bool, data: Arc<Vec<u8>>,
        received: Instant,
    ) -> Result<(), String> {
        if let Some(timing) = self.timed.as_mut() {
            if timing.boundary_seen || received < timing.armed_at { return Ok(()); }
            if let Some(last) = timing.last {
                if pts_100ns <= last {
                    timing.irregular = true;
                    self.stop();
                    return Err("Native recording timestamp did not advance".into());
                }
                if discontinuity || pts_100ns.saturating_sub(last) > (3 * timing.period).max(2_500_000) {
                    timing.irregular = true;
                }
            }
            if timing.first.is_some_and(|first| pts_100ns.saturating_sub(first) >= timing.limit) {
                // The boundary sample is not part of the half-open recording window.
                timing.boundary_seen = true;
                self.stop();
                return Ok(());
            }
        }
        let tx = self.tx.as_ref().ok_or("Recording stopped")?;
        if data.len() > self.max_bytes {
            self.counts.invalid.store(1, Relaxed);
            return Err("Oversized native sample or format change".into());
        }
        match tx.try_send(Packet {
            reject: None,
            ordinal,
            pts: pts_100ns,
            discontinuity,
            data,
            drops: self.counts.dropped.load(Relaxed),
        }) {
            Ok(()) => {
                self.accepted += 1;
                if let Some(timing) = self.timed.as_mut() {
                    timing.first.get_or_insert(pts_100ns);
                    timing.last = Some(pts_100ns);
                    timing.last_progress = Some(received);
                }
            }
            Err(TrySendError::Full(_)) => {
                self.counts.dropped.fetch_add(1, Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => return Err("Recording writer stopped".into()),
        }
        Ok(())
    }
    pub fn note_rejected(&mut self, ordinal: u64, pts_100ns: i64, reason: &'static str) {
        if let Some(tx) = &self.tx {
            self.counts.rejected.fetch_add(1, Relaxed);
            // Diagnostic rows must never stall capture. The separate counter also
            // includes rejected packets whose diagnostic event did not fit.
            let _ = tx.try_send(Packet {
                reject: Some(reason),
                ordinal,
                pts: pts_100ns,
                discontinuity: true,
                data: Arc::default(),
                drops: 0,
            });
        }
    }
    #[allow(dead_code)]
    pub fn frames(&self) -> u64 {
        self.accepted
    }
    pub fn written(&self) -> u64 {
        self.counts.written.load(Relaxed)
    }
    pub fn dropped(&self) -> u64 {
        self.counts.dropped.load(Relaxed) + self.counts.rejected.load(Relaxed)
    }
    pub fn timed(&self) -> Option<TimedCapture> { self.timed }
    pub fn note_attachment(&mut self) {
        if let Some(timing) = self.timed.as_mut() {
            timing.armed_at = Instant::now();
        }
    }
    pub fn stop(&mut self) {
        self.tx.take();
    }
    pub fn poll(&mut self) -> Option<Result<Report, String>> {
        if !self.worker.as_ref()?.is_finished() {
            return None;
        }
        self.stop();
        Some(
            self.worker
                .take()?
                .join()
                .unwrap_or_else(|_| Err("Recording writer panicked".into())),
        )
    }
}

fn reserve(root: &Path, s: Spec) -> io::Result<(PathBuf, PathBuf)> {
    fs::create_dir_all(root)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    for index in 0..1000 {
        let dest = root.join(format!(
            "UVC-{stamp}-{index}-{}-{}x{}",
            s.format.name(),
            s.w,
            s.h
        ));
        let tmp = dest.with_extension("partial");
        if dest.try_exists()? {
            continue;
        }
        match fs::create_dir(&tmp) {
            Ok(()) => {
                if !dest.try_exists()? {
                    return Ok((tmp, dest));
                }
                fs::remove_dir(tmp)?;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Recording directory collision",
    ))
}

// Streaming Matroska: unknown-size Segment, one known-size Cluster per keyframe.
// TimecodeScale=100 ns matches Media Foundation. No DefaultDuration or invented CFR.
// https://www.matroska.org/technical/elements.html
fn prefix(buf: &mut Vec<u8>, id: u32, len: usize) {
    let bytes = id.to_be_bytes();
    buf.extend_from_slice(&bytes[(id.leading_zeros() / 8) as usize..]);
    let size = len as u64;
    let n = (1..=8).find(|n| size < (1u64 << (7 * n)) - 1).unwrap();
    buf.extend_from_slice(&(size | (1u64 << (7 * n))).to_be_bytes()[8 - n..]);
}
fn elem(buf: &mut Vec<u8>, id: u32, v: &[u8]) {
    prefix(buf, id, v.len());
    buf.extend_from_slice(v)
}
fn header(s: Spec) -> Vec<u8> {
    mkv_header(s.w, s.h, None)
}
pub(crate) fn mkv_header(w: u32, h: u32, raw: Option<[u8; 4]>) -> Vec<u8> {
    let mut out = vec![];
    let mut ebml = vec![];
    for (id, v) in [
        (0x4286, 1),
        (0x42f7, 1),
        (0x42f2, 4),
        (0x42f3, 8),
        (0x4287, 4),
        (0x4285, 2),
    ] {
        elem(&mut ebml, id, &[v]);
    }
    elem(&mut ebml, 0x4282, b"matroska");
    elem(&mut out, 0x1a45dfa3, &ebml);
    out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 1, 255, 255, 255, 255, 255, 255, 255]);
    let mut info = vec![];
    elem(&mut info, 0x2ad7b1, &[100]);
    elem(&mut info, 0x4d80, b"UVC Lab");
    elem(&mut info, 0x5741, b"UVC Lab");
    elem(&mut out, 0x1549a966, &info);
    let mut track = vec![];
    for id in [0xd7, 0x73c5, 0x83] {
        elem(&mut track, id, &[1])
    }
    if let Some(fourcc) = raw {
        elem(&mut track, 0x86, b"V_MS/VFW/FOURCC");
        let mut bitmap = [0u8; 40];
        bitmap[0..4].copy_from_slice(&40u32.to_le_bytes());
        bitmap[4..8].copy_from_slice(&w.to_le_bytes());
        bitmap[8..12].copy_from_slice(&h.to_le_bytes());
        bitmap[12..14].copy_from_slice(&1u16.to_le_bytes());
        bitmap[14..16]
            .copy_from_slice(&(if &fourcc == b"YUY2" { 16u16 } else { 12u16 }).to_le_bytes());
        bitmap[16..20].copy_from_slice(&fourcc);
        elem(&mut track, 0x63a2, &bitmap);
    } else {
        elem(&mut track, 0x86, b"V_MJPEG");
    }
    let mut video = vec![];
    elem(&mut video, 0xb0, &w.to_be_bytes());
    elem(&mut video, 0xba, &h.to_be_bytes());
    elem(&mut track, 0xe0, &video);
    let mut tracks = vec![];
    elem(&mut tracks, 0xae, &track);
    elem(&mut out, 0x1654ae6b, &tracks);
    out
}
pub(crate) fn cluster(pts: u64, len: usize) -> Vec<u8> {
    let mut block = Vec::with_capacity(24);
    elem(&mut block, 0xe7, &pts.to_be_bytes());
    prefix(&mut block, 0xa3, len + 4);
    block.extend_from_slice(&[0x81, 0, 0, 0x80]);
    let mut cluster = Vec::with_capacity(32);
    prefix(&mut cluster, 0x1f43b675, block.len() + len);
    cluster.extend_from_slice(&block);
    cluster
}

fn save(tmp: &Path, s: Spec, rx: Receiver<Packet>, counts: &Counts) -> io::Result<Report> {
    let mjpg = s.format == Format::Mjpg;
    let name = if mjpg { "video.mkv" } else { "video.yuv" };
    let mut file = BufWriter::with_capacity(256 * 1024, File::create_new(tmp.join(name))?);
    let mut csv = BufWriter::new(File::create_new(tmp.join("video.csv"))?);
    let stride = match s.format {
        Format::Mjpg => 0,
        Format::Yuy2 => s.w * 2,
        _ => s.w,
    };
    let mut offset = 0u64;
    if mjpg {
        let buf = header(s);
        file.write_all(&buf)?;
        offset = buf.len() as u64;
    }
    writeln!(
        csv,
        "index,ordinal,pts_100ns,elapsed_100ns,delta_100ns,discontinuity,gap_over_1_5_periods,queue_drops_total,offset_bytes,size_bytes,format,width,height,row_bytes,fps_num,fps_den"
    )?;
    let mut frames = 0;
    let mut bytes = 0;
    let mut prev = None;
    let mut elapsed = 0u64;
    let mut rejects = None;
    let mut details = 0;
    for p in rx {
        if let Some(reason) = p.reject {
            if rejects.is_none() {
                let mut log = BufWriter::new(File::create_new(tmp.join("invalid.csv"))?);
                writeln!(log, "ordinal,pts_100ns,reason")?;
                rejects = Some(log);
            }
            writeln!(
                rejects.as_mut().unwrap(),
                "{},{},\"{}\"",
                p.ordinal,
                p.pts,
                reason.replace('"', "\"\"")
            )?;
            details += 1;
            continue;
        }
        let len = p.data.len();
        if if mjpg {
            !p.data.starts_with(&[255, 216]) || !p.data.windows(2).rev().any(|m| m == [255, 217])
        } else {
            len != s.size()
        } {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Invalid/truncated {} frame {} ({len} bytes)",
                    s.format.name(),
                    p.ordinal
                ),
            ));
        }
        let delta = p.pts as i128 - prev.unwrap_or(p.pts) as i128;
        // A clock reset cannot become a negative MKV timestamp. Preserve the signed
        // PTS and flag the reset; begin a new epoch one nominal interval later.
        let reset = prev.is_some() && delta <= 0;
        elapsed = elapsed
            .checked_add(if reset { s.period() } else { delta as u64 })
            .ok_or_else(|| io::Error::other("PTS overflow"))?;
        if mjpg {
            let head = cluster(elapsed, len);
            file.write_all(&head)?;
            offset += head.len() as u64;
        }
        file.write_all(&p.data)?;
        writeln!(
            csv,
            "{frames},{},{},{elapsed},{delta},{},{},{},{offset},{len},{},{},{},{stride},{},{}",
            p.ordinal,
            p.pts,
            (p.discontinuity || reset) as u8,
            (delta * 2 > s.period() as i128 * 3) as u8,
            p.drops,
            s.format.name(),
            s.w,
            s.h,
            s.num,
            s.den
        )?;
        prev = Some(p.pts);
        bytes += len as u64;
        offset += len as u64;
        frames += 1;
        counts.written.store(frames, Relaxed);
    }
    if counts.invalid.load(Relaxed) != 0 {
        return Err(io::Error::other("Oversized packet or format change"));
    }
    if frames == 0 {
        return Err(io::Error::other("No frames captured"));
    }
    file.flush()?;
    file.get_ref().sync_all()?;
    csv.flush()?;
    csv.get_ref().sync_all()?;
    if let Some(mut log) = rejects {
        log.flush()?;
        log.get_ref().sync_all()?;
    }
    let queue = counts.dropped.load(Relaxed);
    let rejected = counts.rejected.load(Relaxed);
    let dropped = queue + rejected;
    let mut summary = File::create_new(tmp.join("summary.txt"))?;
    writeln!(
        summary,
        "format={}\nwidth={}\nheight={}\nnominal_fps={}/{}\nframes={frames}\nqueue_drops={queue}\ninvalid_samples={rejected}\ninvalid_csv_rows={details}\npayload_bytes={bytes}\nlayout={}\nrow_bytes={stride}",
        s.format.name(),
        s.w,
        s.h,
        s.num,
        s.den,
        s.format.layout()
    )?;
    writeln!(
        summary,
        "Timing: video.csv, signed Media Foundation sample PTS in 100 ns units. Non-increasing PTS flagged as discontinuity and elapsed advanced by one nominal period. Gaps are diagnostic, not confirmed device drops. Offsets point to payload bytes."
    )?;
    if !mjpg {
        let (pix, filter) = match s.format {
            Format::Nv12 => ("nv12", ""),
            Format::Yuy2 => ("yuyv422", ""),
            Format::I420 => ("yuv420p", ""),
            Format::Yv12 => ("yuv420p", "-vf swapuv "),
            Format::Mjpg => unreachable!(),
        };
        writeln!(
            summary,
            "Tightly packed top-down, no row padding. Planar U/V rows are half width; NV12 UV rows are full width. Playback below assumes nominal FPS only:\nffplay -f rawvideo -pixel_format {pix} -video_size {}x{} -framerate {}/{} {filter}video.yuv",
            s.w, s.h, s.num, s.den
        )?;
    } else {
        writeln!(summary, "ffplay video.mkv")?;
    }
    summary.sync_all()?;
    Ok(Report {
        path: name.into(),
        frames,
        dropped,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        time::{Duration, Instant},
    };
    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "uvc-lab-test-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn finish(mut r: Recorder) -> Result<Report, String> {
        r.stop();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(result) = r.poll() {
                return result;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
    }
    #[test]
    fn native_raw_bytes_offsets_gaps_and_resets() {
        let dir = Scratch::new();
        for format in [Format::Nv12, Format::Yuy2, Format::Yv12, Format::I420] {
            let mut rec = Recorder::start(dir.0.clone(), format, 4, 2, 30, 1).unwrap();
            let len = if format == Format::Yuy2 { 16 } else { 12 };
            let mut expected = vec![];
            for (i, pts) in [-50, 333283, 1100000, 100].into_iter().enumerate() {
                let data = (0..len).map(|x| x + i as u8).collect::<Vec<_>>();
                expected.extend_from_slice(&data);
                rec.push(i as u64 + 7, pts, i == 1, Arc::new(data)).unwrap();
            }
            assert_eq!(rec.frames(), 4);
            rec.note_rejected(11, 420, "truncated");
            let report = finish(rec).unwrap();
            assert_eq!(report.dropped, 1);
            assert!(
                fs::read_to_string(report.path.with_file_name("invalid.csv"))
                    .unwrap()
                    .contains("11,420,")
            );
            assert_eq!(fs::read(&report.path).unwrap(), expected);
            let csv = fs::read_to_string(report.path.with_extension("csv")).unwrap();
            assert!(csv.contains("1,8,333283,333333,333333,1,0,0,"));
            assert!(csv.contains(&format!("2,9,1100000,1100050,766717,0,1,0,{},", len * 2)));
            assert!(csv.contains("3,10,100,1433383,-1099900,1,0,0,"));
        }
    }
    #[test]
    fn saturation_does_not_block() {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut rec = Recorder {
            tx: Some(tx),
            worker: None,
            counts: Arc::default(),
            max_bytes: 12,
            accepted: 0,
            timed: None,
        };
        for i in 0..10 {
            rec.push(i, 0, false, Arc::new(vec![0; 12])).unwrap();
        }
        assert_eq!((rec.frames(), rec.dropped(), rec.written()), (1, 9, 0));
        assert_eq!(rx.recv().unwrap().ordinal, 0);
        rec.push(10, 0, false, Arc::new(vec![0; 12])).unwrap();
        assert_eq!(rx.recv().unwrap().drops, 9);
    }
    #[test]
    fn partial_never_published() {
        let dir = Scratch::new();
        for (format, len) in [
            (Format::Nv12, 0),
            (Format::Mjpg, 4),
            (Format::Nv12, 11),
            (Format::Yuy2, 17),
        ] {
            let mut rec = Recorder::start(dir.0.clone(), format, 4, 2, 30, 1).unwrap();
            if len > 0 {
                let _ = rec.push(1, 0, false, Arc::new(vec![0; len]));
            }
            assert!(finish(rec).is_err());
        }
        assert!(
            fs::read_dir(&dir.0)
                .unwrap()
                .all(|entry| entry.unwrap().path().extension().unwrap() == "partial")
        );
    }
    #[test]
    #[ignore = "requires ffmpeg + ffprobe"]
    fn probe_vfr_and_exact_jpeg_packets() {
        let dir = Scratch::new();
        let mut r = Recorder::start(dir.0.clone(), Format::Mjpg, 64, 48, 30, 1).unwrap();
        let mut expected = vec![];
        for (i, color) in ["red", "blue", "green"].into_iter().enumerate() {
            let output = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color={color}:s=64x48"),
                    "-frames:v",
                    "1",
                    "-c:v",
                    "mjpeg",
                    "-f",
                    "mjpeg",
                    "pipe:1",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            expected.extend_from_slice(&output.stdout);
            r.push(
                i as u64,
                [-10, 333323, 981246][i],
                false,
                Arc::new(output.stdout),
            )
            .unwrap();
        }
        let report = finish(r).unwrap();
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,width,height,time_base:packet=pts",
                "-of",
                "default=nw=1",
            ])
            .arg(&report.path)
            .output()
            .unwrap();
        assert!(
            probe.status.success(),
            "{}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let result = String::from_utf8(probe.stdout).unwrap();
        eprintln!("{result}");
        for needle in [
            "codec_name=mjpeg",
            "width=64",
            "height=48",
            "time_base=1/10000000",
            "pts=0",
            "pts=333333",
            "pts=981256",
        ] {
            assert!(result.lines().any(|l| l == needle), "{result}");
        }
        let copy = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&report.path)
            .args(["-c:v", "copy", "-f", "mjpeg", "pipe:1"])
            .output()
            .unwrap();
        assert!(copy.status.success());
        assert_eq!(copy.stdout, expected);
        let decode = Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&report.path)
            .args(["-f", "null", "-"])
            .output()
            .unwrap();
        assert!(
            decode.status.success(),
            "{}",
            String::from_utf8_lossy(&decode.stderr)
        );
    }
}

#[cfg(test)]
#[test]
fn timed_recording_keeps_pts_window_and_finishes_off_ui_thread() {
    let root = std::env::temp_dir().join(format!("uvc-timed-{}-{:?}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    let source = crate::preview::RecordingSource { format: Format::Yuy2, width: 2, height: 2,
        fps_num: 10, fps_den: 1 };
    let mut rec = Recorder::start_timed(root.clone(), source, Duration::from_millis(300)).unwrap();
    for (i, pts) in [9_000_000, 10_000_000, 11_000_000, 12_000_000, 13_000_000].into_iter().enumerate() {
        rec.push(i as u64, pts, false, Arc::new(vec![0; 8])).unwrap();
    }
    assert_eq!(rec.frames(), 3);
    let timing = rec.timed().unwrap();
    assert!(timing.boundary_seen && !timing.irregular);
    assert_eq!(timing.elapsed(), Duration::from_millis(200)); // Span of frame starts, not padded.
    let deadline = Instant::now() + Duration::from_secs(5);
    let report = loop {
        if let Some(report) = rec.poll() { break report.unwrap(); }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(report.frames, 3);
    assert_eq!(report.dropped, 0);
    assert!(report.path.is_file());
    fs::remove_dir_all(root).unwrap();
}
