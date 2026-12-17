use crate::preview::Frame;
use eframe::{
    egui, egui_glow,
    glow::{self, HasContext},
};
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

#[derive(Default)]
struct State {
    tex: Option<glow::Texture>,
    fbo: Option<glow::Framebuffer>,
    size: (i32, i32),
    token: Option<Arc<Frame>>,
    failed: Option<String>,
    cpu_ms: f32,
    verified: bool,
}
#[derive(Clone, Default)]
pub struct Gpu(Arc<Mutex<State>>);
impl Gpu {
    pub fn failure(&self) -> Option<String> {
        self.0.lock().unwrap().failed.clone()
    }
    pub fn painted(&self) -> bool {
        let s = self.0.lock().unwrap();
        s.failed.is_none() && s.verified
    }
    pub fn cpu_ms(&self) -> f32 {
        self.0.lock().unwrap().cpu_ms
    }
    pub fn paint(&self, ui: &mut egui::Ui, rect: egui::Rect, frame: Arc<Frame>, verify: bool) {
        let gpu = self.clone();
        let ctx = ui.ctx().clone();
        ui.painter().add(egui::PaintCallback {
            rect,
            callback: Arc::new(egui_glow::CallbackFn::new(move |info, painter| {
                let mut s = gpu.0.lock().unwrap();
                if s.failed.is_some() {
                    return;
                }
                let v = info.viewport_in_pixels();
                if v.width_px < 1 || v.height_px < 1 {
                    return;
                }
                if let Err(e) = unsafe {
                    s.paint(
                        painter.gl(),
                        &frame,
                        (v.left_px, v.from_bottom_px, v.width_px, v.height_px),
                        verify,
                    )
                } {
                    s.failed = Some(e);
                    ctx.request_repaint();
                }
            })),
        });
    }
    pub fn release(&self, gl: &glow::Context) {
        let mut s = self.0.lock().unwrap();
        unsafe {
            if let Some(t) = s.tex.take() {
                gl.delete_texture(t)
            }
            if let Some(f) = s.fbo.take() {
                gl.delete_framebuffer(f)
            }
        }
        s.token = None;
    }
}
impl State {
    unsafe fn paint(
        &mut self,
        gl: &glow::Context,
        frame: &Arc<Frame>,
        vp: (i32, i32, i32, i32),
        verify: bool,
    ) -> Result<(), String> {
        unsafe {
            if gl.version().is_embedded || gl.version().major < 3 {
                return Err("Desktop GL 3 required for direct BGRA".into());
            }
            let w = i32::try_from(frame.width).map_err(|e| e.to_string())?;
            let h = i32::try_from(frame.height).map_err(|e| e.to_string())?;
            if w <= 0
                || h <= 0
                || frame
                    .width
                    .checked_mul(frame.height)
                    .and_then(|n| n.checked_mul(4))
                    != Some(frame.rgb.len())
            {
                return Err("Invalid packed BGRA frame".into());
            }
            let upload = self
                .token
                .as_ref()
                .is_none_or(|last| !Arc::ptr_eq(last, frame));
            let old_read = gl.get_parameter_framebuffer(glow::READ_FRAMEBUFFER_BINDING);
            let old_draw = gl.get_parameter_framebuffer(glow::DRAW_FRAMEBUFFER_BINDING);
            let old_tex = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            let old_unpack = gl.get_parameter_i32(glow::UNPACK_ALIGNMENT);
            let result = (|| {
                let (tex, fbo) = match (self.tex, self.fbo) {
                    (Some(t), Some(f)) => (t, f),
                    _ => {
                        let t = gl.create_texture()?;
                        let f = match gl.create_framebuffer() {
                            Ok(f) => f,
                            Err(e) => {
                                gl.delete_texture(t);
                                return Err(e);
                            }
                        };
                        self.tex = Some(t);
                        self.fbo = Some(f);
                        (t, f)
                    }
                };
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                if upload {
                    let t = Instant::now();
                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                    if self.size != (w, h) {
                        // RGB8 discards the undefined camera X byte; reads return alpha 1.
                        gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            glow::RGB8 as i32,
                            w,
                            h,
                            0,
                            glow::BGRA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(&frame.rgb)),
                        );
                        gl.framebuffer_texture_2d(
                            glow::READ_FRAMEBUFFER,
                            glow::COLOR_ATTACHMENT0,
                            glow::TEXTURE_2D,
                            Some(tex),
                            0,
                        );
                        if gl.check_framebuffer_status(glow::READ_FRAMEBUFFER)
                            != glow::FRAMEBUFFER_COMPLETE
                        {
                            return Err("BGRA framebuffer incomplete".into());
                        }
                        self.size = (w, h);
                    } else {
                        gl.tex_sub_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            0,
                            0,
                            w,
                            h,
                            glow::BGRA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(&frame.rgb)),
                        );
                    }
                    self.cpu_ms = t.elapsed().as_secs_f32() * 1e3;
                    self.token = Some(frame.clone());
                }
                let (x, y, dw, dh) = vp;
                // The owned camera buffer is top-down; reverse source Y at presentation.
                gl.blit_framebuffer(
                    0,
                    h,
                    w,
                    0,
                    x,
                    y,
                    x + dw,
                    y + dh,
                    glow::COLOR_BUFFER_BIT,
                    glow::LINEAR,
                );
                if verify && !self.verified {
                    gl.bind_framebuffer(glow::READ_FRAMEBUFFER, old_draw);
                    for (py, expected) in [
                        (y + 3 * dh / 4, [255, 0, 0, 255]),
                        (y + dh / 4, [0, 0, 255, 255]),
                    ] {
                        let mut output = [0u8; 4];
                        gl.read_pixels(
                            x + dw / 4,
                            py,
                            1,
                            1,
                            glow::RGBA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelPackData::Slice(Some(&mut output)),
                        );
                        if output.iter().zip(expected).any(|(v, e)| v.abs_diff(e) > 2) {
                            return Err(format!(
                                "Synthetic top/bottom/opacity test got {output:?}, expected {expected:?}"
                            ));
                        }
                    }
                    self.verified = true;
                }
                let code = gl.get_error();
                if code != glow::NO_ERROR {
                    return Err(format!("Direct BGRA GL error 0x{code:04X}"));
                }
                Ok(())
            })();
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, old_unpack);
            gl.bind_texture(glow::TEXTURE_2D, old_tex);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, old_read);
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, old_draw);
            result
        }
    }
}
pub fn packed_rgb(f: &Frame) -> std::borrow::Cow<'_, [u8]> {
    if f.bgrx {
        std::borrow::Cow::Owned(
            f.rgb
                .chunks_exact(4)
                .flat_map(|p| [p[2], p[1], p[0]])
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(&f.rgb)
    }
}
#[test]
fn bgrx_export_ignores_alpha_and_preserves_order() {
    let frame = Frame {
        width: 2,
        height: 2,
        rgb: vec![3, 2, 1, 0, 6, 5, 4, 99, 9, 8, 7, 127, 12, 11, 10, 255].into(),
        bgrx: true,
        nv12: None,
        yuy2: None,
        sequence: 1,
        captured: Instant::now(),
        timestamp_100ns: 0,
    };
    assert_eq!(
        &*packed_rgb(&frame),
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
    );
}
