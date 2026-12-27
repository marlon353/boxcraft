//! Explicit permanent allocation. Live ISO sessions never call this module.
use super::{DataDisk, Disk, DiskLease, Error, MachineId, Manager, SnapshotAction, compatibility};
use boxcraft_io::{media, storage};
use std::path::{Path, PathBuf};

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
const ENCRYPTION_HOST: &str = "Disk encryption requires a Linux x86-64 host";
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub(crate) const SNAPSHOT_OFFLINE: &str =
    "Power off this guest to list or change its snapshots. Only a Linux host snapshots a running guest.";

const GIB: u64 = 1 << 30;

/// Why a disk of `gib`, whose files already hold `held` bytes of the host, cannot fill up within `free` bytes.
/// A sparse disk takes host space only as the guest writes, so this compares what it may still take.
fn shortfall(gib: u32, held: u64, free: u64) -> Option<String> {
    let free_gib = match free / GIB {
        0 => "less than 1 GiB".to_owned(),
        whole => format!("{whole} GiB"),
    };
    ((u64::from(gib) * GIB).saturating_sub(held) > free).then(|| {
        format!(
            "The library's volume has {free_gib} free. A disk grows as the guest writes, but BoxCraft checks that there is room for its full {gib} GiB capacity. Choose a smaller capacity or free up space."
        )
    })
}

/// Which engine a new disk is asked to use. Once the disk exists its engine never changes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EngineChoice {
    /// QEMU wherever it can run the machine, else the host's own engine.
    #[default]
    Automatic,
    Qemu,
    /// Apple's Virtualization.framework on a Mac, Hyper-V on Windows. Linux has none.
    Native,
}

impl std::str::FromStr for EngineChoice {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "auto" => Ok(Self::Automatic),
            "qemu" => Ok(Self::Qemu),
            "native" => Ok(Self::Native),
            _ => Err("Expected auto, qemu or native".into()),
        }
    }
}

/// One engine this host has for a new disk, and the firmware the disk would get or why this engine
/// cannot run the machine here.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EngineOffer {
    pub engine: storage::Engine,
    pub firmware: Result<super::Firmware, String>,
}

pub(super) const WATCHDOG_QEMU: &str =
    "The guest watchdog needs an x86 QEMU disk guest. Turn it off to use this disk engine.";

/// The engines of this host for a new disk of this machine, QEMU first. [`EngineChoice::Automatic`]
/// takes the first that can run it. Each answer comes from the probe that creating the disk uses:
/// the programs and firmware found now, never the operating system alone.
pub fn disk_engines(cfg: &super::Definition) -> Vec<EngineOffer> {
    let mut offers = Vec::new();
    #[cfg(qemu_host)]
    offers.push(EngineOffer {
        engine: storage::Engine::Qemu,
        firmware: if cfg.watchdog && cfg.architecture.resolved() == super::Architecture::Aarch64 {
            Err(boxcraft_model::Invalid::WatchdogArchitecture.to_string())
        } else if hyperv_desktop() {
            Err(HYPERV_DESKTOP_REASON.into())
        } else {
            boxcraft_host::qemu_disk(cfg)
        },
    });
    let native = if cfg!(target_os = "macos") {
        Some(storage::Engine::Apple)
    } else if cfg!(target_os = "windows") {
        Some(storage::Engine::HyperV)
    } else {
        None
    };
    offers.extend(native.map(|engine| EngineOffer {
        engine,
        firmware: if cfg.watchdog { Err(WATCHDOG_QEMU.into()) } else { compatibility(cfg) },
    }));
    // Only Apple's framework runs macOS, and only on a Mac with Apple silicon.
    if crate::is_macos(cfg) {
        for offer in &mut offers {
            if offer.engine != storage::Engine::Apple {
                offer.firmware =
                    Err(format!("{} does not run macOS guests. {}", offer.engine.label(), crate::MACOS_HOST));
            } else if !cfg!(target_arch = "aarch64") {
                offer.firmware = Err(crate::MACOS_HOST.into());
            }
        }
    }
    offers
}

/// The firmware of a new disk and whether QEMU runs it, for what was asked and what the host offers.
fn choose(choice: EngineChoice, offers: &[EngineOffer]) -> Result<(super::Firmware, bool), String> {
    let qemu = offers.iter().find(|offer| offer.engine == storage::Engine::Qemu);
    let native = offers.iter().find(|offer| offer.engine != storage::Engine::Qemu);
    let taken =
        |offer: &EngineOffer| offer.firmware.clone().map(|firmware| (firmware, offer.engine == storage::Engine::Qemu));
    match choice {
        EngineChoice::Qemu => match qemu {
            Some(offer) => taken(offer).map_err(|why| format!("QEMU cannot run this machine from a disk here. {why}")),
            None => Err("QEMU does not run disks on this host.".into()),
        },
        EngineChoice::Native => match native {
            Some(offer) => {
                taken(offer).map_err(|why| format!("{} cannot run this machine here. {why}", offer.engine.label()))
            }
            None => Err("This host has no engine of its own for a disk. QEMU runs every disk here.".into()),
        },
        EngineChoice::Automatic => match (qemu.map(taken), native.map(taken)) {
            (Some(Ok(found)), _) | (None | Some(Err(_)), Some(Ok(found))) => Ok(found),
            (Some(Err(reason)), None) => Err(reason),
            (Some(Err(reason)), Some(Err(native))) => Err(format!("{native}. QEMU: {reason}")),
            (None, Some(Err(native))) => Err(format!("{native}. QEMU: QEMU does not run disks on this host.")),
            (None, None) => Err("No engine runs a disk on this host.".into()),
        },
    }
}

/// The firmware of a new disk and whether QEMU runs it. QEMU comes first wherever it can run the
/// machine. On a Mac and on Windows the host's own engine takes the machines QEMU cannot, or every
/// machine when it is asked for by name.
pub(crate) fn new_disk(cfg: &super::Definition, choice: EngineChoice) -> Result<(super::Firmware, bool), String> {
    choose(choice, &disk_engines(cfg))
}

// shortcut: the desktop on Windows cannot yet show, reconnect to or control a QEMU disk guest, which
// there lives only as long as the program that started it. So that desktop keeps creating Hyper-V
// disks and refuses imports, which always make a QEMU disk. Remove this with that desktop work.
static HYPERV_DESKTOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(qemu_host)]
const HYPERV_DESKTOP_REASON: &str =
    "The desktop does not manage QEMU disks on this host yet. Use boxcraft-cli for a QEMU disk or an import.";

/// Keep this process creating Hyper-V disks on Windows, where it otherwise would create QEMU's.
/// Every other host ignores it: there the desktop manages QEMU disks.
pub fn keep_hyperv_disks() {
    HYPERV_DESKTOP.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(qemu_host)]
fn hyperv_desktop() -> bool {
    cfg!(target_os = "windows") && HYPERV_DESKTOP.load(std::sync::atomic::Ordering::Relaxed)
}

/// What a user confirms before a machine with a disk changes its Secure Boot setting.
pub const SECURE_BOOT_CHANGE: &str = "Changing Secure Boot gives this machine a new UEFI variables file, because the one it has was made for the other firmware build. The boot entries, boot order and keys saved in it are lost. A guest that starts through the fallback loader on its disk still boots. The old file stays in the machine folder until the next successful start and comes back if you change the setting back before then.";
/// An import makes a QCOW2 disk, so QEMU must be able to run this machine from a disk here with the
/// firmware the source was set up for.
pub(super) fn qemu_import(config: &super::Definition) -> Result<(), String> {
    #[cfg(qemu_host)]
    {
        if hyperv_desktop() {
            return Err(HYPERV_DESKTOP_REASON.into());
        }
        let firmware = boxcraft_host::qemu_disk(config)?;
        if firmware != config.firmware {
            return Err(format!("QEMU would start this machine with {} firmware here", firmware.label()));
        }
        Ok(())
    }
    #[cfg(not(qemu_host))]
    Err(format!("Importing {} needs QEMU on Linux x86-64, an Apple silicon Mac or Windows x64", config.name))
}

/// Why an import cannot take a name a machine already has, with a free one to use instead.
pub fn name_taken(name: &str, free: &str) -> String {
    format!("A machine named \"{name}\" already exists. Choose another name, such as \"{free}\".")
}

/// The disk profiles an import can make: the ones a managed disk can have. Whether this host can
/// run one is [`qemu_import`]'s question.
pub(super) fn import_profile(architecture: super::Architecture, firmware: super::Firmware) -> Result<(), String> {
    use super::{Architecture, Firmware};
    match (architecture, firmware) {
        (Architecture::X86, Firmware::Bios)
        | (Architecture::X86_64, Firmware::Bios | Firmware::Uefi)
        | (Architecture::Aarch64, Firmware::Uefi) => Ok(()),
        (Architecture::Aarch64, _) => {
            Err("An Arm64 machine starts with UEFI firmware. Choose UEFI (--firmware uefi).".into())
        }
        (Architecture::X86, Firmware::Uefi) => {
            Err("A 32-bit x86 machine starts with BIOS here. Choose BIOS, or x86_64 for a 64-bit system.".into())
        }
        (Architecture::Native, _) => {
            Err("Choose the architecture the disk was installed for: x86, x86_64 or aarch64.".into())
        }
        (_, Firmware::Auto) => Err("Choose the firmware the disk was installed with: bios or uefi.".into()),
    }
}

/// What removing a machine with its files did with its folder. The definition is gone in each case.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DiskRemoval {
    /// The folder and every file in it are deleted, and their space is free.
    Deleted { path: PathBuf, bytes_freed: u64 },
    /// Deleting stopped. What is left is listed as a kept disk, and deleting it from there finishes.
    Kept { path: PathBuf, reason: String },
    /// The machine had no folder, so nothing was deleted.
    NoFolder,
}

impl DiskRemoval {
    pub fn bytes_freed(&self) -> u64 {
        match self {
            Self::Deleted { bytes_freed, .. } => *bytes_freed,
            _ => 0,
        }
    }
}

/// A machine folder beside the library that no definition points to, with everything in it:
/// the disk, its snapshots, firmware variables and logs. Removing a definition keeps this folder.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct KeptDisk {
    pub id: MachineId,
    pub path: PathBuf,
    /// Host space the files in the folder occupy now, not the disk's capacity.
    pub bytes_on_host: u64,
    /// "QEMU", "Apple Virtualization" or "Hyper-V". None when the folder holds no disk identity.
    pub engine: Option<&'static str>,
    /// What the definition `remove` saved in the folder says. All four are None for a folder kept
    /// before BoxCraft saved one there, or whose saved definition cannot be read.
    pub name: Option<String>,
    pub guest: Option<String>,
    pub cpus: Option<u16>,
    pub memory_mib: Option<u32>,
    /// A deletion of this folder began and stopped. `path` is then its `.deleting` folder, and deleting it
    /// again finishes. Such a folder cannot be restored.
    pub partly_deleted: bool,
}

impl KeptDisk {
    fn new(id: MachineId, path: PathBuf, engine: Option<storage::Engine>, partly_deleted: bool) -> Self {
        let saved = kept_definition(&path, id).ok().flatten();
        let config = saved.as_ref().map(|machine| &machine.config);
        Self {
            id,
            partly_deleted,
            bytes_on_host: folder_bytes(&path, 4),
            engine: engine.map(storage::Engine::label),
            name: config.map(|config| config.name.clone()),
            guest: config.map(|config| config.guest.clone()),
            cpus: config.map(|config| config.cpus),
            memory_mib: config.map(|config| config.memory_mib),
            path,
        }
    }
}

/// The machine a kept folder was made a machine again as, powered off.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RestoredDisk {
    pub id: MachineId,
    pub name: String,
    /// False for a folder kept before BoxCraft saved definitions: its settings other than the disk are new.
    pub saved_definition: bool,
    pub notes: Vec<String>,
}

/// The definition `remove` leaves in a machine folder it keeps, so the folder can say what it was
/// and become that machine again. Nothing else reads it.
const KEPT_DEFINITION: &str = "definition.json";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedDefinition {
    version: u32,
    /// Seconds since the Unix epoch.
    removed: Option<u64>,
    machine: super::Machine,
}

/// The machine without what belongs to this computer rather than to the guest: host folders it shares,
/// host ports it forwards, the remote display's address, the render node and starting at login.
fn portable(mut machine: super::Machine) -> super::Machine {
    machine.shares.clear();
    machine.forwards.clear();
    machine.config.render_node = None;
    machine.config.remote_display = None;
    machine.config.autostart = false;
    machine.config.microphone = false;
    machine.config.usb_devices.clear();
    machine.config.host_sleep = boxcraft_model::HostSleep::KeepRunning;
    machine.config.idle_pause_minutes = None;
    machine
}

/// Write the definition beside the disk, staged and renamed so a reader never sees half of it.
pub(crate) fn keep_definition(dir: &Path, machine: &super::Machine) -> std::io::Result<()> {
    use std::io::Write as _;
    let saved = SavedDefinition { version: 1, removed: super::now(), machine: portable(machine.clone()) };
    let stage = dir.join(KEPT_STAGE);
    drop_partial(dir);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = options.open(&stage).and_then(|mut file| {
        file.write_all(&serde_json::to_vec_pretty(&saved)?)?;
        file.sync_all()?;
        std::fs::rename(&stage, dir.join(KEPT_DEFINITION))
    });
    if result.is_err() {
        drop_partial(dir);
    }
    result
}

/// Where `keep_definition` writes before the rename. Only a crash leaves one behind.
const KEPT_STAGE: &str = "definition.json.partial";

/// Delete a half-written definition left in a machine folder. Only a regular file is removed: a
/// link or a folder of that name stays, and deleting the folder then names it.
fn drop_partial(dir: &Path) {
    let stage = dir.join(KEPT_STAGE);
    if std::fs::symlink_metadata(&stage).is_ok_and(|meta| meta.is_file()) {
        let _ = std::fs::remove_file(stage);
    }
}

/// The definition saved in this machine folder, if one exists.
///
/// Returns `Ok(None)` only when `definition.json` is absent (as in folders kept by older builds).
/// An existing `definition.json` that cannot be inspected or read, is not a regular file, is
/// oversized, uses an unsupported format version, or belongs to a different machine ID returns
/// `Err` so `restore_kept_disk` refuses instead of discarding it.
fn kept_definition(dir: &Path, id: MachineId) -> Result<Option<super::Machine>, String> {
    let path = dir.join(KEPT_DEFINITION);
    // A regular file of a definition's size. A link is not followed.
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Could not inspect saved {KEPT_DEFINITION}: {e}")),
    };
    if !meta.is_file() {
        return Err(format!(
            "The saved {KEPT_DEFINITION} in this kept folder is not a regular file. Check the folder before restoring it."
        ));
    }
    if meta.len() > 1 << 20 {
        return Err(format!(
            "The saved {KEPT_DEFINITION} in this kept folder is larger than expected. Check the folder before restoring it."
        ));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("Could not read saved {KEPT_DEFINITION}: {e}"))?;
    let saved: SavedDefinition = serde_json::from_slice(&bytes).map_err(|_| {
        format!(
            "The saved {KEPT_DEFINITION} in this kept folder could not be read. Check or remove {KEPT_DEFINITION} before restoring it."
        )
    })?;
    if saved.version != 1 {
        return Err(format!(
            "The saved {KEPT_DEFINITION} in this kept folder uses format version {}, which this version of BoxCraft cannot read.",
            saved.version
        ));
    }
    if saved.machine.id != id {
        return Err(format!(
            "The saved {KEPT_DEFINITION} in this kept folder belongs to a different machine. Check the folder before restoring it."
        ));
    }
    Ok(Some(saved.machine))
}

fn allocated(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::blocks(meta) * 512;
    #[cfg(not(unix))]
    meta.len()
}

/// Host space of the regular files in a machine folder and the folders BoxCraft keeps in it.
/// Reads metadata only and follows no link.
fn folder_bytes(dir: &Path, deeper: u8) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let meta = entry.metadata().ok()?;
            Some(match (meta.is_file(), meta.is_dir() && deeper > 0) {
                (true, _) => allocated(&meta),
                (_, true) => folder_bytes(&entry.path(), deeper - 1),
                _ => 0,
            })
        })
        .sum()
}

/// Exclusive hold taken by [`Manager::edit_guard`] for non-disk settings edits on both ordinary and
/// linked-raw disks. Operations that mutate, snapshot, clone, or export disk images still require a
/// full [`DiskLease`].
pub(super) struct EditGuard {
    _lease: Option<Box<DiskLease>>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    _linked: Option<storage::LinkedHold>,
}

impl EditGuard {
    fn lease(lease: DiskLease) -> Self {
        Self {
            _lease: Some(Box::new(lease)),
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            _linked: None,
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn linked(hold: storage::LinkedHold) -> Self {
        Self { _lease: None, _linked: Some(hold) }
    }
}

impl Manager {
    /// The folder a machine's files are in, if there is one. A definition without a disk has none.
    pub(super) fn kept(&self, id: MachineId) -> Option<KeptDisk> {
        let path = storage::directory(&self.path, id).ok()?;
        std::fs::symlink_metadata(&path).ok().filter(std::fs::Metadata::is_dir)?;
        Some(KeptDisk::new(id, path, storage::engine(&self.path, id).ok().flatten(), false))
    }

    /// Save this machine's definition in its folder before `remove` forgets it. Best effort: a folder
    /// without one is still listed and restored, with a name the user gives.
    pub(super) fn keep_definition(&self, id: MachineId) {
        let (Ok(machine), Ok(dir)) = (self.get(id), storage::directory(&self.path, id)) else { return };
        if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
            let _ = keep_definition(&dir, machine);
        }
    }

    /// Machine folders beside this library that no definition points to, as `remove` leaves them
    /// when it keeps the disk. Read-only: the library is read again and folder metadata is summed.
    pub fn kept_disks(&self) -> Result<Vec<KeptDisk>, String> {
        let library = boxcraft_io::load(&self.path).map_err(|e| e.to_string())?;
        Ok(storage::unlisted(&self.path, &library)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|folder| KeptDisk::new(folder.id, folder.path, folder.engine, folder.deleting))
            .collect())
    }

    /// Make a kept machine folder a powered-off machine again, in place: nothing is copied or changed
    /// on the disk. The definition `remove` saved there comes back, without the settings that belong
    /// to this computer, and disconnected from the network as an import is. `name` renames it. A
    /// folder kept before definitions were saved needs `name`: its disk keeps the geometry its identity
    /// file records and every other setting is a new machine's.
    pub fn restore_kept_disk(&mut self, id: MachineId, name: Option<String>) -> Result<RestoredDisk, String> {
        self.reload().map_err(|e| e.to_string())?;
        if self.get(id).is_ok() {
            return Err("A machine in the library already uses this folder.".into());
        }
        let folder = storage::unlisted(&self.path, &self.library)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|folder| folder.id == id && !folder.deleting)
            .ok_or_else(|| format!("No kept machine folder with ID {id} is beside this library."))?;
        let (disk, secure_boot) = storage::folder_disk(&self.path, id).map_err(|e| e.to_string())?;
        let saved = kept_definition(&folder.path, id)?;
        let saved_definition = saved.is_some();
        let mut notes = vec![
            "The machine is powered off and disconnected from the network. Connect it in Settings or with edit \
             --network once you trust it."
                .to_owned(),
        ];
        let mut machine = match (saved, name.clone()) {
            (Some(machine), _) => {
                notes.push(
                    "Shared folders, port forwarding, the remote display and starting at login belong to the \
                     computer, not the disk, and are off."
                        .to_owned(),
                );
                portable(machine)
            }
            (None, Some(name)) => {
                notes.push(
                    "This folder was kept before BoxCraft saved definitions, so CPUs, memory, the guest label and \
                     every setting other than the disk are a new machine's. Data disks in the folder are not \
                     attached."
                        .to_owned(),
                );
                super::Machine {
                    id,
                    config: super::Definition { name, guest: "Restored disk".to_owned(), ..Default::default() },
                    disk: None,
                    forwards: Vec::new(),
                    shares: Vec::new(),
                    data_disks: Vec::new(),
                    created: super::now(),
                }
            }
            (None, None) => {
                return Err("This folder was kept before BoxCraft saved definitions, so it has no name. Give \
                     the machine a name to restore it."
                    .into());
            }
        };
        if let Some((snapshot, hardware)) =
            storage::kept_restored_hardware(&self.path, id).map_err(|e| e.to_string())?
        {
            hardware.apply_to(&mut machine.config);
            notes.push(format!("Applied hardware settings from interrupted restore of snapshot “{snapshot}”."));
        }
        if let Some(name) = name {
            machine.config.name = name;
        }
        machine.id = id;
        machine.config.disk_gib = disk.gib;
        machine.config.architecture = disk.architecture;
        machine.config.firmware = disk.firmware;
        machine.config.secure_boot = secure_boot;
        machine.config.network = super::Network::Disconnected;
        machine.config.microphone = false;
        machine.disk = Some(disk);
        machine.config.validate().map_err(|e| e.to_string())?;
        let taken = machine.config.name.to_lowercase();
        if self.library.machines.iter().any(|other| other.config.name.to_lowercase() == taken) {
            return Err(format!(
                "A machine named {} is already in the library. Choose another name.",
                machine.config.name
            ));
        }
        // The disk is checked against this definition and held until the library names it. A disk
        // another program has open is refused here.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let linked = storage::linked_disk(&self.path, id).map_err(|e| e.to_string())?;
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let linked = false;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let linked_guard = if linked {
            notes.push("This machine still depends on its original raw disk. Leave it in place and unchanged.".into());
            Some(storage::linked_start(&self.path, &machine).map_err(|e| e.to_string())?)
        } else {
            None
        };
        let lease = if linked {
            None
        } else {
            Some(storage::lease_for_restore(&self.path, &machine).map_err(|e| e.to_string())?)
        };
        let restored = RestoredDisk { id, name: machine.config.name.clone(), saved_definition, notes };
        let mut next = self.library.clone();
        next.machines.push(machine.clone());
        self.commit(next).map_err(|e| e.to_string())?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        drop(linked_guard);
        drop(lease);
        if !linked {
            let _ = storage::finish_kept_restore(&self.path, &machine);
        }
        // The library holds the definition again. Only remove definition.json when one was loaded.
        if saved_definition {
            let _ = std::fs::remove_file(folder.path.join(KEPT_DEFINITION));
        }
        drop_partial(&folder.path);
        Ok(restored)
    }

    /// Delete one such folder for good, whole, with the disk of any engine in it, and say how much space that
    /// freed. A folder a definition points to, whose disk is in use, or that holds a file BoxCraft did not put
    /// there is refused with nothing deleted. A deletion that stopped partway is finished.
    pub fn delete_kept_disk(&self, id: MachineId) -> Result<storage::DeletedFolder, String> {
        let library = boxcraft_io::load(&self.path).map_err(|e| e.to_string())?;
        let dir = storage::directory(&self.path, id).map_err(|e| e.to_string())?;
        // Not one of the files a folder keeps: a removal that stopped while saving left it.
        drop_partial(&dir);
        storage::delete_unlisted(&self.path, &library, id).map_err(|e| e.to_string())
    }

    /// Why `delete_kept_disk` would refuse this folder now, or None when it would delete it. Changes nothing.
    pub fn kept_disk_refusal(&self, id: MachineId) -> Option<String> {
        storage::deletable_unlisted(&self.path, id).err().map(|e| e.to_string())
    }

    /// Which engine this machine's disk belongs to: QEMU for a QCOW2 disk, or the host's own for an Apple
    /// raw disk or a Hyper-V VHDX. It is read from the machine folder and never converted. None without a disk.
    pub fn disk_engine(&self, id: MachineId) -> Option<storage::Engine> {
        self.get(id).ok()?.disk.as_ref()?;
        storage::engine(&self.path, id).ok().flatten()
    }

    /// Copy the host's GPU driver files into this machine's running Hyper-V guest, which has a GPU partition.
    /// Only an explicit request does this: Copy GPU driver in the desktop or `boxcraft-cli gpu-drivers`.
    pub fn copy_gpu_drivers(&self, id: MachineId) -> Result<boxcraft_host::gpu_partition::Copied, String> {
        let machine = self.get(id).map_err(|e| e.to_string())?;
        #[cfg(target_os = "windows")]
        {
            if !machine.config.gpu_partition {
                return Err("This machine has no GPU partition. Turn on GPU partition in Settings → Devices (edit --gpu-partition true), then start it from disk.".into());
            }
            if self.disk_engine(id) != Some(storage::Engine::HyperV) {
                return Err("Only a Hyper-V disk guest can have a GPU partition.".into());
            }
            boxcraft_host::gpu_partition::copy_to_guest(&self.disk_dir(id)?.join(storage::HYPERV_IMAGE))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = machine;
            Err("Copying a GPU driver into a guest is part of Hyper-V GPU partitioning, which needs a Windows host."
                .into())
        }
    }

    /// Free bytes on the volume that holds the library and its disks, or `None` where they cannot be read.
    pub fn free_bytes(&self) -> Option<u64> {
        let folder = std::path::absolute(&self.path).ok()?;
        storage::free_bytes(folder.parent()?)
    }

    /// Why a new disk of `gib` cannot be created now: it is larger than the free space of the library's
    /// volume. `None` when it fits or the free space cannot be read. Saving a definition allocates nothing,
    /// so a client shows this as a warning there, and creating or growing a disk refuses with it.
    pub fn disk_space_shortfall(&self, gib: u32) -> Option<String> {
        shortfall(gib, 0, self.free_bytes()?)
    }

    pub fn disk_dir(&self, id: MachineId) -> Result<PathBuf, String> {
        self.get(id).map_err(|e| e.to_string())?;
        storage::directory(&self.path, id).map_err(|e| e.to_string())
    }

    /// Where a managed disk lives and the host space its files occupy. Reads metadata only.
    pub fn disk_usage(&self, id: MachineId) -> Result<(PathBuf, u64), String> {
        if self.get(id).map_err(|e| e.to_string())?.disk.is_none() {
            return Err("No disk attached".into());
        }
        let dir = self.disk_dir(id)?;
        // DirEntry metadata does not follow links, so a stray link adds nothing.
        let bytes = std::fs::read_dir(&dir)
            .map_err(|e| e.to_string())?
            .filter_map(|entry| entry.ok()?.metadata().ok())
            .filter(std::fs::Metadata::is_file)
            .map(|meta| allocated(&meta))
            .sum();
        Ok((dir, bytes))
    }

    pub(crate) fn has_linked_disk(&self, id: MachineId) -> Result<bool, String> {
        let machine = self.get(id).map_err(|e| e.to_string())?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if machine.disk.is_some() {
            return storage::linked_disk(&self.path, id).map_err(|e| e.to_string());
        }
        let _ = machine;
        Ok(false)
    }

    /// The disc kept in this machine's optical drive on this computer. It is host-local state
    /// beside the library, never part of the inventory, and is checked again at each start.
    pub fn optical(&self, id: MachineId) -> Result<Option<PathBuf>, String> {
        self.get(id).map_err(|e| e.to_string())?;
        media::optical(&self.path, id).map_err(|e| e.to_string())
    }

    /// The floppy image kept in this machine's drive A: on this computer. Host-local state like the saved disc.
    pub fn floppy(&self, id: MachineId) -> Result<Option<media::Floppy>, String> {
        self.get(id).map_err(|e| e.to_string())?;
        media::floppy(&self.path, id).map_err(|e| e.to_string())
    }

    /// Save a raw floppy image for drive A:, or clear it with `None`. The guest may write to the file
    /// only when `writable`. A guest that is running with a floppy drive gets the change at once:
    /// the result says whether it did. Only the size of the image is read.
    pub fn set_floppy(&self, id: MachineId, floppy: Option<(&Path, bool)>) -> Result<bool, String> {
        self.get(id).map_err(|e| e.to_string())?;
        // Taking the disk out works everywhere.
        if floppy.is_some() {
            self.floppy_drive(id)?;
        }
        if floppy.is_some_and(|(_, writable)| writable) && self.is_disposable(id) {
            return Err(
                "A disposable session attaches floppy images read-only. Clear the writable option or shut the guest down first."
                    .into(),
            );
        }
        // Another client may have added machines since this one loaded the library.
        let current = boxcraft_io::load(&self.path).map_err(|e| e.to_string())?;
        media::set_floppy(&self.path, id, floppy, |known| current.machines.iter().any(|m| m.id == known))
            .map_err(|e| e.to_string())?;
        self.swap_floppy(id, floppy)
    }

    /// The direct boot file kept on this host, not copied into the portable machine definition.
    pub fn boot_kernel(&self, id: MachineId) -> Result<Option<PathBuf>, String> {
        self.get(id).map_err(|e| e.to_string())?;
        media::kernel(&self.path, id).map_err(|e| e.to_string())
    }

    pub fn set_boot_kernel(&self, id: MachineId, kernel: Option<&Path>) -> Result<(), String> {
        let machine = self.get(id).map_err(|e| e.to_string())?;
        if self.is_running(id) || self.is_suspended(id) {
            return Err("Shut down the machine and discard any saved state before changing its boot kernel.".into());
        }
        if kernel.is_some() {
            if self.has_linked_disk(id)? {
                return Err("A linked disk boots without a saved boot kernel.".into());
            }
            self.qemu_disk_feature(id, "Direct kernel boot is")?;
            if machine.disk.is_none()
                || !cfg!(all(target_os = "linux", target_arch = "x86_64"))
                || machine.config.architecture.resolved() != crate::Architecture::X86_64
                || machine.config.firmware != crate::Firmware::Bios
                || machine.config.secure_boot != crate::SecureBoot::Off
            {
                return Err("Direct kernel boot needs an x86-64 QEMU disk guest with BIOS on Linux x86-64.".into());
            }
        }
        // Hold the machine's disk lease while updating so a concurrent start reads a consistent kernel choice.
        let _guard = self.edit_guard(id).map_err(|e| e.to_string())?;
        media::set_kernel(&self.path, id, kernel).map_err(|e| e.to_string())
    }

    #[cfg(qemu_host)]
    pub(crate) fn checked_boot_kernel(&self, id: MachineId) -> Result<Option<PathBuf>, String> {
        let kernel = self.boot_kernel(id)?;
        if let Some(path) = &kernel {
            media::check_kernel(path).map_err(|err| err.to_string())?;
        }
        Ok(kernel)
    }

    /// Save a regular .iso file for the next starts from disk, or clear it with `None`.
    /// A start from disk inserts the disc and still boots the disk.
    pub fn set_optical(&self, id: MachineId, iso: Option<&Path>) -> Result<(), String> {
        self.get(id).map_err(|e| e.to_string())?;
        if iso.is_some() {
            self.kept_disc(id)?;
        }
        // Another client may have added machines since this one loaded the library.
        let current = boxcraft_io::load(&self.path).map_err(|e| e.to_string())?;
        media::set_optical(&self.path, id, iso, |known| current.machines.iter().any(|m| m.id == known))
            .map_err(|e| e.to_string())
    }

    /// Create an empty data disk beside the system disk of a powered-off machine.
    /// The guest partitions and formats it. Offline snapshots and clones cover attached data disks; appliance exports do not.
    pub fn add_data_disk(&mut self, id: MachineId, gib: u32) -> Result<DataDisk, String> {
        let mut next = self.library.clone();
        let machine = next.machines.iter_mut().find(|m| m.id == id).ok_or_else(|| Error::Missing(id).to_string())?;
        if machine.disk.is_none() {
            return Err("Create this machine's system disk before adding a data disk".into());
        }
        self.data_disks(id)?;
        self.without_encryption(id, "A data disk, which would not be encrypted,")?;
        let disk = DataDisk { id: MachineId::new_v4(), gib };
        machine.data_disks.push(disk.clone());
        #[cfg(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ))]
        {
            self.stopped(id, "Shut down the machine before adding a disk")?;
            if let Some(reason) = self.disk_space_shortfall(gib) {
                return Err(reason);
            }
            storage::add_data_disk(&self.path, &self.library, &next, id).map_err(|e| e.to_string())?;
            self.library = next;
            Ok(disk)
        }
        // `data_disks` has refused every other host.
        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        )))]
        Err(format!("Adding a {} GiB data disk requires Linux x86-64 or an Apple silicon Mac", disk.gib))
    }

    /// Detach one data disk from a powered-off machine and delete its image for good.
    /// The inventory is committed first, so a failure never leaves a registered disk without its file.
    pub fn remove_data_disk(&mut self, id: MachineId, disk: MachineId) -> Result<(), String> {
        let mut next = self.library.clone();
        let machine = next.machines.iter_mut().find(|m| m.id == id).ok_or_else(|| Error::Missing(id).to_string())?;
        let before = machine.data_disks.len();
        machine.data_disks.retain(|d| d.id != disk);
        if machine.data_disks.len() == before {
            return Err(format!("This machine has no data disk {disk}"));
        }
        self.stopped(id, "Shut down the machine before removing a disk")?;
        let lease = self.lease(id)?;
        lease.ensure_data_disk_removable(disk).map_err(|e| e.to_string())?;
        let image = storage::data_image(&lease.dir, disk);
        self.commit(next).map_err(|e| e.to_string())?;
        std::fs::remove_file(&image).map_err(|e| {
            format!("The disk was detached, but its file could not be deleted ({e}). It is kept at {}", image.display())
        })
    }

    /// Copy the current disk contents (system and any attached data disks). Snapshots, runtime
    /// identity and TPM state stay with the source: a clone that keeps the TPM setting gets a new,
    /// empty TPM at its first start.
    pub fn clone_machine(&mut self, id: MachineId, name: String) -> Result<MachineId, String> {
        self.clone_machine_with_mode(id, name, crate::CloneMode::CurrentState)
    }

    /// Make an independent, powered-off copy of a machine's disks. [`crate::CloneMode::CurrentState`]
    /// copies only the current state of the system and attached data disks; [`crate::CloneMode::FullHistory`]
    /// also preserves offline QCOW2 snapshots, the snapshot tree, saved UEFI variables and remapped
    /// snapshot metadata, while never copying TPM state, live-memory snapshots, port forwards or shares.
    pub fn clone_machine_with_mode(
        &mut self,
        id: MachineId,
        name: String,
        mode: crate::CloneMode,
    ) -> Result<MachineId, String> {
        self.without_encryption(id, "A clone")?;
        // A running or suspended guest holds active or saved runtime state. Say so before copying disks.
        if self.is_running(id) {
            return Err("Shut down the machine before cloning it".into());
        }
        self.not_suspended(id)?;
        let source = self.lease(id)?;
        let mut machine = self.get(id).map_err(|e| e.to_string())?.clone();
        let new_id = MachineId::new_v4();
        machine.id = new_id;
        machine.config.name = name;
        machine.created = super::now();
        // A clone has its own network identity and must not inherit host listeners.
        machine.forwards.clear();
        machine.config.remote_display = None;
        // Host folder, microphone and USB passthrough access are granted per machine, never copied.
        machine.shares.clear();
        machine.config.microphone = false;
        machine.config.usb_devices.clear();
        machine.disk = Some(Disk { id: MachineId::new_v4(), ..source.disk.clone() });
        for disk in &mut machine.data_disks {
            disk.id = MachineId::new_v4();
        }
        let mut next = self.library.clone();
        next.machines.push(machine);
        storage::copy_disk_with_mode(&self.path, &self.library, &next, new_id, &source, mode)
            .map_err(|e| e.to_string())?;
        self.library = next;
        Ok(new_id)
    }

    /// Install a private copy of a trusted supported appliance; never power it on. What the caller
    /// leaves unsaid comes from the descriptor, and an appliance that does not say it either is refused.
    pub fn import_appliance(
        &mut self,
        path: &Path,
        name: Option<String>,
        architecture: Option<super::Architecture>,
        firmware: Option<super::Firmware>,
        guest: Option<String>,
    ) -> Result<MachineId, String> {
        let raw = storage::open_raw_appliance(path).map_err(|err| err.to_string())?;
        let architecture = architecture.or(raw.declared.architecture).ok_or(
            "This appliance does not say its architecture. Choose it with --architecture: x86, x86_64 or aarch64.",
        )?;
        let firmware = firmware
            .or(raw.declared.firmware)
            .ok_or("This appliance does not say its firmware. Choose it with --firmware: bios or uefi.")?;
        // Each comes from the descriptor on its own. One it does not state, or states in a way
        // the reader could not use, keeps the default of a new machine.
        let default = super::Definition::default();
        let resources =
            (raw.declared.cpus.unwrap_or(default.cpus), raw.declared.memory_mib.unwrap_or(default.memory_mib));
        self.register_import(vec![raw], name, architecture, firmware, Some(resources), guest)
    }

    /// Copy a standalone raw, QCOW2, VDI, VHD or VMDK disk into a new powered-off managed machine. A disk file
    /// records no settings, so `guest` is the only way to say which devices its system expects.
    pub fn import_standalone_disk(
        &mut self,
        path: &Path,
        name: Option<String>,
        architecture: super::Architecture,
        firmware: super::Firmware,
        guest: Option<String>,
    ) -> Result<MachineId, String> {
        let raw = storage::open_standalone_disk(path).map_err(|err| err.to_string())?;
        self.register_import(vec![raw], name, architecture, firmware, None, guest)
    }

    /// Register a read-only local raw disk with a separate managed overlay, without copying its sectors.
    pub fn link_raw_disk(
        &mut self,
        path: &Path,
        name: Option<String>,
        guest: Option<String>,
        defaults: &super::Definition,
    ) -> Result<MachineId, String> {
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = (path, name, guest, defaults);
            Err("Linking a raw disk needs QEMU on Linux x86-64".into())
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            use super::{Architecture, Definition, Firmware, Machine};
            let base = storage::LinkedBase::open(path).map_err(|e| e.to_string())?;
            let id = MachineId::new_v4();
            let name = name.unwrap_or_else(|| "Linked raw disk".to_owned());
            if self.has_name(&name) {
                return Err(name_taken(&name, &self.free_name(&name)));
            }
            let config = Definition {
                name,
                guest: guest.unwrap_or_else(|| "Linked raw disk".to_owned()),
                architecture: Architecture::X86_64,
                firmware: Firmware::Bios,
                disk_gib: u32::try_from(base.bytes().div_ceil(1 << 30)).map_err(|e| e.to_string())?,
                network: boxcraft_model::Network::Disconnected,
                cpus: defaults.cpus,
                memory_mib: defaults.memory_mib,
                serial: defaults.serial,
                ..Definition::default()
            };
            config.validate().map_err(|e| e.to_string())?;
            boxcraft_host::cpus_fit(&config)?;
            boxcraft_host::memory_exists(&config)?;
            qemu_import(&config)?;
            let disk = Disk {
                id: MachineId::new_v4(),
                gib: config.disk_gib,
                architecture: config.architecture,
                firmware: config.firmware,
            };
            let mut next = self.library.clone();
            next.machines.push(Machine {
                id,
                config,
                disk: Some(disk),
                forwards: Vec::new(),
                shares: Vec::new(),
                data_disks: Vec::new(),
                created: super::now(),
            });
            storage::import_linked_disk(&self.path, &self.library, &next, id, base).map_err(|e| e.to_string())?;
            self.library = next;
            Ok(id)
        }
    }

    /// Copy the validated disk and settings of a trusted powered-off VirtualBox machine.
    pub fn import_virtualbox(
        &mut self,
        path: &Path,
        name: Option<String>,
        architecture: super::Architecture,
    ) -> Result<MachineId, String> {
        self.import_virtualbox_with_fresh_firmware(path, name, architecture, false)
    }

    /// Import disk checkpoints with explicit permission to initialize every UEFI checkpoint
    /// with fresh QEMU firmware variables, rather than the incompatible source firmware state.
    pub fn import_virtualbox_with_fresh_firmware(
        &mut self,
        path: &Path,
        name: Option<String>,
        architecture: super::Architecture,
        fresh_firmware: bool,
    ) -> Result<MachineId, String> {
        let (mut disks, settings) = storage::open_virtualbox(path).map_err(|err| err.to_string())?;
        if settings.firmware == super::Firmware::Uefi && disks.iter().any(|d| !d.snapshot_names().is_empty()) {
            if !fresh_firmware {
                return Err("UEFI snapshot import needs explicit approval to start each checkpoint with fresh QEMU firmware variables. Source boot entries, enrolled keys and TPM state cannot be retained; boot repair or a recovery key may be needed. Use --fresh-snapshot-firmware to proceed.".into());
            }
            for disk in &mut disks {
                disk.allow_fresh_snapshot_firmware();
            }
        }
        if settings.architecture.is_some_and(|known| known != architecture)
            || (settings.architecture.is_none() && architecture == super::Architecture::Aarch64)
        {
            return Err("Choose the architecture recorded by the VirtualBox platform".into());
        }
        self.register_import(
            disks,
            name.or(Some(settings.name)),
            architecture,
            settings.firmware,
            Some((settings.cpus, settings.memory_mib)),
            settings.guest,
        )
    }

    /// Copy the validated disk and settings of a trusted powered-off VMware machine.
    pub fn import_vmware(
        &mut self,
        path: &Path,
        name: Option<String>,
        architecture: super::Architecture,
    ) -> Result<MachineId, String> {
        let resolved = architecture.resolved();
        if !matches!(resolved, super::Architecture::X86 | super::Architecture::X86_64) {
            return Err(
                "VMware import supports x86 or x86_64 machines only; choose --architecture x86 or x86_64.".into()
            );
        }
        let (raw, settings) = storage::open_vmware(path).map_err(|err| err.to_string())?;
        self.register_import(
            vec![raw],
            name.or(Some(settings.name)),
            resolved,
            settings.firmware,
            Some((settings.cpus, settings.memory_mib)),
            None,
        )
    }

    /// Copy the validated local disk(s) and settings of a trusted powered-off libvirt/QEMU domain XML.
    pub fn import_libvirt(
        &mut self,
        path: &Path,
        name: Option<String>,
        architecture: Option<super::Architecture>,
    ) -> Result<MachineId, String> {
        let (disks, settings) = storage::open_libvirt(path).map_err(|err| err.to_string())?;
        let architecture = match (settings.architecture, architecture) {
            (Some(known), Some(chosen)) if known != chosen => {
                return Err("Choose the architecture recorded by the libvirt domain XML".into());
            }
            (Some(known), _) => known,
            (None, Some(chosen)) => chosen,
            (None, None) => {
                return Err(
                    "The libvirt domain XML does not name an architecture. Pass --architecture explicitly.".into()
                );
            }
        };
        self.register_import(
            disks,
            name.or(Some(settings.name)),
            architecture,
            settings.firmware,
            Some((settings.cpus, settings.memory_mib)),
            settings.guest,
        )
    }

    fn register_import(
        &mut self,
        disks: Vec<storage::RawAppliance>,
        name: Option<String>,
        architecture: super::Architecture,
        firmware: super::Firmware,
        resources: Option<(u16, u32)>,
        guest: Option<String>,
    ) -> Result<MachineId, String> {
        use super::{Definition, Machine};
        let mut disks = disks.into_iter();
        let raw = disks.next().ok_or("The source has no system disk")?;
        let extra: Vec<_> = disks.collect();
        import_profile(architecture, firmware)?;
        if !extra.is_empty()
            && !cfg!(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_os = "macos", target_arch = "aarch64")
            ))
        {
            return Err("Importing data disks requires Linux x86-64 or an Apple silicon Mac".into());
        }
        let id = MachineId::new_v4();
        let name = name.unwrap_or_else(|| raw.name.clone());
        // Refused before the copy, which can take minutes, with the clash named and a free name offered.
        if self.has_name(&name) {
            return Err(name_taken(&name, &self.free_name(&name)));
        }
        let mut config = Definition {
            name,
            // The label decides the devices of some machines: Windows on the Arm board gets the
            // disk and disc drive it has drivers for. A choice made here wins over the appliance's.
            guest: guest.or_else(|| raw.declared.guest.clone()).unwrap_or_else(|| "Imported appliance".to_owned()),
            architecture,
            firmware,
            disk_gib: u32::try_from(raw.bytes.div_ceil(1024 * 1024 * 1024)).map_err(|err| err.to_string())?,
            // An imported machine is someone else's system. It stays off the network until its owner connects it.
            network: boxcraft_model::Network::Disconnected,
            ..Definition::default()
        };
        if let Some((cpus, memory_mib)) = resources {
            config.cpus = cpus;
            config.memory_mib = memory_mib;
        }
        config.validate().map_err(|e| e.to_string())?;
        for (snap_name, cpus, memory_mib) in raw.snapshot_resources() {
            let mut historical = config.clone();
            historical.cpus = cpus;
            historical.memory_mib = memory_mib;
            historical
                .validate()
                .map_err(|e| format!("VirtualBox snapshot “{snap_name}” has unsupported hardware settings: {e}"))?;
        }
        qemu_import(&config)?;
        let disk = Disk { id: MachineId::new_v4(), gib: config.disk_gib, architecture, firmware };
        let data_disks = extra
            .iter()
            .map(|raw| {
                let gib = u32::try_from(raw.bytes.div_ceil(1024 * 1024 * 1024)).map_err(|err| err.to_string())?;
                Ok(boxcraft_model::DataDisk { id: MachineId::new_v4(), gib })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut next = self.library.clone();
        next.machines.push(Machine {
            id,
            config,
            disk: Some(disk),
            forwards: Vec::new(),
            shares: Vec::new(),
            data_disks,
            created: super::now(),
        });
        storage::import_disk(&self.path, &self.library, &next, id, raw, extra).map_err(|err| err.to_string())?;
        self.library = next;
        Ok(id)
    }

    /// Remove a powered-off machine and delete its folder for good, so its space is free at once: the disk of
    /// any engine, data disks, snapshots, firmware variables, TPM state, saved state, logs and session files.
    /// External media are not in that folder and stay. Refused, with nothing changed, while the machine or a
    /// live session of it runs, while its disk is in use, and while its folder holds anything BoxCraft did
    /// not put there, which the reason names.
    pub fn remove_deleting_files(&mut self, id: MachineId) -> Result<DiskRemoval, String> {
        let held = self.removal_guard(id).map_err(|e| e.to_string())?;
        let dir = storage::directory(&self.path, id).map_err(|e| e.to_string())?;
        if let Some(held) = &held {
            drop_partial(&held.dir);
            held.deletable().map_err(|e| e.to_string())?;
            held.retire_pending().map_err(|e| e.to_string())?;
        }
        self.end_live(id);
        // Saved first: a deletion that stops after the definition is gone leaves a kept disk with its name.
        self.keep_definition(id);
        let mut next = self.library.clone();
        next.machines.retain(|m| m.id != id);
        self.commit(next).map_err(|e| e.to_string())?;
        // The library no longer names the folder. Its hold ends so the deletion can take the lock itself.
        drop(held);
        if std::fs::symlink_metadata(&dir).is_err() {
            return Ok(DiskRemoval::NoFolder);
        }
        Ok(match self.delete_kept_disk(id) {
            Ok(deleted) => DiskRemoval::Deleted { path: deleted.path, bytes_freed: deleted.bytes_freed },
            Err(reason) => DiskRemoval::Kept { path: dir, reason },
        })
    }

    /// Grow a powered-off managed disk; it never shrinks. Snapshots must be
    /// deleted first. The guest extends its own partitions and filesystems.
    pub fn resize_disk(&mut self, id: MachineId, gib: u32) -> Result<Disk, String> {
        let mut next = self.library.clone();
        let machine = next.machines.iter_mut().find(|m| m.id == id).ok_or_else(|| Error::Missing(id).to_string())?;
        let Some(disk) = &mut machine.disk else { return Err("No disk is attached".into()) };
        self.without_encryption(id, "A resize")?;
        if gib <= disk.gib {
            return Err(format!("This disk already has {} GiB. A disk can grow but never shrink.", disk.gib));
        }
        // What the disk already holds is not asked of the volume a second time.
        let held = self.disk_usage(id).map_or(0, |usage| usage.1);
        if let Some(reason) = self.free_bytes().and_then(|free| shortfall(gib, held, free)) {
            return Err(reason);
        }
        disk.gib = gib;
        machine.config.disk_gib = gib;
        let disk = disk.clone();
        #[cfg(qemu_host)]
        {
            self.stopped(id, "Shut down the machine before resizing its disk")?;
            storage::grow(&self.path, &self.library, &next, id).map_err(|e| e.to_string())?;
            self.library = next;
            Ok(disk)
        }
        #[cfg(not(qemu_host))]
        Err(format!("Resizing a managed disk to {} GiB requires a QEMU disk", disk.gib))
    }

    /// Change the Secure Boot setting. A machine with a disk gets the matching firmware build and a new
    /// variables file, which `confirmed` must allow: see [`SECURE_BOOT_CHANGE`].
    pub fn set_secure_boot(
        &mut self,
        id: MachineId,
        mode: boxcraft_model::SecureBoot,
        confirmed: bool,
    ) -> Result<(), String> {
        let mut next = self.library.clone();
        let machine = next.machines.iter_mut().find(|m| m.id == id).ok_or_else(|| Error::Missing(id).to_string())?;
        machine.config.secure_boot = mode;
        machine.config.validate().map_err(|e| e.to_string())?;
        if machine.disk.is_none() {
            let config = machine.config.clone();
            return self.update(id, config).map_err(|e| e.to_string());
        }
        self.commit_secure_boot(id, next, mode, confirmed)
    }

    /// Update a machine's definition together with its Secure Boot setting in one atomic step.
    /// When the machine has a disk, any refusal leaves both the disk and every other field unchanged.
    pub fn update_with_secure_boot(
        &mut self,
        id: MachineId,
        config: boxcraft_model::Definition,
        confirmed: bool,
    ) -> Result<(), String> {
        let current = self.get(id).map_err(|e| e.to_string())?.clone();
        if current.disk.is_none() {
            return self.update(id, config).map_err(|e| e.to_string());
        }
        config.validate().map_err(|e| e.to_string())?;
        self.check_update(id, &current.config, &config).map_err(|e| e.to_string())?;
        let mode = config.secure_boot;
        let mut next = self.library.clone();
        let machine = next.machines.iter_mut().find(|m| m.id == id).ok_or_else(|| Error::Missing(id).to_string())?;
        machine.config = config;
        machine.config.clipboard = machine.config.clipboard.normalized();
        next.validate().map_err(|e| e.to_string())?;
        self.commit_secure_boot(id, next, mode, confirmed)
    }

    fn commit_secure_boot(
        &mut self,
        id: MachineId,
        next: boxcraft_model::Library,
        mode: boxcraft_model::SecureBoot,
        confirmed: bool,
    ) -> Result<(), String> {
        self.stopped(id, "Shut down the machine before changing Secure Boot")?;
        // An interrupted change left the disk ahead of the definition. Finishing it replaces nothing.
        if self.lease(id)?.secure_boot != mode && !confirmed {
            return Err(format!("{SECURE_BOOT_CHANGE} Confirm to continue."));
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            storage::set_secure_boot(&self.path, &self.library, &next, id).map_err(|e| e.to_string())?;
            self.library = next;
            Ok(())
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = next;
            Err("Changing Secure Boot on a machine with a disk requires a Linux x86-64 host".into())
        }
    }

    pub fn allocate_disk(&mut self, id: MachineId) -> Result<Disk, String> {
        self.allocate_disk_on(id, EngineChoice::Automatic)
    }

    /// Create the disk for the engine asked for, or refuse with the reason that engine cannot run
    /// this machine here. Nothing is created on a refusal, and no other engine is tried.
    pub fn allocate_disk_on(&mut self, id: MachineId, engine: EngineChoice) -> Result<Disk, String> {
        self.attach_disk(id, false, None, engine)
    }

    /// What [`disk_engines`] says for this machine as it is saved.
    pub fn disk_engines(&self, id: MachineId) -> Result<Vec<EngineOffer>, String> {
        Ok(disk_engines(&self.get(id).map_err(|e| e.to_string())?.config))
    }

    /// Create the new disk LUKS-encrypted. The passphrase is not saved anywhere.
    pub fn allocate_encrypted_disk(&mut self, id: MachineId, passphrase: &str) -> Result<Disk, String> {
        self.attach_disk(id, false, Some(passphrase), EngineChoice::Automatic)
    }

    /// Whether the system disk is encrypted, read from the image header without opening the disk.
    pub fn disk_encrypted(&self, id: MachineId) -> Result<bool, String> {
        if self.get(id).map_err(|e| e.to_string())?.disk.is_none() {
            return Ok(false);
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return storage::is_encrypted(&self.path, id).map_err(|e| e.to_string());
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        Ok(false)
    }

    /// Encrypt (`new` only), decrypt (`old` only) or change the passphrase of a powered-off
    /// system disk. The inventory does not change, and neither passphrase is saved.
    pub fn set_disk_passphrase(&self, id: MachineId, old: Option<&str>, new: Option<&str>) -> Result<(), String> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            self.stopped(id, "Shut down the machine before changing its disk encryption")?;
            // The lease check also refuses a library that changed since it was loaded.
            drop(self.lease(id)?);
            storage::recrypt(&self.path, self.get(id).map_err(|e| e.to_string())?, old, new).map_err(|e| e.to_string())
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = (id, old, new);
            Err(ENCRYPTION_HOST.into())
        }
    }

    /// Only a start and `set_disk_passphrase` take a passphrase. Every other disk operation
    /// would need one too, or would write the contents out unencrypted, so it is refused.
    pub(super) fn without_encryption(&self, id: MachineId, what: &str) -> Result<(), String> {
        if self.disk_encrypted(id) == Ok(true) {
            return Err(format!(
                "{what} is not available while this disk is encrypted. Remove the encryption first, then encrypt the disk again afterwards."
            ));
        }
        Ok(())
    }

    /// Complete a pending commit, never used as a fallback during installation.
    pub fn recover_disk(&mut self, id: MachineId) -> Result<Disk, String> {
        if self.get(id).is_err() {
            // A clone publishes both its disk and a pending definition before
            // the inventory commit. A forgotten machine has no such record.
            let (machine, pending) = storage::pending_clone(&self.path, id)
                .map_err(|e| format!("No recoverable import or clone for {id}. {e}"))?;
            let mut next = self.library.clone();
            next.machines.push(machine);
            self.commit(next).map_err(|e| e.to_string())?;
            let _ = pending.registered();
            return Ok(pending.disk);
        }
        self.attach_disk(id, true, None, EngineChoice::Automatic)
    }

    fn attach_disk(
        &mut self,
        id: MachineId,
        recover: bool,
        key: Option<&str>,
        engine: EngineChoice,
    ) -> Result<Disk, String> {
        let mut next = self.library.clone();
        let machine = next.machines.iter_mut().find(|m| m.id == id).ok_or_else(|| Error::Missing(id).to_string())?;
        if machine.disk.is_some() {
            return Err("This machine already has a disk".into());
        }
        let cfg = &mut machine.config;
        // An engine that cannot run the machine is the first reason, as no free space would make it run.
        let (firmware, qemu) = new_disk(cfg, engine)?;
        // A recovery registers a disk that already exists, so only a new one is checked.
        if !recover && let Some(reason) = self.disk_space_shortfall(cfg.disk_gib) {
            return Err(reason);
        }
        debug_assert!(qemu || !cfg!(target_os = "linux"), "Linux has no other engine");
        cfg.firmware = firmware;
        cfg.architecture = cfg.architecture.resolved();
        let planned =
            Disk { id: MachineId::new_v4(), gib: cfg.disk_gib, firmware: cfg.firmware, architecture: cfg.architecture };
        let pending = recover.then(|| storage::lease(&self.path, machine)).transpose().map_err(|e| e.to_string())?;
        let disk = pending.as_ref().map_or(planned, |p| p.disk.clone());
        machine.disk = Some(disk.clone());
        if recover {
            self.commit(next).map_err(|e| e.to_string())?;
        } else {
            match key {
                #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
                Some(key) => storage::allocate_encrypted(&self.path, &self.library, &next, id, key),
                #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
                Some(_) => return Err(ENCRYPTION_HOST.into()),
                #[cfg(any(target_os = "windows", all(target_os = "macos", target_arch = "aarch64")))]
                None if !qemu => storage::allocate_native(&self.path, &self.library, &next, id),
                None => storage::allocate(&self.path, &self.library, &next, id),
            }
            .map_err(|e| e.to_string())?;
            self.library = next;
        }
        Ok(disk)
    }

    pub fn lease(&self, id: MachineId) -> Result<DiskLease, String> {
        let machine = self.get(id).map_err(|e| e.to_string())?;
        if machine.disk.is_none() {
            return Err("No disk is attached".into());
        }
        // Only QEMU on Linux and on a Mac attaches data disks. Never start or edit such a machine without them.
        if !machine.data_disks.is_empty()
            && let Err(why) = self.data_disks(id)
        {
            return Err(format!("This machine has data disks. {why}"));
        }
        #[cfg(all(windows, qemu_host))]
        self.release_stopped();
        // A Hyper-V guest left running holds its disk without holding the lock.
        #[cfg(all(windows, qemu_host))]
        if self.hyperv_background(id).is_some() {
            return Err(boxcraft_host::hyperv_vm::RUNNING.into());
        }
        let lease = storage::lease(&self.path, machine).map_err(|e| e.to_string())?;
        if boxcraft_io::load(&self.path).map_err(|e| e.to_string())? != self.library {
            return Err(boxcraft_io::Error::Conflict.to_string());
        }
        Ok(lease)
    }

    /// What removing a machine needs: the machine and any live session of it powered off and not suspended,
    /// and the lock on its disk's identity file. Unlike `edit_guard` it reads neither the firmware nor the image,
    /// which only starting a machine uses, so a machine whose firmware is gone can still be removed.
    pub(super) fn removal_guard(&self, id: MachineId) -> Result<Option<storage::RemovalHold>, Error> {
        let running = self.is_running(id);
        self.not_suspended(id).map_err(Error::ManagedDisk)?;
        if running {
            return Err(Error::ManagedDisk("This machine is running. Power it off first.".into()));
        }
        if self.get(id)?.disk.is_none() {
            return Ok(None);
        }
        let held = storage::hold_for_removal(&self.path, id).map_err(|e| Error::ManagedDisk(e.to_string()))?;
        // On Linux x86-64, linked-disk overlays are not probed by qemu-img, so re-check QEMU runtime state
        // under the spec lock. On macOS, `is_running` probes the Apple disk lock that `held` itself holds.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if self.is_running(id) {
            return Err(Error::ManagedDisk("This machine is running. Power it off first.".into()));
        }
        Ok(Some(held))
    }

    pub(super) fn edit_guard(&self, id: MachineId) -> Result<Option<EditGuard>, Error> {
        // A live guest started by the CLI holds no disk lease to protect its definition, with or without
        // a disk. Asked before taking the lease, which on some hosts is itself what marks a disk as in use.
        let running = self.is_running(id);
        self.not_suspended(id).map_err(Error::ManagedDisk)?;
        let refused = || Error::ManagedDisk("This machine is running. Power it off first.".into());
        if self.get(id)?.disk.is_none() {
            return if running { Err(refused()) } else { Ok(None) };
        }
        // The running guest holds the image open, so the lease would fail with the disk tool's lock error.
        if running {
            return Err(refused());
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if self.has_linked_disk(id).map_err(Error::ManagedDisk)? {
            let machine = self.get(id)?;
            let hold =
                storage::hold_linked_for_edit(&self.path, machine).map_err(|e| Error::ManagedDisk(e.to_string()))?;
            if self.is_running(id) {
                return Err(refused());
            }
            if boxcraft_io::load(&self.path)? != self.library {
                return Err(boxcraft_io::Error::Conflict.into());
            }
            return Ok(Some(EditGuard::linked(hold)));
        }
        let lease = self.lease(id).map_err(Error::ManagedDisk)?;
        lease.registered()?;
        Ok(Some(EditGuard::lease(lease)))
    }

    /// Refuse with `refusal` unless the guest is stopped (`off` or `interrupted`), before any disk tool
    /// opens its image. A running, paused, or suspended guest is refused; an interrupted guest whose
    /// QEMU process already exited is stopped and can still be exported, resized, or edited.
    pub(super) fn stopped(&self, id: MachineId, refusal: &str) -> Result<(), String> {
        self.not_suspended(id)?;
        if self.is_running(id) || !matches!(self.machine_state(id)?.as_str(), "off" | "interrupted") {
            return Err(refusal.into());
        }
        Ok(())
    }

    /// TPM state lives beside the disk and is neither rolled back by a snapshot nor written to
    /// an export. Refuse those while the TPM is on instead of leaving its state out unnoticed.
    pub(super) fn without_tpm(&self, id: MachineId, what: &str) -> Result<(), String> {
        if self.get(id).map_err(|e| e.to_string())?.config.tpm {
            return Err(format!(
                "{what} cannot include this machine's TPM state. Turn the TPM off in Settings first. Its state stays in the machine folder."
            ));
        }
        Ok(())
    }

    /// A running Linux guest answers over QMP. Otherwise the disk must be free.
    pub fn snapshots(&self, id: MachineId) -> Result<Vec<String>, String> {
        self.without_tpm(id, "Snapshots")?;
        self.without_encryption(id, "A snapshot")?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if self.is_running(id) {
            return Ok(self.live_snapshots(id)?.into_iter().map(|(name, _)| name).collect());
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        if self.is_running(id) {
            return Err(SNAPSHOT_OFFLINE.into());
        }
        self.lease(id)?.snapshots().map_err(|e| e.to_string())
    }

    /// Refuse creating or restoring an offline checkpoint while a write-through writable floppy
    /// image is attached, because writes to that raw host file stay outside QCOW2 checkpoints.
    pub(super) fn without_writable_floppy(&self, id: MachineId) -> Result<(), String> {
        if self.floppy(id)?.is_some_and(|floppy| floppy.writable) {
            return Err(
                "A writable floppy image writes directly to its host file and is not covered by a snapshot. Eject the floppy or make it read-only first."
                    .into(),
            );
        }
        Ok(())
    }

    /// On a running Linux BIOS guest without data disks, create and restore include memory and
    /// device state. Powered-off QEMU checkpoints cover the system disk, all attached data disks,
    /// UEFI variables and portable machine hardware settings atomically.
    pub fn snapshot(&mut self, id: MachineId, name: &str, action: SnapshotAction) -> Result<(), String> {
        self.snapshot_inner(id, name, action, None)
    }

    pub fn snapshot_with_description(&mut self, id: MachineId, name: &str, text: &str) -> Result<(), String> {
        self.snapshot_inner(id, name, SnapshotAction::Create, Some(text))
    }

    fn snapshot_inner(
        &mut self,
        id: MachineId,
        name: &str,
        action: SnapshotAction,
        description: Option<&str>,
    ) -> Result<(), String> {
        self.without_tpm(id, "Snapshots")?;
        self.without_encryption(id, "A snapshot")?;
        if action == SnapshotAction::Create {
            super::autosnap::user_name(name)?;
        }
        self.not_suspended(id)?;
        if matches!(action, SnapshotAction::Create | SnapshotAction::Restore) {
            self.without_writable_floppy(id)?;
        }
        if description.is_some() && self.is_running(id) {
            return Err("Power off the guest to create a snapshot with a description.".into());
        }
        if self.is_running(id) && self.get(id).is_ok_and(|m| !m.data_disks.is_empty()) {
            return Err(
                "Power off this guest to take, restore or delete a snapshot: running-guest snapshots with memory cover a single disk only."
                    .into(),
            );
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if self.is_running(id) {
            if description.is_some() {
                return Err("Power off the guest to create a snapshot with a description.".into());
            }
            return self.live_snapshot(id, name, action);
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        if self.is_running(id) {
            return Err(SNAPSHOT_OFFLINE.into());
        }
        if action == SnapshotAction::Restore {
            storage::validate_name(name).map_err(|e| e.to_string())?;
            if storage::apply_restored_hardware(&self.path, &mut self.library, id, Some(name))
                .map_err(|e| e.to_string())?
            {
                return Ok(());
            }
        }
        let lease = self.lease(id)?;
        match description {
            Some(text) => lease.snapshot_with_description(name, text),
            None => lease.snapshot(name, action),
        }
        .map_err(|e| e.to_string())?;
        if action == SnapshotAction::Restore {
            storage::apply_restored_hardware(&self.path, &mut self.library, id, None).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn describe_snapshot(&self, id: MachineId, name: &str, text: &str) -> Result<(), String> {
        self.without_tpm(id, "Snapshots")?;
        self.without_encryption(id, "A snapshot")?;
        if self.is_running(id) {
            return Err("Power off the guest to change a snapshot description.".into());
        }
        self.not_suspended(id)?;
        self.lease(id)?.describe_snapshot(name, text).map_err(|e| e.to_string())
    }

    pub fn rename_snapshot(&self, id: MachineId, from: &str, to: &str) -> Result<(), String> {
        self.without_tpm(id, "Snapshots")?;
        self.without_encryption(id, "A snapshot")?;
        if self.is_running(id) {
            return Err("Power off the guest to rename a snapshot.".into());
        }
        self.not_suspended(id)?;
        super::autosnap::user_name(to)?;
        self.lease(id)?.rename_snapshot(from, to).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{EngineChoice, EngineOffer, choose};
    use crate::{Definition, DiskEngine, Firmware, Manager};

    #[test]
    fn a_new_disk_takes_qemu_first_falls_back_only_when_not_asked_by_name_and_says_why() {
        let offer =
            |engine, firmware: Result<Firmware, &str>| EngineOffer { engine, firmware: firmware.map_err(String::from) };
        let (qemu, apple) = (offer(DiskEngine::Qemu, Ok(Firmware::Uefi)), offer(DiskEngine::Apple, Ok(Firmware::Uefi)));
        let missing = offer(DiskEngine::Qemu, Err("QEMU was not found"));
        let foreign = offer(DiskEngine::Apple, Err("Apple virtualization requires native-architecture UEFI media"));
        // Both can run it: QEMU unless the host's own engine is named.
        let both = [qemu.clone(), apple.clone()];
        assert_eq!(choose(EngineChoice::Automatic, &both), Ok((Firmware::Uefi, true)));
        assert_eq!(choose(EngineChoice::Qemu, &both), Ok((Firmware::Uefi, true)));
        assert_eq!(choose(EngineChoice::Native, &both), Ok((Firmware::Uefi, false)));
        // QEMU missing: Automatic falls back, and QEMU by name is refused with the probe's reason.
        let fallback = [missing.clone(), apple];
        assert_eq!(choose(EngineChoice::Automatic, &fallback), Ok((Firmware::Uefi, false)));
        assert!(choose(EngineChoice::Qemu, &fallback).unwrap_err().contains("QEMU was not found"));
        // An x86 machine on a Mac: only QEMU, and the host's own engine by name is refused, never swapped.
        let emulated = [offer(DiskEngine::Qemu, Ok(Firmware::Bios)), foreign.clone()];
        assert_eq!(choose(EngineChoice::Automatic, &emulated), Ok((Firmware::Bios, true)));
        let refusal = choose(EngineChoice::Native, &emulated).unwrap_err();
        assert!(refusal.contains("Apple Virtualization") && refusal.contains("native-architecture"), "{refusal}");
        // Neither: both reasons are given.
        let neither = choose(EngineChoice::Automatic, &[missing.clone(), foreign]).unwrap_err();
        assert!(neither.contains("QEMU was not found") && neither.contains("native-architecture"), "{neither}");
        // Linux has one engine.
        assert_eq!(choose(EngineChoice::Automatic, &[missing]), Err("QEMU was not found".into()));
        assert!(choose(EngineChoice::Native, &[qemu]).is_err());
    }

    #[test]
    fn this_host_offers_qemu_first_and_its_own_engine_where_it_has_one() {
        let offers = super::disk_engines(&Definition::default());
        let engines: Vec<_> = offers.iter().map(|offer| offer.engine).collect();
        if cfg!(target_os = "linux") {
            assert!(engines.iter().all(|engine| *engine == DiskEngine::Qemu));
        } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(engines, [DiskEngine::Qemu, DiskEngine::Apple]);
        } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            assert_eq!(engines, [DiskEngine::Qemu, DiskEngine::HyperV]);
        }
        assert!("native".parse::<EngineChoice>() == Ok(EngineChoice::Native) && "vz".parse::<EngineChoice>().is_err());
    }

    #[test]
    fn a_disk_fits_only_while_what_it_may_still_take_is_within_the_free_space() {
        use super::{GIB, shortfall};
        let free = 10 * GIB;
        assert_eq!(shortfall(10, 0, free), None);
        let refusal = shortfall(11, 0, free).unwrap();
        assert!(refusal.contains("11 GiB") && refusal.contains("10 GiB free"), "{refusal}");
        assert!(refusal.contains("capacity") && refusal.contains("grows as the guest writes"), "{refusal}");
        // A disk that already holds host space asks only for the rest.
        assert_eq!(shortfall(15, 5 * GIB, free), None);
        assert!(shortfall(16, 5 * GIB, free).is_some());
        assert!(shortfall(1, 0, GIB - 1).unwrap().contains("less than 1 GiB free"));
    }

    #[test]
    fn a_data_disk_needs_a_system_disk_and_a_saved_disc_stays_beside_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(manager.add_data_disk(id, 1).unwrap_err().contains("system disk"));
        assert!(manager.remove_data_disk(id, id).unwrap_err().contains("no data disk"));
        let iso = dir.path().join("tools.iso");
        std::fs::write(&iso, b"disc").unwrap();
        assert_eq!(manager.optical(id).unwrap(), None);
        // Linux x86-64 and an Apple silicon Mac keep it for a disk QEMU runs, which this machine would get.
        // Where this host's QEMU would run the disk: a Mac without QEMU makes an Apple disk instead.
        let kept = cfg!(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        )) && manager.runs_on_qemu(id);
        assert_eq!(manager.kept_disc(id).is_ok(), kept);
        if kept {
            assert!(manager.set_optical(id, Some(&dir.path().join("missing.iso"))).is_err());
            manager.set_optical(id, Some(&iso)).unwrap();
            // A new client finds the disc again.
            assert_eq!(Manager::open(Some(path.clone())).unwrap().optical(id).unwrap(), Some(iso));
            manager.set_optical(id, None).unwrap();
        } else {
            assert!(manager.set_optical(id, Some(&iso)).is_err());
        }
        assert_eq!(manager.optical(id).unwrap(), None);
        assert_eq!(std::fs::read(&path).unwrap(), before, "the portable inventory holds no media path");
    }

    /// The folder stands in for a QEMU disk: its identity file and some image bytes. Nothing opens the image.
    #[cfg(qemu_host)]
    #[test]
    fn a_removed_definition_reports_the_folder_it_keeps_which_is_then_listed_and_can_be_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let named = |name: &str| Definition { name: name.into(), ..Default::default() };
        let (id, plain) = (manager.create(named("Lab")).unwrap(), manager.create(named("Plain")).unwrap());
        let folder = manager.disk_dir(id).unwrap();
        let mut private = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
        private.recursive(true).create(&folder).unwrap();
        let spec = format!(
            r#"{{"version":1,"machine":"{id}","disk":{{"id":"{plain}","gib":1,"architecture":"x86_64","firmware":"bios"}},"code":null}}"#
        );
        std::fs::write(folder.join("spec.json"), spec).unwrap();
        std::fs::write(folder.join("disk.qcow2"), vec![7; 1 << 16]).unwrap();

        assert!(manager.kept_disks().unwrap().is_empty(), "a definition points to the only folder");
        assert!(manager.delete_kept_disk(id).is_err(), "and that folder is not deleted");
        assert_eq!(manager.remove(plain).unwrap(), None, "no folder, nothing kept");
        let kept = manager.remove(id).unwrap().expect("the kept folder is reported");
        assert_eq!((kept.id, &kept.path, kept.engine), (id, &folder, Some("QEMU")));
        assert!(kept.bytes_on_host >= 1 << 16, "{kept:?}");
        assert!(folder.join("disk.qcow2").is_file());
        assert_eq!(manager.kept_disks().unwrap(), std::slice::from_ref(&kept));
        assert_eq!(kept.name.as_deref(), Some("Lab"), "the saved definition names the folder");

        // A removal that stopped while saving leaves a half-written definition. The folder is still deleted.
        std::fs::write(folder.join(super::KEPT_STAGE), b"{\"vers").unwrap();

        // A name in use is refused before the disk is touched, and the folder stays kept.
        let other = manager.create(named("lab")).unwrap();
        assert!(manager.restore_kept_disk(id, None).is_err());
        manager.remove(other).unwrap();
        assert!(manager.get(id).is_err() && manager.kept_disks().unwrap().len() == 1);

        let deleted = manager.delete_kept_disk(id).unwrap();
        assert!(deleted.bytes_freed >= 1 << 16, "{deleted:?}");
        assert!(!folder.exists() && manager.kept_disks().unwrap().is_empty());
    }

    /// Removing an Apple Virtualization disk machine with its files deletes the whole folder, as for QEMU: refused
    /// with nothing changed while the disk is in use or the folder holds a file BoxCraft did not put there.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn an_apple_disk_machine_is_removed_with_its_files_and_not_while_its_disk_is_in_use() {
        use crate::{Architecture, DiskRemoval, EngineChoice};
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let config = Definition {
            name: "Mac".into(),
            disk_gib: 1,
            architecture: Architecture::Aarch64,
            firmware: Firmware::Uefi,
            ..Default::default()
        };
        let id = manager.create(config).unwrap();
        manager.allocate_disk_on(id, EngineChoice::Native).unwrap();
        let folder = manager.disk_dir(id).unwrap();
        for (name, bytes) in [("apple-efi", &[1; 4096][..]), ("boxcraft.log", b"started")] {
            std::fs::write(folder.join(name), bytes).unwrap();
            std::fs::set_permissions(folder.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        }

        std::fs::write(folder.join("notes.txt"), b"mine").unwrap();
        let refused = manager.remove_deleting_files(id).unwrap_err();
        assert!(refused.contains("notes.txt"), "{refused}");
        assert!(manager.get(id).is_ok() && folder.join("disk.raw").is_file(), "nothing changed");
        std::fs::remove_file(folder.join("notes.txt")).unwrap();

        let guest = Manager::open(Some(dir.path().join("lab.json"))).unwrap().lease(id).unwrap();
        assert!(manager.remove_deleting_files(id).is_err());
        assert!(manager.get(id).is_ok() && folder.join("disk.raw").is_file(), "nothing changed");
        drop(guest);

        let removed = manager.remove_deleting_files(id).unwrap();
        assert!(matches!(&removed, DiskRemoval::Deleted { path, .. } if *path == folder), "{removed:?}");
        assert!(removed.bytes_freed() > 0 && !folder.exists() && manager.get(id).is_err());
        assert!(manager.kept_disks().unwrap().is_empty());
    }

    /// Removing a machine, keeping or deleting its files, needs neither its UEFI firmware nor its image: only
    /// starting it does. The firmware here is a path that no longer exists, so a lease is refused.
    #[cfg(qemu_host)]
    #[test]
    fn a_machine_whose_firmware_is_gone_is_still_removed_keeping_or_deleting_its_files() {
        use crate::{DiskRemoval, MachineId};
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("lab.json");
        let machine = |name: &str| {
            let (id, disk) = (MachineId::new_v4(), MachineId::new_v4());
            let entry = format!(
                r#"{{"id": "{id}", "config": {{"name": "{name}", "guest": "Other", "cpus": 1, "memory_mib": 512, "disk_gib": 1, "network": "disconnected", "architecture": "x86_64", "firmware": "uefi"}}, "disk": {{"id": "{disk}", "gib": 1, "architecture": "x86_64", "firmware": "uefi"}}}}"#
            );
            (id, disk, entry)
        };
        let (kept, kept_disk, one) = machine("Kept");
        let (gone, gone_disk, two) = machine("Gone");
        std::fs::write(&library, format!(r#"{{"version": 2, "library": {{"machines": [{one}, {two}]}}}}"#)).unwrap();
        let mut manager = Manager::open(Some(library)).unwrap();
        for (id, disk) in [(kept, kept_disk), (gone, gone_disk)] {
            let folder = manager.disk_dir(id).unwrap();
            let mut private = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
            private.recursive(true).create(&folder).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(folder.parent().unwrap(), std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .unwrap();
            let spec = format!(
                r#"{{"version":1,"machine":"{id}","disk":{{"id":"{disk}","gib":1,"architecture":"x86_64","firmware":"uefi"}},"code":"/nonexistent/boxcraft-test/OVMF_CODE.fd"}}"#
            );
            for (name, bytes) in
                [("spec.json", spec.as_bytes()), ("disk.qcow2", &[7; 1 << 16][..]), ("vars.fd", &[0; 4096][..])]
            {
                std::fs::write(folder.join(name), bytes).unwrap();
                #[cfg(unix)]
                std::fs::set_permissions(folder.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o600))
                    .unwrap();
            }
        }
        assert!(manager.lease(kept).is_err(), "starting would need the firmware");

        let folder = manager.remove(kept).unwrap().expect("the folder is kept").path;
        assert!(folder.join("disk.qcow2").is_file() && manager.get(kept).is_err());
        let folder = manager.disk_dir(gone).unwrap();
        let removed = manager.remove_deleting_files(gone).unwrap();
        assert!(matches!(removed, DiskRemoval::Deleted { .. }), "{removed:?}");
        assert!(!folder.exists() && manager.get(gone).is_err());
        // The kept one is deleted later the same way.
        assert!(manager.delete_kept_disk(kept).unwrap().bytes_freed > 0);
    }

    /// A kept folder becomes its machine again in place, its disk untouched, and a folder kept before
    /// definitions were saved needs a name.
    #[cfg(qemu_host)]
    #[test]
    #[ignore = "requires qemu-img"]
    fn a_kept_disk_is_restored_in_place_with_its_saved_definition() {
        use crate::EngineChoice;
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let config = Definition { name: "Lab".into(), cpus: 2, disk_gib: 1, ..Default::default() };
        let id = manager.create(config).unwrap();
        manager.allocate_disk_on(id, EngineChoice::Qemu).unwrap();
        let before = manager.get(id).unwrap().clone();
        let image = manager.disk_dir(id).unwrap().join("disk.qcow2");
        let bytes = std::fs::read(&image).unwrap();

        manager.remove(id).unwrap();
        let kept = manager.kept_disks().unwrap();
        assert_eq!((kept[0].name.as_deref(), kept[0].cpus), (Some("Lab"), Some(2)));
        let restored = manager.restore_kept_disk(id, None).unwrap();
        let machine = manager.get(id).unwrap();
        assert_eq!((restored.name.as_str(), machine.config.cpus, &machine.disk), ("Lab", 2, &before.disk));
        assert_eq!(machine.config.network, boxcraft_model::Network::Disconnected);
        assert_eq!(std::fs::read(&image).unwrap(), bytes, "the disk is not changed");
        assert!(manager.kept_disks().unwrap().is_empty());

        // As a folder kept by an earlier build: no saved definition.
        manager.remove(id).unwrap();
        std::fs::remove_file(image.with_file_name(super::KEPT_DEFINITION)).unwrap();
        assert!(manager.restore_kept_disk(id, None).is_err());
        std::fs::write(image.with_file_name(super::KEPT_STAGE), b"{\"vers").unwrap();
        let restored = manager.restore_kept_disk(id, Some("Old lab".into())).unwrap();
        assert!(!image.with_file_name(super::KEPT_STAGE).exists(), "the half-written file is cleaned up");
        assert!(!restored.saved_definition);
        assert_eq!(manager.get(id).unwrap().disk, before.disk);
        assert_eq!(std::fs::read(&image).unwrap(), bytes);
    }

    #[test]
    fn kept_definition_distinguishes_absent_from_corrupt_newer_or_mismatched() {
        let dir = tempfile::tempdir().unwrap();
        let id = boxcraft_model::MachineId::new_v4();
        let other_id = boxcraft_model::MachineId::new_v4();
        let def_path = dir.path().join(super::KEPT_DEFINITION);

        // Absent file -> Ok(None) (pre-definition kept folder).
        assert_eq!(super::kept_definition(dir.path(), id), Ok(None));

        // Valid v1 definition matching ID -> Ok(Some(machine)).
        let machine = boxcraft_model::Machine {
            id,
            config: Definition { name: "Lab".into(), cpus: 2, ..Default::default() },
            disk: None,
            forwards: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            created: Some(0),
        };
        super::keep_definition(dir.path(), &machine).unwrap();
        assert_eq!(super::kept_definition(dir.path(), id).unwrap().unwrap().config.name, "Lab");

        // Mismatched machine ID -> Err.
        assert!(super::kept_definition(dir.path(), other_id).unwrap_err().contains("different machine"));

        // Newer schema version -> Err naming the version.
        let raw = std::fs::read_to_string(&def_path).unwrap();
        let v2 = raw.replacen("\"version\":1", "\"version\":2", 1).replacen("\"version\": 1", "\"version\": 2", 1);
        assert_ne!(v2, raw);
        std::fs::write(&def_path, &v2).unwrap();
        assert!(super::kept_definition(dir.path(), id).unwrap_err().contains("version 2"));

        // Corrupt JSON -> Err.
        std::fs::write(&def_path, b"{not valid json").unwrap();
        assert!(super::kept_definition(dir.path(), id).unwrap_err().contains("could not be read"));

        // Oversized file -> Err.
        std::fs::write(&def_path, vec![b' '; (1 << 20) + 1]).unwrap();
        assert!(super::kept_definition(dir.path(), id).unwrap_err().contains("larger than expected"));

        // Non-regular entry (directory) -> Err.
        std::fs::remove_file(&def_path).unwrap();
        std::fs::create_dir(&def_path).unwrap();
        assert!(super::kept_definition(dir.path(), id).unwrap_err().contains("not a regular file"));
    }

    #[cfg(qemu_host)]
    #[test]
    fn restore_kept_disk_refuses_unreadable_definition_and_preserves_it() {
        use crate::MachineId;

        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(library.clone())).unwrap();
        let (id, disk) = (MachineId::new_v4(), MachineId::new_v4());
        let folder = boxcraft_io::storage::directory(&library, id).unwrap();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut private = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
        private.recursive(true).create(&folder).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(folder.parent().unwrap(), std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let spec = format!(
            r#"{{"version":1,"machine":"{id}","disk":{{"id":"{disk}","gib":1,"architecture":"x86_64","firmware":"bios"}},"code":null}}"#
        );
        for (name, bytes) in [("spec.json", spec.as_bytes()), ("disk.qcow2", &[0u8; 64][..])] {
            std::fs::write(folder.join(name), bytes).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(folder.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        }

        let def_path = folder.join(super::KEPT_DEFINITION);
        let newer_payload = format!(
            r#"{{"version":2,"machine":{{"id":"{id}","config":{{"name":"Future","guest":"Other","cpus":2,"memory_mib":1024,"disk_gib":1,"network":"disconnected"}},"disk":null,"created":0}}}}"#
        );
        for (payload, expected) in
            [(b"{corrupt".as_slice(), "could not be read"), (newer_payload.as_bytes(), "version 2")]
        {
            std::fs::write(&def_path, payload).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&def_path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();

            // Listing still works cleanly (metadata simply absent).
            let listed = manager.kept_disks().unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].id, id);
            assert_eq!(listed[0].name, None);

            // Restoring refuses even when a fallback name is supplied, and preserves definition.json intact.
            let err = manager.restore_kept_disk(id, Some("Fallback".into())).unwrap_err();
            assert!(err.contains(expected), "{err}");
            assert!(manager.get(id).is_err());
            assert_eq!(std::fs::read(&def_path).unwrap(), payload);
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    #[ignore = "requires qemu-img"]
    fn data_disks_are_staged_leased_attached_refused_by_snapshot_and_clone_and_deleted() {
        use crate::{ApplianceExport, DiskRemoval, SnapshotAction};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), disk_gib: 1, ..Default::default() }).unwrap();
        manager.allocate_disk(id).unwrap();
        manager.snapshot(id, "Before", SnapshotAction::Create).unwrap();
        let first = manager.add_data_disk(id, 1).unwrap();
        let second = manager.add_data_disk(id, 2).unwrap();
        let third = manager.add_data_disk(id, 3).unwrap();
        assert!(manager.add_data_disk(id, 1).unwrap_err().contains("free drive slot"));
        let lease = manager.lease(id).unwrap();
        assert_eq!(lease.data.len(), 3);
        for image in &lease.data {
            assert_eq!(image.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        let (folder, moved) = (lease.dir.clone(), lease.data[1].clone());
        drop(lease);
        assert_eq!(
            folder.read_dir().unwrap().count(),
            7,
            "disk, spec, the snapshot record, snapshot metadata, three data disks and no staging file"
        );
        let argv = manager.qemu_preview(id).unwrap().join(" ");
        assert!(argv.contains("bus=ide.1,unit=0,drive=data0") && argv.contains("bus=ide.5,unit=0,drive=data2"));
        // Restoring a snapshot taken before the data disks existed is refused for mismatched topology;
        // appliance export still refuses data disks, while current-state and full-history clones copy all disks.
        for error in [
            manager.snapshot(id, "Before", SnapshotAction::Restore).unwrap_err(),
            manager
                .export_appliance(id, &dir.path().join("out.ova"), ApplianceExport::Ova, Default::default())
                .unwrap_err(),
        ] {
            assert!(error.contains("data disk"), "{error}");
        }
        let current_copy = manager.clone_machine(id, "Current copy".into()).unwrap();
        assert_eq!(manager.get(current_copy).unwrap().data_disks.len(), 3);
        assert!(manager.snapshots(current_copy).unwrap().is_empty());
        manager.remove_deleting_files(current_copy).unwrap();

        manager.snapshot(id, "After", SnapshotAction::Create).unwrap();
        let history_copy =
            manager.clone_machine_with_mode(id, "History copy".into(), crate::CloneMode::FullHistory).unwrap();
        assert_eq!(manager.get(history_copy).unwrap().data_disks.len(), 3);
        assert_eq!(manager.snapshots(history_copy).unwrap(), ["Before", "After"]);
        manager.snapshot(history_copy, "After", SnapshotAction::Restore).unwrap();
        assert!(manager.snapshot(history_copy, "Before", SnapshotAction::Restore).unwrap_err().contains("data disk"));
        manager.remove_deleting_files(history_copy).unwrap();
        assert!(manager.remove_data_disk(id, first.id).unwrap_err().contains("snapshots"));
        manager.snapshot(id, "After", SnapshotAction::Delete).unwrap();
        manager.snapshot(id, "Before", SnapshotAction::Delete).unwrap();
        // A missing or resized data disk fails closed for every leased operation, including start.
        let aside = dir.path().join("aside.qcow2");
        std::fs::rename(&moved, &aside).unwrap();
        assert!(manager.lease(id).unwrap_err().contains(&second.id.to_string()));
        assert!(manager.remove_data_disk(id, first.id).is_err());
        std::fs::rename(&aside, &moved).unwrap();
        manager.remove_data_disk(id, first.id).unwrap();
        assert_eq!(manager.get(id).unwrap().data_disks, [second, third.clone()]);
        assert!(!boxcraft_io::storage::data_image(&folder, first.id).exists());
        // The system disk still grows, and removing the machine with its files deletes the data disks too.
        manager.resize_disk(id, 2).unwrap();
        let DiskRemoval::Deleted { path, .. } = manager.remove_deleting_files(id).unwrap() else { panic!("kept") };
        assert!(!boxcraft_io::storage::data_image(&path, third.id).exists() && !path.exists());
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn an_encrypted_disk_keeps_its_passphrase_out_of_the_library_and_refuses_what_would_need_it() {
        use crate::{ApplianceExport, SnapshotAction};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), disk_gib: 1, ..Default::default() }).unwrap();
        assert!(manager.allocate_encrypted_disk(id, "two\nlines").is_err());
        assert_eq!(manager.disk_encrypted(id), Ok(false));
        manager.allocate_encrypted_disk(id, "only-a-fixture").unwrap();
        assert_eq!(manager.disk_encrypted(id), Ok(true));
        // The image header alone says the disk is encrypted. The library gains no field.
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("fixture") && !saved.contains("crypt"), "{saved}");
        let argv = manager.qemu_preview(id).unwrap().join(" ");
        assert!(argv.contains("secret,id=disk-key,file=/dev/stdin") && !argv.contains("fixture"), "{argv}");
        for error in [
            manager.snapshots(id).map(drop).unwrap_err(),
            manager.snapshot(id, "Before", SnapshotAction::Create).unwrap_err(),
            manager.clone_machine(id, "Copy".into()).map(drop).unwrap_err(),
            manager.resize_disk(id, 2).map(drop).unwrap_err(),
            manager.add_data_disk(id, 1).map(drop).unwrap_err(),
            manager.export_disk(id, &dir.path().join("out.vdi"), Default::default()).map(drop).unwrap_err(),
            manager
                .export_appliance(id, &dir.path().join("out.ova"), ApplianceExport::Ova, Default::default())
                .map(drop)
                .unwrap_err(),
            manager.start(id, None, &Default::default()).map(drop).unwrap_err(),
        ] {
            assert!(error.contains("encrypted"), "{error}");
        }
        // A wrong passphrase changes nothing, and the folder holds no staging file afterwards.
        let folder = manager.disk_dir(id).unwrap();
        let before = std::fs::read(folder.join("disk.qcow2")).unwrap();
        assert!(manager.set_disk_passphrase(id, Some("wrong"), None).unwrap_err().contains("Wrong passphrase"));
        assert!(manager.set_disk_passphrase(id, None, Some("another")).unwrap_err().contains("is encrypted"));
        assert_eq!(std::fs::read(folder.join("disk.qcow2")).unwrap(), before);
        manager.set_disk_passphrase(id, Some("only-a-fixture"), Some("second-fixture")).unwrap();
        assert!(
            manager.set_disk_passphrase(id, Some("only-a-fixture"), None).unwrap_err().contains("Wrong passphrase")
        );
        manager.set_disk_passphrase(id, Some("second-fixture"), None).unwrap();
        assert_eq!(manager.disk_encrypted(id), Ok(false));
        assert_eq!(folder.read_dir().unwrap().count(), 2, "disk and spec, no staging file");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        // Converting would drop snapshots, so a disk that has one is not encrypted.
        manager.snapshot(id, "Plain", SnapshotAction::Create).unwrap();
        assert!(manager.set_disk_passphrase(id, None, Some("third-fixture")).unwrap_err().contains("snapshots"));
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn restore_kept_disk_reconciles_interrupted_snapshot_restore_metadata() {
        use crate::SnapshotAction;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager
            .create(Definition {
                name: "Lab".into(),
                cpus: 1,
                memory_mib: 512,
                disk_gib: 1,
                architecture: crate::Architecture::X86_64,
                firmware: crate::Firmware::Bios,
                ..Default::default()
            })
            .unwrap();
        manager.allocate_disk(id).unwrap();
        manager.snapshot(id, "one", SnapshotAction::Create).unwrap();
        let updated = Definition { cpus: 2, ..manager.get(id).unwrap().config.clone() };
        manager.update(id, updated).unwrap();

        // Simulate an interrupted snapshot restore: disk and restored-meta.json are at "one" (1 CPU),
        // while the library still holds 2 CPUs.
        let folder = manager.disk_dir(id).unwrap();
        let snap_hw = boxcraft_model::SnapshotHardware::from_definition(&Definition {
            name: "Lab".into(),
            cpus: 1,
            memory_mib: 512,
            disk_gib: 1,
            architecture: crate::Architecture::X86_64,
            firmware: crate::Firmware::Bios,
            ..Default::default()
        });
        std::fs::write(
            folder.join("restored-meta.json"),
            serde_json::to_vec(&serde_json::json!({ "snapshot": "one", "hardware": snap_hw })).unwrap(),
        )
        .unwrap();

        // Control: while still in the library, leasing/starting refuses until the restore is repeated.
        assert!(manager.lease(id).unwrap_err().contains("Restore “one” again"));

        // Removing the machine with files kept and restoring the kept disk reconciles the metadata cleanly.
        manager.remove(id).unwrap();
        let restored = manager.restore_kept_disk(id, None).unwrap();
        assert_eq!(restored.id, id);
        assert!(restored.notes.iter().any(|n| n.contains("interrupted restore of snapshot")), "{:?}", restored.notes);
        assert_eq!(manager.get(id).unwrap().config.cpus, 1);
        assert!(!folder.join("restored-meta.json").exists());
        assert_eq!(manager.snapshots(id).unwrap(), ["one"]);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn interrupted_qemu_machine_allows_stopped_disk_operations_while_suspended_stays_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path)).unwrap();
        let id = manager.create(Definition { name: "Crashed".into(), disk_gib: 1, ..Default::default() }).unwrap();
        manager.allocate_disk(id).unwrap();
        let folder = manager.disk_dir(id).unwrap();
        // Simulate a crashed QEMU: runtime.json + stale qemu.pid with no running QEMU process.
        std::fs::write(
            folder.join("runtime.json"),
            serde_json::json!({
                "id": id,
                "token": crate::MachineId::new_v4(),
                "guided": false,
                "optical": false,
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(folder.join("qemu.pid"), std::process::id().to_string()).unwrap();
        assert_eq!(manager.machine_state(id).unwrap(), "interrupted");
        assert!(!manager.is_running(id));

        // Stopped disk operations succeed while state is interrupted.
        manager.stopped(id, "Shut down the machine first").unwrap();
        let added = manager.add_data_disk(id, 1).unwrap();
        manager.resize_disk(id, 2).unwrap();
        manager.export_disk(id, &dir.path().join("crashed.vdi"), Default::default()).unwrap();
        manager.export_archive(id, &dir.path().join("crashed.boxcraft"), Default::default()).unwrap();
        manager.remove_data_disk(id, added.id).unwrap();
        manager
            .export_appliance(id, &dir.path().join("crashed.ova"), crate::ApplianceExport::Ova, Default::default())
            .unwrap();

        // Control: a suspended machine must still be refused by every stopped operation.
        std::fs::write(folder.join("suspend.state"), b"saved").unwrap();
        std::fs::write(folder.join("suspend.json"), b"{}").unwrap();
        assert!(manager.stopped(id, "Shut down the machine first").is_err());
        assert!(manager.resize_disk(id, 3).is_err());
        assert!(manager.add_data_disk(id, 1).is_err());
        assert!(manager.export_disk(id, &dir.path().join("blocked.vdi"), Default::default()).is_err());

        // Control: a stray qemu.pid without runtime.json cannot be verified as stopped for export.
        std::fs::remove_file(folder.join("suspend.state")).unwrap();
        std::fs::remove_file(folder.join("suspend.json")).unwrap();
        std::fs::remove_file(folder.join("runtime.json")).unwrap();
        assert!(manager.export_disk(id, &dir.path().join("ambiguous.vdi"), Default::default()).is_err());
        assert!(manager.export_archive(id, &dir.path().join("ambiguous.boxcraft"), Default::default()).is_err());
    }

    #[test]
    fn portable_clears_host_usb_rules_and_session_bound_usb_refuses_mismatch() {
        let mut machine = crate::Machine {
            id: crate::MachineId::new_v4(),
            config: crate::Definition {
                name: "UsbHost".into(),
                usb_devices: vec![crate::UsbDevice {
                    vendor: "1050".into(),
                    product: "0407".into(),
                    bus: Some(1),
                    port: Some("1.2".into()),
                    label: "Key".into(),
                }],
                ..Default::default()
            },
            disk: None,
            forwards: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            created: None,
        };
        machine = super::portable(machine);
        assert!(machine.config.usb_devices.is_empty());
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn linked_raw_disk_allows_settings_edits_preview_and_restore_while_refusing_disk_mutations() {
        if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
            eprintln!("qemu-img is not installed; skipping linked raw disk engine test");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let raw = dir.path().join("legacy.raw");
        std::fs::write(&raw, [0x42; 2 * 512]).unwrap();
        let mut manager = crate::Manager::open(Some(path.clone())).unwrap();
        let id = manager.link_raw_disk(&raw, Some("Linked VM".into()), None, &crate::Definition::default()).unwrap();
        assert_eq!(manager.get(id).unwrap().config.network, crate::Network::Disconnected);

        // Ordinary settings edits (network, serial, memory) and raw config edits succeed on a linked disk.
        let mut edited = manager.get(id).unwrap().config.clone();
        edited.network = crate::Network::Nat;
        edited.serial = boxcraft_model::Serial::Log;
        edited.memory_mib = 1024;
        manager.update(id, edited).unwrap();
        assert_eq!(manager.get(id).unwrap().config.network, crate::Network::Nat);
        assert_eq!(manager.get(id).unwrap().config.serial, boxcraft_model::Serial::Log);
        assert_eq!(manager.get(id).unwrap().config.memory_mib, 1024);

        let raw_json = manager.raw_config(id).unwrap();
        let mut parsed: serde_json::Value = serde_json::from_str(&raw_json).unwrap();
        parsed["config"]["memory_mib"] = serde_json::json!(1536);
        manager.set_raw_config(id, &parsed.to_string()).unwrap();
        assert_eq!(manager.get(id).unwrap().config.memory_mib, 1536);

        // QEMU preview works and shows the read-only raw backing node.
        let preview = manager.qemu_preview(id).unwrap().join(" ");
        assert!(preview.contains("\"driver\":\"raw\"") && preview.contains("legacy.raw"), "{preview}");

        // Disk-mutating, snapshot, export, disposable, and direct-kernel features remain refused.
        assert!(manager.resize_disk(id, 2).unwrap_err().contains("read-only"));
        assert!(manager.add_data_disk(id, 1).unwrap_err().contains("linked disk"));
        assert!(manager.snapshots(id).unwrap_err().contains("read-only"));
        assert!(manager.clone_machine(id, "Copy".into()).unwrap_err().contains("read-only"));
        assert!(
            manager.export_disk(id, &dir.path().join("out.vdi"), Default::default()).unwrap_err().contains("read-only")
        );
        assert!(manager.set_boot_kernel(id, Some(&raw)).unwrap_err().contains("linked disk"));
        assert!(manager.start_disposable(id, &Default::default()).err().expect("refused").contains("linked disk"));

        // Removing the definition keeps the overlay and restoring it succeeds with a linked-disk note.
        manager.remove(id).unwrap();
        let restored = manager.restore_kept_disk(id, None).unwrap();
        assert_eq!(restored.id, id);
        assert!(restored.notes.iter().any(|note| note.contains("original raw disk")), "{:?}", restored.notes);
        assert_eq!(manager.get(id).unwrap().config.network, crate::Network::Disconnected);
    }
}
