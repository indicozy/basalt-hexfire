//! The scenes: how the experts are laid out, how picks are played into the fire store, and the look's constants.
//! Tide: rows, rewritten by a front that runs down the layers. Hives: one small hexagon per layer, each firing
//! from its own centre. Core: one giant hexagon, layer 0 in the centre, with rings that grow to the rim.
use crate::fire::{Curve, Store};
use crate::layout;
use crate::meter::{lerp, Meter};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scene {
    Tide,
    Hives,
    Core,
}

/// What the renderer needs to know about a scene. Colours are 0..255, `tint` and `parity` 0..1.
pub struct Style {
    pub stops: &'static [(f32, [f32; 3])],
    /// a cell at rest: this colour, plus `tint` times its long-run use, plus `parity` on every other layer
    pub idle: [f32; 3],
    pub tint: [f32; 3],
    pub parity: f32,
    /// from this heat up a cell shows the pure heat colour
    pub mix: f32,
    pub glow_at: f32,
    pub glow_gain: f32,
    pub halo: f32,
    pub geom: f32,
    pub curve: Curve,
}

pub const MAX_STOPS: usize = 8;

const TIDE: Style = Style {
    stops: &[
        (0.0, [20.0, 24.0, 29.0]),
        (0.10, [44.0, 22.0, 26.0]),
        (0.26, [104.0, 32.0, 24.0]),
        (0.44, [186.0, 60.0, 24.0]),
        (0.62, [240.0, 104.0, 38.0]),
        (0.80, [255.0, 180.0, 76.0]),
        (1.0, [255.0, 243.0, 220.0]),
    ],
    idle: [20.0, 24.0, 29.0],
    tint: [0.045, 0.055, 0.07],
    parity: 0.0,
    mix: 0.10,
    glow_at: 0.55,
    glow_gain: 0.75,
    halo: 0.40,
    geom: 2.2,
    curve: Curve { rise: 70.0, fast: 200.0, slow: 1322.0, fast_w: 0.50, cut: 0.02 },
};

const HIVES: Style = Style {
    stops: &[
        (0.0, [19.0, 21.0, 30.0]),
        (0.12, [38.0, 24.0, 66.0]),
        (0.30, [92.0, 28.0, 110.0]),
        (0.48, [176.0, 44.0, 104.0]),
        (0.64, [236.0, 86.0, 70.0]),
        (0.80, [254.0, 160.0, 78.0]),
        (0.92, [255.0, 214.0, 140.0]),
        (1.0, [255.0, 246.0, 226.0]),
    ],
    idle: [19.0, 21.0, 30.0],
    tint: [0.04, 0.045, 0.075],
    parity: 0.0,
    mix: 0.12,
    glow_at: 0.55,
    glow_gain: 0.7,
    halo: 0.40,
    geom: 2.2,
    curve: Curve { rise: 60.0, fast: 190.0, slow: 800.0, fast_w: 0.58, cut: 0.02 },
};

const CORE: Style = Style {
    stops: &[
        (0.0, [18.0, 22.0, 27.0]),
        (0.10, [46.0, 26.0, 18.0]),
        (0.26, [112.0, 46.0, 16.0]),
        (0.44, [188.0, 84.0, 18.0]),
        (0.62, [238.0, 136.0, 36.0]),
        (0.80, [255.0, 200.0, 92.0]),
        (1.0, [255.0, 246.0, 224.0]),
    ],
    idle: [18.0, 22.0, 27.0],
    tint: [0.040, 0.050, 0.065],
    parity: 0.012,
    mix: 0.10,
    glow_at: 0.55,
    glow_gain: 0.75,
    halo: 0.40,
    geom: 2.2,
    curve: Curve { rise: 60.0, fast: 170.0, slow: 750.0, fast_w: 0.55, cut: 0.02 },
};

/// Models without experts: rows lit whole, in every scene.
const DENSE: Style = Style {
    stops: &[
        (0.0, [42.0, 51.0, 60.0]),
        (0.30, [90.0, 42.0, 30.0]),
        (0.48, [184.0, 64.0, 26.0]),
        (0.64, [242.0, 102.0, 43.0]),
        (0.82, [255.0, 181.0, 71.0]),
        (1.0, [255.0, 241.0, 214.0]),
    ],
    idle: [26.0, 30.0, 34.0],
    tint: [0.050, 0.056, 0.061],
    parity: 0.0,
    mix: 0.3,
    glow_at: 0.8,
    glow_gain: 0.8,
    halo: 0.35,
    geom: 1.6,
    curve: Curve::ROWS,
};

/// The look of `scene`, or of a model without experts.
pub fn style(scene: Scene, dense: bool) -> &'static Style {
    match (dense, scene) {
        (true, _) => &DENSE,
        (_, Scene::Tide) => &TIDE,
        (_, Scene::Hives) => &HIVES,
        (_, Scene::Core) => &CORE,
    }
}

// ---- layouts

const SQ: f64 = 0.866_025_403_784_438_6;
const ROW_INSET: f64 = 0.03; // rows: the output shrunk by this share per side
const DIRS: [(i32, i32); 6] = [(1, 0), (0, 1), (-1, 1), (-1, 0), (0, -1), (1, -1)];

/// The cells of ring `k` >= 1 in axial coordinates, side by side from the top left corner.
fn ring_cells(k: i32) -> Vec<Vec<(i32, i32)>> {
    let (mut q, mut r) = (0, -k);
    DIRS.iter()
        .map(|d| {
            (0..k)
                .map(|_| {
                    let c = (q, r);
                    q += d.0;
                    r += d.1;
                    c
                })
                .collect()
        })
        .collect()
}

/// `n` cells in rings round the centre, and the last ring's number. A last ring under half full is spread evenly over
/// the six sides, so the shape has no arm; a fuller one keeps its small notch.
fn spiral(n: usize) -> (Vec<(i32, i32)>, i32) {
    let mut out = vec![(0, 0)];
    let mut k = 0;
    while out.len() < n {
        k += 1;
        let sides = ring_cells(k);
        let left = n - out.len();
        if left >= 3 * k as usize {
            out.extend(sides.into_iter().flatten().take(left));
            continue;
        }
        let mut per = [left / 6; 6];
        for s in [0, 2, 4, 1, 3, 5].into_iter().take(left % 6) {
            per[s] += 1;
        }
        for (side, m) in sides.iter().zip(per) {
            // the corner cell is used only when the side needs it
            let inner = if m < side.len() { &side[1..] } else { &side[..] };
            let a = (inner.len() - m) / 2;
            out.extend_from_slice(&inner[a..a + m]);
        }
    }
    out.truncate(n);
    (out, k)
}

fn axial_xy((q, r): (i32, i32)) -> (f64, f64) {
    (f64::from(q) + 0.5 * f64::from(r), f64::from(r) * SQ)
}

/// The cell centres in pixels (index layer * E + e) and the pitch, for an output of `w` x `h`.
pub fn place(scene: Scene, dense: bool, (l, e): (u32, u32), (w, h): (u32, u32)) -> Option<(Vec<[f32; 2]>, f64)> {
    if l == 0 || e == 0 || w == 0 || h == 0 {
        return None;
    }
    let (w, h) = (f64::from(w), f64::from(h));
    match scene {
        _ if dense => rows(l, e, w, h),
        Scene::Tide => rows(l, e, w, h),
        Scene::Hives => Some(hives(l as usize, e as usize, w, h)),
        Scene::Core => Some(core(l as usize * e as usize, w, h)),
    }
}

fn rows(l: u32, e: u32, w: f64, h: f64) -> Option<(Vec<[f32; 2]>, f64)> {
    let rect = (ROW_INSET * w, ROW_INSET * h, w * (1.0 - 2.0 * ROW_INSET), h * (1.0 - 2.0 * ROW_INSET));
    let lay = layout::grid_layout(l, e, rect.2, rect.3, 0.0)?;
    Some((layout::centres(l, e, rect)?, lay.pitch))
}

fn core(n: usize, w: f64, h: f64) -> (Vec<[f32; 2]>, f64) {
    let (cells, k) = spiral(n);
    let k = f64::from(k);
    let pitch = (0.955 * h / (2.0 * k * SQ + 1.155)).min(0.955 * w / (2.0 * k + 1.0));
    let at = |c: &(i32, i32)| {
        let (x, y) = axial_xy(*c);
        [(w / 2.0 + pitch * x) as f32, (h / 2.0 + pitch * y) as f32]
    };
    (cells.iter().map(at).collect(), pitch)
}

fn hives(l: usize, e: usize, w: f64, h: f64) -> (Vec<[f32; 2]>, f64) {
    const GAP: f64 = 1.6; // between hives, in pitches
    let (cells, k) = spiral(e);
    let k = f64::from(k);
    // flat-top hexagons in a honeycomb: odd columns stand half a hive lower
    let dx = 1.5 * k + 0.75 + GAP * SQ;
    let dy = (2.0 * k + 1.0) * SQ + GAP;
    let size = |rows: usize| {
        let cols = l.div_ceil(rows);
        let half = if cols > 1 { dy / 2.0 } else { 0.0 };
        let wp = dx * (cols - 1) as f64 + 2.0 * k + 1.0;
        let hp = dy * (rows - 1) as f64 + half + 2.0 * k * SQ + 1.155;
        (wp, hp, (0.95 * w / wp).min(0.95 * h / hp))
    };
    let rows = (1..=l).max_by(|&a, &b| size(a).2.total_cmp(&size(b).2)).unwrap_or(1);
    let (wp, hp, pitch) = size(rows);
    let x0 = (w - pitch * wp) / 2.0 + pitch * (k + 0.5);
    let y0 = (h - pitch * hp) / 2.0 + pitch * (k * SQ + 0.577);
    let mut out = Vec::with_capacity(l * e);
    for layer in 0..l {
        let (col, mut row) = (layer / rows, layer % rows);
        if col % 2 == 1 {
            row = rows - 1 - row; // the order runs down one column and up the next
        }
        let cx = x0 + pitch * dx * col as f64;
        let cy = y0 + pitch * (dy * row as f64 + if col % 2 == 1 { dy / 2.0 } else { 0.0 });
        out.extend(cells.iter().map(|c| {
            let (x, y) = axial_xy(*c);
            [(cx + pitch * x) as f32, (cy + pitch * y) as f32]
        }));
    }
    (out, pitch)
}

// ---- players

/// Plays picks into the fire store. Times are ms.
pub trait Player {
    /// Adds a step's picks at `now`.
    fn add(&mut self, idx: &[u32], count: &[u32], now: f64);
    /// Moves on to `now`. True when something changed.
    fn advance(&mut self, now: f64, store: &mut Store) -> bool;
    /// True while it needs a call every frame.
    fn active(&self) -> bool;
}

pub fn player(scene: Scene, layers: u32, experts: u32) -> Box<dyn Player> {
    let (l, e) = (layers as usize, experts as usize);
    match scene {
        Scene::Tide => Box::new(TidePlayer { picks: Picks::new(l, e), phase: None, last: 0.0 }),
        Scene::Hives => Box::new(HivesPlayer::new(l, e)),
        Scene::Core => Box::new(CorePlayer::new(l, e)),
    }
}

const STALL_MS: f64 = 500.0; // a longer gap between calls (a pause) is not played back

/// A fixed value in 0..1 per cell.
fn hash(p: usize) -> f64 {
    ((p as u64).wrapping_mul(2_654_435_761) >> 7) as f64 % 1000.0 / 1000.0
}

/// The picks not shown yet, per cell, with their pace and group.
struct Picks {
    layers: usize,
    experts: usize,
    counts: Vec<u32>,
    any: bool,
    meter: Meter,
}

impl Picks {
    fn new(layers: usize, experts: usize) -> Picks {
        Picks { layers, experts, counts: vec![0; layers * experts], any: false, meter: Meter::default() }
    }

    fn add(&mut self, idx: &[u32], count: &[u32], now: f64) {
        if !now.is_finite() {
            return;
        }
        let mut total = 0.0;
        for (&i, &c) in idx.iter().zip(count) {
            if let Some(x) = self.counts.get_mut(i as usize) {
                *x = x.saturating_add(c);
                total += f64::from(c);
                self.any |= c > 0;
            }
        }
        self.meter.add(total / self.layers.max(1) as f64, now);
    }

    /// The `keep` busiest cells of a layer, busiest first; equal counts in a mixed order.
    fn top(&self, layer: usize, keep: usize) -> Vec<usize> {
        let first = layer * self.experts;
        let mut cells: Vec<usize> = (first..first + self.experts).filter(|&p| self.counts[p] > 0).collect();
        cells.sort_unstable_by(|&a, &b| self.counts[b].cmp(&self.counts[a]).then(hash(a).total_cmp(&hash(b))));
        cells.truncate(keep);
        cells
    }

    fn clear(&mut self, layer: usize) {
        self.counts[layer * self.experts..(layer + 1) * self.experts].fill(0);
    }

    fn recount(&mut self) {
        self.any = self.counts.iter().any(|&c| c > 0);
    }

    fn keep(&self, slow: f64, fast: f64, group: f64) -> usize {
        let share = lerp(slow, fast, self.meter.pace()) * (1.0 + group * self.meter.group());
        ((share * self.experts as f64).round() as usize).max(1)
    }
}

/// The level of `rank` of `keep`, falling from `hi` to `lo`.
fn level(rank: usize, keep: usize, lo: f64, hi: f64, pow: f64) -> f32 {
    lerp(lo, hi, (1.0 - rank as f64 / keep as f64).max(0.0).powf(pow)) as f32
}

/// The front runs down the layers and rewrites only the layer it crosses.
struct TidePlayer {
    picks: Picks,
    /// where the front is, 0..1 of the way down; None at rest
    phase: Option<f64>,
    last: f64,
}

impl Player for TidePlayer {
    fn add(&mut self, idx: &[u32], count: &[u32], now: f64) {
        self.picks.add(idx, count, now);
    }

    fn advance(&mut self, now: f64, store: &mut Store) -> bool {
        let dt = std::mem::replace(&mut self.last, now);
        let dt = (now - dt).clamp(0.0, STALL_MS);
        let l = self.picks.layers;
        if l == 0 || (self.phase.is_none() && !self.picks.any) {
            return false;
        }
        let pace = self.picks.meter.pace();
        let sweep = 1000.0 * lerp(2.8, 1.15, pace);
        store.curve.slow = 1.15 * sweep;
        // the first layer is crossed at the start; after that, each layer when the front reaches it
        let (from, first) = match self.phase {
            Some(p) => (p, (p * l as f64).floor() as usize + 1),
            None => (0.0, 0),
        };
        let to = if self.phase.is_some() { from + dt / sweep } else { 0.0 };
        let keep = self.picks.keep(0.05, 0.17, 0.6);
        let hi = lerp(0.62, 1.0, pace);
        for row in first..=(to * l as f64).floor() as usize {
            let row = row % l;
            let top = self.picks.top(row, keep);
            let idx: Vec<u32> = top.iter().map(|&p| p as u32).collect();
            let lv: Vec<f32> = (0..top.len()).map(|k| level(k, keep, 0.20, hi, 2.6)).collect();
            let t0: Vec<f64> = top.iter().map(|&p| now + 90.0 * hash(p)).collect();
            store.flash_at(&idx, &lv, now, &t0);
            self.picks.clear(row);
        }
        self.picks.recount();
        let rest = !self.picks.any && self.picks.meter.since(now) > STALL_MS;
        self.phase = if rest { None } else { Some(to.fract()) };
        true
    }

    fn active(&self) -> bool {
        self.phase.is_some() || self.picks.any
    }
}

/// Each hive bursts from its own centre: a ring runs to its edge and lights the picked cells it crosses, and the other
/// cells faintly. The hives burst in turn, spread evenly over the period in a mixed order.
struct HivesPlayer {
    picks: Picks,
    /// how far out each cell of a hive is, 0..1
    u: Vec<f32>,
    /// the levels of the burst under way, fixed when it starts
    lv: Vec<f32>,
    /// per hive: the start of the burst under way, and the earliest start of the next one
    born: Vec<Option<f64>>,
    next: Vec<f64>,
    on: bool,
    last: f64,
}

const RING_LEVEL: f32 = 0.13; // the ring on cells without picks

impl HivesPlayer {
    fn new(l: usize, e: usize) -> HivesPlayer {
        let (cells, k) = spiral(e);
        let ring = |&(q, r): &(i32, i32)| q.abs().max(r.abs()).max((q + r).abs()) as f32 / k.max(1) as f32;
        HivesPlayer {
            picks: Picks::new(l, e),
            u: cells.iter().map(ring).collect(),
            lv: vec![0.0; l * e],
            born: vec![None; l],
            next: vec![0.0; l],
            on: false,
            last: 0.0,
        }
    }
}

impl Player for HivesPlayer {
    fn add(&mut self, idx: &[u32], count: &[u32], now: f64) {
        self.picks.add(idx, count, now);
    }

    fn advance(&mut self, now: f64, store: &mut Store) -> bool {
        let prev = std::mem::replace(&mut self.last, now);
        if now - prev > STALL_MS {
            self.born.fill(None);
        }
        if !self.active() {
            return false;
        }
        let pace = self.picks.meter.pace();
        let period = 1000.0 * lerp(2.4, 1.25, pace);
        let travel = 1000.0 * lerp(1.1, 0.7, pace);
        if !self.on {
            self.on = true;
            for (l, t) in self.next.iter_mut().enumerate() {
                *t = now + period * (l as f64 * 0.618_034).fract();
            }
        }
        let keep = self.picks.keep(0.06, 0.19, 0.5);
        let hi = lerp(0.62, 1.0, pace);
        let e = self.picks.experts;
        let (mut idx, mut lv, mut t0) = (Vec::new(), Vec::new(), Vec::new());
        for l in 0..self.picks.layers {
            if self.born[l].is_none() && now >= self.next[l] {
                let top = self.picks.top(l, keep);
                if !top.is_empty() {
                    self.lv[l * e..(l + 1) * e].fill(RING_LEVEL);
                    for (rank, &p) in top.iter().enumerate() {
                        self.lv[p] = level(rank, keep, 0.24, hi, 2.0);
                    }
                    self.picks.clear(l);
                    self.born[l] = Some(now);
                    self.next[l] = now + period;
                }
            }
            let Some(born) = self.born[l] else { continue };
            // the cells between where the ring was and where it is
            let a = ((prev - born) / travel) as f32;
            let z = ((now - born) / travel) as f32;
            for (x, _) in self.u.iter().enumerate().filter(|(_, &u)| u <= z && (now == born || a < 0.0 || u > a)) {
                let p = l * e + x;
                idx.push(p as u32);
                lv.push(self.lv[p]);
                t0.push(now + 40.0 * hash(p));
            }
            if z >= 1.0 {
                self.born[l] = None;
            }
        }
        store.flash_at(&idx, &lv, now, &t0);
        self.picks.recount();
        self.on = self.active() || self.picks.meter.since(now) < STALL_MS;
        true
    }

    fn active(&self) -> bool {
        self.picks.any || self.born.iter().any(Option::is_some)
    }
}

/// Rings grow from the centre to the rim; a cell flashes only when a ring crosses it, then cools.
struct CorePlayer {
    picks: Picks,
    /// how far out each cell is, 0..1
    u: Vec<f32>,
    /// where a ring enters and leaves each layer
    u_in: Vec<f32>,
    u_out: Vec<f32>,
    /// birth times of the rings under way
    rings: Vec<f64>,
    next: f64,
    last: f64,
}

const TRAVEL_MS: f64 = 2100.0; // a ring's time from the core to the rim

impl CorePlayer {
    fn new(l: usize, e: usize) -> CorePlayer {
        let n = l * e;
        let u: Vec<f32> = spiral(n)
            .0
            .iter()
            .map(|&(q, r)| {
                let k = f64::from(q.abs().max(r.abs()).max((q + r).abs()));
                ((1.0 + 3.0 * k * (k + 1.0)) / n as f64).sqrt().min(1.0) as f32
            })
            .collect();
        let u_out = u.chunks(e.max(1)).map(|c| c.iter().fold(0f32, |a, &b| a.max(b))).collect();
        let u_in = u.chunks(e.max(1)).map(|c| c.iter().fold(1f32, |a, &b| a.min(b))).collect();
        CorePlayer { picks: Picks::new(l, e), u, u_in, u_out, rings: Vec::new(), next: 0.0, last: 0.0 }
    }
}

impl Player for CorePlayer {
    fn add(&mut self, idx: &[u32], count: &[u32], now: f64) {
        self.picks.add(idx, count, now);
    }

    fn advance(&mut self, now: f64, store: &mut Store) -> bool {
        let prev = std::mem::replace(&mut self.last, now);
        if now - prev > STALL_MS {
            self.rings.clear();
        }
        let pace = self.picks.meter.pace();
        if self.picks.any && now >= self.next {
            self.rings.push(now);
            self.next = now + 1000.0 * lerp(2.1, 0.7, pace);
        }
        if self.rings.is_empty() {
            return false;
        }
        let keep = self.picks.keep(0.04, 0.13, 0.6);
        let hi = lerp(0.62, 1.0, pace);
        // only the layers a ring touches in this frame are ranked
        let touched = |l: usize| {
            self.rings.iter().any(|b| {
                self.u_in[l] <= ((now - b) / TRAVEL_MS) as f32 && self.u_out[l] > ((prev - b) / TRAVEL_MS) as f32
            })
        };
        let rank = |l: usize| if touched(l) { self.picks.top(l, keep) } else { Vec::new() };
        let top: Vec<Vec<usize>> = (0..self.picks.layers).map(rank).collect();
        let (mut idx, mut lv, mut t0) = (Vec::new(), Vec::new(), Vec::new());
        for &born in &self.rings {
            // the cells between where the ring was and where it is
            let a = ((prev - born) / TRAVEL_MS) as f32;
            let z = ((now - born) / TRAVEL_MS) as f32;
            let crossed = |u: f32| u <= z && (a <= 0.0 || u > a);
            for (l, cells) in top.iter().enumerate() {
                for (rank, &p) in cells.iter().enumerate().filter(|(_, &p)| crossed(self.u[p])) {
                    idx.push(p as u32);
                    lv.push(level(rank, keep, 0.22, hi, 2.4));
                    t0.push(now + 60.0 * hash(p));
                }
                // a layer's picks are used up when the ring leaves it, so its ranks hold while the ring is inside
                if crossed(self.u_out[l]) {
                    self.picks.clear(l);
                }
            }
        }
        store.flash_at(&idx, &lv, now, &t0);
        self.rings.retain(|b| now - b <= TRAVEL_MS);
        self.picks.recount();
        true
    }

    fn active(&self) -> bool {
        self.picks.any || !self.rings.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Scene; 3] = [Scene::Tide, Scene::Hives, Scene::Core];

    #[test]
    fn every_layout_fits_and_no_cells_overlap() {
        for scene in ALL {
            for grid in [(40, 256), (32, 224), (1, 1), (3, 7), (61, 384), (5, 16)] {
                let (c, pitch) = place(scene, false, grid, (2560, 1440)).unwrap();
                assert_eq!(c.len(), (grid.0 * grid.1) as usize, "{scene:?} {grid:?}");
                assert!(c.iter().all(|p| p[0] > 0.0 && p[0] < 2560.0 && p[1] > 0.0 && p[1] < 1440.0), "{scene:?} {grid:?}");
                if c.len() < 3000 {
                    for i in 0..c.len() {
                        for j in 0..i {
                            let d = f64::from((c[i][0] - c[j][0]).hypot(c[i][1] - c[j][1]));
                            assert!(d > 0.99 * pitch, "{scene:?} {grid:?} {i} {j}: {d} < {pitch}");
                        }
                    }
                }
            }
        }
        assert!(place(Scene::Core, false, (0, 5), (10, 10)).is_none());
    }

    /// Steps of every cell each frame for `on` ms, then nothing. Returns the store, the player and the end time.
    fn run(scene: Scene, on: f64, total: f64) -> (Store, Box<dyn Player>, f64) {
        let (l, e) = (8, 64);
        let mut s = Store::with_curve(l * e, style(scene, false).curve);
        let mut p = player(scene, l as u32, e as u32);
        let idx: Vec<u32> = (0..(l * e) as u32).collect();
        let count: Vec<u32> = idx.iter().map(|i| 1 + i % 5).collect();
        let mut t = 0.0;
        while t < total {
            t += 1000.0 / 30.0;
            if t < on {
                p.add(&idx, &count, t);
            }
            p.advance(t, &mut s);
            s.tick(t);
        }
        (s, p, t)
    }

    #[test]
    fn each_scene_lights_a_part_and_goes_dark_after() {
        for scene in ALL {
            let (s, p, t) = run(scene, 1e9, 4000.0);
            let lit = (0..s.n).filter(|&i| s.heat(i, t) > 0.1).count();
            assert!(p.active() && lit > 0 && lit < s.n * 6 / 10, "{scene:?}: {lit} of {}", s.n);
            let (s, p, _) = run(scene, 2000.0, 20_000.0);
            assert!(!p.active() && s.active() == 0, "{scene:?} rests");
        }
    }

    #[test]
    fn a_ring_lights_the_centre_first() {
        let (l, e) = (8usize, 64usize);
        let mut s = Store::with_curve(l * e, CORE.curve);
        let mut p = CorePlayer::new(l, e);
        let idx: Vec<u32> = (0..(l * e) as u32).collect();
        p.add(&idx, &vec![1; idx.len()], 0.0);
        let mut t = 0.0;
        while t < 700.0 {
            p.advance(t, &mut s);
            t += 25.0;
        }
        assert!((0..e).any(|i| s.heat(i, t) > 0.0));
        assert!((7 * e..8 * e).all(|i| s.heat(i, t) == 0.0));
    }

    #[test]
    fn a_hive_fires_from_its_centre() {
        let (l, e) = (3usize, 61usize);
        let mut s = Store::with_curve(l * e, HIVES.curve);
        let mut p = HivesPlayer::new(l, e);
        let idx: Vec<u32> = (0..(l * e) as u32).collect();
        p.add(&idx, &vec![1; idx.len()], 0.0);
        for k in 0..12 {
            p.advance(f64::from(k) * 25.0, &mut s);
        }
        // hive 0 starts at once: its centre is lit, its outer ring (37..61) and the other hives are not
        assert!(s.heat(0, 300.0) > 0.0);
        assert!((37..61).chain(e..2 * e).all(|i| s.heat(i, 300.0) == 0.0));
    }

    #[test]
    fn odd_input_and_empty_grids_do_not_panic() {
        for scene in ALL {
            for (l, e) in [(0, 0), (1, 1), (2, 3)] {
                let mut s = Store::with_curve((l * e) as usize, style(scene, false).curve);
                let mut p = player(scene, l, e);
                p.add(&[0, 9_999], &[u32::MAX, 1], f64::NAN);
                p.add(&[0, 9_999], &[u32::MAX, 1], 5.0);
                for t in [5.0, 40.0, 1e7, 1e7 + 33.0] {
                    p.advance(t, &mut s);
                }
            }
        }
    }
}
