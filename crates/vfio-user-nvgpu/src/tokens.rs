// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The doorbell token pool (`CARAXES_DOORBELL_TOKENS=N`, docs/caraxes/doorbell-token-pool.md).
//!
//! The guest rings a channel by writing its work-submit token to the usermode doorbell
//! (`NVC361_NOTIFY_CHANNEL_PENDING`, BAR0 0xbb0090 on TU106). libcuda reads that token from
//! the channel's notifier entry `NV_CHANNELGPFIFO_NOTIFICATION_TYPE_WORK_SUBMIT_TOKEN`
//! (nvos.h:2855), and the device can write another one there, as the host RM already does
//! for a mirrored channel (mirror.rs `chid_of_host_token`). The pool is N device-chosen
//! tokens, each declared at start as an ioeventfd sub-region of the doorbell register with
//! KVM datamatch and its own eventfd (vfio-user.rst, "Sub-Region IO FD info format
//! (ioeventfd)"). A channel gets a pool token at its first doorbell, which traps and
//! carries the guest's own token; from then on each ring of that channel is a KVM exit
//! that ends in its eventfd, and the eventfd names the channel.
//!
//! Pool tokens are `TOKEN_BASE + slot`. `TOKEN_BASE` sets bits 31:23, which no
//! `NV_CTRL_VF_DOORBELL` value has (VECTOR 11:0, RUNLIST_ID 22:16, tu102/dev_ctrl.h:36-37),
//! so a pool token is never a guest or host token and the other way round. Slots are
//! handed out lowest first: KVM compares a written value against the ioeventfds of one
//! address in registration order, about 25 ns per entry passed
//! (caraxes/runs/doorbell-tokens-2026-09-24/kvm-ioeventfd-probe.txt), and slot 0 is
//! registered first.

use std::collections::BTreeMap;

/// The switch: `CARAXES_DOORBELL_TOKENS=N` offers N pool tokens.
pub const TOKENS_ENV: &str = "CARAXES_DOORBELL_TOKENS";

/// The first pool token. Bits 31:23 set: outside every `NV_CTRL_VF_DOORBELL` encoding.
pub const TOKEN_BASE: u32 = 0xCA70_0000;

/// At most as many tokens as one vfio-user reply can carry eventfds: one Unix socket
/// message carries at most `SCM_MAX_FD` descriptors (include/net/scm.h:18), and the
/// reply to `VFIO_USER_DEVICE_GET_REGION_IO_FDS` is one message.
pub const MAX_TOKENS: usize = vfio_user::SCM_MAX_FD as usize;

/// The pool size for `CARAXES_DOORBELL_TOKENS=on`: every value that misses the pool (a
/// first ring, a UVM channel's own token) passes all N entries before it exits, about
/// 25 ns each, so N stays near the number of channels a guest keeps.
pub const DEFAULT_TOKENS: usize = 64;

/// `NvNotification` is 16 bytes: timeStamp 0-7, info32 8-11, info16 12-13, status 14-15
/// (nvgputypes.h:57-64). The work-submit token is info32 of entry
/// `NV_CHANNELGPFIFO_NOTIFICATION_TYPE_WORK_SUBMIT_TOKEN` = 1 (nvos.h:2855), written by
/// `kchannelNotifyWorkSubmitToken` (kernel_channel.c:4015-4030).
pub const NOTIFIER_TOKEN_OFFSET: u64 = 16 + 8;

/// A client may keep its token at another notifier index
/// (`NVC36F_CTRL_CMD_GPFIFO_SET_WORK_SUBMIT_TOKEN_NOTIF_INDEX`, which the guest RM of a GSP
/// system handles alone, kernel_channel.c:3455-3496 of 615): the entries scanned for it.
pub const TOKEN_SCAN_ENTRIES: usize = 64;

/// The status `kchannelNotifyWorkSubmitToken` writes with a token (kernel_channel.c
/// :4359-4372 of 615): IN_PROGRESS (15:15) TRUE and VALUE (14:0) 0x7FFF; info16 is 0.
pub const TOKEN_ENTRY_STATUS: u16 = 0xFFFF;

/// The notifier entries (index, from 2) of a 16-byte `NvNotification` array `buf` that
/// hold one of `tokens` as the RM writes a work-submit token: info32 the token, info16 0,
/// status [`TOKEN_ENTRY_STATUS`]. Entries 0 (errors) and 1 (the default index) are not
/// scanned.
pub fn token_entries(buf: &[u8], tokens: &[u32]) -> Vec<usize> {
    (2..buf.len() / 16)
        .filter(|&i| {
            let e = &buf[16 * i..16 * i + 16];
            let info32 = u32::from_le_bytes(e[8..12].try_into().unwrap());
            let info16 = u16::from_le_bytes(e[12..14].try_into().unwrap());
            let status = u16::from_le_bytes(e[14..16].try_into().unwrap());
            info16 == 0 && status == TOKEN_ENTRY_STATUS && tokens.contains(&info32)
        })
        .collect()
}

/// A notifier page: in FB (true) or guest RAM, and the page number.
pub type NotifierPage = (bool, u64);

/// Whether a value that is `chid`'s token (the one it rang with, or its mirror's host
/// token) is only `chid`'s where it stands on `chid`'s notifier page `page`: no other
/// channel a ring of it rings (`targets`, ctrl.rs `doorbell_targets`) keeps its notifier on
/// that page, so no other channel's token entry there can hold the same value (a guest
/// token that is also a mirrored channel's host token, both channels on one notifier
/// page). `page_of(c)` is channel `c`'s notifier page, `None` for a channel without one
/// the guest announced.
pub fn own_on_page(
    chid: u32,
    targets: &[u32],
    page: NotifierPage,
    page_of: impl Fn(u32) -> Option<NotifierPage>,
) -> bool {
    targets
        .iter()
        .filter(|&&c| c != chid)
        .all(|&c| page_of(c) != Some(page))
}

/// The pool size `CARAXES_DOORBELL_TOKENS` asks for: `None` when unset, empty or 0.
pub fn requested() -> Result<Option<usize>, String> {
    let Ok(v) = std::env::var(TOKENS_ENV) else {
        return Ok(None);
    };
    parse(&v)
}

fn parse(v: &str) -> Result<Option<usize>, String> {
    let v = v.trim();
    if v.is_empty() || v == "0" || v == "off" {
        return Ok(None);
    }
    if v == "on" {
        return Ok(Some(DEFAULT_TOKENS));
    }
    let n: usize = v
        .parse()
        .map_err(|_| format!("{TOKENS_ENV}={v:?}: a number of tokens, 1 to {MAX_TOKENS}, or on"))?;
    if n > MAX_TOKENS {
        return Err(format!(
            "{TOKENS_ENV}={n}: at most {MAX_TOKENS} (SCM_MAX_FD: the reply that hands the client one eventfd per token is one socket message)"
        ));
    }
    Ok(Some(n))
}

/// Whether `token` lies in the pool's value range (assigned or not).
pub fn is_pool_token(token: u32, len: usize) -> bool {
    token >= TOKEN_BASE && ((token - TOKEN_BASE) as usize) < len
}

/// Counters for the exit summary.
#[derive(Clone, Debug, Default)]
pub struct PoolStats {
    /// Pool tokens handed out (written into a notifier entry).
    pub handed_out: u64,
    /// Pool tokens written again over an entry rewritten since (the host RM's host token).
    pub rewritten: u64,
    /// Most tokens assigned at once.
    pub peak: usize,
    /// eventfd wakeups and the guest writes they counted.
    pub eventfd_rings: u64,
    pub eventfd_writes: u64,
    /// Pool tokens that arrived trapped (their ioeventfd was not registered).
    pub trapped_pool_rings: u64,
    /// Trapped rings with a guest or host token of a channel that already has a pool
    /// token (a ring that does not read the notifier, e.g. nvidia-uvm's channels).
    pub own_token_after_handout: u64,
    /// Pool tokens rung while unassigned: dropped.
    pub stale: u64,
    /// Channels left on their own token: no notifier, a notifier entry that did not
    /// hold the token just rung, or the pool exhausted.
    pub no_notifier: u64,
    pub mismatch: u64,
    pub exhausted: u64,
    /// Pool tokens written into a token entry at another index than the default one.
    pub elsewhere: u64,
    /// The first few stale tokens and mismatches, for the log.
    pub first: Vec<String>,
}

impl PoolStats {
    fn remember(&mut self, s: String) {
        if self.first.len() < 16 {
            self.first.push(s);
        }
    }
}

/// N tokens, each free or held by one guest channel.
#[derive(Clone, Debug)]
pub struct TokenPool {
    slots: Vec<Option<u32>>,
    by_chid: BTreeMap<u32, usize>,
    pub stats: PoolStats,
}

impl TokenPool {
    pub fn new(n: usize) -> Self {
        TokenPool {
            slots: vec![None; n.min(MAX_TOKENS)],
            by_chid: BTreeMap::new(),
            stats: PoolStats::default(),
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The token of slot `slot`.
    pub fn token(slot: usize) -> u32 {
        TOKEN_BASE + slot as u32
    }

    pub fn contains(&self, token: u32) -> bool {
        is_pool_token(token, self.slots.len())
    }

    /// The channel holding `token`, if the token is in the pool and assigned.
    pub fn chid(&self, token: u32) -> Option<u32> {
        if !self.contains(token) {
            return None;
        }
        self.slots[(token - TOKEN_BASE) as usize]
    }

    /// The pool token `chid` holds.
    pub fn token_of(&self, chid: u32) -> Option<u32> {
        self.by_chid.get(&chid).map(|&s| Self::token(s))
    }

    /// Give `chid` the lowest free token (its own if it has one); `None` when the pool
    /// is exhausted.
    pub fn assign(&mut self, chid: u32) -> Option<u32> {
        if let Some(t) = self.token_of(chid) {
            return Some(t);
        }
        let slot = self.slots.iter().position(Option::is_none)?;
        self.slots[slot] = Some(chid);
        self.by_chid.insert(chid, slot);
        self.stats.peak = self.stats.peak.max(self.by_chid.len());
        Some(Self::token(slot))
    }

    /// `chid` is gone: its token is free again. Returns the token it held.
    pub fn release(&mut self, chid: u32) -> Option<u32> {
        let slot = self.by_chid.remove(&chid)?;
        self.slots[slot] = None;
        Some(Self::token(slot))
    }

    pub fn assigned(&self) -> usize {
        self.by_chid.len()
    }

    pub fn note_stale(&mut self, token: u32, how: &str) {
        self.stats.stale += 1;
        self.stats
            .remember(format!("stale token {token:#x} ({how})"));
    }

    pub fn note_refused(&mut self, why: String) {
        self.stats.remember(why);
    }

    /// One line for the exit summary.
    pub fn summary(&self) -> String {
        let s = &self.stats;
        format!(
            "doorbell tokens: {} offered ({TOKEN_BASE:#x}..), {} handed out, {} written again, {} assigned at exit (peak {}); {} eventfd wakeup(s) for {} guest write(s); {} pool token(s) trapped; {} trapped ring(s) with a channel's own token after its hand-out; {} written into the token entry at another notifier index; {} stale; left on their own token: {} without notifier, {} notifier mismatch, {} pool exhausted{}",
            self.slots.len(),
            s.handed_out,
            s.rewritten,
            self.by_chid.len(),
            s.peak,
            s.eventfd_rings,
            s.eventfd_writes,
            s.trapped_pool_rings,
            s.own_token_after_handout,
            s.elsewhere,
            s.stale,
            s.no_notifier,
            s.mismatch,
            s.exhausted,
            if s.first.is_empty() {
                String::new()
            } else {
                format!(" (first: {})", s.first.join("; "))
            }
        )
    }
}

// The guest-token ioeventfds (docs/caraxes/doorbell-token-pool.md (g)), with the boot
// model: the set is derived from the engines the device offers ([`GuestTokens::auto`]).
// Each value `runlist << 16 | chid` is one datamatch sub-region of the doorbell register
// with its own eventfd; a write of such a value ends in its eventfd, and the device rings it
// exactly as the trapped write of that value (ctrl.rs `doorbell`). For guests that ring
// their own tokens and never read the work-submit-token notifier entry: the Windows KMD
// computes its tokens itself (the pool's hand-out cannot reach it).

/// `NV_CTRL_VF_DOORBELL` (tu102/dev_ctrl.h:36-37): VECTOR (the ChID) 11:0, RUNLIST_ID 22:16.
pub const TOKEN_VECTOR_BITS: u32 = 12;
pub const TOKEN_RUNLIST_SHIFT: u32 = 16;
pub const TOKEN_RUNLIST_MAX: u32 = 0x7F;

/// Base ChIDs per runlist in the automatic set, limited by the reported channel count: the
/// Windows KMD and its applications used ChIDs up to 37 (doorbell-token-pool.md (g)). Select
/// runlists at this width so spare eventfds never displace an engine.
pub const AUTO_CHIDS: u32 = 48;
/// Small margin covering measured ChID 48 when the selected runlists and FD budget allow it.
const AUTO_CHIDS_MAX: u32 = 50;

/// The guest token of `chid` on `runlist` (kfifoGenerateWorkSubmitTokenHal_TU102,
/// kernel_fifo_tu102.c:75-130).
pub fn guest_token(runlist: u32, chid: u32) -> u32 {
    (runlist << TOKEN_RUNLIST_SHIFT) | chid
}

/// The guest tokens declared as ioeventfds, in registration order: KVM passes the entries
/// of one address in that order, about 25 ns each, so the busiest values go first. The
/// `hot` runlists are interleaved per ChID (ChID 0 of each, then ChID 1, ...): the graphics
/// runlist and the first async copy runlist, which carry most rings (the KMD's paging copies
/// and the applications' GR channels); the `rest` follow runlist by runlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestTokens {
    pub hot: Vec<u32>,
    pub rest: Vec<u32>,
    pub chids: u32,
}

impl GuestTokens {
    /// The automatic set from the device-info table the device presents: the graphics
    /// engine's runlist and the lowest async copy runlist interleaved first, then the
    /// video encoders', the other copy runlists and the video decoders', as many as
    /// `budget` eventfds allow at `AUTO_CHIDS` ChIDs each, then extend those same runlists
    /// toward `AUTO_CHIDS_MAX` if spare eventfds and the reported channel count allow it.
    /// Engines that are not host-driven, SEC2, NVJPG and OFA get none. `engines`:
    /// (name, runlist, host_driven) of each entry.
    pub fn auto(engines: &[(&str, u32, bool)], chids: u32, budget: usize) -> Option<Self> {
        let base_chids = chids.min(AUTO_CHIDS);
        let rls = |prefix: &str| {
            let mut v: Vec<u32> = engines
                .iter()
                .filter(|(n, _, hd)| *hd && n.starts_with(prefix))
                .map(|(_, r, _)| *r)
                .collect();
            v.sort_unstable();
            v.dedup();
            v
        };
        let gr = *rls("gr").first()?;
        let ce: Vec<u32> = rls("ce").into_iter().filter(|r| *r != gr).collect();
        let mut hot = vec![gr];
        hot.extend(ce.first());
        let mut rest: Vec<u32> = Vec::new();
        for r in rls("nvenc").into_iter().chain(ce.iter().skip(1).copied()).chain(rls("nvdec")) {
            if !hot.contains(&r) && !rest.contains(&r) {
                rest.push(r);
            }
        }
        if base_chids == 0 {
            return None;
        }
        let fit = budget / base_chids as usize;
        if fit < hot.len() {
            return None;
        }
        rest.truncate(fit - hot.len());
        // The base-width selection is final. Spend only its spare budget on higher ChIDs;
        // do not recompute the runlist set at the wider width.
        let chids = (budget / (hot.len() + rest.len()))
            .min(chids.min(AUTO_CHIDS_MAX) as usize) as u32;
        let t = GuestTokens { hot, rest, chids };
        t.check().ok()?;
        Some(t)
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        let all: Vec<u32> = self.hot.iter().chain(&self.rest).copied().collect();
        for (i, r) in all.iter().enumerate() {
            if *r > TOKEN_RUNLIST_MAX || all[..i].contains(r) {
                return Err(format!("guest tokens: runlist {r} repeated or beyond RUNLIST_ID 22:16"));
            }
        }
        if self.hot.is_empty() {
            return Err("guest tokens: no runlist".into());
        }
        if self.chids == 0 || self.chids > 1 << TOKEN_VECTOR_BITS {
            return Err(format!("guest tokens: chids must be 1 to {} (VECTOR 11:0)", 1 << TOKEN_VECTOR_BITS));
        }
        if self.len() > MAX_TOKENS {
            return Err(format!(
                "guest tokens: {} tokens, at most {MAX_TOKENS} (SCM_MAX_FD: one eventfd each, one reply)",
                self.len()
            ));
        }
        Ok(())
    }

    pub fn runlists(&self) -> Vec<u32> {
        self.hot.iter().chain(&self.rest).copied().collect()
    }

    pub fn len(&self) -> usize {
        (self.hot.len() + self.rest.len()) * self.chids as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The tokens in registration order: the hot runlists interleaved per ChID, then the
    /// rest runlist by runlist, ChIDs ascending.
    pub fn values(&self) -> Vec<u32> {
        let hot = (0..self.chids).flat_map(|c| self.hot.iter().map(move |&r| guest_token(r, c)));
        let rest = self.rest.iter().flat_map(|&r| (0..self.chids).map(move |c| guest_token(r, c)));
        hot.chain(rest).collect()
    }
}

/// An unchanged automatic runlist selection plus optional exact guest-token values.
/// The base is always registered first; extras use only its remaining FD budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestTokenPlan {
    base: GuestTokens,
    extra_values: Vec<u32>,
}

impl GuestTokenPlan {
    /// Keep the automatic set unchanged when no sparse values were requested.
    pub fn base_only(base: GuestTokens) -> Self {
        Self { base, extra_values: Vec::new() }
    }

    /// Add valid exact `(runlist, chid)` values in priority order until `budget` is full.
    /// `budget` is the guest-token share of one vfio-user reply, after pool tokens and
    /// other eventfds (MSI re-arm and RPC head) have been reserved by the caller.
    /// Existing base values and repeated requests are deduplicated. Invalid requests
    /// fail even if an earlier request already used the last spare descriptor.
    pub fn with_extra_values(
        base: GuestTokens,
        reported_chids: u32,
        budget: usize,
        requested: &[(u32, u32)],
    ) -> Result<Self, String> {
        base.check()?;
        if budget > MAX_TOKENS || base.len() > budget {
            return Err(format!(
                "guest tokens: base {} and budget {budget} must fit one reply of {MAX_TOKENS} FDs",
                base.len()
            ));
        }
        if base.chids > reported_chids {
            return Err(format!(
                "guest tokens: base covers {} ChIDs but only {reported_chids} are reported",
                base.chids
            ));
        }
        let selected = base.runlists();
        let mut extra_values = Vec::new();
        for &(runlist, chid) in requested {
            if runlist > TOKEN_RUNLIST_MAX || !selected.contains(&runlist) {
                return Err(format!("guest tokens: sparse runlist {runlist} is not selected"));
            }
            if chid >= 1 << TOKEN_VECTOR_BITS || chid >= reported_chids {
                return Err(format!(
                    "guest tokens: sparse ChID {chid} is outside the 12-bit field or {reported_chids} reported channels"
                ));
            }
            let value = guest_token(runlist, chid);
            if chid < base.chids || extra_values.contains(&value) {
                continue;
            }
            if base.len() + extra_values.len() < budget {
                extra_values.push(value);
            }
        }
        Ok(Self { base, extra_values })
    }

    pub fn base(&self) -> &GuestTokens {
        &self.base
    }

    pub fn extra_values(&self) -> &[u32] {
        &self.extra_values
    }

    pub fn len(&self) -> usize {
        self.base.len() + self.extra_values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Registration order: every original base token, then the accepted sparse values.
    pub fn values(&self) -> Vec<u32> {
        let mut values = self.base.values();
        values.extend_from_slice(&self.extra_values);
        values
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_values() {
        assert_eq!(parse(""), Ok(None));
        assert_eq!(parse("0"), Ok(None));
        assert_eq!(parse("off"), Ok(None));
        assert_eq!(parse("on"), Ok(Some(DEFAULT_TOKENS)));
        assert_eq!(parse(" 16 "), Ok(Some(16)));
        assert_eq!(parse("253"), Ok(Some(253)));
        assert!(parse("254").unwrap_err().contains("SCM_MAX_FD"));
        assert!(parse("256").is_err());
        assert!(parse("many").is_err());
    }

    #[test]
    fn pool_tokens_are_never_doorbell_encodings() {
        // NV_CTRL_VF_DOORBELL: VECTOR 11:0, RUNLIST_ID 22:16; everything a guest or host
        // RM generates lies below 1 << 23.
        let highest_encoding = (0x7F << 16) | 0xFFF;
        assert!(TOKEN_BASE > highest_encoding);
        assert!(TOKEN_BASE as usize + MAX_TOKENS < u32::MAX as usize);
        assert!(!is_pool_token(highest_encoding, MAX_TOKENS));
        assert!(!is_pool_token(0x8003a, MAX_TOKENS));
        assert!(is_pool_token(TOKEN_BASE, 1));
        assert!(!is_pool_token(TOKEN_BASE + 1, 1));
    }

    /// A value of a channel is its own on its notifier page only if every other channel a
    /// ring of it rings keeps its notifier elsewhere.
    #[test]
    fn a_shared_value_is_own_only_off_the_other_channels_page() {
        let page = (false, 0x40080);
        let pages = |c: u32| match c {
            9 => Some(page),
            10 => Some((false, 0x40081)),
            11 => Some(page),
            _ => None,
        };
        assert!(own_on_page(9, &[9], page, pages));
        assert!(own_on_page(9, &[54], page, pages), "chid 54 has no notifier");
        assert!(own_on_page(9, &[9, 10], page, pages), "chid 10's entries are on its own page");
        assert!(!own_on_page(9, &[9, 11], page, pages), "chid 11 shares the page");
        assert!(!own_on_page(9, &[11], page, pages));
    }

    #[test]
    fn lowest_free_first_and_release() {
        let mut p = TokenPool::new(3);
        assert_eq!(p.assign(9), Some(TOKEN_BASE));
        assert_eq!(p.assign(2), Some(TOKEN_BASE + 1));
        // A channel keeps its token.
        assert_eq!(p.assign(9), Some(TOKEN_BASE));
        assert_eq!(p.assign(5), Some(TOKEN_BASE + 2));
        assert_eq!(p.assign(6), None, "exhausted");
        assert_eq!(p.chid(TOKEN_BASE + 1), Some(2));
        assert_eq!(p.token_of(5), Some(TOKEN_BASE + 2));
        assert_eq!(p.release(9), Some(TOKEN_BASE));
        assert_eq!(p.release(9), None);
        assert_eq!(p.chid(TOKEN_BASE), None, "released: a ring of it is stale");
        // The freed lowest slot is reused first (cheapest for KVM to match).
        assert_eq!(p.assign(6), Some(TOKEN_BASE));
        assert_eq!(p.assigned(), 3);
        assert_eq!(p.stats.peak, 3);
        // Outside the pool: never a channel.
        assert_eq!(p.chid(TOKEN_BASE + 3), None);
        assert_eq!(p.chid(2), None);
        assert!(p.summary().contains("3 offered"));
    }

    #[test]
    fn pool_is_bounded() {
        assert_eq!(TokenPool::new(1000).len(), MAX_TOKENS);
        assert_eq!(MAX_TOKENS, 253);
    }

    #[test]
    fn guest_tokens_check_and_order() {
        use super::{guest_token, GuestTokens};
        let set = |hot: &[u32], rest: &[u32], chids| GuestTokens { hot: hot.to_vec(), rest: rest.to_vec(), chids };
        let t = set(&[0, 1], &[7], 2);
        assert!(t.check().is_ok());
        assert_eq!(t.values(), vec![0x0, 0x10000, 0x1, 0x10001, 0x70000, 0x70001]);
        assert_eq!(guest_token(1, 15), 0x1000f);
        assert!(set(&[0], &[0], 4).check().is_err());
        assert!(set(&[128], &[], 4).check().is_err());
        assert!(set(&[0], &[], 0).check().is_err());
        assert!(set(&[0], &[], 4097).check().is_err());
        assert!(set(&[0, 1], &[2, 3, 7, 8], 51).check().is_err(), "306 > SCM_MAX_FD");
        // Never a pool token: the pool's bits 31:23 lie above RUNLIST_ID 22:16.
        let t = set(&[0], &[127], 1);
        for v in t.values() {
            assert!(!super::is_pool_token(v, super::MAX_TOKENS));
        }
        assert!(!super::is_pool_token(guest_token(127, 4095), super::MAX_TOKENS));
        let _ = GuestTokens::auto(&[], 48, 253);
    }

    /// The automatic set from TU106's device-info table as it is (chips/tu106/
    /// device-info.toml, the card's runlist ids): GR (0) and CE2 (8) interleaved, then NVENC
    /// (2), CE3 (9), CE4 (10); the NVDECs (1, 6, 7) do not fit 252 eventfds at 48 ChIDs.
    #[test]
    fn automatic_guest_tokens_follow_the_cards_runlists() {
        use super::GuestTokens;
        let d = crate::fixture::rtx2070().chip.data();
        let engines: Vec<(&str, u32, bool)> = d
            .device_info
            .engines
            .iter()
            .map(|e| (e.name.as_str(), e.runlist, e.host_driven == 1))
            .collect();
        let t = GuestTokens::auto(&engines, d.fifo.num_channels.value, 252).unwrap();
        assert_eq!(
            (t.hot.clone(), t.rest.clone(), t.chids, t.len()),
            (vec![0, 8], vec![2, 9, 10], 50, 250)
        );
        let v = t.values();
        assert_eq!(&v[..4], &[0x0, 0x8_0000, 0x1, 0x8_0001]);
        assert!(v.contains(&0x8_000f) && v.contains(&0x2_0024) && !v.contains(&0x1_0000));
        assert!(v.iter().all(|x| x >> super::TOKEN_RUNLIST_SHIFT <= super::TOKEN_RUNLIST_MAX));
        let all = GuestTokens::auto(&engines, 37, super::MAX_TOKENS).unwrap();
        assert_eq!(all.runlists(), vec![0, 8, 2, 9, 10, 1]);
    }

    /// The selection rule on the table of the E4 device, whose runlist ids were synthesized
    /// in table order: GR (0) and CE2 (1) interleaved, then NVENC (7), CE3 (2), CE4 (3); the
    /// NVDECs do not fit 253 eventfds at the base 48 ChIDs. With the pool's 64 fewer, only
    /// NVENC follows.
    #[test]
    fn automatic_guest_tokens_on_tu106() {
        use super::GuestTokens;
        let engines = [
            ("gr0", 0, true), ("ce0", 0, true), ("ce1", 0, true), ("ce2", 1, true),
            ("ce3", 2, true), ("ce4", 3, true), ("nvdec0", 4, true), ("nvdec1", 5, true),
            ("nvdec2", 6, true), ("nvenc0", 7, true), ("sec2", 8, true), ("sw", 0, false),
        ];
        let t = GuestTokens::auto(&engines, 512, 252).unwrap();
        assert_eq!((t.hot.clone(), t.rest.clone(), t.chids, t.len()), (vec![0, 1], vec![7, 2, 3], 50, 250));
        let v = t.values();
        assert_eq!(&v[..4], &[0x0, 0x10000, 0x1, 0x10001]);
        assert_eq!(v.iter().position(|&x| x == 0x1000f), Some(31), "the KMD's paging CE");
        assert_eq!(v.iter().position(|&x| x == 0x1a), Some(52), "a GR channel");
        assert_eq!(v.iter().position(|&x| x == 0x70024), Some(136), "NVENC");
        assert!(v.contains(&0x30), "runlist 0, ChID 48");
        assert!(!v.contains(&0x32), "ChID 50 stays trapped");
        let t = GuestTokens::auto(&engines, 512, 251).unwrap();
        assert_eq!((t.runlists(), t.chids, t.len()), (vec![0, 1, 7, 2, 3], 50, 250));
        let t = GuestTokens::auto(&engines, 512, 253 - 64 - 2).unwrap();
        assert_eq!((t.runlists(), t.chids, t.len()), (vec![0, 1, 7], 50, 150));
        assert!(t.values().contains(&0x30));
        assert!(GuestTokens::auto(&engines, 512, 50).is_none());

        // Four runlists fit at the base width throughout this boundary. Extend to 49
        // where possible; never drop the fourth runlist to obtain ChID 48.
        for budget in 192..=199 {
            let t = GuestTokens::auto(&engines, 512, budget).unwrap();
            assert_eq!(t.runlists(), vec![0, 1, 7, 2], "budget {budget}");
            assert_eq!(t.chids, if budget < 196 { 48 } else { 49 });
            assert_eq!(t.values().contains(&0x30), budget >= 196);
            assert!(t.len() <= budget);
        }
        let t = GuestTokens::auto(&engines, 512, 200).unwrap();
        assert_eq!((t.runlists(), t.chids, t.len()), (vec![0, 1, 7, 2], 50, 200));
        for (reported, runlists) in [(37, vec![0, 1, 7, 2, 3, 4]), (48, vec![0, 1, 7, 2, 3])] {
            let t = GuestTokens::auto(&engines, reported, 253).unwrap();
            assert_eq!(t.runlists(), runlists);
            assert_eq!(t.chids, reported);
            assert!(!t.values().contains(&0x30));
        }
        let t = GuestTokens::auto(&engines, 49, 253).unwrap();
        assert_eq!((t.runlists(), t.chids), (vec![0, 1, 7, 2, 3], 49));
        assert!(t.values().contains(&0x30));
        assert!(!t.values().contains(&0x31));
        // Every possible one-message budget retains exactly the runlists the 48-wide
        // selection would have chosen, and never declares more eventfds than allotted.
        let order = [0, 1, 7, 2, 3, 4, 5, 6];
        for budget in 0..=super::MAX_TOKENS {
            let t = GuestTokens::auto(&engines, 512, budget);
            if budget < 2 * super::AUTO_CHIDS as usize {
                assert!(t.is_none(), "budget {budget}");
            } else {
                let t = t.unwrap();
                assert_eq!(t.runlists(), order[..budget / super::AUTO_CHIDS as usize], "budget {budget}");
                assert!(t.len() <= budget, "budget {budget}");
            }
        }
    }

    #[test]
    fn sparse_values_spend_only_spare_fds_after_the_unchanged_base() {
        use super::{GuestTokenPlan, GuestTokens};
        let engines = [
            ("gr0", 0, true), ("ce2", 1, true), ("ce3", 2, true),
            ("ce4", 3, true), ("nvenc0", 7, true),
        ];
        let wanted = [(0, 55), (2, 56)];

        // No pool, one MSI-rearm FD: 253 - 1 = 252 guest-token FDs. The
        // five-runlist base uses 250; both observed values fit behind it.
        let base = GuestTokens::auto(&engines, 512, 252).unwrap();
        assert_eq!((base.runlists(), base.chids, base.len()), (vec![0, 1, 7, 2, 3], 50, 250));
        let old = base.values();
        let plan = GuestTokenPlan::with_extra_values(base, 512, 252, &wanted).unwrap();
        assert_eq!(plan.base().values(), old);
        assert_eq!(plan.extra_values(), &[0x37, 0x20038]);
        assert_eq!(&plan.values()[..old.len()], old.as_slice());
        assert_eq!(plan.len() + 1, super::MAX_TOKENS);

        // One fewer descriptor admits only the first requested extra. Neither
        // case can steal a base token or displace an engine/runlist.
        let base = GuestTokens::auto(&engines, 512, 251).unwrap();
        let plan = GuestTokenPlan::with_extra_values(base, 512, 251, &wanted).unwrap();
        assert_eq!(plan.extra_values(), &[0x37]);
        assert_eq!(plan.base().runlists(), vec![0, 1, 7, 2, 3]);
        assert_eq!(plan.len(), 251);
        let base = GuestTokens::auto(&engines, 512, 240).unwrap();
        let plan = GuestTokenPlan::with_extra_values(base, 512, 240, &wanted).unwrap();
        assert_eq!(plan.base().runlists(), vec![0, 1, 7, 2, 3]);
        assert!(plan.extra_values().is_empty(), "no FD may be taken from the fifth runlist");

        // With a 64-slot pool, MSI and RPC reservations, runlist 2 is absent
        // from the base; requesting it is refused rather than stealing a slot.
        let budget = super::MAX_TOKENS - 64 - 1 - 1;
        let base = GuestTokens::auto(&engines, 512, budget).unwrap();
        assert_eq!(base.runlists(), vec![0, 1, 7]);
        assert!(GuestTokenPlan::with_extra_values(base.clone(), 512, budget, &wanted).is_err());
        let plan = GuestTokenPlan::with_extra_values(base, 512, budget, &wanted[..1]).unwrap();
        assert_eq!(plan.extra_values(), &[0x37]);
        assert!(64 + 1 + 1 + plan.len() <= super::MAX_TOKENS);
    }

    #[test]
    fn sparse_plan_validates_fields_deduplicates_and_matches_base_at_every_budget() {
        use super::{GuestTokenPlan, GuestTokens};
        let engines = [
            ("gr0", 0, true), ("ce2", 1, true), ("ce3", 2, true),
            ("ce4", 3, true), ("nvenc0", 7, true),
        ];
        let base = GuestTokens::auto(&engines, 512, 252).unwrap();
        let plan = GuestTokenPlan::with_extra_values(
            base.clone(), 512, 252, &[(0, 5), (0, 55), (0, 55), (2, 56)],
        ).unwrap();
        assert_eq!(plan.extra_values(), &[0x37, 0x20038]);
        assert!(GuestTokenPlan::with_extra_values(base.clone(), 56, 252, &[(2, 56)]).is_err());
        assert!(GuestTokenPlan::with_extra_values(base.clone(), 512, 252, &[(0, 4096)]).is_err());
        assert!(GuestTokenPlan::with_extra_values(base.clone(), 512, 252, &[(128, 55)]).is_err());
        assert!(GuestTokenPlan::with_extra_values(base.clone(), 512, 252, &[(4, 55)]).is_err());
        assert!(GuestTokenPlan::with_extra_values(base.clone(), 512, 254, &[]).is_err());
        assert!(GuestTokenPlan::with_extra_values(base, 512, 249, &[]).is_err());

        for budget in 0..=super::MAX_TOKENS {
            let Some(base) = GuestTokens::auto(&engines, 512, budget) else { continue };
            let old = base.values();
            let mut wanted = vec![(0, 55)];
            if base.runlists().contains(&2) {
                wanted.push((2, 56));
            }
            let plan = GuestTokenPlan::with_extra_values(base.clone(), 512, budget, &wanted).unwrap();
            assert_eq!(plan.base(), &base, "budget {budget}");
            assert_eq!(&plan.values()[..old.len()], old.as_slice(), "budget {budget}");
            assert_eq!(plan.base().runlists(), base.runlists(), "budget {budget}");
            assert_eq!(plan.len(), plan.values().len(), "budget {budget}");
            assert!(plan.len() <= budget, "budget {budget}");
            assert!(plan.extra_values().iter().all(|v| !old.contains(v)), "budget {budget}");
        }
    }
}
