//! Install hints for the guest packages QEMU features rely on, or on Windows for Hyper-V's guest daemons,
//! plus opt-in pre-change driver/guest-tools rollback checkpoints and recovery guidance.
//! Advice queries are read-only: nothing here probes a guest or creates a checkpoint unless requested.
use crate::{DiskEngine, Manager, SnapshotAction};
use boxcraft_model::{Definition, DisplayAdapter, MachineId};
use serde::Serialize;

/// Default description saved on an offline pre-change driver/guest-tools checkpoint.
pub const DEFAULT_DRIVER_CHECKPOINT_NOTE: &str =
    "Pre-change rollback checkpoint before installing or upgrading guest tools or drivers.";

/// Explicit separation between opt-in driver checkpoints and automatic-before-start snapshots.
pub const DRIVER_CHECKPOINT_POLICY: &str = "Pre-change driver checkpoints are explicit and opt-in. They use a non-automatic name so automatic-before-start snapshot pruning never deletes or overwrites them, and your manual snapshots stay untouched.";

/// What each package does inside a guest of this host's hypervisor.
pub const PACKAGES: &[(&str, &str)] = if cfg!(target_os = "windows") { HYPERV_PACKAGES } else { QEMU_PACKAGES };

const QEMU_PACKAGES: &[(&str, &str)] = &[
    (
        "qemu-guest-agent",
        "lets the host ask the guest for a clean shutdown, its network addresses and a filesystem freeze",
    ),
    ("spice-vdagent", "shares the clipboard and resizes the guest display over a SPICE agent channel"),
];

// The display, keyboard, mouse, network, time and shutdown drivers are in the Linux kernel and need no package.
const HYPERV_PACKAGES: &[(&str, &str)] = &[
    ("hv_kvp_daemon", "tells Hyper-V the guest's OS, hostname and IP addresses, which the machine details then show"),
    (
        "hv_fcopy_uio_daemon",
        "receives a file dropped on the console. The Debian and Alpine packages below do not include one that works, so build it from tools/hv in the kernel source",
    ),
];

/// Shown wherever the commands are shown, so no client implies more than this.
pub const SCOPE: &str = if cfg!(target_os = "windows") { HYPERV_SCOPE } else { QEMU_SCOPE };

const HYPERV_SCOPE: &str = "BoxCraft only detects a key-value daemon that reports in a running guest. Current Linux kernels and Windows include the Hyper-V drivers themselves.";

const QEMU_SCOPE: &str = "BoxCraft only detects a qemu-guest-agent that answers in a running disk guest, and never spice-vdagent. A feature that needs one also needs its channel on the virtual machine. A Linux or FreeBSD guest made by guided setup gets qemu-guest-agent by itself, during setup or from its distribution's archive at its first boot with a network, as the install review says.";

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct GuestTools {
    pub family: &'static str,
    /// Run inside the guest, one command per line.
    pub commands: &'static str,
    pub note: &'static str,
}

// Only what was installed and seen reporting in a guest on Hyper-V.
const HYPERV_FAMILIES: &[(&[&str], GuestTools)] = &[
    (
        &["debian"],
        GuestTools {
            family: "Debian",
            commands: "sudo apt install hyperv-daemons",
            note: "The package starts hv_kvp_daemon at once and at every boot.",
        },
    ),
    (
        &["alpine"],
        GuestTools {
            family: "Alpine Linux",
            commands: "apk add hvtools\nrc-update add hv_kvp_daemon\nrc-service hv_kvp_daemon start",
            note: "Run as root.",
        },
    ),
];

// First match wins, so Silverblue is caught before Fedora.
const FAMILIES: &[(&[&str], GuestTools)] = &[
    (
        &["silverblue", "nixos"],
        GuestTools { family: "", commands: "", note: "" }, // shortcut: image-based distros get no commands, add rows when verified in a guest
    ),
    (
        &["debian", "ubuntu", "mint"],
        GuestTools {
            family: "Debian and Ubuntu",
            commands: "sudo apt install qemu-guest-agent spice-vdagent",
            note: "On minimal Debian installs, start the agent immediately with `sudo systemctl start qemu-guest-agent` or reboot.",
        },
    ),
    (
        &["fedora", "rhel", "red hat", "rocky", "alma", "centos"],
        GuestTools {
            family: "Fedora and RHEL family",
            commands: "sudo dnf install qemu-guest-agent spice-vdagent",
            note: "Rocky Linux, AlmaLinux and RHEL let the agent answer only some requests, which leave out copying files and running commands. To allow those, run `sudo sed -i 's/^FILTER_RPC_ARGS/#&/' /etc/sysconfig/qemu-ga` and `sudo systemctl restart qemu-guest-agent`. SELinux still confines what the agent does.",
        },
    ),
    (
        &["arch"],
        GuestTools {
            family: "Arch Linux",
            commands: "sudo pacman -S qemu-guest-agent spice-vdagent\nsudo systemctl enable qemu-guest-agent",
            note: "",
        },
    ),
    (
        &["alpine"],
        GuestTools {
            family: "Alpine Linux",
            commands: "apk add qemu-guest-agent spice-vdagent\nrc-update add qemu-guest-agent\nrc-service qemu-guest-agent start",
            note: "Run as root. Both packages are in the community repository (enable with `setup-apkrepos -c -1`).",
        },
    ),
    (
        &["suse"],
        GuestTools { family: "openSUSE", commands: "sudo zypper install qemu-guest-agent spice-vdagent", note: "" },
    ),
    (
        &["windows"],
        GuestTools {
            family: "Windows",
            commands: "Invoke-WebRequest https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/latest-virtio/virtio-win-guest-tools.exe -OutFile virtio-win-guest-tools.exe\n.\\virtio-win-guest-tools.exe",
            note: "Run in PowerShell inside the guest. The virtio-win guest tools installer adds the QEMU guest agent, the SPICE agent and virtio drivers. It is for x64 Windows: on Windows on Arm the QEMU guest agent it carries failed to install (0.1.302, 2026-12-22), and the disc has no Arm64 guest agent. A guest with no network yet takes its drivers from the same project's driver disc instead: `boxcraft-cli download virtio-win DIRECTORY` fetches it and checks its SHA-256.",
        },
    ),
];

/// How a Windows guest whose adapter is VirtIO gets its network driver from the pinned driver disc.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct NetworkDriver {
    pub disc: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
    /// Run on this computer, one command per line, with the machine powered off.
    pub host_commands: String,
    /// Typed at an administrator Command Prompt inside the guest.
    pub guest_command: String,
    pub note: &'static str,
}

/// The driver disc steps for an installed Windows guest on an Arm64 machine, whose adapter is VirtIO.
/// None for every other guest: a PC's adapters are ones Windows knows.
pub fn network_driver(id: boxcraft_model::MachineId, config: &boxcraft_model::Definition) -> Option<NetworkDriver> {
    use boxcraft_io::{catalog, guided::windows};
    let arm = config.architecture.resolved() == boxcraft_model::Architecture::Aarch64;
    if cfg!(target_os = "windows") || !arm || !config.guest.to_lowercase().contains("windows") {
        return None;
    }
    let disc = catalog::virtio_win();
    Some(NetworkDriver {
        disc: disc.name,
        url: disc.url,
        sha256: disc.iso_sha256,
        bytes: disc.iso_size,
        host_commands: format!(
            "boxcraft-cli download {} DIRECTORY\nboxcraft-cli start {id} --installer DIRECTORY/{}",
            disc.id, disc.filename
        ),
        guest_command: windows::add_drivers(windows::Media::Arm64),
        note: "Guided setup does this by itself for a new machine. For a guest installed without the disc: the disc is not bootable, so the start goes on to the disk with the disc in a USB drive. Sign in, open Command Prompt as administrator and type the guest command, which adds every driver of the disc, VirtIO graphics among them. Then `boxcraft-cli edit ID --display virtio` gives the guest screen sizes other than 800 × 600. BoxCraft cannot run it for you: a guest without a network driver has no channel to this computer. The disc is the Fedora Project's and is downloaded from it, not included in BoxCraft.",
    })
}

/// Commands for the machine's guest label, or None when the label names no family with a known package manager.
pub fn guest_tools(guest: &str) -> Option<&'static GuestTools> {
    tools_from(if cfg!(target_os = "windows") { HYPERV_FAMILIES } else { FAMILIES }, guest)
}

fn tools_from(families: &'static [(&[&str], GuestTools)], guest: &str) -> Option<&'static GuestTools> {
    // An architecture in the label is not the distribution it contains the name of.
    let label = guest.to_lowercase().replace("aarch64", "");
    let (_, tools) = families.iter().find(|(keys, _)| keys.iter().any(|key| label.contains(key)))?;
    (!tools.commands.is_empty()).then_some(tools)
}

/// Honest per-machine pre-change checkpoint readiness and guest-specific rollback guidance for
/// installing or upgrading guest tools or drivers.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DriverRollbackGuidance {
    pub checkpoint_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_scope: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_unavailable_reason: Option<String>,
    pub suggested_checkpoint_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_change_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_command: Option<String>,
    pub recovery_steps: Vec<String>,
    pub policy_note: &'static str,
}

/// Summary of an explicit pre-change checkpoint created before driver or guest-tools changes.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DriverCheckpoint {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub scope: &'static str,
    pub restore_command: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckpointMode {
    Offline,
    RunningSingleDiskBios,
}

impl CheckpointMode {
    fn scope(self) -> &'static str {
        match self {
            Self::Offline => {
                "offline: system disk, attached data disks, UEFI variables, and portable hardware settings"
            }
            Self::RunningSingleDiskBios => {
                "running: system disk and memory (single-disk BIOS only; power off for an offline disk checkpoint)"
            }
        }
    }
}

const DRIVER_CHECKPOINT_PREFIX: &str = "Before guest tools ";

fn suggested_checkpoint_name() -> String {
    format!("{DRIVER_CHECKPOINT_PREFIX}{}", chrono::Utc::now().format("%Y-%m-%d %H.%M.%S"))
}

fn is_driver_checkpoint(node: &crate::SnapshotNode) -> bool {
    !node.automatic
        && (node.name.starts_with(DRIVER_CHECKPOINT_PREFIX) || node.description == DEFAULT_DRIVER_CHECKPOINT_NOTE)
}

fn latest_driver_checkpoint(tree: &crate::SnapshotTree) -> Option<String> {
    if let Some(current) = tree.current.parent.as_deref()
        && tree.nodes.iter().any(|node| node.name == current && is_driver_checkpoint(node))
    {
        return Some(current.to_owned());
    }
    tree.nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| is_driver_checkpoint(node))
        .max_by_key(|(idx, node)| (node.taken.unwrap_or(0), *idx))
        .map(|(_, node)| node.name.clone())
}

fn validate_checkpoint_note(text: &str) -> Result<String, String> {
    let trimmed = text.trim();
    if trimmed.chars().count() > 256 || text.chars().any(char::is_control) {
        return Err("Use up to 256 characters on one line for a snapshot description.".into());
    }
    Ok(trimmed.to_owned())
}

fn restore_command(id: MachineId, checkpoint_name: &str) -> String {
    format!("boxcraft-cli snapshot {id} restore \"{checkpoint_name}\" --confirm")
}

fn guest_recovery_step(guest: &str) -> String {
    // Strip "aarch64" so Arm64 labels do not match "arch" (Arch Linux).
    let label = guest.to_lowercase().replace("aarch64", "");
    if label.contains("windows") {
        "Inside Windows, boot Safe Mode or Windows Recovery Environment, inspect installed driver packages with `pnputil /enum-drivers`, and uninstall a faulty driver with `pnputil /delete-driver oemN.inf /uninstall` (or use Device Manager -> Roll Back Driver)."
    } else if ["debian", "ubuntu", "mint"].iter().any(|key| label.contains(key)) {
        "Inside the guest, switch to a virtual or serial console (Ctrl+Alt+F3) or recovery boot entry and remove or downgrade the packages (`sudo apt remove qemu-guest-agent spice-vdagent` or `sudo apt install <package>=<previous-version>`)."
    } else if ["fedora", "rhel", "red hat", "rocky", "alma", "centos"].iter().any(|key| label.contains(key))
        && !label.contains("silverblue")
    {
        "Inside the guest, switch to a virtual or serial console or recovery boot entry and run `sudo dnf history undo last` or `sudo dnf remove qemu-guest-agent spice-vdagent`."
    } else if label.contains("arch") {
        "Inside the guest, switch to a virtual or serial console or recovery boot entry and downgrade from `/var/cache/pacman/pkg/` with `sudo pacman -U ...`, or remove with `sudo pacman -R qemu-guest-agent spice-vdagent`."
    } else if label.contains("alpine") {
        "Inside the guest, switch to a console or recovery boot and remove the package with `apk del qemu-guest-agent spice-vdagent` (or `apk del hvtools` on Hyper-V)."
    } else if label.contains("suse") {
        "Inside the guest, switch to a console or recovery boot and run `sudo zypper remove qemu-guest-agent spice-vdagent`, or roll back a Snapper snapshot if configured."
    } else {
        "If the guest stays reachable via console or recovery boot, remove or downgrade the incompatible guest agent or driver package using the guest OS's package or driver manager."
    }
    .into()
}

fn recovery_steps(
    id: MachineId,
    config: &Definition,
    existing_checkpoint: Option<&str>,
    checkpoint_supported: bool,
    engine: Option<DiskEngine>,
) -> Vec<String> {
    let first = if let Some(checkpoint_name) = existing_checkpoint {
        format!(
            "If a driver or guest-tools upgrade breaks boot, display, or input, power off the guest and restore your pre-change checkpoint: `{}`.",
            restore_command(id, checkpoint_name)
        )
    } else if checkpoint_supported {
        format!(
            "Take a pre-change checkpoint first (`boxcraft-cli guest-tools {id} --checkpoint`). If a driver or guest-tools upgrade then breaks boot, display, or input, power off the guest and restore it with `{}`.",
            restore_command(id, "<checkpoint name>")
        )
    } else if engine == Some(DiskEngine::Qemu) {
        format!(
            "If you took an offline pre-change checkpoint before the upgrade, power off the guest and restore it with `{}`.",
            restore_command(id, "<checkpoint name>")
        )
    } else if engine == Some(DiskEngine::HyperV) {
        "Hyper-V VHDX disks do not use BoxCraft QCOW2 checkpoints. Back up the disk or create a Windows System Restore point inside the guest before changing drivers or guest tools.".into()
    } else if engine == Some(DiskEngine::Apple) {
        "Apple Virtualization framework disks do not use BoxCraft QCOW2 checkpoints. Back up the disk before changing guest packages or drivers.".into()
    } else {
        "Back up the guest disk or create an in-guest recovery point before changing drivers or guest tools.".into()
    };

    let fallback_flag = if config.monitors > 1 { "--display vga --monitors 1" } else { "--display vga" };
    let display = if !matches!(config.display, DisplayAdapter::Vga) {
        format!(
            "If a graphics or VirtIO display driver upgrade produces a black screen, power off and switch temporarily to the basic display adapter (`boxcraft-cli edit {id} {fallback_flag}`) to recover inside the guest."
        )
    } else {
        format!(
            "If a display driver change breaks graphics output, keep the basic display adapter (`boxcraft-cli edit {id} {fallback_flag}`) while removing the incompatible driver."
        )
    };

    vec![first, display, guest_recovery_step(&config.guest)]
}

impl Manager {
    fn driver_checkpoint_mode(&self, id: MachineId) -> Result<CheckpointMode, String> {
        let machine = self.get(id).map_err(|e| e.to_string())?;
        if machine.disk.is_none() {
            return Err("Attach a disk before taking a pre-change checkpoint.".into());
        }
        const QCOW_STORE_HOST: bool = cfg!(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64"),
            target_os = "windows"
        ));
        if !QCOW_STORE_HOST {
            return Err("Pre-change checkpoints require a host with QEMU QCOW2 snapshot support.".into());
        }
        match self.disk_engine(id) {
            Some(DiskEngine::Qemu) => {}
            Some(DiskEngine::HyperV) => {
                return Err(
                    "Pre-change checkpoints are available for QEMU QCOW2 disks only; Hyper-V VHDX disks do not support BoxCraft snapshots. Back up this machine's disk or create a Windows restore point before changing drivers or guest tools."
                        .into(),
                );
            }
            Some(DiskEngine::Apple) => {
                return Err(
                    "Pre-change checkpoints are available for QEMU QCOW2 disks only; Apple Virtualization framework disks do not support BoxCraft snapshots. Back up this machine's disk before changing drivers or guest tools."
                        .into(),
                );
            }
            None => {
                return Err(
                    "This machine's disk folder is missing or unreadable; inspect storage before taking a pre-change checkpoint."
                        .into(),
                );
            }
        }
        self.without_tpm(id, "Pre-change checkpoints")?;
        self.without_encryption(id, "A pre-change checkpoint")?;
        self.not_suspended(id)?;
        self.without_writable_floppy(id)?;
        if self.is_running(id) {
            if !machine.data_disks.is_empty() {
                return Err(
                    "Power off this guest before taking a pre-change checkpoint: running-guest snapshots cover a single disk only."
                        .into(),
                );
            }
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            {
                if machine.disk.as_ref().is_none_or(|d| d.firmware != boxcraft_model::Firmware::Bios) {
                    return Err(
                        "Power off this UEFI guest before taking a pre-change checkpoint so UEFI variables are saved with the disk."
                            .into(),
                    );
                }
                if let Ok(run) = self.instance(id) {
                    if run.guided {
                        return Err(
                            "Pre-change checkpoints are unavailable during guided setup. Wait for it to finish.".into(),
                        );
                    }
                    if run.disposable {
                        return Err(
                            "Pre-change checkpoints are unavailable during a disposable session. Shut the guest down first."
                                .into(),
                        );
                    }
                }
                return Ok(CheckpointMode::RunningSingleDiskBios);
            }
            #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
            {
                return Err(
                    "Power off this guest before taking an offline pre-change checkpoint across all disks, UEFI variables, and hardware settings."
                        .into(),
                );
            }
        }
        Ok(CheckpointMode::Offline)
    }

    fn existing_driver_checkpoint(&self, id: MachineId, engine: Option<DiskEngine>) -> Option<String> {
        if engine != Some(DiskEngine::Qemu) {
            return None;
        }
        self.snapshot_tree(id).ok().and_then(|tree| latest_driver_checkpoint(&tree))
    }

    /// Read-only driver/guest-tools rollback readiness and recovery guidance for one machine.
    /// Never creates snapshots or modifies machine files.
    pub fn driver_rollback_guidance(&self, id: MachineId) -> Result<DriverRollbackGuidance, String> {
        self.driver_rollback_guidance_with_checkpoint(id, None)
    }

    /// Like `driver_rollback_guidance`, but uses `created_checkpoint` when a checkpoint was just
    /// created in the same operation so both the created summary and rollback advice name it.
    pub fn driver_rollback_guidance_with_checkpoint(
        &self,
        id: MachineId,
        created_checkpoint: Option<&str>,
    ) -> Result<DriverRollbackGuidance, String> {
        let machine = self.get(id).map_err(|e| e.to_string())?;
        let engine = self.disk_engine(id);
        let suggested = suggested_checkpoint_name();
        let mode = self.driver_checkpoint_mode(id);
        let (checkpoint_supported, checkpoint_scope, checkpoint_unavailable_reason) = match mode {
            Ok(mode) => (true, Some(mode.scope()), None),
            Err(reason) => (false, None, Some(reason)),
        };
        let existing = match created_checkpoint {
            Some(name) => Some(name.to_owned()),
            None if machine.disk.is_some() => self.existing_driver_checkpoint(id, engine),
            None => None,
        };
        let pre_change_command = checkpoint_supported.then(|| format!("boxcraft-cli guest-tools {id} --checkpoint"));
        let restore = existing.as_deref().map(|name| restore_command(id, name));
        let steps = recovery_steps(id, &machine.config, existing.as_deref(), checkpoint_supported, engine);
        Ok(DriverRollbackGuidance {
            checkpoint_supported,
            checkpoint_scope,
            checkpoint_unavailable_reason,
            suggested_checkpoint_name: suggested,
            pre_change_command,
            restore_command: restore,
            recovery_steps: steps,
            policy_note: DRIVER_CHECKPOINT_POLICY,
        })
    }

    /// Create an explicit pre-change rollback checkpoint before installing or upgrading guest tools
    /// or drivers. Preserves manual checkpoint naming choices and never uses the reserved `Auto`
    /// prefix, so automatic snapshot pruning never deletes or overwrites it.
    pub fn create_driver_checkpoint(
        &mut self,
        id: MachineId,
        name: Option<&str>,
        note: Option<&str>,
    ) -> Result<DriverCheckpoint, String> {
        let custom_note = match note {
            Some(text) => Some(validate_checkpoint_note(text)?),
            None => None,
        };
        let mode = self.driver_checkpoint_mode(id)?;
        if mode == CheckpointMode::RunningSingleDiskBios && custom_note.is_some() {
            return Err(
                "Power off the guest to save a custom description on a pre-change checkpoint, or omit --note.".into()
            );
        }
        let chosen = match name {
            Some(custom) => {
                let trimmed = custom.trim();
                super::autosnap::user_name(trimmed)?;
                boxcraft_io::storage::validate_name(trimmed).map_err(|e| e.to_string())?;
                trimmed.to_owned()
            }
            None => {
                let base = suggested_checkpoint_name();
                let existing = self.snapshots(id)?;
                if !existing.iter().any(|known| known == &base) {
                    base
                } else {
                    (2..=99u8)
                        .map(|n| format!("{base} {n}"))
                        .find(|candidate| !existing.iter().any(|known| known == candidate))
                        .ok_or_else(|| {
                            "A pre-change checkpoint with this timestamp already exists; pass --checkpoint-name NAME."
                                .to_owned()
                        })?
                }
            }
        };
        let description = match custom_note {
            Some(text) if !text.is_empty() => text,
            _ => DEFAULT_DRIVER_CHECKPOINT_NOTE.to_owned(),
        };
        self.snapshot(id, &chosen, SnapshotAction::Create)?;
        let saved_description = if mode == CheckpointMode::Offline {
            self.describe_snapshot(id, &chosen, &description)?;
            Some(description)
        } else {
            None
        };
        Ok(DriverCheckpoint {
            restore_command: restore_command(id, &chosen),
            name: chosen,
            description: saved_description,
            scope: mode.scope(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_windows_on_an_arm_machine_is_given_the_network_driver_steps() {
        use boxcraft_model::{Architecture, Definition, MachineId};
        let config = |guest: &str, architecture| Definition { guest: guest.into(), architecture, ..Default::default() };
        let id = MachineId::nil();
        for (guest, architecture) in
            [("Windows 11", Architecture::X86_64), ("Debian", Architecture::Aarch64), ("", Architecture::Aarch64)]
        {
            assert_eq!(network_driver(id, &config(guest, architecture)), None, "{guest}");
        }
        let steps = network_driver(id, &config("Windows 11", Architecture::Aarch64));
        // A Hyper-V host has no VirtIO adapter to drive.
        assert_eq!(steps.is_none(), cfg!(target_os = "windows"));
        let Some(steps) = steps else { return };
        // The host commands fetch the pinned disc by its catalog ID and attach that same file.
        assert!(steps.host_commands.contains("download virtio-win") && steps.host_commands.contains(&id.to_string()));
        assert!(steps.url.ends_with(steps.host_commands.rsplit('/').next().unwrap()));
        assert!(steps.guest_command.contains("ARM64") && steps.guest_command.contains("pnputil /add-driver"));
    }

    #[test]
    fn labels_map_to_families() {
        for (label, family, command) in [
            ("Ubuntu Server", "Debian and Ubuntu", "apt install"),
            ("Linux Mint", "Debian and Ubuntu", "apt install"),
            ("Fedora", "Fedora and RHEL family", "dnf install"),
            ("Rocky Linux", "Fedora and RHEL family", "dnf install"),
            ("Arch Linux", "Arch Linux", "pacman -S"),
            ("Arch Linux ARM aarch64", "Arch Linux", "pacman -S"),
            ("openSUSE aarch64", "openSUSE", "zypper install"),
            ("Alpine Linux", "Alpine Linux", "apk add"),
            ("openSUSE Tumbleweed", "openSUSE", "zypper install"),
            ("Windows 11", "Windows", "virtio-win-guest-tools.exe"),
        ] {
            let tools = tools_from(FAMILIES, label).unwrap_or_else(|| panic!("{label}"));
            assert_eq!(tools.family, family);
            assert!(tools.commands.contains(command), "{label}");
        }
        // No guessing: unknown, generic and image-based labels get no commands.
        for label in ["Other", "Linux", "Void Linux aarch64", "FreeBSD", "FreeDOS", "Fedora Silverblue", "NixOS", ""] {
            assert_eq!(tools_from(FAMILIES, label), None, "{label}");
            assert_eq!(tools_from(HYPERV_FAMILIES, label), None, "{label}");
        }
        for (_, tools) in FAMILIES.iter().filter(|(_, tools)| !tools.commands.is_empty()) {
            assert!(QEMU_PACKAGES.iter().all(|(name, _)| tools.family == "Windows" || tools.commands.contains(name)));
        }
        // On a Hyper-V host the same labels name Hyper-V's daemon package, and unverified families get nothing.
        for (label, command) in [("Debian 13", "apt install hyperv-daemons"), ("Alpine Linux", "apk add hvtools")] {
            assert!(tools_from(HYPERV_FAMILIES, label).unwrap().commands.contains(command), "{label}");
        }
        for label in ["Ubuntu Server", "Fedora", "Windows 11"] {
            assert_eq!(tools_from(HYPERV_FAMILIES, label), None, "{label}");
        }
        // Windows is pointed at the driver disc, which needs no network in the guest.
        assert!(tools_from(FAMILIES, "Windows 11").unwrap().note.contains("download virtio-win"));
        assert_eq!(
            guest_tools("Debian").is_some_and(|tools| tools.commands.contains("hyperv")),
            cfg!(target_os = "windows")
        );
    }

    #[test]
    fn rollback_guidance_reports_honest_readiness_and_guest_specific_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();

        let no_disk = manager
            .create(Definition {
                name: "WinLab".into(),
                guest: "Windows 11".into(),
                display: DisplayAdapter::Virtio,
                ..Default::default()
            })
            .unwrap();
        let guidance = manager.driver_rollback_guidance(no_disk).unwrap();
        assert!(!guidance.checkpoint_supported);
        assert!(guidance.checkpoint_unavailable_reason.as_deref().unwrap().contains("Attach a disk"));
        assert!(guidance.pre_change_command.is_none());
        assert!(guidance.restore_command.is_none());
        assert!(boxcraft_io::storage::validate_name(&guidance.suggested_checkpoint_name).is_ok());
        assert!(!crate::is_automatic_snapshot(&guidance.suggested_checkpoint_name));
        assert!(crate::autosnap::user_name(&guidance.suggested_checkpoint_name).is_ok());
        assert!(guidance.recovery_steps.iter().any(|s| s.contains("pnputil /delete-driver")));
        assert!(guidance.recovery_steps.iter().any(|s| s.contains("--display vga")));
        assert_eq!(guidance.policy_note, DRIVER_CHECKPOINT_POLICY);

        // Creating a checkpoint without a disk fails cleanly and changes nothing.
        assert!(manager.create_driver_checkpoint(no_disk, None, None).is_err());

        // Control characters or >256 chars in --note are rejected upfront.
        assert!(manager.create_driver_checkpoint(no_disk, None, Some("line1\nline2")).is_err());
        assert!(manager.create_driver_checkpoint(no_disk, None, Some(&"x".repeat(257))).is_err());

        // TPM machines are refused with the TPM reason once a QCOW2 disk exists.
        let tpm_id = manager
            .create(Definition {
                name: "TpmVm".into(),
                guest: "openSUSE aarch64".into(),
                tpm: true,
                ..Default::default()
            })
            .unwrap();
        let tpm_machine = &mut manager.library.machines[1];
        tpm_machine.disk = Some(crate::Disk {
            id: MachineId::new_v4(),
            gib: tpm_machine.config.disk_gib,
            architecture: boxcraft_model::Architecture::X86_64,
            firmware: boxcraft_model::Firmware::Uefi,
        });
        let tpm_dir = manager.disk_dir(tpm_id).unwrap();
        std::fs::create_dir_all(&tpm_dir).unwrap();
        #[cfg(unix)]
        for part in [tpm_dir.parent().unwrap(), &tpm_dir] {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(part, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(tpm_dir.join("spec.json"), b"{}").unwrap();
        std::fs::write(tpm_dir.join("disk.qcow2"), b"placeholder").unwrap();
        let tpm_guidance = manager.driver_rollback_guidance(tpm_id).unwrap();
        assert!(!tpm_guidance.checkpoint_supported);
        // On hosts with QCOW2 support, TPM is the explicit refusal reason.
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64"),
            target_os = "windows"
        ))]
        assert!(
            tpm_guidance.checkpoint_unavailable_reason.as_deref().unwrap().contains("TPM"),
            "{:?}",
            tpm_guidance.checkpoint_unavailable_reason
        );
        // openSUSE aarch64 must get openSUSE recovery guidance, never Arch Linux.
        assert!(tpm_guidance.recovery_steps.iter().any(|s| s.contains("zypper")));
        assert!(!tpm_guidance.recovery_steps.iter().any(|s| s.contains("pacman")));

        // Verify distinct recovery instructions across guest families.
        assert!(guest_recovery_step("Ubuntu 24.04").contains("apt "));
        assert!(guest_recovery_step("Fedora 42").contains("dnf history undo"));
        // An image-based system has no dnf to undo anything with, as `guest_tools` knows.
        assert_eq!(guest_recovery_step("Fedora Silverblue"), guest_recovery_step("Other"));
        assert!(guest_recovery_step("Arch Linux").contains("pacman"));
        assert!(guest_recovery_step("Alpine 3.25").contains("apk del"));
        assert!(guest_recovery_step("Other").contains("recovery boot"));

        // Hyper-V and Apple engines report honest non-QCOW2 guidance.
        let hv_steps = recovery_steps(no_disk, &Definition::default(), None, false, Some(DiskEngine::HyperV));
        assert!(hv_steps[0].contains("Hyper-V VHDX"));
        let apple_steps = recovery_steps(no_disk, &Definition::default(), None, false, Some(DiskEngine::Apple));
        assert!(apple_steps[0].contains("Apple Virtualization"));

        // Supported QEMU machine with no pre-change checkpoint yet must not name a made-up snapshot.
        let no_ckpt_steps = recovery_steps(no_disk, &Definition::default(), None, true, Some(DiskEngine::Qemu));
        assert!(no_ckpt_steps[0].contains("Take a pre-change checkpoint first"));
        assert!(no_ckpt_steps[0].contains("<checkpoint name>"));
        assert!(!no_ckpt_steps[0].contains("Before guest tools "));

        // When a real pre-change checkpoint exists, the first step names that exact checkpoint.
        let with_ckpt_steps = recovery_steps(
            no_disk,
            &Definition::default(),
            Some("Before virtio 0.1.302"),
            true,
            Some(DiskEngine::Qemu),
        );
        assert!(with_ckpt_steps[0].contains("restore \"Before virtio 0.1.302\" --confirm"));
    }

    #[test]
    fn latest_driver_checkpoint_prefers_current_branch_and_ignores_unrelated_or_auto_snapshots() {
        use boxcraft_io::storage::tree::{OnDisk, list};

        let tmp = tempfile::tempdir().unwrap();
        let disk_only = |items: &[(&str, u64)]| -> Vec<OnDisk> {
            items
                .iter()
                .map(|(name, taken)| OnDisk { name: (*name).into(), taken: Some(*taken), memory: false })
                .collect()
        };

        // Only automatic or unrelated manual snapshots -> None.
        let unrelated = list(tmp.path(), &disk_only(&[("Auto 2026-12-25 01.00.00", 100), ("Fresh install", 200)]));
        assert_eq!(latest_driver_checkpoint(&unrelated), None);

        // Matches default-prefixed and default-note custom-named driver checkpoints, picking newest by timestamp.
        std::fs::write(
            tmp.path().join("snapshots.json"),
            serde_json::json!({
                "version": 1,
                "current": "unknown",
                "snapshots": {
                    "Before guest tools 2026-12-25 05.48.56": {
                        "taken": 100,
                        "parent": "root",
                        "description": DEFAULT_DRIVER_CHECKPOINT_NOTE
                    },
                    "Before virtio 0.1.302": {
                        "taken": 200,
                        "parent": { "snapshot": "Before guest tools 2026-12-25 05.48.56" },
                        "description": DEFAULT_DRIVER_CHECKPOINT_NOTE
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let on_disk = disk_only(&[("Before guest tools 2026-12-25 05.48.56", 100), ("Before virtio 0.1.302", 200)]);
        let two = list(tmp.path(), &on_disk);
        assert_eq!(latest_driver_checkpoint(&two).as_deref(), Some("Before virtio 0.1.302"));

        // When current state explicitly descends from an earlier branch's driver checkpoint, prefer it.
        std::fs::write(
            tmp.path().join("snapshots.json"),
            serde_json::json!({
                "version": 1,
                "current": { "snapshot": "Before guest tools 2026-12-25 05.48.56" },
                "snapshots": {
                    "Before guest tools 2026-12-25 05.48.56": {
                        "taken": 100,
                        "parent": "root",
                        "description": DEFAULT_DRIVER_CHECKPOINT_NOTE
                    },
                    "Before virtio 0.1.302": {
                        "taken": 200,
                        "parent": { "snapshot": "Before guest tools 2026-12-25 05.48.56" },
                        "description": DEFAULT_DRIVER_CHECKPOINT_NOTE
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let branched = list(tmp.path(), &on_disk);
        assert_eq!(latest_driver_checkpoint(&branched).as_deref(), Some("Before guest tools 2026-12-25 05.48.56"));
    }
}
