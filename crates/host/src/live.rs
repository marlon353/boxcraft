//! Temporary ISO sessions. Linux guests have no window of their own: BoxCraft draws them.
use std::path::Path;
use std::process::{Child, ExitStatus};

use super::Passthrough;
use boxcraft_model::{Architecture, Definition, Firmware};

pub struct LiveSession {
    pub(crate) process: Process,
    pub(crate) console: Option<super::Console>,
    /// A writable Apple or Hyper-V disk, and whether it has NAT. The session still ends with its console.
    pub(crate) disk: Option<bool>,
    /// A QEMU child under software emulation, drawn in the desktop's console.
    pub(crate) emulated: bool,
    /// A QEMU child on the host's hypervisor where BoxCraft would otherwise use a native provider.
    pub(crate) hypervisor: bool,
    /// Something about this start the guest cannot report itself, such as NAT that will not answer DNS.
    pub(crate) notice: Option<&'static str>,
    /// Non-fatal warnings from start (for example a saved USB device that was disconnected or held by another guest).
    pub(crate) warnings: Vec<String>,
    /// The exclusive lease on a managed Hyper-V disk, held for as long as this session.
    #[cfg(target_os = "windows")]
    pub(crate) _disk_lock: Option<std::fs::File>,
    /// The VHDX of a Hyper-V disk guest in the desktop's console. Its VM outlives the console when the
    /// session is let go (see [`LiveSession::release_console`]).
    #[cfg(target_os = "windows")]
    pub(crate) hyperv_disk: Option<String>,
}

pub(crate) enum Process {
    Local(Child),
    #[cfg(qemu_host)]
    Managed(super::managed::Instance),
    /// A Hyper-V disk guest BoxCraft left running in the Hyper-V service, reached through WMI.
    #[cfg(target_os = "windows")]
    HyperV(Background),
}

/// A Hyper-V disk guest that runs without the management script.
#[cfg(target_os = "windows")]
pub(crate) struct Background {
    disk: std::path::PathBuf,
    /// Set by the console once the guest is off and its VM removed.
    ended: std::sync::Arc<std::sync::atomic::AtomicBool>,
    checked: Option<std::time::Instant>,
}

#[cfg(target_os = "windows")]
impl Background {
    fn status() -> ExitStatus {
        std::os::windows::process::ExitStatusExt::from_raw(0)
    }
    /// The console notices the end itself. Without one, Hyper-V is asked every two seconds.
    fn try_wait(&mut self, console: bool) -> Option<ExitStatus> {
        use std::sync::atomic::Ordering;
        if self.ended.load(Ordering::SeqCst) {
            return Some(Self::status());
        }
        if console || self.checked.is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(2)) {
            return None;
        }
        self.checked = Some(std::time::Instant::now());
        match crate::hyperv_vm::query(&self.disk) {
            Ok(state) if !state.holds_disk() => {
                let _ = crate::hyperv_vm::remove(&self.disk);
                self.ended.store(true, Ordering::SeqCst);
                Some(Self::status())
            }
            _ => None,
        }
    }
}

/// Leave the script's VM running in Hyper-V: mark the disk, wait until the VM runs, then end the script
/// before its cleanup removes the VM. False, with the script left to clean up, when that cannot be done.
#[cfg(target_os = "windows")]
fn leave(child: &mut Child, disk: &Path) -> bool {
    use crate::hyperv_vm::{State, marker, query};
    if std::fs::write(marker(disk), b"").is_err() {
        return false;
    }
    // The script may still be making the VM, or attaching media before it starts it.
    for _ in 0..120 {
        if matches!(query(disk), Ok(State::Running | State::Paused)) {
            break;
        }
        if !matches!(child.try_wait(), Ok(None)) {
            let _ = std::fs::remove_file(marker(disk));
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    // A VM still being made when this ends is found powered off, and removed, at the next look.
    let _ = child.kill();
    let _ = child.wait();
    true
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        match &mut self.process {
            Process::Local(child) if self.console.is_some() => {
                if !matches!(child.try_wait(), Ok(None)) {
                    return;
                }
                // A Hyper-V disk guest runs on in the Hyper-V service, as a QEMU disk guest runs on without
                // its window. Any other Hyper-V guest ends with its console: closing the console's input
                // lets the script power off and remove the VM it created.
                #[cfg(target_os = "windows")]
                {
                    if let Some(disk) = self.hyperv_disk.take()
                        && leave(child, Path::new(&disk))
                    {
                        return;
                    }
                    self.console = None;
                }
                // The Apple helper does the same and removes its temporary files, within seconds.
                #[cfg(target_os = "macos")]
                if !self.emulated && !self.hypervisor {
                    self.console = None;
                    for _ in 0..60 {
                        if !matches!(child.try_wait(), Ok(None)) {
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            _ => {}
        }
    }
}

impl LiveSession {
    pub(crate) fn local(child: Child, console: Option<super::Console>) -> Self {
        Self {
            process: Process::Local(child),
            console,
            disk: None,
            emulated: false,
            hypervisor: false,
            notice: None,
            warnings: Vec::new(),
            #[cfg(target_os = "windows")]
            _disk_lock: None,
            #[cfg(target_os = "windows")]
            hyperv_disk: None,
        }
    }
    /// Something about this start that the user should act on while the guest runs.
    pub fn notice(&self) -> Option<&'static str> {
        self.notice
    }
    /// Non-fatal warnings recorded while starting this session (for example skipped saved USB devices).
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
    /// Changes outlive the session on a virtual disk.
    pub fn has_disk(&self) -> bool {
        (self.persistent() && !self.live()) || self.disk.is_some()
    }
    /// The guest has a NAT adapter, whether or not its cable can be toggled from the console.
    pub fn online(&self) -> bool {
        self.has_network() || self.disk == Some(true)
    }
    /// The guest outlives this session: a QEMU session, or a Hyper-V disk guest.
    pub fn persistent(&self) -> bool {
        #[cfg(target_os = "windows")]
        if self.hyperv_disk.is_some() {
            return true;
        }
        !matches!(self.process, Process::Local(_))
    }
    /// A live ISO session with no disk, also when another client started it and this one reconnected.
    fn live(&self) -> bool {
        match &self.process {
            Process::Local(_) => false,
            #[cfg(target_os = "windows")]
            Process::HyperV(_) => false,
            #[cfg(qemu_host)]
            Process::Managed(runtime) => runtime.live,
        }
    }
    /// A disposable QEMU disk session whose disk, UEFI and TPM writes are discarded when it stops.
    pub fn disposable(&self) -> bool {
        match &self.process {
            Process::Local(_) => false,
            #[cfg(target_os = "windows")]
            Process::HyperV(_) => false,
            #[cfg(qemu_host)]
            Process::Managed(runtime) => runtime.disposable,
        }
    }
    /// Software CPU emulation instead of the host's hypervisor.
    pub fn emulated(&self) -> bool {
        match &self.process {
            Process::Local(_) => self.emulated,
            #[cfg(target_os = "windows")]
            Process::HyperV(_) => false,
            #[cfg(qemu_host)]
            Process::Managed(runtime) => runtime.emulated,
        }
    }
    /// QEMU on Apple's hypervisor, in place of Virtualization.framework.
    pub fn hypervisor_qemu(&self) -> bool {
        self.hypervisor
    }
    pub fn installing(&self) -> bool {
        match &self.process {
            Process::Local(_) => false,
            #[cfg(target_os = "windows")]
            Process::HyperV(_) => false,
            #[cfg(qemu_host)]
            Process::Managed(runtime) => runtime.guided,
        }
    }
    /// The guest has a floppy drive whose disk can be changed while it runs.
    pub fn has_floppy(&self) -> bool {
        match &self.process {
            Process::Local(_) => false,
            #[cfg(target_os = "windows")]
            Process::HyperV(_) => false,
            #[cfg(qemu_host)]
            Process::Managed(r) => r.floppy && !r.guided,
        }
    }
    pub fn has_network(&self) -> bool {
        match &self.process {
            // The Hyper-V console can pull the cable of its NAT adapter. The Apple helper cannot.
            Process::Local(_) => cfg!(target_os = "windows") && self.disk == Some(true) && self.console.is_some(),
            #[cfg(target_os = "windows")]
            Process::HyperV(_) => self.disk == Some(true) && self.console.is_some(),
            #[cfg(qemu_host)]
            Process::Managed(r) => r.network,
        }
    }
    /// The guest has a memory balloon whose target can be set while it runs.
    pub fn has_balloon(&self) -> bool {
        match &self.process {
            Process::Local(_) => false,
            #[cfg(target_os = "windows")]
            Process::HyperV(_) => false,
            #[cfg(qemu_host)]
            Process::Managed(r) => r.balloon,
        }
    }
    /// Clipboard directions this session was started with. Off without an embedded disk guest.
    pub fn clipboard(&self) -> boxcraft_model::Clipboard {
        match &self.process {
            Process::Local(_) => Default::default(),
            #[cfg(target_os = "windows")]
            Process::HyperV(_) => Default::default(),
            #[cfg(qemu_host)]
            Process::Managed(r) => r.clipboard,
        }
    }
    pub fn can_eject(&self) -> bool {
        match &self.process {
            Process::Local(_) => false,
            #[cfg(target_os = "windows")]
            Process::HyperV(_) => false,
            #[cfg(qemu_host)]
            Process::Managed(r) => r.optical && !r.guided,
        }
    }
    pub fn console(&self) -> Option<&super::Console> {
        self.console.as_ref()
    }
    /// Give up the console of a guest that runs on without it: a QEMU guest, so another client can take it,
    /// or a Hyper-V disk guest, which then runs on in the Hyper-V service and is reached through WMI.
    pub fn release_console(&mut self) {
        #[cfg(target_os = "windows")]
        if let Some(disk) = self.hyperv_disk.take() {
            if let Process::Local(child) = &mut self.process
                && matches!(child.try_wait(), Ok(None))
                && leave(child, Path::new(&disk))
            {
                self.process =
                    Process::HyperV(Background { disk: disk.into(), ended: Default::default(), checked: None });
                self._disk_lock = None;
            }
            self.console = None;
            return;
        }
        if self.persistent() {
            self.console = None;
        }
    }
    pub fn force_stop(&mut self) -> std::io::Result<()> {
        match &mut self.process {
            Process::Local(child) => {
                #[cfg(target_os = "windows")]
                if let Some(console) = &self.console {
                    return console.send(super::Control::PowerOff).map_err(std::io::Error::other);
                }
                child.kill()
            }
            #[cfg(target_os = "windows")]
            Process::HyperV(background) => {
                if let Some(console) = &self.console {
                    return console.send(super::Control::PowerOff).map_err(std::io::Error::other);
                }
                crate::hyperv_vm::control(&background.disk, super::Control::PowerOff).map_err(std::io::Error::other)
            }
            #[cfg(qemu_host)]
            Process::Managed(runtime) => runtime.quit(),
        }
    }
    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match &mut self.process {
            Process::Local(child) => child.try_wait(),
            #[cfg(target_os = "windows")]
            Process::HyperV(background) => Ok(background.try_wait(self.console.is_some())),
            #[cfg(qemu_host)]
            Process::Managed(runtime) => runtime.try_wait(),
        }
    }
    pub fn wait(mut self) -> std::io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

/// The NAT adapter's address: a locally administered prefix and the last three bytes of the machine ID.
#[cfg(any(test, target_os = "windows", qemu_host))]
pub(crate) fn mac(id: boxcraft_model::MachineId) -> String {
    let b = id.as_bytes();
    format!("52:54:00:{:02x}:{:02x}:{:02x}", b[13], b[14], b[15])
}

#[test]
fn nat_adapter_address_is_stable_per_machine_and_the_hyperv_script_leaves_the_host_network_alone() {
    let id: boxcraft_model::MachineId = "0190a5c1-7a3e-7d2b-9c41-5e8f00a1b2c3".parse().unwrap();
    assert_eq!(mac(id), "52:54:00:a1:b2:c3");
    // The script may attach to the Default Switch. It must not make or change switches, NAT or firewall rules.
    let script = include_str!("../native/hyper-v.ps1").to_ascii_lowercase();
    assert!(script.contains("c08cb7b8-9b3c-408e-8e30-5e16a3aeb444"));
    // Stop-VM -Force cuts the power of a guest without the shutdown service, so only the cleanup may call it.
    assert_eq!(script.matches("stop-vm").count(), script.matches("-turnoff").count());
    // The emulated adapter is only for a BIOS machine that asks for it.
    assert!(script.contains("-islegacy ($legacy -and $env:boxcraft_nic -eq 'legacy')"));
    for verb in ["new-", "set-", "remove-", "add-", "enable-", "disable-", "rename-"] {
        for noun in ["vmswitch", "netnat", "netfirewall", "netipaddress", "netadapter ", "netipinterface", "netroute"] {
            assert!(!script.contains(&format!("{verb}{noun}")), "{verb}{noun}");
        }
    }
}

/// The resolved firmware for a supported, temporary live session.
pub fn compatibility(config: &Definition) -> Result<Firmware, String> {
    let arch = config.architecture.resolved();
    let firmware = match (arch, config.firmware) {
        (Architecture::X86, Firmware::Uefi) => return Err("32-bit guests currently need BIOS".into()),
        (Architecture::X86, Firmware::Auto) => Firmware::Bios,
        (_, Firmware::Auto) if cfg!(target_os = "linux") => Firmware::Bios,
        (_, Firmware::Auto) => Firmware::Uefi,
        (_, f) => f,
    };
    if cfg!(target_os = "macos") {
        if arch != Architecture::Native.resolved() || firmware != Firmware::Uefi {
            return Err("Apple virtualization requires native-architecture UEFI media".into());
        }
    } else if cfg!(all(any(target_os = "linux", target_os = "windows"), target_arch = "x86_64")) {
        if arch == Architecture::Aarch64 {
            return Err("This provider requires x86 media".into());
        }
    } else {
        return Err("No live boot provider for this host".into());
    }
    Ok(firmware)
}

pub fn boot_with_devices(config: &Definition, iso: &Path, devices: &Passthrough) -> Result<LiveSession, String> {
    boot(config, iso, devices, false)
}
pub fn boot_desktop(config: &Definition, iso: &Path, devices: &Passthrough) -> Result<LiveSession, String> {
    boot(config, iso, devices, true)
}
fn boot(config: &Definition, iso: &Path, devices: &Passthrough, embedded: bool) -> Result<LiveSession, String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if embedded && (super::emulates(config) || super::hypervisor_qemu(config)) {
        if !devices.is_empty() {
            return Err("Software emulation has no device passthrough".into());
        }
        return super::emulation::console(config, iso);
    }
    let (iso, firmware) = checked(config, iso, devices)?;
    launch(config, &iso, firmware, devices, embedded)
}
fn checked(config: &Definition, iso: &Path, devices: &Passthrough) -> Result<(std::path::PathBuf, Firmware), String> {
    checked_with_available(config, iso, devices, crate::memory().available_mib)
}

fn checked_with_available(
    config: &Definition,
    iso: &Path,
    devices: &Passthrough,
    available_mib: Option<u64>,
) -> Result<(std::path::PathBuf, Firmware), String> {
    config.validate().map_err(|e| e.to_string())?;
    crate::cpus_fit(config)?;
    crate::memory_exists(config)?;
    crate::no_secure_boot(config)?;
    let firmware = compatibility(config)?;
    crate::memory_free(config, available_mib)?;
    let iso = iso.canonicalize().map_err(|e| format!("Cannot locate ISO ({e})"))?;
    if !iso.is_file() || !iso.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("iso")) {
        return Err("Choose a regular .iso file".into());
    }
    if !devices.is_empty() {
        devices.validate(&super::devices())?
    }
    Ok((iso, firmware))
}

/// A live boot for a client with no window. QEMU runs headless as a child of this process and
#[cfg(target_os = "linux")]
fn live_fs_policy(
    program: &std::ffi::OsStr,
    session_dir: Option<&Path>,
    iso: &Path,
    config: &Definition,
    firmware: Firmware,
    devices: &Passthrough,
) -> Option<crate::sandbox::FsPolicy> {
    if !devices.is_empty() || config.display.is_3d() {
        return None;
    }
    let iso_path = iso.canonicalize().unwrap_or_else(|_| iso.to_path_buf());
    let efi = (firmware == Firmware::Uefi)
        .then(|| boxcraft_model::firmware::pick(boxcraft_model::SecureBoot::Off).ok())
        .flatten();
    Some(crate::sandbox::FsPolicy::for_live(
        Path::new(program),
        session_dir,
        &iso_path,
        efi.as_ref().map(|pair| (pair.code.as_path(), pair.vars.as_path())),
    ))
}

/// keeps a disk guest's private display and control sockets in `dir`, so capture, named keys,
/// power requests and the desktop console all reach it. `emulator` selects software emulation.
#[cfg(qemu_host)]
pub fn boot_headless(
    config: &Definition,
    iso: &Path,
    devices: &Passthrough,
    emulator: Option<&Path>,
    id: boxcraft_model::MachineId,
    dir: &Path,
) -> Result<LiveSession, String> {
    let cmd = match emulator {
        Some(_) if !devices.is_empty() => return Err("Software emulation has no device passthrough".into()),
        Some(qemu) => super::emulation::prepare(config, iso, qemu, true)?,
        #[cfg(target_os = "macos")]
        None => return Err("On a Mac only QEMU runs headless. Apple guests use their own helper.".into()),
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        None => {
            let (iso, firmware) = checked(config, iso, devices)?;
            prepare(config, &iso, firmware, devices)?
        }
    };
    #[cfg(target_os = "linux")]
    let fs_policy = live_fs_policy(cmd.get_program(), Some(dir), iso, config, config.firmware, devices);
    #[cfg(not(target_os = "linux"))]
    let fs_policy: Option<crate::sandbox::FsPolicy> = None;
    // An Arm64 guest under QEMU on a Mac runs on the hypervisor and is not emulated.
    let emulated = emulator.is_some() && config.architecture.resolved() != Architecture::Aarch64;
    let mut session = super::managed::headless(cmd, dir, id, emulated, fs_policy.as_ref())?;
    session.hypervisor = emulator.is_some() && !emulated;
    Ok(session)
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn launch(
    config: &Definition,
    iso: &Path,
    firmware: Firmware,
    _devices: &Passthrough,
    embedded: bool,
) -> Result<LiveSession, String> {
    use std::process::Stdio;
    // QEMU with the Windows Hypervisor Platform comes first. Hyper-V runs the guest when it cannot.
    // Windows on Arm has no QEMU path yet, so `compatibility` refuses its live boots before this point.
    #[cfg(all(target_os = "windows", qemu_host))]
    if embedded && super::windows::ready().is_ok() {
        return super::console::qemu::launch(prepare(config, iso, firmware, _devices)?, None)
            .map_err(|e| format!("Cannot start QEMU ({e})"));
    }
    let path = iso.to_str().ok_or("Expected a Unicode image path")?;
    #[cfg(target_os = "windows")]
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    #[cfg(target_os = "windows")]
    if !matches!(path.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\', ..]) {
        return Err("Choose a local drive for Hyper-V media".into());
    }
    let mut command = super::platform::command(if embedded { "console" } else { "live" })?;
    #[cfg(target_os = "macos")]
    command.arg(&config.name);
    command
        .env("BOXCRAFT_FIRMWARE", firmware.label())
        .env("BOXCRAFT_ISO", path)
        .env_remove("BOXCRAFT_DISK")
        .env("BOXCRAFT_CPUS", config.cpus.to_string())
        .env("BOXCRAFT_MIB", config.memory_mib.to_string());
    #[cfg(target_os = "windows")]
    if embedded {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Cannot start the Hyper-V console ({e})"))?;
        let console = super::hyperv::attach(&mut child)?;
        return Ok(LiveSession::local(child, Some(console)));
    }
    #[cfg(target_os = "macos")]
    if embedded {
        command.stdin(Stdio::null());
        return super::vz::spawn(command);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .map(|child| LiveSession::local(child, None))
        .map_err(|e| format!("Cannot open the native VM console ({e})"))
}

/// Boot a managed VHDX in a temporary Hyper-V VM. The session keeps the lock that marks the
/// disk as in use: Windows does not pass a file lock on to the script's process.
#[cfg(target_os = "windows")]
pub fn boot_hyperv_disk(
    id: boxcraft_model::MachineId,
    config: &Definition,
    iso: Option<&Path>,
    image: &Path,
    lock: std::fs::File,
    embedded: bool,
) -> Result<LiveSession, String> {
    use std::process::Stdio;
    config.validate().map_err(|e| e.to_string())?;
    crate::cpus_fit(config)?;
    crate::memory_exists(config)?;
    let firmware = compatibility(config)?;
    crate::memory_free(config, crate::memory().available_mib)?;
    // Hyper-V gives a UEFI disk guest the saved TPM and Secure Boot. Anything it cannot do is refused here.
    let security = crate::hyperv_security::plan(config, firmware)?;
    let local = |path: &Path| {
        let path = path.to_str().ok_or("Expected a Unicode image path")?;
        let path = path.strip_prefix(r"\\?\").unwrap_or(path);
        if !matches!(path.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\', ..]) {
            return Err("Choose a local drive for Hyper-V disks and media".to_owned());
        }
        Ok(path.to_owned())
    };
    // A bridged adapter is added by BoxCraft itself through WMI, on the External switch the machine names.
    let (nat, switch) = match config.network {
        boxcraft_model::Network::Disconnected => (false, None),
        boxcraft_model::Network::Nat => (true, None),
        boxcraft_model::Network::Bridged => (false, Some(crate::bridge::hyperv::start(&config.bridge)?)),
        _ => return Err("Hyper-V disks support disconnected, NAT or bridged networking".into()),
    };
    let legacy_nic = config.architecture.resolved() == Architecture::X86;
    let gpu = config.gpu_partition;
    if gpu {
        if let Some(reason) = crate::gpu_partition::refusal(&config.guest, firmware) {
            return Err(reason);
        }
        let report = crate::gpu_partition::host_report();
        if report.gpus.is_empty() {
            return Err(report.blocked.unwrap_or_else(|| "Hyper-V lists no GPU it can partition.".into()));
        }
    }
    // The script announces the VM it defined and waits, so BoxCraft can change it through WMI while it is off:
    // the TPM and Secure Boot, a GPU partition and a bridged adapter are all set there.
    let prepare = gpu || security.wanted() || switch.is_some();
    let disk = local(image)?;
    // After a guest was left running: a VM left powered off is removed first, and one that still runs keeps
    // the disk. Without the marker nothing is asked, so a start that never used this is as before.
    if crate::hyperv_vm::marker(Path::new(&disk)).exists() {
        crate::hyperv_vm::prepare(Path::new(&disk))?;
        let _ = std::fs::remove_file(crate::hyperv_vm::marker(Path::new(&disk)));
    }
    let mut command = super::platform::command(if embedded { "console" } else { "live" })?;
    command
        .env("BOXCRAFT_HANDOFF", if prepare { "1" } else { "0" })
        .env("BOXCRAFT_FIRMWARE", firmware.label())
        .env("BOXCRAFT_NAT", if nat { "1" } else { "0" })
        .env("BOXCRAFT_MAC", mac(id).replace(':', ""))
        // Systems old enough for the 32-bit profile rarely have a driver for Hyper-V's own adapter.
        .env("BOXCRAFT_NIC", if legacy_nic { "legacy" } else { "synthetic" })
        .env("BOXCRAFT_DISK", &disk)
        .env("BOXCRAFT_GIB", config.disk_gib.to_string())
        .env("BOXCRAFT_CPUS", config.cpus.to_string())
        .env("BOXCRAFT_MIB", config.memory_mib.to_string())
        .env_remove("BOXCRAFT_ISO");
    if let Some(iso) = iso {
        let iso = iso.canonicalize().map_err(|e| format!("Cannot locate ISO ({e})"))?;
        if !iso.is_file() || !iso.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("iso")) {
            return Err("Choose a regular .iso file".into());
        }
        command.env("BOXCRAFT_ISO", local(&iso)?);
    }
    if embedded {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Cannot start the Hyper-V console ({e})"))?;
        if prepare {
            prepare_vm(&mut child, gpu, security, switch.as_deref().map(|switch| (switch, mac(id), legacy_nic)))?;
        }
        let console = super::hyperv::attach(&mut child)?;
        return Ok(LiveSession {
            process: Process::Local(child),
            console: Some(console),
            disk: Some(nat),
            emulated: false,
            hypervisor: false,
            notice: None,
            warnings: Vec::new(),
            _disk_lock: Some(lock),
            hyperv_disk: Some(disk),
        });
    }
    let piped = || if prepare { Stdio::piped() } else { Stdio::null() };
    let mut child =
        command.stdin(piped()).stdout(piped()).spawn().map_err(|e| format!("Cannot open the Hyper-V console ({e})"))?;
    if prepare {
        prepare_vm(&mut child, gpu, security, switch.as_deref().map(|switch| (switch, mac(id), legacy_nic)))?;
        // The script reads nothing more and writes nothing more there. Its input closes with this handle.
        drop(child.stdin.take());
        if let Some(mut rest) = child.stdout.take() {
            std::thread::spawn(move || std::io::copy(&mut rest, &mut std::io::sink()));
        }
    }
    Ok(LiveSession {
        process: Process::Local(child),
        console: None,
        disk: Some(nat),
        emulated: false,
        hypervisor: false,
        notice: None,
        warnings: Vec::new(),
        _disk_lock: Some(lock),
        hyperv_disk: None,
    })
}

/// Open the console of a Hyper-V disk guest BoxCraft left running. Closing it again leaves the guest running.
#[cfg(target_os = "windows")]
pub fn reconnect_hyperv(image: &Path, nat: bool) -> Result<LiveSession, String> {
    let ended = std::sync::Arc::<std::sync::atomic::AtomicBool>::default();
    let console = crate::hyperv_vm::attach(image, std::sync::Arc::clone(&ended))?;
    Ok(LiveSession {
        process: Process::HyperV(Background { disk: image.to_owned(), ended, checked: None }),
        console: Some(console),
        disk: Some(nat),
        emulated: false,
        hypervisor: false,
        notice: None,
        warnings: Vec::new(),
        _disk_lock: None,
        hyperv_disk: None,
    })
}

/// Wait for the script to define the VM, give it Secure Boot, a TPM, a GPU partition and a bridged adapter
/// (switch path, MAC, emulated) through WMI while it is off, as the machine asks, then let the script start it. On failure the script removes the VM it created
/// and the disk is left as it was.
#[cfg(target_os = "windows")]
fn prepare_vm(
    child: &mut std::process::Child,
    gpu: bool,
    security: crate::hyperv_security::Security,
    adapter: Option<(&str, String, bool)>,
) -> Result<(), String> {
    use std::io::{Read, Write};
    let mut stdout = child.stdout.take().ok_or("The Hyper-V script has no output")?;
    // One line, read a byte at a time so nothing after it is taken from the console's reader.
    let mut line = Vec::new();
    let mut byte = [0];
    while line.len() < 512 && stdout.read(&mut byte).map_err(|e| e.to_string())? == 1 && byte[0] != b'\n' {
        line.push(byte[0]);
    }
    child.stdout = Some(stdout);
    let adapter = adapter.map(|(switch, mac, legacy)| (switch.to_owned(), mac, legacy));
    let added = crate::gpu_partition::announced(&String::from_utf8_lossy(&line)).and_then(|vm| {
        if security.wanted() {
            crate::hyperv_security::apply_to(vm.clone(), security)?;
        }
        if gpu {
            crate::gpu_partition::assign_to(vm.clone())?;
        }
        match adapter {
            Some((switch, mac, legacy)) => crate::gpu_partition::wmi::with_v2(move |v2| {
                crate::bridge::hyperv::connect(v2?, &vm, &switch, &mac, legacy)
            }),
            None => Ok(()),
        }
    });
    if let Some(stdin) = child.stdin.as_mut() {
        let _ = writeln!(stdin, "{}", if added.is_ok() { "go" } else { "stop" }).and_then(|()| stdin.flush());
    }
    if added.is_err() {
        let _ = child.wait();
    }
    added
}

/// Each saved folder as the helper reads it: `tag=/folder`, or `tag:rw=/folder` when writable.
/// The engine saved a resolved folder, so a link or a missing folder means it changed since review.
#[cfg(any(all(test, unix), all(target_os = "macos", target_arch = "aarch64")))]
fn apple_shares(shares: &[boxcraft_model::Share]) -> Result<Vec<String>, String> {
    let checked = |share: &boxcraft_model::Share| {
        share.validate().map_err(|e| e.to_string())?;
        let path = Path::new(&share.path);
        if !path.is_dir() || path.canonicalize().ok().as_deref() != Some(path) {
            return Err(format!("Shared folder {} is missing or has moved. Review the shared folders.", share.tag));
        }
        Ok(share.to_string())
    };
    shares.iter().take(boxcraft_model::Share::MAX).map(checked).collect()
}

#[cfg(all(test, unix))]
#[test]
fn apple_shares_are_read_only_unless_asked_and_must_still_be_the_saved_folder() {
    use boxcraft_model::Share;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap().join("a=b");
    std::fs::create_dir(&dir).unwrap();
    let folder = dir.to_str().unwrap();
    let share =
        |tag: &str, path: &Path, read_only| Share { tag: tag.into(), path: path.to_str().unwrap().into(), read_only };
    assert_eq!(
        apple_shares(&[share("docs", &dir, true), share("work", &dir, false)]).unwrap(),
        [format!("docs={folder}"), format!("work:rw={folder}")]
    );
    assert!(apple_shares(&[]).unwrap().is_empty());
    let link = dir.with_file_name("link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    for bad in [share("docs", &link, true), share("docs", &dir.join("missing"), true), share("docs:rw", &dir, true)] {
        assert!(apple_shares(&[share("ok", &dir, true), bad]).is_err());
    }
}

/// Apple's NAT answers a guest's DNS on the gateway address through the Mac's own DNS proxy. When the Mac's
/// resolver is a local DNS proxy listening on a loopback address, that proxy cannot take port 53 for IPv4,
/// so the guest is told to use a server that refuses it. Seen with privacy and VPN software on 127.0.2.x.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn apple_nat_dns_notice() -> Option<&'static str> {
    let resolv = std::fs::read_to_string("/etc/resolv.conf").ok()?;
    loopback_resolver(&resolv).then_some(
        "This Mac's DNS goes through a local proxy, so the NAT gateway will not answer the guest's DNS. Set a DNS server in the guest, such as your router or a public resolver.",
    )
}

/// Whether a resolv.conf names an IPv4 loopback address as a name server.
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
fn loopback_resolver(resolv: &str) -> bool {
    resolv.lines().filter_map(|line| line.trim().strip_prefix("nameserver")).any(|server| {
        match server.trim().split('%').next().and_then(|address| address.parse::<std::net::IpAddr>().ok()) {
            Some(std::net::IpAddr::V4(v4)) => v4.is_loopback(),
            Some(std::net::IpAddr::V6(v6)) => v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
            None => false,
        }
    })
}

#[test]
fn only_an_ipv4_loopback_name_server_counts_as_a_local_proxy() {
    let local = "# from the system\nsearch example.net\nnameserver 127.0.2.2\nnameserver 127.0.2.3\n";
    assert!(loopback_resolver(local));
    assert!(loopback_resolver("nameserver 192.168.1.1\nnameserver ::ffff:127.0.0.1\n"));
    for other in
        ["nameserver 192.168.1.1\nnameserver fe80::1%en0\n", "nameserver ::1\n", "# nameserver 127.0.0.1\n", ""]
    {
        assert!(!loopback_resolver(other), "{other}");
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn boot_apple_disk(
    config: &Definition,
    shares: &[boxcraft_model::Share],
    iso: Option<&Path>,
    efi: &Path,
    lock: std::fs::File,
    embedded: bool,
    guest: &super::AppleGuest<'_>,
) -> Result<LiveSession, String> {
    use super::AppleGuest;
    use boxcraft_model::Network;
    use std::process::Stdio;
    config.validate().map_err(|e| e.to_string())?;
    crate::cpus_fit(config)?;
    crate::memory_exists(config)?;
    crate::memory_free(config, crate::memory().available_mib)?;
    crate::no_secure_boot(config)?;
    let firmware = compatibility(config)?;
    let mac = !matches!(guest, AppleGuest::Generic);
    if mac && iso.is_some() {
        return Err("A macOS guest starts from its disk only. Remove the installer disc.".into());
    }
    // Unattended setup's answers go to the helper on its console socket, never in a file or the environment.
    let answers = match guest {
        AppleGuest::Setup(account) => Some(serde_json::to_string(account).map_err(|e| e.to_string())?),
        _ => None,
    };
    let nat = match config.network {
        Network::Disconnected => false,
        Network::Nat => true,
        Network::Bridged => return Err(crate::bridge::MAC.into()),
        _ => return Err("Apple VM disks support disconnected or NAT networking".into()),
    };
    // The helper never opens a window. Without a console of ours it listens on a private socket instead.
    let mut cmd = super::platform::command("disk-console")?;
    cmd.arg(&config.name)
        .env("BOXCRAFT_DETACHED", if embedded { "0" } else { "1" })
        .env("BOXCRAFT_FIRMWARE", firmware.label())
        .env("BOXCRAFT_CPUS", config.cpus.to_string())
        .env("BOXCRAFT_MIB", config.memory_mib.to_string())
        .env("BOXCRAFT_EFI", efi)
        .env("BOXCRAFT_NAT", if nat { "1" } else { "0" })
        // The helper shares the Mac clipboard both ways or not at all, and only in BoxCraft's console.
        // A macOS guest has no agent to share it with.
        .env("BOXCRAFT_CLIPBOARD", if config.clipboard.both() && !mac { "1" } else { "0" })
        .env("BOXCRAFT_PLATFORM", if mac { "mac" } else { "generic" })
        .env("BOXCRAFT_SOUND", if mac && config.sound { "1" } else { "0" })
        .env("BOXCRAFT_PROVISION", if answers.is_some() { "1" } else { "0" })
        .env_remove("BOXCRAFT_ISO")
        .stdin(Stdio::from(lock))
        .stdout(Stdio::null());
    if let Some(iso) = iso {
        let iso = iso.canonicalize().map_err(|e| format!("Cannot locate ISO ({e})"))?;
        if !iso.is_file() || !iso.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("iso")) {
            return Err("Choose a regular .iso file".into());
        }
        cmd.env("BOXCRAFT_ISO", iso);
    }
    let shares = apple_shares(shares)?;
    for index in 0..boxcraft_model::Share::MAX {
        match shares.get(index) {
            Some(share) => cmd.env(format!("BOXCRAFT_SHARE_{index}"), share),
            None => cmd.env_remove(format!("BOXCRAFT_SHARE_{index}")),
        };
    }
    let notice = nat.then(apple_nat_dns_notice).flatten();
    if embedded {
        let mut session = super::vz::spawn_with(cmd, answers.as_deref())?;
        session.disk = Some(nat);
        session.notice = notice;
        return Ok(session);
    }
    // A detached guest reads the answers from a socket of its own, which closes once they are written.
    let answering = match &answers {
        Some(answers) => {
            use std::io::Write;
            let (mut ours, theirs) = std::os::unix::net::UnixStream::pair().map_err(|e| e.to_string())?;
            cmd.stdout(std::os::fd::OwnedFd::from(theirs));
            Some(move |child: &mut std::process::Child| {
                let written = writeln!(ours, "{answers}");
                if written.is_err() {
                    let _ = child.kill();
                }
                written.map_err(|e| format!("Cannot reach the Apple VM helper ({e})"))
            })
        }
        None => None,
    };
    let dir = efi.parent().ok_or("Unexpected Apple EFI storage")?;
    // The guest outlives this process, so its messages go to a file and not to our terminal.
    let log = dir.join("helper.log");
    let errors = std::os::unix::fs::OpenOptionsExt::mode(std::fs::File::options().write(true).create(true), 0o600)
        .truncate(true)
        .open(&log)
        .map_err(|e| format!("Cannot write {} ({e})", log.display()))?;
    let mut child = cmd.stderr(errors).spawn().map_err(|e| format!("Cannot start the Apple VM helper ({e})"))?;
    // Only the helper may hold its end of the answers' socket.
    drop(cmd);
    if let Some(mut answer) = answering {
        answer(&mut child)?;
    }
    // The helper answers once the guest runs.
    let started = std::time::Instant::now();
    while started.elapsed().as_secs() < 20 {
        if super::vz::paused(dir).is_ok() {
            let mut session = LiveSession::local(child, None);
            session.notice = notice;
            return Ok(session);
        }
        if !matches!(child.try_wait(), Ok(None)) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    let reason = std::fs::read_to_string(&log).unwrap_or_default();
    Err(format!("The Apple VM helper did not start the guest. {}", reason.lines().next().unwrap_or_default()))
}

#[cfg(not(any(target_os = "windows", target_os = "macos", all(target_os = "linux", target_arch = "x86_64"))))]
fn launch(_: &Definition, _: &Path, _: Firmware, _: &Passthrough, _: bool) -> Result<LiveSession, String> {
    Err("Unsupported host".into())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn launch(
    config: &Definition,
    iso: &Path,
    firmware: Firmware,
    devices: &Passthrough,
    embedded: bool,
) -> Result<LiveSession, String> {
    if !embedded {
        // QEMU never gets a window of its own. A client without one uses `boot_headless`.
        return Err("A live guest on Linux needs a BoxCraft console or a session folder".into());
    }
    let cmd = prepare(config, iso, firmware, devices)?;
    let fs_policy = live_fs_policy(cmd.get_program(), None, iso, config, firmware, devices);
    super::console::qemu::launch(cmd, fs_policy).map_err(|e| format!("Cannot start embedded QEMU ({e})"))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn prepare(
    config: &Definition,
    iso: &Path,
    firmware: Firmware,
    devices: &Passthrough,
) -> Result<std::process::Command, String> {
    use super::{Host, Status};
    match Host::probe().status {
        Status::Available { max_vcpus, .. } if usize::from(config.cpus) <= max_vcpus => {}
        Status::Available { max_vcpus, .. } => return Err(format!("KVM allows up to {max_vcpus} vCPUs")),
        Status::Unavailable { reason } => return Err(reason),
        _ => return Err("KVM is unavailable".into()),
    }
    nested_allowed(config)?;
    crate::cpu::check_cpu_model(config, false, true)?;
    let gl = crate::gl::launch_args(config)?;
    let mut cmd = command_with(
        boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuX86_64),
        "kvm",
        config,
        iso.to_str().ok_or("Expected a UTF-8 image path")?,
        gl.as_ref(),
    )?;
    if firmware == Firmware::Uefi {
        // Immutable code plus a temporary QEMU overlay over the variables template.
        let pair = boxcraft_model::firmware::pick(boxcraft_model::SecureBoot::Off)?;
        for (unit, file, mode) in [(0, &pair.code, "readonly=on"), (1, &pair.vars, "snapshot=on")] {
            cmd.arg("-drive").arg(crate::pflash(unit, file, mode)?);
        }
    }
    if devices.gpu.is_some() {
        crate::devices::locked_memory_fits(Path::new("/"), config.memory_mib)?;
    }
    add_devices(&mut cmd, devices)?;
    if let Some(sandbox) = crate::sandbox::args(cmd.get_program(), false, devices.gpu.is_some()) {
        cmd.args(sandbox);
    }
    cmd.args(crate::tablet(config.architecture.resolved() == Architecture::X86));
    Ok(cmd)
}

/// The same machine as on Linux, run by QEMU for Windows with the Windows Hypervisor Platform.
#[cfg(all(target_os = "windows", qemu_host))]
fn prepare(
    config: &Definition,
    iso: &Path,
    firmware: Firmware,
    devices: &Passthrough,
) -> Result<std::process::Command, String> {
    if !devices.is_empty() {
        return Err("Device passthrough needs a Linux host".into());
    }
    if let Some(Err(why)) = crate::gl::renderer(config) {
        return Err(why);
    }
    if config.processor.nested == Some(true) {
        return Err("The Windows Hypervisor Platform gives QEMU guests no nested virtualization. Turn it off in Settings → System.".into());
    }
    crate::cpu::check_cpu_model(config, false, true)?;
    let qemu = super::windows::ready()?;
    let path = iso.to_str().ok_or("Expected a Unicode image path")?;
    let mut cmd = command_with(
        std::process::Command::new(&qemu),
        "whpx",
        config,
        path.strip_prefix(r"\\?\").unwrap_or(path),
        None,
    )?;
    if firmware == Firmware::Uefi {
        cmd.arg("-drive").arg(crate::pflash(0, &super::windows::uefi_code(&qemu)?, "readonly=on")?);
    }
    cmd.args(crate::tablet(config.architecture.resolved() == Architecture::X86));
    Ok(cmd)
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
fn command(config: &Definition, path: &str) -> std::process::Command {
    command_with(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuX86_64), "kvm", config, path, None)
        .unwrap()
}

#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "windows", qemu_host)))]
fn command_with(
    mut cmd: std::process::Command,
    accel: &str,
    config: &Definition,
    path: &str,
    gl: Option<&crate::gl::GlArgs>,
) -> Result<std::process::Command, String> {
    use std::process::Stdio;
    // QEMU parses commas in -drive even when the OS passes one argument.
    // Explicit raw + an absolute local path prevent format and URI probing.
    let media =
        format!("media=cdrom,readonly=on,format=raw,file={}{}", path.replace(',', ",,"), crate::portal_lock(path));
    let (cpu, smp) = processor_args(config, crate::nested_virtualization().ok())?;
    let mut machine = String::from(if config.legacy_pc() { "pc" } else { "q35" });
    if let Some(memory) = gl.and_then(|gl| gl.memory.as_deref()) {
        machine.push_str(&format!(",memory-backend={}", crate::gl::MEMORY_ID));
        cmd.args(["-object", memory]);
    }
    cmd.args([
        "-no-user-config",
        "-nodefaults",
        "-name",
        "BoxCraft Live",
        "-machine",
        &machine,
        "-accel",
        accel,
        "-cpu",
        &cpu,
        // BoxCraft draws the guest from a private display socket. QEMU opens no window, also with 3D,
        // which draws offscreen on a host render node.
        "-display",
        gl.map_or("none", |gl| gl.display.as_str()),
        "-device",
        &gl.map_or_else(|| display_device_arg(config), |gl| gl.device.clone()),
        "-nic",
        "none",
        "-boot",
        "order=d",
        "-drive",
        &media,
    ])
    .arg("-smp")
    .arg(smp)
    .arg("-m")
    .arg(format!("{}M", config.memory_mib))
    .stdin(Stdio::null())
    .stdout(Stdio::null());
    Ok(cmd)
}

/// A start that asks for nested virtualization is refused with the host's reason when the kernel forbids it.
#[cfg(qemu_host)]
pub(crate) fn nested_allowed(config: &Definition) -> Result<(), String> {
    if config.processor.nested == Some(true) {
        crate::nested_virtualization()?;
    }
    Ok(())
}

/// QEMU's -cpu and -smp values. `extension` is the host's vmx or svm flag when guests may use it.
/// Untouched processor settings give the arguments used before the settings existed.
#[cfg(all(qemu_host, not(target_os = "macos")))]
pub(crate) fn processor_args(config: &Definition, extension: Option<&str>) -> Result<(String, String), String> {
    let needs_probe =
        matches!(config.processor.model, boxcraft_model::CpuModel::HostModel | boxcraft_model::CpuModel::Named(_))
            || config.processor.mitigations;
    let report = if needs_probe { Some(crate::cpu::probe()) } else { None };
    processor_args_with_report(config, extension, report.as_ref())
}

#[cfg(all(qemu_host, not(target_os = "macos")))]
pub(crate) fn processor_args_with_report(
    config: &Definition,
    extension: Option<&str>,
    report: Option<&crate::cpu::HostCpuReport>,
) -> Result<(String, String), String> {
    let processor = &config.processor;
    let mut cpu = match &processor.model {
        boxcraft_model::CpuModel::Host => "host".to_owned(),
        boxcraft_model::CpuModel::Baseline => "Nehalem".to_owned(),
        boxcraft_model::CpuModel::HostModel => {
            let report =
                report.ok_or_else(|| "Could not probe QEMU CPU models on this host for host-model.".to_owned())?;
            crate::cpu::resolve_cpu_model(config, report, false)?
        }
        boxcraft_model::CpuModel::Named(name) => match report {
            Some(report) => crate::cpu::resolve_cpu_model(config, report, false)?,
            None => name.clone(),
        },
    };
    if config.architecture.resolved() == Architecture::X86 {
        cpu.push_str(",-lm");
    }
    if processor.mitigations {
        let Some(report) = report else {
            return Err(
                "Could not verify host CPU security flaw mitigation flags from QEMU; turn off CPU mitigations or check the QEMU installation."
                    .into(),
            );
        };
        if !report.supported || !report.mitigations_probed {
            return Err(report.note.clone().unwrap_or_else(|| {
                "Could not verify host CPU security flaw mitigation flags from QEMU; turn off CPU mitigations or check the QEMU installation."
                    .into()
            }));
        }
        for flag in crate::cpu::resolve_mitigations(config, report, false) {
            cpu.push_str(&format!(",+{flag}"));
        }
    }
    if let (Some(on), Some(flag)) = (processor.nested, extension) {
        cpu.push_str(&format!(",{flag}={}", if on { "on" } else { "off" }));
    }
    let smp = match (processor.sockets, processor.threads) {
        (1, 1) => config.cpus.to_string(),
        (sockets, threads) => {
            format!("{},sockets={sockets},cores={},threads={threads}", config.cpus, config.cpus / (sockets * threads))
        }
    };
    Ok((cpu, smp))
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[test]
fn processor_settings_pick_the_qemu_cpu_and_topology() {
    use boxcraft_model::{CpuModel, Processor};
    let args = |architecture, processor, extension| {
        processor_args(&Definition { cpus: 4, architecture, processor, ..Default::default() }, extension).unwrap()
    };
    let (x64, x86) = (Architecture::X86_64, Architecture::X86);
    let untouched = Processor::default();
    for extension in [None, Some("vmx")] {
        assert_eq!(args(x64, untouched.clone(), extension), ("host".into(), "4".into()));
        assert_eq!(args(x86, untouched.clone(), extension), ("host,-lm".into(), "4".into()));
    }
    let split = Processor { sockets: 2, threads: 1, nested: Some(true), model: CpuModel::Baseline, mitigations: false };
    assert_eq!(args(x64, split, Some("svm")), ("Nehalem,svm=on".into(), "4,sockets=2,cores=2,threads=1".into()));
    let smt = Processor { sockets: 1, threads: 2, ..untouched.clone() };
    assert_eq!(args(x64, smt, None).1, "4,sockets=1,cores=2,threads=2");
    let both = Processor { sockets: 2, threads: 2, ..untouched.clone() };
    assert_eq!(args(x64, both, None).1, "4,sockets=2,cores=1,threads=2");
    let hidden = Processor { nested: Some(false), ..untouched.clone() };
    assert_eq!(args(x86, hidden.clone(), Some("vmx")).0, "host,-lm,vmx=off");
    // Without a usable extension there is nothing to hide, and asking for it is refused before launch.
    assert_eq!(args(x64, hidden, None).0, "host");

    let report = crate::cpu::HostCpuReport {
        supported: true,
        accel: Some("kvm".into()),
        host_model: Some("Skylake-Client-v4".into()),
        host_mitigations: vec!["spec-ctrl".into(), "ssbd".into(), "md-clear".into()],
        mitigations_probed: true,
        models: vec![crate::cpu::CpuDefinition {
            name: "Nehalem-v2".into(),
            runnable: true,
            unavailable_features: vec![],
            migration_safe: true,
            deprecated: false,
            alias_of: None,
        }],
        note: None,
    };
    let host_model_cfg = Definition {
        cpus: 2,
        architecture: x64,
        processor: Processor { model: CpuModel::HostModel, mitigations: true, ..Default::default() },
        ..Default::default()
    };
    assert_eq!(
        processor_args_with_report(&host_model_cfg, Some("vmx"), Some(&report)).unwrap(),
        ("Skylake-Client-v4,+spec-ctrl,+ssbd,+md-clear".into(), "2".into())
    );
    // An unavailable host-model report refuses instead of falling back to host passthrough.
    assert!(processor_args_with_report(&host_model_cfg, Some("vmx"), None).is_err());
    let named_cfg = Definition {
        cpus: 2,
        architecture: x64,
        processor: Processor {
            model: CpuModel::Named("Nehalem-v2".into()),
            mitigations: true,
            nested: Some(true),
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(
        processor_args_with_report(&named_cfg, Some("vmx"), Some(&report)).unwrap(),
        ("Nehalem-v2,+spec-ctrl,+ssbd,+md-clear,vmx=on".into(), "2".into())
    );
}

/// QEMU's device for the machine's display setting. Only virtio-vga takes a display size from the console.
#[cfg(qemu_host)]
pub(crate) fn display_device(config: &Definition) -> &'static str {
    match config.display.resolved(config.architecture) {
        boxcraft_model::DisplayAdapter::Vga => "VGA",
        _ => "virtio-vga",
    }
}

/// QEMU's `-device` argument for a single-head 2D display, applying an explicit VRAM/host-memory budget when set.
#[cfg(qemu_host)]
pub(crate) fn display_device_arg(config: &Definition) -> String {
    let base = display_device(config);
    match (base, config.vram_mib) {
        ("VGA", Some(mib)) => format!("VGA,vgamem_mb={mib}"),
        (_, Some(mib)) => format!("{base},max_hostmem={mib}M"),
        (_, None) => base.to_owned(),
    }
}

#[cfg(all(test, qemu_host))]
#[test]
fn display_device_arg_preserves_default_and_applies_vram_budget() {
    use boxcraft_model::DisplayAdapter;
    let plain = Definition::default();
    assert_eq!(display_device_arg(&plain), "virtio-vga");
    assert_eq!(display_device_arg(&Definition { display: DisplayAdapter::Vga, ..plain.clone() }), "VGA");
    assert_eq!(
        display_device_arg(&Definition { display: DisplayAdapter::Vga, vram_mib: Some(64), ..plain.clone() }),
        "VGA,vgamem_mb=64"
    );
    assert_eq!(
        display_device_arg(&Definition { display: DisplayAdapter::Virtio, vram_mib: Some(512), ..plain }),
        "virtio-vga,max_hostmem=512M"
    );
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[test]
fn display_setting_picks_the_qemu_device() {
    use boxcraft_model::DisplayAdapter::{Auto, Vga, Virtio};
    for (architecture, display, device) in [
        (Architecture::X86_64, Auto, "virtio-vga"),
        (Architecture::X86_64, Vga, "VGA"),
        (Architecture::X86_64, Virtio, "virtio-vga"),
        (Architecture::X86, Auto, "VGA"),
        (Architecture::X86, Virtio, "virtio-vga"),
    ] {
        let config = Definition { architecture, display, ..Default::default() };
        let cmd = command(&config, "/tmp/live.iso");
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.windows(2).any(|pair| pair[0] == "-device" && pair[1] == device), "{architecture:?} {display:?}");
    }
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[test]
fn media_cannot_add_drive_options() {
    let cmd = command(&Definition::default(), "/tmp/live,readonly=off.iso");
    let args: Vec<_> = cmd.get_args().collect();
    let drive = args.windows(2).find(|pair| pair[0] == "-drive").unwrap();
    assert_eq!(drive[1], "media=cdrom,readonly=on,format=raw,file=/tmp/live,,readonly=off.iso");
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[test]
fn qemu_never_opens_a_window_and_a_caller_without_a_console_is_refused() {
    for architecture in [Architecture::X86, Architecture::X86_64] {
        let cmd = command(&Definition { architecture, ..Default::default() }, "/tmp/live.iso");
        let args: Vec<_> = cmd.get_args().collect();
        let displays: Vec<_> = args.windows(2).filter(|pair| pair[0] == "-display").map(|pair| pair[1]).collect();
        assert_eq!(displays, ["none"]);
    }
    let error =
        launch(&Definition::default(), Path::new("/tmp/live.iso"), Firmware::Bios, &Passthrough::default(), false);
    assert!(error.is_err_and(|e| e.contains("BoxCraft console")));
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[test]
fn firmware_and_architecture_match_the_linux_guest() {
    let mut config = Definition { architecture: Architecture::X86, ..Default::default() };
    assert_eq!(compatibility(&config), Ok(Firmware::Bios));
    config.firmware = Firmware::Uefi;
    assert!(compatibility(&config).is_err());
    config.architecture = Architecture::X86_64;
    assert_eq!(compatibility(&config), Ok(Firmware::Uefi));
    config.architecture = Architecture::Aarch64;
    assert!(compatibility(&config).is_err());
}

#[cfg(any(target_os = "macos", all(any(target_os = "linux", target_os = "windows"), target_arch = "x86_64")))]
#[test]
fn live_iso_checks_free_host_memory_unless_overcommit_is_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("live.iso");
    std::fs::write(&iso, "").unwrap();
    let arch = Architecture::Native.resolved();
    let mut config = Definition { name: "Live".into(), architecture: arch, memory_mib: 512, ..Default::default() };
    let refused = checked_with_available(&config, &iso, &Passthrough::default(), Some(256)).unwrap_err();
    assert!(refused.contains("512 MiB") && refused.contains("256 MiB available"), "{refused}");
    assert!(checked_with_available(&config, &iso, &Passthrough::default(), Some(512)).is_ok());
    config.overcommit = true;
    assert!(checked_with_available(&config, &iso, &Passthrough::default(), Some(256)).is_ok());
}

#[cfg(qemu_host)]
pub(crate) fn add_devices(cmd: &mut std::process::Command, devices: &Passthrough) -> Result<(), String> {
    add_devices_at(Path::new("/"), cmd, devices)
}

#[cfg(qemu_host)]
pub(crate) fn add_devices_at(
    root: &Path,
    cmd: &mut std::process::Command,
    devices: &Passthrough,
) -> Result<(), String> {
    if let Some(usb) = &devices.usb {
        let parts: Vec<_> = usb.split(':').collect();
        let [bus, addr, vendor, product] = parts[..] else { return Err("Invalid USB selection".into()) };
        cmd.args(["-device", "qemu-xhci,id=usb", "-device"])
            .arg(format!("usb-host,bus=usb.0,hostbus={bus},hostaddr={addr},vendorid=0x{vendor},productid=0x{product}"));
    }
    if let Some(pci) = &devices.gpu {
        // The kernel only opens a group to one owner, so every function goes to the guest. Rechecked here, at launch.
        for function in super::devices::gpu_functions(root, pci)? {
            cmd.arg("-device").arg(format!("vfio-pci,host={function}"));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn live_fs_policy_scopes_iso_session_dir_and_skips_3d_or_passthrough() {
    use std::ffi::OsStr;
    use std::path::PathBuf;
    let dir = tempfile::tempdir().unwrap();
    let iso = dir.path().join("live.iso");
    std::fs::write(&iso, b"iso").unwrap();
    let base = Definition::default();
    let policy = live_fs_policy(
        OsStr::new("/usr/bin/qemu-system-x86_64"),
        Some(dir.path()),
        &iso,
        &base,
        Firmware::Bios,
        &Passthrough::default(),
    )
    .unwrap();
    assert!(policy.read_write.contains(&dir.path().to_path_buf()));
    assert!(policy.read_only.contains(&iso.canonicalize().unwrap()));
    let _uefi = live_fs_policy(
        OsStr::new("/usr/bin/qemu-system-x86_64"),
        None,
        &iso,
        &base,
        Firmware::Uefi,
        &Passthrough::default(),
    )
    .unwrap();
    let with_usb = Passthrough { usb: Some("1:2:0001:0002".into()), ..Default::default() };
    assert!(
        live_fs_policy(OsStr::new("/usr/bin/qemu-system-x86_64"), None, &iso, &base, Firmware::Bios, &with_usb)
            .is_none()
    );
    let gl = Definition { display: boxcraft_model::DisplayAdapter::Virgl, ..Default::default() };
    assert!(
        live_fs_policy(
            OsStr::new("/usr/bin/qemu-system-x86_64"),
            None,
            &iso,
            &gl,
            Firmware::Bios,
            &Passthrough::default()
        )
        .is_none()
    );
    assert!(!policy.read_write.contains(&PathBuf::from("/tmp")));
}
