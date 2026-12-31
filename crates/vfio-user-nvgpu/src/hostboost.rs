// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The host clock boost (llm/research/host-boost-2026-09-28.md).
//!
//! Natively every CUDA context sends `NV2080_CTRL_CMD_PERF_BOOST` {BOOST_TO_MAX | CUDA,
//! duration INFINITE}, and the card leaves its idle P-state. In a guest that request
//! reaches the device as `INTERNAL_PERF_BOOST_SET_2X` (0x20800a9a, cuda.rs), and the host
//! card ran the guest's work at P8 (video 540 MHz, memory 405 MHz, PCIe gen 1;
//! llm/runs/night-2026-09-28/README.md).
//!
//! What the device does:
//!
//! - With host execution it asks for the highest P-state from its start until its end. Every
//!   request is finite ([`DURATION_S`] seconds) and renewed every [`RENEW`], with a growing
//!   pause after a refusal. The end of the process stops the renewals; the last request runs
//!   out after at most three seconds, subject to the host driver's semantics.
//! - `PERF_BOOST` requests a P-state, not a frequency. Other host limits and dynamic
//!   frequency policy still apply; NV_OK is not proof of achieved clocks.
//! - The guest's own requests are acknowledged and not forwarded: CUDA would take the host's
//!   shared, reference-counted CUDA hint, and a clear would end the boost of the whole VM.
//! - The RM call runs on the `host-boost` thread, never under the device mutex.
//!
//! See llm/research/host-boost-vm-policy.md for the lifecycle contract.

use core::mem::{offset_of, size_of};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::ctrl::HostRm;
use crate::ver::common::{self as v, NV20_SUBDEVICE_0, NV_OK};

/// `NV2080_CTRL_CMD_PERF_BOOST` (615 ctrl2080perf.h:99, 610 :95). NON_PRIVILEGED: export
/// flags 0x10318 (615 g_subdevice_nvoc.c:11198, 610 :11032).
pub const CMD_PERF_BOOST: u32 = 0x2080_200A;

/// `NV2080_CTRL_PERF_BOOST_FLAGS_CMD_BOOST_TO_MAX` (615 ctrl2080perf.h:75-94, 610 :75-90).
pub const CMD_BOOST_TO_MAX: u32 = 0x2;
/// `NV2080_CTRL_PERF_BOOST_DURATION_MAX` and `_INFINITE`; durations are seconds
/// (615 ctrl2080perf.h:66-67, :96-97).
pub const DURATION_MAX: u32 = 3600;
pub const DURATION_INFINITE: u32 = 0xFFFF_FFFF;

/// The duration of every boost the device sends, in seconds.
pub const DURATION_S: u32 = 3;
/// Renewal cadence.
pub const RENEW: Duration = Duration::from_secs(1);
/// After a refusal: no call for this long, doubling per refusal up to [`BACKOFF_MAX`].
pub const BACKOFF_FIRST: Duration = Duration::from_secs(5);
pub const BACKOFF_MAX: Duration = Duration::from_secs(300);

// A boost outlives two renewal intervals: one late renewal (a busy host) never lets the
// finite hint expire in between; this is not a MHz guarantee.
const _: () = assert!(DURATION_S as u64 > 2 * RENEW.as_secs());
const _: () = assert!(DURATION_S < DURATION_MAX);

/// `NV2080_CTRL_PERF_BOOST_PARAMS` {NvU32 flags; NvU32 duration}: the same in 610
/// (ctrl2080perf.h:97-102) and 615 (:103-106). `nvrm-sys` does not bind ctrl2080perf.h.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PerfBoostParams {
    pub flags: u32,
    pub duration: u32,
}

pub const PARAMS_SIZE: usize = size_of::<PerfBoostParams>();

impl PerfBoostParams {
    pub fn bytes(self) -> [u8; PARAMS_SIZE] {
        let mut b = [0u8; PARAMS_SIZE];
        b[offset_of!(PerfBoostParams, flags)..][..4].copy_from_slice(&self.flags.to_le_bytes());
        b[offset_of!(PerfBoostParams, duration)..][..4]
            .copy_from_slice(&self.duration.to_le_bytes());
        b
    }
}

/// The one request the device sends.
const BOOST: PerfBoostParams = PerfBoostParams {
    flags: CMD_BOOST_TO_MAX,
    duration: DURATION_S,
};

// ---------------------------------------------------------------------------------
// The renewal logic, on the worker, with the time passed in.

/// What the worker counts; the exit summary prints it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counts {
    pub renewals: u64,
    pub refused: u64,
    pub first: Option<Instant>,
    pub calls: u64,
    pub call_ns_sum: u64,
    pub call_ns_max: u64,
}

impl Counts {
    /// "host boost: N renewals, K refused, first at T; ...".
    pub fn line(&self, epoch: Instant) -> String {
        let first = self.first.map_or("never".into(), |t| {
            format!("+{:.3} s", t.saturating_duration_since(epoch).as_secs_f64())
        });
        let mean = self.call_ns_sum.checked_div(self.calls).unwrap_or(0) / 1000;
        format!(
            "host boost: {} renewals, {} refused, first at {first}; RM call mean {mean} us, max {} us over {} call(s)\n",
            self.renewals,
            self.refused,
            self.call_ns_max / 1000,
            self.calls
        )
    }
}

/// The worker's next move.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    /// Send `PERF_BOOST` with these params now.
    Boost(PerfBoostParams),
    /// Look again after this long.
    Wait(Duration),
}

pub struct Renewer {
    epoch: Instant,
    /// The last renewal the host took.
    last: Option<Instant>,
    retry_at: Option<Instant>,
    backoff: Duration,
    pub counts: Counts,
}

impl Renewer {
    pub fn new(epoch: Instant) -> Self {
        Renewer {
            epoch,
            last: None,
            retry_at: None,
            backoff: BACKOFF_FIRST,
            counts: Counts::default(),
        }
    }

    /// A renewal is due when none was sent or the last is [`RENEW`] old.
    pub fn tick(&mut self, now: Instant) -> Tick {
        if let Some(t) = self.retry_at {
            if now < t {
                return Tick::Wait(t - now);
            }
            self.retry_at = None;
        }
        match self.last.map(|t| now.saturating_duration_since(t)) {
            Some(d) if d < RENEW => Tick::Wait(RENEW - d),
            _ => Tick::Boost(BOOST),
        }
    }

    /// The host's answer to the [`Tick::Boost`] issued at `now`; a line to log for the
    /// first renewal and the first refusal, nothing after.
    pub fn done(&mut self, now: Instant, status: u32, took: Duration, completed: Instant) -> Option<String> {
        let ns = took.as_nanos() as u64;
        self.counts.calls += 1;
        self.counts.call_ns_sum += ns;
        self.counts.call_ns_max = self.counts.call_ns_max.max(ns);
        let what = format!("PERF_BOOST {{flags {CMD_BOOST_TO_MAX:#x}, {DURATION_S} s}}");
        if status == NV_OK {
            self.last = Some(now);
            self.backoff = BACKOFF_FIRST;
            self.counts.renewals += 1;
            if self.counts.first.is_some() {
                return None;
            }
            self.counts.first = Some(now);
            return Some(format!(
                "host boost: first renewal at +{:.3} s: {what} NV_OK in {} us",
                now.saturating_duration_since(self.epoch).as_secs_f64(),
                ns / 1000
            ));
        }
        self.counts.refused += 1;
        // Use actual completion, including any scheduling delay before control().
        // A slow refused ioctl must not consume its own bounded retry pause.
        self.retry_at = Some(completed + self.backoff);
        let line = (self.counts.refused == 1).then(|| {
            format!(
                "host boost: {what} refused with status {status:#x}; no call for {} s, the pause doubling up to {} s; later refusals are only counted",
                self.backoff.as_secs(),
                BACKOFF_MAX.as_secs()
            )
        });
        self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
        line
    }
}

/// One worker step at `now`: decide, and issue the boost if due.
pub fn step(r: &mut Renewer, host: &mut dyn HostRm, now: Instant) -> (Tick, Option<String>) {
    let tick = r.tick(now);
    let mut line = None;
    if let Tick::Boost(p) = tick {
        let mut b = p.bytes();
        let t0 = Instant::now();
        let status = host.control(NV20_SUBDEVICE_0, CMD_PERF_BOOST, &mut b);
        let completed = Instant::now();
        line = r.done(now, status, completed.saturating_duration_since(t0), completed);
    }
    (tick, line)
}

// ---------------------------------------------------------------------------------
// The device's one booster.

#[derive(Clone)]
enum Report {
    Off(String),
    On { epoch: Instant, counts: Counts },
}

impl Report {
    fn line(&self) -> String {
        match self {
            Self::Off(why) => format!("host boost: off ({why})\n"),
            Self::On { epoch, counts } => format!(
                "host boost: continuous BOOST_TO_MAX; P-state hints only, no MHz guarantee; finite {DURATION_S} s lease\n{}",
                counts.line(*epoch)
            ),
        }
    }
}

static REPORT: Mutex<Option<Report>> = Mutex::new(None);

fn report() -> std::sync::MutexGuard<'static, Option<Report>> {
    REPORT.lock().unwrap_or_else(|p| p.into_inner())
}

/// The guest's `INTERNAL_PERF_BOOST_SET_2X` (cuda.rs): the note for the device log.
pub fn guest_request(params: &[u8]) -> String {
    let what = describe_guest(params);
    match &*report() {
        Some(Report::On { .. }) => format!("{what}: not forwarded; the host boost asks for BOOST_TO_MAX while the device runs ({DURATION_S} s per renewal)"),
        _ => format!("{what}: nothing boosted (host boost off: no host execution, or it failed to start)"),
    }
}

fn describe_guest(params: &[u8]) -> String {
    let flags = params.get(v::PERF_BOOST_2X_FLAGS).map_or(0, |&b| b as u32);
    let duration = params
        .get(v::PERF_BOOST_2X_DURATION..v::PERF_BOOST_2X_DURATION + 4)
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    let duration = match duration {
        Some(DURATION_INFINITE) => "infinite".to_string(),
        Some(d) => format!("{d} s"),
        None => "missing".to_string(),
    };
    format!("PERF_BOOST_SET_2X {{flags {flags:#x}, duration {duration}}}")
}

/// Start the worker with its own host RM client.
pub fn start() -> Result<(), String> {
    let host = crate::hostrm::HostRmClient::open().map_err(|e| format!("host RM client: {e:#}"))?;
    spawn(Box::new(host)).map_err(|e| format!("spawn the host-boost thread: {e}"))
}

/// Start the worker on `host`.
pub fn spawn(host: Box<dyn HostRm>) -> std::io::Result<()> {
    let epoch = Instant::now();
    *report() = Some(Report::On { epoch, counts: Counts::default() });
    std::thread::Builder::new()
        .name("host-boost".into())
        .spawn(move || run(host, epoch))
        .map(|_| ())
}

/// Record why the booster does not run, for the exit summary.
pub fn set_off(why: &str) {
    *report() = Some(Report::Off(why.to_string()));
}

fn run(mut host: Box<dyn HostRm>, epoch: Instant) {
    let mut r = Renewer::new(epoch);
    loop {
        let (tick, line) = step(&mut r, host.as_mut(), Instant::now());
        if let Some(l) = line {
            eprintln!("vfio-user-nvgpu: {l}");
        }
        match tick {
            Tick::Boost(_) => *report() = Some(Report::On { epoch, counts: r.counts }),
            Tick::Wait(d) => std::thread::sleep(d),
        }
    }
}

/// The exit summary line, `None` when the device never decided about a host boost.
pub fn summary() -> Option<String> {
    report().as_ref().map(Report::line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct FakeHost {
        calls: Vec<(u32, u32, Vec<u8>)>,
        answers: VecDeque<u32>,
    }

    impl HostRm for FakeHost {
        fn control(&mut self, class: u32, cmd: u32, p: &mut [u8]) -> u32 {
            self.calls.push((class, cmd, p.to_vec()));
            self.answers.pop_front().unwrap_or(NV_OK)
        }
    }

    /// One renewal per interval from the first step on, each on the host's subdevice with
    /// {BOOST_TO_MAX, 3 s}.
    #[test]
    fn it_renews_once_per_interval() {
        let t0 = Instant::now();
        let mut host = FakeHost::default();
        let mut r = Renewer::new(t0);
        let mut sent = Vec::new();
        for ms in (0..5000).step_by(10) {
            match step(&mut r, &mut host, t0 + Duration::from_millis(ms)).0 {
                Tick::Boost(_) => sent.push(ms),
                Tick::Wait(d) => assert_eq!(d, Duration::from_millis(1000 - ms % 1000)),
            }
        }
        assert_eq!(sent, [0, 1000, 2000, 3000, 4000]);
        assert_eq!(r.counts.renewals, 5);
        assert!(host.calls.iter().all(|c| *c == (NV20_SUBDEVICE_0, CMD_PERF_BOOST, vec![2, 0, 0, 0, 3, 0, 0, 0])));
    }

    /// A refusal is logged once and backs off 5 s, then 10 s; a success resets the pause.
    #[test]
    fn a_refusal_backs_off() {
        // Explicit fake elapsed time keeps deadlines independent of control() wall time.
        let t0 = Instant::now();
        let mut r = Renewer::new(t0);
        assert_eq!(r.tick(t0), Tick::Boost(BOOST));
        let line = r.done(t0, 0x56, Duration::from_secs(2), t0 + Duration::from_secs(2)).unwrap();
        assert!(line.contains("refused with status 0x56") && line.contains("5 s"), "{line}");
        assert_eq!(r.tick(t0 + Duration::from_secs(6)), Tick::Wait(Duration::from_secs(1)));
        let t = t0 + Duration::from_secs(7);
        assert_eq!(r.tick(t), Tick::Boost(BOOST));
        assert!(r.done(t, 0x56, Duration::ZERO, t).is_none());
        let t = t0 + Duration::from_secs(17);
        assert_eq!(r.tick(t), Tick::Boost(BOOST));
        let first = r.done(t, NV_OK, Duration::ZERO, t).unwrap();
        assert!(first.starts_with("host boost: first renewal at +17.000 s"), "{first}");
        let t = t0 + Duration::from_secs(18);
        assert_eq!(r.tick(t), Tick::Boost(BOOST));
        assert!(r.done(t, 0x56, Duration::ZERO, t).is_none());
        assert_eq!(r.tick(t0 + Duration::from_secs(22)), Tick::Wait(Duration::from_secs(1)));
        assert_eq!((r.counts.renewals, r.counts.refused, r.counts.calls), (1, 3, 4));
        let line = r.counts.line(t0);
        assert!(line.starts_with("host boost: 1 renewals, 3 refused, first at +17.000 s; RM call mean"), "{line}");
        assert!(Counts::default().line(t0).contains("first at never"));
    }

    /// The pause counts from the end of a slow refused call, and it has a longest value.
    #[test]
    fn a_slow_refusal_gets_its_full_pause_and_the_pause_is_capped() {
        let t0 = Instant::now();
        let mut r = Renewer::new(t0);
        assert_eq!(r.tick(t0), Tick::Boost(BOOST));
        r.done(t0, 0x56, Duration::from_secs(7), t0 + Duration::from_secs(9));
        assert_eq!(r.tick(t0 + Duration::from_secs(9)), Tick::Wait(BACKOFF_FIRST));
        let mut due = t0 + Duration::from_secs(14);
        for pause in [10, 20, 40, 80, 160, 300, 300] {
            assert_eq!(r.tick(due), Tick::Boost(BOOST));
            let completed = due + Duration::from_secs(2);
            r.done(due, 0x56, Duration::from_secs(2), completed);
            assert_eq!(r.tick(completed), Tick::Wait(Duration::from_secs(pause)));
            due = completed + Duration::from_secs(pause);
        }
        assert_eq!(r.tick(due), Tick::Boost(BOOST));
        r.done(due, NV_OK, Duration::ZERO, due);
        assert_eq!(r.backoff, BACKOFF_FIRST);
    }

    #[test]
    fn a_step_records_the_hosts_refusal() {
        let t0 = Instant::now();
        let mut r = Renewer::new(t0);
        let mut host = FakeHost { answers: [0x56].into(), ..Default::default() };
        let (tick, line) = step(&mut r, &mut host, t0);
        assert_eq!(tick, Tick::Boost(BOOST));
        assert!(line.unwrap().contains("refused with status 0x56"));
        assert_eq!((r.counts.calls, r.counts.refused, r.counts.renewals), (1, 1, 0));
        assert!(r.retry_at.is_some());
    }

    #[test]
    fn the_report_names_the_finite_pstate_contract() {
        let line = Report::On { epoch: Instant::now(), counts: Counts::default() }.line();
        assert!(line.contains("no MHz guarantee; finite 3 s lease") && line.contains("first at never"), "{line}");
        assert_eq!(Report::Off("startup refused".into()).line(), "host boost: off (startup refused)\n");
    }

    /// The guest's request by name; short params: the flags byte alone, or nothing.
    #[test]
    fn a_guest_request_is_named() {
        let mut g = vec![0u8; v::PERF_BOOST_2X_SIZE];
        g[v::PERF_BOOST_2X_FLAGS] = 0x12;
        g[v::PERF_BOOST_2X_DURATION..][..4].copy_from_slice(&DURATION_INFINITE.to_le_bytes());
        assert_eq!(describe_guest(&g), "PERF_BOOST_SET_2X {flags 0x12, duration infinite}");
        assert_eq!(describe_guest(&[2]), "PERF_BOOST_SET_2X {flags 0x2, duration missing}");
        assert_eq!(describe_guest(&[]), "PERF_BOOST_SET_2X {flags 0x0, duration missing}");
    }

    /// The host's `NV2080_CTRL_PERF_BOOST_PARAMS` (hand-laid: nvrm-sys binds no
    /// ctrl2080perf.h) and the guest's `NV2080_CTRL_INTERNAL_PERF_BOOST_SET_PARAMS_2X`
    /// from both bindings.
    #[test]
    fn params_layout_v610_and_v615() {
        assert_eq!(PARAMS_SIZE, 8);
        assert_eq!(offset_of!(PerfBoostParams, flags), 0);
        assert_eq!(offset_of!(PerfBoostParams, duration), 4);
        assert_eq!(
            PerfBoostParams {
                flags: 0x0000_0082,
                duration: 0x0102_0304
            }
            .bytes(),
            [0x82, 0, 0, 0, 4, 3, 2, 1]
        );
        use nvrm_sys::{v610 as a, v615 as b};
        assert_eq!(
            size_of::<a::NV2080_CTRL_INTERNAL_PERF_BOOST_SET_PARAMS_2X>(),
            8
        );
        assert_eq!(
            size_of::<b::NV2080_CTRL_INTERNAL_PERF_BOOST_SET_PARAMS_2X>(),
            8
        );
        assert_eq!(
            offset_of!(a::NV2080_CTRL_INTERNAL_PERF_BOOST_SET_PARAMS_2X, flags),
            0
        );
        assert_eq!(
            offset_of!(b::NV2080_CTRL_INTERNAL_PERF_BOOST_SET_PARAMS_2X, flags),
            0
        );
        assert_eq!(
            offset_of!(a::NV2080_CTRL_INTERNAL_PERF_BOOST_SET_PARAMS_2X, duration),
            4
        );
        assert_eq!(
            offset_of!(b::NV2080_CTRL_INTERNAL_PERF_BOOST_SET_PARAMS_2X, duration),
            4
        );
        assert_eq!(
            (
                v::PERF_BOOST_2X_SIZE,
                v::PERF_BOOST_2X_FLAGS,
                v::PERF_BOOST_2X_DURATION
            ),
            (8, 0, 4)
        );
        // The 2X flags are an NvBool: the guest kernel keeps the low byte of the public
        // flags (kern_perf_boost.c:112), where every defined bit lies.
        assert_eq!(size_of::<a::NvBool>(), 1);
        assert_eq!(
            (CMD_PERF_BOOST, v::CMD_INTERNAL_PERF_BOOST_SET_2X),
            (0x2080_200A, 0x2080_0A9A)
        );
    }
}
