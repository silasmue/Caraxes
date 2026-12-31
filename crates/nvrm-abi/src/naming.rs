// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Silas Müller <github@silasmueller.de>
// SPDX-FileCopyrightText: 2026 Universität Stuttgart, IKR
//! The guest-visible identity of a Leandro virtual GPU, generated from one structured
//! specification.
//!
//! The fields are independent: the platform is always `Leandro`; the transport is how
//! the guest reaches the device (`VFIO` for the synthetic PCI GPU over vfio-user,
//! `VirtIO` for the Leandro v1 vhost-user path); the personality is the board the guest
//! is told it has (`RTX 2070`); the profile is the guest framebuffer size (`4G`,
//! `1333M`); the backend (`OpenRM`, `nova-core`) is an implementation detail and never
//! appears in the name.
//!
//! The name is `Leandro <Transport> <Personality>-<Profile>` (`Leandro VFIO RTX 2070-4G`,
//! `Leandro VirtIO RTX 2070-4G`).
//!
//! The profile is always a size. A vGPU-style type such as `4Q` names what the VM costs
//! the card, not what the guest sees; [`crate::vgpu::Catalogue::resolve`] turns it into a
//! guest framebuffer and [`Profile::from_catalogue`] takes the size from there, so
//! `RTX2070-4Q` with 3072 MiB of guest FB is named `-3G`, as Leandro v1 always named it.

use std::fmt;
use std::str::FromStr;

use crate::vgpu;

/// The platform word every guest-visible name starts with.
pub const PLATFORM: &str = "Leandro";

/// What a name that fits nowhere else becomes.
const FALLBACK: &str = "Leandro GPU";

/// A value that is not one of the accepted spellings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

/// How the guest reaches the device.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Transport {
    /// Leandro VFIO: the synthetic PCI GPU served over vfio-user (`vfio-user-nvgpu`).
    Vfio,
    /// Leandro v1: the virtio device served over vhost-user (`vhost-user-nvrm`).
    Virtio,
}

impl Transport {
    /// The word in the guest-visible name.
    pub fn word(self) -> &'static str {
        match self {
            Transport::Vfio => "VFIO",
            Transport::Virtio => "VirtIO",
        }
    }
}

impl fmt::Display for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.word())
    }
}

impl FromStr for Transport {
    type Err = ParseError;
    /// `VFIO`, `vfio-user` or `v2`; `VirtIO`, `vhost-user`, `virtio-nvrm` or
    /// `v1`; case is ignored.
    fn from_str(s: &str) -> Result<Self, ParseError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "vfio" | "vfio-user" | "v2" => Ok(Transport::Vfio),
            "virtio" | "vhost-user" | "virtio-nvrm" | "v1" => Ok(Transport::Virtio),
            _ => Err(ParseError(format!(
                "transport {s:?} is neither VFIO (vfio-user) nor VirtIO (vhost-user)"
            ))),
        }
    }
}

/// The board the guest is told it has, as it appears in the name (`RTX 2070`, `A100`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Personality(String);

impl Personality {
    pub fn new(name: &str) -> Personality {
        Personality(name.trim().to_string())
    }

    /// The personality of a host card named by its driver (`NVIDIA GeForce RTX 2070`
    /// becomes `RTX 2070`): the vendor prefix gives way to the platform word, as in
    /// NVIDIA's own vGPU names.
    pub fn from_driver_name(real: &str) -> Personality {
        let real = real.trim();
        let real = real.strip_prefix("NVIDIA ").unwrap_or(real);
        Personality::new(real.strip_prefix("GeForce ").unwrap_or(real))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Personality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The guest framebuffer size the name carries, in whole MiB (never zero).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Profile {
    fb_mib: u64,
}

impl Profile {
    /// `None` for zero: no cap, no size in the name.
    pub fn from_mib(fb_mib: u64) -> Option<Profile> {
        (fb_mib > 0).then_some(Profile { fb_mib })
    }

    /// The whole MiB of `fb_bytes`; `None` below one MiB.
    pub fn from_fb_bytes(fb_bytes: u64) -> Option<Profile> {
        Profile::from_mib(fb_bytes >> 20)
    }

    /// The guest framebuffer of a catalogue type or size (`RTX2070-4Q`, `RTX2070-130M`).
    pub fn from_catalogue(p: &vgpu::Profile) -> Option<Profile> {
        Profile::from_fb_bytes(p.fb_length)
    }

    pub fn fb_mib(self) -> u64 {
        self.fb_mib
    }

    pub fn fb_bytes(self) -> u64 {
        self.fb_mib << 20
    }

    /// `<n>G` for whole GiB, `<n>M` otherwise.
    pub fn label(self) -> String {
        if self.fb_mib % 1024 == 0 {
            format!("{}G", self.fb_mib / 1024)
        } else {
            format!("{}M", self.fb_mib)
        }
    }

}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

impl FromStr for Profile {
    type Err = ParseError;
    /// A size: `4G`, `4GiB`, `1333M`, `1333MiB`, a bare MiB count, optionally with a
    /// board prefix (`RTX2070-130M`). A catalogue type (`4Q`) is refused: it names what
    /// the VM costs the card, and only the card's catalogue knows the guest size.
    fn from_str(s: &str) -> Result<Self, ParseError> {
        let t = s.trim();
        let size = match t.rsplit_once('-') {
            Some((board, size)) if !board.trim().is_empty() => size,
            Some(_) => {
                return Err(ParseError(format!(
                    "profile {s:?} names no board before '-'"
                )))
            }
            None => t,
        };
        if let Some(n) = size.strip_suffix(['Q', 'q']) {
            if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ParseError(format!(
                    "{s:?} is a vGPU-style type (what the VM costs the card), not a guest \
                     framebuffer size: resolve it with the card's catalogue \
                     (nvrm-client --bin vgpuprofile, vgpu::Catalogue::resolve) and name \
                     the size it gives"
                )));
            }
        }
        vgpu::parse_mib(size)
            .and_then(Profile::from_mib)
            .ok_or_else(|| {
                ParseError(format!(
                    "profile {s:?} is not a framebuffer size (4G, 4GiB, 1333M, 1333MiB or MiB)"
                ))
            })
    }
}

/// What executes the guest's work. Never part of the guest-visible name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Backend {
    /// The host's NVIDIA open kernel RM, as an unprivileged or privileged client.
    #[default]
    OpenRm,
    /// The nova-core driver.
    NovaCore,
    /// Anything else, by name.
    Other(String),
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Backend::OpenRm => f.write_str("OpenRM"),
            Backend::NovaCore => f.write_str("nova-core"),
            Backend::Other(s) => f.write_str(s),
        }
    }
}

impl FromStr for Backend {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        let t = s.trim();
        match t.to_ascii_lowercase().as_str() {
            "" => Err(ParseError("empty backend name".to_string())),
            "openrm" | "open-rm" | "rm" => Ok(Backend::OpenRm),
            "nova" | "nova-core" | "novacore" => Ok(Backend::NovaCore),
            _ => Ok(Backend::Other(t.to_string())),
        }
    }
}

/// Everything the guest-visible identity is derived from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualGpuSpec {
    pub transport: Transport,
    pub personality: Personality,
    /// `None`: no size in the name (Leandro v1 without a cap).
    pub profile: Option<Profile>,
    pub backend: Backend,
}

impl VirtualGpuSpec {
    /// The guest-visible name, unbounded.
    pub fn guest_name(&self) -> String {
        self.guest_name_within(usize::MAX)
    }

    /// The name for a NUL-terminated field of `max` bytes (`name_max`, 64 for
    /// `NV2080_GPU_MAX_NAME_STRING_LENGTH`): without the profile when the whole does
    /// not fit, since a truncated size would be a wrong size; `Leandro GPU` when not
    /// even that fits.
    pub fn guest_name_within(&self, max: usize) -> String {
        self.within(format!("{PLATFORM} {} {}", self.transport, self.personality), max)
    }

    /// The name both devices had until 2026-09-24, without the transport: the guest's UUID
    /// is made from it and stays the same.
    pub fn uuid_seed_within(&self, max: usize) -> String {
        self.within(format!("{PLATFORM} {}", self.personality), max)
    }

    fn within(&self, head: String, max: usize) -> String {
        let full = self.profile.map(|p| format!("{head}-{}", p.label()));
        [full, Some(head)]
            .into_iter()
            .flatten()
            .find(|s| s.len() < max)
            .unwrap_or_else(|| FALLBACK.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(t: Transport, board: &str, mib: u64) -> VirtualGpuSpec {
        VirtualGpuSpec {
            transport: t,
            personality: Personality::new(board),
            profile: Profile::from_mib(mib),
            backend: Backend::OpenRm,
        }
    }

    /// The brief's three examples.
    #[test]
    fn the_transport_format_names_all_four_fields_but_the_backend() {
        assert_eq!(
            spec(Transport::Vfio, "RTX 2070", 4096).guest_name(),
            "Leandro VFIO RTX 2070-4G"
        );
        assert_eq!(
            spec(Transport::Virtio, "RTX 2070", 4096).guest_name(),
            "Leandro VirtIO RTX 2070-4G"
        );
        let mut a100 = spec(Transport::Vfio, "A100", 16384);
        a100.backend = Backend::NovaCore;
        assert_eq!(a100.guest_name(), "Leandro VFIO A100-16G");
    }

    /// The same whatever the backend; without a size where there is no cap. The UUID's seed
    /// is the same on both transports.
    #[test]
    fn the_name_leaves_out_the_backend_and_a_missing_size() {
        for (t, want) in [
            (Transport::Vfio, "Leandro VFIO RTX 2070-4G"),
            (Transport::Virtio, "Leandro VirtIO RTX 2070-4G"),
        ] {
            for b in [
                Backend::OpenRm,
                Backend::NovaCore,
                Backend::Other("x".into()),
            ] {
                let mut s = spec(t, "RTX 2070", 4096);
                s.backend = b;
                assert_eq!(s.guest_name(), want);
                assert_eq!(s.uuid_seed_within(64), "Leandro RTX 2070-4G");
            }
        }
        assert_eq!(
            spec(Transport::Virtio, "RTX 2070", 0).guest_name(),
            "Leandro VirtIO RTX 2070"
        );
    }

    /// The v1 profiles: a `4Q` type is named by its guest framebuffer, a `1333MiB`
    /// size by itself.
    #[test]
    fn v1_profiles_keep_their_names() {
        let cat = vgpu::Catalogue::derive("RTX2070", 8192 << 20, 7773 << 20, 256 << 20, 256 << 20);
        let q = cat.resolve("4Q").expect("4Q");
        let p = Profile::from_catalogue(&q).unwrap();
        assert_eq!(p.fb_bytes(), q.fb_length);
        assert_eq!(p.label(), "3584M");
        assert_eq!("1333MiB".parse::<Profile>().unwrap().label(), "1333M");
        assert_eq!("1333".parse::<Profile>().unwrap().label(), "1333M");
        let e = "4Q".parse::<Profile>().unwrap_err();
        assert!(e.0.contains("catalogue"), "{e}");
        assert!("RTX2070-4Q".parse::<Profile>().is_err());
    }

    #[test]
    fn profiles_parse_every_existing_spelling() {
        for (s, mib) in [
            ("4G", 4096),
            ("4GiB", 4096),
            ("4g", 4096),
            ("4096", 4096),
            ("130M", 130),
            ("130MiB", 130),
            ("RTX2070-130M", 130),
            (" 2816 ", 2816),
        ] {
            assert_eq!(s.parse::<Profile>().unwrap().fb_mib(), mib, "{s}");
        }
        for bad in ["", "0", "4GB", "four", "-4G"] {
            assert!(bad.parse::<Profile>().is_err(), "{bad:?}");
        }
        assert_eq!(Profile::from_mib(1024).unwrap().label(), "1G");
        assert_eq!(Profile::from_mib(512).unwrap().label(), "512M");
        assert_eq!(
            Profile::from_fb_bytes((1536 << 20) + 5).unwrap().label(),
            "1536M"
        );
        assert_eq!(Profile::from_fb_bytes(1 << 19), None);
    }

    #[test]
    fn transports_and_backends_parse() {
        for s in ["VFIO", "vfio-user", "v2"] {
            assert_eq!(s.parse::<Transport>().unwrap(), Transport::Vfio);
        }
        for s in ["VirtIO", "vhost-user", "virtio-nvrm", "V1"] {
            assert_eq!(s.parse::<Transport>().unwrap(), Transport::Virtio);
        }
        assert!("pci".parse::<Transport>().is_err());
        assert_eq!("OpenRM".parse::<Backend>().unwrap(), Backend::OpenRm);
        assert_eq!("nova-core".parse::<Backend>().unwrap(), Backend::NovaCore);
        assert_eq!(
            "mock".parse::<Backend>().unwrap(),
            Backend::Other("mock".into())
        );
    }

    #[test]
    fn the_personality_drops_the_vendor_prefixes() {
        assert_eq!(
            Personality::from_driver_name("NVIDIA GeForce RTX 2070").as_str(),
            "RTX 2070"
        );
        assert_eq!(
            Personality::from_driver_name(" NVIDIA A100-SXM4-40GB ").as_str(),
            "A100-SXM4-40GB"
        );
        assert_eq!(
            Personality::from_driver_name("Tesla T4").as_str(),
            "Tesla T4"
        );
    }

    /// v1's fallbacks at the 64-byte field.
    #[test]
    fn a_name_that_does_not_fit_loses_the_profile_whole() {
        let max = 64;
        let s = spec(Transport::Vfio, &"X".repeat(53), 2048);
        assert_eq!(
            s.uuid_seed_within(max),
            format!("Leandro {}", "X".repeat(53))
        );
        assert_eq!(s.guest_name_within(max), "Leandro GPU");
        let s = spec(Transport::Vfio, &"X".repeat(48), 2048);
        assert_eq!(
            s.guest_name_within(max),
            format!("Leandro VFIO {}", "X".repeat(48))
        );
        let s = spec(Transport::Vfio, "RTX 2070", 4096);
        assert_eq!(
            s.guest_name_within(max),
            "Leandro VFIO RTX 2070-4G"
        );
    }
}
