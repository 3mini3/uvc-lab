use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Mode {
    #[default]
    Photo,
    Video,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    None,
    Change(Mode),
    Trigger,
}

#[derive(Default)]
pub(super) struct Gesture {
    origin: Option<egui::Pos2>,
    max_travel: f32,
}

impl Gesture {
    fn begin(&mut self, at: egui::Pos2) {
        self.origin = Some(at);
        self.max_travel = 0.;
    }

    fn update(&mut self, at: egui::Pos2) {
        if let Some(origin) = self.origin {
            self.max_travel = self.max_travel.max((at - origin).length());
        }
    }

    fn target(&self, at: egui::Pos2) -> Option<Mode> {
        let travel = at - self.origin?;
        (travel.x.abs() >= 25. && travel.x.abs() >= travel.y.abs() * 1.25).then_some(
            if travel.x > 0. {
                Mode::Video
            } else {
                Mode::Photo
            },
        )
    }

    fn end(&mut self, at: egui::Pos2, inside: bool, mode: Mode, locked: bool) -> Action {
        self.update(at);
        let switch = self.target(at);
        let click = self.origin.is_some() && self.max_travel < 10. && inside;
        *self = Self::default();
        if let Some(next) = switch {
            if !locked && next != mode {
                Action::Change(next)
            } else {
                Action::None
            }
        } else if click {
            Action::Trigger
        } else {
            Action::None
        }
    }
}

fn shutter_layout(image: egui::Rect) -> Option<egui::Rect> {
    // Keep the touch target inside the true image, including narrow portrait streams.
    let diameter = image.width().min(image.height()).min(52.);
    if diameter < 32. || image.height() < diameter + 12. {
        return None;
    }
    let center = image.center_bottom() - egui::vec2(0., diameter / 2. + 9.);
    Some(egui::Rect::from_center_size(
        center,
        egui::Vec2::splat(diameter),
    ))
}

/// The capture UI has exactly one glyph: still camera, video camera, or square while recording.
fn draw_glyph(
    p: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    mode: Mode,
    recording: bool,
    ink: Color,
) {
    let body = |offset: egui::Vec2, extent: egui::Vec2, corner: f32| {
        p.rect_filled(
            egui::Rect::from_center_size(center + offset * size, extent * size),
            corner * size,
            ink,
        );
    };
    if mode == Mode::Photo {
        body(egui::vec2(0., 1.), egui::vec2(21., 14.), 2.);
        body(egui::vec2(-3., -7.), egui::vec2(7., 4.), 1.);
        p.circle_filled(
            center + egui::vec2(0., 1.) * size,
            4.25 * size,
            Color::from_rgb(22, 24, 27),
        );
    } else if recording {
        body(egui::Vec2::ZERO, egui::Vec2::splat(15.), 2.5);
    } else {
        body(egui::vec2(-3., 0.), egui::vec2(16., 13.), 2.);
        p.add(egui::Shape::convex_polygon(
            [
                egui::vec2(4., -3.),
                egui::vec2(11., -7.),
                egui::vec2(11., 7.),
                egui::vec2(4., 3.),
            ]
            .map(|v| center + v * size)
            .to_vec(),
            ink,
            egui::Stroke::NONE,
        ));
    }
}

impl Lab {
    pub(super) fn capture_overlay(&mut self, ui: &mut Ui, image: egui::Rect) {
        let Some(shutter) = shutter_layout(image) else {
            self.layout.shutter = Gesture::default();
            return;
        };
        #[cfg(test)]
        {
            self.layout.test_shutter = Some(shutter);
        }
        let locked = self.recording.is_some();
        if locked {
            self.layout.capture_mode = Mode::Video;
        }
        let mode = self.layout.capture_mode;
        let finalizing = self.recording.as_ref().is_some_and(|r| r.stopping);
        let can_take_photo = self.write.is_none() && !self.experimental();
        let source = self
            .preview
            .as_ref()
            .filter(|p| !p.is_finished())
            .and_then(Preview::recording_source);
        let can_record = self.export_job.is_none() && source.is_some();
        let enabled = match mode {
            Mode::Photo => can_take_photo,
            Mode::Video => {
                if locked {
                    !finalizing
                } else {
                    can_record
                }
            }
        };
        let help = match mode {
            Mode::Photo if self.write.is_some() => "Saving PNG...",
            Mode::Photo if !can_take_photo => {
                "This profile is video only. Select Detail or Fast preview for PNG."
            }
            Mode::Photo => "Capture PNG",
            Mode::Video if finalizing => "Finalizing recording...",
            Mode::Video if locked => "Stop recording",
            Mode::Video if self.export_job.is_some() => "Finish the MP4 export first.",
            Mode::Video if !can_record => "No native stream. Choose native MJPEG, NV12, or YUY2.",
            Mode::Video => "Record video without re-encoding",
        };

        let p = ui.painter().with_clip_rect(image);
        // A press begun on the shutter can only fire there or select a mode; it can never do both.
        let center = ui.interact(
            shutter,
            ui.id().with("camera_shutter"),
            egui::Sense::click_and_drag(),
        );
        center.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, help));
        let focused = center.has_focus();
        let (pos, origin, down, released, key_mode, key_trigger) = ui.input(|i| {
            let mut key_mode = None;
            let mut key_trigger = false;
            if focused {
                for e in &i.events {
                    if let egui::Event::Key {
                        key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } = e
                        && modifiers.is_none()
                    {
                        match key {
                            egui::Key::ArrowLeft => key_mode = Some(Mode::Photo),
                            egui::Key::ArrowRight => key_mode = Some(Mode::Video),
                            egui::Key::Enter | egui::Key::Space => key_trigger = true,
                            _ => {}
                        }
                    }
                }
            }
            (
                i.pointer.interact_pos(),
                i.pointer.press_origin(),
                i.pointer.primary_down(),
                i.pointer.button_released(egui::PointerButton::Primary),
                key_mode,
                key_trigger,
            )
        });
        let ptr = &mut self.layout.shutter;
        if ptr.origin.is_none()
            && down
            && center.is_pointer_button_down_on()
            && let Some(origin) = origin.filter(|at| shutter.contains(*at))
        {
            ptr.begin(origin);
        }
        if let Some(pos) = pos
            && ptr.origin.is_some()
        {
            ptr.update(pos);
        }
        let gesture_active = ptr.origin.is_some() && down;
        let staged = if locked {
            mode
        } else {
            pos.and_then(|at| ptr.target(at)).unwrap_or(mode)
        };
        let action = if ptr.origin.is_some() && released {
            if let Some(at) = pos {
                ptr.end(at, shutter.contains(at), mode, locked)
            } else {
                *ptr = Gesture::default();
                Action::None
            }
        } else if !down && ptr.origin.is_none() {
            match key_mode {
                Some(next) if !locked && next != mode => Action::Change(next),
                Some(_) => Action::None,
                None if center.clicked_by(egui::PointerButton::Primary) || key_trigger => {
                    Action::Trigger
                }
                None => Action::None,
            }
        } else {
            if !down {
                *ptr = Gesture::default();
            }
            Action::None
        };
        let drag_help = if locked {
            "Finish recording to change mode."
        } else if mode == Mode::Photo {
            "Hold and drag right for Video."
        } else {
            "Hold and drag left for Photo."
        };
        // Keep hints out of the image until hover. Retain the focused arrow-key equivalent.
        center.clone().on_hover_text(format!("{help}\n{drag_help}"));
        let shown = match action {
            Action::Change(next) => next,
            _ => staged,
        };
        let c = shutter.center();
        let r = shutter.width() / 2. - 2.;
        let primed = gesture_active || center.hovered();
        p.circle_filled(
            c + egui::vec2(0., 2.),
            r + 0.5,
            Color::from_black_alpha(125),
        );
        p.circle_filled(
            c,
            r,
            if primed {
                Color::from_rgb(53, 52, 50)
            } else {
                Color::from_rgba_unmultiplied(22, 24, 27, 233)
            },
        );
        p.circle_stroke(
            c,
            r,
            egui::Stroke::new(
                1.8_f32,
                if focused || gesture_active {
                    ORANGE
                } else {
                    Color::from_gray(if enabled { 239 } else { 166 })
                },
            ),
        );
        let ink = if shown == Mode::Photo {
            Color::from_gray(if enabled || gesture_active { 246 } else { 170 })
        } else if enabled || gesture_active {
            Color::from_rgb(254, 97, 93)
        } else {
            Color::from_rgb(191, 118, 115)
        };
        draw_glyph(&p, c, r / 24., shown, locked, ink);
        #[cfg(test)]
        if self.layout.test_ui && action == Action::Trigger {
            if enabled {
                self.layout.test_capture_count += 1;
            }
            return;
        }
        match action {
            Action::Change(next) => {
                self.layout.capture_mode = next;
                self.photo_route = next == Mode::Photo;
            }
            Action::Trigger if enabled => match mode {
                Mode::Photo => self.capture(),
                Mode::Video if locked => {
                    if self.routine_is_running() { self.routine_cancel(); }
                    else { self.stop_recording(false); }
                }
                Mode::Video => self.begin_recording(),
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn gesture() -> Gesture {
        let mut g = Gesture::default();
        g.begin(egui::pos2(102., 215.));
        g
    }
    #[test]
    fn click_fires_once_and_only_inside() {
        let mut g = gesture();
        assert_eq!(
            g.end(egui::pos2(104., 216.), true, Mode::Photo, false),
            Action::Trigger
        );
        assert_eq!(
            g.end(egui::pos2(104., 216.), true, Mode::Photo, false),
            Action::None
        );
        assert_eq!(
            gesture().end(egui::pos2(104., 216.), false, Mode::Photo, false),
            Action::None
        );
    }

    #[test]
    fn drag_switches_without_triggering_and_recording_locks_drag() {
        let right = egui::pos2(134., 216.);
        assert_eq!(
            gesture().end(right, false, Mode::Photo, false),
            Action::Change(Mode::Video)
        );
        assert_eq!(gesture().end(right, false, Mode::Photo, true), Action::None);
        assert_eq!(gesture().end(right, true, Mode::Video, true), Action::None);
        assert_eq!(
            gesture().end(egui::pos2(70., 217.), false, Mode::Video, false),
            Action::Change(Mode::Photo)
        );
        assert_eq!(
            gesture().end(egui::pos2(105., 245.), false, Mode::Photo, false),
            Action::None
        );
        let mut g = gesture();
        g.update(right);
        assert_eq!(
            g.end(egui::pos2(104., 216.), true, Mode::Photo, false),
            Action::None
        );
    }
    #[test]
    fn raw_input_resizes_workflow_and_switches_modes_at_both_window_sizes() {
        use egui::{Event, Modifiers, PointerButton, RawInput};
        for (width, height) in [(940., 550.), (1320., 820.)] {
            let ctx = egui::Context::default();
            let cc = eframe::CreationContext::_new_kittest(ctx.clone());
            let mut app = Lab::new(&cc, None, true, false, false, false, false);
            app.layout.test_ui = true;
            let mut time = 0.;
            let mut render = |app: &mut Lab, events: Vec<Event>| {
                time += 0.050;
                let _ = ctx.run(
                    RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, height),
                        )),
                        events,
                        focused: true,
                        time: Some(time),
                        ..Default::default()
                    },
                    |ctx| app.interface(ctx),
                );
            };
            let empty = vec![];
            render(&mut app, empty.clone());
            render(&mut app, empty.clone());
            let button = |pos, pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            let origin = app.layout.test_grip.unwrap().center();
            let resized = origin - egui::vec2(0., 70.);
            render(&mut app, vec![Event::PointerMoved(origin)]);
            render(&mut app, vec![button(origin, true)]);
            render(&mut app, vec![Event::PointerMoved(resized)]);
            render(&mut app, empty.clone());
            render(&mut app, vec![button(resized, false)]);
            let new_grip = app.layout.test_grip.unwrap().center();
            assert!(
                (new_grip.y - resized.y).abs() <= 1.,
                "drag at {width} left grip {new_grip:?}; expected {resized:?}"
            );
            app.pipeline = false;
            render(&mut app, empty.clone());
            app.pipeline = true;
            render(&mut app, empty.clone());
            assert_eq!(app.layout.test_grip.unwrap().center(), new_grip);
            app.layout.focus = true;
            render(&mut app, empty.clone());
            app.layout.focus = false;
            render(&mut app, empty.clone());
            assert_eq!(app.layout.test_grip.unwrap().center(), new_grip);
            render(&mut app, empty.clone());
            let center = app.layout.test_shutter.unwrap().center();
            let right = center + egui::vec2(52., 0.);
            render(&mut app, vec![Event::PointerMoved(center)]);
            render(&mut app, vec![button(center, true)]);
            render(&mut app, vec![Event::PointerMoved(right)]);
            render(&mut app, vec![button(right, false)]);
            assert_eq!(app.layout.capture_mode, Mode::Video);
            assert!(!app.photo_route);
            assert_eq!(app.layout.test_capture_count, 0);
            let center = app.layout.test_shutter.unwrap().center();
            let left = center - egui::vec2(48., 0.);
            render(&mut app, vec![Event::PointerMoved(center)]);
            render(&mut app, vec![button(center, true)]);
            render(&mut app, vec![Event::PointerMoved(left)]);
            render(&mut app, vec![button(left, false)]);
            assert_eq!(app.layout.capture_mode, Mode::Photo);
            assert!(app.photo_route);
            assert_eq!(app.layout.test_capture_count, 0);
            let center = app.layout.test_shutter.unwrap().center();
            render(&mut app, vec![Event::PointerMoved(center)]);
            render(&mut app, vec![button(center, true)]);
            render(&mut app, vec![button(center, false)]);
            assert_eq!(app.layout.test_capture_count, 1);
        }
    }
    #[test]
    fn controls_stay_within_the_actual_fitted_camera_image() {
        for (w, h) in [(100., 140.), (320., 180.), (250., 440.), (960., 540.)] {
            let img = egui::Rect::from_min_size(egui::pos2(50., 75.), egui::vec2(w, h));
            let shutter = shutter_layout(img).unwrap();
            assert!((img.center().x - shutter.center().x).abs() < 0.01);
            assert!(img.contains_rect(shutter));
            assert!((shutter.bottom() - img.bottom() + 9.).abs() < 0.01);
        }
    }
}
