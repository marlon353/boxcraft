//! Hints only. Never use a media label as a path, a command or permission to boot.
use crate::{Definition, Error, Firmware};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug, Serialize)]
pub struct SetupPlan {
    pub config: Definition,
    pub volume: Option<String>,
    pub source: &'static str,
    pub boot: Option<crate::guided::BootModes>,
    pub architecture: Option<&'static str>,
    pub guidance: &'static str,
}

/// Report an installer plan with guided setup hints for CLI and MCP callers. A size match is
/// only a hint; this does not prepare media, create a machine, or change the caller's defaults.
#[must_use]
pub fn installer_plan_report(iso: &Path, plan: SetupPlan) -> Value {
    use crate::{catalog::IMAGES, guided::recipe_for};
    let recipe = (plan.config.guest != "Windows 11").then(|| recipe_for(iso)).flatten();
    let refusal = recipe.and_then(|recipe| recipe.host_refusal());
    let mut result = json!(plan);
    result["guided_recipe"] = json!(recipe.is_some());
    result["guided_here"] = json!(recipe.is_some() && refusal.is_none());
    if let Some(reason) = refusal {
        result["guidance"] = json!(format!("{reason} Use manual install for this image on this computer."));
    } else if recipe.is_some() {
        result["guidance"] = json!(format!(
            "{} Image size matches a guided setup recipe for this computer. Install still checks the full digest before creating a disk.",
            plan.guidance
        ));
    } else if plan.config.guest != "Windows 11"
        && iso.metadata().is_ok_and(|info| IMAGES.iter().any(|image| image.iso_size == info.len()))
    {
        result["guidance"] =
            json!(format!("{} No guided setup recipe matches this image size. Use manual install.", plan.guidance));
    }
    result
}

fn profile(hint: &str) -> Option<(&'static str, u16, u32, u32)> {
    let hint = hint.to_ascii_lowercase().replace([' ', '-', '_'], "");
    if ["android", "blissos", "blissv"].iter().any(|prefix| hint.starts_with(prefix)) {
        return Some(("Android", 2, 4096, 20));
    }
    if hint.contains("ubuntu") && hint.contains("server") {
        return Some(("Ubuntu Server", 2, 4096, 30));
    }
    [
        ("freedos", "FreeDOS", 1, 512, 2),
        ("fd14live", "FreeDOS", 1, 512, 2),
        ("msdos", "MS-DOS", 1, 16, 1),
        ("win11", "Windows 11", 4, 8192, 80),
        ("windows11", "Windows 11", 4, 8192, 80),
        ("tiny11", "Windows 11", 4, 8192, 80),
        ("win10", "Windows 10", 2, 4096, 64),
        ("windows10", "Windows 10", 2, 4096, 64),
        ("windowsserver", "Windows Server", 4, 8192, 80),
        ("ubuntu", "Ubuntu", 2, 4096, 40),
        ("fedora", "Fedora", 2, 4096, 40),
        ("debian", "Debian", 2, 2048, 30),
        ("linuxmint", "Linux Mint", 2, 4096, 40),
        ("opensuse", "openSUSE", 2, 4096, 40),
        ("leap16", "openSUSE", 2, 4096, 40), // the Leap 16 discs are labelled Install-Leap-16.x
        ("archlinux", "Arch Linux", 2, 2048, 30),
        ("alpine", "Alpine Linux", 1, 1024, 8),
        ("freebsd", "FreeBSD", 2, 2048, 30),
        ("openbsd", "OpenBSD", 2, 2048, 30), // labelled OpenBSD/arm64 or OpenBSD/amd64, then the release
        ("rocky", "Rocky Linux", 2, 4096, 40),
        ("almalinux", "AlmaLinux", 2, 4096, 40),
        ("kdelinux", "KDE Linux", 2, 4096, 40),
        ("rhel", "Red Hat Enterprise Linux", 2, 4096, 40),
    ]
    .into_iter()
    .find(|(needle, ..)| hint.contains(needle))
    .map(|(_, os, cpus, memory, disk)| (os, cpus, memory, disk))
}

fn architecture(hint: &str) -> Option<&'static str> {
    let hint = hint.to_ascii_lowercase();
    if hint.contains("arm64") || hint.contains("aarch64") || hint.split('_').any(|part| part == "a64fre") {
        Some("aarch64")
    } else if ["amd64", "x86_64", "x86-64", "x64"].iter().any(|s| hint.contains(s))
        || (["64bit", "64-bit"].iter().any(|s| hint.contains(s))
            && ![
                "i386",
                "i486",
                "i586",
                "i686",
                "32bit",
                "riscv",
                "ppc",
                "powerpc",
                "sparc",
                "mips",
                "s390",
                "loongarch",
            ]
            .iter()
            .any(|other| hint.contains(other)))
    {
        Some("x86_64")
    } else if ["i386", "i486", "i586", "i686", "x86", "32bit"].iter().any(|s| hint.contains(s)) {
        Some("x86")
    } else {
        None
    }
}

pub fn plan_install(path: &Path) -> Result<SetupPlan, Error> {
    plan_install_with(path, &Definition::default())
}

/// As [`plan_install`], starting from the caller's own new machine instead of the model's: its
/// hardware stands in for media that is not recognised, and its other settings are kept as they are.
pub fn plan_install_with(path: &Path, new_machine: &Definition) -> Result<SetupPlan, Error> {
    let volume = boxcraft_io::volume_id(path)?;
    let boot = crate::guided::boot_modes(path);
    let filename = path.file_stem().unwrap_or_default().to_string_lossy();
    let (preset, source) = if let Some(preset) = volume.as_deref().and_then(profile) {
        (Some(preset), "Recognised from its volume label")
    } else if let Some(preset) = profile(&filename) {
        (Some(preset), "Recognised from its file name")
    } else {
        (None, "Not recognised: fill in the details")
    };
    let architecture = if matches!(preset, Some(("Android", ..))) {
        // Android-x86 is also the project name used by 64-bit images. Do not let
        // that generic 32-bit hint in the volume label override an explicit 64-bit filename.
        let label = volume.as_deref().and_then(architecture);
        let file = architecture(&filename);
        match (label, file) {
            (Some("x86"), Some("x86_64"))
                if volume.as_deref().is_some_and(|name| name.eq_ignore_ascii_case("Android-x86")) =>
            {
                file
            }
            _ => label.or(file),
        }
    } else if matches!(preset, Some(("FreeDOS" | "MS-DOS", ..))) {
        Some("x86")
    } else {
        volume.as_deref().and_then(architecture).or_else(|| architecture(&filename))
    };
    let defaults = new_machine.clone();
    let (guest, cpus, memory_mib, disk_gib) =
        preset.unwrap_or(("Other", defaults.cpus, defaults.memory_mib, defaults.disk_gib));
    // On Linux, guided setup installs 64-bit Windows 11: on UEFI with Secure Boot firmware and a TPM when
    // this host has both, which passes Setup's own checks, and otherwise on BIOS with those checks skipped.
    let guided_windows = cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && guest == "Windows 11"
        && !matches!(architecture, Some("aarch64" | "x86"));
    // Enrolled keys when the host ships them: that is what enforces signatures.
    let x64 = crate::Architecture::X86_64;
    let linux_secure = [crate::SecureBoot::Enforcing, crate::SecureBoot::Capable]
        .into_iter()
        .find(|mode| {
            guided_windows && crate::tpm_available().is_ok() && crate::secure_boot_available(*mode, x64).is_ok()
        })
        .unwrap_or_default();
    let mac_arm = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    // Size names a candidate recipe only. Install checks the digest before anything is created.
    let recipe = crate::guided::recipe_for(path).map(|recipe| recipe.arch);
    // On an Apple silicon Mac guided setup installs Windows 11 on Arm through QEMU. Where QEMU can run that
    // machine from a disk and swtpm was found, plan the TPM, so that Setup checks it instead of skipping it.
    let mac_windows = mac_arm && guest == "Windows 11" && architecture == Some("aarch64");
    let arm = Definition {
        guest: guest.into(),
        architecture: crate::Architecture::Aarch64,
        firmware: Firmware::Uefi,
        ..Definition::default()
    };
    let mac_swtpm = mac_windows && crate::swtpm().is_ok();
    let arm_tpm = mac_swtpm && crate::storage::new_disk(&arm, crate::EngineChoice::Qemu).is_ok();
    // With the TPM, also Secure Boot when an Arm Secure Boot build is installed here, enrolled keys first.
    // QEMU's own Arm build has none, so without one Setup is told to skip that check.
    let arm_secure = [crate::SecureBoot::Enforcing, crate::SecureBoot::Capable]
        .into_iter()
        .find(|mode| arm_tpm && crate::secure_boot_available(*mode, crate::Architecture::Aarch64).is_ok())
        .unwrap_or_default();
    let secure_boot = if arm_secure.is_off() { linux_secure } else { arm_secure };
    let guidance = match (guest, architecture) {
        // Measured from 32 MiB to 3 GiB: the LiveCD's warning does not depend on the memory given.
        ("FreeDOS", _) => {
            "Legacy PC with BIOS. Use bootable CD media for this session. Under QEMU the FreeDOS LiveCD warns of limited RAM drive space and packages it could not load at every memory size, so more memory does not help. It still reaches its shell and runs from the CD."
        }
        ("MS-DOS", _) => "Legacy PC with BIOS. Use bootable CD media for this session.",
        ("Android", Some("x86" | "x86_64")) => {
            "Use a bootable PC image with its own installer and QEMU. Install manually to a virtual disk, or try the live session. On an Arm host this needs x86 emulation. Use the image’s software-rendering boot option if needed (for Bliss OS, VM and other options → No HW Acceleration); graphics acceleration and Android guest integration are not assumed."
        }
        ("Android", _) => {
            "Choose the architecture of your bootable PC image. Phone firmware, generic system images and Android SDK emulator images are not bootable PC ISOs. Android on Arm has not been qualified."
        }
        ("Windows 11", Some("x86")) => {
            "This looks like 32-bit x86 media. Windows 11 requires a 64-bit installer, UEFI, Secure Boot and TPM 2.0."
        }
        ("Windows 11", _) if arm_secure == crate::SecureBoot::Enforcing => {
            "Windows 11 requires UEFI, Secure Boot and TPM 2.0. On this Mac these settings add a TPM, served by swtpm, and turn Secure Boot on with the Arm Secure Boot firmware installed here, whose variables file has keys enrolled, so Windows Setup runs its own checks. Guided setup (Create and Install… here, or boxcraft-cli install) can install stock English (United States) Arm64 media on an Arm64 UEFI machine and skips none of Setup's checks, and it adds the VirtIO drivers Windows lacks for this machine's network adapter and graphics."
        }
        ("Windows 11", _) if !arm_secure.is_off() => {
            "Windows 11 requires UEFI, Secure Boot and TPM 2.0. On this Mac these settings add a TPM, served by swtpm, and turn Secure Boot on with the Arm Secure Boot firmware installed here, so Windows Setup runs its own checks. That firmware has no keys enrolled, so it enforces no signatures. Guided setup (Create and Install… here, or boxcraft-cli install) can install stock English (United States) Arm64 media on an Arm64 UEFI machine and skips none of Setup's checks, and it adds the VirtIO drivers Windows lacks for this machine's network adapter and graphics."
        }
        ("Windows 11", _) if secure_boot == crate::SecureBoot::Enforcing => {
            "Windows 11 requires UEFI, Secure Boot and TPM 2.0. This computer has Secure Boot firmware with enrolled keys and swtpm, so these settings use them and Windows Setup runs its own checks."
        }
        ("Windows 11", _) if secure_boot == crate::SecureBoot::Capable => {
            "Windows 11 requires UEFI, Secure Boot and TPM 2.0. This computer has Secure Boot firmware and swtpm, so these settings use them and Windows Setup runs its own checks. The firmware has no keys enrolled, so it enforces no signatures."
        }
        ("Windows 11", _) if guided_windows => {
            "Windows 11 requires UEFI, Secure Boot and TPM 2.0. This computer lacks Secure Boot firmware or swtpm, so these settings use BIOS, where guided setup can install stock English (United States) media and tells Windows Setup to skip those checks."
        }
        // On an Apple silicon Mac, guided setup installs Arm64 media on an Arm64 QEMU disk machine.
        ("Windows 11", _) if arm_tpm => {
            "Windows 11 requires UEFI, Secure Boot and TPM 2.0. On this Mac these settings add a TPM, served by swtpm, and leave Secure Boot off: no Secure Boot firmware for Arm was found here, and QEMU's own Arm build has none. Guided setup (Create and Install… here, or boxcraft-cli install) can install stock English (United States) Arm64 media on an Arm64 UEFI machine, where Windows Setup is told to skip the Secure Boot check and checks the TPM itself, and it adds the VirtIO drivers Windows lacks for this machine's network adapter and graphics. A manual install still meets Setup's Secure Boot check, which this machine cannot pass."
        }
        ("Windows 11", _) if mac_windows && !mac_swtpm => {
            "Windows 11 requires UEFI, Secure Boot and TPM 2.0. On this Mac these settings have no TPM, because swtpm was not found: install it with brew install swtpm, then turn the TPM on. Secure Boot stays off too: these settings turn it on only together with the TPM. With QEMU installed, guided setup (Create and Install… here, or boxcraft-cli install) can install stock English (United States) Arm64 media on an Arm64 UEFI machine, where Windows Setup is told to skip the Secure Boot check, and the TPM check too when the machine has no TPM, and it adds the VirtIO drivers Windows lacks for this machine's network adapter and graphics."
        }
        ("Windows 11", _) if mac_windows => {
            "Windows 11 requires UEFI, Secure Boot and TPM 2.0. On this Mac, with QEMU installed, guided setup (Create and Install… here, or boxcraft-cli install) can install stock English (United States) Arm64 media on an Arm64 UEFI machine. No Secure Boot firmware for Arm was found here, so Windows Setup is told to skip the Secure Boot check, and it checks the TPM itself when the machine has one. It also adds the VirtIO drivers Windows lacks for this machine's network adapter and graphics."
        }
        ("Windows 11", _) if mac_arm => {
            "Plan for UEFI, Secure Boot and TPM 2.0. On this Mac, guided setup installs Windows 11 from Arm64 media only."
        }
        ("Windows 11", Some("aarch64")) if cfg!(all(target_os = "linux", target_arch = "x86_64")) => {
            "Plan for UEFI, Secure Boot and TPM 2.0. On this computer, guided setup installs Windows 11 from 64-bit x86 media only."
        }
        ("Windows 11", _) => {
            "Plan for UEFI, Secure Boot and TPM 2.0. This release cannot install Windows 11 on this computer."
        }
        _ if mac_arm && recipe == Some(crate::Architecture::Aarch64) => {
            "On this Mac, with QEMU and xorriso installed, guided setup (Create and Install… here, or boxcraft-cli install) can install this image unattended on an Arm64 QEMU disk machine with UEFI."
        }
        _ if mac_arm && recipe.is_some() => {
            "On this Mac, guided setup installs Arm64 images. Download the Arm64 image of this system to install it unattended, or install this one by hand."
        }
        (_, Some("aarch64")) => "Arm64 media suggested. Use an Arm64 host with native UEFI support.",
        ("Other", _) => "Unknown installer. Enter a name and check the guest OS and hardware.",
        _ => "Review these suggestions. Saving creates a definition only.",
    };
    let name = if preset.is_some() { guest.to_owned() } else { String::new() };
    let firmware = match (guest, architecture) {
        _ if !secure_boot.is_off() => Firmware::Uefi,
        _ if guided_windows => Firmware::Bios,
        // No disk profile starts 32-bit x86 with UEFI, not even for 32-bit Windows 11 media.
        (_, Some("x86")) => Firmware::Bios,
        ("Android", Some("x86_64")) if boot.is_some_and(|m| m.uefi && !m.bios) => Firmware::Uefi,
        ("Android", Some("x86_64")) => Firmware::Bios,
        ("Windows 11", _) | (_, Some("aarch64")) => Firmware::Uefi,
        _ => Firmware::Auto,
    };
    let config = Definition {
        name,
        guest: guest.into(),
        cpus,
        memory_mib,
        disk_gib,
        firmware,
        display: if guest == "Android" && matches!(architecture, Some("x86" | "x86_64")) {
            crate::DisplayAdapter::Vga
        } else {
            defaults.display
        },
        secure_boot,
        tpm: !secure_boot.is_off() || arm_tpm,
        architecture: architecture.and_then(|a| a.parse().ok()).unwrap_or_default(),
        ..defaults
    };
    Ok(SetupPlan { config, volume, source, architecture, boot, guidance })
}
