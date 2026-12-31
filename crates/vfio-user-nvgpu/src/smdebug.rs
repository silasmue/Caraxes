// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The guest's shader debugger sessions (`GT200_DEBUGGER`, class 0x83DE).
//!
//! CUDA makes one per context. After a shader fault it reads what each shader core reported
//! (`READ_ALL_SM_ERROR_STATES`), and the error the program gets comes from there: a misaligned
//! address, a trap, an illegal instruction. Only the card's firmware has that state, so the
//! session exists on the host as well, on the host's copy of the guest's compute object
//! (mirror.rs `sm_attach`), and these controls go to it with the host's channel in place of the
//! guest's. The rest of the debugger's controls (suspend, single step, memory access) stays
//! refused.

use std::collections::BTreeMap;

/// `GT200_DEBUGGER` (cl83de.h).
pub const CLASS: u32 = 0x83DE;
pub const SET_EXCEPTION_MASK: u32 = 0x83DE_0309;
/// Parameters of the controls that name their target channel in the first word
/// (ctrl83dedebug.h): the size of the struct, the same in every version from 580 to 620.
const TARGETED: &[(u32, usize)] = &[
    (0x83DE_030B, 56),   // READ_SINGLE_SM_ERROR_STATE
    (0x83DE_030C, 4824), // READ_ALL_SM_ERROR_STATES
    (0x83DE_030F, 8),    // CLEAR_SINGLE_SM_ERROR_STATE
    (0x83DE_0310, 8),    // CLEAR_ALL_SM_ERROR_STATES
];

/// Whether `cmd` with these parameters goes to the host session, and the channel it names.
pub fn target(cmd: u32, params: &[u8]) -> Option<u32> {
    let &(_, size) = TARGETED.iter().find(|(c, _)| *c == cmd)?;
    (params.len() == size).then(|| word(params, 0))
}

/// `NV83DE_ALLOC_PARAMETERS`: the client whose object is debugged (0: the caller's), and the object.
pub fn host_params(object: u32) -> [u8; 12] {
    let mut p = [0u8; 12];
    p[8..].copy_from_slice(&object.to_le_bytes());
    p
}

fn word(p: &[u8], at: usize) -> u32 {
    p.get(at..at + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
}

/// A guest session: the engine object it looks at, and the exceptions it asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Session {
    pub object: (u32, u32),
    pub mask: Option<u32>,
}

/// The guest's sessions by `(client, handle)`; as many as the guest has handles (limits.rs).
#[derive(Default)]
pub struct Sessions(BTreeMap<(u32, u32), Session>);

impl Sessions {
    pub fn alloc(&mut self, h_client: u32, h_object: u32, params: &[u8]) -> Session {
        let client = match word(params, 4) {
            0 => h_client,
            c => c,
        };
        let s = Session { object: (client, word(params, 8)), mask: None };
        self.0.insert((h_client, h_object), s);
        s
    }

    pub fn get(&self, h_client: u32, h_object: u32) -> Option<Session> {
        self.0.get(&(h_client, h_object)).copied()
    }

    pub fn set_mask(&mut self, h_client: u32, h_object: u32, params: &[u8]) -> Option<Session> {
        let s = self.0.get_mut(&(h_client, h_object))?;
        s.mask = Some(word(params, 0));
        Some(*s)
    }

    /// Forget a session, or all of a client. The session, when no other one looks at its object.
    pub fn free(&mut self, h_client: u32, h_object: u32) -> Option<Session> {
        if h_client == h_object {
            self.0.retain(|(c, _), _| *c != h_client);
            return None;
        }
        let gone = self.0.remove(&(h_client, h_object))?;
        (!self.0.values().any(|s| s.object == gone.object)).then_some(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_error_state_goes_to_the_host() {
        let mut p = vec![0u8; 4824];
        p[..4].copy_from_slice(&0x5c00_0019u32.to_le_bytes());
        assert_eq!(target(0x83DE_030C, &p), Some(0x5c00_0019));
        assert_eq!(target(0x83DE_030C, &p[..4820]), None);
        assert_eq!(target(0x83DE_0310, &[7, 0, 0, 0, 36, 0, 0, 0]), Some(7));
        // SUSPEND_CONTEXT, READ_MEMORY and the single step stay refused.
        for cmd in [0x83DE_0317, 0x83DE_0315, 0x83DE_0314, 0x83DE_0307] {
            assert_eq!(target(cmd, &p), None);
        }
    }

    #[test]
    fn a_session_ends_with_its_last_handle() {
        let mut s = Sessions::default();
        let own = [0, 0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0];
        assert_eq!(s.alloc(1, 20, &own), Session { object: (1, 9), mask: None });
        let other = [0, 0, 0, 0, 1, 0, 0, 0, 9, 0, 0, 0];
        assert_eq!(s.alloc(2, 21, &other).object, (1, 9));
        assert_eq!(s.set_mask(1, 20, &[3, 0, 0, 0]).unwrap().mask, Some(3));
        assert_eq!(s.set_mask(1, 99, &[3, 0, 0, 0]), None);
        assert_eq!(s.free(1, 20), None); // the other client still looks at the object
        assert_eq!(s.free(2, 21).unwrap().object, (1, 9));
        s.alloc(1, 20, &own);
        s.free(1, 1);
        assert_eq!(s.get(1, 20), None);
        assert_eq!(host_params(0x8000_0010)[4..], [0, 0, 0, 0, 0x10, 0, 0, 0x80]);
    }
}
