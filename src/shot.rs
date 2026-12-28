//! Offscreen target: an RGBA8 framebuffer that the renderer draws into; read back and written as a PNG.
use std::fs::File;
use std::io::BufWriter;

use glow::HasContext;

pub struct Target {
    fbo: glow::NativeFramebuffer,
    tex: glow::NativeTexture,
    pub w: u32,
    pub h: u32,
}

impl Target {
    pub fn new(gl: &glow::Context, w: u32, h: u32) -> Result<Target, String> {
        // SAFETY: a context is current; every object is created here and checked.
        unsafe {
            let tex = gl.create_texture()?;
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::NEAREST as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::NEAREST as i32);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w as i32,
                h as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            let fbo = gl.create_framebuffer()?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(tex), 0);
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            if status != glow::FRAMEBUFFER_COMPLETE {
                return Err(format!("framebuffer incomplete: 0x{status:x}"));
            }
            Ok(Target { fbo, tex, w, h })
        }
    }

    pub fn bind(&self, gl: &glow::Context) {
        // SAFETY: a context is current and fbo belongs to it.
        unsafe { gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo)) };
    }

    /// The frame as RGB bytes, top row first.
    pub fn read_rgb(&self, gl: &glow::Context) -> Vec<u8> {
        let (w, h) = (self.w as usize, self.h as usize);
        let mut rgba = vec![0u8; 4 * w * h];
        // SAFETY: fbo is bound for reading; the buffer holds w*h RGBA8 pixels.
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.fbo));
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            gl.read_pixels(
                0,
                0,
                self.w as i32,
                self.h as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut rgba)),
            );
        }
        let mut rgb = Vec::with_capacity(3 * w * h);
        for row in (0..h).rev() {
            for px in rgba[4 * w * row..4 * w * (row + 1)].chunks_exact(4) {
                rgb.extend_from_slice(&px[..3]);
            }
        }
        rgb
    }

    /// Frees the GL objects; the target must not be used after.
    pub fn delete(self, gl: &glow::Context) {
        // SAFETY: both objects were created by this context and are no longer used.
        unsafe {
            gl.delete_framebuffer(self.fbo);
            gl.delete_texture(self.tex);
        }
    }
}

/// Writes an 8-bit RGB PNG.
pub fn write_png(path: &str, w: u32, h: u32, rgb: &[u8]) -> Result<(), String> {
    if rgb.len() != 3 * w as usize * h as usize {
        return Err("write_png: wrong buffer size".into());
    }
    let file = File::create(path).map_err(|e| format!("{path}: {e}"))?;
    let mut enc = png::Encoder::new(BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| format!("{path}: {e}"))?;
    writer.write_image_data(rgb).map_err(|e| format!("{path}: {e}"))?;
    writer.finish().map_err(|e| format!("{path}: {e}"))?;
    Ok(())
}
