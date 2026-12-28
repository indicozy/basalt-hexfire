//! The event loop shared by the bench and the wallpaper. A wake happens at a frame deadline while the fire draws,
//! at the next generator event while it rests, and never while paused. What differs per output (X events, the
//! surface, the size, the renderer name) sits behind `Output`; what is drawn sits behind `Paint`.
use std::io::{ErrorKind, Read};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Instant;

use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::low_level::pipe;

use crate::net::track::{Level, Look, SourceEvent};
use crate::sim::Sim;

/// What an output reports at a wake.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pump {
    /// the drawing area changed size since the last wake
    pub resized: bool,
    /// why drawing must stop (e.g. "locked"); None when drawing may go on
    pub paused: Option<&'static str>,
    /// draw at the next frame even if the fire rests
    pub repaint: bool,
}

pub trait Output {
    /// The fd to poll for the output's events, if it has one.
    fn x_fd(&self) -> Option<RawFd>;
    /// Handles the output's pending events.
    fn pump(&mut self) -> Result<Pump, String>;
    /// Makes the output the draw target.
    fn begin(&mut self) -> Result<(), String>;
    /// Shows the drawn frame.
    fn present(&mut self) -> Result<(), String>;
    fn size(&self) -> (u32, u32);
    fn renderer_name(&self) -> String;
    /// The output's own next wake, in seconds from `now` (its timers, such as the DPMS poll); None when it has none.
    fn next_check(&self, _now: Instant) -> Option<f64> {
        None
    }
    /// The fd of the source's wake pipe, if the output has a source.
    fn source_fd(&self) -> Option<RawFd> {
        None
    }
    /// The source's events, drained at each wake and applied to the sim.
    fn source_events(&mut self) -> Vec<SourceEvent> {
        Vec::new()
    }
    /// The loop's pause state after each wake; the source is told when it changes.
    fn source_pause(&mut self, _paused: bool) {}
}

/// Draws the sim's state into the current output.
pub trait Paint {
    /// The drawing area changed size.
    fn resize(&mut self, _size: (u32, u32)) {}
    /// Draws the sim at `now` ms.
    /// Draws the sim at `now` ms; an error ends the run.
    fn paint(&mut self, sim: &mut Sim, now: f64) -> Result<(), String>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Opts {
    pub fps: f64,
    /// seconds between stats lines on stderr
    pub stats: Option<f64>,
    /// stop after this many seconds
    pub until: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Totals {
    pub draws: u64,
    pub wakes: u64,
    pub secs: f64,
}

/// The scheduling state. Times are ms since the start of the run, passed in by the caller, so tests drive it
/// with a virtual clock.
pub struct Core {
    frame_ms: f64,
    stats_ms: Option<f64>,
    /// the next deadline: a frame, or the sim's next event while resting (ms)
    next: f64,
    paused: Option<&'static str>,
    /// the drawing area changed and the paint has not been told yet
    resized: bool,
    /// draw at the next frame even if the sim rests
    dirty: bool,
    /// the last deadline the sim was advanced to (ms)
    done: f64,
    draws: u64,
    wakes: u64,
    win_t: f64,
    win_draws: u64,
    win_wakes: u64,
}

impl Core {
    pub fn new(opts: &Opts) -> Core {
        Core {
            frame_ms: 1000.0 / opts.fps,
            stats_ms: opts.stats.map(|s| s * 1000.0),
            next: 0.0,
            paused: None,
            resized: false,
            dirty: true,
            done: -1000.0 / opts.fps,
            draws: 0,
            wakes: 0,
            win_t: 0.0,
            win_draws: 0,
            win_wakes: 0,
        }
    }

    /// Handles one wake at `now` ms. Frame wakes advance the sim at the deadline, so the sim only ever sees
    /// frame times; other wakes (X events, rounding) change nothing.
    pub fn wake<O: Output, P: Paint>(
        &mut self,
        now: f64,
        pump: &Pump,
        sim: &mut Sim,
        out: &mut O,
        paint: &mut P,
    ) -> Result<(), String> {
        // a resize is kept until the paint can use it, so one that comes while paused is not lost
        self.resized |= pump.resized;
        if let Some(reason) = pump.paused {
            self.paused = Some(reason);
            return Ok(());
        }
        if self.paused.take().is_some() {
            // resumed: the deadline is the last frame boundary at or before now, so the frame draws at once
            self.next = ((now / self.frame_ms).floor() * self.frame_ms).max(self.done + self.frame_ms);
            self.dirty = true;
        }
        if std::mem::take(&mut self.resized) {
            paint.resize(out.size());
            self.dirty = true;
        }
        self.dirty |= pump.repaint;
        if pump.resized || pump.repaint {
            // a redraw is due at the next frame boundary, not at the next generator event
            let at = ((now / self.frame_ms).ceil() * self.frame_ms).max(self.done + self.frame_ms);
            self.next = self.next.min(at);
        }
        if now + 1.0 >= self.next {
            self.frame(now, sim, out, paint)?;
        }
        self.report(now, sim, &out.renderer_name());
        Ok(())
    }

    fn frame<O: Output, P: Paint>(
        &mut self,
        now: f64,
        sim: &mut Sim,
        out: &mut O,
        paint: &mut P,
    ) -> Result<(), String> {
        let due = self.next;
        self.done = due;
        let hot = sim.advance(due);
        self.wakes += 1;
        self.win_wakes += 1;
        if hot || self.dirty {
            out.begin()?;
            paint.paint(sim, due)?;
            out.present()?;
            self.dirty = false;
            self.draws += 1;
            self.win_draws += 1;
        }
        let mut next = if hot {
            due + self.frame_ms
        } else {
            (sim.next_event() / self.frame_ms).ceil() * self.frame_ms
        };
        // never a deadline in the past: a late wake skips the frames it missed
        next = next.max(((now / self.frame_ms).floor() + 1.0) * self.frame_ms);
        if next <= due {
            next = due + self.frame_ms;
        }
        self.next = next;
        Ok(())
    }

    pub fn is_paused(&self) -> bool {
        self.paused.is_some()
    }

    /// Milliseconds until the next wake, None while paused (only the output's events wake the loop then).
    pub fn timeout(&self, now: f64) -> Option<f64> {
        if self.paused.is_some() {
            None
        } else {
            Some((self.next - now).max(0.0))
        }
    }

    fn report(&mut self, now: f64, sim: &Sim, renderer: &str) {
        let Some(every) = self.stats_ms else { return };
        if now - self.win_t >= every {
            self.print(now, sim, renderer);
        }
    }

    fn print(&mut self, now: f64, sim: &Sim, renderer: &str) {
        let secs = ((now - self.win_t) / 1000.0).max(f64::MIN_POSITIVE);
        eprintln!(
            "stats draws_s={:.1} wakes_s={:.1} pause={} {} gl=\"{renderer}\"",
            self.win_draws as f64 / secs,
            self.win_wakes as f64 / secs,
            self.paused.unwrap_or("none"),
            stats_tail(sim),
        );
        self.win_t = now;
        self.win_draws = 0;
        self.win_wakes = 0;
    }

    /// The last stats line of the run, and the totals.
    fn finish(&mut self, now: f64, sim: &Sim, renderer: &str) -> Totals {
        if self.stats_ms.is_some() {
            self.print(now, sim, renderer);
        }
        Totals { draws: self.draws, wakes: self.wakes, secs: now / 1000.0 }
    }
}

/// The stats fields after `pause=`: the sim's level, look, grid and model.
pub fn stats_tail(sim: &Sim) -> String {
    let (l, e) = sim.grid();
    let level = match sim.level() {
        Level::Exact => "exact",
        Level::Approx => "approx",
        Level::Synthetic => "synthetic",
    };
    let look = match sim.look() {
        Look::Experts => "experts",
        Look::Dense => "dense",
    };
    format!("level={level} look={look} grid={l}x{e} model=\"{}\"", escape(sim.model()))
}

/// Escapes a free-text value for a quoted stats field: quotes, backslashes and control characters.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Runs until `opts.until` or a SIGTERM/SIGINT, then returns the totals.
pub fn run<O: Output, P: Paint>(out: &mut O, sim: &mut Sim, paint: &mut P, opts: &Opts) -> Result<Totals, String> {
    let mut stop = Stop::new()?;
    let mut core = Core::new(opts);
    let start = Instant::now();
    let clock = || start.elapsed().as_secs_f64() * 1000.0;
    loop {
        let mut pump = out.pump()?;
        let now = clock();
        if stop.requested() || opts.until.is_some_and(|end| now >= end * 1000.0) {
            break;
        }
        let events = out.source_events();
        if !events.is_empty() {
            pump.repaint = true;
        }
        for ev in events {
            sim.apply(ev, now);
        }
        core.wake(now, &pump, sim, out, paint)?;
        out.source_pause(core.is_paused());
        let now = clock();
        let mut timeout = min_timeout(core.timeout(now), out.next_check(Instant::now()).map(|s| s * 1000.0));
        if let Some(end) = opts.until {
            let left = (end * 1000.0 - now).max(0.0);
            timeout = Some(timeout.map_or(left, |t| t.min(left)));
        }
        wait(out.x_fd(), out.source_fd(), stop.fd(), timeout)?;
    }
    Ok(core.finish(clock(), sim, &out.renderer_name()))
}

/// The earlier of two waits in ms; None means no wait of that kind (the loop wakes on the other one alone).
pub fn min_timeout(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) | (None, x) => x,
    }
}

/// Blocks until the output's fd or the stop pipe is readable, or the timeout (ms, None = forever) passes.
fn wait(x: Option<RawFd>, src: Option<RawFd>, stop: RawFd, timeout: Option<f64>) -> Result<(), String> {
    let mut fds = Vec::with_capacity(3);
    for fd in [x, src].into_iter().flatten() {
        fds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    }
    fds.push(libc::pollfd { fd: stop, events: libc::POLLIN, revents: 0 });
    let ms = match timeout {
        None => -1,
        Some(t) => t.ceil().min(i32::MAX as f64) as i32,
    };
    // SAFETY: fds is a valid array of fds.len() pollfd entries for the duration of the call.
    let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
    if r < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != ErrorKind::Interrupted {
            return Err(format!("poll: {e}"));
        }
    }
    Ok(())
}

/// SIGTERM and SIGINT write into a nonblocking pipe that the loop polls, so a stop is a normal wake.
struct Stop {
    rx: UnixStream,
    ids: Vec<signal_hook::SigId>,
    hit: bool,
}

impl Stop {
    fn new() -> Result<Stop, String> {
        let (rx, tx) = UnixStream::pair().map_err(|e| format!("signal pipe: {e}"))?;
        rx.set_nonblocking(true).map_err(|e| format!("signal pipe: {e}"))?;
        tx.set_nonblocking(true).map_err(|e| format!("signal pipe: {e}"))?;
        let mut ids = Vec::with_capacity(2);
        for sig in [SIGTERM, SIGINT] {
            let w = tx.try_clone().map_err(|e| format!("signal pipe: {e}"))?;
            let id = pipe::register(sig, w).map_err(|e| format!("signal {sig}: {e}"))?;
            ids.push(id);
        }
        Ok(Stop { rx, ids, hit: false })
    }

    fn fd(&self) -> RawFd {
        self.rx.as_raw_fd()
    }

    /// True once a stop signal arrived; drains the pipe.
    fn requested(&mut self) -> bool {
        let mut buf = [0u8; 64];
        loop {
            match self.rx.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => self.hit = true,
            }
        }
        self.hit
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    const FPS: f64 = 30.0;

    /// The run tests share the process-wide signal handlers: one at a time.
    static RUN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// An output with no fd; the pump result is set by the test.
    struct FakeOut {
        pump: Pump,
        started: Arc<AtomicBool>,
        begins: u64,
    }

    impl FakeOut {
        fn new() -> FakeOut {
            FakeOut { pump: Pump::default(), started: Arc::new(AtomicBool::new(false)), begins: 0 }
        }
    }

    impl Output for FakeOut {
        fn x_fd(&self) -> Option<RawFd> {
            None
        }
        fn pump(&mut self) -> Result<Pump, String> {
            self.started.store(true, Ordering::SeqCst);
            Ok(self.pump)
        }
        fn begin(&mut self) -> Result<(), String> {
            self.begins += 1;
            Ok(())
        }
        fn present(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn size(&self) -> (u32, u32) {
            (800, 600)
        }
        fn renderer_name(&self) -> String {
            "fake".into()
        }
    }

    #[derive(Default)]
    struct FakePaint {
        paints: u64,
        resizes: u64,
    }

    impl Paint for FakePaint {
        fn resize(&mut self, _size: (u32, u32)) {
            self.resizes += 1;
        }
        fn paint(&mut self, _sim: &mut Sim, _now: f64) -> Result<(), String> {
            self.paints += 1;
            Ok(())
        }
    }

    #[test]
    fn wake_rule_takes_the_earlier_of_core_and_output() {
        // paused: only the output's own timer (the DPMS poll) wakes the loop
        assert_eq!(min_timeout(None, Some(2000.0)), Some(2000.0));
        // unpaused: the frame deadline or the watcher's 100 ms gap, whichever is first
        assert_eq!(min_timeout(Some(16.0), Some(100.0)), Some(16.0));
        assert_eq!(min_timeout(Some(16.0), None), Some(16.0));
        assert_eq!(min_timeout(None, None), None);
    }

    fn opts(stats: Option<f64>) -> Opts {
        Opts { fps: FPS, stats, until: None }
    }

    /// Drives the core on a virtual clock until `end_ms`, the output reporting `pump` at each wake. While paused
    /// the test wakes every 10 ms, as stray X events would.
    fn drive(core: &mut Core, sim: &mut Sim, out: &mut FakeOut, paint: &mut FakePaint, from: f64, end_ms: f64) {
        let mut now = from;
        while now < end_ms {
            let pump = out.pump.clone();
            let _ = core.wake(now, &pump, sim, out, paint);
            let step = match core.timeout(now) {
                Some(t) if t > 0.0 => t,
                Some(_) => 1.0,
                None => 10.0,
            };
            now += step;
        }
    }

    #[test]
    fn no_frame_wakes_while_paused() {
        let mut sim = Sim::new(7, 4, 32, true, FPS);
        let mut core = Core::new(&opts(None));
        let mut out = FakeOut::new();
        let mut paint = FakePaint::default();
        out.pump.paused = Some("locked");
        drive(&mut core, &mut sim, &mut out, &mut paint, 0.0, 10_000.0);
        assert_eq!((core.wakes, core.draws), (0, 0));
        assert_eq!((paint.paints, out.begins), (0, 0));
        assert_eq!(core.timeout(10_000.0), None);
    }

    #[test]
    fn resume_draws_from_the_next_frame() {
        let mut sim = Sim::new(7, 4, 32, true, FPS);
        let mut core = Core::new(&opts(None));
        let mut out = FakeOut::new();
        let mut paint = FakePaint::default();
        out.pump.paused = Some("dpmsoff");
        drive(&mut core, &mut sim, &mut out, &mut paint, 0.0, 2_000.0);
        out.pump.paused = None;
        drive(&mut core, &mut sim, &mut out, &mut paint, 2_000.0, 3_000.0);
        assert!((28..=32).contains(&core.wakes), "wakes {}", core.wakes);
    }

    #[test]
    fn busy_fire_wakes_once_per_frame() {
        let mut sim = Sim::new(7, 4, 32, true, FPS);
        let mut core = Core::new(&opts(None));
        let mut out = FakeOut::new();
        let mut paint = FakePaint::default();
        drive(&mut core, &mut sim, &mut out, &mut paint, 0.0, 10_000.0);
        assert!((295..=301).contains(&core.wakes), "wakes {}", core.wakes);
        assert!(core.draws >= 290, "draws {}", core.draws);
        assert_eq!(paint.paints, core.draws);
    }

    #[test]
    fn resting_fire_wakes_less_than_frames() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        let mut core = Core::new(&opts(None));
        let mut out = FakeOut::new();
        let mut paint = FakePaint::default();
        drive(&mut core, &mut sim, &mut out, &mut paint, 0.0, 10_000.0);
        assert!(core.wakes > 0 && core.wakes < 300, "wakes {}", core.wakes);
    }

    #[test]
    fn repaint_draws_a_resting_frame() {
        let mut sim = Sim::new(7, 4, 32, false, FPS);
        let mut core = Core::new(&opts(None));
        let mut out = FakeOut::new();
        let mut paint = FakePaint::default();
        // the first wake draws the initial base level; then the fire rests
        drive(&mut core, &mut sim, &mut out, &mut paint, 0.0, 100.0);
        let before = paint.paints;
        out.pump.repaint = true;
        drive(&mut core, &mut sim, &mut out, &mut paint, 100.0, 300.0);
        out.pump.repaint = false;
        assert!(paint.paints > before);
    }

    #[test]
    fn resize_reaches_the_painter() {
        let mut sim = Sim::new(7, 4, 32, true, FPS);
        let mut core = Core::new(&opts(None));
        let mut out = FakeOut::new();
        let mut paint = FakePaint::default();
        out.pump.resized = true;
        drive(&mut core, &mut sim, &mut out, &mut paint, 0.0, 100.0);
        out.pump.resized = false;
        assert!(paint.resizes >= 1);
    }

    #[test]
    fn run_stops_at_the_end_time() {
        let _lock = RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut sim = Sim::new(7, 4, 32, true, FPS);
        let mut out = FakeOut::new();
        let mut paint = FakePaint::default();
        let o = Opts { until: Some(0.5), ..opts(None) };
        let t = run(&mut out, &mut sim, &mut paint, &o).unwrap();
        assert!(t.secs >= 0.5 && t.secs < 1.0, "secs {}", t.secs);
        assert!((12..=16).contains(&t.wakes), "wakes {}", t.wakes);
    }

    #[test]
    fn run_stops_cleanly_on_sigterm() {
        let _lock = RUN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut sim = Sim::new(7, 4, 32, true, FPS);
        let mut out = FakeOut::new();
        let started = Arc::clone(&out.started);
        let mut paint = FakePaint::default();
        let sent = Arc::new(AtomicU64::new(0));
        let sent2 = Arc::clone(&sent);
        let killer = std::thread::spawn(move || {
            while !started.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            // SAFETY: raising a signal that signal-hook handles; the loop is running.
            unsafe { libc::raise(libc::SIGTERM) };
            sent2.store(1, Ordering::SeqCst);
        });
        let t = run(&mut out, &mut sim, &mut paint, &opts(None)).unwrap();
        killer.join().unwrap();
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        assert!(t.draws > 0 && t.secs < 5.0, "draws {} secs {}", t.draws, t.secs);
    }
}

#[cfg(test)]
mod stats_tests {
    use super::escape;

    #[test]
    fn model_names_are_escaped() {
        assert_eq!(escape("Qwen4 35B A3B"), "Qwen4 35B A3B");
        assert_eq!(escape("a\"b\\c"), "a\\\"b\\\\c");
        assert_eq!(escape("x\ny\u{7}"), "x\\u{a}y\\u{7}");
    }
}
