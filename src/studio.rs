//! Compact capture controls. All layout state is UI-only and never reopens a camera.
use super::*;

const SUBTLE: Color = Color::from_rgb(173, 179, 188);
const TEXT: Color = Color::from_rgb(232, 234, 238);

#[derive(Default)]
pub(super) struct Layout {
    files: Option<bool>,
    pub(super) filter: String,
    pub(super) guides: bool,
    hide_controls: bool,
    pub(super) focus: bool,
    diagnostics: bool,
    dock_height: Option<f32>,
    dock_drag_y: Option<f32>,
    #[cfg(test)]
    pub(super) test_ui: bool,
    #[cfg(test)]
    pub(super) test_shutter: Option<egui::Rect>,
    #[cfg(test)]
    pub(super) test_grip: Option<egui::Rect>,
    #[cfg(test)]
    pub(super) test_capture_count: usize,
    pub(super) capture_mode: crate::capture_ui::Mode,
    pub(super) shutter: crate::capture_ui::Gesture,
}

impl Layout {
    pub(super) fn files(&self, width: f32) -> bool {
        !self.focus && self.files.unwrap_or(width >= 1100.)
    }
    pub(super) fn controls(&self) -> bool {
        !self.focus && !self.hide_controls
    }
}

fn brand(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(22., 22.), egui::Sense::hover());
    let p = ui.painter();
    let ink = egui::Stroke::new(1.8_f32, ORANGE);
    for (sx, sy) in [(-1., -1.), (1., -1.), (-1., 1.), (1., 1.)] {
        let corner = r.center() + egui::vec2(sx * 9., sy * 9.);
        p.line_segment([corner, corner - egui::vec2(sx * 5., 0.)], ink);
        p.line_segment([corner, corner - egui::vec2(0., sy * 5.)], ink);
    }
    p.circle_stroke(r.center(), 4., ink);
    ui.label(RichText::new("UVC LAB").size(15.).strong().color(TEXT));
}

fn display_profile(p: CaptureMode) -> &'static str {
    match p {
        CaptureMode::Fast => "Fast preview",
        CaptureMode::Detail => "Detail",
        CaptureMode::NativeNv12 => "Native NV12",
        CaptureMode::NativeMjpg => "Native MJPEG",
        CaptureMode::NativeYuy2 => "Native YUY2",
    }
}

impl Lab {
    fn profile_picker(&mut self, ui: &mut Ui) {
        let previous = (self.profile, self.native_size);
        egui::ComboBox::from_id_salt("profile")
            .width(120.)
            .truncate()
            .selected_text(display_profile(self.profile))
            .show_ui(ui, |ui| {
                let modes = self
                    .preview
                    .as_ref()
                    .map(Preview::capabilities)
                    .unwrap_or_default();
                for p in [
                    CaptureMode::Fast,
                    CaptureMode::Detail,
                    CaptureMode::NativeNv12,
                    CaptureMode::NativeMjpg,
                    CaptureMode::NativeYuy2,
                ] {
                    let available = modes.is_empty()
                        || format_tags(p).is_empty()
                        || modes.iter().any(|s| has_format(s, p));
                    if available {
                        ui.selectable_value(&mut self.profile, p, mode_label(p));
                    } else {
                        ui.add_enabled(false, egui::Button::new(mode_label(p)))
                            .on_disabled_hover_text("Not advertised by the Windows camera driver.");
                    }
                }
            })
            .response
            .on_hover_text(mode_label(self.profile));
        if self.experimental() {
            egui::ComboBox::from_id_salt("native_size")
                .width(118.)
                .truncate()
                .selected_text(format!("{} x {}", self.native_size.0, self.native_size.1))
                .show_ui(ui, |ui| {
                    let modes = self
                        .preview
                        .as_ref()
                        .map(Preview::capabilities)
                        .unwrap_or_default();
                    let mut sizes: Vec<_> = modes
                        .iter()
                        .filter(|s| has_format(s, self.profile))
                        .filter_map(|s| parse_mode_size(s))
                        .collect();
                    sizes.sort_unstable();
                    sizes.dedup();
                    if sizes.is_empty() {
                        sizes = vec![(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)];
                    }
                    for sz in sizes {
                        ui.selectable_value(
                            &mut self.native_size,
                            sz,
                            format!("{} x {}", sz.0, sz.1),
                        );
                    }
                });
        }
        if previous != (self.profile, self.native_size) {
            if self.recording.is_some() {
                (self.profile, self.native_size) = previous;
                self.status = "Stop recording before changing capture format.".into();
            } else if !self.is_demo() {
                self.restart_preview();
            }
        }
    }

    pub(super) fn command_bar(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
            self.layout.focus = !self.layout.focus;
        }
        if !ctx.wants_keyboard_input()
            && ctx.input(|i| i.modifiers.is_none() && i.key_pressed(egui::Key::G))
        {
            self.layout.guides = !self.layout.guides;
        }
        if self.layout.focus && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.layout.focus = false;
        }
        let mut next = None;
        let mut open = ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::O));
        let mut save = ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::S));
        let width = ctx.screen_rect().width();
        egui::TopBottomPanel::top("bar").frame(egui::Frame::new().fill(BG).inner_margin(egui::Margin::symmetric(10,6))).show(ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.,5.);
            ui.spacing_mut().button_padding = egui::vec2(8.,4.);
            ui.horizontal(|ui| {
                brand(ui);
                ui.separator();
                if self.layout.focus {
                    if ui.selectable_label(true, "Exit focus   F11").on_hover_text("Restore your panels and workflow. Esc also works.").clicked() {self.layout.focus=false;}
                    if let Some(device)=&self.active {
                        ui.add_sized([160.,20.],egui::Label::new(&device.name).truncate()).on_hover_text(&device.name);
                    }
                    if self.recording.is_some(){self.recording_ui(ui);}
                }else{
                    let name=self.active.as_ref().map_or("Select camera",|d|d.name.as_str());
                    egui::ComboBox::from_id_salt("device").width(if width<1100.{151.}else{210.}).truncate().selected_text(name).show_ui(ui, |ui| {
                        for d in &self.devices {
                            if ui.selectable_label(self.active.as_ref().is_some_and(|a| a.id == d.id),&d.name).on_hover_text(&d.id).clicked(){next=Some(Some(d.clone()));}
                        }
                        if ui.selectable_label(self.is_demo(),"Demo / Color bars").clicked(){next=Some(None);}
                    }).response.on_hover_text(name);
                    self.profile_picker(ui);
                    ui.menu_button("Camera",|ui| {
                        if ui.button("Rescan devices").clicked(){self.send(Command::Scan);ui.close();}
                        if ui.add_enabled(self.active.is_some()&&self.recording.is_none(),egui::Button::new("Disconnect")).clicked(){
                            self.close_controls();
                            self.active=None;self.usb_rx=None;self.usb_summary="USB: no camera".into();
                            self.preview=None;self.frame=None;self.texture=None;
                            self.controls.clear();self.pending=None;self.status="Disconnected".into();
                            ui.close();
                        }
                        if self.frame.as_ref().is_some_and(|f|f.bgrx) &&
                        ui.checkbox(&mut self.cpu_compare,"CPU compare").on_hover_text("Use CPU color conversion on the current full-size stream without reopening the camera.").changed(){
                            self.metrics=Metrics::default();self.texture=None;
                        }
                        if ui.button("Stream diagnostics").clicked(){self.layout.diagnostics=true;ui.close();}
                    });
                    ui.menu_button("Preset",|ui|{
                        if ui.button("Open...     Ctrl+O").clicked(){open=true;ui.close();}
                        if ui.add_enabled(!self.controls.is_empty(),egui::Button::new("Save as... Ctrl+S")).clicked(){save=true;ui.close();}
                    });
                }

            });
            if !self.layout.focus {
                ui.horizontal(|ui|{
                    let mut files=self.layout.files(width);
                    if ui.toggle_value(&mut files,"Files").on_hover_text("Show workspaces and presets. Narrow windows hide them until you choose.").changed(){self.layout.files=Some(files);}
                    let mut controls=self.layout.controls();
                    if ui.toggle_value(&mut controls,"Controls").on_hover_text("Show camera controls").changed(){self.layout.hide_controls=!controls;}
                    if ui.button("Focus   F11").on_hover_text("Keep capture controls on the image, hide both sidebars and the workflow. Esc restores the workspace.").clicked(){self.layout.focus=true;}
                    if self.recording.is_some() {
                        ui.separator();
                        self.recording_ui(ui);
                    }else{
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                            if ui.button("Stats").on_hover_text("Driver capture formats, diagnostics, processing times and log path").clicked(){self.layout.diagnostics=!self.layout.diagnostics;}
                            if self.active.is_some() && !self.is_demo(){
                                if let Some(st)=self.preview.as_ref().and_then(Preview::processing_stats){
                                    ui.label(RichText::new(format!("Read {:.1} ms   CPU {:.1} ms",st.read_ms,st.cpu_ms)).size(12.).color(SUBTLE)).on_hover_text(format!("Mean over {} samples in {:.1}s. Reader wait includes camera cadence; CPU prep is decode / packing. Not sensor-to-display latency.",st.samples,st.seconds));
                                }
                                ui.add(egui::Label::new(RichText::new(&self.usb_summary).size(12.).color(SUBTLE)).truncate()).on_hover_text(format!("{} — negotiated USB link, not payload throughput.",self.usb_summary));
                            }
                        });
                    }
                });

            }
        });
        if let Some(device) = next {
            self.select(device);
        }
        if open && let Some(p) = dialog(&self.root).pick_file() {
            self.open(p);
        }
        if save && !self.controls.is_empty() {
            self.save();
        }
    }

    /// Render after the status line and before either sidebar so the workflow spans the full width.
    pub(super) fn workflow_dock(&mut self, ctx: &egui::Context) {
        if self.layout.focus {
            return;
        }
        let height = ctx.screen_rect().height();
        let max_height = (height * 0.46).clamp(158., 410.);
        let dock_height = self
            .layout
            .dock_height
            .unwrap_or(if height < 640. { 122. } else { 146. })
            .clamp(106., max_height);
        let panel = if self.pipeline {
            egui::TopBottomPanel::bottom("workflow_dock")
                .resizable(false)
                .exact_height(dock_height)
        } else {
            egui::TopBottomPanel::bottom("workflow_collapsed")
                .resizable(false)
                .exact_height(33.)
        };
        panel.frame(egui::Frame::new().fill(Color::from_rgb(30,32,35)).inner_margin(egui::Margin::same(0))).show(ctx,|ui|{
            let width=ui.available_width();
            if self.pipeline{
                let (grip, handle)=ui.allocate_exact_size(egui::vec2(width,10.),egui::Sense::drag());
                    let handle=handle.on_hover_cursor(egui::CursorIcon::ResizeVertical);
                    let y=ctx.input(|i|i.pointer.interact_pos().map(|pos|pos.y));
                    if handle.drag_started() {
                        self.layout.dock_drag_y=ctx.input(|i|i.pointer.press_origin().map(|pos|pos.y-grip.top()));
                    }
                    if handle.dragged() {
                        ctx.set_cursor_icon(egui::CursorIcon::ResizeVertical);
                        if let (Some(y),Some(offset))=(y,self.layout.dock_drag_y) {
                            let measured=(grip.top()+dock_height-y+offset).clamp(106.,max_height);
                            if (measured-dock_height).abs()>0.5 {
                                self.layout.dock_height=Some(measured);
                                ctx.request_repaint();
                            }
                        }
                    }
                    if handle.drag_stopped(){self.layout.dock_drag_y=None;}
                    let grip_rect=egui::Rect::from_center_size(grip.center(),egui::vec2(45.,3.));
                    ui.painter().rect_filled(grip_rect,1.5,if handle.hovered()||handle.dragged(){ORANGE}else{Color::from_rgb(133,138,147)});
                    #[cfg(test)] {self.layout.test_grip=Some(grip);}
            }
            egui::Frame::new().inner_margin(egui::Margin::symmetric(10,2)).show(ui,|ui|{
                ui.horizontal(|ui|{
                    ui.spacing_mut().item_spacing.x=8.;
                    ui.label(RichText::new("WORKFLOW").size(11.).strong().color(TEXT));
                    if !self.pipeline{
                        if ui.button("Expand").on_hover_text("Open the bottom workflow dock at its previous height.").clicked(){self.pipeline=true;}
                        return;
                    }
                    ui.separator();
                    ui.selectable_value(&mut self.photo_route,true,"Photo").on_hover_text("Inspect the PNG path. This does not change capture mode.");
                    ui.selectable_value(&mut self.photo_route,false,"Video").on_hover_text("Inspect the native video path and configure MP4 export.");
                    ui.label(RichText::new("?").strong().color(SUBTLE)).on_hover_text("Blocks show data formats. Orange arrows show transfers or transformations. Outlines show ownership. Dashed arrows show UVC settings. Hover for full labels.\nUnobserved sensor, USB payload and driver processing are not inferred.");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                        if ui.button("Collapse").on_hover_text("Collapse workflow, preserving its height when reopened.").clicked(){self.pipeline=false;}
                        ui.label(RichText::new("Drag top edge to resize").size(10.).color(SUBTLE));
                    });
                });
                if self.pipeline {
                    let avail=ui.available_height().max(0.);
                    egui::ScrollArea::vertical().id_salt("workflow_details").auto_shrink([false,false]).max_height(avail).show(ui,|ui|self.pipeline_ui(ui));
                }
            });
        });
    }

    pub(super) fn diagnostics(&mut self, ctx: &egui::Context) {
        if !self.layout.diagnostics || self.layout.focus {
            return;
        }
        let mut open = true;
        egui::Window::new("Stream diagnostics").open(&mut open).default_width(500.).default_height(330.).vscroll(true).show(ctx,|ui|{
            if self.is_demo(){ui.label("Synthetic color bars. Camera, USB and timing data are unavailable.");}
            else if self.active.is_none(){ui.label("Select a device to inspect its stream.");}
            if let Some(p)=&self.preview {
                ui.strong("Stream");
                ui.label(p.status());
                ui.label(&self.usb_summary);
                if let Some(f)=&self.frame {
                    ui.label(format!("{} x {}  |  {:.1} received fps  |  {} skipped  |  MF {:.3}s",f.width,f.height,self.fps,self.skipped,f.timestamp_100ns as f64/1e7));
                    let mjpeg=p.recording_source().is_some_and(|s|matches!(s.format,record::Format::Mjpg));
                ui.label(describe_frame(f,mjpeg,self.use_gpu(f)));
                let fmt=Some(if f.nv12.is_some(){"NV12"}else if f.yuy2.is_some(){"YUY2"}else if f.bgrx{"RGB32 / BGRX"}else if mjpeg{"MJPEG"}else{"RGB"});
                let (photo,photo_out)=photo_path(self.experimental(),fmt);
                let (video,video_out)=video_path(fmt);
                ui.label(format!("{photo_out}: {photo}"));
                ui.label(format!("{video_out}: {video}"));
                }
                ui.separator();ui.strong("Timing");
                if let Some(st)=p.processing_stats(){
                    ui.label(format!("Reader wait avg {:.2} ms  |  CPU prep avg {:.2} ms  |  {} frames / {:.1}s",st.read_ms,st.cpu_ms,st.samples,st.seconds));
                }
                if !self.metrics.line.is_empty(){ui.label(&self.metrics.line);}
                ui.small("Reader wait includes camera cadence. CPU prep covers decode / packing. Frame age begins when ReadSample returns. GPU completion and end-to-end latency are not measured.");
                ui.separator();ui.strong("Driver capture formats");
                let modes=p.capabilities();
                if modes.is_empty(){ui.weak("Mode list not available yet.");}
                egui::ScrollArea::vertical().id_salt("modes").max_height(110.).show(ui,|ui|{for mode in modes{ui.monospace(mode);}});
                ui.separator();
                ui.strong("Diagnostic log");
                let log=p.log_path().display().to_string();
                ui.label(&log);
                if ui.small_button("Copy path").clicked(){ctx.copy_text(log);}
            }
            if let Some(source)=self.preview.as_ref().and_then(Preview::recording_source){ui.separator();ui.strong("Native archive");ui.label(source_label(&source));ui.label(self.root.join("recordings").display().to_string());}
        });
        self.layout.diagnostics = open;
    }

    pub(super) fn canvas(&mut self, ui: &mut Ui) {
        if let Some(p) = &self.preview {
            if self.frame.is_none() || p.is_finished() {
                let status = p.status();
                ui.add(egui::Label::new(&status).truncate())
                    .on_hover_text(&status);
                if self.frame.is_none() && !p.is_finished() && p.elapsed().as_secs() >= 3 {
                    ui.colored_label(
                        ORANGE,
                        format!(
                            "No first frame after {} s. Open Stats for details.",
                            p.elapsed().as_secs()
                        ),
                    );
                }
                if p.is_finished() {
                    ui.colored_label(ORANGE,if status.to_lowercase().contains("unavailable") {"Format unavailable. Check Stats > Driver capture formats or switch to Detail."}else if status.contains("80070005") {"Camera access denied. Check Windows camera permissions and competing apps."}else{"Preview stopped. Check Stats or restart preview."});
                }
            }
        } else if self.active.is_some() && !self.is_demo() {
            ui.label("Controls only. Select Start preview in Controls to enable video.");
            if let Some(previous) = &self.previous_preview {
                ui.add(egui::Label::new(RichText::new(previous).color(ORANGE)).truncate())
                    .on_hover_text(previous);
            }
        }
        if let Some(f) = &self.frame {
            let direct = self.use_gpu(f);
            let experimental = self.experimental();
            let demo = self.is_demo();
            let stopped = self.preview.as_ref().is_some_and(|p| p.is_finished());
            let live = !demo && !stopped;
            let format = if f.nv12.is_some() {
                "NV12"
            } else if f.yuy2.is_some() {
                "YUY2"
            } else if f.bgrx {
                if direct { "BGRA / GPU" } else { "BGRX / CPU" }
            } else if self
                .preview
                .as_ref()
                .and_then(Preview::recording_source)
                .is_some_and(|m| matches!(m.format, record::Format::Mjpg))
            {
                "MJPEG"
            } else {
                "RGB"
            };
            ui.horizontal(|ui| {
                let tint=if live {Color::from_rgb(101,207,151)}else{ORANGE};
                let (r,_)=ui.allocate_exact_size(egui::vec2(8.,10.),egui::Sense::hover());
                ui.painter().circle_filled(r.center(),3.,tint);
                ui.label(RichText::new(if demo {"DEMO"}else if stopped {"STOPPED"}else{"LIVE"}).size(11.).strong().color(tint)).on_hover_text(if demo{"Synthetic test pattern"}else if stopped{"Last received frame"}else{"Preview active"});
                let condensed=ui.available_width()<380.;
                ui.label(RichText::new(format!("{} x {}   /   {format}",f.width,f.height)).size(12.).color(TEXT));
                if !demo {
                    let timing=if condensed{format!("{:.1} fps",self.fps)}else{format!("{:.1} fps   /   {} skipped",self.fps,self.skipped)};
                    ui.label(RichText::new(timing).size(12.).color(SUBTLE)).on_hover_text(&self.metrics.line);
                }
                if experimental&&ui.available_width()>164. {ui.label(RichText::new("Video only").size(11.).color(ORANGE)).on_hover_text("Select Detail for PNG capture.");}
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center),|ui|{
                    ui.toggle_value(&mut self.layout.guides,RichText::new("Guides").size(11.)).on_hover_text("G: framing grid, frame center and pointer pixel coordinates. Display only; never written to captures.");
                });
            });
            if let Some(reason) = self.gpu.failure() {
                ui.add(egui::Label::new(format!("CPU fallback: {reason}")).truncate())
                    .on_hover_text(reason);
            }
            let rect = fit_preview(ui.available_rect_before_wrap(), f.width, f.height);
            if f.nv12.is_some() || f.yuy2.is_some() {
                if let Some(reason) = self.nv12.error() {
                    ui.colored_label(
                        ORANGE,
                        format!("Native YUV preview unavailable: {reason}. Select Detail."),
                    );
                } else {
                    self.nv12.paint(ui, rect, f.clone(), self.smoke_nv12);
                }
            } else if direct {
                self.gpu.paint(ui, rect, f.clone(), self.smoke_gpu);
            } else if let Some(tex) = &self.texture {
                ui.painter().image(
                    tex.id(),
                    rect,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                    Color::WHITE,
                );
            }
            if self.layout.guides && rect.is_positive() {
                draw_guides(ui, rect, f.width, f.height);
            }
            self.focus.paint(ui, rect);
            self.capture_overlay(ui, rect);
        } else {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.35).max(0.));
                let loading = self.preview.as_ref().is_some_and(|p| !p.is_finished());
                if loading {
                    ui.spinner();
                    ui.heading("Waiting for first frame");
                } else if self.active.is_some() {
                    ui.heading("No signal");
                } else {
                    ui.heading("Select a camera");
                    ui.label(
                        RichText::new("Choose a source above or double-click a preset.")
                            .color(SUBTLE),
                    );
                }
                if !loading && ui.button("Try color bars").clicked() {
                    self.select(None);
                }
                // The ordinary record/stop control is on the image. Keep Stop reachable if no image
                // can be shown during an active recording, e.g. after losing the stream.
                if self.recording.as_ref().is_some_and(|r| !r.stopping)
                    && ui.button("Stop recording").clicked()
                {
                    self.stop_recording(false);
                }
            });
        }
    }
}

fn image_point(
    area: egui::Rect,
    pos: egui::Pos2,
    width: usize,
    height: usize,
) -> Option<(usize, usize)> {
    if !area.is_positive() || !area.contains(pos) || width == 0 || height == 0 {
        return None;
    }
    let uv = (pos - area.min) / area.size();
    Some((
        ((uv.x * width as f32) as usize).min(width - 1),
        ((uv.y * height as f32) as usize).min(height - 1),
    ))
}

fn draw_guides(ui: &Ui, rect: egui::Rect, width: usize, height: usize) {
    let p = ui.painter().with_clip_rect(rect);
    let fine = egui::Stroke::new(1.0_f32, Color::from_white_alpha(105));
    for fraction in [1. / 3., 2. / 3.] {
        let pos = rect.min + rect.size() * fraction;
        p.vline(pos.x, rect.y_range(), fine);
        p.hline(rect.x_range(), pos.y, fine);
    }
    let c = rect.center();
    for a in [egui::vec2(9., 0.), egui::vec2(0., 9.)] {
        p.line_segment(
            [c - a, c + a],
            egui::Stroke::new(3.0_f32, Color::from_black_alpha(155)),
        );
        p.line_segment([c - a, c + a], egui::Stroke::new(1.0_f32, ORANGE));
    }
    if let Some((x, y)) = ui
        .input(|i| i.pointer.hover_pos())
        .and_then(|pos| image_point(rect, pos, width, height))
    {
        let mark = rect.left_bottom() + egui::vec2(8., -8.);
        let text = p.layout_no_wrap(
            format!("X {x}   Y {y}"),
            egui::FontId::monospace(12.),
            Color::WHITE,
        );
        let bounds = egui::Align2::LEFT_BOTTOM.anchor_size(mark, text.size());
        p.rect_filled(bounds.expand(4.), 3., Color::from_black_alpha(192));
        p.galley(bounds.min, text, Color::WHITE);
    }
}

fn fit_preview(available: egui::Rect, width: usize, height: usize) -> egui::Rect {
    let size = egui::vec2(width.max(1) as f32, height.max(1) as f32);
    let scale = (available.width() / size.x)
        .min(available.height() / size.y)
        .max(0.);
    egui::Rect::from_center_size(available.center(), size * scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_coordinates_exclude_letterboxing_and_clamp_last_pixel() {
        let r = egui::Rect::from_min_max(egui::pos2(10., 50.), egui::pos2(970., 590.));
        assert_eq!(image_point(r, r.min, 1920, 1080), Some((0, 0)));
        assert_eq!(image_point(r, r.center(), 1920, 1080), Some((960, 540)));
        assert_eq!(image_point(r, r.max, 1920, 1080), Some((1919, 1079)));
        assert_eq!(image_point(r, egui::pos2(9., 50.), 1920, 1080), None);
        assert_eq!(image_point(r, r.min, 0, 0), None);
    }
    #[test]
    fn focus_restores_explicit_choices() {
        let mut layout = Layout::default();
        assert!(layout.files(1320.) && !layout.files(940.) && layout.controls());
        layout.files = Some(true);
        layout.hide_controls = true;
        layout.focus = true;
        assert!(!layout.files(1320.) && !layout.controls());
        layout.focus = false;
        assert!(layout.files(940.) && !layout.controls());
    }
    #[test]
    fn fit_preserves_aspect_and_uses_one_entire_dimension() {
        for (w, h) in [(940., 550.), (644., 260.), (1600., 900.), (40., 700.)] {
            for (x, y) in [(1920, 1080), (1440, 1080), (1080, 1920)] {
                let area = egui::Rect::from_min_size(egui::pos2(22., 50.), egui::vec2(w, h));
                let p = fit_preview(area, x, y);
                assert!(area.expand(0.01).contains_rect(p));
                assert!((p.width() - w).abs() < 0.01 || (p.height() - h).abs() < 0.01);
                assert!((p.aspect_ratio() - x as f32 / y as f32).abs() < 0.001);
            }
        }
    }
}
