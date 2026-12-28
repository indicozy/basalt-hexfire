//! The GL context. The display is an Xlib one (XOpenDisplay): on the XCB platform EGL picks Mesa's software
//! driver here, on the Xlib platform it picks the NVIDIA driver. The surface is a 1x1 pbuffer; the frames
//! are drawn into a framebuffer object (shot.rs).
use std::ffi::{c_void, CStr};
use std::num::NonZeroU32;
use std::ptr::NonNull;

use glutin::config::{Api, ConfigSurfaceTypes, ConfigTemplateBuilder};
use glutin::context::{ContextApi, ContextAttributesBuilder, NotCurrentGlContext, PossiblyCurrentContext, Version};
use glutin::display::{Display, DisplayApiPreference, GlDisplay};
use glutin::surface::{PbufferSurface, Surface, SurfaceAttributesBuilder};
use raw_window_handle::{RawDisplayHandle, XlibDisplayHandle};

/// An open Xlib display; closed on drop, after the EGL objects that use it.
struct XDisplay {
    xl: x11_dl::xlib::Xlib,
    dpy: *mut x11_dl::xlib::Display,
}

impl Drop for XDisplay {
    fn drop(&mut self) {
        // SAFETY: dpy came from XOpenDisplay and is closed exactly once, here.
        unsafe {
            (self.xl.XCloseDisplay)(self.dpy);
        }
    }
}

pub struct GlCtx {
    pub gl: glow::Context,
    /// GL_RENDERER, for the stats line
    pub renderer: String,
    _ctx: PossiblyCurrentContext,
    _surface: Surface<PbufferSurface>,
    _display: Display,
    _xlib: XDisplay,
}

impl GlCtx {
    /// Opens $DISPLAY and makes a GLES 3.0 context current on a 1x1 pbuffer.
    pub fn open() -> Result<GlCtx, String> {
        let xl = x11_dl::xlib::Xlib::open().map_err(|e| format!("cannot load Xlib: {e}"))?;
        // SAFETY: a null name means $DISPLAY; the result is checked below.
        let dpy = unsafe { (xl.XOpenDisplay)(std::ptr::null()) };
        if dpy.is_null() {
            return Err("cannot open the X display (is DISPLAY set?)".into());
        }
        let xlib = XDisplay { xl, dpy };
        // SAFETY: dpy is a valid open display.
        let screen = unsafe { (xlib.xl.XDefaultScreen)(dpy) };
        let handle = XlibDisplayHandle::new(NonNull::new(dpy.cast::<c_void>()), screen);
        // SAFETY: the display stays open for as long as the returned GlCtx (the _xlib field drops last).
        let display = unsafe { Display::new(RawDisplayHandle::Xlib(handle), DisplayApiPreference::Egl) }
            .map_err(|e| format!("EGL display: {e}"))?;

        let template = ConfigTemplateBuilder::new()
            .with_api(Api::GLES3)
            .with_surface_type(ConfigSurfaceTypes::PBUFFER)
            .build();
        // SAFETY: the template is valid for this display.
        let config = unsafe { display.find_configs(template) }
            .map_err(|e| format!("EGL configs: {e}"))?
            .next()
            .ok_or("no GLES 3.0 pbuffer config")?;

        let attrs = ContextAttributesBuilder::new()
            .with_context_api(ContextApi::Gles(Some(Version::new(3, 0))))
            .build(None);
        // SAFETY: config comes from this display.
        let not_current = unsafe { display.create_context(&config, &attrs) }.map_err(|e| format!("EGL context: {e}"))?;
        let one = NonZeroU32::new(1).ok_or("pbuffer size")?;
        let surf_attrs = SurfaceAttributesBuilder::<PbufferSurface>::new().build(one, one);
        // SAFETY: config comes from this display.
        let surface = unsafe { display.create_pbuffer_surface(&config, &surf_attrs) }
            .map_err(|e| format!("EGL pbuffer: {e}"))?;
        let ctx = not_current.make_current(&surface).map_err(|e| format!("EGL make current: {e}"))?;

        // SAFETY: the context is current on this thread, so the loaded pointers are valid for it.
        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name: &CStr| display.get_proc_address(name))
        };
        // SAFETY: a context is current.
        let renderer = unsafe { glow::HasContext::get_parameter_string(&gl, glow::RENDERER) };
        Ok(GlCtx { gl, renderer, _ctx: ctx, _surface: surface, _display: display, _xlib: xlib })
    }
}
