//! The desktop wallpaper: the GPU draws into two depth-24 pixmaps of the root's size, and the one just drawn is
//! the root background pixmap. No window is made. The experiment this follows is hexfire-root/examples/rootpix.rs.
//!
//! Never write ESETROOT_PMAP_ID: feh runs XKillClient on the owner of that pixmap when both properties are equal.
use std::ffi::{c_ulong, c_void, CStr};
use std::os::unix::io::{AsRawFd, RawFd};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::Instant;

use glow::HasContext;
use glutin::config::{Api, Config, ConfigSurfaceTypes, ConfigTemplateBuilder, GlConfig};
use glutin::context::{
    ContextApi, ContextAttributesBuilder, NotCurrentGlContext, PossiblyCurrentContext, PossiblyCurrentGlContext,
    Version,
};
use glutin::display::{Display, DisplayApiPreference, GlDisplay};
use glutin::surface::{NativePixmap, PixmapSurface, Surface, SurfaceAttributesBuilder};
use raw_window_handle::{RawDisplayHandle, XlibDisplayHandle};
use x11_dl::xlib;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as _, NotifyMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask, Pixmap, PropMode,
    Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::app::{Output, Pump};
use crate::args::ArgbCovers;
use crate::pause::Pause;
use crate::watch::Watcher;

const DEPTH: u8 = 24;
const ROOTPMAP: &str = "_XROOTPMAP_ID";
const SELECTION: &str = "_HEXFIRE_S0";

/// An error as a message; x11rb's and glutin's errors implement Display.
fn xs<T, E: std::fmt::Display>(r: Result<T, E>) -> Result<T, String> {
    r.map_err(|e| e.to_string())
}

/// The Xlib display that EGL uses (as in glctx.rs); closed on drop, after the EGL objects.
struct XlibDpy {
    xl: xlib::Xlib,
    dpy: *mut xlib::Display,
}

impl Drop for XlibDpy {
    fn drop(&mut self) {
        // SAFETY: dpy came from XOpenDisplay and is closed once, here.
        unsafe {
            (self.xl.XCloseDisplay)(self.dpy);
        }
    }
}

pub struct RootWall {
    conn: RustConnection,
    root: Window,
    black: u32,
    /// the window that owns the _HEXFIRE_S0 selection; it has no name
    owner: Window,
    atom_pmap: Atom,
    atom_sel: Atom,
    size: (u32, u32),
    pix: [Pixmap; 2],
    /// the pixmap to draw into at the next frame; the other one is the root background
    next: usize,
    /// the root background pixmap we last set, None before the first present
    current: Option<Pixmap>,
    /// _XROOTPMAP_ID as it was before us, or as another program last left it; put back on exit
    original: Option<Pixmap>,
    /// draw at the next frame even if the fire rests
    repaint: bool,
    /// the root size may have changed (RandR)
    check_size: bool,
    /// another client took _HEXFIRE_S0
    lost: bool,
    /// decides the pause from the window tree; None with --no-pause
    watch: Option<Watcher>,
    /// why drawing is paused now; Pause::None draws
    pause: Pause,
    renderer: String,
    gl: Rc<glow::Context>,
    config: Config,
    ctx: PossiblyCurrentContext,
    surfs: Vec<Surface<PixmapSurface>>,
    display: Display,
    _xlib: XlibDpy,
}

impl RootWall {
    /// Claims the single-instance selection, then opens EGL on the root's visual and makes the two pixmaps.
    /// Returns the output and the GL context, which the painter shares.
    /// `watch` is the lock class and ARGB policy of the pause watcher; None runs without one.
    pub fn open(watch: Option<(&str, ArgbCovers)>) -> Result<(RootWall, Rc<glow::Context>), String> {
        let (conn, screen_num) = xs(x11rb::connect(None))?;
        let (root, root_visual, black) = {
            let screen = &conn.setup().roots[screen_num];
            (screen.root, screen.root_visual, screen.black_pixel)
        };
        let atom_sel = intern(&conn, SELECTION)?;
        if xs(xs(conn.get_selection_owner(atom_sel))?.reply())?.owner != 0 {
            return Err("hexfire is already running (the _HEXFIRE_S0 selection is taken)".into());
        }
        let owner = xs(conn.generate_id())?;
        xs(conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            owner,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        ))?;
        xs(conn.set_selection_owner(owner, atom_sel, x11rb::CURRENT_TIME))?;
        if xs(xs(conn.get_selection_owner(atom_sel))?.reply())?.owner != owner {
            return Err("hexfire is already running (the _HEXFIRE_S0 selection went to another client)".into());
        }
        let atom_pmap = intern(&conn, ROOTPMAP)?;
        let (w, h) = root_size(&conn, root)?;

        let xl = xlib::Xlib::open().map_err(|e| format!("cannot load Xlib: {e}"))?;
        // SAFETY: a null name means $DISPLAY; checked.
        let dpy = unsafe { (xl.XOpenDisplay)(std::ptr::null()) };
        if dpy.is_null() {
            return Err("cannot open the X display (is DISPLAY set?)".into());
        }
        let xlib_dpy = XlibDpy { xl, dpy };
        // SAFETY: dpy is open for as long as xlib_dpy lives.
        let screen = unsafe { (xlib_dpy.xl.XDefaultScreen)(dpy) };
        let handle = XlibDisplayHandle::new(NonNull::new(dpy.cast::<c_void>()), screen);
        // SAFETY: the display outlives the returned RootWall (the _xlib field drops last).
        let display = unsafe { Display::new(RawDisplayHandle::Xlib(handle), DisplayApiPreference::Egl) }
            .map_err(|e| format!("EGL display: {e}"))?;
        let template = ConfigTemplateBuilder::new()
            .with_api(Api::GLES2 | Api::GLES3 | Api::OPENGL)
            .with_surface_type(ConfigSurfaceTypes::PIXMAP)
            .build();
        // SAFETY: the template is valid for this display.
        let configs: Vec<Config> = unsafe { display.find_configs(template) }
            .map_err(|e| format!("EGL configs: {e}"))?
            .collect();
        // NVIDIA has no pixmap config with the root's visual. As in hexfire-root/examples/rootpix.rs, a 32-bit
        // config draws into the depth-24 pixmaps; the root's visual is still the one that is shown.
        let config = configs
            .iter()
            .find(|c| visual_of(c) == c_ulong::from(root_visual))
            .or_else(|| configs.iter().find(|c| c.alpha_size() > 0))
            .or_else(|| configs.first())
            .cloned()
            .ok_or("no EGL pixmap config at all")?;
        if visual_of(&config) != c_ulong::from(root_visual) {
            eprintln!("hexfire: no EGL pixmap config has the root visual 0x{root_visual:x}; using 0x{:x}", visual_of(&config));
        }
        let attrs = ContextAttributesBuilder::new()
            .with_context_api(ContextApi::Gles(Some(Version::new(3, 0))))
            .build(None);
        // SAFETY: the config comes from this display.
        let not_current =
            unsafe { display.create_context(&config, &attrs) }.map_err(|e| format!("EGL context: {e}"))?;

        let pix = make_pixmaps(&conn, root, w, h)?;
        let surfs = make_surfaces(&display, &config, &pix)?;
        let ctx = not_current.make_current(&surfs[0]).map_err(|e| format!("EGL make current: {e}"))?;
        // SAFETY: the context is current on this thread, so the loaded pointers are valid for it.
        let (gl, renderer) = unsafe {
            let gl = glow::Context::from_loader_function_cstr(|name: &CStr| display.get_proc_address(name));
            let renderer = gl.get_parameter_string(glow::RENDERER);
            (gl, renderer)
        };
        let gl = Rc::new(gl);

        // What the root shows now; a pixmap that no longer exists counts as none.
        let original = read_pmap(&conn, root, atom_pmap)?.filter(|p| pixmap_valid(&conn, *p));
        xs(conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE)))?;
        xs(conn.randr_select_input(root, NotifyMask::SCREEN_CHANGE))?;
        xs(conn.flush())?;
        // After the root's mask above: the watcher adds its masks to the ones set.
        let watch = match watch {
            Some((class, argb)) => Some(Watcher::new(&conn, root, class, argb).map_err(|e| e.to_string())?),
            None => None,
        };

        let rw = RootWall {
            conn,
            root,
            black,
            owner,
            atom_pmap,
            atom_sel,
            size: (u32::from(w), u32::from(h)),
            pix,
            next: 0,
            current: None,
            original,
            repaint: true,
            check_size: false,
            lost: false,
            watch,
            pause: Pause::None,
            renderer,
            gl: Rc::clone(&gl),
            config,
            ctx,
            surfs,
            display,
            _xlib: xlib_dpy,
        };
        Ok((rw, gl))
    }

    /// Routes one X event: a foreign change of _XROOTPMAP_ID, a RandR size change, a lost selection.
    pub fn handle_event(&mut self, ev: &Event) -> Result<(), String> {
        match ev {
            Event::PropertyNotify(e) if e.window == self.root && e.atom == self.atom_pmap => {
                let now = read_pmap(&self.conn, self.root, self.atom_pmap)?.filter(|p| pixmap_valid(&self.conn, *p));
                if now != self.current {
                    // Another program changed the wallpaper: its value is the new original, and we draw again.
                    self.original = now;
                    self.repaint = true;
                }
            }
            Event::SelectionClear(e) if e.selection == self.atom_sel => self.lost = true,
            Event::RandrScreenChangeNotify(_) => self.check_size = true,
            _ => {}
        }
        Ok(())
    }

    /// Makes the root background the original again: the pixmap the property held, or black without one.
    fn put_back(&self) {
        match self.original {
            Some(p) => {
                let _ = self
                    .conn
                    .change_window_attributes(self.root, &ChangeWindowAttributesAux::new().background_pixmap(p));
                let _ = self.conn.change_property(PropMode::REPLACE, self.root, self.atom_pmap, AtomEnum::PIXMAP, 32, 1, &p.to_ne_bytes());
            }
            None => {
                let _ = self
                    .conn
                    .change_window_attributes(self.root, &ChangeWindowAttributesAux::new().background_pixel(self.black));
                let _ = self.conn.delete_property(self.root, self.atom_pmap);
            }
        }
        let _ = self.conn.clear_area(false, self.root, 0, 0, 0, 0);
        let _ = self.conn.flush();
    }

    /// The root size changed: the pixmaps and their surfaces are made again at the new size.
    fn recreate(&mut self) -> Result<bool, String> {
        let (w, h) = root_size(&self.conn, self.root)?;
        if (u32::from(w), u32::from(h)) == self.size {
            return Ok(false);
        }
        self.put_back();
        self.current = None;
        self.surfs.clear();
        for p in self.pix {
            let _ = self.conn.free_pixmap(p);
        }
        self.pix = make_pixmaps(&self.conn, self.root, w, h)?;
        self.surfs = make_surfaces(&self.display, &self.config, &self.pix)?;
        self.size = (u32::from(w), u32::from(h));
        self.next = 0;
        self.repaint = true;
        Ok(true)
    }
}

impl Output for RootWall {
    fn x_fd(&self) -> Option<RawFd> {
        Some(self.conn.stream().as_raw_fd())
    }

    fn pump(&mut self) -> Result<Pump, String> {
        while let Some(ev) = xs(self.conn.poll_for_event())? {
            if let Some(w) = self.watch.as_mut() {
                w.on_event(&ev);
            }
            self.handle_event(&ev)?;
        }
        if self.lost {
            return Err("another hexfire took the _HEXFIRE_S0 selection".into());
        }
        if let Some(w) = self.watch.as_mut() {
            let now = Instant::now();
            // the DPMS poll runs only while the state is None or DpmsOff
            let poll = matches!(self.pause, Pause::None | Pause::DpmsOff);
            if matches!(w.wants_recompute(now, poll), Some(d) if d <= 0.0) {
                self.pause = w.recompute(&self.conn, now).map_err(|e| e.to_string())?;
            }
        }
        let mut resized = false;
        if std::mem::take(&mut self.check_size) {
            resized = self.recreate()?;
        }
        let repaint = std::mem::take(&mut self.repaint);
        Ok(Pump { resized, paused: pause_name(self.pause), repaint })
    }

    fn begin(&mut self) -> Result<(), String> {
        xs(self.ctx.make_current(&self.surfs[self.next]))
    }

    fn present(&mut self) -> Result<(), String> {
        // The GL writes into the pixmap must finish before the server shows it.
        // SAFETY: the context made current in begin is current on this thread.
        unsafe { self.gl.finish() };
        let p = self.pix[self.next];
        xs(self.conn.change_window_attributes(self.root, &ChangeWindowAttributesAux::new().background_pixmap(p)))?;
        xs(self.conn.clear_area(false, self.root, 0, 0, 0, 0))?;
        xs(self.conn.change_property(PropMode::REPLACE, self.root, self.atom_pmap, AtomEnum::PIXMAP, 32, 1, &p.to_ne_bytes()))?;
        xs(self.conn.flush())?;
        self.current = Some(p);
        self.next ^= 1;
        Ok(())
    }

    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn renderer_name(&self) -> String {
        self.renderer.clone()
    }

    fn next_check(&self, now: Instant) -> Option<f64> {
        let poll = matches!(self.pause, Pause::None | Pause::DpmsOff);
        self.watch.as_ref()?.next_due(now, poll)
    }
}

impl Drop for RootWall {
    fn drop(&mut self) {
        self.put_back();
        self.surfs.clear();
        for p in self.pix {
            let _ = self.conn.free_pixmap(p);
        }
        let _ = self.conn.destroy_window(self.owner);
        let _ = self.conn.flush();
    }
}

/// The name of a pause for the loop and the stats line; None when drawing goes on.
fn pause_name(p: Pause) -> Option<&'static str> {
    match p {
        Pause::None => None,
        Pause::DpmsOff => Some("dpmsoff"),
        Pause::Locked => Some("locked"),
        Pause::Fullscreen => Some("fullscreen"),
        Pause::Covered => Some("covered"),
    }
}

fn intern(conn: &RustConnection, name: &str) -> Result<Atom, String> {
    Ok(xs(xs(conn.intern_atom(false, name.as_bytes()))?.reply())?.atom)
}

fn root_size(conn: &RustConnection, root: Window) -> Result<(u16, u16), String> {
    let g = xs(xs(conn.get_geometry(root))?.reply())?;
    Ok((g.width, g.height))
}

/// The pixmap in a root property, only when its type is PIXMAP and its format 32; None otherwise.
fn read_pmap(conn: &RustConnection, root: Window, atom: Atom) -> Result<Option<Pixmap>, String> {
    let r = xs(xs(conn.get_property(false, root, atom, AtomEnum::ANY, 0, 1))?.reply())?;
    if r.type_ != u32::from(AtomEnum::PIXMAP) || r.format != 32 {
        return Ok(None);
    }
    Ok(r.value32().and_then(|mut v| v.next()))
}

fn pixmap_valid(conn: &RustConnection, p: Pixmap) -> bool {
    conn.get_geometry(p).ok().and_then(|c| c.reply().ok()).is_some()
}

fn make_pixmaps(conn: &RustConnection, root: Window, w: u16, h: u16) -> Result<[Pixmap; 2], String> {
    let mut out = [0u32; 2];
    for p in out.iter_mut() {
        let id = xs(conn.generate_id())?;
        xs(xs(conn.create_pixmap(DEPTH, id, root, w, h))?.check())?;
        *p = id;
    }
    Ok(out)
}

fn make_surfaces(display: &Display, config: &Config, pix: &[Pixmap; 2]) -> Result<Vec<Surface<PixmapSurface>>, String> {
    let mut out = Vec::with_capacity(pix.len());
    for &p in pix {
        let sa = SurfaceAttributesBuilder::<PixmapSurface>::new().build(NativePixmap::XlibPixmap(c_ulong::from(p)));
        // SAFETY: the config and the pixmap both come from this display.
        let s = unsafe { display.create_pixmap_surface(config, &sa) }.map_err(|e| format!("EGL pixmap surface: {e}"))?;
        out.push(s);
    }
    Ok(out)
}

/// The X visual id of an EGL config.
fn visual_of(c: &Config) -> c_ulong {
    match c {
        Config::Egl(e) => e.native_visual() as c_ulong,
        #[allow(unreachable_patterns)]
        _ => 0,
    }
}
