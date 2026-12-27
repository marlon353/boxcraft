use super::{action, caption, heading};
use boxcraft_engine::{
    Architecture, BootMenu, BootOrder, Clipboard, Clock, CpuModel, CpuPriority, DataDisk, Definition, DiskController,
    DisplayAdapter, Firmware, GuestReset, HostSleep, Machine, MachineId, MachineType, Manager, Network, NetworkCard,
    Place, Processor, Runner, SecureBoot, Serial, Setting, SetupPlan, SoundModel, Status, agent_by_default,
    describe_for_with_cpu_report, format_cpu_affinity, live_compatibility, parse_cpu_affinity,
};
use craft_behavior::{IconId, Selection, keyed};
use craft_theme::Variant;
use craft_theme::variant::Tone;
use craft_ui::buttons::Button;
use craft_ui::choice::Checkbox;
use craft_ui::contract::{
    Bind, Entry, Props as _, SelectMode, Show as _, ShowCollection as _, ShowContainer as _, Sizing, TooltipSpec,
};
use craft_ui::display::Text;
use craft_ui::form::{Field as FormField, FieldGroup};
use craft_ui::list::{List, ListRow};
use craft_ui::notices::Notice;
use craft_ui::pickers::ComboBox;
use craft_ui::runtime::access::Politeness;
use craft_ui::runtime::focus::FocusRequest;
use craft_ui::style::TypeRole;
use craft_ui::text::{SelectableText, TextField};
use egui::Ui;
use std::path::PathBuf;

// These are names for the VM definition, not promises of host compatibility.
const GUEST_OS: &[&str] = &[
    "Windows 11",
    "Windows 10",
    "Ubuntu",
    "Ubuntu Server",
    "Fedora",
    "Fedora Silverblue",
    "Debian",
    "Linux Mint",
    "Alpine Linux",
    "Arch Linux",
    "NixOS",
    "Rocky Linux",
    "openSUSE Leap",
    "openSUSE Tumbleweed",
    "Linux",
    "Android",
    "FreeBSD",
    "FreeDOS",
    "macOS",
    "Other",
];

/// The categories of Machine settings, in list order. Every host shows all of them: a category whose settings
/// this computer does not read says so instead of disappearing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Category {
    #[default]
    General,
    System,
    Display,
    Storage,
    Sound,
    Network,
    Ports,
    Devices,
    Shares,
    Security,
    Raw,
}

impl Category {
    const ALL: [Self; 10] = [
        Self::General,
        Self::System,
        Self::Display,
        Self::Storage,
        Self::Sound,
        Self::Network,
        Self::Ports,
        Self::Devices,
        Self::Shares,
        Self::Security,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::System => "System",
            Self::Display => "Display",
            Self::Storage => "Storage",
            Self::Sound => "Sound",
            Self::Network => "Network",
            Self::Ports => "Serial port",
            Self::Devices => "Devices",
            Self::Shares => "Shared folders",
            Self::Security => "Security",
            Self::Raw => "Raw",
        }
    }

    /// The category that changes a setting, or leads to the page that does. Nothing changes a fixed one.
    fn of(place: Place) -> Option<Self> {
        Some(match place {
            Place::General => Self::General,
            Place::System => Self::System,
            Place::Display | Place::RemoteDisplay => Self::Display,
            Place::Storage | Place::Snapshots => Self::Storage,
            Place::Sound => Self::Sound,
            Place::Network | Place::Forwarding => Self::Network,
            Place::Ports => Self::Ports,
            Place::Devices => Self::Devices,
            Place::Shares => Self::Shares,
            Place::Security => Self::Security,
            Place::Fixed => return None,
        })
    }
}

/// A page of its own that a category leads to. Its editing stays on that page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Linked {
    Forwarding,
    Shares,
    RemoteDisplay,
    Snapshots,
    Encryption,
    VirtualNetworks,
}

impl Linked {
    /// The page that changes a setting Settings itself only shows.
    fn of(place: Place) -> Option<Self> {
        match place {
            Place::Forwarding => Some(Self::Forwarding),
            Place::Shares => Some(Self::Shares),
            Place::RemoteDisplay => Some(Self::RemoteDisplay),
            Place::Snapshots => Some(Self::Snapshots),
            _ => None,
        }
    }
}

/// What Settings shows of those pages, read when it opens and again when one of them saves or closes.
#[derive(Default)]
struct Links {
    /// Their saved settings in plain words, as the Configuration page says them.
    rows: Vec<Setting>,
    /// Whether the system disk is encrypted. None without a disk, or when its header cannot be read.
    encrypted: Option<bool>,
    /// The pages this machine can open now, as the Machine menu offers them.
    open: Vec<Linked>,
    /// Why this host does not forward ports for this machine. None where it does.
    no_forwarding: Option<String>,
}

/// A field that Save changes can refuse, named by the member of the definition it edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Field {
    Name,
    Guest,
    Group,
    Notes,
    Cpus,
    Sockets,
    CpuModel,
    MachineType,
    CpuAffinity,
    Memory,
    Disk,
    NetworkDelay,
    VirtualNetwork,
    SecureBoot,
}

impl Field {
    /// The field that edits a member of the definition, such as `config.cpus`, as the engine names it. None for a
    /// member no field of Settings edits.
    pub(super) fn of(setting: &str) -> Option<Self> {
        Some(match setting {
            "config.name" => Self::Name,
            "config.guest" => Self::Guest,
            "config.group" => Self::Group,
            "config.notes" => Self::Notes,
            "config.cpus" => Self::Cpus,
            "config.processor.sockets" | "config.processor.threads" => Self::Sockets,
            "config.processor.model" => Self::CpuModel,
            "config.machine_type" => Self::MachineType,
            "config.cpu_affinity" => Self::CpuAffinity,
            "config.memory_mib" => Self::Memory,
            "config.disk_gib" => Self::Disk,
            "config.network_delay_ms" => Self::NetworkDelay,
            "config.virtual_network" => Self::VirtualNetwork,
            "config.secure_boot" => Self::SecureBoot,
            _ => return None,
        })
    }

    fn category(self) -> Category {
        match self {
            Self::Name | Self::Guest | Self::Group | Self::Notes => Category::General,
            Self::Cpus | Self::Sockets | Self::CpuModel | Self::MachineType | Self::CpuAffinity | Self::Memory => {
                Category::System
            }
            Self::Disk => Category::Storage,
            Self::NetworkDelay | Self::VirtualNetwork => Category::Network,
            Self::SecureBoot => Category::Security,
        }
    }
}

/// Why Save changes was refused, and the field it is about. One about no field is shown above Save changes.
#[derive(Debug)]
pub(super) struct Refused {
    pub message: String,
    pub field: Option<Field>,
}

impl Refused {
    fn at(field: Field, message: impl Into<String>) -> Self {
        Self { message: message.into(), field: Some(field) }
    }
}

impl From<String> for Refused {
    fn from(message: String) -> Self {
        Self { message, field: None }
    }
}

impl From<boxcraft_engine::Error> for Refused {
    fn from(error: boxcraft_engine::Error) -> Self {
        Self { field: error.setting().and_then(Field::of), message: error.to_string() }
    }
}

/// The last refusal of Save changes, and whether its field still has to take the keyboard focus.
#[derive(Default)]
struct Problem {
    refused: Option<Refused>,
    focus: bool,
}

impl Problem {
    /// The message to show beside `field`, if the refusal is about it.
    fn about(&self, field: Field) -> Option<&str> {
        self.refused.as_ref().filter(|refused| refused.field == Some(field)).map(|refused| refused.message.as_str())
    }

    /// Whether `field` takes the focus in this pass. It asks once.
    fn focus(&mut self, field: Field) -> bool {
        let take = self.focus && self.about(field).is_some();
        self.focus &= !take;
        take
    }

    /// The field was edited: its message no longer describes it.
    fn edited(&mut self, field: Field, changed: bool) {
        if changed && self.about(field).is_some() {
            self.refused = None;
        }
    }
}

/// The category list's column. The widest label, Shared folders, fits on one line.
const CATEGORY_LIST_WIDTH: f32 = 148.;

/// Ends the line about a setting this computer does not read.
/// What a Hyper-V disk does with the saved TPM and Secure Boot.
const HYPERV_SECURITY: &str = "On this computer a Hyper-V disk on a UEFI machine starts with the saved TPM and Secure Boot. Enforcing uses Microsoft's Windows template for a Windows guest and the Microsoft UEFI Certificate Authority template for others, and Supported, not enforcing is refused. The TPM is new at every start, so turn off BitLocker device encryption in the guest or keep its recovery key. Disk encryption is offered for QEMU disk guests on Linux x86-64. Use the optional Raw tab in Machine settings or boxcraft-cli edit to change these settings.";
/// Said at the top of Settings while the machine's guest runs.
const RUNNING: &str = "This machine is running. Group, notes, favorite and the starting and closing choices can be changed now. The rest shows what is saved: power off the machine first to change it.";
const ELSEWHERE: &str = "This computer keeps what is saved and does not use it. Use the optional Raw tab in Machine settings or boxcraft-cli edit to change it.";

pub struct Editor {
    pub id: Option<MachineId>,
    pub iso: Option<PathBuf>,
    /// A new macOS guest: what Apple's framework said about its restore image, asked off the frame loop.
    macos: Option<crate::macos::MacosPlan>,
    macos_job: Option<std::sync::mpsc::Receiver<Result<crate::macos::MacosPlan, String>>>,
    /// The image in drive A: and whether the guest may write to it. Linux disk guests only.
    pub floppy: Option<(PathBuf, bool)>,
    pub(super) saved_floppy: Option<(PathBuf, bool)>,
    iso_boot_modes: Option<(bool, bool)>,
    pub fixed_disk: bool,
    /// The machine's guest runs. Only what the engine lets a running guest change is editable; the rest shows
    /// its saved value.
    pub running: bool,
    /// The disk that exists belongs to QEMU: it can grow, and on a Mac shares no clipboard.
    pub qemu_disk: bool,
    /// QEMU runs this machine's disk on this computer, or would run the disk it gets, read when Settings
    /// opens. Off Linux it decides the TPM and the QEMU-only network modes.
    pub runs_on_qemu: bool,
    /// Cached QEMU disk-availability check for a diskless draft on Apple silicon, keyed by `(architecture, firmware)`.
    qemu_probe: Option<((Architecture, Firmware), bool)>,
    /// Why a start from this machine's disk has no serial port here, read when Settings opens. None where it has one.
    pub no_serial_port: Option<String>,
    /// Why this machine cannot have data disks here, read when Settings opens. None where it can.
    pub no_data_disks: Option<String>,
    /// Why this machine has no floppy drive here, read when Settings opens. None where it has one.
    pub no_floppy: Option<String>,
    /// Why a start from this machine's disk has no remote display here, read when Settings opens.
    pub no_remote_display: Option<String>,
    /// Whether this computer keeps the chosen disc for the next starts, read when Settings opens.
    pub kept_disc: bool,
    /// Folder and host bytes of the attached disk, read when Settings opens.
    pub disk_usage: Option<(PathBuf, u64)>,
    /// Data disks as the library holds them. Adding and removing one is its own operation, not part of Save.
    pub data_disks: Vec<DataDisk>,
    pub data_disk_limit: usize,
    new_data_disk: String,
    confirm_data_disk: Option<MachineId>,
    hint: String,
    expanded: bool,
    category: Category,
    pub(super) raw: Option<Result<Box<crate::raw::Raw>, String>>,
    raw_visible: bool,
    /// Normalized definition captured when Settings opened, for dirty and non-live edit detection.
    opening: Option<Definition>,
    problem: Problem,
    links: Links,
    suggested: Definition,
    name: String,
    guest: String,
    guest_options: Vec<Entry<String>>,
    guest_overridden: bool,
    cpus: String,
    memory: String,
    disk: String,
    network: Network,
    architecture: Architecture,
    firmware: Firmware,
    display: DisplayAdapter,
    /// The host render node a 3D display draws with. None lets BoxCraft pick at start.
    render_node: Option<String>,
    /// Per-VM VRAM / VirtIO GPU host-memory budget in MiB. None keeps QEMU's adapter default.
    vram_mib: Option<u32>,
    /// Whether a 3D display can start here, read when the Display page first needs it.
    readiness_3d: Option<boxcraft_engine::Readiness3d>,
    monitors: u8,
    clipboard: Clipboard,
    auto_snapshots: u8,
    tpm: bool,
    /// Why this host cannot serve a TPM it offers, read once when the settings open.
    tpm_missing: Option<String>,
    secure_boot: SecureBoot,
    /// The saved setting. A machine with a disk needs a new variables file to leave it.
    secure_boot_saved: SecureBoot,
    /// The user agreed to that new variables file.
    pub replace_variables: bool,
    /// Why this host has no firmware for Supported and for Enforcing, for x86-64 and then for Arm64,
    /// read once when the settings open.
    secure_boot_missing: [[Option<String>; 2]; 2],
    /// Whether the enforcing variables template holds Microsoft's keys, for x86-64 and then for Arm64.
    secure_boot_microsoft: [bool; 2],
    sockets: String,
    processor: Processor,
    named_cpu_model: String,
    cpu_model_options: Option<Vec<Entry<String>>>,
    /// Host QEMU CPU model discovery report loaded asynchronously off the UI thread.
    cpu_report: Option<boxcraft_engine::HostCpuReport>,
    cpu_probe: Option<std::sync::mpsc::Receiver<boxcraft_engine::HostCpuReport>>,
    cpu_priority: CpuPriority,
    cpu_affinity: String,
    serial: Serial,
    sound: bool,
    sound_model: SoundModel,
    microphone: bool,
    balloon: bool,
    overcommit: bool,
    network_delay: String,
    /// What a Bridged guest joins, by name.
    bridge: String,
    /// What this host offers a Bridged guest, read when the Network page first needs it and on Check again.
    bridging: Option<boxcraft_engine::Bridging>,
    /// Named virtual network selected when `network == Network::Named`.
    virtual_network: String,
    /// Library-defined virtual networks offered to the machine, refreshed when Settings or Virtual networks changes.
    pub virtual_networks: Vec<boxcraft_engine::VirtualNetwork>,
    /// Carried through unchanged. It is edited on the Remote display page.
    remote_display: Option<boxcraft_engine::RemoteDisplay>,
    notes: String,
    group: String,
    favorite: bool,
    autostart: bool,
    clock: Clock,
    keep_running_on_close: bool,
    host_sleep: HostSleep,
    idle_pause_minutes: Option<u16>,
    guest_reset: GuestReset,
    watchdog: bool,
    boot_menu: BootMenu,
    boot_order: BootOrder,
    network_card: NetworkCard,
    disk_controller: DiskController,
    machine_type: MachineType,
    /// None follows the guest label, as the saved definition does.
    guest_agent: Option<bool>,
    rng: bool,
    gpu_partition: bool,
    /// What Hyper-V reports about GPU partitioning, read once when the settings open on Windows.
    gpu_report: Option<boxcraft_engine::gpu_partition::GpuPartitioning>,
    /// Saved host USB passthrough rules attached at disk start on Linux x86-64.
    usb_devices: Vec<boxcraft_engine::UsbDevice>,
    /// Detected host USB devices populated when the user scans on Settings → Devices.
    host_usb: Option<Vec<boxcraft_engine::Device>>,
}

pub enum Event {
    ChooseIso,
    ChooseFloppy,
    RevealDisk,
    AddDataDisk(u32),
    RemoveDataDisk(MachineId),
    Catalog,
    /// Show a page of its own over Settings. Settings comes back, with its unsaved edits, when the page closes.
    Open(Linked),
    Save(Option<AfterSave>),
    SaveRaw(String),
    Cancel,
}

#[derive(Clone, Copy)]
pub(super) enum AfterSave {
    Start,
    ReviewInstall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BootOffer {
    None,
    Live,
    LiveAndInstall,
    /// Install only, as for macOS.
    Install,
}

impl Editor {
    pub fn new(id: Option<MachineId>, config: Definition) -> Self {
        let mut editor = Self {
            id,
            iso: None,
            macos: None,
            macos_job: None,
            floppy: None,
            saved_floppy: None,
            iso_boot_modes: None,
            fixed_disk: false,
            running: false,
            qemu_disk: false,
            runs_on_qemu: false,
            qemu_probe: None,
            // A new machine's disk is made by the host's own engine off Linux, which has no serial port.
            no_serial_port: (!super::PERSISTENT_HOST).then(|| {
                "A serial port is offered for QEMU disk guests on Linux x86-64 and on an Apple silicon Mac.".into()
            }),
            no_data_disks: (!super::PERSISTENT_HOST).then(|| {
                "Data disks are offered for QEMU disk guests on Linux x86-64 and on an Apple silicon Mac.".into()
            }),
            no_floppy: (!super::PERSISTENT_HOST).then(|| {
                "A floppy drive is offered for x86 QEMU disk guests on Linux x86-64 and on an Apple silicon Mac.".into()
            }),
            kept_disc: super::PERSISTENT_HOST,
            no_remote_display: (!super::PERSISTENT_HOST).then(|| {
                "Remote display is offered for QEMU disk guests on Linux x86-64 and on an Apple silicon Mac.".into()
            }),
            disk_usage: None,
            data_disks: Vec::new(),
            data_disk_limit: 0,
            new_data_disk: String::new(),
            confirm_data_disk: None,
            hint: String::new(),
            expanded: true,
            category: Category::default(),
            raw: None,
            raw_visible: false,
            opening: None,
            problem: Problem::default(),
            links: Links::default(),
            suggested: config.clone(),
            name: config.name,
            guest: config.guest,
            guest_options: GUEST_OS.iter().map(|&name| Entry::new(name.to_owned(), name)).collect(),
            guest_overridden: id.is_some(),
            cpus: config.cpus.to_string(),
            memory: config.memory_mib.to_string(),
            disk: config.disk_gib.to_string(),
            network: config.network,
            architecture: config.architecture,
            firmware: config.firmware,
            display: config.display,
            render_node: config.render_node,
            vram_mib: config.vram_mib,
            readiness_3d: None,
            monitors: config.monitors,
            auto_snapshots: config.auto_snapshots,
            clipboard: config.clipboard,
            tpm: config.tpm,
            tpm_missing: boxcraft_engine::swtpm().err(),
            secure_boot: config.secure_boot,
            secure_boot_saved: config.secure_boot,
            replace_variables: false,
            secure_boot_missing: [Architecture::X86_64, Architecture::Aarch64].map(|architecture| {
                [SecureBoot::Capable, SecureBoot::Enforcing]
                    .map(|mode| boxcraft_engine::secure_boot_available(mode, architecture).err())
            }),
            secure_boot_microsoft: [Architecture::X86_64, Architecture::Aarch64].map(|architecture| {
                let enforcing =
                    Definition { architecture, secure_boot: SecureBoot::Enforcing, ..Definition::default() };
                boxcraft_engine::secure_boot_microsoft(&enforcing) == Some(true)
            }),
            sockets: config.processor.sockets.to_string(),
            named_cpu_model: match &config.processor.model {
                CpuModel::Named(name) => name.clone(),
                _ => String::new(),
            },
            cpu_model_options: None,
            cpu_report: None,
            cpu_probe: None,
            processor: config.processor,
            cpu_priority: config.cpu_priority,
            cpu_affinity: format_cpu_affinity(&config.cpu_affinity),
            serial: config.serial,
            sound: config.sound,
            sound_model: config.sound_model,
            microphone: config.microphone,
            balloon: config.balloon,
            overcommit: config.overcommit,
            network_delay: config.network_delay_ms.to_string(),
            bridge: config.bridge,
            bridging: None,
            virtual_network: config.virtual_network,
            virtual_networks: Vec::new(),
            remote_display: config.remote_display,
            notes: config.notes,
            group: config.group,
            favorite: config.favorite,
            autostart: config.autostart,
            clock: config.clock,
            network_card: config.network_card,
            disk_controller: config.disk_controller,
            machine_type: config.machine_type,
            guest_agent: config.guest_agent,
            rng: config.rng,
            gpu_partition: config.gpu_partition,
            gpu_report: super::HYPERV_MANAGED_HOST.then(boxcraft_engine::gpu_partition::host_report),
            usb_devices: config.usb_devices,
            host_usb: None,
            keep_running_on_close: config.keep_running_on_close,
            host_sleep: config.host_sleep,
            idle_pause_minutes: config.idle_pause_minutes,
            guest_reset: config.guest_reset,
            watchdog: config.watchdog,
            boot_menu: config.boot_menu,
            boot_order: config.boot_order,
        };
        editor.opening = editor.checked().ok();
        editor
    }

    /// Show the category that owns a setting.
    pub(super) fn open_on(&mut self, place: Place) {
        self.category = Category::of(place).unwrap_or_default();
    }

    /// A hidden tab keeps any draft so it can be recovered by showing Raw again.
    pub(super) fn sync_raw_preference(&mut self, manager: &Manager, show: bool) {
        let Some(id) = self.id else { return };
        self.raw_visible = show;
        if show {
            self.raw.get_or_insert_with(|| crate::raw::Raw::for_settings(manager, id).map(Box::new));
        } else {
            if !self.raw_edited() {
                self.raw = None;
            }
            if self.category == Category::Raw {
                self.category = Category::General;
            }
        }
    }

    fn raw_edited(&self) -> bool {
        matches!(&self.raw, Some(Ok(raw)) if raw.edited())
    }

    pub(super) fn raw_save_blocker(&self) -> Option<&'static str> {
        self.raw_edited().then_some(if self.raw_visible {
            "Discard the unsaved JSON in the Raw tab before saving the other settings. Copy it first if you want to keep it."
        } else {
            "There is unsaved JSON in the hidden Raw tab. Show Raw in Preferences and discard the draft before saving these settings. Copy it first if you want to keep it."
        })
    }

    /// Whether `config` differs from this editor's opening baseline in any setting that cannot change while running.
    pub(super) fn has_non_live_edits(&self, config: &Definition) -> bool {
        self.opening.as_ref().is_some_and(|opening| boxcraft_engine::running_changes(opening, config) != *config)
    }

    fn form_clean(&self, saved_iso: Option<&PathBuf>) -> bool {
        self.iso.as_ref() == saved_iso
            && self.floppy == self.saved_floppy
            && self.opening.as_ref().is_some_and(|opening| self.checked().is_ok_and(|config| config == *opening))
    }

    /// Show why Save changes was refused: beside its field, in the category that holds it, with the focus moved
    /// there; above Save changes when it is about no one field.
    pub(super) fn refuse(&mut self, refused: Refused) {
        if let Some(field) = refused.field {
            self.category = field.category();
            // A new machine shows every field on one page once its hardware is open.
            self.expanded = true;
        }
        self.problem = Problem { refused: Some(refused), focus: true };
    }

    /// Take from the library what Settings shows and does not edit: the pages it links to, the disk and the two
    /// settings those pages save. `encrypted` and `open` are read by the caller, off the frame loop.
    pub(super) fn refresh(
        &mut self,
        machine: &Machine,
        encrypted: Option<bool>,
        open: Vec<Linked>,
        forwarding: Result<(), String>,
    ) {
        self.links = Links {
            rows: describe_for_with_cpu_report(machine, Runner::of(&machine.config), self.cpu_report.as_ref())
                .into_iter()
                .filter(|row| Linked::of(row.place).is_some())
                .collect(),
            encrypted,
            open,
            no_forwarding: forwarding.err(),
        };
        // Saved by the Remote display and Snapshots pages. Saving Settings must not put the old values back.
        self.remote_display = machine.config.remote_display;
        self.auto_snapshots = machine.config.auto_snapshots;
        // A disk created from the Disk encryption page fixes what a planned disk left open.
        let fixed_now = machine.disk.is_some() && !self.fixed_disk;
        if fixed_now {
            self.fixed_disk = true;
            self.architecture = machine.config.architecture;
            self.firmware = machine.config.firmware;
            self.disk = machine.config.disk_gib.to_string();
        }
        if let Some(opening) = &mut self.opening {
            opening.remote_display = machine.config.remote_display;
            opening.auto_snapshots = machine.config.auto_snapshots;
            if fixed_now {
                opening.architecture = machine.config.architecture;
                opening.firmware = machine.config.firmware;
                opening.disk_gib = machine.config.disk_gib;
            }
        }
    }

    /// Keep the selected named network in sync when that network is renamed from the Virtual networks page.
    pub(super) fn rename_virtual_network(&mut self, previous: &str, renamed: &str) {
        if self.virtual_network.eq_ignore_ascii_case(previous) {
            self.virtual_network.clear();
            self.virtual_network.push_str(renamed);
        }
        if let Some(opening) = &mut self.opening
            && opening.virtual_network.eq_ignore_ascii_case(previous)
        {
            opening.virtual_network.clear();
            opening.virtual_network.push_str(renamed);
        }
    }

    /// Sync the fields an offline snapshot restore updates in the library, so returning from
    /// Settings → Snapshots does not overwrite restored guest hardware with pre-restore form state.
    pub(super) fn reload_hardware(&mut self, config: &Definition) {
        self.guest.clone_from(&config.guest);
        self.cpus = config.cpus.to_string();
        self.memory = config.memory_mib.to_string();
        self.network = config.network;
        self.virtual_network.clone_from(&config.virtual_network);
        self.display = config.display;
        self.vram_mib = config.vram_mib;
        self.monitors = config.monitors;
        self.sockets = config.processor.sockets.to_string();
        self.processor = config.processor.clone();
        self.named_cpu_model = match &config.processor.model {
            CpuModel::Named(name) => name.clone(),
            _ => String::new(),
        };
        self.serial = config.serial;
        self.sound = config.sound;
        self.sound_model = config.sound_model;
        self.microphone = config.microphone;
        self.balloon = config.balloon;
        self.network_delay = config.network_delay_ms.to_string();
        self.clock = config.clock;
        self.guest_reset = config.guest_reset;
        self.watchdog = config.watchdog;
        self.boot_menu = config.boot_menu;
        self.boot_order = config.boot_order;
        self.network_card = config.network_card;
        self.disk_controller = config.disk_controller;
        self.machine_type = config.machine_type;
        self.suggested.disk_serial.clone_from(&config.disk_serial);
        self.guest_agent = config.guest_agent;
        self.rng = config.rng;
        if let Some(opening) = &mut self.opening
            && let Ok(restored) = Self::new(self.id, config.clone()).checked()
        {
            opening.guest = restored.guest;
            opening.cpus = restored.cpus;
            opening.memory_mib = restored.memory_mib;
            opening.network = restored.network;
            opening.virtual_network = restored.virtual_network;
            opening.display = restored.display;
            opening.vram_mib = restored.vram_mib;
            opening.monitors = restored.monitors;
            opening.processor = restored.processor;
            opening.serial = restored.serial;
            opening.sound = restored.sound;
            opening.sound_model = restored.sound_model;
            opening.microphone = restored.microphone;
            opening.balloon = restored.balloon;
            opening.network_delay_ms = restored.network_delay_ms;
            opening.clock = restored.clock;
            opening.guest_reset = restored.guest_reset;
            opening.watchdog = restored.watchdog;
            opening.boot_menu = restored.boot_menu;
            opening.boot_order = restored.boot_order;
            opening.network_card = restored.network_card;
            opening.disk_controller = restored.disk_controller;
            opening.machine_type = restored.machine_type;
            opening.disk_serial = restored.disk_serial;
            opening.guest_agent = restored.guest_agent;
            opening.rng = restored.rng;
        }
        if self.problem.refused.as_ref().is_some_and(|r| {
            matches!(
                r.field,
                Some(
                    Field::Guest
                        | Field::Cpus
                        | Field::Sockets
                        | Field::CpuModel
                        | Field::MachineType
                        | Field::Memory
                        | Field::NetworkDelay
                        | Field::VirtualNetwork
                )
            )
        }) {
            self.problem = Problem::default();
        }
    }

    pub fn suggest(&mut self, iso: PathBuf, plan: SetupPlan) {
        self.macos = None;
        self.macos_job = None;
        let old = &self.suggested;
        let next = plan.config;
        // Switching installers updates untouched defaults, preserving overrides.
        if self.name.is_empty() || self.name == old.name {
            self.name.clone_from(&next.name);
        }
        if !self.guest_overridden {
            self.guest.clone_from(&next.guest);
        }
        if self.cpus == old.cpus.to_string() {
            self.cpus = next.cpus.to_string();
        }
        if self.memory == old.memory_mib.to_string() {
            self.memory = next.memory_mib.to_string();
        }
        if self.disk == old.disk_gib.to_string() {
            self.disk = next.disk_gib.to_string();
        }
        if self.architecture == old.architecture {
            self.architecture = next.architecture;
        }
        if self.firmware == old.firmware {
            self.firmware = next.firmware;
        }
        if self.display == old.display {
            self.display = next.display;
        }
        // Only Windows 11 media suggests these two, and only when this host has both.
        if self.secure_boot == old.secure_boot {
            self.secure_boot = next.secure_boot;
        }
        if self.tpm == old.tpm {
            self.tpm = next.tpm;
        }
        self.expanded = next.name.is_empty()
            || self.architecture != next.architecture
            || self.firmware != next.firmware
            || self.cpus != next.cpus.to_string()
            || self.memory != next.memory_mib.to_string()
            || self.disk != next.disk_gib.to_string();
        self.suggested = next;
        self.iso = Some(iso);
        self.iso_boot_modes = plan.boot.map(|m| (m.bios, m.uefi));
        let modes = match self.iso_boot_modes {
            Some((true, true)) => " · BIOS and UEFI",
            Some((true, false)) => " · BIOS",
            Some((false, true)) => " · UEFI",
            _ => "",
        };
        let architecture = plan
            .architecture
            .and_then(|a| a.parse::<boxcraft_engine::Architecture>().ok().map(|a| a.label()))
            .or(plan.architecture)
            .unwrap_or("Architecture unknown");
        self.hint = format!("{} · {architecture}{modes}\n{}", plan.source, plan.guidance);
    }

    /// Ask Apple's framework about the latest macOS restore image for this Mac, or about a local `.ipsw`.
    /// The answer fills in the page as an installer's suggestions do.
    pub fn choose_macos(&mut self, ipsw: Option<PathBuf>) {
        self.hint = "Asking Apple's framework about the macOS restore image…".into();
        self.macos_job = Some(crate::macos::fetch_macos(ipsw));
    }

    /// Take what a macOS restore image needs, keeping what the user changed, as [`Self::suggest`] does.
    fn suggest_macos(&mut self, plan: crate::macos::MacosPlan) {
        let old = self.suggested.clone();
        let base = Definition { network: self.network, ..old.clone() };
        let next = boxcraft_engine::suggest_macos(&plan.image, base);
        if self.name.is_empty() || self.name == old.name {
            self.name.clone_from(&next.name);
        }
        self.guest.clone_from(&next.guest);
        self.guest_overridden = false;
        for (field, old, new) in [
            (&mut self.cpus, old.cpus.to_string(), next.cpus.to_string()),
            (&mut self.memory, old.memory_mib.to_string(), next.memory_mib.to_string()),
            (&mut self.disk, old.disk_gib.to_string(), next.disk_gib.to_string()),
        ] {
            if *field == old {
                *field = new;
            }
        }
        self.architecture = next.architecture;
        self.firmware = next.firmware;
        self.network = next.network;
        self.tpm = false;
        self.secure_boot = SecureBoot::Off;
        self.expanded = false;
        self.hint = plan.summary();
        self.iso = plan.ipsw.clone();
        self.iso_boot_modes = None;
        self.suggested = next;
        self.macos = Some(plan);
    }

    pub fn definition(&self) -> Result<Definition, String> {
        self.checked().map_err(|refused| refused.message)
    }

    /// The definition the fields describe, or why it cannot be saved and the field that is about.
    pub(super) fn checked(&self) -> Result<Definition, Refused> {
        let definition = Definition {
            name: self.name.trim().to_owned(),
            guest: self.guest.trim().to_owned(),
            cpus: self.cpus.trim().parse().map_err(|_| Refused::at(Field::Cpus, "Enter a whole CPU count"))?,
            memory_mib: self
                .memory
                .trim()
                .parse()
                .map_err(|_| Refused::at(Field::Memory, "Enter memory in whole MiB"))?,
            disk_gib: self.disk.trim().parse().map_err(|_| Refused::at(Field::Disk, "Enter disk size in whole GiB"))?,
            network: self.network,
            bridge: self.bridge.trim().to_owned(),
            virtual_network: if self.network == Network::Named {
                self.virtual_network.trim().to_owned()
            } else {
                String::new()
            },
            architecture: self.architecture,
            firmware: self.firmware,
            display: self.display,
            render_node: self.render_node.clone(),
            vram_mib: self.vram_mib,
            monitors: self.monitors,
            clipboard: self.clipboard,
            auto_snapshots: self.auto_snapshots,
            tpm: self.tpm,
            secure_boot: self.secure_boot,
            processor: Processor {
                sockets: self
                    .sockets
                    .trim()
                    .parse()
                    .map_err(|_| Refused::at(Field::Sockets, "Enter a whole socket count"))?,
                model: match &self.processor.model {
                    CpuModel::Named(name) => {
                        let trimmed = name.trim();
                        trimmed.parse::<CpuModel>().unwrap_or_else(|_| CpuModel::Named(trimmed.to_owned()))
                    }
                    other => other.clone(),
                },
                ..self.processor.clone()
            },
            cpu_priority: self.cpu_priority,
            cpu_affinity: parse_cpu_affinity(&self.cpu_affinity).map_err(|why| Refused::at(Field::CpuAffinity, why))?,
            serial: self.serial,
            sound: self.sound,
            sound_model: self.sound_model,
            microphone: self.microphone,
            balloon: self.balloon,
            overcommit: self.overcommit,
            network_delay_ms: self
                .network_delay
                .trim()
                .parse()
                .map_err(|_| Refused::at(Field::NetworkDelay, "Enter the packet delay in whole milliseconds"))?,
            remote_display: self.remote_display,
            notes: self.notes.trim().to_owned(),
            group: self.group.trim().to_owned(),
            favorite: self.favorite,
            autostart: self.autostart,
            clock: self.clock,
            keep_running_on_close: self.keep_running_on_close,
            host_sleep: self.host_sleep,
            idle_pause_minutes: self.idle_pause_minutes,
            guest_reset: self.guest_reset,
            watchdog: self.watchdog,
            boot_menu: self.boot_menu,
            boot_order: self.boot_order,
            network_card: self.network_card,
            disk_controller: self.disk_controller,
            machine_type: if self.architecture.resolved() == Architecture::X86_64 {
                self.machine_type
            } else {
                MachineType::Auto
            },
            disk_serial: self.suggested.disk_serial.clone(),
            // A choice that matches the label's default is not saved, so it follows a later change of label.
            guest_agent: self.guest_agent.filter(|&on| on != agent_by_default(self.guest.trim())),
            rng: self.rng,
            gpu_partition: self.gpu_partition,
            usb_devices: self.usb_devices.clone(),
        };
        definition.validate().map_err(|invalid| Refused {
            field: boxcraft_engine::rule_setting(&invalid).and_then(Field::of),
            message: invalid.to_string(),
        })?;
        Ok(definition)
    }

    fn boot_offer(&self, status: &Status, session_open: bool) -> Result<BootOffer, String> {
        // A macOS guest is installed from its restore image and never previewed.
        if self.id.is_none()
            && let Some(plan) = &self.macos
        {
            if session_open {
                return Err("Finish or detach the current session before starting another.".into());
            }
            let config = self.definition()?;
            return match boxcraft_engine::macos_refusal(&config, Some(&plan.image)) {
                Some(refusal) => Err(refusal),
                None => Ok(BootOffer::Install),
            };
        }
        if self.id.is_some() || self.iso.is_none() {
            return Ok(BootOffer::None);
        }
        if session_open {
            return Err("Finish or detach the current session before starting another.".into());
        }
        match status {
            Status::Unavailable { reason } => return Err(reason.clone()),
            Status::Available { .. } | Status::NativeReady => {}
            _ => return Err("Live boot is unavailable on this host.".into()),
        }
        let config = self.definition()?;
        // Apple's framework shows no picture for Windows. QEMU runs Windows on Arm, and emulates x86.
        if cfg!(target_os = "macos")
            && self.suggested.guest.starts_with("Windows")
            && !boxcraft_engine::hypervisor_qemu(&config)
            && !boxcraft_engine::emulates(&config)
        {
            return Err("Apple Virtualization does not run Windows guests. Install QEMU with `brew install qemu` to run Windows on Arm.".into());
        }
        let firmware = live_compatibility(&config)?;
        if let Some((bios, uefi)) = self.iso_boot_modes
            && ((firmware == Firmware::Bios && !bios) || (firmware == Firmware::Uefi && !uefi))
        {
            return Err(format!(
                "This ISO does not advertise {} boot. Check the firmware in Customize hardware.",
                firmware.label()
            ));
        }
        if let Status::Available { max_vcpus, .. } = status
            && usize::from(config.cpus) > *max_vcpus
        {
            return Err(format!("This host allows up to {max_vcpus} virtual CPUs."));
        }
        // An x86 machine on a Mac installs to a QEMU disk under emulation, or runs live only without QEMU.
        Ok(if boxcraft_engine::emulates(&config) && boxcraft_engine::find_qemu().is_err() {
            BootOffer::Live
        } else if (super::PERSISTENT_HOST && matches!(status, Status::Available { .. }))
            || ((super::APPLE_MANAGED_HOST || super::HYPERV_MANAGED_HOST) && matches!(status, Status::NativeReady))
        {
            BootOffer::LiveAndInstall
        } else {
            BootOffer::Live
        })
    }

    /// The page's fields. Its buttons are in [`Self::actions`], which the window keeps in view.
    pub fn show(&mut self, ui: &mut Ui, raw_context: Option<(&Manager, Option<&PathBuf>)>) -> Option<Event> {
        let mut event = None;
        let new = self.id.is_none();
        self.normalize_network();
        // A page opened from New or Settings, by its button or its shortcut, starts with the focus in it.
        let focus = super::opened(ui, ui.make_persistent_id("editor opened"));
        if new {
            self.setup(ui, &mut event, focus);
        } else {
            self.settings(ui, &mut event, focus, raw_context);
        }
        event
    }

    /// What can be done with the page: create, start or save, and cancel, with why starting is off.
    /// Drawn in a footer that does not scroll, so the buttons stay in view in a short window.
    pub fn actions(&mut self, ui: &mut Ui, status: &Status, session_open: bool) -> Option<Event> {
        if self.category == Category::Raw {
            return super::cancel(ui).then_some(Event::Cancel);
        }
        let mut event = None;
        let new = self.id.is_none();
        let boot = self.boot_offer(status, session_open);
        if new {
            caption(
                ui,
                match &boot {
                    Ok(BootOffer::LiveAndInstall) => {
                        "Install to a writable disk, or preview the ISO without saving guest changes."
                    }
                    Ok(BootOffer::Live) => {
                        "This preview boots the ISO without a writable disk or network. Changes are discarded at power off."
                    }
                    Ok(BootOffer::None) => "Choose or download an ISO to start the machine from here.",
                    Ok(BootOffer::Install) => {
                        "Review the macOS install next: Apple's restore image, the new disk and how setup is finished."
                    }
                    Err(reason) => reason,
                },
            );
        } else if self.fixed_disk {
            caption(ui, "CPU, memory and network changes apply at the next disk boot.");
        }
        ui.add_space(super::gaps(ui).stack);
        // A refusal about no one field, such as the library changing on disk, is said here, where it was asked.
        if let Some(refused) = self.problem.refused.as_ref().filter(|refused| refused.field.is_none()) {
            refusal(ui, &refused.message);
            ui.add_space(super::gaps(ui).stack);
        }
        let raw_blocker = self.raw_save_blocker();
        if let Some(reason) = raw_blocker {
            refusal(ui, reason);
        }
        ui.horizontal_wrapped(|ui| {
            let start = matches!(boot, Ok(BootOffer::Live | BootOffer::LiveAndInstall));
            let install = matches!(boot, Ok(BootOffer::LiveAndInstall | BootOffer::Install));
            if install && action(ui, "Create and Install…", "drive", Variant::PRIMARY) {
                event = Some(Event::Save(Some(AfterSave::ReviewInstall)));
            }
            if start
                && action(
                    ui,
                    "Create and Preview",
                    "play_filled",
                    if install { Variant::SECONDARY } else { Variant::PRIMARY },
                )
            {
                event = Some(Event::Save(Some(AfterSave::Start)));
            }
            let label = if start {
                "Create only"
            } else if new {
                "Create machine"
            } else {
                "Save changes"
            };
            if Button::new(label)
                .icon(IconId::new("save"))
                .variant(if start { Variant::SECONDARY } else { Variant::PRIMARY })
                .enabled(raw_blocker.is_none())
                .show(ui)
                .clicked()
            {
                event = Some(Event::Save(None));
            }
            if super::cancel(ui) {
                event = Some(Event::Cancel);
            }
        });
        event
    }

    fn setup(&mut self, ui: &mut Ui, event: &mut Option<Event>, focus: bool) {
        if let Some(job) = &self.macos_job {
            match job.try_recv() {
                Ok(Ok(plan)) => {
                    self.macos_job = None;
                    self.suggest_macos(plan);
                }
                Ok(Err(why)) => {
                    self.macos_job = None;
                    self.hint = why;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.macos_job = None;
                    self.hint = "Apple's framework did not answer.".into();
                }
            }
        }
        heading(ui, "New virtual machine");
        caption(
            ui,
            if super::APPLE_MANAGED_HOST {
                "Choose an installer or a macOS restore image for suggested settings, or fill in the details yourself."
            } else {
                "Choose an installer for suggested settings, or fill in the details yourself."
            },
        );
        ui.add_space(super::space(ui).pad.regular);
        ui.horizontal(|ui| {
            if action(ui, "Choose ISO", "folder_open", Variant::SECONDARY) {
                *event = Some(Event::ChooseIso);
            }
            if action(ui, "Download ISO", "arrow_line_down", Variant::GHOST) {
                *event = Some(Event::Catalog);
            }
            // Apple's framework runs macOS on a Mac with Apple silicon only.
            if super::APPLE_MANAGED_HOST
                && Button::new("macOS from Apple")
                    .icon(IconId::new("monitor"))
                    .variant(Variant::GHOST)
                    .enabled(self.macos_job.is_none())
                    .show(ui)
                    .clicked()
            {
                self.choose_macos(None);
            }
            if let Some(iso) = &self.iso {
                Text::new(iso.file_name().unwrap_or_default().to_string_lossy().into_owned()).show(ui);
            }
        });
        if !self.hint.is_empty() {
            caption(ui, &self.hint);
        }
        ui.add_space(super::gaps(ui).section);
        super::section(ui, "Machine");
        self.general(ui, focus);
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Hardware");
        if self.expanded {
            self.hardware(ui);
            if super::MANAGED_DISK_HOST {
                self.disk_capacity(ui);
            }
            if super::DISK_NETWORK_HOST {
                self.network_choices(ui);
            }
            if self.tpm || self.suggested.tpm {
                ui.add_space(super::gaps(ui).section);
                self.tpm_section(ui);
            }
            if !self.secure_boot.is_off() || !self.suggested.secure_boot.is_off() {
                ui.add_space(super::gaps(ui).section);
                super::section(ui, "Secure Boot");
                self.secure_boot(ui);
            }
        } else {
            let mut resources = format!(
                "{} {}   ·   {} MiB memory",
                self.cpus,
                if self.cpus == "1" { "virtual CPU" } else { "virtual CPUs" },
                self.memory,
            );
            if super::MANAGED_DISK_HOST {
                resources.push_str(&format!("   ·   {} GiB for installation", self.disk));
            }
            if super::DISK_NETWORK_HOST {
                resources.push_str(&format!("   ·   {}", self.network.label()));
            }
            Text::new(resources).show(ui);
            caption(ui, &format!("{}  ·  Firmware  {}", self.architecture.label(), self.firmware.label()));
            if action(ui, "Customize hardware", "settings", Variant::SECONDARY) {
                self.expanded = true;
            }
        }
    }

    fn settings(
        &mut self,
        ui: &mut Ui,
        event: &mut Option<Event>,
        focus: bool,
        raw_context: Option<(&Manager, Option<&PathBuf>)>,
    ) {
        heading(ui, "Machine settings");
        caption(ui, &self.suggested.name);
        if self.running {
            ui.add_space(super::gaps(ui).inline);
            caption(ui, RUNNING);
        }
        ui.add_space(super::space(ui).pad.regular);
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(CATEGORY_LIST_WIDTH);
                self.category_list(ui, focus);
            });
            ui.add_space(super::gaps(ui).item);
            ui.vertical(|ui| {
                Text::new(self.category.label()).role(TypeRole::Title).show(ui);
                ui.add_space(super::gaps(ui).inline);
                if self.category == Category::Raw {
                    if let (Some(id), Some((manager, saved_iso))) = (self.id, raw_context) {
                        let form_clean = self.form_clean(saved_iso);
                        match &mut self.raw {
                            Some(Ok(raw)) => {
                                *event = raw.show_json(ui, manager, id, form_clean, self.running).map(Event::SaveRaw);
                            }
                            Some(Err(error)) => refusal(ui, error),
                            None => {}
                        }
                    }
                } else {
                    self.category_page(ui, event);
                }
            });
        });
    }

    /// The categories as one list: a single Tab stop before the fields, with arrow keys between its rows. With
    /// `focus` it takes the focus, as the first control of the page.
    fn category_list(&mut self, ui: &mut Ui, focus: bool) {
        let mut categories = Category::ALL.to_vec();
        if self.raw_visible {
            categories.push(Category::Raw);
        }
        let rows = keyed(&categories, |category| *category).with_text(|category| category.label().into());
        let mut selection = Selection::single(self.category);
        let refused = self.problem.refused.as_ref().and_then(|refused| refused.field).map(Field::category);
        let list = List::<Category>::new("Settings category");
        let list = if focus { list.request_focus(FocusRequest::Take) } else { list };
        list.select(SelectMode::Single)
            .sizing(Sizing::FillWidth)
            .natural_height(true)
            .selection(Bind::bound(&mut selection))
            .show_items(ui, &rows, &mut |category, _| {
                let row = ListRow::new(category.label());
                // The words say it as well as the tint, and a screen reader reads them with the row.
                if refused == Some(*category) { row.status_tone(Tone::Bad).detail("Not saved") } else { row }
            });
        // A click that clears the selection keeps the category that is shown.
        if let Some(&picked) = selection.items.first() {
            self.category = picked;
        }
    }

    fn category_page(&mut self, ui: &mut Ui, event: &mut Option<Event>) {
        // General holds what a running guest lets change and turns off the rest itself.
        let editable = !self.running || self.category == Category::General;
        ui.add_enabled_ui(editable, |ui| self.category_fields(ui, event));
    }

    fn category_fields(&mut self, ui: &mut Ui, event: &mut Option<Event>) {
        match self.category {
            Category::General => self.general_page(ui),
            Category::System => self.system_page(ui),
            Category::Display => self.display_page(ui, event),
            Category::Storage => self.storage(ui, event),
            Category::Sound => self.sound_page(ui),
            Category::Network => self.network_page(ui, event),
            Category::Ports => {
                // Only a QEMU disk boot has the port, on Linux and on a Mac.
                if let Some(why) = &self.no_serial_port {
                    readout(ui, "Serial port", self.serial.label());
                    caption(ui, &format!("{why} {ELSEWHERE}"));
                } else {
                    choices(ui, "Serial port", &mut self.serial, Serial::ALL, Serial::label);
                    caption(
                        ui,
                        "Off by default. Log file keeps what the guest writes to its first serial port in the VM's folder, up to 2 MiB, shown from the troubleshooting log page. Socket gives one program at a time a private Unix socket in the VM's folder, such as the console's serial terminal or boxcraft-cli serial-send; boxcraft-cli serial-socket prints its path for others. It keeps the same log of what the guest writes. Nothing listens on the network. Serial output can contain anything the guest prints, including passwords. Applies at the next start from disk, never during guided setup.",
                    );
                }
            }
            Category::Devices => self.devices_page(ui),
            Category::Shares => {
                let why = if !super::SHARES_HOST {
                    "Shared folders are offered for disk guests on Linux x86-64 and on a Mac with Apple silicon."
                } else {
                    "Shared folders cannot be changed for this machine right now."
                };
                self.link(ui, event, Linked::Shares, "Shared folders…", why);
            }
            Category::Security => self.security_page(ui, event),
            Category::Raw => {}
        }
    }

    /// The saved state of a page of its own in plain words, as the Configuration page says it, and the button that
    /// opens that page. `why` says in one line why this machine has no such page here.
    fn link(&self, ui: &mut Ui, event: &mut Option<Event>, page: Linked, button: &'static str, why: &str) {
        if let Some(row) = self.links.rows.iter().find(|row| Linked::of(row.place) == Some(page)) {
            saved(ui, row.label, &row.value);
            caption(ui, row.about);
        }
        self.link_button(ui, event, page, button, why);
    }

    /// swtpm runs beside QEMU only. Other engines keep a saved choice and refuse to start it.
    fn tpm_section(&mut self, ui: &mut Ui) {
        super::section(ui, "Trusted Platform Module");
        Checkbox::new(Bind::bound(&mut self.tpm)).label("Add a TPM 2.0 device").show(ui);
        caption(
            ui,
            "Off by default. Applies at the next start from disk. Its keys stay unencrypted in the machine folder. Removing the machine and choosing to delete its files deletes the keys for good. While it is on, snapshots and exports are refused, and a clone starts with a new, empty TPM.",
        );
        if let Some(reason) = self
            .tpm
            .then(|| boxcraft_engine::tpm_offered(self.architecture).err().or_else(|| self.tpm_missing.clone()))
            .flatten()
        {
            caption(ui, &reason);
        }
    }

    fn link_button(&self, ui: &mut Ui, event: &mut Option<Event>, page: Linked, button: &'static str, why: &str) {
        if self.links.open.contains(&page) {
            if Button::new(button).variant(Variant::SECONDARY).show(ui).clicked() {
                *event = Some(Event::Open(page));
            }
            caption(ui, "That page saves on its own. Changes made here are kept, unsaved, until you come back.");
        } else {
            caption(ui, why);
        }
    }

    fn general_page(&mut self, ui: &mut Ui) {
        let editable = !self.running;
        ui.add_enabled_ui(editable, |ui| self.general(ui, false));
        checked_field(ui, "Group", &mut self.group, "No group", &mut self.problem, Field::Group);
        let notes = self.notes.clone();
        ui.horizontal(|ui| {
            field_label(ui, "Notes");
            let field = TextField::new("Notes", Bind::bound(&mut self.notes))
                .id_salt("Notes")
                .placeholder("What this machine is for")
                .lines(4)
                .max_lines(4)
                .wraps()
                .limit(2000)
                .sizing(Sizing::FillWidth);
            take_focus(ui, field, &mut self.problem, Field::Notes).show(ui);
        });
        self.problem.edited(Field::Notes, self.notes != notes);
        beside(ui, &self.problem, Field::Notes);
        Checkbox::new(Bind::bound(&mut self.favorite)).label("Favorite, listed first in its group").show(ui);
        caption(
            ui,
            "Machines with the same group name are listed under one heading. Type a new name to start a group. Group, notes and favorite only organize the list and never touch the disk.",
        );
        ui.add_space(super::space(ui).inset.page_gap);
        ui.add_enabled_ui(editable, |ui| self.clipboard_section(ui));
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Starting and closing");
        if self.runs_on_qemu || super::PERSISTENT_HOST {
            ui.add_enabled_ui(editable, |ui| {
                choices(ui, "On guest reset", &mut self.guest_reset, GuestReset::ALL, GuestReset::label);
                caption(
                    ui,
                    "Power off ends a QEMU disk session when the guest resets. Installer restarts are unchanged.",
                );
                if self.runs_on_qemu && self.architecture.resolved() != Architecture::Aarch64 {
                    choices(ui, "Firmware boot menu", &mut self.boot_menu, BootMenu::ALL, BootMenu::label);
                    caption(ui, "Default keeps the menu available. This does not change the boot device order.");
                    choices(ui, "Boot order", &mut self.boot_order, BootOrder::ALL, BootOrder::label);
                    caption(ui, "Optical first tries the attached ISO before the system disk. With no ISO, the disk starts as usual. Floppy and installer starts are unchanged.");
                }
            });
        }
        // A QEMU disk guest on Linux and on a Mac, and a Hyper-V disk guest on Windows, keeps running without its
        // window. Only Linux starts with BoxCraft.
        let keeps = super::PERSISTENT_HOST
            || (super::APPLE_MANAGED_HOST && self.qemu_disk)
            || (super::HYPERV_MANAGED_HOST && !self.qemu_disk);
        if super::PERSISTENT_HOST {
            Checkbox::new(Bind::bound(&mut self.autostart)).label("Start when BoxCraft opens").show(ui);
            caption(
                ui,
                "Off by default. When the BoxCraft desktop opens, powered-off machines with this setting start from disk in the background, one after another, and the status line names them. Nothing starts before you log in or while BoxCraft is closed: there is no system service. To start them without the desktop, run boxcraft-cli autostart from your own login script.",
            );
        } else if keeps {
            caption(
                ui,
                &format!(
                    "Starting with BoxCraft is offered for QEMU disk guests on Linux x86-64. On this computer, choose Start in background on the machine page. {ELSEWHERE}"
                ),
            );
        }
        if keeps {
            Checkbox::new(Bind::bound(&mut self.keep_running_on_close))
                .label("Keep running when the BoxCraft window closes")
                .show(ui);
            caption(
                ui,
                "Off by default: closing the window while this machine's console is open asks whether to keep it running or cut power. With this on, the guest keeps running in the background without the question.",
            );
            choices(ui, "When host sleeps", &mut self.host_sleep, HostSleep::ALL, HostSleep::label);
            caption(
                ui,
                "Keep running by default. Pause pauses this running guest when boxcraft-cli host-sleep prepare runs and resumes it on host-sleep resume without touching manually paused guests. Never forces power off.",
            );
            if super::PERSISTENT_HOST || (super::APPLE_MANAGED_HOST && self.qemu_disk) {
                choices(ui, "Pause when idle", &mut self.idle_pause_minutes, &IDLE_PAUSE_PRESETS, idle_pause_label);
                if let Some(custom) = self.idle_pause_minutes.filter(|m| !IDLE_PAUSE_PRESETS.contains(&Some(*m))) {
                    caption(
                        ui,
                        &format!("Custom timeout saved: {custom} min. Choose a preset above to replace or turn off."),
                    );
                }
                caption(
                    ui,
                    "Off by default. Pauses this running persistent guest after the chosen console inactivity and resumes it automatically when you interact with or reopen its console. Manually paused guests stay paused. Never forces power off.",
                );
            }
        } else {
            caption(
                ui,
                &format!(
                    "Starting with BoxCraft is offered for QEMU disk guests on Linux x86-64, and running without its window also on a Mac with Apple silicon and for Hyper-V disk guests on Windows. {ELSEWHERE}"
                ),
            );
        }
    }

    fn clipboard_section(&mut self, ui: &mut Ui) {
        super::section(ui, "Clipboard");
        // QEMU's console asks for each direction itself, on Linux and on a Mac alike.
        if super::PERSISTENT_HOST || (super::APPLE_MANAGED_HOST && self.qemu_disk) {
            Checkbox::new(Bind::bound(&mut self.clipboard.to_guest))
                .label("Allow sending host clipboard text to the guest")
                .show(ui);
            Checkbox::new(Bind::bound(&mut self.clipboard.to_host))
                .label("Allow copying guest clipboard text to the host")
                .show(ui);
            Checkbox::new(Bind::bound(&mut self.clipboard.automatic))
                .label("Keep the clipboards in step automatically")
                .show(ui);
            caption(
                ui,
                "All off by default. The two directions allow the console's Devices commands, and without the automatic box text moves only when you choose one of them. With it ticked, while the console is shown, text you copy on this computer can be pasted in the guest and text copied in the guest replaces this computer's clipboard, in each direction allowed above. The guest must run spice-vdagent, otherwise nothing is shared. Text only, up to 64 KiB. The automatic box needs a direction allowed; on its own it is not kept. The choices apply after the next disk boot.",
            );
        } else if super::APPLE_MANAGED_HOST {
            // A one-way choice saved on another host stays as it is until this box changes.
            let was = self.clipboard.both();
            let mut both = was;
            Checkbox::new(Bind::bound(&mut both)).label("Share the clipboard with the guest").show(ui);
            if both != was {
                // Only the directions change here. An automatic choice saved for a QEMU
                // disk elsewhere stays while a direction is allowed; with both off it
                // is dropped on save, as everywhere, so older builds can read the file.
                self.clipboard.to_guest = both;
                self.clipboard.to_host = both;
            }
            caption(
                ui,
                "Off by default. While the guest runs in BoxCraft's console after the next disk boot, macOS keeps this Mac's clipboard and the guest's in step by itself, in both directions. Everything you copy on this Mac is offered to the guest, and what the guest copies replaces your clipboard. macOS cannot limit this to one direction or to a size. The guest must run spice-vdagent, otherwise nothing is shared.",
            );
        } else {
            caption(
                ui,
                &format!(
                    "Clipboard sharing is offered for disk guests on Linux x86-64 and on a Mac with Apple silicon. {ELSEWHERE}"
                ),
            );
        }
    }

    fn system_page(&mut self, ui: &mut Ui) {
        self.hardware(ui);
        // Every host checks free memory before starting a guest. Only a QEMU disk boot on Linux has
        // the balloon, and QEMU reads the hardware clock on Linux and on an Apple silicon Mac.
        if !super::PERSISTENT_HOST {
            self.non_linux_system_page(ui);
            return;
        }
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Memory management");
        Checkbox::new(Bind::bound(&mut self.balloon)).label("Add a memory balloon").show(ui);
        caption(
            ui,
            "Off by default. At the next disk boot the console's Devices menu can lower the running guest's memory to as little as a quarter, 256 MiB at least, and give it back. The guest needs the virtio balloon driver, which Linux includes; a guest without it keeps all its memory.",
        );
        self.overcommit(ui);
        ui.add_space(super::space(ui).inset.page_gap);
        self.clock_section(ui);
    }

    fn non_linux_system_page(&mut self, ui: &mut Ui) {
        ui.add_space(super::gaps(ui).section);
        super::section(ui, "Memory management");
        self.overcommit(ui);
        if self.runs_on_qemu {
            ui.add_space(super::gaps(ui).section);
            self.clock_section(ui);
        }
        ui.add_space(super::gaps(ui).section);
        let note = if self.runs_on_qemu {
            "Sockets, the CPU model, nested virtualization and the memory balloon are offered for QEMU disk guests on Linux x86-64."
        } else {
            "Sockets, the CPU model, nested virtualization, the memory balloon and the hardware clock are offered for QEMU disk guests on Linux x86-64."
        };
        caption(ui, &format!("{note} {ELSEWHERE}"));
    }

    fn clock_section(&mut self, ui: &mut Ui) {
        super::section(ui, "Clock");
        choices(ui, "Hardware clock", &mut self.clock, Clock::ALL, Clock::label);
        caption(
            ui,
            "What the guest's hardware clock reads at the next start from disk. UTC suits Linux guests. Windows guests expect host local time. When a paused guest is resumed, BoxCraft sets its clock from this computer if the guest runs qemu-guest-agent, and says so when it does not. A host sleep is not detected: run boxcraft-cli sync-time afterwards.",
        );
    }

    fn overcommit(&mut self, ui: &mut Ui) {
        Checkbox::new(Bind::bound(&mut self.overcommit))
            .label("Allow starting without enough free host memory")
            .show(ui);
        caption(
            ui,
            "Off by default. A start is refused when the memory above exceeds what this computer has available, because the computer would swap or the kernel would stop programs.",
        );
    }

    fn display_page(&mut self, ui: &mut Ui, event: &mut Option<Event>) {
        // Only QEMU reads the adapter. Hyper-V and Apple guests get their backend's own display.
        if super::PERSISTENT_HOST {
            choices(ui, "Adapter", &mut self.display, DisplayAdapter::ALL, DisplayAdapter::label);
            readout(ui, "This machine gets", self.display.resolved(self.architecture).label());
            caption(
                ui,
                "Standard VGA is the compatible choice for guests without a VirtIO display driver. Resize guest to window needs VirtIO. Automatic gives 64-bit guests VirtIO and 32-bit guests Standard VGA. VirtIO 3D draws the guest's OpenGL, and Vulkan with the second 3D choice, on a GPU of this computer. The setting applies at the next start.",
            );
            ui.add_space(super::space(ui).inset.page_gap);
            let vga_only = self.display.resolved(self.architecture) == DisplayAdapter::Vga;
            ui.horizontal_wrapped(|ui| {
                field_label(ui, "Video memory");
                let auto = self.vram_mib.is_none();
                if Button::new("Automatic")
                    .variant(if auto { Variant::PRIMARY } else { Variant::SECONDARY })
                    .selected(auto)
                    .show(ui)
                    .clicked()
                {
                    self.vram_mib = None;
                }
                for mib in Definition::VRAM_CHOICES_MIB {
                    let selected = self.vram_mib == Some(mib);
                    let label = if mib >= 1024 { format!("{} GiB", mib / 1024) } else { format!("{mib} MiB") };
                    let allowed = !vga_only || mib <= Definition::MAX_VGA_VRAM_MIB;
                    let mut button = Button::new(label)
                        .variant(if selected { Variant::PRIMARY } else { Variant::SECONDARY })
                        .selected(selected);
                    if !allowed {
                        button = button.enabled(false).tooltip(
                            TooltipSpec::new("Video memory")
                                .disabled_text("Standard VGA supports at most 256 MiB. Choose VirtIO for more."),
                        );
                    }
                    if button.show(ui).clicked() {
                        self.vram_mib = Some(mib);
                    }
                }
            });
            caption(
                ui,
                "Sets per-VM display memory (`vgamem_mb` on Standard VGA; `max_hostmem` on VirtIO 2D; `max_hostmem` and blob `hostmem` on VirtIO 3D with blob support). Automatic keeps QEMU's adapter default.",
            );
            ui.add_space(super::gaps(ui).section);
            choices(ui, "Monitors", &mut self.monitors, &[1, 2], |count| if count == 2 { "2" } else { "1" });
            caption(
                ui,
                "A second monitor needs a 64-bit guest on the VirtIO adapter with a VirtIO display driver, such as a Linux desktop. It applies at the next start from disk. The console shows one monitor at a time: choose View → Monitor 2. The pointer lands correctly while the guest keeps monitor 2 to the right of monitor 1, which is where a Linux desktop puts it. Guided installs, starts from the installer disc and live ISO sessions have one monitor.",
            );
        } else {
            readout(ui, "Saved adapter", self.display.label());
            readout(ui, "Saved monitors", if self.monitors == 2 { "2" } else { "1" });
            caption(
                ui,
                "The adapter and the monitors are offered here for QEMU guests on Linux x86-64. Hyper-V and Virtualization.framework guests get their own display and ignore both. For a QEMU guest on this computer, set the adapter with boxcraft-cli edit --display.",
            );
        }
        self.acceleration(ui);
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Remote display");
        match self.no_remote_display.clone() {
            None => self.link(
                ui,
                event,
                Linked::RemoteDisplay,
                "Remote display…",
                "Remote display needs a disk. Create one from the machine overview.",
            ),
            Some(why) => caption(ui, &why),
        }
    }

    /// Whether a 3D display can start on this computer, the render node it uses and what it would draw with.
    fn acceleration(&mut self, ui: &mut Ui) {
        ui.add_space(super::gaps(ui).section);
        super::section(ui, "3D acceleration");
        let ready = self.readiness_3d.get_or_insert_with(|| boxcraft_engine::readiness_3d(false)).clone();
        let state = |why: &Option<String>| if why.is_none() { "Available" } else { "Off" };
        readout(ui, "OpenGL", state(&ready.opengl));
        if let Some(why) = &ready.opengl {
            caption(ui, why);
        }
        readout(ui, "Vulkan", state(&ready.vulkan));
        if let Some(why) = ready.vulkan.as_ref().filter(|why| ready.opengl.as_ref() != Some(*why)) {
            caption(ui, why);
        }
        if let Some(install) = &ready.install {
            caption(ui, install);
        }
        if let Some(command) = &ready.install_command {
            SelectableText::new("Install command", command).mono().show(ui);
            if action(ui, "Copy install command", "copy", Variant::GHOST) {
                ui.ctx().copy_text(command.clone());
            }
        }
        if super::PERSISTENT_HOST && !ready.render_nodes.is_empty() {
            ui.horizontal_wrapped(|ui| {
                field_label(ui, "Render node");
                let automatic = self.render_node.is_none();
                if Button::new("Automatic")
                    .variant(if automatic { Variant::PRIMARY } else { Variant::SECONDARY })
                    .selected(automatic)
                    .show(ui)
                    .clicked()
                {
                    self.render_node = None;
                }
                for node in &ready.render_nodes {
                    let chosen = self.render_node.as_deref() == Some(node.path.as_str());
                    let mut label = node.path.clone();
                    if let Some(name) = node.name.as_ref().or(node.driver.as_ref()) {
                        label.push_str(&format!("  ·  {name}"));
                    }
                    let mut button = Button::new(label)
                        .variant(if chosen { Variant::PRIMARY } else { Variant::SECONDARY })
                        .selected(chosen);
                    if let Some(reason) = render_node_disabled_reason(node) {
                        button =
                            button.enabled(false).tooltip(TooltipSpec::new(node.path.clone()).disabled_text(reason));
                    }
                    if button.show(ui).clicked() {
                        self.render_node = Some(node.path.clone());
                    }
                }
            });
            if self.render_node.is_none() {
                let default = ready.default_node.as_deref().unwrap_or("none ready for 3D");
                caption(ui, &format!("Automatic uses the host's boot GPU when it can, now {default}."));
            }
        } else if let Some(node) = &self.render_node {
            readout(ui, "Saved render node", node);
        }
        if self.display.is_3d() {
            let config = Definition {
                display: self.display,
                architecture: self.architecture,
                render_node: self.render_node.clone(),
                vram_mib: self.vram_mib,
                memory_mib: self.memory.trim().parse().unwrap_or(2048),
                ..Default::default()
            };
            match boxcraft_engine::renderer(&config) {
                Some(Ok(renderer)) => readout(ui, "Renderer", &renderer),
                Some(Err(why)) => {
                    readout(ui, "Renderer", "None: this machine will not start with 3D here");
                    // The host's reason is already said above. A reason of this machine's own, such as its node, is not.
                    let host = if self.display == DisplayAdapter::Venus { &ready.vulkan } else { &ready.opengl };
                    if host.is_none() {
                        caption(ui, &why);
                    }
                }
                None => {}
            }
        }
        caption(
            ui,
            "3D gives the guest close access to this computer's GPU: use it only for guests you trust. A Linux guest needs Mesa's virgl driver for OpenGL and its Venus driver for Vulkan, which current desktop distributions include. Windows has no driver for it, so Windows guests are refused. Saving a 3D guest's state to disk is not expected to work.",
        );
        caption(ui, ready.note);
        if ready.supported && action(ui, "Check again", "refresh", Variant::GHOST) {
            self.readiness_3d = Some(boxcraft_engine::readiness_3d(true));
        }
    }

    fn network_page(&mut self, ui: &mut Ui, event: &mut Option<Event>) {
        if super::DISK_NETWORK_HOST {
            self.network_choices(ui);
            caption(ui, "This setting takes effect on the next disk boot. Live ISO sessions are offline.");
            if super::HYPERV_MANAGED_HOST {
                caption(
                    ui,
                    "NAT attaches the guest to the Hyper-V Default Switch. Port forwarding is not available on Windows: this computer reaches the guest at the guest's own address.",
                );
            }
        } else {
            readout(ui, "Saved network", self.network.label());
            caption(ui, "Guests on this host run offline. The saved configuration is unchanged.");
        }
        // Only QEMU forwards ports, for the disks it runs on Linux and on a Mac. The line above says so on Windows.
        if super::HYPERV_MANAGED_HOST {
            return;
        }
        ui.add_space(super::gaps(ui).section);
        super::section(ui, "Virtual networks");
        caption(
            ui,
            "Create or edit library-defined named networks with custom subnets, DHCP ranges, IPv6, DNS domains or \
             isolated segments.",
        );
        if Button::new("Virtual networks…").variant(Variant::SECONDARY).show(ui).clicked() {
            *event = Some(Event::Open(Linked::VirtualNetworks));
        }
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Port forwarding");
        match &self.links.no_forwarding {
            None => self.link(
                ui,
                event,
                Linked::Forwarding,
                "Port forwarding…",
                "Port forwarding cannot be changed for this machine right now.",
            ),
            Some(why) => caption(ui, why),
        }
    }

    fn devices_page(&mut self, ui: &mut Ui) {
        super::section(ui, "Guest watchdog");
        let has_qemu = self.runs_on_qemu || (super::PERSISTENT_HOST && !self.fixed_disk);
        let x86 = self.architecture.resolved() != Architecture::Aarch64;
        if self.watchdog || (x86 && has_qemu) {
            Checkbox::new(Bind::bound(&mut self.watchdog)).label("Add a guest watchdog").show(ui);
            caption(
                ui,
                "Restarts a guest if its watchdog service stops responding. The guest needs a watchdog driver and service. Set On guest reset to Restart. This applies at the next start from disk, not during installation or a live ISO session.",
            );
        } else {
            caption(ui, "A guest watchdog is available only for x86 QEMU disk guests.");
        }
        ui.add_space(super::gaps(ui).section);
        self.guest_agent_section(ui, super::PERSISTENT_HOST || self.runs_on_qemu);
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Random number generator");
        // Only a QEMU disk guest has the device, on Linux and on a Mac alike.
        if super::PERSISTENT_HOST || self.runs_on_qemu {
            Checkbox::new(Bind::bound(&mut self.rng)).label("Add a random number generator").show(ui);
            caption(
                ui,
                "On for new machines. A VirtIO device on PCI slot 4 gives the guest random numbers from this computer, so it need not wait for its own when it starts. A guest without its driver ignores it. It applies at the next start from disk, and turning it on in a machine saved without it can move devices that have no fixed slot by one, which an installed system notices.",
            );
        } else {
            readout(ui, "Saved random number generator", if self.rng { "On" } else { "Off" });
            caption(ui, &format!("The random number generator is offered for QEMU disk guests. {ELSEWHERE}"));
        }
        ui.add_space(super::space(ui).inset.page_gap);
        self.usb_devices_section(ui, super::PERSISTENT_HOST);
        ui.add_space(super::gaps(ui).section);
        super::section(ui, "GPU passthrough");
        caption(
            ui,
            if super::PERSISTENT_HOST {
                "Handing a spare GPU of this computer to the guest is chosen for one start at a time and is never saved: choose USB & GPU on the machine overview before starting from disk. Under each GPU it lists the host preparation for this computer, step by step, with the commands to run yourself."
            } else {
                "Handing a spare GPU of this computer to the guest is offered for QEMU disk guests on Linux x86-64. There, USB & GPU on the machine overview and boxcraft-cli gpu-readiness --steps guide the host preparation."
            },
        );
        ui.add_space(super::gaps(ui).section);
        super::section(ui, "GPU partition");
        self.gpu_partition_section(ui);
    }

    fn usb_devices_section(&mut self, ui: &mut Ui, offered: bool) {
        use boxcraft_engine::UsbDevice;
        super::section(ui, "USB devices");
        if !offered {
            if !self.usb_devices.is_empty() {
                let names = self.usb_devices.iter().map(UsbDevice::display_name).collect::<Vec<_>>().join(", ");
                readout(ui, "Saved USB devices", &names);
            }
            caption(
                ui,
                &format!(
                    "Saved USB passthrough devices and live USB hot-plugging are offered for QEMU disk guests on Linux x86-64. {ELSEWHERE}"
                ),
            );
            return;
        }
        caption(
            ui,
            "Saved host USB devices attach when this guest starts from disk. A missing, blocked or already-held device warns without failing the start. While the guest runs, use Devices → USB devices… in its console or boxcraft-cli device to attach or detach devices.",
        );
        if self.usb_devices.is_empty() {
            caption(ui, "No saved USB devices.");
        } else {
            let mut remove = None;
            for (index, saved) in self.usb_devices.iter().enumerate() {
                ui.push_id(index, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        Text::new(saved.display_name()).show(ui);
                        if !self.running && action(ui, "Remove", "trash", Variant::GHOST) {
                            remove = Some(index);
                        }
                    });
                });
            }
            if let Some(index) = remove {
                self.usb_devices.remove(index);
            }
        }
        if self.running {
            return;
        }
        ui.add_space(super::gaps(ui).inline);
        if action(ui, "Scan host USB devices", "refresh", Variant::SECONDARY) {
            self.host_usb = Some(boxcraft_engine::devices().into_iter().filter(|d| !d.gpu).collect());
        }
        let Some(host_usb) = self.host_usb.clone() else {
            return;
        };
        if host_usb.is_empty() {
            caption(ui, "No host USB devices detected.");
            return;
        }
        let at_limit = self.usb_devices.len() >= UsbDevice::MAX_PER_MACHINE;
        for dev in &host_usb {
            let (Some(vendor), Some(product)) = (&dev.vendor, &dev.product) else { continue };
            let title = if dev.label.trim().is_empty() {
                format!("{vendor}:{product}")
            } else {
                format!("{} ({vendor}:{product})", dev.label.trim())
            };
            ui.push_id(&dev.id, |ui| {
                if let Some(reason) = &dev.blocked {
                    caption(ui, &format!("{title} — {reason}"));
                    return;
                }
                let clean_label: String = dev
                    .label
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(UsbDevice::MAX_LABEL_CHARS)
                    .collect::<String>()
                    .trim()
                    .to_owned();
                let by_id = UsbDevice {
                    vendor: vendor.clone(),
                    product: product.clone(),
                    bus: None,
                    port: None,
                    label: clean_label.clone(),
                };
                let by_port = dev.bus.zip(dev.port.clone()).map(|(bus, port)| UsbDevice {
                    vendor: vendor.clone(),
                    product: product.clone(),
                    bus: Some(bus),
                    port: Some(port),
                    label: clean_label,
                });
                ui.horizontal_wrapped(|ui| {
                    Text::new(title).show(ui);
                    let id_saved = self.usb_devices.iter().any(|u| {
                        u.vendor.eq_ignore_ascii_case(&by_id.vendor)
                            && u.product.eq_ignore_ascii_case(&by_id.product)
                            && u.bus.is_none()
                    });
                    if Button::new("Save (vendor:product)")
                        .variant(Variant::SECONDARY)
                        .enabled(!at_limit && !id_saved)
                        .show(ui)
                        .clicked()
                    {
                        self.usb_devices.push(by_id);
                    }
                    if let Some(pinned) = by_port {
                        let port_saved = self.usb_devices.iter().any(|u| {
                            u.vendor.eq_ignore_ascii_case(&pinned.vendor)
                                && u.product.eq_ignore_ascii_case(&pinned.product)
                                && u.bus == pinned.bus
                                && u.port == pinned.port
                        });
                        if Button::new(format!(
                            "Save (port {}-{})",
                            pinned.bus.unwrap(),
                            pinned.port.as_deref().unwrap_or("")
                        ))
                        .variant(Variant::SECONDARY)
                        .enabled(!at_limit && !port_saved)
                        .show(ui)
                        .clicked()
                        {
                            self.usb_devices.push(pinned);
                        }
                    }
                });
            });
        }
    }

    /// Hyper-V GPU partitioning: a share of this computer's GPU for a Windows guest, saved with the machine.
    fn gpu_partition_section(&mut self, ui: &mut Ui) {
        use boxcraft_engine::gpu_partition;
        let Some(report) = &self.gpu_report else {
            if self.gpu_partition {
                readout(ui, "Saved GPU partition", "On");
            }
            caption(
                ui,
                &format!("GPU partitioning is a Hyper-V feature for Windows guests on a Windows host. {ELSEWHERE}"),
            );
            return;
        };
        Checkbox::new(Bind::bound(&mut self.gpu_partition))
            .label("Give the guest a partition of this computer's GPU")
            .show(ui);
        // Auto is UEFI for a 64-bit guest on Windows. A 32-bit guest always has BIOS.
        let firmware = match (self.architecture.resolved(), self.firmware) {
            (Architecture::X86, _) | (_, Firmware::Bios) => Firmware::Bios,
            _ => Firmware::Uefi,
        };
        if let Some(reason) = gpu_partition::refusal(self.guest.trim(), firmware) {
            caption(ui, &format!("This machine cannot start with it: {reason}"));
        }
        match (&report.blocked, report.gpus.as_slice()) {
            (Some(reason), _) => caption(ui, reason),
            (None, gpus) => {
                for gpu in gpus {
                    let name = gpu.name.as_deref().unwrap_or(&gpu.instance_path);
                    let driver = gpu.driver_version.as_deref().map_or(String::new(), |v| format!(", driver {v}"));
                    readout(ui, "Partitionable GPU", &format!("{name}{driver}"));
                }
            }
        }
        caption(ui, gpu_partition::SUPPORT);
        for (n, step) in report.steps.iter().enumerate() {
            caption(ui, &format!("{}. {step}", n + 1));
        }
    }

    fn guest_agent_section(&mut self, ui: &mut Ui, offered: bool) {
        super::section(ui, "Guest agent");
        // Only a QEMU disk guest has the channel, on Linux and on a Mac alike.
        if offered {
            let before = self.guest_agent.unwrap_or_else(|| agent_by_default(self.guest.trim()));
            let mut on = before;
            Checkbox::new(Bind::bound(&mut on)).label("Add the guest agent channel").show(ui);
            if on != before {
                self.guest_agent = Some(on);
            }
            caption(
                ui,
                "On by default, except for guests labelled DOS, OS/2, ReactOS or a Windows before 10: they have no agent and ask for a driver for the channel's device. Guest details, sending and fetching files, time sync and guest commands need the channel and qemu-guest-agent running in the guest. It applies at the next start from disk and moves the machine's other devices by one slot, which an installed system notices. A machine that shares its clipboard keeps the channel's controller.",
            );
        } else {
            caption(
                ui,
                &format!(
                    "The guest agent channel is offered for QEMU disk guests on Linux x86-64 and on an Apple silicon Mac. {ELSEWHERE}"
                ),
            );
        }
    }

    fn security_page(&mut self, ui: &mut Ui, event: &mut Option<Event>) {
        if !super::PERSISTENT_HOST {
            // QEMU gives an Arm64 guest on a Mac a TPM from swtpm, as `create --tpm` and `start` do.
            let tpm = self.runs_on_qemu && boxcraft_engine::tpm_offered(self.architecture).is_ok();
            if tpm {
                self.tpm_section(ui);
                ui.add_space(super::gaps(ui).section);
            } else {
                readout(ui, "Saved TPM", if self.tpm { "On" } else { "Off" });
            }
            // And Secure Boot, from an Arm Secure Boot build when one is installed, as `create --secure-boot` does.
            let secure_boot = self.runs_on_qemu
                && cfg!(all(target_os = "macos", target_arch = "aarch64"))
                && self.architecture.resolved() == Architecture::Aarch64;
            if secure_boot {
                super::section(ui, "Secure Boot");
                self.secure_boot(ui);
                ui.add_space(super::gaps(ui).section);
            } else {
                readout(ui, "Saved Secure Boot", self.secure_boot.label());
                beside(ui, &self.problem, Field::SecureBoot);
            }
            if super::HYPERV_MANAGED_HOST && !self.runs_on_qemu {
                // Not run on hardware yet: see docs/HOSTS.md, TPM and Secure Boot on Hyper-V.
                caption(ui, HYPERV_SECURITY);
                return;
            }
            let limits = if secure_boot {
                "Disk encryption is offered for QEMU disk guests on Linux x86-64, and Secure Boot for x86-64 guests there."
            } else if tpm {
                "Secure Boot is offered for QEMU disk guests on Linux x86-64 and for Arm64 QEMU disk guests on an Apple silicon Mac. Disk encryption is offered for QEMU disk guests on Linux x86-64."
            } else {
                "The TPM and Secure Boot are offered for QEMU disk guests on Linux x86-64 and for Arm64 QEMU disk guests on an Apple silicon Mac. Disk encryption is offered for QEMU disk guests on Linux x86-64."
            };
            caption(ui, &format!("{limits} {ELSEWHERE}"));
            return;
        }
        self.tpm_section(ui);
        // A QEMU disk boot configures it. Other starts refuse a machine that has it on.
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Secure Boot");
        self.secure_boot(ui);
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Disk encryption");
        saved(
            ui,
            "System disk",
            match self.links.encrypted {
                Some(true) => "Encrypted. BoxCraft asks for the passphrase at every start.",
                Some(false) => "Not encrypted",
                None if self.fixed_disk => "Could not be read",
                None => "No disk yet. Its first disk can be created encrypted.",
            },
        );
        self.link_button(
            ui,
            event,
            Linked::Encryption,
            "Disk encryption…",
            "Disk encryption cannot be changed for this machine right now.",
        );
    }

    /// Data disks of a Linux disk guest. Each action runs at once on the powered-off machine.
    fn data_disk_rows(&mut self, ui: &mut Ui, event: &mut Option<Event>) {
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Data disks");
        for (index, disk) in self.data_disks.iter().enumerate() {
            ui.horizontal_wrapped(|ui| {
                field_label(ui, "Data disk");
                Text::new(format!("{}   ·   {} GiB", index + 1, disk.gib)).show(ui);
                if self.confirm_data_disk == Some(disk.id) {
                    Text::new("Delete this disk and everything on it?").show(ui);
                    if action(ui, "Delete disk", "trash", Variant::PRIMARY) {
                        *event = Some(Event::RemoveDataDisk(disk.id));
                        self.confirm_data_disk = None;
                    }
                    if Button::new("Keep").show(ui).clicked() {
                        self.confirm_data_disk = None;
                    }
                } else if action(ui, "Remove…", "trash", Variant::GHOST) {
                    self.confirm_data_disk = Some(disk.id);
                }
            });
        }
        if self.data_disks.len() < self.data_disk_limit {
            field(ui, "New disk (GiB)", &mut self.new_data_disk, "GiB");
            let size = self.new_data_disk.trim().parse().ok().filter(|gib| *gib > 0);
            let add = Button::new("Add data disk").variant(Variant::SECONDARY).enabled(size.is_some()).show(ui);
            if let (true, Some(gib)) = (add.clicked(), size) {
                *event = Some(Event::AddDataDisk(gib));
                self.new_data_disk.clear();
            }
        }
        caption(
            ui,
            "An empty disk the guest partitions and formats itself. Adding or removing one happens at once, while the machine is powered off. Removing a disk deletes its file for good and requires deleting snapshots that include it first. A 64-bit machine takes 3 data disks, and a 32-bit machine or one with an IDE disk controller takes 1. Offline snapshots and clones cover attached data disks; appliance exports do not.",
        );
    }

    /// One row per device: the system disk, data disks on Linux and a single optical drive.
    fn storage(&mut self, ui: &mut Ui, event: &mut Option<Event>) {
        super::section(ui, "Hard disk");
        self.disk_capacity(ui);
        if let Some((_, used)) = &self.disk_usage {
            readout(ui, "Used", &format!("{} on this computer", super::activity::bytes(*used)));
            if action(ui, "Show folder", "folder_open", Variant::SECONDARY) {
                *event = Some(Event::RevealDisk);
            }
        }
        caption(
            ui,
            if self.fixed_disk && (super::PERSISTENT_HOST || self.qemu_disk) {
                "The disk file grows as the guest writes to it. To enlarge the disk, enter a larger capacity and save while the machine is powered off and has no snapshots. It cannot shrink, and the guest must then extend its own partitions. Architecture and firmware are fixed. Snapshots, Clone and Remove are on the machine overview."
            } else if self.fixed_disk {
                "The disk grows as the guest writes to it. Its capacity, architecture and firmware are fixed. Snapshots, Clone and Remove are on the machine overview."
            } else if super::MANAGED_DISK_HOST {
                "Not created yet. Saving this capacity does not create a disk. Create one from the machine overview."
            } else {
                "This is a planned capacity. This host currently supports live ISOs, not writable virtual disks."
            },
        );
        // Only QEMU has the choice, a 32-bit guest is on the legacy PC already and the Arm board decides for itself.
        let qemu = super::PERSISTENT_HOST || self.runs_on_qemu;
        if qemu && self.architecture.resolved() == Architecture::X86_64 {
            choices(ui, "Disk controller", &mut self.disk_controller, DiskController::ALL, DiskController::label);
            caption(
                ui,
                "SATA by default. IDE gives a 64-bit guest the legacy PC that 32-bit guests always have, for systems that look for their disk and CD on IDE ports only, such as TempleOS. It leaves room for 1 data disk. VirtIO block and NVMe put the disk and data disks on PCI slots 5 to 8 of an x86-64 guest, which then needs a driver for them, and leave the CD on SATA. A choice applies at the next start. A system installed on one controller may not start on another.",
            );
        } else if qemu && self.architecture.resolved() == Architecture::Aarch64 {
            caption(
                ui,
                "An Arm64 machine has its disks on VirtIO block, or on NVMe for Windows, so it has no disk controller choice.",
            );
        } else if qemu {
            caption(
                ui,
                "A 32-bit machine always has its disk and CD on IDE ports, so it has no disk controller choice.",
            );
        }
        match &self.no_data_disks {
            None if self.fixed_disk => self.data_disk_rows(ui, event),
            None if super::PERSISTENT_HOST => {
                caption(ui, "Data disks and the floppy drive are offered once this machine has a disk.")
            }
            None => caption(ui, "Data disks are offered once this machine has a disk."),
            Some(why) => caption(ui, why),
        }
        if !qemu {
            caption(ui, "The disk controller choice is offered for QEMU disk guests.");
        }
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Optical drive");
        let disc = self.iso.as_ref().and_then(|iso| iso.file_name()).map(|name| name.to_string_lossy().into_owned());
        readout(ui, "Disc", disc.as_deref().unwrap_or("Empty"));
        ui.horizontal_wrapped(|ui| {
            if action(ui, "Choose ISO…", "folder_open", Variant::SECONDARY) {
                *event = Some(Event::ChooseIso);
            }
            if self.iso.is_some() && action(ui, "Remove disc", "x_circle", Variant::GHOST) {
                self.iso = None;
            }
        });
        caption(
            ui,
            if self.kept_disc {
                "Read-only. The disc applies when you save and is remembered on this computer until you remove it. Start from disk inserts it and boots the disk. Boot installer boots the disc once."
            } else {
                "Read-only. The disc applies when you save and stays selected until you close BoxCraft."
            },
        );
        // Only x86 QEMU disk guests on Linux and on a Mac have the drive. Hyper-V and Apple guests are not offered one.
        match &self.no_floppy {
            None if self.fixed_disk => self.floppy_rows(ui, event),
            Some(why) if !super::PERSISTENT_HOST => {
                ui.add_space(super::gaps(ui).section);
                super::section(ui, "Floppy drive");
                caption(ui, why);
            }
            _ => {}
        }
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Snapshots");
        let why = if super::APPLE_MANAGED_HOST {
            "On a Mac, snapshots and automatic snapshots are offered for a disk QEMU runs. Apple's Virtualization framework has no snapshots. The saved number is kept."
        } else if !super::DISK_COPY_HOST {
            "This computer cannot take snapshots. The saved number is kept for one that can."
        } else if !self.fixed_disk {
            "Snapshots need a disk. Create one from the machine overview."
        } else {
            "Snapshots are not available for this machine right now."
        };
        self.link(ui, event, Linked::Snapshots, "Snapshots…", why);
    }

    fn floppy_rows(&mut self, ui: &mut Ui, event: &mut Option<Event>) {
        ui.add_space(super::space(ui).inset.page_gap);
        super::section(ui, "Floppy drive");
        let name = self
            .floppy
            .as_ref()
            .and_then(|(image, _)| image.file_name())
            .map(|name| name.to_string_lossy().into_owned());
        readout(ui, "Disk", name.as_deref().unwrap_or("Empty"));
        ui.horizontal_wrapped(|ui| {
            if action(ui, "Choose floppy image…", "folder_open", Variant::SECONDARY) {
                *event = Some(Event::ChooseFloppy);
            }
            if self.floppy.is_some() && action(ui, "Remove floppy", "x_circle", Variant::GHOST) {
                self.floppy = None;
            }
        });
        if let Some((_, writable)) = &mut self.floppy {
            Checkbox::new(Bind::bound(writable)).label("Let the guest write to this image").show(ui);
        }
        caption(
            ui,
            "Drive A: for installers and boot disks that come on floppies. A raw image of a standard size, from 160 KB to 2.88 MB. Write-protected unless you allow writing. It applies when you save and is remembered on this computer. A floppy in the drive boots before the disk, so remove it when the installer is done. While the guest runs, change or eject the disk from the console's Devices menu.",
        );
    }

    /// The name and guest fields. With `focus` the name takes the focus, as the first field of the page.
    fn general(&mut self, ui: &mut Ui, focus: bool) {
        focused_checked_field(ui, "Name", &mut self.name, "My virtual machine", &mut self.problem, Field::Name, focus);
        self.guest_picker(ui);
    }

    fn guest_picker(&mut self, ui: &mut Ui) {
        let guest = self.guest.clone();
        ui.horizontal(|ui| {
            field_label(ui, "Guest OS");
            let picker = ComboBox::new("Guest OS", Bind::bound(&mut self.guest), &self.guest_options)
                .id_salt("Guest OS")
                .placeholder("Choose an operating system")
                .sizing(Sizing::FillWidth);
            let picker = take_focus(ui, picker, &mut self.problem, Field::Guest);
            let picked = picker.show(ui);
            self.guest_overridden |= picked.edit.response.changed() || picked.edit.submitted;
        });
        self.problem.edited(Field::Guest, self.guest != guest);
        beside(ui, &self.problem, Field::Guest);
    }

    fn secure_boot(&mut self, ui: &mut Ui) {
        let before = self.secure_boot;
        if self.firmware != Firmware::Uefi
            || self.architecture == Architecture::X86
            || self.disk_controller == DiskController::Ide
            || self.machine_type == MachineType::Pc
        {
            const REASON: &str =
                "Secure Boot needs UEFI firmware on a 64-bit Q35 machine with a disk controller other than IDE.";
            if !self.secure_boot.is_off() || (self.fixed_disk && self.secure_boot != self.secure_boot_saved) {
                choices_where(ui, "Secure Boot", &mut self.secure_boot, SecureBoot::ALL, SecureBoot::label, |mode| {
                    (!mode.is_off()).then_some(REASON)
                });
            }
            caption(ui, REASON);
        } else {
            choices(ui, "Secure Boot", &mut self.secure_boot, SecureBoot::ALL, SecureBoot::label);
            let arm = usize::from(self.architecture.resolved() == Architecture::Aarch64);
            let (about, missing) = match self.secure_boot {
                SecureBoot::Off => ("Off by default. The firmware has no Secure Boot.", None),
                SecureBoot::Capable => (
                    "The firmware can do Secure Boot, but no keys are enrolled, so it checks no signatures and the guest reports Secure Boot as off. This protects nothing. Windows 11 Setup accepts it together with a TPM.",
                    self.secure_boot_missing[arm][0].as_ref(),
                ),
                SecureBoot::Enforcing => (
                    "The machine starts from this computer's variables file with keys enrolled, usually Microsoft's, and its firmware refuses boot loaders those keys did not sign. The guest's firmware setup can still remove the keys.",
                    self.secure_boot_missing[arm][1].as_ref(),
                ),
            };
            caption(ui, about);
            if self.secure_boot == SecureBoot::Enforcing && missing.is_none() {
                caption(
                    ui,
                    if self.secure_boot_microsoft[arm] {
                        "This computer's variables file has Microsoft's keys enrolled, which Windows starts with."
                    } else {
                        "This computer's variables file does not have Microsoft's keys enrolled, so it refuses Windows' own boot manager."
                    },
                );
            }
            if let Some(reason) = missing {
                caption(ui, reason);
            }
        }
        self.problem.edited(Field::SecureBoot, self.secure_boot != before);
        if self.fixed_disk && self.secure_boot != self.secure_boot_saved {
            caption(ui, boxcraft_engine::SECURE_BOOT_CHANGE);
            let before_replace = self.replace_variables;
            let replace = Checkbox::new(Bind::bound(&mut self.replace_variables))
                .label("Replace this machine's UEFI variables file");
            take_focus(ui, replace, &mut self.problem, Field::SecureBoot).show(ui);
            self.problem.edited(Field::SecureBoot, self.replace_variables != before_replace);
        }
        beside(ui, &self.problem, Field::SecureBoot);
    }

    fn hardware(&mut self, ui: &mut Ui) {
        if self.fixed_disk {
            readout(ui, "Architecture", self.architecture.label());
            readout(ui, "Firmware", self.firmware.label());
            caption(ui, "Architecture and firmware are fixed for the attached virtual disk.");
        } else {
            choices(ui, "Architecture", &mut self.architecture, Architecture::ALL, Architecture::label);
            // Arm64 has no BIOS and 32-bit x86 no UEFI. Such a choice is off and says so, and stays shown so
            // the form does not jump. One that the new architecture rules out is not left selected.
            let architecture = self.architecture;
            if architecture.firmware_refusal(self.firmware).is_some() {
                self.firmware = Firmware::Auto;
            }
            choices_where(ui, "Firmware", &mut self.firmware, Firmware::ALL, Firmware::label, |firmware| {
                architecture.firmware_refusal(firmware)
            });
            if architecture.resolved() != Architecture::X86_64 && self.machine_type != MachineType::Auto {
                self.machine_type = MachineType::Auto;
            }
        }
        if (super::PERSISTENT_HOST || super::APPLE_MANAGED_HOST) && self.architecture.resolved() == Architecture::X86_64
        {
            let before = self.machine_type;
            let disk_controller = self.disk_controller;
            let secure_boot = self.secure_boot;
            choices_where(ui, "Machine type", &mut self.machine_type, MachineType::ALL, MachineType::label, |mt| {
                match mt {
                    MachineType::Q35 if disk_controller == DiskController::Ide => {
                        Some("Q35 has no legacy IDE controller. Switch Disk controller away from IDE first.")
                    }
                    MachineType::Pc if disk_controller == DiskController::Sata => Some(
                        "i440FX has IDE ports and no built-in SATA controller. Choose IDE, VirtIO block or NVMe under Disk controller first.",
                    ),
                    MachineType::Pc if !secure_boot.is_off() => {
                        Some("i440FX cannot run Secure Boot. Turn Secure Boot off first.")
                    }
                    _ => None,
                }
            });
            self.problem.edited(Field::MachineType, self.machine_type != before);
            caption(
                ui,
                "Chipset for an x86-64 QEMU disk guest. Automatic chooses Q35 for SATA, VirtIO block and NVMe, and i440FX for IDE.",
            );
            beside(ui, &self.problem, Field::MachineType);
        }
        let cpus = self.cpus.clone();
        checked_field(ui, "Virtual CPUs", &mut self.cpus, "Count", &mut self.problem, Field::Cpus);
        self.problem.edited(Field::Sockets, self.cpus != cpus);
        // Only QEMU reads the processor settings. Hyper-V and Apple guests get the count alone.
        if super::PERSISTENT_HOST {
            self.processor(ui);
        } else if super::APPLE_MANAGED_HOST && self.architecture.resolved() == Architecture::X86_64 {
            self.cpu_model(ui, true);
        }
        checked_field(ui, "Memory (MiB)", &mut self.memory, "MiB", &mut self.problem, Field::Memory);
    }

    fn ensure_cpu_report(&mut self, ctx: &egui::Context) -> Option<&boxcraft_engine::HostCpuReport> {
        if let Some(rx) = &self.cpu_probe {
            match rx.try_recv() {
                Ok(report) => {
                    self.cpu_probe = None;
                    self.cpu_model_options = None;
                    if matches!(self.processor.model, CpuModel::Named(_))
                        && self.named_cpu_model.is_empty()
                        && let Some(first) = report.host_model.as_deref().or_else(|| {
                            report.models.iter().find(|m| m.runnable && m.migration_safe).map(|m| m.name.as_str())
                        })
                    {
                        self.named_cpu_model = first.to_owned();
                        self.processor.model = CpuModel::Named(self.named_cpu_model.clone());
                    }
                    self.cpu_report = Some(report);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.cpu_probe = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.cpu_report.is_none() && self.cpu_probe.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let wake = ctx.clone();
            self.cpu_probe = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(boxcraft_engine::cpu_models());
                wake.request_repaint();
            });
        }
        self.cpu_report.as_ref()
    }

    fn cpu_model(&mut self, ui: &mut Ui, emulated: bool) {
        let before = self.processor.model.clone();
        let is_named = matches!(self.processor.model, CpuModel::Named(_));
        ui.horizontal_wrapped(|ui| {
            field_label(ui, "CPU model");
            for preset in CpuModel::PRESETS {
                let selected = self.processor.model == preset;
                let disabled_reason = (emulated && preset == CpuModel::HostModel)
                    .then_some("Copy host CPU configuration (host-model) needs native x86-64 virtualization.");
                let label = if emulated { preset.emulated_label() } else { preset.label() }.to_owned();
                let mut button = Button::new(label)
                    .variant(if selected { Variant::PRIMARY } else { Variant::SECONDARY })
                    .selected(selected)
                    .enabled(disabled_reason.is_none());
                if let Some(reason) = disabled_reason {
                    button = button.tooltip(TooltipSpec::new(reason));
                }
                if button.show(ui).clicked() {
                    self.processor.model = preset;
                }
            }
            if Button::new("Named model")
                .variant(if is_named { Variant::PRIMARY } else { Variant::SECONDARY })
                .selected(is_named)
                .show(ui)
                .clicked()
                && !is_named
            {
                if self.named_cpu_model.is_empty()
                    && let Some(report) = &self.cpu_report
                    && let Some(first) = report.host_model.as_deref().or_else(|| {
                        report.models.iter().find(|m| m.runnable && m.migration_safe).map(|m| m.name.as_str())
                    })
                {
                    self.named_cpu_model = first.to_owned();
                }
                self.processor.model = CpuModel::Named(self.named_cpu_model.clone());
            }
        });
        if matches!(self.processor.model, CpuModel::Named(_)) {
            let report = self.ensure_cpu_report(ui.ctx()).cloned();
            let options = if let Some(report) = &report {
                self.cpu_model_options.get_or_insert_with(|| {
                    report
                        .models
                        .iter()
                        .filter(|m| m.runnable && matches!(m.name.parse::<CpuModel>(), Ok(CpuModel::Named(_))))
                        .map(|m| Entry::new(m.name.clone(), m.name.clone()))
                        .collect()
                })
            } else {
                self.cpu_model_options.get_or_insert_with(Vec::new)
            };
            let before_name = self.named_cpu_model.clone();
            FieldGroup::new("Named CPU model").show(ui, |ui, _| {
                FormField::new("Named CPU model").show(ui, |ui, _| {
                    let picker = ComboBox::new("Named CPU model", Bind::bound(&mut self.named_cpu_model), options)
                        .id_salt("Named CPU model")
                        .placeholder("e.g. Skylake-Client-v4")
                        .sizing(Sizing::Fill);
                    take_focus(ui, picker, &mut self.problem, Field::CpuModel).show(ui);
                });
            });
            if self.named_cpu_model != before_name {
                self.processor.model = CpuModel::Named(self.named_cpu_model.trim().to_owned());
            }
            let trimmed = self.named_cpu_model.trim();
            if let Some(report) = &report {
                if let Some(found) = report.models.iter().find(|m| m.name == trimmed)
                    && !found.runnable
                {
                    caption(
                        ui,
                        &format!(
                            "This host cannot run {trimmed}: QEMU reports missing host features {}.",
                            found.unavailable_features.join(", ")
                        ),
                    );
                }
            } else {
                caption(ui, "Checking host CPU models…");
            }
        } else if self.processor.model == CpuModel::HostModel && !emulated {
            match self.ensure_cpu_report(ui.ctx()) {
                Some(report) => {
                    if let Some(resolved) = report.host_model.as_deref() {
                        caption(ui, &format!("Resolves to {resolved} on this host."));
                    }
                }
                None => caption(ui, "Checking host CPU models…"),
            }
        }
        self.problem.edited(Field::CpuModel, self.processor.model != before);
        beside(ui, &self.problem, Field::CpuModel);
    }

    fn processor(&mut self, ui: &mut Ui) {
        checked_field(ui, "Sockets", &mut self.sockets, "Count", &mut self.problem, Field::Sockets);
        let threads = self.processor.threads;
        choices(ui, "Threads per core", &mut self.processor.threads, &[1, 2], |t| if t == 1 { "1" } else { "2" });
        self.problem.edited(Field::Sockets, self.processor.threads != threads);
        let cores = match (self.cpus.trim().parse::<u16>(), self.sockets.trim().parse::<u16>()) {
            (Ok(cpus), Ok(sockets))
                if sockets > 0
                    && sockets
                        .checked_mul(self.processor.threads)
                        .is_some_and(|per| per > 0 && cpus.is_multiple_of(per)) =>
            {
                (cpus / (sockets * self.processor.threads)).to_string()
            }
            _ => "Sockets times threads per core must divide the virtual CPUs evenly".into(),
        };
        readout(ui, "Cores per socket", &cores);
        choices(ui, "CPU scheduling priority", &mut self.cpu_priority, CpuPriority::ALL, CpuPriority::label);
        checked_field(
            ui,
            "Host CPU affinity",
            &mut self.cpu_affinity,
            "Automatic (e.g. 0-3,6)",
            &mut self.problem,
            Field::CpuAffinity,
        );
        self.cpu_model(ui, false);
        Checkbox::new(Bind::bound(&mut self.processor.mitigations))
            .label("Enable available CPU security flaw mitigations")
            .show(ui);
        caption(
            ui,
            "Adds host-supported x86 security flaw mitigation flags (such as spec-ctrl, ssbd and md-clear) on the next start.",
        );
        let host = &*super::NESTED;
        ui.horizontal_wrapped(|ui| {
            field_label(ui, "Nested virtualization");
            for (choice, label) in [(None, "Follow CPU model"), (Some(true), "Expose"), (Some(false), "Hide")] {
                let selected = self.processor.nested == choice;
                if Button::new(label)
                    .variant(if selected { Variant::PRIMARY } else { Variant::SECONDARY })
                    .selected(selected)
                    .enabled(choice != Some(true) || host.is_ok())
                    .show(ui)
                    .clicked()
                {
                    self.processor.nested = choice;
                }
            }
        });
        let exposed = self.processor.exposes_virtualization(host.is_ok());
        readout(ui, "This machine gets", if exposed { "Virtualization exposed" } else { "Virtualization hidden" });
        caption(
            ui,
            match host {
                Ok(_) => {
                    "Host passthrough gives the guest this computer's processor, including its virtualization extension unless hidden. Baseline is a fixed older Intel model for guests that must not depend on this processor. The settings apply at the next start."
                }
                Err(reason) => reason,
            },
        );
    }

    fn disk_capacity(&mut self, ui: &mut Ui) {
        if !self.fixed_disk {
            checked_field(ui, "Planned disk (GiB)", &mut self.disk, "GiB", &mut self.problem, Field::Disk);
        } else if super::PERSISTENT_HOST || self.qemu_disk {
            checked_field(ui, "Disk capacity (GiB)", &mut self.disk, "GiB", &mut self.problem, Field::Disk);
        } else {
            readout(ui, "Disk capacity", &format!("{} GiB", self.disk));
            beside(ui, &self.problem, Field::Disk);
        }
    }

    fn qemu_disk_available(architecture: Architecture, firmware: Firmware) -> bool {
        let probe = Definition { architecture, firmware, ..Definition::default() };
        boxcraft_engine::disk_engines(&probe)
            .iter()
            .any(|offer| offer.engine == boxcraft_engine::DiskEngine::Qemu && offer.firmware.is_ok())
    }

    fn qemu_network_modes_with(
        &mut self,
        apple_host: bool,
        probe: impl FnOnce(Architecture, Firmware) -> bool,
    ) -> bool {
        if self.guest.trim().starts_with(boxcraft_engine::MACOS) {
            return false;
        }
        if self.fixed_disk {
            return self.runs_on_qemu;
        }
        let key = (self.architecture.resolved(), self.firmware);
        if self.id.is_some()
            && !self.suggested.guest.trim().starts_with(boxcraft_engine::MACOS)
            && key == (self.suggested.architecture.resolved(), self.suggested.firmware)
        {
            return self.runs_on_qemu;
        }
        if !apple_host {
            return false;
        }
        if let Some((cached, offered)) = self.qemu_probe
            && cached == key
        {
            return offered;
        }
        let offered = probe(key.0, key.1);
        self.qemu_probe = Some((key, offered));
        offered
    }

    fn qemu_network_modes(&mut self) -> bool {
        self.qemu_network_modes_with(super::APPLE_MANAGED_HOST, Self::qemu_disk_available)
    }

    fn normalize_network_on(
        &mut self,
        persistent_host: bool,
        hyperv_host: bool,
        disk_network_host: bool,
        apple_host: bool,
        qemu_modes: bool,
    ) {
        if !self.fixed_disk
            && !network_offered_on(
                persistent_host,
                hyperv_host,
                disk_network_host,
                apple_host,
                self.network,
                qemu_modes,
            )
            && (self.id.is_none() || self.network != self.suggested.network)
        {
            self.network = Network::Nat;
        }
    }

    fn normalize_network(&mut self) {
        let qemu_modes = self.qemu_network_modes();
        self.normalize_network_on(
            super::PERSISTENT_HOST,
            super::HYPERV_MANAGED_HOST,
            super::DISK_NETWORK_HOST,
            super::APPLE_MANAGED_HOST,
            qemu_modes,
        );
    }

    fn network_choices(&mut self, ui: &mut Ui) {
        let qemu_modes = self.qemu_network_modes();
        self.normalize_network();
        ui.horizontal_wrapped(|ui| {
            field_label(ui, "Network");
            for mode in Network::ALL {
                if Button::new(mode.label())
                    .variant(if self.network == mode { Variant::PRIMARY } else { Variant::SECONDARY })
                    .selected(self.network == mode)
                    .enabled(network_offered(mode, qemu_modes))
                    .show(ui)
                    .clicked()
                {
                    self.network = mode;
                }
            }
        });
        self.bridge_choices(ui);
        self.virtual_network_choices(ui);
        let (primary, secondary) =
            network_captions(super::PERSISTENT_HOST, super::APPLE_MANAGED_HOST, self.network, qemu_modes);
        if let Some(note) = primary {
            caption(ui, note);
        }
        if let Some(note) = secondary {
            caption(ui, note);
        }
        if super::PERSISTENT_HOST {
            // Only where QEMU builds the adapter. Hidden while Disconnected, which has none.
            if matches!(
                self.network,
                Network::Nat | Network::HostOnly | Network::Internal | Network::Bridged | Network::Named
            ) {
                choices(ui, "Network card", &mut self.network_card, NetworkCard::ALL, NetworkCard::label);
                caption(
                    ui,
                    "Intel e1000 by default. AMD PCnet is for DOS and other systems from before about 2001, which have no e1000 driver. It applies at the next start from disk. Guided Ubuntu setup prepares the network for the e1000 only.",
                );
            }
            if self.id.is_some()
                && matches!(self.network, Network::Nat | Network::HostOnly | Network::Internal | Network::Named)
            {
                checked_field(
                    ui,
                    "Hold packets (ms)",
                    &mut self.network_delay,
                    "ms",
                    &mut self.problem,
                    Field::NetworkDelay,
                );
                caption(
                    ui,
                    "0 is off. Otherwise QEMU holds this adapter's packets in both directions and releases them together every so many milliseconds, up to 1000. A reply from another computer takes between one and two intervals longer, and transfers slow down sharply. This is not a fixed latency, a bandwidth limit or packet loss.",
                );
            }
        }
    }
    /// The bridges, tap devices or switches a Bridged guest can join, each that cannot be used with its reason.
    /// On a host that cannot bridge, only the reason.
    fn bridge_choices(&mut self, ui: &mut Ui) {
        let found = self.bridging.get_or_insert_with(boxcraft_engine::bridging).clone();
        if !found.supported {
            if let Some(why) = &found.refused {
                caption(ui, why);
            }
            return;
        }
        if self.network != Network::Bridged {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            field_label(ui, "Bridge");
            for uplink in &found.uplinks {
                let chosen = self.bridge == uplink.name;
                if Button::new(format!("{} ({})", uplink.name, uplink.kind.label()))
                    .variant(if chosen { Variant::PRIMARY } else { Variant::SECONDARY })
                    .selected(chosen)
                    .enabled(uplink.refused.is_none())
                    .show(ui)
                    .clicked()
                {
                    self.bridge = uplink.name.clone();
                }
            }
        });
        for uplink in &found.uplinks {
            match (&uplink.refused, &uplink.note) {
                (Some(why), _) => caption(ui, &format!("{} cannot be used: {why}", uplink.name)),
                (None, Some(note)) if self.bridge == uplink.name => caption(ui, note),
                _ => {}
            }
        }
        if let Some(why) = &found.refused {
            caption(ui, why);
        }
        let saved = self.bridge.trim();
        if saved.is_empty() {
            caption(ui, "Choose what the guest joins. A Bridged guest without one does not start.");
        } else if !found.uplinks.iter().any(|uplink| uplink.name == saved) {
            caption(ui, &format!("{saved} is not on this computer now, so the guest would not start."));
        }
        if action(ui, "Check again", "refresh", Variant::GHOST) {
            self.bridging = Some(boxcraft_engine::bridging());
        }
    }

    fn virtual_network_choices(&mut self, ui: &mut Ui) {
        if self.network != Network::Named {
            return;
        }
        if self.virtual_networks.is_empty() {
            caption(
                ui,
                "No named virtual networks exist in this library yet. Open File → Virtual networks… to create one.",
            );
        } else {
            ui.horizontal_wrapped(|ui| {
                field_label(ui, "Virtual network");
                for net in &self.virtual_networks {
                    let chosen = self.virtual_network.eq_ignore_ascii_case(&net.name);
                    let label = if net.active {
                        format!("{} ({})", net.name, net.mode.label())
                    } else {
                        format!("{} ({}, stopped)", net.name, net.mode.label())
                    };
                    if Button::new(label)
                        .variant(if chosen { Variant::PRIMARY } else { Variant::SECONDARY })
                        .selected(chosen)
                        .show(ui)
                        .clicked()
                    {
                        self.virtual_network = net.name.clone();
                        self.problem.edited(Field::VirtualNetwork, true);
                    }
                }
            });
        }
        let saved = self.virtual_network.trim();
        if saved.is_empty() {
            caption(ui, "Choose a named virtual network. A guest set to Named network without one does not start.");
        } else if let Some(net) = self.virtual_networks.iter().find(|net| net.name.eq_ignore_ascii_case(saved)) {
            caption(ui, &crate::networks::network_summary(net));
            if !net.active {
                caption(ui, &format!("{saved} is stopped. Start it in Virtual networks before starting this guest."));
            }
            if net.mode == boxcraft_engine::VirtualNetworkMode::Internal && !super::PERSISTENT_HOST {
                caption(ui, &format!("{saved} is an Internal segment, which starts only on Linux x86-64 QEMU hosts."));
            }
        } else {
            caption(ui, &format!("{saved} is not in this library, so the guest would not start."));
        }
        if let Some(why) = self.problem.about(Field::VirtualNetwork) {
            super::problem(ui, why);
        }
    }

    fn qemu_sound_offered_with(
        &mut self,
        persistent_host: bool,
        apple_host: bool,
        probe: impl FnOnce(Architecture, Firmware) -> bool,
    ) -> bool {
        if persistent_host {
            return true;
        }
        if !apple_host {
            return false;
        }
        if self.fixed_disk {
            return self.runs_on_qemu;
        }
        self.qemu_network_modes_with(true, probe)
    }

    fn sound_page(&mut self, ui: &mut Ui) {
        let qemu_sound =
            self.qemu_sound_offered_with(super::PERSISTENT_HOST, super::APPLE_MANAGED_HOST, Self::qemu_disk_available);
        let macos_guest = self.guest.trim().starts_with(boxcraft_engine::MACOS);
        match sound_view(cfg!(target_os = "macos"), super::APPLE_MANAGED_HOST, qemu_sound, macos_guest, self.fixed_disk)
        {
            SoundView::Editable(note) => {
                Checkbox::new(Bind::bound(&mut self.sound)).label("Play guest sound on this computer").show(ui);
                if !self.sound {
                    self.microphone = false;
                }
                let arm = self.architecture.resolved() == Architecture::Aarch64;
                choices_where(ui, "Sound model", &mut self.sound_model, SoundModel::ALL, SoundModel::label, |choice| {
                    (arm && choice == SoundModel::Ac97).then_some("AC97 needs an x86 or x86-64 guest.")
                });
                caption(ui, note);
                ui.add_space(crate::gaps(ui).section);
                Checkbox::new(Bind::bound(&mut self.microphone))
                    .label("Share host microphone with guest")
                    .enabled(self.sound)
                    .show(ui);
                caption(
                    ui,
                    "Off by default. Requires Sound above. Exposes a virtual microphone to the guest at the next disk boot and opens one host capture stream. Turn off and restart the guest to revoke access. Guided installs and live ISO sessions never receive microphone input.",
                );
            }
            SoundView::ReadOnly(note) => {
                readout(ui, "Sound", if self.sound { "On" } else { "Off" });
                if self.microphone {
                    readout(ui, "Microphone", "Shared with guest");
                }
                caption(ui, &note);
            }
            SoundView::Elsewhere => {
                elsewhere(ui, "Sound", if self.sound { "On" } else { "Off" }, "Sound is");
                if self.microphone {
                    elsewhere(ui, "Microphone", "Shared with guest", "Microphone input is");
                }
            }
        }
        if !qemu_sound && self.sound_model == SoundModel::Ac97 {
            choices_where(ui, "Sound model", &mut self.sound_model, SoundModel::ALL, SoundModel::label, |choice| {
                (choice == SoundModel::Ac97).then_some("AC97 needs an x86 or x86-64 QEMU disk guest.")
            });
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SoundView {
    Editable(&'static str),
    ReadOnly(String),
    Elsewhere,
}

fn sound_view(macos: bool, apple_host: bool, qemu_sound: bool, macos_guest: bool, fixed_disk: bool) -> SoundView {
    if qemu_sound {
        SoundView::Editable(if macos {
            "Off by default. Plays sound through CoreAudio at the next disk boot. Default gives the guest Intel HD Audio. Microphone input stays off unless enabled below. Adjust or mute it with this Mac's volume controls. Guided installs and live ISO sessions have no sound."
        } else {
            "Off by default. Plays sound through PulseAudio or PipeWire at the next disk boot. Default gives the guest Intel HD Audio. Microphone input stays off unless enabled below. Adjust or mute it in the host's volume mixer. Guided installs and live ISO sessions have no sound."
        })
    } else if apple_host && macos_guest {
        SoundView::ReadOnly(
            "A macOS guest on Apple's Virtualization framework attaches a playback-only VirtIO sound device when Sound is turned on in the optional Raw tab in Machine settings or with boxcraft-cli edit --sound true (not yet checked in a guest)."
                .into(),
        )
    } else if apple_host && fixed_disk {
        SoundView::ReadOnly(format!(
            "Apple's Virtualization framework runs this machine's disk. Sound is offered for QEMU disk guests on Linux x86-64 and on an Apple silicon Mac. {ELSEWHERE}"
        ))
    } else {
        SoundView::Elsewhere
    }
}

/// Whether a disk guest on this host can start with the mode. QEMU on Linux has Host-only and Internal,
/// QEMU on Apple silicon has Host-only, and Hyper-V also bridges. A Mac cannot bridge, and says why below.
pub(super) fn network_offered(mode: Network, runs_on_qemu: bool) -> bool {
    network_offered_on(
        super::PERSISTENT_HOST,
        super::HYPERV_MANAGED_HOST,
        super::DISK_NETWORK_HOST,
        super::APPLE_MANAGED_HOST,
        mode,
        runs_on_qemu,
    )
}

fn network_offered_on(
    persistent_host: bool,
    hyperv_host: bool,
    disk_network_host: bool,
    apple_host: bool,
    mode: Network,
    runs_on_qemu: bool,
) -> bool {
    match mode {
        Network::Disconnected | Network::Nat => true,
        Network::HostOnly | Network::Named => persistent_host || !disk_network_host || (apple_host && runs_on_qemu),
        Network::Internal => persistent_host || !disk_network_host,
        Network::Bridged => persistent_host || hyperv_host || !disk_network_host,
    }
}

fn network_captions(
    persistent_host: bool,
    apple_host: bool,
    mode: Network,
    qemu_modes: bool,
) -> (Option<&'static str>, Option<&'static str>) {
    if persistent_host || (apple_host && qemu_modes) {
        let extra = apple_host.then_some("The Internal private segment is offered on Linux x86-64 hosts.");
        (Some(network_note(mode)), extra)
    } else if apple_host {
        (
            Some(
                "Apple Virtualization disks offer Disconnected or NAT networking. Host-only is offered for QEMU disks, and the Internal private segment on Linux x86-64 hosts.",
            ),
            None,
        )
    } else {
        (None, None)
    }
}

/// What the selected mode gives a QEMU disk guest. Bridged stays disabled on a Mac.
fn network_note(mode: Network) -> &'static str {
    match mode {
        Network::Disconnected => "Disconnected: the guest has no network adapter.",
        Network::Nat => {
            "NAT: the guest reaches the internet, the LAN and this computer. This computer reaches the guest through port forwarding."
        }
        Network::HostOnly => {
            "Host-only: no internet or LAN. This computer reaches the guest through port forwarding, and the guest cannot open connections to this computer."
        }
        Network::Internal => {
            "Internal: a private segment shared with the other running Internal guests of this library, with no route to this computer, the LAN or the internet. There is no DHCP, so set addresses in the guests."
        }
        Network::Bridged => {
            "Bridged: the guest joins the LAN as a computer of its own and gets its address from the LAN's DHCP server. Port forwarding does not apply."
        }
        Network::Named => {
            "Named network: attaches the guest to a library-defined virtual network with its own subnet, DHCP range, optional IPv6 and DNS domain, or isolated segment."
        }
    }
}

const IDLE_PAUSE_PRESETS: [Option<u16>; 5] = [None, Some(15), Some(30), Some(60), Some(120)];

fn idle_pause_label(choice: Option<u16>) -> &'static str {
    match choice {
        None => "Off",
        Some(15) => "15 min",
        Some(30) => "30 min",
        Some(60) => "60 min",
        Some(120) => "2 hours",
        Some(_) => "Custom",
    }
}

fn choices<T: Copy + PartialEq>(
    ui: &mut Ui,
    label: &'static str,
    current: &mut T,
    all: &[T],
    title: fn(T) -> &'static str,
) {
    choices_where(ui, label, current, all, title, |_| None);
}

/// Choices of which some may be off. `off` gives the reason a choice cannot be made, shown when it is pointed at.
fn choices_where<T: Copy + PartialEq>(
    ui: &mut Ui,
    label: &'static str,
    current: &mut T,
    all: &[T],
    title: fn(T) -> &'static str,
    off: impl Fn(T) -> Option<&'static str>,
) {
    ui.horizontal_wrapped(|ui| {
        field_label(ui, label);
        for &choice in all {
            let selected = choice == *current;
            let mut button = Button::new(title(choice))
                .variant(if selected { Variant::PRIMARY } else { Variant::SECONDARY })
                .selected(selected);
            if let Some(reason) = off(choice) {
                button = button.enabled(false).tooltip(TooltipSpec::new(title(choice)).disabled_text(reason));
            }
            if button.show(ui).clicked() {
                *current = choice;
            }
        }
    });
}

/// The label column of a field row.
const FIELD_LABEL_WIDTH: f32 = 118.;

fn field_label(ui: &mut Ui, label: &'static str) {
    ui.vertical(|ui| {
        ui.set_width(FIELD_LABEL_WIDTH);
        Text::new(label).show(ui);
    });
}

/// A saved value that may run to several lines, such as a list of shared folders.
fn saved(ui: &mut Ui, label: &'static str, value: &str) {
    ui.horizontal_top(|ui| {
        field_label(ui, label);
        ui.vertical(|ui| Text::new(value.to_owned()).show(ui));
    });
}

/// A setting only a QEMU disk guest on Linux or a Mac reads, elsewhere: its saved value and one line of why.
/// `subject` starts that line, as "Sound is".
fn elsewhere(ui: &mut Ui, label: &'static str, value: &str, subject: &str) {
    readout(ui, label, value);
    caption(
        ui,
        &format!("{subject} offered for QEMU disk guests on Linux x86-64 and on an Apple silicon Mac. {ELSEWHERE}"),
    );
}

fn readout(ui: &mut Ui, label: &'static str, value: &str) {
    ui.horizontal(|ui| {
        field_label(ui, label);
        Text::new(value.to_owned()).show(ui);
    });
}

fn field(ui: &mut Ui, label: &'static str, value: &mut String, hint: &'static str) {
    text_field(ui, label, value, hint, false);
}

/// A field Save changes can refuse: its refusal is shown under it, and it takes the focus once when refused.
fn checked_field(
    ui: &mut Ui,
    label: &'static str,
    value: &mut String,
    hint: &'static str,
    problem: &mut Problem,
    field: Field,
) {
    focused_checked_field(ui, label, value, hint, problem, field, false);
}

/// A field Save changes can refuse, which also takes the focus with `focus`, as the first field of a page.
fn focused_checked_field(
    ui: &mut Ui,
    label: &'static str,
    value: &mut String,
    hint: &'static str,
    problem: &mut Problem,
    field: Field,
    focus: bool,
) {
    let changed = text_field(ui, label, value, hint, (!ui.is_sizing_pass() && problem.focus(field)) || focus);
    problem.edited(field, changed);
    beside(ui, problem, field);
}

/// Whether the text changed in this pass.
fn text_field(ui: &mut Ui, label: &'static str, value: &mut String, hint: &'static str, focus: bool) -> bool {
    let before = value.clone();
    ui.horizontal(|ui| {
        field_label(ui, label);
        let text =
            TextField::new(label, Bind::bound(&mut *value)).id_salt(label).placeholder(hint).sizing(Sizing::FillWidth);
        let text = if focus { text.request_focus(FocusRequest::Take) } else { text };
        text.show(ui);
    });
    *value != before
}

/// Asks for the focus on a field's control when its refusal is new.
fn take_focus<C: craft_ui::contract::Props>(ui: &Ui, control: C, problem: &mut Problem, field: Field) -> C {
    if !ui.is_sizing_pass() && problem.focus(field) { control.request_focus(FocusRequest::Take) } else { control }
}

/// The refusal about `field`, under it and lined up with the controls.
fn beside(ui: &mut Ui, problem: &Problem, field: Field) {
    if let Some(message) = problem.about(field) {
        ui.horizontal_top(|ui| {
            ui.add_space(FIELD_LABEL_WIDTH + ui.spacing().item_spacing.x);
            ui.vertical(|ui| refusal(ui, message));
        });
    }
}

/// Something Save changes refused: the theme's failure mark beside the words, read out as an alert when it appears.
fn refusal(ui: &mut Ui, message: &str) {
    Notice::new(Tone::Bad, message.to_owned()).announce(Politeness::Assertive).show(ui);
}

/// Why a render node button in Settings → Display is disabled, or `None` when selectable.
fn render_node_disabled_reason(node: &boxcraft_engine::RenderNode) -> Option<String> {
    if !node.accessible {
        Some("BoxCraft cannot open this node. Join the group that owns it, usually render.".into())
    } else if node.software_driver {
        let drv = node.driver.as_deref().unwrap_or("software");
        Some(format!("Software or non-3D driver ({drv}) cannot provide hardware 3D acceleration."))
    } else if node.egl_ready == Some(false) {
        let why = node.egl_error.as_deref().unwrap_or("EGL initialization failed");
        Some(format!("QEMU egl-headless failed on this node: {why}"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{Definition, Editor, Network, SetupPlan, render_node_disabled_reason};

    fn plan(guest: &str, cpus: u16) -> SetupPlan {
        SetupPlan {
            config: Definition { name: guest.into(), guest: guest.into(), cpus, ..Definition::default() },
            source: "Recognised from its file name",
            volume: None,
            boot: None,
            architecture: None,
            guidance: "",
        }
    }

    #[test]
    fn choosing_a_macos_image_keeps_the_explicit_network_choice() {
        for (preferred, selected) in [(Network::Nat, Network::Disconnected), (Network::Disconnected, Network::Nat)] {
            let mut editor =
                Editor::new(None, Definition { name: "Test Mac".into(), network: preferred, ..Default::default() });
            editor.network = selected;
            editor.suggest_macos(crate::macos::MacosPlan {
                image: boxcraft_engine::RestoreImage {
                    url: String::new(),
                    version: "Test".into(),
                    build: "Synthetic".into(),
                    supported: true,
                    cpus: 2,
                    memory: 4 << 30,
                },
                size: None,
                ipsw: None,
            });
            assert_eq!(editor.definition().unwrap().network, selected);
        }
    }

    #[test]
    fn sound_settings_cover_linux_apple_qemu_and_elsewhere() {
        use super::{Architecture, Category, Firmware, MachineId, Place, SoundView, sound_view};
        use craft_ui::testing::Fixture;

        let _ = Editor::qemu_disk_available(Architecture::X86_64, Firmware::Auto);

        let mut editor = Editor::new(None, Definition { name: "Lab".into(), ..Definition::default() });
        assert!(editor.qemu_sound_offered_with(true, false, |_, _| false));
        assert!(!editor.qemu_sound_offered_with(false, false, |_, _| true));
        editor.fixed_disk = true;
        editor.runs_on_qemu = true;
        assert!(editor.qemu_sound_offered_with(false, true, |_, _| false));
        editor.runs_on_qemu = false;
        assert!(!editor.qemu_sound_offered_with(false, true, |_, _| true));
        editor.fixed_disk = false;
        editor.guest = "macOS 27".into();
        assert!(!editor.qemu_sound_offered_with(false, true, |_, _| true));
        editor.guest = "Debian".into();

        let mut probes = 0;
        assert!(editor.qemu_sound_offered_with(false, true, |_, _| {
            probes += 1;
            true
        }));
        assert!(editor.qemu_sound_offered_with(false, true, |_, _| {
            probes += 1;
            false
        }));
        assert_eq!(probes, 1);
        editor.firmware = Firmware::Uefi;
        assert!(!editor.qemu_sound_offered_with(false, true, |_, _| {
            probes += 1;
            false
        }));
        assert_eq!(probes, 2);

        let mut existing =
            Editor::new(Some(MachineId::new_v4()), Definition { name: "Saved".into(), ..Default::default() });
        existing.runs_on_qemu = true;
        assert!(existing.qemu_sound_offered_with(false, true, |_, _| false));
        let mut switched = Editor::new(
            Some(MachineId::new_v4()),
            Definition { name: "Mac".into(), guest: "macOS 27".into(), ..Default::default() },
        );
        switched.runs_on_qemu = false;
        switched.guest = "Debian".into();
        assert!(switched.qemu_sound_offered_with(false, true, |_, _| true));

        // Existing QEMU disk relabelled as macOS still runs in QEMU, so its sound stays editable.
        let mut relabelled = Editor::new(
            Some(MachineId::new_v4()),
            Definition { name: "Lab".into(), guest: "macOS 27".into(), ..Default::default() },
        );
        relabelled.fixed_disk = true;
        relabelled.runs_on_qemu = true;
        assert!(relabelled.qemu_sound_offered_with(false, true, |_, _| panic!("should not probe")));

        assert!(
            matches!(sound_view(true, true, true, false, true), SoundView::Editable(note) if note.contains("CoreAudio"))
        );
        assert!(
            matches!(sound_view(false, false, true, false, true), SoundView::Editable(note) if note.contains("PulseAudio"))
        );
        assert!(
            matches!(sound_view(true, true, false, true, false), SoundView::ReadOnly(note) if note.contains("VirtIO sound device"))
        );
        assert!(
            matches!(sound_view(true, true, false, false, true), SoundView::ReadOnly(note) if note.contains("Apple's Virtualization framework"))
        );
        assert_eq!(sound_view(false, false, false, false, false), SoundView::Elsewhere);

        let mut shown = Editor::new(Some(MachineId::new_v4()), Definition { name: "Lab".into(), ..Default::default() });
        shown.open_on(Place::Sound);
        assert_eq!(shown.category, Category::Sound);
        let mut fixture = Fixture::new(move |ui| {
            let _ = shown.show(ui, None);
        });
        fixture.room(egui::vec2(960., 720.)).settle();
        let texts: Vec<String> = fixture.texts().iter().map(|run| run.text.clone()).collect();
        assert!(texts.iter().any(|text| text.contains("Sound") || text.contains("Play guest sound")), "{texts:?}");
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert!(texts.iter().any(|text| text.contains("Share host microphone")), "{texts:?}");
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn microphone_checkbox_requires_sound_and_clears_when_sound_turns_off() {
        use super::{MachineId, Place};
        use craft_ui::testing::Fixture;
        use std::{cell::RefCell, rc::Rc};

        let mut editor =
            Editor::new(Some(MachineId::new_v4()), Definition { name: "Lab".into(), ..Default::default() });
        editor.open_on(Place::Sound);
        let state = Rc::new(RefCell::new(editor));
        let shown = Rc::clone(&state);
        let mut fixture = Fixture::new(move |ui| {
            let _ = shown.borrow_mut().show(ui, None);
        });
        fixture.room(egui::vec2(960., 720.)).settle();
        let sound_cb = fixture.by_label("Play guest sound on this computer").expect("Sound checkbox");
        let mic_cb = fixture.by_label("Share host microphone with guest").expect("Microphone checkbox");
        // Disabled while sound is off: clicking microphone does nothing.
        fixture.click(&mic_cb);
        fixture.settle();
        assert!(!state.borrow().microphone);
        // Enable sound, then enable microphone.
        fixture.click(&sound_cb);
        fixture.settle();
        let mic_cb = fixture.by_label("Share host microphone with guest").expect("Microphone checkbox");
        fixture.click(&mic_cb);
        fixture.settle();
        assert!(state.borrow().sound && state.borrow().microphone);
        assert!(state.borrow().definition().unwrap().microphone);
        // Disabling sound also clears microphone.
        let sound_cb = fixture.by_label("Play guest sound on this computer").expect("Sound checkbox");
        fixture.click(&sound_cb);
        fixture.settle();
        assert!(!state.borrow().sound && !state.borrow().microphone);
        assert!(!state.borrow().definition().unwrap().microphone);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn mac_sound_settings_offer_coreaudio_for_qemu_disks_only() {
        use super::{Category, Place};
        use craft_ui::testing::Fixture;
        use std::{cell::RefCell, rc::Rc};
        let render = |fixed_disk: bool, runs_on_qemu: bool, running: bool, guest: &str| {
            let config = Definition {
                name: "Lab".into(),
                guest: guest.into(),
                architecture: boxcraft_engine::Architecture::Aarch64,
                ..Definition::default()
            };
            let mut editor = Editor::new(Some(boxcraft_engine::MachineId::new_v4()), config);
            editor.fixed_disk = fixed_disk;
            editor.runs_on_qemu = runs_on_qemu;
            editor.running = running;
            editor.open_on(Place::Sound);
            assert_eq!(editor.category, Category::Sound);
            let editor = Rc::new(RefCell::new(editor));
            let shown = Rc::clone(&editor);
            let mut fixture = Fixture::new(move |ui| {
                let _ = shown.borrow_mut().show(ui, None);
            });
            fixture.room(egui::vec2(960., 720.)).settle();
            let tree = fixture.tree();
            let checkbox = tree.keys().into_iter().find(|key| {
                tree.name_of(*key) == Some("Play guest sound on this computer")
                    && format!("{:?}", tree.role_of(*key)).contains("CheckBox")
            });
            let disabled = checkbox.is_some_and(|key| tree.is_disabled_key(key));
            let texts: Vec<String> = fixture.texts().iter().map(|run| run.text.clone()).collect();
            (editor, fixture, checkbox, disabled, texts)
        };

        // Attached QEMU disk offers an enabled CheckBox that toggles `definition().sound`, and disables it while running.
        let (qemu_editor, mut qemu_fixture, qemu_box, qemu_disabled, qemu_texts) = render(true, true, false, "Debian");
        let qemu_key = qemu_box.expect("CoreAudio checkbox");
        assert!(!qemu_disabled);
        assert!(!qemu_editor.borrow().definition().unwrap().sound);
        let target = qemu_fixture.target(qemu_key).expect("checkbox target");
        qemu_fixture.click(&target);
        qemu_fixture.settle();
        assert!(qemu_editor.borrow().definition().unwrap().sound);
        assert!(qemu_texts.iter().any(|text| text.contains("CoreAudio")), "{qemu_texts:?}");

        let (_, _, running_box, running_disabled, _) = render(true, true, true, "Debian");
        assert!(running_box.is_some());
        assert!(running_disabled);

        // An existing QEMU disk relabelled as macOS still runs in QEMU, so its sound card stays editable.
        let (_, _, relabelled_box, _, _) = render(true, true, false, "macOS 27");
        assert!(relabelled_box.is_some());

        // An attached Apple Virtualization Linux disk explains that Apple's framework runs that disk.
        let (_, _, apple_box, _, apple_texts) = render(true, false, false, "Debian");
        assert!(apple_box.is_none());
        assert!(
            apple_texts.iter().any(|text| text.contains("Apple's Virtualization framework runs this machine's disk")),
            "{apple_texts:?}"
        );

        // A diskless macOS machine explains Apple's VirtIO sound path rather than claiming sound is unused.
        let (_, _, mac_guest_box, _, mac_texts) = render(false, false, false, "macOS 27");
        assert!(mac_guest_box.is_none());
        assert!(mac_texts.iter().any(|text| text.contains("VirtIO sound device")), "{mac_texts:?}");
    }

    #[test]
    fn only_network_modes_that_can_start_are_offered() {
        use super::{Architecture, Firmware, MachineId, network_captions, network_offered, network_offered_on};
        for runs_on_qemu in [false, true] {
            assert!(network_offered(Network::Disconnected, runs_on_qemu));
            assert!(network_offered(Network::Nat, runs_on_qemu));
            let (linux, managed) = (crate::PERSISTENT_HOST, crate::DISK_NETWORK_HOST);
            let apple_qemu = crate::APPLE_MANAGED_HOST && runs_on_qemu;
            // Hyper-V and Apple disks refuse Host-only, while QEMU disks on Linux and Apple silicon start it.
            assert_eq!(network_offered(Network::HostOnly, runs_on_qemu), linux || !managed || apple_qemu);
            assert_eq!(network_offered(Network::Internal, runs_on_qemu), linux || !managed);
            // A Mac has disks of its own and cannot bridge them.
            assert_eq!(
                network_offered(Network::Bridged, runs_on_qemu),
                linux || crate::HYPERV_MANAGED_HOST || !managed
            );
        }

        // Apple silicon offers Host-only for QEMU disks only, never Internal or Bridged.
        assert!(network_offered_on(false, false, true, true, Network::HostOnly, true));
        assert!(!network_offered_on(false, false, true, true, Network::HostOnly, false));
        assert!(!network_offered_on(false, false, true, true, Network::Internal, true));
        assert!(!network_offered_on(false, false, true, true, Network::Bridged, true));
        // Hyper-V offers Bridged, not Host-only or Internal.
        assert!(network_offered_on(false, true, true, false, Network::Bridged, false));
        assert!(!network_offered_on(false, true, true, false, Network::HostOnly, true));

        // Captions reflect Linux, Apple silicon QEMU, Apple silicon native, and other hosts.
        assert_eq!(network_captions(true, false, Network::HostOnly, false).1, None);
        let (apple_qemu, apple_extra) = network_captions(false, true, Network::HostOnly, true);
        assert!(apple_qemu.unwrap().starts_with("Host-only:"));
        assert!(apple_extra.unwrap().contains("Linux x86-64"));
        let (apple_native, apple_native_extra) = network_captions(false, true, Network::Nat, false);
        assert!(apple_native.unwrap().contains("Host-only is offered for QEMU disks"));
        assert_eq!(apple_native_extra, None);
        assert_eq!(network_captions(false, false, Network::Nat, false), (None, None));

        // QEMU network-mode eligibility checks macOS guests, fixed disks, existing diskless machines,
        // and firmware-aware caching for changed diskless drafts.
        let _ = Editor::qemu_disk_available(Architecture::X86_64, Firmware::Auto);
        let mut editor = Editor::new(None, Definition { name: "Lab".into(), ..Definition::default() });
        editor.guest = "macOS 27".into();
        assert!(!editor.qemu_network_modes_with(true, |_, _| true));
        editor.guest = "Debian".into();
        editor.fixed_disk = true;
        editor.runs_on_qemu = true;
        assert!(editor.qemu_network_modes_with(true, |_, _| false));
        editor.fixed_disk = false;

        let mut probes = 0;
        assert!(editor.qemu_network_modes_with(true, |_, _| {
            probes += 1;
            true
        }));
        // Same (architecture, firmware) hits the cache instead of probing again.
        assert!(editor.qemu_network_modes_with(true, |_, _| {
            probes += 1;
            false
        }));
        assert_eq!(probes, 1);
        // Changing firmware re-probes instead of reusing the Auto result.
        editor.firmware = Firmware::Uefi;
        assert!(!editor.qemu_network_modes_with(true, |_, _| {
            probes += 1;
            false
        }));
        assert_eq!(probes, 2);

        // Unsaved Host-only resets back to NAT when the host does not offer it, while a saved value stays.
        editor.network = Network::HostOnly;
        editor.normalize_network_on(false, false, true, true, false);
        assert_eq!(editor.network, Network::Nat);

        let saved_config = Definition { name: "Saved".into(), network: Network::HostOnly, ..Definition::default() };
        let mut saved = Editor::new(Some(MachineId::new_v4()), saved_config);
        saved.runs_on_qemu = false;
        assert!(!saved.qemu_network_modes_with(true, |_, _| true));
        saved.normalize_network_on(false, false, true, true, false);
        assert_eq!(saved.network, Network::HostOnly);

        // Changing a saved diskless macOS machine to Debian re-probes instead of reusing saved macOS runs_on_qemu=false.
        let saved_macos = Definition { name: "Mac".into(), guest: "macOS 27".into(), ..Definition::default() };
        let mut switched = Editor::new(Some(MachineId::new_v4()), saved_macos);
        switched.runs_on_qemu = false;
        switched.guest = "Debian".into();
        assert!(switched.qemu_network_modes_with(true, |_, _| true));
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn mac_network_settings_enable_host_only_for_qemu_and_disable_it_for_apple_disks() {
        use super::{Category, Place};
        use craft_ui::testing::Fixture;
        let check = |runs_on_qemu: bool, guest: &str| {
            let config = Definition {
                name: "Lab".into(),
                guest: guest.into(),
                architecture: boxcraft_engine::Architecture::Aarch64,
                network: Network::Nat,
                ..Definition::default()
            };
            let mut editor = Editor::new(Some(boxcraft_engine::MachineId::new_v4()), config);
            editor.fixed_disk = true;
            editor.runs_on_qemu = runs_on_qemu;
            editor.open_on(Place::Network);
            assert_eq!(editor.category, Category::Network);
            let mut fixture = Fixture::new(move |ui| {
                let _ = editor.show(ui, None);
            });
            fixture.room(egui::vec2(960., 720.)).settle();
            let tree = fixture.tree();
            let disabled = |label: &str| {
                let key = tree.keys().into_iter().find(|key| tree.name_of(*key) == Some(label)).expect(label);
                tree.is_disabled_key(key)
            };
            let texts: Vec<String> = fixture.texts().iter().map(|run| run.text.clone()).collect();
            (disabled("Host-only"), disabled("Internal"), disabled("Bridged"), texts)
        };
        let (host_only, internal, bridged, qemu_texts) = check(true, "Debian");
        assert!((!host_only, internal, bridged) == (true, true, true));
        assert!(qemu_texts.iter().any(|text| text.starts_with("NAT:")), "{qemu_texts:?}");

        let (host_only, internal, bridged, apple_texts) = check(false, "Debian");
        assert!((host_only, internal, bridged) == (true, true, true));
        assert!(apple_texts.iter().any(|text| text.contains("Host-only is offered for QEMU disks")), "{apple_texts:?}");

        let (host_only, internal, ..) = check(true, "macOS 27");
        assert!(host_only && internal);

        // Switching a diskless machine to a macOS label clears an unsaved Host-only pick back to NAT,
        // even when the Network page is not the page currently rendered.
        for existing in [None, Some(boxcraft_engine::MachineId::new_v4())] {
            let mut draft = Editor::new(existing, Definition { name: "New".into(), ..Definition::default() });
            draft.expanded = false;
            draft.open_on(Place::General);
            draft.network = Network::HostOnly;
            draft.guest = "macOS 27".into();
            let seen = std::rc::Rc::new(std::cell::Cell::new(Network::HostOnly));
            let recorded = std::rc::Rc::clone(&seen);
            let mut fixture = Fixture::new(move |ui| {
                let _ = draft.show(ui, None);
                recorded.set(draft.network);
            });
            fixture.room(egui::vec2(960., 720.)).settle();
            drop(fixture);
            assert_eq!(seen.get(), Network::Nat);
        }
    }

    #[test]
    fn the_packet_delay_is_whole_milliseconds_up_to_the_limit() {
        let mut editor = Editor::new(None, Definition { name: "Lab".into(), ..Definition::default() });
        assert_eq!(editor.definition().unwrap().network_delay_ms, 0);
        editor.network_delay = " 250 ".into();
        assert_eq!(editor.definition().unwrap().network_delay_ms, 250);
        for bad in ["", "fast", "1.5", "1001", "-1"] {
            editor.network_delay = bad.into();
            assert!(editor.definition().is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn choosing_a_second_installer_preserves_user_changes() {
        let mut editor = Editor::new(None, Definition::default());
        editor.suggest("debian.iso".into(), plan("Debian", 2));
        assert!(!editor.expanded);
        editor.name = "Lab".into();
        editor.memory = "6144".into();
        editor.network = Network::HostOnly;
        editor.suggest("fedora.iso".into(), plan("Fedora", 4));
        let config = editor.definition().unwrap();
        assert_eq!(config.name, "Lab");
        assert_eq!(config.guest, "Fedora");
        assert_eq!(config.cpus, 4);
        assert_eq!(config.memory_mib, 6144);
        assert_eq!(config.network, Network::HostOnly);
    }

    #[test]
    fn a_media_display_suggestion_does_not_replace_a_manual_choice() {
        use super::DisplayAdapter;
        let mut editor = Editor::new(None, Definition::default());
        let android = || {
            let mut next = plan("Android", 2);
            next.config.display = DisplayAdapter::Vga;
            next
        };
        editor.suggest("android.iso".into(), android());
        assert_eq!(editor.definition().unwrap().display, DisplayAdapter::Vga);
        editor.display = DisplayAdapter::Virtio;
        editor.suggest("other-android.iso".into(), android());
        assert_eq!(editor.definition().unwrap().display, DisplayAdapter::Virtio);
    }

    #[test]
    fn a_manual_guest_selection_survives_subsequent_installer_detection() {
        let mut editor = Editor::new(None, Definition::default());
        editor.suggest("ubuntu.iso".into(), plan("Ubuntu", 2));
        editor.guest = "Windows 11".into();
        editor.guest_overridden = true;
        // Manual selection should remain held, even after a subsequent detection happens to agree.
        editor.suggest("windows.iso".into(), plan("Windows 11", 4));
        editor.suggest("debian.iso".into(), plan("Debian", 4));
        assert_eq!(editor.definition().unwrap().guest, "Windows 11");
    }

    #[test]
    fn dropdown_does_not_rename_existing_custom_guests() {
        let config = Definition { name: "Lab".into(), guest: "Local VM distro".into(), ..Definition::default() };
        let editor = Editor::new(None, config);
        assert_eq!(editor.definition().unwrap().guest, "Local VM distro");
    }

    #[test]
    fn machine_settings_keeps_edits_across_pages_and_preserves_the_disk_profile() {
        use super::{Architecture, Category, Firmware, MachineId};

        let original = Definition {
            name: "Workstation".into(),
            guest: "Ubuntu".into(),
            architecture: Architecture::X86_64,
            firmware: Firmware::Uefi,
            disk_gib: 80,
            network: Network::Nat,
            ..Definition::default()
        };
        let id = MachineId::new_v4();
        let mut editor = Editor::new(Some(id), original.clone());
        editor.fixed_disk = true;
        editor.name = "Development".into();
        editor.category = Category::System;
        editor.cpus = "4".into();
        editor.memory = "8192".into();
        editor.category = Category::Storage;
        editor.category = Category::Network;

        assert_eq!(editor.id, Some(id));
        assert_eq!(
            editor.definition().unwrap(),
            Definition { name: "Development".into(), cpus: 4, memory_mib: 8192, ..original }
        );
    }

    #[test]
    fn every_setting_has_one_category_and_the_way_there_names_it() {
        use super::{Category, Linked, MachineId};
        use boxcraft_engine::{Manager, describe};

        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Definition::default() }).unwrap();
        let rows = describe(manager.get(id).unwrap());
        assert!(rows.len() > 30, "the description lost its settings");
        let mut editor = Editor::new(Some(MachineId::new_v4()), Definition::default());
        for row in &rows {
            let way = row.place.label();
            editor.category = Category::Security;
            editor.open_on(row.place);
            match (way.strip_prefix("Settings → "), Linked::of(row.place)) {
                // The path the engine prints for the CLI is the name in the category list.
                (Some(name), None) => assert_eq!(editor.category.label(), name, "{}", row.key),
                // A page of its own is reached from one category, never edited in two places.
                (None, Some(_)) => assert!(Category::of(row.place).is_some(), "{}", row.key),
                (None, None) => assert_eq!(Category::of(row.place), None, "{way} for {}", row.key),
                (Some(_), Some(_)) => panic!("{} is both in Settings and on a page of its own", row.key),
            }
        }
        for category in Category::ALL {
            let owned = rows.iter().any(|row| Category::of(row.place) == Some(category));
            assert!(owned, "{} holds no setting", category.label());
        }
    }

    #[test]
    fn what_a_linked_page_saved_survives_saving_settings_with_its_unsaved_edits() {
        use boxcraft_engine::{Manager, RemoteDisplay};

        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Definition::default() }).unwrap();
        let mut machine = manager.get(id).unwrap().clone();
        let mut editor = Editor::new(Some(id), machine.config.clone());
        editor.memory = "3072".into();
        // The Snapshots and Remote display pages save on their own while Settings waits under them.
        machine.config.auto_snapshots = 5;
        machine.config.remote_display = Some(RemoteDisplay { port: 5901, address: None });
        editor.refresh(&machine, None, Vec::new(), Ok(()));
        let saved = editor.definition().unwrap();
        assert_eq!(saved.auto_snapshots, 5);
        assert_eq!(saved.remote_display.map(|remote| remote.port), Some(5901));
        assert_eq!(saved.memory_mib, 3072, "the edit made before the page opened is kept");
    }

    #[test]
    fn reloading_hardware_after_snapshot_restore_updates_restorable_fields_without_losing_machine_notes() {
        use super::{
            Clock, CpuModel, DiskController, DisplayAdapter, GuestReset, MachineId, NetworkCard, Processor, Serial,
        };

        let initial = Definition {
            name: "Workstation".into(),
            guest: "Ubuntu".into(),
            architecture: super::Architecture::X86_64,
            cpus: 4,
            memory_mib: 8192,
            network: Network::HostOnly,
            display: DisplayAdapter::default(),
            monitors: 1,
            notes: "Keep local notes".into(),
            group: "Dev".into(),
            favorite: true,
            ..Definition::default()
        };
        let mut editor = Editor::new(Some(MachineId::new_v4()), initial);
        let restored = Definition {
            name: "Workstation".into(),
            guest: "Debian".into(),
            architecture: super::Architecture::X86_64,
            cpus: 2,
            memory_mib: 2048,
            network: Network::Internal,
            display: DisplayAdapter::Virtio,
            monitors: 2,
            processor: Processor {
                sockets: 2,
                threads: 1,
                model: CpuModel::Baseline,
                nested: Some(false),
                mitigations: true,
            },
            machine_type: boxcraft_engine::MachineType::Q35,
            serial: Serial::ALL[1],
            sound: true,
            balloon: false,
            network_delay_ms: 45,
            clock: Clock::Local,
            guest_reset: GuestReset::ALL[1],
            watchdog: false,
            network_card: NetworkCard::Pcnet,
            disk_controller: DiskController::Nvme,
            disk_serial: "LAB-A.42".into(),
            guest_agent: Some(false),
            rng: false,
            notes: "Keep local notes".into(),
            group: "Dev".into(),
            favorite: true,
            ..Definition::default()
        };
        editor.reload_hardware(&restored);
        let saved = editor.definition().unwrap();
        assert_eq!(saved, restored);
    }

    #[cfg(any(target_os = "macos", all(any(target_os = "linux", target_os = "windows"), target_arch = "x86_64")))]
    #[test]
    fn preview_needs_bootable_media_and_an_idle_supported_host() {
        use super::{BootOffer, Firmware, Status};

        let mut editor = Editor::new(None, Definition::default());
        assert_eq!(editor.boot_offer(&Status::NativeReady, false), Ok(BootOffer::None));

        let mut media = plan("Fedora", 2);
        let firmware = if cfg!(target_os = "linux") { Firmware::Bios } else { Firmware::Uefi };
        media.config.firmware = firmware;
        editor.suggest("fedora.iso".into(), media);
        let install = super::super::APPLE_MANAGED_HOST || super::super::HYPERV_MANAGED_HOST;
        let expected = if install { BootOffer::LiveAndInstall } else { BootOffer::Live };
        assert_eq!(editor.boot_offer(&Status::NativeReady, false), Ok(expected));
        assert!(editor.id.is_none(), "selecting media never creates or starts a VM");
        assert!(editor.boot_offer(&Status::NativeReady, true).unwrap_err().contains("current session"));
        assert!(editor.boot_offer(&Status::Unsupported, false).unwrap_err().contains("unavailable"));

        // Advertise only the firmware the current configuration does not use.
        editor.iso_boot_modes = Some((firmware != Firmware::Bios, firmware != Firmware::Uefi));
        assert!(editor.boot_offer(&Status::NativeReady, false).unwrap_err().contains(firmware.label()));
    }

    #[test]
    fn render_node_disabled_reason_reports_permission_software_and_egl_failures() {
        use boxcraft_engine::RenderNode;
        let base = RenderNode {
            path: "/dev/dri/renderD128".into(),
            pci: Some("0000:00:02.0".into()),
            driver: Some("i915".into()),
            name: Some("Intel GPU".into()),
            boot_display: true,
            accessible: true,
            software_driver: false,
            egl_ready: Some(true),
            egl_error: None,
        };
        assert_eq!(render_node_disabled_reason(&base), None);
        assert!(
            render_node_disabled_reason(&RenderNode { accessible: false, ..base.clone() })
                .unwrap()
                .contains("cannot open this node")
        );
        assert!(
            render_node_disabled_reason(&RenderNode {
                driver: Some("vkms".into()),
                software_driver: true,
                ..base.clone()
            })
            .unwrap()
            .contains("vkms")
        );
        assert!(
            render_node_disabled_reason(&RenderNode {
                egl_ready: Some(false),
                egl_error: Some("EGL_NOT_INITIALIZED".into()),
                ..base
            })
            .unwrap()
            .contains("EGL_NOT_INITIALIZED")
        );
    }

    #[test]
    fn display_settings_preserve_and_reload_vram_budget() {
        use super::{MachineId, Place};
        use craft_ui::testing::Fixture;

        let initial = Definition { name: "Lab".into(), vram_mib: Some(512), ..Default::default() };
        let mut editor = Editor::new(Some(MachineId::new_v4()), initial.clone());
        assert_eq!(editor.definition().unwrap().vram_mib, Some(512));
        editor.reload_hardware(&Definition { vram_mib: Some(256), ..initial });
        assert_eq!(editor.definition().unwrap().vram_mib, Some(256));
        editor.open_on(Place::Display);
        let mut fixture = Fixture::new(move |ui| {
            let _ = editor.show(ui, None);
        });
        fixture.room(egui::vec2(960., 720.)).settle();
        if super::super::PERSISTENT_HOST {
            assert!(fixture.texts().iter().any(|run| run.text.contains("Video memory")), "{:?}", fixture.texts());
        }
    }

    #[test]
    fn system_settings_offer_free_memory_override_on_every_host() {
        use super::{CpuPriority, Field, MachineId, Place, Processor};
        use craft_ui::testing::Fixture;

        let config = Definition {
            name: "Lab".into(),
            cpus: 4,
            processor: Processor { sockets: 1, threads: 2, ..Default::default() },
            cpu_priority: CpuPriority::Low,
            cpu_affinity: vec![0, 1],
            ..Default::default()
        };
        let mut editor = Editor::new(Some(MachineId::new_v4()), config.clone());
        assert_eq!(editor.definition().unwrap(), config);
        assert_eq!(Field::of("config.processor.threads"), Some(Field::Sockets));
        assert_eq!(Field::of("config.cpu_affinity"), Some(Field::CpuAffinity));
        editor.cpu_affinity = "bogus".into();
        let refused = editor.definition().unwrap_err();
        assert!(refused.contains("CPU"), "{refused}");
        editor.cpu_affinity = "0-1".into();

        editor.open_on(Place::System);
        let mut fixture = Fixture::new(move |ui| {
            let _ = editor.show(ui, None);
        });
        fixture.room(egui::vec2(960., 720.)).settle();
        assert!(
            fixture.texts().iter().any(|run| run.text.contains("Allow starting without enough free host memory")),
            "{:?}",
            fixture.texts()
        );
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert!(fixture.texts().iter().any(|run| run.text.contains("Threads per core")));
            assert!(fixture.texts().iter().any(|run| run.text.contains("CPU scheduling priority")));
            assert!(fixture.texts().iter().any(|run| run.text.contains("Host CPU affinity")));
        }
    }

    #[test]
    fn general_settings_preserve_custom_idle_pause_and_allow_preset_selection() {
        use super::{MachineId, Place};
        use craft_ui::testing::Fixture;

        let config = Definition { name: "IdleLab".into(), idle_pause_minutes: Some(45), ..Default::default() };
        let mut editor = Editor::new(Some(MachineId::new_v4()), config.clone());
        editor.qemu_disk = true;
        assert_eq!(editor.definition().unwrap().idle_pause_minutes, Some(45));
        editor.open_on(Place::General);
        let mut fixture = Fixture::new(move |ui| {
            let _ = editor.show(ui, None);
        });
        fixture.room(egui::vec2(960., 900.)).settle();
        if super::super::PERSISTENT_HOST || super::super::APPLE_MANAGED_HOST {
            assert!(fixture.texts().iter().any(|run| run.text.contains("Pause when idle")));
            assert!(fixture.texts().iter().any(|run| run.text.contains("Custom timeout saved: 45 min")));
        }
        assert_eq!(super::idle_pause_label(None), "Off");
        assert_eq!(super::idle_pause_label(Some(15)), "15 min");
        assert_eq!(super::idle_pause_label(Some(30)), "30 min");
        assert_eq!(super::idle_pause_label(Some(60)), "60 min");
        assert_eq!(super::idle_pause_label(Some(120)), "2 hours");
        assert_eq!(super::idle_pause_label(Some(45)), "Custom");
    }

    #[test]
    fn choosing_an_iso_after_macos_clears_macos_plan_and_restores_iso_actions() {
        use boxcraft_engine::{Architecture, Firmware, SetupPlan};
        use craft_ui::testing::Fixture;

        let mut editor = Editor::new(None, Definition::default());
        let macos_image = boxcraft_engine::RestoreImage {
            url: "https://example.invalid/restore.ipsw".into(),
            version: "27.3.1".into(),
            build: "27D1".into(),
            supported: true,
            cpus: 2,
            memory: 4096 * 1024 * 1024,
        };
        editor.suggest_macos(crate::macos::MacosPlan { image: macos_image, size: None, ipsw: None });
        assert!(editor.macos.is_some());

        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("debian-13-arm64.iso");
        std::fs::write(&iso, b"iso").unwrap();
        let plan = SetupPlan {
            config: Definition {
                name: "Debian".into(),
                guest: "Debian".into(),
                cpus: 2,
                memory_mib: 2048,
                disk_gib: 30,
                architecture: Architecture::Aarch64,
                firmware: Firmware::Uefi,
                ..Default::default()
            },
            volume: None,
            source: "Recognised from its file name",
            architecture: Some("aarch64"),
            boot: None,
            guidance: "Review these suggestions.",
        };
        editor.suggest(iso.clone(), plan);
        assert!(editor.macos.is_none());
        assert_eq!(editor.iso.as_deref(), Some(iso.as_path()));

        let mut fixture = Fixture::new(move |ui| {
            let _ = editor.show(ui, None);
        });
        fixture.room(egui::vec2(960., 760.)).settle();
        let texts: Vec<String> = fixture.texts().iter().map(|run| run.text.clone()).collect();
        assert!(!texts.iter().any(|t| t.contains("Set this machine's guest OS to macOS first")), "{texts:?}");
    }

    #[test]
    fn storage_settings_offer_editable_disk_capacity_for_qemu_disks() {
        use super::{MachineId, Place};
        use craft_ui::testing::Fixture;

        let config = Definition { name: "Arm".into(), disk_gib: 10, ..Default::default() };
        let mut editor = Editor::new(Some(MachineId::new_v4()), config);
        editor.fixed_disk = true;
        editor.qemu_disk = true;
        editor.open_on(Place::Storage);
        let mut fixture = Fixture::new(move |ui| {
            let _ = editor.show(ui, None);
        });
        fixture.room(egui::vec2(960., 760.)).settle();
        assert!(fixture.by_label("Disk capacity (GiB)").is_some(), "QEMU disk capacity must be editable");
    }

    #[test]
    fn qemu_machines_offer_hardware_clock_and_guest_agent_controls_on_every_host() {
        use super::MachineId;
        use craft_ui::testing::Fixture;

        let config = Definition { name: "Arm".into(), ..Default::default() };

        // Non-Linux host with QEMU: Hardware clock is editable and omitted from the Linux-only list.
        let mut qemu_sys = Editor::new(Some(MachineId::new_v4()), config.clone());
        qemu_sys.runs_on_qemu = true;
        let mut qemu_sys_fixture = Fixture::new(move |ui| qemu_sys.non_linux_system_page(ui));
        qemu_sys_fixture.room(egui::vec2(960., 760.)).settle();
        assert!(qemu_sys_fixture.texts().iter().any(|run| run.text.contains("Hardware clock")));
        assert!(!qemu_sys_fixture.texts().iter().any(|run| run.text.contains("and the hardware clock are offered")));

        // Non-Linux host without QEMU (e.g. Apple Virtualization): Hardware clock stays in the note.
        let mut native_sys = Editor::new(Some(MachineId::new_v4()), config.clone());
        native_sys.runs_on_qemu = false;
        let mut native_sys_fixture = Fixture::new(move |ui| native_sys.non_linux_system_page(ui));
        native_sys_fixture.room(egui::vec2(960., 760.)).settle();
        assert!(!native_sys_fixture.texts().iter().any(|run| run.text.contains("Hardware clock")));
        assert!(native_sys_fixture.texts().iter().any(|run| run.text.contains("and the hardware clock are offered")));

        // Guest agent channel is offered when QEMU runs the machine, and explained when not.
        let mut dev_on = Editor::new(Some(MachineId::new_v4()), config.clone());
        let mut dev_on_fixture = Fixture::new(move |ui| dev_on.guest_agent_section(ui, true));
        dev_on_fixture.room(egui::vec2(960., 400.)).settle();
        assert!(dev_on_fixture.by_label("Add the guest agent channel").is_some());

        let mut dev_off = Editor::new(Some(MachineId::new_v4()), config);
        let mut dev_off_fixture = Fixture::new(move |ui| dev_off.guest_agent_section(ui, false));
        dev_off_fixture.room(egui::vec2(960., 400.)).settle();
        assert!(dev_off_fixture.by_label("Add the guest agent channel").is_none());
        assert!(dev_off_fixture.texts().iter().any(|run| run.text.contains("Apple silicon Mac")));
    }

    #[test]
    fn new_machine_exposes_suggested_tpm_and_secure_boot_controls_so_they_can_be_turned_off() {
        use boxcraft_engine::{Architecture, Firmware, SecureBoot, SetupPlan};
        use craft_ui::testing::Fixture;
        use std::{cell::RefCell, rc::Rc};

        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("Win11_25H2_English_x64.iso");
        std::fs::write(&iso, b"iso").unwrap();
        let win11 = || SetupPlan {
            config: Definition {
                name: "Windows 11".into(),
                guest: "Windows 11".into(),
                cpus: 2,
                memory_mib: 4096,
                disk_gib: 64,
                architecture: Architecture::X86_64,
                firmware: Firmware::Uefi,
                tpm: true,
                secure_boot: SecureBoot::Capable,
                ..Default::default()
            },
            volume: None,
            source: "Recognised from its file name",
            architecture: Some("x86_64"),
            boot: None,
            guidance: "Review these suggestions.",
        };

        // Untouched suggestions keep TPM and Secure Boot on.
        let mut untouched = Editor::new(None, Definition::default());
        untouched.suggest(iso.clone(), win11());
        let untouched_def = untouched.definition().unwrap();
        assert!(untouched_def.tpm);
        assert_eq!(untouched_def.secure_boot, SecureBoot::Capable);

        // Opening Customize hardware and switching to BIOS still offers controls to turn both off.
        let editor = Rc::new(RefCell::new(Editor::new(None, Definition::default())));
        editor.borrow_mut().suggest(iso, win11());
        editor.borrow_mut().expanded = true;
        editor.borrow_mut().firmware = Firmware::Bios;
        let refused = editor.borrow().checked().unwrap_err();
        assert_eq!(refused.field, Some(super::Field::SecureBoot));
        editor.borrow_mut().refuse(refused);

        let state = editor.clone();
        let mut fixture = Fixture::new(move |ui| {
            let _ = state.borrow_mut().show(ui, None);
        });
        fixture.room(egui::vec2(960., 1400.)).settle();
        let click_by_name = |fixture: &mut Fixture, name: &str| {
            let tree = fixture.tree();
            let key = tree
                .keys()
                .into_iter()
                .find(|key| tree.name_of(*key) == Some(name))
                .unwrap_or_else(|| panic!("missing control {name:?}"));
            fixture.click(&fixture.target(key).unwrap());
            fixture.settle();
        };
        click_by_name(&mut fixture, "Add a TPM 2.0 device");
        click_by_name(&mut fixture, "Off");
        assert!(editor.borrow().problem.about(super::Field::SecureBoot).is_none());

        let created = editor.borrow().definition().unwrap();
        assert!(!created.tpm);
        assert_eq!(created.secure_boot, SecureBoot::Off);
        assert_eq!(created.firmware, Firmware::Bios);

        // An existing fixed disk saved as Capable, switched to IDE and then Off, keeps the variables replacement
        // confirmation checkbox reachable so Save can commit both changes atomically.
        let fixed = Rc::new(RefCell::new(Editor::new(
            Some(super::MachineId::new_v4()),
            Definition {
                name: "Win11".into(),
                architecture: Architecture::X86_64,
                firmware: Firmware::Uefi,
                secure_boot: SecureBoot::Capable,
                ..Default::default()
            },
        )));
        fixed.borrow_mut().fixed_disk = true;
        fixed.borrow_mut().disk_controller = boxcraft_engine::DiskController::Ide;
        let fixed_state = fixed.clone();
        let mut fixed_fixture = Fixture::new(move |ui| fixed_state.borrow_mut().secure_boot(ui));
        fixed_fixture.room(egui::vec2(960., 400.)).settle();
        click_by_name(&mut fixed_fixture, "Off");
        assert!(fixed_fixture.by_label("Replace this machine's UEFI variables file").is_some());

        // A blank New machine without suggested TPM or Secure Boot does not show those controls.
        let mut blank = Editor::new(None, Definition::default());
        blank.expanded = true;
        let mut blank_fixture = Fixture::new(move |ui| {
            let _ = blank.show(ui, None);
        });
        blank_fixture.room(egui::vec2(960., 1200.)).settle();
        let tree = blank_fixture.tree();
        assert!(tree.keys().into_iter().all(|key| tree.name_of(key) != Some("Add a TPM 2.0 device")));
    }

    #[test]
    fn named_network_settings_select_library_network_and_warn_when_stopped() {
        use super::{Category, Field, MachineId};
        use boxcraft_engine::{VirtualNetwork, VirtualNetworkMode};
        use craft_ui::testing::Fixture;
        use egui::Ui;
        use std::{cell::RefCell, rc::Rc};

        let editor = Rc::new(RefCell::new(Editor::new(
            Some(MachineId::new_v4()),
            Definition { name: "Lab".into(), network: Network::Named, ..Default::default() },
        )));
        editor.borrow_mut().category = Category::Network;
        editor.borrow_mut().virtual_networks = vec![
            VirtualNetwork {
                name: "lab-a".into(),
                mode: VirtualNetworkMode::Nat,
                ipv4_subnet: Some("192.168.100.0/24".into()),
                dhcp_start: Some("192.168.100.20".into()),
                ipv6_subnet: None,
                dns_domain: Some("lab.internal".into()),
                active: true,
            },
            VirtualNetwork {
                name: "lab-stopped".into(),
                mode: VirtualNetworkMode::Isolated,
                ipv4_subnet: Some("192.168.200.0/24".into()),
                dhcp_start: None,
                ipv6_subnet: None,
                dns_domain: None,
                active: false,
            },
        ];

        // Choosing Named network without picking a network refuses save at Field::VirtualNetwork.
        assert_eq!(editor.borrow().checked().unwrap_err().field, Some(Field::VirtualNetwork));

        let render = {
            let editor = Rc::clone(&editor);
            move |ui: &mut Ui| {
                let mut event = None;
                editor.borrow_mut().network_page(ui, &mut event);
            }
        };
        let mut fixture = Fixture::new(render);
        fixture.room(egui::vec2(960., 760.)).settle();

        // Picking the stopped network displays the stopped warning.
        let stopped_btn = fixture.by_label("lab-stopped (Isolated, stopped)").expect("stopped network button");
        fixture.click(&stopped_btn);
        fixture.settle();
        assert!(fixture.texts().iter().any(|run| run.text.contains("lab-stopped is stopped")));

        // Picking the active network saves cleanly; switching back to NAT clears virtual_network.
        let active_btn = fixture.by_label("lab-a (NAT)").expect("active network button");
        fixture.click(&active_btn);
        fixture.settle();
        let saved = editor.borrow().checked().expect("valid named network definition");
        assert_eq!(saved.network, Network::Named);
        assert_eq!(saved.virtual_network, "lab-a");

        editor.borrow_mut().network = Network::Nat;
        let nat = editor.borrow().checked().expect("valid NAT definition");
        assert!(nat.virtual_network.is_empty());
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn system_settings_select_machine_type_cpu_model_and_mitigations() {
        use boxcraft_engine::{Architecture, CpuDefinition, CpuModel, DiskController, HostCpuReport, MachineType};
        use craft_ui::testing::Fixture;
        use std::{cell::RefCell, rc::Rc};

        let mut initial = Editor::new(
            Some(super::MachineId::new_v4()),
            Definition { name: "Lab".into(), architecture: Architecture::X86_64, ..Default::default() },
        );
        // Inject a synthetic CPU discovery report so this UI test never spawns QEMU.
        initial.cpu_report = Some(HostCpuReport {
            supported: true,
            accel: Some("kvm".into()),
            host_model: Some("Skylake-Client-v4".into()),
            host_mitigations: vec!["spec-ctrl".into()],
            mitigations_probed: true,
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
            note: None,
        });
        let editor = Rc::new(RefCell::new(initial));
        let state = editor.clone();
        let mut fixture = Fixture::new(move |ui| state.borrow_mut().hardware(ui));
        fixture.room(egui::vec2(960., 1200.)).settle();

        // On SATA, i440FX is disabled while Q35 is enabled.
        let i440fx = fixture.by_label("i440FX").expect("i440FX button");
        assert!(fixture.tree().is_disabled_key(i440fx.node));
        let q35 = fixture.by_label("Q35").expect("Q35 button");
        assert!(!fixture.tree().is_disabled_key(q35.node));
        fixture.click(&q35);
        fixture.settle();

        // Select Copy host CPU (host-model) and verify resolved caption + mitigations toggle.
        let host_model = fixture.by_label("Copy host CPU (host-model)").expect("host-model button");
        fixture.click(&host_model);
        fixture.settle();
        assert!(fixture.texts().iter().any(|run| run.text.contains("Resolves to Skylake-Client-v4")));
        let mitigations =
            fixture.by_label("Enable available CPU security flaw mitigations").expect("mitigations checkbox");
        fixture.click(&mitigations);
        fixture.settle();

        let saved = editor.borrow().definition().unwrap();
        assert_eq!(saved.machine_type, MachineType::Q35);
        assert_eq!(saved.processor.model, CpuModel::HostModel);
        assert!(saved.processor.mitigations);

        // Select Named model (auto-fills host_model) and verify unrunnable warning caption.
        let named_btn = fixture.by_label("Named model").expect("Named model button");
        fixture.click(&named_btn);
        fixture.settle();
        assert_eq!(editor.borrow().definition().unwrap().processor.model, CpuModel::Named("Skylake-Client-v4".into()));
        editor.borrow_mut().named_cpu_model = "phenom".into();
        editor.borrow_mut().processor.model = CpuModel::Named("phenom".into());
        fixture.settle();
        assert!(fixture.texts().iter().any(|run| run.text.contains("missing host features 3dnow")));

        // Typing a preset name into Named canonicalizes to the preset enum variant on save.
        editor.borrow_mut().named_cpu_model = "host".into();
        editor.borrow_mut().processor.model = CpuModel::Named("host".into());
        assert_eq!(editor.borrow().definition().unwrap().processor.model, CpuModel::Host);

        // Switching architecture away from x86-64 normalizes machine_type even before Hardware redraws.
        editor.borrow_mut().architecture = Architecture::Aarch64;
        assert_eq!(editor.borrow().definition().unwrap().machine_type, MachineType::Auto);
        fixture.settle();
        assert_eq!(editor.borrow().machine_type, MachineType::Auto);

        // Switching back to x86-64 + IDE disables Q35 and enables i440FX.
        editor.borrow_mut().architecture = Architecture::X86_64;
        editor.borrow_mut().disk_controller = DiskController::Ide;
        editor.borrow_mut().machine_type = MachineType::Auto;
        fixture.settle();
        let q35_now = fixture.by_label("Q35").expect("Q35 button");
        assert!(fixture.tree().is_disabled_key(q35_now.node));
        let i440fx_now = fixture.by_label("i440FX").expect("i440FX button");
        assert!(!fixture.tree().is_disabled_key(i440fx_now.node));
        fixture.click(&i440fx_now);
        fixture.settle();
        assert_eq!(editor.borrow().definition().unwrap().machine_type, MachineType::Pc);
    }

    #[test]
    fn usb_devices_settings_save_by_id_or_port_show_permissions_and_remove() {
        use super::MachineId;
        use boxcraft_engine::Device;
        use craft_ui::testing::Fixture;
        use std::{cell::RefCell, rc::Rc};

        let editor = Rc::new(RefCell::new(Editor::new(
            Some(MachineId::new_v4()),
            Definition { name: "Lab".into(), ..Default::default() },
        )));
        editor.borrow_mut().host_usb = Some(vec![
            Device {
                id: "1:4:1050:0407".into(),
                label: "Security Key".into(),
                gpu: false,
                bus: Some(1),
                port: Some("1.2".into()),
                vendor: Some("1050".into()),
                product: Some("0407".into()),
                blocked: None,
                steps: Vec::new(),
                warnings: Vec::new(),
                guide: Vec::new(),
            },
            Device {
                id: "1:5:046d:c52b".into(),
                label: "Keyboard".into(),
                gpu: false,
                bus: Some(1),
                port: Some("2".into()),
                vendor: Some("046d".into()),
                product: Some("c52b".into()),
                blocked: Some("Input, storage and hub interfaces are protected".into()),
                steps: Vec::new(),
                warnings: Vec::new(),
                guide: Vec::new(),
            },
        ]);
        let state = Rc::clone(&editor);
        let mut fixture = Fixture::new(move |ui| state.borrow_mut().usb_devices_section(ui, true));
        fixture.room(egui::vec2(960., 600.)).settle();
        assert!(fixture.texts().iter().any(|r| r.text.contains("protected")));

        let save_id = fixture.by_label("Save (vendor:product)").expect("save by id");
        fixture.click(&save_id);
        fixture.settle();
        let save_port = fixture.by_label("Save (port 1-1.2)").expect("save by port");
        fixture.click(&save_port);
        fixture.settle();
        let saved = editor.borrow().checked().unwrap();
        assert_eq!(saved.usb_devices.len(), 2);
        assert_eq!(saved.usb_devices[0].spec(), "1050:0407");
        assert_eq!(saved.usb_devices[1].spec(), "1050:0407@1-1.2");

        // Remove the first entry and verify the non-Linux read-only view displays the remaining one.
        let remove = fixture.by_label("Remove").expect("remove button");
        fixture.click(&remove);
        fixture.settle();
        assert_eq!(editor.borrow().usb_devices.len(), 1);

        let mut non_linux = Editor::new(Some(MachineId::new_v4()), editor.borrow().checked().unwrap());
        let mut ro_fixture = Fixture::new(move |ui| non_linux.usb_devices_section(ui, false));
        ro_fixture.room(egui::vec2(960., 400.)).settle();
        assert!(ro_fixture.texts().iter().any(|r| r.text.contains("1050:0407@1-1.2")));
    }
}
