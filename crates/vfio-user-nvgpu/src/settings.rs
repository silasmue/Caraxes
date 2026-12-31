// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! The device's environment in one table: every variable it reads, by class.
//!
//! Vm::switches supplies the guest and VMM defaults. What host execution needs is on with
//! `--host-exec` (a mode, not an OS): the shadow VA spaces, GPA DMA, the interrupt page,
//! the hybrid doorbell reactor, the BAR1 pool, the host boost. Pure emulation keeps the
//! trapped paths. The classes:
//! - [`Class::Knob`]: the tuning options. With the command line's VRAM size
//!   (`--profile`/`--fb-mib`) and `--display` there are five.
//! - [`Class::Open`]: switches kept as they are until an A/B decides them (the run note
//!   `runs-2026-09-30/flags/NOTE.md` names the A/B each one needs).
//! - [`Class::Diag`]: diagnostics and overrides for bring-up; not tuning.
//! - [`Class::Input`]: facts the launcher passes.
//!
//! Startup rejects unknown LVFIO_ variables before applying defaults.

/// What a variable is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Knob,
    Open,
    Diag,
    Input,
}

/// A variable the device reads.
#[derive(Clone, Copy, Debug)]
pub struct Var {
    pub name: &'static str,
    pub class: Class,
    /// The value when unset, as the log shows it.
    pub default: &'static str,
    pub what: &'static str,
}

const fn var(name: &'static str, class: Class, default: &'static str, what: &'static str) -> Var {
    Var {
        name,
        class,
        default,
        what,
    }
}

use Class::{Diag, Input, Knob, Open};

/// Every variable the device reads.
pub const VARS: &[Var] = &[
    // The knobs (with `--profile`/`--fb-mib` and `--display`).
    var("LVFIO_COMPRESSION", Knob, "slice where the host grants it", "off or slice: real compression per VM slice (D16b)"),
    var("LVFIO_DOORBELL_POLL", Knob, "hybrid with --host-exec, else off", "off, hybrid or spin: how the doorbell reactor waits (latency against a core)"),
    var("LVFIO_BAR1_POOL_MIB", Knob, "8 to 32 with --host-exec, by the VRAM", "the BAR1 pool in MiB, 0 for none: the host BAR1 this VM takes beside its windows"),
    // Kept as they are until an A/B decides them.
    var("LEA_OWN_TABLES", Open, "off", "1: shadow VA spaces on page tables the device writes itself, and every invalidate finished before the guest goes on (owntables.rs; needs CAP_SYS_ADMIN, Turing)"),
    var("LEA_UVM", Open, "off", "1: managed memory on demand: the guest's nvidia-uvm serves the page faults of its channels (uvmhost.rs, mirror/faults.rs; needs LEA_OWN_TABLES and the host module leandro_uvm)"),
    var("LVFIO_ZCULL_BIND", Open, "off", "1: the guest's ZCULL context-switch binding applied to its host GR context (Windows Fire Strike: TDRs, zcull-bind-2026-10-13.md)"),
    var("LVFIO_WIN_ACKS", Open, "off", "1: four controls the KMD needs acknowledged (Windows)"),
    var("LVFIO_WIN_DISPLAY_QUERIES", Open, "off", "1: the KMD's display queries answered (Windows)"),
    var("LVFIO_RUSD", Open, "off", "1: the RM user shared data page kept as GSP-RM keeps it (Windows)"),
    var("LVFIO_LPWR_2806_OK", Open, "off", "1: LPWR 0x2806 answered NV_OK (Windows)"),
    var("LVFIO_SYSMEM_GPU_CACHE", Open, "0", "1: guest RAM is mapped GPU cacheable where the guest PTE is not volatile, and the guest's L2 write-backs and invalidates on software channels reach the card (A/B open; each cacheable map evicts the card's whole L2; refused on a card whose L2 does not write through)"),
    var("LVFIO_RPC_IOEVENTFD", Open, "1", "the GSP queue head as an ioeventfd, except with LVFIO_HOST_CONTROL_OFFLOCK=1 (Windows); 0: it traps"),
    var("LVFIO_HOST_CONTROL_OFFLOCK", Open, "0", "1: experimental ordered A612/A613 host controls outside Device; 615 and 620, MsgqV2 trapped head only"),
    var("LVFIO_SECCOMP", Open, "log", "1: a system call the running device does not need is refused; log: only logged by the kernel; 0: no filter (confine.rs)"),
    var("LVFIO_GR_INTERLEAVE_LOW", Open, "0", "1: the desktop comes before every graphics group of the guest, and those get 4 ms slices; host driver 620 or later; measured with two Windows VMs, not yet with very many groups"),
    // Diagnostics and overrides.
    var("LVFIO_DUMPABLE", Diag, "off", "1: a debugger can attach and a crash can write a core file, which holds the guest's RAM"),
    var("LVFIO_PROFILE", Diag, "off", "1: the per-device profile (SIGUSR2 and exit dumps)"),
    var("LVFIO_PROFILE_OUT", Diag, "beside the trace", "the profile's dump prefix"),
    var("LVFIO_TRACE_ACCESSES", Diag, "0", "0, 1 or bar0:<lo>-<hi>: which trapped accesses the trace lists"),
    var("LVFIO_TRACE_MAX_MIB", Diag, "8192", "the trace ends at this many MiB, 0 for no limit"),
    var("LVFIO_FLIGHT", Diag, "off", "<file>: the last two million moments with their time stamps, written at the end"),
    var("LVFIO_SOAK_SECS", Diag, "60", "the soak line's interval, 0 for none"),
    var("LVFIO_RECORD_HOST", Diag, "off", "<file>: every host-RM answer as a recorded-controls line"),
    var("LVFIO_ACK_UNANSWERED", Diag, "off", "1: every unanswered control gets NV_OK (Windows production still sets it)"),
    var("LVFIO_WIN_EXCEPT", Diag, "none", "<hex,...>: controls left to the dispatcher (bisect)"),
    var("LVFIO_HOST_ABI", Diag, "the running driver", "610 or 615: the host layouts, overriding the running driver"),
    // Facts from the launcher.
    var("LEA_ROOT", Input, ".", "the root the default paths are relative to"),
    var("LVFIO_GUEST_RAM_BYTES", Input, "unset", "the guest's RAM size: registered RAM gets one linear IOVA offset"),
];

/// The 0 or 1 of `name`; `None`: unset.
pub fn switch(name: &str) -> Result<Option<bool>, String> {
    match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Ok(v) if v.trim() == "0" => Ok(Some(false)),
        Ok(v) if v.trim() == "1" => Ok(Some(true)),
        other => Err(format!("{name}={other:?}: expected 0 or 1")),
    }
}

/// The variable `name`, if the device reads it.
pub fn lookup(name: &str) -> Option<&'static Var> {
    VARS.iter().find(|v| v.name == name)
}

/// The environment the device sees: its `LVFIO_` and `LEA_` variables.
pub fn environment() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(k, _)| {
            ["LVFIO_", "LEA_"]
                .iter()
                .any(|p| k.starts_with(p))
        })
        .collect()
}

/// The value of `name` in `env`.
fn get<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

/// `NAME=value` of each variable of `class` set in `env`, in table order.
pub fn set_of(env: &[(String, String)], class: Class) -> Vec<String> {
    VARS.iter()
        .filter(|v| v.class == class)
        .filter_map(|v| get(env, v.name).map(|x| format!("{}={x}", v.name)))
        .collect()
}

/// The knob `name` as the log shows it: `NAME=value` when set, else its default.
pub fn knob(env: &[(String, String)], name: &str) -> String {
    match (get(env, name).filter(|x| !x.is_empty()), lookup(name)) {
        (Some(x), _) => format!("{name}={x} (set)"),
        (None, Some(v)) => format!("{name}={} (default)", v.default),
        (None, None) => format!("{name} (unknown)"),
    }
}

/// The `LVFIO_` variables in `env` the device does not read: launcher
/// settings (the launchers pass their whole environment) or a misspelled name.
pub fn unread(env: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<String> = env
        .iter()
        .map(|(k, _)| k)
        .filter(|k| k.starts_with("LVFIO_") && lookup(k).is_none())
        .cloned()
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(kv: &[(&str, &str)]) -> Vec<(String, String)> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The whole-string `"LVFIO_*"` and `"LEA_*"` literals of the crate's sources outside
    /// this file: the names the device reads (every read names its variable so).
    fn literals() -> std::collections::BTreeSet<String> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&root, &mut files);
        let mut names = std::collections::BTreeSet::new();
        for f in files {
            if f.ends_with("settings.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&f).unwrap();
            for prefix in ["\"LVFIO_", "\"LEA_"] {
                for (at, _) in text.match_indices(prefix) {
                    let rest = &text[at + 1..];
                    let len = rest
                        .bytes()
                        .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
                        .count();
                    if rest.as_bytes().get(len) == Some(&b'"') {
                        names.insert(rest[..len].to_string());
                    }
                }
            }
        }
        names
    }

    /// Every name the sources read is in the table, every table entry is read.
    #[test]
    fn the_table_is_the_sources_list() {
        let lits = literals();
        for n in &lits {
            assert!(lookup(n).is_some(), "{n} is read but not in settings::VARS");
        }
        for v in VARS {
            assert!(
                lits.contains(v.name),
                "{} is in settings::VARS but never read",
                v.name
            );
        }
    }

    #[test]
    fn names_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for n in VARS.iter().map(|v| v.name) {
            assert!(seen.insert(n), "{n} twice");
        }
    }

    /// At most five tuning knobs: the three variables here, the VRAM size and `--display` on
    /// the command line.
    #[test]
    fn at_most_five_knobs() {
        let knobs: Vec<&str> = VARS
            .iter()
            .filter(|v| v.class == Knob)
            .map(|v| v.name)
            .collect();
        assert_eq!(
            knobs,
            [
                "LVFIO_COMPRESSION",
                "LVFIO_DOORBELL_POLL",
                "LVFIO_BAR1_POOL_MIB"
            ]
        );
    }

    #[test]
    fn launcher_variables_and_typos_are_named_as_unread() {
        let e = env(&[
            ("LVFIO_MEM", "8G"),
            ("LVFIO_BAR1_POOL_MB", "32"),
            ("LVFIO_PROFILE", "1"),
            ("LEA_ROOT", "/x"),
        ]);
        assert_eq!(unread(&e), ["LVFIO_BAR1_POOL_MB", "LVFIO_MEM"]);
    }

    #[test]
    fn knobs_show_their_value_or_default_and_classes_their_set_members() {
        let e = env(&[
            ("LVFIO_DOORBELL_POLL", "spin"),
            ("LVFIO_PROFILE", "1"),
            ("LVFIO_SECCOMP", "1"),
        ]);
        assert_eq!(
            knob(&e, "LVFIO_DOORBELL_POLL"),
            "LVFIO_DOORBELL_POLL=spin (set)"
        );
        assert_eq!(
            knob(&e, "LVFIO_COMPRESSION"),
            "LVFIO_COMPRESSION=slice where the host grants it (default)"
        );
        assert_eq!(
            knob(&env(&[("LVFIO_COMPRESSION", "")]), "LVFIO_COMPRESSION"),
            knob(&e, "LVFIO_COMPRESSION")
        );
        assert_eq!(set_of(&e, Diag), ["LVFIO_PROFILE=1"]);
        assert_eq!(set_of(&e, Open), ["LVFIO_SECCOMP=1"]);
        assert!(set_of(&e, Input).is_empty());
    }
}

/// Optional fields preserve provenance even when a file repeats a default.
#[derive(Default, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vm {
    pub guest: Option<String>,
    pub vmm: Option<String>,
    pub display: Option<String>,
    pub vram_mib: Option<u64>,
    pub memory_mib: Option<u64>,
    pub vcpus: Option<u8>,
    pub disk: Option<std::path::PathBuf>,
    pub network: Option<String>,
    /// The starter's: the host ports of `network = "user"`.
    pub ssh_port: Option<u16>,
    pub rdp_port: Option<u16>,
    /// "virtio" is a VM of the other version, which the starter runs without this program.
    pub device: Option<String>,
}

impl Vm {
    pub fn load(path: Option<&std::path::Path>) -> anyhow::Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let vm: Self = toml::from_str(&std::fs::read_to_string(path)?)?;
        let valid = match vm.network() {
            "none" | "user" => true,
            mode => mode.strip_prefix("tap:").is_some_and(|tap| {
                (1..=15).contains(&tap.len()) && !tap.starts_with(['.', '-'])
                    && tap.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            }),
        };
        anyhow::ensure!(valid, "network must be user, tap:<name> or none");
        anyhow::ensure!(
            matches!(vm.device.as_deref(), None | Some("vfio")),
            "this program is for device = \"vfio\""
        );
        anyhow::ensure!(
            matches!(vm.guest.as_deref(), None | Some("linux" | "windows")),
            "guest must be linux or windows"
        );
        anyhow::ensure!(
            matches!(vm.vmm.as_deref(), None | Some("cloud-hypervisor" | "qemu")),
            "vmm must be cloud-hypervisor or qemu"
        );
        anyhow::ensure!(
            matches!(vm.display.as_deref(), None | Some("on" | "off")),
            "display must be on or off"
        );
        anyhow::ensure!(
            vm.vcpus != Some(0)
                && [vm.memory_mib, vm.vram_mib]
                    .into_iter()
                    .flatten()
                    .all(|n| (1..=1048576).contains(&n)),
            "invalid CPU count or memory size"
        );
        Ok(vm)
    }

    pub fn network(&self) -> &str {
        self.network.as_deref().unwrap_or("user")
    }

    pub fn windows(&self) -> bool {
        self.guest.as_deref() == Some("windows")
    }

    pub fn ram(&self) -> u64 {
        self.memory_mib.unwrap_or(6144) << 20
    }

    pub fn switches(&self, module: bool) -> Vec<(&'static str, String)> {
        let win = self.windows();
        let qemu = self.vmm.as_deref() == Some("qemu");
        let uvm = !win && module;
        // The sets the tests and docs/performance.md ran with. Absence preserves the
        // low-level parser's defaults (some switches are presence-sensitive).
        [
            ("LVFIO_COMPRESSION", Some("slice")), // real compression per VM
            ("LVFIO_BAR1_POOL_MIB", (win && qemu).then_some("16")), // smaller Windows QEMU pool
            ("LEA_OWN_TABLES", uvm.then_some("1")),    // fault handling needs private tables
            ("LEA_UVM", uvm.then_some("1")),           // Linux host module serves managed faults
            ("LVFIO_RUSD", win.then_some("1")),        // keep shared RM data current
            ("LVFIO_WIN_DISPLAY_QUERIES", win.then_some("1")), // KMD display discovery
            ("LVFIO_WIN_ACKS", win.then_some("1")),    // acknowledge required KMD controls
            ("LVFIO_LPWR_2806_OK", win.then_some("1")), // power-management probe
            ("LVFIO_ACK_UNANSWERED", win.then_some("1")), // tolerate unknown KMD calls
            (
                "LVFIO_WIN_EXCEPT",
                win.then_some("2080a70a,2080a709,2080a801,2080a02f,20803c01,2080a612,2080a613"),
            ), // dispatch these controls
            ("LVFIO_HOST_CONTROL_OFFLOCK", win.then_some("1")), // ordered A612/A613 outside device lock
        ]
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k, v.to_owned())))
        .chain([("LVFIO_GUEST_RAM_BYTES", self.ram().to_string())])
        .collect()
    }
}

#[cfg(test)]
mod profiles {
    use super::*;
    #[test]
    fn gate_sets() {
        let common = "GUEST_RAM_BYTES=6442450944";
        let fast = "COMPRESSION=slice";
        let windows = "RUSD=1 WIN_DISPLAY_QUERIES=1 WIN_ACKS=1 LPWR_2806_OK=1 ACK_UNANSWERED=1 WIN_EXCEPT=2080a70a,2080a709,2080a801,2080a02f,20803c01,2080a612,2080a613 HOST_CONTROL_OFFLOCK=1";
        for (guest, vmm, extra) in [
            ("linux", "cloud-hypervisor", fast.to_owned()),
            ("linux", "qemu", fast.to_owned()),
            ("windows", "cloud-hypervisor", format!("{windows} {fast}")),
            ("windows", "qemu", format!("{windows} {fast} BAR1_POOL_MIB=16")),
        ] {
            let vm = Vm {
                guest: Some(guest.into()),
                vmm: Some(vmm.into()),
                ..Vm::default()
            };
            for module in [false, true] {
                let mut expected: Vec<_> = format!("{common} {extra}")
                    .split_whitespace()
                    .map(|s| format!("LVFIO_{s}"))
                    .collect();
                if module && guest == "linux" {
                    expected.extend(["LEA_OWN_TABLES=1".into(), "LEA_UVM=1".into()]);
                }
                let mut actual: Vec<_> = vm
                    .switches(module)
                    .into_iter()
                    .map(|(k, v)| {
                        assert!(lookup(k).is_some());
                        format!("{k}={v}")
                    })
                    .collect();
                expected.sort();
                actual.sort();
                assert_eq!(actual, expected);
            }
        }
    }
}
