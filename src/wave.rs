//! The wave: the picks of recent steps are swept down the layers, top to bottom. Each pass lights, row by row,
//! only the busiest experts of that row. Pace (steps a second) sets the sweep time, the brightness and the share
//! of a row kept; group (a step holding many tokens) widens the share kept and the light band. Pure: no GL,
//! time in ms passed in.

const SWEEP_SLOW_MS: f64 = 2600.0; // a pass from row 0 to the last row at pace 0 ...
const SWEEP_FAST_MS: f64 = 1200.0; // ... and at pace 1
const KEEP_SLOW: f64 = 0.07; // share of a row lit per pass at pace 0 (at least one expert) ...
const KEEP_FAST: f64 = 0.20; // ... and at pace 1
const KEEP_GROUP: f64 = 1.5; // a grouped step keeps (1 + KEEP_GROUP * group) times the share
const LEVEL_LO: f32 = 0.34; // the dimmest lit expert
const LEVEL_HI_SLOW: f32 = 0.62; // the brightest lit expert at pace 0 ...
const LEVEL_HI_FAST: f32 = 1.0; // ... and at pace 1
const LEVEL_POW: f64 = 1.8; // the falloff of the level down the kept ranks
const BAND_ROWS_LO: f64 = 2.0; // the light band's length in layers at group 0 ...
const BAND_ROWS_HI: f64 = 7.0; // ... and at group 1
const BAND_SLOW: f64 = 0.12; // the light band's strength at pace 0 ...
const BAND_FAST: f64 = 0.26; // ... and at pace 1
const RATE_LO: f64 = 4.0; // steps a second at pace 0 ...
const RATE_HI: f64 = 160.0; // ... and at pace 1
const PACE_UNKNOWN: f64 = 0.5; // the first pass starts before two steps have given a pace
const GROUP_OCTAVES: f64 = 3.0; // a step this many doublings above the smallest one has group 1
const SMOOTH_MS: f64 = 500.0; // time constant of the pace and the group
const GAP_MS: f64 = 1000.0; // a longer gap between steps is no interval

/// The sweep's front: the fractional row, the band's length in rows and its strength.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Front {
    pub row: f64,
    pub len: f64,
    pub strength: f32,
}

/// One pass, its parameters fixed when it starts.
#[derive(Clone, Copy, Debug)]
struct Pass {
    start: f64,
    ms: f64,
    step: f64,
    next: usize,
    num: u64,
    keep: usize,
    hi: f32,
}

pub struct Wave {
    layers: usize,
    experts: usize,
    counts: Vec<u32>,
    pass: Option<Pass>,
    passes: u64,
    now: f64,
    last_add: Option<f64>,
    /// steps added at the time last_add: a frame plays several at once when they come faster than frames
    burst: u32,
    ema_dt: Option<f64>,
    base: Option<f64>,
    group: f64,
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn unit(v: f64) -> f64 {
    if v.is_finite() {
        v.max(0.0).min(1.0)
    } else {
        0.0
    }
}

fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

type Row = (f64, Vec<u32>, Vec<f32>);

impl Wave {
    pub fn new(layers: u32, experts: u32) -> Wave {
        let (l, e) = (layers as usize, experts as usize);
        Wave {
            layers: l,
            experts: e,
            counts: vec![0; l * e],
            pass: None,
            passes: 0,
            now: 0.0,
            last_add: None,
            burst: 0,
            ema_dt: None,
            base: None,
            group: 0.0,
        }
    }

    /// Steps a second, 0..1 on a log scale between RATE_LO and RATE_HI. Held at rest.
    fn pace(&self) -> f64 {
        match self.ema_dt {
            Some(dt) if dt > 0.0 => unit((1000.0 / dt / RATE_LO).log2() / (RATE_HI / RATE_LO).log2()),
            _ => PACE_UNKNOWN,
        }
    }

    /// Adds a step's counts at `now` (ms). At rest this starts a pass at row 0.
    pub fn add(&mut self, idx: &[u32], count: &[u32], now: f64) {
        if !now.is_finite() {
            return;
        }
        let dt = self.last_add.map(|t| now - t).filter(|d| d.is_finite());
        self.last_add = Some(now);
        self.now = self.now.max(now);
        let mut total = 0f64;
        for (&i, &c) in idx.iter().zip(count) {
            if let Some(x) = self.counts.get_mut(i as usize) {
                *x = x.saturating_add(c);
            }
            total += c as f64;
        }
        if let Some(d) = dt {
            if d > 0.0 && d <= GAP_MS {
                let each = d / self.burst.max(1) as f64;
                let a = 1.0 - (-d / SMOOTH_MS).exp();
                self.ema_dt = Some(match self.ema_dt {
                    Some(e) => e + a * (each - e),
                    None => each,
                });
            }
        }
        self.burst = if dt == Some(0.0) { self.burst + 1 } else { 1 };
        let size = total / self.layers.max(1) as f64;
        if size > 0.0 {
            let base = self.base.map_or(size, |b| b.min(size));
            self.base = Some(base);
            let g = unit((size / base).log2() / GROUP_OCTAVES);
            let a = match dt {
                Some(d) => 1.0 - (-d.max(0.0) / SMOOTH_MS).exp(),
                None => 1.0,
            };
            self.group += a * (g - self.group);
        }
        if self.pass.is_none() {
            self.begin(now);
        }
    }

    /// Starts a pass at `start`, with the parameters of the pace and group now.
    fn begin(&mut self, start: f64) {
        let p = self.pace();
        let g = unit(self.group);
        let ms = lerp(SWEEP_SLOW_MS, SWEEP_FAST_MS, p);
        let share = lerp(KEEP_SLOW, KEEP_FAST, p) * (1.0 + KEEP_GROUP * g);
        let keep = ((share * self.experts as f64).ceil() as usize).max(1);
        let hi = lerp(LEVEL_HI_SLOW as f64, LEVEL_HI_FAST as f64, p) as f32;
        let step = if self.layers > 1 { ms / (self.layers - 1) as f64 } else { 0.0 };
        self.passes += 1;
        self.pass = Some(Pass { start, ms, step, next: 0, num: self.passes, keep, hi });
    }

    /// Takes the rows the front crossed since the last call, up to `now` (ms). Each row gives its time, the
    /// kept cells and their levels. A pass that ends with counts left starts again at once; after a long gap
    /// that restart is moved to `now - sweep`, so no more than one pass runs per call.
    pub fn due(&mut self, now: f64) -> Vec<Row> {
        let mut out = Vec::new();
        if !now.is_finite() {
            return out;
        }
        self.now = self.now.max(now);
        while let Some(mut p) = self.pass {
            while p.next < self.layers && p.start + p.next as f64 * p.step <= now {
                let r = p.next;
                p.next += 1;
                let t = p.start + r as f64 * p.step;
                if let Some(row) = self.take_row(r, t, p) {
                    out.push(row);
                }
            }
            self.pass = Some(p);
            if p.next < self.layers || now < p.start + p.ms {
                break;
            }
            self.pass = None;
            if self.counts.iter().any(|&c| c > 0) {
                self.begin(p.start + p.ms);
                if let Some(q) = self.pass.as_mut() {
                    q.start = q.start.max(now - q.ms);
                }
            }
        }
        out
    }

    /// The kept cells of row `r` at time `t`; the row's counts are cleared.
    fn take_row(&mut self, r: usize, t: f64, p: Pass) -> Option<Row> {
        let e = self.experts;
        let base = r * e;
        let mut cells: Vec<(u32, u64, u32)> = Vec::new();
        for x in 0..e {
            let c = self.counts[base + x];
            if c > 0 {
                let cell = (base + x) as u32;
                cells.push((c, mix64(cell as u64 ^ mix64(p.num)), cell));
            }
        }
        self.counts[base..base + e].fill(0);
        if cells.is_empty() {
            return None;
        }
        cells.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        cells.truncate(p.keep);
        let keep = p.keep as f64;
        let mut idx = Vec::with_capacity(cells.len());
        let mut lv = Vec::with_capacity(cells.len());
        for (k, &(_, _, cell)) in cells.iter().enumerate() {
            let rank = k as f64 / keep;
            idx.push(cell);
            lv.push(LEVEL_LO + (p.hi - LEVEL_LO) * (1.0 - rank).powf(LEVEL_POW) as f32);
        }
        Some((t, idx, lv))
    }

    /// The front and its band while a pass runs, None at rest. Uses the latest time seen.
    pub fn front(&self) -> Option<Front> {
        let p = self.pass?;
        let last = self.layers.saturating_sub(1) as f64;
        let row = if p.step > 0.0 { ((self.now - p.start) / p.step).max(0.0).min(last) } else { 0.0 };
        Some(Front {
            row,
            len: lerp(BAND_ROWS_LO, BAND_ROWS_HI, unit(self.group)),
            strength: lerp(BAND_SLOW, BAND_FAST, self.pace()) as f32,
        })
    }

    /// True while a pass runs.
    pub fn active(&self) -> bool {
        self.pass.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const E: u32 = 100;
    const L: u32 = 10;

    /// Steps every `gap` ms: `n` steps of one cell per layer count `c` each, to cell `e` of each layer.
    fn feed(w: &mut Wave, gap: f64, n: usize, t0: f64, cells: &[u32], c: u32) -> f64 {
        let mut t = t0;
        for _ in 0..n {
            t += gap;
            w.add(cells, &vec![c; cells.len()], t);
        }
        t
    }

    fn sum_levels(rows: &[Row]) -> usize {
        rows.iter().map(|r| r.1.len()).sum()
    }

    #[test]
    fn steps_that_share_a_frame_count_toward_the_pace() {
        // 4 steps in each 40 ms frame is 100 a second, the same pace as one step every 10 ms
        let (mut a, mut b) = (Wave::new(L, E), Wave::new(L, E));
        for k in 1..=200 {
            for _ in 0..4 {
                a.add(&[0], &[1], k as f64 * 40.0);
            }
        }
        feed(&mut b, 10.0, 800, 0.0, &[0], 1);
        assert!((a.pace() - b.pace()).abs() < 0.02, "{} {}", a.pace(), b.pace());
    }

    #[test]
    fn each_row_keeps_at_most_its_share() {
        let mut w = Wave::new(L, E);
        let all: Vec<u32> = (0..L * E).collect();
        w.add(&all, &vec![5; all.len()], 0.0);
        let rows = w.due(10_000.0);
        assert_eq!(rows.len(), L as usize, "every row had picks");
        // one step gives no pace yet, and a lone step is its own group base
        let keep = (lerp(KEEP_SLOW, KEEP_FAST, PACE_UNKNOWN) * E as f64).ceil() as usize;
        for r in &rows {
            assert!(r.1.len() <= keep, "row kept {} > {keep}", r.1.len());
            assert!(r.1.len() >= 1);
        }
    }

    #[test]
    fn rows_come_top_down_and_only_once() {
        let mut w = Wave::new(L, E);
        w.add(&[0, 150, 950], &[1, 1, 1], 0.0);
        let mut seen = Vec::new();
        let mut t = 0.0;
        while t < 6000.0 {
            t += 50.0;
            for (rt, idx, _) in w.due(t) {
                assert!(rt <= t + 1e-9, "a row is never due before its time");
                seen.push((rt, idx[0] / E));
            }
        }
        let rows: Vec<u32> = seen.iter().map(|s| s.1).collect();
        assert_eq!(rows, vec![0, 1, 9], "rows top to bottom, each once");
        assert!(seen.windows(2).all(|p| p[0].0 <= p[1].0));
    }

    #[test]
    fn ties_are_not_left_biased() {
        // one pick per cell in row 0, all equal: the kept ones must not all be the low indices
        let mut w = Wave::new(1, E);
        let all: Vec<u32> = (0..E).collect();
        let mut low = 0usize;
        let mut total = 0usize;
        for k in 0..40u32 {
            w.add(&all, &vec![1; all.len()], k as f64 * 10_000.0);
            for (_, idx, _) in w.due(k as f64 * 10_000.0 + 10_000.0) {
                total += idx.len();
                low += idx.iter().filter(|&&i| i < E / 2).count();
            }
        }
        let frac = low as f64 / total as f64;
        assert!((0.35..0.65).contains(&frac), "low half share {frac}");
    }

    #[test]
    fn busiest_cells_get_the_top_levels() {
        let mut w = Wave::new(1, E);
        w.add(&[3, 7, 9], &[100, 5, 1], 0.0);
        let rows = w.due(10_000.0);
        assert_eq!(rows.len(), 1);
        let (_, idx, lv) = &rows[0];
        assert_eq!(idx[0], 3, "busiest first");
        assert!(lv[0] >= lv[1] && lv[1] >= lv[2]);
        assert!(lv.iter().all(|&l| (LEVEL_LO..=1.0).contains(&l)));
    }

    #[test]
    fn rest_then_restart() {
        let mut w = Wave::new(L, E);
        assert!(!w.active());
        assert!(w.front().is_none());
        w.add(&[5], &[3], 100.0);
        assert!(w.active());
        assert!(w.due(20_000.0).len() == 1);
        assert!(!w.active(), "rest once the pass is over and no counts are left");
        assert!(w.front().is_none());
        w.add(&[5], &[3], 30_000.0);
        assert!(w.active(), "a new add restarts from row 0");
        let f = w.front().unwrap();
        assert!(f.row.abs() < 1e-9);
    }

    #[test]
    fn long_gap_is_one_pass_and_quick() {
        let mut w = Wave::new(L, E);
        w.add(&[5], &[3], 0.0);
        w.add(&[105], &[3], 2000.0);
        // an hour later: the call must return at once with the rows, not loop over passes
        let rows = w.due(3_600_000.0);
        assert_eq!(rows.len(), 2);
        assert!(!w.active());
    }

    #[test]
    fn front_moves_within_pass() {
        let mut w = Wave::new(L, E);
        w.add(&[5], &[1], 0.0);
        w.due(800.0);
        let f = w.front().expect("sweeping");
        assert!(f.row > 0.0 && f.row < (L - 1) as f64);
    }

    #[test]
    fn slow_steps_give_fewer_and_dimmer_cells_and_longer_sweeps() {
        let cells: Vec<u32> = (0..E).collect();
        let mut slow = Wave::new(L, E);
        let t = feed(&mut slow, 500.0, 6, 0.0, &cells, 1);
        let mut fast = Wave::new(L, E);
        let u = feed(&mut fast, 10.0, 6, 0.0, &cells, 1);
        assert!(slow.pace() < fast.pace(), "pace {} vs {}", slow.pace(), fast.pace());
        // the first pass starts before the pace is known: the next one uses it
        slow.due(t + 10_000.0);
        fast.due(u + 10_000.0);
        slow.add(&cells, &vec![1; cells.len()], t + 20_000.0);
        fast.add(&cells, &vec![1; cells.len()], u + 20_000.0);
        assert!(slow.pass.unwrap().ms > fast.pass.unwrap().ms);
        let rs = slow.due(t + 40_000.0);
        let rf = fast.due(u + 40_000.0);
        assert!(sum_levels(&rf) > sum_levels(&rs), "more kept when fast");
        assert!(rs[0].2[0] < rf[0].2[0], "dimmer at slow pace");
    }

    #[test]
    fn large_step_raises_group_and_keep() {
        let cells: Vec<u32> = (0..E).collect();
        let mut w = Wave::new(L, E);
        let t = feed(&mut w, 200.0, 4, 0.0, &[0], 1);
        let g0 = w.group;
        let keep0 = w.pass.map(|p| p.keep);
        w.due(t + 10_000.0);
        // one big step after the small ones
        w.add(&cells, &vec![40; cells.len()], t + 10_200.0);
        assert!(w.group > g0, "group {} > {g0}", w.group);
        let big = w.pass.unwrap().keep;
        assert!(big >= keep0.unwrap(), "keep {big} vs {:?}", keep0);
    }

    #[test]
    fn values_stay_in_range_for_zero_huge_and_bad_input() {
        let mut w = Wave::new(L, E);
        w.add(&[0], &[0], 0.0);
        w.add(&[u32::MAX - 1], &[u32::MAX], 1.0);
        w.add(&[0, 0], &[u32::MAX, u32::MAX], 2.0);
        w.add(&[], &[], f64::NAN);
        w.due(f64::NAN);
        let rows = w.due(1e9);
        for (t, idx, lv) in &rows {
            assert!(t.is_finite());
            assert_eq!(idx.len(), lv.len());
            assert!(lv.iter().all(|l| l.is_finite() && (LEVEL_LO..=1.0).contains(l)));
        }
        if let Some(f) = w.front() {
            assert!(f.row.is_finite() && f.len.is_finite() && (0.0..=1.0).contains(&f.strength));
        }
    }

    #[test]
    fn pass_length_fixed_mid_pass() {
        let mut w = Wave::new(L, E);
        w.add(&[5], &[1], 0.0);
        let ms = w.pass.unwrap().ms;
        // steps arrive quickly while the pass runs: its length must not change
        feed(&mut w, 5.0, 100, 0.0, &[7], 1);
        assert_eq!(w.pass.unwrap().ms, ms);
    }
}
