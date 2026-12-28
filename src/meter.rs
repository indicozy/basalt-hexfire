//! Pace and group of the steps. Pace: steps a second on a log scale, 0..1. Group: how much bigger the steps are than
//! the smallest one seen (a step holding many tokens), 0..1. Both are smoothed and held at rest.

const RATE_LO: f64 = 4.0; // steps a second at pace 0 ...
const RATE_HI: f64 = 160.0; // ... and at pace 1
const PACE_UNKNOWN: f64 = 0.5; // before two steps have given a pace
const GROUP_OCTAVES: f64 = 3.0; // a step this many doublings above the smallest one has group 1
const SMOOTH_MS: f64 = 500.0; // time constant of the pace and the group
const GAP_MS: f64 = 1000.0; // a longer gap between steps is no interval

#[derive(Default)]
pub struct Meter {
    last: Option<f64>,
    /// steps added at the time `last`: a frame plays several at once when they come faster than frames
    burst: u32,
    ema_dt: Option<f64>,
    base: Option<f64>,
    group: f64,
}

pub fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn unit(v: f64) -> f64 {
    if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }
}

impl Meter {
    /// A step with `size` picks per layer at `now` (ms).
    pub fn add(&mut self, size: f64, now: f64) {
        let dt = self.last.map(|t| now - t);
        self.last = Some(now);
        if let Some(d) = dt.filter(|d| *d > 0.0 && *d <= GAP_MS) {
            let each = d / f64::from(self.burst.max(1));
            let a = 1.0 - (-d / SMOOTH_MS).exp();
            self.ema_dt = Some(self.ema_dt.map_or(each, |e| e + a * (each - e)));
        }
        self.burst = if dt == Some(0.0) { self.burst.saturating_add(1) } else { 1 };
        if size > 0.0 {
            let base = self.base.map_or(size, |b| b.min(size));
            self.base = Some(base);
            let g = unit((size / base).log2() / GROUP_OCTAVES);
            let a = dt.map_or(1.0, |d| 1.0 - (-d.max(0.0) / SMOOTH_MS).exp());
            self.group += a * (g - self.group);
        }
    }

    pub fn pace(&self) -> f64 {
        match self.ema_dt {
            Some(dt) if dt > 0.0 => unit((1000.0 / dt / RATE_LO).log2() / (RATE_HI / RATE_LO).log2()),
            _ => PACE_UNKNOWN,
        }
    }

    pub fn group(&self) -> f64 {
        unit(self.group)
    }

    /// Milliseconds since the last step; infinite before the first.
    pub fn since(&self, now: f64) -> f64 {
        self.last.map_or(f64::INFINITY, |t| now - t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faster_steps_have_a_higher_pace_and_a_shared_frame_counts() {
        let run = |gap: f64, per: usize| {
            let mut m = Meter::default();
            for k in 1..=300 {
                for _ in 0..per {
                    m.add(8.0, f64::from(k) * gap);
                }
            }
            m.pace()
        };
        assert!(run(20.0, 1) > run(100.0, 1) + 0.2);
        assert!((run(40.0, 4) - run(10.0, 1)).abs() < 0.02);
        assert_eq!(Meter::default().pace(), PACE_UNKNOWN);
    }

    #[test]
    fn bigger_steps_raise_the_group() {
        let mut m = Meter::default();
        for k in 0..100 {
            m.add(8.0, f64::from(k) * 20.0);
        }
        assert_eq!(m.group(), 0.0);
        for k in 100..200 {
            m.add(64.0, f64::from(k) * 20.0);
        }
        assert!(m.group() > 0.9);
    }
}
