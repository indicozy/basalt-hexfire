// Worker tests against a TcpListener mock on 127.0.0.1:0. Every wait is a polling loop with a deadline.
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{Runner, Worker, LIVE_PATH, QUEUE_MAX};
use crate::net::http::Sse;
use crate::net::track::{parse_health, Intervals, Level, Look, SourceEvent, Tracker};
use crate::synth::Step;

const DEADLINE: Duration = Duration::from_secs(5);

struct Shared {
    routes: Mutex<HashMap<String, (u16, String)>>,
    stream: Mutex<Option<String>>,
    reqs: Mutex<Vec<String>>,
}

/// A tiny HTTP/1.1 server. `close` drops the listener (connection refused); `reopen` binds the same port again.
struct Mock {
    addr: SocketAddr,
    shared: Arc<Shared>,
    running: Option<Arc<AtomicBool>>,
    thread: Option<JoinHandle<()>>,
}

impl Mock {
    fn start() -> Mock {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let addr = l.local_addr().expect("mock addr");
        let shared = Arc::new(Shared {
            routes: Mutex::new(HashMap::new()),
            stream: Mutex::new(None),
            reqs: Mutex::new(Vec::new()),
        });
        let mut m = Mock { addr, shared, running: None, thread: None };
        m.serve(l);
        m
    }

    fn serve(&mut self, l: TcpListener) {
        l.set_nonblocking(true).expect("nonblocking");
        let run = Arc::new(AtomicBool::new(true));
        let (r, sh) = (Arc::clone(&run), Arc::clone(&self.shared));
        self.thread = Some(thread::spawn(move || {
            while r.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((sock, _)) => {
                        let (sh, r) = (Arc::clone(&sh), Arc::clone(&r));
                        thread::spawn(move || handle(sock, &sh, &r));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
                    Err(_) => break,
                }
            }
        }));
        self.running = Some(run);
    }

    fn close(&mut self) {
        if let Some(r) = self.running.take() {
            r.store(false, Ordering::SeqCst);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    fn reopen(&mut self) {
        let l = TcpListener::bind(self.addr).expect("rebind mock port");
        self.serve(l);
    }

    fn set_route(&self, path: &str, status: u16, body: &str) {
        self.shared.routes.lock().unwrap().insert(path.to_string(), (status, body.to_string()));
    }

    fn set_stream(&self, body: Option<&str>) {
        *self.shared.stream.lock().unwrap() = body.map(str::to_string);
    }

    fn requests(&self) -> Vec<String> {
        self.shared.reqs.lock().unwrap().clone()
    }

    fn clear(&self) {
        self.shared.reqs.lock().unwrap().clear();
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.close();
    }
}

fn handle(mut sock: TcpStream, sh: &Shared, run: &AtomicBool) {
    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 16 * 1024 {
        match sock.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let line = text.lines().next().unwrap_or("").to_string();
    sh.reqs.lock().unwrap().push(line.clone());
    let path = line.split(' ').nth(1).unwrap_or("").to_string();

    let stream = sh.stream.lock().unwrap().clone();
    if path == LIVE_PATH {
        if let Some(body) = stream {
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(format!("{head}{body}").as_bytes());
            let _ = sock.flush();
            // Hold the stream open until the client hangs up or the mock closes.
            let _ = sock.set_nonblocking(true);
            while run.load(Ordering::SeqCst) {
                match sock.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
            return;
        }
    }
    let (status, body) = sh.routes.lock().unwrap().get(&path).cloned().unwrap_or((404, String::new()));
    let resp = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes());
    let _ = sock.flush();
}

fn ivs() -> Intervals {
    Intervals {
        paused_health_ms: 30.0,
        absent_health_ms: 30.0,
        unauthorized_ms: 30.0,
        cold_health_ms: 30.0,
        approx_active_ms: 30.0,
        approx_idle_ms: 30.0,
        live_retry_ms: 30.0,
        busy_ms: 30.0,
        reconnect_ms: 30.0,
        request_floor_ms: 30.0,
    }
}

fn start(base: &str) -> Worker {
    Worker::start(base.to_string(), None, ivs(), Box::new(|| {}))
}

/// Accumulates everything the worker has handed out, so ordering can be checked.
#[derive(Default)]
struct Rec {
    all: Vec<SourceEvent>,
}

impl Rec {
    fn pump(&mut self, w: &Worker) {
        self.all.extend(w.events());
    }
}

fn wait_for(w: &Worker, rec: &mut Rec, what: &str, ok: impl Fn(&[SourceEvent]) -> bool) {
    let until = Instant::now() + DEADLINE;
    loop {
        rec.pump(w);
        if ok(&rec.all) {
            return;
        }
        assert!(Instant::now() < until, "timed out waiting for {what}; events so far: {:?}", rec.all);
        thread::sleep(Duration::from_millis(3));
    }
}

fn wait_reqs(m: &Mock, what: &str, ok: impl Fn(&[String]) -> bool) {
    let until = Instant::now() + DEADLINE;
    while !ok(&m.requests()) {
        assert!(Instant::now() < until, "timed out waiting for requests: {what}; seen {:?}", m.requests());
        thread::sleep(Duration::from_millis(3));
    }
}

/// Polls for `d` of wall time (a deadline loop, not a fixed sleep).
fn observe_for(d: Duration) {
    let until = Instant::now() + d;
    while Instant::now() < until {
        thread::sleep(Duration::from_millis(3));
    }
}

fn has_grid(evs: &[SourceEvent], pred: impl Fn(u32, u32, &Look, &Level, &str) -> bool) -> bool {
    evs.iter().any(|e| match e {
        SourceEvent::Grid { layers, experts, look, level, model } => pred(*layers, *experts, look, level, model),
        _ => false,
    })
}

fn approx_a_40x256(evs: &[SourceEvent]) -> bool {
    has_grid(evs, |l, e, look, lv, m| {
        l == 40 && e == 256 && matches!(look, Look::Experts) && matches!(lv, Level::Approx) && m == "A"
    })
}

fn metrics_a(total: u32) -> String {
    format!(
        r#"{{"engine":{{"model":"A","expert_total":{total}}},"experts_map":{{"total":{total},"kind":"experts","routed":[1.0,2.0],"recent":[1.0]}},"live":{{"state":"idle"}}}}"#
    )
}

/// A .basalt file with a layout of 24 layers x 128 experts (3072 experts).
fn fixture_b(dir: &PathBuf) -> PathBuf {
    std::fs::create_dir_all(dir).expect("fixture dir");
    let text = format!("# n_expert 128\n{}", "0\n".repeat(24));
    let mut bytes = vec![0u8; 192];
    bytes[0..8].copy_from_slice(b"BASALTMF");
    bytes[12..16].copy_from_slice(&1u32.to_le_bytes());
    let entry = 64;
    bytes[entry..entry + 14].copy_from_slice(b"experts.layout");
    bytes[entry + 64..entry + 72].copy_from_slice(&192u64.to_le_bytes());
    bytes[entry + 72..entry + 80].copy_from_slice(&(text.len() as u64).to_le_bytes());
    bytes[entry + 112] = 0;
    bytes.extend_from_slice(text.as_bytes());
    let path = dir.join("B.basalt");
    std::fs::write(&path, &bytes).expect("write fixture");
    path
}

fn temp_dir_unique(tag: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("hexfire-net-worker-{tag}-{}-{nanos}", std::process::id()))
}

#[test]
fn a_live_404_and_metrics_give_approx_40x256() {
    let m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":true}"#);
    m.set_route("/metrics", 200, &metrics_a(10240));
    let w = start(&m.base());
    let mut rec = Rec::default();
    wait_for(&w, &mut rec, "approx 40x256 for A", approx_a_40x256);
    // (g) every request is a plain GET without ?model=
    let reqs = m.requests();
    assert!(!reqs.is_empty());
    for line in &reqs {
        assert!(line.starts_with("GET /"), "not a GET: {line}");
        assert!(line.ends_with(" HTTP/1.1"), "bad request line: {line}");
        assert!(!line.contains("?model="), "model query sent: {line}");
    }
    assert!(reqs.iter().any(|l| l.starts_with(&format!("GET {LIVE_PATH} ")) ), "live stream never asked: {reqs:?}");
}

#[test]
fn b_swap_gives_approx_24x128_from_fixture() {
    let dir = temp_dir_unique("b");
    let file = fixture_b(&dir);
    let m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":true}"#);
    m.set_route("/metrics", 200, &metrics_a(10240));
    let w = start(&m.base());
    let mut rec = Rec::default();
    wait_for(&w, &mut rec, "approx 40x256 for A", approx_a_40x256);
    m.set_route("/health", 200, r#"{"model":"B","loaded":true}"#);
    m.set_route("/props", 200, &format!(r#"{{"model_path":"{}"}}"#, file.display()));
    m.set_route("/metrics", 200, &metrics_a(3072).replace("\"A\"", "\"B\""));
    wait_for(&w, &mut rec, "approx 24x128 for B", |evs| {
        has_grid(evs, |l, e, _, lv, mdl| l == 24 && e == 128 && matches!(lv, Level::Approx) && mdl == "B")
    });
    drop(w);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn c_weights_kind_is_dense_and_null_experts_map_is_not() {
    let m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":true}"#);
    m.set_route("/metrics", 200, r#"{"engine":{"model":"A"},"experts_map":{"kind":"weights","total":10240}}"#);
    let w = start(&m.base());
    let mut rec = Rec::default();
    wait_for(&w, &mut rec, "dense grid", |evs| has_grid(evs, |_, _, look, _, _| matches!(look, Look::Dense)));
    drop(w);

    m.set_route("/metrics", 200, r#"{"engine":{"model":"A","expert_total":10240},"experts_map":null}"#);
    m.clear();
    let w = start(&m.base());
    let mut rec = Rec::default();
    wait_reqs(&m, "metrics polled", |r| r.iter().filter(|l| l.starts_with("GET /metrics ")).count() >= 3);
    rec.pump(&w);
    assert!(!has_grid(&rec.all, |_, _, look, _, _| matches!(look, Look::Dense)), "dense grid from null map: {:?}", rec.all);
}

#[test]
fn d_stream_grid_and_hot_give_exact_and_steps() {
    let m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":true}"#);
    m.set_stream(Some(concat!(
        "event: grid\ndata: {\"supported\":true,\"grid\":{\"layers\":40,\"experts\":256}}\n\n",
        "event: hot\ndata: 40 256 2:5,2\n\n",
        "event: hot\ndata: 40 256 1\n\n",
    )));
    let w = start(&m.base());
    let mut rec = Rec::default();
    wait_for(&w, &mut rec, "exact 40x256", |evs| {
        has_grid(evs, |l, e, _, lv, _| l == 40 && e == 256 && matches!(lv, Level::Exact))
    });
    wait_for(&w, &mut rec, "two hot steps", |evs| {
        evs.iter().filter(|e| matches!(e, SourceEvent::Hot(_))).count() >= 2
    });
    let steps: Vec<&Step> = rec
        .all
        .iter()
        .filter_map(|e| match e {
            SourceEvent::Hot(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!((steps[0].idx.clone(), steps[0].count.clone()), (vec![1, 3], vec![5, 1]));
    assert_eq!((steps[1].idx.clone(), steps[1].count.clone()), (vec![0], vec![1]));
    assert_eq!((steps[0].layers, steps[0].experts), (40, 256));
}

#[test]
fn e_listener_closed_gives_one_gone_and_reopen_gives_grid_again() {
    let mut m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":true}"#);
    m.set_route("/metrics", 200, &metrics_a(10240));
    let w = start(&m.base());
    let mut rec = Rec::default();
    wait_for(&w, &mut rec, "approx 40x256 for A", approx_a_40x256);

    m.close();
    wait_for(&w, &mut rec, "gone", |evs| evs.iter().any(|e| matches!(e, SourceEvent::Gone)));
    observe_for(Duration::from_millis(300));
    rec.pump(&w);
    let gone_at = rec.all.iter().position(|e| matches!(e, SourceEvent::Gone)).unwrap();
    let gones = rec.all.iter().filter(|e| matches!(e, SourceEvent::Gone)).count();
    assert_eq!(gones, 1, "one Gone per transition: {:?}", rec.all);
    assert!(
        !rec.all[gone_at + 1..].iter().any(|e| matches!(e, SourceEvent::Grid { .. })),
        "a Grid after Gone undoes it: {:?}",
        rec.all
    );

    m.reopen();
    wait_for(&w, &mut rec, "grid again after reopen", |evs| {
        evs[gone_at + 1..].iter().any(|e| matches!(e, SourceEvent::Grid { .. }))
    });
}

#[test]
fn f_401_gives_gone() {
    let m = Mock::start();
    m.set_route("/health", 401, "");
    let w = start(&m.base());
    let mut rec = Rec::default();
    wait_for(&w, &mut rec, "gone on 401", |evs| evs.iter().any(|e| matches!(e, SourceEvent::Gone)));
}

#[test]
fn h_paused_asks_only_health() {
    let m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":true}"#);
    m.set_route("/metrics", 200, &metrics_a(10240));
    let w = start(&m.base());
    let mut rec = Rec::default();
    wait_for(&w, &mut rec, "approx 40x256 for A", approx_a_40x256);

    w.set_paused(true);
    m.clear();
    wait_reqs(&m, "a health request after the pause", |r| r.iter().any(|l| l == "GET /health HTTP/1.1"));
    m.clear();
    observe_for(Duration::from_millis(300));
    let reqs = m.requests();
    assert!(!reqs.is_empty(), "paused worker should still poll health");
    assert!(reqs.iter().all(|l| l == "GET /health HTTP/1.1"), "paused worker asked more than health: {reqs:?}");
    m.set_route("/health", 200, r#"{"model":"A","loaded":true}"#);
}

#[test]
fn i_drop_is_fast_without_and_with_open_stream() {
    let m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":false}"#);
    let w = start(&m.base());
    wait_reqs(&m, "some requests", |r| r.len() >= 2);
    let t = Instant::now();
    drop(w);
    assert!(t.elapsed() < Duration::from_secs(1), "drop took {:?}", t.elapsed());

    let mut m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":true}"#);
    m.set_stream(Some("event: grid\ndata: {\"supported\":true,\"grid\":{\"layers\":40,\"experts\":256}}\n\n"));
    let w = start(&m.base());
    let mut rec = Rec::default();
    wait_for(&w, &mut rec, "stream open with exact grid", |evs| {
        has_grid(evs, |_, _, _, lv, _| matches!(lv, Level::Exact))
    });
    let t = Instant::now();
    drop(w);
    assert!(t.elapsed() < Duration::from_secs(1), "drop with open stream took {:?}", t.elapsed());
    m.close();
}

#[test]
fn j_idle_server_is_not_spun_on() {
    let m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":false}"#);
    let w = start(&m.base());
    wait_reqs(&m, "first requests", |r| r.len() >= 2);
    m.clear();
    let t = Instant::now();
    observe_for(Duration::from_millis(600));
    let elapsed_ms = t.elapsed().as_secs_f64() * 1000.0;
    let n = m.requests().len() as f64;
    let windows = elapsed_ms / 30.0 + 1.0;
    assert!(n <= 3.0 * windows, "{n} requests in {elapsed_ms:.0} ms with 30 ms intervals");
    drop(w);
}

#[test]
fn k_bad_stream_grids_are_refused() {
    let mut m = Mock::start();
    m.set_route("/health", 200, r#"{"model":"A","loaded":true}"#);
    m.set_route("/metrics", 200, &metrics_a(10240));
    let grid = |l: u64, e: u64| {
        format!("event: grid\ndata: {{\"supported\":true,\"grid\":{{\"layers\":{l},\"experts\":{e}}}}}\n\n")
    };
    let exact = |evs: &[SourceEvent]| has_grid(evs, |_, _, _, lv, _| matches!(lv, Level::Exact));
    // A refused grid closes the stream and falls back to the approx level.
    for (l, e) in [(0, 0), (4_294_967_296, 1), (1024, 4096)] {
        m.set_stream(Some(&grid(l, e)));
        let w = start(&m.base());
        let mut rec = Rec::default();
        wait_for(&w, &mut rec, "approx after a bad grid", approx_a_40x256);
        assert!(!exact(&rec.all), "{l}x{e} was accepted: {:?}", rec.all);
    }
    m.set_stream(Some(&grid(40, 256)));
    let w = start(&m.base());
    wait_for(&w, &mut Rec::default(), "the valid grid", exact);
    drop(w);
    m.close();
}

#[test]
fn l_queue_is_bounded_and_keeps_newest() {
    let q = Arc::new(Mutex::new(VecDeque::new()));
    let tracker = Tracker::new(ivs(), Box::new(|_: &str, _: u32, _: &str| (40, 256)));
    let mut r = Runner {
        base: String::new(),
        local: false,
        key: None,
        tracker,
        t0: Instant::now(),
        queue: Arc::clone(&q),
        wake: Box::new(|| {}),
        stream: None,
        sse: Sse::new(),
        gone: false,
    };
    for i in 1..=10_000u32 {
        r.push(SourceEvent::Grid { layers: i, experts: 1, look: Look::Experts, level: Level::Exact, model: "A".into() });
    }
    {
        let g = q.lock().unwrap();
        assert!(g.len() <= QUEUE_MAX);
        assert!(matches!(g.back(), Some(SourceEvent::Grid { layers: 10_000, .. })), "newest grid is not last");
    }
    for i in 0..300u32 {
        r.push(SourceEvent::Hot(Step { layers: 1, experts: 1, idx: vec![i], count: vec![1] }));
    }
    let g = q.lock().unwrap();
    assert_eq!(g.len(), QUEUE_MAX);
    // The queued Grid stays in front; the 45 oldest Hot steps are the ones dropped.
    assert!(matches!(g.front(), Some(SourceEvent::Grid { .. })));
    assert!(matches!(g.get(1), Some(SourceEvent::Hot(s)) if s.idx == vec![45]), "oldest hot not dropped first");
}

#[test]
fn m_steer_replaces_steer_and_model_names_are_clipped() {
    let q = Arc::new(Mutex::new(VecDeque::new()));
    let tracker = Tracker::new(ivs(), Box::new(|_: &str, _: u32, _: &str| (40, 256)));
    let mut r = Runner {
        base: String::new(),
        local: false,
        key: None,
        tracker,
        t0: Instant::now(),
        queue: Arc::clone(&q),
        wake: Box::new(|| {}),
        stream: None,
        sse: Sse::new(),
        gone: false,
    };
    r.push(SourceEvent::Steer { cells: vec![], tok_s: 1.0, active: true });
    r.push(SourceEvent::Steer { cells: vec![], tok_s: 2.0, active: true });
    {
        let g = q.lock().unwrap();
        assert_eq!(g.len(), 1);
        assert!(matches!(g.back(), Some(SourceEvent::Steer { tok_s, .. }) if *tok_s == 2.0));
    }
    let long = format!(r#"{{"model":"a{}"}}"#, "é".repeat(200));
    let h = parse_health(long.as_bytes());
    let name = h.model.expect("model");
    assert_eq!(name.len(), 255, "cut at the last character boundary below 256 bytes");
}
