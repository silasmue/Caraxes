// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! What the device process gives up, so that a fault in it reaches as little of the host as
//! possible.
//!
//! [`start`] runs first in `main`, before any thread exists: files only for the own user, no
//! core dump (it would hold the guest's RAM), no debugger of the same user, no new privileges
//! through a program it starts.
//!
//! [`confine`] runs when the start-up is over and before the first message of a guest: it needs
//! the firmware files, `nvidia-smi` and the socket's name, the running device does not. Both of
//! its parts cover every thread of the process, also those that already run:
//! - Landlock ([`LANDLOCK_ENV`]): files by name only in the directories the device writes to,
//!   the two NVIDIA device files and `/proc`; no network, no connection to a socket of another
//!   program, no signal to one, no mount.
//! - seccomp ([`SECCOMP_ENV`]): the system calls of [`CALLS`] and [`CHECKED`]. By default a call
//!   that is not listed is logged and runs; with `1` it is logged and fails with EPERM.
//!
//! seccomp writes to the kernel's log: `journalctl -k | grep type=1326`, `syscall=` is the
//! number (`ausyscall <n>` or asm/unistd_64.h names it), `code=0x7ffc0000` a call that ran and
//! `code=0x5....` a refused one. Without auditd the kernel prints at most 10 such lines in 5 s.
//! One refused clone3 (435) in each run belongs to it, see [`program`]. A file Landlock refuses
//! shows as an error of the device (`Permission denied`), and as `type=1423` where auditing is on.
//!
//! CAP_SYS_ADMIN stays permitted (privilege.rs): the host RM asks for it at every registration of
//! guest RAM, for the page directories of new VA spaces and for the invalidate channel, all of
//! them at any time of the run.

use std::io::Error;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const LANDLOCK_ENV: &str = "CARAXES_LANDLOCK";
pub const SECCOMP_ENV: &str = "CARAXES_SECCOMP";
pub const DUMPABLE_ENV: &str = "CARAXES_DUMPABLE";

fn check(r: libc::c_long, what: &str) -> std::io::Result<libc::c_long> {
    if r < 0 {
        let e = Error::last_os_error();
        return Err(Error::new(e.kind(), format!("{what}: {e}")));
    }
    Ok(r)
}

/// Before any thread exists: every later one inherits all of it.
pub fn start() -> std::io::Result<()> {
    let dumpable = std::env::var(DUMPABLE_ENV).is_ok_and(|v| v == "1");
    // SAFETY: plain calls on this process; `none` lives across the call.
    unsafe {
        libc::umask(0o077);
        check(
            libc::prctl(libc::PR_SET_DUMPABLE, dumpable as libc::c_ulong, 0, 0, 0).into(),
            "PR_SET_DUMPABLE",
        )?;
        if !dumpable {
            let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            check(libc::setrlimit(libc::RLIMIT_CORE, &none).into(), "RLIMIT_CORE")?;
        }
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).into(), "PR_SET_NO_NEW_PRIVS")?;
    }
    Ok(())
}

/// Give up what the running device does not need. `dirs`: where it still writes files. Returns
/// the lines for the log; an error only where a mode was asked for that the kernel refuses.
pub fn confine(dirs: &[PathBuf]) -> std::io::Result<Vec<String>> {
    let mut log = Vec::new();
    if std::env::var(LANDLOCK_ENV).is_ok_and(|v| v == "0") {
        log.push(format!("confined: Landlock off ({LANDLOCK_ENV}=0)"));
    } else {
        log.push(match landlock(dirs) {
            Ok(l) => format!("confined: {l}"),
            Err(e) => format!("WARNING: not confined to the device's files: {e}"),
        });
    }
    let mode = std::env::var(SECCOMP_ENV).unwrap_or_else(|_| "log".into());
    let enforce = match mode.as_str() {
        "0" => {
            log.push(format!("confined: seccomp off ({SECCOMP_ENV}=0)"));
            return Ok(log);
        }
        "log" => false,
        "1" => true,
        m => return Err(Error::other(format!("{SECCOMP_ENV}={m}: known are 0, log and 1"))),
    };
    log.push(match seccomp(enforce) {
        Ok(()) if enforce => "confined: seccomp: a system call the running device does not need fails with EPERM and is logged (journalctl -k, type=1326)".into(),
        Ok(()) => format!("confined: seccomp: a system call the running device does not need is only logged (journalctl -k, type=1326); {SECCOMP_ENV}=1 refuses it"),
        Err(e) if enforce => return Err(e),
        Err(e) => format!("WARNING: no seccomp filter: {e}"),
    });
    Ok(log)
}

// ---------------------------------------------------------------------------------
// Landlock (include/uapi/linux/landlock.h).

const EXECUTE: u64 = 1 << 0;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_REG: u64 = 1 << 8;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;
/// EXECUTE to IOCTL_DEV: what ABI 8 knows.
const FS_ABI8: u64 = 2 * IOCTL_DEV - EXECUTE;
/// Connecting to a socket by its path, since ABI 9.
const RESOLVE_UNIX: u64 = 1 << 16;
/// Binding and connecting TCP; UDP since ABI 10.
const NET_TCP: u64 = 0b11;
const NET_UDP: u64 = 0b1100;
/// Abstract Unix sockets and signals of processes outside.
const SCOPES: u64 = 0b11;
/// The first ABI whose restriction covers the threads that already run (Linux 7.0).
const ABI_TSYNC: libc::c_long = 8;
const RESTRICT_SELF_TSYNC: libc::c_long = 1 << 3;
const RULE_PATH_BENEATH: libc::c_long = 1;

#[repr(C)]
struct RulesetAttr {
    fs: u64,
    net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed: u64,
    parent: i32,
}

fn landlock(dirs: &[PathBuf]) -> std::io::Result<String> {
    // SAFETY: the version query takes no attribute.
    let abi = unsafe {
        libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<RulesetAttr>(), 0usize, 1u32)
    };
    let abi = check(abi, "no Landlock")?;
    if abi < ABI_TSYNC {
        return Err(Error::other(format!(
            "Landlock ABI {abi} of the kernel does not cover running threads ({ABI_TSYNC} does)"
        )));
    }
    let attr = RulesetAttr {
        fs: FS_ABI8 | if abi >= 9 { RESOLVE_UNIX } else { 0 },
        net: NET_TCP | if abi >= 10 { NET_UDP } else { 0 },
        scoped: SCOPES,
    };
    // SAFETY: `attr` is a ruleset attribute of the size given; the result is a new descriptor.
    let set = unsafe {
        let fd = libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        );
        OwnedFd::from_raw_fd(check(fd, "Landlock ruleset")? as i32)
    };
    let allow = |path: &Path, allowed: u64| -> std::io::Result<()> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(path)?;
        let rule = PathBeneathAttr {
            allowed,
            parent: f.as_raw_fd(),
        };
        // SAFETY: `rule` lives across the call, its descriptor is open.
        let r = unsafe {
            libc::syscall(libc::SYS_landlock_add_rule, set.as_raw_fd(), RULE_PATH_BENEATH, &rule, 0u32)
        };
        check(r, "Landlock rule").map(|_| ())
    };
    // The process's own counters, the CPU load and the VMM's threads (poll.rs, soak.rs). What
    // `/proc` has of other processes' memory stays closed: that needs ptrace access.
    allow(Path::new("/proc"), READ_FILE | READ_DIR)?;
    // The device's own file, for the names in the backtrace of a panic.
    if let Ok(exe) = std::env::current_exe() {
        let _ = allow(&exe, READ_FILE);
    }
    // More descriptors of the host driver: one for each CPU mapping and event queue.
    for dev in ["/dev/nvidiactl", "/dev/nvidia0"] {
        let _ = allow(Path::new(dev), READ_FILE | WRITE_FILE | IOCTL_DEV);
    }
    // One more descriptor of leandro_uvm for each VA space with page faults (uvmhost.rs).
    if std::env::var(crate::uvmhost::ENV).as_deref() == Ok("1") {
        for dev in [crate::uvmhost::DEVICE, crate::uvmhost::HOST_UVM] {
            let _ = allow(Path::new(dev), READ_FILE | WRITE_FILE | IOCTL_DEV);
        }
    }
    let mut open = Vec::new();
    for d in dirs {
        let d = if d.as_os_str().is_empty() { Path::new(".") } else { d.as_path() };
        let name = d.display().to_string();
        if !open.contains(&name) && allow(d, READ_FILE | WRITE_FILE | TRUNCATE | MAKE_REG | REMOVE_FILE).is_ok() {
            open.push(name);
        }
    }
    // SAFETY: the ruleset descriptor is open; no_new_privs is set (`start`).
    let r = unsafe {
        libc::syscall(libc::SYS_landlock_restrict_self, set.as_raw_fd(), RESTRICT_SELF_TSYNC)
    };
    check(r, "Landlock")?;
    Ok(format!(
        "Landlock ABI {abi}: files only in {}, the NVIDIA device files and /proc; no network, no foreign socket or process",
        open.join(", ")
    ))
}

// ---------------------------------------------------------------------------------
// seccomp (include/uapi/linux/seccomp.h, seccomp_data).

/// The system calls of the running device by name, whatever their arguments: Rust's std, glibc
/// and the vfio-user server. The host driver is reached with openat, ioctl, mmap, munmap and
/// poll alone. Collected from the source and from strace of runs without a GPU.
#[cfg(target_arch = "x86_64")]
#[rustfmt::skip]
const CALLS: &[libc::c_long] = &[
    // Threads, locks and clocks.
    libc::SYS_futex, libc::SYS_rseq, libc::SYS_set_robust_list, libc::SYS_gettid, libc::SYS_getpid,
    libc::SYS_exit, libc::SYS_exit_group, libc::SYS_sched_yield, libc::SYS_sched_getaffinity,
    libc::SYS_sched_setaffinity, libc::SYS_clock_gettime, libc::SYS_clock_nanosleep,
    libc::SYS_nanosleep, libc::SYS_gettimeofday, libc::SYS_getrandom,
    // Signals: the threads that wait for them, and the end of the process by a panic.
    libc::SYS_rt_sigaction, libc::SYS_rt_sigprocmask, libc::SYS_rt_sigreturn,
    libc::SYS_rt_sigtimedwait, libc::SYS_sigaltstack, libc::SYS_tgkill, libc::SYS_restart_syscall,
    // Memory (mmap and mprotect: `CHECKED`).
    libc::SYS_brk, libc::SYS_munmap, libc::SYS_mremap, libc::SYS_madvise, libc::SYS_memfd_create,
    // Files; which ones is Landlock's part.
    libc::SYS_openat, libc::SYS_close, libc::SYS_read, libc::SYS_write, libc::SYS_readv,
    libc::SYS_writev, libc::SYS_pread64, libc::SYS_pwrite64, libc::SYS_lseek, libc::SYS_statx,
    libc::SYS_fstat, libc::SYS_newfstatat, libc::SYS_fstatfs, libc::SYS_getdents64,
    libc::SYS_readlink, libc::SYS_readlinkat, libc::SYS_ftruncate, libc::SYS_rename,
    libc::SYS_renameat, libc::SYS_renameat2, libc::SYS_unlink, libc::SYS_unlinkat,
    libc::SYS_fcntl, libc::SYS_dup,
    // The vfio-user socket and the eventfds. No socket is made, bound or connected any more.
    libc::SYS_accept4, libc::SYS_recvfrom, libc::SYS_recvmsg, libc::SYS_sendto, libc::SYS_sendmsg,
    libc::SYS_shutdown, libc::SYS_poll, libc::SYS_ppoll, libc::SYS_eventfd2,
    libc::SYS_epoll_create1, libc::SYS_epoll_ctl, libc::SYS_epoll_wait, libc::SYS_epoll_pwait, libc::SYS_epoll_pwait2,
    // CAP_SYS_ADMIN raised and lowered around the privileged host controls (privilege.rs).
    libc::SYS_capget, libc::SYS_capset,
];

/// The calls allowed only with an argument: `(call, argument, mask, value)`. The host driver's
/// ioctls come first, they are the frequent ones.
#[cfg(target_arch = "x86_64")]
#[rustfmt::skip]
const CHECKED: &[(libc::c_long, u32, u32, u32)] = &[
    // NV_IOCTL_MAGIC 'F'; std makes a socket non-blocking and close-on-exec by ioctl.
    (libc::SYS_ioctl, 1, 0xFF00, (b'F' as u32) << 8),
    (libc::SYS_ioctl, 1, !0, libc::FIONBIO as u32),
    (libc::SYS_ioctl, 1, !0, libc::FIOCLEX as u32),
    // A window of leandro_kvm taken off its VM (lkvm.rs).
    (libc::SYS_ioctl, 1, !0, crate::lkvm::UNBIND as u32),
    // leandro_uvm, and the host's nvidia-uvm up to the registration of the GPU (uvmhost.rs); the
    // files open only with `LEA_UVM=1` (Landlock).
    (libc::SYS_ioctl, 1, crate::uvmhost::IOCTL_MASK, crate::uvmhost::IOCTL_VALUE),
    (libc::SYS_ioctl, 1, !0, crate::uvmhost::UVM_INITIALIZE as u32),
    (libc::SYS_ioctl, 1, !0, crate::uvmhost::UVM_REGISTER_GPU as u32),
    // No new code.
    (libc::SYS_mmap, 2, libc::PROT_EXEC as u32, 0),
    (libc::SYS_mprotect, 2, libc::PROT_EXEC as u32, 0),
    // Threads, no processes.
    (libc::SYS_clone, 0, libc::CLONE_THREAD as u32, libc::CLONE_THREAD as u32),
    // The name of a thread and of a mapping.
    (libc::SYS_prctl, 0, !0, libc::PR_SET_NAME as u32),
    (libc::SYS_prctl, 0, !0, libc::PR_SET_VMA as u32),
    // The calling thread's own timer slack and time slice (poll.rs `wake_promptly`).
    (libc::SYS_prctl, 0, !0, libc::PR_SET_TIMERSLACK as u32),
    (libc::SYS_sched_getattr, 0, !0, 0),
    (libc::SYS_sched_setattr, 0, !0, 0),
];

/// The filter: [`CHECKED`], then [`CALLS`]; everything else is `other`.
#[cfg(target_arch = "x86_64")]
fn program(other: u32) -> Vec<libc::sock_filter> {
    const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    const EQ: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const AND: u32 = libc::BPF_ALU | libc::BPF_AND | libc::BPF_K;
    const RET: u32 = libc::BPF_RET | libc::BPF_K;
    /// linux/audit.h: EM_X86_64 (62), 64 bit, little endian.
    const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
    // Offsets in `seccomp_data`; an argument's low half comes first.
    const NR: u32 = 0;
    const ARCH: u32 = 4;
    const ARGS: u32 = 16;
    let op = |code: u32, k: u32| libc::sock_filter { code: code as u16, jt: 0, jf: 0, k };
    // Go on with the next instruction when equal, else skip `n`.
    let eq = |k: u32, n: u8| libc::sock_filter { code: EQ as u16, jt: 0, jf: n, k };
    let allow = op(RET, libc::SECCOMP_RET_ALLOW);
    let mut p = vec![
        op(LOAD, ARCH),
        libc::sock_filter { code: EQ as u16, jt: 1, jf: 0, k: AUDIT_ARCH_X86_64 },
        op(RET, other),
    ];
    for &(nr, arg, mask, value) in CHECKED {
        p.extend([op(LOAD, NR), eq(nr as u32, 4), op(LOAD, ARGS + 8 * arg), op(AND, mask), eq(value, 1), allow]);
    }
    p.push(op(LOAD, NR));
    for &nr in CALLS {
        p.extend([eq(nr as u32, 1), allow]);
    }
    // clone3 has its flags in memory, where a filter cannot read them. glibc takes ENOSYS as a
    // kernel without it and starts its threads with clone from then on.
    p.extend([eq(libc::SYS_clone3 as u32, 1), op(RET, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32)]);
    p.push(op(RET, other));
    p
}

#[cfg(target_arch = "x86_64")]
fn seccomp(enforce: bool) -> std::io::Result<()> {
    let mut p = program(if enforce {
        libc::SECCOMP_RET_ERRNO | libc::EPERM as u32
    } else {
        libc::SECCOMP_RET_LOG
    });
    let prog = libc::sock_fprog {
        len: p.len() as u16,
        filter: p.as_mut_ptr(),
    };
    // Every thread; refusals are logged too; no change of the CPU's speculation settings, which
    // older kernels tie to a filter and which would cost speed.
    let flags = libc::SECCOMP_FILTER_FLAG_TSYNC
        | libc::SECCOMP_FILTER_FLAG_SPEC_ALLOW
        | if enforce { libc::SECCOMP_FILTER_FLAG_LOG } else { 0 };
    // SAFETY: `prog` names the instructions of `p`, which live across the call.
    let r = unsafe {
        libc::syscall(libc::SYS_seccomp, libc::SECCOMP_SET_MODE_FILTER, flags, &prog)
    };
    match check(r, "seccomp")? {
        0 => Ok(()),
        tid => Err(Error::other(format!("seccomp: thread {tid} does not take the filter"))),
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn seccomp(_enforce: bool) -> std::io::Result<()> {
    Err(Error::other("no table of system calls for this architecture"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// Which case the child process runs, and where; unset in the test itself.
    const CASE: &str = "CONFINE_TEST_CASE";
    const DIR: &str = "CONFINE_TEST_DIR";
    const TEST: &str = "confine::tests::a_confined_process_reaches_what_the_device_needs_and_no_more";

    /// The calling thread runs without new privileges, and with a filter when there is one.
    fn limits(filtered: bool) {
        let s = std::fs::read_to_string("/proc/thread-self/status").unwrap();
        let of = |key: &str| s.lines().find_map(|l| l.strip_prefix(key)).unwrap().trim();
        assert_eq!((of("NoNewPrivs:"), of("Seccomp:")), ("1", if filtered { "2" } else { "0" }));
    }

    fn denied<T>(r: std::io::Result<T>, errno: i32, what: &str) {
        match r {
            Ok(_) => panic!("{what} works"),
            Err(e) => assert_eq!(e.raw_os_error(), Some(errno), "{what}: {e}"),
        }
    }

    fn call(nr: libc::c_long, args: [libc::c_long; 6]) -> std::io::Result<libc::c_long> {
        // SAFETY: the calls of the test take no pointers but null ones.
        let r = unsafe { libc::syscall(nr, args[0], args[1], args[2], args[3], args[4], args[5]) };
        if r < 0 { Err(Error::last_os_error()) } else { Ok(r) }
    }

    /// What the device does while it runs, in a thread of its own.
    fn device_work(dir: &Path) {
        let (tmp, file) = (dir.join("a.tmp"), dir.join("a"));
        std::fs::write(&tmp, "1\n").unwrap();
        std::fs::write(&tmp, "2\n").unwrap();
        std::fs::rename(&tmp, &file).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "2\n");
        std::fs::remove_file(&file).unwrap();
        for f in ["/proc/stat", "/proc/meminfo", "/proc/self/status", "/proc/self/fdinfo/0"] {
            std::fs::read_to_string(f).unwrap();
        }
        std::fs::read_link("/proc/self/fd/0").unwrap();
        assert!(std::fs::read_dir("/proc").unwrap().count() > 0);
        let n = std::thread::Builder::new()
            .name("late".into())
            .spawn(|| vec![1u8; 8 << 20].iter().map(|&b| b as usize).sum::<usize>())
            .unwrap();
        assert_eq!(n.join().unwrap(), 8 << 20);
        if let Err(e) = crate::poll::wake_promptly(std::time::Duration::from_micros(100)) {
            assert_ne!(e.raw_os_error(), Some(libc::EPERM));
        }
        // SAFETY: plain calls whose results are checked and owned.
        unsafe {
            for fd in [
                libc::eventfd(0, libc::EFD_CLOEXEC),
                libc::memfd_create(c"t".as_ptr(), libc::MFD_CLOEXEC),
                libc::epoll_create1(libc::EPOLL_CLOEXEC),
            ] {
                assert!(fd >= 0);
                drop(OwnedFd::from_raw_fd(fd));
            }
        }
    }

    /// In a process of its own, since nothing of this can be taken back: a thread that ran
    /// before and one started after see the same limits, the device's own work goes on.
    #[test]
    fn a_confined_process_reaches_what_the_device_needs_and_no_more() {
        let Ok(case) = std::env::var(CASE) else {
            for (case, landlock, seccomp) in
                [("both", "1", "1"), ("landlock", "1", "0"), ("seccomp", "0", "1"), ("log", "0", "log")]
            {
                let base = std::env::temp_dir().join(format!("confine-{}-{case}", std::process::id()));
                std::fs::create_dir(&base).unwrap();
                let out = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST, "--nocapture"])
                    .env(CASE, case)
                    .env(DIR, &base)
                    .env(LANDLOCK_ENV, landlock)
                    .env(SECCOMP_ENV, seccomp)
                    .env_remove(DUMPABLE_ENV)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .unwrap();
                std::fs::remove_dir_all(&base).unwrap();
                let text = String::from_utf8_lossy(&out.stdout);
                assert!(
                    out.status.success() && text.contains("1 passed;"),
                    "{case}: {text}\n{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            return;
        };
        let base = PathBuf::from(std::env::var(DIR).unwrap());
        let (dir, outside) = (base.join("own"), base.join("foreign"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let foreign = outside.join("file");
        std::fs::write(&foreign, "x").unwrap();
        let socket = outside.join("socket");
        let _listener = UnixListener::bind(&socket).unwrap();
        let parent = std::os::unix::process::parent_id();

        start().unwrap();
        // A thread from before, as the device has many.
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (d, f) = (dir.clone(), foreign.clone());
        let landlocked = matches!(case.as_str(), "both" | "landlock");
        let filtered = case != "landlock";
        let early = std::thread::spawn(move || {
            wait.recv().unwrap();
            device_work(&d);
            limits(filtered);
            if landlocked {
                denied(std::fs::read(&f), libc::EACCES, "a foreign file in an old thread");
            }
        });
        let log = confine(std::slice::from_ref(&dir)).unwrap();
        println!("{log:?}");
        if landlocked && log[0].starts_with("WARNING") {
            println!("skipped: {}", log[0]);
            return;
        }
        go.send(()).unwrap();
        early.join().unwrap();
        device_work(&dir);

        limits(filtered);
        let mut core = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
        if case != "both" && case != "seccomp" {
            // SAFETY: one reads a value of this process, one fills the limit given.
            unsafe {
                assert_eq!(libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0), 0);
                assert_eq!(libc::getrlimit(libc::RLIMIT_CORE, &mut core), 0);
            }
            assert_eq!((core.rlim_cur, core.rlim_max), (0, 0));
        }
        use std::os::unix::fs::MetadataExt;
        std::fs::write(dir.join("mode"), "").unwrap();
        assert_eq!(std::fs::metadata(dir.join("mode")).unwrap().mode() & 0o777, 0o600);
        std::fs::remove_file(dir.join("mode")).unwrap();

        if landlocked {
            denied(std::fs::read(&foreign), libc::EACCES, "a foreign file");
            denied(std::fs::write(outside.join("new"), ""), libc::EACCES, "a new file elsewhere");
            denied(std::fs::read_dir("/etc"), libc::EACCES, "a foreign directory");
            let environ = format!("/proc/{parent}/environ");
            denied(std::fs::read(environ), libc::EACCES, "another process of the user");
        }
        if case == "landlock" {
            // By its path a socket is closed since ABI 9; the abstract ones since 6.
            println!("{:?}", std::os::unix::net::UnixStream::connect(&socket).err());
            denied(std::net::TcpListener::bind("127.0.0.1:0"), libc::EACCES, "a TCP port");
        }
        if matches!(case.as_str(), "both" | "seccomp") {
            let e = libc::EPERM;
            denied(std::process::Command::new("/bin/true").status(), e, "a new process");
            denied(call(libc::SYS_execve, [0; 6]), e, "execve");
            denied(call(libc::SYS_ptrace, [libc::PTRACE_TRACEME as i64, 0, 0, 0, 0, 0]), e, "ptrace");
            denied(call(libc::SYS_socket, [1, 1, 0, 0, 0, 0]), e, "a new socket");
            denied(call(libc::SYS_unshare, [libc::CLONE_NEWUSER as i64, 0, 0, 0, 0, 0]), e, "a namespace");
            denied(call(libc::SYS_bpf, [0; 6]), e, "bpf");
            let anon = (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS) as i64;
            let rx = (libc::PROT_READ | libc::PROT_EXEC) as i64;
            denied(call(libc::SYS_mmap, [0, 4096, rx, anon, -1, 0]), e, "executable memory");
            denied(call(libc::SYS_ioctl, [0, libc::TIOCSTI as i64, 0, 0, 0, 0]), e, "a foreign ioctl");
            // An ioctl of the host driver reaches its descriptor (here none: EBADF).
            let nv = i64::from((b'F' as u32) << 8 | 0x2A);
            denied(call(libc::SYS_ioctl, [-1, nv, 0, 0, 0, 0]), libc::EBADF, "an RM control");
        }
        if case == "log" {
            // Not in the table: logged, but it works.
            call(libc::SYS_getppid, [0; 6]).unwrap();
        }
    }
}
