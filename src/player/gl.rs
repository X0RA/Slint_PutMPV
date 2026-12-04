// FBO + Texture helper for mpv rendering into a Slint OpenGL texture.
// Ported from maurges/slint-mpv-widget src/gl.rs (MIT licence).
use std::num::NonZeroU32;
use std::rc::Rc;

use anyhow::{anyhow, bail, Result};
use glow::HasContext;

pub struct Texture {
    pub texture: glow::NativeTexture,
    pub fbo: glow::NativeFramebuffer,
    pub width: u32,
    pub height: u32,
    pub gl: Rc<glow::Context>,
}

/// Framebuffer/viewport state shared with Slint's FemtoVG renderer.
///
/// libmpv binds its target with `glBindFramebuffer(GL_FRAMEBUFFER, ..)`, which
/// replaces both the read and draw bindings, and it changes the viewport. Restore
/// everything so FemtoVG never renders into (or reads from) our private FBO.
struct SavedFramebufferState {
    draw: Option<glow::NativeFramebuffer>,
    read: Option<glow::NativeFramebuffer>,
    viewport: [i32; 4],
}

impl SavedFramebufferState {
    unsafe fn capture(gl: &glow::Context) -> Self {
        let draw = NonZeroU32::new(gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) as u32)
            .map(glow::NativeFramebuffer);
        let read = NonZeroU32::new(gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) as u32)
            .map(glow::NativeFramebuffer);
        let mut viewport = [0i32; 4];
        gl.get_parameter_i32_slice(glow::VIEWPORT, &mut viewport);
        Self {
            draw,
            read,
            viewport,
        }
    }

    unsafe fn restore(&self, gl: &glow::Context) {
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, self.draw);
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, self.read);
        let [x, y, w, h] = self.viewport;
        gl.viewport(x, y, w, h);
    }
}

impl Texture {
    /// Allocate an RGBA texture with a complete framebuffer attached.
    ///
    /// All GL bindings touched here are restored before returning, on success
    /// and on failure, and partially created objects are deleted on failure.
    pub unsafe fn new(gl: &Rc<glow::Context>, width: u32, height: u32) -> Result<Self> {
        let width = width.max(1);
        let height = height.max(1);
        let fbo = gl
            .create_framebuffer()
            .map_err(|e| anyhow!("unable to create framebuffer: {e}"))?;
        let texture = match gl.create_texture() {
            Ok(texture) => texture,
            Err(e) => {
                gl.delete_framebuffer(fbo);
                bail!("unable to create texture: {e}");
            }
        };

        let saved_tex = NonZeroU32::new(gl.get_parameter_i32(glow::TEXTURE_BINDING_2D) as u32)
            .map(glow::NativeTexture);
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));

        let old_unpack_align = gl.get_parameter_i32(glow::UNPACK_ALIGNMENT);
        let old_unpack_row = gl.get_parameter_i32(glow::UNPACK_ROW_LENGTH);
        let old_unpack_skip_px = gl.get_parameter_i32(glow::UNPACK_SKIP_PIXELS);
        let old_unpack_skip_rows = gl.get_parameter_i32(glow::UNPACK_SKIP_ROWS);

        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, width as i32);
        gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, 0);
        gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, 0);

        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            width as i32,
            height as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(None),
        );

        // Restore pixel store state
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, old_unpack_align);
        gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, old_unpack_row);
        gl.pixel_store_i32(glow::UNPACK_SKIP_PIXELS, old_unpack_skip_px);
        gl.pixel_store_i32(glow::UNPACK_SKIP_ROWS, old_unpack_skip_rows);

        // Attach the texture through the draw binding only, so the read binding
        // FemtoVG may rely on is never disturbed.
        let saved = SavedFramebufferState::capture(gl);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::DRAW_FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(texture),
            0,
        );
        let status = gl.check_framebuffer_status(glow::DRAW_FRAMEBUFFER);
        saved.restore(gl);
        gl.bind_texture(glow::TEXTURE_2D, saved_tex);

        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.delete_framebuffer(fbo);
            gl.delete_texture(texture);
            bail!("video framebuffer {width}x{height} is incomplete (status {status:#x})");
        }

        Ok(Self {
            texture,
            fbo,
            width,
            height,
            gl: gl.clone(),
        })
    }

    /// Bind our FBO, run callback, then restore the previous framebuffer state.
    pub unsafe fn with_texture_as_active_fbo<R>(&self, callback: impl FnOnce() -> R) -> R {
        let saved = SavedFramebufferState::capture(&self.gl);
        self.gl
            .bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.fbo));
        let result = callback();
        saved.restore(&self.gl);
        result
    }

    pub fn raw_fbo_id(&self) -> i32 {
        self.fbo.0.get() as i32
    }

    pub fn raw_texture_id(&self) -> NonZeroU32 {
        self.texture.0
    }
}

impl Drop for Texture {
    fn drop(&mut self) {
        unsafe {
            self.gl.delete_framebuffer(self.fbo);
            self.gl.delete_texture(self.texture);
        }
    }
}
