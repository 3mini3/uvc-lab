use crate::preview::{Frame, Nv12Meta};
use eframe::{
    egui, egui_glow,
    glow::{self, HasContext},
};
use std::sync::{Arc, Mutex};

struct Resources {
    program: glow::Program,
    vao: glow::VertexArray,
    y: glow::Texture,
    uv: glow::Texture,
    uniforms: [Option<glow::UniformLocation>; 6],
}
#[derive(Default)]
struct State {
    r: Option<Resources>,
    size: (i32, i32),
    last: Option<Arc<Frame>>,
    error: Option<String>,
    verified: bool,
    ms: f32,
}
#[derive(Default, Clone)]
pub struct Nv12(Arc<Mutex<State>>);

struct Color {
    kr: f32,
    kb: f32,
    y0: f32,
    ys: f32,
    cs: f32,
    offset: [f32; 2],
    desc: &'static str,
    known: bool,
}
fn color(meta: &Nv12Meta, height: usize) -> Color {
    let (kr, kb, desc, km) = match meta.matrix {
        Some(1) => (0.2126, 0.0722, "BT.709", true),
        Some(2) => (0.299, 0.114, "BT.601", true),
        Some(3) => (0.212, 0.087, "SMPTE 240M", true),
        Some(4 | 5) => (0.2627, 0.0593, "BT.2020 NCL", true),
        _ if height >= 720 => (0.2126, 0.0722, "estimated BT.709", false),
        _ => (0.299, 0.114, "estimated BT.601", false),
    };
    let (y0, ys, cs, k_range) = match meta.range {
        Some(1) => (0., 1., 1., true),
        Some(2) => (16. / 255., 255. / 219., 255. / 224., true),
        _ => (16. / 255., 255. / 219., 255. / 224., false),
    };
    // MF flags: horizontal cosited +0.5 luma samples, vertical cosited +0.5.
    // Other layouts (e.g. alternated chroma planes) are only approximated.
    let c = meta.chroma.unwrap_or_default();
    let cx = if c & 4 != 0 { 0.5 } else { 0. };
    let cy = if c & 2 != 0 { 0.5 } else { 0. };
    Color {
        kr,
        kb,
        y0,
        ys,
        cs,
        offset: [cx, cy],
        desc,
        known: km && k_range && c & 1 != 0,
    }
}
pub fn description(m: &Nv12Meta, height: usize) -> String {
    let c = color(m, height);
    let range = if c.y0 == 0. {
        "full"
    } else if m.range == Some(2) {
        "limited"
    } else {
        "estimated limited"
    };
    format!(
        "{} / {range} range / {}; MF matrix={:?} range={:?} chroma={:?} primaries={:?} transfer={:?}",
        c.desc,
        if c.known {
            "declared matrix/range/siting"
        } else {
            "estimated preview colors or siting"
        },
        m.matrix,
        m.range,
        m.chroma,
        m.primaries,
        m.transfer
    )
}
/// CPU photo encoding for native preview buffers. Match the preview matrix/range
/// defaults; nearest chroma samples suffice for the PNG, never for native recording.
pub fn photo_rgb(frame: &Frame) -> Result<std::borrow::Cow<'_, [u8]>, String> {
    let Some(meta) = frame.nv12.as_ref().or(frame.yuy2.as_ref()) else {
        return Ok(crate::gpu::packed_rgb(frame));
    };
    let w = frame.width;
    let h = frame.height;
    let n = w.checked_mul(h).ok_or("Frame is too large")?;
    let is_nv12 = frame.nv12.is_some();
    if w == 0 || h == 0 || w % 2 != 0 || (is_nv12 && h % 2 != 0) ||
        frame.rgb.len() != if is_nv12 { n + n / 2 } else { n * 2 }
    {
        return Err("Unexpected native frame layout".into());
    }
    let c = color(meta, h);
    let kg = 1.0 - c.kr - c.kb;
    let encode = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
    let mut out = Vec::with_capacity(n * 3);
    for y in 0..h {
        for x in 0..w {
            let (luma, u, v) = if is_nv12 {
                let uv = n + (y / 2) * w + (x & !1);
                (frame.rgb[y * w + x], frame.rgb[uv], frame.rgb[uv + 1])
            } else {
                let p = (y * w + (x & !1)) * 2;
                (frame.rgb[p + (x & 1) * 2], frame.rgb[p + 1], frame.rgb[p + 3])
            };
            let y = (f32::from(luma) / 255.0 - c.y0) * c.ys;
            let cb = (f32::from(u) - 128.0) / 255.0 * c.cs;
            let cr = (f32::from(v) - 128.0) / 255.0 * c.cs;
            let r = y + 2.0 * (1.0 - c.kr) * cr;
            let b = y + 2.0 * (1.0 - c.kb) * cb;
            let g = (y - c.kr * r - c.kb * b) / kg;
            out.extend_from_slice(&[encode(r), encode(g), encode(b)]);
        }
    }
    Ok(std::borrow::Cow::Owned(out))
}

impl Nv12 {
    pub fn error(&self) -> Option<String> {
        self.0.lock().unwrap().error.clone()
    }
    pub fn ms(&self) -> f32 {
        self.0.lock().unwrap().ms
    }
    pub fn verified(&self) -> bool {
        self.0.lock().unwrap().verified
    }
    pub fn paint(&self, ui: &mut egui::Ui, rect: egui::Rect, frame: Arc<Frame>, verify: bool) {
        let me = self.clone();
        let ctx = ui.ctx().clone();
        ui.painter().add(egui::PaintCallback {
            rect,
            callback: Arc::new(egui_glow::CallbackFn::new(move |info, painter| {
                let mut s = me.0.lock().unwrap();
                if s.error.is_some() {
                    return;
                }
                let v = info.viewport_in_pixels();
                if let Err(e) = unsafe {
                    s.draw(
                        painter.gl(),
                        &frame,
                        (v.left_px, v.from_bottom_px, v.width_px, v.height_px),
                        verify,
                    )
                } {
                    s.error = Some(e);
                    ctx.request_repaint();
                }
            })),
        });
    }
    pub fn release(&self, gl: &glow::Context) {
        let mut s = self.0.lock().unwrap();
        s.last = None;
        if let Some(r) = s.r.take() {
            unsafe {
                gl.delete_texture(r.y);
                gl.delete_texture(r.uv);
                gl.delete_program(r.program);
                gl.delete_vertex_array(r.vao)
            }
        }
    }
}
unsafe fn texture(
    gl: &glow::Context,
    t: glow::Texture,
    format: u32,
    w: i32,
    h: i32,
    data: &[u8],
    new: bool,
) {
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(t));
        if new {
            for (p, v) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, p, v as i32);
            }
            let internal = if format == glow::RGBA {
                glow::RGBA8
            } else if format == glow::RED {
                glow::R8
            } else {
                glow::RG8
            };
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                internal as i32,
                w,
                h,
                0,
                format,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(data)),
            );
        } else {
            gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                0,
                0,
                w,
                h,
                format,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(data)),
            );
        }
    }
}
const VS: &str = "#version 130\nout vec2 tex;void main(){vec2 p=vec2(float((gl_VertexID<<1)&2),float(gl_VertexID&2));gl_Position=vec4(p*2.0-1.0,0,1);tex=vec2(p.x,1.0-p.y);}";
const FS: &str = "#version 130\nin vec2 tex;out vec4 pixel;uniform sampler2D ty,tc;uniform vec4 coeff;uniform vec3 decode;uniform vec2 shift;uniform int is_yuy2;void main(){float luma;vec2 uv;if(is_yuy2!=0){ivec2 size=textureSize(ty,0);ivec2 pos=clamp(ivec2(tex*vec2(size.x*2,size.y)),ivec2(0),ivec2(size.x*2-1,size.y-1));vec4 pair_value=texelFetch(ty,ivec2(pos.x/2,pos.y),0);luma=(pos.x%2==0)?pair_value.r:pair_value.b;uv=texture(ty,tex+shift).ga;}else{luma=texture(ty,tex).r;uv=texture(tc,tex+shift).rg;}float y=(luma-decode.x)*decode.y;vec2 c=(uv-vec2(128.0/255.0))*decode.z;pixel=vec4(clamp(vec3(y+coeff.x*c.y,y-coeff.y*c.x-coeff.z*c.y,y+coeff.w*c.x),0.,1.),1.);}";
impl Resources {
    unsafe fn new(gl: &glow::Context) -> Result<Self, String> {
        unsafe {
            let program = gl.create_program()?;
            let mut compiled = Vec::new();
            let compile = (|| {
                for (kind, src) in [(glow::VERTEX_SHADER, VS), (glow::FRAGMENT_SHADER, FS)] {
                    let sh = gl.create_shader(kind)?;
                    compiled.push(sh);
                    gl.shader_source(sh, src);
                    gl.compile_shader(sh);
                    if !gl.get_shader_compile_status(sh) {
                        return Err(gl.get_shader_info_log(sh));
                    }
                    gl.attach_shader(program, sh);
                }
                gl.link_program(program);
                if !gl.get_program_link_status(program) {
                    return Err(gl.get_program_info_log(program));
                }
                let vao = gl.create_vertex_array()?;
                let y = match gl.create_texture() {
                    Ok(t) => t,
                    Err(e) => {
                        gl.delete_vertex_array(vao);
                        return Err(e);
                    }
                };
                let uv = match gl.create_texture() {
                    Ok(t) => t,
                    Err(e) => {
                        gl.delete_vertex_array(vao);
                        gl.delete_texture(y);
                        return Err(e);
                    }
                };
                Ok(Self {
                    program,
                    vao,
                    y,
                    uv,
                    uniforms: ["ty", "tc", "coeff", "decode", "shift", "is_yuy2"]
                        .map(|n| gl.get_uniform_location(program, n)),
                })
            })();
            for sh in compiled {
                gl.delete_shader(sh)
            }
            if compile.is_err() {
                gl.delete_program(program)
            }
            compile
        }
    }
}
impl State {
    unsafe fn draw(
        &mut self,
        gl: &glow::Context,
        f: &Arc<Frame>,
        v: (i32, i32, i32, i32),
        verify: bool,
    ) -> Result<(), String> {
        unsafe {
            if gl.version().is_embedded || gl.version().major < 3 {
                return Err("Native YUV preview requires desktop OpenGL 3".into());
            }
            let packed = f.yuy2.is_some();
            let m = f
                .nv12
                .as_ref()
                .or(f.yuy2.as_ref())
                .ok_or("Missing YUV metadata record")?;
            let n = f
                .width
                .checked_mul(f.height)
                .ok_or("NV12 dimensions overflow")?;
            if n == 0
                || f.width % 2 != 0
                || (!packed && f.height % 2 != 0)
                || (if packed {
                    n.checked_mul(2)
                } else {
                    n.checked_add(n / 2)
                }) != Some(f.rgb.len())
            {
                return Err("Invalid native YUV payload".into());
            }
            let w = i32::try_from(f.width).map_err(|_| "Invalid width")?;
            let h = i32::try_from(f.height).map_err(|_| "Invalid height")?;
            if self.r.is_none() {
                self.r = Some(Resources::new(gl)?)
            }
            let r = self.r.as_ref().unwrap();
            let old_active = gl.get_parameter_i32(glow::ACTIVE_TEXTURE);
            let old_unpack = gl.get_parameter_i32(glow::UNPACK_ALIGNMENT);
            gl.active_texture(glow::TEXTURE0);
            let old_y = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            gl.active_texture(glow::TEXTURE1);
            let old_uv = gl.get_parameter_texture(glow::TEXTURE_BINDING_2D);
            let srgb = gl.is_enabled(glow::FRAMEBUFFER_SRGB);
            let blend = gl.is_enabled(glow::BLEND);
            gl.disable(glow::FRAMEBUFFER_SRGB);
            gl.disable(glow::BLEND);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            let start = std::time::Instant::now();
            let new = self.last.as_ref().is_none_or(|last| !Arc::ptr_eq(last, f));
            let size = self.size != (w, h)
                || self
                    .last
                    .as_ref()
                    .is_some_and(|p| p.yuy2.is_some() != packed);
            gl.active_texture(glow::TEXTURE0);
            if new {
                if packed {
                    texture(gl, r.y, glow::RGBA, w / 2, h, &f.rgb, size)
                } else {
                    texture(gl, r.y, glow::RED, w, h, &f.rgb[..n], size)
                }
            } else {
                gl.bind_texture(glow::TEXTURE_2D, Some(r.y));
            }
            gl.active_texture(glow::TEXTURE1);
            if new {
                if !packed {
                    texture(gl, r.uv, glow::RG, w / 2, h / 2, &f.rgb[n..], size);
                }
                self.size = (w, h);
                self.last = Some(f.clone());
            } else {
                gl.bind_texture(glow::TEXTURE_2D, Some(r.uv));
            }
            if new {
                self.ms = start.elapsed().as_secs_f32() * 1e3;
            }
            let c = color(m, f.height);
            let kg = 1. - c.kr - c.kb;
            gl.use_program(Some(r.program));
            gl.bind_vertex_array(Some(r.vao));
            let u = |i: usize| r.uniforms[i].as_ref();
            gl.uniform_1_i32(u(0), 0);
            gl.uniform_1_i32(u(1), 1);
            gl.uniform_1_i32(u(5), i32::from(packed));
            gl.uniform_4_f32(
                u(2),
                2. * (1. - c.kr),
                2. * c.kb * (1. - c.kb) / kg,
                2. * c.kr * (1. - c.kr) / kg,
                2. * (1. - c.kb),
            );
            gl.uniform_3_f32(u(3), c.y0, c.ys, c.cs);
            gl.uniform_2_f32(u(4), c.offset[0] / w as f32, c.offset[1] / h as f32);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            let mut error = None;
            if verify && !self.verified {
                for (xp, yp, expect) in [
                    (v.0 + v.2 / 8, v.1 + 7 * v.3 / 8, [0, 0, 0, 255]),
                    (v.0 + v.2 / 8, v.1 + v.3 / 8, [255, 255, 255, 255]),
                    (v.0 + 7 * v.2 / 8, v.1 + 7 * v.3 / 8, [255, 0, 0, 255]),
                ] {
                    let mut out = [0u8; 4];
                    gl.read_pixels(
                        xp,
                        yp,
                        1,
                        1,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelPackData::Slice(Some(&mut out)),
                    );
                    if out.iter().zip(expect).any(|(a, b)| a.abs_diff(b) > 3) {
                        error = Some(format!("GPU NV12 fixture expected {expect:?}, got {out:?}"));
                    }
                }
                self.verified = error.is_none();
            }
            gl.bind_texture(glow::TEXTURE_2D, old_uv);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, old_y);
            gl.active_texture(old_active as u32);
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, old_unpack);
            if srgb {
                gl.enable(glow::FRAMEBUFFER_SRGB)
            }
            if blend {
                gl.enable(glow::BLEND)
            }
            let status = gl.get_error();
            if let Some(e) = error {
                return Err(e);
            }
            if status != glow::NO_ERROR {
                return Err(format!("Native YUV GL error 0x{status:04X}"));
            }
            Ok(())
        }
    }
}
#[test]
fn color_mapping_defaults_explicit_and_respects_declared_values() {
    let m = Nv12Meta {
        matrix: None,
        range: None,
        chroma: None,
        primaries: None,
        transfer: None,
    };
    let k = color(&m, 1440);
    assert_eq!(k.kr, 0.2126);
    assert!(!k.known);
    let m = Nv12Meta {
        matrix: Some(2),
        range: Some(1),
        chroma: Some(5),
        ..m
    };
    let k = color(&m, 1440);
    assert_eq!(k.kr, 0.299);
    assert_eq!(k.y0, 0.);
    assert_eq!(k.offset, [0.5, 0.]);
    assert!(k.known);
}
