// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The GSP message queues and RPCs of a hostile guest, through the boot model as a doorbell
//! runs them (super).

use super::{beside, literals, rounds, Rng};
use crate::boot::tests::{
    alloc_request, booter_load, control_request, goe_import, guest_615, Guest615, CMD_HEAD, MSGQ_TAIL,
};
use crate::boot::BootModel;
use crate::msgq::v2::{MAX_RPC_SIZE, NVDM_TYPE_GMCAPI, NVDM_TYPE_RM_RPC};
use crate::msgq::{checksum32, QueueMemory, RpcHeader};
use crate::rpc;
use crate::ver::common as v;

/// The largest reply to one request: the parameters' cap and the fixed part before them.
const MAX_REPLY: usize = crate::boot::MAX_REQUEST;
/// The payload bytes of a record at the maxRpcSize cap, which a continuation may follow.
const FULL: usize = MAX_RPC_SIZE - v::RPC_HEADER_SIZE;

/// The handles the guest's requests name: real objects among them.
const HANDLES: [u32; 9] =
    [0, 0xc1e0_0007, 0xcaf0_0000, 0xcaf0_0001, 0xcaf0_0002, 0xcaf0_0006, 0xcaf1_0000, 0xcaf2_0000, u32::MAX];
const CLIENT: u32 = HANDLES[1];

/// A 615 guest with a client, a device, a subdevice, a VA space, the event buffers and a
/// channel (chid 5), so that a request finds objects to act on.
fn guest(tag: &str) -> Guest615 {
    let mut g = Guest615::boot(tag);
    goe_import(&mut g);
    for (h, class, params) in [(CLIENT, 0u32, 8usize), (0xcaf0_0000, 0x80, 56), (0xcaf0_0001, 0x2080, 4), (0xcaf2_0000, 0x90f1, 48)] {
        g.rpc(rpc::FN_GSP_RM_ALLOC, &alloc_request(CLIENT, h, class, &vec![0; params]));
    }
    g.rpc(rpc::FN_GSP_RM_ALLOC, &alloc_request(CLIENT, 0xcaf1_0000, 0xc46f, &channel(5)));
    assert!(g.b.ctrl.channels.channels().any(|c| c.chid == 5));
    g
}

/// The parameters of a graphics channel `chid` with its USERD in the FB.
fn channel(chid: u32) -> Vec<u8> {
    use nvrm_sys::{RmAbi, V610 as Abi};
    let mut p = vec![0u8; <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_SIZE as usize];
    let userd = <Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem;
    for (o, x) in [
        (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_flags, 1 << 21 | (chid / 8) << 12 | (chid % 8) << 8),
        (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_gpFifoEntries, 32),
        (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_engineType, 1),
        (<Abi as RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_hVASpace, 0xcaf2_0000),
        (userd + v::MEM_DESC_BASE, 0x20_0000),
        (userd + v::MEM_DESC_ADDRESS_SPACE, v::ADDR_FBMEM),
    ] {
        p[o..o + 4].copy_from_slice(&x.to_le_bytes());
    }
    p
}

/// The guest still gets its answers.
fn answers(g: &mut Guest615) {
    for _ in 0..80 {
        // Replies the full status queue held come first.
        let (notes, el) = g.rpc(rpc::FN_GET_GSP_STATIC_INFO, &[]);
        if let Some((st, info)) = Guest615::reply(&el, rpc::FN_GET_GSP_STATIC_INFO) {
            assert!(st != rpc::NV_OK || !info.is_empty(), "{notes:?}");
            return;
        }
    }
    panic!("no answer any more");
}

/// Every reply fits the cap.
fn bounded(elements: &[(u32, Vec<u8>)]) {
    assert!(elements.iter().map(|e| e.1.len()).sum::<usize>() <= MAX_REPLY + 0x2_0000);
}

/// Every RPC function and the first GMCAPI commands, with payloads from nothing to a slot.
#[test]
fn a_payload_of_any_length_is_answered() {
    let mut rng = Rng::new(0x5407);
    let mut g = guest("hostile-short");
    for _ in 0..rounds(1) {
        for function in 0..=300u32 {
            for len in [0usize, 1, 3, 4, 7, 8, 11, 12, 16, 20, 23, 24, 31, 32, 39, 40, 55, 56, 57, 64, 4000] {
                // The full set for the functions the device serves, two lengths for the rest.
                if rpc::function_name(function) == "?" && len != 0 && len != 40 {
                    continue;
                }
                let p = rng.odd_bytes(len);
                bounded(&g.rpc(function, &p).1);
            }
        }
        for command in 0x1_0000..0x1_0010u32 {
            for len in [0usize, 1, 8, 16, 64, 900] {
                let h = crate::gmcapi::Header {
                    command,
                    size: if rng.one_in(4) { rng.odd_u32() } else { len as u32 },
                    sequence: rng.u64(),
                    request_or_status: rng.odd_u32(),
                };
                let mut body = h.encode().to_vec();
                body.extend(rng.odd_bytes(len));
                bounded(&g.send(NVDM_TYPE_GMCAPI, &body).1);
            }
        }
    }
    answers(&mut g);
}

/// Every control command the sources name, on several objects, with parameters cut short,
/// too long, or not as long as the request says.
#[test]
fn controls_take_any_parameters() {
    let mut rng = Rng::new(0xC0117);
    let mut g = guest("hostile-ctrl");
    let commands = literals(8);
    assert!(commands.contains(&0x2080_1801) && commands.len() > 500, "{}", commands.len());
    const SIZES: [usize; 16] = [0, 1, 3, 4, 7, 8, 12, 16, 24, 40, 64, 112, 256, 1000, 4096, 12_000];
    for _ in 0..rounds(1) {
        for &cmd in &commands {
            for k in 0..3 {
                let size = if k == 0 { 0 } else { rng.pick(&SIZES) };
                let p = rng.odd_bytes(size);
                let mut r = control_request(rng.pick(&HANDLES[..2]), rng.pick(&HANDLES), cmd, &p);
                if rng.one_in(4) {
                    let said = rng.odd_u32();
                    r[v::RM_CONTROL_PARAMS_SIZE..][..4].copy_from_slice(&said.to_le_bytes());
                }
                bounded(&g.rpc(rpc::FN_GSP_RM_CONTROL, &r).1);
            }
        }
    }
    answers(&mut g);
}

/// Allocations of every class the sources name, registrations, duplicates and frees with any
/// parameters, then doorbells to whatever channels came of them.
#[test]
fn allocations_take_any_parameters() {
    let mut rng = Rng::new(0xA110C);
    let mut g = guest("hostile-alloc");
    let classes = literals(4);
    assert!(classes.contains(&0xc46f) && classes.contains(&0x90f1), "{}", classes.len());
    for _ in 0..rounds(1) {
        for &class in &classes {
            for size in [0, rng.below(16) as usize, rng.below(600) as usize] {
                let p = rng.odd_bytes(size);
                let mut r = alloc_request(rng.pick(&HANDLES[..2]), rng.pick(&HANDLES), class, &p);
                r[v::RM_ALLOC_H_PARENT..][..4].copy_from_slice(&rng.pick(&HANDLES).to_le_bytes());
                if rng.one_in(4) {
                    r[v::RM_ALLOC_PARAMS_SIZE..][..4].copy_from_slice(&rng.odd_u32().to_le_bytes());
                }
                bounded(&g.rpc(rpc::FN_GSP_RM_ALLOC, &r).1);
            }
        }
        for i in 0..400u32 {
            let (function, p) = match rng.below(5) {
                // A channel with some fields of its parameters changed.
                0 | 1 => {
                    let mut p = channel(rng.below(8) as u32);
                    for _ in 0..rng.below(4) {
                        let o = rng.below(p.len() as u64 / 8) as usize * 8;
                        p[o..o + 8].copy_from_slice(&rng.odd_u64().to_le_bytes());
                    }
                    let class = rng.pick(&[0xc46f, 0xc36f]);
                    (rpc::FN_GSP_RM_ALLOC, alloc_request(CLIENT, 0xcaf3_0000 + i, class, &p))
                }
                // A memory registration: an odd length, adjustment, count or address.
                2 => {
                    let l = crate::gspmem::am_layout();
                    let n = rng.below(5);
                    let mut p = vec![0u8; l.ptes + 8 * n as usize];
                    for (o, x) in [(0, CLIENT), (4, 0xcaf0_0000), (8, 0xcaf4_0000 + i), (12, rng.pick(&[0x81, 0x82, 0x83]))] {
                        p[o..o + 4].copy_from_slice(&x.to_le_bytes());
                    }
                    p[20..24].copy_from_slice(&rng.odd_u32().to_le_bytes());
                    let length = if rng.one_in(2) { 0x1000 * n } else { rng.odd_u64() };
                    p[32..40].copy_from_slice(&length.to_le_bytes());
                    let said = if rng.one_in(4) { rng.odd_u32() } else { (n as u32) << 16 };
                    p[l.pte_desc..][..4].copy_from_slice(&said.to_le_bytes());
                    for k in 0..n as usize {
                        let pfn = if rng.one_in(4) { rng.odd_u64() } else { 0x88a00 + rng.below(0x81) };
                        p[l.ptes + 8 * k..][..8].copy_from_slice(&pfn.to_le_bytes());
                    }
                    (crate::gspmem::FN_ALLOC_MEMORY, p)
                }
                k => {
                    let p: Vec<u8> = (0..7).flat_map(|_| rng.pick(&HANDLES).to_le_bytes()).collect();
                    (if k == 3 { rpc::FN_FREE } else { rpc::FN_DUP_OBJECT }, p)
                }
            };
            bounded(&g.rpc(function, &p).1);
            // The doorbell of a channel that may be there, or not.
            let token = if rng.one_in(8) { rng.odd_u32() } else { rng.below(8) as u32 };
            g.b.write32(0x00BB_0090, token, &g.mem);
        }
        // The event ring the guest set up, now with registrations of its own.
        g.b.display_tick(&g.mem);
    }
    answers(&mut g);
}

/// A channel whose USERD the guest puts into the device's private pages: neither the clear of
/// a new channel's USERD nor a doorbell writes there.
#[test]
fn a_channel_on_a_private_page_writes_nothing() {
    let mut g = guest("hostile-userd");
    let private = 0x300_0000u64;
    assert!(g.b.fb.write(private, &[0xA5; 0x2000]));
    g.b.fb.set_private(vec![(private, private + 0x2000)]);
    let mut p = channel(6);
    let base = <nvrm_sys::V610 as nvrm_sys::RmAbi>::ALLOC_CHANNEL_PARAMS_OFF_userdMem + v::MEM_DESC_BASE;
    for (i, at) in [private, private + 0x1000, private - 0x100, private + 0x1F00].into_iter().enumerate() {
        p[base..base + 8].copy_from_slice(&at.to_le_bytes());
        g.rpc(rpc::FN_GSP_RM_ALLOC, &alloc_request(CLIENT, 0xcaf3_0000 + i as u32, 0xc46f, &p));
        assert!(g.b.ctrl.channels.channels().any(|c| c.chid == 6));
        g.b.write32(0x00BB_0090, 6, &g.mem);
        let mut page = [0u8; 0x2000];
        assert!(g.b.fb.read(private, &mut page));
        assert!(page.iter().all(|x| *x == 0xA5), "USERD {at:#x}");
        let free: Vec<u8> = [CLIENT, 0xcaf0_0000, 0xcaf3_0000 + i as u32, 0].iter().flat_map(|w| w.to_le_bytes()).collect();
        g.rpc(rpc::FN_FREE, &free);
    }
}

/// The first request a 615 guest sends (`GMCAPI_CMD_GSP_INIT`), captured, with bytes changed.
#[test]
fn a_changed_init_request_is_parsed_or_refused() {
    let mut rng = Rng::new(0x1417);
    let mut g = Guest615::boot("hostile-init");
    let slot = std::fs::read("../../caraxes/runs/guest-driver-2026-09-24/615.71.09/linked/gmcapi-gsp-init-slot0.bin").unwrap();
    let size = u32::from_le_bytes(slot[16..20].try_into().unwrap()) as usize;
    let request = &slot[24..24 + size];
    for i in 0..rounds(400) as u64 {
        let mut r = request.to_vec();
        for _ in 0..rng.below(4) + 1 {
            let o = rng.below(r.len() as u64 / 4) as usize * 4;
            r[o..o + 4].copy_from_slice(&rng.odd_u32().to_le_bytes());
        }
        if rng.one_in(3) {
            r.truncate(rng.below(size as u64) as usize);
        }
        // The header stays a request of this command.
        if r.len() >= crate::gmcapi::HEADER_SIZE {
            let h = crate::gmcapi::Header {
                command: crate::gmcapi::CMD_GSP_INIT,
                size: (r.len() - crate::gmcapi::HEADER_SIZE) as u32,
                sequence: 2 + i,
                request_or_status: rng.pick(&[0, 64, crate::gmcapi::GSP_INIT_MAX_RESPONSE as u32, u32::MAX]),
            };
            r[..crate::gmcapi::HEADER_SIZE].copy_from_slice(&h.encode());
        }
        bounded(&g.send(NVDM_TYPE_GMCAPI, &r).1);
    }
    answers(&mut g);
}

fn header(function: u32, length: usize, sequence: u32) -> RpcHeader {
    RpcHeader { length: length as u32, sequence, ..RpcHeader::event(function, 0) }
}

/// Requests split over continuation records: too many, too few, of the wrong length, with
/// other requests between them, and with sizes that no reply could carry.
#[test]
fn continuation_records_of_any_length_stay_bounded() {
    let mut rng = Rng::new(0xC047);
    let mut g = guest("hostile-cont");
    for i in 0..rounds(300) {
        let function = rng.pick(&[
            rpc::FN_GSP_RM_CONTROL,
            rpc::FN_GSP_RM_ALLOC,
            crate::gspmem::FN_ALLOC_MEMORY,
            rpc::FN_CONTINUATION_RECORD,
            rpc::FN_CONTINUATION_RECORD,
            rpc::FN_CONTINUATION_RECORD,
        ]);
        let len = match function {
            rpc::FN_CONTINUATION_RECORD => rng.pick(&[0, 1, 4096, FULL]),
            _ => FULL,
        };
        let mut p = rng.odd_bytes(len);
        let said = rng.pick(&[FULL as u32, 80_000, 200_000, 4 << 20, 1 << 30, u32::MAX]);
        let l = crate::gspmem::am_layout();
        for (f, o, x) in [
            (rpc::FN_GSP_RM_CONTROL, v::RM_CONTROL_PARAMS_SIZE, said),
            (rpc::FN_GSP_RM_ALLOC, v::RM_ALLOC_PARAMS_SIZE, said),
            (crate::gspmem::FN_ALLOC_MEMORY, l.pte_desc, said << 16),
        ] {
            if f == function {
                p[o..o + 4].copy_from_slice(&x.to_le_bytes());
            }
        }
        let mut body = header(function, v::RPC_HEADER_SIZE + len, i as u32).encode().to_vec();
        body.extend(p);
        bounded(&g.send(NVDM_TYPE_RM_RPC, &body).1);
        assert!(g.b.pending_bytes() <= MAX_REPLY + FULL, "{}", g.b.pending_bytes());
    }
    answers(&mut g);
}

/// Queue elements with any framing, and any value in the pointer registers. A queue the
/// device gave up on is linked again.
#[test]
fn elements_with_any_framing_never_reach_a_panic() {
    let mut rng = Rng::new(0xE1E3);
    let (mut links, mut failed) = (0, 0);
    for round in 0..rounds(12) {
        let mut g = Guest615::boot(&format!("hostile-frame-{round}"));
        links += 1;
        for _ in 0..200 {
            let len = rng.pick(&[0usize, 1, 24, 32, 100, 4072, 4073, 9000]);
            let mut raw = vec![0u8; (24 + len).next_multiple_of(4096)];
            let mut said = [0x4D43_5450, 24 + len as u32, 0xC000_0001, 0x2510_DE7E, len as u32, 0];
            if rng.one_in(3) {
                said[3] = 0x2610_DE7E;
            }
            for _ in 0..rng.below(3) {
                let k = rng.below(6) as usize;
                said[k] = if k == 1 || k == 4 { rng.below(0x3000) as u32 } else { rng.odd_u32() };
            }
            for (k, w) in said.iter().enumerate() {
                raw[4 * k..4 * k + 4].copy_from_slice(&w.to_le_bytes());
            }
            let body = &mut raw[24..24 + len];
            if len >= 32 {
                let n = if rng.one_in(3) { rng.odd_u32() as usize } else { len };
                body[..32].copy_from_slice(&header(rng.below(240) as u32, n, rng.u32()).encode());
                let rest = rng.odd_bytes(len - 32);
                body[32..].copy_from_slice(&rest);
                for _ in 0..rng.below(2) {
                    let o = rng.below(8) as usize * 4;
                    body[o..o + 4].copy_from_slice(&rng.odd_u32().to_le_bytes());
                }
            }
            let qm = QueueMemory::new(&g.mem, &g.pages);
            g.cpu.raw(&qm, &raw);
            // Mostly the true head; sometimes more elements than were written, or nonsense.
            let head = match rng.below(40) {
                0 => rng.odd_u32(),
                1 => g.cpu.write_ptr + rng.below(8) as u32,
                _ => g.cpu.write_ptr,
            };
            g.b.write32(CMD_HEAD, head, &g.mem);
            let tail = if rng.one_in(8) { rng.odd_u32() } else { g.b.read32(0x0011_0C80).unwrap() };
            g.b.write32(MSGQ_TAIL, tail, &g.mem);
            if g.b.queue_failed() {
                failed += 1;
                break;
            }
        }
    }
    assert!(failed > 0 && links > failed / 2, "{failed} of {links}");
}

/// The ring rewritten by another vCPU while the device reads it.
#[test]
fn a_ring_that_changes_under_the_device_is_read_once() {
    let mut g = guest("hostile-race");
    let (mut rng, mut vcpu) = (Rng::new(0x4ACE), Rng::new(0x4ACF));
    let ring = 0x88a0_0000u64 + 0x2000;
    let mut request = control_request(CLIENT, 0xcaf0_0001, 0x2080_1801, &[0; 4096]);
    request.resize(9000, 0);
    let body = {
        let mut b = header(rpc::FN_GSP_RM_CONTROL, 32 + request.len(), 1).encode().to_vec();
        b.extend(request);
        b
    };
    let Guest615 { b, mem, pages, cpu, .. } = &mut g;
    let mem = &*mem;
    // The lengths and the first words of any slot of the command ring.
    let write = || {
        let at = ring + 0x1000 * vcpu.below(63) + 4 * vcpu.below(24);
        mem.write(at, &(vcpu.odd_u32() & 0xFFFF).to_le_bytes());
    };
    beside(write, || {
        for _ in 0..rounds(1500) {
            let qm = QueueMemory::new(mem, pages);
            cpu.send(&qm, NVDM_TYPE_RM_RPC, &body);
            b.write32(CMD_HEAD, cpu.write_ptr, mem);
            let head = b.read32(0x0011_0C80).unwrap();
            b.write32(MSGQ_TAIL, head, mem);
            if b.queue_failed() {
                // As the guest does: a new Booter-Load, a new queue.
                cpu.write_ptr = 0;
                b.write32(CMD_HEAD, 0, mem);
                mem.write(0x88a0_1000, &cpu.hdr.encode());
                booter_load(b, mem);
                if rng.one_in(2) {
                    b.write32(MSGQ_TAIL, 0, mem);
                }
            }
        }
    });
}

/// The queue arguments and headers of the 615 transport, at every field an odd value.
#[test]
fn a_615_link_with_any_arguments_is_made_or_refused() {
    let mut rng = Rng::new(0x1149);
    let f = crate::fixture::rtx2070();
    let (mem, path) = guest_615("hostile-link");
    let _ = std::fs::remove_file(path);
    let page = |pa: u64| {
        let mut b = vec![0u8; 4096];
        assert!(mem.read(pa, &mut b));
        b
    };
    // Libos arguments, RMARGS, the queue's page table and the command queue's header.
    let good: Vec<(u64, Vec<u8>)> =
        [0x0769_d000, 0x0769_e000, 0x88a0_0000, 0x88a0_1000].map(|pa| (pa, page(pa))).to_vec();
    let mut linked = 0;
    for _ in 0..rounds(300) {
        for (pa, b) in &good {
            assert!(mem.write(*pa, b));
        }
        for _ in 0..rng.below(3) + 1 {
            let (pa, span) = rng.pick(&[(0x0769_d000, 256), (0x0769_e000, 80), (0x0769_e010, 56), (0x88a0_0000, 1032), (0x88a0_1000, 32)]);
            let at = pa + 4 * rng.below(span / 4);
            let v = match rng.below(4) {
                0 => mem.read_u32(at).unwrap().wrapping_add(rng.below(17) as u32).wrapping_sub(8),
                1 => rng.below(0x90) as u32 * 0x1000 + rng.pick(&[0, 1, 0xFFF]),
                _ => rng.odd_u32(),
            };
            assert!(mem.write(at, &v.to_le_bytes()));
        }
        let _g = crate::ver::TestGuest::pin(None);
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(4 << 30), f.identity(4 << 30));
        b.write32(CMD_HEAD, 0, &mem);
        booter_load(&mut b, &mem);
        for head in [1, 2, rng.odd_u32()] {
            b.write32(CMD_HEAD, head, &mem);
        }
        linked += b.queues_linked() as usize;
    }
    assert!(linked > 20, "{linked}");
}

/// The same for message queue v0 (610 and older): the arguments, the header, the write
/// pointer in shared memory, and elements with a good and a bad checksum.
#[test]
fn a_v0_queue_with_any_header_and_elements_is_served_or_refused() {
    let mut rng = Rng::new(0x0610);
    let f = crate::fixture::rtx2070();
    let mut linked = 0;
    for round in 0..rounds(150) {
        let _g = crate::ver::TestGuest::pin(rng.pick(&[None, Some(crate::ver::GuestAbi::V570), Some(crate::ver::GuestAbi::V610)]));
        let (mem, _, base, path) = crate::msgq::tests::queue_fixture(&format!("hostile-v0-{round}"));
        let _ = std::fs::remove_file(path);
        let mut b = BootModel::new(f.chip, crate::fb::FbLayout::plain(1 << 30), f.identity(1 << 30));
        let (libos, rmargs) = (base + 0x90000, base + 0x91000);
        mem.write(libos, &u64::from_be_bytes(*b"\0\0RMARGS").to_le_bytes());
        mem.write(libos + 8, &rmargs.to_le_bytes());
        let args = [base, 129, 0x1000, 0x41000];
        for (i, a) in args.iter().enumerate() {
            let a = match rng.below(12) {
                0 => rng.odd_u64(),
                1 => a.wrapping_add(rng.below(0x2000)).wrapping_sub(0x1000),
                _ => *a,
            };
            mem.write(rmargs + 8 * i as u64, &a.to_le_bytes());
        }
        if rng.one_in(6) {
            mem.write(base + 8 * rng.below(129), &rng.odd_u64().to_le_bytes());
        }
        let mut h = crate::msgq::TxHeader::standard(0x40000).encode();
        if rng.one_in(3) {
            let o = rng.below(8) as usize * 4;
            h[o..o + 4].copy_from_slice(&rng.odd_u32().to_le_bytes());
        }
        mem.write(base + 0x1000, &h);
        b.write32(0x0011_0040, libos as u32, &mem);
        b.write32(0x0011_0044, (libos >> 32) as u32, &mem);
        let mut slot = 0u32;
        for seq in 0..12u32 {
            let at = if rng.one_in(2) { 0x10usize } else { 0x30 };
            let len = rng.pick(&[0usize, 8, 40, 72, 928, 3900]);
            let mut raw = vec![0u8; 0x1000];
            let said = if rng.one_in(4) { rng.odd_u32() as usize } else { 32 + len };
            raw[at..at + 32].copy_from_slice(&header(rng.below(240) as u32, said, seq).encode());
            let end = (at + 32 + len).min(0x1000);
            let body = rng.odd_bytes(end - at - 32);
            raw[at + 32..end].copy_from_slice(&body);
            let seq_off = if at == 0x10 { 12 } else { 0x24 };
            raw[seq_off..seq_off + 4].copy_from_slice(&seq.to_le_bytes());
            if !rng.one_in(6) {
                let whole = (at + said.min(0x1000 - at)).next_multiple_of(8).min(0x1000);
                let sum = checksum32(&raw[..whole]);
                let o = if at == 0x10 { 8 } else { 0x20 };
                raw[o..o + 4].copy_from_slice(&sum.to_le_bytes());
            }
            mem.write(base + 0x2000 + 0x1000 * slot as u64, &raw);
            slot = (slot + 1) % 63;
            let to = if rng.one_in(16) { rng.odd_u32() } else { slot };
            mem.write(base + 0x1010, &to.to_le_bytes());
            b.write32(CMD_HEAD, 0, &mem);
        }
        linked += b.queues_linked() as usize;
        assert!(b.pending_bytes() <= MAX_REPLY);
    }
    assert!(linked > 20, "{linked}");
}
