//! Opt-in, disposable software emulation using an explicitly chosen QEMU executable.

use crate::LiveSession;
use boxcraft_model::tools::{self, Tool};
use boxcraft_model::{Architecture, CpuModel, Definition, Firmware};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Boot a trusted local x86 BIOS ISO using QEMU TCG and, on Windows, its own console window.
/// This never enables networking, passthrough, writable guest storage or an exposed monitor.
/// Linux and macOS have no QEMU window: `boot_headless` runs the same guest for BoxCraft's own console.
pub fn boot_emulated(config: &Definition, iso: &Path, qemu: &Path) -> Result<LiveSession, String> {
    prepare(config, iso, qemu, false)?
        .spawn()
        .map(|child| LiveSession::local(child, None))
        .map_err(|error| format!("Cannot open the QEMU console ({error})"))
}

/// Whether this host runs the machine only under software emulation: an x86 machine on an Apple silicon Mac.
pub fn emulates(config: &Definition) -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64")) && config.architecture.resolved() != Architecture::Aarch64
}

/// Whether this Mac runs the machine's live ISO with QEMU on Apple's hypervisor instead of
/// Virtualization.framework: an Arm64 machine, once QEMU's Arm system emulator is installed.
pub fn hypervisor_qemu(config: &Definition) -> bool {
    cfg!(all(target_os = "macos", target_arch = "aarch64"))
        && config.architecture.resolved() == Architecture::Aarch64
        && find_qemu_for(config).is_ok()
}

/// The firmware a live boot of this machine gets here, with QEMU's absence as the reason when it is emulated.
pub fn live_compatibility(config: &Definition) -> Result<Firmware, String> {
    if hypervisor_qemu(config) {
        return match config.firmware {
            Firmware::Auto | Firmware::Uefi => Ok(Firmware::Uefi),
            _ => Err("Arm64 guests start with UEFI firmware".into()),
        };
    }
    if !emulates(config) {
        return crate::compatibility(config);
    }
    find_qemu()?;
    match (config.architecture.resolved(), config.firmware) {
        (_, Firmware::Auto | Firmware::Bios) => Ok(Firmware::Bios),
        (Architecture::X86_64, Firmware::Uefi) => {
            boxcraft_model::firmware::pick(boxcraft_model::SecureBoot::Off).map(|_| Firmware::Uefi)
        }
        _ => Err("32-bit guests currently need BIOS".into()),
    }
}

pub const NO_QEMU: &str = if cfg!(target_os = "macos") {
    "Software emulation needs QEMU, which BoxCraft did not find. Install it with `brew install qemu` and try again."
} else {
    "Software emulation needs qemu-system-x86_64, which BoxCraft did not find on PATH. Install QEMU's x86 system emulator."
};

/// The QEMU BoxCraft runs, bundled copy first, then PATH and the Homebrew and MacPorts folders,
/// which an app started from the Finder does not have on its PATH.
pub fn find_qemu() -> Result<PathBuf, String> {
    find_qemu_for(&Definition { architecture: Architecture::X86_64, ..Default::default() })
}

/// The QEMU system emulator for the machine's architecture.
pub fn find_qemu_for(config: &Definition) -> Result<PathBuf, String> {
    let tool =
        if config.architecture.resolved() == Architecture::Aarch64 { Tool::QemuAarch64 } else { Tool::QemuX86_64 };
    // An Arm64 guest on an Apple silicon Mac is not emulated, so the reason does not speak of emulation.
    let missing = if tool == Tool::QemuAarch64 {
        "QEMU's Arm64 system emulator (qemu-system-aarch64) was not found. Install it with `brew install qemu`."
    } else {
        NO_QEMU
    };
    tools::find(tool).map(|found| found.path).ok_or_else(|| missing.into())
}

/// A live ISO under QEMU in BoxCraft's own console, for the desktop: emulated x86, or Arm64 on the hypervisor.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn console(config: &Definition, iso: &Path) -> Result<LiveSession, String> {
    let mut session = crate::console::qemu::launch(prepare(config, iso, &find_qemu_for(config)?, true)?, None)
        .map_err(|error| format!("Cannot start QEMU ({error})"))?;
    session.emulated = emulates(config);
    session.hypervisor = !session.emulated;
    Ok(session)
}

/// Host passthrough is not available to TCG. The default remains QEMU's maximum CPU.
/// The QEMU `-cpu` argument for an emulated x86-64 guest. `host-model` requires native x86-64 virtualization
/// and is refused under software emulation rather than silently falling back to `max`.
pub(crate) fn x86_64_cpu(model: &CpuModel) -> Result<String, String> {
    match model {
        CpuModel::Host => Ok("max".into()),
        CpuModel::Baseline => Ok("Nehalem-v1,+nx".into()),
        CpuModel::HostModel => Err(
            "Copy host CPU configuration (host-model) needs native x86-64 virtualization. Under x86-64 software emulation, choose Emulator maximum, Baseline, or a named CPU model."
                .into(),
        ),
        CpuModel::Named(name) => Ok(name.clone()),
    }
}

/// The checked command. `headless` leaves the display to the caller's private sockets.
pub(crate) fn prepare(config: &Definition, iso: &Path, qemu: &Path, headless: bool) -> Result<Command, String> {
    prepare_with_available(config, iso, qemu, headless, crate::memory().available_mib)
}

fn prepare_with_available(
    config: &Definition,
    iso: &Path,
    qemu: &Path,
    headless: bool,
    available_mib: Option<u64>,
) -> Result<Command, String> {
    prepare_with_available_and_report(config, iso, qemu, headless, available_mib, || crate::cpu::probe_tcg(qemu))
}

fn prepare_with_available_and_report<R: std::borrow::Borrow<crate::cpu::HostCpuReport>>(
    config: &Definition,
    iso: &Path,
    qemu: &Path,
    headless: bool,
    available_mib: Option<u64>,
    get_report: impl FnOnce() -> R,
) -> Result<Command, String> {
    config.validate().map_err(|error| error.to_string())?;
    crate::cpus_fit(config)?;
    crate::memory_exists(config)?;
    if config.display.is_3d() {
        return Err(format!(
            "{} needs QEMU on a Linux host with KVM. Software emulation and QEMU on Apple's hypervisor have no 3D display. Choose VirtIO in Settings → Display.",
            config.display.label()
        ));
    }
    crate::no_secure_boot(config)?;
    let x86_64_cpu = if config.architecture.resolved() == Architecture::X86_64 {
        crate::cpu::check_cpu_model_with_report(config, true, true, get_report)?;
        Some(x86_64_cpu(&config.processor.model)?)
    } else {
        None
    };
    let (machine, cpu) = match (config.architecture.resolved(), config.firmware) {
        (Architecture::X86, Firmware::Auto | Firmware::Bios) => ("pc", "qemu32"),
        (Architecture::X86_64, Firmware::Auto | Firmware::Bios) => ("q35", x86_64_cpu.as_deref().unwrap_or("max")),
        // The firmware files come from the same lookup as KVM guests. Windows has no such lookup yet.
        (Architecture::X86_64, Firmware::Uefi) if cfg!(qemu_host) => ("q35", x86_64_cpu.as_deref().unwrap_or("max")),
        // Not emulation: Apple's hypervisor runs the guest's CPU, QEMU supplies the devices.
        (Architecture::Aarch64, Firmware::Auto | Firmware::Uefi)
            if cfg!(all(target_os = "macos", target_arch = "aarch64")) =>
        {
            ("virt", "host")
        }
        _ => return Err("Software emulation supports x86 BIOS media and x86-64 BIOS or UEFI media".into()),
    };
    if config.cpus > 16 || config.memory_mib > 16 * 1024 {
        return Err("Software emulation supports up to 16 vCPUs and 16 GiB of RAM for live previews".into());
    }
    if machine != "virt" && config.vram_mib.is_some_and(|mib| mib > Definition::MAX_VGA_VRAM_MIB) {
        return Err(format!(
            "Software emulation uses Standard VGA, which supports at most {} MiB of video memory. Lower Video memory or set it to Automatic.",
            Definition::MAX_VGA_VRAM_MIB
        ));
    }
    crate::memory_free(config, available_mib)?;
    // Never accept QEMU's default display here: a headless build may fall back to a VNC listener.
    let display = match std::env::consts::OS {
        _ if headless => "none",
        "windows" => "sdl",
        "linux" | "macos" => {
            return Err(
                "An emulated preview runs in BoxCraft's console, on Linux x86-64 and Apple silicon Macs only".into()
            );
        }
        _ => {
            return Err(
                "QEMU live previews currently support Linux x86-64, Apple silicon Macs and Windows hosts".into()
            );
        }
    };

    let iso = iso.canonicalize().map_err(|error| format!("Cannot locate ISO ({error})"))?;
    if !iso.is_file() || !iso.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("iso")) {
        return Err("Choose a regular .iso file".into());
    }
    let iso = iso.to_str().ok_or("Expected a Unicode image path")?;
    #[cfg(target_os = "windows")]
    let iso = {
        let path = iso.strip_prefix(r"\\?\").unwrap_or(iso);
        if !matches!(path.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\', ..]) {
            return Err("Choose an ISO on a local Windows drive".into());
        }
        path
    };
    let qemu = qemu.canonicalize().map_err(|error| format!("Cannot locate the selected QEMU executable ({error})"))?;
    if !qemu.is_file() {
        return Err("Choose a trusted qemu-system-x86_64 executable".into());
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if machine == "virt" {
        return arm(config, &qemu, iso, display);
    }
    let mut cmd = command(&qemu, config, machine, cpu, display, iso);
    // Read-only code and a temporary overlay over the variables template, as for a KVM live session.
    #[cfg(qemu_host)]
    if config.firmware == Firmware::Uefi {
        let pair = boxcraft_model::firmware::pick(boxcraft_model::SecureBoot::Off)?;
        for (unit, file, mode) in [(0, &pair.code, "readonly=on"), (1, &pair.vars, "snapshot=on")] {
            cmd.arg("-drive").arg(crate::pflash(unit, file, mode)?);
        }
    }
    if headless {
        cmd.args(crate::tablet(machine == "pc"));
    }
    if let Some(sandbox) = crate::sandbox::args(cmd.get_program(), false, false) {
        cmd.args(sandbox);
    }
    Ok(cmd)
}

/// The display device of an Arm64 guest: a plain framebuffer (ramfb) that early kernels can keep, or VirtIO graphics.
#[cfg(any(test, qemu_host))]
pub fn arm_display(config: &Definition) -> &'static str {
    use boxcraft_model::DisplayAdapter;
    match config.display {
        DisplayAdapter::Vga => "ramfb",
        // Windows on Arm brings no VirtIO graphics driver: its boot stops at the firmware logo with
        // one until the driver disc's is added, as guided setup does and then picks VirtIO by name.
        DisplayAdapter::Auto if config.guest.starts_with("Windows") => "ramfb",
        _ => "virtio-gpu-pci",
    }
}

/// QEMU's `-device` argument for an Arm64 2D display, adding `max_hostmem` for VirtIO when a VRAM budget is saved.
#[cfg(any(test, qemu_host))]
pub(crate) fn arm_display_arg(config: &Definition) -> String {
    let base = arm_display(config);
    match (base, config.vram_mib) {
        ("virtio-gpu-pci", Some(mib)) => format!("virtio-gpu-pci,max_hostmem={mib}M"),
        _ => base.to_owned(),
    }
}

/// An Arm64 live ISO on Apple's hypervisor, with the UEFI build that ships with that QEMU. The display
/// setting picks a plain framebuffer (ramfb) that early kernels can keep, or VirtIO graphics. A VirtIO
/// serial controller with no ports is there for the guest's console choice alone.
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
fn arm(config: &Definition, qemu: &Path, iso: &str, display: &str) -> Result<Command, String> {
    let share = qemu.parent().and_then(Path::parent).ok_or("Unexpected QEMU location")?.join("share/qemu");
    let boxcraft_model::firmware::Pair { code, vars, .. } = boxcraft_model::firmware::arm_pair_in(&share)?;
    let adapter = arm_display_arg(config);
    let media = format!("if=none,id=cd,media=cdrom,readonly=on,format=raw,file={}", iso.replace(',', ",,"));
    let flash = |unit: u8, file: &Path, mode: &str| {
        Ok::<_, String>(format!(
            "if=pflash,unit={unit},format=raw,{mode},file={}",
            file.to_str().ok_or("Use UTF-8 paths")?.replace(',', ",,")
        ))
    };
    let mut cmd = Command::new(qemu);
    cmd.args([
        "-no-user-config",
        "-nodefaults",
        "-name",
        "BoxCraft Live",
        "-machine",
        "virt",
        "-accel",
        "hvf",
        "-cpu",
        "host",
        "-display",
        display,
        "-device",
        &adapter,
        // The board's firmware tables name its serial port as the console, and a live session has none: a
        // Linux guest then keeps its boot text off the screen until its desktop starts. Fedora's kernel adds
        // the screen as a console when it finds this controller, which a disk machine has for the guest agent.
        "-device",
        "virtio-serial-pci",
        "-device",
        "qemu-xhci,id=usb",
        "-device",
        "usb-kbd,bus=usb.0",
        "-device",
        "usb-tablet,bus=usb.0",
        "-device",
        "virtio-scsi-pci,id=scsi",
        "-drive",
        &media,
        "-device",
        "scsi-cd,drive=cd,bus=scsi.0",
        "-monitor",
        "none",
        "-serial",
        "none",
        "-nic",
        "none",
    ])
    .arg("-drive")
    .arg(flash(0, &code, "readonly=on")?)
    .arg("-drive")
    .arg(flash(1, &vars, "snapshot=on")?)
    .arg("-smp")
    .arg(config.cpus.to_string())
    .arg("-m")
    .arg(format!("{}M", config.memory_mib))
    .stdin(Stdio::null())
    .stdout(Stdio::null());
    Ok(cmd)
}

fn command(qemu: &Path, config: &Definition, machine: &str, cpu: &str, display: &str, iso: &str) -> Command {
    let mut cmd = Command::new(qemu);
    // One argument is necessary but not sufficient: QEMU splits this option on unescaped commas.
    let media =
        format!("media=cdrom,readonly=on,format=raw,file={}{}", iso.replace(',', ",,"), crate::portal_lock(iso));
    let vga = config.vram_mib.map_or_else(|| "VGA".to_owned(), |mib| format!("VGA,vgamem_mb={mib}"));
    cmd.args([
        "-no-user-config",
        "-nodefaults",
        "-name",
        "BoxCraft Emulated Live",
        "-machine",
        machine,
        "-accel",
        "tcg",
        "-cpu",
        cpu,
        "-display",
        display,
        "-device",
        &vga,
        "-monitor",
        "none",
        "-serial",
        "none",
        "-nic",
        "none",
        "-boot",
        "order=d",
        "-drive",
        &media,
    ])
    .arg("-smp")
    .arg(config.cpus.to_string())
    .arg("-m")
    .arg(format!("{}M", config.memory_mib))
    .stdin(Stdio::null())
    .stdout(Stdio::null());
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_x86_preview_is_raw_read_only_and_has_no_nic_or_monitor() {
        let qemu = Path::new("/trusted/path with spaces/qemu-system-x86_64");
        let cmd = command(qemu, &Definition::default(), "pc", "qemu32", "sdl", "/media/image,readonly=off.iso");
        assert_eq!(cmd.get_program(), qemu);
        let args: Vec<_> = cmd.get_args().collect();
        let value = |flag: &str| args.windows(2).find(|pair| pair[0] == flag).map(|pair| pair[1]);
        assert_eq!(value("-accel").unwrap(), "tcg");
        assert_eq!(value("-machine").unwrap(), "pc");
        assert_eq!(value("-device").unwrap(), "VGA");

        let budgeted = Definition { vram_mib: Some(64), ..Default::default() };
        let budgeted_cmd = command(qemu, &budgeted, "pc", "qemu32", "none", "/media/a.iso");
        let b_args: Vec<_> = budgeted_cmd.get_args().collect();
        assert_eq!(b_args.windows(2).find(|p| p[0] == "-device").unwrap()[1], "VGA,vgamem_mb=64");

        // Software-emulated x86-64 live preview uses Standard VGA and refuses budgets above 256 MiB.
        let home = tempfile::tempdir().unwrap();
        let iso = home.path().join("a.iso");
        std::fs::write(&iso, "").unwrap();
        let oversized = Definition {
            name: "TooBig".into(),
            architecture: Architecture::X86_64,
            display: boxcraft_model::DisplayAdapter::Virtio,
            vram_mib: Some(512),
            ..Default::default()
        };
        let err = prepare_with_available(&oversized, &iso, qemu, true, Some(8192)).unwrap_err();
        assert!(err.contains("256 MiB"), "{err}");
        assert_eq!(value("-cpu").unwrap(), "qemu32");
        assert_eq!(value("-display").unwrap(), "sdl");
        assert_eq!(value("-nic").unwrap(), "none");
        assert_eq!(value("-monitor").unwrap(), "none");
        assert_eq!(args.iter().filter(|arg| **arg == "-drive").count(), 1);
        assert_eq!(value("-drive").unwrap(), "media=cdrom,readonly=on,format=raw,file=/media/image,,readonly=off.iso");
    }

    #[test]
    fn a_headless_preview_asks_qemu_for_no_window_and_linux_and_macos_have_no_other_kind() {
        let home = tempfile::tempdir().unwrap();
        let (iso, qemu) = (home.path().join("a.iso"), home.path().join("qemu"));
        std::fs::write(&iso, "").unwrap();
        std::fs::write(&qemu, "").unwrap();
        let config = Definition { name: "Test".into(), architecture: Architecture::X86, ..Default::default() };
        let cmd = prepare(&config, &iso, &qemu, true).unwrap();
        let args: Vec<_> = cmd.get_args().collect();
        let displays: Vec<_> = args.windows(2).filter(|pair| pair[0] == "-display").map(|pair| pair[1]).collect();
        assert_eq!(displays, ["none"]);
        assert!(args.windows(2).any(|pair| pair[0] == "-accel" && pair[1] == "tcg"));
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(boot_emulated(&config, &iso, &qemu).is_err_and(|e| e.contains("BoxCraft's console")));
        }
    }

    #[test]
    fn x86_64_software_emulation_honors_the_baseline_cpu_model() {
        use crate::cpu::{CpuDefinition, HostCpuReport};
        use boxcraft_model::{CpuModel, Processor};
        let home = tempfile::tempdir().unwrap();
        let (iso, qemu) = (home.path().join("test.iso"), home.path().join("qemu"));
        std::fs::write(&iso, "").unwrap();
        std::fs::write(&qemu, "").unwrap();
        let report = HostCpuReport {
            supported: true,
            accel: Some("tcg".into()),
            models: vec![
                CpuDefinition {
                    name: "Skylake-Client-v4".into(),
                    runnable: true,
                    unavailable_features: vec![],
                    migration_safe: true,
                    deprecated: false,
                    alias_of: None,
                },
                CpuDefinition {
                    name: "phenom".into(),
                    runnable: false,
                    unavailable_features: vec!["3dnow".into()],
                    migration_safe: true,
                    deprecated: false,
                    alias_of: None,
                },
            ],
            ..Default::default()
        };
        let cpu = |architecture, model| {
            let config = Definition {
                name: "Test".into(),
                architecture,
                memory_mib: 512,
                processor: Processor { model, ..Default::default() },
                ..Default::default()
            };
            let cmd = prepare_with_available_and_report(&config, &iso, &qemu, true, None, || &report).unwrap();
            let args: Vec<_> = cmd.get_args().collect();
            args.windows(2).find(|pair| pair[0] == "-cpu").unwrap()[1].to_string_lossy().into_owned()
        };
        assert_eq!(cpu(Architecture::X86_64, CpuModel::Host), "max");
        assert_eq!(cpu(Architecture::X86_64, CpuModel::Baseline), "Nehalem-v1,+nx");
        assert_eq!(cpu(Architecture::X86_64, CpuModel::Named("Skylake-Client-v4".into())), "Skylake-Client-v4");
        assert_eq!(cpu(Architecture::X86, CpuModel::Baseline), "qemu32");
        let unrunnable = Definition {
            name: "Unrunnable".into(),
            architecture: Architecture::X86_64,
            memory_mib: 512,
            processor: Processor { model: CpuModel::Named("phenom".into()), ..Default::default() },
            ..Default::default()
        };
        let err = prepare_with_available_and_report(&unrunnable, &iso, &qemu, true, None, || &report).unwrap_err();
        assert!(err.contains("phenom") && err.contains("3dnow"), "{err}");
        let host_model = Definition {
            name: "HostModel".into(),
            architecture: Architecture::X86_64,
            processor: Processor { model: CpuModel::HostModel, ..Default::default() },
            ..Default::default()
        };
        let err = prepare_with_available_and_report(&host_model, &iso, &qemu, true, None, || &report).unwrap_err();
        assert!(err.contains("host-model") && err.contains("software emulation"), "{err}");
    }

    #[test]
    fn an_arm_guest_runs_on_the_hypervisor_with_the_firmware_beside_its_qemu() {
        let root = tempfile::tempdir().unwrap();
        let qemu = root.path().join("bin/qemu-system-aarch64");
        let config = Definition { architecture: Architecture::Aarch64, ..Default::default() };
        std::fs::create_dir_all(root.path().join("share/qemu")).unwrap();
        assert!(arm(&config, &qemu, "/m/a,b.iso", "none").unwrap_err().contains("edk2-aarch64-code.fd"));
        for file in ["edk2-aarch64-code.fd", "edk2-arm-vars.fd"] {
            std::fs::write(root.path().join("share/qemu").join(file), "").unwrap();
        }
        let cmd = arm(&config, &qemu, "/m/a,b.iso", "none").unwrap();
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        let value = |flag: &str| args.windows(2).filter(|pair| pair[0] == flag).map(|pair| pair[1]).collect::<Vec<_>>();
        assert_eq!(value("-accel"), ["hvf"]);
        assert_eq!(value("-display"), ["none"]);
        assert_eq!(value("-nic"), ["none"]);
        assert!(value("-device").contains(&"virtio-gpu-pci"));
        assert!(value("-drive").contains(&"if=none,id=cd,media=cdrom,readonly=on,format=raw,file=/m/a,,b.iso"));
        assert!(value("-drive").iter().any(|d| d.starts_with("if=pflash,unit=0,format=raw,readonly=on,")));
        assert!(value("-drive").iter().any(|d| d.starts_with("if=pflash,unit=1,format=raw,snapshot=on,")));
        let plain = Definition { display: boxcraft_model::DisplayAdapter::Vga, ..config };
        let cmd = arm(&plain, &qemu, "/m/a.iso", "none").unwrap();
        assert!(cmd.get_args().any(|arg| arg == "ramfb"));
        // Either display comes with the controller a disk machine has, so a guest draws its boot text in both.
        assert!(value("-device").contains(&"virtio-serial-pci"));
        assert!(cmd.get_args().any(|arg| arg == "virtio-serial-pci"));
    }

    #[test]
    fn only_an_arm_mac_emulates_x86_machines() {
        let x86 = Definition { architecture: Architecture::X86, ..Default::default() };
        let arm = Definition { architecture: Architecture::Aarch64, ..Default::default() };
        assert_eq!(emulates(&x86), cfg!(all(target_os = "macos", target_arch = "aarch64")));
        assert!(!emulates(&arm));
    }

    #[test]
    fn arm_and_uefi_are_rejected_before_touching_media_or_running_qemu() {
        let missing = Path::new("missing");
        // Arm64 runs on a Mac's hypervisor with UEFI only, and nowhere else.
        let mut config = Definition {
            name: "Test".into(),
            architecture: Architecture::Aarch64,
            firmware: Firmware::Bios,
            ..Default::default()
        };
        assert!(matches!(boot_emulated(&config, missing, missing), Err(error) if error.contains("BIOS media")));
        config.architecture = Architecture::X86;
        config.firmware = Firmware::Uefi;
        assert!(matches!(boot_emulated(&config, missing, missing), Err(error) if error.contains("BIOS media")));
    }

    #[test]
    fn software_emulation_checks_free_host_memory_unless_overcommit_is_allowed() {
        let home = tempfile::tempdir().unwrap();
        let (iso, qemu) = (home.path().join("a.iso"), home.path().join("qemu"));
        std::fs::write(&iso, "").unwrap();
        std::fs::write(&qemu, "").unwrap();
        let mut config =
            Definition { name: "Test".into(), architecture: Architecture::X86, memory_mib: 512, ..Default::default() };
        let refused = prepare_with_available(&config, &iso, &qemu, true, Some(256)).unwrap_err();
        assert!(refused.contains("512 MiB") && refused.contains("256 MiB available"), "{refused}");
        assert!(prepare_with_available(&config, &iso, &qemu, true, Some(512)).is_ok());
        config.overcommit = true;
        assert!(prepare_with_available(&config, &iso, &qemu, true, Some(256)).is_ok());
    }
}
