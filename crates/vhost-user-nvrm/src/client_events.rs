// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! RM events that wake a guest file: one reader for the host files behind them.
//!
//! nvidia_poll clears an event without data as it reports it (nv.c:2506-2510). The device's
//! own epoll is nested in the daemon's, and the daemon's wait already polls every ready file
//! (fs/eventpoll.c, __ep_eventpoll_poll). The device then found nothing, and libcuda's
//! blocking wait slept until its 100 ms timeout. Here one epoll_wait both consumes and
//! reports. The result goes through an eventfd, which stays readable until it is read.

use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex};

use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

/// Poll IDs count up from 1, so 0 is free for the stop request.
const STOP: u64 = 0;

/// One wake of a watched file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready {
    pub id: u64,
    /// The file hung up or failed. It will not fire again.
    pub gone: bool,
}

#[derive(Default)]
struct State {
    ready: Vec<Ready>,
    failure: Option<String>,
}

impl State {
    fn push(&mut self, wake: Ready) {
        if let Some(pending) = self.ready.iter_mut().find(|r| r.id == wake.id) {
            pending.gone |= wake.gone;
        } else {
            self.ready.push(wake);
        }
    }
}

pub struct ClientEvents {
    files: Arc<Epoll>,
    state: Arc<Mutex<State>>,
    notify: Arc<EventFd>,
    stop: EventFd,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ClientEvents {
    pub fn new() -> anyhow::Result<Self> {
        let files = Arc::new(Epoll::new()?);
        let state = Arc::new(Mutex::new(State::default()));
        let notify = Arc::new(EventFd::new(libc::EFD_NONBLOCK)?);
        let stop = EventFd::new(libc::EFD_NONBLOCK)?;
        files.ctl(
            ControlOperation::Add,
            stop.as_raw_fd(),
            EpollEvent::new(EventSet::IN, STOP),
        )?;
        let (f, s, n) = (files.clone(), state.clone(), notify.clone());
        let thread = std::thread::Builder::new()
            .name("nvrm-events".into())
            .spawn(move || {
                if let Err(e) = run(&f, &s, &n) {
                    s.lock().unwrap().failure = Some(e.to_string());
                    let _ = n.write(1);
                }
            })?;
        Ok(Self {
            files,
            state,
            notify,
            stop,
            thread: Some(thread),
        })
    }

    pub fn notify_fd(&self) -> RawFd {
        self.notify.as_raw_fd()
    }

    /// Watch a file. Edge-triggered: the guest drains the event data, so a file with data
    /// stays readable.
    pub fn watch(&self, id: u64, fd: RawFd) -> std::io::Result<()> {
        self.files.ctl(
            ControlOperation::Add,
            fd,
            EpollEvent::new(EventSet::IN | EventSet::EDGE_TRIGGERED, id),
        )
    }

    /// Forget a file. A wake already reported keeps its ID, which is never used again.
    pub fn forget(&self, id: u64, fd: RawFd) -> std::io::Result<()> {
        self.files.ctl(
            ControlOperation::Delete,
            fd,
            EpollEvent::new(EventSet::IN, id),
        )
    }

    pub fn take(&self) -> std::io::Result<Vec<Ready>> {
        let _ = self.notify.read();
        let mut state = self.state.lock().unwrap();
        match &state.failure {
            Some(e) => Err(std::io::Error::other(e.clone())),
            None => Ok(std::mem::take(&mut state.ready)),
        }
    }
}

impl Drop for ClientEvents {
    fn drop(&mut self) {
        let _ = self.stop.write(1);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(files: &Epoll, state: &Mutex<State>, notify: &EventFd) -> std::io::Result<()> {
    let mut events = [EpollEvent::default(); 64];
    loop {
        let n = match files.wait(-1, &mut events) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if events[..n].iter().any(|e| e.data() == STOP) {
            return Ok(());
        }
        {
            let mut state = state.lock().unwrap();
            for e in &events[..n] {
                state.push(Ready {
                    id: e.data(),
                    gone: e.events() & (EventSet::HANG_UP | EventSet::ERROR).bits() != 0,
                });
            }
        }
        notify.write(1)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notified(c: &ClientEvents, timeout_ms: i32) -> bool {
        let mut fd = libc::pollfd {
            fd: c.notify_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd for the duration of the call.
        unsafe { libc::poll(&mut fd, 1, timeout_ms) == 1 }
    }

    const fn ready(id: u64) -> Ready {
        Ready { id, gone: false }
    }

    #[test]
    fn pending_wakes_keep_first_arrival_order_and_any_hangup() {
        let mut state = State::default();
        state.push(ready(7));
        state.push(ready(2));
        let gone = Ready { id: 7, gone: true };
        state.push(gone);
        for _ in 0..1000 {
            state.push(ready(2));
            state.push(ready(7));
        }
        assert_eq!(state.ready, [gone, ready(2)]);
    }

    #[test]
    fn every_wake_is_reported_once_though_the_file_stays_readable() {
        let c = ClientEvents::new().unwrap();
        let file = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        c.watch(7, file.as_raw_fd()).unwrap();
        for _ in 0..3 {
            file.write(1).unwrap();
            assert!(notified(&c, 2000));
            assert_eq!(c.take().unwrap(), [ready(7)]);
            assert!(!notified(&c, 20), "no second report of one wake");
        }
    }

    /// The daemon polls the device's epoll before the device waits on it.
    #[test]
    fn a_look_from_outside_does_not_take_the_wake() {
        let c = ClientEvents::new().unwrap();
        let file = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        c.watch(1, file.as_raw_fd()).unwrap();
        file.write(1).unwrap();
        assert!(notified(&c, 2000) && notified(&c, 0));
        assert_eq!(c.take().unwrap(), [ready(1)]);
    }

    #[test]
    fn a_forgotten_file_is_silent_and_a_closed_peer_is_gone() {
        let c = ClientEvents::new().unwrap();
        let file = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        c.watch(1, file.as_raw_fd()).unwrap();
        c.forget(1, file.as_raw_fd()).unwrap();
        file.write(1).unwrap();
        assert!(!notified(&c, 20));

        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        c.watch(2, a.as_raw_fd()).unwrap();
        drop(b);
        assert!(notified(&c, 2000));
        assert_eq!(c.take().unwrap(), [Ready { id: 2, gone: true }]);
    }
}
