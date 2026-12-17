//! Display-only object focus. A zero-capacity rendezvous prevents old frames queuing.
use super::{Frame, ORANGE};
use eframe::egui::*;
use std::sync::Arc;
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, SyncSender},
    time::{Duration, Instant},
};
const WORKER: &str = include_str!("focus_worker.py");
const MODES: [(&str, &str); 3] = [
    ("YOLOE · Text", "yoloe"),
    ("YOLO · Class ID", "yolo"),
    ("XYXY · Class ID", "xyxy"),
];
enum ResultFrame {
    Status(String),
    Box([f32; 6], Vec<u8>, String, Instant),
}
struct Worker {
    frames: SyncSender<Arc<Frame>>,
    results: Receiver<ResultFrame>,
}
pub struct Focus {
    worker: Option<Worker>,
    model: PathBuf,
    encoder: PathBuf,
    cuda: bool,
    gpu_python: PathBuf,
    mode: usize,
    prompt: String,
    class: String,
    status: String,
    previous: Option<crate::lens::Roi>,
    roi: Option<([f32; 6], TextureHandle, Instant)>,
    last: Option<Instant>,
    zoom: bool,
}
impl Default for Focus {
    fn default() -> Self {
        let base = std::env::var_os("UVC_SORTING_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default())
                    .join("research/Sorting-System")
            });
        Self {
            worker: None,
            model: base.join("apps/annotator/assets/models/yoloe-26s-seg-text.onnx"),
            encoder: base.join("servers/text_encoder"),
            cuda: false,
            gpu_python: std::env::var_os("UVC_GPU_PYTHON")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default())
                        .join("develop/uvc-lab-gpu-runtime/Scripts/python.exe")
                }),
            mode: 0,
            prompt: "the red part of strawberries".into(),
            class: "0".into(),
            status: String::new(),
            previous: None,
            roi: None,
            last: None,
            zoom: true,
        }
    }
}
fn launch(
    model: PathBuf,
    dir: PathBuf,
    mode: usize,
    target: String,
    gpu: Option<PathBuf>,
) -> Worker {
    let (tx, rx) = mpsc::sync_channel::<Arc<Frame>>(0);
    let (out, results) = mpsc::channel();
    std::thread::spawn(move || {
        let run = || -> Result<(), String> {
            let encoder = dir.join(".venv/Scripts/python.exe");
            let mut command = Command::new(gpu.as_ref().unwrap_or(&encoder));
            let (provider, label) = if gpu.is_some() {
                ("cuda", "CUDA")
            } else {
                command.env("CUDA_VISIBLE_DEVICES", "-1");
                ("cpu", "CPU")
            };
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(0x08000000);
            }
            let mut proc = command
                .current_dir(dir)
                .args(["-I", "-u", "-c", WORKER])
                .arg(model)
                .arg(target)
                .arg(MODES[mode].1)
                .arg(provider)
                .arg(encoder)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Encoder environment: {e}"))?;
            let mut input = proc.stdin.take().unwrap();
            let mut reader = BufReader::new(proc.stdout.take().unwrap());
            let line = |reader: &mut dyn BufRead| -> Result<String, String> {
                let mut s = String::new();
                reader.read_line(&mut s).map_err(|e| e.to_string())?;
                if s.is_empty() {
                    return Err("Worker stopped; check CPU runtime and model".into());
                }
                if s.starts_with("ERROR ") {
                    return Err(s.trim().into());
                }
                Ok(s)
            };
            let result = (|| -> Result<(), String> {
                if line(&mut reader)?.trim() != "READY" {
                    return Err("Worker startup failed".into());
                }

                let _ = out.send(ResultFrame::Status("Waiting for video".into()));
                while let Ok(f) = rx.recv() {
                    let fmt = if f.nv12.is_some() {
                        2
                    } else if f.yuy2.is_some() {
                        3
                    } else {
                        usize::from(f.bgrx)
                    };
                    let n = f.width * f.height;
                    let wanted = [3 * n, 4 * n, n * 3 / 2, 2 * n][fmt];
                    if f.rgb.len() != wanted {
                        return Err("Unsupported frame stride".into());
                    }
                    writeln!(input, "{} {} {}", f.width, f.height, fmt)
                        .and_then(|_| input.write_all(&f.rgb))
                        .map_err(|e| e.to_string())?;
                    let mut reply = String::new();
                    reader.read_line(&mut reply).map_err(|e| e.to_string())?;
                    let mut fields = reply.split_whitespace();
                    let prefix = fields.next();
                    let ms = fields.next().unwrap_or("?");
                    let event = match prefix {
                        Some("NONE") => {
                            ResultFrame::Status(format!("{label} · Searching · {ms} ms"))
                        }
                        Some("BOX") => {
                            let mut values = [0f32; 6];
                            for x in &mut values {
                                *x = fields
                                    .next()
                                    .and_then(|v| v.parse::<f32>().ok())
                                    .filter(|x| x.is_finite())
                                    .ok_or("Invalid coordinates")?;
                            }
                            let mut pix = vec![0; 144 * 144 * 3];
                            reader.read_exact(&mut pix).map_err(|e| e.to_string())?;
                            ResultFrame::Box(
                                values,
                                pix,
                                format!(
                                    "{label} · {:.0}% · {ms} ms · sharpness {:.0}",
                                    values[4] * 100.,
                                    values[5]
                                ),
                                f.captured,
                            )
                        }
                        _ => {
                            return Err(if reply.is_empty() {
                                "Worker stopped".into()
                            } else {
                                reply.trim().into()
                            });
                        }
                    };
                    if out.send(event).is_err() {
                        break;
                    }
                }
                Ok(())
            })();
            drop(input);
            let _ = proc.kill();
            let _ = proc.wait();
            result
        };
        if let Err(e) = run() {
            let _ = out.send(ResultFrame::Status(e));
        }
    });
    Worker {
        frames: tx,
        results,
    }
}
impl Focus {
    pub fn stop(&mut self) {
        self.worker = None;
        self.roi = None;
        self.previous = None;
        self.last = None;
        self.status.clear();
    }
    pub fn tick(&mut self, ctx: &Context, f: Option<&Arc<Frame>>) {
        let Some(worker) = &self.worker else { return };
        loop {
            match worker.results.try_recv() {
                Ok(ResultFrame::Status(s)) => {
                    self.status = s;
                    self.roi = None;
                    self.previous = None;
                }
                Ok(ResultFrame::Box(v, p, s, at)) => {
                    self.status = s;
                    self.previous = self.roi.as_ref().map(|(v, _, t)| (*v, *t));
                    self.roi = Some((
                        v,
                        ctx.load_texture(
                            "target",
                            ColorImage::from_rgb([144, 144], &p),
                            TextureOptions::LINEAR,
                        ),
                        at,
                    ));
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(_) => {
                    self.worker = None;
                    self.roi = None;
                    self.previous = None;
                    return;
                }
            }
        }
        if self
            .roi
            .as_ref()
            .is_some_and(|r| r.2.elapsed() > Duration::from_millis(850))
        {
            self.roi = None;
            self.previous = None;
            self.status = "Waiting for fresh video".into();
        }
        ctx.request_repaint_after(Duration::from_millis(100));
        if let Some(f) = f
            && f.captured.elapsed() < Duration::from_millis(500)
            && self.last.is_none_or(|t| {
                f.captured.saturating_duration_since(t) >= Duration::from_millis(150)
            })
            && worker.frames.try_send(f.clone()).is_ok()
        {
            self.last = Some(f.captured)
        }
    }
    pub fn ui(&mut self, ui: &mut Ui, lens: bool) {
        let active = self.worker.is_some();
        ui.collapsing(
            if active {
                "Target focus · ON"
            } else {
                "Target focus"
            },
            |ui| {
                ui.add_enabled_ui(!active, |ui| {
                    ComboBox::from_id_salt("model-schema")
                        .selected_text(MODES[self.mode].0)
                        .show_ui(ui, |ui| {
                            for (i, (name, _)) in MODES.iter().enumerate() {
                                ui.selectable_value(&mut self.mode, i, *name);
                            }
                        });
                    ComboBox::from_id_salt("focus-provider")
                        .selected_text(if self.cuda { "NVIDIA CUDA" } else { "CPU" })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.cuda, false, "CPU");
                            ui.selectable_value(&mut self.cuda, true, "NVIDIA CUDA");
                        });
                    if self.cuda {
                        ui.horizontal(|ui| {
                            if ui.button("GPU Python…").clicked()
                                && let Some(p) = rfd::FileDialog::new()
                                    .add_filter("Executable", &["exe"])
                                    .pick_file()
                            {
                                self.gpu_python = p;
                            }
                            ui.weak(if self.gpu_python.is_file() {
                                "Selected"
                            } else {
                                "Not installed"
                            });
                        })
                        .response
                        .on_hover_text(self.gpu_python.display().to_string());
                    }
                    ui.horizontal(|ui| {
                        if ui.button("ONNX…").clicked()
                            && let Some(p) = rfd::FileDialog::new()
                                .add_filter("ONNX", &["onnx"])
                                .pick_file()
                        {
                            self.model = p;
                        }
                        ui.add(
                            Label::new(
                                self.model.file_name().unwrap_or_default().to_string_lossy(),
                            )
                            .truncate(),
                        )
                        .on_hover_text(self.model.display().to_string());
                    });
                    ui.add(
                        TextEdit::singleline(if self.mode == 0 {
                            &mut self.prompt
                        } else {
                            &mut self.class
                        })
                        .desired_width(ui.available_width())
                        .hint_text(if self.mode == 0 {
                            "Object in English"
                        } else {
                            "Class ID"
                        }),
                    );
                });
                ui.horizontal(|ui| {
                    if active {
                        if ui.button("Stop").clicked() {
                            self.stop();
                        }
                    } else if ui.button("Track").clicked() {
                        let target = if self.mode == 0 {
                            &self.prompt
                        } else {
                            &self.class
                        }
                        .trim();
                        if !self.model.is_file() {
                            self.status = "Choose an ONNX file".into();
                        } else if self.cuda && !self.gpu_python.is_file() {
                            self.status = "Choose a Python with onnxruntime-gpu".into();
                        } else if target.is_empty() || target.len() > 180 {
                            self.status = "Enter a short target".into();
                        } else {
                            self.status = if self.cuda {
                                "Starting CUDA…"
                            } else {
                                "Loading on CPU…"
                            }
                            .into();
                            self.worker = Some(launch(
                                self.model.clone(),
                                self.encoder.clone(),
                                self.mode,
                                target.into(),
                                self.cuda.then(|| self.gpu_python.clone()),
                            ));
                        }
                    }
                    ui.checkbox(&mut self.zoom, "Detail inset");
                });
                if !self.status.is_empty() {
                    ui.label(&self.status);
                }
                ui.weak(if lens {
                    "Display only · separate from lens focus"
                } else {
                    "Display only · no lens control"
                });
            },
        );
    }
    pub fn lens_roi(&self) -> Option<crate::lens::Roi> {
        self.roi.as_ref().map(|(v, _, t)| (*v, *t))
    }
    pub fn stable_lens_roi(&self) -> Option<crate::lens::Roi> {
        let (v, t) = self.lens_roi()?;
        let (old, at) = self.previous?;
        (v[4] >= 0.25
            && old[4] >= 0.25
            && crate::lens::aligned(&v, &old)
            && t.elapsed() < Duration::from_millis(650)
            && t.duration_since(at) < Duration::from_secs(1))
        .then_some((v, t))
    }
    pub fn paint(&self, ui: &Ui, rect: Rect) {
        let Some((v, tex, _)) = &self.roi else { return };
        if !rect.is_positive() {
            return;
        }
        let p = ui.painter_at(rect);
        let xy = |i: usize| rect.min + rect.size() * vec2(v[i], v[i + 1]);
        p.rect_stroke(
            Rect::from_min_max(xy(0), xy(2)),
            2.,
            Stroke::new(2_f32, ORANGE),
            StrokeKind::Inside,
        );
        if self.zoom && rect.width() > 300. && rect.height() > 220. {
            let ratio = vec2((v[2] - v[0]) * rect.width(), (v[3] - v[1]) * rect.height());
            let size = ratio * (144f32.min(rect.height() * 0.32) / ratio.max_elem().max(1.));
            let x = if v[0] + v[2] > 1. {
                rect.left() + 8.
            } else {
                rect.right() - size.x - 8.
            };
            let dst = Rect::from_min_size(pos2(x, rect.top() + 8.), size);
            p.image(
                tex.id(),
                dst,
                Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
                Color32::WHITE,
            );
            p.rect_stroke(dst, 0., Stroke::new(1_f32, ORANGE), StrokeKind::Outside);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expired_roi_removed_on_stop() {
        let mut focus = Focus::default();
        focus.last = Some(Instant::now());
        focus.status = "Loading".into();
        focus.stop();
        assert!(focus.last.is_none() && focus.worker.is_none() && focus.status.is_empty());
    }
    #[test]
    #[ignore = "Uses local CPU-only Sorting-System runtime; does not launch GPU work"]
    fn local_cpu_runtime_rejects_cuda() {
        let f = Focus::default();
        let cpu = f.encoder.join(".venv/Scripts/python.exe");
        let w = launch(f.model, f.encoder, 0, "strawberry".into(), Some(cpu));
        match w.results.recv_timeout(Duration::from_secs(20)).unwrap() {
            ResultFrame::Status(s) => {
                assert!(s.contains("CUDAExecutionProvider unavailable"), "{s}")
            }
            _ => panic!("CPU runtime must not masquerade as CUDA"),
        }
    }
    #[test]
    #[ignore = "Uses local Sorting-System CPU encoder, ONNX and field fixture"]
    fn local_cpu_prompt() {
        let f = Focus::default();
        let img=image::open(f.encoder.join("../../apps/unified_sorting/android/app/src/debug/assets/flutter_assets/assets/bench/prompt-field-full.jpg")).unwrap().into_rgb8();
        let w = launch(
            f.model,
            f.encoder,
            0,
            "the red part of strawberries".into(),
            None,
        );
        let timeout = Duration::from_secs(100);
        match w.results.recv_timeout(timeout).unwrap() {
            ResultFrame::Status(s) => assert_eq!(s, "Waiting for video"),
            _ => panic!(),
        }
        w.frames
            .send(Arc::new(Frame {
                width: img.width() as _,
                height: img.height() as _,
                rgb: Arc::new(img.into_raw()),
                bgrx: false,
                nv12: None,
                yuy2: None,
                sequence: 1,
                captured: Instant::now(),
                timestamp_100ns: 0,
            }))
            .unwrap();
        match w.results.recv_timeout(timeout).unwrap() {
            ResultFrame::Box(v, bytes, s, _) => {
                println!("{s}");
                assert!(v[4] > 0.5 && v[0] < v[2] && v[1] < v[3]);
                assert_eq!(bytes.len(), 144 * 144 * 3);
            }
            ResultFrame::Status(s) => panic!("{s}"),
        }
    }
}
