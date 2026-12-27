//! The interface in an HDR film's transfer curve.
//!
//! Where the display's planes have no transfer curve of their own
//! (`mediabox_platform::Stack::interface_in_film_curve`, i915), what they
//! hold goes on the wire as it is: over a PQ film an sRGB menu would be read
//! as PQ. While the link carries HDR the interface is therefore drawn into a
//! texture of its own, in sRGB as always, and a last pass writes it to the
//! scanned-out surface in the film's curve and BT.2020.
//!
//! White is 203 cd/m2, the reference white of ITU-R BT.2408: 0.58 in PQ,
//! 0.75 in HLG. The display controller then blends the interface over the
//! film in that curve, not in sRGB, and alpha cannot be kept as it is: half
//! black over white would come out nearly black. One alpha cannot be right
//! over every picture either. The pass keeps two exactly -- over black, and
//! over a grey of 100 cd/m2 -- and what is between them close: the colour is
//! what the pixel gives over black, and the alpha what is then missing over
//! that grey.
//!
//! Nothing here runs, and nothing is allocated, on a link that is not HDR.

use glow::HasContext;
use std::cell::{Cell, RefCell};
use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};

/// A film's transfer curve, by its infoframe's EOTF (CTA-861-G table 85).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Curve {
    Pq,
    Hlg,
}

impl Curve {
    pub fn of(eotf: u8) -> Self {
        if eotf == 3 { Curve::Hlg } else { Curve::Pq }
    }
}

/// The renderer draws to framebuffer 0, the window's. While its frame is for
/// `Pass`, that is the texture's.
static INSTEAD: AtomicU32 = AtomicU32::new(0);
static BIND: AtomicUsize = AtomicUsize::new(0);

type BindFramebuffer = unsafe extern "C" fn(u32, u32);

unsafe extern "C" fn bind(target: u32, which: u32) {
    // SAFETY: stored by `wrap` before this function's address was given out.
    let real: BindFramebuffer = unsafe { std::mem::transmute(BIND.load(Relaxed)) };
    let which = if which == 0 { INSTEAD.load(Relaxed) } else { which };
    // SAFETY: the driver's own function, with the caller's arguments.
    unsafe { real(target, which) }
}

/// The function the renderer is given for `name`.
pub fn wrap(name: &CStr, real: *const c_void) -> *const c_void {
    if name.to_bytes() != b"glBindFramebuffer" || real.is_null() {
        return real;
    }
    BIND.store(real as usize, Relaxed);
    bind as *const c_void
}

const VERTEX: &str = "#version 300 es
void main() {
    vec2 at = vec2(float((gl_VertexID & 1) << 2), float((gl_VertexID & 2) << 1));
    gl_Position = vec4(at - 1.0, 0.0, 1.0);
}";

/// Every step is a published one: sRGB (IEC 61966-2-1), BT.709 to BT.2020
/// (BT.2087), PQ (ST 2084), HLG with its 1000 cd/m2 system gamma of 1.2
/// undone (BT.2100 table 5; 0.2648 is (203/1000)^(1/1.2)).
const FRAGMENT: &str = "#version 300 es
precision highp float;
uniform sampler2D frame;
uniform bool hlg;
out vec4 wire;

const vec3 LUMA = vec3(0.2627, 0.6780, 0.0593);
const mat3 WIDE = mat3(0.6274, 0.0691, 0.0164, 0.3293, 0.9195, 0.0880, 0.0433, 0.0114, 0.8956);

vec3 light(vec3 c) {
    c = clamp(c, 0.0, 1.0);
    return mix(c / 12.92, pow((c + 0.055) / 1.055, vec3(2.4)), step(0.04045, c));
}

// `lin`: 1 is the interface's white, BT.2020.
vec3 curve(vec3 lin) {
    if (hlg) {
        float y = max(dot(lin, LUMA), 1e-6);
        vec3 e = 0.2648 * lin * pow(y, 1.0 / 1.2 - 1.0);
        return mix(sqrt(3.0 * e), 0.17883277 * log(max(12.0 * e - 0.28466892, 1e-6)) + 0.55991073, step(1.0 / 12.0, e));
    }
    vec3 y = pow(lin * 0.0203, vec3(0.1593017578125));
    return pow((0.8359375 + 18.8515625 * y) / (1.0 + 18.6875 * y), vec3(78.84375));
}

vec3 grey(float code) { return curve(light(vec3(code))); }

void main() {
    // Premultiplied, as it is drawn.
    vec4 drawn = texelFetch(frame, ivec2(gl_FragCoord.xy), 0);
    if (drawn.a == 0.0 && drawn.rgb == vec3(0.0)) {
        wire = vec4(0.0);
        return;
    }
    vec3 over_black = curve(WIDE * light(drawn.rgb));
    // 100 cd/m2 in the interface's own coding, and what the pixel makes of it.
    const float GREY = 0.7294;
    float code = dot(drawn.rgb, vec3(0.2126, 0.7152, 0.0722));
    float over_grey = grey(code + (1.0 - drawn.a) * GREY).g;
    float through = clamp((over_grey - grey(code).g) / grey(GREY).g, 0.0, 1.0);
    // Eight bits leave 126 codes of the interface's 256 greys: the step
    // between two is broken up (interleaved gradient noise, one code wide).
    float noise = fract(52.9829189 * fract(dot(gl_FragCoord.xy, vec2(0.06711056, 0.00583715)))) - 0.5;
    vec3 rounded = over_black + noise / 255.0 * step(0.004, over_black);
    wire = vec4(rounded, drawn.a >= 1.0 ? 1.0 : 1.0 - through);
}";

struct Target {
    size: (u32, u32),
    framebuffer: glow::Framebuffer,
    texture: glow::Texture,
    stencil: glow::Renderbuffer,
}

pub struct Pass {
    gl: glow::Context,
    program: glow::Program,
    hlg: Option<glow::UniformLocation>,
    vertices: glow::VertexArray,
    target: RefCell<Option<Target>>,
    curve: Cell<Option<Curve>>,
}

impl Pass {
    /// With the context current. `load`: the driver's functions, not `wrap`'s.
    pub fn new(load: impl Fn(&CStr) -> *const c_void) -> Result<Self, String> {
        // SAFETY: the loader is the current context's own; every object made
        // is this context's, which outlives the renderer that owns the pass.
        unsafe {
            let gl = glow::Context::from_loader_function_cstr(|name| load(name));
            if gl.version().major < 3 {
                return Err(format!("GLES {}.{}", gl.version().major, gl.version().minor));
            }
            let program = gl.create_program()?;
            for (kind, source) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, FRAGMENT)] {
                let shader = gl.create_shader(kind)?;
                gl.shader_source(shader, source);
                gl.compile_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    return Err(gl.get_shader_info_log(shader));
                }
                gl.attach_shader(program, shader);
                gl.delete_shader(shader);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                return Err(gl.get_program_info_log(program));
            }
            let hlg = gl.get_uniform_location(program, "hlg");
            let vertices = gl.create_vertex_array()?;
            Ok(Self { gl, program, hlg, vertices, target: RefCell::new(None), curve: Cell::new(None) })
        }
    }

    /// The frame about to be drawn is for `curve`, `size` pixels large; `None`
    /// is the window's own, as if this were not here.
    pub fn begin(&self, curve: Option<Curve>, size: (u32, u32)) -> Result<(), String> {
        let wanted = curve.map(|_| size);
        if self.target.borrow().as_ref().map(|target| target.size) != wanted {
            self.drop_target();
            if let Some(size) = wanted {
                *self.target.borrow_mut() = Some(self.make_target(size)?);
            }
        }
        self.curve.set(curve);
        let target = self.target.borrow().as_ref().map(|target| target.framebuffer);
        let name = target.map_or(0, |framebuffer| framebuffer.0.get());
        if INSTEAD.swap(name, Relaxed) != name || name != 0 {
            // SAFETY: a framebuffer of this context, or its window's.
            unsafe { self.gl.bind_framebuffer(glow::FRAMEBUFFER, target) };
        }
        Ok(())
    }

    /// The frame is drawn: into the window's surface with it, in its curve.
    /// Which that was.
    pub fn end(&self) -> Option<Curve> {
        let curve = self.curve.get()?;
        let target = self.target.borrow();
        let target = target.as_ref()?;
        let gl = &self.gl;
        // What the renderer left set is as it was when this returns.
        let _kept = crate::spatial::gl::Kept::of(gl);
        // SAFETY: this context's own objects; three vertices with no buffer.
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            for off in [glow::SCISSOR_TEST, glow::STENCIL_TEST, glow::DEPTH_TEST, glow::CULL_FACE, glow::BLEND] {
                gl.disable(off);
            }
            gl.color_mask(true, true, true, true);
            gl.viewport(0, 0, target.size.0 as i32, target.size.1 as i32);
            gl.use_program(Some(self.program));
            gl.uniform_1_i32(self.hlg.as_ref(), i32::from(curve == Curve::Hlg));
            gl.bind_vertex_array(Some(self.vertices));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(target.texture));
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
        Some(curve)
    }

    fn make_target(&self, (width, height): (u32, u32)) -> Result<Target, String> {
        let gl = &self.gl;
        let (w, h) = (width as i32, height as i32);
        let _kept = crate::spatial::gl::Kept::of(gl);
        // SAFETY: as in `new`.
        unsafe {
            let texture = gl.create_texture()?;
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, w, h);
            for (name, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::NEAREST),
                (glow::TEXTURE_MAG_FILTER, glow::NEAREST),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
            }
            // The renderer fills its paths through the stencil.
            let stencil = gl.create_renderbuffer()?;
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(stencil));
            gl.renderbuffer_storage(glow::RENDERBUFFER, glow::DEPTH24_STENCIL8, w, h);
            let framebuffer = gl.create_framebuffer()?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(texture), 0);
            gl.framebuffer_renderbuffer(glow::FRAMEBUFFER, glow::DEPTH_STENCIL_ATTACHMENT, glow::RENDERBUFFER, Some(stencil));
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            let target = Target { size: (width, height), framebuffer, texture, stencil };
            if status != glow::FRAMEBUFFER_COMPLETE {
                self.delete(&target);
                return Err(format!("the {width}x{height} framebuffer is incomplete ({status:#x})"));
            }
            Ok(target)
        }
    }

    fn delete(&self, target: &Target) {
        // SAFETY: made by `make_target` in this context, deleted once.
        unsafe {
            self.gl.delete_framebuffer(target.framebuffer);
            self.gl.delete_texture(target.texture);
            self.gl.delete_renderbuffer(target.stencil);
        }
    }

    fn drop_target(&self) {
        if let Some(target) = self.target.borrow_mut().take() {
            self.delete(&target);
        }
    }
}
