// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The RTX 2070 as the unit tests see it: the TU106 chip, the built-in board data
//! and the captured config space; the RTX 5060 Ti (GB206) the same way.

use crate::board::Board;
use crate::chip::{self, Chip};
use crate::config::ConfigSpace;
use crate::rpc::StaticIdentity;

const DUMP: &str = include_str!("../../../vfio/reference/rtx2070/config-space.txt");
pub const DUMP_GB206: &str =
    include_str!("../../../vfio/reference/gb206/gpu-0000_01_00.0/config-space.txt");

/// Minimal IFR v3 directory and PCI header for the BAR0 and parser tests.
/// The offsets are arbitrary. There is no executable payload.
pub fn prom_window() -> Vec<u8> {
    let mut window = vec![0; 1 << 20];
    window[..4].copy_from_slice(b"NVGI");
    window[5] = 3;
    window[8] = 0x20;
    window[0x20..0x24].copy_from_slice(&0x1000u32.to_le_bytes());
    window[0x2000..0x2004].copy_from_slice(b"RFRD");
    window[0x2008..0x200C].copy_from_slice(&0x4000u32.to_le_bytes());
    let image = &mut window[0x4000..];
    image[..2].copy_from_slice(&[0x55, 0xAA]);
    image[0x18] = 0x40;
    image[0x40..0x44].copy_from_slice(b"PCIR");
    image[0x44..0x48].copy_from_slice(&[0xDE, 0x10, 0x02, 0x1F]);
    image[0x50] = 1;
    image[0x80..0x86].copy_from_slice(&[0xFF, 0xB8, b'B', b'I', b'T', 0]);
    window.copy_within(..0x4200, 0x80000);
    window[0xFFFFC..].fill(0xFF);
    window
}

pub struct Fixture {
    pub chip: &'static dyn Chip,
    pub board: Board,
    dump: &'static str,
    /// The capture of the board's `ids_from`, when it has one.
    ids: Option<&'static str>,
}

pub fn rtx2070() -> Fixture {
    Fixture {
        chip: chip::by_name("tu106").unwrap(),
        board: Board::load("rtx2070").unwrap(),
        dump: DUMP,
        ids: None,
    }
}

pub fn rtx5060ti() -> Fixture {
    Fixture {
        chip: chip::by_name("gb206").unwrap(),
        board: Board::load("rtx5060ti").unwrap(),
        dump: DUMP_GB206,
        ids: None,
    }
}

/// The costume (llm/design/vfio/costume-5060.md): the TU106 chip and config layout under the
/// RTX 5060 Ti's PCI ids (board data `rtx5060ti-on-tu106`, ids from the GB206 capture).
pub fn rtx5060ti_on_tu106() -> Fixture {
    Fixture {
        chip: chip::by_name("tu106").unwrap(),
        board: Board::load("rtx5060ti-on-tu106").unwrap(),
        dump: DUMP,
        ids: Some(DUMP_GB206),
    }
}

impl Fixture {
    pub fn config(&self) -> ConfigSpace {
        crate::config::for_board_with_ids(self.dump, self.ids, &self.board).unwrap()
    }

    /// The identity `main` builds for `fb_bytes` ("Leandro VFIO RTX 2070-<size>").
    pub fn identity(&self, fb_bytes: u64) -> StaticIdentity {
        StaticIdentity::new(
            self.chip.data(),
            &self.board,
            self.config().ids(),
            &self.board.name,
            fb_bytes,
        )
    }
}
