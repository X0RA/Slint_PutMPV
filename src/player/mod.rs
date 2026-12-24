mod anime4k;
mod anime4k_assets;
mod app;
pub(crate) mod configuration;
mod enhancements;
mod gl;
#[cfg(target_os = "linux")]
mod linux_inhibitor;
mod media_controls;
mod mpv_nodes;
pub(crate) mod settings;
mod settings_ui;
mod sleep_inhibitor;
#[cfg(target_os = "linux")]
mod wayland_inhibitor;

pub(crate) use app::refresh_watch_state_views;
pub use app::{EmbeddedPlayer, PlaybackMetadataStores, PlaybackQueueItem};

use glow::HasContext;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{anyhow, Result};
use libmpv2::{events::mpv_event_id, Format, Mpv};
use libmpv2_sys as sys;

type SlintGetProcAddress<'a> = dyn Fn(&CStr) -> *const c_void + 'a;

/// Slint and libmpv share this context, so select its API before any window is
/// created. Slint otherwise prefers GLES, whose mediump texture reads trigger
/// severe colour errors in Anime4K's CNN passes on NVIDIA drivers (mpv #18566).
/// Desktop GL keeps the existing FemtoVG/libmpv renderer and unmodified shaders.
pub(crate) fn select_graphics_backend() -> Result<()> {
    slint::BackendSelector::new().require_opengl().select()?;
    Ok(())
}

/// GL loader trampoline handed to `mpv_render_context_create`.
///
/// `ctx` points at a `&SlintGetProcAddress` that lives on the stack of
/// [`MpvRenderContext::create`]. mpv resolves every GL function it needs during
/// that call, which is the only point at which Slint's borrowed loader is live.
unsafe extern "C" fn gl_get_proc_address(ctx: *mut c_void, name: *const c_char) -> *mut c_void {
    if ctx.is_null() || name.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: see the function docs; both pointers are valid for this call.
    let loader = unsafe { &**(ctx as *const &SlintGetProcAddress<'_>) };
    let name = unsafe { CStr::from_ptr(name) };
    loader(name).cast_mut()
}

unsafe extern "C" fn render_update_trampoline(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    // SAFETY: `ctx` is the stable heap address of the boxed callback owned by
    // the `MpvRenderContext`, which unregisters it before freeing it.
    let callback = unsafe { &*(ctx as *const Box<dyn Fn() + Send>) };
    callback();
}

/// Native display connection that lets mpv share hardware-decoded surfaces with
/// the GL context (VA-API EGL interop on Linux). Not needed elsewhere.
#[derive(Clone, Copy, Debug, Default)]
pub enum NativeDisplay {
    #[default]
    None,
    #[cfg(target_os = "linux")]
    Wayland(*mut c_void),
    #[cfg(target_os = "linux")]
    X11(*mut c_void),
}

/// Minimal owner of an `mpv_render_context`.
///
/// libmpv2's safe wrapper cannot pass `MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME`
/// (so mpv may sleep on Slint's UI thread until the frame's display time) and
/// its FBO parameter omits `internal_format`. Drive the C API directly instead.
struct MpvRenderContext {
    ctx: *mut sys::mpv_render_context,
    update_callback: Option<Box<Box<dyn Fn() + Send>>>,
}

impl MpvRenderContext {
    fn create(
        mpv: &Mpv,
        get_proc_address_loader: &SlintGetProcAddress<'_>,
        display: NativeDisplay,
    ) -> Result<Self> {
        let loader_ref: &SlintGetProcAddress<'_> = get_proc_address_loader;
        let mut init_params = sys::mpv_opengl_init_params {
            get_proc_address: Some(gl_get_proc_address),
            get_proc_address_ctx: (&loader_ref as *const &SlintGetProcAddress<'_>)
                .cast_mut()
                .cast(),
        };
        let mut params = vec![
            sys::mpv_render_param {
                type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE,
                data: sys::MPV_RENDER_API_TYPE_OPENGL.as_ptr().cast_mut().cast(),
            },
            sys::mpv_render_param {
                type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_INIT_PARAMS,
                data: (&mut init_params as *mut sys::mpv_opengl_init_params).cast(),
            },
        ];
        match display {
            NativeDisplay::None => {}
            #[cfg(target_os = "linux")]
            NativeDisplay::Wayland(display) => params.push(sys::mpv_render_param {
                type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_WL_DISPLAY,
                data: display,
            }),
            #[cfg(target_os = "linux")]
            NativeDisplay::X11(display) => params.push(sys::mpv_render_param {
                type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_X11_DISPLAY,
                data: display,
            }),
        }
        params.push(sys::mpv_render_param {
            type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_INVALID,
            data: std::ptr::null_mut(),
        });
        let mut ctx: *mut sys::mpv_render_context = std::ptr::null_mut();
        // SAFETY: every parameter outlives this synchronous call; mpv copies what
        // it keeps. The loader is only used during creation (see trampoline).
        mpv_nodes::check(unsafe {
            sys::mpv_render_context_create(&mut ctx, mpv.ctx.as_ptr(), params.as_mut_ptr())
        })?;
        if ctx.is_null() {
            return Err(anyhow!("mpv returned no render context"));
        }
        Ok(Self {
            ctx,
            update_callback: None,
        })
    }

    fn set_update_callback(&mut self, callback: impl Fn() + Send + 'static) {
        let callback: Box<Box<dyn Fn() + Send>> = Box::new(Box::new(callback));
        let raw = (&*callback as *const Box<dyn Fn() + Send>)
            .cast_mut()
            .cast();
        // SAFETY: the boxed callback's address is stable and is kept alive until
        // it has been replaced/unregistered (mpv never calls the old one after).
        unsafe {
            sys::mpv_render_context_set_update_callback(
                self.ctx,
                Some(render_update_trampoline),
                raw,
            );
        }
        self.update_callback = Some(callback);
    }

    /// Whether mpv has a new video frame (or a redraw request) to render.
    fn frame_pending(&self) -> bool {
        // SAFETY: valid context, called from the render thread.
        let flags = unsafe { sys::mpv_render_context_update(self.ctx) };
        flags & u64::from(sys::mpv_render_update_flag_MPV_RENDER_UPDATE_FRAME) != 0
    }

    fn render(&self, fbo: i32, width: i32, height: i32) -> Result<()> {
        let mut target = sys::mpv_opengl_fbo {
            fbo,
            w: width,
            h: height,
            internal_format: glow::RGBA8 as c_int,
        };
        let mut flip_y: c_int = 0;
        // Never let mpv sleep until the frame's target display time: this runs on
        // Slint's UI thread, and blocking it stalls input and animations.
        let mut block_for_target_time: c_int = 0;
        let mut params = [
            sys::mpv_render_param {
                type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_OPENGL_FBO,
                data: (&mut target as *mut sys::mpv_opengl_fbo).cast(),
            },
            sys::mpv_render_param {
                type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_FLIP_Y,
                data: (&mut flip_y as *mut c_int).cast(),
            },
            sys::mpv_render_param {
                type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_BLOCK_FOR_TARGET_TIME,
                data: (&mut block_for_target_time as *mut c_int).cast(),
            },
            sys::mpv_render_param {
                type_: sys::mpv_render_param_type_MPV_RENDER_PARAM_INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        // SAFETY: all parameters live on this stack frame for the whole call.
        mpv_nodes::check(unsafe { sys::mpv_render_context_render(self.ctx, params.as_mut_ptr()) })
    }
}

impl Drop for MpvRenderContext {
    fn drop(&mut self) {
        // SAFETY: unregister the callback before freeing it and the context.
        unsafe {
            sys::mpv_render_context_set_update_callback(self.ctx, None, std::ptr::null_mut());
            sys::mpv_render_context_free(self.ctx);
        }
        self.update_callback = None;
    }
}

pub struct PlayerEngine {
    mpv: &'static Mpv,
    anime4k_blocked: AtomicBool,
    custom_config: bool,
}

impl PlayerEngine {
    #[cfg(test)]
    pub fn new() -> Result<Self> {
        Self::with_config(&configuration::MpvConfig::default())
    }

    pub fn with_config(config: &configuration::MpvConfig) -> Result<Self> {
        let mpv = configuration::create_mpv(config)?;
        Ok(Self {
            mpv: Box::leak(Box::new(mpv)),
            anime4k_blocked: AtomicBool::new(false),
            custom_config: config.mode != configuration::ConfigMode::Disabled,
        })
    }

    pub fn anime4k_blocked(&self) -> bool {
        self.anime4k_blocked.load(Ordering::Relaxed)
    }

    pub fn mpv(&self) -> &'static Mpv {
        self.mpv
    }

    pub fn load(&self, url: &str) -> Result<()> {
        self.mpv
            .command("loadfile", &[url, "replace"])
            .map_err(|e| anyhow!("{e}"))?;
        Ok(())
    }

    /// Load `url`, starting at `start_secs` when given, so a resumed stream is
    /// opened (and buffered) at the resume point instead of at 0 and re-seeked.
    ///
    /// Returns whether the start position was applied by mpv.
    pub fn load_at(&self, url: &str, start_secs: Option<f64>) -> Result<bool> {
        let Some(start) = start_secs.filter(|s| s.is_finite() && *s > 0.0) else {
            self.load(url)?;
            return Ok(false);
        };
        let options = format!("start={start:.3}");
        // mpv >= 0.38 takes `<url> <flags> <index> <options>`; older releases take
        // `<url> <flags> <options>`. Each form is rejected by the other version.
        if self
            .mpv
            .command("loadfile", &[url, "replace", "-1", &options])
            .is_ok()
            || self
                .mpv
                .command("loadfile", &[url, "replace", &options])
                .is_ok()
        {
            return Ok(true);
        }
        self.load(url)?;
        Ok(false)
    }

    pub fn stop(&self) -> Result<()> {
        self.mpv.command("stop", &[]).map_err(|e| anyhow!("{e}"))?;
        Ok(())
    }

    pub fn set_pause(&self, paused: bool) -> Result<()> {
        self.mpv
            .set_property("pause", paused)
            .map_err(|e| anyhow!("{e}"))
    }

    /// Move one video frame and stay paused there.
    pub fn frame_step(&self, backward: bool) -> Result<()> {
        let command = if backward {
            "frame-back-step"
        } else {
            "frame-step"
        };
        self.mpv.command(command, &[]).map_err(|e| anyhow!("{e}"))
    }

    /// Precise (frame-accurate) absolute seek.
    pub fn seek(&self, seconds: f64) -> Result<()> {
        self.seek_absolute(seconds, "absolute+exact")
    }

    /// Fast absolute seek to the nearest keyframe, used while scrubbing so mpv
    /// never has to decode from a keyframe up to every intermediate position.
    pub fn seek_keyframe(&self, seconds: f64) -> Result<()> {
        self.seek_absolute(seconds, "absolute+keyframes")
    }

    fn seek_absolute(&self, seconds: f64, flags: &str) -> Result<()> {
        let seconds = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            0.0
        };
        self.mpv
            .command("seek", &[&format!("{seconds:.3}"), flags])
            .map_err(|e| anyhow!("{e}"))
    }

    pub fn set_volume(&self, volume: f64) -> Result<()> {
        self.mpv
            .set_property("volume", volume.clamp(0.0, 100.0))
            .map_err(|e| anyhow!("{e}"))
    }

    pub fn set_mute(&self, muted: bool) -> Result<()> {
        self.mpv
            .set_property("mute", muted)
            .map_err(|e| anyhow!("{e}"))
    }

    pub fn set_sub_visibility(&self, visible: bool) -> Result<()> {
        self.mpv
            .set_property("sub-visibility", visible)
            .map_err(|e| anyhow!("{e}"))
    }

    pub fn set_sid(&self, track_id: &str) -> Result<()> {
        let value = if track_id.is_empty() { "no" } else { track_id };
        self.mpv
            .set_property("sid", value)
            .map_err(|e| anyhow!("{e}"))
    }

    pub fn add_subtitle(&self, path: &std::path::Path, title: &str, language: &str) -> Result<()> {
        let path = path
            .to_str()
            .ok_or_else(|| anyhow!("Invalid subtitle path"))?;
        self.mpv
            .command("sub-add", &[path, "cached", title, language])
            .map_err(|e| anyhow!("{e}"))
    }

    pub fn set_aid(&self, track_id: &str) -> Result<()> {
        let value = if track_id.is_empty() { "no" } else { track_id };
        self.mpv
            .set_property("aid", value)
            .map_err(|e| anyhow!("{e}"))
    }

    pub fn create_event_client(&self) -> Result<Mpv> {
        self.mpv
            // Errored out in debug mode with this in there
            // .create_client(Some("putmpv_events"))
            .create_client(None)
            .map_err(|e| anyhow!("{e}"))
    }

    pub fn observe_properties(event_client: &Mpv) -> Result<()> {
        mpv_nodes::request_errors(event_client)?;
        event_client
            .enable_event(mpv_event_id::FileLoaded)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .enable_event(mpv_event_id::AudioReconfig)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .enable_event(mpv_event_id::EndFile)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .enable_event(mpv_event_id::Seek)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("pause", Format::Flag, 1)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("time-pos", Format::Double, 2)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("duration", Format::Double, 3)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("volume", Format::Double, 4)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("mute", Format::Flag, 5)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("sub-text", Format::String, 6)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("sid", Format::String, 7)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("aid", Format::String, 8)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("track-list/count", Format::Int64, 9)
            .map_err(|e| anyhow!("{e}"))?;
        event_client
            .observe_property("demuxer-cache-time", Format::Double, 10)
            .map_err(|e| anyhow!("{e}"))?;
        Ok(())
    }
}

pub struct PlayerRenderer {
    gl: Rc<glow::Context>,
    texture: gl::Texture,
    /// Whether `texture` is the image currently installed in Slint.
    texture_published: bool,
    render_context: MpvRenderContext,
}

impl PlayerRenderer {
    #[cfg(test)]
    pub fn new(
        engine: &PlayerEngine,
        gl: glow::Context,
        get_proc_address_loader: &SlintGetProcAddress<'_>,
    ) -> Result<Self> {
        Self::with_display(engine, gl, get_proc_address_loader, NativeDisplay::None)
    }

    pub fn with_display(
        engine: &PlayerEngine,
        gl: glow::Context,
        get_proc_address_loader: &SlintGetProcAddress<'_>,
        display: NativeDisplay,
    ) -> Result<Self> {
        // Slint/glutin already retry with default context attributes when the
        // desktop request fails. Inspect what was actually created, not merely
        // what was requested. GLES remains usable on non-NVIDIA systems.
        let version = unsafe { gl.get_parameter_string(glow::VERSION) };
        let vendor = unsafe { gl.get_parameter_string(glow::VENDOR) };
        let blocked = anime4k::incompatible_context(&version, &vendor);
        engine.anime4k_blocked.store(blocked, Ordering::Relaxed);
        if version.starts_with("OpenGL ES") {
            tracing::warn!(%version, %vendor, "Using an OpenGL ES context; Anime4K available: {}", !blocked);
        }
        let gl = Rc::new(gl);
        let texture = unsafe { gl::Texture::new(&gl, 320, 200)? };
        let render_context =
            MpvRenderContext::create(engine.mpv(), get_proc_address_loader, display)?;

        Ok(Self {
            gl,
            texture,
            texture_published: false,
            render_context,
        })
    }

    /// Install mpv's frame-ready notification. It runs on an mpv thread and must
    /// not call back into mpv.
    pub fn set_update_callback(&mut self, callback: impl Fn() + Send + 'static) {
        self.render_context.set_update_callback(callback);
    }

    /// Always render the current frame (used by the opt-in smoke tests).
    #[cfg(test)]
    pub fn render(&mut self, width: u32, height: u32) -> Result<Option<slint::Image>> {
        self.render_frame(width, height, true)
    }

    /// Render only when mpv reports a new frame, the target size changed, or
    /// the texture still has to be published. Otherwise the texture Slint holds
    /// already contains the latest frame and mpv/shader work is skipped.
    ///
    /// Returns an image only when Slint must (re)install the texture.
    pub fn render_frame(
        &mut self,
        width: u32,
        height: u32,
        force: bool,
    ) -> Result<Option<slint::Image>> {
        let width = width.max(1);
        let height = height.max(1);
        let resize = self.texture.width != width || self.texture.height != height;
        // Always drain the update flags so mpv's state machine keeps advancing.
        let frame_pending = self.render_context.frame_pending();
        if !(force || frame_pending || resize || !self.texture_published) {
            return Ok(None);
        }

        if resize {
            // Render into a new texture first. The old one stays alive (and
            // installed in Slint) until the new one has a frame, so a failed
            // resize never leaves Slint pointing at a deleted texture.
            let texture = unsafe { gl::Texture::new(&self.gl, width, height)? };
            self.render_into(&texture)?;
            self.texture = texture;
            self.texture_published = false;
        } else {
            self.render_into(&self.texture)?;
        }

        if self.texture_published {
            return Ok(None);
        }
        let image = unsafe {
            slint::BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(
                self.texture.raw_texture_id(),
                (self.texture.width, self.texture.height).into(),
            )
            .build()
        };
        self.texture_published = true;
        Ok(Some(image))
    }

    fn render_into(&self, texture: &gl::Texture) -> Result<()> {
        unsafe {
            texture.with_texture_as_active_fbo(|| {
                self.render_context.render(
                    texture.raw_fbo_id(),
                    texture.width as i32,
                    texture.height as i32,
                )
            })
        }
    }
}
