// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
//! `vfio-user-nvgpu`: serve the synthetic GPU (by default the RTX 2070: board data
//! `rtx2070`, chip `tu106`, driver 610.57.04) on a vfio-user socket, or check a
//! running server from the client side.
//!
//! One process serves one VM. The client is Cloud Hypervisor's `--user-device`
//! (docs/vfio/vfio-user.md); the run recipe is in llm/history/kickoff-2026-09-23.md.

mod doctor;
use vfio_user_nvgpu::settings::{self, Vm};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{bail, Context, Result};
use nvrm_abi::naming;
use vfio_user::Server;
use vfio_user_nvgpu::bar0::Bar0;
use vfio_user_nvgpu::board::{Board, BOARDS};
use vfio_user_nvgpu::boot::BootModel;
use vfio_user_nvgpu::chip::{self, Chip};
use vfio_user_nvgpu::compslice;
use vfio_user_nvgpu::config::{self as pci_config, ConfigSpace};
use vfio_bindings::bindings::vfio::VFIO_PCI_BAR0_REGION_INDEX;
use vfio_user_nvgpu::device::{
    doorbell_token_sub_regions,
    doorbell_value_sub_regions, irqs,
    msi_rearm_sub_region, region_size, regions_with_pages,
    rpc_head_sub_region, rpc_ioeventfd_requested, RPC_IOEVENTFD_ENV,
    spawn_token_reader_hooked, Bar0Areas, Bar1Area, Bar2Region,
    Device, GuestRam, Routes, SharedDevice, NV_XVE_CYA_2,
};
use vfio_user_nvgpu::display::fe_page::FePage;
use vfio_user_nvgpu::fb::FbLayout;
use vfio_user_nvgpu::hostmem::HostMemory;
use vfio_user_nvgpu::hostrm::HostRmClient;
use vfio_user_nvgpu::intr::IntrShared;
use vfio_user_nvgpu::intr_page::{self, IntrPage, PageHook};
use vfio_user_nvgpu::privilege::Privilege;
use vfio_user_nvgpu::profile;
use vfio_user_nvgpu::rpc::StaticIdentity;
use vfio_user_nvgpu::selftest;
use vfio_user_nvgpu::tokens;
use vfio_user_nvgpu::trace::Trace;
use vfio_user_nvgpu::ver;

const USAGE: &str = "\
vfio-user-nvgpu doctor [--vm vm.toml] [--socket path] [--gpu dddd:bb:ss.f] [--allow-untested-gpu] [--rom-dir dir]
vfio-user-nvgpu [--vm vm.toml] [--gpu dddd:bb:ss.f] [--allow-untested-gpu] [--rom-dir dir] --socket <path> [--trace <file>] [--board-data <name|file>] [--chip <chip>]
                [--config <dump>] [--rom <rom.bin>] [--vbios <image>] [--vbios-version <v>]
                [--boot-model] [--fb-mib <n>] [--board <name>] [--host-rm] [--sm-version <m.n>]
                [--reserve-vram [--reserve-slot <n>]] [--register-guest-ram | --identity-dma-table] [--dma-ranges <file>]
                [--host-exec] [--profile <size>] [--display]
                [--guest-abi <570|580|595|610|615|620>] [--bar0-registers <file|none>]
                [--persist <file>] [--fb-slice <device>]
vfio-user-nvgpu --print-name [--board-data <name|file>] [--board <name>] [--fb-mib <n> | --profile <size>]
vfio-user-nvgpu --selftest <socket> [--board-data <name|file>] [--chip <chip>] [--config <dump>]

  --socket   vfio-user socket to create (a stale socket file is removed). When the client closes the
             connection, a client connecting within 2 s gets the device reset (a VMM reboot);
             otherwise the device frees its host state and exits
  --trace    access log file (default: none; the summary always goes to stderr)
  --board-data  board data: a built-in board (rtx2070, rtx5060ti, rtx5060ti-on-tu106: the 5060 Ti's PCI identity
             and name on the TU106, llm/design/vfio/costume-5060.md) or a boards/*.toml-shaped file (default: rtx2070)
  --sm-version  report SM version <major>.<minor> in every GR info answer instead of the chip's (the
             SM-version rungs of llm/design/vfio/costume-ladder.md; the silicon does not change)
  --chip     the chip to present, tu106 or gb206 (or a costume-ladder chip: tu104, ga106, ad106, gh100) (default: the board's, tu106 for rtx2070, gb206 for rtx5060ti)
  --config   lspci -xxxx dump of the card (default: the board's, vfio/reference/rtx2070/config-space.txt)
  --rom      PCI-visible ROM image for the expansion ROM region (default: the board's, vfio/reference/rtx2070/rom.bin)
  --vbios    image served through the BAR0 PROM window at its own offsets (default: the
             --rom image); it starts with 55 AA or, like the card's window, with an IFR
             header that leads to the PCI image chain
  --vbios-version  VBIOS version NN.NN.NN.NN.NN of the static info (default: the board's, 90.06.3D.00.76)
  --boot-model  attach the boot model (falcons, GFW/fuse/FB-size/WPR2 registers, GSP message queues)
  --fb-mib   framebuffer size the guest is told, in MiB (default: 4096)
  --fb-slice  keep the framebuffer in a slice of the VRAM of a host that runs nova: /dev/nova-slice
             (llm/design/vfio/nova-host.md; with --boot-model, not with --host-rm)
  --profile  the same as --fb-mib, as a size: 4G, 4GiB, 1333M, 1333MiB or MiB (a vGPU type such as
             4Q is refused: resolve it with nvrm-client --bin vgpuprofile first)
  --board    the personality in the guest name (default: the board's, RTX 2070, giving Leandro VFIO RTX 2070-4G)
  --print-name  print the guest-visible name these flags give and exit
  --host-rm  open the host RM (/dev/nvidiactl, unprivileged client) and forward the forwardable RPCs
  --reserve-vram  hold the profile's size of host VRAM at a fixed address at the top of the host FB
             heap for the device's life and give the guest FB addresses inside it (E5b,
             llm/design/vfio/memory-model.md); refused when the host would keep less than 1 GiB free
  --reserve-slot <n>  place the reservation n profile sizes below the top (P20: one slot per
             VM, 2 MiB aligned) and nowhere else; default: the highest free slot
  --register-guest-ram  register guest RAM with the host RM in 1 GiB chunks at DMA_MAP and translate
             every guest DMA address through the resulting IOVA table (needs CAP_SYS_ADMIN
             permitted: file capability cap_sys_admin+p, or start with sudo -n)
  --identity-dma-table  publish an identity table (IOVA = GPA) instead, without host registration
  --dma-ranges  file the table is written to, in leandro_dma_range's ranges= format
  --host-exec  execute on the physical GPU (E5b part 2, llm/design/vfio/execution.md): the FB is the
             reserved VRAM through BAR1 windows, the guest's channels get host mirror channels bound
             to the guest's page tables at their first doorbell, GR0/CE non-stall events become guest
             interrupts; implies --boot-model, --host-rm, --reserve-vram and --register-guest-ram
  --display  present the display engine (llm/design/vfio/display-ab.md): the display fuse reads 0,
             the display controls are answered from chips/<chip>/display.toml and the board's
             [display] connectors, each connector backed by a DisplayPort sink model; without
             it the device is headless (fuse 1), as in E0-E5
  --selftest connect to a running server and verify the E0 device model
  --persist  file for the settings a real card keeps across resets and power cycles (the ECC
             and MIG modes of a chip that models them, src/families): read at start, where the
             pending settings take effect, and written at every change
  --guest-abi  pin the guest driver's GSP ABI (default: none): 570
             (nova-core), 580 (nvdriver), 595 (experiment), 610, 615 (also the 617 Windows
             guest) or 620 (also 621); anything else is refused (fail closed). Without a pin the guest chooses:
             every build serves all of them and reads the guest's from its GSP boot (RMARGS
             magic 'GSP ' from 615 on, then the driver version the guest announces; the first
             queue element's frame for 610, 570 or 580;
             llm/research/one-abi-binary-2026-09-28.md)
  --bar0-registers  the physical card's captured BAR0 registers (bar0.rs CapturedRegisters),
             answering reads of offsets no model owns and nothing latched, traced `captured`
             (default: the newest bar0-registers-*.txt beside the board's config capture;
             none: no table). A comma-separated list merges several captures, e.g. that file
             and falcon-pmu-sec2-2026-09-25.txt. A missing or malformed file, or one whose NV_PMC_BOOT_0 is not
             the presented chip's, leaves no table (those reads stay 0)
Configuration: --vm selects guest and VMM defaults for host execution. With --host-exec every host channel runs on a
  shadow VA space, guest DMA addresses are GPAs, and the interrupt page, the hybrid
  doorbell reactor, the guest-token ioeventfds, a BAR1 pool of 8 to 32 MiB (2 to 8 windows
  of 4 MiB beside it; both follow the VM's VRAM) and the host clock boost are on; pure emulation keeps the trapped paths.
  The knobs, besides --profile/--fb-mib and --display:
  LVFIO_COMPRESSION=off|slice  real compression per VM slice (D16b; default on where
             the host grants it, slice refuses to start without it)
  LVFIO_DOORBELL_POLL=off|hybrid|spin  how the doorbell reactor waits (default hybrid
             with --host-exec, off without; off is refused with the interrupt page)
  LVFIO_BAR1_POOL_MIB=<n>  the BAR1 pool, an even 2-128 MiB, 0 for none (default 32
             with --host-exec; llm/design/vfio/bar1-pool.md)
  The open switches (kept until an A/B decides them) and the diagnostics are listed in
  src/settings.rs. At start the device logs its effective configuration in one block
  (\"config:\" lines) and rejects unknown LVFIO_ names.
Paths default relative to LEA_ROOT or the current directory.";

struct Args {
    vm: Vm,
    vm_path: Option<PathBuf>,
    doctor: bool,
    gpu: Option<String>,
    allow_untested: bool,
    socket: Option<PathBuf>,
    trace: Option<PathBuf>,
    board_data: Board,
    chip: &'static dyn Chip,
    config: PathBuf,
    rom: PathBuf,
    vbios: Option<PathBuf>,
    boot_model: bool,
    fb_mib: u64,
    fb_slice: Option<PathBuf>,
    board: String,
    host_rm: bool,
    display: bool,
    reserve_vram: bool,
    reserve_slot: Option<u32>,
    register_guest_ram: bool,
    identity_dma_table: bool,
    dma_ranges: Option<PathBuf>,
    host_exec: bool,
    selftest: Option<PathBuf>,
    print_name: bool,
    /// The pinned guest ABI (`None`: the guest chooses).
    guest_abi: Option<vfio_user_nvgpu::ver::GuestAbi>,
    /// The captured BAR0 table (`None`: no table).
    bar0_registers: Option<PathBuf>,
}

/// The guest ABI as the start-up log names it: the pin, or that the guest chooses.
fn describe_guest_abi(pin: Option<ver::GuestAbi>) -> String {
    match pin {
        Some(g) => format!("{g}, pinned (--guest-abi)"),
        None => "chosen by the guest (570, 580, 610, 615 or 620; 610 until its GSP boot shows it)".to_string(),
    }
}

/// How long the server spins at most after an access through shared memory
/// (vendor/vfio-user-rs/src/bar_shmem.rs). Longer than the gaps inside a burst; twice as
/// long only cost CPU time and worse outliers on a busy host.
const BAR_SHMEM_SPIN: std::time::Duration = std::time::Duration::from_micros(100);

fn parse_args() -> Result<Args> {
    let root = std::env::var_os("LEA_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The board data first: it supplies the defaults of the other flags.
    let board_name = args
        .iter()
        .position(|f| f == "--board-data")
        .and_then(|i| args.get(i + 1))
        .map_or("rtx2070", String::as_str);
    let mut board_data = Board::load(board_name)
        .map_err(|e| anyhow::anyhow!("{e} (built in: {})", BOARDS.join(", ")))?;
    let mut chip_name = board_data.chip.clone();
    let doctor = args.first().is_some_and(|s| s == "doctor");
    let mut vm_path = None;
    let mut rom_dir = None;
    let mut a = Args {
        vm: Vm::default(),
        vm_path: None,
        doctor,
        gpu: None,
        allow_untested: false,
        socket: None,
        trace: None,
        config: root.join(&board_data.config),
        rom: root.join(&board_data.rom),
        // Resolved after the flags (the board's chip unless --chip names another).
        chip: chip::by_name(&chip_name).map_err(anyhow::Error::msg)?,
        vbios: None,
        boot_model: false,
        fb_mib: 4096,
        fb_slice: None,
        board: board_data.name.clone(),
        host_rm: false,
        display: false,
        reserve_vram: false,
        reserve_slot: None,
        register_guest_ram: false,
        identity_dma_table: false,
        dma_ranges: None,
        host_exec: false,
        selftest: None,
        print_name: false,
        board_data: board_data.clone(),
        guest_abi: None,
        // The board's reference directory: the one its config capture lives in.
        bar0_registers: root
            .join(&board_data.config)
            .parent()
            .and_then(vfio_user_nvgpu::bar0::CapturedRegisters::newest_in),
    };
    let mut guest_abi_flag = None;
    let mut it = args.iter().skip(usize::from(doctor)).cloned();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .with_context(|| format!("{flag} needs a value\n{USAGE}"))
        };
        match flag.as_str() {
            "--vm" => vm_path = Some(PathBuf::from(value()?)),
            "--gpu" => a.gpu = Some(value()?),
            "--allow-untested-gpu" => a.allow_untested = true,
            "--rom-dir" => rom_dir = Some(PathBuf::from(value()?)),
            "--socket" => a.socket = Some(PathBuf::from(value()?)),
            "--trace" => a.trace = Some(PathBuf::from(value()?)),
            "--board-data" => {
                value()?;
            }
            "--chip" => chip_name = value()?,
            "--config" => a.config = PathBuf::from(value()?),
            "--rom" => a.rom = PathBuf::from(value()?),
            "--vbios" => a.vbios = Some(PathBuf::from(value()?)),
            "--vbios-version" => board_data
                .set_vbios_version(&value()?)
                .map_err(anyhow::Error::msg)?,
            "--boot-model" => a.boot_model = true,
            "--board" => a.board = value()?,
            "--host-rm" => a.host_rm = true,
            "--fb-slice" => a.fb_slice = Some(value()?.into()),
            "--display" => a.display = true,
            "--reserve-vram" => a.reserve_vram = true,
            "--reserve-slot" => {
                a.reserve_slot = Some(value()?.parse().context("--reserve-slot needs a number")?)
            }
            "--register-guest-ram" => a.register_guest_ram = true,
            "--identity-dma-table" => a.identity_dma_table = true,
            "--dma-ranges" => a.dma_ranges = Some(PathBuf::from(value()?)),
            "--persist" => vfio_user_nvgpu::families::set_persist_path(PathBuf::from(value()?))
                .map_err(anyhow::Error::msg)?,
            "--host-exec" => a.host_exec = true,
            "--fb-mib" => a.fb_mib = value()?.parse().context("--fb-mib needs a number")?,
            "--selftest" => a.selftest = Some(PathBuf::from(value()?)),
            "--profile" => {
                let p: naming::Profile = value()?
                    .parse()
                    .map_err(|e| anyhow::anyhow!("--profile: {e}"))?;
                a.fb_mib = p.fb_mib();
            }
            "--print-name" => a.print_name = true,
            "--sm-version" => {
                let v = value()?;
                let sm = vfio_user_nvgpu::kgr::parse_sm_version(&v)
                    .with_context(|| format!("--sm-version {v:?}: expected <major>.<minor>"))?;
                vfio_user_nvgpu::kgr::set_sm_version_override(sm).map_err(anyhow::Error::msg)?;
                eprintln!("vfio-user-nvgpu: SM version reported as {v} ({sm:#06x}) in every GR info answer (costume ladder, llm/design/vfio/costume-ladder.md)");
            }
            "--bar0-registers" => {
                let v = value()?;
                a.bar0_registers = (v != "none").then(|| PathBuf::from(v));
            }
            "--guest-abi" => {
                guest_abi_flag = Some(value()?.parse().context("--guest-abi needs 570, 580, 595, 610, 615 or 620")?)
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}\n{USAGE}"),
        }
    }
    a.chip = chip::by_name(&chip_name).map_err(|e| anyhow::anyhow!("--chip: {e}"))?;
    a.guest_abi =
        ver::check_guest_abi(guest_abi_flag).map_err(|e| anyhow::anyhow!("--guest-abi: {e}"))?;
    ver::pin_guest(a.guest_abi).map_err(|e| anyhow::anyhow!("--guest-abi: {e}"))?;
    // The costume ladder's class translation for the mirror (board `class_map`).
    vfio_user_nvgpu::board::install_class_map(board_data.class_map.clone());
    a.board_data = board_data;
    a.vm = Vm::load(vm_path.as_deref()).with_context(|| format!("read VM configuration {vm_path:?}"))?;
    if doctor || a.host_exec || vm_path.is_some() || rom_dir.is_some() {
        let has = |flag| args.iter().any(|s| s == flag);
        if !has("--fb-mib") && !has("--profile") {
            a.fb_mib = a.vm.vram_mib.unwrap_or(4096);
        }
        a.display |= a.vm.display.as_deref() != Some("off");
        if !has("--rom") && board_name == "rtx2070" {
            let dir = rom_dir.take().or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/leandro")))
                .context("set HOME or supply --rom-dir")?;
            // Without the UEFI image: a VM's firmware would start the card's own display driver,
            // which waits forever for hardware this device does not have.
            a.rom = dir.join("rom-legacy.bin");
            a.vbios.get_or_insert_with(|| dir.join("synth-vbios.bin"));
            let metadata = dir.join("board.toml");
            if metadata.exists() || doctor || a.host_exec || has("--rom-dir") {
                a.board_data.import_identity(&metadata, has("--vbios-version"))?;
                if !has("--board") {
                    a.board.clone_from(&a.board_data.name);
                }
            }
        }
    }
    a.vm_path = vm_path;
    if !doctor && a.socket.is_none() && a.selftest.is_none() && !a.print_name {
        bail!("{USAGE}");
    }
    // Host execution needs the boot model, the host RM, the VRAM reservation and registered
    // guest RAM, so --host-exec implies them (naming them as well changes nothing). An
    // explicit --identity-dma-table is not overridden: it is refused below.
    if a.host_exec {
        a.boot_model = true;
        a.host_rm = true;
        a.reserve_vram = true;
        a.register_guest_ram |= !a.identity_dma_table;
    }
    // The host paths talk to the house card, a TU106 (llm/design/vfio/blackwell-gb206.md
    // section 4): any other chip identity runs in pure emulation, unless the board is a
    // costume-ladder board that presents it over the TU106 (`host_chip = "tu106"` and the
    // board's own chip, llm/design/vfio/costume-ladder.md).
    let chip_name = &a.chip.data().name;
    let on_tu106 = chip_name == "tu106"
        || (a.board_data.host_chip.as_deref() == Some("tu106") && *chip_name == a.board_data.chip);
    if !on_tu106 && (a.host_rm || a.reserve_vram || a.register_guest_ram || a.host_exec) {
        bail!("--chip {chip_name} runs in pure emulation: --host-rm, --reserve-vram, --register-guest-ram and --host-exec need a host card of the same chip (or a costume-ladder board with host_chip = \"tu106\")");
    }
    if a.register_guest_ram && a.identity_dma_table {
        bail!("--register-guest-ram and --identity-dma-table exclude each other");
    }
    if a.reserve_slot.is_some() && !a.reserve_vram {
        bail!("--reserve-slot needs --reserve-vram");
    }
    if a.reserve_vram && !a.boot_model {
        bail!("--reserve-vram needs --boot-model (the FB layout lives in the boot model)");
    }
    if a.fb_slice.is_some() && (!a.boot_model || a.host_rm || a.reserve_vram) {
        bail!("--fb-slice needs --boot-model and excludes --host-rm and --reserve-vram (nova-core has no channels yet)");
    }
    if a.host_exec && !a.register_guest_ram {
        bail!("--host-exec needs registered guest RAM, not --identity-dma-table (the guest's addresses must be the host's before anything runs on the physical GPU)");
    }
    Ok(a)
}

/// What the start-up resolved, for the configuration block.
struct ConfigView<'a> {
    a: &'a Args,
    env: &'a [(String, String)],
    poll: &'static str,
    compression: bool,
    pool_mib: Option<u64>,
    doorbell_tokens: Option<usize>,
    guest_tokens: Option<usize>,
    rpc_ioeventfd: bool,
    intr_page: bool,
    display_page: bool,
    usermode_page: bool,
    invalidate_page: bool,
    bar2_memfd: bool,
}

/// The effective configuration in one block (settings.rs): the mode, the five knobs with
/// where each value came from, the fast paths in force, the open switches and diagnostics
/// that are set, and the `LVFIO_` variables the device does not read.
fn config_block(c: &ConfigView) -> Vec<String> {
    use vfio_user_nvgpu::settings::{self, Class};
    let a = c.a;
    let on = |b: bool| if b { "on" } else { "off" };
    let from = |name: &str| {
        if c.env.iter().any(|(k, v)| k == name && !v.is_empty()) {
            "set"
        } else {
            "default"
        }
    };
    let mode = if a.host_exec {
        let slot = a
            .reserve_slot
            .map_or("highest free".into(), |n| n.to_string());
        format!(
            "host execution (boot model, host RM, VRAM reservation slot {slot}, registered guest RAM)"
        )
    } else {
        let mut parts = vec![if a.boot_model { "boot model" } else { "no boot model" }];
        parts.extend(a.host_rm.then_some("host RM"));
        parts.extend(a.reserve_vram.then_some("VRAM reservation"));
        parts.extend(a.register_guest_ram.then_some("registered guest RAM"));
        format!("emulation without host execution ({})", parts.join(", "))
    };
    let mut lines = vec![
        format!(
            "mode {mode}; chip {}, board {}; guest ABI {}",
            a.chip.data().short_name,
            a.board,
            describe_guest_abi(a.guest_abi)
        ),
        format!(
            "knobs: VRAM {} MiB (--fb-mib/--profile); display {} (--display); {}={} ({}); {}={} ({}); {}={} ({})",
            a.fb_mib,
            on(a.display),
            compslice::ENV,
            if c.compression { "slice" } else { "off" },
            from(compslice::ENV),
            vfio_user_nvgpu::poll::POLL_ENV,
            c.poll,
            from(vfio_user_nvgpu::poll::POLL_ENV),
            vfio_user_nvgpu::bar1pool::POOL_MIB_ENV,
            c.pool_mib.unwrap_or(0),
            from(vfio_user_nvgpu::bar1pool::POOL_MIB_ENV),
        ),
    ];
    let mut paths = Vec::new();
    if a.host_exec {
        paths.push("every host channel on a shadow VA space, GPA DMA, host boost, zero-based guest FB".to_string());
    }
    if a.reserve_vram {
        let (w, n) = vfio_user_nvgpu::fb::bar1_budget(a.fb_mib << 20);
        paths.push(format!("BAR1 windows {n} x {} MiB", w >> 20));
    }
    paths.push(format!("interrupt page {}", on(c.intr_page)));
    paths.push(format!(
        "doorbell tokens {}, guest tokens {}",
        c.doorbell_tokens.map_or("off".into(), |t| t.to_string()),
        c.guest_tokens.map_or("off".into(), |t| t.to_string())
    ));
    paths.push(format!(
        "MSI re-arm ioeventfd {}, GSP queue head ioeventfd {}",
        on(a.host_exec),
        on(c.rpc_ioeventfd)
    ));
    paths.push(format!(
        "display page {}, usermode page {}, invalidate page {}",
        on(c.display_page),
        on(c.usermode_page),
        on(c.invalidate_page)
    ));
    paths.push(format!("BAR2 memfd {}", on(c.bar2_memfd)));
    lines.push(format!("paths: {}", paths.join("; ")));
    lines.push(format!(
        "chip data: recorded answers: {}; open RM exports: {}",
        vfio_user_nvgpu::recorded::describe(a.chip.data()),
        vfio_user_nvgpu::chipctl::GspControls::tables()
            .iter()
            .map(|t| format!("{}, {} controls", t.driver, t.controls.len()))
            .collect::<Vec<_>>()
            .join(" and ")
    ));
    let or_none = |v: Vec<String>| if v.is_empty() { "none".to_string() } else { v.join(" ") };
    lines.push(format!("open switches: {}", or_none(settings::set_of(c.env, Class::Open))));
    lines.push(format!("diagnostics: {}", or_none(settings::set_of(c.env, Class::Diag))));
    let inputs = settings::set_of(c.env, Class::Input);
    if !inputs.is_empty() {
        lines.push(format!("inputs: {}", inputs.join(" ")));
    }
    let unread = settings::unread(c.env);
    if !unread.is_empty() {
        lines.push(format!(
            "not read by the device (launcher settings or misspelled): {}",
            unread.join(" ")
        ));
    }
    lines
}

fn config_space(a: &Args) -> Result<ConfigSpace> {
    let dump = std::fs::read_to_string(&a.config)
        .with_context(|| format!("read {}", a.config.display()))?;
    // The board's capability filter (MSI-X) and its identity overlay (`ids_from`, the
    // costume board) apply to any dump, also a --config one.
    let ids = match &a.board_data.ids_from {
        Some(p) => {
            let root = std::env::var_os("LEA_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let path = root.join(p);
            Some(
                std::fs::read_to_string(&path)
                    .with_context(|| format!("read {} (the board's ids_from)", path.display()))?,
            )
        }
        None => None,
    };
    pci_config::for_board_with_ids(&dump, ids.as_deref(), &a.board_data)
}

/// One soak line (soak.rs) from the host memory client and, when given, the device's counts.
fn host_soak_line(
    label: &str,
    h: &HostMemory,
    dev: Option<&vfio_user_nvgpu::soak::DeviceCounts>,
) -> String {
    vfio_user_nvgpu::soak::line(
        label,
        vfio_user_nvgpu::soak::rss_kib(),
        h.host_figures(),
        Some(&h.soak_held()),
        dev,
    )
}

/// The soak line from the device's counts (taken first, the device lock released) and the
/// host memory client, if the device has one.
fn soak_line(
    label: &str,
    counts: vfio_user_nvgpu::soak::DeviceCounts,
    hm: Option<&Arc<Mutex<HostMemory>>>,
) -> String {
    match hm {
        Some(hm) => {
            let h = hm.lock().unwrap_or_else(PoisonError::into_inner);
            host_soak_line(label, &h, Some(&counts))
        }
        None => vfio_user_nvgpu::soak::line(
            label,
            vfio_user_nvgpu::soak::rss_kib(),
            None,
            None,
            Some(&counts),
        ),
    }
}

/// The periodic soak line while the guest runs (`LVFIO_SOAK_SECS`, default 60 s; the
/// leak watch, llm/design/vfio/host-resources.md).
fn spawn_soak_thread(
    device: Arc<Mutex<Device>>,
    hm: Option<Arc<Mutex<HostMemory>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let every = vfio_user_nvgpu::soak::interval()?;
    eprintln!(
        "vfio-user-nvgpu: soak line every {} s ({}; 0 turns it off), once at exit; {}",
        every.as_secs(),
        vfio_user_nvgpu::soak::ENV,
        hm.as_ref().map_or("no host memory client".to_string(), |h| h
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .guard()
            .line())
    );
    std::thread::Builder::new()
        .name("soak".into())
        .spawn(move || {
            let mut next = std::time::Instant::now() + every;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(250));
                if std::time::Instant::now() < next {
                    continue;
                }
                next += every;
                let (counts, vectors) = {
                    let d = vfio_user_nvgpu::dlock::lock(&device, "soak line");
                    (d.soak_counts(), d.vector_summary())
                };
                let label = format!("{}s", every.as_secs());
                eprintln!("vfio-user-nvgpu: {}", soak_line(&label, counts, hm.as_ref()));
                // Which interrupt vectors the guest services (the NVENC async timeout,
                // windows-findings.md): live, not only at exit.
                if let Some(v) = vectors {
                    eprintln!("vfio-user-nvgpu: {v}");
                }
            }
        })
        .ok()
}

/// Free the host memory on SIGTERM, SIGINT or SIGHUP, then exit. The signals are
/// blocked in every other thread (the mask is set before any thread starts), so this
/// thread alone receives them.
fn drain_signal_host_control(
    service: &Mutex<Option<vfio_user_nvgpu::host_control::Service>>,
) -> Result<(), String> {
    let service = service
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    match service {
        Some(service) => service.close(),
        None => Ok(()),
    }
}

fn spawn_signal_thread(
    hm: Arc<Mutex<HostMemory>>,
    host_control: Arc<Mutex<Option<vfio_user_nvgpu::host_control::Service>>>,
) -> Result<()> {
    // SAFETY: sigset manipulation on a local set; pthread_sigmask on this (the only)
    // thread before the helper exists, so both threads share the blocked mask.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            bail!("pthread_sigmask");
        }
        set
    };
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut sig = 0;
            // SAFETY: sigwait on the set blocked above.
            unsafe { libc::sigwait(&set, &mut sig) };
            eprintln!("vfio-user-nvgpu: signal {sig}: freeing host memory and exiting");
            if let Err(error) = drain_signal_host_control(&host_control) {
                eprintln!("vfio-user-nvgpu: signal: host-control drain failed: {error}");
            }
            // A DMA_MAP registration in progress holds the lock; wait for it.
            let (log, closed) = match hm.lock() {
                Ok(mut h) => {
                    eprintln!("vfio-user-nvgpu: {}", host_soak_line("exit (signal)", &h, None));
                    (h.shutdown(), h.fail_closed().map(str::to_owned))
                }
                Err(p) => {
                    let mut h = p.into_inner();
                    (h.shutdown(), h.fail_closed().map(str::to_owned))
                }
            };
            for l in log {
                eprintln!("vfio-user-nvgpu: hostmem: {l}");
            }
            if let Some(line) = vfio_user_nvgpu::hostboost::summary() {
                eprint!("{line}");
            }
            profile::dump_at_exit();
            if let Some(why) = closed {
                eprintln!("vfio-user-nvgpu: exit 3: teardown failed closed ({why})");
                std::process::exit(FAIL_CLOSED_EXIT);
            }
            std::process::exit(128 + sig);
        })?;
    Ok(())
}

fn serve(a: &Args, socket: &Path, privilege: Privilege) -> Result<()> {
    // Strict policy validation precedes threads and every host RM/VRAM allocation.
    if a.host_exec && a.display && !a.boot_model {
        bail!("--display with --host-exec needs --boot-model");
    }
    if !a.host_exec {
        vfio_user_nvgpu::hostboost::set_off("no host execution");
        eprintln!("vfio-user-nvgpu: host boost: inactive without --host-exec");
    }
    let env = settings::environment();
    // The datamatch token pool: one eventfd per pool token, so the eventfd names the
    // channel (llm/design/vfio/doorbell-token-pool.md).
    let doorbell_tokens = a.host_exec.then_some(tokens::DEFAULT_TOKENS);
    // The command-queue head write as an ioeventfd, read by the token pool's reactor
    // (llm/design/vfio/gsp-transport-615.md §11).
    let rpc_ioeventfd = rpc_ioeventfd_requested().map_err(anyhow::Error::msg)?;
    let rpc_ioeventfd_asked = rpc_ioeventfd == Some(true);
    let host_control_offlock =
        std::env::var(vfio_user_nvgpu::host_control::ENV).is_ok_and(|v| v == "1");
    let rpc_ioeventfd = rpc_ioeventfd.unwrap_or(a.boot_model && !host_control_offlock);
    if host_control_offlock {
        if !a.host_rm || !a.boot_model || !a.host_exec {
            bail!("LVFIO_HOST_CONTROL_OFFLOCK=1 requires --host-exec/GPA, --host-rm and --boot-model");
        }
        vfio_user_nvgpu::host_control::validate_options(
            std::env::var("LVFIO_ACK_UNANSWERED").is_ok_and(|v| v == "1"),
            vfio_user_nvgpu::recorded::excepted,
            vfio_user_nvgpu::recorded::overrides,
            rpc_ioeventfd,
        )
        .map_err(anyhow::Error::msg)?;
        use vfio_user_nvgpu::ver::GuestAbi;
        if vfio_user_nvgpu::ver::pinned().is_some_and(|g| !matches!(g, GuestAbi::V615 | GuestAbi::V620)) {
            bail!("LVFIO_HOST_CONTROL_OFFLOCK=1 requires the MsgqV2 guest transport");
        }
    }
    eprintln!("vfio-user-nvgpu: host control offlock: {} (A612/A613 exact host results, trapped MsgqV2 head)", if host_control_offlock { "on" } else { "off" });

    // The guest's own tokens as datamatch ioeventfds (llm/design/vfio/doorbell-token-pool.md
    // (g)): for guests that never read the notifier entry the pool hands tokens out through.
    // By default the set comes from the engines this device offers, sized to the eventfds
    // one reply can carry beside the pool's and the re-arm and head eventfds. They need the
    // boot model (the channels live there).
    let guest_tokens = if a.boot_model {
        let budget = tokens::MAX_TOKENS
            .saturating_sub(doorbell_tokens.unwrap_or(0))
            .saturating_sub(a.host_exec as usize + rpc_ioeventfd as usize);
        let d = a.chip.data();
        let engines: Vec<(&str, u32, bool)> = d
            .device_info
            .engines
            .iter()
            .map(|e| (e.name.as_str(), e.runlist, e.host_driven == 1))
            .collect();
        tokens::GuestTokens::auto(&engines, d.fifo.num_channels.value, budget)
    } else {
        None
    };
    // The pool's reactor reads every datamatch doorbell eventfd, the pool's and the guest
    // tokens'; the MSI re-arm and command-queue head eventfds ride on it.
    let token_reactor_on = doorbell_tokens.is_some() || guest_tokens.is_some();
    // Fail closed: without the pool's reactor or the boot model the register stays trapped.
    if rpc_ioeventfd_asked && (!token_reactor_on || !a.boot_model) {
        bail!(
            "{RPC_IOEVENTFD_ENV}=1 needs the reactor of the doorbell eventfds and the boot model (--host-exec or --boot-model)"
        );
    }
    // Before any thread: SIGUSR2 must be blocked everywhere except the dump thread.
    if profile::requested() {
        let prefix = profile::prefix(a.trace.as_deref());
        profile::start(prefix.clone()).context("profile")?;
        profile::spawn_dump_thread().context("profile dump thread")?;
        profile::register_source(Box::new(profile::doorbell_token_rows));
        profile::register_source(Box::new(profile::routed_rows));
        eprintln!(
            "vfio-user-nvgpu: profile on ({}=1): dumps to {}.<n>.tsv on SIGUSR2 and {}.exit.tsv at exit (src/profile.rs)",
            profile::PROFILE_ENV,
            prefix.display(),
            prefix.display()
        );
    }
    let mut rpc_head = None;
    // How the doorbell eventfds are read (llm/design/vfio/doorbell-poll.md): the knob, hybrid
    // with host execution unless set.
    let poll = vfio_user_nvgpu::poll::requested(a.host_exec).map_err(anyhow::Error::msg)?;
    vfio_user_nvgpu::launch::configure_fast();
    if poll.mode != vfio_user_nvgpu::poll::Mode::Off && !token_reactor_on {
        bail!(
            "{}={} needs a doorbell eventfd to poll (--host-exec or --boot-model)",
            vfio_user_nvgpu::poll::POLL_ENV,
            poll.mode.name(),
        );
    }
    // The interrupt page (llm/design/vfio/intr-page.md), on with host execution: the guest's
    // acks and enable writes land in memory and are seen only by a polling reactor.
    let intr_page_config = intr_page::requested(a.host_exec);
    // D16b (compslice.rs): real compression per VM slice. Only shadow-only host execution may
    // run on such a reservation (invariant (b)).
    let compression = compslice::requested()
        .map_err(anyhow::Error::msg)?
        .on_device(a.host_exec && a.reserve_vram && a.chip.data().compression.is_some());
    if compression == compslice::Mode::Slice && !a.host_exec {
        bail!("{}=slice needs --host-exec", compslice::ENV);
    }
    if intr_page_config.is_some() && poll.mode == vfio_user_nvgpu::poll::Mode::Off {
        bail!(
            "{}=off: host execution runs the interrupt page, whose acks and enable writes only a polling reactor sees (llm/design/vfio/intr-page.md §5); use hybrid or spin",
            vfio_user_nvgpu::poll::POLL_ENV
        );
    }
    // Refuse at start when a poll mode cannot pin its reader (no core to choose).
    let reactor = |name| {
        vfio_user_nvgpu::poll::Reactor::new(name, poll, Some(socket.to_path_buf()))
            .map_err(anyhow::Error::msg)
    };
    let token_reactor = reactor("tokens")?;
    // The BAR1 pool (llm/design/vfio/bar1-pool.md), on with host execution: every GPU access
    // goes through a translation the device controls, since every host channel runs on a
    // shadow VA space. LVFIO_BAR1_POOL_MIB sizes it (0: none).
    let bar1_pool = vfio_user_nvgpu::bar1pool::config(a.host_exec, a.fb_mib << 20).map_err(anyhow::Error::msg)?;
    let cfg = config_space(a)?;
    let rom = std::fs::read(&a.rom).with_context(|| {
        format!(
            "read {} (the PCI-visible ROM of the card; capture it with `cat /sys/bus/pci/devices/<bdf>/rom` after `echo 1 > rom`)",
            a.rom.display()
        )
    })?;
    if rom.len() < 2 || rom[0] != 0x55 || rom[1] != 0xAA {
        bail!(
            "{} does not start with the 55 AA ROM signature",
            a.rom.display()
        );
    }
    let vbios = match &a.vbios {
        Some(p) => {
            let img = std::fs::read(p).with_context(|| format!("read {}", p.display()))?;
            // Served byte for byte at its PROM offsets. An image that starts with 55 AA
            // is taken as before; otherwise the PCI image chain must be found the way the
            // RM finds it (vbios.rs).
            let starts = img.len() >= 2 && img[0] == 0x55 && img[1] == 0xAA;
            match vfio_user_nvgpu::vbios::locate(&img) {
                Some(i) => eprintln!(
                    "vfio-user-nvgpu: PROM image {}: PCI image {:04x}:{:04x} at {:#x} ({:?}), {:#x} bytes, BIT {}",
                    p.display(),
                    i.vendor,
                    i.device,
                    i.offset,
                    i.how,
                    i.len,
                    i.bit.map_or_else(|| "none".into(), |b| format!("at image + {b:#x}"))
                ),
                None if starts => {}
                None => bail!(
                    "{} neither starts with the 55 AA ROM signature nor holds a PCI image the IFR header or a 512-byte scan finds",
                    p.display()
                ),
            }
            Some(img)
        }
        None => None,
    };
    let chip = a.chip;
    let identity = chip.data().identity;
    let trace = Trace::new(a.trace.as_deref())?;
    vfio_user_nvgpu::guestlog::set_notes(trace.records_events());
    let mut bar0 = Bar0::new(chip, rom, vbios);
    // The physical card's captured registers for unmodelled offsets; fail closed (no table)
    // on anything wrong with the file.
    match &a.bar0_registers {
        None => eprintln!("vfio-user-nvgpu: no captured BAR0 table; unmodelled registers read 0"),
        Some(p) => match vfio_user_nvgpu::bar0::CapturedRegisters::load(p)
            .and_then(|t| t.check_identity(identity.boot_0).map(|()| t))
        {
            Ok(t) => {
                eprintln!(
                    "vfio-user-nvgpu: captured BAR0 table {}: {} registers answer unmodelled reads (traced `captured`)",
                    p.display(),
                    t.len()
                );
                bar0 = bar0.with_captured(t);
            }
            Err(e) => eprintln!(
                "vfio-user-nvgpu: WARNING: captured BAR0 table refused ({e}); unmodelled registers read 0"
            ),
        },
    }
    // The host driver's ABI, before the first host RM client opens (hostabi.rs,
    // llm/history/cutover-615-2026-09-24.md): LVFIO_HOST_ABI, else the running driver's
    // version; any version without measured layouts ends start-up here.
    if a.reserve_vram || a.register_guest_ram || a.host_rm {
        let sel = vfio_user_nvgpu::hostabi::select().map_err(anyhow::Error::msg)?;
        use nvrm_sys::DriverVersion;
        if host_control_offlock && !matches!(sel.layouts.version, DriverVersion::V615 | DriverVersion::V620) {
            bail!("LVFIO_HOST_CONTROL_OFFLOCK=1 requires the qualified 615 or 620 host ABI");
        }
        eprintln!(
            "vfio-user-nvgpu: {} (chosen by {}); guest ABI {}",
            sel.layouts.describe(),
            sel.how,
            describe_guest_abi(a.guest_abi)
        );
    }
    // Host memory for E5b: one client for the reservation and the guest RAM, shared with
    // the signal thread so that SIGTERM frees it too.
    let signal_host_control = Arc::new(Mutex::new(None));
    let host_mem = if a.reserve_vram || a.register_guest_ram {
        let hm = HostMemory::open(privilege).context("open the host RM for host memory")?;
        eprintln!(
            "vfio-user-nvgpu: host memory client open; privilege: {}",
            hm.privilege().describe()
        );
        if vfio_user_nvgpu::shadow::sys_cache_enabled() {
            let l2 = hm.l2_writes_through();
            if l2 != Ok(true) {
                vfio_user_nvgpu::shadow::refuse_sys_cache();
                eprintln!("vfio-user-nvgpu: ERROR: LVFIO_SYSMEM_GPU_CACHE stays off: the card does not say that its L2 writes through ({l2:x?})");
            }
        }
        let hm = Arc::new(Mutex::new(hm));
        spawn_signal_thread(hm.clone(), signal_host_control.clone())?;
        Some(hm)
    } else {
        None
    };
    let intr_shared = IntrShared::new();
    let mut layout = FbLayout::plain(a.fb_mib << 20);
    // P21: the dma-buf behind the guest's BAR1 passthrough area, held for the process's
    // life (llm/design/vfio/bar1-passthrough.md §6).
    let mut bar1_export = None;
    let mut bar2_region = None;
    // Whether the host granted the reservation as compressible backing (compslice.rs `Grant`).
    let mut compression_granted = false;
    let start = a
        .reserve_vram
        .then(|| vfio_user_nvgpu::hostfloor::start_lock(std::time::Duration::from_secs(50)))
        .transpose()
        .context("another device has been starting for 50 s")?;
    if a.reserve_vram {
        let hm = host_mem.as_ref().expect("opened above");
        let mut h = hm.lock().unwrap();
        match h.reserve(a.fb_mib << 20, a.reserve_slot, compression) {
            Ok(log) => log
                .iter()
                .for_each(|l| eprintln!("vfio-user-nvgpu: hostmem: {l}")),
            Err(e) => {
                eprintln!("vfio-user-nvgpu: hostmem: {e:#}");
                let log = h.shutdown();
                log.iter()
                    .for_each(|l| eprintln!("vfio-user-nvgpu: hostmem: {l}"));
                bail!("VRAM reservation refused: {e:#}");
            }
        }
        let r = h.reservation().expect("reserved").clone();
        compression_granted = r.compression.is_some();
        layout = FbLayout::reserved(a.fb_mib << 20, r.host_fb_total, r.base, r.end())
            .map_err(anyhow::Error::msg)?;
        if a.host_exec {
            // The guest's FB starts at 0, as on the card: Windows' driver assumes it.
            layout = layout.zero_based().map_err(anyhow::Error::msg)?;
            eprintln!("vfio-user-nvgpu: zero-based guest FB: host reservation [{:#x}, {:#x}), guest reservation {:?}", r.base, r.end(), layout.reservation);
        }
        if let Some(len) = bar1_pool {
            // P21 design H: the pool comes out of the usable FB before the static info is
            // built, so the guest's region table already ends its heap below it.
            let (wlen, wn) = vfio_user_nvgpu::fb::bar1_budget(a.fb_mib << 20);
            vfio_user_nvgpu::bar1pool::check_size(
                &layout,
                len,
                region_size(&a.board_data, 1),
                (wlen * wn) as u64,
            )
            .map_err(anyhow::Error::msg)?;
            // The host keeps a floor of its shared BAR1 (bar1pool.rs `check_host_bar1`).
            let need = len + vfio_user_nvgpu::fb::bar1_windows(a.fb_mib << 20);
            let free = vfio_user_nvgpu::bar1pool::host_bar1_free();
            if let Ok(f) = &free {
                eprintln!(
                    "vfio-user-nvgpu: host BAR1: {} MiB free (nvidia-smi -q -d MEMORY), the pool and its windows need {} MiB, floor {} MiB",
                    f >> 20,
                    need >> 20,
                    vfio_user_nvgpu::bar1pool::HOST_BAR1_FLOOR >> 20
                );
            }
            vfio_user_nvgpu::bar1pool::check_host_bar1(need, free).map_err(anyhow::Error::msg)?;
            layout = layout.with_pool(len).map_err(anyhow::Error::msg)?;
        }
        // Owned GFXP in the VM's slice (gfxpslot.rs): slots for the host GR contexts' preemption
        // buffers, carved from the usable FB before the static info is built. Without them
        // every host GR context stays in graphics WFI (one WARN). Off (`gfxpslot::ENABLED`)
        // until the buffers have a VA design: no carve-out, the usable FB as before.
        if a.host_exec && vfio_user_nvgpu::gfxpslot::ENABLED {
            use vfio_user_nvgpu::gfxpslot;
            let slots = gfxpslot::host_geometry(&h).and_then(|g| {
                let n = gfxpslot::count_for(layout.profile);
                let bytes = gfxpslot::carve_bytes(&g, n);
                layout.with_gfxp(bytes).map(|l| (l, g, n, bytes))
            });
            match slots {
                Ok((l, g, n, bytes)) => {
                    layout = l;
                    let (lo, hi) = layout.gfxp_range().expect("just carved");
                    eprintln!(
                        "vfio-user-nvgpu: gfxp slots: {n} x {:#x} bytes at [{lo:#x}, {hi:#x}) of the reservation: {} MiB of the slice ({:.1} % of the profile), reported reserved, device-private; buffers mapped at VAs from {:#x} (llm/research/gr-preemption-2026-09-29.md)",
                        g.slot,
                        bytes >> 20,
                        bytes as f64 * 100.0 / layout.profile as f64,
                        gfxpslot::SLOT_VA_BASE
                    );
                }
                Err(e) => eprintln!(
                    "vfio-user-nvgpu: WARNING gfxp slots: none ({e}); every host GR context stays in graphics WFI"
                ),
            }
        }
        eprintln!(
            "vfio-user-nvgpu: fb layout: address space {:#x} (host card), reservation [{:#x}, {:#x}), usable [{:#x}, {:#x}), BAR2/BAR1 roots {:#x}/{:#x}, fb_length {:#x}",
            layout.addr_space,
            r.base,
            r.end(),
            layout.usable().unwrap().0,
            layout.usable().unwrap().1,
            layout.bar_roots().unwrap().0,
            layout.bar_roots().unwrap().1,
            layout.profile
        );
    }
    // Real compression per VM slice (compression.rs): the guest is told about it only when
    // the host holds the reservation as compressible backing (the grant above).
    if compression == compslice::Mode::Slice && !compression_granted {
        bail!("{}=slice needs --reserve-vram", compslice::ENV);
    }
    if compression_granted {
        layout = layout.with_compression(true).map_err(anyhow::Error::msg)?;
        match vfio_user_nvgpu::compression::GuestView::of(&layout, chip.data()) {
            Some(view) => eprintln!("vfio-user-nvgpu: {}", view.describe()),
            None => eprintln!(
                "vfio-user-nvgpu: WARNING {}=slice, but chip {} has no compression facts of its own ([compression] of chip.toml): the guest is told no compression (D16)",
                compslice::ENV,
                chip.data().name
            ),
        }
    }
    // The display engine of every device model from here on (display/mod.rs).
    vfio_user_nvgpu::display::configure(vfio_user_nvgpu::display::Setup {
        enabled: a.display,
        chip: chip.data().name.to_ascii_lowercase(),
        board: a.board_data.display.clone(),
    });
    if a.display {
        vfio_user_nvgpu::display::set_intr_shared(intr_shared.clone());
        // Connector commands for the display (hotplug with a new EDID, unplug, plug):
        // `echo edid-alt > <state dir>/display-ctl` (llm/design/vfio/display-cd.md).
        if let Some(dir) = socket.parent() {
            vfio_user_nvgpu::display::set_control_file(dir.join("display-ctl"));
        }
        eprintln!("vfio-user-nvgpu: display engine present (fuse 0; board connectors from the board data)");
    }
    let mut host_control_worker = None;
    let mut uvm = None;
    if a.boot_model {
        let fb_bytes = a.fb_mib << 20;
        let static_identity = StaticIdentity::from_spec(
            chip.data(),
            &a.board_data,
            cfg.ids(),
            &StaticIdentity::spec(&a.board, fb_bytes),
            fb_bytes,
        );
        eprintln!("vfio-user-nvgpu: guest name {:?}", static_identity.gpu_name);
        let mut model = BootModel::new(chip, layout, static_identity);
        if let Some(path) = &a.fb_slice {
            let (store, info) = vfio_user_nvgpu::novaslice::SliceStore::open(path, fb_bytes)
                .with_context(|| format!("take {} MiB of VRAM from {}", a.fb_mib, path.display()))?;
            eprintln!(
                "vfio-user-nvgpu: framebuffer in a VRAM slice of {} ({} MiB of {} MiB free; free BAR1 {} MiB, chunks of {} KiB)",
                path.display(), a.fb_mib, info.vram_free >> 20, info.bar1_free >> 20, info.chunk_size >> 10
            );
            model.fb = std::mem::take(&mut model.fb).with_store(Box::new(store));
        }
        if a.host_rm {
            let host = HostRmClient::open().context("open the host RM (decision D10)")?;
            eprintln!("vfio-user-nvgpu: host RM open (unprivileged client, device 0, subdevice 0)");
            // Static per-card getters answered from their first host answer (fwdcache.rs).
            let host = vfio_user_nvgpu::fwdcache::CachingHost::on(Box::new(host));
            eprintln!(
                "vfio-user-nvgpu: forward cache on ({} static getters)",
                vfio_user_nvgpu::fwdcache::STATIC.len(),
            );
            if profile::on() && host.enabled() {
                profile::register_source(Box::new(vfio_user_nvgpu::fwdcache::counters));
            }
            if host_control_offlock {
                let worker = vfio_user_nvgpu::host_control::Worker::start(Box::new(host))
                    .context("spawn ordered host-control worker")?;
                let service = worker.service();
                *signal_host_control.lock().unwrap_or_else(PoisonError::into_inner) = Some(service.clone());
                model = model.with_host(service.proxy()).with_host_control(service);
                host_control_worker = Some(worker);
            } else {
                model = model.with_host(Box::new(host));
            }
        }
        if a.host_exec {
            let hm = host_mem.as_ref().expect("checked in parse_args").clone();
            model = model
                .with_exec(hm.clone(), intr_shared.clone())
                .map_err(anyhow::Error::msg)?;
            if std::env::var(vfio_user_nvgpu::uvmhost::ENV).as_deref() == Ok("1") {
                if std::env::var(vfio_user_nvgpu::owntables::ENV).as_deref() != Ok("1") {
                    bail!("{}=1 needs {}=1", vfio_user_nvgpu::uvmhost::ENV, vfio_user_nvgpu::owntables::ENV);
                }
                let m = vfio_user_nvgpu::uvmhost::Machine::open(&hm.lock().unwrap_or_else(PoisonError::into_inner))
                    .map_err(|e| anyhow::anyhow!("{}=1: {e}", vfio_user_nvgpu::uvmhost::ENV))?;
                model.set_uvm(m.clone());
                uvm = Some(m);
                eprintln!("vfio-user-nvgpu: managed memory on: the guest's nvidia-uvm serves the page faults of its channels (leandro_uvm)");
            }
            let (wlen, wn) = vfio_user_nvgpu::fb::bar1_budget(a.fb_mib << 20);
            eprintln!(
                "vfio-user-nvgpu: host execution on: FB backed by the reserved VRAM through BAR1 windows (budget {wn} x {} MiB = {} MiB of the host's shared BAR1); guest channels mirrored on the host at their first doorbell; GR0/CE2-CE4 non-stall events forwarded as guest vectors (llm/design/vfio/execution.md)",
                wlen >> 20,
                (wlen >> 20) * wn
            );
            // Highest-P-state hints only (hostboost.rs), not a fixed MHz request.
            use vfio_user_nvgpu::hostboost;
            match hostboost::start() {
                Ok(()) => eprintln!(
                    "vfio-user-nvgpu: host boost on: finite PERF_BOOST hints ({} s) on its own unprivileged RM client, renewed every {} ms with refusal backoff; P-state hints only, no MHz guarantee; no CUDA/shared hint; finite lease after backend termination (llm/research/host-boost-vm-policy.md)",
                    hostboost::DURATION_S,
                    hostboost::RENEW.as_millis(),
                ),
                Err(e) => {
                    eprintln!("vfio-user-nvgpu: WARNING host boost: {e}; running without it");
                    hostboost::set_off(&format!("failed to start: {e}"));
                }
            }
        }
        if let Some((pool0, pool_end)) = layout.pool_range() {
            let len = pool_end - pool0;
            let host_pool0 = layout.guest_range_to_host(pool0, len)
                .ok_or_else(|| anyhow::anyhow!("BAR1 pool lies outside the guest reservation"))?;
            if host_pool0 != pool0 {
                eprintln!("vfio-user-nvgpu: BAR1 pool guest [{pool0:#x}, {pool_end:#x}) maps host [{host_pool0:#x}, {:#x})", host_pool0 + len);
            }
            let hm = host_mem.as_ref().expect("checked above");
            let ex = hm
                .lock()
                .unwrap()
                .export_bar1_passthrough(host_pool0, len)
                .context("BAR1 pool")?;
            let (_, root) = layout.bar_roots().expect("a reserved layout");
            let usable = layout.usable().expect("a reserved layout");
            model.fb.set_bar1_pool(root, pool0, len, usable);
            // The device's own mapping of the pool (the dma-buf's BAR1 range, no extra host
            // BAR1): pool copies and replica merges stop mapping and evicting the FB
            // store's two LRU windows (llm/design/vfio/bar1-pool.md §12). Without the mapping
            // the pool works through the windows.
            match ex.map_self(layout.host_reservation.expect("a reserved layout").0) {
                Ok(w) => {
                    if model.fb.pin_store_window(Box::new(w)) {
                        eprintln!("vfio-user-nvgpu: bar1 pool: the device maps the pool through its own dma-buf mapping, outside the FB store's windows (llm/design/vfio/bar1-pool.md §12)");
                    }
                }
                Err(e) => eprintln!(
                    "vfio-user-nvgpu: bar1 pool: no mapping of the pool's dma-buf ({e:#}); the pool is reached through the FB store's windows"
                ),
            }
            eprintln!(
                "vfio-user-nvgpu: bar1 pool: guest BAR1 [0, {len:#x}) offered as one sparse mmap area of region 1, backed by a dma-buf of the pool FB [{pool0:#x}, {pool_end:#x}) below the carve-out; the guest's usable FB ends at {:#x} (fbRegionInfo region 0), the pool is reported reserved; every page the guest maps into the area is moved to its pool page; {len:#x} of host BAR1 held while the client maps it ({}={}, llm/design/vfio/bar1-pool.md)",
                usable.1,
                vfio_user_nvgpu::bar1pool::POOL_MIB_ENV,
                len >> 20
            );
            bar1_export = Some(ex);
        }
        if a.host_exec {
            model.fb.hold_windows().map_err(anyhow::Error::msg)?;
        }
        drop(start);
        // Region 3 from a memfd (llm/design/vfio/bar2-memfd.md); one that cannot be set up
        // leaves BAR2 trapped.
        if a.host_exec {
            let size = region_size(&a.board_data, 3);
            let made = vfio_user_nvgpu::bar2area::Bar2Area::create(size, &Default::default()).and_then(|area| {
                let r = Bar2Region {
                    fd: area.raw_fd(),
                    areas: area.sparse_areas(),
                };
                model.fb.set_bar2_area(area).map(|_| r)
            });
            match made {
                Ok(r) => {
                    eprintln!(
                        "vfio-user-nvgpu: bar2 memfd: guest BAR2 [0, {size:#x}) offered as {} sparse mmap area(s) of region 3 from a sealed memfd; no BAR2 page traps; synced at every hand-over (MMU invalidate, GSP or channel doorbell) and by the flush clock 1 ms after the last sync, NV_UFLUSH_FB_FLUSH writes (as a flush read), MMU invalidates, BAR2 binds and GSP doorbells; a channel doorbell syncs the live pages its channel could observe (its VAS leaves less set B, page tables, USERD, instance block) (llm/design/vfio/bar2-memfd.md §3)",
                        r.areas.len(),
                    );
                    bar2_region = Some(r);
                }
                Err(e) => eprintln!(
                    "vfio-user-nvgpu: ERROR: bar2 memfd: {e}; starting without the area, BAR2 stays trapped"
                ),
            }
        }
        if let Some(n) = doorbell_tokens {
            model = model.with_doorbell_tokens(n);
        }
        let head = model.cmd_head_register().filter(|_| rpc_ioeventfd && token_reactor_on);
        if rpc_ioeventfd_asked && head.is_none() {
            bail!("{RPC_IOEVENTFD_ENV}=1: this chip's boot model names no command-queue head register");
        }
        if let Some(offset) = head {
            let (sub_region, reader) =
                rpc_head_sub_region(offset).context("command-queue head eventfd")?;
            model = model
                .with_rpc_eventfd(reader.try_clone().context("command-queue head eventfd")?)
                .context("command-queue head eventfd")?;
            rpc_head = Some((offset, sub_region, reader));
        }
        bar0 = bar0.with_boot_model(model);
    }
    let intr_page = match intr_page_config {
        Some(cfg) => {
            let d = chip.data();
            let page = IntrPage::create(
                region_size(&a.board_data, VFIO_PCI_BAR0_REGION_INDEX),
                d.registers.intr_tree,
                identity,
                intr_shared.clone(),
                cfg,
            )
            .map_err(|e| anyhow::anyhow!("intr page: {e}"))?;
            let vectors: Vec<u32> = d
                .interrupts
                .entries
                .iter()
                .flat_map(|e| [e.vector_stall, e.vector_nonstall])
                .collect();
            page.check(
                &|off| bar0.model_owns(off),
                d.registers.intr_tree_size,
                &vectors,
            )
            .map_err(|e| anyhow::anyhow!("intr page: {e}"))?;
            page.enable_vectors(&vectors);
            page.set_hint_vectors(&vfio_user_nvgpu::mirror::hint_vectors(d));
            if profile::on() {
                let p = page.clone();
                profile::register_source(Box::new(move || {
                    use std::sync::atomic::Ordering::Relaxed;
                    let s = &p.stats;
                    vec![
                        ("intr page: scans with work", s.scans.load(Relaxed)),
                        ("intr page: acks applied", s.acks.load(Relaxed)),
                        ("intr page: LEAF_EN_SET applied", s.en_set.load(Relaxed)),
                        ("intr page: LEAF_EN_CLEAR applied", s.en_clear.load(Relaxed)),
                        ("intr page: TOP_EN_SET applied", s.top_en_set.load(Relaxed)),
                        ("intr page: TOP_EN_CLEAR applied", s.top_en_clear.load(Relaxed)),
                        ("intr page: triggers applied", s.triggers.load(Relaxed)),
                        ("intr page: MSIs for raises", s.msi_raise.load(Relaxed)),
                        ("intr page: MSI re-arms (set store while pending)", s.msi_edge.load(Relaxed)),
                        ("intr page: SET re-arms suppressed by top mask", s.msi_edge_top_masked.load(Relaxed)),
                        ("intr page: MSIs by the watchdog", s.msi_watchdog.load(Relaxed)),
                        ("intr page: MSIs at an MSI re-arm", s.msi_rearm.load(Relaxed)),
                    ]
                }));
            }
            bar0 = bar0.with_intr_page(page.clone());
            eprintln!(
                "vfio-user-nvgpu: intr page: BAR0 [0x0, 0x1000) and the interrupt tree [{:#x}, {:#x}) offered as sparse mmap areas of region 0 from a memfd; the reactor applies the guest's stores (sleep bound {} ms, retrigger watchdog {}) (host execution, llm/design/vfio/intr-page.md)",
                d.registers.intr_tree,
                d.registers.intr_tree + intr_page::PAGE,
                cfg.sleep_ms,
                cfg.retrigger
                    .map_or("off".into(), |p| format!("{} ms", p.as_millis())),
            );
            Some(page)
        }
        None => None,
    };
    // The display front-end page (display/fe_page.rs), read-only for the guest.
    let fe = match intr_page.as_ref().filter(|_| a.display) {
        Some(page) => {
            let fe = FePage::create(page).map_err(|e| anyhow::anyhow!("display page: {e}"))?;
            FePage::check(&vfio_user_nvgpu::display::engine::Engine::handles, &|off| {
                bar0.boot().is_some_and(|b| b.owns_register(off))
            })
            .map_err(|e| anyhow::anyhow!("display page: {e}"))?;
            // Every display engine from now on keeps its status in the page; the one the
            // boot model already made takes it now.
            vfio_user_nvgpu::display::set_fe_page(fe.clone());
            if profile::on() {
                let f = fe.clone();
                profile::register_source(Box::new(move || {
                    use std::sync::atomic::Ordering::Relaxed;
                    let s = &f.stats;
                    vec![
                        ("display page: event acks applied", s.evt_acks.load(Relaxed)),
                        ("display page: enable stores applied", s.en_stores.load(Relaxed)),
                        ("display page: raises", s.raises.load(Relaxed)),
                    ]
                }));
            }
            match bar0.boot_mut() {
                Some(b) if b.ctrl.display.enabled => b.ctrl.display.eng().attach_page(fe.clone()),
                _ => bail!("display page: the display engine is not present"),
            }
            bar0 = bar0.with_fe_page(fe.clone());
            let (base, len) = fe.area();
            eprintln!("vfio-user-nvgpu: display page: BAR0 [{base:#x}, {:#x}) (the display front-end interrupt status) offered read-only; every store traps", base + len);
            Some(fe)
        }
        None => None,
    };
    // The MMU invalidate page (inv_page.rs, llm/design/vfio/intr-page.md §11.3): a fourth area.
    let inv = if let Some(page) = intr_page.as_ref() {
        let d = chip.data();
        let layout = vfio_user_nvgpu::inv_page::Layout::of(&d.registers, d.gmmu.fault_buffer_entries)
            .map_err(|e| anyhow::anyhow!("invalidate page: {e}"))?;
        let inv = vfio_user_nvgpu::inv_page::InvPage::create(page, layout)
            .map_err(|e| anyhow::anyhow!("invalidate page: {e}"))?;
        inv.check(&|off| bar0.boot().is_some_and(|b| b.owns_register(off)))
            .map_err(|e| anyhow::anyhow!("invalidate page: {e}"))?;
        bar0 = bar0.with_inv_page(inv.clone());
        if let Some(b) = bar0.boot_mut() {
            b.attach_fault_page(inv.clone());
        }
        let (base, len) = inv.area();
        eprintln!(
            "vfio-user-nvgpu: invalidate page: BAR0 [{base:#x}, {:#x}) (the VF MMU invalidate and fault-buffer pointers) offered as a sparse mmap area; the reactor runs each TRIGGER and clears it when done (llm/design/vfio/intr-page.md §11.3)",
            base + len
        );
        Some(inv)
    } else {
        None
    };
    let ro_window = if fe.is_some() {
        use vfio_user_nvgpu::display::ro_chan_page::RoChanPage;
        let intr = intr_page.as_ref().context("read-only window page needs the interrupt memfd")?;
        let page = Arc::new(RoChanPage::create_all(intr).map_err(anyhow::Error::msg)?);
        bar0 = bar0.with_ro_chan_page(page.clone()).map_err(anyhow::Error::msg)?;
        let (base, len) = page.area();
        eprintln!("vfio-user-nvgpu: read-only window page: BAR0 [{base:#x}, {:#x}) exact emulated values; incremental publication, every store remains trapped; its file cannot be mapped writable, and every client gets a new one", base + len);
        Some(page)
    } else {
        None
    };
    // The GSP falcon's page (gsppage.rs), where the queues' registers are.
    let gsp_page_place = match (&intr_page, bar0.boot()) {
        (Some(intr), Some(boot)) => boot.gsp_page_base().map(|base| (intr, base)),
        _ => Err("needs the interrupt page and the boot model".to_string()),
    };
    let gsp_page = match gsp_page_place {
        Ok((intr, base)) => {
            let page = vfio_user_nvgpu::gsppage::GspPage::create(intr, base).map_err(|e| anyhow::anyhow!("GSP page: {e}"))?;
            bar0 = bar0.with_gsp_page(page.clone()).map_err(|e| anyhow::anyhow!("GSP page: {e}"))?;
            let (base, len) = page.area();
            eprintln!("vfio-user-nvgpu: GSP page: BAR0 [{base:#x}, {:#x}) offered read-only; every store traps", base + len);
            Some(page)
        }
        Err(e) => {
            eprintln!("vfio-user-nvgpu: GSP page: trapped ({e})");
            None
        }
    };
    // The usermode page (um_page.rs, llm/design/vfio/intr-page.md §12.2): a fifth area, the
    // clock and the doorbell as memory the reactor owns.
    let um = match (&intr_page, bar0.boot()) {
        (Some(page), Some(boot)) => {
            let layout = vfio_user_nvgpu::um_page::Layout::of(&chip.data().registers)
                .map_err(|e| anyhow::anyhow!("usermode page: {e}"))?;
            layout.check(&|off| boot.owns_register(off))
                .map_err(|e| anyhow::anyhow!("usermode page: {e}"))?;
            let clock = boot.ctrl.channels.gpu_clock();
            let um = vfio_user_nvgpu::um_page::UmPage::create_with_clock(page, layout, clock)
                .map_err(|e| anyhow::anyhow!("usermode page: {e}"))?;
            bar0 = bar0.with_um_page(um.clone());
            let (base, len) = um.area();
            eprintln!(
                "vfio-user-nvgpu: usermode page: BAR0 [{base:#x}, {:#x}) (TIME_0/1 and the doorbell) offered as a sparse mmap area; the reactor publishes the clock and rings the channel each doorbell names, with a watchdog scan every {} ms; the token pool's ioeventfds are not offered (llm/design/vfio/intr-page.md §12.2)",
                base + len,
                vfio_user_nvgpu::um_page::WATCHDOG.as_millis()
            );
            Some(um)
        }
        _ => None,
    };
    // The reactor's side of the page; from here on raises go through it. A flush read wakes
    // it for the trigger that follows in the invalidate page.
    let mut flush_wake = None;
    let page_hook: Option<PageHook> = match &intr_page {
        Some(p) => {
            let (hook, wake) = PageHook::new(p.clone()).context("intr page wake eventfd")?;
            if inv.is_some() {
                flush_wake = Some(wake.try_clone().context("flush wake eventfd")?);
            }
            intr_shared.attach_page(wake);
            if intr_shared.attach_direct(p) {
                eprintln!("vfio-user-nvgpu: intr page: direct completion on: a raise writes the page and then the MSI on the raising thread");
            }
            let hook = match &fe {
                Some(_) => hook.with_display(),
                None => hook,
            };
            Some(hook)
        }
        None => None,
    };
    let reactor_wake = page_hook.as_ref().map(|h| h.raise_wake.clone());
    let guest_ram = match (&host_mem, a.register_guest_ram, a.identity_dma_table) {
        (Some(hm), true, _) => GuestRam::Register(hm.clone()),
        (_, _, true) => GuestRam::Identity,
        _ => GuestRam::Plain,
    };
    // With host execution the guest's DMA addresses are its GPAs: its shadow maps translate
    // registered RAM, and the guest loads no helper (every production launcher set
    // LVFIO_GUEST_DMA_GPA=1 with host execution until 2026-09-30).
    let mut device = Device::new(cfg, bar0, trace)
        .with_guest_dma_gpa(a.host_exec)
        .with_guest_ram(guest_ram, a.dma_ranges.clone())
        .with_intr_shared(intr_shared.clone());
    if let Some(r) = host_mem
        .as_ref()
        .and_then(|h| h.lock().unwrap().reservation().cloned())
    {
        device.log_event(&format!(
            "hostmem: reservation [{:#x}, {:#x}) held (handle {:#x}); FB layout {layout:?}",
            r.base,
            r.end(),
            r.handle
        ));
    }

    if let Ok(meta) = std::fs::symlink_metadata(socket) {
        use std::os::unix::fs::FileTypeExt;
        if meta.file_type().is_socket() {
            std::fs::remove_file(socket)
                .with_context(|| format!("remove stale {}", socket.display()))?;
        }
    }
    let bar1_area = bar1_export.as_ref().map(|e| Bar1Area {
        fd: e.raw_fd(),
        len: e.len,
    });
    let bar0_areas = match &intr_page {
        Some(p) => {
            let ro_areas: Vec<_> = fe
                .iter()
                .map(|f| f.area())
                .chain(ro_window.as_ref().map(|p| p.area()))
                .chain(gsp_page.as_ref().map(|p| p.area()))
                .collect();
            let read_only = if ro_areas.is_empty() {
                None
            } else {
                Some((p.seal_ro().map_err(anyhow::Error::msg)?, ro_areas))
            };
            Some(Bar0Areas {
                fd: p.raw_fd(),
                areas: p
                    .areas()
                    .into_iter()
                    .chain(inv.as_ref().map(|i| i.area()))
                    .chain(um.as_ref().map(|u| u.area()))
                    .collect(),
                read_only,
            })
        }
        None => None,
    };
    for l in config_block(&ConfigView {
        a,
        env: &env,
        poll: poll.mode.name(),
        compression: compression_granted,
        pool_mib: bar1_pool.map(|b| b >> 20),
        doorbell_tokens,
        guest_tokens: guest_tokens.as_ref().map(|g| g.len()),
        rpc_ioeventfd: rpc_head.is_some(),
        intr_page: intr_page.is_some(),
        display_page: fe.is_some(),
        usermode_page: um.is_some(),
        invalidate_page: inv.is_some(),
        bar2_memfd: bar2_region.is_some(),
    }) {
        eprintln!("vfio-user-nvgpu: config: {l}");
    }
    // The listening socket stays open across clients (a VMM reboot connects a new client,
    // `client_waiting`); a duplicate of it tells whether one is waiting.
    let listener = std::os::unix::net::UnixListener::bind(socket)
        .with_context(|| format!("vfio-user server: bind {}", socket.display()))?;
    let _socket_file = SocketFile(socket.to_path_buf());
    let waiting = listener.try_clone().context("vfio-user server: duplicate the listener")?;
    let mut server = Server::from_owned_fd(
        std::os::fd::OwnedFd::from(listener),
        true,
        irqs(),
        regions_with_pages(&a.board_data, bar1_area, bar2_region.as_ref(), bar0_areas),
    );
    // Trapped accesses come through shared memory where the VMM offers it, else the socket.
    server.enable_region_shmem(BAR_SHMEM_SPIN);
    // The datamatch doorbell eventfds: the pool's first (registered first, so KVM passes
    // them first: Linux's libcuda rings pool tokens), then the guest tokens'. Both only
    // when the reactor reads them; with the usermode page the doorbell is memory, so no
    // ioeventfd could fire and none is offered (the reactor still runs, with the page's
    // scan).
    let token_readers = if token_reactor_on {
        let offset = chip.data().registers.usermode_doorbell;
        let mut readers = Vec::new();
        if let Some(n) = doorbell_tokens {
            let subs = if um.is_some() {
                Vec::new()
            } else {
                doorbell_token_sub_regions(offset, n).context("doorbell token eventfds")?
            };
            for (sub_region, reader) in subs {
                server
                    .add_ioeventfd(VFIO_PCI_BAR0_REGION_INDEX, sub_region)
                    .map_err(|e| anyhow::anyhow!("doorbell token sub-region: {e}"))?;
                readers.push(reader);
            }
            eprintln!(
                "vfio-user-nvgpu: doorbell tokens: BAR0 {offset:#x}, 4 bytes, {n} sub-region(s) with datamatch {:#x}..={:#x} and one eventfd each, offered through VFIO_USER_DEVICE_GET_REGION_IO_FDS; a channel gets a pool token at its first (trapped) doorbell, written to its work-submit-token notifier entry (llm/design/vfio/doorbell-token-pool.md)",
                tokens::TOKEN_BASE,
                tokens::TOKEN_BASE + n as u32 - 1,
            );
        }
        let mut guest = Vec::new();
        if let Some(g) = guest_tokens.as_ref() {
            let values = g.values();
            let subs = if um.is_some() {
                Vec::new()
            } else {
                doorbell_value_sub_regions(offset, &values).context("guest token eventfds")?
            };
            for ((sub_region, reader), v) in subs.into_iter().zip(values) {
                server
                    .add_ioeventfd(VFIO_PCI_BAR0_REGION_INDEX, sub_region)
                    .map_err(|e| anyhow::anyhow!("guest token sub-region: {e}"))?;
                guest.push((v, reader));
            }
            eprintln!(
                "vfio-user-nvgpu: doorbell guest tokens: BAR0 {offset:#x}, 4 bytes, {} sub-region(s) with datamatch runlist << 16 | chid, runlists {:?} interleaved per ChID then {:?} one by one, ChIDs 0..{}, one eventfd each, offered through VFIO_USER_DEVICE_GET_REGION_IO_FDS; a write of one of them is rung as its trapped write (llm/design/vfio/doorbell-token-pool.md (g))",
                g.len(),
                g.hot,
                g.rest,
                g.chids,
            );
        }
        Some((offset, readers, guest))
    } else {
        None
    };
    // Trapped accesses served without the device mutex (device.rs `Routes`,
    // llm/design/vfio/display-own-clock.md §2.4): the interrupt page's two pages and, with the
    // page, the MSI re-arm; with the display, its status registers (display/core_path.rs).
    let display_route = a.display.then(|| vfio_user_nvgpu::device::DisplayRoute {
        slot: device.display_slot(),
        mem: device.mem_view(),
    });
    let routes = Routes {
        terminal_fault: Some(device.terminal_fault_handle()),
        intr_page: intr_page.clone(),
        rearm: intr_page.as_ref().and_then(|_| {
            let b = &chip.data().bar0;
            (b.pcfg_size >= NV_XVE_CYA_2 + 4).then_some(b.pcfg + NV_XVE_CYA_2)
        }),
        display: display_route.clone(),
        fe_page: fe.clone(),
    };
    // The MSI re-arm write as an ioeventfd, read by the token pool's reactor
    // (llm/design/vfio/intr-page.md §4).
    let rearm = if a.host_exec {
        let b = &chip.data().bar0;
        if b.pcfg_size < NV_XVE_CYA_2 + 4 {
            bail!(
                "MSI re-arm ioeventfd: this chip's NV_PCFG mirror ({:#x} bytes at {:#x}) has no NV_XVE_CYA_2",
                b.pcfg_size,
                b.pcfg
            );
        }
        let offset = b.pcfg + NV_XVE_CYA_2;
        let (sub_region, reader) = msi_rearm_sub_region(offset).context("MSI re-arm eventfd")?;
        server
            .add_ioeventfd(VFIO_PCI_BAR0_REGION_INDEX, sub_region)
            .map_err(|e| anyhow::anyhow!("MSI re-arm sub-region: {e}"))?;
        eprintln!(
            "vfio-user-nvgpu: msi re-arm ioeventfd: BAR0 {offset:#x} (NV_XVE_CYA_2), 4 bytes, no datamatch, offered through VFIO_USER_DEVICE_GET_REGION_IO_FDS and read by the token pool's reactor; a client that does not register it keeps trapping the write (llm/design/vfio/intr-page.md §4)"
        );
        Some((offset, reader))
    } else {
        None
    };
    let rpc = match rpc_head {
        Some((offset, sub_region, reader)) => {
            server
                .add_ioeventfd(VFIO_PCI_BAR0_REGION_INDEX, sub_region)
                .map_err(|e| anyhow::anyhow!("command-queue head sub-region: {e}"))?;
            device.set_rpc_ioeventfd(offset);
            eprintln!(
                "vfio-user-nvgpu: rpc ioeventfd: BAR0 {offset:#x} (NV_PGSP_QUEUE_HEAD(0)), 4 bytes, no datamatch, offered through VFIO_USER_DEVICE_GET_REGION_IO_FDS and read by the token pool's reactor and before every trapped access of the GSP page; the head value is taken from the command ring; a client that does not register it keeps trapping the write ({RPC_IOEVENTFD_ENV}=1, llm/design/vfio/gsp-transport-615.md §11)"
            );
            Some((offset, reader))
        }
        None => None,
    };
    eprintln!(
        "vfio-user-nvgpu: guest ABI {} ({})",
        describe_guest_abi(a.guest_abi),
        a.guest_abi.map_or("transport read from the guest".to_string(), |g| format!("{:?}", g.transport()))
    );
    eprintln!(
        "vfio-user-nvgpu: {} (BOOT_0 {:#010x}, driver {}) on {}, boot model {}, FB {} MiB, ROM {} bytes, PROM image {} bytes, trace {}",
        chip.data().short_name,
        identity.boot_0,
        describe_guest_abi(a.guest_abi),
        socket.display(),
        if a.boot_model { "on" } else { "off" },
        a.fb_mib,
        device_rom_len(&a.rom),
        a.vbios.as_ref().map_or_else(|| device_rom_len(&a.rom), |p| device_rom_len(p)),
        a.trace
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "off".into())
    );
    let device = Arc::new(Mutex::new(device));
    let host_control_pump = if let Some(worker) = &host_control_worker {
        let service = worker.service();
        let device = device.clone();
        Some(
            std::thread::Builder::new()
                .name("host-ctrl-pump".into())
                .spawn(move || {
                    let mut seen = 0;
                    while service.wait(&mut seen) {
                        let mut device =
                            vfio_user_nvgpu::dlock::lock(&device, "host control completion");
                        if let Err(error) = device.complete_host_controls() {
                            eprintln!("vfio-user-nvgpu: host control completion failed: {error}");
                            break;
                        }
                    }
                })
                .context("spawn host-control completion pump")?,
        )
    } else {
        None
    };

    let mut page_hook: Option<Box<dyn vfio_user_nvgpu::poll::Hook>> = page_hook.map(|h| {
        let h = match &inv {
            Some(i) => {
                let d = device.clone();
                h.with_invalidate(
                    i.clone(),
                    Arc::new(move |t| {
                        vfio_user_nvgpu::dlock::lock(&d, "invalidate page").invalidate_from_page(t)
                    }),
                )
            }
            None => h,
        };
        let h = match &um {
            Some(u) => {
                let d = device.clone();
                let page = u.clone();
                let early = Mutex::new(vfio_user_nvgpu::early::ByToken::new(doorbell_tokens.unwrap_or(0)));
                h.with_usermode(
                    u.clone(),
                    Arc::new(move |ask| {
                        use vfio_user_nvgpu::um_page::Ask;
                        let mut early = early.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        let serve = |early: &mut vfio_user_nvgpu::early::ByToken, ask: Ask| {
                            let hint = ask.token();
                            match ask {
                                Ask::Again(v) => return usize::from(early.ring(v)),
                                Ask::Look => return 0,
                                _ => {}
                            }
                            if hint.is_some_and(|t| early.ring(t)) {
                                return 1;
                            }
                            let before = vfio_user_nvgpu::early::GATE.count();
                            let mut dev = vfio_user_nvgpu::dlock::lock(&d, "usermode page reactor");
                            if let Some(rung) = (ask == Ask::Scan).then(|| early.scan(&mut dev, before)).flatten() {
                                return rung;
                            }
                            early.settle(&mut dev);
                            let rung = match ask {
                                Ask::Scan => dev.ring_recent(vfio_user_nvgpu::um_page::IN_USE),
                                _ => dev.doorbell_from_page(hint),
                            };
                            if hint.is_some() {
                                page.stats.beside.fetch_add(dev.ring_beside() as u64, std::sync::atomic::Ordering::Relaxed);
                            }
                            early.renew(&mut dev, before, hint);
                            rung
                        };
                        let rung = serve(&mut early, ask);
                        if !matches!(ask, Ask::Ring(_) | Ask::Again(_) | Ask::Look) || !early.beside() {
                            return rung;
                        }
                        let more = serve(&mut early, Ask::Scan);
                        page.stats.beside.fetch_add(more as u64, std::sync::atomic::Ordering::Relaxed);
                        rung + more
                    }),
                )
            }
            None => h,
        };
        Box::new(h) as Box<dyn vfio_user_nvgpu::poll::Hook>
    });
    if a.display {
        // The display clock advances the engine at its ticks, as the card's display runs on
        // its own clock: latches, a flip's FINISHED one frame later and LAST_DATA happen at
        // the tick whether or not the guest reads a display register then (with the display
        // page its status reads no longer trap at all; without it a KMD waiting for FINISHED
        // in memory reads none either).
        // While the device mutex is held (a mirror build, a shadow walk) the tick runs
        // without it, through guest memory and the pinned FB record windows
        // (display/core_path.rs, llm/design/vfio/display-own-clock.md §2.5); what those cannot
        // reach waits for the next tick that gets the mutex.
        let d = device.clone();
        let route = display_route.clone();
        if fe.is_some() {
            use vfio_user_nvgpu::display::engine::{ticker, DriverOutcome};
            ticker().set_scoped_driver(Arc::new(move || {
                match vfio_user_nvgpu::dlock::try_lock(&d, "display clock tick") {
                    Some(mut g) => {
                        // The tick's one raise, completed while Device owns the engine.
                        if g.display_tick() { ticker().raise(); }
                    }
                    None => { if let Some(route) = route.as_ref() { route.tick_exact_and_raise(); } }
                }
                DriverOutcome::Delivered
            }));
        } else {
            vfio_user_nvgpu::display::engine::ticker().set_driver(Arc::new(move || {
                match vfio_user_nvgpu::dlock::try_lock(&d, "display clock tick") {
                    Some(mut g) => g.display_tick(),
                    None => route.as_ref().is_some_and(|r| r.tick()),
                }
            }));
        }
    }
    // The held-ring completer (ringgate.rs, llm/design/vfio/execution.md §9.1): while doorbells
    // are held for their root's shadow jobs, it waits for the worker's progress without the
    // device lock and takes the lock briefly to forward the rings that are ready. It also
    // rings the doorbell writes the vfio-user loop posted without the lock (§9.9).
    let completer = {
        let d = device.clone();
        let gate = vfio_user_nvgpu::ringgate::global();
        std::thread::Builder::new()
            .name("ring-completer".into())
            .spawn(move || {
                let mut seen = u64::MAX;
                while let Some(g) = gate.wait_ready(seen, std::time::Duration::from_millis(50)) {
                    seen = g;
                    if gate.has_posted() {
                        vfio_user_nvgpu::dlock::lock(&d, "posted doorbells").ring_posted(&gate, false);
                    }
                    if gate.has_userd() {
                        vfio_user_nvgpu::dlock::lock(&d, "shadow USERD rings").ring_polled_userds(&gate);
                    }
                    // A parked batch of BAR1 pool moves holds rings, and no trapped access
                    // need follow (llm/design/vfio/bar1-pool.md §17).
                    if gate.take_pool_step() {
                        vfio_user_nvgpu::dlock::lock(&d, "BAR1 pool clock").continue_pool();
                    }
                    if gate.waiting() == 0 {
                        continue;
                    }
                    vfio_user_nvgpu::dlock::lock(&d, "held ring completer").complete_held_rings();
                }
            })
            .context("spawn the ring completer")?
    };
    // The BAR2 memfd's flush clock: a flush read's owed sync that no hand-over settled
    // within the bound (bar2area.rs `DeferredFlush`, llm/design/vfio/display-pacing.md).
    let flush_clock = device
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .bar2_flush_clock();
    if let Some(c) = flush_clock {
        if let Some(w) = flush_wake {
            c.announce_to(w);
        }
        let d = device.clone();
        c.spawn_clock(Box::new(move || {
            vfio_user_nvgpu::dlock::lock(&d, "bar2 flush clock").settle_bar2_flush()
        }))
        .context("bar2 flush clock")?;
    }
    let mut readers = Vec::new();
    if let Some((offset, token_eventfds, guest_eventfds)) = token_readers {
        readers.push((
            "tokens",
            spawn_token_reader_hooked(
                device.clone(),
                offset,
                token_eventfds,
                guest_eventfds,
                token_reactor,
                page_hook.take(),
                rearm,
                rpc,
                routes.clone(),
            )
            .context("doorbell token reader")?,
        ));
    }
    if page_hook.is_some() {
        bail!("intr page: no doorbell reactor to run the page in");
    }
    if poll.mode != vfio_user_nvgpu::poll::Mode::Off {
        eprintln!(
            "vfio-user-nvgpu: doorbell poll: {} reader ({}={}, pin {:?})",
            poll.mode.name(),
            vfio_user_nvgpu::poll::POLL_ENV,
            poll.mode.name(),
            poll.pin
        );
    }
    let soak_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let soak = spawn_soak_thread(device.clone(), host_mem.clone(), soak_stop.clone());
    // Hung graphics work of the guest (limits.rs `Strikes`): with or without a display, and
    // whether or not the guest makes a trapped access meanwhile.
    let graphics_guard = if host_mem.is_some() {
        let d = device.clone();
        let stop = soak_stop.clone();
        Some(std::thread::Builder::new().name("graphics-guard".into()).spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                // Sooner for an event of the guest's compute objects (objevents.rs).
                vfio_user_nvgpu::objevents::wait(std::time::Duration::from_millis(100));
                vfio_user_nvgpu::dlock::lock(&d, "graphics guard").guard_graphics();
            }
        }).context("spawn the graphics guard")?)
    } else {
        None
    };
    // The page faults of the guest's CUDA channels (boot/faults.rs).
    let uvm_faults = uvm.clone().map(|m| {
        let (d, stop) = (device.clone(), soak_stop.clone());
        std::thread::Builder::new().name("uvm-faults".into()).spawn(move || {
            let _ = vfio_user_nvgpu::poll::wake_promptly(std::time::Duration::from_micros(100));
            let mut again = None;
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                let woken = m.wait(again.unwrap_or(std::time::Duration::from_secs(1))).then(std::time::Instant::now);
                // A ring that runs just now takes the faults itself. The device is not slept for:
                // the rings of a repair follow each other closely.
                let mut dev = None;
                while let Some(t) = woken.filter(|_| m.waiting()) {
                    if !vfio_user_nvgpu::um_page::RINGING.load(std::sync::atomic::Ordering::Acquire) {
                        dev = vfio_user_nvgpu::dlock::try_lock(&d, "page faults");
                    }
                    if dev.is_some() || t.elapsed() > vfio_user_nvgpu::uvmhost::TAKEN {
                        break;
                    }
                    std::hint::spin_loop();
                }
                if dev.is_none() && woken.is_some() && !m.waiting() {
                    again = Some(vfio_user_nvgpu::uvmhost::TAKEN);
                    continue;
                }
                let mut dev = dev.unwrap_or_else(|| vfio_user_nvgpu::dlock::lock(&d, "page faults"));
                m.looking();
                again = dev.uvm_service();
            }
        })
    }).transpose().context("spawn the page fault thread")?;
    // Private USERD needs progress even before display initialization or in a headless
    // guest. The host sees guest submissions only after the shadow mapping barrier.
    let userd_poll = if a.host_exec {
        let d = device.clone();
        let stop = soak_stop.clone();
        // Without the device lock (llm/design/vfio/execution.md §9.11): USERD GP_GET and GP_PUT
        // are plain memory on the card. The poller harvests the GPU-owned words under each
        // channel's own USERD mutex and posts the channels with entries not yet forwarded;
        // the ring completer rings those under the lock. C75: the locked poll held the lock
        // 897k times (19.9 s).
        let view = d.lock().unwrap_or_else(PoisonError::into_inner).mem_view();
        let gate = vfio_user_nvgpu::ringgate::global();
        Some(std::thread::Builder::new().name("shadow-userd".into()).spawn(move || {
            let mut cursor = 0usize;
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(std::time::Duration::from_millis(1));
                if stop.load(std::sync::atomic::Ordering::Acquire) { break }
                let watch = vfio_user_nvgpu::mirror::userd_watch();
                if watch.is_empty() {
                    continue;
                }
                let mem = view.read().unwrap_or_else(PoisonError::into_inner).clone();
                // At most 32 channels a tick, round-robin, as the locked poll did.
                let n = watch.len().min(32);
                for k in 0..n {
                    let (chid, slot) = &watch[(cursor + k) % watch.len()];
                    if slot.poll(&mem) {
                        gate.post_userd(*chid);
                    }
                }
                cursor = (cursor + n) % watch.len();
            }
        }).context("spawn shadow USERD poller")?)
    } else {
        None
    };
    // A long software CE transfer runs in slices (channel.rs `CE_SLICE`) so that the
    // vfio-user loop answers between them; the next slice runs on this clock, with or
    // without a display tick or another doorbell. Registered guest RAM is applied here too.
    let ce_slices = {
        let d = device.clone();
        let stop = soak_stop.clone();
        std::thread::Builder::new()
            .name("ce-slices".into())
            .spawn(move || {
                let mut pace = vfio_user_nvgpu::channel::SlicePace::default();
                vfio_user_nvgpu::channel::set_slice_clock();
                // Its short waits end on time; without the right to ask, 50 us late.
                let _ = vfio_user_nvgpu::poll::wake_promptly(std::time::Duration::from_micros(100));
                // How long the last pass continued a run.
                let mut took = None;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    // A run stopped at its budget continues after a short pause (channel.rs
                    // `SlicePace`). The flag is read once per pass: reading it takes it.
                    // A channel that waits for the shadow worker ends the pause.
                    std::thread::park_timeout(pace.pause(took.take()));
                    // One that waits for the device's copy engine is waited for in there.
                    if vfio_user_nvgpu::channel::ce_work_pending() {
                        let mut d = vfio_user_nvgpu::dlock::lock(&d, "software run continuation");
                        let t0 = std::time::Instant::now();
                        d.continue_ce_slices();
                        took = Some(t0.elapsed());
                    }
                    // A software channel blocked on a semaphore acquire continues once the
                    // release is there, as the host re-evaluates an acquire (channel.rs
                    // `AcquireWait`), not at the next doorbell of any channel.
                    if vfio_user_nvgpu::channel::acquire_waits_pending() {
                        vfio_user_nvgpu::dlock::lock(&d, "acquire recheck").recheck_acquires();
                    }
                    // Guest RAM registered off the loop joins the table without waiting
                    // for the next access (registrar.rs).
                    if vfio_user_nvgpu::registrar::registrations_done() {
                        vfio_user_nvgpu::dlock::lock(&d, "registrations").apply_registrations();
                    }
                }
            })
            .context("spawn the software CE slice clock")?
    };
    // A live state dump on request: `echo state > <state dir>/device-ctl` prints every
    // channel, host object and the interrupt state into this log (device.rs `state_dump`).
    let device_ctl = {
        let d = device.clone();
        let stop = soak_stop.clone();
        let page = intr_page.clone();
        let path = socket.parent().map(|p| p.join("device-ctl"));
        std::thread::Builder::new()
            .name("device-ctl".into())
            .spawn(move || {
                let Some(path) = path else { return };
                let _ = std::fs::remove_file(&path);
                let mut n = 0u32;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    let Ok(cmd) = std::fs::read_to_string(&path) else { continue };
                    let _ = std::fs::remove_file(&path);
                    if cmd.trim() != "state" {
                        eprintln!("vfio-user-nvgpu: device-ctl: unknown command {:?} (known: state)", cmd.trim());
                        continue;
                    }
                    n += 1;
                    let t0 = std::time::Instant::now();
                    let mut lines = vfio_user_nvgpu::dlock::lock(&d, "device-ctl").state_dump();
                    if let Some(p) = &page {
                        lines.push(p.state_line());
                    }
                    for l in &lines {
                        eprintln!("vfio-user-nvgpu: state {n}: {l}");
                    }
                    eprintln!(
                        "vfio-user-nvgpu: state {n}: {} line(s) in {} us",
                        lines.len(),
                        t0.elapsed().as_micros()
                    );
                }
            })
            .context("spawn the device-ctl reader")?
    };
    let mut backend = SharedDevice::new(device.clone(), routes);
    let mut clients = 1u32;
    // From here on the device opens by name only what lies in these directories: device-ctl,
    // display-ctl, the DMA table, dumps and the persistent settings.
    let record = std::env::var_os(vfio_user_nvgpu::recorded::RECORD_HOST_ENV).map(PathBuf::from);
    let dirs: Vec<PathBuf> = [
        Some(socket),
        a.trace.as_deref(),
        a.dma_ranges.as_deref(),
        vfio_user_nvgpu::families::persist_path().map(PathBuf::as_path),
        record.as_deref(),
        profile::requested().then(|| profile::prefix(a.trace.as_deref())).as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|p| p.parent().map(Path::to_path_buf))
    .collect();
    for l in vfio_user_nvgpu::confine::confine(&dirs).context("confine the process")? {
        eprintln!("vfio-user-nvgpu: {l}");
    }
    let result = loop {
        let r = server.run(&mut backend).map_err(|e| anyhow::anyhow!("vfio-user server: {e}"));
        if r.is_err() || !client_waiting(&waiting, RECONNECT_WINDOW) {
            break r;
        }
        let mut d = vfio_user_nvgpu::dlock::lock(&device, "client change");
        if let Err(e) = d.client_gone() {
            eprintln!(
                "vfio-user-nvgpu: a new client connected, but the previous client's state was not released ({e}); ending the session"
            );
            break r;
        }
        clients += 1;
        eprintln!(
            "vfio-user-nvgpu: client {clients}: the previous client closed the connection and a new one connected (a VMM reboot): device reset, the previous client's memory regions and IRQ eventfds released; {}",
            soak_line("new client", d.soak_counts(), host_mem.as_ref())
        );
    };
    soak_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = ce_slices.join();
    let _ = device_ctl.join();
    if let Some(t) = userd_poll {
        let _ = t.join();
    }
    if let (Some(m), Some(t)) = (&uvm, uvm_faults) {
        m.wake();
        let _ = t.join();
    }
    if let Some(t) = graphics_guard {
        let _ = t.join();
    }
    if let Some(t) = soak {
        let _ = t.join();
    }
    vfio_user_nvgpu::ringgate::global().stop();
    let _ = completer.join();
    if let Err(e) = vfio_user_nvgpu::flight::write() {
        eprintln!("vfio-user-nvgpu: flight recorder: {e}");
    }
    if let Some(worker) = &host_control_worker {
        if let Err(error) = device
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain_host_controls()
        {
            eprintln!("vfio-user-nvgpu: host control final drain failed: {error}");
        }
        worker.service().stop_pump();
    }
    if let Some(pump) = host_control_pump {
        pump.join()
            .map_err(|_| anyhow::anyhow!("host-control completion pump panicked"))?;
    }
    let mut device = vfio_user_nvgpu::dlock::lock(&device, "exit");
    // The soak line at exit, before the teardown (what the guest's session left held), and
    // after it (what survived the teardown: every host object count should be 0).
    eprintln!(
        "vfio-user-nvgpu: {}",
        soak_line("exit", device.soak_counts(), host_mem.as_ref())
    );
    // The client is gone: free the descriptors and the reservation before exiting.
    device.shutdown();
    let mut closed = None;
    if let Some(hm) = &host_mem {
        let (log, c) = match hm.lock() {
            Ok(mut h) => (h.shutdown(), h.fail_closed().map(str::to_owned)),
            Err(p) => {
                let mut h = p.into_inner();
                (h.shutdown(), h.fail_closed().map(str::to_owned))
            }
        };
        log.iter()
            .for_each(|l| eprintln!("vfio-user-nvgpu: hostmem: {l}"));
        closed = c;
        let h = hm.lock().unwrap_or_else(PoisonError::into_inner);
        let held = h.soak_held();
        eprintln!(
            "vfio-user-nvgpu: {}; {}; {}; {}",
            vfio_user_nvgpu::soak::line("after teardown", vfio_user_nvgpu::soak::rss_kib(), None, Some(&held), None),
            h.guard().line(),
            h.limits().line(),
            vfio_user_nvgpu::limits::host_time().line()
        );
    }
    eprint!("{}", device.summary());
    if let Some(line) = vfio_user_nvgpu::hostboost::summary() {
        eprint!("{line}");
    }
    for (name, st) in &readers {
        eprint!("{}", st.summary(name));
    }
    if let Some(p) = &intr_page {
        eprint!("{}", p.summary());
    }
    if vfio_user_nvgpu::launch::fast() {
        eprint!("{}", vfio_user_nvgpu::launch::fast_summary());
    }
    if let Some(f) = &fe {
        eprint!("{}", f.summary());
    }
    if let Some(i) = &inv {
        eprint!("{}", i.summary());
    }
    if let Some(u) = &um {
        eprint!("{}", u.summary());
    }
    if let (Some(w), Some(_)) = (&reactor_wake, &fe) {
        eprintln!(
            "reactor wake-up after a display raise (blocked reactor): {}",
            w.lock().unwrap_or_else(PoisonError::into_inner).describe()
        );
    }
    drop(device);
    let worker_result = host_control_worker.map_or(Ok(()), |worker| worker.stop());
    profile::dump_at_exit();
    worker_result.map_err(anyhow::Error::msg)?;
    if let Some(why) = closed {
        // Fail closed (P20 item 4a): never report a clean exit when host state the GPU
        // could still reach was kept; the fd close at exit hands it to the host RM.
        eprintln!("vfio-user-nvgpu: exit {FAIL_CLOSED_EXIT}: teardown failed closed ({why})");
        std::process::exit(FAIL_CLOSED_EXIT);
    }
    result
}

/// Exit status of a teardown that failed closed (hostmem.rs `run_teardown`).
const FAIL_CLOSED_EXIT: i32 = 3;

/// How long the device waits for a new client after one closed the connection. Cloud
/// Hypervisor's reboot connects its new client within about 0.7 s (C100: the reset event
/// at 439.62 s, the new client's connection at 440.46 s); a VMM that exited sends none,
/// and the device's exit waits this long.
const RECONNECT_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

/// Whether a client connects to `listener` within `window` (one already waiting in the
/// backlog counts): poll(2) for POLLIN on the listening socket.
fn client_waiting(listener: &impl std::os::fd::AsRawFd, window: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + window;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let mut p = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the duration of the call.
        let n = unsafe { libc::poll(&mut p, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        if n > 0 {
            return p.revents & libc::POLLIN != 0;
        }
        if n == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// The socket file goes when `serve` returns (as `vfio_user::Server` removes a socket it
/// bound itself; this one is bound here so that it outlives one client).
struct SocketFile(PathBuf);

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn device_rom_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// `vfio-user-nvgpu --dma-table-alias <table file> <gpa> <size>`: print the table with
/// the guest's swiotlb pool aliased below 2^40 (dmamap.rs `with_alias`), for the launcher.
fn dma_table_alias(args: &[String]) -> Result<()> {
    let [file, gpa, size] = args else {
        bail!("--dma-table-alias <table file> <gpa hex> <size hex>");
    };
    let hex = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16);
    let t = vfio_user_nvgpu::dmamap::DmaTable::parse(&std::fs::read_to_string(file)?)
        .map_err(anyhow::Error::msg)?;
    let t = t
        .with_alias(
            hex(gpa)?,
            hex(size)?,
            vfio_user_nvgpu::dmamap::LOW_ALIAS_IOVA,
        )
        .map_err(anyhow::Error::msg)?;
    println!("{}", t.module_param());
    Ok(())
}

// Called only during single-threaded startup, before flight, logging or RM.
fn configure(a: &Args, env: &[(String, String)], argv: &[String]) -> Result<()> {
    anyhow::ensure!((1..=1048576).contains(&a.fb_mib), "invalid VRAM size");
    let vm = &a.vm;
    if !a.doctor {
        let origin = |file| if file { "file" } else { "default" };
        let flag = |name| argv.iter().any(|v| v == name);
        let fb_source = if flag("--fb-mib") || flag("--profile") { "command line" }
            else { origin(vm.vram_mib.is_some()) };
        let display_source = if flag("--display") { "command line" } else { origin(vm.display.is_some()) };
        eprintln!("config: guest={} ({}) vmm={} ({}) display={} ({display_source}) vram_mib={} ({fb_source})",
            vm.guest.as_deref().unwrap_or("linux"), origin(vm.guest.is_some()),
            vm.vmm.as_deref().unwrap_or("cloud-hypervisor"), origin(vm.vmm.is_some()),
            if a.display { "on" } else { "off" }, a.fb_mib);
        eprintln!("config: network={} ({})", vm.network(), origin(vm.network.is_some()));
        eprintln!("config: memory_mib={} ({}) vcpus={} ({}) disk={} ({})",
            vm.ram() >> 20, origin(vm.memory_mib.is_some()), vm.vcpus.unwrap_or(8), origin(vm.vcpus.is_some()),
            vm.disk.as_deref().unwrap_or(Path::new("disk.qcow2")).display(), origin(vm.disk.is_some()));
        for (k, v) in env.iter().filter(|(k, _)| settings::lookup(k).is_some()) {
            eprintln!("config: {k}={v} (environment)");
        }
    }
    for (key, value) in vm.switches(Path::new("/sys/module/leandro_uvm").is_dir()) {
        if std::env::var_os(key).is_none() {
            // SAFETY: main has not started any threads yet.
            unsafe { std::env::set_var(key, &value) };
            if !a.doctor {
                let source = if key == "LVFIO_GUEST_RAM_BYTES" && vm.memory_mib.is_some() { "file" } else { "default" };
                eprintln!("config: {key}={value} ({source})");
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("--dma-table-alias") {
        return dma_table_alias(&argv[2..]);
    }
    let env = settings::environment();
    let unknown = settings::unread(&env);
    for (name, _) in &env {
        if unknown.contains(name) {
            bail!("unknown or obsolete variable {name}, remove it and use the LVFIO_ names in settings.rs");
        }
        if name == vfio_user_nvgpu::hostabi::ENV && !cfg!(debug_assertions) {
            bail!("{name} is disabled in release builds");
        }
    }
    let a = parse_args()?;
    if a.doctor || a.host_exec {
        configure(&a, &env, &argv)?;
    }
    if a.doctor {
        // SAFETY: identity query only. Never spawn the query helper as root.
        anyhow::ensure!(unsafe { libc::geteuid() } != 0, "run doctor as the VM user");
    }
    if a.print_name && !a.doctor {
        let name = StaticIdentity::guest_name(&a.board, a.fb_mib << 20);
        println!("{name}");
        return Ok(());
    }
    let privilege = if a.doctor || a.selftest.is_some() {
        Privilege::none()
    } else {
        Privilege::init(a.register_guest_ram)?
    };
    if a.doctor || a.host_rm || a.reserve_vram || a.register_guest_ram {
        if let Err(e) = doctor::check(&a) {
            eprintln!("missing {e:#}");
            std::process::exit(1);
        }
        if a.doctor { return Ok(()); }
    }
    vfio_user_nvgpu::flight::start();
    if a.selftest.is_none() {
        vfio_user_nvgpu::confine::start().context("confine the process")?;
    }
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    if let Some(socket) = &a.selftest {
        let cfg = config_space(&a)?;
        let expect = selftest::Expect {
            chip: a.chip,
            board: &a.board_data,
            pci: cfg.ids(),
            class_revision: cfg.dword(0x08),
            cap_ptr: cfg.byte(0x34),
        };
        let passed = selftest::run(socket, &expect)?;
        println!("selftest passed: {}", passed.join(", "));
        return Ok(());
    }
    serve(&a, a.socket.as_deref().expect("socket is set"), privilege)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_host_control_drain_finishes_actual_call_before_memory_teardown() {
        use std::sync::mpsc;
        use std::time::Duration;
        struct BlockingHost(mpsc::Sender<()>, mpsc::Receiver<()>);
        impl vfio_user_nvgpu::ctrl::HostRm for BlockingHost {
            fn control(&mut self, _: u32, _: u32, _: &mut [u8]) -> u32 {
                self.0.send(()).unwrap();
                self.1.recv_timeout(Duration::from_secs(5)).unwrap();
                0
            }
        }
        let (entered, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let worker =
            vfio_user_nvgpu::host_control::Worker::start(Box::new(BlockingHost(entered, blocked)))
                .unwrap();
        let service = worker.service();
        service.submit(0, 0x2080_a612, vec![0; 54352]).unwrap();
        running.recv_timeout(Duration::from_secs(5)).unwrap();
        let state = Mutex::new(Some(service.clone()));
        let (teardown, observed) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                drain_signal_host_control(&state).unwrap();
                teardown.send(()).unwrap(); // The HostMemory shutdown hook is after this barrier.
            });
            assert!(observed.recv_timeout(Duration::from_millis(30)).is_err());
            release.send(()).unwrap();
            observed.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        assert!(service.submit(0, 0x2080_a612, vec![0; 54352]).is_err());
        worker.stop().unwrap();
    }
}
