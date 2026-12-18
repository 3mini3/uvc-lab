#![windows_subsystem = "windows"]
mod capture_ui;
mod controls;
mod focus;
mod lens;
mod export;
mod gpu;
mod nv12;
mod preset;
mod preview;
mod record;
mod routine;
mod routine_app;
mod studio;
mod usb;
use controls::{Command, Control, Device, Event};
use eframe::egui::{self, Color32 as Color, RichText, Ui};
use preset::{Node, Preset, Workspace};
use preview::{CaptureMode, Frame, Nv12Meta, Preview, RecordingSource};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
const ORANGE: Color = Color::from_rgb(255, 147, 66);
const BG: Color = Color::from_rgb(32, 33, 35);
const DEMO: &str = "uvclab:demo";
fn label(p: &Path) -> String {
    p.file_name()
        .unwrap_or(p.as_os_str())
        .to_string_lossy()
        .into_owned()
}
fn title(ui: &mut Ui, s: &str) {
    ui.label(
        RichText::new(s)
            .strong()
            .size(11.)
            .color(Color::from_rgb(180, 186, 197)),
    );
}
fn demo_controls() -> Vec<Control> {
    [
        ("Exposure", -13, -1, -5, true),
        ("Focus", 0, 255, 100, true),
        ("Gain", 0, 100, 0, false),
        ("White balance", 2200, 7500, 4800, true),
        ("Brightness", -64, 64, 0, false),
        ("Contrast", 0, 100, 50, false),
        ("Saturation", 0, 100, 50, false),
    ]
    .into_iter()
    .map(|(s, min, max, value, can_auto)| Control {
        key: s.into(),
        label: s.into(),
        min,
        max,
        value,
        default: value,
        step: 1,
        auto: false,
        can_auto,
        can_manual: true,
    })
    .collect()
}
fn test_chart(cs: &[Control]) -> Frame {
    let (width, height) = (960, 540);
    let mut rgb = Vec::with_capacity(width * height * 3);
    let offset = cs[4].value + (cs[0].value + 5) * 15 + cs[2].value;
    for y in 0..height {
        for x in 0..width {
            let band = [
                [220, 220, 220],
                [224, 193, 61],
                [80, 191, 180],
                [67, 163, 97],
                [200, 94, 155],
                [220, 84, 66],
                [51, 109, 190],
                [39, 40, 41],
            ][x / 120];
            for c in band {
                let v = if y < 360 {
                    c
                } else if y < 450 {
                    (x * 255 / 960) as i32
                } else {
                    (((x / (x / 100 + 1) + y / 10) % 2) * 230) as i32
                };
                rgb.push((v + offset).clamp(0, 255) as u8)
            }
        }
    }
    Frame {
        width,
        height,
        rgb: rgb.into(),
        sequence: 0,
        captured: Instant::now(),
        timestamp_100ns: 0,
        bgrx: false,
        nv12: None,
        yuy2: None,
    }
}
fn percentiles(samples: &mut [f32]) -> (f32, f32) {
    samples.sort_unstable_by(f32::total_cmp);
    if samples.is_empty() {
        return (0., 0.);
    }
    let n = samples.len() - 1;
    (samples[n / 2], samples[(95 * n).div_ceil(100)])
}
struct Metrics {
    start: Instant,
    sequence: u64,
    frames: u64,
    ui_updates: u64,
    ages: Vec<f32>,
    uploads: Vec<f32>,
    line: String,
}
impl Default for Metrics {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            sequence: 0,
            frames: 0,
            ui_updates: 0,
            ages: Vec::with_capacity(240),
            uploads: Vec::with_capacity(240),
            line: String::new(),
        }
    }
}
impl Metrics {
    fn frame(&mut self, frame: &Frame, age: f32, upload: f32, renderer: &str, preview: &Preview) {
        if self.sequence == 0 {
            self.start = Instant::now();
            self.sequence = frame.sequence;
            self.ui_updates = 0;
            return;
        }
        self.frames += 1;
        if self.ages.len() < 512 {
            self.ages.push(age);
            self.uploads.push(upload);
        }
        let dt = self.start.elapsed().as_secs_f32();
        if dt < 2. {
            return;
        }
        let source = frame.sequence.saturating_sub(self.sequence);
        let (age50, age95) = percentiles(&mut self.ages);
        let (upload50, upload95) = percentiles(&mut self.uploads);
        let upload_mean = self.uploads.iter().sum::<f32>() / self.uploads.len().max(1) as f32;
        self.line = format!(
            "{} | Reader {:.1} fps | view {:.1} fps | UI {:.1} Hz | missed {} | frame age {age50:.1}/{age95:.1} ms | CPU texture avg {upload_mean:.1} ms (p50/p95 {upload50:.1}/{upload95:.1})",
            renderer,
            source as f32 / dt,
            self.frames as f32 / dt,
            self.ui_updates as f32 / dt,
            source.saturating_sub(self.frames)
        );
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(preview.log_path())
        {
            let _ = writeln!(
                f,
                "+{:.3}s {}x{} ({dt:.2}s window, p50/p95) {}",
                preview.elapsed().as_secs_f32(),
                frame.width,
                frame.height,
                self.line
            );
        }
        self.start = Instant::now();
        self.sequence = frame.sequence;
        self.frames = 0;
        self.ui_updates = 0;
        self.ages.clear();
        self.uploads.clear();
    }
}
struct Recording {
    writer: Arc<Mutex<record::Recorder>>,
    directory: PathBuf,
    source: RecordingSource,
    started: Instant,
    stopping: bool,
    close_after: bool,
}
fn source_label(source: &RecordingSource) -> String {
    let fmt = format!("{:?}", source.format);
    let dim = format!("{}x{}", source.width, source.height);
    let extra = if source.fps_num > 0 && source.fps_den > 0 {
        let fps = source.fps_num as f64 / source.fps_den as f64;
        let bytes_per_pixel = match source.format {
            record::Format::Yuy2 => Some(2.),
            record::Format::Nv12 | record::Format::Yv12 | record::Format::I420 => Some(1.5),
            record::Format::Mjpg => None,
        };
        if let Some(bpp) = bytes_per_pixel {
            let mb = source.width as f64 * source.height as f64 * bpp * fps / 1e6;
            format!(
                "{fps:.2} nominal fps; ~{mb:.1} MB/s, {:.1} GB/min if delivered at nominal rate",
                mb * 0.06
            )
        } else {
            format!("{fps:.2} nominal fps; variable size, original JPEG packets")
        }
    } else {
        "driver did not declare FPS".to_owned()
    };
    let output = if matches!(source.format, record::Format::Mjpg) {
        "MKV"
    } else {
        "raw YUV"
    };
    format!("{fmt} {dim} -> {output} | {extra}")
}
struct Lab {
    focus: focus::Focus,
    lens: Option<lens::Sweep>,
    lens_status: String,
    tx: Sender<Command>,
    rx: Receiver<Event>,
    devices: Vec<Device>,
    active: Option<Device>,
    usb_summary: String,
    usb_rx: Option<Receiver<String>>,
    recording: Option<Recording>,
    routines: routine_app::Panel,
    routine_live_allowed: bool,
    routine_record_result: Option<Result<(record::Report, record::TimedCapture), String>>,
    export_job: Option<export::Export>,
    smoke_export: bool,
    export_source: Option<PathBuf>,
    ffmpeg: Option<PathBuf>,
    auto_export: bool,
    pipeline: bool,
    photo_route: bool,
    controls: Vec<Control>,
    pending: Option<Preset>,
    control_requested: bool,
    status: String,
    preview: Option<Preview>,
    profile: CaptureMode,
    native_size: (usize, usize),
    nv12: nv12::Nv12,
    smoke_nv12: bool,
    ctx: egui::Context,
    metrics: Metrics,
    previous_preview: Option<String>,
    texture: Option<egui::TextureHandle>,
    frame: Option<std::sync::Arc<Frame>>,
    gpu: gpu::Gpu,
    gpu_enabled: bool,
    cpu_compare: bool,
    smoke_gpu: bool,
    start: Instant,
    first: u64,
    fps: f32,
    skipped: u64,
    roots: Vec<PathBuf>,
    root: PathBuf,
    workspace: Option<Workspace>,
    scans: Receiver<Workspace>,
    flat: bool,
    selected: Option<PathBuf>,
    write: Option<Receiver<String>>,
    smoke: bool,
    painted: usize,
    snapshot: Option<PathBuf>,
    snapshot_at: Instant,
    snapshot_requested: bool,
    layout: studio::Layout,
}
impl Lab {
    fn new(
        cc: &eframe::CreationContext<'_>,
        path: Option<PathBuf>,
        demo: bool,
        smoke: bool,
        smoke_gpu: bool,
        smoke_nv12: bool,
        smoke_yuy2: bool,
    ) -> Self {
        let ctx = &cc.egui_ctx;
        let mut fonts = egui::FontDefinitions::default();
        if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\YuGothM.ttc") {
            fonts
                .font_data
                .insert("JP".into(), egui::FontData::from_owned(bytes).into());
            for family in fonts.families.values_mut() {
                family.push("JP".into())
            }
            ctx.set_fonts(fonts)
        }
        let mut v = egui::Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = BG;
        v.extreme_bg_color = Color::from_gray(19);
        v.widgets.inactive.bg_fill = Color::from_gray(58);
        v.widgets.inactive.weak_bg_fill = Color::from_gray(48);
        v.widgets.hovered.weak_bg_fill = Color::from_gray(70);
        v.selection.bg_fill = Color::from_rgb(105, 59, 28);
        v.selection.stroke.color = ORANGE;
        v.widgets.active.bg_stroke.color = ORANGE;
        v.slider_trailing_fill = true;
        v.widgets.noninteractive.fg_stroke.color = Color::from_rgb(195, 200, 209);
        v.widgets.inactive.fg_stroke.color = Color::from_rgb(213, 217, 225);
        v.widgets.noninteractive.bg_stroke.color = Color::from_rgb(64, 67, 72);
        v.widgets.inactive.weak_bg_fill = Color::from_rgb(48, 51, 56);
        v.widgets.hovered.weak_bg_fill = Color::from_rgb(65, 69, 76);
        v.widgets.active.weak_bg_fill = Color::from_rgb(95, 59, 35);
        v.selection.bg_fill = Color::from_rgb(92, 54, 29);
        v.widgets.active.fg_stroke.color = ORANGE;
        v.widgets.noninteractive.bg_fill = Color::from_rgb(53, 56, 60);
        ctx.set_theme(egui::Theme::Dark);
        ctx.set_visuals_of(egui::Theme::Dark, v);
        ctx.style_mut(|s| {
            s.spacing.item_spacing = egui::vec2(6., 4.);
            s.spacing.button_padding = egui::vec2(7., 3.);
        });
        let (tx, rx) = controls::spawn();
        let root = path
            .as_ref()
            .and_then(|p| p.parent())
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_owned)
            .unwrap_or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("UVC Lab"));
        let mut app = Self {
            focus: focus::Focus::default(),
            lens: None,
            lens_status: String::new(),
            tx,
            rx,
            active: None,
            usb_summary: "USB: no camera".into(),
            usb_rx: None,
            recording: None,
            routines: routine_app::Panel::default(),
            routine_live_allowed: !demo && !smoke,
            routine_record_result: None,
            export_job: None,
            smoke_export: false,
            export_source: None,
            ffmpeg: None,
            auto_export: false,
            pipeline: true,
            photo_route: true,
            devices: vec![],
            controls: vec![],
            pending: None,
            control_requested: false,
            status: "Select a camera or open a preset.".into(),
            preview: None,
            profile: CaptureMode::Fast,
            native_size: (2560, 1440),
            nv12: nv12::Nv12::default(),
            smoke_nv12,
            ctx: ctx.clone(),
            metrics: Metrics::default(),
            previous_preview: None,
            texture: None,
            frame: None,
            gpu: gpu::Gpu::default(),
            gpu_enabled: cc.gl.is_some(),
            cpu_compare: false,
            smoke_gpu,
            start: Instant::now(),
            first: 0,
            fps: 0.,
            skipped: 0,
            roots: vec![],
            root: PathBuf::new(),
            workspace: None,
            scans: mpsc::channel().1,
            flat: false,
            selected: None,
            write: None,
            smoke,
            painted: 0,
            snapshot: None,
            snapshot_at: Instant::now(),
            snapshot_requested: false,
            layout: studio::Layout::default(),
        };
        app.scan(root);
        if !demo && !smoke && path.is_none() {
            app.send(Command::Scan)
        }
        if let Some(p) = path {
            app.open(p)
        } else if demo || smoke {
            app.select(None)
        }
        if app.smoke_gpu {
            // top-left red / bottom-left blue, X deliberately 0.
            let f = Frame {
                width: 2,
                height: 2,
                rgb: vec![0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0].into(),
                bgrx: true,
                nv12: None,
                yuy2: None,
                sequence: 0,
                captured: Instant::now(),
                timestamp_100ns: 0,
            };
            app.display(f);
        }
        if app.smoke_nv12 {
            let c = Nv12Meta {
                matrix: Some(1),
                range: Some(2),
                chroma: Some(1),
                primaries: None,
                transfer: None,
            };
            let mut rgb = vec![16u8; 32];
            rgb[16..].fill(235);
            rgb.extend([128u8; 16]);
            for y in 0..4 {
                rgb[y * 4 + 2..y * 4 + 4].fill(63);
            }
            for row in 0..2 {
                rgb[34 + 4 * row] = 102;
                rgb[35 + 4 * row] = 240;
            }
            if smoke_yuy2 {
                rgb = (0..8)
                    .flat_map(|y| {
                        if y < 4 {
                            [16, 128, 16, 128, 63, 102, 63, 240]
                        } else {
                            [235, 128, 235, 128, 235, 128, 235, 128]
                        }
                    })
                    .collect();
            }
            app.display(Frame {
                width: 4,
                height: 8,
                rgb: rgb.into(),
                bgrx: false,
                nv12: (!smoke_yuy2).then_some(c.clone()),
                yuy2: smoke_yuy2.then_some(c),
                sequence: 0,
                captured: Instant::now(),
                timestamp_100ns: 0,
            });
        }
        app
    }
    fn begin_recording(&mut self) {
        if self.routine_is_running() {
            return;
        }
        if self.lens.is_some() {
            self.status = "Cancel lens focus before recording.".into();
            return;
        }
        if self.recording.is_some() {
            return;
        }
        let Some(preview) = self.preview.as_ref() else { return; };
        let Some(source) = preview.recording_source().filter(|_| !preview.is_finished() && self.frame.is_some()) else {
            self.status = "No verified native camera stream. Select Fast MJPEG or one of the native modes first.".into();
            return;
        };
        let result = routine::recording_folder().and_then(|directory| self.start_native_recording(directory, source, None));
        self.status = match result {
            Ok(()) => "Recording native video; Stop to finalize the files.".into(),
            Err(e) => format!("Recording could not start: {e}"),
        };
    }
    fn start_native_recording(&mut self, directory: PathBuf, source: RecordingSource, duration: Option<Duration>) -> Result<(), String> {
        let preview = self.preview.as_ref().filter(|p| !p.is_finished()).ok_or("No live preview")?;
        if self.recording.is_some() { return Err("Recording already active".into()); }
        let writer = match duration {
            Some(duration) => record::Recorder::start_timed(directory.clone(), source, duration),
            None => record::Recorder::start(directory.clone(), source.format, source.width, source.height,
                source.fps_num, source.fps_den),
        }?;
        let writer = Arc::new(Mutex::new(writer));
        if !preview.attach_matching_recorder(source, writer.clone()) {
            writer.lock().unwrap().stop();
            return Err("Source ended before recording could arm".into());
        }
        self.recording = Some(Recording {
            writer,
            directory,
            source,
            started: Instant::now(),
            stopping: false,
            close_after: false,
        });
        Ok(())
    }
    fn stop_recording(&mut self, close_after: bool) {
        if let Some(r) = &mut self.recording {
            r.close_after |= close_after;
            if r.stopping {
                return;
            }
            if let Some(p) = &self.preview {
                p.attach_recorder(None);
            }
            r.writer.lock().unwrap().stop();
            r.stopping = true;
            self.status = "Finalizing recording...".into();
        }
    }
    fn poll_recording(&mut self, ctx: &egui::Context) {
        if self.recording.is_some()
            && self
                .preview
                .as_ref()
                .is_none_or(|p| p.is_finished() || p.recording_source().is_none())
        {
            self.stop_recording(false);
        }
        let result = self
            .recording
            .as_ref()
            .and_then(|r| {
                let mut writer = r.writer.lock().unwrap();
                let timing = writer.timed();
                writer.poll().map(|result| (result, timing))
            });
        if let Some((result, timing)) = result {
            let close = self.recording.take().is_some_and(|r| r.close_after);
            if let Some(p) = &self.preview {
                p.attach_recorder(None);
            }
            if let Some(timing) = timing {
                self.routine_record_result = Some(result.map(|r| {
                    self.export_source = Some(r.path.clone());
                    (r, timing)
                }));
                return;
            }
            match result {
                Ok(r) => {
                    self.status = format!(
                        "{}: {} | {} frames, {} dropped, {:.1} MB",
                        if r.dropped > 0 {
                            "SAVED WITH DROPS"
                        } else {
                            "Recording saved"
                        },
                        r.path.display(),
                        r.frames,
                        r.dropped,
                        r.bytes as f64 / 1e6
                    );
                    self.export_source = Some(r.path.clone());
                    if self.auto_export && r.frames > 0 && r.dropped == 0 && !close {
                        self.start_export(r.path.clone());
                    }
                    if close && r.dropped == 0 {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close)
                    }
                }
                Err(e) => self.status = format!("Recording failed or incomplete: {e}"),
            }
        }
    }
    fn start_export(&mut self, source: PathBuf) {
        if self.recording.is_some() || self.export_job.is_some() {
            return;
        }
        match export::Export::start(source.clone(), self.ffmpeg.clone()) {
            Ok(job) => {
                self.export_job = Some(job);
                self.export_source = Some(source);
                self.status =
                    "Exporting H.264 MP4 in background. Native file remains unchanged.".into();
            }
            Err(e) => self.status = format!("MP4 export could not start: {e}"),
        }
    }
    fn poll_export(&mut self) {
        if let Some(result) = self.export_job.as_mut().and_then(export::Export::poll) {
            self.export_job = None;
            self.status = match result {
                Ok(path) => format!("MP4 saved: {}", path.display()),
                Err(e) => format!("MP4 export failed: {e}"),
            };
        }
    }
    fn pipeline_ui(&mut self, ui: &mut Ui) {
        let live = self.preview.as_ref().filter(|p| !p.is_finished());
        let offline = !self.photo_route
            && self.export_source.is_some()
            && live.is_none()
            && (!self.is_demo() || self.export_job.is_some());
        let fx = self
            .frame
            .as_ref()
            .filter(|_| live.is_some() || self.is_demo());
        let observed = live
            .and_then(Preview::observed_input)
            .unwrap_or_else(|| "No negotiated format observed".into());
        let jpeg = live
            .and_then(Preview::recording_source)
            .is_some_and(|m| matches!(m.format, record::Format::Mjpg));
        let dimensions = fx.map_or("No frame received".into(), |f| {
            format!("{}x{}", f.width, f.height)
        });
        let format = fx.map(|f| {
            if f.nv12.is_some() {
                "NV12"
            } else if f.yuy2.is_some() {
                "YUY2"
            } else if f.bgrx {
                "RGB32 / BGRX"
            } else if jpeg {
                "MJPEG"
            } else {
                "RGB"
            }
        });
        let n = |value: &str, action| data_node(value, action);
        let hardware = if live.is_some() {
            vec![
                n("Sensor data (not acquired)", "ISP processing?"),
                n("ISP output (not observed)", "USB transfer"),
                n("USB payload (not measured)", "Receive"),
            ]
        } else {
            vec![n(
                if self.is_demo() {
                    "Synthetic fixture, no sensor"
                } else {
                    "No sensor stream"
                },
                "",
            )]
        };
        let driver = if live.is_some() {
            vec![
                n("UVC driver input (wire not measured)", "Expose via MF"),
                n(
                    &observed,
                    if format == Some("RGB32 / BGRX") {
                        "Color conversion"
                    } else {
                        "MF delivers"
                    },
                ),
                n(
                    &format!(
                        "{} | {dimensions}",
                        format.unwrap_or("Reader output unknown")
                    ),
                    "ReadSample",
                ),
            ]
        } else {
            vec![n("No live MF data", "")]
        };
        let mut app = vec![n(
            &format!("{} | {dimensions}", format.unwrap_or("No frame")),
            if self.photo_route {
                if jpeg {
                    "JPEG decode"
                } else {
                    if format == Some("RGB") {
                        "RGB copy"
                    } else {
                        "Unpack / RGB conversion"
                    }
                }
            } else {
                ""
            },
        )];
        let out;
        if self.photo_route {
            if self.experimental() {
                app[0].action = "";
                out = vec![n("PNG unavailable for this profile", "")];
            } else if fx.is_some() {
                app.push(n(
                    &format!("RGB8 pixels | {dimensions}"),
                    "PNG lossless encode",
                ));
                out = vec![n(&format!("PNG file | {dimensions}"), "")];
            } else {
                app[0].action = "";
                out = vec![n("No PNG yet", "")];
            }
        } else {
            match format {
                Some("MJPEG") => {
                    app[0].action = "Mux with timestamps";
                    out = vec![n("MKV file: original MJPEG packets + CSV", "")];
                }
                Some("NV12" | "YUY2") => {
                    app[0].action = "Pack rows / index PTS";
                    out = vec![n("Raw YUV file + timestamp CSV", "")];
                }
                _ => {
                    out = vec![n("No native video archive for this stream", "")];
                }
            }
        }
        let controls = self
            .controls
            .iter()
            .filter(|c| {
                (c.can_manual || c.can_auto)
                    && matches!(
                        c.key.as_str(),
                        "exposure" | "gain" | "white_balance" | "focus"
                    )
            })
            .map(|c| c.label.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if !offline {
            draw_route(
                ui,
                [hardware, driver, app, out],
                fx.is_some(),
                false,
                (!self.is_demo() && !controls.is_empty()).then_some(controls.as_str()),
            );
        }
        if !self.photo_route {
            egui::CollapsingHeader::new("MP4 export path")
                .default_open(offline)
                .show(ui, |ui| {
                    let archive = self
                        .export_source
                        .as_ref()
                        .and_then(|p| p.extension())
                        .and_then(|e| e.to_str())
                        .unwrap_or("MKV / raw + CSV");
                    draw_route(
                        ui,
                        [
                            vec![n("Camera not required", "")],
                            vec![n("Windows camera driver not required", "")],
                            vec![
                                n(
                                    &format!("Native archive ({archive})"),
                                    "Decode / convert if needed",
                                ),
                                n("Decoded video pixels (H.264 input)", "FFmpeg H.264 encode"),
                                n("H.264 elementary stream (4:2:0)", "MP4 mux"),
                            ],
                            vec![n("MP4 file: H.264 video, no audio", "")],
                        ],
                        false,
                        true,
                        None,
                    );
                    ui.small("Derived export re-encodes; the native archive is kept unchanged.");
                });
        }
        if self.photo_route {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            let idle = self.export_job.is_none() && self.recording.is_none();
            ui.add_enabled(
                idle,
                egui::Checkbox::new(&mut self.auto_export, "MP4 after clean stop"),
            );
            if ui
                .add_enabled(idle, egui::Button::new("Choose recording..."))
                .clicked()
                && let Some(file) = rfd::FileDialog::new()
                    .set_directory(routine::recording_folder().unwrap_or_else(|_| self.root.clone()))
                    .add_filter("Native archive", &["mkv", "yuv"])
                    .pick_file()
            {
                self.export_source = Some(file);
            }
            if ui
                .add_enabled(
                    idle && self.export_source.is_some(),
                    egui::Button::new("Export MP4"),
                )
                .clicked()
                && let Some(file) = self.export_source.clone()
            {
                self.start_export(file);
            }
            if ui
                .add_enabled(idle, egui::Button::new("Choose ffmpeg.exe..."))
                .clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("Executable", &["exe"])
                    .pick_file()
            {
                self.ffmpeg = Some(path);
            }
            if self.ffmpeg.is_some()
                && ui
                    .add_enabled(idle, egui::Button::new("Use PATH"))
                    .clicked()
            {
                self.ffmpeg = None;
            }
            if let Some(tool) = &self.ffmpeg {
                ui.small("Custom FFmpeg")
                    .on_hover_text(tool.display().to_string());
            } else {
                ui.small("FFmpeg: PATH");
            }
        });
        if let Some(path) = &self.export_source {
            ui.add(egui::Label::new(format!("Source: {}", label(path))).truncate())
                .on_hover_text(path.display().to_string());
        }
    }
    fn recording_ui(&mut self, ui: &mut Ui) {
        if let Some(r) = &self.recording {
            let (written, dropped) = {
                let writer = r.writer.lock().unwrap();
                (writer.written(), writer.dropped())
            };
            let notice = format!(
                "{}   {:.1}s   /   {} frames   /   {} dropped",
                if r.stopping { "FINALIZING" } else { "REC" },
                r.started.elapsed().as_secs_f32(),
                written,
                dropped
            );
            ui.colored_label(
                if dropped > 0 {
                    Color::LIGHT_RED
                } else {
                    ORANGE
                },
                notice,
            )
            .on_hover_text(format!(
                "{}\n{}",
                source_label(&r.source),
                r.directory.display()
            ));
            // Keep long workspace paths out of the live toolbar.
        }
    }
    fn close_controls(&mut self) {
        self.cancel_lens("Lens focus canceled; restoration requested");
        self.control_requested = false;
        self.controls.clear();
        self.send(Command::Close);
    }
    fn connect_controls(&mut self, solo: bool) {
        if solo && self.recording.is_some() {
            self.status = "Stop recording before switching sources.".into();
            return;
        }
        let Some(d) = self.active.as_ref() else {
            return;
        };
        if d.id == DEMO || self.control_requested {
            return;
        }
        let id = d.id.clone();
        if solo {
            self.previous_preview = self.preview.as_ref().map(|p| {
                format!(
                    "Last preview: {}\nLog: {}",
                    p.status(),
                    p.log_path().display()
                )
            });
            self.preview = None;
            self.focus.stop();
            self.frame = None;
            self.texture = None;
        }
        self.control_requested = true;
        self.status = "Opening DirectShow controls...".into();
        self.send(Command::Open(id));
    }
    fn send(&mut self, c: Command) {
        if self.lens.is_some() && matches!(c,Command::Set{..}|Command::Refresh){ return; }
        if self.tx.send(c).is_err() {
            self.status = "Control worker disconnected".into()
        }
    }
    fn scan(&mut self, root: PathBuf) {
        if self.root != root {
            self.layout.filter.clear();
        }
        if !self.roots.contains(&root) {
            self.roots.push(root.clone())
        }
        self.root = root.clone();
        self.workspace = None;
        let (tx, rx) = mpsc::channel();
        self.scans = rx;
        thread::spawn(move || {
            let _ = tx.send(Workspace::read(root));
        });
    }
    fn preview_for(&self, id: String, name: String) -> Preview {
        let ctx = self.ctx.clone();
        Preview::open_profile(id, name, self.profile, Some(self.native_size), move || {
            ctx.request_repaint()
        })
    }
    fn restart_preview(&mut self) {
        if self.routine_is_running() { return; }
        if self.recording.is_some() {
            self.status = "Stop recording before changing camera or profile.".into();
            return;
        }
        let Some(d) = self.active.clone() else { return };
        if d.id == DEMO {
            return;
        }
        self.close_controls();
        self.focus.stop();
        self.frame = None;
        self.texture = None;
        self.first = 0;
        self.fps = 0.;
        self.skipped = 0;
        drop(self.preview.take());
        self.preview = Some(self.preview_for(d.id, d.name));
        self.metrics = Metrics::default();
        self.status = "Preview only; DirectShow controls disconnected.".into();
    }
    fn select(&mut self, device: Option<Device>) {
        if self.routine_is_running() { return; }
        self.select_impl(device, None);
    }
    fn select_impl(&mut self, device: Option<Device>, strict: Option<&routine::Camera>) {
        if self.recording.is_some() {
            self.status = "Stop recording before changing cameras.".into();
            return;
        }
        self.close_controls();
        self.pending = None;
        self.usb_rx = None;
        self.usb_summary = "USB: no physical device".into();
        if let Some(d) = &device {
            let path = d.id.clone();
            let (tx, rx) = mpsc::channel();
            self.usb_rx = Some(rx);
            self.usb_summary = "USB: checking link".into();
            thread::spawn(move || {
                let _ = tx.send(usb::probe(&path));
            });
        }
        self.active = device;
        self.previous_preview = None;
        self.preview = None;
        self.focus.stop();
        self.frame = None;
        self.texture = None;
        self.controls.clear();
        self.first = 0;
        self.fps = 0.;
        self.skipped = 0;
        if let Some(d) = &self.active {
            let id = d.id.clone();
            self.preview = Some(if let Some(camera) = strict {
                let ctx = self.ctx.clone();
                self.profile = camera.format.capture();
                self.native_size = (camera.width as usize, camera.height as usize);
                Preview::open_exact(id, self.profile, self.native_size, (camera.fps, camera.fps_den),
                    move || ctx.request_repaint())
            } else {
                self.preview_for(id, d.name.clone())
            });
            self.metrics = Metrics::default();
            self.status = "Preview only; DirectShow controls disconnected.".into();
        } else {
            self.active = Some(Device {
                id: DEMO.into(),
                name: "Demo / Color bars".into(),
            });
            self.controls = demo_controls();
            self.status = "Synthetic color bars. No camera connected.".into();
            self.display(test_chart(&self.controls))
        }
    }
    fn display(&mut self, f: Frame) {
        if let Some(last) = &self.frame {
            self.skipped += f.sequence.saturating_sub(last.sequence + 1)
        } else {
            self.start = f.captured;
            self.first = f.sequence
        }
        let dt = f
            .captured
            .saturating_duration_since(self.start)
            .as_secs_f32();
        if dt >= 1. {
            self.fps = f.sequence.saturating_sub(self.first) as f32 / dt;
            self.first = f.sequence;
            self.start = f.captured
        }
        if self.is_demo() {
            self.texture = None
        }
        self.frame = Some(std::sync::Arc::new(f))
    }
    fn open(&mut self, p: PathBuf) {
        if self.routine_is_running() { return; }
        if self.recording.is_some() {
            self.status = "Stop recording before opening a camera preset.".into();
            return;
        }
        match routine::RoutinePreset::read_if_v2(&p) {
            Ok(Some(preset)) => {
                self.load_routine_preset(preset, p);
                return;
            }
            Ok(None) => {}
            Err(e) => {
                self.status = e;
                return;
            }
        }
        let preset = match Preset::load(&p) {
            Ok(v) => v,
            Err(e) => {
                self.status = e;
                return;
            }
        };
        self.selected = Some(p);
        if preset.camera == DEMO {
            self.select(None);
            self.apply(preset)
        } else if self.smoke {
            self.status = "Smoke mode accepts demo presets only".into()
        } else if self.active.as_ref().is_some_and(|d| d.id == preset.camera)
            && !self.controls.is_empty()
        {
            self.apply(preset)
        } else if let Some(d) = self.devices.iter().find(|d| d.id == preset.camera).cloned() {
            self.select(Some(d));
            self.pending = Some(preset)
        } else {
            self.pending = Some(preset);
            self.send(Command::Scan)
        }
    }
    fn apply(&mut self, p: Preset) {
        let Some(d) = &self.active else { return };
        if let Err(e) = p.validate(&d.id, &self.controls) {
            self.status = e;
            return;
        }
        self.status = format!("{} settings submitted • {}", p.controls.len(), p.name);
        let demo = d.id == DEMO;
        for (key, v) in p.controls {
            if demo {
                if let Some(c) = self.controls.iter_mut().find(|c| c.key == key) {
                    c.value = v.value;
                    c.auto = v.auto
                }
            } else {
                self.send(Command::Set {
                    key,
                    value: v.value,
                    auto: v.auto,
                })
            }
        }
        if demo {
            self.display(test_chart(&self.controls))
        }
    }
    fn experimental(&self) -> bool {
        !self.is_demo()
            && matches!(
                self.profile,
                CaptureMode::NativeNv12 | CaptureMode::NativeMjpg | CaptureMode::NativeYuy2
            )
    }
    fn use_gpu(&self, f: &Frame) -> bool {
        self.gpu_enabled && !self.cpu_compare && f.bgrx && self.gpu.failure().is_none()
    }
    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.usb_rx
            && let Ok(result) = rx.try_recv()
        {
            self.usb_summary = result;
            self.usb_rx = None;
        }
        if let Ok(w) = self.scans.try_recv() {
            self.workspace = Some(w)
        }
        if let Some(rx) = &self.write {
            if let Ok(s) = rx.try_recv() {
                self.status = s;
                self.write = None
            }
        }
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Devices(ds) => {
                    self.devices = ds;
                    if let Some(p) = self.pending.take() {
                        if let Some(d) = self.devices.iter().find(|d| d.id == p.camera).cloned() {
                            if !self.active.as_ref().is_some_and(|a| a.id == d.id) {
                                self.select(Some(d));
                            }
                            self.pending = Some(p)
                        } else {
                            self.status = format!(
                                "Device unavailable: {}. Reconnect and reopen preset.",
                                p.name
                            )
                        }
                    }
                }
                Event::Opened(id, cs) => {
                    if self.control_requested && self.active.as_ref().is_some_and(|d| d.id == id) {
                        self.controls = cs;
                        self.status = format!("{} supported controls", self.controls.len());
                        if self.pending.as_ref().is_some_and(|p| p.camera == id)
                            && let Some(p) = self.pending.take()
                        {
                            self.apply(p)
                        }
                    }
                }
                Event::Updated(c) => {
                    if self.control_requested && self.active.as_ref().is_some_and(|d| d.id != DEMO)
                    {
                        if let Some(t) = self.controls.iter_mut().find(|v| v.key == c.key) {
                            *t = c
                        }
                    }
                }
                Event::Error(e) => {
                    self.cancel_lens("Driver error; lens restoration requested");
                    if self.controls.is_empty() {
                        self.control_requested = false;
                    }
                    self.status = e;
                }
                Event::Closed => {}
            }
        }
        self.metrics.ui_updates += 1;
        let mut changed = false;
        if let Some(f) = self.preview.as_ref().and_then(Preview::take_frame) {
            self.display(f);
            changed = true;
        }
        if let Some(f) = &self.frame {
            let planes = f.nv12.is_some() || f.yuy2.is_some();
            let direct = self.use_gpu(f);
            if changed || (!planes && !direct && self.texture.is_none()) {
                let start = Instant::now();
                let cpu = if planes {
                    self.texture = None;
                    self.nv12.ms()
                } else if direct {
                    self.texture = None;
                    self.gpu.cpu_ms()
                } else {
                    let rgb = gpu::packed_rgb(f);
                    let im = egui::ColorImage::from_rgb([f.width, f.height], &rgb);
                    if let Some(tex) = &mut self.texture {
                        tex.set(im, egui::TextureOptions::LINEAR)
                    } else {
                        self.texture =
                            Some(ctx.load_texture("live", im, egui::TextureOptions::LINEAR))
                    }
                    start.elapsed().as_secs_f32() * 1e3
                };
                if changed && let Some(p) = &self.preview {
                    if f.sequence == 1 || self.metrics.sequence == 0 {
                        p.note_uploaded();
                    }
                    self.metrics.frame(
                        f,
                        start.saturating_duration_since(f.captured).as_secs_f32() * 1e3,
                        cpu,
                        if planes {
                            if f.yuy2.is_some() {
                                "YUY2 GL"
                            } else {
                                "NV12 GL"
                            }
                        } else if direct {
                            "BGRA direct"
                        } else {
                            "CPU texture"
                        },
                        p,
                    );
                }
            }
        }
        // New frames wake egui from the worker; this is only a fallback for status/timers and commands.
        ctx.request_repaint_after(Duration::from_millis(200));
    }
    fn is_demo(&self) -> bool {
        self.active.as_ref().is_some_and(|d| d.id == DEMO)
    }
    fn save(&mut self) {
        if self.routine_is_running() { return; }
        let Some(d) = &self.active else { return };
        let Some(mut file) = dialog(&self.root)
            .set_file_name("experiment.uvcpreset")
            .save_file()
        else {
            return;
        };
        if file.extension().is_none() {
            file.set_extension("uvcpreset");
            if file.exists() {
                self.status = "File exists. Select the full filename to replace.".into();
                return;
            }
        }
        match Preset::from_controls(&d.id, &d.name, &self.controls).save(&file) {
            Ok(()) => {
                self.status = format!("Saved {}", file.display());
                if !file.starts_with(&self.root) {
                    self.root = file.parent().unwrap().to_owned()
                }
                self.scan(self.root.clone());
                self.selected = Some(file)
            }
            Err(e) => self.status = e,
        }
    }
    fn capture(&mut self) {
        if self.routine_is_running() || self.experimental() {
            return;
        }
        let Some(f) = &self.frame else { return };
        let Some(file) = rfd::FileDialog::new()
            .set_directory(&self.root)
            .add_filter("PNG", &["png"])
            .set_file_name("frame.png")
            .save_file()
        else {
            return;
        };
        if !file
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
        {
            self.status = "Use .png extension".into();
            return;
        }
        let f = f.clone();
        let (tx, rx) = mpsc::channel();
        self.write = Some(rx);
        self.status = "Encoding PNG...".into();
        thread::spawn(move || {
            let _ = tx.send(
                image::save_buffer_with_format(
                    &file,
                    &gpu::packed_rgb(&f),
                    f.width as u32,
                    f.height as u32,
                    image::ColorType::Rgb8,
                    image::ImageFormat::Png,
                )
                .map_or_else(|e| e.to_string(), |_| format!("Saved {}", file.display())),
            );
        });
    }

    fn left(&mut self, ui: &mut Ui) {
        ui.add_space(5.);
        ui.horizontal(|ui| {
            title(ui, "WORKSPACES");
            if ui
                .button("+ Folder")
                .on_hover_text("Add a workspace directory")
                .clicked()
            {
                if let Some(dir) = rfd::FileDialog::new()
                    .set_directory(&self.root)
                    .pick_folder()
                {
                    self.scan(dir)
                }
            }
        });
        let mut chosen = None;
        egui::ScrollArea::vertical()
            .id_salt("roots")
            .max_height(ui.available_height() * 0.27)
            .show(ui, |ui| {
                for path in &self.roots {
                    if ui
                        .add(egui::Button::selectable(path == &self.root, label(path)).truncate())
                        .on_hover_text(path.display().to_string())
                        .clicked()
                    {
                        chosen = Some(path.clone())
                    }
                }
            });
        if let Some(path) = chosen {
            self.scan(path)
        }
        ui.add_space(3.);
        ui.separator();
        ui.horizontal(|ui| {
            title(ui, "PRESETS");
            if ui.small_button("Open").on_hover_text("Open preset (Ctrl+O)").clicked()
                && let Some(path) = dialog(&self.root).pick_file()
            {
                self.open(path);
            }
            if ui
                .add_enabled(!self.controls.is_empty(), egui::Button::new("Save as").small())
                .on_hover_text("Save preset (Ctrl+S)")
                .clicked()
            {
                self.save();
            }
            if studio::refresh_button(ui, "Scan the selected workspace again").clicked() {
                self.scan(self.root.clone())
            }
        });
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.flat, false, "Tree");
            ui.selectable_value(&mut self.flat, true, "Files");
            if let Some(w) = &self.workspace {
                ui.label(
                    RichText::new(format!(
                        "{} {}",
                        w.files.len(),
                        if w.files.len() == 1 { "file" } else { "files" }
                    ))
                    .size(11.)
                    .color(Color::from_gray(168)),
                )
                .on_hover_text(w.root.display().to_string());
            }
        });
        ui.horizontal(|ui| {
            let clear = !self.layout.filter.is_empty();
            ui.add(
                egui::TextEdit::singleline(&mut self.layout.filter)
                    .hint_text("Find preset...")
                    .desired_width((ui.available_width() - if clear { 38. } else { 4. }).max(80.)),
            );
            if clear && ui.small_button("Clear").clicked() {
                self.layout.filter.clear();
            }
        });
        let mut open = None;
        if let Some(w) = &self.workspace {
            if w.skipped > 0 {
                ui.colored_label(ORANGE, format!("{} entries skipped", w.skipped));
            }
            let term = self.layout.filter.trim().to_lowercase();
            egui::ScrollArea::both()
                .id_salt(("entries", self.flat, !term.is_empty()))
                .show(ui, |ui| {
                    if w.files.is_empty() {
                        ui.weak("No presets in this folder.");
                    } else if self.flat || !term.is_empty() {
                        let mut count = 0;
                        for file in &w.files {
                            if !term.is_empty()
                                && !file
                                    .strip_prefix(&w.root)
                                    .unwrap_or(file)
                                    .to_string_lossy()
                                    .to_lowercase()
                                    .contains(&term)
                            {
                                continue;
                            }
                            count += 1;
                            let name = format!(
                                "{}    {}",
                                label(file),
                                file.parent()
                                    .unwrap()
                                    .strip_prefix(&w.root)
                                    .unwrap_or(&w.root)
                                    .display()
                            );
                            file_row(ui, file, name, &mut self.selected, &mut open)
                        }
                        if count == 0 {
                            ui.weak("No matching presets.");
                        }
                    } else {
                        tree(ui, &w.tree, &mut self.selected, &mut open)
                    }
                });
        } else {
            ui.spinner();
        }
        if let Some(p) = open {
            self.open(p)
        }
    }
    fn lens_control(&self)->Option<Control> {
        if self.recording.is_some() || !self.control_requested || self.is_demo() || !self.preview.as_ref().is_some_and(|p| !p.is_finished()){return None;}
        self.controls.iter().find(|c|c.key=="focus"&&c.can_manual&&c.step>0&&i64::from(c.max)-i64::from(c.min)>=i64::from(c.step)).cloned()
    }
    fn cancel_lens(&mut self,note:&str){
        if let Some(s)=self.lens.take(){
            self.lens_status=if self.tx.send(s.restore()).is_ok(){note.into()}else{"Driver unavailable; lens not restored".into()};
        }
    }
    fn lens_tick(&mut self){
        let control=self.lens_control();
        let roi=self.focus.lens_roi();
        if let Some(s)=self.lens.as_mut(){
            match s.tick(control.as_ref(),roi,Instant::now()){
                lens::Progress::Wait=>{},
                lens::Progress::Move(c)=>{if self.tx.send(c).is_err(){self.cancel_lens("Driver unavailable");}},
                lens::Progress::Abort(note)=>self.cancel_lens(note),
                lens::Progress::Done(v)=>{self.lens=None;self.lens_status=format!("Lens held at {v} · manual");}
            }
        }
    }
    fn right(&mut self, ui: &mut Ui) {
        self.focus.ui(ui, !self.is_demo() && self.controls.iter().any(|c| c.key == "focus" && c.can_manual));
        let available=self.lens_control().zip(self.focus.stable_lens_roi());
        if self.lens.is_some(){
            if ui.button("Cancel lens focus").clicked(){self.cancel_lens("Lens focus canceled; restoration requested");}
        } else if ui.add_enabled(available.is_some(),egui::Button::new("Focus lens on target"))
            .on_disabled_hover_text("Requires a stable detected target, live preview, connected writable manual lens, and no recording").clicked()
            && let Some((c,r))=available && let Some((s,cmd))=lens::Sweep::start(c,r,Instant::now()){
            if self.tx.send(cmd).is_ok(){self.lens=Some(s);self.lens_status="Measuring target sharpness…".into();}
        }
        if !self.lens_status.is_empty(){ui.weak(&self.lens_status);}
        ui.add_space(5.);
        ui.horizontal(|ui| {
            title(ui, "CAMERA CONTROLS");
            if self.is_demo() {
                ui.label(RichText::new("SIM").size(10.).color(ORANGE));
                return;
            }
            if ui
                .add_enabled(
                    self.control_requested && !self.controls.is_empty(),
                    egui::Button::new("Read back"),
                )
                .on_disabled_hover_text("Connect UVC controls first.")
                .clicked()
            {
                self.send(Command::Refresh)
            }
        });
        if self.active.is_some() && !self.is_demo() {
            if ui
                .button(if self.preview.is_some() {
                    "Restart preview"
                } else {
                    "Start preview"
                })
                .clicked()
            {
                self.restart_preview();
            }
            if self.control_requested {
                if ui.button("Disconnect controls").clicked() {
                    self.close_controls();
                    self.status = "DirectShow controls disconnected.".into();
                }
            } else {
                let live =
                    self.frame.is_some() && self.preview.as_ref().is_some_and(|p| !p.is_finished());
                if ui
                    .add_enabled(live, egui::Button::new("Connect UVC controls"))
                    .on_disabled_hover_text("Available after the preview receives a frame.")
                    .clicked()
                {
                    self.connect_controls(false);
                }
                if self.preview.as_ref().is_none_or(|p| p.is_finished())
                    && ui.button("Controls only (diagnostic)").clicked()
                {
                    self.connect_controls(true);
                }
                if self.pending.is_some() {
                    ui.weak("Preset queued. Connect controls to apply it.");
                }
            }
        }
        if !self.controls.is_empty() {
            ui.label(
                RichText::new("Driver units  /  hover for ranges")
                    .size(11.)
                    .color(Color::from_gray(165)),
            );
        }
        ui.separator();
        if self.controls.is_empty() {
            ui.weak("No controls available.");
            return;
        }
        let demo = self.is_demo();
        let mut dirty = false;
        egui::ScrollArea::vertical()
            .id_salt("parameters")
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5., 1.);
                for c in &mut self.controls {
                    ui.push_id(&c.key, |ui| {
                        let mut edited = false;
                        let detail = format!(
                            "{}: {} to {}  /  step {}  /  default {}",
                            c.label, c.min, c.max, c.step, c.default
                        );
                        ui.horizontal(|ui| {
                            let changed = c.value != c.default;
                            let label_width =
                                ui.available_width() - if c.can_auto { 107. } else { 50. };
                            ui.allocate_ui_with_layout(
                                egui::vec2(label_width.max(60.), 18.),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(RichText::new(&c.label).color(
                                            if changed {
                                                ORANGE
                                            } else {
                                                Color::from_rgb(221, 225, 231)
                                            },
                                        ))
                                        .truncate(),
                                    )
                                    .on_hover_text(&detail);
                                },
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_enabled(
                                            c.can_manual && !c.auto && changed,
                                            egui::Button::new("Reset").small(),
                                        )
                                        .on_hover_text(format!("Restore {}", c.default))
                                        .on_disabled_hover_text(format!("Default: {}", c.default))
                                        .clicked()
                                    {
                                        c.value = c.default;
                                        edited = true;
                                    }
                                    if c.can_auto {
                                        edited |= ui
                                            .add_enabled(
                                                c.can_manual,
                                                egui::Checkbox::new(&mut c.auto, "Auto"),
                                            )
                                            .on_hover_text("Use automatic driver adjustment")
                                            .changed();
                                    }
                                },
                            );
                        });
                        ui.add_enabled_ui(!c.auto && c.can_manual, |ui| {
                            ui.spacing_mut().slider_width = (ui.available_width() - 59.).max(80.);
                            edited |= ui
                                .add(
                                    egui::Slider::new(&mut c.value, c.min..=c.max)
                                        .step_by(c.step.max(1) as f64),
                                )
                                .on_hover_text(&detail)
                                .changed();
                        });
                        if edited {
                            if !demo {
                                let _ = self.tx.send(Command::Set {
                                    key: c.key.clone(),
                                    value: c.value,
                                    auto: c.auto,
                                });
                            }
                            dirty = true;
                        }
                        ui.separator();
                    });
                }
            });
        if demo && dirty {
            self.display(test_chart(&self.controls))
        }
    }
}
fn file_row(
    ui: &mut Ui,
    path: &Path,
    name: String,
    selected: &mut Option<PathBuf>,
    open: &mut Option<PathBuf>,
) {
    ui.push_id(path, |ui| {
        let response = ui
            .selectable_label(selected.as_deref() == Some(path), name)
            .on_hover_text(format!("Double-click to apply\n{}", path.display()));
        if response.clicked() {
            *selected = Some(path.to_owned())
        }
        if response.double_clicked() {
            *open = Some(path.to_owned())
        }
    });
}
fn tree(ui: &mut Ui, nodes: &[Node], selected: &mut Option<PathBuf>, open: &mut Option<PathBuf>) {
    for node in nodes {
        if let Some(children) = &node.children {
            egui::CollapsingHeader::new(label(&node.path))
                .id_salt(&node.path)
                .show(ui, |ui| tree(ui, children, selected, open));
        } else {
            file_row(ui, &node.path, label(&node.path), selected, open)
        }
    }
}
fn dialog(root: &Path) -> rfd::FileDialog {
    rfd::FileDialog::new()
        .set_directory(root)
        .add_filter("UVC Lab preset", &["uvcpreset"])
}
impl Lab {
    fn interface(&mut self, ctx: &egui::Context) {
        self.command_bar(ctx);
        let width = ctx.screen_rect().width();
        egui::TopBottomPanel::bottom("status")
            .frame(
                egui::Frame::new()
                    .fill(Color::from_rgb(27, 28, 31))
                    .inner_margin(egui::Margin::symmetric(10, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    self.routine_status_button(ui);
                    ui.separator();
                    ui.label(RichText::new("STATUS").size(10.).strong().color(ORANGE));
                    ui.add(egui::Label::new(RichText::new(&self.status).size(12.)).truncate())
                        .on_hover_text(&self.status);
                });
            });
        self.workflow_dock(ctx);
        if self.layout.files(width) {
            egui::SidePanel::left("files")
                .default_width(202.)
                .width_range(185.0..=240.)
                .show(ctx, |ui| {
                    if self.routine_is_running() { ui.disable(); }
                    self.left(ui);
                });
        }
        if self.layout.controls() {
            egui::SidePanel::right("params")
                .default_width(242.)
                .width_range(220.0..=270.)
                .show(ctx, |ui| {
                    if self.routine_is_running() { ui.disable(); }
                    self.right(ui);
                });
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color::from_rgb(16, 17, 19))
                    .inner_margin(8),
            )
            .show(ctx, |ui| self.canvas(ui));
        self.diagnostics(ctx);
        self.routine_panel(ctx);
    }
}
impl eframe::App for Lab {
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Some(gl) = gl {
            self.gpu.release(gl);
            self.nv12.release(gl)
        }
    }
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll(ctx);
        self.focus.tick(ctx, self.frame.as_ref());
        self.lens_tick();
        if self.lens.is_some() && ctx.input(|i| i.viewport().close_requested()){
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.cancel_lens("Lens restoration requested; close again");
        }
        self.poll_recording(ctx);
        if self.routine_is_running() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.routine_cancel();
        }
        self.tick_routine(ctx);
        self.poll_export();
        if self.export_job.is_some() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.status = "MP4 export is still running; wait for finalization.".into();
        }
        if !self.routine_is_running() && self.recording.is_some() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.stop_recording(true);
        }
        if let Some(path) = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()))
        {
            if path.is_dir() {
                self.scan(path)
            } else {
                self.open(path)
            }
        }
        self.interface(ctx);
        // Snapshot the rendered application only. The fixture never opens a physical camera.
        if let Some(path) = &self.snapshot {
            self.painted += 1;
            if self.painted >= 4 && Instant::now() >= self.snapshot_at && !self.snapshot_requested {
                self.snapshot_requested = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            }
            if let Some(pixels) = ctx.input(|i| {
                i.events.iter().find_map(|e| {
                    if let egui::Event::Screenshot { image, .. } = e {
                        Some(image.clone())
                    } else {
                        None
                    }
                })
            }) {
                let data: Vec<u8> = pixels.pixels.iter().flat_map(|p| p.to_array()).collect();
                image::save_buffer_with_format(
                    path,
                    &data,
                    pixels.size[0] as u32,
                    pixels.size[1] as u32,
                    image::ColorType::Rgba8,
                    image::ImageFormat::Png,
                )
                .expect("Saving UI screenshot");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            assert!(
                Instant::now().saturating_duration_since(self.snapshot_at)
                    < Duration::from_secs(12),
                "No GUI screenshot was received"
            );
            ctx.request_repaint_after(Duration::from_millis(32));
        }
        if self.smoke_export && self.export_job.is_none() {
            assert!(self.status.starts_with("MP4 saved:"), "{}", self.status);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.smoke && !self.smoke_export {
            self.painted += 1;
            if self.painted == 2 {
                self.photo_route = false;
                ctx.request_repaint();
            }
            if self.painted >= 4 {
                assert!(self.is_demo() && self.controls.len() == 7);
                if self.smoke_nv12 {
                    assert!(self.nv12.verified(), "{:?}", self.nv12.error());
                } else if self.smoke_gpu {
                    assert!(self.gpu.painted(), "{:?}", self.gpu.failure());
                } else {
                    assert!(self.texture.is_some());
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close)
            }
        }
    }
}
fn format_tags(p: CaptureMode) -> &'static [&'static str] {
    match p {
        CaptureMode::NativeNv12 => &["NV12"],
        CaptureMode::NativeMjpg => &["MJPG", "MJPEG"],
        CaptureMode::NativeYuy2 => &["YUY2"],
        _ => &[],
    }
}
fn has_format(line: &str, p: CaptureMode) -> bool {
    let upper = line.to_ascii_uppercase();
    format_tags(p).iter().any(|tag| upper.contains(tag))
}
fn parse_mode_size(line: &str) -> Option<(usize, usize)> {
    for (i, ch) in line
        .char_indices()
        .filter(|(_, ch)| matches!(ch, 'x' | 'X' | '×'))
    {
        let lhs = line[..i].trim_end();
        let rhs = line[i + ch.len_utf8()..].trim_start();
        let a = lhs
            .rsplit(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or_default();
        let b = rhs
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or_default();
        if let (Ok(w), Ok(h)) = (a.parse(), b.parse())
            && w >= 16
            && h >= 16
        {
            return Some((w, h));
        }
    }
    None
}
#[test]
fn mode_dimensions_come_from_capability_label() {
    assert_eq!(
        parse_mode_size("NV12 2560x1440 @ 30/1 fps"),
        Some((2560, 1440))
    );
    assert_eq!(parse_mode_size("YUY2 1920 × 1080"), Some((1920, 1080)));
    assert_eq!(parse_mode_size("YUY2 unknown"), None);
}
fn describe_frame(f: &Frame, mjpeg: bool, gpu: bool) -> String {
    if let Some(meta) = f.nv12.as_ref().or(f.yuy2.as_ref()) {
        return format!(
            "{} → shader RGB preview only; raw archive unchanged. {}",
            if f.yuy2.is_some() { "YUY2" } else { "NV12" },
            nv12::description(meta, f.height)
        );
    }
    if mjpeg {
        return "MJPEG → RGB for display; original JPEG packets → MKV".into();
    }
    if f.bgrx {
        return format!(
            "MF RGB32/BGRX → {} display; RGB PNG. Not native video.",
            if gpu { "BGRA GPU" } else { "CPU RGB" }
        );
    }
    "RGB pixels → display".into()
}
fn photo_path(blocked: bool, fmt: Option<&str>) -> (&'static str, &'static str) {
    if blocked {
        return (
            "Native comparison: preview only",
            "Photo capture unavailable",
        );
    }
    match fmt {
        Some("MJPEG") => ("JPEG decode → RGB → lossless PNG encode", "PNG photo"),
        Some("RGB32 / BGRX") => ("BGRX unpack → RGB → lossless PNG encode", "PNG photo"),
        Some("RGB") => ("RGB → lossless PNG encode", "PNG photo"),
        _ => ("Waiting for supported still frame", "No photo yet"),
    }
}
fn video_path(fmt: Option<&str>) -> (&'static str, &'static str) {
    match fmt {
        Some("MJPEG") => (
            "Original JPEG packets → MKV mux. Preview decode is separate.",
            "Native MJPEG MKV + timestamp CSV",
        ),
        Some("NV12" | "YUY2") => (
            "Pack native active pixels; remove stride padding; no encode.",
            "Raw YUV + timestamp CSV",
        ),
        _ => (
            "No confirmed native packet source",
            "Native video unavailable",
        ),
    }
}
#[derive(Clone)]
struct DataNode {
    value: String,
    action: &'static str,
}
fn data_node(value: &str, action: &'static str) -> DataNode {
    DataNode {
        value: value.into(),
        action,
    }
}
fn action_label(action: &str) -> String {
    format!("[{action}]")
}
// Keep the measured format and geometry visible; rate details remain available on hover.
fn node_caption(value: &str) -> String {
    match value {
        "No native video archive for this stream" => "Native video\nunavailable".into(),
        "PNG unavailable for this profile" => "PNG disabled".into(),
        "MKV file: original MJPEG packets + CSV" => "MKV + CSV\nMJPEG".into(),
        "Raw YUV file + timestamp CSV" => "Raw YUV\n+ CSV".into(),
        "Decoded video pixels (H.264 input)" => "Decoded video\npixels".into(),
        "H.264 elementary stream (4:2:0)" => "H.264 stream\n4:2:0".into(),
        "MP4 file: H.264 video, no audio" => "MP4 / H.264\nNo audio".into(),
        "Windows camera driver not required" => "Driver bypass".into(),
        "Camera not required" => "No camera".into(),
        _ if value.contains(" | nominal ") => value
            .split(" | nominal ")
            .next()
            .unwrap_or(value)
            .replacen(' ', "\n", 1),
        _ => value
            .replace(" | ", "\n")
            .replace("RGB32 / BGRX", "RGB32/BGRX"),
    }
}

fn draw_route(
    ui: &mut Ui,
    domains: [Vec<DataNode>; 4],
    live: bool,
    offline: bool,
    controls: Option<&str>,
) -> f32 {
    let titles = ["CAMERA HW", "WINDOWS / MF", "UVC LAB", "OUTPUT"];
    let unknown = |node: &DataNode| {
        let v = node.value.to_ascii_lowercase();
        [
            "not acquired",
            "not observed",
            "not measured",
            "no live",
            "no sensor",
            "unknown",
            "no frame",
            "no negotiated",
        ]
        .iter()
        .any(|key| v.contains(key))
    };
    let dense = ui.available_width() < 1250.;
    let active_count = domains.iter().map(Vec::len).sum::<usize>();
    let compact = dense && active_count > 7;
    let mut ranges = [(0., 0.); 4];
    let mut layout: [Vec<(f32, f32)>; 4] = std::array::from_fn(|_| vec![]);
    let mut cursor = 0.;
    for (i, group) in domains.iter().enumerate() {
        let left = cursor;
        for (j, node) in group.iter().enumerate() {
            let w = if unknown(node) {
                if compact { 22. } else { 26. }
            } else if compact {
                76.
            } else {
                98.
            };
            layout[i].push((cursor + 4., w));
            cursor += w + 8.;
            if j + 1 < group.len() {
                cursor += if compact { 42. } else { 65. };
            }
        }
        cursor = cursor.max(left + if compact { 90. } else { 108. });
        ranges[i] = (left, cursor - left);
        if i < 3 {
            cursor += if group.last().is_some_and(|n| !n.action.is_empty()) {
                if compact { 47. } else { 76. }
            } else {
                8.
            };
        }
    }
    let total = cursor.max(10.);
    egui::ScrollArea::horizontal()
        .id_salt(if offline {
            "export_strip"
        } else {
            "live_strip"
        })
        .show(ui, |ui| {
            let (r, _) = ui.allocate_exact_size(
                egui::vec2(total, if controls.is_some() { 90. } else { 63. }),
                egui::Sense::hover(),
            );
            let p = ui.painter();
            let font = egui::FontId::proportional(11.);
            let mut nodes: [Vec<egui::Rect>; 4] = std::array::from_fn(|_| vec![]);
            for (i, group) in domains.iter().enumerate() {
                let region = egui::Rect::from_min_size(
                    r.min + egui::vec2(ranges[i].0, 0.),
                    egui::vec2(ranges[i].1, r.height()),
                );
                p.rect_filled(region, 4., Color::from_rgb(36, 38, 42));
                p.rect_stroke(
                    region,
                    4.,
                    egui::Stroke::new(1.0_f32, Color::from_gray(72)),
                    egui::StrokeKind::Inside,
                );
                p.text(
                    region.min + egui::vec2(6., 3.),
                    egui::Align2::LEFT_TOP,
                    titles[i],
                    egui::FontId::proportional(10.5),
                    if i == 2 {
                        ORANGE
                    } else {
                        Color::from_rgb(182, 189, 199)
                    },
                );
                for (j, node) in group.iter().enumerate() {
                    let (x, w) = layout[i][j];
                    let b = egui::Rect::from_min_size(
                        r.min
                            + egui::vec2(
                                if group.len() == 1 {
                                    ranges[i].0 + (ranges[i].1 - w) * 0.5
                                } else {
                                    x
                                },
                                19.,
                            ),
                        egui::vec2(w, 39.),
                    );
                    p.rect_filled(
                        b,
                        3.,
                        if unknown(node) {
                            Color::from_rgb(44, 46, 51)
                        } else {
                            Color::from_rgb(52, 55, 60)
                        },
                    );
                    if unknown(node) {
                        p.text(
                            b.center(),
                            egui::Align2::CENTER_CENTER,
                            "?",
                            egui::FontId::proportional(18.),
                            Color::LIGHT_GRAY,
                        );
                    } else {
                        let display = node_caption(&node.value);
                        let galley = p.layout(display, font.clone(), Color::WHITE, w - 8.);
                        let y = ((b.height() - galley.size().y) * 0.5).max(1.);
                        p.with_clip_rect(b.shrink(1.)).galley(
                            b.min + egui::vec2(4., y),
                            galley,
                            Color::WHITE,
                        );
                    }
                    ui.interact(b, ui.id().with((i, j)), egui::Sense::hover())
                        .on_hover_text(&node.value);
                    nodes[i].push(b);
                }
            }
            let stroke = egui::Stroke::new(1.0_f32, ORANGE);
            let edge = |a: egui::Rect, b: egui::Rect, action: &str| {
                if action.is_empty() {
                    return;
                }
                let start = a.right_center() + egui::vec2(0., 12.);
                let stop = b.left_center() + egui::vec2(0., 12.);
                p.line_segment([start, stop], stroke);
                for dy in [-3., 3.] {
                    p.line_segment([stop, stop + egui::vec2(-5., dy)], stroke);
                }
                let full = action_label(action);
                let caption = match action {
                    "ISP processing?" => "ISP?",
                    "USB transfer" => "USB",
                    "Receive" => "Receive",
                    "Expose via MF" => "MF",
                    "Color conversion" => "Color",
                    "MF delivers" => "Deliver",
                    "ReadSample" => "Read",
                    "JPEG decode" => "Decode",
                    "Unpack / RGB conversion" => "RGB",
                    "PNG lossless encode" => "PNG",
                    "Mux with timestamps" => "Mux",
                    "Pack rows / index PTS" => "Pack",
                    "Decode / convert if needed" => "Decode",
                    "FFmpeg H.264 encode" => "H.264",
                    "MP4 mux" => "Mux",
                    _ => action,
                };
                let hot = egui::Rect::from_min_max(
                    egui::pos2(start.x, start.y - 32.),
                    egui::pos2(stop.x, stop.y + 5.),
                );
                ui.interact(
                    hot,
                    ui.id().with(("edge", start.x.to_bits())),
                    egui::Sense::hover(),
                )
                .on_hover_text(&full);
                let label = p.layout(
                    if compact || action.len() > 18 {
                        action_label(caption)
                    } else {
                        full
                    },
                    font.clone(),
                    Color::LIGHT_GRAY,
                    (stop.x - start.x - 3.).max(20.),
                );
                let center = egui::pos2((start.x + stop.x) / 2., start.y - 5.);
                p.galley(
                    center - egui::vec2(label.size().x / 2., label.size().y),
                    label,
                    Color::LIGHT_GRAY,
                );
            };
            for (i, group) in domains.iter().enumerate() {
                if live && !offline || offline && i == 2 {
                    for (j, pair) in nodes[i].windows(2).enumerate() {
                        edge(pair[0], pair[1], group[j].action);
                    }
                }
                if i < 3
                    && (live && !offline || offline && i == 2)
                    && let (Some(a), Some(b), Some(n)) =
                        (nodes[i].last(), nodes[i + 1].first(), group.last())
                {
                    edge(*a, *b, n.action);
                }
            }
            if let Some(keys) = controls {
                let a = egui::Rect::from_min_size(
                    r.min + egui::vec2(ranges[1].0 + ranges[1].1 - 112., 63.),
                    egui::vec2(104., 22.),
                );
                let b = egui::Rect::from_min_size(
                    r.min + egui::vec2(ranges[2].0 + 4., 63.),
                    egui::vec2((ranges[2].1 - 8.).min(104.), 22.),
                );
                for (boxr, name) in [(a, "Windows UVC API"), (b, "App controls")] {
                    p.rect_filled(boxr, 3., Color::from_gray(57));
                    p.text(
                        boxr.center(),
                        egui::Align2::CENTER_CENTER,
                        name,
                        font.clone(),
                        Color::WHITE,
                    );
                    ui.interact(boxr, ui.id().with(name), egui::Sense::hover())
                        .on_hover_text(keys);
                }
                let y = a.center().y;
                let mut x = a.right() + 5.;
                while x < b.left() - 5. {
                    p.line_segment([egui::pos2(x, y), egui::pos2(x + 4., y)], stroke);
                    x += 8.;
                }
                p.arrow(
                    a.right_center() + egui::vec2(8., 0.),
                    egui::vec2(-8., 0.),
                    stroke,
                );
                p.arrow(
                    b.left_center() - egui::vec2(8., 0.),
                    egui::vec2(8., 0.),
                    stroke,
                );
            }
        });
    total
}
#[test]
fn compact_and_wide_graphs_keep_nine_data_nodes_and_output_in_view() {
    let ctx = egui::Context::default();
    for width in [940., 1100., 1269., 1320., 1920.] {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 550.),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.set_max_width(width - 20.);
                let domains = [
                    vec![
                        data_node("Sensor data (not acquired)", "ISP processing?"),
                        data_node("ISP output (not observed)", "USB transfer"),
                        data_node("USB payload (not measured)", "Receive"),
                    ],
                    vec![
                        data_node("UVC driver input (wire not measured)", "Expose via MF"),
                        data_node(
                            "MJPEG 3840x2160 | nominal 30000/1001 fps",
                            "Color conversion",
                        ),
                        data_node("RGB32 / BGRX | 3840x2160", "ReadSample"),
                    ],
                    vec![
                        data_node("RGB32 / BGRX | 3840x2160", "Unpack / RGB conversion"),
                        data_node("RGB8 pixels | 3840x2160", "PNG lossless encode"),
                    ],
                    vec![data_node("PNG file | 3840x2160", "")],
                ];
                let total = draw_route(ui, domains, true, false, Some("Exposure, Focus"));
                assert!(
                    total <= width - 20.,
                    "{total} exceeds route area at {width} points"
                );
            });
        });
    }
    assert_eq!(
        node_caption("MJPEG 3840x2160 | nominal 30000/1001 fps"),
        "MJPEG\n3840x2160"
    );
    assert_eq!(node_caption("PNG file | 3840x2160"), "PNG file\n3840x2160");
}
#[test]
fn photo_and_video_routes_differ_for_same_source() {
    assert!(photo_path(false, Some("MJPEG")).0.contains("lossless PNG"));
    assert!(video_path(Some("MJPEG")).0.contains("MKV mux"));
    assert!(photo_path(true, Some("NV12")).1.contains("unavailable"));
    assert!(video_path(Some("NV12")).1.contains("Raw YUV"));
}
fn mode_label(p: CaptureMode) -> &'static str {
    match p {
        CaptureMode::Fast => "Fast preview",
        CaptureMode::Detail => "Detail / native",
        CaptureMode::NativeNv12 => "Native NV12 (compare)",
        CaptureMode::NativeMjpg => "Native MJPEG (compare)",
        CaptureMode::NativeYuy2 => "Native YUY2 (compare)",
    }
}
fn main() -> eframe::Result {
    let mut path = None;
    let mut demo = false;
    let mut smoke = false;
    let mut smoke_gpu = false;
    let mut smoke_nv12 = false;
    let mut smoke_yuy2 = false;
    let mut narrow = false;
    let mut export_fixture = None;
    let mut snapshot = None;
    let mut video_view = false;
    let mut focus_view = false;
    let mut guides_view = false;
    let mut routine_view = false;
    let mut snapshot_delay = Duration::ZERO;

    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--demo" {
            demo = true
        } else if arg == "--ui-snapshot" {
            snapshot = Some(PathBuf::from(
                args.next()
                    .expect("--ui-snapshot requires an output PNG path"),
            ));
        } else if arg == "--ui-narrow" {
            narrow = true;
        } else if arg == "--ui-snapshot-delay" {
            snapshot_delay = Duration::from_millis(
                args.next()
                    .expect("--ui-snapshot-delay requires milliseconds")
                    .to_string_lossy()
                    .parse::<u64>()
                    .expect("snapshot delay")
                    .min(30_000),
            );
        } else if arg == "--ui-routine" {
            routine_view = true;
        } else if arg == "--ui-guides" {
            guides_view = true;
        } else if arg == "--ui-focus" {
            focus_view = true;
        } else if arg == "--ui-video" {
            video_view = true;
        } else if arg == "--smoke-export" {
            smoke = true;
            export_fixture = args.next().map(PathBuf::from);
        } else if arg == "--smoke-narrow" {
            smoke = true;
            narrow = true;
        } else if arg == "--smoke-yuy2" {
            smoke = true;
            smoke_nv12 = true;
            smoke_yuy2 = true;
        } else if arg == "--smoke-nv12" {
            smoke = true;
            smoke_nv12 = true;
        } else if arg == "--smoke-gpu" {
            smoke = true;
            smoke_gpu = true;
        } else if arg == "--smoke" {
            smoke = true
        } else if arg == "--preset" {
            path = args.next().map(PathBuf::from)
        } else {
            path = Some(PathBuf::from(arg))
        }
    }
    if let Some(target) = &snapshot {
        assert!(
            target
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("png"))
                && !target.exists(),
            "Use a new .png file for the UI screenshot."
        );
        assert!(
            !smoke && path.is_none(),
            "UI snapshots use the demo fixture only."
        );
        demo = true;
    }
    if let Some(p) = path.as_mut() {
        if p.is_relative() {
            *p = std::env::current_dir().unwrap_or_default().join(&*p)
        }
    }
    let icon = image::load_from_memory(include_bytes!("../assets/uvc-lab.png"))
        .expect("bundled UVC Lab icon")
        .into_rgba8();
    let (icon_width, icon_height) = icon.dimensions();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(if narrow { [940., 550.] } else { [1320., 820.] })
            .with_min_inner_size([940., 550.])
            .with_icon(egui::IconData {
                rgba: icon.into_raw(),
                width: icon_width,
                height: icon_height,
            }),
        ..Default::default()
    };
    eframe::run_native(
        "UVC Lab",
        options,
        Box::new(move |cc| {
            let mut app = Lab::new(cc, path, demo, smoke, smoke_gpu, smoke_nv12, smoke_yuy2);
            app.snapshot = snapshot;
            app.snapshot_at = Instant::now() + snapshot_delay;
            app.photo_route = !video_view;
            if video_view {
                app.layout.capture_mode = capture_ui::Mode::Video;
            }
            app.layout.focus = focus_view;
            app.layout.guides = guides_view;
            if routine_view { app.show_routine_editor(); }
            if let Some(fixture) = export_fixture {
                app.smoke_export = true;
                app.photo_route = false;
                app.start_export(fixture);
            }
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod app_tests {
    use super::*;
    #[test]
    fn fixture_validates_and_rejects_wrong_device_or_setting() {
        let mut p = Preset::load(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("presets/Demo/Color bars.uvcpreset"),
        )
        .unwrap();
        let controls = demo_controls();
        assert!(p.validate(DEMO, &controls).is_ok());
        assert!(p.validate("other", &controls).is_err());
        p.controls.get_mut("Brightness").unwrap().auto = true;
        assert!(p.validate(DEMO, &controls).is_err());
        p.controls.get_mut("Brightness").unwrap().auto = false;
        p.controls.get_mut("Exposure").unwrap().value = 10;
        assert!(p.validate(DEMO, &controls).is_err());
    }
    #[test]
    fn demo_does_not_need_hardware() {
        let mut controls = demo_controls();
        let before = test_chart(&controls);
        assert_eq!(before.rgb.len(), 960 * 540 * 3);
        controls[4].value = 20;
        assert_ne!(before.rgb[0], test_chart(&controls).rgb[0]);
    }
}

#[test]
fn stats_use_bounded_order_statistics() {
    let mut v = [5., 1., 2., 3., 4., 80.];
    assert_eq!(percentiles(&mut v), (3., 80.));
    assert_eq!(percentiles(&mut []), (0., 0.));
}

#[test]
#[ignore = "CPU conversion-only performance sample"]
fn compare_texture_prep_720p_and_1440p() {
    for (width, height) in [(1280, 720), (2560, 1440)] {
        let rgb = vec![127_u8; width * height * 3];
        let mut samples = Vec::new();
        for i in 0..28 {
            let tick = Instant::now();
            let pixels = egui::ColorImage::from_rgb([width, height], std::hint::black_box(&rgb));
            std::hint::black_box(&pixels);
            if i >= 4 {
                samples.push(tick.elapsed().as_secs_f32() * 1e3);
            }
        }
        let (p50, p95) = percentiles(&mut samples);
        println!(
            "{width}x{height}: CPU RGB to egui RGBA, 24 iterations after 4 warmups: p50 {p50:.3} ms p95 {p95:.3} ms"
        );
    }
}

#[test]
fn domain_labels_use_observed_layout_and_expose_missing_color_metadata() {
    let mut f = test_chart(&demo_controls());
    assert_eq!(describe_frame(&f, false, false), "RGB pixels → display");
    assert!(describe_frame(&f, true, false).contains("original JPEG packets"));
    f.bgrx = true;
    assert!(describe_frame(&f, false, true).contains("MF RGB32/BGRX"));
    f.yuy2 = Some(Nv12Meta {
        matrix: None,
        range: None,
        chroma: None,
        primaries: None,
        transfer: None,
    });
    let line = describe_frame(&f, false, false);
    assert!(
        line.contains("YUY2")
            && line.contains("estimated")
            && line.contains("raw archive unchanged")
    );
}
