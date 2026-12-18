//! Camera routine editor and runtime for the egui entry point.
use super::*;
use crate::routine::{Action, Camera, Fresh, Operation, PixelFormat, RoutinePreset, Script, Step};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::BufWriter,
};

#[derive(Default)]
pub(super) struct Panel {
    open: bool,
    yaml_tab: bool,
    yaml: String,
    script: Script,
    script_path: Option<PathBuf>,
    preset: Option<RoutinePreset>,
    preset_path: Option<PathBuf>,
    run: Option<Run>,
    result: String,
    outputs: Vec<PathBuf>,
}

enum ControlSetup {
    Open(Sender<Command>, Receiver<Event>),
    Readback(Sender<Command>, Receiver<Event>),
}
enum Phase {
    Scan {
        rx: Receiver<Event>,
        until: Instant,
    },
    Camera {
        until: Instant,
        control: Option<ControlSetup>,
        fresh: Option<Fresh>,
    },
    Next,
    Wait(Instant),
    Photo {
        until: Instant,
        fresh: Fresh,
    },
    PhotoWrite {
        until: Instant,
        rx: Receiver<Result<PathBuf, String>>,
    },
    Record {
        until: Instant,
        began: Instant,
        duration: Duration,
    },
    Finalize {
        began: Instant,
        problem: Option<String>,
    },
}
struct Run {
    preset: RoutinePreset,
    remainder: VecDeque<Operation>,
    device_list: Vec<Device>,
    current: String,
    phase: Phase,
    root: Option<PathBuf>,
    output: Option<PathBuf>,
    run_after: bool,
    stop: bool,
    step: usize,
    total: usize,
    detail: String,
    outputs: Vec<PathBuf>,
}
type RecordResult = Result<(record::Report, record::TimedCapture), String>;

// Keep camera I/O at the edge so the exact lifecycle can be exercised without hardware.
trait Host {
    fn devices_changed(&mut self, devices: Vec<Device>);
    fn open_camera(&mut self, device: Device, camera: &Camera);
    fn disconnect_camera(&mut self);
    fn source(&self) -> Result<Option<RecordingSource>, String>;
    fn frame(&self) -> Option<&Arc<Frame>>;
    fn write_photo(
        &mut self,
        frame: Arc<Frame>,
        target: PathBuf,
    ) -> Result<Receiver<Result<PathBuf, String>>, String>;
    fn start_record(
        &mut self,
        output: PathBuf,
        source: RecordingSource,
        duration: Duration,
    ) -> Result<(), String>;
    fn stop_record(&mut self);
    fn record_result(&mut self) -> Option<RecordResult>;
    fn record_timing(&self) -> Option<record::TimedCapture>;
}

impl Host for Lab {
    fn devices_changed(&mut self, devices: Vec<Device>) {
        self.devices = devices;
    }
    fn open_camera(&mut self, device: Device, camera: &Camera) {
        self.select_impl(Some(device), Some(camera));
    }
    fn disconnect_camera(&mut self) {
        self.preview = None;
        self.active = None;
        self.frame = None;
        self.texture = None;
    }
    fn source(&self) -> Result<Option<RecordingSource>, String> {
        let p = self.preview.as_ref().ok_or("Camera preview disconnected")?;
        if p.is_finished() {
            Err(p.status())
        } else {
            Ok(p.recording_source())
        }
    }
    fn frame(&self) -> Option<&Arc<Frame>> {
        self.frame.as_ref()
    }
    fn write_photo(
        &mut self,
        frame: Arc<Frame>,
        target: PathBuf,
    ) -> Result<Receiver<Result<PathBuf, String>>, String> {
        let (tx, rx) = mpsc::channel();
        let repaint = self.ctx.clone();
        thread::Builder::new()
            .name("routine-photo".into())
            .spawn(move || {
                let _ = tx.send(save_png(&frame, target));
                repaint.request_repaint();
            })
            .map_err(|e| e.to_string())?;
        Ok(rx)
    }
    fn start_record(
        &mut self,
        output: PathBuf,
        source: RecordingSource,
        duration: Duration,
    ) -> Result<(), String> {
        self.start_native_recording(output, source, Some(duration))
    }
    fn stop_record(&mut self) {
        self.stop_recording(false);
    }
    fn record_result(&mut self) -> Option<RecordResult> {
        self.routine_record_result.take()
    }
    fn record_timing(&self) -> Option<record::TimedCapture> {
        self.recording
            .as_ref()
            .and_then(|r| r.writer.lock().ok()?.timed())
    }
}
impl Run {
    fn new(
        preset: RoutinePreset,
        operations: Vec<Operation>,
        root: Option<PathBuf>,
        run_after: bool,
    ) -> Result<Self, String> {
        let (tx, rx) = controls::spawn();
        tx.send(Command::Scan).map_err(|e| e.to_string())?;
        Ok(Self::with_scan(
            preset,
            operations,
            root,
            run_after,
            rx,
            Instant::now(),
        ))
    }
    fn with_scan(
        preset: RoutinePreset,
        operations: Vec<Operation>,
        root: Option<PathBuf>,
        run_after: bool,
        rx: Receiver<Event>,
        now: Instant,
    ) -> Self {
        let total = operations.len();
        Self {
            current: preset.start_camera.clone(),
            preset,
            remainder: operations.into(),
            device_list: Vec::new(),
            phase: Phase::Scan {
                rx,
                until: now + routine::SWITCH_LIMIT,
            },
            root,
            output: None,
            run_after,
            stop: false,
            step: 0,
            total,
            detail: "Discovering camera bindings".into(),
            outputs: Vec::new(),
        }
    }
    fn switch(
        &mut self,
        app: &mut impl Host,
        alias: String,
        now: Instant,
    ) -> Result<Phase, String> {
        let spec = &self.preset.cameras[&alias];
        let device = exact_device(&self.device_list, spec, &alias)?;
        self.current = alias;
        self.detail = format!("Opening camera {} ({})", self.current, spec.summary());
        app.open_camera(device, spec);
        Ok(Phase::Camera {
            until: now + routine::SWITCH_LIMIT,
            control: None,
            fresh: spec.controls.is_empty().then_some(Fresh::new(0, now)),
        })
    }
    fn expected_source(&self, app: &impl Host) -> Result<RecordingSource, String> {
        let camera = &self.preset.cameras[&self.current];
        let source = app.source()?.ok_or("No verified native camera stream")?;
        if !camera.matches(source) {
            return Err(format!(
                "Camera {} no longer matches {}",
                self.current,
                camera.summary()
            ));
        }
        Ok(source)
    }
    fn output(&mut self) -> Result<PathBuf, String> {
        if self.output.is_none() {
            let base = self.root.as_ref().ok_or("Missing output folder")?;
            self.output = Some(routine::reserve_run(base)?);
        }
        Ok(self.output.as_ref().unwrap().clone())
    }
    fn check_record_result(
        &mut self,
        app: &mut impl Host,
        problem: Option<String>,
    ) -> Option<Result<(), String>> {
        let recorded = app.record_result()?;
        Some(match recorded {
            Ok((report, timing)) => {
                self.outputs.push(report.path.clone());
                if let Some(e) = problem {
                    Err(e)
                } else if self.stop {
                    Ok(())
                } else if report.dropped > 0 || !timing.boundary_seen || timing.irregular {
                    Err(format!(
                        "Recording incomplete or discontinuous: {:.3} s between frame starts, {} dropped. Native file was kept.",
                        timing.elapsed().as_secs_f64(),
                        report.dropped
                    ))
                } else {
                    self.detail = format!(
                        "Recording saved: {} frames, {:.3} s frame-start span",
                        report.frames,
                        timing.elapsed().as_secs_f64()
                    );
                    Ok(())
                }
            }
            Err(e) => Err(problem.map_or(e.clone(), |p| format!("{p}; native writer: {e}"))),
        })
    }
    fn advance(&mut self, app: &mut impl Host, now: Instant) -> Result<bool, String> {
        if self.stop {
            self.remainder.clear();
            match &self.phase {
                Phase::Record { .. } => {
                    app.stop_record();
                    self.phase = Phase::Finalize {
                        began: now,
                        problem: None,
                    };
                }
                Phase::PhotoWrite { .. } | Phase::Finalize { .. } => {}
                Phase::Camera { .. } => {
                    app.disconnect_camera();
                    return Ok(true);
                }
                _ => return Ok(true),
            }
        }
        let phase = std::mem::replace(&mut self.phase, Phase::Next);
        self.phase = match phase {
            Phase::Scan { rx, until } => match rx.try_recv() {
                Ok(Event::Devices(devices)) => {
                    exact_device(&devices, &self.preset.cameras[&self.current], &self.current)?;
                    for action in &self.remainder {
                        if let Action::Camera(alias) = &action.action {
                            exact_device(&devices, &self.preset.cameras[alias], alias)?;
                        }
                    }
                    app.devices_changed(devices.clone());
                    self.device_list = devices;
                    self.switch(app, self.current.clone(), now)?
                }
                Ok(Event::Error(e)) => return Err(e),
                Ok(_) => return Err("Unexpected result during camera discovery.".into()),
                Err(mpsc::TryRecvError::Empty) if now < until => Phase::Scan { rx, until },
                Err(_) => return Err("Camera discovery timed out.".into()),
            },
            Phase::Camera {
                until,
                mut control,
                mut fresh,
            } => {
                let camera = &self.preset.cameras[&self.current];
                let source = app
                    .source()
                    .map_err(|e| format!("Camera {}: {e}", self.current))?;
                if now >= until {
                    return Err(format!(
                        "Camera {} did not deliver a confirmed fresh frame at {}.",
                        self.current,
                        camera.summary()
                    ));
                }
                if let Some(source) = source
                    && !camera.matches(source)
                {
                    return Err(format!(
                        "Camera {} negotiated a different mode than {}.",
                        self.current,
                        camera.summary()
                    ));
                }
                let valid = source.is_some();
                if valid && !camera.controls.is_empty() && fresh.is_none() {
                    control = update_controls(
                        control,
                        camera,
                        app.frame().map_or(0, |f| f.sequence),
                        &mut fresh,
                    )?;
                }
                if valid
                    && fresh.is_some_and(|fresh| {
                        app.frame()
                            .is_some_and(|f| fresh.matches(f.sequence, f.captured))
                    })
                {
                    Phase::Next
                } else {
                    Phase::Camera {
                        until,
                        control,
                        fresh,
                    }
                }
            }
            Phase::Next => {
                if self.stop {
                    return Ok(true);
                }
                let Some(operation) = self.remainder.pop_front() else {
                    return Ok(true);
                };
                self.step += 1;
                let at = format!("Step {}", operation.location);
                match operation.action {
                    Action::Camera(name) => self.switch(app, name, now)?,
                    Action::Wait(duration) => {
                        self.expected_source(app)?;
                        self.detail = format!("{at}: waiting on {}", self.current);
                        Phase::Wait(now + duration)
                    }
                    Action::Photo => {
                        self.expected_source(app)?;
                        self.detail =
                            format!("{at}: acquiring a fresh frame from {}", self.current);
                        let seq = app.frame().map_or(0, |f| f.sequence);
                        Phase::Photo {
                            until: now + routine::SWITCH_LIMIT,
                            fresh: Fresh::new(seq, now),
                        }
                    }
                    Action::Record(duration) => {
                        let source = self.expected_source(app)?;
                        let output = self.output()?;
                        app.start_record(output, source, duration)?;
                        self.detail = format!("{at}: recording {}", self.current);
                        Phase::Record {
                            began: now,
                            until: now + duration + routine::SWITCH_LIMIT,
                            duration,
                        }
                    }
                }
            }
            Phase::Wait(end) => {
                self.expected_source(app)?;
                if now >= end {
                    Phase::Next
                } else {
                    Phase::Wait(end)
                }
            }
            Phase::Photo { until, fresh } => {
                self.expected_source(app)?;
                if now >= until {
                    return Err("Timed out waiting for a fresh photo frame.".into());
                }
                if let Some(frame) = app
                    .frame()
                    .filter(|f| fresh.matches(f.sequence, f.captured))
                    .cloned()
                {
                    let target = self
                        .output()?
                        .join(format!("photo-{:03}-{}.png", self.step, self.current));
                    self.detail = "Encoding and saving PNG".into();
                    let rx = app.write_photo(frame, target)?;
                    Phase::PhotoWrite {
                        until: now + routine::SAVE_LIMIT,
                        rx,
                    }
                } else {
                    Phase::Photo { until, fresh }
                }
            }
            Phase::PhotoWrite { until, rx } => match rx.try_recv() {
                Ok(r) => {
                    self.outputs.push(r?);
                    Phase::Next
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if now >= until {
                        self.stop = true;
                        self.detail =
                            "PNG write timed out; waiting for the file writer before stopping"
                                .into();
                    }
                    Phase::PhotoWrite { until, rx }
                }
                Err(_) => return Err("Photo writer stopped before saving.".into()),
            },
            Phase::Record {
                until,
                began,
                duration,
            } => {
                if let Some(result) = self.check_record_result(app, None) {
                    result?;
                    Phase::Next
                } else {
                    let timing = app.record_timing();
                    if timing.is_some_and(|t| t.boundary_seen) {
                        self.detail = "Finalizing native recording".into();
                        Phase::Finalize {
                            began: now,
                            problem: None,
                        }
                    } else if now >= until
                        || now.saturating_duration_since(
                            timing.and_then(|t| t.last_progress).unwrap_or(began),
                        ) >= Duration::from_secs(6)
                    {
                        app.stop_record();
                        self.detail =
                            "Recording stalled; finalizing the partial native file".into();
                        Phase::Finalize {
                            began: now,
                            problem: Some(
                                "Recording stalled before the requested duration.".into(),
                            ),
                        }
                    } else {
                        Phase::Record {
                            until,
                            began,
                            duration,
                        }
                    }
                }
            }
            Phase::Finalize { began, problem } => {
                if let Some(result) = self.check_record_result(app, problem.clone()) {
                    result?;
                    Phase::Next
                } else {
                    if now.saturating_duration_since(began) >= routine::SAVE_LIMIT {
                        self.detail =
                            "Native writer is still finalizing; no camera switch until it finishes"
                                .into();
                    }
                    Phase::Finalize { began, problem }
                }
            }
        };
        Ok(false)
    }
    fn progress(&self, app: &Lab) -> String {
        let mut message = format!("{}/{} · {}", self.step, self.total, self.detail);
        match self.phase {
            Phase::Wait(until) => {
                message.push_str(&format!(
                    " · {:.1} s left",
                    until
                        .saturating_duration_since(Instant::now())
                        .as_secs_f64()
                ));
            }
            Phase::Record { duration, .. } => {
                let elapsed = app
                    .recording
                    .as_ref()
                    .and_then(|r| r.writer.lock().ok()?.timed())
                    .map_or(Duration::ZERO, |t| t.elapsed());
                message.push_str(&format!(
                    " · {:.1}/{:.1} s",
                    elapsed.as_secs_f64(),
                    duration.as_secs_f64()
                ));
            }
            _ => {}
        }
        message
    }
}

fn exact_device(devices: &[Device], camera: &Camera, alias: &str) -> Result<Device, String> {
    let mut matched = devices
        .iter()
        .filter(|d| d.id.eq_ignore_ascii_case(&camera.device_id));
    let Some(device) = matched.next() else {
        return Err(format!(
            "Camera {alias} is not connected. No substitute selected."
        ));
    };
    if matched.next().is_some() {
        return Err(format!("Camera {alias} has an ambiguous hardware ID."));
    }
    Ok(device.clone())
}

fn update_controls(
    control: Option<ControlSetup>,
    camera: &Camera,
    sequence: u64,
    fresh: &mut Option<Fresh>,
) -> Result<Option<ControlSetup>, String> {
    // A separate event stream per camera avoids old control acknowledgments.
    Ok(match control {
        None => {
            let (tx, rx) = controls::spawn();
            tx.send(Command::Open(camera.device_id.clone()))
                .map_err(|e| e.to_string())?;
            Some(ControlSetup::Open(tx, rx))
        }
        Some(ControlSetup::Open(tx, rx)) => match rx.try_recv() {
            Ok(Event::Opened(id, controls)) if id.eq_ignore_ascii_case(&camera.device_id) => {
                let preset = Preset {
                    version: 1,
                    camera: id.clone(),
                    name: id.clone(),
                    controls: camera.controls.clone(),
                };
                preset.validate(&id, &controls)?;
                for (key, value) in &camera.controls {
                    tx.send(Command::Set {
                        key: key.clone(),
                        value: value.value,
                        auto: value.auto,
                    })
                    .map_err(|e| e.to_string())?;
                }
                tx.send(Command::Refresh).map_err(|e| e.to_string())?;
                Some(ControlSetup::Readback(tx, rx))
            }
            Ok(Event::Error(e)) => return Err(e),
            Ok(_) => return Err("Unexpected event while opening camera controls.".into()),
            Err(mpsc::TryRecvError::Empty) => Some(ControlSetup::Open(tx, rx)),
            Err(_) => return Err("Camera control worker ended.".into()),
        },
        Some(ControlSetup::Readback(tx, rx)) => {
            loop {
                match rx.try_recv() {
                    Ok(Event::Updated(_)) => {}
                    Ok(Event::Error(e)) => return Err(e),
                    Ok(Event::Opened(id, controls))
                        if id.eq_ignore_ascii_case(&camera.device_id) =>
                    {
                        for (key, value) in &camera.controls {
                            let matches =
                                controls.iter().find(|c| c.key == *key).is_some_and(|c| {
                                    c.auto == value.auto && (c.auto || c.value == value.value)
                                });
                            if !matches {
                                return Err(format!("Camera control readback mismatch: {key}"));
                            }
                        }
                        *fresh = Some(Fresh::new(sequence, Instant::now()));
                        break;
                    }
                    Ok(_) => return Err("Wrong camera control session during readback.".into()),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(_) => return Err("Camera control worker ended.".into()),
                }
            }
            fresh.is_none().then_some(ControlSetup::Readback(tx, rx))
        }
    })
}

fn save_png(frame: &Frame, target: PathBuf) -> Result<PathBuf, String> {
    use image::ImageEncoder;
    let partial = target.with_extension("png.partial");
    if target.try_exists().map_err(|e| e.to_string())? {
        return Err(format!("Refusing to overwrite {}", target.display()));
    }
    let file = fs::File::options()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|e| e.to_string())?;
    let mut buf = BufWriter::new(file);
    image::codecs::png::PngEncoder::new(&mut buf)
        .write_image(
            &nv12::photo_rgb(frame)?,
            frame.width as u32,
            frame.height as u32,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| e.to_string())?;
    buf.flush().map_err(|e| e.to_string())?;
    buf.get_ref().sync_all().map_err(|e| e.to_string())?;
    drop(buf);
    fs::rename(partial, &target).map_err(|e| e.to_string())?;
    Ok(target)
}

impl Lab {
    pub(super) fn show_routine_editor(&mut self) {
        self.routines.open = true;
    }
    pub(super) fn routine_is_running(&self) -> bool {
        self.routines.run.is_some()
    }
    pub(super) fn load_routine_preset(&mut self, preset: RoutinePreset, path: PathBuf) {
        let workflow = preset.routine_path(&path).and_then(|maybe| {
            maybe
                .map(|resolved| {
                    let yaml = routine::read_bounded(&resolved)?;
                    let script = Script::parse(&yaml)?;
                    script.plan(Some(&preset))?;
                    Ok((resolved, yaml, script))
                })
                .transpose()
        });
        match workflow {
            Ok(Some((path, yaml, script))) => {
                self.routines.script = script;
                self.routines.script_path = Some(path);
                self.routines.yaml = yaml;
            }
            Ok(None) => {
                self.routines.script = Script::default();
                self.routines.script_path = None;
                self.routines.yaml.clear();
                self.routines.yaml_tab = false;
            }
            Err(e) => {
                self.status = e;
                return;
            }
        }
        let autorun = preset.auto_start;
        self.routines.preset = Some(preset);
        self.routines.preset_path = Some(path.clone());
        self.selected = Some(path);
        self.routines.open = true;
        self.launch_routine(autorun);
    }
    fn launch_routine(&mut self, run_after: bool) {
        if self.routine_is_running() || self.recording.is_some() || self.lens.is_some() {
            self.status = "Finish the active capture or lens operation first.".into();
            return;
        }
        let result = (|| {
            if !self.routine_live_allowed {
                return Err("Routine camera operations are disabled in demo/smoke mode.".into());
            }
            let mut preset = self
                .routines
                .preset
                .clone()
                .ok_or("Configure camera bindings before running.")?;
            // Unsaved drafts can be run deliberately; only saved presets need a file link for autorun.
            preset.auto_start = false;
            preset.validate()?;
            let (root, ops) = if run_after {
                let script = if self.routines.yaml_tab {
                    Script::parse(&self.routines.yaml)?
                } else {
                    self.routines.script.clone()
                };
                let operations = script.plan(Some(&preset))?;
                let root = if let Some(path) = &preset.output_dir {
                    if path.is_absolute() {
                        path.clone()
                    } else {
                        self.routines
                            .preset_path
                            .as_deref()
                            .and_then(Path::parent)
                            .unwrap_or(&self.root)
                            .join(path)
                    }
                } else {
                    routine::recording_folder()?
                };
                (Some(root), operations)
            } else {
                (None, Vec::new())
            };
            Run::new(preset, ops, root, run_after)
        })();
        match result {
            Ok(run) => {
                self.routines.outputs.clear();
                self.routines.result.clear();
                self.routines.run = Some(run);
                self.routine_record_result = None;
                self.ctx.request_repaint();
            }
            Err(e) => {
                self.routines.result = e.clone();
                self.status = e;
            }
        }
    }
    pub(super) fn routine_cancel(&mut self) {
        if let Some(run) = self.routines.run.as_mut() {
            run.stop = true;
        }
    }
    pub(super) fn tick_routine(&mut self, ctx: &egui::Context) {
        let Some(mut run) = self.routines.run.take() else {
            return;
        };
        match run.advance(self, Instant::now()) {
            Ok(false) => {
                self.status = run.progress(self);
                self.routines.run = Some(run);
                ctx.request_repaint_after(Duration::from_millis(40));
                return;
            }
            Ok(true) => {
                self.status = if run.stop {
                    "Routine stopped."
                } else if !run.run_after {
                    "Preset camera is ready."
                } else {
                    "Routine complete."
                }
                .into();
            }
            Err(e) => {
                self.status = format!("Routine stopped: {e}");
                if self.preview.as_ref().is_some_and(Preview::is_finished) {
                    self.preview = None;
                    self.frame = None;
                    self.texture = None;
                }
            }
        }
        self.routines.result = self.status.clone();
        self.routines.outputs = run.outputs;
    }
    pub(super) fn routine_status_button(&mut self, ui: &mut Ui) {
        if ui
            .selectable_label(self.routines.open, "Routine")
            .on_hover_text("Edit or run a capture routine")
            .clicked()
        {
            self.routines.open = !self.routines.open;
        }
    }
    pub(super) fn routine_panel(&mut self, ctx: &egui::Context) {
        if !self.routines.open {
            return;
        }
        let mut is_open = true;
        egui::Window::new("Capture Routine")
            .open(&mut is_open)
            .default_width(540.)
            .default_height(485.)
            .resizable(true)
            .show(ctx, |ui| {
                if let Some(run) = self.routines.run.as_ref() {
                    ui.label(run.progress(self));
                    if ui
                        .add_enabled(!run.stop, egui::Button::new("Stop routine"))
                        .clicked()
                    {
                        self.routine_cancel();
                    }
                } else {
                    egui::ScrollArea::vertical().show(ui, |ui| self.edit_routine(ui));
                }
            });
        self.routines.open = is_open;
    }
    fn edit_routine(&mut self, ui: &mut Ui) {
        let mut run = false;
        let mut save_preset = false;
        let mut scan = false;
        {
            let panel = &mut self.routines;
            ui.horizontal(|ui| {
                if ui.button("Open YAML…").clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .set_directory(&self.root)
                        .add_filter("Routine YAML", &["yaml", "yml"])
                        .pick_file()
                {
                    match routine::read_bounded(&path).and_then(|s| Ok((Script::parse(&s)?, s))) {
                        Ok((script, yaml)) => {
                            panel.script = script;
                            panel.yaml = yaml;
                            panel.script_path = Some(path);
                            panel.result.clear();
                        }
                        Err(e) => panel.result = e,
                    }
                }
                if ui.button("Save YAML…").clicked() {
                    let text = if panel.yaml_tab {
                        Script::parse(&panel.yaml).map(|_| panel.yaml.clone())
                    } else {
                        panel.script.plan(None).and_then(|_| {
                            serde_yaml::to_string(&panel.script).map_err(|e| e.to_string())
                        })
                    };
                    match text {
                        Ok(text) => {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_directory(&self.root)
                                .add_filter("Routine YAML", &["yaml", "yml"])
                                .set_file_name("routine.yaml")
                                .save_file()
                            {
                                match write_doc(path, "yaml", &["yaml", "yml"], text) {
                                    Ok(path) => {
                                        panel.result = format!("Saved {}", path.display());
                                        panel.script_path = Some(path);
                                    }
                                    Err(e) => panel.result = e,
                                }
                            }
                        }
                        Err(e) => panel.result = e,
                    }
                }
                if ui.button("Run").clicked() {
                    run = true;
                }
            });
            if let Some(path) = &panel.script_path {
                ui.label(path.display().to_string());
            }
            ui.horizontal(|ui| {
                if ui.selectable_label(!panel.yaml_tab, "Steps").clicked() && panel.yaml_tab {
                    match Script::parse(&panel.yaml) {
                        Ok(script) => {
                            panel.script = script;
                            panel.yaml_tab = false;
                            panel.result.clear();
                        }
                        Err(e) => panel.result = e,
                    }
                }
                if ui.selectable_label(panel.yaml_tab, "YAML").clicked() && !panel.yaml_tab {
                    match serde_yaml::to_string(&panel.script) {
                        Ok(yaml) => {
                            panel.yaml = yaml;
                            panel.yaml_tab = true;
                        }
                        Err(e) => panel.result = e.to_string(),
                    }
                }
            });
            if panel.yaml_tab {
                let _ = ui.add(
                    egui::TextEdit::multiline(&mut panel.yaml)
                        .code_editor()
                        .desired_width(f32::INFINITY)
                        .desired_rows(12),
                );
            } else {
                step_list(ui, &mut panel.script.steps, 0, ("steps", 0));
            }
            ui.separator();
            ui.collapsing("Preset camera bindings", |ui| {
                let native = self.preview.as_ref().and_then(Preview::recording_source);
                edit_bindings(
                    ui,
                    panel,
                    &self.devices,
                    self.active.as_ref(),
                    native,
                    &mut scan,
                    &mut save_preset,
                );
            });
            if !panel.result.is_empty() {
                ui.label(&panel.result);
            }
            for path in &panel.outputs {
                ui.small(path.display().to_string());
            }
        }
        if scan {
            self.send(Command::Scan);
        }
        if save_preset {
            self.save_routine_preset();
        }
        if run {
            self.launch_routine(true);
        }
    }
    fn save_routine_preset(&mut self) {
        let Some(mut preset) = self.routines.preset.clone() else {
            return;
        };
        let Some(target) = dialog(&self.root)
            .set_file_name("routine.uvcpreset")
            .save_file()
        else {
            return;
        };
        let path = match self
            .routines
            .script_path
            .as_ref()
            .map(|path| {
                let base = target
                    .parent()
                    .ok_or_else(|| "Preset needs a containing folder".to_owned())?
                    .canonicalize()
                    .map_err(|e| e.to_string())?;
                let yaml = path.canonicalize().map_err(|e| e.to_string())?;
                yaml.strip_prefix(base)
                    .map(Path::to_owned)
                    .map_err(|_| "Save the YAML inside the preset folder first.".to_owned())
            })
            .transpose()
        {
            Ok(path) => path,
            Err(e) => {
                self.routines.result = e;
                return;
            }
        };
        preset.routine = path;
        let result = preset
            .validate()
            .and_then(|_| toml::to_string_pretty(&preset).map_err(|e| e.to_string()))
            .and_then(|text| write_doc(target, "uvcpreset", &["uvcpreset"], text));
        match result {
            Ok(path) => {
                self.routines.preset = Some(preset);
                self.routines.preset_path = Some(path.clone());
                self.selected = Some(path.clone());
                self.routines.result = format!("Saved {}", path.display());
                self.scan(self.root.clone());
            }
            Err(e) => self.routines.result = e,
        }
    }
}

fn write_doc(
    mut path: PathBuf,
    fallback: &str,
    allowed: &[&str],
    text: String,
) -> Result<PathBuf, String> {
    if text.len() as u64 > routine::MAX_BYTES {
        return Err("Document exceeds 64 KiB.".into());
    }
    if path.extension().is_none() {
        path.set_extension(fallback);
        if path.exists() {
            return Err("File exists; confirm overwrite by selecting its full name.".into());
        }
    }
    if !path
        .extension()
        .is_some_and(|ext| allowed.iter().any(|s| ext.eq_ignore_ascii_case(s)))
    {
        return Err(format!("Use one of: {}", allowed.join(", ")));
    }
    fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

fn edit_bindings(
    ui: &mut Ui,
    panel: &mut Panel,
    devices: &[Device],
    active: Option<&Device>,
    native: Option<RecordingSource>,
    scan: &mut bool,
    save_preset: &mut bool,
) {
    if panel.preset.is_none() && ui.button("New capture preset").clicked() {
        panel.preset = Some(RoutinePreset {
            version: 2,
            name: "Capture routine".into(),
            start_camera: "A".into(),
            routine: None,
            auto_start: false,
            output_dir: None,
            cameras: BTreeMap::from([("A".into(), Camera::default())]),
        });
        panel.preset_path = None;
    }
    if ui.button("Refresh camera list").clicked() {
        *scan = true;
    }
    if let Some(preset) = panel.preset.as_mut() {
        ui.horizontal(|ui| {
            ui.label("Name");
            ui.text_edit_singleline(&mut preset.name);
        });
        ui.horizontal(|ui| {
            ui.label("Start camera");
            egui::ComboBox::from_id_salt("start binding")
                .selected_text(&preset.start_camera)
                .show_ui(ui, |ui| {
                    for alias in preset.cameras.keys() {
                        ui.selectable_value(&mut preset.start_camera, alias.clone(), alias);
                    }
                });
            ui.checkbox(&mut preset.auto_start, "Run when preset is opened");
        });
        ui.horizontal(|ui| {
            ui.label("Output folder");
            let mut output = preset
                .output_dir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            if ui
                .add(egui::TextEdit::singleline(&mut output).hint_text("Videos/uvc-lab"))
                .changed()
            {
                preset.output_dir =
                    (!output.trim().is_empty()).then(|| PathBuf::from(output.trim()));
            }
        });
        let mut remove = None;
        for (alias, camera) in &mut preset.cameras {
            ui.push_id(alias, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(alias);
                    let name = devices
                        .iter()
                        .find(|d| d.id.eq_ignore_ascii_case(&camera.device_id))
                        .map(|d| d.name.as_str())
                        .unwrap_or(if camera.device_id.is_empty() {
                            "Select camera"
                        } else {
                            "Disconnected / saved device"
                        });
                    egui::ComboBox::from_id_salt("binding device")
                        .selected_text(name)
                        .show_ui(ui, |ui| {
                            for device in devices {
                                if ui
                                    .selectable_label(
                                        camera.device_id.eq_ignore_ascii_case(&device.id),
                                        &device.name,
                                    )
                                    .on_hover_text(&device.id)
                                    .clicked()
                                    && camera.device_id != device.id
                                {
                                    camera.device_id = device.id.clone();
                                    camera.controls.clear();
                                }
                            }
                        });
                    if alias != &preset.start_camera
                        && ui
                            .small_button("×")
                            .on_hover_text("Remove binding")
                            .clicked()
                    {
                        remove = Some(alias.clone());
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    egui::ComboBox::from_id_salt("binding mode")
                        .selected_text(camera.format.label())
                        .show_ui(ui, |ui| {
                            for format in PixelFormat::ALL {
                                ui.selectable_value(&mut camera.format, format, format.label());
                            }
                        });
                    ui.add(
                        egui::DragValue::new(&mut camera.width)
                            .range(2..=8192)
                            .speed(8),
                    );
                    ui.label("×");
                    ui.add(
                        egui::DragValue::new(&mut camera.height)
                            .range(2..=8192)
                            .speed(8),
                    );
                    ui.add(egui::DragValue::new(&mut camera.fps).range(1..=1_000_000));
                    ui.label("/");
                    ui.add(egui::DragValue::new(&mut camera.fps_den).range(1..=1_000_000));
                    ui.label("fps");
                });
                if let Some(src) = native.filter(|_| {
                    active.is_some_and(|d| d.id.eq_ignore_ascii_case(&camera.device_id))
                }) && ui.button("Use current native format").clicked()
                    && let Some(format) = PixelFormat::ALL
                        .into_iter()
                        .find(|f| f.native() == src.format)
                {
                    camera.format = format;
                    camera.width = src.width;
                    camera.height = src.height;
                    camera.fps = src.fps_num;
                    camera.fps_den = src.fps_den;
                }
            });
        }
        if let Some(alias) = remove {
            preset.cameras.remove(&alias);
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(preset.cameras.len() < 16, egui::Button::new("Add camera"))
                .clicked()
                && let Some(alias) = ('A'..='Z')
                    .map(|c| c.to_string())
                    .find(|s| !preset.cameras.contains_key(s))
            {
                preset.cameras.insert(alias, Camera::default());
            }
            if ui.button("Save capture preset…").clicked() {
                *save_preset = true;
            }
        });
        ui.small("Save the YAML alongside the preset (or in a subfolder) to link them.");
    }
}

fn step_list(ui: &mut Ui, steps: &mut Vec<Step>, depth: usize, salt: (&str, usize)) {
    ui.push_id(salt, |ui| {
        let mut change = None;
        let len = steps.len();
        for (idx, step) in steps.iter_mut().enumerate() {
            ui.push_id(idx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("{}.", idx + 1));
                    match step {
                        Step::Wait { seconds } => {
                            ui.label("Wait");
                            time_editor(ui, seconds, 0.0);
                        }
                        Step::Photo {} => {
                            ui.label("Take PNG photo");
                        }
                        Step::Camera { name } => {
                            ui.label("Switch to camera");
                            ui.add_sized([80., 20.], egui::TextEdit::singleline(name));
                        }
                        Step::Record { seconds } => {
                            ui.label("Record native video");
                            time_editor(ui, seconds, 0.1);
                        }
                        Step::Repeat { count, .. } => {
                            ui.label("Repeat");
                            ui.add(egui::DragValue::new(count).range(1..=100));
                            ui.label("times");
                        }
                    }
                    if ui
                        .add_enabled(idx > 0, egui::Button::new("↑").small())
                        .on_hover_text("Move up")
                        .clicked()
                    {
                        change = Some((idx, Some(idx - 1)));
                    }
                    if ui
                        .add_enabled(idx + 1 < len, egui::Button::new("↓").small())
                        .on_hover_text("Move down")
                        .clicked()
                    {
                        change = Some((idx, Some(idx + 1)));
                    }
                    if ui.small_button("×").on_hover_text("Remove step").clicked() {
                        change = Some((idx, None));
                    }
                });
                if let Step::Repeat { steps, .. } = step
                    && depth < 4
                {
                    ui.indent("repeat", |ui| {
                        step_list(ui, steps, depth + 1, ("repeat steps", idx))
                    });
                }
            });
        }
        if let Some((from, to)) = change {
            if let Some(to) = to {
                steps.swap(from, to);
            } else {
                steps.remove(from);
            }
        }
        ui.add_enabled_ui(steps.len() < 1000, |ui| {
            ui.menu_button("＋ Add step", |ui| {
                let mut types = vec![
                    ("Wait", Step::Wait { seconds: 5. }),
                    ("Take photo", Step::Photo {}),
                    ("Switch camera", Step::Camera { name: "A".into() }),
                    ("Record native video", Step::Record { seconds: 5. }),
                ];
                if depth < 4 {
                    types.push((
                        "Repeat",
                        Step::Repeat {
                            count: 2,
                            steps: vec![Step::Photo {}],
                        },
                    ));
                }
                for (label, step) in types {
                    if ui.button(label).clicked() {
                        steps.push(step);
                        ui.close();
                    }
                }
            });
        });
    });
}
fn time_editor(ui: &mut Ui, seconds: &mut f64, min: f64) {
    ui.add(
        egui::DragValue::new(seconds)
            .speed(0.1)
            .range(min..=600.)
            .fixed_decimals(1)
            .suffix(" s"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cannot_fall_back_to_same_name_or_ambiguous_usb_id() {
        let camera = Camera {
            device_id: "camera a".into(),
            ..Camera::default()
        };
        let other = Device {
            id: "camera b".into(),
            name: "Identical".into(),
        };
        let exact = Device {
            id: "CAMERA A".into(),
            name: "Identical".into(),
        };
        assert!(exact_device(std::slice::from_ref(&other), &camera, "A").is_err());
        assert_eq!(
            exact_device(&[other, exact.clone()], &camera, "A")
                .unwrap()
                .id,
            "CAMERA A"
        );
        assert!(exact_device(&[exact.clone(), exact], &camera, "A").is_err());
    }
    #[test]
    fn camera_profile_rejects_fallback_and_equates_rational_fps() {
        let camera = Camera::default();
        let mut source = RecordingSource {
            width: 1280,
            height: 720,
            fps_num: 60,
            fps_den: 2,
            format: record::Format::Mjpg,
        };
        assert!(camera.matches(source));
        source.fps_num = 59;
        assert!(!camera.matches(source));
        source.fps_num = 60;
        source.format = record::Format::Nv12;
        assert!(!camera.matches(source));
        source.format = record::Format::Mjpg;
        source.width = 1920;
        assert!(!camera.matches(source));
    }
}

#[cfg(test)]
mod fake_device_tests {
    use super::*;
    #[derive(Default)]
    struct Fake {
        active: Option<(String, RecordingSource)>,
        frame: Option<Arc<Frame>>,
        writer: Option<record::Recorder>,
        release_record: bool,
        trace: Vec<String>,
    }
    impl Fake {
        fn sample(&mut self, sequence: u64, captured: Instant) {
            self.frame = Some(Arc::new(Frame {
                width: 2,
                height: 2,
                rgb: vec![60; 12].into(),
                bgrx: false,
                nv12: None,
                yuy2: None,
                sequence,
                captured,
                timestamp_100ns: sequence as i64,
            }));
        }
        fn feed_record(&mut self) {
            let writer = self.writer.as_mut().unwrap();
            // Ten samples/second; 50 samples belong in the requested five-second window.
            for i in 0..=50 {
                writer
                    .push(i, i as i64 * 1_000_000, false, vec![0; 8].into())
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while writer.written() < (i + 1).min(50) {
                    assert!(Instant::now() < deadline, "fake writer missed its deadline");
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }
    impl Host for Fake {
        fn devices_changed(&mut self, _: Vec<Device>) {}
        fn open_camera(&mut self, device: Device, camera: &Camera) {
            self.trace.push(format!("open {}", device.id));
            self.active = Some((
                device.id,
                RecordingSource {
                    format: camera.format.native(),
                    width: camera.width,
                    height: camera.height,
                    fps_num: camera.fps,
                    fps_den: camera.fps_den,
                },
            ));
            self.frame = None;
        }
        fn disconnect_camera(&mut self) {
            self.trace.push("disconnect".into());
            self.active = None;
            self.frame = None;
        }
        fn source(&self) -> Result<Option<RecordingSource>, String> {
            Ok(self.active.as_ref().map(|v| v.1))
        }
        fn frame(&self) -> Option<&Arc<Frame>> {
            self.frame.as_ref()
        }
        fn write_photo(
            &mut self,
            frame: Arc<Frame>,
            target: PathBuf,
        ) -> Result<Receiver<Result<PathBuf, String>>, String> {
            self.trace.push(format!(
                "photo {} #{}",
                self.active.as_ref().unwrap().0,
                frame.sequence
            ));
            let (tx, rx) = mpsc::channel();
            tx.send(save_png(&frame, target)).unwrap();
            Ok(rx)
        }
        fn start_record(
            &mut self,
            output: PathBuf,
            source: RecordingSource,
            duration: Duration,
        ) -> Result<(), String> {
            self.trace.push(format!(
                "record {} {}",
                self.active.as_ref().unwrap().0,
                duration.as_secs()
            ));
            self.writer = Some(record::Recorder::start_timed(output, source, duration)?);
            Ok(())
        }
        fn stop_record(&mut self) {
            self.trace.push("stop".into());
            if let Some(writer) = self.writer.as_mut() {
                writer.stop();
            }
        }
        fn record_result(&mut self) -> Option<RecordResult> {
            if !self.release_record {
                return None;
            }
            let writer = self.writer.as_mut()?;
            let timing = writer.timed().unwrap();
            let result = writer.poll()?;
            self.writer = None;
            self.trace.push("finalized".into());
            Some(result.map(|report| (report, timing)))
        }
        fn record_timing(&self) -> Option<record::TimedCapture> {
            self.writer.as_ref().and_then(|r| r.timed())
        }
    }
    #[test]
    fn fake_two_camera_flow_accepts_new_frames_and_waits_for_native_finalization() {
        let five = Duration::from_secs(5);
        let preset = RoutinePreset {
            version: 2,
            name: "Fake A/B".into(),
            start_camera: "A".into(),
            auto_start: false,
            routine: None,
            output_dir: None,
            cameras: ["A", "B"]
                .into_iter()
                .map(|id| {
                    (
                        id.to_string(),
                        Camera {
                            device_id: id.into(),
                            format: PixelFormat::Yuy2,
                            width: 2,
                            height: 2,
                            fps: 10,
                            ..Camera::default()
                        },
                    )
                })
                .collect(),
        };
        let ops = [
            Action::Wait(five),
            Action::Photo,
            Action::Camera("B".into()),
            Action::Record(five),
            Action::Camera("A".into()),
            Action::Photo,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, action)| Operation {
            action,
            location: (i + 1).to_string(),
        })
        .collect();
        let root = std::env::temp_dir().join(format!(
            "uvc-fake-routine-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let start = Instant::now();
        let (tx, rx) = mpsc::channel();
        tx.send(Event::Devices(
            ["A", "B"]
                .into_iter()
                .map(|id| Device {
                    id: id.into(),
                    name: "Fake".into(),
                })
                .collect(),
        ))
        .unwrap();
        let mut run = Run::with_scan(preset, ops, Some(root.clone()), true, rx, start);
        let mut fake = Fake::default();
        let tick = |r: &mut Run, f: &mut Fake, dt| {
            r.advance(f, start + Duration::from_millis(dt)).unwrap()
        };
        assert!(!tick(&mut run, &mut fake, 0)); // open A
        fake.sample(1, start + Duration::from_millis(1));
        assert!(!tick(&mut run, &mut fake, 1)); // first A frame is ready
        assert!(!tick(&mut run, &mut fake, 2)); // begin wait
        assert!(!tick(&mut run, &mut fake, 5001)); // wait is not yet over
        assert!(!tick(&mut run, &mut fake, 5002));
        assert!(!tick(&mut run, &mut fake, 5003)); // photo requested
        assert!(!tick(&mut run, &mut fake, 5004)); // old frame can never be saved
        assert_eq!(fake.trace, ["open A"]);
        fake.sample(2, start + Duration::from_millis(5005));
        for i in 5005..=5007 {
            assert!(!tick(&mut run, &mut fake, i));
        }
        assert_eq!(fake.trace, ["open A", "photo A #2", "open B"]);
        fake.sample(1, start + Duration::from_millis(5008));
        assert!(!tick(&mut run, &mut fake, 5008));
        assert!(!tick(&mut run, &mut fake, 5009));
        fake.feed_record();
        assert!(!tick(&mut run, &mut fake, 5010));
        assert!(!tick(&mut run, &mut fake, 5011));
        assert_eq!(fake.trace, ["open A", "photo A #2", "open B", "record B 5"]);
        fake.release_record = true;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fake.trace.iter().any(|x| x == "finalized") {
            assert!(Instant::now() < deadline);
            assert!(!tick(&mut run, &mut fake, 5012));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!tick(&mut run, &mut fake, 5013)); // reopen A
        fake.sample(1, start + Duration::from_millis(5012)); // stale pre-switch receive time
        assert!(!tick(&mut run, &mut fake, 5014));
        fake.sample(2, start + Duration::from_millis(5015));
        assert!(!tick(&mut run, &mut fake, 5015));
        assert!(!tick(&mut run, &mut fake, 5016)); // photo requested
        fake.sample(3, start + Duration::from_millis(5017));
        assert!(!tick(&mut run, &mut fake, 5017));
        assert!(!tick(&mut run, &mut fake, 5018));
        assert!(tick(&mut run, &mut fake, 5019));
        assert_eq!(
            fake.trace,
            [
                "open A",
                "photo A #2",
                "open B",
                "record B 5",
                "finalized",
                "open A",
                "photo A #3"
            ]
        );
        assert_eq!(run.outputs.len(), 3);
        assert!(run.outputs.iter().all(|p| p.is_file()));
        fs::remove_dir_all(root).unwrap();
    }
}
