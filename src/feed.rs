//! Pick feed helpers (port of web/experts-live.js): XHOT pair decoding, the playback queue, the brightness scale,
//! and the one-line hot parser.
use std::collections::VecDeque;

const WINDOW_MS: f64 = 1000.0; // the rate and the step interval look back this far
const EPS: f64 = 1e-9; // slack for float comparisons of times, in ms
const FLOOR: f64 = 0.45; // a picked expert is never dimmer than this
const TOP_SMOOTH: f64 = 0.2; // share of the gap to the new 99th percentile taken each note
const KEEP: usize = 512; // recent non-zero counts the scale remembers

/// XHOT pairs: "<gap>" or "<gap>:<count>", comma separated, rising; the first gap counts from -1.
pub fn decode_pairs(s: &str, n: u64) -> Option<(Vec<u32>, Vec<u32>)> {
    if n < 1 {
        return None;
    }
    let mut idx = Vec::new();
    let mut count = Vec::new();
    let mut prev: i64 = -1;
    for part in s.split(',') {
        let (g, c) = match part.split_once(':') {
            Some((g, c)) => (g, Some(c)),
            None => (part, None),
        };
        if g.is_empty() || !g.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let gap: u64 = g.parse().ok()?;
        let c: u64 = match c {
            None => 1,
            Some(c) => {
                if c.is_empty() || !c.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                c.parse().ok()?
            }
        };
        if gap < 1 || c < 1 || c > u32::MAX as u64 {
            return None;
        }
        let i = prev + gap as i64;
        if i < 0 || i as u64 >= n {
            return None;
        }
        idx.push(i as u32);
        count.push(c as u32);
        prev = i;
    }
    Some((idx, count))
}

/// One line of the stream: "<layers> <experts> <pairs>".
pub fn parse_hot(text: &str) -> Option<(u32, u32, Vec<u32>, Vec<u32>)> {
    let parts: Vec<&str> = text.split(' ').collect();
    if parts.len() != 3 {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(parts[0]) || !digits(parts[1]) {
        return None;
    }
    let layers: u64 = parts[0].parse().ok()?;
    let experts: u64 = parts[1].parse().ok()?;
    if layers < 1 || experts < 1 {
        return None;
    }
    let (idx, count) = decode_pairs(parts[2], layers * experts)?;
    Some((layers as u32, experts as u32, idx, count))
}

/// A step plays at the later of (arrival + delay) and (previous play + running mean interval).
pub struct Queue<T> {
    delay: f64,
    max_ms: f64,
    pend: VecDeque<(T, f64)>,
    arrivals: VecDeque<f64>,
    last_t: Option<f64>,
    dec_n: f64,
    dec_t: f64,
    gap: f64,
    next_slot: f64,
}

impl<T> Queue<T> {
    pub fn new(delay: f64, max_ms: f64) -> Queue<T> {
        Queue {
            delay,
            max_ms,
            pend: VecDeque::new(),
            arrivals: VecDeque::new(),
            last_t: None,
            dec_n: 0.0,
            dec_t: 0.0,
            gap: 0.0,
            next_slot: f64::NEG_INFINITY,
        }
    }

    fn prune(&mut self, now: f64) {
        while let Some(&a) = self.arrivals.front() {
            if a <= now - WINDOW_MS {
                self.arrivals.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn push(&mut self, step: T, now: f64) {
        self.prune(now);
        match self.last_t {
            Some(last) if now - last < WINDOW_MS => {
                let dt = now - last;
                let f = (-dt / WINDOW_MS).exp();
                self.dec_n = self.dec_n * f + 1.0;
                self.dec_t = self.dec_t * f + dt;
                if self.dec_t > 0.0 {
                    self.gap = self.dec_t / self.dec_n;
                }
            }
            _ => {
                self.dec_n = 1.0;
                self.dec_t = 0.0;
            }
        }
        self.last_t = Some(now);
        self.arrivals.push_back(now);
        self.pend.push_back((step, now));
    }

    /// The steps due in this frame, in order.
    pub fn take(&mut self, now: f64, frame_ms: f64) -> Vec<T> {
        let mut out = Vec::new();
        let slow = self.gap > frame_ms;
        while let Some(&(_, at)) = self.pend.front() {
            let late = now - at > self.max_ms;
            let slot = self.next_slot.max(at + self.delay);
            if !late {
                if slot > now + EPS {
                    break;
                }
                if slow && !out.is_empty() {
                    break;
                }
            }
            let (step, _) = self.pend.pop_front().unwrap();
            out.push(step);
            self.next_slot = if late { now } else { slot + self.gap };
        }
        out
    }
}

/// The top is the 99th percentile of recent non-zero counts, smoothed.
pub struct Scale {
    ring: Vec<f64>,
    n: usize,
    pos: usize,
    top: f64,
}

impl Default for Scale {
    fn default() -> Self {
        Scale { ring: vec![0.0; KEEP], n: 0, pos: 0, top: 0.0 }
    }
}

impl Scale {
    pub fn new() -> Scale {
        Scale::default()
    }

    fn percentile99(&self) -> f64 {
        let mut sorted: Vec<f64> = self.ring[..self.n].to_vec();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        sorted[(self.n - 1).min((0.99 * self.n as f64).floor() as usize)]
    }

    pub fn note(&mut self, counts: &[u32]) {
        let mut added = false;
        for &c in counts {
            if c == 0 {
                continue;
            }
            self.ring[self.pos] = c as f64;
            self.pos = (self.pos + 1) % KEEP;
            if self.n < KEEP {
                self.n += 1;
            }
            added = true;
        }
        if !added || self.n == 0 {
            return;
        }
        let target = self.percentile99();
        self.top = if self.top > 0.0 { self.top + (target - self.top) * TOP_SMOOTH } else { target };
    }

    /// 0 for no pick; sqrt of the count over the top, capped at 1 and never under FLOOR; with no top yet, 1.
    pub fn level(&self, count: u32) -> f64 {
        if count == 0 {
            return 0.0;
        }
        if !(self.top > 0.0) {
            return 1.0;
        }
        FLOOR.max(1.0f64.min((count as f64 / self.top).sqrt()))
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// Steps every `step_ms` from t=0, frames every `frame_ms`; returns the queue and the plays per frame.
    fn run(step_ms: f64, frame_ms: f64, seconds: f64, delay: f64) -> Vec<(f64, Vec<u32>)> {
        let mut q: Queue<u32> = Queue::new(delay, 300.0);
        let frames = (seconds * 1000.0 / frame_ms).round() as u64;
        let steps = (seconds * 1000.0 / step_ms).floor() as u64 + 1;
        let mut next = 0u64;
        let mut out = Vec::new();
        for f in 0..=frames {
            let t = f as f64 * frame_ms;
            while next < steps && next as f64 * step_ms <= t + EPS {
                q.push(next as u32, next as f64 * step_ms);
                next += 1;
            }
            out.push((t, q.take(t, frame_ms)));
        }
        out
    }

    #[test]
    fn decode_pairs_cases() {
        let (idx, count) = decode_pairs("2:5,2", 4).unwrap();
        assert_eq!((idx, count), (vec![1, 3], vec![5, 1]));
        assert_eq!(decode_pairs("1", 4).unwrap(), (vec![0], vec![1]));
        assert_eq!(decode_pairs("4:3", 4).unwrap(), (vec![3], vec![3]));
        assert_eq!(decode_pairs("0", 4), None, "gap under 1");
        assert_eq!(decode_pairs("1,0", 4), None, "gap under 1 after a pair");
        assert_eq!(decode_pairs("5", 4), None, "index past n");
        assert_eq!(decode_pairs("1:0", 4), None, "count under 1");
        assert_eq!(decode_pairs("x", 4), None, "not a number");
        assert_eq!(decode_pairs("1 2", 4), None, "space inside");
        assert_eq!(decode_pairs("", 4), None, "empty");
        assert_eq!(decode_pairs("1:", 4), None, "empty count");
        assert_eq!(decode_pairs("1", 0), None, "n under 1");
    }

    #[test]
    fn parse_hot_line() {
        let (l, e, idx, count) = parse_hot("2 2 2:5,2").unwrap();
        assert_eq!((l, e, idx, count), (2, 2, vec![1, 3], vec![5, 1]));
        assert!(parse_hot("2 2 1").is_some());
        assert!(parse_hot("2 2 5").is_none(), "index past 4");
        assert!(parse_hot("2 2 1,0").is_none(), "bad pair string dropped");
        assert!(parse_hot("0 2 1").is_none(), "no layers");
        assert!(parse_hot("a 2 1").is_none(), "not a number");
        assert!(parse_hot("2 2").is_none(), "two fields");
    }

    #[test]
    fn queue_bursts_play_evenly() {
        let mut q: Queue<u32> = Queue::new(150.0, 300.0);
        let mut play_times = Vec::new();
        let mut id = 0u32;
        for t in 0..=3000 {
            let t = t as f64;
            if (t % 50.0).abs() < EPS {
                for _ in 0..5 {
                    q.push(id, t);
                    id += 1;
                }
            }
            for _ in q.take(t, 1.0) {
                play_times.push(t);
            }
        }
        let steady: Vec<f64> = play_times.iter().copied().filter(|&t| (1000.0..2500.0).contains(&t)).collect();
        let gaps: Vec<f64> = steady.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.len() > 100, "steady plays");
        for g in &gaps {
            assert!((g - 10.0).abs() <= 1.0, "burst gap {g} not 10 ms");
        }
        let rate = steady.len() as f64 / 1.5;
        assert!((rate - 100.0).abs() <= 1.0, "burst rate {rate} not 100 a second");
    }

    #[test]
    fn queue_540_steps_a_second_settles_per_frame() {
        for &(hz, want) in &[(180.0f64, 3usize), (60.0, 9)] {
            let frame_ms = 1000.0 / hz;
            for (t, got) in run(1000.0 / 540.0, frame_ms, 4.0, 150.0) {
                if (1000.0..=3000.0).contains(&t) {
                    assert_eq!(got.len(), want, "at {hz} Hz, frame at {t:.1} ms");
                }
            }
        }
    }

    #[test]
    fn queue_200_steps_a_second_at_60_hz() {
        let step_ms = 1000.0 / 200.0;
        let frame_ms = 1000.0 / 60.0;
        let seconds: f64 = 10.0;
        let mut q: Queue<u64> = Queue::new(150.0, 300.0);
        let steps = (seconds * 1000.0 / step_ms).floor() as u64 + 1;
        let mut next = 0u64;
        let (mut worst, mut best, mut played) = (0.0f64, f64::INFINITY, 0u64);
        let mut f = 0u64;
        while f as f64 * frame_ms <= seconds * 1000.0 + 1000.0 {
            let t = f as f64 * frame_ms;
            while next < steps && next as f64 * step_ms <= t + EPS {
                q.push(next, next as f64 * step_ms);
                next += 1;
            }
            for id in q.take(t, frame_ms) {
                let delay = t - id as f64 * step_ms;
                worst = worst.max(delay);
                best = best.min(delay);
                played += 1;
            }
            f += 1;
        }
        assert_eq!(played, next, "no step lost");
        assert!(worst < 300.0, "worst delay {worst:.1} ms");
        assert!(best >= 150.0 - EPS, "a step played early: {best:.3} ms");
    }

    #[test]
    fn queue_pause_does_not_pull_next_step_forward() {
        let mut q: Queue<&str> = Queue::new(150.0, 300.0);
        q.push("a", 0.0);
        assert_eq!(q.take(150.0, 16.0), vec!["a"]);
        assert_eq!(q.take(2000.0, 16.0), Vec::<&str>::new());
        q.push("b", 5000.0);
        assert_eq!(q.take(5100.0, 16.0), Vec::<&str>::new(), "b must not play before its delay");
        assert_eq!(q.take(5150.0, 16.0), vec!["b"]);
    }


    #[test]
    fn scale_brightness() {
        let mut s = Scale::new();
        assert_eq!(s.level(0), 0.0);
        assert_eq!(s.level(5), 1.0, "no top yet: 1");
        s.note(&[1, 0, 2, 3, 100]);
        assert_eq!(s.level(1), 0.45, "small pick floored");
        assert!(s.level(100) <= 1.0 && s.level(100) >= 0.45);
        assert_eq!(s.level(10000), 1.0);
        for _ in 0..10 {
            s.note(&[50, 60]);
        }
        assert!(s.level(1) >= 0.45);
    }
}
