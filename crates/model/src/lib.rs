//! Host-independent VM intent and explicit managed disk identities.
pub mod firmware;
mod network;
mod remote;
mod share;
pub mod tools;
mod usb;
pub use network::{Forward, Transport, VirtualNetwork, VirtualNetworkMode};
pub use remote::RemoteDisplay;
pub use share::Share;
use std::collections::HashSet;
pub use usb::UsbDevice;

use serde::{Deserialize, Serialize};
use thiserror::Error;
pub use uuid::Uuid as MachineId;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Network {
    Disconnected,
    /// A new machine has an Ethernet adapter behind NAT, so the guest is online without any setup.
    #[default]
    Nat,
    HostOnly,
    Internal,
    Bridged,
    /// A library-defined virtual network with its own subnet, DHCP range or isolated segment.
    Named,
}

impl Network {
    pub const ALL: [Self; 6] =
        [Self::Disconnected, Self::Nat, Self::HostOnly, Self::Internal, Self::Bridged, Self::Named];

    pub fn label(self) -> &'static str {
        match self {
            Self::Disconnected => "Disconnected",
            Self::Nat => "NAT",
            Self::HostOnly => "Host-only",
            Self::Internal => "Internal",
            Self::Bridged => "Bridged",
            Self::Named => "Named network",
        }
    }
}

impl std::str::FromStr for Network {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.eq_ignore_ascii_case("named") {
            return Ok(Self::Named);
        }
        Self::ALL
            .into_iter()
            .find(|mode| mode.label().eq_ignore_ascii_case(value))
            .ok_or("choose disconnected, nat, host-only, internal, bridged or named")
    }
}

macro_rules! choices {
    ($name:ident, $first:ident, $($variant:ident => $label:literal $(| $alias:literal)*),+) => {
        /// Each choice is also read from its `|` aliases, in the command line and in saved or automated JSON.
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub enum $name { $($(#[serde(alias = $alias)])* $variant),+ }
        impl Default for $name { fn default() -> Self {Self::$first} }
        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];
            pub fn label(self) -> &'static str {match self {$(Self::$variant => $label),+}}
        }
        impl std::str::FromStr for $name {
            type Err = String;
            fn from_str(value:&str)->Result<Self,String>{
                $(if value.eq_ignore_ascii_case(stringify!($variant)) $(|| value.eq_ignore_ascii_case($alias))* {return Ok(Self::$variant)})+
                let listed: Vec<String> = vec![$({
                    let aliases: &[&str] = &[$($alias),*];
                    let name = stringify!($variant).to_ascii_lowercase();
                    if aliases.is_empty() { name } else { format!("{name} (also {})", aliases.join(", ")) }
                }),+];
                Err(format!("Choose one of {}", listed.join(", ")))
            }
        }
    }
}

/// Sizes of a raw floppy image, in bytes: 160K to 2.88M, with the 1.68M DMF and the 1.72M and 1.84M
/// extended formats that Windows and OS/2 installers ship on.
pub const FLOPPY_BYTES: [u64; 11] =
    [163_840, 184_320, 327_680, 368_640, 737_280, 1_228_800, 1_474_560, 1_720_320, 1_763_328, 1_884_160, 2_949_120];

choices!(Firmware, Auto, Auto => "Auto", Bios => "BIOS", Uefi => "UEFI");
// Virgl gives the guest OpenGL through the host's GPU, and Venus adds Vulkan. Both are QEMU guests on Linux only.
choices!(DisplayAdapter, Auto, Auto => "Automatic", Vga => "Standard VGA", Virtio => "VirtIO", Virgl => "VirtIO 3D (OpenGL)", Venus => "VirtIO 3D (OpenGL and Vulkan)");
// The chipset / machine type of an x86-64 QEMU disk guest. Automatic chooses Q35 unless IDE is picked,
// or i440FX (`pc`) for 32-bit x86. Arm64 always uses `virt`.
choices!(MachineType, Auto, Auto => "Automatic", Q35 => "Q35" | "pc-q35", Pc => "i440FX" | "i440fx" | "pc-i440fx");

/// CPU model passed to QEMU (`-cpu`).
/// Serializes as `"host"`, `"host-model"`, `"baseline"`, or a named QEMU CPU model such as `"Skylake-Client-v4"`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum CpuModel {
    /// Pass through this computer's host CPU directly (`-cpu host`), or `max` under x86-64 software emulation.
    #[default]
    Host,
    /// Copy the host CPU's configuration as a migratable named QEMU CPU model (`host-model`).
    HostModel,
    /// Fixed older Intel baseline (`Nehalem`, or `Nehalem-v1,+nx` under x86-64 software emulation).
    Baseline,
    /// A specific named QEMU CPU model reported by `query-cpu-definitions`.
    Named(String),
}

impl Serialize for CpuModel {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CpuModel {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl std::str::FromStr for CpuModel {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.eq_ignore_ascii_case("host") {
            Ok(Self::Host)
        } else if value.eq_ignore_ascii_case("host-model") || value.eq_ignore_ascii_case("host_model") {
            Ok(Self::HostModel)
        } else if value.eq_ignore_ascii_case("baseline") {
            Ok(Self::Baseline)
        } else if Self::is_valid_name(value) {
            Ok(Self::Named(value.to_owned()))
        } else {
            Err(
                "Choose host, host-model, baseline, or a named QEMU CPU model (1–64 ASCII letters, digits, '.', '_' or '-')"
                    .into(),
            )
        }
    }
}
choices!(CpuPriority, Normal, Normal => "Normal", Low => "Low", Idle => "Idle");
choices!(GuestReset, Restart, Restart => "Restart", Shutdown => "Power off" | "power-off");
choices!(HostSleep, KeepRunning, KeepRunning => "Keep running" | "keep-running" | "keep_running", Pause => "Pause");
choices!(BootMenu, Default, Default => "Default", Show => "Show", Hide => "Hide");
choices!(BootOrder, Default, Default => "Default", Optical => "Optical first");
choices!(Serial, Off, Off => "Off", Log => "Log file", Socket => "Socket");
choices!(SoundModel, Default, Default => "Default", Ac97 => "AC97");
// Capable: a Secure Boot firmware build with no keys enrolled, which checks no signatures.
// Enforcing: the same with the keys the host's variables template has enrolled.
choices!(SecureBoot, Off, Off => "Off", Capable => "Supported, not enforcing", Enforcing => "Enforcing");

impl SecureBoot {
    pub fn is_off(&self) -> bool {
        *self == Self::Off
    }
}
// What the guest's hardware clock reads at boot. UTC is what QEMU gives when nothing is asked.
choices!(Clock, Utc, Utc => "UTC", Local => "Host local time");
// The network card of a QEMU guest. Systems older than about 2001 have no driver for the e1000.
choices!(NetworkCard, E1000, E1000 => "Intel e1000", Pcnet => "AMD PCnet");
// Where a 64-bit QEMU guest finds its disks. A 32-bit guest always has IDE. The CD stays on SATA with
// VirtIO block and NVMe, whose labels are also what the Arm board's guests get.
choices!(DiskController, Sata, Sata => "SATA", Ide => "IDE", Virtio => "VirtIO block", Nvme => "NVMe");
// "Added" keeps the order machines were saved in, so an untouched list looks as it always did.
choices!(Sort, Added, Added => "Date added", Name => "Name", Started => "Last started");
// The names people read in the desktop and the docs, and the usual ones elsewhere, also select an architecture.
choices!(Architecture, Native, Native => "Native", X86 => "x86 (32-bit)", X86_64 => "x86-64" | "x86-64" | "amd64", Aarch64 => "Arm64" | "arm64");

impl DisplayAdapter {
    pub fn is_auto(&self) -> bool {
        *self == Self::Auto
    }

    /// A VirtIO adapter that draws with the host's GPU.
    pub fn is_3d(self) -> bool {
        matches!(self, Self::Virgl | Self::Venus)
    }

    /// The adapter a QEMU guest gets. Automatic keeps plain VGA for 32-bit guests, which rarely have a VirtIO driver.
    pub fn resolved(self, architecture: Architecture) -> Self {
        match self {
            Self::Auto if architecture.resolved() == Architecture::X86 => Self::Vga,
            Self::Auto => Self::Virtio,
            chosen => chosen,
        }
    }
}

/// Processor settings beyond the count. Each one is left out while unset, so an untouched machine starts as before.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Processor {
    /// Sockets the virtual CPUs are split across evenly. One socket is what QEMU gives a plain count.
    #[serde(skip_serializing_if = "is_one")]
    pub sockets: u16,
    /// Hardware threads per virtual core (1 or 2). Left out while 1.
    #[serde(skip_serializing_if = "is_one")]
    pub threads: u16,
    /// Expose or hide the host's virtualization extension. Unset keeps what the CPU model gives.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nested: Option<bool>,
    #[serde(skip_serializing_if = "CpuModel::is_host")]
    pub model: CpuModel,
    /// Add available host CPU security flaw mitigation flags (`spec-ctrl`, `ssbd`, `md-clear`, etc.). Left out while off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub mitigations: bool,
}

fn is_one(value: &u16) -> bool {
    *value == 1
}

impl CpuPriority {
    pub fn is_normal(&self) -> bool {
        *self == Self::Normal
    }

    /// Unprivileged POSIX nice increment applied before launching QEMU on Linux and macOS.
    pub fn nice_increment(self) -> Option<i32> {
        match self {
            Self::Normal => None,
            Self::Low => Some(10),
            Self::Idle => Some(19),
        }
    }
}

impl CpuModel {
    /// Built-in CPU model choices shown before QEMU's named models.
    pub const PRESETS: [Self; 3] = [Self::Host, Self::HostModel, Self::Baseline];

    /// Whether `name` is syntactically safe as a QEMU `-cpu` model name (no commas, spaces, or control chars).
    pub fn is_valid_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 64
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Host => "host",
            Self::HostModel => "host-model",
            Self::Baseline => "baseline",
            Self::Named(name) => name.as_str(),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Host => "Host passthrough",
            Self::HostModel => "Copy host CPU (host-model)",
            Self::Baseline => "Baseline (Nehalem)",
            Self::Named(name) => name.as_str(),
        }
    }

    /// What the same saved choice means to an x86-64 software emulator.
    pub fn emulated_label(&self) -> &str {
        match self {
            Self::Host => "Emulator maximum",
            Self::HostModel => "Copy host CPU (host-model)",
            Self::Baseline => "Baseline (Nehalem, with NX)",
            Self::Named(name) => name.as_str(),
        }
    }

    pub fn is_host(&self) -> bool {
        *self == Self::Host
    }
}

impl Default for Processor {
    fn default() -> Self {
        Self { sockets: 1, threads: 1, nested: None, model: CpuModel::Host, mitigations: false }
    }
}

impl Processor {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the guest sees the virtualization extension, given whether the host lets guests use it.
    /// Host passthrough carries it along unless it is hidden. Named and baseline models have it only when asked.
    pub fn exposes_virtualization(&self, host_allows: bool) -> bool {
        host_allows && self.nested.unwrap_or(self.model == CpuModel::Host)
    }
}

impl Clock {
    fn is_utc(&self) -> bool {
        *self == Self::Utc
    }
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

impl NetworkCard {
    /// The QEMU device.
    pub fn device(self) -> &'static str {
        match self {
            Self::E1000 => "e1000",
            Self::Pcnet => "pcnet",
        }
    }
}

/// Whether a guest with this label gets the guest agent channel unless its machine says otherwise. DOS, OS/2,
/// ReactOS and Windows before 10 have no agent for it and open a hardware wizard for its unknown device.
pub fn agent_by_default(guest: &str) -> bool {
    let guest = guest.to_lowercase();
    let old_windows = guest.split_once("windows").is_some_and(|(_, release)| {
        // The whole number each word starts with, so 3.11 is a 3, 2012R2 a 2012 and 23H2 no 2. The first that
        // names a release decides: a service pack, an update such as 24H2 or a build number may follow it.
        let old_release = release
            .split(|c: char| !c.is_alphanumeric() && c != '.')
            .filter_map(|word| word.split(|c: char| !c.is_ascii_digit()).next()?.parse::<u32>().ok())
            .find_map(|number| match number {
                10..=12 | 2016..=2099 => Some(false),
                0..=9 | 2000..=2015 => Some(true),
                _ => None,
            });
        old_release.unwrap_or(!release.contains("server"))
    });
    !(old_windows || ["dos", "os/2", "reactos"].iter().any(|system| guest.contains(system)))
}

impl Serial {
    pub fn is_off(&self) -> bool {
        *self == Self::Off
    }
}

impl Architecture {
    pub fn resolved(self) -> Self {
        match self {
            Self::Native if cfg!(target_arch = "aarch64") => Self::Aarch64,
            Self::Native => Self::X86_64,
            other => other,
        }
    }

    /// Why a machine of this architecture cannot have BIOS firmware on this computer, when it cannot.
    /// Arm64 has no BIOS anywhere, and Native is Arm64 on an Arm64 computer.
    pub fn no_bios(self) -> Option<&'static str> {
        match self {
            Self::Aarch64 => Some(
                "Arm64 guests start with UEFI firmware, not BIOS. Choose UEFI or Auto firmware, or an x86 architecture.",
            ),
            Self::Native if self.resolved() == Self::Aarch64 => Some(
                "Native is Arm64 on this computer, and Arm64 guests start with UEFI firmware, not BIOS. Choose UEFI or Auto firmware, or an x86 architecture.",
            ),
            _ => None,
        }
    }

    /// Why a machine of this architecture cannot have UEFI firmware, when it cannot. No disk profile
    /// starts 32-bit x86 with UEFI, so such a machine could never get a disk.
    pub fn no_uefi(self) -> Option<&'static str> {
        (self == Self::X86).then_some(
            "32-bit x86 guests start with BIOS firmware here, not UEFI. Choose BIOS or Auto firmware, or x86-64.",
        )
    }

    /// Why this architecture cannot have this firmware, when it cannot.
    pub fn firmware_refusal(self, firmware: Firmware) -> Option<&'static str> {
        match firmware {
            Firmware::Bios => self.no_bios(),
            Firmware::Uefi => self.no_uefi(),
            Firmware::Auto => None,
        }
    }
}

/// Opt-in text clipboard sharing with the embedded console, one choice per direction. The
/// directions allow the console's Devices commands. Keeping the two clipboards in step
/// automatically is a further choice of its own, off until chosen, so a machine saved before
/// it existed keeps the manual behaviour. Nothing is shared unless the guest runs spice-vdagent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clipboard {
    #[serde(default)]
    pub to_guest: bool,
    #[serde(default)]
    pub to_host: bool,
    /// Keep the host and guest clipboards in step automatically while the console is shown,
    /// in each direction allowed above. Written only with a direction it can act in: on its
    /// own it shares nothing, and leaving it out keeps the library readable by builds that
    /// predate the choice.
    #[serde(default)]
    pub automatic: bool,
}

impl Serialize for Clipboard {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        if self.to_guest {
            map.serialize_entry("to_guest", &true)?;
        }
        if self.to_host {
            map.serialize_entry("to_host", &true)?;
        }
        if self.automatic && !self.is_off() {
            map.serialize_entry("automatic", &true)?;
        }
        map.end()
    }
}

impl Clipboard {
    /// Largest UTF-8 text passed in either direction. Longer text is refused, never truncated.
    pub const MAX_BYTES: usize = 64 * 1024;

    /// The value saving and reloading produces: automatic sync with no direction
    /// it can act in is left out of the file, so it does not survive a round trip.
    /// Retaining the unnormalized value would make the next save through the same
    /// manager compare against a disk state it never wrote and report a conflict.
    pub fn normalized(self) -> Self {
        Self { automatic: self.automatic && !self.is_off(), ..self }
    }

    /// No direction is allowed, so nothing is shared, whatever automatic sync says.
    pub fn is_off(&self) -> bool {
        !(self.to_guest || self.to_host)
    }

    /// No direction is allowed, so the definition leaves the clipboard out altogether.
    /// Automatic sync alone shares nothing and is not kept.
    pub fn is_absent(&self) -> bool {
        self.is_off()
    }

    /// Apple's framework shares in both directions or not at all, so a Mac shares only when both are allowed.
    pub fn both(&self) -> bool {
        self.to_guest && self.to_host
    }

    /// Automatic sync may send host text to the guest: chosen, and that direction allowed.
    pub fn syncs_to_guest(&self) -> bool {
        self.automatic && self.to_guest
    }

    /// Automatic sync may copy guest text to the host: chosen, and that direction allowed.
    pub fn syncs_to_host(&self) -> bool {
        self.automatic && self.to_host
    }
}

#[test]
fn a_host_that_cannot_limit_a_direction_shares_only_when_both_are_allowed() {
    for (to_guest, to_host) in [(false, false), (true, false), (false, true), (true, true)] {
        assert_eq!(Clipboard { to_guest, to_host, automatic: false }.both(), to_guest && to_host);
    }
}

#[test]
fn automatic_clipboard_sync_is_off_until_chosen_and_each_direction_still_gates_it() {
    // A machine saved before automatic sync existed keeps the manual Devices behaviour.
    let saved: Clipboard = serde_json::from_str(r#"{"to_guest":true,"to_host":true}"#).unwrap();
    assert!(!saved.automatic && !saved.syncs_to_guest() && !saved.syncs_to_host());
    for automatic in [false, true] {
        for (to_guest, to_host) in [(false, false), (true, false), (false, true), (true, true)] {
            let clipboard = Clipboard { to_guest, to_host, automatic };
            assert_eq!(clipboard.syncs_to_guest(), automatic && to_guest);
            assert_eq!(clipboard.syncs_to_host(), automatic && to_host);
            // Automatic sync alone shares nothing and asks for no agent channel.
            assert_eq!(clipboard.is_off(), !(to_guest || to_host));
        }
    }
    // The choice is kept as saved with a direction it can act in. On its own it shares
    // nothing, so it is left out and a build that predates it still reads the library;
    // an untouched machine writes no clipboard member at all either.
    let config = Definition {
        clipboard: Clipboard { to_host: true, automatic: true, ..Default::default() },
        ..Default::default()
    };
    let written = serde_json::to_string(&config).unwrap();
    assert!(written.contains(r#""clipboard":{"to_host":true,"automatic":true}"#), "{written}");
    assert_eq!(serde_json::from_str::<Definition>(&written).unwrap(), config);
    let alone = Definition { clipboard: Clipboard { automatic: true, ..Default::default() }, ..Default::default() };
    assert!(!serde_json::to_string(&alone).unwrap().contains("clipboard"));
    // Normalizing is exactly what a save and reload does to that choice, and it
    // leaves a choice with a direction alone.
    assert_eq!(alone.clipboard.normalized(), Clipboard::default());
    assert_eq!(config.clipboard.normalized(), config.clipboard);
    assert!(!serde_json::to_string(&Definition::default()).unwrap().contains("clipboard"));
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub name: String,
    pub guest: String,
    pub cpus: u16,
    pub memory_mib: u32,
    pub disk_gib: u32,
    pub network: Network,
    /// What a Bridged guest joins: a host bridge or a tap device the user owns on Linux, an External virtual
    /// switch on Windows. Kept while another mode is chosen, and left out while empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bridge: String,
    /// Name of the library-defined virtual network when `network` is `Named`. Left out while empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub virtual_network: String,
    #[serde(default)]
    pub architecture: Architecture,
    #[serde(default)]
    pub firmware: Firmware,
    // Left out while Automatic, so an untouched library still opens in builds that predate the setting.
    #[serde(default, skip_serializing_if = "DisplayAdapter::is_auto")]
    pub display: DisplayAdapter,
    /// The host GPU render node, such as /dev/dri/renderD129, that a 3D display draws with. Left out to let
    /// BoxCraft pick one when the guest starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_node: Option<String>,
    /// Per-VM video memory / GPU host-memory budget in MiB (powers of two: 16–256 for Standard VGA, 16–4096
    /// for VirtIO 2D/3D). Left out to keep QEMU's adapter default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_mib: Option<u32>,
    /// Guest monitors on a QEMU disk boot on Linux: 1 or 2. Left out while 1.
    #[serde(default = "one_monitor", skip_serializing_if = "is_one_monitor")]
    pub monitors: u8,
    #[serde(default, skip_serializing_if = "Clipboard::is_absent")]
    pub clipboard: Clipboard,
    /// One guest serial port for a QEMU disk boot on Linux: a capped log file or a private socket in the machine folder.
    #[serde(default, skip_serializing_if = "Serial::is_off")]
    pub serial: Serial,
    /// A TPM 2.0 device for disk guests on a Linux host. Left out while off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tpm: bool,
    /// Secure Boot firmware for a UEFI disk guest on a Linux host. Left out while off.
    #[serde(default, skip_serializing_if = "SecureBoot::is_off")]
    pub secure_boot: SecureBoot,
    /// How many automatic snapshots to keep. One is taken before each start from disk. 0 is off.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub auto_snapshots: u8,
    #[serde(default, skip_serializing_if = "Processor::is_default")]
    pub processor: Processor,
    /// Unprivileged host CPU scheduling priority for QEMU (Linux and macOS). Host-local, omitted while Normal.
    #[serde(default, skip_serializing_if = "CpuPriority::is_normal")]
    pub cpu_priority: CpuPriority,
    /// Logical host CPU indices to pin QEMU and its vCPU threads to on Linux. Host-local, omitted while empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_affinity: Vec<u16>,
    /// A sound card on a QEMU disk boot (Linux and macOS). Playback-only unless `microphone` is also true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sound: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub sound_model: SoundModel,
    /// Opt-in host microphone input on a QEMU disk boot (Linux and macOS). Requires `sound`. Off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub microphone: bool,
    /// A virtio memory balloon on a Linux disk boot, so the guest's memory can be lowered while it runs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub balloon: bool,
    /// Start even when the host reports less available memory than the guest is given.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overcommit: bool,
    /// Hold the adapter's packets and release them together every this many milliseconds on a Linux disk boot. 0 is off.
    #[serde(default, skip_serializing_if = "no_delay")]
    pub network_delay_ms: u16,
    /// A password-protected VNC listener for other clients while a Linux disk guest runs. Left out while off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_display: Option<RemoteDisplay>,
    // Organisation only, never read by a hypervisor. Each is left out while empty, so an untouched library stays byte-identical.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// One level, no nesting. Empty means ungrouped.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub favorite: bool,
    /// Start this machine in the background when the desktop opens or `autostart` runs. Left out while off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub autostart: bool,
    /// The hardware clock of a QEMU disk guest on Linux. Left out while UTC.
    #[serde(default, skip_serializing_if = "Clock::is_utc")]
    pub clock: Clock,
    /// Closing the desktop window leaves this guest running without asking. Left out while off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_running_on_close: bool,
    /// What this machine does when host-sleep preparation runs (`boxcraft-cli host-sleep prepare`).
    /// Never forces power-off or discards guest state. Left out while `KeepRunning`.
    #[serde(default, skip_serializing_if = "is_default")]
    pub host_sleep: HostSleep,
    /// Optional idle console timeout in minutes (1–1440) after which a running persistent guest
    /// is paused automatically and resumed on use. Off by default and never forces power-off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_pause_minutes: Option<u16>,
    /// What a QEMU disk guest does when it requests a reboot. Omitted for the default restart.
    #[serde(default, skip_serializing_if = "is_default")]
    pub guest_reset: GuestReset,
    /// Give an x86 QEMU disk guest a hardware watchdog. Absent while off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub watchdog: bool,
    /// Firmware menu on QEMU PC disk boots. Default leaves the current start behavior alone.
    #[serde(default, skip_serializing_if = "is_default")]
    pub boot_menu: BootMenu,
    /// Prefer an attached ISO at the next ordinary x86 QEMU disk start.
    #[serde(default, skip_serializing_if = "is_default")]
    pub boot_order: BootOrder,
    /// The network card of a QEMU guest. Left out while e1000.
    #[serde(default, skip_serializing_if = "is_default")]
    pub network_card: NetworkCard,
    /// IDE puts a 64-bit QEMU guest on the legacy PC a 32-bit guest always has. Left out while SATA.
    #[serde(default, skip_serializing_if = "is_default")]
    pub disk_controller: DiskController,
    /// Chipset / machine type for an x86-64 QEMU disk guest (Automatic, Q35 or i440FX). Left out while Automatic.
    #[serde(default, skip_serializing_if = "is_default")]
    pub machine_type: MachineType,
    /// The QEMU system disk serial. Empty keeps the controller default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub disk_serial: String,
    /// Whether a QEMU disk guest has the guest agent channel. Left out to follow the guest label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_agent: Option<bool>,
    /// A VirtIO random number generator fed from the host's /dev/urandom on a QEMU disk boot. A new machine
    /// has it, while one saved without it stays without, so its devices and any saved state keep fitting.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rng: bool,
    /// A partition of this computer's GPU for a Windows guest on a Windows host's Hyper-V. Left out while off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gpu_partition: bool,
    /// Saved host USB passthrough rules attached when this QEMU disk guest starts on Linux x86-64.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usb_devices: Vec<UsbDevice>,
}

/// Parse a Linux-style host CPU list such as `0-3,6` into sorted, deduplicated logical CPU indices.
/// Empty text, `auto`, or `none` clears CPU affinity.
pub fn parse_cpu_affinity(spec: &str) -> Result<Vec<u16>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") || trimmed.eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut cpus = std::collections::BTreeSet::new();
    for item in trimmed.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err("CPU affinity has an empty entry. Use indices or ranges such as 0-3,6.".into());
        }
        if let Some((start, end)) = item.split_once('-') {
            let start: u16 = start.trim().parse().map_err(|_| {
                format!("Invalid host CPU index in range '{item}'. Use 0–{}.", Definition::MAX_HOST_CPU)
            })?;
            let end: u16 = end.trim().parse().map_err(|_| {
                format!("Invalid host CPU index in range '{item}'. Use 0–{}.", Definition::MAX_HOST_CPU)
            })?;
            if start > end || end > Definition::MAX_HOST_CPU {
                return Err(format!(
                    "Invalid host CPU range '{item}'. Start must be at most end, within 0–{}.",
                    Definition::MAX_HOST_CPU
                ));
            }
            for cpu in start..=end {
                if cpus.insert(cpu) && cpus.len() > Definition::MAX_CPU_AFFINITY {
                    return Err(format!("Choose at most {} host CPUs for affinity.", Definition::MAX_CPU_AFFINITY));
                }
            }
        } else {
            let cpu: u16 = item
                .parse()
                .map_err(|_| format!("Invalid host CPU index '{item}'. Use 0–{}.", Definition::MAX_HOST_CPU))?;
            if cpu > Definition::MAX_HOST_CPU {
                return Err(format!("Host CPU index {cpu} exceeds the maximum of {}.", Definition::MAX_HOST_CPU));
            }
            if !cpus.contains(&cpu) && cpus.len() >= Definition::MAX_CPU_AFFINITY {
                return Err(format!("Choose at most {} host CPUs for affinity.", Definition::MAX_CPU_AFFINITY));
            }
            cpus.insert(cpu);
        }
    }
    Ok(cpus.into_iter().collect())
}

/// Format sorted host CPU indices concisely as comma-separated ranges, e.g. `0-3,6`.
pub fn format_cpu_affinity(cpus: &[u16]) -> String {
    if cpus.is_empty() {
        return String::new();
    }
    let mut out = Vec::new();
    let mut start = cpus[0];
    let mut prev = cpus[0];
    for &cpu in &cpus[1..] {
        if cpu == prev.saturating_add(1) {
            prev = cpu;
        } else {
            out.push(if start == prev { start.to_string() } else { format!("{start}-{prev}") });
            start = cpu;
            prev = cpu;
        }
    }
    out.push(if start == prev { start.to_string() } else { format!("{start}-{prev}") });
    out.join(",")
}

/// A render node path as the kernel names them: /dev/dri/renderD and a number.
pub fn render_node_path(path: &str) -> bool {
    path.strip_prefix("/dev/dri/renderD")
        .is_some_and(|n| !n.is_empty() && n.len() <= 4 && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The least memory a balloon may leave a guest configured with `memory_mib`: a quarter, and never under 256 MiB.
pub fn balloon_floor_mib(memory_mib: u32) -> u32 {
    (memory_mib / 4).max(256).min(memory_mib)
}

fn is_zero(count: &u8) -> bool {
    *count == 0
}

fn no_delay(ms: &u16) -> bool {
    *ms == 0
}

fn one_monitor() -> u8 {
    1
}

fn is_one_monitor(count: &u8) -> bool {
    *count == 1
}

impl Default for Definition {
    fn default() -> Self {
        Self {
            name: String::new(),
            guest: "Linux".into(),
            cpus: 1,
            memory_mib: 2048,
            disk_gib: 30,
            network: Network::default(),
            bridge: String::new(),
            virtual_network: String::new(),
            architecture: Architecture::default(),
            firmware: Firmware::default(),
            display: DisplayAdapter::default(),
            render_node: None,
            vram_mib: None,
            monitors: 1,
            clipboard: Clipboard::default(),
            auto_snapshots: 0,
            tpm: false,
            secure_boot: SecureBoot::Off,
            processor: Processor::default(),
            cpu_priority: CpuPriority::Normal,
            cpu_affinity: Vec::new(),
            serial: Serial::default(),
            sound: false,
            sound_model: SoundModel::default(),
            microphone: false,
            balloon: false,
            overcommit: false,
            network_delay_ms: 0,
            remote_display: None,
            notes: String::new(),
            group: String::new(),
            favorite: false,
            autostart: false,
            clock: Clock::default(),
            keep_running_on_close: false,
            host_sleep: HostSleep::KeepRunning,
            idle_pause_minutes: None,
            guest_reset: GuestReset::Restart,
            watchdog: false,
            boot_menu: BootMenu::Default,
            boot_order: BootOrder::Default,
            network_card: NetworkCard::default(),
            disk_controller: DiskController::default(),
            machine_type: MachineType::default(),
            disk_serial: String::new(),
            guest_agent: None,
            rng: true,
            gpu_partition: false,
            usb_devices: Vec::new(),
        }
    }
}

impl Definition {
    /// Whether the next disk start requests AC97 rather than the engine default.
    pub fn wants_ac97(&self) -> bool {
        self.sound && self.sound_model == SoundModel::Ac97
    }

    /// A QEMU guest on the legacy PC (`pc` / i440FX): every 32-bit guest, an x86-64 guest explicitly
    /// set to i440FX, or an x86-64 guest on Automatic with the IDE disk controller.
    pub fn legacy_pc(&self) -> bool {
        match self.architecture.resolved() {
            Architecture::X86 => true,
            Architecture::X86_64 => match self.machine_type {
                MachineType::Pc => true,
                MachineType::Q35 => false,
                MachineType::Auto => self.disk_controller == DiskController::Ide,
            },
            _ => false,
        }
    }

    /// Whether a QEMU disk guest gets the guest agent channel: the saved choice, or what suits the guest label.
    pub fn agent_channel(&self) -> bool {
        self.guest_agent.unwrap_or_else(|| agent_by_default(&self.guest))
    }
}

#[derive(Debug, Error)]
pub enum Invalid {
    #[error("{0} must have 1–80 characters without surrounding spaces or control characters")]
    Label(&'static str),
    #[error("Notes hold up to 2000 characters of plain text")]
    Notes,
    #[error("Choose 1–1024 virtual CPUs")]
    Cpus,
    #[error("Choose sockets and threads per core (1 or 2) whose product divides the virtual CPUs evenly")]
    Topology,
    #[error("{0}")]
    CpuModel(&'static str),
    #[error("{0}")]
    MachineType(&'static str),
    #[error("Choose up to 256 host CPUs in ascending order (0–4095), such as 0-3,6")]
    CpuAffinity,
    #[error("Choose 4–16777216 MiB of memory")]
    Memory,
    #[error("Choose 1–1048576 GiB of disk space")]
    Disk,
    #[error("Disk serial can have up to 20 ASCII letters, digits, dots, underscores or hyphens")]
    DiskSerial,
    #[error("Keep at most 32 automatic snapshots")]
    AutoSnapshots,
    #[error("Choose a network delay of 0–1000 ms")]
    NetworkDelay,
    #[error("Name a bridge of at most 100 characters, without line breaks or control characters")]
    Bridge,
    #[error("{0}")]
    VirtualNetwork(String),
    #[error(
        "Secure Boot needs UEFI firmware and a 64-bit Q35 machine on a disk controller other than IDE. Choose UEFI and Q35 (or Automatic), or turn Secure Boot off."
    )]
    SecureBoot,
    #[error("The guest watchdog needs an x86 QEMU disk guest. Turn off the watchdog for an Arm64 guest.")]
    WatchdogArchitecture,
    #[error("The guest watchdog needs On guest reset set to Restart. Choose Restart or turn off the watchdog.")]
    WatchdogReset,
    #[error("Microphone input requires Sound to be turned on. Turn Sound on, or turn Microphone off.")]
    Microphone,
    #[error("Choose 1–1440 minutes (24 hours) for idle pause, or turn it off")]
    IdlePauseMinutes,
    #[error("{0}")]
    Monitors(&'static str),
    #[error("{0}")]
    Display(&'static str),
    #[error("Choose a render node such as /dev/dri/renderD128, or none to pick one at start")]
    RenderNode,
    #[error("{0}")]
    Vram(&'static str),
    #[error("{0}")]
    Firmware(&'static str),
    #[error("A machine with this name already exists")]
    Duplicate,
    #[error("Missing, duplicate or invalid managed disk identity")]
    DiskIdentity,
    #[error("An attached disk fixes capacity, architecture and firmware")]
    DiskProfile,
    #[error("{0}")]
    DataDisk(&'static str),
    #[error("Use tcp:2222:22 or udp:5353:53 with host and guest port numbers")]
    ForwardFormat,
    #[error("Use host ports 1024–65535 and guest ports 1–65535")]
    ForwardPorts,
    #[error("Choose up to 32 port forwards per machine")]
    ForwardLimit,
    #[error("Choose a remote display port from 1024 to 65535")]
    RemotePort,
    #[error("Multiple rules use {0} host port {1}")]
    ForwardConflict(Transport, u16),
    #[error("{0}")]
    Share(&'static str),
    #[error("{0}")]
    UsbDevice(String),
    #[error("Missing or duplicate machine ID")]
    Identity,
    #[error("The library already contains 1024 machines")]
    Full,
}

impl Definition {
    pub const MAX_AUTO_SNAPSHOTS: u8 = 32;
    /// The range measured against a guest. Longer holds mostly time connections out.
    pub const MAX_NETWORK_DELAY_MS: u16 = 1000;
    /// Hyper-V switch names are free text. Linux interface names are at most 15 bytes.
    pub const MAX_BRIDGE_CHARS: usize = 100;
    /// Power-of-two VRAM / GPU host-memory budget choices in MiB.
    pub const VRAM_CHOICES_MIB: [u32; 9] = [16, 32, 64, 128, 256, 512, 1024, 2048, 4096];
    /// Largest VRAM setting accepted by QEMU's Standard VGA adapter (`vgamem_mb`).
    pub const MAX_VGA_VRAM_MIB: u32 = 256;
    /// Maximum distinct host CPUs in one affinity list.
    pub const MAX_CPU_AFFINITY: usize = 256;
    /// Largest accepted logical host CPU index.
    pub const MAX_HOST_CPU: u16 = 4095;
    /// Largest opt-in idle-pause timeout in minutes (24 hours).
    pub const MAX_IDLE_PAUSE_MINUTES: u16 = 1440;

    /// Use the same conservative serial format for ATA, VirtIO and NVMe.
    pub fn checked_disk_serial(&self) -> Result<Option<&str>, Invalid> {
        let serial = &self.disk_serial;
        if serial.len() > 20 || !serial.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
            return Err(Invalid::DiskSerial);
        }
        Ok((!serial.is_empty()).then_some(serial.as_str()))
    }

    pub fn validate(&self) -> Result<(), Invalid> {
        self.checked_disk_serial()?;
        for (label, value) in [("Name", &self.name), ("Guest OS", &self.guest), ("Group", &self.group)] {
            if (value.is_empty() && label != "Group")
                || value.trim() != value
                || value.chars().count() > 80
                || value.chars().any(char::is_control)
            {
                return Err(Invalid::Label(label));
            }
        }
        if self.notes.chars().count() > 2000 || self.notes.chars().any(|c| c.is_control() && c != '\n') {
            return Err(Invalid::Notes);
        }
        if self.idle_pause_minutes.is_some_and(|m| !(1..=Self::MAX_IDLE_PAUSE_MINUTES).contains(&m)) {
            return Err(Invalid::IdlePauseMinutes);
        }
        if !(1..=1024).contains(&self.cpus) {
            return Err(Invalid::Cpus);
        }
        if self.processor.sockets == 0
            || !matches!(self.processor.threads, 1 | 2)
            || self
                .processor
                .sockets
                .checked_mul(self.processor.threads)
                .is_none_or(|per| !self.cpus.is_multiple_of(per))
        {
            return Err(Invalid::Topology);
        }
        if self.cpu_affinity.len() > Self::MAX_CPU_AFFINITY
            || self.cpu_affinity.iter().any(|&cpu| cpu > Self::MAX_HOST_CPU)
            || self.cpu_affinity.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(Invalid::CpuAffinity);
        }
        if !(4..=16_777_216).contains(&self.memory_mib) {
            return Err(Invalid::Memory);
        }
        if !(1..=1_048_576).contains(&self.disk_gib) {
            return Err(Invalid::Disk);
        }
        if self.auto_snapshots > Self::MAX_AUTO_SNAPSHOTS {
            return Err(Invalid::AutoSnapshots);
        }
        if self.network_delay_ms > Self::MAX_NETWORK_DELAY_MS {
            return Err(Invalid::NetworkDelay);
        }
        if self.bridge.chars().count() > Self::MAX_BRIDGE_CHARS || self.bridge.chars().any(char::is_control) {
            return Err(Invalid::Bridge);
        }
        if !self.virtual_network.is_empty() {
            VirtualNetwork::validate_name(&self.virtual_network)?;
        }
        if self.network == Network::Named && self.virtual_network.is_empty() {
            return Err(Invalid::VirtualNetwork(
                "Choose a named virtual network, or choose another network mode".into(),
            ));
        }
        if let Some(remote) = &self.remote_display {
            remote.validate()?;
        }
        if let CpuModel::Named(ref name) = self.processor.model
            && !CpuModel::is_valid_name(name)
        {
            return Err(Invalid::CpuModel(
                "Choose host, host-model, baseline, or a named QEMU CPU model (1–64 ASCII letters, digits, '.', '_' or '-')",
            ));
        }
        if self.machine_type != MachineType::Auto && self.architecture == Architecture::Aarch64 {
            return Err(Invalid::MachineType(
                "Machine type i440FX or Q35 is for x86-64 QEMU disk guests. Leave Machine type on Automatic for an Arm64 machine.",
            ));
        }
        if self.machine_type == MachineType::Q35 && self.architecture == Architecture::X86 {
            return Err(Invalid::MachineType(
                "Q35 needs a 64-bit x86-64 guest. Choose Automatic or i440FX for a 32-bit x86 machine.",
            ));
        }
        if self.machine_type == MachineType::Q35 && self.disk_controller == DiskController::Ide {
            return Err(Invalid::MachineType(
                "Q35 has no legacy IDE controller. Choose SATA, VirtIO block or NVMe under Disk controller, or choose i440FX.",
            ));
        }
        if self.machine_type == MachineType::Pc
            && self.architecture != Architecture::X86
            && self.disk_controller == DiskController::Sata
        {
            return Err(Invalid::MachineType(
                "i440FX has IDE ports and no built-in SATA controller. Choose IDE, VirtIO block or NVMe under Disk controller, or choose Q35.",
            ));
        }
        UsbDevice::validate_all(&self.usb_devices)?;
        // The saved values, not the resolved ones: a library must validate the same on every host.
        // Secure Boot firmware needs Q35, which i440FX or a 64-bit machine set to IDE leaves for the legacy PC.
        if !self.secure_boot.is_off()
            && (self.firmware != Firmware::Uefi
                || self.architecture == Architecture::X86
                || self.disk_controller == DiskController::Ide
                || self.machine_type == MachineType::Pc)
        {
            return Err(Invalid::SecureBoot);
        }
        if self.watchdog && self.architecture == Architecture::Aarch64 {
            return Err(Invalid::WatchdogArchitecture);
        }
        if self.watchdog && self.guest_reset != GuestReset::Restart {
            return Err(Invalid::WatchdogReset);
        }
        if self.microphone && !self.sound {
            return Err(Invalid::Microphone);
        }
        if self.display.is_3d() && self.guest.to_lowercase().contains("windows") {
            return Err(Invalid::Display(
                "Windows has no 3D driver for VirtIO graphics, so a Windows guest gets no 3D display. Choose VirtIO or Automatic under Display.",
            ));
        }
        if let Some(node) = &self.render_node
            && !render_node_path(node)
        {
            return Err(Invalid::RenderNode);
        }
        if let Some(mib) = self.vram_mib {
            if !Self::VRAM_CHOICES_MIB.contains(&mib) {
                return Err(Invalid::Vram(
                    "Choose VRAM as a power of two from 16 to 4096 MiB (16, 32, 64, 128, 256, 512, 1024, 2048 or 4096).",
                ));
            }
            if (self.display == DisplayAdapter::Vga
                || (self.display == DisplayAdapter::Auto && self.architecture == Architecture::X86))
                && mib > Self::MAX_VGA_VRAM_MIB
            {
                return Err(Invalid::Vram(
                    "Standard VGA supports 16–256 MiB of VRAM. Choose VirtIO in Settings → Display for a larger GPU memory budget.",
                ));
            }
        }
        match self.monitors {
            1 => {}
            2 if self.architecture.resolved() == Architecture::X86 => {
                return Err(Invalid::Monitors("A second monitor is offered for 64-bit guests only. Choose 1 monitor."));
            }
            2 if self.display.resolved(self.architecture) != DisplayAdapter::Virtio => {
                return Err(Invalid::Monitors(
                    "A second monitor needs the VirtIO display adapter. Choose VirtIO or Automatic under Display, or 1 monitor.",
                ));
            }
            2 => {}
            _ => return Err(Invalid::Monitors("Choose 1 or 2 monitors")),
        }
        Ok(())
    }

    /// Whether this computer has the chosen firmware for the chosen architecture. Asked when a definition
    /// is created or edited and not when a library is read, so a library saved before this rule, or on a
    /// computer where Native is x86-64, still opens.
    pub fn check_firmware(&self) -> Result<(), Invalid> {
        self.architecture.firmware_refusal(self.firmware).map_or(Ok(()), |why| Err(Invalid::Firmware(why)))
    }
}

/// Portable guest hardware configuration saved with an offline checkpoint and restored alongside its
/// disks. Host-local bindings (shared folders, port rules, remote display, render node, bridge, GPU
/// partition, autostart and close policy), user list organisation (name, group, notes and favourite)
/// and disk-identity fields (capacity, architecture, firmware, Secure Boot and TPM) stay outside it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotHardware {
    pub guest: String,
    pub cpus: u16,
    pub memory_mib: u32,
    pub network: Network,
    #[serde(default, skip_serializing_if = "DisplayAdapter::is_auto")]
    pub display: DisplayAdapter,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_mib: Option<u32>,
    #[serde(default = "one_monitor", skip_serializing_if = "is_one_monitor")]
    pub monitors: u8,
    #[serde(default, skip_serializing_if = "Serial::is_off")]
    pub serial: Serial,
    #[serde(default, skip_serializing_if = "Processor::is_default")]
    pub processor: Processor,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sound: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub sound_model: SoundModel,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub balloon: bool,
    #[serde(default, skip_serializing_if = "no_delay")]
    pub network_delay_ms: u16,
    #[serde(default, skip_serializing_if = "Clock::is_utc")]
    pub clock: Clock,
    #[serde(default, skip_serializing_if = "is_default")]
    pub guest_reset: GuestReset,
    /// Give an x86 QEMU disk guest a hardware watchdog. Absent while off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub watchdog: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub boot_menu: BootMenu,
    #[serde(default, skip_serializing_if = "is_default")]
    pub boot_order: BootOrder,
    #[serde(default, skip_serializing_if = "is_default")]
    pub network_card: NetworkCard,
    #[serde(default, skip_serializing_if = "is_default")]
    pub disk_controller: DiskController,
    #[serde(default, skip_serializing_if = "is_default")]
    pub machine_type: MachineType,
    /// The QEMU system disk serial. Empty keeps the controller default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub disk_serial: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_agent: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rng: bool,
}

#[test]
fn a_checkpoint_restores_the_configured_system_disk_serial() {
    let definition = Definition { disk_serial: "LAB-A.42".into(), ..Definition::default() };
    let saved = serde_json::to_string(&SnapshotHardware::from_definition(&definition)).unwrap();
    let hardware: SnapshotHardware = serde_json::from_str(&saved).unwrap();
    let mut restored = Definition::default();
    hardware.apply_to(&mut restored);
    assert_eq!(restored.checked_disk_serial().unwrap(), Some("LAB-A.42"));
}

#[test]
fn offline_snapshot_restores_the_guest_watchdog_without_changing_older_records() {
    let default = Definition::default();
    let old = serde_json::to_value(SnapshotHardware::from_definition(&default)).unwrap();
    assert!(old.get("watchdog").is_none());
    let on = Definition { watchdog: true, ..default.clone() };
    let saved = SnapshotHardware::from_definition(&on);
    let mut restored = default;
    saved.apply_to(&mut restored);
    assert!(restored.watchdog);
    let old: SnapshotHardware = serde_json::from_value(old).unwrap();
    old.apply_to(&mut restored);
    assert!(!restored.watchdog);
}

impl SnapshotHardware {
    pub fn from_definition(config: &Definition) -> Self {
        Self {
            guest: config.guest.clone(),
            cpus: config.cpus,
            memory_mib: config.memory_mib,
            network: config.network,
            display: config.display,
            vram_mib: config.vram_mib,
            monitors: config.monitors,
            serial: config.serial,
            processor: config.processor.clone(),
            sound: config.sound,
            sound_model: config.sound_model,
            balloon: config.balloon,
            network_delay_ms: config.network_delay_ms,
            clock: config.clock,
            guest_reset: config.guest_reset,
            watchdog: config.watchdog,
            boot_menu: config.boot_menu,
            boot_order: config.boot_order,
            network_card: config.network_card,
            disk_controller: config.disk_controller,
            machine_type: config.machine_type,
            disk_serial: config.disk_serial.clone(),
            guest_agent: config.guest_agent,
            rng: config.rng,
        }
    }

    pub fn apply_to(&self, config: &mut Definition) {
        config.guest = self.guest.clone();
        config.cpus = self.cpus;
        config.memory_mib = self.memory_mib;
        config.network = if self.network == Network::Named && config.virtual_network.is_empty() {
            Network::Disconnected
        } else {
            self.network
        };
        config.display = self.display;
        config.vram_mib = self.vram_mib;
        config.monitors = self.monitors;
        config.serial = self.serial;
        config.processor = self.processor.clone();
        config.sound = self.sound;
        config.sound_model = self.sound_model;
        if !self.sound {
            config.microphone = false;
        }
        config.balloon = self.balloon;
        config.network_delay_ms = self.network_delay_ms;
        config.clock = self.clock;
        config.guest_reset = self.guest_reset;
        config.watchdog = self.watchdog;
        config.boot_menu = self.boot_menu;
        config.boot_order = self.boot_order;
        config.network_card = self.network_card;
        config.disk_controller = self.disk_controller;
        config.machine_type = self.machine_type;
        config.disk_serial.clone_from(&self.disk_serial);
        config.guest_agent = self.guest_agent;
        config.rng = self.rng;
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    pub id: MachineId,
    pub gib: u32,
    pub architecture: Architecture,
    pub firmware: Firmware,
}

/// An extra managed disk without an operating system profile. It lives beside the system disk.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataDisk {
    pub id: MachineId,
    pub gib: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    pub id: MachineId,
    pub config: Definition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<Disk>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwards: Vec<Forward>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<Share>,
    // Left out while empty, so an untouched library still opens in builds that predate data disks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_disks: Vec<DataDisk>,
    /// Seconds since the Unix epoch when this definition was saved. Absent on machines older than the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<u64>,
}

/// A Unix time as `2026-12-20 08:31 UTC`, the same for every viewer. The CLI's settings list uses it.
pub fn utc_label(secs: u64) -> String {
    time_label(secs, &chrono::Utc)
}

/// A Unix time in `zone` with its offset from UTC, as `2026-12-20 03:31 UTC-05:00`, or with `UTC`
/// alone when the offset is zero. The caller picks the zone, so the model never looks up the host's.
pub fn time_label<Tz: chrono::TimeZone>(secs: u64, zone: &Tz) -> String {
    use chrono::Offset;
    let Some(at) = i64::try_from(secs).ok().and_then(|secs| zone.timestamp_opt(secs, 0).single()) else {
        return "Time unknown".into();
    };
    let offset = at.offset().fix();
    if offset.local_minus_utc() == 0 {
        format!("{} UTC", at.naive_local().format("%Y-%m-%d %H:%M"))
    } else {
        format!("{} UTC{offset}", at.naive_local().format("%Y-%m-%d %H:%M"))
    }
}

impl Machine {
    /// A disk keeps its boot profile even when the library is opened on another host.
    pub fn validate_disk(&self) -> Result<(), Invalid> {
        let Some(disk) = &self.disk else { return Ok(()) };
        if disk.id.is_nil() {
            return Err(Invalid::DiskIdentity);
        }
        if self.config.disk_gib != disk.gib
            || self.config.architecture != disk.architecture
            || self.config.firmware != disk.firmware
            || !matches!(
                (disk.architecture, disk.firmware),
                (Architecture::X86, Firmware::Bios)
                    | (Architecture::X86_64, Firmware::Bios | Firmware::Uefi)
                    | (Architecture::Aarch64, Firmware::Uefi)
            )
        {
            return Err(Invalid::DiskProfile);
        }
        Ok(())
    }

    /// Data disks use the drive slots the system disk and the two optical drives leave free:
    /// three on SATA, VirtIO block or NVMe (and always three on Arm64, which ignores `disk_controller`),
    /// and one on the IDE ports of a 32-bit machine or a 64-bit x86 machine set to IDE.
    pub fn data_disk_limit(&self) -> usize {
        match self.config.architecture.resolved() {
            Architecture::X86 => 1,
            Architecture::X86_64 if self.config.disk_controller == DiskController::Ide => 1,
            _ => 3,
        }
    }

    /// Validate this machine's own definition, disk, forwards, shares, data disks and IDs
    /// without requiring the full library's network registry.
    pub fn validate_standalone(&self) -> Result<(), Invalid> {
        self.config.validate()?;
        self.validate_disk()?;
        self.validate_forwards()?;
        self.validate_shares()?;
        self.validate_data_disks()?;
        let mut disks = HashSet::new();
        if self
            .disk
            .iter()
            .map(|d| d.id)
            .chain(self.data_disks.iter().map(|d| d.id))
            .any(|id| id.is_nil() || !disks.insert(id))
        {
            return Err(Invalid::DiskIdentity);
        }
        if self.id.is_nil() {
            return Err(Invalid::Identity);
        }
        Ok(())
    }

    fn validate_data_disks(&self) -> Result<(), Invalid> {
        if self.data_disks.is_empty() {
            return Ok(());
        }
        if self.disk.is_none() {
            return Err(Invalid::DataDisk("A data disk needs a machine with a system disk"));
        }
        if self.data_disks.len() > self.data_disk_limit() {
            return Err(Invalid::DataDisk(
                "This machine has no free drive slot. A 64-bit machine takes 3 data disks and a 32-bit machine 1.",
            ));
        }
        if self.data_disks.iter().any(|disk| !(1..=1_048_576).contains(&disk.gib)) {
            return Err(Invalid::Disk);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Library {
    pub machines: Vec<Machine>,
    /// Named virtual networks shared by machines in this library. Omitted while empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<VirtualNetwork>,
}

impl Library {
    /// Look up a named virtual network case-insensitively.
    pub fn network(&self, name: &str) -> Option<&VirtualNetwork> {
        self.networks.iter().find(|net| net.name.eq_ignore_ascii_case(name))
    }

    pub fn validate(&self) -> Result<(), Invalid> {
        if self.machines.len() > 1024 {
            return Err(Invalid::Full);
        }
        VirtualNetwork::validate_all(&self.networks)?;
        let mut names = HashSet::new();
        let mut ids = HashSet::new();
        let mut disks = HashSet::new();
        for machine in &self.machines {
            machine.config.validate()?;
            if machine.config.network == Network::Named && self.network(&machine.config.virtual_network).is_none() {
                return Err(Invalid::VirtualNetwork(format!(
                    "Virtual network {} does not exist in this library",
                    machine.config.virtual_network
                )));
            }
            machine.validate_disk()?;
            machine.validate_forwards()?;
            machine.validate_shares()?;
            machine.validate_data_disks()?;
            let mut disk_ids = machine.disk.iter().map(|d| d.id).chain(machine.data_disks.iter().map(|d| d.id));
            if disk_ids.any(|id| id.is_nil() || !disks.insert(id)) {
                return Err(Invalid::DiskIdentity);
            }
            if machine.id.is_nil() || !ids.insert(machine.id) {
                return Err(Invalid::Identity);
            }
            if !names.insert(machine.config.name.to_lowercase()) {
                return Err(Invalid::Duplicate);
            }
        }
        Ok(())
    }

    /// Whether a machine already has this name. Names differ by more than case, as `validate` asks.
    pub fn has_name(&self, name: &str) -> bool {
        let name = name.trim().to_lowercase();
        self.machines.iter().any(|machine| machine.config.name.to_lowercase() == name)
    }

    /// `wanted` when no machine has it, else the first of "wanted 2", "wanted 3" and on that is free,
    /// shortened to stay a valid name.
    pub fn free_name(&self, wanted: &str) -> String {
        let wanted = wanted.trim();
        if wanted.is_empty() || !self.has_name(wanted) {
            return wanted.to_owned();
        }
        // A library holds at most 1024 machines, so one of these is free.
        (2..=self.machines.len() + 2)
            .map(|n| {
                let suffix = format!(" {n}");
                let base: String = wanted.chars().take(80 - suffix.chars().count()).collect();
                format!("{}{suffix}", base.trim_end())
            })
            .find(|name| !self.has_name(name))
            .unwrap_or_else(|| wanted.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_free_name_is_one_no_machine_has_and_a_valid_library_accepts() {
        let named = |name: &str| Machine {
            id: MachineId::new_v4(),
            config: Definition { name: name.into(), ..Default::default() },
            disk: None,
            forwards: vec![],
            shares: vec![],
            data_disks: vec![],
            created: None,
        };
        let long = "x".repeat(80);
        let mut library = Library { machines: vec![named("RT"), named(&long)], ..Default::default() };
        assert_eq!(library.free_name("Lab"), "Lab", "a free name is kept");
        for wanted in ["RT", "rt", " RT ", long.as_str()] {
            for _ in 0..3 {
                let free = library.free_name(wanted);
                assert!(!library.has_name(&free) && free.starts_with(wanted.trim().chars().next().unwrap()), "{free}");
                library.machines.push(named(&free));
                library.validate().unwrap();
            }
        }
    }

    #[test]
    fn the_architecture_names_people_see_select_the_same_architecture_as_the_stored_ones() {
        for (spellings, expected) in [
            (&["x86_64", "X86_64", "x86-64", "X86-64", "amd64", "AMD64"][..], Architecture::X86_64),
            (&["aarch64", "AArch64", "arm64", "Arm64", "ARM64"][..], Architecture::Aarch64),
        ] {
            for spelling in spellings {
                assert_eq!(spelling.parse::<Architecture>(), Ok(expected), "{spelling}");
                let json = format!("\"{}\"", spelling.to_ascii_lowercase());
                assert_eq!(serde_json::from_str::<Architecture>(&json).expect(&json), expected, "{json}");
            }
        }
        assert_eq!("native".parse(), Ok(Architecture::Native));
        assert_eq!("x86".parse(), Ok(Architecture::X86));
        // What is saved stays the stored spelling.
        assert_eq!(serde_json::to_string(&Architecture::X86_64).unwrap(), "\"x86_64\"");
        assert_eq!(serde_json::to_string(&Architecture::Aarch64).unwrap(), "\"aarch64\"");
        let error = "riscv".parse::<Architecture>().unwrap_err();
        for shown in ["x86-64", "arm64", "x86_64", "aarch64"] {
            assert!(error.contains(shown), "{error}");
        }
    }

    #[test]
    fn an_automatic_display_is_absent_and_a_chosen_one_round_trips() {
        let mut config = Definition::default();
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(!untouched.contains("display"), "{untouched}");
        assert_eq!(serde_json::from_str::<Definition>(&untouched).unwrap(), config);
        for (choice, text) in
            [(DisplayAdapter::Vga, "\"display\":\"vga\""), (DisplayAdapter::Virtio, "\"display\":\"virtio\"")]
        {
            config.display = choice;
            let saved = serde_json::to_string(&config).unwrap();
            assert!(saved.contains(text), "{saved}");
            assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        }
        for choice in [DisplayAdapter::Virgl, DisplayAdapter::Venus] {
            config.display = choice;
            config.render_node = Some("/dev/dri/renderD129".into());
            let saved = serde_json::to_string(&config).unwrap();
            assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
            assert_eq!(choice.label().parse::<DisplayAdapter>().ok(), None, "the CLI takes the short name");
        }
        assert_eq!("venus".parse(), Ok(DisplayAdapter::Venus));
        let unknown = untouched.replacen('{', "{\"display\":\"cirrus\",", 1);
        assert!(serde_json::from_str::<Definition>(&unknown).is_err());
        assert_eq!("VirtIO".parse(), Ok(DisplayAdapter::Virtio));
    }

    #[test]
    fn vram_budget_is_absent_when_default_bounded_by_adapter_and_preserved_in_snapshots() {
        let mut config = Definition { name: "Lab".into(), ..Default::default() };
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(!untouched.contains("vram_mib"), "{untouched}");
        config.vram_mib = Some(512);
        assert!(config.validate().is_ok());
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains("\"vram_mib\":512"), "{saved}");
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);

        let snap = SnapshotHardware::from_definition(&config);
        let mut restored = Definition::default();
        snap.apply_to(&mut restored);
        assert_eq!(restored.vram_mib, Some(512));

        // Non-powers of two and out-of-range budgets fail validation.
        for bad in [0, 8, 48, 300, 8192] {
            let invalid = Definition { vram_mib: Some(bad), ..config.clone() };
            assert!(matches!(invalid.validate(), Err(Invalid::Vram(_))), "{bad}");
        }
        // Standard VGA and 32-bit Auto cap VRAM at 256 MiB.
        assert!(Definition { display: DisplayAdapter::Vga, vram_mib: Some(256), ..config.clone() }.validate().is_ok());
        assert!(matches!(
            Definition { display: DisplayAdapter::Vga, vram_mib: Some(512), ..config.clone() }.validate(),
            Err(Invalid::Vram(_))
        ));
        assert!(matches!(
            Definition { architecture: Architecture::X86, vram_mib: Some(512), ..config }.validate(),
            Err(Invalid::Vram(_))
        ));
    }

    #[test]
    fn microphone_is_opt_in_requires_sound_and_never_re_enables_from_snapshots() {
        let mut config = Definition { name: "Lab".into(), ..Default::default() };
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(!untouched.contains("microphone"), "{untouched}");

        let bad = Definition { microphone: true, ..config.clone() };
        assert!(matches!(bad.validate(), Err(Invalid::Microphone)));

        config.sound = true;
        config.microphone = true;
        config.validate().unwrap();
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains("\"microphone\":true"), "{saved}");
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);

        // Restoring a snapshot with sound on never re-enables a revoked microphone.
        let with_sound = SnapshotHardware::from_definition(&config);
        let mut revoked = Definition { name: "Lab".into(), sound: true, microphone: false, ..Default::default() };
        with_sound.apply_to(&mut revoked);
        assert!(revoked.sound && !revoked.microphone);

        // Restoring a snapshot with sound off clears microphone so the definition stays valid.
        let no_sound = SnapshotHardware::from_definition(&Definition { sound: false, ..Default::default() });
        no_sound.apply_to(&mut config);
        assert!(!config.sound && !config.microphone);
        config.validate().unwrap();
    }

    #[test]
    fn automatic_snapshots_are_absent_while_off_and_bounded() {
        let mut config = Definition { name: "Lab".into(), ..Default::default() };
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(!untouched.contains("auto_snapshots"), "{untouched}");
        config.auto_snapshots = 3;
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains("\"auto_snapshots\":3"), "{saved}");
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        config.validate().unwrap();
        config.auto_snapshots = Definition::MAX_AUTO_SNAPSHOTS + 1;
        assert!(config.validate().is_err());
    }

    #[test]
    fn the_tpm_is_off_and_absent_until_chosen() {
        let mut config = Definition::default();
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(!config.tpm && !untouched.contains("tpm"), "{untouched}");
        config.tpm = true;
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains("\"tpm\":true"), "{saved}");
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        assert!(serde_json::from_str::<Definition>(&saved.replace("true", "\"2.0\"")).is_err());
    }

    #[test]
    fn secure_boot_is_off_and_absent_until_chosen_and_needs_uefi_on_a_64_bit_machine() {
        let mut config = Definition { name: "Lab".into(), firmware: Firmware::Uefi, ..Default::default() };
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(config.secure_boot.is_off() && !untouched.contains("secure"), "{untouched}");
        for (mode, text) in [(SecureBoot::Capable, "capable"), (SecureBoot::Enforcing, "enforcing")] {
            config.secure_boot = mode;
            let saved = serde_json::to_string(&config).unwrap();
            assert!(saved.contains(&format!("\"secure_boot\":\"{text}\"")), "{saved}");
            assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
            config.validate().unwrap();
            // A label never calls a guest without enrolled keys protected.
            assert_eq!(mode.label().contains("not enforcing"), mode == SecureBoot::Capable);
        }
        for firmware in [Firmware::Auto, Firmware::Bios] {
            assert!(matches!(Definition { firmware, ..config.clone() }.validate(), Err(Invalid::SecureBoot)));
        }
        let legacy = Definition { architecture: Architecture::X86, ..config.clone() };
        assert!(matches!(legacy.validate(), Err(Invalid::SecureBoot)));
        let ide = Definition { disk_controller: DiskController::Ide, ..config.clone() };
        assert!(matches!(ide.validate(), Err(Invalid::SecureBoot)));
    }

    #[test]
    fn untouched_processor_settings_are_absent_and_chosen_ones_round_trip() {
        let mut config = Definition { cpus: 4, ..Default::default() };
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(!untouched.contains("processor"), "{untouched}");
        assert!(!untouched.contains("cpu_priority") && !untouched.contains("cpu_affinity"), "{untouched}");
        assert_eq!(serde_json::from_str::<Definition>(&untouched).unwrap(), config);
        config.processor =
            Processor { sockets: 2, threads: 2, nested: Some(false), model: CpuModel::Baseline, mitigations: false };
        config.cpu_priority = CpuPriority::Low;
        config.cpu_affinity = vec![0, 1, 2, 3, 6];
        let saved = serde_json::to_string(&config).unwrap();
        assert!(
            saved.contains(r#""processor":{"sockets":2,"threads":2,"nested":false,"model":"baseline"}"#),
            "{saved}"
        );
        assert!(
            saved.contains(r#""cpu_priority":"low""#) && saved.contains(r#""cpu_affinity":[0,1,2,3,6]"#),
            "{saved}"
        );
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        config.processor =
            Processor { sockets: 1, threads: 1, nested: None, model: CpuModel::HostModel, mitigations: true };
        let host_model_saved = serde_json::to_string(&config).unwrap();
        assert!(host_model_saved.contains(r#""model":"host-model","mitigations":true"#), "{host_model_saved}");
        assert_eq!(serde_json::from_str::<Definition>(&host_model_saved).unwrap(), config);
        config.processor = Processor { model: CpuModel::Named("Skylake-Client-v4".into()), ..Default::default() };
        let named_saved = serde_json::to_string(&config).unwrap();
        assert!(named_saved.contains(r#""model":"Skylake-Client-v4""#), "{named_saved}");
        assert_eq!(serde_json::from_str::<Definition>(&named_saved).unwrap(), config);
        assert!("host,+vmx".parse::<CpuModel>().is_err());
        assert!("bad name".parse::<CpuModel>().is_err());
        assert!("host-model".parse::<CpuModel>().unwrap() == CpuModel::HostModel);
        assert!("Skylake-Client-v4".parse::<CpuModel>().unwrap() == CpuModel::Named("Skylake-Client-v4".into()));
        config.processor = Processor { nested: Some(true), ..Default::default() };
        assert!(serde_json::to_string(&config).unwrap().contains(r#""processor":{"nested":true}"#));
        let unknown = untouched.replacen('{', "{\"processor\":{\"bogus\":2},", 1);
        assert!(serde_json::from_str::<Definition>(&unknown).is_err());

        // Machine type validation and device compatibility.
        let mut mt = Definition { name: "Lab".into(), architecture: Architecture::X86_64, ..Default::default() };
        assert!(!serde_json::to_string(&mt).unwrap().contains("machine_type"));
        mt.machine_type = MachineType::Q35;
        assert!(mt.validate().is_ok() && !mt.legacy_pc());
        assert!(serde_json::to_string(&mt).unwrap().contains(r#""machine_type":"q35""#));
        mt.disk_controller = DiskController::Ide;
        assert!(matches!(mt.validate(), Err(Invalid::MachineType(_))));
        mt.machine_type = MachineType::Pc;
        assert!(mt.validate().is_ok() && mt.legacy_pc());
        mt.disk_controller = DiskController::Virtio;
        assert!(mt.validate().is_ok() && mt.legacy_pc());
        mt.disk_controller = DiskController::Sata;
        assert!(matches!(mt.validate(), Err(Invalid::MachineType(_))));
        mt.disk_controller = DiskController::Virtio;
        mt.firmware = Firmware::Uefi;
        mt.secure_boot = SecureBoot::Capable;
        assert!(matches!(mt.validate(), Err(Invalid::SecureBoot)));
        mt.machine_type = MachineType::Q35;
        assert!(mt.validate().is_ok());
        assert!(matches!(
            Definition {
                name: "Old".into(),
                architecture: Architecture::X86,
                machine_type: MachineType::Q35,
                ..Default::default()
            }
            .validate(),
            Err(Invalid::MachineType(_))
        ));
        assert!(matches!(
            Definition {
                name: "Arm".into(),
                architecture: Architecture::Aarch64,
                machine_type: MachineType::Pc,
                ..Default::default()
            }
            .validate(),
            Err(Invalid::MachineType(_))
        ));
    }

    #[test]
    fn sockets_must_divide_the_cpu_count() {
        let with = |cpus, sockets, threads| {
            Definition {
                name: "a".into(),
                cpus,
                processor: Processor { sockets, threads, ..Default::default() },
                ..Default::default()
            }
            .validate()
        };
        assert!(with(4, 2, 1).is_ok() && with(4, 2, 2).is_ok() && with(4, 1, 2).is_ok() && with(1, 1, 1).is_ok());
        for (cpus, sockets, threads) in [(4, 3, 1), (2, 4, 1), (4, 0, 1), (4, 1, 0), (4, 1, 3), (3, 1, 2)] {
            assert!(matches!(with(cpus, sockets, threads), Err(Invalid::Topology)), "{cpus} {sockets} {threads}");
        }
    }

    #[test]
    fn cpu_affinity_parsing_formatting_and_validation() {
        assert_eq!(parse_cpu_affinity("").unwrap(), Vec::<u16>::new());
        assert_eq!(parse_cpu_affinity("auto").unwrap(), Vec::<u16>::new());
        assert_eq!(parse_cpu_affinity("NONE").unwrap(), Vec::<u16>::new());
        assert_eq!(parse_cpu_affinity("6, 0-3, 2").unwrap(), vec![0, 1, 2, 3, 6]);
        assert_eq!(format_cpu_affinity(&[0, 1, 2, 3, 6]), "0-3,6");
        assert_eq!(format_cpu_affinity(&[2]), "2");
        assert_eq!(format_cpu_affinity(&[]), "");
        for bad in ["3-1", "0,,2", "abc", "0-5000", "4096", "0-300"] {
            assert!(parse_cpu_affinity(bad).is_err(), "{bad}");
        }
        assert!(Definition { name: "a".into(), cpu_affinity: vec![0, 2, 3], ..Default::default() }.validate().is_ok());
        for bad in [vec![2, 1], vec![1, 1], vec![4096], (0..=256).collect()] {
            assert!(
                matches!(
                    Definition { name: "a".into(), cpu_affinity: bad.clone(), ..Default::default() }.validate(),
                    Err(Invalid::CpuAffinity)
                ),
                "{bad:?}"
            );
        }
        assert_eq!(CpuPriority::Normal.nice_increment(), None);
        assert_eq!(CpuPriority::Low.nice_increment(), Some(10));
        assert_eq!(CpuPriority::Idle.nice_increment(), Some(19));
    }

    #[test]
    fn the_guest_sees_virtualization_only_when_the_host_allows_it() {
        let with = |nested, model| Processor { nested, model, ..Default::default() };
        assert!(with(None, CpuModel::Host).exposes_virtualization(true));
        assert!(!with(None, CpuModel::Baseline).exposes_virtualization(true));
        assert!(with(Some(true), CpuModel::Baseline).exposes_virtualization(true));
        assert!(!with(Some(false), CpuModel::Host).exposes_virtualization(true));
        assert!(!with(Some(true), CpuModel::Host).exposes_virtualization(false));
    }

    #[test]
    fn data_disks_are_absent_when_empty_and_need_a_system_disk_a_free_slot_and_unique_ids() {
        let disk =
            Disk { id: MachineId::new_v4(), gib: 30, architecture: Architecture::X86_64, firmware: Firmware::Bios };
        let config = Definition {
            name: "Lab".into(),
            architecture: Architecture::X86_64,
            firmware: Firmware::Bios,
            ..Default::default()
        };
        let mut machine = Machine {
            id: MachineId::new_v4(),
            config,
            disk: Some(disk.clone()),
            forwards: vec![],
            shares: vec![],
            data_disks: vec![],
            created: None,
        };
        let check = |machine: &Machine| Library { machines: vec![machine.clone()], ..Default::default() }.validate();
        let untouched = serde_json::to_string(&machine).unwrap();
        assert!(!untouched.contains("data_disks"), "{untouched}");
        assert_eq!(serde_json::from_str::<Machine>(&untouched).unwrap(), machine);
        let data = |gib| DataDisk { id: MachineId::new_v4(), gib };
        machine.data_disks = vec![data(1), data(2), data(3)];
        check(&machine).unwrap();
        assert_eq!(serde_json::from_str::<Machine>(&serde_json::to_string(&machine).unwrap()).unwrap(), machine);
        machine.data_disks.push(data(4));
        assert!(matches!(check(&machine), Err(Invalid::DataDisk(_))));
        machine.data_disks = vec![DataDisk { id: disk.id, gib: 1 }];
        assert!(matches!(check(&machine), Err(Invalid::DiskIdentity)));
        machine.data_disks = vec![data(0)];
        assert!(matches!(check(&machine), Err(Invalid::Disk)));
        machine.data_disks = vec![data(1)];
        machine.disk = None;
        assert!(matches!(check(&machine), Err(Invalid::DataDisk(_))));
        // A 32-bit machine has a single free slot.
        machine.disk = Some(Disk { architecture: Architecture::X86, ..disk });
        machine.config.architecture = Architecture::X86;
        check(&machine).unwrap();
        machine.data_disks.push(data(1));
        assert!(matches!(check(&machine), Err(Invalid::DataDisk(_))));
    }

    #[test]
    fn a_serial_port_is_absent_until_chosen_and_unknown_targets_fail_closed() {
        let mut config = Definition::default();
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(config.serial.is_off() && !untouched.contains("serial"), "{untouched}");
        for (choice, text) in [(Serial::Log, "\"serial\":\"log\""), (Serial::Socket, "\"serial\":\"socket\"")] {
            config.serial = choice;
            let saved = serde_json::to_string(&config).unwrap();
            assert!(saved.contains(text), "{saved}");
            assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        }
        // A network target is never a valid choice.
        let unknown = untouched.replacen('{', "{\"serial\":\"tcp\",", 1);
        assert!(serde_json::from_str::<Definition>(&unknown).is_err());
        assert_eq!("socket".parse(), Ok(Serial::Socket));
    }

    #[test]
    fn the_network_delay_is_absent_until_set_and_bounded() {
        let mut config = Definition { name: "Lab".into(), ..Default::default() };
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(!untouched.contains("network_delay"), "{untouched}");
        config.network_delay_ms = Definition::MAX_NETWORK_DELAY_MS;
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains("\"network_delay_ms\":1000"), "{saved}");
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        config.validate().unwrap();
        config.network_delay_ms += 1;
        assert!(config.validate().is_err());
    }

    #[test]
    fn a_second_monitor_is_absent_until_chosen_and_needs_a_64_bit_virtio_display() {
        let mut config = Definition { name: "Two".into(), ..Default::default() };
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(config.monitors == 1 && !untouched.contains("monitors"), "{untouched}");
        assert_eq!(serde_json::from_str::<Definition>(&untouched).unwrap().monitors, 1);
        config.monitors = 2;
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains("\"monitors\":2"), "{saved}");
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        for display in [DisplayAdapter::Auto, DisplayAdapter::Virtio] {
            assert!(Definition { display, ..config.clone() }.validate().is_ok());
        }
        let refused = |config: Definition| config.validate().unwrap_err().to_string();
        assert!(
            refused(Definition { display: DisplayAdapter::Vga, ..config.clone() }).contains("VirtIO display adapter")
        );
        for display in [DisplayAdapter::Auto, DisplayAdapter::Virtio] {
            let legacy = Definition { architecture: Architecture::X86, display, ..config.clone() };
            assert!(refused(legacy).contains("64-bit guests only"));
        }
        for monitors in [0, 3] {
            assert!(refused(Definition { monitors, ..config.clone() }).contains("1 or 2 monitors"));
        }
    }

    #[test]
    fn sound_is_off_and_absent_until_chosen() {
        let mut config = Definition::default();
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(!config.sound && !untouched.contains("sound"), "{untouched}");
        config.sound = true;
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains("\"sound\":true"), "{saved}");
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        assert!(serde_json::from_str::<Definition>(&untouched.replacen('{', "{\"sound\":\"ac97\",", 1)).is_err());
    }

    #[test]
    fn ac97_is_opt_in_and_restored_from_snapshot_hardware() {
        let mut config = Definition { sound_model: SoundModel::Ac97, ..Default::default() };
        assert!(!config.wants_ac97());
        config.sound = true;
        let value = serde_json::to_value(&config).unwrap();
        assert_eq!(value["sound"], true);
        assert_eq!(value["sound_model"], "ac97");
        assert_eq!(serde_json::from_value::<Definition>(value).unwrap(), config);
        let saved = serde_json::to_value(SnapshotHardware::from_definition(&config)).unwrap();
        assert_eq!(saved["sound_model"], "ac97");
        let hardware: SnapshotHardware = serde_json::from_value(saved.clone()).unwrap();
        let mut restored = Definition::default();
        hardware.apply_to(&mut restored);
        assert!(restored.wants_ac97());
        let mut old = saved;
        old.as_object_mut().unwrap().remove("sound_model");
        let hardware: SnapshotHardware = serde_json::from_value(old).unwrap();
        hardware.apply_to(&mut restored);
        assert!(restored.sound && !restored.wants_ac97());
    }

    #[test]
    fn memory_options_are_off_and_absent_until_chosen() {
        let mut config = Definition::default();
        let untouched = serde_json::to_string(&config).unwrap();
        assert!(!untouched.contains("balloon") && !untouched.contains("overcommit"), "{untouched}");
        (config.balloon, config.overcommit) = (true, true);
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains("\"balloon\":true") && saved.contains("\"overcommit\":true"), "{saved}");
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        assert_eq!((balloon_floor_mib(4096), balloon_floor_mib(512), balloon_floor_mib(128)), (1024, 256, 128));
    }

    #[test]
    fn old_guest_hardware_is_absent_until_chosen_and_the_agent_channel_follows_the_label() {
        let mut config = Definition { name: "Lab".into(), ..Default::default() };
        let untouched = serde_json::to_string(&config).unwrap();
        for field in ["network_card", "disk_controller", "guest_agent"] {
            assert!(!untouched.contains(field), "{untouched}");
        }
        assert!(config.agent_channel());
        assert!(!Definition { architecture: Architecture::X86_64, ..config.clone() }.legacy_pc());
        config.network_card = NetworkCard::Pcnet;
        config.disk_controller = DiskController::Ide;
        config.guest_agent = Some(false);
        let saved = serde_json::to_string(&config).unwrap();
        assert!(saved.contains(r#""network_card":"pcnet""#) && saved.contains(r#""disk_controller":"ide""#), "{saved}");
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        config.architecture = Architecture::X86_64;
        assert!(config.legacy_pc() && !config.agent_channel());
        assert!(!Definition { architecture: Architecture::Aarch64, ..config.clone() }.legacy_pc());
        assert!(Definition { architecture: Architecture::X86, ..Default::default() }.legacy_pc());
        for (guest, agent) in [
            ("Linux", true),
            ("Other", true),
            ("Debian", true),
            ("FreeBSD", true),
            ("Windows 11", true),
            ("Windows 10", true),
            ("Windows 10 1809", true),
            ("Windows 11 24H2", true),
            ("Windows Server", true),
            ("Windows Server 2016", true),
            ("Windows Server 2022", true),
            // An update is not a release, also when its number is split by a letter.
            ("Windows Server, version 23H2", true),
            ("Windows Server 20H2", true),
            ("Windows XP", false),
            ("Windows XP 64-bit", false),
            ("Windows 7 SP1 build 7601", false),
            ("Windows 98", false),
            // A release number that only contains 10 or 11, and server editions older than Windows 10.
            ("Windows 3.11", false),
            ("Windows for Workgroups 3.11", false),
            ("Windows NT 4.0 Server", false),
            ("Windows 2000 Server", false),
            ("Windows Server 2003", false),
            ("Windows Server 2012R2", false),
            ("ReactOS", false),
            ("FreeDOS", false),
            ("MS-DOS", false),
            ("OS/2 Warp", false),
        ] {
            assert_eq!(agent_by_default(guest), agent, "{guest}");
            assert_eq!(Definition { guest: guest.into(), ..Default::default() }.agent_channel(), agent);
            assert!(Definition { guest: guest.into(), guest_agent: Some(true), ..Default::default() }.agent_channel());
        }
    }

    #[test]
    fn organisation_fields_are_absent_until_set_and_validated() {
        let mut config = Definition { name: "Lab".into(), ..Default::default() };
        let untouched = serde_json::to_string(&config).unwrap();
        for field in ["notes", "group", "favorite"] {
            assert!(!untouched.contains(field), "{untouched}");
        }
        config.notes = "Build host.\nRebuilt weekly.".into();
        config.group = "Work".into();
        config.favorite = true;
        config.validate().unwrap();
        let saved = serde_json::to_string(&config).unwrap();
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        for (group, notes) in [(" Work", ""), ("a\tb", ""), ("", "bell\u{7}"), ("", "x".repeat(2001).as_str())] {
            let bad = Definition { group: group.into(), notes: notes.into(), ..config.clone() };
            assert!(bad.validate().is_err(), "{group:?} {notes:?}");
        }
        assert!(Definition { group: "g".repeat(81), ..config.clone() }.validate().is_err());
        let machine = |created| Machine {
            id: MachineId::nil(),
            config: config.clone(),
            disk: None,
            forwards: vec![],
            shares: vec![],
            data_disks: vec![],
            created,
        };
        assert!(!serde_json::to_string(&machine(None)).unwrap().contains("created"));
        let dated = serde_json::to_string(&machine(Some(5))).unwrap();
        assert_eq!(serde_json::from_str::<Machine>(&dated).unwrap().created, Some(5));
        assert_eq!("started".parse(), Ok(Sort::Started));
    }

    #[test]
    fn power_settings_are_absent_until_chosen_and_unknown_clocks_fail_closed() {
        let mut config = Definition::default();
        let untouched = serde_json::to_string(&config).unwrap();
        for field in ["autostart", "clock", "keep_running_on_close", "host_sleep", "idle_pause_minutes"] {
            assert!(!untouched.contains(field), "{untouched}");
        }
        config.name = "Lab".into();
        config.autostart = true;
        config.clock = Clock::Local;
        config.keep_running_on_close = true;
        config.host_sleep = HostSleep::Pause;
        config.idle_pause_minutes = Some(30);
        config.validate().unwrap();
        let saved = serde_json::to_string(&config).unwrap();
        assert!(
            saved.contains(
                r#""autostart":true,"clock":"local","keep_running_on_close":true,"host_sleep":"pause","idle_pause_minutes":30"#
            ),
            "{saved}"
        );
        assert_eq!("keep-running".parse::<HostSleep>(), Ok(HostSleep::KeepRunning));
        assert_eq!("keep_running".parse::<HostSleep>(), Ok(HostSleep::KeepRunning));
        assert_eq!("pause".parse::<HostSleep>(), Ok(HostSleep::Pause));
        assert!("power-off".parse::<HostSleep>().is_err());
        assert_eq!(serde_json::from_str::<Definition>(&saved).unwrap(), config);
        assert!(serde_json::from_str::<Definition>(&untouched.replacen('{', "{\"clock\":\"guest\",", 1)).is_err());
        for bad in [0, Definition::MAX_IDLE_PAUSE_MINUTES + 1] {
            let bad_cfg = Definition { name: "Lab".into(), idle_pause_minutes: Some(bad), ..Definition::default() };
            assert!(matches!(bad_cfg.validate(), Err(Invalid::IdlePauseMinutes)), "{bad}");
        }
        assert_eq!("local".parse(), Ok(Clock::Local));
    }

    #[test]
    fn a_3d_display_is_refused_for_windows_guests_one_monitor_and_odd_render_nodes() {
        let config = Definition { name: "GL".into(), display: DisplayAdapter::Virgl, ..Default::default() };
        assert!(config.validate().is_ok());
        let refused = |config: Definition| config.validate().unwrap_err().to_string();
        for guest in ["Windows 11", "Microsoft Windows XP"] {
            let windows = Definition { guest: guest.into(), ..config.clone() };
            assert!(refused(windows.clone()).contains("no 3D"), "{guest}");
            assert!(Definition { display: DisplayAdapter::Virtio, ..windows }.validate().is_ok());
        }
        assert!(refused(Definition { monitors: 2, ..config.clone() }).contains("VirtIO display adapter"));
        for node in ["/dev/dri/renderD128", "/dev/dri/renderD9"] {
            assert!(Definition { render_node: Some(node.into()), ..config.clone() }.validate().is_ok(), "{node}");
        }
        for node in
            ["/dev/dri/card0", "/dev/dri/renderD", "/dev/dri/renderD12,x", "renderD128", "/dev/dri/renderD128/../card0"]
        {
            assert!(
                refused(Definition { render_node: Some(node.into()), ..config.clone() }).contains("render node"),
                "{node}"
            );
        }
    }

    #[test]
    fn unix_seconds_render_as_a_utc_date() {
        assert_eq!(utc_label(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_label(951_782_399), "2000-02-28 23:59 UTC");
        assert_eq!(utc_label(951_868_800), "2000-03-01 00:00 UTC");
        assert_eq!(utc_label(1_797_755_460), "2026-12-20 08:31 UTC");
        assert_eq!(utc_label(u64::MAX), "Time unknown");
    }

    #[test]
    fn a_zone_west_of_utc_shows_the_earlier_wall_clock_and_its_offset() {
        let east_coast = chrono::FixedOffset::west_opt(5 * 3600).unwrap();
        let utc = utc_label(1_797_755_460);
        let local = time_label(1_797_755_460, &east_coast);
        assert!(local < utc, "{local} should read earlier than {utc}");
        assert!(local.ends_with("UTC-05:00"), "{local}");
        // Just after midnight UTC is still the previous day five hours west.
        assert!(time_label(0, &east_coast).starts_with("1969-12-31"));
        assert_eq!(time_label(60, &chrono::FixedOffset::east_opt(0).unwrap()), utc_label(60));
    }

    #[test]
    fn automatic_display_follows_the_architecture_and_a_choice_overrides_it() {
        use {Architecture::*, DisplayAdapter::*};
        assert_eq!(Auto.resolved(X86), Vga);
        assert_eq!(Auto.resolved(X86_64), Virtio);
        assert_eq!(Vga.resolved(X86_64), Vga);
        assert_eq!(Virtio.resolved(X86), Virtio);
    }

    #[test]
    fn cpu_affinity_limit_counts_distinct_cpus_after_deduplication() {
        let with_leading_dup = parse_cpu_affinity("0,0-255").unwrap();
        let with_trailing_dup = parse_cpu_affinity("0-255,0").unwrap();
        assert_eq!(with_leading_dup.len(), Definition::MAX_CPU_AFFINITY);
        assert_eq!(with_leading_dup, with_trailing_dup);
        assert!(parse_cpu_affinity("0-256").is_err());
        assert!(parse_cpu_affinity("0-255,256").is_err());
    }

    #[test]
    fn arm64_keeps_three_data_disks_even_when_ide_controller_is_saved() {
        let arm_ide = Machine {
            id: MachineId::new_v4(),
            config: Definition {
                name: "ArmLab".into(),
                architecture: Architecture::Aarch64,
                firmware: Firmware::Uefi,
                disk_controller: DiskController::Ide,
                ..Default::default()
            },
            disk: Some(Disk {
                id: MachineId::new_v4(),
                gib: 30,
                architecture: Architecture::Aarch64,
                firmware: Firmware::Uefi,
            }),
            forwards: vec![],
            shares: vec![],
            data_disks: vec![
                DataDisk { id: MachineId::new_v4(), gib: 1 },
                DataDisk { id: MachineId::new_v4(), gib: 2 },
                DataDisk { id: MachineId::new_v4(), gib: 3 },
            ],
            created: None,
        };
        assert_eq!(arm_ide.data_disk_limit(), 3);
        Library { machines: vec![arm_ide], networks: vec![] }.validate().unwrap();
    }
}
