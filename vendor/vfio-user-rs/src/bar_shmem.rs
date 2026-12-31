// Copyright © 2026 Leandro VFIO contributors
// SPDX-License-Identifier: Apache-2.0

//! `VFIO_USER_REGION_READ` and `VFIO_USER_REGION_WRITE` of 1, 2, 4 or 8 bytes through
//! one request slot in shared memory instead of the socket.
//!
//! The server creates the slot, a page of a memfd sealed against resizing, and passes it
//! with its VERSION reply. The client owns the first line of the slot and the server the
//! second one; a request is a new sequence number in the client's line, and the server
//! answers by copying that number to its own line. Every other command, and every wider
//! access, stays on the socket. The client issues one command at a time, so the two
//! paths cannot overtake each other.
//!
//! Both sides spin for a bounded time and then sleep, so an idle connection costs
//! nothing:
//!
//! - The server spins for a [`Window`] after a request, says so in `asleep` when it stops
//!   and blocks in the socket receive. The client then sends a header-only kick message
//!   behind the request. There is one place to sleep, and a closed socket ends it.
//! - The client spins for up to [`CLIENT_SPIN`], says so in `asleep` and sleeps on the
//!   server's sequence number as a futex. It wakes at least every [`LIVENESS`] to look
//!   for a closed socket, and gives up after [`TIMEOUT`].
//!
//! Neither side can miss the other: each one publishes its own word before it reads the
//! other's, sequentially consistent.
//!
//! Spinning needs a CPU for each side. When all CPUs are busy, the scheduler wakes one
//! side on the CPU of the other, and whoever then spins there delays the other one. Two
//! rules keep the shared slot at least as fast as the socket in that case: the server
//! does not spin on the CPU that a sleeping client left ([`ServerSlot::reply`]), and the
//! client stops spinning for a sleeping server when that did not pay off ([`Backoff`]).

use std::fs::File;
use std::io::{self, Error, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How long the client spins for a reply before it sleeps: above the time a sleeping
/// server needs to wake up and answer, so one access costs at most one wake-up.
const CLIENT_SPIN: Duration = Duration::from_micros(50);
/// How long the client spins for a server that should be spinning too but does not take
/// the request, because it lost its CPU.
const CLIENT_SPIN_UNTAKEN: Duration = Duration::from_micros(10);
/// How often a sleeping client looks for a server that is gone.
const LIVENESS: Duration = Duration::from_millis(100);
/// When the client gives up on a server that is alive but does not answer.
const TIMEOUT: Duration = Duration::from_secs(30);
/// The first time a server spins for after a request. Accesses of one guest routine
/// follow each other faster than this.
const FIRST_WINDOW: Duration = Duration::from_micros(20);
/// Looks at the slot between two looks at the socket and the clock.
const SPINS: u32 = 128;

/// The size of the shared mapping. One page is the smallest unit.
const PAGE: usize = 4096;

/// Written by the client. Two lines apart from the server's, because the adjacent line
/// prefetcher fetches lines in pairs.
#[repr(C, align(128))]
struct ClientLine {
    /// The number of the last request.
    seq: AtomicU32,
    /// Nonzero: the client waits for a futex wake on the server's `seq`.
    asleep: AtomicU32,
    write: AtomicU32,
    region: AtomicU32,
    offset: AtomicU64,
    value: AtomicU64,
    len: AtomicU32,
    /// The CPU the client sent the request from.
    cpu: AtomicU32,
}

/// Written by the server.
#[repr(C, align(128))]
struct ServerLine {
    /// The number of the last request that was answered.
    seq: AtomicU32,
    /// The number of the last request the server has begun to serve.
    taken: AtomicU32,
    /// Nonzero: the server waits on the socket and needs a kick.
    asleep: AtomicU32,
    /// The errno of a failed access, 0 for success.
    error: AtomicU32,
    value: AtomicU64,
}

#[repr(C)]
struct Slot {
    client: ClientLine,
    server: ServerLine,
}

const _: () = assert!(size_of::<Slot>() <= PAGE);

/// The slot, mapped into this process.
struct Mapping(NonNull<Slot>);

// SAFETY: the mapping lives as long as the value, and all accesses to it are atomic.
unsafe impl Send for Mapping {}

impl Mapping {
    /// Map a slot. The file must not be able to shrink, because an access beyond its
    /// end would kill this process.
    fn new(file: &File) -> io::Result<Self> {
        if file.metadata()?.len() != PAGE as u64 {
            return Err(Error::new(ErrorKind::InvalidData, "slot size"));
        }
        // SAFETY: the call takes no pointer.
        let seals = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GET_SEALS) };
        if seals < 0 || seals & libc::F_SEAL_SHRINK == 0 {
            return Err(Error::new(ErrorKind::InvalidData, "slot can shrink"));
        }
        // SAFETY: a new shared mapping of a file of that size; the result is checked.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                PAGE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }
        Ok(Self(NonNull::new(ptr.cast()).unwrap()))
    }

    fn slot(&self) -> &Slot {
        // SAFETY: the mapping is page aligned, larger than `Slot` and lives as long as
        // `self`. `Slot` has only atomics, for which every bit pattern is valid.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this value owns the mapping of PAGE bytes.
        unsafe { libc::munmap(self.0.as_ptr().cast(), PAGE) };
    }
}

/// Sleep until `word` differs from `value`, a wake-up or `timeout`. The caller looks at
/// `word` again, so the reason does not matter.
fn futex_wait(word: &AtomicU32, value: u32, timeout: Duration) {
    let timeout = libc::timespec {
        tv_sec: timeout.as_secs() as libc::time_t,
        tv_nsec: timeout.subsec_nanos() as libc::c_long,
    };
    // SAFETY: `word` and `timeout` live until the call returns. The futex is not
    // private, because the other process wakes it.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            libc::FUTEX_WAIT,
            value,
            &raw const timeout,
        )
    };
}

fn futex_wake(word: &AtomicU32) {
    // SAFETY: `word` is mapped; the call only uses its address.
    unsafe { libc::syscall(libc::SYS_futex, word.as_ptr(), libc::FUTEX_WAKE, 1) };
}

/// The CPU of this thread. The C library reads it without a system call where it can.
fn current_cpu() -> u32 {
    // SAFETY: no arguments. An error is a number that no CPU has.
    unsafe { libc::sched_getcpu() as u32 }
}

/// Whether `stream` has a message, without taking it. A closed stream is an error.
fn readable(stream: &UnixStream) -> io::Result<bool> {
    let mut byte = 0u8;
    // SAFETY: `byte` is writable for one byte. MSG_PEEK leaves the message and its
    // descriptors to the regular receive.
    let n = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    match n {
        0 => Err(ErrorKind::UnexpectedEof.into()),
        1.. => Ok(true),
        _ => match Error::last_os_error() {
            e if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => Ok(false),
            e => Err(e),
        },
    }
}

/// One region access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Access {
    pub write: bool,
    pub region: u32,
    pub offset: u64,
    pub len: usize,
    /// The data of a write, little endian and zero extended.
    pub value: u64,
}

/// Whether an access of `len` bytes fits the slot.
pub(crate) fn fits(len: usize) -> bool {
    matches!(len, 1 | 2 | 4 | 8)
}

/// The client's side of the slot.
pub(crate) struct ClientSlot {
    map: Mapping,
    seq: u32,
    timeout: Duration,
    backoff: Backoff,
}

/// When the client spins for a server that it had to wake.
///
/// That saves the client a wake-up of its own, but only if the server finds another CPU.
/// If the server did not take the request while the client was spinning, the client goes
/// to sleep at once for the next requests, for twice as long after each further failure.
#[derive(Debug, Default)]
struct Backoff {
    failures: u32,
    successes: u32,
    until: Option<Instant>,
}

impl Backoff {
    const FIRST: Duration = Duration::from_millis(1);
    /// The longest backoff is `FIRST << MAX_SHIFT`, 128 ms.
    const MAX_SHIFT: u32 = 7;
    /// So many successes in a row halve the next backoff.
    const STREAK: u32 = 16;

    fn may_spin(&self, now: Instant) -> bool {
        self.until.is_none_or(|until| now >= until)
    }

    fn failed(&mut self, now: Instant) {
        self.until = Some(now + Self::FIRST * (1 << self.failures));
        self.failures = (self.failures + 1).min(Self::MAX_SHIFT);
        self.successes = 0;
    }

    fn succeeded(&mut self) {
        self.successes += 1;
        if self.successes == Self::STREAK {
            self.successes = 0;
            self.failures = self.failures.saturating_sub(1);
        }
    }
}

impl ClientSlot {
    pub fn new(file: &File) -> io::Result<Self> {
        let map = Mapping::new(file)?;
        let seq = map.slot().server.seq.load(Ordering::Acquire);
        Ok(Self {
            map,
            seq,
            timeout: TIMEOUT,
            backoff: Backoff::default(),
        })
    }

    /// Send `access` and wait for its answer: the value read, or the errno of the
    /// server. `kick` wakes a sleeping server. An error means that the server is gone,
    /// hangs or broke the protocol. The request may still have been carried out, so the
    /// caller must neither repeat it nor use the slot again.
    pub fn access(
        &mut self,
        stream: &UnixStream,
        access: Access,
        kick: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Result<u64, u32>> {
        let Slot { client, server } = self.map.slot();
        let previous = self.seq;
        self.seq = previous.wrapping_add(1);
        client.write.store(access.write.into(), Ordering::Relaxed);
        client.region.store(access.region, Ordering::Relaxed);
        client.offset.store(access.offset, Ordering::Relaxed);
        client.value.store(access.value, Ordering::Relaxed);
        client.len.store(access.len as u32, Ordering::Relaxed);
        client.cpu.store(current_cpu(), Ordering::Relaxed);
        client.seq.store(self.seq, Ordering::SeqCst);
        let kicked = server.asleep.load(Ordering::SeqCst) != 0;
        if kicked {
            kick()?;
        }
        if self.wait(stream, previous, kicked)? != self.seq {
            return Err(Error::new(ErrorKind::InvalidData, "reply out of sequence"));
        }
        let server = &self.map.slot().server;
        Ok(match server.error.load(Ordering::Relaxed) {
            0 => Ok(server.value.load(Ordering::Relaxed)),
            errno => Err(errno),
        })
    }

    /// The server's sequence number once it is no longer `previous`. `kicked`: the server
    /// was asleep.
    fn wait(&mut self, stream: &UnixStream, previous: u32, kicked: bool) -> io::Result<u32> {
        let Slot { client, server } = self.map.slot();
        let start = Instant::now();
        let mut spin = !kicked || self.backoff.may_spin(start);
        while spin {
            for _ in 0..SPINS {
                let seq = server.seq.load(Ordering::Acquire);
                if seq != previous {
                    if kicked {
                        self.backoff.succeeded();
                    }
                    return Ok(seq);
                }
                std::hint::spin_loop();
            }
            let taken = server.taken.load(Ordering::Relaxed) != previous;
            let limit = if taken || kicked {
                CLIENT_SPIN
            } else {
                CLIENT_SPIN_UNTAKEN
            };
            let now = Instant::now();
            spin = now - start < limit;
            if !spin && kicked && !taken {
                self.backoff.failed(now);
            }
        }
        client.asleep.store(1, Ordering::SeqCst);
        let result = loop {
            let seq = server.seq.load(Ordering::SeqCst);
            if seq != previous {
                break Ok(seq);
            }
            if start.elapsed() >= self.timeout {
                break Err(ErrorKind::TimedOut.into());
            }
            if let Err(e) = readable(stream) {
                break Err(e);
            }
            futex_wait(&server.seq, previous, LIVENESS.min(self.timeout));
        };
        client.asleep.store(0, Ordering::Relaxed);
        result
    }
}

/// How long the server spins for the next request before it sleeps.
///
/// The time moves between zero and a limit, like the halt polling of KVM: it doubles when
/// a request comes after the server fell asleep but within the limit, and halves when the
/// request comes later. So the requests of a burst are served awake, and rare ones cost no
/// CPU time.
#[derive(Debug)]
struct Window {
    current: Duration,
    limit: Duration,
}

impl Window {
    fn new(limit: Duration) -> Self {
        Self {
            current: Duration::ZERO,
            limit,
        }
    }

    /// A request came `idle` after the last one.
    fn request_after(&mut self, idle: Duration) {
        if idle > self.limit {
            self.current /= 2;
            if self.current < FIRST_WINDOW / 2 {
                self.current = Duration::ZERO;
            }
        } else if idle > self.current {
            self.current = (self.current * 2).max(FIRST_WINDOW).min(self.limit);
        }
    }
}

/// The server's side of the slot.
pub(crate) struct ServerSlot {
    map: Mapping,
    seq: u32,
    window: Window,
    /// When the server answered the last request.
    idle_since: Instant,
    /// Whether to spin for the next request at all.
    spin: bool,
}

impl ServerSlot {
    /// Create a slot and the descriptor for the client. The server spins for at most
    /// `limit` after a request.
    pub fn new(limit: Duration) -> io::Result<(Self, File)> {
        // SAFETY: the name is a C string.
        let fd = unsafe {
            libc::memfd_create(
                c"vfio-user-slot".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: the descriptor is new and has no other owner.
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(PAGE as u64)?;
        let seals = libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
        // SAFETY: the call takes no pointer.
        if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } < 0 {
            return Err(Error::last_os_error());
        }
        let slot = Self {
            map: Mapping::new(&file)?,
            seq: 0,
            window: Window::new(limit),
            idle_since: Instant::now(),
            spin: false,
        };
        Ok((slot, file))
    }

    fn pending(&self, order: Ordering) -> bool {
        self.map.slot().client.seq.load(order) != self.seq
    }

    /// Wait for a request, true, or until the caller is to receive from the socket,
    /// false. That receive may block; the client then sends a kick with its next
    /// request. The caller calls [`awake`](Self::awake) after it.
    pub fn wait(&mut self, stream: &UnixStream) -> bool {
        while self.spin && self.idle_since.elapsed() < self.window.current {
            for _ in 0..SPINS {
                if self.pending(Ordering::Acquire) {
                    return true;
                }
                std::hint::spin_loop();
            }
            // The receive also handles a closed socket.
            if readable(stream).unwrap_or(true) {
                return false;
            }
        }
        self.map.slot().server.asleep.store(1, Ordering::SeqCst);
        let pending = self.pending(Ordering::SeqCst);
        if pending {
            self.awake();
        }
        pending
    }

    /// The server is back from the socket and looks at the slot again.
    pub fn awake(&self) {
        self.map.slot().server.asleep.store(0, Ordering::Relaxed);
    }

    /// The pending request, which the caller must answer with [`reply`](Self::reply).
    pub fn request(&mut self) -> io::Result<Access> {
        let Slot { client, server } = self.map.slot();
        let len = client.len.load(Ordering::Relaxed) as usize;
        let write = client.write.load(Ordering::Relaxed);
        if client.seq.load(Ordering::Relaxed) != self.seq.wrapping_add(1) || !fits(len) || write > 1
        {
            return Err(Error::new(ErrorKind::InvalidData, "malformed request slot"));
        }
        server
            .taken
            .store(self.seq.wrapping_add(1), Ordering::Relaxed);
        self.window.request_after(self.idle_since.elapsed());
        Ok(Access {
            write: write == 1,
            region: client.region.load(Ordering::Relaxed),
            offset: client.offset.load(Ordering::Relaxed),
            len,
            value: if write == 1 {
                client.value.load(Ordering::Relaxed)
            } else {
                0
            },
        })
    }

    /// Answer the pending request with the value read or an errno.
    ///
    /// A client that has to be woken wants to continue on the CPU it slept on. If that is
    /// the CPU of this thread now, the server must not spin there.
    pub fn reply(&mut self, result: Result<u64, u32>) {
        let Slot { client, server } = self.map.slot();
        server
            .value
            .store(result.unwrap_or_default(), Ordering::Relaxed);
        server
            .error
            .store(result.err().unwrap_or_default(), Ordering::Relaxed);
        self.seq = self.seq.wrapping_add(1);
        server.seq.store(self.seq, Ordering::SeqCst);
        self.spin = true;
        if client.asleep.load(Ordering::SeqCst) != 0 {
            futex_wake(&server.seq);
            self.spin = client.cpu.load(Ordering::Relaxed) != current_cpu();
        }
        self.idle_since = Instant::now();
    }
}

impl Drop for ServerSlot {
    /// The session is over. Fail a request that is still open, and let the client use
    /// the closed socket for the next one instead of spinning for an answer.
    fn drop(&mut self) {
        self.map.slot().server.asleep.store(1, Ordering::SeqCst);
        if self.pending(Ordering::SeqCst) {
            self.reply(Err(libc::ECONNRESET as u32));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ: Access = Access {
        write: false,
        region: 0,
        offset: 0x10,
        len: 4,
        value: 0,
    };

    fn pair() -> (ClientSlot, ServerSlot, UnixStream, UnixStream) {
        let (server, file) = ServerSlot::new(Duration::ZERO).unwrap();
        let client = ClientSlot::new(&file).unwrap();
        let (near, far) = UnixStream::pair().unwrap();
        (client, server, near, far)
    }

    #[test]
    fn unusable_descriptors_are_refused() {
        assert!(ClientSlot::new(&File::open("/dev/null").unwrap()).is_err());
        // SAFETY: the name is a C string, and the new descriptor has no other owner.
        let file = unsafe { File::from_raw_fd(libc::memfd_create(c"unsealed".as_ptr(), 0)) };
        file.set_len(PAGE as u64).unwrap();
        assert!(ClientSlot::new(&file).is_err());
        let (_server, sealed) = ServerSlot::new(Duration::ZERO).unwrap();
        assert!(sealed.set_len(0).is_err());
        assert!(sealed.set_len(2 * PAGE as u64).is_err());
    }

    #[test]
    fn malformed_requests_are_refused() {
        let breaks: [fn(&ClientLine); 4] = [
            |c| c.seq.store(7, Ordering::Relaxed),
            |c| c.len.store(3, Ordering::Relaxed),
            |c| c.len.store(u32::MAX, Ordering::Relaxed),
            |c| c.write.store(2, Ordering::Relaxed),
        ];
        for break_request in breaks {
            let (_client, mut server, near, _far) = pair();
            let line = &server.map.slot().client;
            line.len.store(4, Ordering::Relaxed);
            line.seq.store(1, Ordering::Relaxed);
            break_request(line);
            assert!(server.wait(&near));
            assert!(server.request().is_err());
        }
    }

    #[test]
    fn a_reply_out_of_sequence_is_an_error() {
        let (mut client, server, near, _far) = pair();
        server.map.slot().server.seq.store(9, Ordering::Relaxed);
        let error = client.access(&near, READ, || Ok(())).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn a_hanging_server_times_out() {
        let (mut client, _server, near, _far) = pair();
        client.timeout = Duration::from_millis(20);
        let start = Instant::now();
        let error = client.access(&near, READ, || Ok(())).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn only_a_sleeping_server_is_kicked() {
        let (mut client, mut server, near, far) = pair();
        client.timeout = Duration::ZERO;
        client.access(&near, READ, || panic!("kick")).unwrap_err();
        assert!(server.wait(&far));
        assert_eq!(server.request().unwrap(), READ);
        server.reply(Ok(5));

        let (mut client, mut server, near, far) = pair();
        assert!(!server.wait(&far));
        let mut kicked = false;
        let result = client.access(&near, READ, || {
            kicked = true;
            server.awake();
            assert!(server.wait(&far));
            server.request()?;
            server.reply(Ok(5));
            Ok(())
        });
        assert_eq!(result.unwrap(), Ok(5));
        assert!(kicked);
    }

    #[test]
    fn a_socket_message_ends_the_wait() {
        use std::io::Write;
        let (_client, mut server, mut near, far) = pair();
        server.window.current = Duration::from_secs(60);
        server.spin = true;
        near.write_all(&[0]).unwrap();
        assert!(!server.wait(&far));
        drop(near);
        assert!(!server.wait(&far));
    }

    #[test]
    fn sequence_numbers_wrap() {
        let (mut client, mut server, near, far) = pair();
        client.seq = u32::MAX;
        server.seq = u32::MAX;
        let slot = client.map.slot();
        slot.server.seq.store(u32::MAX, Ordering::Relaxed);
        slot.server.asleep.store(1, Ordering::Relaxed);
        slot.client.seq.store(u32::MAX, Ordering::Relaxed);
        let result = client.access(&near, READ, || {
            assert!(server.wait(&far));
            server.request()?;
            server.reply(Err(libc::EIO as u32));
            Ok(())
        });
        assert_eq!(result.unwrap(), Err(libc::EIO as u32));
        assert_eq!(server.seq, 0);
    }

    #[test]
    fn the_window_follows_the_requests() {
        let us = Duration::from_micros;
        let mut window = Window::new(us(100));
        // Requests within the limit widen it, up to the limit.
        for expected in [20, 40, 80, 100, 100] {
            assert!(window.current < us(expected) || expected == 100);
            window.request_after(us(99));
            assert_eq!(window.current, us(expected));
        }
        // It already covers closer ones.
        window.request_after(us(20));
        assert_eq!(window.current, us(100));
        // Rare ones narrow it, down to nothing.
        for expected in [50_000, 25_000, 12_500, 0, 0] {
            window.request_after(us(1000));
            assert_eq!(window.current, Duration::from_nanos(expected));
        }
        let mut never = Window::new(Duration::ZERO);
        never.request_after(us(1));
        never.request_after(Duration::ZERO);
        assert_eq!(never.current, Duration::ZERO);
    }

    #[test]
    fn the_backoff_grows_with_failures_and_shrinks_with_successes() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut backoff = Backoff::default();
        assert!(backoff.may_spin(start));
        for expected in [1, 2, 4, 8, 16, 32, 64, 128, 128] {
            backoff.failed(start);
            assert!(!backoff.may_spin(start + ms(expected) - Duration::from_nanos(1)));
            assert!(backoff.may_spin(start + ms(expected)));
        }
        for _ in 0..2 * Backoff::STREAK {
            backoff.succeeded();
        }
        backoff.failed(start);
        assert!(!backoff.may_spin(start + ms(31)));
        assert!(backoff.may_spin(start + ms(32)));
    }

    #[test]
    fn a_kick_that_nobody_takes_starts_the_backoff() {
        let (mut client, mut server, near, far) = pair();
        client.timeout = Duration::ZERO;
        assert!(!server.wait(&far));
        client.access(&near, READ, || Ok(())).unwrap_err();
        assert_eq!(client.backoff.failures, 1);
        // A slow access is no reason, nor is a server that was awake.
        let (mut client, mut server, near, far) = pair();
        client.timeout = Duration::ZERO;
        assert!(!server.wait(&far));
        client
            .access(&near, READ, || {
                assert!(server.wait(&far));
                server.request().map(drop)
            })
            .unwrap_err();
        assert_eq!(client.backoff.failures, 0);
        let (mut client, _server, near, _far) = pair();
        client.timeout = Duration::ZERO;
        client.access(&near, READ, || Ok(())).unwrap_err();
        assert_eq!(client.backoff.failures, 0);
    }

    #[test]
    fn the_server_does_not_spin_on_the_cpu_of_a_sleeping_client() {
        for (asleep, same_cpu, spin) in [(0, true, true), (1, false, true), (1, true, false)] {
            // Pinned, so that the CPU does not change between the two looks at it.
            std::thread::spawn(move || {
                let cpu = current_cpu();
                // SAFETY: `set` is a valid CPU set of the given size.
                unsafe {
                    let mut set: libc::cpu_set_t = std::mem::zeroed();
                    libc::CPU_SET(cpu as usize, &mut set);
                    assert_eq!(libc::sched_setaffinity(0, size_of_val(&set), &set), 0);
                }
                let (_client, mut server, _near, _far) = pair();
                let line = &server.map.slot().client;
                line.asleep.store(asleep, Ordering::Relaxed);
                line.cpu
                    .store(if same_cpu { cpu } else { cpu + 1 }, Ordering::Relaxed);
                server.reply(Ok(0));
                assert_eq!(server.spin, spin);
            })
            .join()
            .unwrap();
        }
    }
}
