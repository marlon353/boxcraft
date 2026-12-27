//! One machine's definition in plain words: every saved setting with a label, a readable value, a short
//! explanation and the place that changes it. The desktop's configuration page and `config --explain` show it.
use boxcraft_model::{
    Architecture, CpuModel, Firmware, Machine, MachineType, Network as Mode, agent_by_default, utc_label,
};

/// Where a setting is changed without editing JSON.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Place {
    General,
    System,
    Display,
    Storage,
    Sound,
    Network,
    Ports,
    Devices,
    Security,
    Forwarding,
    Shares,
    RemoteDisplay,
    Snapshots,
    /// Set once by BoxCraft.
    Fixed,
}

impl Place {
    /// The way there, as the desktop names it.
    pub fn label(self) -> &'static str {
        match self {
            Self::General => "Settings → General",
            Self::System => "Settings → System",
            Self::Display => "Settings → Display",
            Self::Storage => "Settings → Storage",
            Self::Sound => "Settings → Sound",
            Self::Network => "Settings → Network",
            Self::Ports => "Settings → Serial port",
            Self::Devices => "Settings → Devices",
            Self::Security => "Settings → Security",
            Self::Forwarding => "Machine → Port forwarding",
            Self::Shares => "Machine → Shared folders",
            Self::RemoteDisplay => "Machine → Remote display",
            Self::Snapshots => "Machine → Snapshots",
            Self::Fixed => "Cannot be changed",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Setting {
    /// The member of the JSON definition that holds it, such as `config.processor.sockets`.
    pub key: &'static str,
    pub label: &'static str,
    pub value: String,
    pub about: &'static str,
    pub place: Place,
    /// Only a QEMU disk guest reads it, and on a Linux host every one does. What this computer does with it for
    /// this machine is `here`.
    pub linux_only: bool,
    pub here: Here,
}

/// What runs a machine from its disk on this computer. It decides which saved settings are read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Runner {
    /// QEMU on a Linux host, which reads every setting.
    Linux,
    /// QEMU on a Mac or on Windows.
    Qemu,
    /// Apple's Virtualization.framework or Hyper-V.
    Native,
}

impl Runner {
    /// The runner of a machine by its definition alone: what a new disk for it would get here.
    pub fn of(config: &boxcraft_model::Definition) -> Self {
        #[cfg(qemu_host)]
        let qemu_ok = || boxcraft_host::qemu_disk(config).is_ok();
        #[cfg(not(qemu_host))]
        let qemu_ok = || false;
        Self::select(cfg!(target_os = "linux"), config, qemu_ok)
    }

    fn select(is_linux: bool, config: &boxcraft_model::Definition, qemu_ok: impl FnOnce() -> bool) -> Self {
        if is_linux {
            Self::Linux
        } else if !crate::is_macos(config) && qemu_ok() {
            Self::Qemu
        } else {
            Self::Native
        }
    }
}

impl crate::Manager {
    /// The runner of a saved machine: the engine its disk belongs to, or without a disk what a new one would get.
    pub fn runner(&self, id: boxcraft_model::MachineId) -> Runner {
        match self.disk_engine(id) {
            _ if cfg!(target_os = "linux") => Runner::Linux,
            Some(crate::DiskEngine::Qemu) => Runner::Qemu,
            Some(_) => Runner::Native,
            None => self.get(id).map_or(Runner::Native, |machine| Runner::of(&machine.config)),
        }
    }
}

/// What this computer does with one saved setting for this machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Here {
    /// The guest gets what is saved.
    Used,
    /// The guest gets this instead, whatever is saved: the virtual board decides, not the setting.
    Instead(&'static str),
    /// The machine does not start from its disk here while this is on.
    Refused,
    /// Kept as saved and not read here.
    Unused,
}

impl Here {
    /// One word for the command line's JSON.
    pub fn word(self) -> &'static str {
        match self {
            Self::Used => "used",
            Self::Instead(_) => "replaced",
            Self::Refused => "refused",
            Self::Unused => "unused",
        }
    }

    /// A sentence for the row, where the saved value alone would mislead.
    pub fn note(self) -> Option<String> {
        match self {
            Self::Used | Self::Unused => None,
            Self::Instead(given) => {
                Some(format!("On this computer this machine gets {given}, whatever is saved here."))
            }
            Self::Refused => Some(
                "This computer cannot give the guest this setting, and the machine does not start from its disk while it is on."
                    .into(),
            ),
        }
    }
}

/// What a QEMU guest of this machine does with the setting `key`, asked of the code that builds QEMU's arguments.
fn nested_here(nested_supported: bool, requested: Option<bool>) -> Here {
    if nested_supported {
        Here::Used
    } else if requested == Some(true) {
        Here::Refused
    } else {
        Here::Unused
    }
}

#[cfg(qemu_host)]
fn qemu_reads<'a>(
    machine: &Machine,
    linux: bool,
    key: &str,
    get_cpu: impl FnOnce() -> &'a crate::HostCpuReport,
) -> Here {
    use boxcraft_host::managed::{DiskBus, LinuxOnly, network_card, processor_read};
    let c = &machine.config;
    let given = |board: &'static str, saved: &str| if board == saved { Here::Used } else { Here::Instead(board) };
    match key {
        "config.watchdog" if c.architecture.resolved() == boxcraft_model::Architecture::Aarch64 => {
            return if c.watchdog { Here::Refused } else { Here::Unused };
        }
        "config.boot_menu" | "config.boot_order"
            if c.architecture.resolved() == boxcraft_model::Architecture::Aarch64 =>
        {
            return Here::Unused;
        }
        "config.vram_mib"
            if c.architecture.resolved() == boxcraft_model::Architecture::Aarch64
                && boxcraft_host::arm_display(c) == "ramfb" =>
        {
            return Here::Unused;
        }
        "config.disk_controller" => return given(DiskBus::of(c).label(), c.disk_controller.label()),
        "config.network_card" => return given(network_card(c).1, c.network_card.label()),
        "config.machine_type" => {
            return match c.architecture.resolved() {
                Architecture::Aarch64 => {
                    if c.machine_type != MachineType::Auto {
                        Here::Refused
                    } else {
                        Here::Instead("virt")
                    }
                }
                Architecture::X86 => {
                    if c.machine_type == MachineType::Q35 {
                        Here::Refused
                    } else {
                        Here::Used
                    }
                }
                _ => Here::Used,
            };
        }
        "config.processor.mitigations" => {
            if c.architecture.resolved() == Architecture::Aarch64 || crate::emulates(c) {
                return Here::Unused;
            }
            if c.processor.mitigations {
                let report = get_cpu();
                if !report.supported || !report.mitigations_probed {
                    return Here::Refused;
                }
            }
            if linux {
                return Here::Used;
            }
        }
        "config.processor.model" if c.architecture.resolved() != Architecture::Aarch64 => {
            let emulated = crate::emulates(c);
            if matches!(c.processor.model, CpuModel::HostModel | CpuModel::Named(_))
                && boxcraft_host::cpu::check_cpu_model_with_report(c, emulated, true, get_cpu).is_err()
            {
                return Here::Refused;
            }
            if linux {
                return Here::Used;
            }
        }
        "config.usb_devices" if !linux => return Here::Unused,
        "config.sound_model" => {
            if !c.sound {
                return Here::Unused;
            }
            return if !(linux || cfg!(target_os = "macos")) || boxcraft_host::managed::ac97_supported(c).is_err() {
                Here::Refused
            } else {
                Here::Used
            };
        }
        _ if linux => return Here::Used,
        "config.display" if c.display.is_3d() => return Here::Refused,
        "config.network" if c.network == boxcraft_model::Network::Bridged => return Here::Refused,
        _ => {}
    }
    let holds = |feature: &&LinuxOnly| {
        key.strip_prefix(feature.key()).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    if let Some(feature) = LinuxOnly::ALL.iter().find(holds) {
        return match (feature.offered(c), feature.asked(c)) {
            (true, _) => Here::Used,
            (false, true) => Here::Refused,
            // The network mode itself is read: only Internal is missing here.
            (false, false) if *feature == LinuxOnly::InternalNetwork => Here::Used,
            (false, false) => Here::Unused,
        };
    }
    let (model, nested, sockets) = processor_read(c);
    if key == "config.processor.nested" {
        return nested_here(nested, c.processor.nested);
    }
    let unused = match key {
        "config.processor.model" => !model,
        "config.processor.sockets" | "config.processor.threads" => !sockets,
        // The desktop starts marked machines on Linux only.
        "config.autostart" => true,
        "data_disks" => machine.data_disks.is_empty(),
        _ => false,
    };
    if unused { Here::Unused } else { Here::Used }
}

fn native_sound_used(is_apple_silicon: bool, config: &boxcraft_model::Definition) -> bool {
    is_apple_silicon && crate::is_macos(config)
}

fn reads<'a>(
    machine: &Machine,
    runner: Runner,
    key: &str,
    linux_only: bool,
    get_cpu: impl FnOnce() -> &'a crate::HostCpuReport,
) -> Here {
    #[cfg(qemu_host)]
    if runner != Runner::Native {
        return qemu_reads(machine, runner == Runner::Linux, key, get_cpu);
    }
    #[cfg(not(qemu_host))]
    let _ = get_cpu;
    if key == "config.sound_model" && runner == Runner::Native {
        return if machine.config.wants_ac97() { Here::Refused } else { Here::Unused };
    }
    // A macOS guest on Apple Virtualization attaches a playback-only VirtIO sound device when sound is on.
    if key == "config.sound"
        && runner == Runner::Native
        && native_sound_used(cfg!(all(target_os = "macos", target_arch = "aarch64")), &machine.config)
    {
        return Here::Used;
    }
    // Hyper-V has no clipboard channel here, so a clipboard choice saved on
    // another computer does nothing. Apple's framework reads the directions.
    if key.starts_with("config.clipboard") && runner == Runner::Native && !cfg!(target_os = "macos") {
        return Here::Unused;
    }
    if key == "config.watchdog" && runner == Runner::Native {
        return if machine.config.watchdog { Here::Refused } else { Here::Unused };
    }
    if matches!(
        key,
        "config.guest_reset"
            | "config.boot_menu"
            | "config.boot_order"
            | "config.disk_serial"
            | "config.machine_type"
            | "config.processor.mitigations"
    ) && runner == Runner::Native
    {
        return Here::Unused;
    }
    if key == "config.virtual_network" && runner == Runner::Native {
        return if machine.config.network == boxcraft_model::Network::Named { Here::Refused } else { Here::Unused };
    }
    if linux_only && runner != Runner::Linux { Here::Unused } else { Here::Used }
}

impl Setting {
    /// Whether a JSON member path, such as `forwards.host_port`, belongs to this setting.
    pub fn holds(&self, path: &str) -> bool {
        path.strip_prefix(self.key).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    }
}

/// What the automatic-sync choice does for this machine. Apple's framework shares by
/// itself when both directions are allowed and ignores the choice, so saying text then
/// moves only with the Devices commands would be wrong for an Apple-managed disk.
/// Hyper-V has no clipboard channel, so the choice does nothing there.
fn automatic_clipboard_about(runner: Runner) -> &'static str {
    match runner {
        Runner::Native if cfg!(target_os = "macos") => {
            "Apple's framework keeps the two clipboards in step by itself when both directions above are allowed, whatever this says. With one direction allowed it shares nothing."
        }
        Runner::Native => "Hyper-V has no clipboard channel here, so this choice does nothing on this computer.",
        Runner::Linux | Runner::Qemu => {
            "Whether the console keeps the two clipboards in step by itself, in each direction allowed above. Off, text moves only with the console's Devices commands."
        }
    }
}

fn on(value: bool) -> String {
    if value { "On" } else { "Off" }.into()
}

fn allowed(value: bool) -> String {
    if value { "Allowed" } else { "Not allowed" }.into()
}

fn none_or(text: &str) -> String {
    if text.is_empty() { "None".into() } else { text.into() }
}

fn memory(mib: u32) -> String {
    if mib >= 1024 && mib.is_multiple_of(1024) {
        format!("{} GiB ({mib} MiB)", mib / 1024)
    } else {
        format!("{mib} MiB")
    }
}

fn list(items: Vec<String>) -> String {
    if items.is_empty() { "None".into() } else { items.join(", ") }
}

/// Every setting of the definition, grouped by the place that changes it and in the order that place shows it,
/// for the runner a new disk of this machine would get here. A saved machine has [`describe_for`] its own.
pub fn describe(machine: &Machine) -> Vec<Setting> {
    describe_for(machine, Runner::of(&machine.config))
}

/// The same, with what `runner` does with each setting for this machine on this computer.
pub fn describe_for(machine: &Machine, runner: Runner) -> Vec<Setting> {
    describe_for_impl(machine, runner, None)
}

/// Non-blocking variant of [`describe_for`] for UI frame loops that supply an already-probed
/// [`crate::HostCpuReport`] (or `None` while discovery is still running in the background).
pub fn describe_for_with_cpu_report(
    machine: &Machine,
    runner: Runner,
    cpu_report: Option<&crate::HostCpuReport>,
) -> Vec<Setting> {
    describe_for_impl(machine, runner, Some(cpu_report))
}

fn describe_for_impl(
    machine: &Machine,
    runner: Runner,
    cpu_override: Option<Option<&crate::HostCpuReport>>,
) -> Vec<Setting> {
    use Place::*;
    let c = &machine.config;
    let live_report = std::cell::OnceCell::new();
    let empty_report = crate::HostCpuReport::default();
    let get_cpu = || -> &crate::HostCpuReport {
        match cpu_override {
            Some(Some(report)) => report,
            Some(None) => &empty_report,
            None => live_report.get_or_init(crate::cpu_models),
        }
    };
    let row = |key, label, value: String, about, place, linux_only| Setting {
        key,
        label,
        value,
        about,
        place,
        linux_only,
        here: reads(machine, runner, key, linux_only, get_cpu),
    };
    let emulated_x86 =
        runner == Runner::Qemu && crate::emulates(c) && c.architecture.resolved() == crate::Architecture::X86_64;
    let per_socket = c.processor.sockets.checked_mul(c.processor.threads);
    let sockets = match per_socket.and_then(|per| c.cpus.checked_div(per)) {
        Some(cores) if c.processor.sockets > 1 => format!("{}, with {cores} cores each", c.processor.sockets),
        _ => c.processor.sockets.to_string(),
    };
    let cpu_affinity =
        if c.cpu_affinity.is_empty() { "Automatic".into() } else { crate::format_cpu_affinity(&c.cpu_affinity) };
    vec![
        row(
            "config.name",
            "Name",
            c.name.clone(),
            "The name in the machine list. No two machines share one.",
            General,
            false,
        ),
        row(
            "config.guest",
            "Guest OS",
            c.guest.clone(),
            "A label for the operating system inside. It picks the icon and a few defaults, and installs nothing.",
            General,
            false,
        ),
        row(
            "config.group",
            "Group",
            none_or(&c.group),
            "Machines with the same group name are listed under one heading.",
            General,
            false,
        ),
        row("config.notes", "Notes", none_or(&c.notes), "Your own notes about this machine.", General, false),
        row(
            "config.favorite",
            "Favorite",
            if c.favorite { "Yes" } else { "No" }.into(),
            "Favorites are listed first in their group.",
            General,
            false,
        ),
        row(
            "config.clipboard.to_guest",
            "Clipboard to guest",
            allowed(c.clipboard.to_guest),
            "Whether text copied on this computer can be sent to the guest. The guest must run spice-vdagent.",
            General,
            false,
        ),
        row(
            "config.clipboard.to_host",
            "Clipboard from guest",
            allowed(c.clipboard.to_host),
            "Whether text copied in the guest can be copied to this computer.",
            General,
            false,
        ),
        row(
            "config.clipboard.automatic",
            "Automatic clipboard sync",
            on(c.clipboard.automatic),
            automatic_clipboard_about(runner),
            General,
            false,
        ),
        row(
            "config.guest_agent",
            "Guest agent channel",
            match c.guest_agent {
                Some(choice) => on(choice),
                None => format!("Automatic ({})", on(agent_by_default(&c.guest)).to_lowercase()),
            },
            "A channel to the guest agent, which guest details, file transfer and time sync need. Automatic follows the Guest OS label.",
            Devices,
            true,
        ),
        row(
            "config.rng",
            "Random number generator",
            on(c.rng),
            "A VirtIO device that gives the guest random numbers from this computer, so it need not wait for its own at start. A guest without its driver ignores it.",
            Devices,
            true,
        ),
        row(
            "config.watchdog",
            "Guest watchdog",
            on(c.watchdog),
            "Restarts an x86 QEMU disk guest if its armed watchdog stops receiving a heartbeat. Needs a driver and service inside the guest. Off by default. No watchdog during an installer boot or a live ISO session.",
            Devices,
            false,
        ),
        row(
            "config.gpu_partition",
            "GPU partition",
            on(c.gpu_partition),
            "A share of this computer's GPU for a Windows 10 or 11 guest, through Hyper-V GPU partitioning. Windows hosts only.",
            Devices,
            false,
        ),
        row(
            "config.usb_devices",
            "USB devices",
            if c.usb_devices.is_empty() {
                "None".into()
            } else {
                c.usb_devices.iter().map(boxcraft_model::UsbDevice::display_name).collect::<Vec<_>>().join(", ")
            },
            "Host USB devices attached when this QEMU disk guest starts on Linux x86-64. Missing, blocked or already-held devices warn without stopping the start. Live attach and detach also work while the guest runs.",
            Devices,
            true,
        ),
        row(
            "config.autostart",
            "Start when BoxCraft opens",
            on(c.autostart),
            "Starts this machine in the background when the BoxCraft desktop opens.",
            General,
            true,
        ),
        row(
            "config.guest_reset",
            "On guest reset",
            c.guest_reset.label().into(),
            "Whether a QEMU disk guest restarts or powers off when it resets. Installer restarts are unchanged.",
            General,
            false,
        ),
        row(
            "config.disk_serial",
            "System disk serial",
            if c.disk_serial.is_empty() { "Controller default".into() } else { c.disk_serial.clone() },
            "The serial a QEMU guest sees for its system disk. Only used on a disk boot. Set it with --disk-serial; the default leaves the controller's serial unchanged.",
            Devices,
            false,
        ),
        row(
            "config.boot_menu",
            "Firmware boot menu",
            c.boot_menu.label().into(),
            "Show or hide the firmware boot menu for an x86 QEMU disk guest. Default keeps the menu available. Installer starts and the device order do not change.",
            General,
            false,
        ),
        row(
            "config.boot_order",
            "Boot order",
            c.boot_order.label().into(),
            "Optical first tries the attached ISO before the system disk on ordinary x86 QEMU starts. Without an ISO, the disk starts as usual. Installer and floppy starts do not change.",
            General,
            false,
        ),
        row(
            "config.keep_running_on_close",
            "Keep running on close",
            on(c.keep_running_on_close),
            "Leaves the guest running when the BoxCraft window closes, without asking.",
            General,
            true,
        ),
        row(
            "config.host_sleep",
            "When host sleeps",
            c.host_sleep.label().into(),
            "Pause pauses this running guest when `boxcraft-cli host-sleep prepare` runs and resumes it on `host-sleep resume`. Never forces power off.",
            General,
            true,
        ),
        row(
            "config.idle_pause_minutes",
            "Pause when idle",
            match c.idle_pause_minutes {
                None => "Off".into(),
                Some(1) => "1 minute".into(),
                Some(m) => format!("{m} minutes"),
            },
            "Pauses a running persistent guest in the desktop after this much console inactivity and wakes it automatically on use. Off by default and never forces power off.",
            General,
            false,
        ),
        row(
            "config.clock",
            "Hardware clock",
            c.clock.label().into(),
            "What the guest's clock reads when it starts. Linux expects UTC and Windows expects local time.",
            System,
            true,
        ),
        row(
            "config.architecture",
            "Architecture",
            match c.architecture {
                Architecture::Native => "Native (the same as the computer BoxCraft runs on)".into(),
                other => other.label().into(),
            },
            "The kind of processor the guest sees. An attached disk fixes it.",
            System,
            false,
        ),
        row(
            "config.firmware",
            "Firmware",
            match c.firmware {
                Firmware::Auto => "Automatic (chosen when the disk is created)".into(),
                other => other.label().into(),
            },
            "The software that starts the guest: the older BIOS, or UEFI. An attached disk fixes it.",
            System,
            false,
        ),
        row(
            "config.machine_type",
            "Machine type",
            match c.machine_type {
                MachineType::Auto => match c.architecture.resolved() {
                    Architecture::Aarch64 => "Automatic (virt)".into(),
                    _ if c.legacy_pc() => "Automatic (i440FX)".into(),
                    _ => "Automatic (Q35)".into(),
                },
                other => other.label().into(),
            },
            "Chipset for an x86-64 QEMU disk guest: Q35 (modern PCIe/SATA, required for Secure Boot, no legacy IDE) or i440FX (legacy PC with IDE ports, no built-in SATA or Secure Boot). 32-bit x86 uses i440FX and Arm64 uses virt.",
            System,
            false,
        ),
        row(
            "config.cpus",
            "Virtual CPUs",
            c.cpus.to_string(),
            "How many processor cores the guest gets.",
            System,
            false,
        ),
        row(
            "config.processor.sockets",
            "Sockets",
            sockets,
            "How many processors the virtual CPUs are split across evenly.",
            System,
            true,
        ),
        row(
            "config.processor.threads",
            "Threads per core",
            c.processor.threads.to_string(),
            "Hardware threads per virtual core (1 or 2). Sockets times threads must divide virtual CPUs evenly.",
            System,
            true,
        ),
        row(
            "config.cpu_priority",
            "CPU scheduling priority",
            c.cpu_priority.label().into(),
            "Unprivileged host scheduling priority for QEMU on Linux and macOS (Normal, Low, or Idle).",
            System,
            true,
        ),
        row(
            "config.cpu_affinity",
            "Host CPU affinity",
            cpu_affinity,
            "Host logical CPUs to pin QEMU and its vCPU threads to on Linux, or Automatic to let the kernel place them.",
            System,
            true,
        ),
        row(
            "config.processor.model",
            "CPU model",
            match &c.processor.model {
                _ if emulated_x86 => c.processor.model.emulated_label().into(),
                CpuModel::HostModel => match get_cpu().host_model.as_deref() {
                    Some(resolved) => format!("Copy host CPU (host-model → {resolved})"),
                    None => c.processor.model.label().into(),
                },
                model => model.label().into(),
            },
            if emulated_x86 {
                "Emulator maximum uses the features QEMU provides. Baseline uses a fixed Nehalem CPU with NX. Named models pick a specific QEMU CPU definition."
            } else {
                "Host passthrough shows this computer's processor directly. Copy host CPU (host-model) chooses the closest migratable named QEMU model. Baseline is a fixed older Intel model, or pick any runnable model reported by QEMU."
            },
            System,
            !emulated_x86,
        ),
        row(
            "config.processor.mitigations",
            "CPU security mitigations",
            on(c.processor.mitigations),
            "Add available host x86 CPU security flaw mitigation flags (such as spec-ctrl, ssbd and md-clear) to the guest CPU on the next start.",
            System,
            true,
        ),
        row(
            "config.processor.nested",
            "Nested virtualization",
            match c.processor.nested {
                None => "Follows the CPU model",
                Some(true) => "Exposed",
                Some(false) => "Hidden",
            }
            .into(),
            "Whether the guest can run virtual machines of its own.",
            System,
            true,
        ),
        row(
            "config.memory_mib",
            "Memory",
            memory(c.memory_mib),
            "How much of this computer's memory the guest gets while it runs.",
            System,
            false,
        ),
        row(
            "config.disk_controller",
            "Disk controller",
            c.disk_controller.label().into(),
            "Where a 64-bit guest finds its disks. IDE is for systems that only look on IDE ports. VirtIO block and NVMe need the guest's driver for them and leave the CD on SATA.",
            Storage,
            true,
        ),
        row(
            "config.balloon",
            "Memory balloon",
            on(c.balloon),
            "Lets the console lower the running guest's memory and give it back.",
            System,
            true,
        ),
        row(
            "config.overcommit",
            "Start without enough free memory",
            allowed(c.overcommit),
            "Whether the machine may start when this computer has less free memory than the guest is given.",
            System,
            false,
        ),
        row(
            "config.tpm",
            "TPM 2.0 device",
            on(c.tpm),
            "A security chip for the guest. Windows 11 asks for one.",
            Security,
            true,
        ),
        row(
            "config.secure_boot",
            "Secure Boot",
            // Whose keys are enrolled is read from the variables template the setting starts from.
            match boxcraft_host::secure_boot_microsoft(c) {
                Some(true) => format!("{}, with Microsoft's keys enrolled", c.secure_boot.label()),
                Some(false) => format!("{}, with keys enrolled that are not Microsoft's", c.secure_boot.label()),
                None => c.secure_boot.label().into(),
            },
            "Whether the firmware refuses boot loaders that are not signed. It needs UEFI.",
            Security,
            true,
        ),
        row(
            "config.serial",
            "Serial port",
            c.serial.label().into(),
            "One serial port, written to a log file or offered to a local program through a socket.",
            Ports,
            true,
        ),
        row(
            "config.sound",
            "Sound",
            on(c.sound),
            "Plays the guest's sound on this computer. Microphone input stays off unless separately enabled below.",
            Sound,
            true,
        ),
        row(
            "config.sound_model",
            "Sound model",
            c.sound_model.label().into(),
            "Default keeps the engine's usual sound card. AC97 is an optional legacy card for x86 or x86-64 QEMU disk guests. Used only while Sound is on.",
            Sound,
            true,
        ),
        row(
            "config.microphone",
            "Microphone",
            if c.microphone { "Shared with guest".into() } else { "Off".into() },
            "Opt-in host microphone input for a QEMU disk guest (requires Sound). Off by default; turn off and restart the guest to revoke.",
            Sound,
            true,
        ),
        row(
            "config.display",
            "Display adapter",
            c.display.label().into(),
            "The graphics card the guest sees. Automatic gives 64-bit guests VirtIO and 32-bit guests Standard VGA. VirtIO 3D draws with a GPU of this computer.",
            Display,
            true,
        ),
        row(
            "config.render_node",
            "Render node",
            c.render_node.clone().unwrap_or_else(|| "Automatic".into()),
            "The GPU of this computer a VirtIO 3D display draws with. Automatic uses the boot GPU's.",
            Display,
            true,
        ),
        row(
            "config.vram_mib",
            "Video memory (VRAM)",
            c.vram_mib.map_or_else(|| "Automatic".into(), memory),
            "Per-VM video memory or VirtIO GPU host-memory budget in MiB. Standard VGA takes 16–256 MiB; VirtIO takes 16–4096 MiB.",
            Display,
            true,
        ),
        row(
            "config.monitors",
            "Monitors",
            c.monitors.to_string(),
            "How many screens the guest has, 1 or 2.",
            Display,
            true,
        ),
        row(
            "config.disk_gib",
            "Disk capacity",
            match &machine.disk {
                Some(_) => format!("{} GiB", c.disk_gib),
                None => format!("{} GiB planned, no disk created yet", c.disk_gib),
            },
            "The size the guest sees. The file on this computer grows only as the guest writes to it.",
            Storage,
            false,
        ),
        row(
            "data_disks",
            "Data disks",
            list(machine.data_disks.iter().map(|disk| format!("{} GiB", disk.gib)).collect()),
            "Extra empty disks beside the system disk. Add or remove one in Settings.",
            Storage,
            true,
        ),
        row(
            "config.network",
            "Network",
            c.network.label().into(),
            match c.network {
                Mode::Disconnected => "The guest has no network adapter.",
                Mode::Nat => "The guest reaches the internet and the local network through this computer.",
                Mode::HostOnly => {
                    "No internet or local network. This computer reaches the guest through port forwarding."
                }
                Mode::Internal => "A private network shared only with other running Internal guests of this library.",
                Mode::Bridged => {
                    "The guest joins the local network directly, through the host bridge, tap device or External virtual switch named in Bridge."
                }
                Mode::Named => {
                    "The guest attaches to the library-defined virtual network named in Virtual network, using its mode, subnet, DHCP and isolation rules."
                }
            },
            Network,
            false,
        ),
        row(
            "config.bridge",
            "Bridge",
            if c.bridge.is_empty() { "None chosen".into() } else { c.bridge.clone() },
            "What a Bridged guest joins: a host bridge or tap device on Linux, an External virtual switch on Windows.",
            Network,
            false,
        ),
        row(
            "config.virtual_network",
            "Virtual network",
            if c.virtual_network.is_empty() { "None chosen".into() } else { c.virtual_network.clone() },
            "The named virtual network from this library that the machine attaches to when Network is set to Named network.",
            Network,
            false,
        ),
        row(
            "config.network_card",
            "Network card",
            c.network_card.label().into(),
            "The network card the guest sees. AMD PCnet is for systems from before about 2001.",
            Network,
            true,
        ),
        row(
            "config.network_delay_ms",
            "Hold packets",
            match c.network_delay_ms {
                0 => "Off".into(),
                ms => format!("Every {ms} ms"),
            },
            "Holds the guest's network packets and releases them together, to try software on a slow connection.",
            Network,
            true,
        ),
        row(
            "forwards",
            "Port forwarding",
            list(
                machine
                    .forwards
                    .iter()
                    .map(|f| {
                        let protocol = f.protocol.to_string().to_uppercase();
                        format!("{protocol} port {} on this computer to guest port {}", f.host_port, f.guest_port)
                    })
                    .collect(),
            ),
            "Ports on this computer that lead to a service inside the guest.",
            Forwarding,
            true,
        ),
        row(
            "shares",
            "Shared folders",
            list(
                machine
                    .shares
                    .iter()
                    .map(|s| {
                        format!("{} ({}) as “{}”", s.path, if s.read_only { "read-only" } else { "writable" }, s.tag)
                    })
                    .collect(),
            ),
            "Folders of this computer that the guest can mount.",
            Shares,
            false,
        ),
        row(
            "config.remote_display",
            "Remote display",
            match &c.remote_display {
                None => "Off".into(),
                Some(remote) if remote.exposed() => {
                    format!("On, port {} at {}, which other computers can reach", remote.port, remote.address())
                }
                Some(remote) => format!("On, port {}, for this computer only", remote.port),
            },
            "Lets a VNC program see and control the guest's screen while it runs. The protection is weak.",
            RemoteDisplay,
            true,
        ),
        row(
            "config.auto_snapshots",
            "Automatic snapshots",
            match c.auto_snapshots {
                0 => "Off".into(),
                keep => format!("Keeps the newest {keep}"),
            },
            "A snapshot taken before each start from disk, so a bad change can be undone.",
            Snapshots,
            false,
        ),
        row(
            "id",
            "Machine ID",
            machine.id.to_string(),
            "How BoxCraft and its command line tell this machine from the others.",
            Fixed,
            false,
        ),
        row(
            "created",
            "Created",
            machine.created.map_or_else(|| "Not recorded".into(), utc_label),
            "When this machine was added to the library.",
            Fixed,
            false,
        ),
        row(
            "disk",
            "Disk ID",
            machine.disk.as_ref().map_or_else(|| "No disk created yet".into(), |disk| disk.id.to_string()),
            "Names the folder that holds this machine's disk.",
            Fixed,
            false,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_model::{Definition, MachineId};
    use serde_json::{Value, json};

    fn machine(config: Value) -> Machine {
        let mut value =
            json!({"id": MachineId::new_v4(), "config": Definition { name: "Lab".into(), ..Default::default() }});
        for (key, setting) in config.as_object().unwrap() {
            value["config"][key] = setting.clone();
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn every_saved_setting_is_described_and_a_change_to_it_shows() {
        // Every optional member set away from its default, so each one is written out.
        let full = machine(json!({
            "display": "virtio", "render_node": "/dev/dri/renderD129", "vram_mib": 512, "monitors": 2, "cpus": 4, "disk_controller": "ide", "machine_type": "pc", "clipboard": {"to_guest": true, "to_host": true, "automatic": true}, "serial": "log", "tpm": true,
            "firmware": "uefi", "architecture": "x86_64", "secure_boot": "capable", "auto_snapshots": 3,
            "processor": {"sockets": 2, "threads": 2, "nested": true, "model": "baseline", "mitigations": true}, "cpu_priority": "low", "cpu_affinity": [0, 1], "sound": true, "sound_model": "ac97", "balloon": true,
            "overcommit": true, "network_delay_ms": 20, "remote_display": {"port": 5901, "address": "0.0.0.0"},
            "notes": "n", "group": "g", "favorite": true, "autostart": true, "clock": "local",
            "keep_running_on_close": true, "host_sleep": "pause", "idle_pause_minutes": 15, "network_card": "pcnet", "guest_agent": false, "network": "nat",
            "usb_devices": [{"vendor": "1050", "product": "0407", "label": "Key"}],
        }));
        let one_min = machine(json!({"idle_pause_minutes": 1}));
        let one_row = describe(&one_min).into_iter().find(|r| r.key == "config.idle_pause_minutes").unwrap();
        assert_eq!(one_row.value, "1 minute");
        let plain = machine(json!({}));
        let (full_rows, plain_rows) = (describe(&full), describe(&plain));
        let mut paths = Vec::new();
        for (key, value) in serde_json::to_value(&full).unwrap()["config"].as_object().unwrap() {
            match value.as_object() {
                Some(members) => paths.extend(members.keys().map(|member| format!("config.{key}.{member}"))),
                None => paths.push(format!("config.{key}")),
            }
        }
        assert!(paths.len() > 30, "the fixture lost its members");
        for path in paths {
            let at = full_rows.iter().position(|row| row.holds(&path)).unwrap_or_else(|| panic!("{path} has no row"));
            // Name, guest, memory and capacity are the same in both machines.
            let same = serde_json::to_value(&plain).unwrap().pointer(&format!("/{}", path.replace('.', "/")))
                == serde_json::to_value(&full).unwrap().pointer(&format!("/{}", path.replace('.', "/")));
            assert_eq!(full_rows[at].value == plain_rows[at].value, same, "{path}");
        }
    }

    /// The page says what the guest gets, not which host BoxCraft runs on: the Arm board decides the disk and
    /// network devices, QEMU reads the agent channel on every host, and another engine reads none of them.
    #[cfg(qemu_host)]
    #[test]
    fn a_setting_is_called_unused_only_where_this_machine_does_not_get_it() {
        let here = |machine: &Machine, runner, key: &str| {
            describe_for(machine, runner).into_iter().find(|row| row.key == key).unwrap().here
        };
        let arm = machine(json!({"architecture": "aarch64", "guest": "Alpine Linux"}));
        let windows = machine(json!({"architecture": "aarch64", "guest": "Windows 11"}));
        let pc = machine(json!({"architecture": "x86_64"}));
        let old = machine(json!({"architecture": "x86"}));
        for runner in [Runner::Linux, Runner::Qemu] {
            let disk = |machine| here(machine, runner, "config.disk_controller");
            assert!(matches!(disk(&arm), Here::Instead(given) if given != arm.config.disk_controller.label()));
            assert!(matches!(disk(&windows), Here::Instead(given) if Here::Instead(given) != disk(&arm)));
            assert_eq!(disk(&pc), Here::Used);
            // A 32-bit PC has IDE ports whatever is saved.
            assert!(matches!(disk(&old), Here::Instead(_)));
            assert_eq!(here(&arm, runner, "config.machine_type"), Here::Instead("virt"));
            assert_eq!(here(&pc, runner, "config.machine_type"), Here::Used);
            assert_eq!(here(&old, runner, "config.machine_type"), Here::Used);
            assert_eq!(
                here(
                    &machine(json!({"architecture": "aarch64", "machine_type": "q35"})),
                    runner,
                    "config.machine_type"
                ),
                Here::Refused
            );
            assert_eq!(
                here(&machine(json!({"architecture": "x86", "machine_type": "q35"})), runner, "config.machine_type"),
                Here::Refused
            );
            assert_eq!(here(&arm, runner, "config.processor.mitigations"), Here::Unused);
            assert!(matches!(here(&arm, runner, "config.network_card"), Here::Instead(_)));
            assert_eq!(here(&pc, runner, "config.network_card"), Here::Used);
            for key in
                ["config.guest_agent", "config.clock", "config.display", "config.overcommit", "forwards", "config.name"]
            {
                assert_eq!(here(&arm, runner, key), Here::Used, "{key}");
            }
        }
        let native_pc = machine(json!({"architecture": "x86_64", "machine_type": "q35"}));
        assert_eq!(here(&native_pc, Runner::Native, "config.machine_type"), Here::Unused);
        assert_eq!(here(&native_pc, Runner::Native, "config.processor.mitigations"), Here::Unused);
        let q35_row =
            describe_for(&native_pc, Runner::Linux).into_iter().find(|r| r.key == "config.machine_type").unwrap();
        assert_eq!(q35_row.value, "Q35");
        let arm_auto = describe_for(&arm, Runner::Linux).into_iter().find(|r| r.key == "config.machine_type").unwrap();
        assert_eq!(arm_auto.value, "Automatic (virt)");
        let old_auto = describe_for(&old, Runner::Linux).into_iter().find(|r| r.key == "config.machine_type").unwrap();
        assert_eq!(old_auto.value, "Automatic (i440FX)");
        let host_model_vm =
            machine(json!({"architecture": "x86_64", "processor": {"model": "host-model", "mitigations": true}}));
        let model_row = describe_for(&host_model_vm, Runner::Linux)
            .into_iter()
            .find(|r| r.key == "config.processor.model")
            .unwrap();
        assert!(model_row.value.contains("Copy host CPU"), "{}", model_row.value);
        let mit_row = describe_for(&host_model_vm, Runner::Linux)
            .into_iter()
            .find(|r| r.key == "config.processor.mitigations")
            .unwrap();
        assert_eq!(mit_row.value, "On");
        // Named/HostModel and enabled mitigations match the launch requirement when the CPU probe fails.
        let named_vm =
            machine(json!({"architecture": "x86_64", "processor": {"model": "Nehalem", "mitigations": true}}));
        let emulated_x86_64 = crate::emulates(&named_vm.config);
        let failed = crate::HostCpuReport::default();
        let failed_rows = describe_for_with_cpu_report(&named_vm, Runner::Linux, Some(&failed));
        assert_eq!(failed_rows.iter().find(|r| r.key == "config.processor.model").unwrap().here, Here::Refused);
        assert_eq!(
            failed_rows.iter().find(|r| r.key == "config.processor.mitigations").unwrap().here,
            if emulated_x86_64 { Here::Unused } else { Here::Refused }
        );
        let ready = crate::HostCpuReport {
            supported: true,
            mitigations_probed: true,
            host_model: Some("Nehalem".into()),
            models: vec![crate::CpuDefinition {
                name: "Nehalem".into(),
                runnable: true,
                unavailable_features: Vec::new(),
                migration_safe: true,
                deprecated: false,
                alias_of: None,
            }],
            ..Default::default()
        };
        let ready_rows = describe_for_with_cpu_report(&named_vm, Runner::Linux, Some(&ready));
        assert_eq!(ready_rows.iter().find(|r| r.key == "config.processor.model").unwrap().here, Here::Used);
        assert_eq!(
            ready_rows.iter().find(|r| r.key == "config.processor.mitigations").unwrap().here,
            if emulated_x86_64 { Here::Unused } else { Here::Used }
        );
        // Another engine reads none of QEMU's settings, and the board's devices are not claimed for it.
        let mac_guest = machine(json!({"guest": "macOS 27", "sound": true}));
        assert_eq!(
            Runner::of(&mac_guest.config),
            if cfg!(target_os = "linux") { Runner::Linux } else { Runner::Native }
        );
        assert_eq!(Runner::select(false, &mac_guest.config, || true), Runner::Native);
        assert_eq!(Runner::select(false, &pc.config, || true), Runner::Qemu);
        assert_eq!(Runner::select(false, &pc.config, || false), Runner::Native);
        assert!(native_sound_used(true, &mac_guest.config));
        assert!(!native_sound_used(true, &arm.config));
        assert!(!native_sound_used(false, &mac_guest.config));
        let native_mac_sound =
            if cfg!(all(target_os = "macos", target_arch = "aarch64")) { Here::Used } else { Here::Unused };
        assert_eq!(here(&mac_guest, Runner::Native, "config.sound"), native_mac_sound);
        assert_eq!(here(&mac_guest, Runner::Native, "config.microphone"), Here::Unused);
        assert_eq!(here(&arm, Runner::Native, "config.sound"), Here::Unused);
        assert_eq!(here(&arm, Runner::Native, "config.microphone"), Here::Unused);
        for key in ["config.guest_agent", "config.disk_controller", "config.network_card", "config.balloon"] {
            assert_eq!(here(&arm, Runner::Native, key), Here::Unused, "{key}");
        }
        assert_eq!(here(&arm, Runner::Native, "config.name"), Here::Used);
        assert_eq!(here(&arm, Runner::Native, "config.overcommit"), Here::Used);
        // Host-only is read by QEMU on every host where QEMU runs disks.
        assert_eq!(here(&machine(json!({"network": "host-only"})), Runner::Qemu, "config.network"), Here::Used);
        // What only Linux gives a QEMU guest so far: unused while off, and in the way of a start while on.
        let balloon = machine(json!({"architecture": "x86_64", "balloon": true}));
        assert_eq!(here(&balloon, Runner::Linux, "config.balloon"), Here::Used);
        let shared =
            machine(json!({"clipboard": {"to_guest": true, "to_host": false}, "sound": true, "microphone": true}));
        let sound_on_qemu =
            if cfg!(any(target_os = "linux", target_os = "macos")) { Here::Used } else { Here::Refused };
        assert_eq!(here(&shared, Runner::Qemu, "config.sound"), sound_on_qemu);
        assert_eq!(here(&shared, Runner::Qemu, "config.microphone"), sound_on_qemu);
        if cfg!(not(target_os = "linux")) {
            assert_eq!(here(&balloon, Runner::Qemu, "config.balloon"), Here::Refused);
            assert_eq!(here(&pc, Runner::Qemu, "config.balloon"), Here::Unused);
            // The clipboard members belong to the one feature, which a Mac's QEMU also gives.
            let clipboard = if cfg!(target_os = "macos") { Here::Used } else { Here::Refused };
            assert_eq!(here(&shared, Runner::Qemu, "config.clipboard.to_host"), clipboard);
            // NAT is read. Internal and Bridged are refused on non-Linux QEMU hosts.
            assert_eq!(here(&pc, Runner::Qemu, "config.network"), Here::Used);
            assert_eq!(here(&machine(json!({"network": "internal"})), Runner::Qemu, "config.network"), Here::Refused);
            assert_eq!(
                here(&machine(json!({"network": "bridged", "bridge": "en0"})), Runner::Qemu, "config.network"),
                Here::Refused
            );
        }
        // On non-Linux QEMU runners, 3D display adapters, Bridged networking, and exposed nested virtualization
        // are refused at start and must be reported as refused regardless of the test host OS.
        #[cfg(qemu_host)]
        {
            let empty = crate::HostCpuReport::default();
            assert_eq!(
                qemu_reads(&machine(json!({"display": "virgl"})), false, "config.display", || &empty),
                Here::Refused
            );
            assert_eq!(
                qemu_reads(&machine(json!({"display": "venus"})), false, "config.display", || &empty),
                Here::Refused
            );
            assert_eq!(
                qemu_reads(&machine(json!({"display": "virtio"})), false, "config.display", || &empty),
                Here::Used
            );
            assert_eq!(
                qemu_reads(&machine(json!({"network": "bridged", "bridge": "en0"})), false, "config.network", || {
                    &empty
                }),
                Here::Refused
            );
            assert_eq!(nested_here(false, Some(true)), Here::Refused);
            assert_eq!(nested_here(false, Some(false)), Here::Unused);
            assert_eq!(nested_here(false, None), Here::Unused);
            assert_eq!(nested_here(true, Some(true)), Here::Used);
            assert_eq!(nested_here(true, None), Here::Used);
        }
        assert!(Here::Refused.note().is_some() && Here::Instead("x").note().is_some() && Here::Used.note().is_none());
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn mac_qemu_explains_the_emulated_x86_64_cpu_model_and_not_nesting() {
        let config = machine(json!({"architecture":"x86_64", "processor":{"model":"baseline"}}));
        let settings = describe_for(&config, Runner::Qemu);
        let model = settings.iter().find(|setting| setting.key == "config.processor.model").unwrap();
        assert_eq!(
            (model.here, model.linux_only, model.value.as_str()),
            (Here::Used, false, "Baseline (Nehalem, with NX)")
        );
        let nested = settings.iter().find(|setting| setting.key == "config.processor.nested").unwrap();
        assert_eq!(nested.here, Here::Unused);
    }

    #[test]
    fn automatic_clipboard_sync_is_described_as_apples_framework_ignoring_it() {
        // A QEMU disk keeps the manual-only explanation; an Apple-managed disk does not,
        // because the framework shares automatically there whatever the choice says.
        assert!(automatic_clipboard_about(Runner::Linux).contains("Devices commands"));
        assert!(automatic_clipboard_about(Runner::Qemu).contains("Devices commands"));
        let native = automatic_clipboard_about(Runner::Native);
        if cfg!(target_os = "macos") {
            assert!(native.contains("whatever this says") && !native.contains("Devices commands"), "{native}");
        } else {
            // Hyper-V: no clipboard channel, and the row reads as unused here.
            assert!(native.contains("does nothing"), "{native}");
            let shared = machine(json!({"clipboard": {"to_guest": true, "to_host": true, "automatic": true}}));
            let rows = describe_for(&shared, Runner::Native);
            for key in ["config.clipboard.to_guest", "config.clipboard.to_host", "config.clipboard.automatic"] {
                let row = rows.iter().find(|row| row.key == key).unwrap();
                assert_eq!(row.here, Here::Unused, "{key}");
            }
        }
        // The row itself carries that explanation, for the configuration page and
        // `config --explain` alike.
        let rows = describe_for(&machine(json!({})), Runner::Native);
        let row = rows.iter().find(|row| row.key == "config.clipboard.automatic").unwrap();
        assert_eq!(row.about, automatic_clipboard_about(Runner::Native));
    }

    #[test]
    fn a_json_path_belongs_to_the_setting_that_holds_it() {
        let rows = describe(&machine(json!({})));
        let label = |path: &str| rows.iter().find(|row| row.holds(path)).map(|row| row.label);
        assert_eq!(label("forwards.host_port"), Some("Port forwarding"));
        assert_eq!(label("config.cpus"), Some("Virtual CPUs"));
        assert_eq!(label("disk.id"), Some("Disk ID"));
        // `config.disk_gib` is not a member of `disk`, and `config` alone names no single setting.
        assert_eq!(label("config.disk_gib"), Some("Disk capacity"));
        assert_eq!(label("config"), None);
    }

    #[cfg(qemu_host)]
    #[test]
    fn arm_ramfb_reports_vram_budget_as_unused_while_virtio_uses_it() {
        let arm_vga = machine(json!({
            "architecture": "aarch64",
            "firmware": "uefi",
            "display": "vga",
            "vram_mib": 64
        }));
        let arm_win = machine(json!({
            "architecture": "aarch64",
            "firmware": "uefi",
            "guest": "Windows 11",
            "vram_mib": 64
        }));
        let arm_virtio = machine(json!({
            "architecture": "aarch64",
            "firmware": "uefi",
            "display": "virtio",
            "vram_mib": 256
        }));
        let find = |m: &Machine, runner: Runner| {
            describe_for(m, runner).into_iter().find(|row| row.key == "config.vram_mib").unwrap().here
        };
        assert_eq!(find(&arm_vga, Runner::Linux), Here::Unused);
        assert_eq!(find(&arm_win, Runner::Qemu), Here::Unused);
        assert_eq!(find(&arm_virtio, Runner::Linux), Here::Used);
        assert_eq!(find(&arm_virtio, Runner::Qemu), Here::Used);
    }
}
