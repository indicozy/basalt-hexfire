// The worker thread: owns the pure Tracker, performs its GETs and reads the live stream.
// It sleeps until the next request is due, a command arrives, or stream bytes come in. It never spins.
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::http::{self, Poll, Sse, SseEvent, Stream};
use super::track::{parse_health, parse_metrics, Action, Get, Input, Intervals, Resolve, SourceEvent, Tracker};
use crate::dims;
use crate::feed::parse_hot;
use crate::synth::Step;

/// Events kept waiting for the picture. The oldest Hot steps go first.
const QUEUE_MAX: usize = 256;
/// The live stream path.
const LIVE_PATH: &str = "/api/experts/live";
/// Timeout for one GET or one stream open.
const REQ_TIMEOUT: Duration = Duration::from_millis(500);
/// Longest sleep while nothing is scheduled. Commands wake the thread at once.
const IDLE_WAIT: Duration = Duration::from_millis(250);

enum Cmd {
    Pause(bool),
    Stop,
}

/// Handle to the worker thread. Dropping it stops the thread and joins it.
pub struct Worker {
    queue: Arc<Mutex<VecDeque<SourceEvent>>>,
    cmd: Sender<Cmd>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn start(base: String, key: Option<String>, iv: Intervals, wake: Box<dyn Fn() + Send>) -> Worker {
        let (cmd, rx) = mpsc::channel();
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let q = Arc::clone(&queue);
        let s = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let resolve: Resolve = Box::new(|m: &str, t: u32, p: &str| {
                let (l, e) = dims::resolve(m, t, Path::new(p));
                if dims::grid_ok(l, e) { (l, e) } else { (40, 256) }
            });
            let runner = Runner {
                local: is_loopback(&base),
                base,
                key,
                tracker: Tracker::new(iv, resolve),
                t0: Instant::now(),
                queue: q,
                wake,
                stream: None,
                sse: Sse::new(),
                gone: false,
            };
            runner.run(rx, s);
        });
        Worker { queue, cmd, stop, thread: Some(thread) }
    }

    /// Drains the waiting events. Never blocks.
    pub fn events(&self) -> Vec<SourceEvent> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.drain(..).collect()
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.cmd.send(Cmd::Pause(paused));
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cmd.send(Cmd::Stop);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn log(msg: &str) {
    eprintln!("hexfire-net: {msg}");
}

fn pause_input(paused: bool) -> Input {
    if paused { Input::Paused } else { Input::Resumed }
}

fn props_path(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("model_path").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default()
}

/// True for the loopback hosts only: the local model file is read only for a server on this machine.
fn is_loopback(base: &str) -> bool {
    let Some(rest) = base.strip_prefix("http://") else { return false };
    let authority = rest.trim_end_matches('/');
    let host = match authority.strip_prefix('[') {
        Some(inner) => inner.split(']').next().unwrap_or(""),
        None => authority.rsplit_once(':').map_or(authority, |(h, _)| h),
    };
    host == "127.0.0.1" || host == "::1" || host.eq_ignore_ascii_case("localhost")
}

/// Grid sizes from the stream are converted with try_from and must pass `dims::grid_ok`.
/// Anything else is reported as an unsupported grid.
fn grid_input(data: &str) -> Option<Input> {
    let v: Value = serde_json::from_str(data).ok()?;
    let supported = v.get("supported").and_then(Value::as_bool).unwrap_or(false);
    let grid = v.get("grid");
    let dim = |k: &str| grid.and_then(|g| g.get(k)).and_then(Value::as_u64).and_then(|x| u32::try_from(x).ok());
    let (layers, experts) = (dim("layers").unwrap_or(0), dim("experts").unwrap_or(0));
    if supported && dims::grid_ok(layers, experts) {
        Some(Input::StreamGrid { supported, layers, experts })
    } else {
        Some(Input::StreamGrid { supported: false, layers: 0, experts: 0 })
    }
}

struct Runner {
    base: String,
    /// The server is on this machine, so its reported model path may be read.
    local: bool,
    key: Option<String>,
    tracker: Tracker,
    t0: Instant,
    queue: Arc<Mutex<VecDeque<SourceEvent>>>,
    wake: Box<dyn Fn() + Send>,
    stream: Option<Stream>,
    sse: Sse,
    /// True while the source is shown as gone, so the transition is logged and sent once.
    gone: bool,
}

impl Runner {
    fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64() * 1000.0
    }

    fn run(mut self, rx: Receiver<Cmd>, stop: Arc<AtomicBool>) {
        while !stop.load(Ordering::SeqCst) {
            loop {
                match rx.try_recv() {
                    Ok(Cmd::Pause(p)) => self.drive(pause_input(p)),
                    Ok(Cmd::Stop) | Err(TryRecvError::Disconnected) => return,
                    Err(TryRecvError::Empty) => break,
                }
            }
            if self.stream.is_some() {
                // Blocks for one ~100 ms slice inside the poll.
                self.read_stream();
                continue;
            }
            self.drive(Input::Tick);
            if self.stream.is_some() {
                continue;
            }
            let wait = match self.tracker.next_at() {
                Some(at) => Duration::from_secs_f64((at - self.now()).max(0.0) / 1000.0).min(IDLE_WAIT),
                None => IDLE_WAIT,
            };
            match rx.recv_timeout(wait) {
                Ok(Cmd::Pause(p)) => self.drive(pause_input(p)),
                Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Feeds one input to the tracker and carries out every action, including the GETs and the
    /// stream open that the tracker asks for, until none are left.
    fn drive(&mut self, input: Input) {
        let mut acts = self.step(input);
        while let Some(act) = acts.pop_front() {
            match act {
                Action::Get(g) => {
                    let input = self.get(g);
                    acts.extend(self.step(input));
                }
                Action::OpenStream => {
                    let input = self.open();
                    acts.extend(self.step(input));
                }
                Action::CloseStream => {
                    self.stream = None;
                    self.sse = Sse::new();
                }
                Action::Emit(ev) => self.push(ev),
                Action::Log(msg) => log(&msg),
            }
        }
    }

    fn step(&mut self, input: Input) -> VecDeque<Action> {
        let mut went_gone = false;
        match &input {
            Input::Unreachable | Input::Unauthorized => {
                if !self.gone {
                    self.gone = true;
                    log("source gone");
                    went_gone = true;
                }
            }
            Input::Health(_) | Input::Metrics(_) | Input::StreamGrid { .. } => self.gone = false,
            _ => {}
        }
        let now = self.now();
        let mut acts: VecDeque<Action> = self.tracker.on(input, now).into();
        // Gone goes after the tracker's own Synthetic grid of this step, so no Grid follows it and undoes it.
        if went_gone {
            acts.push_back(Action::Emit(SourceEvent::Gone));
        }
        acts
    }

    fn get(&self, g: Get) -> Input {
        let res = http::get(&self.base, g.path(), self.key.as_deref(), REQ_TIMEOUT);
        match (res, g) {
            (Ok((200, body)), Get::Health) => Input::Health(parse_health(&body)),
            (Ok((200, body)), Get::Metrics) => Input::Metrics(parse_metrics(&body)),
            (Ok((200, body)), Get::Props) => {
                let model_path = if self.local { props_path(&body) } else { String::new() };
                Input::Props { model_path }
            }
            (Ok((401, _)), _) => Input::Unauthorized,
            (Ok((503, _)), _) => Input::Unavailable503,
            // Without a model path the grid falls back to the table; the tracker still makes progress.
            (_, Get::Props) => Input::Props { model_path: String::new() },
            // The server answered with another status: it is there, just not ready (e.g. no such route).
            (Ok(_), _) => Input::Unavailable503,
            (Err(_), _) => Input::Unreachable,
        }
    }

    fn open(&mut self) -> Input {
        match http::open_stream(&self.base, LIVE_PATH, self.key.as_deref(), REQ_TIMEOUT) {
            Ok((200, s)) => {
                self.stream = Some(s);
                self.sse = Sse::new();
                Input::StreamOpened
            }
            Ok((code, _)) => Input::StreamRefused(code),
            Err(_) => Input::StreamEnded,
        }
    }

    fn read_stream(&mut self) {
        let polled = match self.stream.as_mut() {
            Some(s) => s.poll(),
            None => return,
        };
        match polled {
            Ok(Poll::Bytes(bytes)) => {
                if bytes.is_empty() {
                    return;
                }
                match self.sse.feed(&bytes) {
                    Ok(events) => {
                        for ev in events {
                            if self.stream.is_none() {
                                break;
                            }
                            self.event(ev);
                        }
                    }
                    Err(_) => self.end_stream(),
                }
            }
            Ok(Poll::Idle) => {}
            Ok(Poll::Ended) | Err(_) => self.end_stream(),
        }
    }

    fn end_stream(&mut self) {
        self.stream = None;
        self.sse = Sse::new();
        self.drive(Input::StreamEnded);
    }

    fn event(&mut self, ev: SseEvent) {
        match ev.event.as_str() {
            "grid" => {
                if let Some(input) = grid_input(&ev.data) {
                    self.drive(input);
                }
            }
            "hot" => {
                if let Some((layers, experts, idx, count)) = parse_hot(&ev.data).filter(|h| dims::grid_ok(h.0, h.1)) {
                    self.drive(Input::StreamHot(Step { layers, experts, idx, count }));
                }
            }
            _ => {}
        }
    }

    /// A new Grid replaces the queued Grids and clears the queued Hot and Steer events.
    /// A new Steer replaces the queued Steer. Over the limit, the oldest Hot goes first, then the oldest event.
    fn push(&mut self, ev: SourceEvent) {
        {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            match &ev {
                SourceEvent::Grid { .. } => q.retain(|e| !matches!(e, SourceEvent::Grid { .. } | SourceEvent::Hot(_) | SourceEvent::Steer { .. })),
                SourceEvent::Steer { .. } => q.retain(|e| !matches!(e, SourceEvent::Steer { .. })),
                _ => {}
            }
            q.push_back(ev);
            while q.len() > QUEUE_MAX {
                match q.iter().position(|e| matches!(e, SourceEvent::Hot(_))) {
                    Some(i) => {
                        q.remove(i);
                    }
                    None => {
                        q.pop_front();
                    }
                }
            }
        }
        (self.wake)();
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod worker_tests;
