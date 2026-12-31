// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Which CPUs the VMM's threads run on while several VMs work on the card.
//!
//! A polling reader does not leave its CPU, and the scheduler puts vCPUs there all the same: with
//! two VMs at work readers and vCPUs waited for each other 5 to 18 % of the time. And vCPUs that
//! wander over the whole CPU leave their data behind. Two VMs with PPO did 122,800 steps/s where
//! the scheduler liked and 138,500 with an L3 for each (llm/design/vfio/launch-path.md §8).
//!
//! So each device looks after its own VMM, every `EVERY`: off the CPUs of all readers always, and
//! on one L3 of its own while another VM works on the card too. A VM that works alone has the whole
//! CPU, and so has one with more vCPUs than an L3 has CPUs. Threads that a manager pinned keep
//! their masks.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::poll::{affinity, other_readers, set_affinity, vmm_of, OtherReader};

/// The look around costs a few milliseconds of `/proc`.
const EVERY: Duration = Duration::from_secs(4);
/// A reader that ran this part of the time has a VM that works on the card (an idle one: 3 %).
const AT_WORK: f64 = 0.3;
/// So many looks without another VM at work, and the VM has the whole CPU again.
const QUIET: u32 = 4;

/// A list as in `/sys` and `/proc`: `0-3,8-11`.
fn cpu_list(s: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for part in s.trim().split(',') {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) {
            out.extend(a..=b);
        }
    }
    out
}

/// The CPUs of `base` by the L3 they share, in the order of their first CPU.
fn l3s(base: &[usize]) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    for c in base {
        let f = format!("/sys/devices/system/cpu/cpu{c}/cache/index3/shared_cpu_list");
        let mut l = cpu_list(&std::fs::read_to_string(f).unwrap_or_default());
        l.retain(|c| base.contains(c));
        if !l.is_empty() && !out.contains(&l) {
            out.push(l);
        }
    }
    out
}

/// The L3s, read before the process confines itself (confine.rs): then `/sys` is out of reach.
static L3S: std::sync::OnceLock<Vec<Vec<usize>>> = std::sync::OnceLock::new();

/// Read what `start` needs and a confined process cannot.
pub fn learn(base: &[usize]) {
    L3S.get_or_init(|| l3s(base));
}

/// The CPUs for the VM of the reader `me`: `at_work` are the readers whose VMs work on the card,
/// `readers` the CPUs of all of them.
fn choose(base: &[usize], l3s: &[Vec<usize>], readers: &[usize], at_work: &[i32], me: i32, vcpus: usize) -> Vec<usize> {
    let off = |cpus: &[usize]| cpus.iter().copied().filter(|c| !readers.contains(c)).collect::<Vec<_>>();
    let mut order = at_work.to_vec();
    order.sort_unstable(); // the same for every device
    let mine = order.iter().position(|t| *t == me).filter(|_| order.len() > 1 && l3s.len() > 1);
    let part = mine.map(|i| &l3s[i % l3s.len()]).filter(|l| vcpus <= l.len()).map(|l| off(l));
    match part.filter(|p| !p.is_empty()).unwrap_or_else(|| off(base)) {
        none if none.is_empty() => base.to_vec(),
        cpus => cpus,
    }
}

/// Give the threads of `pid` the mask `cpus` where theirs is one of `ours`. Returns how many.
fn apply(pid: u32, cpus: &[usize], ours: &[Vec<usize>]) -> usize {
    let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten();
    let tids = tasks.filter_map(|t| t.file_name().to_str()?.parse::<i32>().ok());
    tids.filter(|t| affinity(*t).is_ok_and(|m| m != cpus && ours.contains(&m)) && set_affinity(*t, cpus).is_ok()).count()
}

/// The time the thread ran so far, in ns (`/proc/<pid>/task/<tid>/schedstat`, first field).
fn ran(pid: i32, tid: i32) -> u64 {
    let s = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/schedstat")).unwrap_or_default();
    s.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// Look after the VMM that serves `socket`, for the pinned reader `me` of this process. `base` are
/// the CPUs this process was started with: a VMM with the same ones was not pinned.
pub(crate) fn start(me: OtherReader, base: Vec<usize>, socket: PathBuf) {
    let run = move || {
        if let Err(e) = crate::poll::run_elsewhere() {
            eprintln!("vfio-user-nvgpu: vm cpus: this thread stays on the reader's CPU: {e}");
        }
        look_after(me, &base, &socket);
    };
    if let Err(e) = std::thread::Builder::new().name("vm-cpus".into()).spawn(run) {
        eprintln!("vfio-user-nvgpu: vm cpus: no thread: {e}; the scheduler places the VM");
    }
}

fn look_after(me: OtherReader, base: &[usize], socket: &Path) {
    let l3s = L3S.get().map_or(&[][..], |l| l);
    if l3s.len() < 2 {
        eprintln!("vfio-user-nvgpu: vm cpus: {} L3 known, so every VM has the whole CPU without the readers' CPUs", l3s.len());
    }
    let mut ours = vec![base.to_vec()];
    let mut before: Vec<(i32, u64)> = Vec::new();
    let (mut quiet, mut last, mut alone) = (QUIET, base.to_vec(), true);
    loop {
        let at = std::time::Instant::now();
        // No thread has the id 0, so the list has `me` too.
        let readers = other_readers(0);
        let now: Vec<(i32, u64)> = readers.iter().map(|r| (r.tid, ran(r.pid, r.tid))).collect();
        let worked = |t: &(i32, u64)| {
            let b = before.iter().find(|b| b.0 == t.0)?;
            (t.1.saturating_sub(b.1) as f64 > AT_WORK * EVERY.as_nanos() as f64).then_some(t.0)
        };
        let mut at_work: Vec<i32> = now.iter().filter_map(worked).collect();
        if at_work.len() > 1 && at_work.contains(&me.tid) {
            (quiet, alone) = (0, false);
        } else {
            quiet += 1;
            alone |= quiet >= QUIET;
        }
        before = now;
        if let Some((pid, vcpus)) = vmm_of(socket) {
            let cpus: Vec<usize> = readers.iter().map(|r| r.cpu).collect();
            if alone {
                at_work.clear();
            }
            // Between two bursts of work it stays where it is.
            let mask = if quiet == 0 || alone { choose(base, l3s, &cpus, &at_work, me.tid, vcpus) } else { last.clone() };
            if !ours.contains(&mask) {
                ours.push(mask.clone());
            }
            let moved = apply(pid, &mask, &ours);
            if mask != last && moved > 0 {
                eprintln!("vfio-user-nvgpu: vm cpus: {moved} thread(s) of the VMM {pid} to CPU(s) {mask:?}, {} VM(s) at work", at_work.len().max(1));
            }
            last = mask;
        }
        std::thread::sleep(EVERY.saturating_sub(at.elapsed()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_vms_at_work_have_an_l3_each_and_one_has_all() {
        assert_eq!(cpu_list("0-3,8-11\n"), [0, 1, 2, 3, 8, 9, 10, 11]);
        assert_eq!(cpu_list("5"), [5]);
        assert!(cpu_list("").is_empty());
        let base: Vec<usize> = (0..16).collect();
        let l3s = [cpu_list("0-3,8-11"), cpu_list("4-7,12-15")];
        let of = |at_work: &[i32], me, vcpus| choose(&base, &l3s, &[15, 11], at_work, me, vcpus);
        assert_eq!(of(&[70, 50], 50, 8), cpu_list("0-3,8-10"));
        assert_eq!(of(&[50, 70], 70, 8), cpu_list("4-7,12-14"));
        assert_eq!(of(&[50, 70, 90], 90, 8), cpu_list("0-3,8-10"), "the third shares");
        let all = cpu_list("0-10,12-14");
        assert_eq!(of(&[50], 50, 8), all);
        assert_eq!(of(&[], 50, 8), all);
        assert_eq!(of(&[70, 90], 50, 8), all, "its own VM rests");
        assert_eq!(of(&[50, 70], 50, 10), all, "more vCPUs than an L3 has CPUs");
        assert_eq!(choose(&base, std::slice::from_ref(&base), &[15], &[50, 70], 70, 8), cpu_list("0-14"), "one L3");
        assert_eq!(choose(&[3], &[vec![3]], &[3], &[1], 1, 1), [3], "no other CPU");
    }

    #[test]
    fn a_mask_that_somebody_else_set_stays() {
        let all = affinity(0).unwrap();
        if all.len() < 3 {
            return;
        }
        let mut child = std::process::Command::new("sleep").arg("20").spawn().unwrap();
        let (pid, tid) = (child.id(), child.id() as i32);
        let (two, one) = (all[..2].to_vec(), all[2..3].to_vec());
        let base = affinity(tid).unwrap();
        let got = [apply(pid, &two, &[base]), apply(pid, &two, std::slice::from_ref(&two))];
        let first = affinity(tid).unwrap();
        set_affinity(tid, &one).unwrap();
        let pinned = apply(pid, &two, &[all, two.clone()]);
        let last = affinity(tid).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!((got, first, pinned, last), ([1, 0], two, 0, one));
    }

    #[test]
    fn the_l3s_hold_every_cpu_once() {
        let base = affinity(0).unwrap();
        let mut all: Vec<usize> = l3s(&base).concat();
        all.sort_unstable();
        assert!(all.is_empty() || all == base, "{all:?}");
    }
}
