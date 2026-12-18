//! Windows Media Foundation preview. All camera/COM operations stay on the reader
//! thread. Never enqueue old frames behind rendering or a disk write.
use std::{
    io::Write,
    path::PathBuf,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};
use windows::{
    Win32::{Media::MediaFoundation::*, System::Com::*},
    core::{GUID, Interface},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureMode {
    Fast,
    Detail,
    NativeNv12,
    NativeMjpg,
    NativeYuy2,
}

#[derive(Clone, Copy, Debug)]
pub struct Nv12Meta {
    pub matrix: Option<u32>,
    pub range: Option<u32>,
    pub chroma: Option<u32>,
    pub primaries: Option<u32>,
    pub transfer: Option<u32>,
}
impl Nv12Meta {
    fn from_type(mt: &IMFMediaType) -> Self {
        unsafe {
            Self {
                matrix: mt.GetUINT32(&MF_MT_YUV_MATRIX).ok(),
                range: mt.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok(),
                chroma: mt.GetUINT32(&MF_MT_VIDEO_CHROMA_SITING).ok(),
                primaries: mt.GetUINT32(&MF_MT_VIDEO_PRIMARIES).ok(),
                transfer: mt.GetUINT32(&MF_MT_TRANSFER_FUNCTION).ok(),
            }
        }
    }
}
use crate::record::{Format, Recorder};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordingSource {
    pub format: Format,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
}
#[derive(Default)]
struct Recording {
    source: Option<RecordingSource>,
    writer: Option<Arc<Mutex<Recorder>>>,
}

pub struct Frame {
    pub width: usize,
    pub height: usize,
    /// Packed top-down RGB, or BGRX when bgrx is true; X is not valid alpha.
    pub rgb: Arc<Vec<u8>>,
    pub bgrx: bool,
    /// Some means rgb contains two packed top-down planes (Y then interleaved UV).
    pub nv12: Option<Nv12Meta>,
    pub yuy2: Option<Nv12Meta>,
    pub sequence: u64,
    pub captured: Instant,
    pub timestamp_100ns: i64,
}

#[derive(Clone, Copy, Debug)]
pub struct ProcessingStats {
    pub samples: u32,
    pub seconds: f64,
    pub read_ms: f64,
    pub cpu_ms: f64,
}
struct State {
    perf: Mutex<Option<ProcessingStats>>,
    stop: AtomicBool,
    latest: Mutex<Option<Frame>>,
    status: Mutex<String>,
    capabilities: Mutex<Vec<String>>,
    observed_input: Mutex<Option<String>>,
    recording: Mutex<Recording>,
    started: Instant,
    log: PathBuf,
}

pub struct Preview {
    state: Arc<State>,
    task: Option<thread::JoinHandle<()>>,
}

impl Preview {
    pub fn open(device_path: String, friendly_name: String) -> Self {
        Self::open_notifying(device_path, friendly_name, || {})
    }
    pub fn open_notifying(
        device_path: String,
        friendly_name: String,
        on_frame: impl Fn() + Send + 'static,
    ) -> Self {
        Self::open_with_mode(device_path, friendly_name, true, on_frame)
    }
    pub fn open_with_mode(
        device_path: String,
        friendly_name: String,
        fast: bool,
        on_frame: impl Fn() + Send + 'static,
    ) -> Self {
        Self::open_profile(
            device_path,
            friendly_name,
            if fast {
                CaptureMode::Fast
            } else {
                CaptureMode::Detail
            },
            None,
            on_frame,
        )
    }
    pub fn open_profile(
        device_path: String,
        friendly_name: String,
        profile: CaptureMode,
        size: Option<(usize, usize)>,
        on_frame: impl Fn() + Send + 'static,
    ) -> Self {
        Self::open_impl(device_path, friendly_name, profile, size, None, on_frame)
    }
    pub fn open_exact(
        device_path: String,
        profile: CaptureMode,
        size: (usize, usize),
        rate: (u32, u32),
        on_frame: impl Fn() + Send + 'static,
    ) -> Self {
        // Empty name disables Media Foundation friendly-name fallback.
        Self::open_impl(device_path, String::new(), profile, Some(size), Some(rate), on_frame)
    }
    fn open_impl(
        device_path: String,
        friendly_name: String,
        profile: CaptureMode,
        size: Option<(usize, usize)>,
        rate: Option<(u32, u32)>,
        on_frame: impl Fn() + Send + 'static,
    ) -> Self {
        let state = Arc::new(State {
            stop: AtomicBool::new(false),
            latest: Mutex::new(None),
            status: Mutex::new("Starting capture worker".into()),
            perf: Mutex::new(None),
            capabilities: Mutex::new(Vec::new()),
            observed_input: Mutex::new(None),
            recording: Mutex::new(Recording::default()),
            started: Instant::now(),
            log: std::env::temp_dir().join(format!("uvc-lab-preview-{}.log", std::process::id())),
        });
        state.stage(&format!("Starting Media Foundation for {friendly_name}"));
        let s = state.clone();
        let task = thread::Builder::new()
            .name("mf-preview".into())
            .spawn(move || {
                // Serialize reopen, including release of the old COM objects, off the UI thread.
                static SESSION: Mutex<()> = Mutex::new(());
                let _session=loop{
                    if s.stop.load(Ordering::Relaxed){return}
                    match SESSION.try_lock(){
                        Ok(m)=>break m,
                        Err(std::sync::TryLockError::Poisoned(e))=>break e.into_inner(),
                        Err(std::sync::TryLockError::WouldBlock)=>{}
                    }
                    s.note_wait();
                    if s.started.elapsed().as_secs()>=4 {s.stage("Previous preview worker did not release the camera within 4 seconds. Close this diagnostic window and reopen it after closing other camera apps.");return}
                    thread::sleep(std::time::Duration::from_millis(50));
                };
                if !s.stop.load(Ordering::Relaxed)
                    && let Err(e) = capture(&s, &device_path, &friendly_name, profile, size, rate, &on_frame)
                {
                    s.stage(&format!("Preview failed: {e}"));
                }
            })
            .map_err(|e| state.stage(&format!("Worker creation failed: {e}")))
            .ok();
        Self { state, task }
    }
    pub fn recording_source(&self) -> Option<RecordingSource> {
        self.state.recording.lock().ok()?.source
    }
    pub fn record_format(&self) -> Option<(Format, u32, u32, u32, u32)> {
        let r = self.recording_source()?;
        Some((r.format, r.width, r.height, r.fps_num, r.fps_den))
    }
    pub fn attach_recorder(&self, writer: Option<Arc<Mutex<Recorder>>>) -> bool {
        let mut route = self.state.recording.lock().unwrap();
        if writer.is_some() && route.source.is_none() {
            return false;
        }
        route.writer = writer;
        true
    }
    pub fn attach_matching_recorder(
        &self,
        source: RecordingSource,
        writer: Arc<Mutex<Recorder>>,
    ) -> bool {
        let mut route = self.state.recording.lock().unwrap();
        if route.source != Some(source) {
            return false;
        }
        writer.lock().unwrap().note_attachment();
        route.writer = Some(writer);
        true
    }
    pub fn processing_stats(&self) -> Option<ProcessingStats> {
        *self.state.perf.lock().ok()?
    }
    pub fn capabilities(&self) -> Vec<String> {
        self.state.capabilities.lock().unwrap().clone()
    }
    pub fn take_frame(&self) -> Option<Frame> {
        self.state.latest.try_lock().ok()?.take()
    }
    pub fn observed_input(&self) -> Option<String> {
        self.state.observed_input.lock().unwrap().clone()
    }
    pub fn status(&self) -> String {
        self.state.status.lock().unwrap().clone()
    }
    pub fn elapsed(&self) -> std::time::Duration {
        self.state.started.elapsed()
    }
    pub fn log_path(&self) -> &std::path::Path {
        &self.state.log
    }
    pub fn note_uploaded(&self) {
        self.state.log_line("First frame presented to egui")
    }
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl State {
    fn stage(&self, status: &str) {
        {
            let mut s = self.status.lock().unwrap();
            if *s == status {
                return;
            }
            *s = status.to_owned();
        }
        self.log_line(status);
    }
    fn log_line(&self, status: &str) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
        {
            let _ = writeln!(
                f,
                "+{:.3}s {}",
                self.started.elapsed().as_secs_f32(),
                status
            );
        }
    }
    fn note_wait(&self) {
        self.stage("Waiting for previous preview to release Media Foundation")
    }
}
impl Drop for Preview {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn interface_key(path: &str) -> Option<(&str, &str)> {
    let (instance, tail) = path.rsplit_once("#{")?;
    if !instance.starts_with(r"\\?\") {
        return None;
    }
    let (category, reference) = tail.split_once('}')?;
    if ![
        "65e8773d-8f56-11d0-a3b9-00a0c9223196",
        "e5323777-f976-4f5b-9b55-b94699c46e44",
    ]
    .iter()
    .any(|candidate| category.eq_ignore_ascii_case(candidate))
    {
        return None;
    }
    Some((instance, reference))
}

fn choose(devices: &[(String, String)], path: &str, name: &str) -> Result<usize> {
    let path = path.strip_prefix("@device:pnp:").unwrap_or(path);
    if !path.is_empty() {
        let mut matches = devices
            .iter()
            .enumerate()
            .filter(|(_, d)| d.0.eq_ignore_ascii_case(path));
        if let Some((i, _)) = matches.next() {
            return if matches.next().is_none() {
                Ok(i)
            } else {
                Err("Ambiguous camera path".into())
            };
        }
        if let Some((instance, reference)) = interface_key(path) {
            let mut candidates = devices.iter().enumerate().filter(|(_, device)| {
                interface_key(&device.0).is_some_and(|(other, suffix)| {
                    instance.eq_ignore_ascii_case(other) && reference.eq_ignore_ascii_case(suffix)
                })
            });
            if let Some((idx, _)) = candidates.next() {
                if candidates.next().is_some() {
                    return Err("Ambiguous camera device instance".into());
                }
                return Ok(idx);
            }
        }
        // A stale USB path must not silently fall through to another identical camera.
        if path.starts_with(r"\\?\") && devices.iter().any(|d| d.0.starts_with(r"\\?\")) {
            return Err("Camera path not found; refresh devices".into());
        }
    }
    let mut matches = devices
        .iter()
        .enumerate()
        .filter(|(_, d)| !name.is_empty() && d.1.eq_ignore_ascii_case(name));
    let index = matches
        .next()
        .ok_or("No matching camera in Media Foundation")?
        .0;
    if matches.next().is_some() {
        return Err("Multiple cameras share this name; exact path required".into());
    }
    Ok(index)
}

fn attrs() -> Result<IMFAttributes> {
    let mut a = None;
    unsafe { MFCreateAttributes(&mut a, 2)? };
    a.ok_or_else(|| "Could not create MF attributes".into())
}

fn attr(a: &IMFActivate, k: &GUID) -> windows::core::Result<String> {
    unsafe {
        let mut buf = vec![0u16; a.GetStringLength(k)? as usize + 1];
        a.GetString(k, &mut buf, None)?;
        Ok(String::from_utf16_lossy(&buf[..buf.len() - 1]))
    }
}

fn enumerate_mf() -> Result<Vec<(IMFActivate, (String, String))>> {
    let a = attrs()?;
    let (mut p, mut count) = (ptr::null_mut(), 0);
    unsafe {
        a.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )?;
        MFEnumDeviceSources(&a, &mut p, &mut count)?;
        if p.is_null() {
            return Err("No video devices".into());
        }
        // Move the returned COM references into Rust before freeing the pointer array.
        let devices: Vec<_> = (0..count as usize)
            .filter_map(|i| p.add(i).read())
            .collect();
        CoTaskMemFree(Some(p.cast()));
        let ids: Vec<_> = devices
            .iter()
            .map(|d| {
                (
                    attr(d, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
                        .unwrap_or_default(),
                    attr(d, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_default(),
                )
            })
            .collect();
        Ok(devices.into_iter().zip(ids).collect())
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
struct Runtime;
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}
struct Source(IMFMediaSource);
impl Drop for Source {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Shutdown();
        }
    }
}

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
struct Mode {
    w: usize,
    h: usize,
    pitch: i32,
}
fn mode(reader: &IMFSourceReader, state: &State) -> Result<(Mode, GUID, Option<Nv12Meta>)> {
    unsafe {
        let mt = reader.GetCurrentMediaType(STREAM)?;
        let subtype = mt.GetGUID(&MF_MT_SUBTYPE)?;
        if subtype != MFVideoFormat_RGB32
            && subtype != MFVideoFormat_MJPG
            && subtype != MFVideoFormat_NV12
            && subtype != MFVideoFormat_YUY2
        {
            return Err("Unexpected pixel format".into());
        }
        let size = mt.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (w, h) = ((size >> 32) as usize, size as u32 as usize);
        if w == 0 || h == 0 || w > 16384 || h > 16384 {
            return Err("Invalid frame size".into());
        }
        let rate = mt.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or_default();
        let fps = if rate as u32 == 0 {
            String::new()
        } else {
            format!(" / {:.2} fps", (rate >> 32) as f64 / rate as u32 as f64)
        };
        *state.status.lock().unwrap() = format!(
            "{w} x {h}{fps} / {}",
            if subtype == MFVideoFormat_MJPG {
                "MJPG"
            } else if subtype == MFVideoFormat_NV12 {
                "NV12 (preview only)"
            } else {
                "RGB32"
            }
        );
        let pitch = mt
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or(if subtype == MFVideoFormat_NV12 {
                w as i32
            } else if subtype == MFVideoFormat_YUY2 {
                (w * 2) as i32
            } else {
                -(w as i32) * 4
            });
        Ok((
            Mode { w, h, pitch },
            subtype,
            (subtype == MFVideoFormat_NV12 || subtype == MFVideoFormat_YUY2)
                .then(|| Nv12Meta::from_type(&mt)),
        ))
    }
}

struct RecordLifetime<'a>(&'a State);
impl Drop for RecordLifetime<'_> {
    fn drop(&mut self) {
        self.0.update_record_source(None);
    }
}
impl State {
    fn update_record_source(&self, source: Option<RecordingSource>) {
        let writer = {
            let mut route = self.recording.lock().unwrap();
            if route.source == source {
                return;
            }
            route.source = source;
            route.writer.take()
        };
        if let Some(writer) = writer
            && let Ok(mut w) = writer.lock()
        {
            w.stop();
        }
    }
    fn writer(&self) -> Option<Arc<Mutex<Recorder>>> {
        self.recording.lock().ok()?.writer.clone()
    }
    fn submit_record(
        &self,
        w: &Arc<Mutex<Recorder>>,
        ordinal: u64,
        ts: i64,
        discontinuity: bool,
        data: Arc<Vec<u8>>,
        received: Instant,
    ) {
        let writer_handle = w;
        if let Ok(mut w) = writer_handle.lock()
            && let Err(e) = w.push_at(ordinal, ts, discontinuity, data, received)
        {
            self.log_line(&format!("Recording submission stopped: {e}"));
            w.stop();
            drop(w);
            let mut route = self.recording.lock().unwrap();
            if route
                .writer
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, writer_handle))
            {
                route.writer.take();
            }
        }
    }
}
fn recording_source(r: &IMFSourceReader, m: &Mode, subtype: GUID) -> Option<RecordingSource> {
    let format = if subtype == MFVideoFormat_MJPG {
        Format::Mjpg
    } else if subtype == MFVideoFormat_NV12 {
        Format::Nv12
    } else if subtype == MFVideoFormat_YUY2 {
        Format::Yuy2
    } else {
        return None;
    };
    let ty = unsafe { r.GetCurrentMediaType(STREAM).ok()? };
    let rate = unsafe { ty.GetUINT64(&MF_MT_FRAME_RATE).ok()? };
    let (fps_num, fps_den) = ((rate >> 32) as u32, rate as u32);
    if fps_num == 0 || fps_den == 0 {
        return None;
    }
    Some(RecordingSource {
        format,
        width: m.w as u32,
        height: m.h as u32,
        fps_num,
        fps_den,
    })
}
fn capture(
    state: &State,
    path: &str,
    name: &str,
    profile: CaptureMode,
    size: Option<(usize, usize)>,
    rate: Option<(u32, u32)>,
    notify: &impl Fn(),
) -> Result<()> {
    let _record_lifetime = RecordLifetime(state);
    let fast = profile == CaptureMode::Fast;
    let wanted = match profile {
        CaptureMode::NativeNv12 => Some(MFVideoFormat_NV12),
        CaptureMode::NativeMjpg => Some(MFVideoFormat_MJPG),
        CaptureMode::NativeYuy2 => Some(MFVideoFormat_YUY2),
        _ => None,
    };
    unsafe {
        state.stage("Initializing COM");
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let _com = Apartment;
        state.stage("Starting Media Foundation runtime");
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        let _mf = Runtime;
        state.stage("Enumerating Media Foundation devices / matching DirectShow device");
        let device = find_camera(path, name)?;
        state.stage("Matched device; MF ActivateObject");
        if state.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let source =
            Source(device.ActivateObject().map_err(|e| {
                format!("MF ActivateObject HRESULT 0x{:08X}: {e}", e.code().0 as u32)
            })?);
        state.stage("Creating Media Foundation SourceReader");
        let config = attrs()?;
        config.SetUINT32(&MF_SOURCE_READER_DISCONNECT_MEDIASOURCE_ON_SHUTDOWN, 1)?;
        if profile == CaptureMode::Detail {
            config.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
        }
        config.SetUINT32(&MF_LOW_LATENCY, 1)?;
        let mut reader = MFCreateSourceReaderFromMediaSource(&source.0, &config).map_err(|e| {
            format!(
                "MF CreateSourceReader HRESULT 0x{:08X}: {e}",
                e.code().0 as u32
            )
        })?;
        let types = native_types(&reader, state);
        if let Some(subtype) = wanted {
            select_exact(
                &reader,
                state,
                &types,
                subtype,
                size.unwrap_or((2560, 1440)),
                rate,
            )?;
        }
        let mjpg = fast && select_mjpg(&reader, state);
        if !mjpg && wanted.is_none() {
            if fast {
                // Keep the same device object alive through the change in reader configuration.
                drop(reader);
                config.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
                reader = MFCreateSourceReaderFromMediaSource(&source.0, &config)?;
            }
            state.stage("Negotiating RGB32 capture");
            let ty = MFCreateMediaType()?;
            ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader.SetCurrentMediaType(STREAM, None, &ty).map_err(|e| {
                format!("MF RGB32 set type HRESULT 0x{:08X}: {e}", e.code().0 as u32)
            })?;
        }
        let mut reports = 0;
        if let Ok(mt) =
            reader.GetNativeMediaType(STREAM, MF_SOURCE_READER_CURRENT_TYPE_INDEX.0 as u32)
        {
            let subtype = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            let size = mt.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or_default();
            let rate = mt.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or_default();
            if size != 0 {
                *state.observed_input.lock().unwrap() = Some(format!(
                    "{} {}x{} | nominal {}/{} fps",
                    format_name(subtype),
                    size >> 32,
                    size as u32,
                    rate >> 32,
                    rate as u32
                ));
            }
            state.log_line(&format!(
                "Actual native {}x{} subtype {:?} rate {}/{}",
                size >> 32,
                size as u32,
                subtype,
                rate >> 32,
                rate as u32
            ));
        }
        if let Ok(mt) =
            reader.GetNativeMediaType(STREAM, MF_SOURCE_READER_CURRENT_TYPE_INDEX.0 as u32)
        {
            state.log_line(&format!("Native color metadata matrix={:?} range={:?} chroma={:?} primaries={:?} transfer={:?} stride={:?}",
                mt.GetUINT32(&MF_MT_YUV_MATRIX).ok(),
                mt.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok(),
                mt.GetUINT32(&MF_MT_VIDEO_CHROMA_SITING).ok(),
                mt.GetUINT32(&MF_MT_VIDEO_PRIMARIES).ok(),
                mt.GetUINT32(&MF_MT_TRANSFER_FUNCTION).ok(),
                mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok().map(|stride|stride as i32)));
        }
        let mut perf_first_return = None;
        let mut relative_lag_min = 0f64;
        let mut relative_lag_max = 0f64;
        let mut perf = (Instant::now(), 0u32, 0f64, 0f64, 0f64, 0i64);
        let (mut m, mut subtype, mut nv12) = mode(&reader, state)?;
        let expected = if mjpg {
            MFVideoFormat_MJPG
        } else {
            wanted.unwrap_or(MFVideoFormat_RGB32)
        };
        verify_output(
            &m,
            subtype,
            expected,
            wanted.map(|_| size.unwrap_or((2560, 1440))),
        )?;
        let source = recording_source(&reader, &m, subtype);
        if let Some(rate) = rate
            && !source.is_some_and(|s| crate::routine::equal_rate((s.fps_num, s.fps_den), rate))
        {
            return Err("Camera did not negotiate or maintain the requested exact frame rate".into());
        }
        state.update_record_source(source);
        state.stage("Waiting for first sample (MF ReadSample)");
        let mut sequence = 0;
        let mut bad_jpeg = 0;
        let mut ordinal = 0;
        let mut stream_tick = false;
        while !state.stop.load(Ordering::Relaxed) {
            let (mut flags, mut ts, mut sample) = (0, 0, None);
            let read_start = Instant::now();
            reader
                .ReadSample(
                    STREAM,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .map_err(|e| format!("MF ReadSample HRESULT 0x{:08X}: {e}", e.code().0 as u32))?;
            let captured = Instant::now();
            if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32 != 0 {
                return Err("Camera stream ended".into());
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                state.update_record_source(None);
                *state.perf.lock().unwrap() = None;
                perf = (Instant::now(), 0, 0., 0., 0., 0);
                (m, subtype, nv12) = mode(&reader, state)?;
                verify_output(
                    &m,
                    subtype,
                    expected,
                    wanted.map(|_| size.unwrap_or((2560, 1440))),
                )?;
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                let source = recording_source(&reader, &m, subtype);
                if let Some(rate) = rate
                    && !source.is_some_and(|s| crate::routine::equal_rate((s.fps_num, s.fps_den), rate))
                {
                    return Err("Camera did not negotiate or maintain the requested exact frame rate".into());
                }
                state.update_record_source(source);
            }
            let Some(sample) = sample else {
                stream_tick |= flags & MF_SOURCE_READERF_STREAMTICK.0 as u32 != 0;
                if sequence == 0 && flags & MF_SOURCE_READERF_STREAMTICK.0 as u32 != 0 {
                    state.stage("MF received stream tick; still waiting for first image");
                }
                continue;
            };
            if sequence == 0 {
                state.stage("First MF sample received; decoding");
            }
            ordinal += 1;
            let discontinuity = std::mem::take(&mut stream_tick)
                || sample
                    .GetUINT32(&MFSampleExtension_Discontinuity)
                    .unwrap_or(0)
                    != 0;
            let writer = state.writer();
            let count = sample.GetBufferCount()?;
            if nv12.is_some() && count != 1 {
                return Err("Native NV12 preview only supports a single validated NV12 surface; switch to Detail".into());
            }
            let buffer = if count == 1 {
                sample.GetBufferByIndex(0)?
            } else {
                sample.ConvertToContiguousBuffer()?
            };
            let rgb = if nv12.is_some() {
                let pixels = match decode_yuv(&buffer, &m, subtype == MFVideoFormat_NV12) {
                    Ok(data) => Arc::new(data),
                    Err(e) => {
                        if let Some(w) = &writer
                            && let Ok(mut w) = w.lock()
                        {
                            w.note_rejected(ordinal, ts, "invalid_yuv_layout");
                        }
                        return Err(e);
                    }
                };
                if let Some(w) = &writer {
                    state.submit_record(w, ordinal, ts, discontinuity, pixels.clone(), captured);
                }
                pixels
            } else if subtype == MFVideoFormat_MJPG {
                let decoded = if let Some(w) = &writer {
                    let payload = Arc::new(copy_compressed(&buffer)?);
                    let decoded = decode_jpeg(&payload, &m);
                    if decoded.is_ok() {
                        state.submit_record(w, ordinal, ts, discontinuity, payload, captured);
                    }
                    decoded
                } else {
                    decode_mjpg(&buffer, &m)
                };
                match decoded {
                    Ok(rgb) => {
                        bad_jpeg = 0;
                        Arc::new(rgb)
                    }
                    Err(e) => {
                        bad_jpeg += 1;
                        if let Some(w) = &writer
                            && let Ok(mut w) = w.lock()
                        {
                            w.note_rejected(ordinal, ts, "invalid_mjpg");
                        }
                        if writer.is_some() || bad_jpeg == 1 {
                            state.log_line(&format!("Rejected invalid camera MJPG frame ordinal={ordinal} pts_100ns={ts} (not a queue drop): {e}"));
                        }
                        if bad_jpeg >= 8 {
                            return Err(format!(
                                "MJPG decoding failed repeatedly; switch to Detail: {e}"
                            )
                            .into());
                        }
                        continue;
                    }
                }
            } else {
                Arc::new(decode(&buffer, &m)?)
            };
            let ms = captured.elapsed().as_secs_f64() * 1000.;
            if perf.1 == 0 {
                perf.5 = ts;
                perf_first_return = Some(captured);
                relative_lag_min = 0.;
                relative_lag_max = 0.;
            }
            if let Some(first) = perf_first_return
                && ts >= perf.5
            {
                let lag = captured.duration_since(first).as_secs_f64() * 1000.
                    - (ts - perf.5) as f64 / 10000.;
                relative_lag_min = relative_lag_min.min(lag);
                relative_lag_max = relative_lag_max.max(lag);
            }
            perf.1 += 1;
            perf.2 += captured.duration_since(read_start).as_secs_f64() * 1000.;
            perf.3 += ms;
            perf.4 = perf.4.max(ms);
            let seconds = perf.0.elapsed().as_secs_f64();
            if seconds >= 3. && perf.1 >= 2 {
                let n = perf.1 as f64;
                *state.perf.lock().unwrap() = Some(ProcessingStats {
                    samples: perf.1,
                    seconds,
                    read_ms: perf.2 / n,
                    cpu_ms: perf.3 / n,
                });
                let media = if ts > perf.5 {
                    (n - 1.) * 1e7 / (ts - perf.5) as f64
                } else {
                    0.
                };
                if reports < 20 {
                    reports += 1;
                    state.log_line(&format!("{}x{} {} steady: {:.1} fps received / {:.1} fps timestamps; ReadSample avg {:.2} ms; CPU frame prep avg {:.2}, max {:.2} ms; relative timestamp/arrival jitter {:.2} ms range",
                    m.w,m.h,format_name(subtype),n/seconds,media,perf.2/n,perf.3/n,perf.4,relative_lag_max-relative_lag_min));
                }
                perf = (Instant::now(), 0, 0., 0., 0., 0);
            }
            sequence += 1;
            if sequence == 1 {
                state.log_line(&format!(
                    "First {} frame ready ({} x {})",
                    format_name(subtype),
                    m.w,
                    m.h
                ));
                *state.status.lock().unwrap() = format!(
                    "{} x {} / {}",
                    m.w,
                    m.h,
                    if subtype == MFVideoFormat_NV12 {
                        "Native NV12 / preview only"
                    } else if subtype == MFVideoFormat_YUY2 {
                        "Native YUY2 / preview only"
                    } else if subtype == MFVideoFormat_MJPG {
                        "Native MJPG"
                    } else if fast {
                        "RGB32 fallback"
                    } else {
                        "Detail RGB32"
                    }
                );
            }
            let old = state.latest.lock().unwrap().replace(Frame {
                width: m.w,
                height: m.h,
                rgb,
                bgrx: subtype == MFVideoFormat_RGB32,
                nv12: if subtype == MFVideoFormat_NV12 {
                    nv12
                } else {
                    None
                },
                yuy2: if subtype == MFVideoFormat_YUY2 {
                    nv12
                } else {
                    None
                },
                sequence,
                captured,
                timestamp_100ns: ts,
            });
            drop(old);
            notify();
        }
        Ok(())
    }
}

fn format_name(g: GUID) -> String {
    for (id, name) in [
        (MFVideoFormat_NV12, "NV12"),
        (MFVideoFormat_MJPG, "MJPG"),
        (MFVideoFormat_YUY2, "YUY2"),
        (MFVideoFormat_RGB32, "RGB32"),
        (MFVideoFormat_H264, "H264"),
        (MFVideoFormat_RGB24, "RGB24"),
        (MFVideoFormat_I420, "I420"),
        (MFVideoFormat_YV12, "YV12"),
    ] {
        if id == g {
            return name.into();
        }
    }
    format!("{g:?}")
}
struct NativeType {
    format: GUID,
    w: usize,
    h: usize,
    fps: f64,
    rate: (u32, u32),
    ty: IMFMediaType,
}
fn native_types(r: &IMFSourceReader, s: &State) -> Vec<NativeType> {
    let mut types = Vec::new();
    unsafe {
        for i in 0..512 {
            let Ok(ty) = r.GetNativeMediaType(STREAM, i) else {
                break;
            };
            let (Ok(format), Ok(size)) =
                (ty.GetGUID(&MF_MT_SUBTYPE), ty.GetUINT64(&MF_MT_FRAME_SIZE))
            else {
                continue;
            };
            let rate = ty.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or_default();
            let fps = if rate as u32 == 0 {
                0.
            } else {
                (rate >> 32) as f64 / rate as u32 as f64
            };
            types.push(NativeType {
                format,
                w: (size >> 32) as usize,
                h: size as u32 as usize,
                fps,
                rate: ((rate >> 32) as u32, rate as u32),
                ty,
            });
        }
    }
    let mut caps: Vec<_> = types
        .iter()
        .map(|m| {
            format!(
                "{} {}�~{} / {}",
                format_name(m.format),
                m.w,
                m.h,
                if m.fps == 0. {
                    "fps unspecified".into()
                } else {
                    format!("{:.2} fps", m.fps)
                }
            )
        })
        .collect();
    caps.sort();
    caps.dedup();
    *s.capabilities.lock().unwrap() = caps;
    types
}
fn select_exact(
    r: &IMFSourceReader,
    s: &State,
    types: &[NativeType],
    sub: GUID,
    (w, h): (usize, usize),
    rate: Option<(u32, u32)>,
) -> Result<()> {
    let mut matches: Vec<_> = types
        .iter()
        .filter(|m| m.format == sub && (m.w, m.h) == (w, h)
            && rate.is_none_or(|r| crate::routine::equal_rate(m.rate, r)))
        .collect();
    matches.sort_by(|a, b| (a.fps - 30.).abs().total_cmp(&(b.fps - 30.).abs()));
    let fmt = format_name(sub);
    let mut last = None;
    for m in matches {
        match unsafe { r.SetCurrentMediaType(STREAM, None, &m.ty) } {
            Ok(()) => {
                s.stage(&format!(
                    "Native {fmt} selected: {w}�~{h} / {:.2} advertised fps",
                    m.fps
                ));
                return Ok(());
            }
            Err(e) => last = Some(e.code().0 as u32),
        }
    }
    Err(format!(
        "Unavailable: native {fmt} {w}x{h}{}{}",
        rate.map_or(String::new(), |(n, d)| format!(" at {n}/{d} fps")),
        last.map_or(String::new(), |hr| format!(" (HRESULT 0x{hr:08X})"))
    )
    .into())
}
fn verify_output(
    m: &Mode,
    actual: GUID,
    expected: GUID,
    size: Option<(usize, usize)>,
) -> Result<()> {
    if actual != expected || size.is_some_and(|s| s != (m.w, m.h)) {
        return Err(format!(
            "Camera changed output to {} {}�~{}; no implicit format/size change",
            format_name(actual),
            m.w,
            m.h
        )
        .into());
    }
    Ok(())
}
fn pack_yuv(data: &[u8], m: &Mode, offset: usize, pitch: i32, nv: bool) -> Result<Vec<u8>> {
    if m.w == 0 || m.h == 0 || m.w % 2 != 0 || (nv && m.h % 2 != 0) {
        return Err("Invalid YUV geometry".into());
    }
    let (width, rows) = if nv {
        (m.w, m.h + m.h / 2)
    } else {
        (m.w * 2, m.h)
    };
    let stride = pitch.unsigned_abs() as usize;
    if stride < width
        || (nv && (offset != 0 || pitch <= 0 || stride.checked_mul(rows) != Some(data.len())))
    {
        return Err("Invalid YUV stride or ambiguous NV12 plane offset".into());
    }
    let mut packed = Vec::with_capacity(width * rows);
    for row in 0..rows {
        let start = usize::try_from(offset as i64 + row as i64 * pitch as i64)?;
        packed.extend_from_slice(
            data.get(start..)
                .and_then(|t| t.get(..width))
                .ok_or("Truncated YUV row")?,
        );
    }
    Ok(packed)
}
fn decode_yuv(buf: &IMFMediaBuffer, m: &Mode, nv: bool) -> Result<Vec<u8>> {
    unsafe {
        if let Ok(two) = buf.cast::<IMF2DBuffer2>() {
            let (mut top, mut base, mut pitch, mut len) = (ptr::null_mut(), ptr::null_mut(), 0, 0);
            if two
                .Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut top,
                    &mut pitch,
                    &mut base,
                    &mut len,
                )
                .is_ok()
            {
                let result =
                    if !base.is_null() && !top.is_null() && (len as usize) <= isize::MAX as usize {
                        pack_yuv(
                            std::slice::from_raw_parts(base, len as usize),
                            m,
                            (top as usize).wrapping_sub(base as usize),
                            pitch,
                            nv,
                        )
                        .ok()
                    } else {
                        None
                    };
                two.Unlock2D()?;
                if let Some(bytes) = result {
                    return Ok(bytes);
                }
            }
        }
        if let Ok(two) = buf.cast::<IMF2DBuffer>() {
            let len = two.GetContiguousLength()? as usize;
            let expected = if nv {
                m.w * (m.h + m.h / 2)
            } else {
                m.w * m.h * 2
            };
            if len != expected {
                return Err("YUV contiguous layout unavailable; switch to Detail".into());
            }
            let mut packed = vec![0; len];
            two.ContiguousCopyTo(&mut packed)?;
            return Ok(packed);
        }
        let (mut base, mut len) = (ptr::null_mut(), 0);
        buf.Lock(&mut base, None, Some(&mut len))?;
        let result = if base.is_null() || (len as usize) > isize::MAX as usize {
            Err("Invalid YUV buffer".into())
        } else {
            let offset = if !nv && m.pitch < 0 {
                (m.h - 1).saturating_mul(m.pitch.unsigned_abs() as usize)
            } else {
                0
            };
            pack_yuv(
                std::slice::from_raw_parts(base, len as usize),
                m,
                offset,
                m.pitch,
                nv,
            )
        };
        buf.Unlock()?;
        result
    }
}
#[test]
fn packed_yuv_checks_planes_padding_and_signed_rows() {
    let m = Mode {
        w: 2,
        h: 2,
        pitch: 4,
    };
    let nv = [1, 2, 90, 90, 3, 4, 90, 90, 5, 6, 90, 90];
    assert_eq!(pack_yuv(&nv, &m, 0, 4, true).unwrap(), [1, 2, 3, 4, 5, 6]);
    assert!(pack_yuv(&nv[..11], &m, 0, 4, true).is_err());
    assert!(pack_yuv(&nv, &m, 4, -4, true).is_err());
    let yu = [1, 2, 3, 4, 90, 90, 5, 6, 7, 8, 90, 90];
    assert_eq!(
        pack_yuv(&yu, &m, 6, -6, false).unwrap(),
        [5, 6, 7, 8, 1, 2, 3, 4]
    );
    assert!(pack_yuv(&yu[..9], &m, 0, 6, false).is_err());
    assert!(verify_output(&m, MFVideoFormat_MJPG, MFVideoFormat_NV12, Some((2, 2))).is_err());
    assert!(verify_output(&m, MFVideoFormat_NV12, MFVideoFormat_NV12, Some((4, 2))).is_err());
}
fn select_mjpg(reader: &IMFSourceReader, state: &State) -> bool {
    unsafe {
        let mut choices = Vec::new();
        for i in 0..512 {
            let Ok(mt) = reader.GetNativeMediaType(STREAM, i) else {
                break;
            };
            let (Ok(format), Ok(size), Ok(rate)) = (
                mt.GetGUID(&MF_MT_SUBTYPE),
                mt.GetUINT64(&MF_MT_FRAME_SIZE),
                mt.GetUINT64(&MF_MT_FRAME_RATE),
            ) else {
                continue;
            };
            if format != MFVideoFormat_MJPG || rate as u32 == 0 {
                continue;
            }
            let w = (size >> 32) as u32;
            let h = size as u32;
            let fps = (rate >> 32) as f64 / rate as u32 as f64;
            if !(640..=1920).contains(&w) || !(360..=1080).contains(&h) || fps < 29.0 {
                continue;
            }
            choices.push((w.abs_diff(1280) + h.abs_diff(720), w, h, fps, mt));
        }
        choices.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.3.total_cmp(&a.3)));
        for (_, w, h, fps, mt) in choices {
            match reader.SetCurrentMediaType(STREAM, None, &mt) {
                Ok(()) => {
                    state.stage(&format!("Native MJPG selected: {w}x{h} / {fps:.2} fps"));
                    return true;
                }
                Err(e) => state.log_line(&format!(
                    "Native MJPG {w}x{h} / {fps:.2} rejected HRESULT 0x{:08X}",
                    e.code().0 as u32
                )),
            }
        }
        state.log_line("No eligible native MJPG >=29 fps accepted; using RGB32 fallback");
        false
    }
}

fn copy_compressed(buf: &IMFMediaBuffer) -> Result<Vec<u8>> {
    unsafe {
        let (mut p, mut len) = (ptr::null_mut(), 0);
        buf.Lock(&mut p, None, Some(&mut len))?;
        let payload = if p.is_null() || len == 0 || (len as usize) > isize::MAX as usize {
            Err("Empty or invalid compressed sample".into())
        } else {
            Ok(std::slice::from_raw_parts(p, len as usize).to_vec())
        };
        buf.Unlock()?;
        payload
    }
}
fn decode_mjpg(buf: &IMFMediaBuffer, m: &Mode) -> Result<Vec<u8>> {
    unsafe {
        let (mut p, mut len) = (ptr::null_mut(), 0);
        buf.Lock(&mut p, None, Some(&mut len))?;
        let result = if p.is_null() || len as usize > isize::MAX as usize {
            Err("Invalid MJPG sample".into())
        } else {
            decode_jpeg(std::slice::from_raw_parts(p, len as usize), m)
        };
        buf.Unlock()?;
        result
    }
}

fn decode_jpeg(bytes: &[u8], m: &Mode) -> Result<Vec<u8>> {
    use image::{ImageDecoder, ImageFormat, ImageReader, Limits};
    let mut reader = ImageReader::with_format(std::io::Cursor::new(bytes), ImageFormat::Jpeg);
    let mut limits = Limits::default();
    limits.max_image_width = Some(m.w as u32);
    limits.max_image_height = Some(m.h as u32);
    reader.limits(limits);
    let decoder = reader.into_decoder()?;
    if decoder.dimensions() != (m.w as u32, m.h as u32) {
        return Err("MJPG frame dimensions disagree with negotiation".into());
    }
    Ok(image::DynamicImage::from_decoder(decoder)?
        .into_rgb8()
        .into_raw())
}
#[test]
fn mjpg_rgb_size_and_bounds() {
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
    let mut bytes = vec![];
    JpegEncoder::new(&mut bytes)
        .encode(&[100, 120, 150].repeat(32), 8, 4, ExtendedColorType::Rgb8)
        .unwrap();
    let m = Mode {
        w: 8,
        h: 4,
        pitch: 0,
    };
    let rgb = decode_jpeg(&bytes, &m).unwrap();
    assert_eq!(rgb.len(), 8 * 4 * 3);
    assert!(rgb[0] < rgb[2]);
    assert!(
        decode_jpeg(
            &bytes,
            &Mode {
                w: 4,
                h: 4,
                pitch: 0
            }
        )
        .is_err()
    );
    assert!(decode_jpeg(b"not a jpeg", &m).is_err());
}

fn decode(buf: &IMFMediaBuffer, m: &Mode) -> Result<Vec<u8>> {
    let (mut base, mut len) = (ptr::null_mut(), 0);
    unsafe {
        if let Ok(two) = buf.cast::<IMF2DBuffer2>() {
            let (mut top, mut pitch) = (ptr::null_mut(), 0);
            if two
                .Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut top,
                    &mut pitch,
                    &mut base,
                    &mut len,
                )
                .is_ok()
            {
                let offset = (top as usize).wrapping_sub(base as usize);
                let result = locked(base, len, m, offset, pitch);
                two.Unlock2D()?;
                return result;
            }
        }
        buf.Lock(&mut base, None, Some(&mut len))?;
        let offset = if m.pitch < 0 {
            (m.h - 1).saturating_mul(m.pitch.unsigned_abs() as usize)
        } else {
            0
        };
        let result = locked(base, len, m, offset, m.pitch);
        buf.Unlock()?;
        result
    }
}

// SAFETY: base..base+len is a valid locked MF media buffer until this call returns.
unsafe fn locked(
    base: *const u8,
    len: u32,
    m: &Mode,
    offset: usize,
    pitch: i32,
) -> Result<Vec<u8>> {
    if base.is_null() || len as usize > isize::MAX as usize {
        return Err("Invalid frame buffer".into());
    }
    pack_bgrx(
        unsafe { std::slice::from_raw_parts(base, len as usize) },
        m,
        offset,
        pitch,
    )
}

fn pack_bgrx(data: &[u8], m: &Mode, offset: usize, pitch: i32) -> Result<Vec<u8>> {
    let width = m.w * 4;
    if offset >= data.len() || (pitch.unsigned_abs() as usize) < width {
        return Err("Invalid camera pitch".into());
    }
    if pitch as i64 == width as i64 {
        return Ok(data
            .get(offset..)
            .and_then(|tail| tail.get(..width * m.h))
            .ok_or("Truncated camera frame")?
            .to_vec());
    }
    let mut packed = Vec::with_capacity(width * m.h);
    for y in 0..m.h {
        let start = usize::try_from(offset as i64 + y as i64 * pitch as i64)?;
        let row = data
            .get(start..)
            .and_then(|d| d.get(..width))
            .ok_or("Truncated camera row")?;
        packed.extend_from_slice(row);
    }
    Ok(packed)
}

#[cfg(test)]
fn convert(data: &[u8], m: &Mode, offset: usize, pitch: i32) -> Result<Vec<u8>> {
    if offset >= data.len() || (pitch.unsigned_abs() as usize) < m.w * 4 {
        return Err("Invalid camera pitch".into());
    }
    let mut rgb = Vec::with_capacity(m.w * m.h * 3);
    for y in 0..m.h {
        let start = usize::try_from(offset as i64 + y as i64 * pitch as i64)?;
        let row = data
            .get(start..)
            .and_then(|d| d.get(..m.w * 4))
            .ok_or("Truncated camera row")?;
        for px in row.chunks_exact(4) {
            rgb.extend_from_slice(&[px[2], px[1], px[0]])
        }
    }
    Ok(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_beat_order_and_name() {
        let list = vec![
            (r"\\?\B".into(), "Cam".into()),
            (r"\\?\A".into(), "Cam".into()),
        ];
        assert_eq!(choose(&list, r"\\?\a", "Cam").unwrap(), 1);
        assert!(choose(&list, "", "Cam").is_err());
        assert!(choose(&list[..1], r"\\?\A", "Cam").is_err());
        assert_eq!(choose(&list[..1], "", "cam").unwrap(), 0);
    }
    #[test]
    fn native_bgrx_copies_only_visible_pixels() {
        let m = Mode {
            w: 1,
            h: 2,
            pitch: -8,
        };
        let d = [1, 2, 3, 99, 0, 0, 0, 0, 4, 5, 6, 123];
        assert_eq!(
            pack_bgrx(&d, &m, 8, -8).unwrap(),
            [4, 5, 6, 123, 1, 2, 3, 99]
        );
        assert_eq!(
            pack_bgrx(&d, &m, 0, 8).unwrap(),
            [1, 2, 3, 99, 4, 5, 6, 123]
        );
        assert_eq!(pack_bgrx(&d, &m, 0, 4).unwrap(), [1, 2, 3, 99, 0, 0, 0, 0]);
        assert!(pack_bgrx(&d[..11], &m, 0, 8).is_err());
    }
    #[test]
    fn bgrx_with_padding_and_inversion() {
        let m = Mode {
            w: 1,
            h: 2,
            pitch: -8,
        };
        let d = [1, 2, 3, 0, 0, 0, 0, 0, 4, 5, 6, 0];
        assert_eq!(convert(&d, &m, 8, -8).unwrap(), [6, 5, 4, 3, 2, 1]);
        assert_eq!(convert(&d, &m, 0, 8).unwrap(), [3, 2, 1, 6, 5, 4]);
        assert!(convert(&d[..11], &m, 0, 8).is_err());
        assert!(convert(&d, &m, 0, -8).is_err());
    }
}

#[cfg(test)]
#[test]
fn unknown_device_reports_terminal_stage_without_activation() {
    let p = Preview::open(String::new(), String::new());
    for _ in 0..80 {
        if p.is_finished() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(p.is_finished(), "{}", p.status());
    assert!(p.status().starts_with("Preview failed:"), "{}", p.status());
    let trace = std::fs::read_to_string(p.log_path()).unwrap();
    assert!(trace.contains("Preview failed:"));
    assert!(!trace.contains("Matched device; MF ActivateObject"));
}

fn find_camera(path: &str, name: &str) -> Result<IMFActivate> {
    let devices = enumerate_mf()?;
    let ids: Vec<_> = devices.iter().map(|(_, id)| id.clone()).collect();
    Ok(devices[choose(&ids, path, name)?].0.clone())
}
#[test]
#[ignore = "enumeration-only diagnostic"]
fn enumerate_camera_identities_no_activation() {
    let (tx, rx) = crate::controls::spawn();
    tx.send(crate::controls::Command::Scan).unwrap();
    let event = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
    let crate::controls::Event::Devices(ds) = event else {
        panic!("scan failed")
    };
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
    }
    let _com = Apartment;
    let _mf = Runtime;
    let ids: Vec<_> = enumerate_mf()
        .unwrap()
        .into_iter()
        .map(|(_, id)| id)
        .collect();
    let anker = ds
        .iter()
        .find(|d| d.name.contains("Anker"))
        .expect("connect the C200 before this optional test");
    let index = choose(&ids, &anker.id, &anker.name).unwrap();
    assert!(ids[index].1.contains("Anker"));
    assert_eq!(interface_key(&anker.id), interface_key(&ids[index].0));
}
#[test]
fn cross_api_interfaces_only_match_same_instance_and_reference() {
    const DS: &str = "65e8773d-8f56-11d0-a3b9-00a0c9223196";
    const MF: &str = "e5323777-f976-4f5b-9b55-b94699c46e44";
    let path = |port: &str, guid: &str| {
        format!(r"\\?\usb#vid_291a&pid_3369&mi_00#{port}#{{{guid}}}\global")
    };
    let ds = path("first", DS);
    let a = path("second", MF);
    let b = path("first", MF);
    let candidates = vec![(a.clone(), "C200".into()), (b.clone(), "C200".into())];
    assert_eq!(choose(&candidates, &ds, "C200").unwrap(), 1);
    assert!(choose(&candidates[..1], &ds, "C200").is_err());
    assert!(
        choose(
            &[(b.clone(), "C200".into()), (b, "Same device alias".into())],
            &ds,
            "C200"
        )
        .is_err()
    );
}
#[test]
#[ignore = "synthetic CPU-only MJPG decode benchmark"]
fn synthetic_mjpg_720p() {
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
    let (w, h) = (1280u32, 720u32);
    let pixels: Vec<_> = (0..h)
        .flat_map(|y| {
            (0..w).flat_map(move |x| {
                let v = (x.wrapping_mul(193) ^ y.wrapping_mul(389)) as u8;
                [
                    (x / 5) as u8 ^ (v % 16),
                    (y / 3) as u8 ^ (v % 32),
                    ((x + y) / 8) as u8,
                ]
            })
        })
        .collect();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode(&pixels, w, h, ExtendedColorType::Rgb8)
        .unwrap();
    let m = Mode {
        w: w as usize,
        h: h as usize,
        pitch: 0,
    };
    let mut elapsed = Vec::new();
    for i in 0..65 {
        let t = Instant::now();
        let rgb = decode_jpeg(&jpeg, &m).unwrap();
        std::hint::black_box(&rgb);
        if i >= 5 {
            elapsed.push(t.elapsed().as_secs_f64() * 1000.);
        }
    }
    elapsed.sort_by(f64::total_cmp);
    println!(
        "synthetic 720p JPEG {} bytes, JPEG->RGB p50 {:.2} ms / p95 {:.2} ms (60 iterations)",
        jpeg.len(),
        elapsed[29],
        elapsed[56]
    );
}

#[test]
#[ignore = "synthetic CPU-only old vs new full-resolution copy benchmark"]
fn synthetic_bgrx_1440p() {
    let m = Mode {
        w: 2560,
        h: 1440,
        pitch: -10240,
    };
    let bytes: Vec<_> = (0..m.w * m.h * 4).map(|i| ((i / 3847) ^ i) as u8).collect();
    let offset = (m.h - 1) * m.w * 4;
    let (mut old, mut new) = (Vec::new(), Vec::new());
    for turn in 0..66 {
        for replacement in [turn % 2 == 0, turn % 2 != 0] {
            let t = Instant::now();
            let rgb = if replacement {
                pack_bgrx(&bytes, &m, offset, m.pitch).unwrap()
            } else {
                convert(&bytes, &m, offset, m.pitch).unwrap()
            };
            std::hint::black_box(&rgb);
            if turn >= 6 {
                (if replacement { &mut new } else { &mut old })
                    .push(t.elapsed().as_secs_f64() * 1000.);
            }
        }
    }
    for (label, times) in [("old BGRX->RGB", &mut old), ("new packed BGRX", &mut new)] {
        times.sort_by(f64::total_cmp);
        println!(
            "{label}: 2560x1440 bottom-up p50 {:.2} ms p95 {:.2} ms",
            times[29], times[56]
        );
    }
}
