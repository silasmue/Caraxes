// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! Diagnostic decoder of the Windows KMD's runlist update, control 0x20801111
//! (docs/research/silent-acknowledgements-2026-10-13.md, "Control 0x20801111"). The device
//! acknowledges the control and applies nothing; this module only reads what the KMD listed,
//! for one `[diagnostic]` trace line per call (boot.rs).
//!
//! The request (40 bytes) names a class 0xB297 object, a Memory object and, inside that
//! memory, a table of 12-byte entries from offset 0 and a list of u16 entry indices at a
//! byte offset. Every length and offset is the guest's: the decoder reads through a callback
//! that sees only `[0, mem_len)` of the Memory object, decodes at most [`MAX_LIST`] list
//! positions and never trusts a count for a read.

/// `sizeof` of the control's parameters.
pub const PARAMS_SIZE: usize = 40;
/// One table entry.
pub const ENTRY_SIZE: u64 = 12;
/// List positions decoded per call; a longer list is cut and reported as capped.
pub const MAX_LIST: usize = 256;

/// The 40 bytes of a request, by offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    /// @0: handle of the class 0xB297 object.
    pub h_queue: u32,
    /// @4: a number handed to the submit step (meaning open).
    pub number: u32,
    /// @8: handle of the Memory object.
    pub h_memory: u32,
    /// @12: entries in the table at the start of the memory.
    pub entry_count: u32,
    /// @16: byte offset of the u16 index list in the memory.
    pub list_offset: u16,
    /// @20: length of the list.
    pub list_len: u32,
    /// @24: non-zero: the runlist is built from the list. @25, @26: flags (meaning open).
    pub flags: [u8; 3],
    /// @32: a value handed to the submit step (meaning open).
    pub value: u64,
}

impl Request {
    pub fn decode(p: &[u8]) -> Option<Self> {
        if p.len() != PARAMS_SIZE {
            return None;
        }
        let u32_at = |o: usize| u32::from_le_bytes(p[o..o + 4].try_into().unwrap());
        Some(Request {
            h_queue: u32_at(0),
            number: u32_at(4),
            h_memory: u32_at(8),
            entry_count: u32_at(12),
            list_offset: u16::from_le_bytes([p[16], p[17]]),
            list_len: u32_at(20),
            flags: [p[24], p[25], p[26]],
            value: u64::from_le_bytes(p[32..40].try_into().unwrap()),
        })
    }
}

/// One listed entry of the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub index: u16,
    /// @0: handle of a TSG or a channel; @4: its client.
    pub handle: u32,
    pub h_client: u32,
    /// @9 times 100 when @11 is set: the TSG timeslice in us.
    pub timeslice_us: Option<u32>,
    /// @8 times 100 when @10 is set: the per-context value.
    pub ctx_value: Option<u32>,
    /// The four bytes @8..@12 as they are.
    pub raw: [u8; 4],
}

/// One list position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listed {
    Entry(Entry),
    /// The index is not below the entry count, or its entry lies outside the memory.
    OutOfTable(u16),
}

/// What one call listed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Decoded {
    pub listed: Vec<Listed>,
    /// The list is longer than [`MAX_LIST`]; only the first [`MAX_LIST`] positions are here.
    pub capped: bool,
    /// The list leaves the memory: only the positions inside it are here.
    pub truncated: bool,
    /// Nothing could be read, and why.
    pub error: Option<&'static str>,
}

/// Decode the list of `r` from a Memory object of `mem_len` bytes. `read(off, buf)` reads
/// `buf.len()` bytes at byte `off` of that object and is only ever called for a range
/// inside `[0, mem_len)`.
pub fn decode_list(r: &Request, mem_len: u64, mut read: impl FnMut(u64, &mut [u8]) -> bool) -> Decoded {
    let mut d = Decoded::default();
    let off = u64::from(r.list_offset);
    if off >= mem_len {
        d.error = Some("the list offset lies outside the memory");
        return d;
    }
    let wanted = r.list_len as usize;
    d.capped = wanted > MAX_LIST;
    let fits = ((mem_len - off) / 2).min(MAX_LIST as u64) as usize;
    let n = wanted.min(MAX_LIST).min(fits);
    d.truncated = n < wanted.min(MAX_LIST);
    let mut list = [0u8; 2 * MAX_LIST];
    if n > 0 && !read(off, &mut list[..2 * n]) {
        d.error = Some("the list could not be read");
        return d;
    }
    for i in 0..n {
        let index = u16::from_le_bytes([list[2 * i], list[2 * i + 1]]);
        let at = u64::from(index) * ENTRY_SIZE;
        let mut e = [0u8; ENTRY_SIZE as usize];
        if u32::from(index) >= r.entry_count || at + ENTRY_SIZE > mem_len || !read(at, &mut e) {
            d.listed.push(Listed::OutOfTable(index));
            continue;
        }
        d.listed.push(Listed::Entry(Entry {
            index,
            handle: u32::from_le_bytes(e[0..4].try_into().unwrap()),
            h_client: u32::from_le_bytes(e[4..8].try_into().unwrap()),
            timeslice_us: (e[11] != 0).then(|| u32::from(e[9]) * 100),
            ctx_value: (e[10] != 0).then(|| u32::from(e[8]) * 100),
            raw: [e[8], e[9], e[10], e[11]],
        }));
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(r: &Request) -> Vec<u8> {
        let mut p = vec![0u8; PARAMS_SIZE];
        p[0..4].copy_from_slice(&r.h_queue.to_le_bytes());
        p[4..8].copy_from_slice(&r.number.to_le_bytes());
        p[8..12].copy_from_slice(&r.h_memory.to_le_bytes());
        p[12..16].copy_from_slice(&r.entry_count.to_le_bytes());
        p[16..18].copy_from_slice(&r.list_offset.to_le_bytes());
        p[20..24].copy_from_slice(&r.list_len.to_le_bytes());
        p[24..27].copy_from_slice(&r.flags);
        p[32..40].copy_from_slice(&r.value.to_le_bytes());
        p
    }

    /// A memory of `len` bytes with entries `(handle, client, [b8, b9, b10, b11])` from 0 and
    /// `list` at `list_off`; the reader panics on any range outside the memory.
    fn memory(len: usize, entries: &[(u32, u32, [u8; 4])], list_off: usize, list: &[u16]) -> Vec<u8> {
        let mut m = vec![0u8; len];
        for (i, (h, c, b)) in entries.iter().enumerate() {
            let o = i * 12;
            m[o..o + 4].copy_from_slice(&h.to_le_bytes());
            m[o + 4..o + 8].copy_from_slice(&c.to_le_bytes());
            m[o + 8..o + 12].copy_from_slice(b);
        }
        for (i, x) in list.iter().enumerate() {
            let o = list_off + 2 * i;
            if o + 2 <= len {
                m[o..o + 2].copy_from_slice(&x.to_le_bytes());
            }
        }
        m
    }

    fn run(r: &Request, m: &[u8]) -> Decoded {
        decode_list(r, m.len() as u64, |off, buf| {
            let off = off as usize;
            assert!(off + buf.len() <= m.len(), "read outside the memory: {off:#x}+{:#x}", buf.len());
            buf.copy_from_slice(&m[off..off + buf.len()]);
            true
        })
    }

    fn request() -> Request {
        Request {
            h_queue: 0xff00_8250,
            number: 7,
            h_memory: 0xff00_0100,
            entry_count: 3,
            list_offset: 0x400,
            list_len: 2,
            flags: [1, 0, 1],
            value: 0x1122_3344_5566_7788,
        }
    }

    #[test]
    fn the_request_round_trips_and_a_wrong_size_is_refused() {
        let r = request();
        assert_eq!(Request::decode(&params(&r)), Some(r));
        assert_eq!(Request::decode(&params(&r)[..39]), None);
        assert_eq!(Request::decode(&[0u8; 41]), None);
    }

    #[test]
    fn a_list_names_entries_with_their_flagged_values() {
        let entries = [
            (0xff0e_0000, 0xc1d0_002c, [5, 4, 1, 1]),
            (0xff0e_0001, 0xc1d0_0030, [9, 160, 0, 1]),
            (0xff04_0010, 0xc1d0_0034, [3, 7, 1, 0]),
        ];
        let m = memory(0x8000, &entries, 0x400, &[2, 0]);
        let d = run(&request(), &m);
        assert_eq!((d.capped, d.truncated, d.error), (false, false, None));
        assert_eq!(
            d.listed,
            vec![
                Listed::Entry(Entry { index: 2, handle: 0xff04_0010, h_client: 0xc1d0_0034, timeslice_us: None, ctx_value: Some(300), raw: [3, 7, 1, 0] }),
                Listed::Entry(Entry { index: 0, handle: 0xff0e_0000, h_client: 0xc1d0_002c, timeslice_us: Some(400), ctx_value: Some(500), raw: [5, 4, 1, 1] }),
            ]
        );
    }

    #[test]
    fn an_index_outside_the_table_is_named_not_read() {
        let m = memory(0x8000, &[(1, 2, [0; 4])], 0x400, &[0, 3, 0xffff]);
        let mut r = request();
        r.entry_count = 3;
        r.list_len = 3;
        let d = run(&r, &m);
        assert!(matches!(d.listed[0], Listed::Entry(_)));
        assert_eq!(&d.listed[1..], &[Listed::OutOfTable(3), Listed::OutOfTable(0xffff)]);
        // An entry count beyond the memory does not widen the read either.
        r.entry_count = u32::MAX;
        let small = memory(0x800, &[(1, 2, [0; 4])], 0x400, &[0, 0xab]);
        r.list_len = 2;
        assert_eq!(run(&r, &small).listed[1], Listed::OutOfTable(0xab));
    }

    #[test]
    fn a_list_that_leaves_the_memory_is_truncated() {
        // Three positions fit before the end; the guest asks for 100.
        let m = memory(0x406, &[(1, 2, [0; 4])], 0x400, &[0, 0, 0]);
        let mut r = request();
        r.list_len = 100;
        let d = run(&r, &m);
        assert_eq!((d.listed.len(), d.truncated, d.capped, d.error), (3, true, false, None));
        // One odd byte left: nothing fits.
        let m = memory(0x401, &[], 0x400, &[]);
        let d = run(&r, &m);
        assert_eq!((d.listed.len(), d.truncated, d.error), (0, true, None));
    }

    #[test]
    fn an_offset_beyond_the_memory_reads_nothing() {
        let m = memory(0x300, &[(1, 2, [0; 4])], 0, &[]);
        let d = decode_list(&request(), m.len() as u64, |_, _| panic!("no read expected"));
        assert_eq!(d.error, Some("the list offset lies outside the memory"));
        assert!(d.listed.is_empty());
        // The same at the exact end.
        let mut r = request();
        r.list_offset = 0x300;
        let d = decode_list(&r, m.len() as u64, |_, _| panic!("no read expected"));
        assert!(d.error.is_some());
    }

    #[test]
    fn a_long_list_is_capped() {
        let list: Vec<u16> = vec![0; 600];
        let m = memory(0x8000, &[(1, 2, [0; 4])], 0x400, &list);
        let mut r = request();
        r.list_len = u32::MAX;
        let d = run(&r, &m);
        assert_eq!((d.listed.len(), d.capped, d.truncated), (MAX_LIST, true, false));
    }

    #[test]
    fn a_failed_read_is_an_error_not_a_guess() {
        let d = decode_list(&request(), 0x8000, |_, _| false);
        assert_eq!(d.error, Some("the list could not be read"));
        assert!(d.listed.is_empty());
    }
}
