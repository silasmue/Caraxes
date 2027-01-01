// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The events the guest listens to on its compute objects.
//!
//! CUDA registers four per context (`NV01_EVENT_OS_EVENT` on the compute object). The card's
//! firmware posts them when a shader core stops with an exception. CUDA then reads what the
//! cores report (smdebug.rs) and resets the channel itself; without the event it hears of the
//! exception only from the channel's end a quarter of a second later, and a failed `assert`
//! becomes a general launch failure.
//!
//! So each of them exists on the host too, on the host's copy of the object. All share one event
//! file, which the mirror's event thread reads (mirror.rs `event_loop`); what fired goes to the
//! guest from the graphics guard's thread (boot.rs `guard_graphics`), which waits here.

use std::collections::BTreeMap;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// Host events on one object at most: what the guest registers beyond it stays without one.
const PER_OBJECT: usize = 16;

static WOKEN: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Until an event of the host is there for the guest, `longest` at most.
pub fn wait(longest: Duration) {
    let woken = WOKEN.0.lock().unwrap();
    *WOKEN.1.wait_timeout_while(woken, longest, |w| !*w).unwrap().0 = false;
}

/// The host events that fired since the last look, with `info32` and `info16` of the last time.
#[derive(Default)]
pub struct Fired(Mutex<BTreeMap<u32, (u32, u16)>>);

impl Fired {
    pub fn push(&self, records: &[(u32, u32, u32, u16)]) {
        if records.is_empty() {
            return;
        }
        self.0.lock().unwrap().extend(records.iter().map(|&(event, _, info32, info16)| (event, (info32, info16))));
        *WOKEN.0.lock().unwrap() = true;
        WOKEN.1.notify_one();
    }

    pub fn take(&self) -> BTreeMap<u32, (u32, u16)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// An event object of the guest on a compute object of its channel `chid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Listener {
    pub event: (u32, u32),
    pub object: (u32, u32),
    pub index: u32,
    pub chid: u32,
    pub generation: u64,
    /// The host's event, while the channel is on the host.
    pub host: Option<u32>,
}

/// What the guest is told: the event that names the list, the notifier, `info32`, `info16`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Post {
    pub event: (u32, u32),
    pub index: u32,
    pub info32: u32,
    pub info16: u16,
}

/// At most [`crate::limits::MAX_OBJECT_EVENTS`].
#[derive(Default)]
pub struct Listeners(Vec<Listener>);

impl Listeners {
    /// Whether the event may have one on the host.
    pub fn add(&mut self, l: Listener) -> bool {
        if self.0.len() >= crate::limits::MAX_OBJECT_EVENTS
            || self.0.iter().filter(|o| o.object == l.object).count() >= PER_OBJECT
        {
            return false;
        }
        self.0.push(l);
        true
    }

    /// Those without a host event yet.
    pub fn waiting(&mut self) -> impl Iterator<Item = &mut Listener> {
        self.0.iter_mut().filter(|l| l.host.is_none())
    }

    /// Forget those `gone` says; their host events, to be freed.
    pub fn drop_where(&mut self, gone: impl Fn(&Listener) -> bool) -> Vec<u32> {
        let mut hosts = Vec::new();
        self.0.retain(|l| {
            let g = gone(l);
            hosts.extend(l.host.filter(|_| g));
            !g
        });
        hosts
    }

    /// Channel `chid` leaves the host: its host events, to be freed. A new host channel gets
    /// new ones.
    pub fn off_host(&mut self, chid: u32) -> Vec<u32> {
        self.0.iter_mut().filter(|l| l.chid == chid).filter_map(|l| l.host.take()).collect()
    }

    /// The posts for what fired: one per object and notifier, since the guest's driver wakes
    /// every event on the notifier with it.
    pub fn posts(&self, fired: &BTreeMap<u32, (u32, u16)>) -> Vec<Post> {
        let mut told = BTreeMap::new();
        for l in &self.0 {
            if let Some(&(info32, info16)) = l.host.and_then(|h| fired.get(&h)) {
                told.entry((l.object, l.index)).or_insert(Post { event: l.event, index: l.index, info32, info16 });
            }
        }
        told.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listener(event: u32, object: u32, index: u32, chid: u32, host: u32) -> Listener {
        Listener { event: (1, event), object: (1, object), index, chid, generation: 7, host: Some(host) }
    }

    #[test]
    fn one_post_per_object_and_notifier() {
        let mut l = Listeners::default();
        for x in [listener(10, 5, 2, 8, 100), listener(11, 5, 2, 8, 101), listener(12, 5, 3, 8, 102), listener(13, 6, 2, 9, 103)] {
            assert!(l.add(x));
        }
        let fired = Fired::default();
        fired.push(&[(100, 2, 0x11, 1), (101, 2, 0x11, 1), (103, 2, 0x22, 0), (999, 2, 0, 0)]);
        assert_eq!(l.posts(&fired.take()), [
            Post { event: (1, 10), index: 2, info32: 0x11, info16: 1 },
            Post { event: (1, 13), index: 2, info32: 0x22, info16: 0 },
        ]);
        assert!(l.posts(&fired.take()).is_empty(), "told once");
    }

    #[test]
    fn a_host_event_goes_with_its_channel_or_its_guest_event() {
        let mut l = Listeners::default();
        l.add(listener(10, 5, 2, 8, 100));
        l.add(listener(11, 6, 2, 9, 101));
        assert_eq!(l.off_host(8), [100]);
        assert_eq!(l.waiting().map(|l| l.event.1).collect::<Vec<_>>(), [10], "for the next host channel");
        assert_eq!(l.drop_where(|l| l.event == (1, 10)), [] as [u32; 0]);
        assert_eq!(l.drop_where(|l| l.object == (1, 6)), [101]);
        assert_eq!(l.waiting().count(), 0);
    }

    #[test]
    fn an_object_has_a_limited_number() {
        let mut l = Listeners::default();
        for i in 0..PER_OBJECT as u32 {
            assert!(l.add(listener(i, 5, 2, 8, i)));
        }
        assert!(!l.add(listener(99, 5, 2, 8, 99)));
        assert!(l.add(listener(99, 6, 2, 8, 99)));
        for i in 0..2 * crate::limits::MAX_OBJECT_EVENTS as u32 {
            l.add(listener(i, 100 + i, 2, 8, i));
        }
        assert_eq!(l.0.len(), crate::limits::MAX_OBJECT_EVENTS, "and the VM");
    }
}
