//! Reads the X window tree and says when the wallpaper should pause.
//!
//! hexfire draws into the root pixmap and has no window of its own: `me` is the primary
//! output's rectangle (RandR, else the root), and every viewable top-level window is above it.
//! Nothing is lowered.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::cookie::Cookie;
use x11rb::errors::{ConnectionError, ReplyError};
use x11rb::protocol::dpms::{ConnectionExt as _, DPMSMode};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GetGeometryReply,
    GetPropertyReply, ImageFormat, MapState, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::x11_utils::TryParse;

use crate::args::ArgbCovers;
use crate::pause::{decide, probe_opaque, Opaque, Pause, Rect, Snapshot, Win};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// Recomputes are at least this far apart.
const MIN_GAP: Duration = Duration::from_millis(100);
/// Fallback DPMS poll when the server has no DPMS 1.2 InfoNotify.
const POLL: Duration = Duration::from_secs(2);
const OPAQUE: u32 = 0xFFFF_FFFF;

/// Converts a reply error on a window that vanished into `None`; other errors propagate.
fn live<T>(r: std::result::Result<T, ReplyError>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Sends one request per window first, then reads all replies.
fn batch<'c, C, R, F>(ws: &[u32], send: F) -> Result<Vec<Option<R>>>
where
    C: RequestConnection + ?Sized + 'c,
    R: TryParse,
    F: Fn(u32) -> std::result::Result<Cookie<'c, C, R>, ConnectionError>,
{
    let cookies = ws
        .iter()
        .map(|&w| send(w))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    cookies.into_iter().map(|c| live(c.reply())).collect()
}

fn props<C: Connection>(
    conn: &C,
    ws: &[u32],
    atom: u32,
    ty: AtomEnum,
    len: u32,
) -> Result<Vec<Option<GetPropertyReply>>> {
    batch(ws, |w| conn.get_property(false, w, atom, ty, 0, len))
}

fn u32s(r: &GetPropertyReply) -> Vec<u32> {
    r.value32().map(|it| it.collect()).unwrap_or_default()
}

fn has_state(p: &Option<GetPropertyReply>) -> bool {
    matches!(p, Some(r) if !r.value.is_empty())
}

fn wm_class(r: &GetPropertyReply) -> String {
    String::from_utf8_lossy(&r.value)
        .split('\0')
        .nth(1)
        .unwrap_or("")
        .to_string()
}

#[derive(Clone, Copy, Default)]
struct Geom {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    depth: u8,
}

impl Geom {
    fn of(g: &GetGeometryReply) -> Self {
        Geom {
            x: i32::from(g.x),
            y: i32::from(g.y),
            w: i32::from(g.width),
            h: i32::from(g.height),
            depth: g.depth,
        }
    }

    fn rect(self) -> Rect {
        Rect { x: self.x, y: self.y, w: self.w, h: self.h }
    }
}

/// One window's reads. For a client, `geom` is relative to its frame.
struct Info {
    win: u32,
    geom: Geom,
    class: String,
    net: Vec<u32>,
    opacity: Option<u32>,
    region: Option<Vec<u32>>,
}

/// A top-level window, and the client inside it (the descendant with `WM_STATE`), if any.
struct Entry {
    top: Info,
    client: Option<Info>,
}

impl Entry {
    fn target(&self) -> &Info {
        self.client.as_ref().unwrap_or(&self.top)
    }

    /// Root coordinates of the target's origin.
    fn origin(&self) -> (i32, i32) {
        match &self.client {
            Some(c) => (self.top.geom.x + c.geom.x, self.top.geom.y + c.geom.y),
            None => (self.top.geom.x, self.top.geom.y),
        }
    }

    fn low_opacity(&self) -> bool {
        let low = |o: Option<u32>| o.is_some_and(|v| v < OPAQUE);
        low(self.top.opacity) || self.client.as_ref().is_some_and(|c| low(c.opacity))
    }
}

/// Reads class, EWMH state, opacity and opaque region for each window. Geometry is given.
fn read_info<C: Connection>(
    conn: &C,
    a: &Atoms,
    ws: &[u32],
    geoms: &[Geom],
) -> Result<Vec<Option<Info>>> {
    let class = props(conn, ws, u32::from(AtomEnum::WM_CLASS), AtomEnum::STRING, 256)?;
    let net = props(conn, ws, a.net_state, AtomEnum::ATOM, 64)?;
    let opacity = props(conn, ws, a.opacity, AtomEnum::CARDINAL, 1)?;
    let region = props(conn, ws, a.region, AtomEnum::CARDINAL, 1024)?;
    Ok((0..ws.len())
        .map(|i| {
            let (Some(c), Some(n), Some(o), Some(r)) =
                (&class[i], &net[i], &opacity[i], &region[i])
            else {
                return None;
            };
            Some(Info {
                win: ws[i],
                geom: geoms[i],
                class: wm_class(c),
                net: u32s(n),
                opacity: u32s(o).first().copied(),
                region: (!r.value.is_empty()).then(|| u32s(r)),
            })
        })
        .collect())
}

/// Region rectangles (x, y, w, h quadruples, relative to the window) in root coordinates.
fn rects(region: &[u32], origin: (i32, i32)) -> Vec<Rect> {
    region
        .chunks_exact(4)
        .map(|c| Rect {
            x: origin.0 + c[0] as i32,
            y: origin.1 + c[1] as i32,
            w: c[2] as i32,
            h: c[3] as i32,
        })
        .collect()
}

struct Atoms {
    client_list: u32,
    stacking: u32,
    active: u32,
    desktop: u32,
    net_state: u32,
    fullscreen: u32,
    opacity: u32,
    region: u32,
    wm_state: u32,
}

fn intern<C: Connection>(conn: &C) -> Result<Atoms> {
    const NAMES: [&str; 9] = [
        "_NET_CLIENT_LIST",
        "_NET_CLIENT_LIST_STACKING",
        "_NET_ACTIVE_WINDOW",
        "_NET_CURRENT_DESKTOP",
        "_NET_WM_STATE",
        "_NET_WM_STATE_FULLSCREEN",
        "_NET_WM_WINDOW_OPACITY",
        "_NET_WM_OPAQUE_REGION",
        "WM_STATE",
    ];
    let cookies = NAMES
        .iter()
        .map(|n| conn.intern_atom(false, n.as_bytes()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let a: Vec<u32> = cookies
        .into_iter()
        .map(|c| Ok::<u32, Error>(c.reply()?.atom))
        .collect::<Result<_>>()?;
    Ok(Atoms {
        client_list: a[0],
        stacking: a[1],
        active: a[2],
        desktop: a[3],
        net_state: a[4],
        fullscreen: a[5],
        opacity: a[6],
        region: a[7],
        wm_state: a[8],
    })
}

/// Watches the root for window changes and decides when the wallpaper should pause.
pub struct Watcher {
    root: u32,
    lock_class: String,
    argb: ArgbCovers,
    atoms: Atoms,
    has_randr: bool,
    dpms_ext: bool,
    dpms_notify: bool,
    dirty: bool,
    last: Option<Instant>,
    next_poll: Instant,
    selected: HashSet<u32>,
}

impl Watcher {
    /// Adds SubstructureNotify and PropertyNotify to the root mask, keeping the masks already set.
    pub fn new<C: Connection>(
        conn: &C,
        root: u32,
        lock_class: &str,
        argb: ArgbCovers,
    ) -> Result<Self> {
        let atoms = intern(conn)?;
        let has_randr = conn.randr_query_version(1, 5)?.reply().is_ok();
        let (dpms_ext, dpms_notify) = match conn.dpms_get_version(1, 2)?.reply() {
            Ok(v) => (true, (v.server_major_version, v.server_minor_version) >= (1, 2)),
            Err(_) => (false, false),
        };
        let current = conn.get_window_attributes(root)?.reply()?.your_event_mask;
        let mask = u32::from(current)
            | u32::from(EventMask::SUBSTRUCTURE_NOTIFY)
            | u32::from(EventMask::PROPERTY_CHANGE);
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(EventMask::from(mask)))?
            .check()?;
        // A refused InfoNotify selection falls back to the 2 s poll.
        let dpms_notify = dpms_notify
            && conn
                .dpms_select_input(x11rb::protocol::dpms::EventMask::INFO_NOTIFY)?
                .check()
                .is_ok();
        Ok(Watcher {
            root,
            lock_class: lock_class.to_string(),
            argb,
            atoms,
            has_randr,
            dpms_ext,
            dpms_notify,
            dirty: true,
            last: None,
            next_poll: Instant::now() + POLL,
            selected: HashSet::new(),
        })
    }

    fn relevant(&self, atom: u32) -> bool {
        let a = &self.atoms;
        [a.client_list, a.stacking, a.active, a.desktop, a.net_state, a.region, a.opacity, a.wm_state]
            .contains(&atom)
    }

    /// Marks the state dirty. Property changes that do not affect the decision are ignored.
    pub fn on_event(&mut self, ev: &Event) {
        match ev {
            Event::PropertyNotify(e) => {
                if self.relevant(e.atom) {
                    self.dirty = true;
                }
            }
            Event::Error(_) => {}
            _ => self.dirty = true,
        }
    }

    /// `None` when nothing is pending. Otherwise the seconds to wait before the next recompute
    /// (0.0 means now). Sets dirty on the DPMS poll when the server has no InfoNotify.
    /// `poll` says whether the DPMS poll runs (only while the state is None or DpmsOff).
    pub fn wants_recompute(&mut self, now: Instant, poll: bool) -> Option<f64> {
        if poll && self.dpms_ext && !self.dpms_notify && now >= self.next_poll {
            self.dirty = true;
            self.next_poll = now + POLL;
        }
        if !self.dirty {
            return None;
        }
        Some(match self.last {
            None => 0.0,
            Some(t) => MIN_GAP.saturating_sub(now.saturating_duration_since(t)).as_secs_f64(),
        })
    }

    /// Seconds until the next recompute or DPMS poll is due (0.0 = now); None when neither is pending.
    /// Read-only, so the loop can sleep until then; `poll` as in `wants_recompute`.
    pub fn next_due(&self, now: Instant, poll: bool) -> Option<f64> {
        let mut due = None;
        if self.dirty {
            let d = match self.last {
                None => 0.0,
                Some(t) => MIN_GAP.saturating_sub(now.saturating_duration_since(t)).as_secs_f64(),
            };
            due = Some(d);
        }
        if poll && self.dpms_ext && !self.dpms_notify {
            let d = self.next_poll.saturating_duration_since(now).as_secs_f64();
            due = Some(due.map_or(d, |x: f64| x.min(d)));
        }
        due
    }

    /// Reads the window tree and returns the pause decision.
    pub fn recompute<C: Connection>(&mut self, conn: &C, now: Instant) -> Result<Pause> {
        self.dirty = false;
        self.last = Some(now);
        let s = self.snapshot(conn)?;
        Ok(decide(&s))
    }

    /// Builds the snapshot `decide` reads. Windows that vanish mid-scan are skipped.
    pub fn snapshot<C: Connection>(&mut self, conn: &C) -> Result<Snapshot> {
        let me = self.output_rect(conn)?;
        let dpms_on = self.dpms_on(conn)?;
        let kids = conn.query_tree(self.root)?.reply()?.children;
        let attrs = batch(&kids, |w| conn.get_window_attributes(w))?;
        let geoms = batch(&kids, |w| conn.get_geometry(w))?;

        let mut tw: Vec<u32> = Vec::new();
        let mut tg: Vec<Geom> = Vec::new();
        for (i, &w) in kids.iter().enumerate() {
            let (Some(a), Some(g)) = (&attrs[i], &geoms[i]) else {
                continue;
            };
            if a.map_state != MapState::VIEWABLE || a.class == WindowClass::INPUT_ONLY {
                continue;
            }
            tw.push(w);
            tg.push(Geom::of(g));
        }

        let top_wm = props(conn, &tw, self.atoms.wm_state, AtomEnum::ANY, 1)?;
        let top_info = read_info(conn, &self.atoms, &tw, &tg)?;
        let trees = batch(&tw, |w| conn.query_tree(w))?;

        // Clients are grandchildren of the frame for tops without WM_STATE of their own.
        let mut gkids: Vec<(usize, u32)> = Vec::new();
        for (i, t) in trees.iter().enumerate() {
            if has_state(&top_wm[i]) {
                continue;
            }
            if let Some(t) = t {
                gkids.extend(t.children.iter().map(|&c| (i, c)));
            }
        }
        let gw: Vec<u32> = gkids.iter().map(|k| k.1).collect();
        let ggeom = batch(&gw, |w| conn.get_geometry(w))?;
        let gwm = props(conn, &gw, self.atoms.wm_state, AtomEnum::ANY, 1)?;
        let mut picks: Vec<(usize, u32, Geom)> = Vec::new();
        for (k, &(i, c)) in gkids.iter().enumerate() {
            if picks.iter().any(|p| p.0 == i) {
                continue;
            }
            if let Some(g) = &ggeom[k] {
                if has_state(&gwm[k]) {
                    picks.push((i, c, Geom::of(g)));
                }
            }
        }
        let pw: Vec<u32> = picks.iter().map(|p| p.1).collect();
        let pg: Vec<Geom> = picks.iter().map(|p| p.2).collect();
        let mut pinfo = read_info(conn, &self.atoms, &pw, &pg)?;

        let mut entries: Vec<Entry> = Vec::new();
        for (i, top) in top_info.into_iter().enumerate() {
            let Some(top) = top else { continue };
            let client = picks
                .iter()
                .position(|p| p.0 == i)
                .and_then(|j| pinfo[j].take());
            entries.push(Entry { top, client });
        }

        // The five-pixel alpha probe, for depth-32 targets without an opaque region.
        let need: Vec<usize> = (0..entries.len())
            .filter(|&i| self.needs_probe(&entries[i]))
            .collect();
        let mut shots = Vec::new();
        for &i in &need {
            let t = entries[i].target();
            let g = t.geom;
            for (px, py) in [(1, 1), (g.w - 2, 1), (1, g.h - 2), (g.w - 2, g.h - 2), (g.w / 2, g.h / 2)]
            {
                let c = conn.get_image(
                    ImageFormat::Z_PIXMAP,
                    t.win,
                    px as i16,
                    py as i16,
                    1,
                    1,
                    u32::MAX,
                )?;
                shots.push((i, c));
            }
        }
        let mut alphas: Vec<Vec<u8>> = vec![Vec::new(); entries.len()];
        for (i, c) in shots {
            let a = match live(c.reply())? {
                Some(r) => r.data.get(3).copied().unwrap_or(0),
                None => 0,
            };
            alphas[i].push(a);
        }

        let above: Vec<Win> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| self.win_of(e, &alphas[i]))
            .collect();

        // Property changes on each window we read, so the decision follows their state.
        let mut seen: HashSet<u32> = HashSet::new();
        for e in &entries {
            seen.insert(e.top.win);
            if let Some(c) = &e.client {
                seen.insert(c.win);
            }
        }
        for &w in &seen {
            if self.selected.insert(w) {
                conn.change_window_attributes(
                    w,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                )?;
            }
        }
        self.selected.retain(|w| seen.contains(w));

        Ok(Snapshot {
            me,
            above,
            dpms_on,
            lock_class: self.lock_class.clone(),
        })
    }

    fn needs_probe(&self, e: &Entry) -> bool {
        let t = e.target();
        matches!(self.argb, ArgbCovers::Probe)
            && t.geom.depth == 32
            && t.region.is_none()
            && t.geom.w >= 3
            && t.geom.h >= 3
            && !e.low_opacity()
    }

    fn win_of(&self, e: &Entry, alphas: &[u8]) -> Win {
        let t = e.target();
        let top = &e.top;
        let opaque = if e.low_opacity() {
            Opaque::No
        } else {
            match t.geom.depth {
                24 => Opaque::Yes,
                32 => match &self.argb {
                    ArgbCovers::Always => Opaque::Yes,
                    ArgbCovers::Never => Opaque::No,
                    ArgbCovers::Probe => match &t.region {
                        Some(r) => Opaque::Region(rects(r, e.origin())),
                        None if probe_opaque(alphas) => Opaque::Yes,
                        None => Opaque::No,
                    },
                },
                _ => Opaque::No,
            }
        };
        let fs = self.atoms.fullscreen;
        let fullscreen = top.net.contains(&fs)
            || e.client.as_ref().is_some_and(|c| c.net.contains(&fs));
        let class = if t.class.is_empty() {
            top.class.clone()
        } else {
            t.class.clone()
        };
        Win {
            rect: top.geom.rect(),
            class,
            depth: t.geom.depth,
            fullscreen,
            opaque,
        }
    }

    /// The primary output's rectangle (RandR), else the root's.
    fn output_rect<C: Connection>(&self, conn: &C) -> Result<Rect> {
        if self.has_randr {
            if let Some(p) = live(conn.randr_get_output_primary(self.root)?.reply())? {
                if p.output != 0 {
                    if let Some(oi) = live(conn.randr_get_output_info(p.output, 0)?.reply())? {
                        if oi.crtc != 0 {
                            if let Some(ci) = live(conn.randr_get_crtc_info(oi.crtc, 0)?.reply())? {
                                if ci.width > 0 && ci.height > 0 {
                                    return Ok(Rect {
                                        x: i32::from(ci.x),
                                        y: i32::from(ci.y),
                                        w: i32::from(ci.width),
                                        h: i32::from(ci.height),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(Geom::of(&conn.get_geometry(self.root)?.reply()?).rect())
    }

    fn dpms_on<C: Connection>(&self, conn: &C) -> Result<bool> {
        if !self.dpms_ext {
            return Ok(true);
        }
        Ok(match live(conn.dpms_info()?.reply())? {
            Some(i) => !i.state || i.power_level == DPMSMode::ON,
            None => true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a live X server on :0. Run with --ignored --nocapture. Read-only apart from the
    /// root event mask.
    #[test]
    #[ignore]
    fn live_snapshot() {
        let (conn, screen) = x11rb::connect(Some(":0")).expect("connect to :0");
        let root = conn.setup().roots[screen].root;
        let mut w = Watcher::new(&conn, root, "i3lock", ArgbCovers::Probe).expect("watcher");
        let snap = w.snapshot(&conn).expect("snapshot");
        println!("{snap:#?}");
        println!("decision: {:?}", decide(&snap));
        let t = Instant::now();
        let p = w.recompute(&conn, t).expect("recompute");
        println!("recompute: {:?} -> {:?}", t.elapsed(), p);
    }
}
