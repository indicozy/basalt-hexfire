// Blocking GET-only HTTP/1.1 client over TcpStream (plain http, Connection: close),
// with the push-style chunked decoder and SSE parser used by the live stream.
#![allow(dead_code)]

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

pub const BODY_MAX: usize = 2 << 20;
pub const LINE_MAX: usize = 2 << 20;
pub const EVENT_MAX: usize = 2 << 20;
const HEAD_MAX: usize = 2 << 20;
const SLICE: Duration = Duration::from_millis(100);
const SILENCE: Duration = Duration::from_secs(5);

/// Errors. Never carries the bearer key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpErr {
    BadInput(&'static str),
    Connect,
    Timeout,
    Closed,
    Protocol(&'static str),
    TooLarge,
    Dead,
    Io(String),
}

impl fmt::Display for HttpErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpErr::BadInput(m) => write!(f, "bad input: {m}"),
            HttpErr::Connect => write!(f, "connect failed"),
            HttpErr::Timeout => write!(f, "timed out"),
            HttpErr::Closed => write!(f, "connection closed early"),
            HttpErr::Protocol(m) => write!(f, "protocol error: {m}"),
            HttpErr::TooLarge => write!(f, "2 MB limit exceeded"),
            HttpErr::Dead => write!(f, "stream silent for 5 s"),
            HttpErr::Io(m) => write!(f, "io error: {m}"),
        }
    }
}

impl std::error::Error for HttpErr {}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

fn map_io(e: io::Error) -> HttpErr {
    if is_timeout(&e) {
        HttpErr::Timeout
    } else {
        HttpErr::Io(format!("{:?}", e.kind()))
    }
}

fn clean(s: &str, what: &'static str) -> Result<(), HttpErr> {
    if s.contains('\r') || s.contains('\n') {
        Err(HttpErr::BadInput(what))
    } else {
        Ok(())
    }
}

/// Accepts `http://host:port` (optional trailing slash) and returns `host:port`.
fn authority_of(base: &str) -> Result<&str, HttpErr> {
    clean(base, "CR or LF in base")?;
    let bad = HttpErr::BadInput("base must be http://host:port");
    let rest = base.strip_prefix("http://").ok_or(bad.clone())?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() || rest.contains('/') {
        return Err(bad);
    }
    Ok(rest)
}

fn request(authority: &str, path: &str, key: Option<&str>) -> Result<String, HttpErr> {
    clean(path, "CR or LF in path")?;
    if !path.starts_with('/') {
        return Err(HttpErr::BadInput("path must start with /"));
    }
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nAccept: */*\r\n"
    );
    if let Some(k) = key.filter(|k| !k.is_empty()) {
        clean(k, "CR or LF in key")?;
        req.push_str("Authorization: Bearer ");
        req.push_str(k);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    Ok(req)
}

fn connect(authority: &str, timeout: Duration) -> Result<TcpStream, HttpErr> {
    let addrs: Vec<SocketAddr> = authority
        .to_socket_addrs()
        .map_err(|_| HttpErr::Connect)?
        .collect();
    for a in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&a, timeout) {
            let _ = s.set_nodelay(true);
            return Ok(s);
        }
    }
    Err(HttpErr::Connect)
}

fn read_some(sock: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> Result<usize, HttpErr> {
    let left = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(HttpErr::Timeout)?;
    sock.set_read_timeout(Some(left)).map_err(map_io)?;
    loop {
        match sock.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(map_io(e)),
        }
    }
}

/// Moves bytes from `data` into `buf` up to and including the next LF. Returns the
/// line without its CRLF once complete; the line may not exceed LINE_MAX.
fn take_line(buf: &mut Vec<u8>, data: &mut &[u8]) -> Result<Option<Vec<u8>>, HttpErr> {
    let d: &[u8] = *data;
    let (take, done) = match d.iter().position(|&b| b == b'\n') {
        Some(i) => (i + 1, true),
        None => (d.len(), false),
    };
    buf.extend_from_slice(&d[..take]);
    *data = &d[take..];
    if buf.len() > LINE_MAX {
        return Err(HttpErr::TooLarge);
    }
    if !done {
        return Ok(None);
    }
    let mut line = std::mem::take(buf);
    line.pop();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(Some(line))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CState {
    Size,
    Data,
    DataEnd,
    Trailer,
    Done,
}

/// Push-style chunked transfer decoder. Feed raw bytes; decoded body goes to `out`.
pub struct Chunked {
    state: CState,
    line: Vec<u8>,
    left: u64,
}

impl Chunked {
    pub fn new() -> Self {
        Chunked {
            state: CState::Size,
            line: Vec::new(),
            left: 0,
        }
    }

    pub fn done(&self) -> bool {
        self.state == CState::Done
    }

    /// Returns true once the terminating chunk and its trailer are read.
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<bool, HttpErr> {
        let mut rest = data;
        while !rest.is_empty() {
            match self.state {
                CState::Done => break,
                CState::Data => {
                    let n = self.left.min(rest.len() as u64) as usize;
                    out.extend_from_slice(&rest[..n]);
                    rest = &rest[n..];
                    self.left -= n as u64;
                    if self.left == 0 {
                        self.state = CState::DataEnd;
                    }
                }
                CState::Size => {
                    if let Some(line) = take_line(&mut self.line, &mut rest)? {
                        self.left = parse_size(&line)?;
                        self.state = if self.left == 0 {
                            CState::Trailer
                        } else {
                            CState::Data
                        };
                    }
                }
                CState::DataEnd => {
                    if let Some(line) = take_line(&mut self.line, &mut rest)? {
                        if !line.is_empty() {
                            return Err(HttpErr::Protocol("bad chunk terminator"));
                        }
                        self.state = CState::Size;
                    }
                }
                CState::Trailer => {
                    if let Some(line) = take_line(&mut self.line, &mut rest)? {
                        if line.is_empty() {
                            self.state = CState::Done;
                        }
                    }
                }
            }
        }
        Ok(self.done())
    }
}

fn parse_size(line: &[u8]) -> Result<u64, HttpErr> {
    let bad = HttpErr::Protocol("bad chunk size");
    let text = std::str::from_utf8(line).map_err(|_| bad.clone())?;
    let hex = text.split(';').next().unwrap_or("").trim();
    if hex.is_empty() || hex.len() > 16 {
        return Err(bad);
    }
    u64::from_str_radix(hex, 16).map_err(|_| bad)
}

enum Framing {
    Length(u64),
    Chunked(Chunked),
    Until,
}

impl Framing {
    /// Pushes raw body bytes into `out`; returns true when the body is complete.
    fn push(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<bool, HttpErr> {
        match self {
            Framing::Length(left) => {
                let n = (*left).min(data.len() as u64) as usize;
                out.extend_from_slice(&data[..n]);
                *left -= n as u64;
                Ok(*left == 0)
            }
            Framing::Chunked(c) => c.feed(data, out),
            Framing::Until => {
                out.extend_from_slice(data);
                Ok(false)
            }
        }
    }
}

struct Head {
    status: u16,
    framing: Framing,
    leftover: Vec<u8>,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn read_head(sock: &mut TcpStream, deadline: Instant) -> Result<Head, HttpErr> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            let leftover = buf.split_off(pos + 4);
            buf.truncate(pos);
            return parse_head(&buf, leftover);
        }
        if buf.len() > HEAD_MAX {
            return Err(HttpErr::TooLarge);
        }
        let n = read_some(sock, &mut chunk, deadline)?;
        if n == 0 {
            return Err(HttpErr::Closed);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn parse_head(head: &[u8], leftover: Vec<u8>) -> Result<Head, HttpErr> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let bad = HttpErr::Protocol("bad status line");
    if !status_line.starts_with("HTTP/1.") {
        return Err(bad);
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or(bad)?;
    let mut length: Option<u64> = None;
    let mut chunked = false;
    for line in lines {
        let (name, value) = match line.split_once(':') {
            Some(pair) => pair,
            None => continue,
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "content-length" {
            let n = value
                .parse::<u64>()
                .map_err(|_| HttpErr::Protocol("bad content-length"))?;
            length = Some(n);
        } else if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        }
    }
    let framing = if chunked {
        Framing::Chunked(Chunked::new())
    } else if let Some(n) = length {
        if n > BODY_MAX as u64 {
            return Err(HttpErr::TooLarge);
        }
        Framing::Length(n)
    } else {
        Framing::Until
    };
    Ok(Head {
        status,
        framing,
        leftover,
    })
}

/// Blocking GET. Returns (status, body). Body is capped at 2 MB.
pub fn get(
    base: &str,
    path: &str,
    key: Option<&str>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), HttpErr> {
    let deadline = Instant::now() + timeout;
    let authority = authority_of(base)?;
    let req = request(authority, path, key)?;
    let mut sock = connect(authority, timeout)?;
    sock.set_write_timeout(Some(timeout)).map_err(map_io)?;
    sock.write_all(req.as_bytes()).map_err(map_io)?;
    let head = read_head(&mut sock, deadline)?;
    let mut framing = head.framing;
    let mut out = Vec::new();
    let mut done = framing.push(&head.leftover, &mut out)?;
    let mut chunk = vec![0u8; 16384];
    while !done {
        if out.len() > BODY_MAX {
            return Err(HttpErr::TooLarge);
        }
        let n = read_some(&mut sock, &mut chunk, deadline)?;
        if n == 0 {
            if matches!(framing, Framing::Until) {
                break;
            }
            return Err(HttpErr::Closed);
        }
        done = framing.push(&chunk[..n], &mut out)?;
    }
    if out.len() > BODY_MAX {
        return Err(HttpErr::TooLarge);
    }
    Ok((head.status, out))
}

/// One step of a stream read.
#[derive(Debug, PartialEq, Eq)]
pub enum Poll {
    /// Decoded body bytes (may be empty).
    Bytes(Vec<u8>),
    /// Nothing arrived within the ~100 ms slice.
    Idle,
    /// Body finished cleanly.
    Ended,
}

/// An open streaming GET. Poll it in slices; dead after 5 s without bytes.
pub struct Stream {
    sock: TcpStream,
    framing: Framing,
    pending: Vec<u8>,
    finished: bool,
    last: Instant,
}

impl Stream {
    pub fn poll(&mut self) -> Result<Poll, HttpErr> {
        if !self.pending.is_empty() {
            return Ok(Poll::Bytes(std::mem::take(&mut self.pending)));
        }
        if self.finished {
            return Ok(Poll::Ended);
        }
        self.sock.set_read_timeout(Some(SLICE)).map_err(map_io)?;
        let mut buf = [0u8; 16384];
        match self.sock.read(&mut buf) {
            Ok(0) => {
                if matches!(self.framing, Framing::Until) {
                    self.finished = true;
                    return Ok(Poll::Ended);
                }
                Err(HttpErr::Closed)
            }
            Ok(n) => {
                self.last = Instant::now();
                let mut out = Vec::new();
                self.finished = self.framing.push(&buf[..n], &mut out)?;
                Ok(Poll::Bytes(out))
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(Poll::Idle),
            Err(e) if is_timeout(&e) => {
                if self.last.elapsed() >= SILENCE {
                    Err(HttpErr::Dead)
                } else {
                    Ok(Poll::Idle)
                }
            }
            Err(e) => Err(map_io(e)),
        }
    }
}

/// Opens a streaming GET; returns the status and the reader. The caller decides what a non-200 means.
pub fn open_stream(
    base: &str,
    path: &str,
    key: Option<&str>,
    timeout: Duration,
) -> Result<(u16, Stream), HttpErr> {
    let deadline = Instant::now() + timeout;
    let authority = authority_of(base)?;
    let req = request(authority, path, key)?;
    let mut sock = connect(authority, timeout)?;
    sock.set_write_timeout(Some(timeout)).map_err(map_io)?;
    sock.write_all(req.as_bytes()).map_err(map_io)?;
    let head = read_head(&mut sock, deadline)?;
    let mut framing = head.framing;
    let mut pending = Vec::new();
    let finished = framing.push(&head.leftover, &mut pending)?;
    let stream = Stream {
        sock,
        framing,
        pending,
        finished,
        last: Instant::now(),
    };
    Ok((head.status, stream))
}

/// One SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

/// Push-style SSE parser. Lines are decoded only once complete, so a multi-byte
/// character may be split across feeds.
pub struct Sse {
    line: Vec<u8>,
    event: String,
    data: String,
    has_data: bool,
}

impl Sse {
    pub fn new() -> Self {
        Sse {
            line: Vec::new(),
            event: String::new(),
            data: String::new(),
            has_data: false,
        }
    }

    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<SseEvent>, HttpErr> {
        let mut rest = data;
        let mut events = Vec::new();
        while !rest.is_empty() {
            if let Some(line) = take_line(&mut self.line, &mut rest)? {
                let text = String::from_utf8_lossy(&line).into_owned();
                self.line_in(&text, &mut events)?;
            }
        }
        Ok(events)
    }

    fn line_in(&mut self, line: &str, events: &mut Vec<SseEvent>) -> Result<(), HttpErr> {
        if line.is_empty() {
            if self.has_data {
                let mut data = std::mem::take(&mut self.data);
                data.pop();
                let event = if self.event.is_empty() {
                    "message".to_string()
                } else {
                    std::mem::take(&mut self.event)
                };
                events.push(SseEvent { event, data });
            }
            self.event.clear();
            self.data.clear();
            self.has_data = false;
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = value.to_string(),
            "data" => {
                if self.data.len() + value.len() + 1 > EVENT_MAX {
                    return Err(HttpErr::TooLarge);
                }
                self.data.push_str(value);
                self.data.push('\n');
                self.has_data = true;
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    const T: Duration = Duration::from_secs(10);

    /// Serves one connection: reads the request head, sends each part, then
    /// waits `hold` before closing. Returns the base URL and the request text.
    fn serve_hold(parts: Vec<Vec<u8>>, hold: Duration) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 1024];
            while find(&req, b"\r\n\r\n").is_none() {
                let n = s.read(&mut b).unwrap_or(0);
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&b[..n]);
            }
            let _ = tx.send(String::from_utf8_lossy(&req).into_owned());
            for p in parts {
                if s.write_all(&p).is_err() {
                    return;
                }
            }
            thread::sleep(hold);
        });
        (base, rx)
    }

    fn serve(parts: Vec<Vec<u8>>) -> (String, mpsc::Receiver<String>) {
        serve_hold(parts, Duration::ZERO)
    }

    fn chunk(data: &[u8]) -> Vec<u8> {
        let mut v = format!("{:x}\r\n", data.len()).into_bytes();
        v.extend_from_slice(data);
        v.extend_from_slice(b"\r\n");
        v
    }

    #[test]
    fn get_content_length_sends_bearer() {
        let (base, rx) = serve(vec![b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec()]);
        let (st, body) = get(&base, "/health", Some("sekret"), T).unwrap();
        assert_eq!(st, 200);
        assert_eq!(body, b"hello");
        let req = rx.recv().unwrap();
        assert!(req.starts_with("GET /health HTTP/1.1\r\n"));
        assert!(req.contains("Authorization: Bearer sekret\r\n"));
        assert!(req.contains("Connection: close\r\n"));
    }

    #[test]
    fn get_chunked_body() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nX-Trailer: 1\r\n\r\n".to_vec();
        let (base, _rx) = serve(vec![wire]);
        let (st, body) = get(&base, "/x", None, T).unwrap();
        assert_eq!(st, 200);
        assert_eq!(body, b"hello world");
    }

    #[test]
    fn get_until_close_body() {
        let (base, _rx) = serve(vec![b"HTTP/1.0 200 OK\r\n\r\nabc".to_vec()]);
        assert_eq!(get(&base, "/x", None, T).unwrap(), (200, b"abc".to_vec()));
    }

    #[test]
    fn get_short_content_length_is_closed() {
        let (base, _rx) = serve(vec![b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc".to_vec()]);
        assert_eq!(get(&base, "/x", None, T).unwrap_err(), HttpErr::Closed);
    }

    #[test]
    fn get_body_over_limit_is_too_large() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 3145728\r\n\r\n".to_vec();
        let (base, _rx) = serve(vec![head]);
        assert_eq!(get(&base, "/x", None, T).unwrap_err(), HttpErr::TooLarge);

        let mut until = b"HTTP/1.0 200 OK\r\n\r\n".to_vec();
        until.extend(vec![b'a'; 3 << 20]);
        let (base, _rx) = serve(vec![until]);
        assert_eq!(get(&base, "/x", None, T).unwrap_err(), HttpErr::TooLarge);

        let mut ch = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        ch.extend(chunk(&vec![b'b'; 3 << 20]));
        let (base, _rx) = serve(vec![ch]);
        assert_eq!(get(&base, "/x", None, T).unwrap_err(), HttpErr::TooLarge);
    }

    #[test]
    fn rejects_crlf_in_path_and_key() {
        let base = "http://127.0.0.1:9";
        assert!(matches!(get(base, "/a\r\nX: y", None, T), Err(HttpErr::BadInput(_))));
        assert!(matches!(get(base, "/a", Some("k\nz"), T), Err(HttpErr::BadInput(_))));
        assert!(matches!(get("https://x", "/a", None, T), Err(HttpErr::BadInput(_))));
    }

    #[test]
    fn connect_error_does_not_show_key() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let err = get(&base, "/health", Some("hunter2-key"), Duration::from_secs(2)).unwrap_err();
        assert!(!format!("{err} {err:?}").contains("hunter2-key"));
    }

    #[test]
    fn chunked_decoder_one_byte_at_a_time() {
        let wire = b"4\r\nWiki\r\n5;a=b\r\npedia\r\n0\r\nT: 1\r\n\r\n";
        let mut d = Chunked::new();
        let mut out = Vec::new();
        for (i, b) in wire.iter().enumerate() {
            let done = d.feed(std::slice::from_ref(b), &mut out).unwrap();
            assert_eq!(done, i == wire.len() - 1);
        }
        assert_eq!(out, b"Wikipedia");
    }

    #[test]
    fn chunked_decoder_errors() {
        let mut d = Chunked::new();
        let mut out = Vec::new();
        assert!(matches!(d.feed(b"zz\r\n", &mut out), Err(HttpErr::Protocol(_))));
        let mut d = Chunked::new();
        let long = vec![b'1'; LINE_MAX + 1];
        assert_eq!(d.feed(&long, &mut out).unwrap_err(), HttpErr::TooLarge);
    }

    #[test]
    fn sse_one_byte_at_a_time_with_split_utf8() {
        let wire = "event: grid\r\ndata: {\"name\":\"é\"}\r\n\r\n: keep-alive\n\nevent: hot\ndata: 3 4 5\n\ndata: a\ndata: b\n\n".as_bytes();
        let mut p = Sse::new();
        let mut evs = Vec::new();
        for b in wire {
            evs.extend(p.feed(std::slice::from_ref(b)).unwrap());
        }
        assert_eq!(
            evs,
            vec![
                SseEvent { event: "grid".into(), data: "{\"name\":\"é\"}".into() },
                SseEvent { event: "hot".into(), data: "3 4 5".into() },
                SseEvent { event: "message".into(), data: "a\nb".into() },
            ]
        );
    }

    #[test]
    fn sse_limits() {
        let mut p = Sse::new();
        let long = vec![b'x'; LINE_MAX + 1];
        assert_eq!(p.feed(&long).unwrap_err(), HttpErr::TooLarge);

        let mut p = Sse::new();
        let mut wire = Vec::new();
        for _ in 0..2200 {
            wire.extend_from_slice(b"data: ");
            wire.extend(vec![b'x'; 1000]);
            wire.push(b'\n');
        }
        assert_eq!(p.feed(&wire).unwrap_err(), HttpErr::TooLarge);
    }

    #[test]
    fn stream_yields_events_and_ends() {
        let (base, _rx) = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(),
            chunk(b"event: hot\ndata: 1 2 3\n\n"),
            chunk(b"event: hot\ndata: 4 5 6\n\n"),
            b"0\r\n\r\n".to_vec(),
        ]);
        let (st, mut s) = open_stream(&base, "/live", None, T).unwrap();
        assert_eq!(st, 200);
        let mut p = Sse::new();
        let mut evs = Vec::new();
        loop {
            match s.poll().unwrap() {
                Poll::Bytes(b) => evs.extend(p.feed(&b).unwrap()),
                Poll::Idle => {}
                Poll::Ended => break,
            }
        }
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[1].data, "4 5 6");
    }

    #[test]
    fn stream_status_is_returned_for_errors() {
        let (base, _rx) = serve(vec![b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n".to_vec()]);
        let (st, mut s) = open_stream(&base, "/live", None, T).unwrap();
        assert_eq!(st, 503);
        assert_eq!(s.poll().unwrap(), Poll::Ended);
    }

    #[test]
    fn stream_goes_dead_after_silence() {
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        let (base, _rx) = serve_hold(vec![head], Duration::from_secs(8));
        let (_, mut s) = open_stream(&base, "/live", None, T).unwrap();
        let started = Instant::now();
        loop {
            match s.poll() {
                Ok(Poll::Idle) | Ok(Poll::Bytes(_)) => {}
                Ok(Poll::Ended) => panic!("stream ended, expected silence"),
                Err(e) => {
                    assert_eq!(e, HttpErr::Dead);
                    break;
                }
            }
        }
        assert!(started.elapsed() >= SILENCE);
    }
}
