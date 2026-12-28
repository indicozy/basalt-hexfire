//! Deterministic synthetic generator: splitmix64 RNG and the request/pause model of section 4.
use std::collections::BTreeMap;

const LATE_GAP_MS: f64 = 60_000.0; // a call this far past the next step skips ahead to the last 2 s

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    pub fn f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    /// Uniform in [a, b).
    pub fn range(&mut self, a: f64, b: f64) -> f64 {
        a + (b - a) * self.f64()
    }

    /// Uniform integer in [0, n).
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

/// One token-step: per layer, sorted global indices (layer * E + e) with counts.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub layers: u32,
    pub experts: u32,
    pub idx: Vec<u32>,
    pub count: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Pause,
    Prompt,
    Gen,
}

pub struct Synth {
    rng: Rng,
    layers: u32,
    experts: u32,
    busy: bool,
    zipf: Vec<f64>,
    weight: Vec<f64>,
    phase: Phase,
    left: u32,
    gen_n: u32,
    interval: f64,
    prompt_interval: f64,
    gen_rate: f64,
    next_at: f64,
}

impl Synth {
    /// A generator for `layers` x `experts` cells. `busy` removes the pauses.
    pub fn new(seed: u64, layers: u32, experts: u32, busy: bool) -> Synth {
        let mut rng = Rng::new(seed);
        let (l, e) = (layers as usize, experts as usize);
        let mut zipf = vec![0.0; l * e];
        for layer in 0..l {
            let mut perm: Vec<usize> = (0..e).collect();
            for i in (1..e).rev() {
                let j = rng.below(i + 1);
                perm.swap(i, j);
            }
            for (rank, &expert) in perm.iter().enumerate() {
                zipf[layer * e + expert] = 1.0 / ((rank + 1) as f64).powf(1.1);
            }
        }
        let mut s = Synth {
            rng,
            layers,
            experts,
            busy,
            weight: zipf.clone(),
            zipf,
            phase: Phase::Pause,
            left: 0,
            gen_n: 0,
            interval: 1000.0,
            prompt_interval: 1000.0,
            gen_rate: 25.0,
            next_at: 0.0,
        };
        if s.dead() {
            s.next_at = f64::INFINITY;
        } else if busy {
            s.start_request();
            s.next_at = 0.0;
        } else {
            // the first rest is capped so the desktop does not stay grey at start
            s.next_at = s.pause_ms().min(300.0);
        }
        s
    }

    /// No layers or no experts: nothing to generate.
    fn dead(&self) -> bool {
        self.layers == 0 || self.experts == 0
    }

    fn pause_ms(&mut self) -> f64 {
        let u = self.rng.f64();
        (-(1.0 - u).ln() * 2500.0).clamp(400.0, 8000.0)
    }

    /// A new request: a topic (6 random experts per layer at x20) and its prompt read. The next step is at next_at.
    fn start_request(&mut self) {
        self.weight.copy_from_slice(&self.zipf);
        let e = self.experts as usize;
        for layer in 0..self.layers as usize {
            let k = e.min(6);
            let mut picked = Vec::with_capacity(k);
            while picked.len() < k {
                let x = self.rng.below(e);
                if !picked.contains(&x) {
                    picked.push(x);
                }
            }
            for x in picked {
                self.weight[layer * e + x] *= 20.0;
            }
        }
        let rate = self.rng.range(150.0, 400.0);
        let dur = self.rng.range(0.2, 0.8);
        let n = (dur * rate).round().max(1.0) as u32;
        self.phase = Phase::Prompt;
        self.left = n;
        self.prompt_interval = 1000.0 / rate;
        self.interval = self.prompt_interval;
    }

    /// One generation step: the request's rate (drawn once at the prompt-to-generation change), 10% jitter per step.
    fn gen_interval(&mut self) -> f64 {
        let jitter = 1.0 + 0.1 * self.rng.range(-1.0, 1.0);
        1000.0 / self.gen_rate * jitter
    }

    /// Eight distinct experts per layer, weighted, without replacement; two tokens in 15% of steps.
    fn make_step(&mut self) -> Step {
        let tokens = if self.rng.f64() < 0.15 { 2 } else { 1 };
        let e = self.experts as usize;
        let mut acc: BTreeMap<u32, u32> = BTreeMap::new();
        for _ in 0..tokens {
            for layer in 0..self.layers as usize {
                let mut w: Vec<f64> = self.weight[layer * e..(layer + 1) * e].to_vec();
                for _ in 0..e.min(8) {
                    let total: f64 = w.iter().sum();
                    if total <= 0.0 {
                        break;
                    }
                    let r = self.rng.f64() * total;
                    let mut acc_w = 0.0;
                    let mut pick = e - 1;
                    for (k, &wk) in w.iter().enumerate() {
                        if wk <= 0.0 {
                            continue;
                        }
                        acc_w += wk;
                        if r < acc_w {
                            pick = k;
                            break;
                        }
                    }
                    w[pick] = 0.0;
                    *acc.entry((layer * e + pick) as u32).or_insert(0) += 1;
                }
            }
        }
        let (idx, count): (Vec<u32>, Vec<u32>) = acc.into_iter().unzip();
        Step { layers: self.layers, experts: self.experts, idx, count }
    }

    /// Every step due at or before `now` (ms), with its time.
    pub fn until(&mut self, now: f64) -> Vec<(f64, Step)> {
        let mut out = Vec::new();
        if !now.is_finite() || self.dead() {
            return out;
        }
        // A call after a gap over LATE_GAP_MS skips to the last 2 s of steps.
        if now - self.next_at > LATE_GAP_MS {
            self.next_at = now - 2000.0;
        }
        while self.next_at <= now {
            match self.phase {
                Phase::Pause => self.start_request(),
                Phase::Prompt | Phase::Gen => {
                    let at = self.next_at;
                    out.push((at, self.make_step()));
                    self.left -= 1;
                    if self.left == 0 {
                        if self.phase == Phase::Prompt {
                            self.phase = Phase::Gen;
                            self.gen_n = self.rng.range(40.0, 401.0).floor() as u32;
                            self.left = self.gen_n;
                            self.gen_rate = self.rng.range(25.0, 90.0);
                            self.interval = self.gen_interval();
                            self.next_at = at + self.interval;
                        } else if self.busy {
                            self.start_request();
                            self.next_at = at + self.interval;
                        } else {
                            self.phase = Phase::Pause;
                            self.next_at = at + self.pause_ms();
                        }
                    } else if self.phase == Phase::Gen {
                        self.interval = self.gen_interval();
                        self.next_at = at + self.interval;
                    } else {
                        self.next_at = at + self.prompt_interval;
                    }
                }
            }
        }
        out
    }

    pub fn next_at(&self) -> f64 {
        self.next_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIM_MS: f64 = 60_000.0;

    fn run(seed: u64, busy: bool) -> Vec<(f64, Step)> {
        Synth::new(seed, 40, 256, busy).until(SIM_MS)
    }

    #[test]
    fn same_seed_same_steps() {
        assert_eq!(run(7, false), run(7, false));
        assert_ne!(run(7, false), run(8, false));
    }

    #[test]
    fn idx_sorted_in_range_and_eight_per_layer() {
        let (l, e) = (40u32, 256u32);
        let steps = run(3, false);
        assert!(!steps.is_empty());
        for (_, s) in &steps {
            assert!(s.idx.windows(2).all(|w| w[0] < w[1]), "idx not strictly sorted");
            assert!(s.idx.iter().all(|&i| i < l * e), "idx out of range");
            assert_eq!(s.idx.len(), s.count.len());
            let mut per = vec![0u32; l as usize];
            for (&i, &c) in s.idx.iter().zip(&s.count) {
                per[(i / e) as usize] += c;
            }
            assert!(per.iter().all(|&n| n >= 8), "fewer than 8 picks in a layer");
        }
    }

    #[test]
    fn pause_share_and_top_decile_over_60_s() {
        let steps = run(11, false);
        let mut prev = 0.0;
        let (mut paused, mut active) = (0.0, 0.0);
        let mut picks = vec![0u64; 40 * 256];
        for (t, s) in &steps {
            let gap = t - prev;
            if gap > 100.0 { paused += gap } else { active += gap }
            prev = *t;
            for (&i, &c) in s.idx.iter().zip(&s.count) {
                picks[i as usize] += c as u64;
            }
        }
        let share = paused / (paused + active);
        println!("pause share {:.3}", share);
        assert!((0.15..=0.70).contains(&share), "pause share {}", share);

        let total: u64 = picks.iter().sum();
        let mut sorted = picks.clone();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        let top: u64 = sorted[..sorted.len() / 10].iter().sum();
        let top_share = top as f64 / total as f64;
        println!("top 10% share {:.3}", top_share);
        assert!(top_share > 0.5, "top 10% share {}", top_share);
    }

    #[test]
    fn busy_has_no_gap_over_100_ms() {
        let steps = run(5, true);
        let mut prev = 0.0;
        for (t, _) in &steps {
            assert!(t - prev <= 100.0, "gap {} ms at {}", t - prev, t);
            prev = *t;
        }
        assert!(prev > SIM_MS - 100.0);
    }
}

/// Approx steering from the server's routed cells. Cell c of `n` covers pairs [c*T/n, (c+1)*T/n), T = layers *
/// experts, pair = layer * experts + expert. Expert weight = cell value + a floor, times a fixed popularity
/// hashed from (model, pair). Not active: no steps, next_at is infinite.
pub struct Steered {
    rng: Rng,
    layers: u32,
    experts: u32,
    pop: Vec<f64>,
    weight: Vec<f64>,
    picks: usize,
    rate: f64,
    active: bool,
    next_at: f64,
}

const STEER_FLOOR: f64 = 0.01; // of the largest cell value
const STEER_PICKS_MAX: f64 = 16.0;

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl Steered {
    pub fn new(model: &str, layers: u32, experts: u32) -> Steered {
        let t = (layers as usize) * (experts as usize);
        let base = fnv(model);
        let pop = (0..t)
            .map(|p| 0.5 + (mix(base ^ (p as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> 11) as f64 / (1u64 << 53) as f64)
            .collect();
        Steered {
            rng: Rng::new(base),
            layers,
            experts,
            pop,
            weight: vec![0.0; t],
            picks: 1,
            rate: 40.0,
            active: false,
            next_at: f64::INFINITY,
        }
    }

    /// New cells, token rate and activity at `now` (ms). Becoming active schedules the first step at `now`.
    pub fn set(&mut self, cells: &[f32], tok_s: f32, active: bool, now: f64) {
        let t = self.pop.len();
        let n = cells.len();
        let clean = |c: f32| if c.is_finite() && c > 0.0 { c as f64 } else { 0.0 };
        let max = cells.iter().fold(0.0f64, |m, &c| m.max(clean(c)));
        let floor = if max > 0.0 { STEER_FLOOR * max } else { 1.0 };
        let sum: f64 = cells.iter().map(|&c| clean(c)).sum();
        for p in 0..t {
            let v = if n == 0 { 0.0 } else { clean(cells[p * n / t]) };
            self.weight[p] = (v + floor) * self.pop[p];
        }
        self.rate = if tok_s.is_finite() && tok_s > 0.0 { (tok_s as f64).clamp(5.0, 120.0) } else { 40.0 };
        let per = sum / (self.rate * self.layers as f64);
        self.picks = per.round().clamp(1.0, STEER_PICKS_MAX) as usize;
        if !active || self.layers == 0 || self.experts == 0 {
            self.active = false;
            self.next_at = f64::INFINITY;
        } else if !self.active {
            self.active = true;
            self.next_at = now;
        }
    }

    /// Every step due at or before `now` (ms), with its time. Nothing while inactive.
    pub fn until(&mut self, now: f64) -> Vec<(f64, Step)> {
        let mut out = Vec::new();
        if !now.is_finite() || !self.active {
            return out;
        }
        // A call after a gap over LATE_GAP_MS skips to the last 2 s of steps.
        if now - self.next_at > LATE_GAP_MS {
            self.next_at = now - 2000.0;
        }
        while self.active && self.next_at <= now {
            let at = self.next_at;
            out.push((at, self.make_step()));
            self.next_at = at + 1000.0 / self.rate;
        }
        out
    }

    pub fn next_at(&self) -> f64 {
        self.next_at
    }

    #[cfg(test)]
    pub fn active(&self) -> bool {
        self.active
    }

    /// One token: `picks` distinct experts per layer, weighted.
    fn make_step(&mut self) -> Step {
        let e = self.experts as usize;
        let mut acc: BTreeMap<u32, u32> = BTreeMap::new();
        for layer in 0..self.layers as usize {
            let mut w: Vec<f64> = self.weight[layer * e..(layer + 1) * e].to_vec();
            for _ in 0..self.picks.min(e) {
                let total: f64 = w.iter().sum();
                if total <= 0.0 {
                    break;
                }
                let r = self.rng.f64() * total;
                let mut acc_w = 0.0;
                let mut pick = e - 1;
                for (k, &wk) in w.iter().enumerate() {
                    if wk <= 0.0 {
                        continue;
                    }
                    acc_w += wk;
                    if r < acc_w {
                        pick = k;
                        break;
                    }
                }
                w[pick] = 0.0;
                *acc.entry((layer * e + pick) as u32).or_insert(0) += 1;
            }
        }
        let (idx, count): (Vec<u32>, Vec<u32>) = acc.into_iter().unzip();
        Step { layers: self.layers, experts: self.experts, idx, count }
    }
}

#[cfg(test)]
mod steered_tests {
    use super::*;

    #[test]
    fn hot_cell_takes_most_of_its_span() {
        // 8 cells over 4 layers x 32: cell 0 is pairs 0..16 (half of layer 0), hot.
        let mut cells = vec![0.0f32; 8];
        cells[0] = 100.0;
        let mut s = Steered::new("model-a", 4, 32);
        s.set(&cells, 5.0, true, 0.0);
        let mut in_span = 0usize;
        let mut in_layer = 0usize;
        for (_, step) in s.until(60_000.0) {
            for (&i, &c) in step.idx.iter().zip(&step.count) {
                if (i as usize) < 32 {
                    in_layer += c as usize;
                    if (i as usize) < 16 {
                        in_span += c as usize;
                    }
                }
            }
        }
        assert!(in_layer > 0);
        assert!(in_span as f64 > 0.8 * in_layer as f64, "hot span got {in_span} of {in_layer}");
    }

    #[test]
    fn inactive_steers_nothing() {
        let mut s = Steered::new("m", 4, 32);
        s.set(&[1.0; 8], 40.0, false, 0.0);
        assert!(s.until(10_000.0).is_empty());
        assert!(s.next_at().is_infinite());
        assert!(!s.active());
    }

}

#[cfg(test)]
mod edge_tests {
    use super::*;

    const SIZES: [(u32, u32); 7] = [(0, 0), (0, 5), (5, 0), (1, 1), (3, 2), (5, 7), (1024, 1024)];

    #[test]
    fn synth_any_size_runs_ten_seconds() {
        for (l, e) in SIZES {
            for busy in [false, true] {
                let mut s = Synth::new(7, l, e, busy);
                let steps = s.until(10_000.0);
                if l == 0 || e == 0 {
                    assert!(steps.is_empty());
                    assert!(s.next_at().is_infinite());
                } else {
                    assert!(!steps.is_empty());
                }
                for (_, st) in &steps {
                    assert!(st.idx.iter().all(|&i| (i as u64) < l as u64 * e as u64));
                }
            }
        }
    }

    #[test]
    fn steered_any_size_runs_ten_seconds() {
        for (l, e) in SIZES {
            let mut s = Steered::new("m", l, e);
            s.set(&vec![1.0f32; (l * e) as usize], 40.0, true, 0.0);
            let steps = s.until(10_000.0);
            if l == 0 || e == 0 {
                assert!(steps.is_empty());
                assert!(!s.active());
                assert!(s.next_at().is_infinite());
            } else {
                assert!(!steps.is_empty());
            }
            for (_, st) in &steps {
                assert!(st.idx.iter().all(|&i| (i as u64) < l as u64 * e as u64));
            }
        }
    }

    #[test]
    fn bad_cells_and_tok_s_count_as_zero() {
        let bad = [f32::NAN, f32::INFINITY, -2.0, 5.0, 0.0, f32::NEG_INFINITY, 1.0, 0.0, 0.0, 0.0, 0.0, 2.0];
        let clean = [0.0, 0.0, 0.0, 5.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 2.0];
        let mut a = Steered::new("m", 3, 4);
        a.set(&bad, f32::NAN, true, 0.0);
        let mut b = Steered::new("m", 3, 4);
        b.set(&clean, 40.0, true, 0.0);
        let (sa, sb) = (a.until(10_000.0), b.until(10_000.0));
        assert!(!sa.is_empty());
        assert_eq!(sa, sb);
    }

    #[test]
    fn hour_gap_skips_to_last_two_seconds() {
        let now = 3_600_000.0;
        for busy in [false, true] {
            let mut s = Synth::new(7, 4, 8, busy);
            let steps = s.until(now);
            assert!(steps.len() <= 1000);
            assert!(steps.iter().all(|(at, _)| *at >= now - 2000.0));
            assert!(s.next_at() > now);
        }
        let mut t = Steered::new("m", 4, 8);
        t.set(&[1.0; 32], 40.0, true, 0.0);
        let steps = t.until(now);
        assert!(steps.len() <= 300);
        assert!(steps.iter().all(|(at, _)| *at >= now - 2000.0));
        assert!(t.next_at() > now);
    }
}
