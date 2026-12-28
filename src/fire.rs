//! The fire curve, the pick rule, the ember ramp and the per-cell state (port of web/experts-gl.js).

// the fire curve, in ms and heat 0..1
pub const RISE_MS: f64 = 50.0; // a pick climbs from `from` to `to` in this long, ease-out
pub const FAST_MS: f64 = 140.0; // the white heat's cooling time constant
pub const SLOW_MS: f64 = 800.0; // the red embers' cooling time constant
pub const FAST_W: f64 = 0.55; // the share of the fast part; the slow part has the rest
pub const PICK_GAIN: f64 = 0.25; // a pick adds this share of the heat still missing, times its level
pub const CUT: f64 = 0.03; // after the rise, under this a cell is zero
pub const REBASE_MS: f64 = 30000.0; // relative times are kept against an epoch at most this old
pub const RADIUS: f64 = 0.9 / 1.732_050_807_568_877_2; // circumradius per pitch (flat-to-flat gap a tenth of the pitch)
pub const GEOM: f64 = 1.04; // the drawn hexagon is this much bigger; the edge is cut in the fragment shader
pub const NEVER: f64 = -1e12; // a time long before any pick

pub fn clamp01(v: f64) -> f64 {
    if v > 0.0 {
        if v < 1.0 { v } else { 1.0 }
    } else {
        0.0 // NaN gives 0
    }
}

/// The fire curve's constants, in ms and heat 0..1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Curve {
    pub rise: f64,
    pub fast: f64,
    pub slow: f64,
    pub fast_w: f64,
    pub cut: f64,
}

impl Curve {
    /// The curve of the lit rows of a model without experts.
    pub const ROWS: Curve = Curve { rise: RISE_MS, fast: FAST_MS, slow: SLOW_MS, fast_w: FAST_W, cut: CUT };

    /// The heat of a pick: `from` until t0, `to` at the end of the rise, then cooling; now in ms.
    pub fn at(&self, from: f64, to: f64, t0: f64, now: f64) -> f64 {
        let x = (now - t0).max(0.0);
        if x < self.rise {
            let e = x / self.rise;
            return from + (to - from) * (1.0 - (1.0 - e).powi(3));
        }
        let u = x - self.rise;
        let h = to * (self.fast_w * (-u / self.fast).exp() + (1.0 - self.fast_w) * (-u / self.slow).exp());
        if h < self.cut { 0.0 } else { h }
    }
}

#[cfg(test)]
pub fn fire_at(from: f64, to: f64, t0: f64, now: f64) -> f64 {
    Curve::ROWS.at(from, to, t0, now)
}

/// The `to` of a pick of `level` on a cell at heat `from`: never below from, never above 1.
pub fn pick_to(from: f64, level: f64) -> f64 {
    let m = from.max(level);
    (m + PICK_GAIN * (1.0 - m) * level).min(1.0)
}

/// Dirty range since the last take: [lo, hi] inclusive (hi < lo when empty), or everything after a rebase.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Dirty {
    pub lo: usize,
    pub hi: isize,
    pub full: bool,
}

/// CPU state of the fires: from, to and the absolute time per cell; the relative times are kept against an epoch.
pub struct Store {
    pub n: usize,
    pub curve: Curve,
    /// interleaved per cell: from, to, time relative to the epoch (ms); the GPU copy
    pub fl: Vec<f32>,
    pub epoch: f64,
    t_abs: Vec<f64>,
    from_h: Vec<f64>,
    to_h: Vec<f64>,
    act: Vec<usize>,
    pos: Vec<isize>,
    n_act: usize,
    lo: usize,
    hi: isize,
    full: bool,
}

impl Store {
    #[cfg(test)]
    pub fn new(n: usize) -> Store {
        Store::with_curve(n, Curve::ROWS)
    }

    pub fn with_curve(n: usize, curve: Curve) -> Store {
        let mut fl = vec![0.0f32; 3 * n];
        for i in 0..n {
            fl[3 * i + 2] = NEVER as f32;
        }
        Store {
            n,
            curve,
            fl,
            epoch: f64::NAN,
            t_abs: vec![NEVER; n],
            from_h: vec![0.0; n],
            to_h: vec![0.0; n],
            act: vec![0; n],
            pos: vec![-1; n],
            n_act: 0,
            lo: n,
            hi: -1,
            full: false,
        }
    }

    fn set_epoch(&mut self, now: f64) {
        let d = now - self.epoch;
        if !(d >= 0.0 && d <= REBASE_MS) {
            self.epoch = now;
            for i in 0..self.n {
                self.fl[3 * i + 2] = (self.t_abs[i] - now) as f32;
            }
            self.full = true;
        }
    }

    /// A pick: heats each cell from its heat now; a pick never lowers the heat.
    pub fn flash(&mut self, idx: &[u32], lv: &[f32], now: f64) {
        self.flash_at(idx, lv, now, &[]);
    }

    /// As flash, with each cell's start time (`now` when `t0` is empty). A later one leaves the cell as it is until then.
    pub fn flash_at(&mut self, idx: &[u32], lv: &[f32], now: f64, t0: &[f64]) {
        self.set_epoch(now);
        for (k, &i) in idx.iter().enumerate() {
            let l = clamp01(lv[k] as f64);
            let i = i as usize;
            if !(l > 0.0) || i >= self.n {
                continue;
            }
            let from = self.heat(i, now);
            let to = pick_to(from, l);
            let start = t0.get(k).copied().unwrap_or(now);
            self.from_h[i] = from;
            self.to_h[i] = to;
            self.t_abs[i] = start;
            self.fl[3 * i] = from as f32;
            self.fl[3 * i + 1] = to as f32;
            self.fl[3 * i + 2] = (start - self.epoch) as f32;
            if self.pos[i] < 0 {
                self.pos[i] = self.n_act as isize;
                self.act[self.n_act] = i;
                self.n_act += 1;
            }
            self.lo = self.lo.min(i);
            self.hi = self.hi.max(i as isize);
        }
    }

    /// The heat of cell `i` at `now`.
    pub fn heat(&self, i: usize, now: f64) -> f64 {
        self.curve.at(self.from_h[i], self.to_h[i], self.t_abs[i], now)
    }

    /// Drop the cells that have cooled to zero; true while any is left.
    pub fn tick(&mut self, now: f64) -> bool {
        self.set_epoch(now);
        let mut k = 0;
        while k < self.n_act {
            let i = self.act[k];
            if now - self.t_abs[i] >= self.curve.rise && self.heat(i, now) == 0.0 {
                self.pos[i] = -1;
                self.n_act -= 1;
                if k < self.n_act {
                    self.act[k] = self.act[self.n_act];
                    self.pos[self.act[k]] = k as isize;
                }
            } else {
                k += 1;
            }
        }
        self.n_act > 0
    }

    /// The changed range since the last take, then nothing.
    pub fn take(&mut self) -> Dirty {
        let d = Dirty { lo: self.lo, hi: self.hi, full: self.full };
        self.lo = self.n;
        self.hi = -1;
        self.full = false;
        d
    }

    pub fn active(&self) -> usize {
        self.n_act
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: f64, b: f64, eps: f64, msg: &str) {
        assert!((a - b).abs() <= eps, "{msg}: {a} vs {b}");
    }

    #[test]
    fn fire_at_fixed_points() {
        let fire = |from, to, t0, now| fire_at(from, to, t0, now);
        assert_eq!(RISE_MS, 50.0);
        assert_eq!(fire(0.0, 1.0, 0.0, 0.0), 0.0, "the rise starts at from");
        near(fire(0.0, 1.0, 0.0, 25.0), 0.875, 1e-12, "ease-out at half the rise: 1 - 0.5^3");
        assert_eq!(fire(0.0, 1.0, 0.0, 50.0), 1.0, "the rise ends at to");
        near(fire(0.0, 1.0, 0.0, 190.0), 0.55 * (-1.0f64).exp() + 0.45 * (-140.0 / 800.0f64).exp(), 1e-12, "fast part at 140 ms");
        near(fire(0.0, 1.0, 0.0, 190.0), 0.5801, 1e-4, "about 0.58 one time constant after the rise");
        near(fire(0.0, 1.0, 0.0, 2050.0), 0.45 * (-2000.0 / 800.0f64).exp(), 1e-6, "embers at 2 s: slow part only");
        assert!(fire(0.0, 1.0, 0.0, 2050.0) > CUT, "red embers still above the cut at 2 s");
        assert_eq!(fire(0.0, 1.0, 0.0, 4050.0), 0.0, "zero under the cut");
        assert_eq!(fire(0.5, 0.5, 0.0, 1e6), 0.0, "a cell long cold is zero");
        near(fire(0.4, 0.9, 0.0, 49.999), 0.9, 1e-3, "rise ends at to");
        assert_eq!(fire(0.4, 0.9, 0.0, 0.0), 0.4, "a pick from heat 0.4 starts at 0.4");
    }

    #[test]
    fn pick_to_rule() {
        near(pick_to(0.0, 1.0), 1.0, 1e-12, "a full pick from cold");
        near(pick_to(0.0, 0.5), 0.5 + 0.25 * 0.5 * 0.5, 1e-12, "a half pick from cold: a spark");
        near(pick_to(0.9, 0.2), 0.9 + 0.25 * 0.1 * 0.2, 1e-12, "a small pick on a hot cell");
        assert_eq!(pick_to(1.0, 1.0), 1.0);
        assert!(pick_to(0.3, 0.1) >= 0.3, "never below from");
    }

    #[test]
    fn store_repeated_picks_grow_and_saturate() {
        for &l in &[0.05f32, 0.3, 0.7, 1.0] {
            let mut s = Store::new(1);
            let mut prev_peak = 0.0f32;
            let mut t = 1000.0;
            for _ in 0..40 {
                s.flash(&[0], &[l], t);
                let peak = s.fl[1];
                assert!(peak <= 1.0 + 1e-6, "peak {peak} above 1 at level {l}");
                assert!(peak >= prev_peak - 1e-6, "picks at {l} made it cooler: {peak} < {prev_peak}");
                prev_peak = peak;
                t += 100.0;
            }
            if l == 1.0 {
                assert_eq!(prev_peak, 1.0, "a full level saturates at 1");
            }
        }
    }

    #[test]
    fn store_pick_during_cooling_never_lowers_heat() {
        for &l in &[0.01f32, 0.1, 0.5, 1.0] {
            for &gap in &[0.0f64, 20.0, 60.0, 150.0, 400.0, 900.0, 3000.0] {
                let mut s = Store::new(1);
                s.flash(&[0], &[1.0], 0.0);
                let t = 50.0 + gap;
                let (f0, to0) = (s.fl[0] as f64, s.fl[1] as f64);
                let before = fire_at(f0, to0, 0.0, t);
                s.flash(&[0], &[l], t);
                assert_eq!(s.fl[0], before as f32, "from is the heat at the pick");
                for x in (0..=50).step_by(5) {
                    let x = x as f64;
                    let old_h = fire_at(f0, to0, 0.0, t + x);
                    let new_h = fire_at(s.fl[0] as f64, s.fl[1] as f64, t, t + x);
                    assert!(new_h >= old_h - 1e-6, "pick at gap {gap}, level {l}, +{x} ms: {new_h} < {old_h}");
                }
            }
        }
    }

    #[test]
    fn store_active_list_and_tick() {
        let mut s = Store::new(10);
        s.flash(&[0, 3, 7], &[1.0, 0.5, 0.2], 0.0);
        assert_eq!(s.active(), 3);
        assert!(s.tick(100.0), "fires above the cut keep draw true");
        assert!(!s.tick(4000.0), "cooled to zero lets go");
        assert_eq!(s.active(), 0);
        s.flash(&[4], &[1.0], 5000.0);
        s.flash(&[4], &[1.0], 5000.0);
        assert_eq!(s.active(), 1, "no duplicate in the list");
        let mut r = Store::new(2);
        r.flash(&[1], &[0.01], 0.0);
        assert!(r.tick(10.0), "still rising, not dropped even when the heat starts low");
    }

    #[test]
    fn store_dirty_range() {
        let mut s = Store::new(100);
        s.flash(&[0], &[0.0], 0.0);
        s.take();
        s.flash(&[50, 9], &[1.0, 1.0], 0.0);
        let d1 = s.take();
        assert_eq!((d1.lo, d1.hi, d1.full), (9, 50, false));
        let d2 = s.take();
        assert_eq!((d2.lo, d2.hi, d2.full), (100, -1, false));
    }

    #[test]
    fn store_epoch_keeps_relative_times_exact() {
        let mut s = Store::new(2);
        let t0 = 3.0 * 3600e3 + 123.25;
        s.flash(&[1], &[1.0], t0);
        assert_eq!(s.epoch, t0);
        s.take();
        let now = t0 + 20000.0;
        s.tick(now);
        assert!(!s.take().full, "inside the window: no rebase");
        let later = t0 + 50000.0;
        s.tick(later);
        let d = s.take();
        assert!(d.full, "past 30 s: rebased");
        assert_eq!(s.epoch, later);
        near(s.fl[5] as f64, t0 - later, 1e-2, "relative time after rebase");
        let age = (later - s.epoch) - s.fl[5] as f64;
        near(age, later - t0, 1e-2, "age");
        s.flash(&[0], &[1.0], later + 7.0);
        assert_eq!(s.fl[2], 7.0, "a fresh pick is relative to the new epoch");
        assert_eq!(s.fl[0], 0.0, "from of a cold cell is 0");
    }

    #[test]
    fn store_clock_step_back_rebases() {
        let mut s = Store::new(1);
        s.flash(&[0], &[1.0], 5000.0);
        s.flash(&[0], &[1.0], 4000.0);
        assert_eq!(s.epoch, 4000.0, "rebased on the earlier time");
    }
}
