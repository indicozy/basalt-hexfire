// The wake pipe between the net worker and the event loop. The worker writes one byte when it has events;
// the loop polls the read end beside the output's events and, when it wakes, drains the pipe and takes the
// worker's events. The pause state goes the other way, forwarded only when it changes.
use std::io::{ErrorKind, Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

use crate::net::track::SourceEvent;
use crate::net::worker::Worker;

/// What the loop takes events from and forwards the pause state to.
pub trait Source {
    fn events(&self) -> Vec<SourceEvent>;
    fn set_paused(&self, paused: bool);
}

impl Source for Worker {
    fn events(&self) -> Vec<SourceEvent> {
        Worker::events(self)
    }
    fn set_paused(&self, paused: bool) {
        Worker::set_paused(self, paused)
    }
}

/// No source (`--server off`): no events, and the pause state goes nowhere.
impl<T: Source> Source for Option<T> {
    fn events(&self) -> Vec<SourceEvent> {
        self.as_ref().map_or_else(Vec::new, |s| s.events())
    }
    fn set_paused(&self, paused: bool) {
        if let Some(s) = self {
            s.set_paused(paused);
        }
    }
}

/// A non-blocking pipe: the read end for the loop, the write end for the waker. Both ends never block.
pub fn pipe() -> Result<(UnixStream, UnixStream), String> {
    let (rx, tx) = UnixStream::pair().map_err(|e| format!("wake pipe: {e}"))?;
    rx.set_nonblocking(true).map_err(|e| format!("wake pipe: {e}"))?;
    tx.set_nonblocking(true).map_err(|e| format!("wake pipe: {e}"))?;
    Ok((rx, tx))
}

/// The wake the worker calls: one byte into the pipe. A full pipe already holds a wake, so a failed write is fine.
pub fn waker(tx: UnixStream) -> Box<dyn Fn() + Send> {
    Box::new(move || {
        let _ = (&tx).write(&[1]);
    })
}

pub struct Link<S: Source> {
    rx: UnixStream,
    src: S,
    /// the pause state last forwarded; None before the first forward
    sent: Option<bool>,
}

impl<S: Source> Link<S> {
    pub fn new(rx: UnixStream, src: S) -> Link<S> {
        Link { rx, src, sent: None }
    }

    /// The fd the loop polls for wakes.
    pub fn fd(&self) -> RawFd {
        self.rx.as_raw_fd()
    }

    /// Drains the wake bytes and returns the source's waiting events. Never blocks.
    pub fn events(&mut self) -> Vec<SourceEvent> {
        let mut buf = [0u8; 64];
        loop {
            match self.rx.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        self.src.events()
    }

    /// Forwards the pause state to the source when it differs from the last one forwarded.
    pub fn set_paused(&mut self, paused: bool) {
        if self.sent != Some(paused) {
            self.src.set_paused(paused);
            self.sent = Some(paused);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::track::{Level, Look};
    use crate::sim::Sim;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        queue: RefCell<Vec<SourceEvent>>,
        pauses: RefCell<Vec<bool>>,
    }

    impl Source for Fake {
        fn events(&self) -> Vec<SourceEvent> {
            std::mem::take(&mut *self.queue.borrow_mut())
        }
        fn set_paused(&self, paused: bool) {
            self.pauses.borrow_mut().push(paused);
        }
    }

    fn grid_event(model: &str) -> SourceEvent {
        SourceEvent::Grid { layers: 40, experts: 256, look: Look::Experts, level: Level::Approx, model: model.into() }
    }

    #[test]
    fn events_reach_the_sim_through_the_wake_pipe() {
        let (rx, tx) = pipe().unwrap();
        let wake = waker(tx);
        let fake = Fake::default();
        fake.queue.borrow_mut().push(grid_event("Qwen4 35B A3B"));
        let mut link = Link::new(rx, fake);
        wake();
        let mut sim = Sim::new(7, 32, 224, false, 30.0);
        for ev in link.events() {
            sim.apply(ev, 0.0);
        }
        assert!(sim.heard());
        for k in 1..=30 {
            sim.advance(f64::from(k) * 1000.0 / 30.0);
        }
        assert_eq!(sim.grid(), (40, 256));
        assert_eq!(sim.model(), "Qwen4 35B A3B");
    }

    #[test]
    fn pause_is_forwarded_once_per_change() {
        let (rx, _tx) = pipe().unwrap();
        let mut link = Link::new(rx, Fake::default());
        for p in [false, false, true, true, false, false] {
            link.set_paused(p);
        }
        assert_eq!(*link.src.pauses.borrow(), vec![false, true, false]);
    }

    #[test]
    fn idle_server_writes_no_wakes() {
        let (rx, tx) = pipe().unwrap();
        let _wake = waker(tx);
        let mut link = Link::new(rx, Fake::default());
        assert!(link.events().is_empty());
        let mut buf = [0u8; 8];
        let err = link.rx.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
    }
}
