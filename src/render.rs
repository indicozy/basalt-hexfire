//! The fire renderer (glow, GLES 3.0): the web experts GL pass, ported. Two instanced draws per frame: the
//! bodies, then the glow added over them. The look's constants come from the scene's Style.
//! The fire state goes to the GPU as the dirty range only; the base levels go whole when they changed.
use glow::HasContext;

use crate::fire::{clamp01, Store, GEOM, RADIUS};
use crate::scene::{Style, MAX_STOPS};

/// The clear colour, #090B0D, opaque.
const CLEAR_RGB: [u8; 3] = [0x09, 0x0B, 0x0D];
/// Bytes per cell of the fire buffer: from, to, time (f32 each).
const FIRE_STRIDE: i32 = 12;
/// Vertices of the hexagon: six triangles from the centre.
const HEX_VERTS: i32 = 18;

const VS_SRC: &str = r#"#version 300 es
precision highp float;
layout(location = 0) in vec2 aCorner;
layout(location = 1) in vec2 aCentre;
layout(location = 2) in vec4 aInfo;     // long-run use, parity of the layer, unused
layout(location = 3) in vec3 aFire;
uniform vec2 uView;
uniform float uNow;
uniform float uRg;
uniform float uGlow;
uniform vec4 uCurve;                    // rise, fast, slow (ms), share of the fast part
uniform float uCut;
uniform float uGlowAt;
uniform vec3 uIdle;
uniform vec3 uTint;
uniform float uParity;
out vec2 vLocal;
out vec3 vBase;
out float vHeat;
// the fire curve: f = from, to, time of the pick (ms since the epoch); the same as Curve::at
float fire(vec3 f, float now) {
  float x = max(now - f.z, 0.0);
  if (x < uCurve.x) return f.x + (f.y - f.x) * (1.0 - pow(1.0 - x / uCurve.x, 3.0));
  float u = x - uCurve.x;
  float h = f.y * (uCurve.w * exp(-u / uCurve.y) + (1.0 - uCurve.w) * exp(-u / uCurve.z));
  return h < uCut ? 0.0 : min(h, 1.0);
}
void main() {
  float h = fire(aFire, uNow);
  vLocal = aCorner * uRg;
  vHeat = h;
  vBase = uIdle + uTint * aInfo.x + vec3(uParity * step(0.5, aInfo.y));
  if (uGlow > 0.5 && h <= uGlowAt) {                 // no glow for this cell: a point off the screen
    gl_Position = vec4(2.0, 2.0, 0.0, 1.0);
    return;
  }
  vec2 p = aCentre + aCorner * uRg;
  gl_Position = vec4(p.x / uView.x * 2.0 - 1.0, 1.0 - p.y / uView.y * 2.0, 0.0, 1.0);
}
"#;

const FS_SRC: &str = r#"#version 300 es
precision highp float;
in vec2 vLocal;
in vec3 vBase;
in float vHeat;
uniform float uR;
uniform float uHalo;
uniform float uGlow;
uniform float uGlowGain;
uniform float uGlowFrom;
uniform float uMix;
uniform float uFade;
uniform vec3 uStopCol[8];
uniform float uStopPos[8];
out vec4 o;
vec3 heat(float t) {
  if (t <= uStopPos[0]) return uStopCol[0];
  for (int k = 1; k < 8; k++) {
    if (t <= uStopPos[k]) return mix(uStopCol[k - 1], uStopCol[k], (t - uStopPos[k - 1]) / max(uStopPos[k] - uStopPos[k - 1], 1e-5));
  }
  return uStopCol[7];
}
void main() {
  vec2 q = abs(vLocal);
  float d = max(q.x, 0.5 * q.x + 0.8660254 * q.y) - 0.8660254 * uR;   // signed distance to a pointy-top hexagon
  if (uGlow > 0.5) {                                                  // pass 2: the glow, only outside the edge, added
    if (d <= 0.0) discard;
    float k = smoothstep(uGlowFrom, 1.0, vHeat) * exp(-d / uHalo) * uGlowGain;
    o = vec4(heat(vHeat) * k, k) * uFade;
    return;
  }
  float aa = max(fwidth(d), 1e-4);
  float cov = clamp(0.5 - d / aa, 0.0, 1.0);
  float w = clamp(vHeat / uMix, 0.0, 1.0);                             // the last embers melt into the cell at rest
  o = vec4(mix(vBase, heat(vHeat), w), 1.0) * cov * uFade;
}
"#;

/// The bytes of a slice of f32 (no padding, read only).
fn f32_bytes(v: &[f32]) -> &[u8] {
    // SAFETY: f32 has no padding and no invalid bit patterns; the length is the slice's own byte length.
    unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), std::mem::size_of_val(v)) }
}

fn compile(gl: &glow::Context, kind: u32, src: &str) -> Result<glow::NativeShader, String> {
    // SAFETY: a context is current; the shader is checked and returned to the caller to delete.
    unsafe {
        let sh = gl.create_shader(kind)?;
        gl.shader_source(sh, src);
        gl.compile_shader(sh);
        if !gl.get_shader_compile_status(sh) {
            return Err(format!("shader: {}", gl.get_shader_info_log(sh)));
        }
        Ok(sh)
    }
}

pub struct Renderer {
    prog: glow::NativeProgram,
    vao: glow::NativeVertexArray,
    corner: glow::NativeBuffer,
    centre: glow::NativeBuffer,
    fire: glow::NativeBuffer,
    info: glow::NativeBuffer,
    /// per cell: base level, parity of the layer, unused
    info_cpu: Vec<u8>,
    n: usize,
    w: u32,
    h: u32,
    pitch: f64,
    style: &'static Style,
    u_curve: Option<glow::NativeUniformLocation>,
    u_cut: Option<glow::NativeUniformLocation>,
    u_view: Option<glow::NativeUniformLocation>,
    u_now: Option<glow::NativeUniformLocation>,
    u_r: Option<glow::NativeUniformLocation>,
    u_halo: Option<glow::NativeUniformLocation>,
    u_glow: Option<glow::NativeUniformLocation>,
    u_rg: Option<glow::NativeUniformLocation>,
    u_fade: Option<glow::NativeUniformLocation>,
}

impl Renderer {
    /// Frees the program, the vertex array and the buffers. The renderer is not drawn with after this.
    pub fn delete(&self, gl: &glow::Context) {
        // SAFETY: the objects were made by this context (in new), and nothing draws with them after this.
        unsafe {
            gl.delete_program(self.prog);
            gl.delete_vertex_array(self.vao);
            for b in [self.corner, self.centre, self.info, self.fire] {
                gl.delete_buffer(b);
            }
        }
    }

    /// Builds the program and buffers for a `w` x `h` frame. `centres` holds the cell centres in pixels of the
    /// frame (index layer * E + e), `pitch` the cell pitch. The whole fire state goes up once, and its dirty
    /// flag is cleared.
    pub fn new(
        gl: &glow::Context,
        (w, h): (u32, u32),
        pitch: f64,
        centres: &[[f32; 2]],
        store: &mut Store,
        style: &'static Style,
        layers: u32,
    ) -> Result<Renderer, String> {
        let n = centres.len();
        if n != store.n {
            return Err(format!("renderer: {n} centres for {} cells", store.n));
        }
        let vs = compile(gl, glow::VERTEX_SHADER, VS_SRC)?;
        let fs = compile(gl, glow::FRAGMENT_SHADER, FS_SRC)?;
        // SAFETY: a context is current; every object is created here, checked, and owned by the Renderer.
        unsafe {
            let prog = gl.create_program()?;
            gl.attach_shader(prog, vs);
            gl.attach_shader(prog, fs);
            gl.link_program(prog);
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            if !gl.get_program_link_status(prog) {
                return Err(format!("program: {}", gl.get_program_info_log(prog)));
            }
            gl.use_program(Some(prog));
            let loc = |name: &str| gl.get_uniform_location(prog, name);

            // the look's uniforms; the stops past the last repeat it
            let mut stop_col = [0f32; 3 * MAX_STOPS];
            let mut stop_pos = [0f32; MAX_STOPS];
            for k in 0..MAX_STOPS {
                let (pos, col) = style.stops[k.min(style.stops.len() - 1)];
                stop_pos[k] = pos;
                for j in 0..3 {
                    stop_col[3 * k + j] = col[j] / 255.0;
                }
            }
            gl.uniform_3_f32_slice(loc("uStopCol").as_ref(), &stop_col);
            gl.uniform_1_f32_slice(loc("uStopPos").as_ref(), &stop_pos);
            let [r, g, b] = style.idle.map(|c| c / 255.0);
            gl.uniform_3_f32(loc("uIdle").as_ref(), r, g, b);
            gl.uniform_3_f32(loc("uTint").as_ref(), style.tint[0], style.tint[1], style.tint[2]);
            for (name, v) in [
                ("uParity", style.parity),
                ("uMix", style.mix),
                ("uGlowAt", style.glow_at),
                ("uGlowFrom", style.glow_at),
                ("uGlowGain", style.glow_gain),
            ] {
                gl.uniform_1_f32(loc(name).as_ref(), v);
            }

            let vao = gl.create_vertex_array()?;
            gl.bind_vertex_array(Some(vao));

            // six triangles from the centre, unit circumradius
            let mut corner = Vec::with_capacity(2 * HEX_VERTS as usize);
            for k in 0..6 {
                let a0 = std::f32::consts::PI / 180.0 * (-90.0 + 60.0 * k as f32);
                let a1 = a0 + std::f32::consts::PI / 3.0;
                corner.extend_from_slice(&[0.0, 0.0, a0.cos(), a0.sin(), a1.cos(), a1.sin()]);
            }
            let corner_buf = gl.create_buffer()?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(corner_buf));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, f32_bytes(&corner), glow::STATIC_DRAW);
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 0, 0);

            let centre_buf = gl.create_buffer()?;
            let flat: Vec<f32> = centres.iter().flatten().copied().collect();
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(centre_buf));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, f32_bytes(&flat), glow::STATIC_DRAW);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 0, 0);
            gl.vertex_attrib_divisor(1, 1);

            let info = gl.create_buffer()?;
            let info_cpu: Vec<u8> = {
                let l = layers.max(1) as usize;
                let e = (n / l).max(1);
                (0..n).flat_map(|p| [0, ((p / e) & 1) as u8 * 255, 0, 0]).collect()
            };
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(info));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, &info_cpu, glow::DYNAMIC_DRAW);
            gl.enable_vertex_attrib_array(2);
            gl.vertex_attrib_pointer_f32(2, 4, glow::UNSIGNED_BYTE, true, 0, 0);
            gl.vertex_attrib_divisor(2, 1);

            let fire = gl.create_buffer()?;
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(fire));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, f32_bytes(&store.fl), glow::DYNAMIC_DRAW);
            gl.enable_vertex_attrib_array(3);
            gl.vertex_attrib_pointer_f32(3, 3, glow::FLOAT, false, 0, 0);
            gl.vertex_attrib_divisor(3, 1);
            let _ = store.take();

            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            Ok(Renderer {
                prog,
                vao,
                corner: corner_buf,
                centre: centre_buf,
                fire,
                info,
                info_cpu,
                n,
                w,
                h,
                pitch,
                style,
                u_curve: loc("uCurve"),
                u_cut: loc("uCut"),
                u_view: loc("uView"),
                u_now: loc("uNow"),
                u_r: loc("uR"),
                u_halo: loc("uHalo"),
                u_glow: loc("uGlow"),
                u_rg: loc("uRg"),
                u_fade: loc("uFade"),
            })
        }
    }

    /// The base level per cell, 0..1 (index layer * E + e): the info buffer, whole.
    pub fn upload_base(&mut self, gl: &glow::Context, base: &[f32]) {
        for (i, &lv) in base.iter().take(self.n).enumerate() {
            self.info_cpu[4 * i] = (clamp01(f64::from(lv)) * 255.0).round() as u8;
        }
        // SAFETY: a context is current and info belongs to it; the buffer was sized for n cells.
        unsafe {
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.info));
            gl.buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, &self.info_cpu);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }
    }

    /// Sends the fire state's dirty range (or all of it after a rebase) to the GPU.
    fn upload_fire(&self, gl: &glow::Context, store: &mut Store) {
        let d = store.take();
        // SAFETY: a context is current and fire belongs to it; each range lies within the n cells.
        unsafe {
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.fire));
            if d.full {
                gl.buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, 0, f32_bytes(&store.fl));
            } else if d.hi >= d.lo as isize {
                let (lo, hi) = (d.lo, d.hi as usize);
                let bytes = f32_bytes(&store.fl[3 * lo..3 * (hi + 1)]);
                gl.buffer_sub_data_u8_slice(glow::ARRAY_BUFFER, FIRE_STRIDE * lo as i32, bytes);
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }
    }

    /// Draws the frame at `now` (ms) into the bound framebuffer, multiplied by `fade`: the clear, the bodies,
    /// then the glow added over them.
    pub fn draw(&self, gl: &glow::Context, store: &mut Store, now: f64, fade: f32) {
        self.upload_fire(gl, store);
        let r = (self.pitch * RADIUS) as f32;
        // SAFETY: a context is current; the program, vao and uniform locations were made by this context.
        unsafe {
            gl.viewport(0, 0, self.w as i32, self.h as i32);
            gl.clear_color(
                f32::from(CLEAR_RGB[0]) / 255.0,
                f32::from(CLEAR_RGB[1]) / 255.0,
                f32::from(CLEAR_RGB[2]) / 255.0,
                1.0,
            );
            gl.clear(glow::COLOR_BUFFER_BIT);
            gl.use_program(Some(self.prog));
            gl.bind_vertex_array(Some(self.vao));
            gl.uniform_2_f32(self.u_view.as_ref(), self.w as f32, self.h as f32);
            gl.uniform_1_f32(self.u_now.as_ref(), (now - store.epoch) as f32);
            gl.uniform_1_f32(self.u_r.as_ref(), r);
            gl.uniform_1_f32(self.u_halo.as_ref(), self.style.halo * r);
            let c = store.curve;
            gl.uniform_4_f32(self.u_curve.as_ref(), c.rise as f32, c.fast as f32, c.slow as f32, c.fast_w as f32);
            gl.uniform_1_f32(self.u_cut.as_ref(), c.cut as f32);
            gl.uniform_1_f32(self.u_fade.as_ref(), fade);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.uniform_1_f32(self.u_glow.as_ref(), 0.0);
            gl.uniform_1_f32(self.u_rg.as_ref(), (r as f64 * GEOM) as f32);
            gl.draw_arrays_instanced(glow::TRIANGLES, 0, HEX_VERTS, self.n as i32);
            gl.blend_func(glow::ONE, glow::ONE);
            gl.uniform_1_f32(self.u_glow.as_ref(), 1.0);
            gl.uniform_1_f32(self.u_rg.as_ref(), r * self.style.geom);
            gl.draw_arrays_instanced(glow::TRIANGLES, 0, HEX_VERTS, self.n as i32);
            gl.disable(glow::BLEND);
            gl.bind_vertex_array(None);
        }
    }
}
