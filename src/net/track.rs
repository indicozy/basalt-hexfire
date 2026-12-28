// The tracker: which data level to show and what to ask next. Pure: inputs in, actions out, no sockets.
// Times are f64 milliseconds on a clock the caller owns; every wait is in ms too.
use crate::synth::Step;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level { Exact, Approx, Synthetic }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look { Experts, Dense }
/// What the picture is told. A cold grid (idle, unloaded, loading) is `Grid` followed by `Steer { active: false }`.
#[derive(Clone, Debug, PartialEq)]
pub enum SourceEvent {
    Grid { layers: u32, experts: u32, look: Look, level: Level, model: String },
    Hot(Step),
    Steer { cells: Vec<f32>, tok_s: f32, active: bool },
    Gone,
}

/// Every wait in the state table, in ms.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Intervals {
    pub paused_health_ms: f64,
    pub absent_health_ms: f64,
    pub unauthorized_ms: f64,
    pub cold_health_ms: f64,
    pub approx_active_ms: f64,
    pub approx_idle_ms: f64,
    pub live_retry_ms: f64,
    pub busy_ms: f64,
    pub reconnect_ms: f64,
    /// Minimum gap between two requests (the "never two within a second" rule).
    pub request_floor_ms: f64,
}

impl Default for Intervals {
    fn default() -> Self {
        Intervals {
            paused_health_ms: 30_000.0,
            absent_health_ms: 15_000.0,
            unauthorized_ms: 60_000.0,
            cold_health_ms: 5_000.0,
            approx_active_ms: 1_000.0,
            approx_idle_ms: 3_000.0,
            live_retry_ms: 600_000.0,
            busy_ms: 10_000.0,
            reconnect_ms: 1_000.0,
            request_floor_ms: 1_000.0,
        }
    }
}

/// The GET endpoints. Paths never carry a query string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Get { Health, Metrics, Props }

impl Get {
    pub fn path(self) -> &'static str {
        match self {
            Get::Health => "/health",
            Get::Metrics => "/metrics",
            Get::Props => "/props",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Get(Get),
    OpenStream,
    CloseStream,
    Emit(SourceEvent),
    Log(String),
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Health {
    pub model: Option<String>,
    pub loaded: bool,
    pub loading: bool,
    pub swap: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Metrics {
    pub started: Option<u64>,
    pub model: Option<String>,
    pub expert_total: Option<u32>,
    /// `experts_map.kind`; None when experts_map is null or missing.
    pub kind: Option<String>,
    pub routed: Vec<f32>,
    pub recent: Vec<f32>,
    pub active: bool,
    pub tok_s: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    Tick,
    Paused,
    Resumed,
    Health(Health),
    Metrics(Metrics),
    Props { model_path: String },
    Unauthorized,
    Unavailable503,
    Unreachable,
    StreamOpened,
    StreamGrid { supported: bool, layers: u32, experts: u32 },
    StreamHot(Step),
    StreamRefused(u16),
    StreamEnded,
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => true,
    }
}

fn text(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_owned)
}

/// Model names are shown on screen: keep at most 256 bytes, cut on a character boundary.
fn clip_name(mut s: String) -> String {
    if s.len() > 256 {
        let mut end = 256;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

fn nums(v: Option<&Value>) -> Vec<f32> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect())
        .unwrap_or_default()
}

pub fn parse_health(body: &[u8]) -> Health {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    Health {
        model: text(v.get("model")).map(clip_name),
        loaded: v.get("loaded").and_then(Value::as_bool).unwrap_or(false),
        loading: truthy(v.get("loading")),
        swap: truthy(v.get("swap")),
    }
}

pub fn parse_metrics(body: &[u8]) -> Metrics {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let map = v.get("experts_map").filter(|x| !x.is_null());
    let live = v.get("live");
    let state = live.and_then(|l| l.get("state")).and_then(Value::as_str);
    let slots = live
        .and_then(|l| l.get("slots"))
        .and_then(|s| s.get("active"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let engine = v.get("engine");
    let total = map
        .and_then(|m| m.get("total"))
        .and_then(Value::as_u64)
        .or_else(|| engine.and_then(|e| e.get("expert_total")).and_then(Value::as_u64));
    Metrics {
        started: v.get("started").and_then(Value::as_u64),
        model: text(engine.and_then(|e| e.get("model"))).map(clip_name),
        expert_total: total.map(|t| t as u32),
        kind: text(map.and_then(|m| m.get("kind"))),
        routed: nums(map.and_then(|m| m.get("routed"))),
        recent: nums(map.and_then(|m| m.get("recent"))),
        active: state.map_or(false, |s| s != "idle") || slots > 0,
        tok_s: live.and_then(|l| l.get("tok_s")).and_then(Value::as_f64).map(|x| x as f32),
    }
}

/// Maps (model, expert total, model_path) to (layers, experts).
pub type Resolve = Box<dyn Fn(&str, u32, &str) -> (u32, u32)>;

/// Size shown while the server is absent or unauthorized and no grid was shown before.
const SYNTH_DIMS: (u32, u32) = (40, 256);
const DENSE_DIMS: (u32, u32) = (16, 36);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Req { Get(Get), Stream }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode { Absent, Unauthorized, Cold, Loaded }

#[derive(Clone, Debug, PartialEq)]
struct Approx { look: Look, total: Option<u32>, cells: Vec<f32>, tok: f32, active: bool }

#[derive(Clone, Debug, PartialEq)]
struct GridId { model: String, layers: u32, experts: u32, look: Look, level: Level }

pub struct Tracker {
    iv: Intervals,
    resolve: Resolve,
    paused: bool,
    mode: Mode,
    model: String,
    in_flight: Option<Req>,
    last_req: Option<f64>,
    next_health: Option<f64>,
    next_metrics: Option<f64>,
    /// When the live stream may be (re)opened.
    live_at: Option<f64>,
    props_due: Option<f64>,
    want_key: Option<(String, u32)>,
    props: Option<(String, u32, String)>,
    started: Option<u64>,
    approx: Option<Approx>,
    last_grid: Option<GridId>,
    last_steer: Option<bool>,
    logged_401: bool,
}

impl Tracker {
    pub fn new(iv: Intervals, resolve: Resolve) -> Tracker {
        Tracker {
            iv,
            resolve,
            paused: false,
            mode: Mode::Absent,
            model: String::new(),
            in_flight: None,
            last_req: None,
            next_health: Some(0.0),
            next_metrics: None,
            live_at: None,
            props_due: None,
            want_key: None,
            props: None,
            started: None,
            approx: None,
            last_grid: None,
            last_steer: None,
            logged_401: false,
        }
    }

    /// The time (ms) of the next request this tracker would make, or None while one is in flight.
    pub fn next_at(&self) -> Option<f64> {
        let (at, _) = self.want()?;
        Some(self.floored(at))
    }

    pub fn on(&mut self, input: Input, now: f64) -> Vec<Action> {
        let mut out = Vec::new();
        match input {
            Input::Tick => {}
            Input::Paused => self.pause(now, &mut out),
            Input::Resumed => self.resume(now, &mut out),
            Input::Health(h) => self.got_health(h, now, &mut out),
            Input::Metrics(m) => self.got_metrics(m, now, &mut out),
            Input::Props { model_path } => self.got_props(model_path, &mut out),
            Input::Unauthorized => self.unauthorized(now, &mut out),
            Input::Unavailable503 => self.cold(now, &mut out),
            Input::Unreachable => self.absent(now, &mut out),
            Input::StreamOpened => {}
            Input::StreamGrid { supported, layers, experts } => {
                if self.in_flight == Some(Req::Stream) {
                    if supported {
                        let id = GridId { model: self.model.clone(), layers, experts, look: Look::Experts, level: Level::Exact };
                        self.set_grid(id, &mut out);
                    } else {
                        out.push(Action::CloseStream);
                        self.in_flight = None;
                        self.live_at = Some(now + self.iv.live_retry_ms);
                        self.next_metrics = Some(now);
                    }
                }
            }
            Input::StreamHot(step) => {
                if self.in_flight == Some(Req::Stream) && self.mode == Mode::Loaded {
                    out.push(Action::Emit(SourceEvent::Hot(step)));
                }
            }
            Input::StreamRefused(status) => {
                if self.in_flight == Some(Req::Stream) {
                    self.in_flight = None;
                    match status {
                        401 => self.unauthorized(now, &mut out),
                        503 => {
                            self.live_at = Some(now + self.iv.busy_ms);
                            self.next_metrics = Some(now);
                        }
                        _ => {
                            self.live_at = Some(now + self.iv.live_retry_ms);
                            self.next_metrics = Some(now);
                        }
                    }
                }
            }
            Input::StreamEnded => {
                if self.in_flight == Some(Req::Stream) {
                    self.in_flight = None;
                    self.next_health = Some(now);
                    self.live_at = Some(now + self.iv.reconnect_ms);
                    self.next_metrics = None;
                }
            }
        }
        self.pump(now, &mut out);
        out
    }

    // ---- scheduling ----

    fn want(&self) -> Option<(f64, Req)> {
        if self.in_flight.is_some() {
            return None;
        }
        if let Some(t) = self.next_health {
            return Some((t, Req::Get(Get::Health)));
        }
        if self.paused || self.mode != Mode::Loaded {
            return None;
        }
        if let Some(t) = self.props_due {
            return Some((t, Req::Get(Get::Props)));
        }
        match (self.live_at, self.next_metrics) {
            (Some(l), Some(m)) if l <= m => Some((l, Req::Stream)),
            (Some(l), None) => Some((l, Req::Stream)),
            (_, Some(m)) => Some((m, Req::Get(Get::Metrics))),
            (None, None) => None,
        }
    }

    fn floored(&self, at: f64) -> f64 {
        match self.last_req {
            Some(l) => at.max(l + self.iv.request_floor_ms),
            None => at,
        }
    }

    fn pump(&mut self, now: f64, out: &mut Vec<Action>) {
        let Some((at, req)) = self.want() else { return };
        if self.floored(at) > now {
            return;
        }
        self.last_req = Some(now);
        self.in_flight = Some(req);
        match req {
            Req::Get(g) => {
                match g {
                    Get::Health => self.next_health = None,
                    Get::Metrics => self.next_metrics = None,
                    Get::Props => self.props_due = None,
                }
                out.push(Action::Get(g));
            }
            Req::Stream => {
                self.live_at = None;
                self.approx = None;
                out.push(Action::OpenStream);
            }
        }
    }

    fn gap(&self, ms: f64) -> f64 {
        if self.paused { self.iv.paused_health_ms } else { ms }
    }

    fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        if mode != Mode::Loaded {
            self.live_at = None;
            self.next_metrics = None;
            self.approx = None;
            self.props_due = None;
        }
    }

    fn swapped(&mut self, now: f64) {
        self.live_at = Some(now);
        self.approx = None;
    }

    // ---- inputs ----

    fn pause(&mut self, now: f64, out: &mut Vec<Action>) {
        if self.paused {
            return;
        }
        self.paused = true;
        if self.in_flight == Some(Req::Stream) {
            out.push(Action::CloseStream);
            self.in_flight = None;
        }
        self.next_health = Some(now + self.iv.paused_health_ms);
    }

    fn resume(&mut self, now: f64, out: &mut Vec<Action>) {
        if !self.paused {
            return;
        }
        self.paused = false;
        self.next_health = Some(now);
        self.next_metrics = None;
        self.live_at = if self.mode == Mode::Loaded { Some(now) } else { None };
        self.refresh(out);
    }

    fn got_health(&mut self, h: Health, now: f64, out: &mut Vec<Action>) {
        self.in_flight = None;
        if let Some(name) = h.model.clone().filter(|n| !n.is_empty()) {
            if !self.model.is_empty() && name != self.model {
                self.swapped(now);
            }
            self.model = name;
        }
        let loaded = h.loaded && !h.loading && !h.swap;
        if loaded {
            self.set_mode(Mode::Loaded);
            if self.live_at.is_none() {
                self.live_at = Some(now);
            }
            self.next_health = None;
        } else {
            self.set_mode(Mode::Cold);
            self.next_health = Some(now + self.gap(self.iv.cold_health_ms));
        }
        if self.paused {
            self.next_health = Some(now + self.iv.paused_health_ms);
        }
        self.refresh(out);
    }

    fn got_metrics(&mut self, m: Metrics, now: f64, out: &mut Vec<Action>) {
        self.in_flight = None;
        if self.mode != Mode::Loaded {
            return;
        }
        if let Some(s) = m.started {
            if self.started.map_or(false, |p| p != s) {
                self.live_at = Some(now);
            }
            self.started = Some(s);
        }
        if let Some(name) = m.model.clone().filter(|n| !n.is_empty()) {
            if !self.model.is_empty() && name != self.model {
                self.swapped(now);
            }
            self.model = name;
        }
        if let Some(kind) = m.kind.as_deref() {
            let look = if kind == "weights" { Look::Dense } else { Look::Experts };
            let cells = if m.routed.iter().any(|&v| v != 0.0) { m.routed.clone() } else { m.recent.clone() };
            if look == Look::Experts {
                if let Some(t) = m.expert_total {
                    if !self.props_match(t) {
                        self.props_due = Some(now);
                        self.want_key = Some((self.model.clone(), t));
                    }
                }
            }
            self.approx = Some(Approx { look, total: m.expert_total, cells, tok: m.tok_s.unwrap_or(40.0), active: m.active });
        } else {
            // No expert map: unloaded, or not known yet. Let the fire cool and ask /health what happened.
            if let Some(a) = self.approx.as_mut() {
                a.active = false;
                a.cells.clear();
            }
            self.next_health = Some(now + self.iv.approx_idle_ms);
        }
        let gap = if m.active { self.iv.approx_active_ms } else { self.iv.approx_idle_ms };
        self.next_metrics = Some(now + gap);
        self.refresh(out);
    }

    fn got_props(&mut self, model_path: String, out: &mut Vec<Action>) {
        self.in_flight = None;
        if let Some((m, t)) = self.want_key.take() {
            self.props = Some((m, t, model_path));
        }
        self.refresh(out);
    }

    fn unauthorized(&mut self, now: f64, out: &mut Vec<Action>) {
        self.in_flight = None;
        if !self.logged_401 {
            self.logged_401 = true;
            out.push(Action::Log("set HEXFIRE_API_KEY".to_string()));
        }
        self.set_mode(Mode::Unauthorized);
        self.next_health = Some(now + self.gap(self.iv.unauthorized_ms));
        self.refresh(out);
    }

    fn cold(&mut self, now: f64, out: &mut Vec<Action>) {
        self.in_flight = None;
        self.set_mode(Mode::Cold);
        self.next_health = Some(now + self.gap(self.iv.cold_health_ms));
        self.refresh(out);
    }

    fn absent(&mut self, now: f64, out: &mut Vec<Action>) {
        self.in_flight = None;
        self.set_mode(Mode::Absent);
        self.next_health = Some(now + self.gap(self.iv.absent_health_ms));
        self.refresh(out);
    }

    // ---- display ----

    fn props_match(&self, t: u32) -> bool {
        matches!(&self.props, Some((m, pt, _)) if *m == self.model && *pt == t)
    }

    fn approx_dims(&self, a: &Approx) -> Option<(u32, u32)> {
        match a.look {
            Look::Dense => Some(DENSE_DIMS),
            Look::Experts => {
                let t = a.total?;
                match &self.props {
                    Some((m, pt, path)) if *m == self.model && *pt == t => {
                        Some((self.resolve)(self.model.as_str(), t, path.as_str()))
                    }
                    _ => None,
                }
            }
        }
    }

    fn refresh(&mut self, out: &mut Vec<Action>) {
        if self.paused {
            return;
        }
        match self.mode {
            Mode::Absent | Mode::Unauthorized => self.show_off(Level::Synthetic, Some(SYNTH_DIMS), out),
            Mode::Cold => self.show_off(Level::Approx, None, out),
            Mode::Loaded => {
                if self.in_flight == Some(Req::Stream) {
                    return;
                }
                let Some(a) = self.approx.clone() else { return };
                if let Some((layers, experts)) = self.approx_dims(&a) {
                    let id = GridId { model: self.model.clone(), layers, experts, look: a.look, level: Level::Approx };
                    self.set_grid(id, out);
                }
                self.steer(a.cells, a.tok, a.active, out);
            }
        }
    }

    /// Shows the last grid (or the fallback size) at `level`, with the steer switched off.
    fn show_off(&mut self, level: Level, fallback: Option<(u32, u32)>, out: &mut Vec<Action>) {
        let id = match (&self.last_grid, fallback) {
            (Some(g), _) => GridId { model: g.model.clone(), layers: g.layers, experts: g.experts, look: g.look, level },
            (None, Some((layers, experts))) => GridId { model: self.model.clone(), layers, experts, look: Look::Experts, level },
            (None, None) => return,
        };
        let changed = self.set_grid(id, out);
        if changed || self.last_steer != Some(false) {
            self.steer(Vec::new(), 0.0, false, out);
        }
    }

    fn set_grid(&mut self, id: GridId, out: &mut Vec<Action>) -> bool {
        if self.last_grid.as_ref() == Some(&id) {
            return false;
        }
        out.push(Action::Emit(SourceEvent::Grid {
            layers: id.layers,
            experts: id.experts,
            look: id.look,
            level: id.level,
            model: id.model.clone(),
        }));
        self.last_grid = Some(id);
        true
    }

    fn steer(&mut self, cells: Vec<f32>, tok: f32, active: bool, out: &mut Vec<Action>) {
        self.last_steer = Some(active);
        out.push(Action::Emit(SourceEvent::Steer { cells, tok_s: tok, active }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tr() -> Tracker {
        Tracker::new(Intervals::default(), Box::new(|_, _, _| (40, 256)))
    }

    fn health(loaded: bool, model: &str) -> Input {
        Input::Health(Health { model: Some(model.to_string()), loaded, loading: false, swap: false })
    }

    fn metrics(kind: Option<&str>, total: Option<u32>, active: bool) -> Metrics {
        Metrics {
            started: Some(1),
            model: Some("A".to_string()),
            expert_total: total,
            kind: kind.map(str::to_string),
            routed: vec![0.0; 4],
            recent: vec![1.0, 2.0, 0.0, 0.0],
            active,
            tok_s: Some(20.0),
        }
    }

    fn grids(acts: &[Action]) -> Vec<SourceEvent> {
        acts.iter()
            .filter_map(|a| match a {
                Action::Emit(e) if matches!(e, SourceEvent::Grid { .. }) => Some(e.clone()),
                _ => None,
            })
            .collect()
    }

    fn grid(layers: u32, experts: u32, look: Look, level: Level, model: &str) -> SourceEvent {
        SourceEvent::Grid { layers, experts, look, level, model: model.to_string() }
    }

    /// Brings a tracker to loaded model "A" with the stream open at t = 1000.
    fn loaded_stream_open() -> Tracker {
        let mut t = tr();
        assert_eq!(t.on(Input::Tick, 0.0), vec![Action::Get(Get::Health)]);
        t.on(health(true, "A"), 1.0);
        assert_eq!(t.on(Input::Tick, 1000.0), vec![Action::OpenStream]);
        t.on(Input::StreamOpened, 1001.0);
        t
    }

    /// Ticks forward, answering each metrics poll with an idle reply, until the stream is asked for.
    fn drive_to_stream(t: &mut Tracker) -> f64 {
        for _ in 0..5000 {
            let at = t.next_at().expect("something is scheduled");
            let acts = t.on(Input::Tick, at);
            if acts.contains(&Action::OpenStream) {
                return at;
            }
            if acts.contains(&Action::Get(Get::Metrics)) {
                t.on(Input::Metrics(metrics(Some("experts"), None, false)), at);
            }
        }
        panic!("no stream request");
    }

    #[test]
    fn unload_during_generation_cools_and_asks_health() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamRefused(404), 1002.0);
        t.on(Input::Tick, 3000.0);
        let a = t.on(Input::Metrics(metrics(Some("experts"), Some(10240), true)), 3001.0);
        assert!(a.iter().any(|x| matches!(x, Action::Emit(SourceEvent::Steer { active: true, .. }))), "{a:?}");
        t.on(Input::Tick, 5000.0);
        t.on(Input::Props { model_path: String::new() }, 5001.0);
        t.on(Input::Tick, 7000.0);
        let a = t.on(Input::Metrics(metrics(None, None, false)), 7001.0);
        assert!(a.iter().any(|x| matches!(x, Action::Emit(SourceEvent::Steer { active: false, .. }))), "{a:?}");
        assert!(t.on(Input::Tick, 11000.0).contains(&Action::Get(Get::Health)));
        // still loaded: the metrics polls go on
        t.on(health(true, "A"), 11001.0);
        assert!(t.on(Input::Tick, 13000.0).contains(&Action::Get(Get::Metrics)));
    }

    #[test]
    fn first_tick_asks_health_and_waits_for_it() {
        let mut t = tr();
        assert_eq!(t.on(Input::Tick, 0.0), vec![Action::Get(Get::Health)]);
        assert_eq!(t.next_at(), None);
    }

    #[test]
    fn row_absent_shows_synthetic_and_checks_health_every_15s() {
        let mut t = tr();
        t.on(Input::Tick, 0.0);
        let a = t.on(Input::Unreachable, 5.0);
        assert_eq!(grids(&a), vec![grid(40, 256, Look::Experts, Level::Synthetic, "")]);
        assert_eq!(t.next_at(), Some(15005.0));
        assert_eq!(t.on(Input::Tick, 15005.0), vec![Action::Get(Get::Health)]);
        // server back: loaded, so the stream opens after the 1 s floor
        t.on(health(true, "A"), 15006.0);
        assert_eq!(t.next_at(), Some(16005.0));
    }

    #[test]
    fn row_401_logs_once_and_retries_in_60s() {
        let mut t = tr();
        t.on(Input::Tick, 0.0);
        let a = t.on(Input::Unauthorized, 1.0);
        assert!(a.iter().any(|x| matches!(x, Action::Log(s) if s.contains("HEXFIRE_API_KEY"))));
        assert_eq!(t.next_at(), Some(60001.0));
        assert_eq!(t.on(Input::Tick, 60001.0), vec![Action::Get(Get::Health)]);
        let b = t.on(Input::Unauthorized, 60002.0);
        assert!(!b.iter().any(|x| matches!(x, Action::Log(_))));
    }

    #[test]
    fn row_503_is_cold_grid_and_health_every_5s() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamGrid { supported: true, layers: 40, experts: 256 }, 1002.0);
        t.on(Input::StreamEnded, 1500.0);
        assert_eq!(t.on(Input::Tick, 2000.0), vec![Action::Get(Get::Health)]);
        let a = t.on(Input::Unavailable503, 2001.0);
        assert_eq!(grids(&a), vec![grid(40, 256, Look::Experts, Level::Approx, "A")]);
        assert!(a.contains(&Action::Emit(SourceEvent::Steer { cells: vec![], tok_s: 0.0, active: false })));
        assert_eq!(t.next_at(), Some(7001.0));
    }

    #[test]
    fn row_loaded_stream_is_exact_and_holds_the_slot() {
        let mut t = loaded_stream_open();
        let a = t.on(Input::StreamGrid { supported: true, layers: 40, experts: 256 }, 1002.0);
        assert_eq!(grids(&a), vec![grid(40, 256, Look::Experts, Level::Exact, "A")]);
        assert_eq!(t.next_at(), None);
        assert!(t.on(Input::Tick, 5000.0).is_empty());
    }

    #[test]
    fn row_live_404_polls_metrics_and_retries_live_in_10_min() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamRefused(404), 1001.0);
        assert_eq!(t.on(Input::Tick, 2000.0), vec![Action::Get(Get::Metrics)]);
        let a = t.on(Input::Metrics(metrics(Some("experts"), None, false)), 2010.0);
        assert!(a.iter().any(|x| matches!(x, Action::Emit(SourceEvent::Steer { active: false, .. }))));
        assert_eq!(t.next_at(), Some(5010.0));
        t.on(Input::Tick, 5010.0);
        t.on(Input::Metrics(metrics(Some("experts"), None, true)), 5020.0);
        assert_eq!(t.next_at(), Some(6020.0));
        let at = drive_to_stream(&mut t);
        assert!(at >= 601001.0 && at < 604001.0, "stream retried at {at}");
    }

    #[test]
    fn row_live_503_is_approx_for_10s_then_retry() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamRefused(503), 1001.0);
        let at = drive_to_stream(&mut t);
        assert!(at >= 11001.0 && at < 14001.0, "stream retried at {at}");
    }

    #[test]
    fn row_unsupported_grid_closes_stream_and_goes_approx() {
        let mut t = loaded_stream_open();
        let a = t.on(Input::StreamGrid { supported: false, layers: 0, experts: 0 }, 1002.0);
        assert!(a.contains(&Action::CloseStream));
        assert_eq!(t.next_at(), Some(2000.0));
    }

    #[test]
    fn row_paused_closes_stream_and_polls_health_every_30s() {
        let mut t = loaded_stream_open();
        let a = t.on(Input::Paused, 3000.0);
        assert!(a.contains(&Action::CloseStream));
        assert_eq!(t.next_at(), Some(33000.0));
        assert_eq!(t.on(Input::Tick, 33000.0), vec![Action::Get(Get::Health)]);
        // still loaded, but paused: no stream
        let b = t.on(health(true, "A"), 33001.0);
        assert!(!b.contains(&Action::OpenStream));
        assert_eq!(t.next_at(), Some(63001.0));
        let c = t.on(Input::Resumed, 40000.0);
        assert_eq!(c, vec![Action::Get(Get::Health)]);
    }

    #[test]
    fn model_swap_a_to_b_reopens_stream_with_new_model() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamGrid { supported: true, layers: 40, experts: 256 }, 1002.0);
        assert_eq!(t.on(Input::StreamEnded, 5000.0), vec![Action::Get(Get::Health)]);
        t.on(health(true, "B"), 5001.0);
        assert_eq!(t.next_at(), Some(6000.0));
        assert_eq!(t.on(Input::Tick, 6000.0), vec![Action::OpenStream]);
        let a = t.on(Input::StreamGrid { supported: true, layers: 40, experts: 256 }, 6002.0);
        assert_eq!(grids(&a), vec![grid(40, 256, Look::Experts, Level::Exact, "B")]);
    }

    #[test]
    fn unload_then_load_goes_cold_then_streams_again() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamGrid { supported: true, layers: 40, experts: 256 }, 1002.0);
        t.on(Input::StreamEnded, 5000.0);
        t.on(Input::Tick, 5000.0);
        let a = t.on(health(false, "A"), 5001.0);
        assert_eq!(grids(&a), vec![grid(40, 256, Look::Experts, Level::Approx, "A")]);
        assert_eq!(t.next_at(), Some(10001.0));
        assert_eq!(t.on(Input::Tick, 10001.0), vec![Action::Get(Get::Health)]);
        t.on(health(true, "A"), 10002.0);
        assert_eq!(t.next_at(), Some(11001.0));
        assert_eq!(t.on(Input::Tick, 11001.0), vec![Action::OpenStream]);
    }

    #[test]
    fn dense_model_shows_16x36_at_once() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamRefused(404), 1001.0);
        t.on(Input::Tick, 2000.0);
        let a = t.on(Input::Metrics(metrics(Some("weights"), None, false)), 2010.0);
        assert_eq!(grids(&a), vec![grid(16, 36, Look::Dense, Level::Approx, "A")]);
    }

    #[test]
    fn null_experts_map_keeps_the_last_grid() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamRefused(404), 1001.0);
        t.on(Input::Tick, 2000.0);
        t.on(Input::Metrics(metrics(Some("weights"), None, false)), 2010.0);
        t.on(Input::Tick, 5010.0);
        let a = t.on(Input::Metrics(metrics(None, None, false)), 5020.0);
        assert!(grids(&a).is_empty());
    }

    #[test]
    fn experts_grid_size_comes_from_props_and_resolve() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamRefused(404), 1001.0);
        t.on(Input::Tick, 2000.0);
        t.on(Input::Metrics(metrics(Some("experts"), Some(10240), false)), 2010.0);
        assert_eq!(t.next_at(), Some(3000.0));
        assert_eq!(t.on(Input::Tick, 3000.0), vec![Action::Get(Get::Props)]);
        let a = t.on(Input::Props { model_path: "/m.basalt".to_string() }, 3001.0);
        assert_eq!(grids(&a), vec![grid(40, 256, Look::Experts, Level::Approx, "A")]);
    }

    #[test]
    fn started_change_retries_live_now() {
        let mut t = loaded_stream_open();
        t.on(Input::StreamRefused(404), 1001.0);
        t.on(Input::Tick, 2000.0);
        t.on(Input::Metrics(metrics(Some("experts"), None, false)), 2010.0);
        t.on(Input::Tick, 5010.0);
        let mut m = metrics(Some("experts"), None, false);
        m.started = Some(2);
        t.on(Input::Metrics(m), 5020.0);
        assert_eq!(t.next_at(), Some(6010.0));
    }

    #[test]
    fn one_request_in_flight_and_never_two_within_a_second() {
        let mut t = tr();
        assert_eq!(t.on(Input::Tick, 0.0), vec![Action::Get(Get::Health)]);
        assert!(t.on(Input::Tick, 0.5).is_empty());
        t.on(health(true, "A"), 0.5);
        assert!(t.on(Input::Tick, 999.0).is_empty());
        assert_eq!(t.on(Input::Tick, 1000.0), vec![Action::OpenStream]);
    }

    #[test]
    fn intervals_default_has_nothing_under_1000_ms() {
        let d = Intervals::default();
        let all = [
            d.paused_health_ms, d.absent_health_ms, d.unauthorized_ms, d.cold_health_ms,
            d.approx_active_ms, d.approx_idle_ms, d.live_retry_ms, d.busy_ms,
            d.reconnect_ms, d.request_floor_ms,
        ];
        assert!(all.iter().all(|&ms| ms >= 1000.0), "{all:?}");
    }

    #[test]
    fn no_get_path_has_a_query_string() {
        for g in [Get::Health, Get::Metrics, Get::Props] {
            assert!(!g.path().contains('?'));
            assert!(g.path().starts_with('/'));
        }
    }

    #[test]
    fn parsers_tolerate_missing_and_null_fields() {
        let h = parse_health(br#"{"model":null,"loaded":true,"swap":null}"#);
        assert_eq!(h.model, None);
        assert!(h.loaded && !h.loading && !h.swap);
        assert_eq!(parse_health(b"not json"), Health::default());
        let m = parse_metrics(br#"{"experts_map":{"kind":"experts","routed":[0,0,3],"recent":[1]},"live":{"state":"idle","slots":{"active":0}}}"#);
        assert_eq!(m.kind.as_deref(), Some("experts"));
        assert_eq!(m.routed, vec![0.0, 0.0, 3.0]);
        assert!(!m.active);
        let n = parse_metrics(br#"{"experts_map":null,"live":{"state":"generating"}}"#);
        assert_eq!(n.kind, None);
        assert!(n.active);
    }
}
