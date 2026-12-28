//! The simulation: synthetic or steered steps through the queue and the scene's player into the fire store, plus the per-cell
//! base level. Source events change the grid (fade out, rebuild, fade in), play hot steps, or steer the cells.
use crate::feed::Queue;
use crate::fire::Store;
use crate::net::track::{Level, Look, SourceEvent};
use crate::synth::{Steered, Step, Synth};
use crate::scene::{self, Player, Scene};

const QUEUE_DELAY_MS: f64 = 0.0; // a step may play as soon as it is due
const QUEUE_MAX_MS: f64 = 250.0; // a step later than this plays at once
const HOT_DELAY_MS: f64 = 150.0; // a hot step waits this long before it plays
const HOT_MAX_MS: f64 = 300.0; // a hot step later than this plays at once
const FADE_MS: f64 = 300.0; // a grid change fades out, then in, over this long each
const BASE_EVERY_MS: f64 = 1000.0; // the base level is refreshed at most this often
const BASE_TAU_MS: f64 = 10000.0; // the recent-pick memory of a cell fades with this time constant
const BASE_TOP: f64 = 0.99; // the base level's scale is this percentile of the cells' picks
const COOL_EPS: f64 = 1e-3; // steered and idle: recent picks below this are forgotten, so the sim cools
const DENSE_ROWS_MAX: f64 = 30.0; // dense look: rows lit a second at most
const DENSE_LEVEL: f32 = 0.5; // dense look: the level of a lit row
const DEFAULT_LAYERS: u32 = 32; // the synthetic grid that Gone returns to
const DEFAULT_EXPERTS: u32 = 224;

/// What the grid is: its size, look, data level and model.
#[derive(Clone, Debug, PartialEq)]
struct Layout {
    layers: u32,
    experts: u32,
    look: Look,
    level: Level,
    model: String,
}

impl Layout {
    fn synthetic(layers: u32, experts: u32) -> Layout {
        Layout { layers, experts, look: Look::Experts, level: Level::Synthetic, model: String::new() }
    }

    fn cells(&self) -> usize {
        (self.layers as usize) * (self.experts as usize)
    }
}

pub struct Sim {
    seed: u64,
    busy: bool,
    synth: Synth,
    steer: Steered,
    steer_cells: Vec<f32>,
    tok_s: f32,
    steer_on: bool,
    pub store: Store,
    scene: Scene,
    player: Box<dyn Player>,
    queue: Queue<Step>,
    hot: Queue<Step>,
    hot_until: f64,
    frame_ms: f64,
    /// recent picks per cell, decayed each refresh
    recent: Vec<f64>,
    base: Vec<f32>,
    base_at: f64,
    base_dirty: bool,
    base_live: bool,
    layout: Layout,
    pending: Option<Layout>,
    layout_ver: u64,
    /// true once the source has sent any event; the picture waits for it
    heard: bool,
    /// 0..1, cached at the last advance or apply
    fade: f32,
    fade_to: f32,
    fade_at: f64,
    /// dense look: the next row to light and when
    row: usize,
    row_at: f64,
    last_now: f64,
    #[cfg(test)]
    rows_seen: Vec<usize>,
}

impl Sim {
    #[cfg(test)]
    pub fn new(seed: u64, layers: u32, experts: u32, busy: bool, fps: f64) -> Sim {
        Sim::with_scene(seed, layers, experts, busy, fps, Scene::Core)
    }

    /// A synthetic run of `layers` x `experts` cells, drawn at `fps`. `busy` removes the generator's pauses.
    pub fn with_scene(seed: u64, layers: u32, experts: u32, busy: bool, fps: f64, scene: Scene) -> Sim {
        let n = (layers as usize) * (experts as usize);
        Sim {
            seed,
            busy,
            synth: Synth::new(seed, layers, experts, busy),
            steer: Steered::new("", layers, experts),
            steer_cells: Vec::new(),
            tok_s: 0.0,
            steer_on: false,
            store: Store::with_curve(n, scene::style(scene, false).curve),
            scene,
            player: scene::player(scene, layers, experts),
            queue: Queue::new(QUEUE_DELAY_MS, QUEUE_MAX_MS),
            hot: Queue::new(HOT_DELAY_MS, HOT_MAX_MS),
            hot_until: 0.0,
            frame_ms: 1000.0 / fps,
            recent: vec![0.0; n],
            base: vec![0.0; n],
            base_at: 0.0,
            base_dirty: true,
            base_live: false,
            layout: Layout::synthetic(layers, experts),
            pending: None,
            layout_ver: 0,
            heard: false,
            fade: 1.0,
            fade_to: 1.0,
            fade_at: 0.0,
            row: 0,
            row_at: 0.0,
            last_now: 0.0,
            #[cfg(test)]
            rows_seen: Vec::new(),
        }
    }

    /// Generates and plays what is due at `now` (ms). True when a frame must be drawn: a step played, a cell
    /// still glows, the base level changed, or the grid faded.
    pub fn advance(&mut self, now: f64) -> bool {
        self.last_now = now;
        let mut drawn = self.settle(now);
        if self.layout.level == Level::Synthetic {
            for (at, step) in self.synth.until(now) {
                self.queue.push(step, at);
            }
        } else if self.layout.level == Level::Approx {
            if self.layout.look == Look::Dense {
                drawn |= self.dense_due(now).is_some();
            } else {
                for (at, step) in self.steer.until(now) {
                    self.queue.push(step, at);
                }
            }
        }
        let due = self.queue.take(now, self.frame_ms);
        let hot_due = self.hot.take(now, self.frame_ms);
        let played = !due.is_empty() || !hot_due.is_empty();
        for step in due.iter().chain(hot_due.iter()) {
            self.play(step, now);
        }
        let moved = self.player.advance(now, &mut self.store);
        let refreshed = now - self.base_at >= BASE_EVERY_MS && self.refresh_wanted();
        if refreshed {
            self.refresh_base(now);
        }
        let hot = self.store.tick(now);
        drawn || played || hot || refreshed || moved
    }

    /// Applies a source event at `now` (ms).
    pub fn apply(&mut self, ev: SourceEvent, now: f64) {
        self.heard = true;
        match ev {
            SourceEvent::Grid { layers, experts, look, level, model } => {
                // Sizes outside the supported range are ignored: the picture shown now stays.
                let ok = (1..=1024).contains(&layers)
                    && (1..=4096).contains(&experts)
                    && (layers as u64) * (experts as u64) <= 1 << 20;
                if ok {
                    self.request(Layout { layers, experts, look, level, model }, now);
                }
            }
            SourceEvent::Hot(step) => {
                self.settle(now);
                if self.fits(&step) {
                    self.hot.push(step, now);
                    self.hot_until = self.hot_until.max(now + HOT_MAX_MS);
                }
            }
            SourceEvent::Steer { cells, tok_s, active } => {
                self.settle(now);
                self.steer_cells = cells;
                self.tok_s = tok_s;
                self.steer_on = active;
                self.steer.set(&self.steer_cells, tok_s, active, now);
            }
            SourceEvent::Gone => {
                self.settle(now);
                self.steer_cells.clear();
                self.tok_s = 0.0;
                self.steer_on = false;
                self.request(Layout::synthetic(DEFAULT_LAYERS, DEFAULT_EXPERTS), now);
            }
        }
    }

    /// The grid's fade, 0..1, as of the last advance or apply. The painter scales its output by it.
    pub fn fade(&self) -> f32 {
        self.fade
    }

    /// Bumped each time the grid is rebuilt (size, look or model change). The painter re-lays out when it moves.
    pub fn layout_version(&self) -> u64 {
        self.layout_ver
    }

    /// True once the source has sent an event (the picture is the server's, not the made-up one).
    pub fn heard(&self) -> bool {
        self.heard
    }

    /// The grid as laid out: (layers, experts).
    pub fn grid(&self) -> (u32, u32) {
        (self.layout.layers, self.layout.experts)
    }

    pub fn level(&self) -> Level {
        self.layout.level
    }

    pub fn look(&self) -> Look {
        self.layout.look
    }

    pub fn model(&self) -> &str {
        &self.layout.model
    }

    /// The next time (ms) the sim needs a call while resting: the generator's next step, or the next base
    /// refresh, whichever is first. While the grid fades or glows, the next frame. Once cooled: infinite.
    pub fn next_event(&self) -> f64 {
        if self.fading() || self.player.active() {
            return self.last_now + self.frame_ms;
        }
        if self.layout.level == Level::Synthetic {
            return self.synth.next_at().min(self.base_at + BASE_EVERY_MS);
        }
        if self.store.active() > 0 || self.last_now < self.hot_until {
            return self.last_now + self.frame_ms;
        }
        let mut t = f64::INFINITY;
        if self.layout.look == Look::Dense {
            if self.steer_on && self.dense_rate() > 0.0 {
                t = self.row_at;
            }
        } else if self.layout.level == Level::Approx {
            t = self.steer.next_at();
        }
        if self.base_live {
            t = t.min(self.base_at + BASE_EVERY_MS);
        }
        t
    }

    fn fading(&self) -> bool {
        self.pending.is_some() || self.fade != self.fade_to
    }

    /// Moves the fade to `now` and, once it has faded out, rebuilds the grid for the pending layout. True when
    /// the fade moved or the grid was rebuilt.
    fn settle(&mut self, now: f64) -> bool {
        let before = self.fade;
        let step = ((now - self.fade_at).max(0.0) / FADE_MS) as f32;
        self.fade_at = now;
        if self.fade < self.fade_to {
            self.fade = (self.fade + step).min(self.fade_to);
        } else {
            self.fade = (self.fade - step).max(self.fade_to);
        }
        let mut changed = self.fade != before;
        if self.fade <= 0.0 && self.fade_to <= 0.0 {
            if let Some(l) = self.pending.take() {
                self.rebuild(l, now);
                self.fade_to = 1.0;
                changed = true;
            }
        }
        changed
    }

    /// Asks for `l`: fade out, then rebuild. A newer request replaces a pending one.
    fn request(&mut self, l: Layout, now: f64) {
        self.settle(now);
        if self.pending.as_ref().unwrap_or(&self.layout) == &l {
            return;
        }
        self.pending = Some(l);
        self.fade_to = 0.0;
    }

    fn rebuild(&mut self, l: Layout, now: f64) {
        let n = l.cells();
        self.store = Store::with_curve(n, scene::style(self.scene, l.look == Look::Dense).curve);
        self.player = scene::player(self.scene, l.layers, l.experts);
        self.synth = Synth::new(self.seed, l.layers, l.experts, self.busy);
        self.steer = Steered::new(&l.model, l.layers, l.experts);
        self.steer.set(&self.steer_cells, self.tok_s, self.steer_on, now);
        self.queue = Queue::new(QUEUE_DELAY_MS, QUEUE_MAX_MS);
        self.hot = Queue::new(HOT_DELAY_MS, HOT_MAX_MS);
        self.hot_until = 0.0;
        self.recent = vec![0.0; n];
        self.base = vec![0.0; n];
        self.base_at = now;
        self.base_dirty = true;
        self.base_live = false;
        self.row = 0;
        self.row_at = now;
        self.layout = l;
        self.layout_ver += 1;
    }

    /// A step must match the grid's size and index into it, or it is dropped.
    fn fits(&self, s: &Step) -> bool {
        let n = self.layout.cells();
        s.layers == self.layout.layers
            && s.experts == self.layout.experts
            && s.idx.len() == s.count.len()
            && s.idx.iter().all(|&i| (i as usize) < n)
    }

    fn dense_rate(&self) -> f64 {
        if self.tok_s.is_finite() && self.tok_s > 0.0 {
            (self.tok_s as f64).min(DENSE_ROWS_MAX)
        } else {
            0.0
        }
    }

    /// Dense look: lights the next row when it is due. Returns the row lit.
    fn dense_due(&mut self, now: f64) -> Option<usize> {
        let rate = self.dense_rate();
        if !self.steer_on || rate <= 0.0 || now < self.row_at {
            return None;
        }
        let row = self.row;
        let e = self.layout.experts;
        let idx: Vec<u32> = (0..e).map(|x| row as u32 * e + x).collect();
        let lv = vec![DENSE_LEVEL; idx.len()];
        self.store.flash(&idx, &lv, now);
        self.row = (self.row + 1) % self.layout.layers.max(1) as usize;
        self.row_at = now + 1000.0 / rate;
        #[cfg(test)]
        self.rows_seen.push(row);
        Some(row)
    }

    /// Whether a base refresh does anything: always for the synthetic run; steered or cooling otherwise.
    fn refresh_wanted(&self) -> bool {
        self.layout.level == Level::Synthetic || self.steer_on || self.base_live || self.store.active() > 0
    }

    fn play(&mut self, step: &Step, now: f64) {
        self.player.add(&step.idx, &step.count, now);
        for (&i, &c) in step.idx.iter().zip(&step.count) {
            if let Some(r) = self.recent.get_mut(i as usize) {
                *r += c as f64;
            }
        }
    }

    fn refresh_base(&mut self, now: f64) {
        let fade = (-(now - self.base_at) / BASE_TAU_MS).exp();
        let cool = self.layout.level != Level::Synthetic && !self.steer_on;
        for r in self.recent.iter_mut() {
            *r *= fade;
            if cool && *r < COOL_EPS {
                *r = 0.0;
            }
        }
        let mut picked: Vec<f64> = self.recent.iter().copied().filter(|&r| r > 0.0).collect();
        picked.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let top = if picked.is_empty() {
            0.0
        } else {
            picked[((picked.len() - 1) as f64 * BASE_TOP).floor() as usize]
        };
        for (b, &r) in self.base.iter_mut().zip(&self.recent) {
            *b = if top > 0.0 { (r / top).min(1.0).sqrt() as f32 } else { 0.0 };
        }
        self.base_live = !picked.is_empty();
        self.base_at = now;
        self.base_dirty = true;
    }


    pub fn scene(&self) -> Scene {
        self.scene
    }

    /// The base level per cell, 0..1 (index layer * E + e).
    pub fn base(&self) -> &[f32] {
        &self.base
    }

    /// True once after each base refresh.
    pub fn take_base_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.base_dirty, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPS: f64 = 30.0;
    const FRAME: f64 = 1000.0 / FPS;

    fn run(sim: &mut Sim, secs: f64) -> usize {
        let frames = (secs * FPS) as usize;
        let mut drawn = 0;
        for k in 1..=frames {
            if sim.advance(k as f64 * FRAME) {
                drawn += 1;
            }
        }
        drawn
    }

    /// Frames from `from` (ms) for `secs`; returns how many were drawn.
    fn run_from(sim: &mut Sim, from: f64, secs: f64) -> usize {
        let frames = (secs * FPS) as usize;
        (1..=frames).filter(|&k| sim.advance(from + k as f64 * FRAME)).count()
    }

    fn grid(layers: u32, experts: u32, look: Look, level: Level, model: &str) -> SourceEvent {
        SourceEvent::Grid { layers, experts, look, level, model: model.to_string() }
    }

    #[test]
    fn same_seed_same_fire() {
        let mut a = Sim::new(7, 4, 32, false, FPS);
        let mut b = Sim::new(7, 4, 32, false, FPS);
        run(&mut a, 20.0);
        run(&mut b, 20.0);
        assert_eq!(a.store.fl, b.store.fl);
        assert_eq!(a.base(), b.base());
    }

    #[test]
    fn other_seed_other_fire() {
        let mut a = Sim::new(7, 4, 32, false, FPS);
        let mut b = Sim::new(8, 4, 32, false, FPS);
        run(&mut a, 20.0);
        run(&mut b, 20.0);
        assert_ne!(a.store.fl, b.store.fl);
    }

    #[test]
    fn busy_run_draws_every_frame_and_heats_cells() {
        let mut sim = Sim::new(7, 4, 32, true, FPS);
        let drawn = run(&mut sim, 10.0);
        assert!(drawn >= 290, "drew {drawn} of 300 frames");
        assert!(sim.store.active() > 0);
    }

    #[test]
    fn base_levels_stay_in_unit_range_and_show_picks() {
        let mut sim = Sim::new(7, 4, 32, true, FPS);
        run(&mut sim, 5.0);
        let base = sim.base();
        assert_eq!(base.len(), 4 * 32);
        assert!(base.iter().all(|&b| (0.0..=1.0).contains(&b)));
        assert!(base.iter().any(|&b| b > 0.0));
        assert!(sim.take_base_dirty());
        assert!(!sim.take_base_dirty());
    }

    #[test]
    fn idle_steer_stops_all_wakes_after_cooling() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        sim.apply(grid(4, 32, Look::Experts, Level::Approx, "m"), 0.0);
        let mut cells = vec![0.0f32; 8];
        cells[0] = 50.0;
        sim.apply(SourceEvent::Steer { cells, tok_s: 40.0, active: true }, 1000.0);
        run_from(&mut sim, 0.0, 4.0);
        sim.apply(SourceEvent::Steer { cells: vec![0.0; 8], tok_s: 0.0, active: false }, 4000.0);
        let mut t = 4000.0;
        let end = t + 600_000.0;
        while !sim.next_event().is_infinite() && t < end {
            t += FRAME;
            sim.advance(t);
        }
        assert!(sim.next_event().is_infinite(), "still awake 600 s after the steer stopped");
        for _ in 0..(10.0 * FPS) as usize {
            t += FRAME;
            assert!(!sim.advance(t), "drew while cooled at {t} ms");
            assert!(sim.next_event().is_infinite());
        }
    }

    #[test]
    fn model_swap_resizes_once_and_fades_out_and_in() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        sim.apply(grid(16, 36, Look::Dense, Level::Approx, "a"), 1000.0);
        let mut min = 1.0f32;
        for k in 1..=(2.0 * FPS) as usize {
            sim.advance(1000.0 + k as f64 * FRAME);
            min = min.min(sim.fade());
        }
        assert!(min <= 0.01, "fade never reached 0 (min {min})");
        assert_eq!(sim.fade(), 1.0);
        assert_eq!(sim.layout_version(), 1);
        assert_eq!(sim.store.n, 576);
        assert_eq!(sim.model(), "a");
        assert_eq!(sim.level(), Level::Approx);
        assert_eq!(sim.look(), Look::Dense);
    }

    #[test]
    fn gone_returns_to_synthetic_default_grid() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        sim.apply(grid(16, 36, Look::Dense, Level::Approx, "a"), 0.0);
        run_from(&mut sim, 0.0, 2.0);
        sim.apply(SourceEvent::Gone, 2000.0);
        run_from(&mut sim, 2000.0, 2.0);
        assert_eq!(sim.level(), Level::Synthetic);
        assert_eq!(sim.look(), Look::Experts);
        assert_eq!(sim.model(), "");
        assert_eq!(sim.store.n, 32 * 224);
    }

    #[test]
    fn two_quick_swaps_end_on_the_last_model() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        sim.apply(grid(4, 32, Look::Experts, Level::Approx, "a"), 1000.0);
        sim.apply(grid(16, 36, Look::Dense, Level::Approx, "b"), 1100.0);
        run_from(&mut sim, 1000.0, 2.0);
        assert_eq!(sim.model(), "b");
        assert_eq!(sim.store.n, 576);
        assert_eq!(sim.layout_version(), 1);
        assert_eq!(sim.fade(), 1.0);
    }

    #[test]
    fn dense_rows_light_in_order() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        sim.apply(grid(16, 36, Look::Dense, Level::Approx, "m"), 0.0);
        sim.apply(SourceEvent::Steer { cells: vec![0.0; 576], tok_s: 30.0, active: true }, 0.0);
        run_from(&mut sim, 0.0, 1.5);
        let rows = &sim.rows_seen;
        assert!(rows.len() >= 20, "only {} rows lit", rows.len());
        assert_eq!(rows[0], 0);
        assert!(rows.windows(2).all(|w| w[1] == (w[0] + 1) % 16), "rows {rows:?}");
    }

    #[test]
    fn hot_step_of_wrong_size_is_dropped() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        sim.apply(grid(4, 32, Look::Experts, Level::Approx, "m"), 0.0);
        run_from(&mut sim, 0.0, 1.0);
        let wrong = Step { layers: 16, experts: 36, idx: vec![0, 1], count: vec![1, 1] };
        sim.apply(SourceEvent::Hot(wrong), 1000.0);
        run_from(&mut sim, 1000.0, 1.0);
        assert_eq!(sim.store.active(), 0);
        let right = Step { layers: 4, experts: 32, idx: vec![0, 1], count: vec![1, 1] };
        sim.apply(SourceEvent::Hot(right), 2000.0);
        run_from(&mut sim, 2000.0, 1.0);
        assert!(sim.store.active() > 0);
    }

    #[test]
    fn refused_grid_sizes_leave_the_grid_unchanged() {
        for (l, e) in [(0, 0), (0, 5), (5, 0), (1025, 1), (1, 4097), (1024, 4096)] {
            let mut sim = Sim::new(7, 4, 32, false, FPS);
            let (v, n) = (sim.layout_version(), sim.base().len());
            let model = sim.model().to_string();
            sim.apply(grid(l, e, Look::Experts, Level::Approx, "other"), 0.0);
            assert_eq!(sim.layout_version(), v, "{l}x{e}");
            assert_eq!(sim.base().len(), n, "{l}x{e}");
            assert_eq!(sim.model(), model, "{l}x{e}");
            run(&mut sim, 10.0);
        }
    }

    #[test]
    fn small_and_largest_grids_run_ten_seconds() {
        for (l, e) in [(1, 1), (3, 2), (5, 7), (1024, 1024)] {
            for busy in [false, true] {
                let mut sim = Sim::new(7, 4, 32, busy, FPS);
                sim.apply(grid(l, e, Look::Experts, Level::Approx, "m"), 0.0);
                run(&mut sim, 10.0);
                let cells = vec![1.0f32; (l * e) as usize];
                sim.apply(SourceEvent::Steer { cells, tok_s: 40.0, active: true }, 10_000.0);
                run_from(&mut sim, 10_000.0, 10.0);
            }
        }
    }

    #[test]
    fn nan_and_infinite_cells_play_as_zero() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        sim.apply(grid(4, 32, Look::Experts, Level::Approx, "m"), 0.0);
        let mut cells = vec![0.0f32; 128];
        cells[5] = f32::NAN;
        cells[9] = f32::INFINITY;
        cells[11] = -3.0;
        cells[40] = 2.0;
        sim.apply(SourceEvent::Steer { cells, tok_s: f32::NAN, active: true }, 1000.0);
        run_from(&mut sim, 1000.0, 10.0);
        assert!(sim.base().iter().all(|v| v.is_finite()));
    }

    #[test]
    fn hour_gap_runs_quickly() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        sim.apply(grid(4, 32, Look::Experts, Level::Approx, "m"), 0.0);
        sim.apply(SourceEvent::Steer { cells: vec![1.0; 128], tok_s: 40.0, active: true }, 0.0);
        let hour = 3_600_000.0;
        sim.advance(hour);
        run_from(&mut sim, hour, 10.0);
    }
}
