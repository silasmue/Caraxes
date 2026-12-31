// SPDX-License-Identifier: MIT
//! Static admission first. Only an admitted PCI function may reach nvidia-smi.
use super::Args;
use anyhow::{bail, ensure, Context, Result};
use std::{fs, path::Path};
use vfio_user_nvgpu::{bar1pool, fb, hostabi, hostfloor::HostGuard, hostmem};

fn select(
    cards: &[(String, String)],
    address: Option<&str>,
    allow: bool,
) -> Result<(String, bool)> {
    let (bdf, id) = match address {
        Some(a) => cards
            .iter()
            .find(|(b, _)| b.eq_ignore_ascii_case(a))
            .context("--gpu must name an NVIDIA display PCI function (dddd:bb:ss.f)")?,
        None => match cards {
            [card] => card,
            [] => bail!("no NVIDIA GPU found in PCI sysfs"),
            _ => bail!("multiple NVIDIA GPUs found, select one with --gpu dddd:bb:ss.f"),
        },
    };
    let tested = id == "0x1f02";
    ensure!(tested || allow,"GPU {bdf} 10de:{} is untested, use an RTX 2070 (10de:1f02) or explicitly pass --allow-untested-gpu",id.trim_start_matches("0x"));
    Ok((bdf.clone(), tested))
}

fn card(a: &Args) -> Result<(String, bool)> {
    let mut cards = Vec::new();
    for entry in fs::read_dir("/sys/bus/pci/devices")? {
        let p = entry?.path();
        if fs::read_to_string(p.join("vendor"))?.trim() == "0x10de"
            && fs::read_to_string(p.join("class"))?.starts_with("0x03")
        {
            cards.push((
                p.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read_to_string(p.join("device"))?.trim().to_owned(),
            ));
        }
    }
    select(&cards, a.gpu.as_deref(), a.allow_untested)
}

fn access(p: &Path, mode: i32) -> Result<()> {
    let path = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())?;
    // SAFETY: NUL-terminated path lives through access, which opens no file.
    if unsafe { libc::access(path.as_ptr(), mode) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("check permissions for {}", p.display()));
    }
    Ok(())
}

fn field<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    s.lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim())
}

fn resources(a: &Args, bdf: &str) -> Result<()> {
    let out = std::process::Command::new("nvidia-smi")
        .args(["-i", bdf, "-q"])
        .output()
        .context("install matching nvidia-smi")?;
    ensure!(
        out.status.success(),
        "nvidia-smi -i {bdf} -q failed, check driver and device permissions"
    );
    let s = String::from_utf8_lossy(&out.stdout);
    ensure!(
        field(&s, "Minor Number") == Some("0"),
        "this backend requires /dev/nvidia0"
    );
    // All existing RM allocations, clock reads and later memory queries use index zero.
    let index = std::process::Command::new("nvidia-smi")
        .args([
            "-i",
            bdf,
            "--query-gpu=index",
            "--format=csv,noheader,nounits",
        ])
        .output()?;
    ensure!(
        index.status.success() && String::from_utf8_lossy(&index.stdout).trim() == "0",
        "this backend requires NVIDIA index 0"
    );
    let gsp = field(&s, "GSP Firmware Version")
        .filter(|v| v.starts_with(|c: char| c.is_ascii_digit()))
        .context("enable GSP firmware on the open NVIDIA driver")?;
    eprintln!("ok GSP {gsp}");
    let free = field(
        s.split_once("FB Memory Usage")
            .context("missing FB memory accounting")?
            .1
            .split("BAR1 Memory Usage")
            .next()
            .unwrap(),
        "Free",
    )
    .and_then(|v| v.strip_suffix(" MiB"))
    .and_then(|v| v.parse::<u64>().ok())
    .context("cannot read free VRAM in MiB")?;
    HostGuard::device()
        .check_reservation(a.fb_mib << 20, free << 20, 1 << 30)
        .map_err(anyhow::Error::msg)?;
    eprintln!("ok VRAM {free} MiB free");
    let (_, _, bar) = bar1pool::parse_smi_bar1(&s).context("cannot read free BAR1")?;
    let need = bar1pool::config(true, a.fb_mib << 20)
        .map_err(anyhow::Error::msg)?
        .unwrap_or(0)
        + fb::bar1_windows(a.fb_mib << 20);
    bar1pool::check_host_bar1(need, Ok(bar)).map_err(anyhow::Error::msg)?;
    eprintln!("ok BAR1 {} MiB free", bar >> 20);
    Ok(())
}

pub(super) fn check(a: &Args) -> Result<()> {
    let (bdf, tested) = card(a)?;
    eprintln!(
        "{} GPU {bdf}",
        if tested { "ok" } else { "warning untested" }
    );
    let version =
        nvrm_sys::running_driver_version().context("install the NVIDIA open kernel driver")?;
    hostabi::resolve(None, Ok(version.clone())).map_err(anyhow::Error::msg)?;
    eprintln!(
        "{} driver {version}",
        if version == "620.85.02" {
            "ok"
        } else {
            "warning accepted, not tested"
        }
    );
    let info = fs::read_to_string(format!("/proc/driver/nvidia/gpus/{bdf}/information"))
        .context("check NVIDIA driver binding")?;
    ensure!(
        field(&info, "Device Minor") == Some("0"),
        "select the PCI address bound to /dev/nvidia0, the only GPU supported by the host RM path"
    );
    let mut failed = false;
    let mut report = |name: &str, result: Result<()>| match result {
        Ok(()) => eprintln!("ok {name}"),
        Err(e) => {
            failed = true;
            eprintln!("missing {name} {e:#}");
        }
    };
    for p in ["/dev/kvm", "/dev/nvidiactl", "/dev/nvidia0"] {
        report(p, access(Path::new(p), libc::R_OK | libc::W_OK));
    }
    if std::env::var("LEA_UVM").as_deref() == Ok("1") {
        for p in ["/dev/nvidia-uvm", "/dev/leandro_uvm"] {
            report(p, access(Path::new(p), libc::R_OK | libc::W_OK));
        }
    }
    if let Some(vm) = &a.vm_path {
        let disk = vm
            .parent()
            .unwrap_or(Path::new("."))
            .join(a.vm.disk.as_deref().unwrap_or(Path::new("disk.qcow2")));
        report(
            "guest disk",
            (|| {
                ensure!(disk.is_file(), "prepare a qcow2 disk at {}", disk.display());
                access(&disk, libc::R_OK | libc::W_OK)?;
                let path = std::ffi::CString::new(disk.as_os_str().as_encoded_bytes())?;
                let mut stats = std::mem::MaybeUninit::uninit();
                // SAFETY: valid path and writable statvfs, initialized only on success.
                let stats = unsafe {
                    if libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) != 0 {
                        return Err(std::io::Error::last_os_error().into());
                    }
                    stats.assume_init()
                };
                let free = stats.f_bavail.saturating_mul(stats.f_frsize);
                ensure!(free >= 2 << 30, "keep at least 2 GiB free on the guest disk filesystem");
                if free < 10 << 30 {
                    eprintln!("warning less than 10 GiB free on guest disk filesystem, free space before large writes");
                }
                Ok(())
            })(),
        );
    }
    if a.doctor || a.register_guest_ram {
        let caps = fs::read_to_string("/proc/self/status")?;
        let permitted = field(&caps, "CapPrm")
            .and_then(|v| u64::from_str_radix(v, 16).ok())
            .unwrap_or_default();
        report(
            "CAP_SYS_ADMIN",
            (permitted & (1 << 21) != 0)
                .then_some(())
                .context("administrator must run setcap cap_sys_admin+p /path/to/vfio-user-nvgpu"),
        );
    }
    let socket = a.socket.as_deref().unwrap_or(Path::new("gpu.sock"));
    let dir = socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    report(
        "socket directory",
        (|| {
            ensure!(
                dir.is_dir() && socket.as_os_str().len() < 108,
                "choose an existing directory and a shorter Unix socket path"
            );
            access(dir, libc::W_OK | libc::X_OK)
        })(),
    );
    let ram = std::env::var("LVFIO_GUEST_RAM_BYTES").map_or(Ok(a.vm.ram()), |s| s.parse())?;
    report("host RAM", hostmem::check_ram_floor(ram));
    for path in [&a.config, &a.rom].into_iter().chain(a.vbios.iter()) {
        report(
            &path.display().to_string(),
            access(path, libc::R_OK).context("check LEA_ROOT and run tools/rom-import.sh"),
        );
    }
    ensure!(!failed, "resolve missing prerequisites before GPU queries");
    resources(a, &bdf)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pci_gate_before_queries() {
        let mut cards = vec![("0000:01:00.0".into(), "0x1234".into())];
        assert!(select(&cards, None, false).is_err());
        assert!(!select(&cards, None, true).unwrap().1);
        cards.push(("0000:02:00.0".into(), "0x1f02".into()));
        assert!(select(&cards, None, true).is_err());
        assert!(select(&cards, Some("0000:02:00.0"), false).unwrap().1);
        assert!(select(&cards, Some("0000:03:00.0"), true).is_err());
    }
}
