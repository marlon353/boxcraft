//! A new private directory is published before committing its inventory entry.
//! A retained spec.json permits recovery after a failed final inventory write.
use super::Error;
use boxcraft_model::{Disk, Library, Machine, MachineId};
use std::path::{Path, PathBuf};

mod archive;
#[cfg(qcow_store)]
mod disk_export;
#[cfg(qcow_store)]
mod folder;
#[cfg(qcow_store)]
mod os;
#[cfg(qcow_store)]
mod snapshot_preview;
pub mod tree;
#[cfg(qcow_store)]
mod tx;

pub use archive::{
    ARCHIVE_EXTENSION, ArchiveExportOptions, ArchiveManifest, ArchiveSummary, inspect_archive, is_archive_path,
    sanitize_definition,
};

/// A UEFI disk's snapshots each keep the variables file as it was when the snapshot was taken,
/// in this folder, named by the snapshot's name in hexadecimal.
#[cfg(qcow_store)]
const SNAPSHOT_VARS: &str = "snapshot-vars";

/// What runs a machine's disk. It is read from the files in the machine folder, never saved in the library.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// A QCOW2 image, run by QEMU.
    Qemu,
    /// A raw image, run by Apple's Virtualization.framework.
    Apple,
    /// A VHDX image, run by Hyper-V.
    HyperV,
}

impl Engine {
    pub fn label(self) -> &'static str {
        match self {
            Self::Qemu => "QEMU",
            Self::Apple => "Apple Virtualization",
            Self::HyperV => "Hyper-V",
        }
    }
}

/// A machine folder in the library's machines folder that no definition points to. Removing a
/// definition keeps its folder, so this is where such a disk is found again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unlisted {
    pub id: MachineId,
    pub path: PathBuf,
    /// None when the folder holds no disk identity file.
    pub engine: Option<Engine>,
    /// A deletion of this folder began and stopped. `path` is its `.deleting` folder, and deleting it again
    /// finishes. It cannot be restored.
    pub deleting: bool,
}

/// A machine's folder held for removing the machine: the lock on its disk's identity file, which a running
/// guest or another BoxCraft working on the disk holds instead. Unlike a lease it reads neither the image nor
/// the firmware, so a machine whose firmware is gone or whose image is damaged can still be removed.
#[derive(Debug)]
pub struct RemovalHold {
    pub dir: PathBuf,
    #[cfg(qcow_store)]
    engine: Engine,
    #[cfg(qcow_store)]
    efi: bool,
    #[cfg(qcow_store)]
    _lock: crate::Locked,
}

/// A machine folder that was deleted for good, and the host space its files took.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DeletedFolder {
    pub path: PathBuf,
    pub bytes_freed: u64,
}

/// The machine folders beside this library that none of its definitions points to, by ID. Reads
/// names and file types only: nothing is opened, locked or changed. Trash folders, live session
/// folders and unfinished allocations have other names and are not listed.
pub fn unlisted(path: &Path, library: &Library) -> Result<Vec<Unlisted>, Error> {
    let probe = directory(path, MachineId::nil())?;
    let Some(root) = probe.parent() else { return Ok(Vec::new()) };
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        // Only the exact name BoxCraft gives a machine folder, or the one a deletion gives it. A link is never followed.
        let Some(name) = name.to_str() else { continue };
        let (bare, deleting) = match name.strip_suffix(".deleting") {
            Some(bare) => (bare, true),
            None => (name, false),
        };
        let Some(id) = bare.parse::<MachineId>().ok().filter(|id| id.to_string() == bare) else {
            continue;
        };
        if library.machines.iter().any(|m| m.id == id) || !entry.file_type()?.is_dir() {
            continue;
        }
        let engine = if deleting { platform::engine_in(&entry.path()) } else { engine(path, id).ok().flatten() };
        found.push(Unlisted { id, path: entry.path(), engine, deleting });
    }
    found.sort_by_key(|folder| folder.id);
    Ok(found)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotAction {
    Create,
    Restore,
    Delete,
}

/// Whether a clone copies only the current disk state or also the full offline snapshot history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CloneMode {
    /// Independent copy of the current disk state only (system and data disks, no snapshots).
    #[default]
    CurrentState,
    /// Independent copy of all disks together with offline QCOW2 snapshots, snapshot tree,
    /// saved UEFI variables, and remapped snapshot metadata.
    FullHistory,
}

#[derive(Debug)]
pub struct DiskLease {
    pub dir: PathBuf,
    pub image: PathBuf,
    pub efi: Option<(PathBuf, PathBuf)>,
    /// The firmware build and variables template this disk's variables file was made for.
    pub secure_boot: boxcraft_model::SecureBoot,
    pub disk: Disk,
    /// The system disk is LUKS-encrypted QCOW2. Only start and `recrypt` take its passphrase.
    #[cfg(qcow_store)]
    pub encrypted: bool,
    /// Validated data disk images in inventory order.
    #[cfg(qcow_store)]
    pub data: Vec<PathBuf>,
    #[cfg(qcow_store)]
    data_disks: Vec<boxcraft_model::DataDisk>,
    #[cfg(qcow_store)]
    data_stamps: Vec<os::FileStamp>,
    #[cfg(qcow_store)]
    data_snapshots: Vec<Vec<String>>,
    #[cfg(qcow_store)]
    hardware: boxcraft_model::SnapshotHardware,
    /// The lock of a QCOW2 disk. None on a disk of the host's own engine.
    #[cfg(qcow_store)]
    _lock: Option<crate::Locked>,
    /// The lock of an Apple or Hyper-V disk, which says the disk is not QEMU's. A plain handle: its
    /// duplicate keeps the lock after this lease is dropped.
    #[cfg(any(target_os = "windows", all(target_os = "macos", target_arch = "aarch64")))]
    native: Option<std::fs::File>,
    snapshots: Vec<String>,
    /// When each snapshot was saved and whether it holds memory, where the disk says so.
    details: Vec<tree::OnDisk>,
    #[cfg(qcow_store)]
    stamp: os::FileStamp,
    #[cfg(qcow_store)]
    spec_stamp: os::FileStamp,
}

/// A QCOW2 operation asked of a disk that belongs to the host's own engine.
#[cfg(any(target_os = "windows", all(target_os = "macos", target_arch = "aarch64")))]
fn qemu_only<T>() -> Result<T, Error> {
    Err(Error::Disk(format!(
        "This disk belongs to {}, which BoxCraft does not convert. Only a QEMU disk can do this.",
        native::ENGINE.label()
    )))
}

#[cfg(any(target_os = "windows", all(target_os = "macos", target_arch = "aarch64")))]
impl DiskLease {
    fn native(dir: PathBuf, image: PathBuf, disk: Disk, lock: std::fs::File, snapshots: Vec<String>) -> Self {
        Self {
            dir,
            image,
            efi: None,
            secure_boot: boxcraft_model::SecureBoot::Off,
            disk,
            encrypted: false,
            data: Vec::new(),
            data_disks: Vec::new(),
            data_stamps: Vec::new(),
            data_snapshots: Vec::new(),
            hardware: boxcraft_model::SnapshotHardware::from_definition(&boxcraft_model::Definition::default()),
            _lock: None,
            native: Some(lock),
            details: snapshots.iter().map(|name| tree::OnDisk { name: name.clone(), ..Default::default() }).collect(),
            snapshots,
            stamp: Default::default(),
            spec_stamp: Default::default(),
        }
    }
}

impl DiskLease {
    pub fn engine(&self) -> Engine {
        #[cfg(any(target_os = "windows", all(target_os = "macos", target_arch = "aarch64")))]
        if self.native.is_some() {
            return native::ENGINE;
        }
        Engine::Qemu
    }

    /// On a UEFI disk each snapshot also keeps the variables file as it was, and a restore puts
    /// both back together.
    pub fn snapshots(&self) -> Result<Vec<String>, Error> {
        Ok(self.snapshots.clone())
    }

    /// The snapshots as a tree, each below the one it was taken from, with the current state's parent.
    pub fn snapshot_tree(&self) -> Result<tree::SnapshotTree, Error> {
        self.snapshots()?;
        Ok(tree::list(&self.dir, &self.details))
    }

    /// Export only the currently visible disk sectors, not its snapshot tree.
    #[cfg(qcow_store)]
    pub fn export_disk(&self, destination: &Path) -> Result<DiskExport, Error> {
        #[cfg(not(target_os = "linux"))]
        if self.native.is_some() {
            return qemu_only();
        }
        disk_export::export(self, destination)
    }

    #[cfg(qcow_store)]
    pub fn export_appliance(
        &self,
        config: &boxcraft_model::Definition,
        destination: &Path,
        mode: ApplianceExport,
        tpm_left_out: bool,
    ) -> Result<PathBuf, Error> {
        #[cfg(not(target_os = "linux"))]
        if self.native.is_some() {
            return qemu_only();
        }
        disk_export::export_appliance(self, config, destination, mode, tpm_left_out)
    }

    /// Export a portable native `.boxcraft` archive carrying all disks, offline snapshot DAG,
    /// sanitized portable machine metadata, and optional UEFI variables.
    #[cfg(qcow_store)]
    pub fn export_archive(
        &self,
        config: &boxcraft_model::Definition,
        destination: &Path,
        options: ArchiveExportOptions,
    ) -> Result<(PathBuf, ArchiveManifest), Error> {
        #[cfg(not(target_os = "linux"))]
        if self.native.is_some() {
            return qemu_only();
        }
        archive::export_archive(self, config, destination, options)
    }

    pub fn snapshot(self, name: &str, action: SnapshotAction) -> Result<(), Error> {
        platform::snapshot(&self, name, action, None)
    }

    /// Create an offline snapshot and save its description before the disk change is published.
    pub fn snapshot_with_description(self, name: &str, text: &str) -> Result<(), Error> {
        let text = tree::clean_description(text)?;
        platform::snapshot(&self, name, SnapshotAction::Create, (!text.is_empty()).then_some(text))
    }

    /// Save the powered-off disk as `name` and, in the same edit, delete the oldest automatic
    /// snapshots beyond `keep`. Returns the deleted names. Other snapshots are never deleted.
    #[cfg(qcow_store)]
    pub fn auto_snapshot(self, name: &str, keep: usize) -> Result<Vec<String>, Error> {
        platform::auto_snapshot(&self, name, keep)
    }

    /// Update only the snapshot record while the disk is exclusively leased.
    pub fn describe_snapshot(self, name: &str, text: &str) -> Result<(), Error> {
        tree::describe(&self.dir, &self.snapshots, name, text)
    }

    /// The renamed snapshot keeps its disk contents and moves to the end of the list.
    pub fn rename_snapshot(self, from: &str, to: &str) -> Result<(), Error> {
        platform::rename_snapshot(&self, from, to)
    }

    /// Refuse detaching and deleting a data disk while an existing snapshot still includes it.
    pub fn ensure_data_disk_removable(&self, disk: MachineId) -> Result<(), Error> {
        #[cfg(qcow_store)]
        if let Some(at) = self.data_disks.iter().position(|d| d.id == disk)
            && !self.data_snapshots[at].is_empty()
        {
            return Err(Error::Disk("Delete the snapshots that include this data disk before removing it.".into()));
        }
        let _ = disk;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ApplianceExport {
    Ova,
    LooseOvf,
}

#[derive(serde::Serialize)]
pub struct DiskExport {
    pub image: PathBuf,
    pub format: &'static str,
}

pub const MAX_SNAPSHOTS: usize = 128;

/// A data disk image sits beside the system disk, so the machine folder's lease and Trash cover it.
pub fn data_image(dir: &Path, disk: MachineId) -> PathBuf {
    dir.join(format!("data-{disk}.qcow2"))
}

/// A passphrase is one line, so the CLI's pipe and the desktop's field accept the same ones.
pub fn check_passphrase(passphrase: &str) -> Result<(), Error> {
    if passphrase.is_empty() || passphrase.len() > 512 || passphrase.chars().any(char::is_control) {
        return Err(Error::Disk("Use a passphrase of 1 to 512 bytes on one line, without control characters".into()));
    }
    Ok(())
}

pub fn validate_name(name: &str) -> Result<(), Error> {
    if name.len() > 64
        || !name.starts_with(|c: char| c.is_ascii_alphabetic())
        || name.ends_with(' ')
        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || b" ._-".contains(&c))
    {
        return Err(Error::Disk(
            "Use 1–64 ASCII letters, digits, dots, spaces, underscores or dashes. Start with a letter and end without a space.".into()
        ));
    }
    Ok(())
}

/// "Auto 2026-12-20 08.31.55": the only names automatic snapshots get, and the only ones pruning deletes.
pub fn is_automatic(name: &str) -> bool {
    name.len() == 24
        && name
            .bytes()
            .zip(*b"Auto 0000-00-00 00.00.00")
            .all(|(c, t)| if t == b'0' { c.is_ascii_digit() } else { c == t })
}

#[test]
fn a_passphrase_is_one_line_without_control_characters() {
    check_passphrase("correct horse battery staple").unwrap();
    for bad in ["", "two\nlines", "tab\there", &"x".repeat(513)] {
        assert!(check_passphrase(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn only_exact_timestamp_names_count_as_automatic() {
    assert!(is_automatic("Auto 2026-12-20 08.31.55"));
    validate_name("Auto 2026-12-20 08.31.55").unwrap();
    for name in
        ["Auto", "auto 2026-12-20 08.31.55", "Auto 2026-12-20 08.31.55 kept", "Auto 2026-12-20 08:31:55", "Before"]
    {
        assert!(!is_automatic(name), "{name}");
    }
}

#[derive(Debug)]
pub struct VirtualBoxMetadata {
    pub name: String,
    /// Only the Arm platform identifies a specific architecture; x86 bitness still needs a choice.
    pub architecture: Option<boxcraft_model::Architecture>,
    pub guest: Option<String>,
    pub cpus: u16,
    pub memory_mib: u32,
    pub firmware: boxcraft_model::Firmware,
}

pub struct RawAppliance {
    pub name: String,
    pub bytes: u64,
    /// What an OVF descriptor says about the machine. Empty for a disk or another product's settings file.
    pub declared: crate::appliance::Declared,
    #[cfg(qcow_store)]
    file: std::sync::Arc<std::fs::File>,
    #[cfg(qcow_store)]
    decoder: Option<Box<dyn std::io::Read + Send>>,
    #[cfg(qcow_store)]
    source_stamp: os::FileStamp,
    #[cfg(qcow_store)]
    source_checks: Vec<(std::sync::Arc<std::fs::File>, os::FileStamp)>,
    #[cfg(qcow_store)]
    snapshots: Option<SnapshotImport>,
}

impl RawAppliance {
    /// Explicit approval to start imported UEFI disk checkpoints with fresh QEMU variables.
    pub fn allow_fresh_snapshot_firmware(&mut self) {
        #[cfg(qcow_store)]
        if let Some(snapshots) = &mut self.snapshots {
            snapshots.fresh_firmware = true;
        }
    }

    pub fn snapshot_names(&self) -> Vec<String> {
        #[cfg(qcow_store)]
        if let Some(snapshots) = &self.snapshots {
            return snapshots.states.iter().map(|s| s.name.clone()).collect();
        }
        Vec::new()
    }

    pub fn snapshot_resources(&self) -> Vec<(String, u16, u32)> {
        #[cfg(qcow_store)]
        if let Some(snapshots) = &self.snapshots {
            return snapshots
                .states
                .iter()
                .filter_map(|s| s.resources.map(|(cpus, memory_mib)| (s.name.clone(), cpus, memory_mib)))
                .collect();
        }
        Vec::new()
    }
}

#[cfg(qcow_store)]
struct SnapshotImport {
    fresh_firmware: bool,
    states: Vec<SnapshotDisk>,
    current_parent: String,
}

#[cfg(qcow_store)]
struct SnapshotDisk {
    name: String,
    parent: Option<String>,
    raw: RawAppliance,
    resources: Option<(u16, u32)>,
}

#[cfg(target_os = "windows")]
pub use native::IMAGE as HYPERV_IMAGE;
/// Free bytes on the volume that holds `folder`, or `None` where this host cannot report them.
pub fn free_bytes(folder: &Path) -> Option<u64> {
    #[cfg(qcow_store)]
    return os::free_bytes(folder).ok();
    #[cfg(not(qcow_store))]
    {
        let _ = folder;
        None
    }
}

pub const DISPOSABLE_SYSTEM: &str = "disposable-system.qcow2";
pub const DISPOSABLE_VARS: &str = "disposable-vars.fd";
pub const DISPOSABLE_TPM: &str = "disposable-tpm";
pub const DISPOSABLE_STAGING: &str = "disposable-staging";

pub fn disposable_data_name(index: usize) -> String {
    format!("disposable-data-{index}.qcow2")
}

/// Whether a machine folder still holds a file of a disposable run (or cannot be inspected to confirm absence).
pub fn disposable_left(dir: &Path) -> bool {
    [DISPOSABLE_SYSTEM.to_owned(), DISPOSABLE_VARS.to_owned(), DISPOSABLE_TPM.to_owned(), DISPOSABLE_STAGING.to_owned()]
        .into_iter()
        .chain((0..3).map(disposable_data_name))
        .any(|name| match std::fs::symlink_metadata(dir.join(name)) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
        })
}

/// Private per-run disk and UEFI variable overlays for a disposable QEMU disk boot.
pub struct DisposableOverlays {
    pub image: PathBuf,
    pub data: Vec<PathBuf>,
    pub efi: Option<(PathBuf, PathBuf)>,
}

/// Import a verified `.boxcraft` portable native archive into a new powered-off machine folder.
#[cfg(qcow_store)]
pub fn import_archive(
    library_path: &Path,
    previous: &Library,
    archive_path: &Path,
    name_override: Option<String>,
) -> Result<(Library, MachineId, ArchiveSummary), Error> {
    archive::import_archive(library_path, previous, archive_path, name_override)
}

#[cfg(not(qcow_store))]
pub fn import_archive(
    _: &Path,
    _: &Library,
    _: &Path,
    _: Option<String>,
) -> Result<(Library, MachineId, ArchiveSummary), Error> {
    Err(Error::Disk("Importing a portable archive requires a QEMU host".into()))
}

#[cfg(qcow_store)]
fn check_export_pid(dir: &Path, what: &str) -> Result<(), Error> {
    // A crashed BoxCraft session leaves both runtime.json and a stale qemu.pid; the caller holds
    // this disk's exclusive lease and verifies via runtime.json that no QEMU process runs.
    // A stray qemu.pid without a regular runtime.json cannot be verified as stopped.
    let pid = match std::fs::symlink_metadata(dir.join("qemu.pid")) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if pid && !std::fs::symlink_metadata(dir.join("runtime.json")).is_ok_and(|meta| meta.is_file()) {
        return Err(Error::Disk(format!("Confirm the VM has shut down normally before exporting its {what}")));
    }
    Ok(())
}

/// Create the disk of the host's own engine: a raw image for Apple's framework, a VHDX for Hyper-V.
#[cfg(any(target_os = "windows", all(target_os = "macos", target_arch = "aarch64")))]
pub use native::allocate as allocate_native;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use native::apple_disk_busy;
#[cfg(target_os = "windows")]
pub use native::disk_busy;
#[cfg(qcow_store)]
pub use platform::free_space;
#[cfg(all(qcow_store, target_os = "linux"))]
pub use platform::{
    LinkedBase, LinkedHold, LinkedStart, hold_linked_for_edit, import_linked_disk, linked_disk, linked_source,
    linked_source_required, linked_start,
};
#[cfg(qcow_store)]
pub use platform::{
    add_data_disk, allocate_encrypted, clean_disposable, grow, is_encrypted, prepare_disposable, recrypt,
    set_secure_boot,
};
pub use platform::{
    allocate, apply_restored_hardware, copy_disk, copy_disk_with_mode, deletable_unlisted, delete_unlisted, directory,
    engine, finish_kept_restore, folder_disk, hold_for_removal, import_disk, kept_restored_hardware, lease,
    lease_for_restore, open_libvirt, open_raw_appliance, open_standalone_disk, open_virtualbox, open_vmware,
    pending_clone, purge_snapshot_meta,
};
#[cfg(not(qcow_store))]
pub use platform::{clean_disposable, prepare_disposable};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "storage/apple.rs"]
mod native;

#[cfg(target_os = "windows")]
#[path = "storage/windows.rs"]
mod native;

#[cfg(not(qcow_store))]
mod platform {
    use super::{DiskLease, Error, Library, Machine, MachineId, Path, PathBuf, SnapshotAction, validate_name};
    fn unsupported<T>() -> Result<T, Error> {
        Err(Error::Disk("Managed disks require a Linux x86-64 host".into()))
    }
    pub fn allocate(_: &Path, _: &Library, _: &Library, _: MachineId) -> Result<(), Error> {
        unsupported()
    }
    pub fn apply_restored_hardware(_: &Path, _: &mut Library, _: MachineId, _: Option<&str>) -> Result<bool, Error> {
        Ok(false)
    }
    pub fn purge_snapshot_meta(_: &Path, _: &str) -> Result<(), Error> {
        Ok(())
    }
    pub fn clean_disposable(_: &Path) -> Result<bool, Error> {
        Ok(false)
    }
    pub fn prepare_disposable(_: &DiskLease) -> Result<super::DisposableOverlays, Error> {
        unsupported()
    }
    pub fn copy_disk(_: &Path, _: &Library, _: &Library, _: MachineId, _: &DiskLease) -> Result<(), Error> {
        unsupported()
    }
    pub fn copy_disk_with_mode(
        _: &Path,
        _: &Library,
        _: &Library,
        _: MachineId,
        _: &DiskLease,
        _: super::CloneMode,
    ) -> Result<(), Error> {
        unsupported()
    }
    pub fn open_virtualbox(_: &Path) -> Result<(Vec<super::RawAppliance>, super::VirtualBoxMetadata), Error> {
        unsupported()
    }
    pub fn open_vmware(_: &Path) -> Result<(super::RawAppliance, super::VirtualBoxMetadata), Error> {
        unsupported()
    }
    pub fn open_libvirt(_: &Path) -> Result<(Vec<super::RawAppliance>, super::VirtualBoxMetadata), Error> {
        unsupported()
    }
    pub fn open_standalone_disk(_: &Path) -> Result<super::RawAppliance, Error> {
        unsupported()
    }
    pub fn open_raw_appliance(_: &Path) -> Result<super::RawAppliance, Error> {
        unsupported()
    }
    pub fn import_disk(
        _: &Path,
        _: &Library,
        _: &Library,
        _: MachineId,
        _: super::RawAppliance,
        _: Vec<super::RawAppliance>,
    ) -> Result<(), Error> {
        unsupported()
    }
    pub fn directory(path: &Path, id: MachineId) -> Result<PathBuf, Error> {
        let mut root = std::path::absolute(path)?.into_os_string();
        root.push(".machines");
        let dir = PathBuf::from(root).join(id.to_string());
        for part in [dir.parent().expect("parent"), &dir] {
            match std::fs::symlink_metadata(part) {
                #[cfg(unix)]
                Ok(md)
                    if md.is_dir()
                        && std::os::unix::fs::MetadataExt::uid(&md) == rustix::process::geteuid().as_raw()
                        && std::os::unix::fs::MetadataExt::mode(&md) & 0o077 == 0 => {}
                #[cfg(not(unix))]
                Ok(md) if md.is_dir() => {}
                Ok(_) => {
                    return Err(Error::Disk(format!(
                        "Expected a private directory owned by you at {}",
                        part.display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(dir)
    }
    pub fn engine(_: &Path, _: MachineId) -> Result<Option<super::Engine>, Error> {
        Ok(None)
    }
    pub fn folder_disk(_: &Path, _: MachineId) -> Result<(super::Disk, boxcraft_model::SecureBoot), Error> {
        unsupported()
    }
    pub fn lease(_: &Path, _: &Machine) -> Result<DiskLease, Error> {
        unsupported()
    }
    pub fn kept_restored_hardware(
        _: &Path,
        _: MachineId,
    ) -> Result<Option<(String, boxcraft_model::SnapshotHardware)>, Error> {
        Ok(None)
    }
    pub fn lease_for_restore(_: &Path, _: &Machine) -> Result<DiskLease, Error> {
        unsupported()
    }
    pub fn finish_kept_restore(_: &Path, _: &Machine) -> Result<(), Error> {
        Ok(())
    }
    pub fn pending_clone(_: &Path, _: MachineId) -> Result<(Machine, DiskLease), Error> {
        unsupported()
    }
    pub fn engine_in(_: &Path) -> Option<super::Engine> {
        None
    }
    pub fn delete_unlisted(_: &Path, _: &Library, _: MachineId) -> Result<super::DeletedFolder, Error> {
        unsupported()
    }
    pub fn deletable_unlisted(_: &Path, _: MachineId) -> Result<(), Error> {
        unsupported()
    }
    pub fn hold_for_removal(_: &Path, _: MachineId) -> Result<super::RemovalHold, Error> {
        unsupported()
    }
    impl super::RemovalHold {
        pub fn deletable(&self) -> Result<(), Error> {
            unsupported()
        }
        pub fn retire_pending(&self) -> Result<(), Error> {
            unsupported()
        }
    }
    impl DiskLease {
        pub fn registered(&self) -> Result<(), Error> {
            unsupported()
        }
    }
    pub(super) fn snapshot(_: &DiskLease, name: &str, _: SnapshotAction, _: Option<&str>) -> Result<(), Error> {
        validate_name(name)?;
        unsupported()
    }
    pub(super) fn rename_snapshot(_: &DiskLease, _: &str, to: &str) -> Result<(), Error> {
        validate_name(to)?;
        unsupported()
    }
}

#[cfg(qcow_store)]
mod platform {
    use super::RawAppliance;
    use super::os::{self, FileStamp};
    use super::tree::{self, Change, OnDisk};
    use super::{
        Disk, DiskLease, Engine, Error, Library, MAX_SNAPSHOTS, Machine, MachineId, Path, PathBuf, SnapshotAction,
        validate_name,
    };
    use crate::appliance::raw;
    use boxcraft_model::{Firmware, SecureBoot, firmware};
    use serde::{Deserialize, Serialize};
    use std::fs::{self, File};
    use std::io::{Read, Seek, SeekFrom as IoSeekFrom, Write};
    use std::process::{Command, Stdio};

    const GIB: u64 = 1024 * 1024 * 1024;
    pub(super) const IMAGE: &str = "disk.qcow2";
    // A plain QEMU tool must fail if given the overlay without BoxCraft's explicit block graph.
    #[cfg(target_os = "linux")]
    const LINKED_MARKER: &str = "boxcraft-linked-base.invalid";
    #[cfg(target_os = "linux")]
    const LINKED_OPERATION: &str = "This machine uses an external disk read-only. Copy the original into a regular BoxCraft machine to use disk editing, snapshots or export.";
    const MAX_SPEC_BYTES: usize = 4096;
    pub(super) const SPEC: &str = "spec.json";
    pub(super) const PENDING_CLONE: &str = "clone.pending.json";
    // A pending clone holds a complete machine, including up to 2,000 Unicode notes characters.
    pub(super) const MAX_PENDING_CLONE_BYTES: u64 = 64 * 1024;
    pub(super) const VARS: &str = "vars.fd";
    /// The variables file a Secure Boot change replaced, named for the setting it belongs to.
    /// One at most is kept, until the next successful start.
    const KEPT_VARS: [(SecureBoot, &str); 3] = [
        (SecureBoot::Off, "vars.fd.before-secure-boot"),
        (SecureBoot::Capable, "vars.fd.without-keys"),
        (SecureBoot::Enforcing, "vars.fd.with-keys"),
    ];
    use super::SNAPSHOT_VARS;
    use super::tx;
    /// The variables a restore from an older BoxCraft build is putting back, and the stamp of the
    /// image that restore replaces. Kept so a directory interrupted before `snapshot-tx.json`
    /// existed still recovers cleanly.
    const RESTORING_VARS: &str = "vars.fd.restoring";
    const RESTORE_JOURNAL: &str = "restore.json";

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Spec {
        pub version: u32,
        pub machine: MachineId,
        pub disk: Disk,
        pub code: Option<String>,
        // Left out while off, so a disk without Secure Boot keeps the spec it always had and a
        // build that predates the setting refuses a disk it could not start correctly.
        #[serde(default, skip_serializing_if = "SecureBoot::is_off")]
        pub secure_boot: SecureBoot,
        #[cfg(target_os = "linux")]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub(super) linked: Option<LinkedSource>,
    }

    #[cfg(target_os = "linux")]
    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct LinkedSource {
        path: PathBuf,
        stamp: FileStamp,
    }

    /// A local raw disk opened read-only; retain its open file until QEMU has opened its own handle.
    #[cfg(target_os = "linux")]
    pub struct LinkedBase {
        reference: LinkedSource,
        file: std::sync::Arc<File>,
    }

    #[cfg(target_os = "linux")]
    impl LinkedBase {
        pub fn open(path: &Path) -> Result<Self, Error> {
            let file = source_file(path)?;
            let canonical = path.canonicalize()?;
            if canonical.components().any(|part| part.as_os_str().as_encoded_bytes().ends_with(b".machines")) {
                return Err(Error::Disk("Choose a disk outside all BoxCraft machine folders".into()));
            }
            let original = read_standalone(&canonical, file)?;
            if original.decoder.is_some() {
                return Err(Error::Disk("Only a standalone .img or .raw disk can be linked".into()));
            }
            let reference = LinkedSource { path: canonical, stamp: original.source_stamp };
            let base = Self { reference, file: original.file };
            base.recheck()?;
            Ok(base)
        }

        fn recheck(&self) -> Result<(), Error> {
            let stamp_now = stamp(&self.file)?;
            if stamp_now != self.reference.stamp || stamp_now != stamp(&source_file(&self.reference.path)?)? {
                return Err(Error::Disk(
                    "The linked disk was edited or replaced. Use the original, unchanged disk.".into(),
                ));
            }
            Ok(())
        }

        pub fn bytes(&self) -> u64 {
            self.reference.stamp.length
        }

        /// Canonical path of the original raw disk on this host.
        pub fn path(&self) -> &Path {
            &self.reference.path
        }

        /// Clone the already-checked read-only handle so QEMU inherits it on stdin (`/proc/self/fd/0`)
        /// without a second path lookup or cross-process `/proc/<parent>/fd` access blocked by Landlock/Yama.
        pub fn open_handle(&self) -> Result<File, Error> {
            Ok(self.file.try_clone()?)
        }
    }

    #[cfg(target_os = "linux")]
    pub struct LinkedStart {
        pub dir: PathBuf,
        pub image: PathBuf,
        pub base: LinkedBase,
        _lock: crate::Locked,
    }

    /// Exclusive hold on a linked machine's `spec.json` while saving non-disk settings edits.
    #[cfg(target_os = "linux")]
    pub struct LinkedHold {
        _lock: crate::Locked,
    }

    #[cfg(target_os = "linux")]
    fn read_spec(file: &File, id: MachineId) -> Result<Spec, Error> {
        let spec: Spec = serde_json::from_reader(file.take((MAX_SPEC_BYTES + 1) as u64))?;
        if file.metadata()?.len() > MAX_SPEC_BYTES as u64 || spec.version != 1 || spec.machine != id {
            return Err(Error::Disk("Disk identity does not match its folder".into()));
        }
        Ok(spec)
    }

    #[cfg(target_os = "linux")]
    pub fn linked_disk(path: &Path, id: MachineId) -> Result<bool, Error> {
        let spec = private_file(&directory(path, id)?.join(SPEC))?;
        Ok(read_spec(&spec, id)?.linked.is_some())
    }

    /// Canonical source path recorded for a linked disk folder, or `None` for non-linked or non-QEMU folders.
    #[cfg(target_os = "linux")]
    pub fn linked_source(path: &Path, id: MachineId) -> Result<Option<PathBuf>, Error> {
        let spec = match private_file(&directory(path, id)?.join(SPEC)) {
            Err(Error::File(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            file => file?,
        };
        Ok(read_spec(&spec, id)?.linked.map(|source| source.path))
    }

    /// Canonical source path for a registered Linux x86-64 disk machine, failing if `spec.json` is missing.
    #[cfg(target_os = "linux")]
    pub fn linked_source_required(path: &Path, id: MachineId) -> Result<Option<PathBuf>, Error> {
        let spec = private_file(&directory(path, id)?.join(SPEC))?;
        Ok(read_spec(&spec, id)?.linked.map(|source| source.path))
    }

    #[cfg(target_os = "linux")]
    fn validate_linked_spec(spec: &Spec, machine: &Machine) -> Result<LinkedSource, Error> {
        let reference = spec.linked.clone().ok_or_else(|| Error::Disk("No linked disk is attached".into()))?;
        machine.validate_disk()?;
        if Some(&spec.disk) != machine.disk.as_ref()
            || spec.disk.firmware != Firmware::Bios
            || !spec.secure_boot.is_off()
            || !machine.config.secure_boot.is_off()
            || !machine.data_disks.is_empty()
            || spec.code.is_some()
        {
            return Err(Error::Disk("Linked disk identity or hardware settings do not match".into()));
        }
        Ok(reference)
    }

    /// Acquire the exclusive lock on a linked machine's `spec.json` for non-disk settings edits
    /// (such as network, CPU, memory, serial, shares, or port forwards).
    #[cfg(target_os = "linux")]
    pub fn hold_linked_for_edit(path: &Path, machine: &Machine) -> Result<LinkedHold, Error> {
        let dir = directory(path, machine.id)?;
        let lock = crate::Locked::try_new(private_file(&dir.join(SPEC))?).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                Error::Disk("This disk is already in use".into())
            } else {
                Error::File(e)
            }
        })?;
        let spec = read_spec(lock.file(), machine.id)?;
        validate_linked_spec(&spec, machine)?;
        Ok(LinkedHold { _lock: lock })
    }

    #[cfg(target_os = "linux")]
    pub fn linked_start(path: &Path, machine: &Machine) -> Result<LinkedStart, Error> {
        let dir = directory(path, machine.id)?;
        let lock = crate::Locked::try_new(private_file(&dir.join(SPEC))?).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                Error::Disk("This disk is already in use".into())
            } else {
                Error::File(e)
            }
        })?;
        let spec = read_spec(lock.file(), machine.id)?;
        let reference = validate_linked_spec(&spec, machine)?;
        let file = std::sync::Arc::new(source_file(&reference.path)?);
        let base = LinkedBase { reference, file };
        base.recheck()?;
        let image = dir.join(IMAGE);
        check_linked_overlay(&image, &spec.disk)?;
        Ok(LinkedStart { dir, image, base, _lock: lock })
    }

    #[cfg(target_os = "linux")]
    fn check_linked_overlay(image: &Path, disk: &Disk) -> Result<(), Error> {
        let mut file = private_file(image)?;
        let mut header = [0; 104];
        file.read_exact(&mut header)?;
        let offset = u64::from_be_bytes(header[8..16].try_into().expect("backing offset"));
        let len = u32::from_be_bytes(header[16..20].try_into().expect("backing length")) as usize;
        if &header[..8] != b"QFI\xfb\x00\x00\x00\x03"
            || !(104..=65536).contains(&offset)
            || len != LINKED_MARKER.len()
            || header[24..32] != (u64::from(disk.gib) * GIB).to_be_bytes()
            || header[32..36] != [0; 4]
            || header[60..72] != [0; 12]
            || header[72..80] != [0; 8]
        {
            return Err(Error::Disk("Unexpected linked disk overlay header".into()));
        }
        file.seek(IoSeekFrom::Start(offset))?;
        let mut marker = vec![0; LINKED_MARKER.len()];
        file.read_exact(&mut marker)?;
        if marker != LINKED_MARKER.as_bytes() {
            return Err(Error::Disk("Unexpected linked disk backing reference".into()));
        }
        Ok(())
    }

    pub fn directory(path: &Path, id: MachineId) -> Result<PathBuf, Error> {
        let mut root = std::path::absolute(path)?.into_os_string();
        root.push(".machines");
        let dir = PathBuf::from(root).join(id.to_string());
        for part in [dir.parent().expect("parent"), &dir] {
            match fs::symlink_metadata(part) {
                Ok(md) if md.is_dir() && os::private(&md) => {}
                Ok(_) => {
                    return Err(Error::Disk(format!(
                        "Expected a private directory owned by you at {}",
                        part.display()
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(dir)
    }

    /// Which engine the disk in this machine's folder belongs to, or None without a disk there. Each
    /// engine keeps its own identity file beside its image. Nothing is opened, so a running guest answers too.
    pub fn engine(path: &Path, id: MachineId) -> Result<Option<Engine>, Error> {
        Ok(engine_in(&directory(path, id)?))
    }

    /// The engine of the disk in this folder, by its identity file. Nothing is opened.
    pub fn engine_in(dir: &Path) -> Option<Engine> {
        #[cfg(not(target_os = "linux"))]
        if super::native::owns(dir) {
            return Some(super::native::ENGINE);
        }
        dir.join(SPEC).symlink_metadata().is_ok().then_some(Engine::Qemu)
    }

    /// The disk this machine's folder holds, as its identity file describes it, and its Secure Boot
    /// setting. Read only and without a lock: a definition made from it is checked again by `lease`.
    pub fn folder_disk(path: &Path, id: MachineId) -> Result<(Disk, SecureBoot), Error> {
        let dir = directory(path, id)?;
        #[cfg(not(target_os = "linux"))]
        if super::native::owns(&dir) {
            return Ok((super::native::folder_disk(&dir, id)?, SecureBoot::Off));
        }
        let file = match private_file(&dir.join(SPEC)) {
            Err(Error::File(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::Disk(format!("The folder {} holds no BoxCraft disk identity.", dir.display())));
            }
            file => file?,
        };
        if file.metadata()?.len() > 4096 {
            return Err(Error::Disk("Oversized disk metadata".into()));
        }
        let spec: Spec = serde_json::from_reader(file)?;
        if spec.version != 1 || spec.machine != id {
            return Err(Error::Disk("Disk identity does not match its folder".into()));
        }
        Ok((spec.disk, spec.secure_boot))
    }

    pub(super) fn private_file(path: &Path) -> Result<File, Error> {
        let md = fs::symlink_metadata(path)?;
        if !md.is_file() || !os::unlinked(&md) || !os::owned(&md) {
            return Err(Error::Disk(format!("Expected a private regular file at {}", path.display())));
        }
        Ok(File::open(path)?)
    }

    // Internal snapshots replace the image inode. The lease is on spec.json,
    // which stays in place across the rename. Reject an intervening image edit.
    fn stamp(file: &File) -> Result<FileStamp, Error> {
        Ok(os::stamp(file)?)
    }

    pub(super) fn recheck(lease: &DiskLease) -> Result<(), Error> {
        if lease.spec_stamp != stamp(&private_file(&lease.dir.join(SPEC))?)?
            || lease.image != lease.dir.join(IMAGE)
            || inspect(&lease.image, &lease.disk)? != lease.snapshots
            || stamp(&private_file(&lease.image)?)? != lease.stamp
        {
            return Err(Error::Disk("Disk changed during the operation. Reload and retry.".into()));
        }
        for (((extra, path), expected_stamp), expected_snapshots) in
            lease.data_disks.iter().zip(&lease.data).zip(&lease.data_stamps).zip(&lease.data_snapshots)
        {
            let identity = Disk { id: extra.id, gib: extra.gib, ..lease.disk.clone() };
            if path != &super::data_image(&lease.dir, extra.id)
                || stamp(&private_file(path)?)? != *expected_stamp
                || inspect(path, &identity)? != *expected_snapshots
            {
                return Err(Error::Disk("Data disk changed during the operation. Reload and retry.".into()));
            }
        }
        Ok(())
    }

    pub(super) fn command(args: &[&str], image: &Path) -> Result<Vec<u8>, Error> {
        run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg).args(args).arg(image))
    }

    /// Snapshot did not accept `-f` before QEMU 10.1. Keep the format explicit on older tools too.
    pub(super) fn snapshot_command(flag: &str, name: &str, image: &Path) -> Result<Vec<u8>, Error> {
        use std::ffi::OsString;
        // The image-opts parser treats doubled commas as a literal comma. Preserve the path's native
        // encoding, including Unix filenames that are not UTF-8.
        #[cfg(unix)]
        let filename = {
            use std::os::unix::ffi::{OsStrExt, OsStringExt};
            let bytes = image.as_os_str().as_bytes();
            let mut escaped = Vec::with_capacity(bytes.len());
            for &byte in bytes {
                escaped.push(byte);
                if byte == b',' {
                    escaped.push(byte);
                }
            }
            OsString::from_vec(escaped)
        };
        #[cfg(windows)]
        let filename = {
            use std::os::windows::ffi::{OsStrExt, OsStringExt};
            let mut escaped = Vec::new();
            for unit in image.as_os_str().encode_wide() {
                escaped.push(unit);
                if unit == u16::from(b',') {
                    escaped.push(unit);
                }
            }
            OsString::from_wide(&escaped)
        };
        let mut options = OsString::from("driver=qcow2,file.driver=file,file.filename=");
        options.push(filename);
        run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
            .args(["snapshot", "--image-opts", flag, name])
            .arg(options))
    }

    pub(super) fn run(cmd: &mut Command) -> Result<Vec<u8>, Error> {
        feed(cmd, None)
    }

    const IN_USE: &str =
        "This disk is in use, most likely by its running guest. Power the guest off first, then try again.";

    /// Run qemu-img with a passphrase on its standard input, read there by a secret object
    /// (`file=/dev/stdin`). It is never an argument, an environment variable or a file.
    fn feed(cmd: &mut Command, key: Option<&str>) -> Result<Vec<u8>, Error> {
        let mut child = cmd
            .stdin(if key.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Disk(format!("Cannot start qemu-img ({e})")))?;
        if let (Some(mut pipe), Some(key)) = (child.stdin.take(), key) {
            // A qemu-img that failed early has closed the pipe. Its exit status reports that.
            let _ = pipe.write_all(key.as_bytes());
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            let detail = String::from_utf8_lossy(&out.stderr);
            if detail.contains("Invalid password") {
                return Err(Error::Disk("Wrong passphrase. Nothing was changed.".into()));
            }
            // QEMU locks an image it has open. Its own wording does not say what to do.
            if detail.contains("Failed to get") && detail.contains("lock") {
                return Err(Error::Disk(IN_USE.into()));
            }
            if detail.contains("unrecognized option") || detail.contains("unknown option") {
                return Err(Error::Disk(format!(
                    "The installed qemu-img does not support an option BoxCraft requested. {}",
                    detail.trim().chars().take(400).collect::<String>()
                )));
            }
            return Err(Error::Disk(format!(
                "Disk busy or unavailable. {}",
                detail.trim().chars().take(400).collect::<String>()
            )));
        }
        Ok(out.stdout)
    }

    /// The QCOW2 header names the encryption method, so this needs no passphrase.
    fn encrypted(image: &Path) -> Result<bool, Error> {
        let mut header = [0; 36];
        private_file(image)?.read_exact(&mut header)?;
        match header[32..36] {
            [0, 0, 0, 0] => Ok(false),
            [0, 0, 0, 2] => Ok(true),
            _ => Err(Error::Disk("Unsupported disk encryption method".into())),
        }
    }

    pub fn is_encrypted(path: &Path, id: MachineId) -> Result<bool, Error> {
        encrypted(&directory(path, id)?.join(IMAGE))
    }

    /// An image name that opens an encrypted image with the secret object `secret`.
    #[cfg(target_os = "linux")]
    fn keyed(image: &Path, secret: &str) -> Result<String, Error> {
        let filename = image.to_str().ok_or_else(|| Error::Disk("Use UTF-8 disk paths".into()))?;
        Ok(format!(
            "json:{}",
            serde_json::json!({"driver":"qcow2","file":{"driver":"file","filename":filename},"encrypt.key-secret":secret})
        ))
    }

    /// Encrypt (`new` only), decrypt (`old` only) or change the passphrase of a powered-off
    /// system disk. The work happens on a private file beside the image, which is compared with
    /// the original sector for sector and checked before a rename replaces it. spec.json and the
    /// inventory do not change. The replaced file's blocks are freed, not overwritten.
    #[cfg(not(target_os = "linux"))]
    pub fn recrypt(_: &Path, _: &Machine, _: Option<&str>, _: Option<&str>) -> Result<(), Error> {
        Err(Error::Disk(ENCRYPTION_HOST.into()))
    }

    // A second secret travels through /dev/shm and /proc, which only Linux has.
    #[cfg(not(target_os = "linux"))]
    const ENCRYPTION_HOST: &str = "Disk encryption requires a Linux x86-64 host";

    #[cfg(target_os = "linux")]
    pub fn recrypt(path: &Path, machine: &Machine, old: Option<&str>, new: Option<&str>) -> Result<(), Error> {
        new.map_or(Ok(()), super::check_passphrase)?;
        let lease = lease_or_grow(path, machine, None)?;
        if lease.encrypted != old.is_some() || (old.is_none() && new.is_none()) {
            return Err(Error::Disk(
                if lease.encrypted {
                    "This disk is encrypted. Supply its passphrase."
                } else {
                    "This disk is not encrypted."
                }
                .into(),
            ));
        }
        if !lease.snapshots.is_empty() || !lease.data.is_empty() {
            return Err(Error::Disk(
                "Disk encryption covers one system disk without snapshots. Delete this disk's snapshots and remove its data disks first.".into(),
            ));
        }
        // The current passphrase travels on standard input. Only a change needs a second secret.
        // It is held in an unnamed, already deleted file in memory-backed /dev/shm that qemu-img
        // reads through this process's descriptor, so nothing is left behind if either is killed.
        let second = match (old, new) {
            (Some(_), Some(new)) => {
                let mut file = tempfile::tempfile_in("/dev/shm")?;
                file.write_all(new.as_bytes())?;
                Some(file)
            }
            _ => None,
        };
        let tool = |action: &str| {
            let mut cmd = boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg);
            cmd.arg(action)
                .arg("--object")
                .arg(format!("secret,id={},file=/dev/stdin", if old.is_some() { "old" } else { "new" }));
            if let Some(file) = &second {
                cmd.arg("--object").arg(format!(
                    "secret,id=new,file=/proc/{}/fd/{}",
                    std::process::id(),
                    std::os::fd::AsRawFd::as_raw_fd(file)
                ));
            }
            cmd
        };
        let plain =
            |image: &Path| image.to_str().map(str::to_owned).ok_or_else(|| Error::Disk("Use UTF-8 disk paths".into()));
        let source = if old.is_some() { keyed(&lease.image, "old")? } else { plain(&lease.image)? };
        let stage = if second.is_some() {
            // Same data and master key: add a keyslot for the new passphrase, then erase the old one.
            let stage = stage_snapshot(&lease)?;
            for (options, secret) in [
                ("encrypt.state=active,encrypt.new-secret=new", "old"),
                ("encrypt.state=inactive,encrypt.old-secret=old", "new"),
            ] {
                feed(tool("amend").args(["-f", "qcow2", "-o", options]).arg(keyed(&stage, secret)?), old)?;
            }
            stage
        } else {
            free_space(&lease.dir, fs::metadata(&lease.image)?.len().saturating_add(GIB))?;
            let (stage, file) = os::StagedFile::create(&lease.dir, tx::TX_ENCRYPT)?;
            drop(file);
            let mut cmd = tool("convert");
            cmd.args(["-f", "qcow2", "-O", "qcow2"]);
            if new.is_some() {
                cmd.args(["-o", "encrypt.format=luks,encrypt.key-secret=new"]);
            }
            feed(cmd.arg(&source).arg(stage.path()), old.or(new))?;
            stage
        };
        os::flush(&stage)?;
        let staged = if new.is_some() { keyed(&stage, "new")? } else { plain(&stage)? };
        // Guest-visible sectors must be identical, read back with the passphrase that will be needed.
        feed(tool("compare").args(["-q", "-f", "qcow2", "-F", "qcow2", &source, &staged]), old.or(new))?;
        feed(tool("check").args(["-q", "-f", "qcow2", &staged]), old.or(new))?;
        if encrypted(&stage)? != new.is_some() || !inspect(&stage, &lease.disk)?.is_empty() {
            return Err(Error::Disk("Unexpected result. Original disk preserved.".into()));
        }
        recheck(&lease)?;
        stage.replace(&lease.image)?;
        os::sync_dir(&lease.dir)?;
        Ok(())
    }

    fn inspect(image: &Path, disk: &Disk) -> Result<Vec<String>, Error> {
        Ok(inspect_details(image, disk)?.into_iter().map(|snapshot| snapshot.name).collect())
    }

    pub(super) fn inspect_details(image: &Path, disk: &Disk) -> Result<Vec<OnDisk>, Error> {
        // Reject non-standalone images before asking a provider to parse or follow references.
        let mut header = [0; 104];
        private_file(image)?.read_exact(&mut header)?;
        let count = u32::from_be_bytes(header[60..64].try_into().expect("snapshot count"));
        if count as usize > MAX_SNAPSHOTS
            || &header[..8] != b"QFI\xfb\x00\x00\x00\x03"
            || header[8..20] != [0; 12]
            || header[72..80] != [0; 8]
        {
            return Err(Error::Disk(
                "Expected a clean standalone QCOW2 v3 image without backing or external data files".into(),
            ));
        }
        // Never pass -U. The provider must reject an active writer even if BoxCraft exited.
        let output = command(&["info", "--output=json", "-f", "qcow2"], image)?;
        let data: serde_json::Value = serde_json::from_slice(&output)?;
        if data["virtual-size"].as_u64() != Some(u64::from(disk.gib) * GIB)
            || data.get("backing-filename").is_some()
            || data["format-specific"]["data"]["corrupt"] == true
        {
            return Err(Error::Disk("Unexpected virtual disk size, backing file or corruption flag".into()));
        }
        let mut snapshots: Vec<OnDisk> = Vec::new();
        for row in data["snapshots"].as_array().into_iter().flatten() {
            let name = row["name"].as_str().unwrap_or_default();
            validate_name(name)?;
            // A snapshot of a running guest also holds memory, which offline tools leave alone.
            let Some(memory) = row["vm-state-size"].as_u64() else {
                return Err(Error::Disk("Unexpected snapshot metadata".into()));
            };
            if snapshots.len() >= MAX_SNAPSHOTS || snapshots.iter().any(|s| s.name == name) {
                return Err(Error::Disk("Unexpected snapshot metadata".into()));
            }
            snapshots.push(OnDisk { name: name.to_owned(), taken: row["date-sec"].as_u64(), memory: memory > 0 });
        }
        if snapshots.len() != count as usize {
            return Err(Error::Disk("Unexpected snapshot count".into()));
        }
        Ok(snapshots)
    }

    pub fn free_space(root: &Path, required: u64) -> Result<(), Error> {
        if os::free_bytes(root)? < required {
            return Err(Error::Disk(format!(
                "Free at least {} MiB on the library filesystem before this operation",
                required.div_ceil(1024 * 1024)
            )));
        }
        Ok(())
    }

    fn source_file(path: &Path) -> Result<File, Error> {
        let file = os::open_source(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || !os::unlinked(&meta) {
            return Err(Error::Appliance("Choose a regular appliance file without links"));
        }
        Ok(file)
    }

    fn reject_structured_media(file: &mut File) -> Result<(), Error> {
        let mut magic = [0; 4];
        file.read_exact(&mut magic)?;
        file.seek(IoSeekFrom::Current(-4))?;
        if &magic == b"QFI\xfb" || &magic == b"KDMV" {
            return Err(Error::Appliance("The source is declared raw, but the disk appears to be a container"));
        }
        Ok(())
    }

    pub fn open_virtualbox(path: &Path) -> Result<(Vec<RawAppliance>, super::VirtualBoxMetadata), Error> {
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("vbox")) {
            return Err(Error::Appliance("Choose a local .vbox settings file"));
        }
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let dir = os::Folder::open(parent)?;
        let read_owned = |name: &std::ffi::OsStr| -> Result<File, Error> {
            let file = dir.file(name)?;
            let meta = file.metadata()?;
            if !meta.is_file() || !os::unlinked(&meta) || !os::owned(&meta) {
                return Err(Error::Appliance("Choose a regular VirtualBox file you own, without links"));
            }
            Ok(file)
        };
        let name = path.file_name().ok_or(Error::Appliance("Choose a local .vbox settings file"))?;
        let mut descriptor = read_owned(name)?;
        let source = stamp(&descriptor)?;
        let vm = crate::appliance::vbox::read(&mut descriptor)?;
        if source != stamp(&descriptor)? {
            return Err(Error::Appliance("VirtualBox settings changed during import"));
        }
        if let Some(plan) = vm.snapshots {
            let snapshot_dir = plan
                .media
                .iter()
                .any(|m| m.file.starts_with("Snapshots/"))
                .then(|| dir.subdir("Snapshots".as_ref()))
                .transpose()?;
            let open = |file: &str| -> Result<File, Error> {
                if let Some(name) = file.strip_prefix("Snapshots/") {
                    let f = snapshot_dir
                        .as_ref()
                        .ok_or(Error::Appliance("Missing Snapshots directory"))?
                        .file(name.as_ref())?;
                    let meta = f.metadata()?;
                    if !meta.is_file() || !os::unlinked(&meta) || !os::owned(&meta) {
                        return Err(Error::Appliance(
                            "Choose a regular VirtualBox snapshot file you own, without links",
                        ));
                    }
                    Ok(f)
                } else {
                    read_owned(file.as_ref())
                }
            };
            // Open each source once and share its Arc<File> and parsed VDI layer across every
            // checkpoint chain, keeping open descriptors linear in the number of unique media.
            let descriptor = std::sync::Arc::new(descriptor);
            let mut opened: std::collections::HashMap<MachineId, (std::sync::Arc<File>, os::FileStamp)> =
                std::collections::HashMap::new();
            for medium in &plan.media {
                let file = std::sync::Arc::new(open(&medium.file)?);
                let before = stamp(&file)?;
                if opened.values().any(|(_, existing)| before.same_file(existing)) {
                    return Err(Error::Appliance(
                        "Multiple VirtualBox snapshot entries reference the same source file",
                    ));
                }
                opened.insert(medium.id, (file, before));
            }
            let mut layers: std::collections::HashMap<MachineId, SharedSnapshotLayer> =
                std::collections::HashMap::new();
            let mut remaining_map_bytes = 64 * 1024 * 1024usize;
            let mut disks = Vec::with_capacity(plan.current.len());
            for (slot_idx, current_id) in plan.current.iter().copied().enumerate() {
                let mut slot_checks: std::collections::HashSet<MachineId> = std::collections::HashSet::new();
                let mut current = read_snapshot_chain(
                    &plan.media,
                    current_id,
                    &opened,
                    &mut layers,
                    &mut remaining_map_bytes,
                    &mut slot_checks,
                )?;
                let mut states = Vec::with_capacity(plan.snapshots.len());
                for state in &plan.snapshots {
                    let raw = read_snapshot_chain(
                        &plan.media,
                        state.media[slot_idx],
                        &opened,
                        &mut layers,
                        &mut remaining_map_bytes,
                        &mut slot_checks,
                    )?;
                    if raw.bytes != current.bytes {
                        return Err(Error::Appliance("Snapshot disk geometries differ"));
                    }
                    states.push(super::SnapshotDisk {
                        name: state.name.clone(),
                        parent: state.parent.clone(),
                        raw,
                        resources: (slot_idx == 0).then_some((state.cpus, state.memory_mib)),
                    });
                }
                for id in slot_checks {
                    if let Some((file, before)) = opened.get(&id) {
                        current.source_checks.push((std::sync::Arc::clone(file), before.clone()));
                    }
                }
                current.source_checks.push((std::sync::Arc::clone(&descriptor), source.clone()));
                current.snapshots = Some(super::SnapshotImport {
                    fresh_firmware: false,
                    states,
                    current_parent: plan.current_parent.clone(),
                });
                if !source_is_unchanged(&current)? {
                    return Err(Error::Appliance("VirtualBox disk chain changed during import"));
                }
                disks.push(current);
            }
            return Ok((disks, vm.settings));
        }
        // The parser permits only a plain basename; lookup stays on the same directory handle.
        let disks = vm
            .files
            .iter()
            .map(|file| {
                let medium = read_owned(file.as_ref())?;
                read_standalone(Path::new(file), medium)
            })
            .collect::<Result<Vec<_>, Error>>()?;
        for (index, disk) in disks.iter().enumerate() {
            if disks[..index].iter().any(|other| disk.source_stamp.same_file(&other.source_stamp)) {
                return Err(Error::Appliance("Multiple VirtualBox disk slots reference the same source file"));
            }
        }
        Ok((disks, vm.settings))
    }

    /// The VMware counterpart of `open_virtualbox`, with the same file rules.
    pub fn open_vmware(path: &Path) -> Result<(RawAppliance, super::VirtualBoxMetadata), Error> {
        const CHOOSE: Error = Error::Appliance("Choose a local .vmx settings file");
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("vmx")) {
            return Err(CHOOSE);
        }
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let dir = os::Folder::open(parent)?;
        let read_owned = |name: &std::ffi::OsStr| -> Result<File, Error> {
            // VMware keeps a NAME.lck entry beside a file it has open.
            let mut lock = name.to_owned();
            lock.push(".lck");
            if dir.has(&lock) {
                return Err(Error::Appliance(
                    "VMware has this machine open (a .lck entry is beside it). Shut it down and close it in VMware first",
                ));
            }
            let file = dir.file(name)?;
            let meta = file.metadata()?;
            if !meta.is_file() || !os::unlinked(&meta) || !os::owned(&meta) {
                return Err(Error::Appliance("Choose a regular VMware file you own, without links"));
            }
            Ok(file)
        };
        let mut descriptor = read_owned(path.file_name().ok_or(CHOOSE)?)?;
        let source = stamp(&descriptor)?;
        let vm = crate::appliance::vmx::read(&mut descriptor)?;
        if source != stamp(&descriptor)? {
            return Err(Error::Appliance("VMware settings changed during import"));
        }
        // The parser permits only a plain basename; lookup stays on the same directory handle.
        let mut medium = read_owned(vm.file.as_ref())?;
        crate::appliance::vmx::check_disk(&mut medium)?;
        Ok((read_standalone(Path::new(&vm.file), medium)?, vm.settings))
    }

    /// Read one cold libvirt/QEMU domain XML file and validate each referenced local disk file
    /// owned by this user without links, decoding in process by declared driver format.
    pub fn open_libvirt(path: &Path) -> Result<(Vec<RawAppliance>, super::VirtualBoxMetadata), Error> {
        const CHOOSE: Error = Error::Appliance("Choose a local libvirt domain .xml file");
        if !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("xml")) {
            return Err(CHOOSE);
        }
        let mut descriptor = source_file(path)?;
        if !os::owned(&descriptor.metadata()?) {
            return Err(Error::Appliance("Choose a regular libvirt domain XML file you own, without links"));
        }
        let source = stamp(&descriptor)?;
        let vm = crate::appliance::libvirt::read(&mut descriptor)?;
        if source != stamp(&descriptor)? {
            return Err(Error::Appliance("Libvirt domain XML changed during import"));
        }
        let disks = vm
            .disks
            .iter()
            .map(|spec| {
                let medium = source_file(&spec.path).map_err(|error| match error {
                    Error::File(io)
                        if matches!(
                            io.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        Error::Disk(format!(
                            "Cannot read libvirt disk {}: {io}. If the disk moved, update its path in a copy of the XML. In a Flatpak sandbox, import the standalone disk file directly or use a non-Flatpak build.",
                            spec.path.display()
                        ))
                    }
                    other => other,
                })?;
                if !os::owned(&medium.metadata()?) {
                    return Err(Error::Appliance("Choose regular libvirt disk files you own, without links"));
                }
                read_disk_with_format(spec.format.as_str(), medium)
            })
            .collect::<Result<Vec<_>, Error>>()?;
        for (index, disk) in disks.iter().enumerate() {
            if disks[..index].iter().any(|other| disk.source_stamp.same_file(&other.source_stamp)) {
                return Err(Error::Appliance("Multiple libvirt disk entries reference the same source file"));
            }
        }
        Ok((disks, vm.settings))
    }

    pub fn open_standalone_disk(path: &Path) -> Result<RawAppliance, Error> {
        read_standalone(path, source_file(path)?)
    }

    #[derive(Clone)]
    enum SharedSnapshotLayer {
        Vdi(std::sync::Arc<crate::appliance::vdi::SharedLayer>),
        Vhd(std::sync::Arc<crate::appliance::vhd::SharedLayer>),
        Vmdk(std::sync::Arc<crate::appliance::vmdk::SharedLayer>),
    }

    fn read_snapshot_chain(
        media: &[crate::appliance::vbox::Medium],
        mut id: MachineId,
        opened: &std::collections::HashMap<MachineId, (std::sync::Arc<File>, os::FileStamp)>,
        layers: &mut std::collections::HashMap<MachineId, SharedSnapshotLayer>,
        remaining_budget: &mut usize,
        seen: &mut std::collections::HashSet<MachineId>,
    ) -> Result<RawAppliance, Error> {
        use crate::appliance::vbox::MediumFormat;
        let leaf_id = id;
        let mut chain = Vec::new();
        loop {
            let medium = media.iter().find(|m| m.id == id).ok_or(Error::Appliance("Missing VirtualBox disk parent"))?;
            chain.push(medium);
            seen.insert(medium.id);
            match medium.parent {
                Some(parent) => id = parent,
                None => break,
            }
        }
        let mut parent_layer: Option<SharedSnapshotLayer> = None;
        for medium in chain.into_iter().rev() {
            if let Some(existing) = layers.get(&medium.id) {
                parent_layer = Some(existing.clone());
                continue;
            }
            let (file, before) = opened.get(&medium.id).ok_or(Error::Appliance("Missing VirtualBox disk source"))?;
            if *before != stamp(file)? {
                return Err(Error::Appliance("VirtualBox disk chain changed during import"));
            }
            let layer = match (medium.format, parent_layer) {
                (MediumFormat::Vdi, None) => SharedSnapshotLayer::Vdi(crate::appliance::vdi::SharedLayer::open_chain(
                    std::sync::Arc::clone(file),
                    before.length,
                    medium.id,
                    None,
                    remaining_budget,
                )?),
                (MediumFormat::Vdi, Some(SharedSnapshotLayer::Vdi(parent))) => {
                    SharedSnapshotLayer::Vdi(crate::appliance::vdi::SharedLayer::open_chain(
                        std::sync::Arc::clone(file),
                        before.length,
                        medium.id,
                        Some(parent),
                        remaining_budget,
                    )?)
                }
                (MediumFormat::Vhd, None) => SharedSnapshotLayer::Vhd(crate::appliance::vhd::SharedLayer::open_chain(
                    std::sync::Arc::clone(file),
                    before.length,
                    medium.id,
                    None,
                    remaining_budget,
                )?),
                (MediumFormat::Vhd, Some(SharedSnapshotLayer::Vhd(parent))) => {
                    SharedSnapshotLayer::Vhd(crate::appliance::vhd::SharedLayer::open_chain(
                        std::sync::Arc::clone(file),
                        before.length,
                        medium.id,
                        Some(parent),
                        remaining_budget,
                    )?)
                }
                (MediumFormat::Vmdk, None) => {
                    SharedSnapshotLayer::Vmdk(crate::appliance::vmdk::SharedLayer::open_chain(
                        std::sync::Arc::clone(file),
                        before.length,
                        medium.id,
                        None,
                        remaining_budget,
                    )?)
                }
                (MediumFormat::Vmdk, Some(SharedSnapshotLayer::Vmdk(parent))) => {
                    SharedSnapshotLayer::Vmdk(crate::appliance::vmdk::SharedLayer::open_chain(
                        std::sync::Arc::clone(file),
                        before.length,
                        medium.id,
                        Some(parent),
                        remaining_budget,
                    )?)
                }
                _ => {
                    return Err(Error::Appliance("VirtualBox snapshot chain mixes incompatible disk formats"));
                }
            };
            if *before != stamp(file)? {
                return Err(Error::Appliance("VirtualBox disk chain changed during import"));
            }
            layers.insert(medium.id, layer.clone());
            parent_layer = Some(layer);
        }
        let head = parent_layer.ok_or(Error::Appliance("Empty VirtualBox disk chain"))?;
        let (bytes, decoder): (u64, Box<dyn std::io::Read + Send>) = match head {
            SharedSnapshotLayer::Vdi(head) => {
                let decoder = crate::appliance::vdi::ChainDecoder::new(head);
                (decoder.virtual_size(), Box::new(decoder))
            }
            SharedSnapshotLayer::Vhd(head) => {
                let decoder = crate::appliance::vhd::ChainDecoder::new(head);
                (decoder.virtual_size(), Box::new(decoder))
            }
            SharedSnapshotLayer::Vmdk(head) => {
                let decoder = crate::appliance::vmdk::ChainDecoder::new(head);
                (decoder.virtual_size(), Box::new(decoder))
            }
        };
        let (file, source_stamp) = opened.get(&leaf_id).ok_or(Error::Appliance("Missing VirtualBox disk source"))?;
        Ok(RawAppliance {
            name: "Imported virtual disk".into(),
            bytes,
            declared: Default::default(),
            file: std::sync::Arc::clone(file),
            decoder: Some(decoder),
            source_stamp: source_stamp.clone(),
            source_checks: Vec::new(),
            snapshots: None,
        })
    }

    fn read_standalone(path: &Path, file: File) -> Result<RawAppliance, Error> {
        let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default();
        read_disk_with_format(extension, file)
    }

    fn read_disk_with_format(extension: &str, mut file: File) -> Result<RawAppliance, Error> {
        let source_stamp = stamp(&file)?;
        // A standalone raw file records no configuration and needs no decoder. Only the existing
        // raw copy path can give its bytes to qemu-img, always with an explicit input format.
        if extension.eq_ignore_ascii_case("img") || extension.eq_ignore_ascii_case("raw") {
            let bytes = source_stamp.length;
            if bytes == 0 || bytes > raw::MAX_DISK || !bytes.is_multiple_of(512) {
                return Err(Error::Appliance("Choose a non-empty, sector-aligned raw disk up to 128 GiB"));
            }
            reject_structured_media(&mut file)?;
            if source_stamp != stamp(&file)? {
                return Err(Error::Disk("Source disk changed during import; no machine was registered".into()));
            }
            return Ok(RawAppliance {
                name: "Imported raw disk".into(),
                bytes,
                declared: Default::default(),
                file: std::sync::Arc::new(file),
                decoder: None,
                source_stamp,
                source_checks: Vec::new(),
                snapshots: None,
            });
        }
        let (bytes, decoder): (u64, Box<dyn Read + Send>) = if extension.eq_ignore_ascii_case("qcow2") {
            let decoder = crate::appliance::qcow2::Decoder::open(file.try_clone()?, source_stamp.length)?;
            (decoder.virtual_size(), Box::new(decoder))
        } else if extension.eq_ignore_ascii_case("vdi") {
            let decoder = crate::appliance::vdi::Decoder::open(file.try_clone()?, source_stamp.length)?;
            (decoder.virtual_size(), Box::new(decoder))
        } else if extension.eq_ignore_ascii_case("vhd") {
            crate::appliance::vhd::open(file.try_clone()?, source_stamp.length)?
        } else if extension.eq_ignore_ascii_case("vmdk") {
            let decoder = crate::appliance::vmdk::Decoder::open_standalone(file.try_clone()?, source_stamp.length)?;
            (decoder.virtual_size(), Box::new(decoder))
        } else {
            return Err(Error::Appliance("Choose a standalone .img, .raw, .qcow2, .vdi, .vhd or sparse .vmdk disk"));
        };
        if source_stamp != stamp(&file)? {
            return Err(Error::Disk("Source disk changed during import; no machine was registered".into()));
        }
        Ok(RawAppliance {
            name: "Imported virtual disk".into(),
            bytes,
            declared: Default::default(),
            file: std::sync::Arc::new(file),
            decoder: Some(decoder),
            source_stamp,
            source_checks: Vec::new(),
            snapshots: None,
        })
    }

    pub fn open_raw_appliance(path: &Path) -> Result<RawAppliance, Error> {
        let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or_default();
        let (mut file, desc, offset, stored, source_stamp) = if extension.eq_ignore_ascii_case("ova") {
            let mut file = source_file(path)?;
            let stamp = stamp(&file)?;
            let (desc, offset, stored) = raw::ova(&mut file)?;
            (file, desc, offset, stored, stamp)
        } else if extension.eq_ignore_ascii_case("ovf") {
            let desc = raw::read_descriptor(source_file(path)?)?;
            let file = source_file(&path.with_file_name(&desc.file))?;
            let stamp = stamp(&file)?;
            (file, desc, 0, stamp.length, stamp)
        } else {
            return Err(Error::Appliance("Choose an OVF or OVA file"));
        };
        raw::check_disk(&desc, stored)?;
        let (bytes, decoder): (u64, Option<Box<dyn Read + Send>>) = match desc.format {
            raw::Format::Raw => {
                file.seek(IoSeekFrom::Start(offset))?;
                reject_structured_media(&mut file)?;
                (stored, None)
            }
            raw::Format::StreamVmdk => {
                let decoder = crate::appliance::vmdk::Decoder::open(file.try_clone()?, offset, stored, desc.capacity)?;
                (decoder.virtual_size(), Some(Box::new(decoder)))
            }
        };
        if source_stamp != stamp(&file)? {
            return Err(Error::Disk("Appliance changed during import; no machine was registered".into()));
        }
        Ok(RawAppliance {
            name: desc.name,
            bytes,
            declared: desc.declared,
            file: std::sync::Arc::new(file),
            decoder,
            source_stamp,
            source_checks: Vec::new(),
            snapshots: None,
        })
    }

    enum Source<'a> {
        Empty,
        Clone {
            lease: &'a DiskLease,
            mode: super::CloneMode,
        },
        Raw(Box<RawAppliance>),
        #[cfg(target_os = "linux")]
        Linked(LinkedBase),
        /// An empty disk encrypted with this passphrase.
        #[cfg(target_os = "linux")]
        Keyed(&'a str),
    }

    #[cfg(target_os = "linux")]
    pub fn import_linked_disk(
        path: &Path,
        previous: &Library,
        next: &Library,
        id: MachineId,
        base: LinkedBase,
    ) -> Result<(), Error> {
        publish(path, previous, next, id, Source::Linked(base), Vec::new())
    }

    pub fn import_disk(
        path: &Path,
        previous: &Library,
        next: &Library,
        id: MachineId,
        raw: RawAppliance,
        extra: Vec<RawAppliance>,
    ) -> Result<(), Error> {
        publish(path, previous, next, id, Source::Raw(Box::new(raw)), extra)
    }

    pub fn allocate(path: &Path, previous: &Library, next: &Library, id: MachineId) -> Result<(), Error> {
        publish(path, previous, next, id, Source::Empty, Vec::new())
    }

    pub fn allocate_encrypted(
        path: &Path,
        previous: &Library,
        next: &Library,
        id: MachineId,
        passphrase: &str,
    ) -> Result<(), Error> {
        super::check_passphrase(passphrase)?;
        // QEMU's tools read the passphrase from /dev/stdin, which Windows lacks, and nothing here starts
        // an encrypted disk off Linux yet.
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (path, previous, next, id);
            Err(Error::Disk(ENCRYPTION_HOST.into()))
        }
        #[cfg(target_os = "linux")]
        publish(path, previous, next, id, Source::Keyed(passphrase), Vec::new())
    }

    pub fn copy_disk(
        path: &Path,
        previous: &Library,
        next: &Library,
        id: MachineId,
        source: &DiskLease,
    ) -> Result<(), Error> {
        copy_disk_with_mode(path, previous, next, id, source, super::CloneMode::CurrentState)
    }

    pub fn copy_disk_with_mode(
        path: &Path,
        previous: &Library,
        next: &Library,
        id: MachineId,
        source: &DiskLease,
        mode: super::CloneMode,
    ) -> Result<(), Error> {
        #[cfg(not(target_os = "linux"))]
        if source.native.is_some() {
            if mode == super::CloneMode::FullHistory {
                return Err(Error::Disk("Cloning snapshot history is only supported for QEMU QCOW2 disks.".into()));
            }
            return super::native::copy_disk(path, previous, next, id, source);
        }
        if mode == super::CloneMode::FullHistory {
            if source.encrypted {
                return Err(Error::Disk("An encrypted disk cannot be cloned yet".into()));
            }
            if source.details.iter().any(|d| d.memory) {
                return Err(Error::Disk(
                    "Full-history clone copies offline disk checkpoints only. Delete live-memory snapshots first, or clone the current state instead."
                        .into(),
                ));
            }
            if !source.snapshots.is_empty() {
                if let Some((_, vars)) = &source.efi {
                    for name in &source.snapshots {
                        saved_vars_for(&source.dir, vars, name)?;
                    }
                }
                if source.dir.join(tree::FILE).try_exists()?
                    && let Some(note) = tree::list(&source.dir, &source.details).note
                {
                    return Err(Error::Disk(note));
                }
            }
        }
        publish(path, previous, next, id, Source::Clone { lease: source, mode }, Vec::new())
    }

    /// Only ordinary, clean standalone images are eligible for a physical
    /// reflink. Use conversion if any snapshot, encryption or optional QCOW2
    /// feature could carry state that the ordinary clone discards.
    #[cfg(test)]
    fn try_fast_clone(parent: &Path, image: &Path, source: &DiskLease) -> Result<bool, Error> {
        try_fast_clone_file(
            parent,
            image,
            &source.image,
            &source.stamp,
            source.encrypted || !source.snapshots.is_empty(),
        )
    }

    fn try_fast_clone_file(
        parent: &Path,
        image: &Path,
        source_path: &Path,
        expected_stamp: &FileStamp,
        has_extra_state: bool,
    ) -> Result<bool, Error> {
        if has_extra_state {
            return Ok(false);
        }
        let mut file = private_file(source_path)?;
        if stamp(&file)? != *expected_stamp {
            return Err(Error::Disk("Disk changed before clone preparation. Reload and retry.".into()));
        }
        let mut header = [0; 104];
        file.read_exact(&mut header)?;
        if !plain_clone_header(&header) {
            return Ok(false);
        }
        file.rewind()?;
        // The same conservative reserve used for staging snapshot edits.
        free_space(parent, GIB)?;
        let dir = image.parent().ok_or_else(|| Error::Disk("Missing clone staging directory".into()))?;
        let Some(stage) = os::try_reflink_stage(dir, &file)? else {
            return Ok(false);
        };
        stage.persist_noclobber(image).map_err(|e| e.error)?;
        command(&["check", "-q", "-f", "qcow2"], image)?;
        Ok(true)
    }

    // QCOW2 v3 header: no backing/data file, encryption, snapshots or
    // incompatible/compatible/autoclear features (e.g. persistent bitmaps).
    // https://www.qemu.org/docs/master/interop/qcow2.html
    fn plain_clone_header(header: &[u8; 104]) -> bool {
        &header[..8] == b"QFI\xfb\x00\x00\x00\x03"
            && header[8..20] == [0; 12]
            && header[32..36] == [0; 4]
            && header[60..72] == [0; 12]
            && header[72..96] == [0; 24]
    }

    // Standalone QCOW2 v3 image eligible for full-history cloning: allows internal snapshots and
    // compression/extended-L2 flags while forbidding backing files, encryption, dirty/corrupt flags
    // and external data files.
    pub(super) fn full_history_clone_header(header: &[u8; 104]) -> bool {
        let incompatible = u64::from_be_bytes(header[72..80].try_into().unwrap());
        &header[..8] == b"QFI\xfb\x00\x00\x00\x03"
            && header[8..20] == [0; 12]
            && header[32..36] == [0; 4]
            && incompatible & !0x18 == 0
    }

    fn clone_current_qcow2(
        parent: &Path,
        src: &Path,
        expected_stamp: &FileStamp,
        has_extra_state: bool,
        dst: &Path,
    ) -> Result<(), Error> {
        if !try_fast_clone_file(parent, dst, src, expected_stamp, has_extra_state)? {
            let size: serde_json::Value =
                serde_json::from_slice(&command(&["measure", "--output=json", "-f", "qcow2", "-O", "qcow2"], src)?)?;
            let required =
                size["required"].as_u64().ok_or_else(|| Error::Disk("Cannot measure the source disk".into()))?;
            free_space(parent, required.saturating_add(GIB))?;
            let mut cmd = boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg);
            run(cmd.args(["convert", "-f", "qcow2", "-O", "qcow2"]).arg(src).arg(dst))?;
        }
        // Check actual guest-visible sectors, not allocation or host metadata.
        run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
            .args(["compare", "-q", "-f", "qcow2", "-F", "qcow2"])
            .arg(src)
            .arg(dst))?;
        Ok(())
    }

    fn clone_history_qcow2(
        parent: &Path,
        src: &Path,
        expected_stamp: &FileStamp,
        target_disk: &Disk,
        expected_snapshots: &[String],
        dst: &Path,
    ) -> Result<(), Error> {
        let mut file = private_file(src)?;
        if stamp(&file)? != *expected_stamp {
            return Err(Error::Disk("Disk changed before clone preparation. Reload and retry.".into()));
        }
        let mut header = [0; 104];
        file.read_exact(&mut header)?;
        if !full_history_clone_header(&header) {
            return Err(Error::Disk(
                "Full-history clone requires standalone QCOW2 v3 images without backing or external data files.".into(),
            ));
        }
        file.rewind()?;
        free_space(parent, GIB)?;
        let dir = dst.parent().ok_or_else(|| Error::Disk("Missing clone staging directory".into()))?;
        let stage = os::stage_image(dir, &file)?;
        stage.persist_noclobber(dst).map_err(|e| e.error)?;
        command(&["check", "-q", "-f", "qcow2"], dst)?;
        run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
            .args(["compare", "-q", "-f", "qcow2", "-F", "qcow2"])
            .arg(src)
            .arg(dst))?;
        if inspect(dst, target_disk)? != expected_snapshots {
            return Err(Error::Disk("Cloned image snapshot list does not match source".into()));
        }
        Ok(())
    }

    fn source_is_unchanged(source: &RawAppliance) -> Result<bool, Error> {
        if source.source_stamp != stamp(&source.file)? {
            return Ok(false);
        }
        for (file, before) in &source.source_checks {
            if *before != stamp(file)? {
                return Ok(false);
            }
        }
        if let Some(snapshots) = &source.snapshots {
            for state in &snapshots.states {
                if !source_is_unchanged(&state.raw)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn write_raw(
        parent: &Path,
        image: &Path,
        disk: &Disk,
        source: &mut RawAppliance,
        overwrite: bool,
    ) -> Result<(), Error> {
        // Stage only raw guest-visible bytes. Compressed VMDK is decoded
        // in process, never passed to qemu-img or given external paths.
        free_space(parent, source.bytes.saturating_mul(2).saturating_add(GIB))?;
        let mut raw = tempfile::NamedTempFile::new_in(image.parent().expect("staging parent"))?;
        let before = stamp(&source.file)?;
        if before != source.source_stamp || !source_is_unchanged(source)? {
            return Err(Error::Disk("Appliance changed during import; no machine was registered".into()));
        }
        let copied = if let Some(decoder) = &mut source.decoder {
            let mut buffered = std::io::BufReader::with_capacity(1024 * 1024, decoder);
            std::io::copy(&mut buffered, raw.as_file_mut())?
        } else {
            let file: &File = &source.file;
            std::io::copy(&mut file.take(source.bytes), raw.as_file_mut())?
        };
        if copied != source.bytes || before != stamp(&source.file)? || !source_is_unchanged(source)? {
            return Err(Error::Disk("Appliance changed during import; no machine was registered".into()));
        }
        raw.as_file_mut().rewind()?;
        if source.decoder.is_none() {
            reject_structured_media(raw.as_file_mut())?;
        }
        raw.as_file().sync_all()?;
        // qemu-img on Windows cannot open a file this process still holds open for writing.
        let raw = raw.into_temp_path();
        let mut cmd = boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg);
        cmd.arg("convert");
        if overwrite {
            cmd.arg("-n");
        }
        run(cmd.args(["-f", "raw", "-O", "qcow2"]).arg(&raw).arg(image))?;
        let capacity = u64::from(disk.gib) * GIB;
        if capacity < source.bytes {
            return Err(Error::Disk("The target capacity is smaller than the source appliance disk".into()));
        }
        if !overwrite && capacity > source.bytes {
            run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
                .args(["resize", "-f", "qcow2"])
                .arg(image)
                .arg(capacity.to_string()))?;
        }
        run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
            .args(["compare", "-q", "-f", "raw", "-F", "qcow2"])
            .arg(&raw)
            .arg(image))?;
        command(&["check", "-q", "-f", "qcow2"], image)?;
        Ok(())
    }

    fn make_image(
        parent: &Path,
        image: &Path,
        disk: &Disk,
        source: &mut Source<'_>,
        write_tree: bool,
    ) -> Result<(), Error> {
        let mut cmd = boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg);
        #[cfg(target_os = "linux")]
        if let Source::Linked(base) = source {
            if u64::from(disk.gib) != base.bytes().div_ceil(GIB) || disk.firmware != Firmware::Bios {
                return Err(Error::Disk("Linked raw disks require matching capacity and BIOS firmware".into()));
            }
            base.recheck()?;
            free_space(parent, GIB)?;
            run(cmd
                .args(["create", "-q", "-f", "qcow2", "-F", "raw", "-b", LINKED_MARKER, "-u"])
                .arg(image)
                .arg(format!("{}G", disk.gib)))?;
            os::restrict(image)?;
            return check_linked_overlay(image, disk);
        }
        if let Source::Clone { lease, mode } = source {
            match mode {
                super::CloneMode::CurrentState => clone_current_qcow2(
                    parent,
                    &lease.image,
                    &lease.stamp,
                    lease.encrypted || !lease.snapshots.is_empty(),
                    image,
                )?,
                super::CloneMode::FullHistory => {
                    clone_history_qcow2(parent, &lease.image, &lease.stamp, disk, &lease.snapshots, image)?;
                    if write_tree && !lease.snapshots.is_empty() {
                        let folder =
                            image.parent().ok_or_else(|| Error::Disk("Missing clone staging directory".into()))?;
                        tree::copy_for_clone(&lease.dir, folder, &lease.snapshots)?;
                    }
                }
            }
        } else if let Source::Raw(source) = source {
            if let Some(mut snapshots) = source.snapshots.take() {
                for (index, state) in snapshots.states.iter_mut().enumerate() {
                    write_raw(parent, image, disk, &mut state.raw, index != 0)?;
                    snapshot_command("-c", &state.name, image)?;
                }
                write_raw(parent, image, disk, source, true)?;
                if write_tree {
                    let folder = image.parent().ok_or(Error::Appliance("Missing snapshot staging directory"))?;
                    tree::imported(
                        folder,
                        snapshots.states.iter().map(|s| (s.name.as_str(), s.parent.as_deref())),
                        &snapshots.current_parent,
                    )?;
                }
                source.snapshots = Some(snapshots);
            } else {
                write_raw(parent, image, disk, source, false)?;
            }
        } else {
            free_space(parent, GIB)?;
            #[cfg(target_os = "linux")]
            let key = if let Source::Keyed(key) = source { Some(*key) } else { None };
            #[cfg(not(target_os = "linux"))]
            let key = None;
            cmd.args(["create", "-q", "-f", "qcow2"]);
            if key.is_some() {
                cmd.args([
                    "--object",
                    "secret,id=new,file=/dev/stdin",
                    "-o",
                    "encrypt.format=luks,encrypt.key-secret=new",
                ]);
            }
            feed(cmd.arg(image).arg(format!("{}G", disk.gib)), key)?;
        }
        private_file(image)?;
        os::restrict(image)?;
        let mut expected: Vec<String> = match source {
            Source::Raw(raw) => raw
                .snapshots
                .as_ref()
                .map_or_else(Vec::new, |s| s.states.iter().map(|state| state.name.clone()).collect()),
            Source::Clone { lease, mode: super::CloneMode::FullHistory } => lease.snapshots.clone(),
            _ => Vec::new(),
        };
        expected.sort_unstable();
        let mut actual = inspect(image, disk)?;
        actual.sort_unstable();
        if actual != expected {
            return Err(Error::Disk("Unexpected snapshots on the new disk".into()));
        }
        Ok(())
    }

    // Image conversion and verification can take minutes. Writers that ignore
    // BoxCraft's advisory lock may have replaced the inventory in that time.
    pub(super) fn commit_volume(
        path: &Path,
        previous: &Library,
        next: &Library,
        prepare: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        crate::save_prepared(path, previous, next, || {
            prepare()?;
            if crate::load(path)? != *previous {
                return Err(Error::Conflict);
            }
            Ok(())
        })
    }

    pub(super) fn clear_pending(dir: &Path) -> Result<(), Error> {
        match fs::remove_file(dir.join(PENDING_CLONE)) {
            Ok(()) => os::sync_dir(dir)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    /// Both folders a machine folder must be: the library's private machines folder and the machine's own.
    fn private_folders(dir: &Path) -> Result<(), Error> {
        let parent =
            dir.parent().ok_or_else(|| Error::Disk("Expected the original private managed disk directory".into()))?;
        for folder in [parent, dir] {
            let meta = fs::symlink_metadata(folder)?;
            if !meta.is_dir() || !os::private(&meta) {
                return Err(Error::Disk("Expected the original private managed disk directory".into()));
            }
        }
        Ok(())
    }

    fn is_standalone_qcow2_header(header: &[u8; 104]) -> bool {
        &header[..8] == b"QFI\xfb\x00\x00\x00\x03" && header[8..20] == [0; 12] && header[72..80] == [0; 8]
    }

    fn probe_result_is_in_use(result: &Result<Vec<u8>, Error>) -> bool {
        matches!(result, Err(Error::Disk(message)) if message == IN_USE)
    }

    /// Refuse removing or deleting a QEMU machine folder while an external/detached QEMU process
    /// holds an image write lock on its system disk or any data disk, even if no BoxCraft process
    /// holds `spec.json`. Missing, truncated, or damaged images are skipped so broken folders can
    /// still be removed or deleted, and non-standalone QCOW2 headers are never passed to `qemu-img`.
    fn check_qemu_images_unlocked(dir: &Path, nothing: &str) -> Result<(), Error> {
        let mut images = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
            if name == IMAGE || (name.starts_with("data-") && name.ends_with(".qcow2")) {
                images.push(entry.path());
            }
        }
        for image in images {
            let Ok(mut file) = private_file(&image) else { continue };
            let mut header = [0; 104];
            if file.read_exact(&mut header).is_err() || !is_standalone_qcow2_header(&header) {
                continue;
            }
            drop(file);
            // Never pass -U: if another process holds QEMU's write lock on the image, qemu-img
            // reports `IN_USE` without mutating the file. Other failures (such as a damaged body
            // or missing qemu-img) are ignored so removal of a damaged folder still succeeds.
            if probe_result_is_in_use(&command(&["info", "--output=json", "-f", "qcow2", "--"], &image)) {
                return Err(Error::Disk(format!(
                    "This disk is in use by a running guest or another BoxCraft. {nothing}"
                )));
            }
        }
        Ok(())
    }

    /// A machine's folder with the lock on its identity file held, which a running guest or another BoxCraft
    /// working on the disk holds instead. For a QEMU folder, standalone QCOW2 images are also probed for an
    /// active QEMU write lock so a detached QEMU process blocks removal and deletion, while missing or
    /// damaged images and missing firmware do not.
    pub fn hold_for_removal(path: &Path, id: MachineId) -> Result<super::RemovalHold, Error> {
        let nothing = "Nothing was deleted.";
        let dir = directory(path, id)?;
        if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
            return Err(Error::Disk(format!("No machine folder with ID {id} is beside this library. {nothing}")));
        }
        private_folders(&dir)?;
        let engine = engine_in(&dir).ok_or_else(|| {
            Error::Disk(format!("The folder {} holds no BoxCraft disk identity. {nothing}", dir.display()))
        })?;
        let identity = match engine {
            Engine::Qemu => dir.join(SPEC),
            #[cfg(not(target_os = "linux"))]
            _ => dir.join(super::native::SPEC),
            #[cfg(target_os = "linux")]
            _ => return Err(Error::Disk(format!("Disk identity does not match its folder. {nothing}"))),
        };
        let lock = crate::Locked::try_new(private_file(&identity)?).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                Error::Disk(format!("This disk is in use by a running guest or another BoxCraft. {nothing}"))
            } else {
                Error::File(e)
            }
        })?;
        // Read through the handle that holds the lock: Windows refuses a locked range to any other handle. Each
        // engine's identity file names its machine and its disk's firmware the same way.
        let mut bytes = Vec::new();
        lock.file().take(4097).read_to_end(&mut bytes)?;
        if bytes.len() > 4096 {
            return Err(Error::Disk("Oversized disk metadata".into()));
        }
        let spec: serde_json::Value = serde_json::from_slice(&bytes)?;
        if spec["version"] != 1 || spec["machine"] != serde_json::json!(id) {
            return Err(Error::Disk(format!("Disk identity does not match its folder. {nothing}")));
        }
        let efi = engine == Engine::Qemu && spec["disk"]["firmware"] == "uefi";
        if engine == Engine::Qemu {
            check_qemu_images_unlocked(&dir, nothing)?;
        }
        Ok(super::RemovalHold { dir, engine, efi, _lock: lock })
    }

    impl super::RemovalHold {
        /// Whether this folder holds only what BoxCraft keeps there for its engine, so that it can be deleted
        /// whole. Reads names and metadata only.
        pub fn deletable(&self) -> Result<(), Error> {
            private_folders(&self.dir)?;
            super::folder::check(&self.dir, self.engine, self.efi)
        }

        /// Clear any leftover `clone.pending.json` marker from a previously registered machine before
        /// forgetting its definition, so removing a machine can never make it recoverable again.
        pub fn retire_pending(&self) -> Result<(), Error> {
            if self.engine == Engine::Qemu {
                clear_pending(&self.dir)?;
            }
            Ok(())
        }
    }

    /// The folder of a machine no definition points to, held and checked for deletion.
    fn doomed_folder(path: &Path, id: MachineId) -> Result<super::RemovalHold, Error> {
        let held = hold_for_removal(path, id)?;
        held.deletable()?;
        Ok(held)
    }

    /// Whether `delete_unlisted` would delete this folder now, and why not. Changes nothing.
    pub fn deletable_unlisted(path: &Path, id: MachineId) -> Result<(), Error> {
        doomed_folder(path, id).map(drop)
    }

    /// Delete a machine folder that no definition points to, whole and for good: the disk of any engine,
    /// its snapshots, firmware variables, TPM state, logs and saved definition. Refused, with nothing
    /// deleted, for a folder a definition uses, whose disk is in use, or that holds a link or an entry
    /// BoxCraft does not keep there. The folder is first renamed to its `.deleting` name, so a deletion
    /// that stops leaves that folder, which this finishes when it is asked again for the same ID.
    pub fn delete_unlisted(path: &Path, library: &Library, id: MachineId) -> Result<super::DeletedFolder, Error> {
        let _inventory = crate::hold(path)?;
        if crate::load(path)? != *library {
            return Err(Error::Conflict);
        }
        if library.machines.iter().any(|m| m.id == id) {
            return Err(Error::Disk("A machine definition still uses this folder. Nothing was deleted.".into()));
        }
        let dir = directory(path, id)?;
        let doomed = super::folder::doomed(&dir);
        let mut bytes_freed = 0;
        match fs::symlink_metadata(&doomed) {
            Ok(meta) if meta.is_dir() && os::private(&meta) => {
                private_folders(&doomed)?;
                super::folder::check_begun(&doomed)?;
                bytes_freed += super::folder::finish(&doomed)?;
                if fs::symlink_metadata(&dir).is_err() {
                    return Ok(super::DeletedFolder { path: dir, bytes_freed });
                }
            }
            Ok(_) => {
                return Err(Error::Disk(format!(
                    "{} is not a folder BoxCraft began to delete. Nothing was deleted.",
                    doomed.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let held = doomed_folder(path, id)?;
        let dir = held.dir.clone();
        // Windows does not rename a folder while a file in it is open.
        #[cfg(windows)]
        drop(held);
        os::rename_new(&dir, &doomed)?;
        if let Some(parent) = dir.parent() {
            os::sync_dir(parent)?;
        }
        #[cfg(not(windows))]
        drop(held);
        bytes_freed += super::folder::finish(&doomed)?;
        Ok(super::DeletedFolder { path: dir, bytes_freed })
    }

    impl DiskLease {
        /// Retire a clone record left behind after a successful inventory rename.
        /// The caller must first verify this disk is registered in the current inventory.
        pub fn registered(&self) -> Result<(), Error> {
            #[cfg(not(target_os = "linux"))]
            if self.native.is_some() {
                return Ok(());
            }
            if self.spec_stamp != stamp(&private_file(&self.dir.join(SPEC))?)? {
                return Err(Error::Disk("Disk metadata changed during registration.".into()));
            }
            clear_pending(&self.dir)
        }
    }

    /// Marker persisted inside `clone.pending.json` for pending clone/import registration.
    /// Existing files serialize a bare `Machine`, which parses as `Legacy` with strict import checks.
    #[derive(serde::Serialize, serde::Deserialize)]
    #[serde(untagged)]
    pub(super) enum PendingMarker {
        Clone { machine: Machine, allow_unknown_parents: bool },
        Legacy(Machine),
    }

    impl PendingMarker {
        fn into_parts(self) -> (Machine, bool) {
            match self {
                Self::Clone { machine, allow_unknown_parents } => (machine, allow_unknown_parents),
                Self::Legacy(machine) => (machine, false),
            }
        }
    }

    /// An interrupted clone has no pre-existing diskless definition. Read its
    /// exact target under the same lease as the image before adding it back.
    pub fn pending_clone(path: &Path, id: MachineId) -> Result<(Machine, DiskLease), Error> {
        let dir = directory(path, id)?;
        let marker = dir.join(PENDING_CLONE);
        let read = || -> Result<(Machine, bool), Error> {
            let mut bytes = Vec::new();
            private_file(&marker)?.take(MAX_PENDING_CLONE_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_PENDING_CLONE_BYTES {
                return Err(Error::Disk("Oversized clone metadata".into()));
            }
            Ok(serde_json::from_slice::<PendingMarker>(&bytes)?.into_parts())
        };
        let (machine, allow_unknown_parents) = read()?;
        if machine.id != id || machine.disk.is_none() || !machine.forwards.is_empty() || !machine.shares.is_empty() {
            return Err(Error::Disk("Invalid pending clone identity or settings".into()));
        }
        machine.validate_standalone()?;
        let pending = lease_or_grow(path, &machine, None)?;
        if (machine.clone(), allow_unknown_parents) != read()? {
            return Err(Error::Disk("Pending clone changed. Reload before recovery.".into()));
        }
        if !pending.snapshots.is_empty() {
            let tree = tree::list(&pending.dir, &pending.details);
            let unknown_parents = !tree.current.parent_known || tree.nodes.iter().any(|n| !n.parent_known);
            if tree.note.is_some() || (!allow_unknown_parents && unknown_parents) {
                return Err(Error::Disk(
                    "Pending snapshot import metadata is incomplete. No machine was registered.".into(),
                ));
            }
        }
        if let Some((_, vars)) = &pending.efi {
            for name in &pending.snapshots {
                saved_vars_for(&pending.dir, vars, name)?;
            }
        }
        command(&["check", "-q", "-f", "qcow2"], &pending.image)?;
        for image in &pending.data {
            command(&["check", "-q", "-f", "qcow2"], image)?;
        }
        Ok((machine, pending))
    }

    fn publish(
        path: &Path,
        previous: &Library,
        next: &Library,
        id: MachineId,
        mut source: Source<'_>,
        extra: Vec<RawAppliance>,
    ) -> Result<(), Error> {
        let machine =
            next.machines.iter().find(|m| m.id == id).ok_or_else(|| Error::Disk("Missing target machine".into()))?;
        let disk = machine.disk.clone().ok_or_else(|| Error::Disk("Missing disk".into()))?;
        if let Source::Clone { lease, .. } = &source {
            if lease.data.len() != machine.data_disks.len() {
                return Err(Error::Disk("Clone does not have a source for each data disk".into()));
            }
        } else if extra.len() != machine.data_disks.len() {
            return Err(Error::Disk("Import does not have a source for each data disk".into()));
        }
        let mut extra_sources: Vec<_> = extra.into_iter().map(|raw| Source::Raw(Box::new(raw))).collect();
        let dir = directory(path, id)?;
        let parent = dir.parent().expect("parent");
        // A clone keeps its source's firmware build and copies its variables, enrolled keys included.
        let (pair, secure_boot) = if let Source::Clone { lease, .. } = &source {
            (lease.efi.clone(), lease.secure_boot)
        } else if disk.firmware == Firmware::Uefi {
            let wanted = machine.config.secure_boot;
            let pairs = firmware::pairs_for(disk.architecture).map_err(Error::Disk)?;
            let pair = pairs
                .into_iter()
                .find(|pair| pair.secure == wanted)
                .ok_or_else(|| Error::Disk(firmware::missing(wanted)))?;
            (Some((pair.code, pair.vars)), pair.secure)
        } else {
            (None, SecureBoot::Off)
        };
        if disk.firmware == Firmware::Uefi
            && let Source::Raw(raw) = &source
            && raw.snapshots.as_ref().is_some_and(|s| !s.fresh_firmware)
        {
            return Err(Error::Appliance(
                "UEFI disk checkpoints require explicit approval to replace source firmware variables with fresh QEMU variables",
            ));
        }
        let pending_registration = matches!(source, Source::Clone { .. } | Source::Raw(_));
        let mut published = false;
        let result = commit_volume(path, previous, next, || {
            if dir.try_exists()? {
                return Err(Error::Disk(format!(
                    "Existing disk files at {}. Recover the pending allocation before retrying.",
                    dir.display()
                )));
            }
            if !parent.try_exists()? {
                os::create_dir(parent)?;
            }
            let stage = os::stage_dir(parent, "allocating-")?;
            let image = stage.path().join(IMAGE);
            make_image(parent, &image, &disk, &mut source, true)?;
            if let Source::Clone { lease, mode } = &source {
                for (index, target_data) in machine.data_disks.iter().enumerate() {
                    let dst = super::data_image(stage.path(), target_data.id);
                    let src_path = &lease.data[index];
                    let src_stamp = &lease.data_stamps[index];
                    let src_snaps = &lease.data_snapshots[index];
                    let identity = Disk { id: target_data.id, gib: target_data.gib, ..disk.clone() };
                    match mode {
                        super::CloneMode::CurrentState => {
                            clone_current_qcow2(parent, src_path, src_stamp, !src_snaps.is_empty(), &dst)?;
                            os::restrict(&dst)?;
                            if !inspect(&dst, &identity)?.is_empty() {
                                return Err(Error::Disk("Unexpected snapshots on the new disk".into()));
                            }
                        }
                        super::CloneMode::FullHistory => {
                            clone_history_qcow2(parent, src_path, src_stamp, &identity, src_snaps, &dst)?;
                            os::restrict(&dst)?;
                        }
                    }
                }
            } else {
                for (extra, source) in machine.data_disks.iter().zip(&mut extra_sources) {
                    let data = super::data_image(stage.path(), extra.id);
                    let identity = Disk { id: extra.id, gib: extra.gib, ..disk.clone() };
                    make_image(parent, &data, &identity, source, false)?;
                }
            }
            if let Some((_, template)) = &pair {
                // A clone's source is already a private raw copy.
                let vars = stage.path().join(VARS);
                write_vars(template, &vars, matches!(source, Source::Clone { .. }))?;
                if let Source::Raw(raw) = &source
                    && let Some(snapshots) = &raw.snapshots
                {
                    // These are explicitly accepted fresh firmware checkpoints, not
                    // converted VirtualBox variable stores. The existing snapshot restore
                    // transaction pairs each disk with its own pristine vars copy.
                    if !snapshots.fresh_firmware {
                        return Err(Error::Appliance(
                            "UEFI disk checkpoints require explicit approval to replace source firmware variables with fresh QEMU variables",
                        ));
                    }
                    let saved = stage.path().join(SNAPSHOT_VARS);
                    os::create_dir(&saved)?;
                    for state in &snapshots.states {
                        copy_vars(&vars, &saved_vars(stage.path(), &state.name))?;
                    }
                    os::sync_dir(&saved)?;
                } else if let Source::Clone { lease, mode: super::CloneMode::FullHistory } = &source
                    && !lease.snapshots.is_empty()
                {
                    let saved = stage.path().join(SNAPSHOT_VARS);
                    os::create_dir(&saved)?;
                    for name in &lease.snapshots {
                        let src_vars = saved_vars_for(&lease.dir, template, name)?;
                        copy_vars(&src_vars, &saved_vars(stage.path(), name))?;
                    }
                    os::sync_dir(&saved)?;
                }
            }
            if let Source::Raw(raw) = &source
                && let Some(snapshots) = &raw.snapshots
            {
                tx::ensure_private_subdir(stage.path(), tx::SNAPSHOT_META, true)?;
                for state in &snapshots.states {
                    let mut snap_config = machine.config.clone();
                    if let Some((cpus, memory_mib)) = state.resources {
                        snap_config.cpus = cpus;
                        snap_config.memory_mib = memory_mib;
                    }
                    let meta = tx::SnapshotMeta {
                        version: 1,
                        disk: disk.clone(),
                        data_disks: machine.data_disks.clone(),
                        secure_boot,
                        hardware: boxcraft_model::SnapshotHardware::from_definition(&snap_config),
                    };
                    let mut file = os::create_new(&tx::saved_meta_path(stage.path(), &state.name))?;
                    file.write_all(&serde_json::to_vec_pretty(&meta)?)?;
                    file.sync_all()?;
                }
                os::sync_dir(&stage.path().join(tx::SNAPSHOT_META))?;
            } else if let Source::Clone { lease, mode: super::CloneMode::FullHistory } = &source
                && !lease.snapshots.is_empty()
                && tx::ensure_private_subdir(&lease.dir, tx::SNAPSHOT_META, false)?
            {
                let data_id_map: std::collections::HashMap<MachineId, MachineId> =
                    lease.data_disks.iter().zip(&machine.data_disks).map(|(old, new)| (old.id, new.id)).collect();
                let mut wrote_meta = false;
                for name in &lease.snapshots {
                    let Some(mut meta) = tx::read_meta(&lease.dir, name)? else { continue };
                    if !wrote_meta {
                        tx::ensure_private_subdir(stage.path(), tx::SNAPSHOT_META, true)?;
                        wrote_meta = true;
                    }
                    if meta.disk.id == lease.disk.id {
                        meta.disk.id = disk.id;
                    }
                    for entry in &mut meta.data_disks {
                        if let Some(&mapped) = data_id_map.get(&entry.id) {
                            entry.id = mapped;
                        }
                    }
                    let mut file = os::create_new(&tx::saved_meta_path(stage.path(), name))?;
                    file.write_all(&serde_json::to_vec_pretty(&meta)?)?;
                    file.sync_all()?;
                }
                if wrote_meta {
                    os::sync_dir(&stage.path().join(tx::SNAPSHOT_META))?;
                }
            }
            let spec = Spec {
                version: 1,
                machine: id,
                disk,
                code: pair.map(|(code, _)| code.to_string_lossy().into_owned()),
                secure_boot,
                #[cfg(target_os = "linux")]
                linked: match &source {
                    Source::Linked(base) => Some(base.reference.clone()),
                    _ => None,
                },
            };
            let spec_bytes = serde_json::to_vec_pretty(&spec)?;
            if spec_bytes.len() > MAX_SPEC_BYTES {
                return Err(Error::Disk(format!(
                    "Disk identity metadata exceeds the {MAX_SPEC_BYTES}-byte limit. Use a shorter path for the linked disk."
                )));
            }
            let mut file = os::create_new(&stage.path().join(SPEC))?;
            file.write_all(&spec_bytes)?;
            file.sync_all()?;
            // Windows does not rename a folder while a file in it is open.
            drop(file);
            if let Source::Clone { lease, .. } = &source {
                recheck(lease)?;
            }
            if pending_registration {
                let mut marker = os::create_new(&stage.path().join(PENDING_CLONE))?;
                let bytes = match &source {
                    Source::Clone { mode: super::CloneMode::FullHistory, .. } => {
                        serde_json::to_vec(&PendingMarker::Clone {
                            machine: machine.clone(),
                            allow_unknown_parents: true,
                        })?
                    }
                    _ => serde_json::to_vec(machine)?,
                };
                marker.write_all(&bytes)?;
                marker.sync_all()?;
            }
            #[cfg(target_os = "linux")]
            if let Source::Linked(base) = &source {
                base.recheck()?;
            }
            // Earlier disks must remain unchanged while later disks are copied.
            for source in std::iter::once(&source).chain(extra_sources.iter()) {
                if let Source::Raw(raw) = source
                    && !source_is_unchanged(raw)?
                {
                    return Err(Error::Disk("Source disk changed during import; no machine was registered".into()));
                }
            }
            os::sync_dir(stage.path())?;
            os::rename_new(stage.path(), &dir)?;
            let _ = stage.keep();
            published = true;
            os::sync_dir(parent)?;
            Ok(())
        });
        if published {
            if let Err(error) = result {
                #[cfg(target_os = "linux")]
                let linked = matches!(source, Source::Linked(_));
                #[cfg(not(target_os = "linux"))]
                let linked = false;
                let recovery = if linked {
                    format!(
                        "Reload the library. If the machine is missing, restore the kept overlay with kept-disks --restore {id} --name {:?}.",
                        machine.config.name
                    )
                } else {
                    format!("Reload the library. If the disk is missing, use disk {id} --recover.")
                };
                return Err(Error::Disk(format!("{error} Disk files kept for {id}. {recovery}")));
            }
            if pending_registration {
                // A crash here leaves a harmless marker. Clear it at the next
                // verified edit before a definition can be removed or changed.
                let _ = clear_pending(&dir);
            }
        }
        result
    }

    /// Write a new private variables file. It is always raw: a qcow2 template is converted once,
    /// so QEMU never has to probe a guest-writable file. With `raw`, the source is copied as it is.
    pub(super) fn write_vars(template: &Path, target: &Path, raw: bool) -> Result<(), Error> {
        let mut vars = os::create_new(target)?;
        match firmware::image(template)? {
            (firmware::Format::Qcow2, size) if !raw => {
                vars.set_len(size)?;
                // qemu-img on Windows cannot open a file this process still holds open for writing.
                drop(vars);
                run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
                    .args(["convert", "-n", "-f", "qcow2", "-O", "raw"])
                    .arg(template)
                    .arg(target))?;
            }
            _ => {
                std::io::copy(&mut File::open(template)?, &mut vars)?;
            }
        }
        Ok(os::flush(target)?)
    }

    /// Give a powered-off UEFI disk the firmware build and a new variables file for the Secure Boot
    /// setting `next` records. The variables file in use was made for the other build, so it is
    /// set aside under a name of its own, and comes back if the setting is changed back before the
    /// next successful start. spec.json takes the new build last: a run that stops earlier leaves the
    /// disk on its old setting, and repeating the request finishes the work.
    pub fn set_secure_boot(path: &Path, previous: &Library, next: &Library, id: MachineId) -> Result<(), Error> {
        let machine =
            next.machines.iter().find(|m| m.id == id).ok_or_else(|| Error::Disk("Missing target machine".into()))?;
        let target = machine.config.secure_boot;
        commit_volume(path, previous, next, || {
            let lease = lease_or_grow(path, machine, None)?;
            if lease.secure_boot == target {
                return Ok(()); // an earlier run stopped just before the inventory commit
            }
            let Some((_, vars)) = &lease.efi else {
                return Err(Error::Disk("Secure Boot needs a disk with UEFI firmware".into()));
            };
            if !lease.snapshots.is_empty() {
                // A snapshot's variables file was made for the firmware build in use now.
                return Err(Error::Disk(
                    "Delete this disk's snapshots before changing Secure Boot. Their saved UEFI variables belong to the current firmware.".into(),
                ));
            }
            let pair = firmware::pairs_for(lease.disk.architecture)
                .map_err(Error::Disk)?
                .into_iter()
                .find(|pair| pair.secure == target)
                .ok_or_else(|| Error::Disk(firmware::missing(target)))?;
            let kept = |mode| lease.dir.join(KEPT_VARS.iter().find(|(m, _)| *m == mode).expect("every mode").1);
            let size = firmware::image(&pair.vars)?.1;
            let stage = os::StagedFile::prepare(&lease.dir, tx::TX_VARS_STAGE)?;
            // The file this machine last ran with under the wanted setting, when it is still here.
            match private_file(&kept(target)) {
                Ok(file) if file.metadata()?.len() == size => write_vars(&kept(target), stage.path(), true)?,
                _ => write_vars(&pair.vars, stage.path(), false)?,
            }
            recheck(&lease)?;
            // A file already kept for the current setting is from a run that stopped after replacing
            // the variables: it is the one worth keeping.
            let old = kept(lease.secure_boot);
            if !old.try_exists()? {
                let (aside, mut file) = os::StagedFile::create(&lease.dir, tx::TX_VARS_ASIDE)?;
                std::io::copy(&mut private_file(vars)?, &mut file)?;
                file.sync_all()?;
                drop(file);
                aside.replace(&old)?;
            }
            for other in KEPT_VARS.iter().map(|(_, name)| lease.dir.join(name)).filter(|path| *path != old) {
                match fs::remove_file(other) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
            stage.replace(vars)?;
            let spec = Spec {
                version: 1,
                machine: id,
                disk: lease.disk.clone(),
                code: Some(pair.code.to_string_lossy().into_owned()),
                secure_boot: target,
                #[cfg(target_os = "linux")]
                linked: None,
            };
            let (journal, mut file) = os::StagedFile::create(&lease.dir, tx::TX_SPEC)?;
            file.write_all(&serde_json::to_vec_pretty(&spec)?)?;
            file.sync_all()?;
            // The lease locks the old spec.json inode. Lock its replacement before it takes the name.
            let _relock = crate::Locked::try_new(file.try_clone()?)?;
            drop(file);
            journal.replace(&lease.dir.join(SPEC))?;
            os::sync_dir(&lease.dir)?;
            Ok(())
        })
    }

    impl DiskLease {
        /// After a successful start, drop the variables file a Secure Boot change set aside.
        pub fn forget_replaced_variables(&self) {
            for (_, name) in KEPT_VARS {
                let _ = fs::remove_file(self.dir.join(name));
            }
        }
    }

    pub fn lease(path: &Path, machine: &Machine) -> Result<DiskLease, Error> {
        // An Apple or Hyper-V disk keeps its own format and engine. It is never converted.
        #[cfg(not(target_os = "linux"))]
        if super::native::owns(&directory(path, machine.id)?) {
            return super::native::lease(path, machine);
        }
        lease_or_grow(path, machine, None)
    }

    /// Pending hardware settings recorded by an interrupted snapshot restore in a kept folder, if any.
    pub fn kept_restored_hardware(
        path: &Path,
        id: MachineId,
    ) -> Result<Option<(String, boxcraft_model::SnapshotHardware)>, Error> {
        let dir = directory(path, id)?;
        #[cfg(not(target_os = "linux"))]
        if super::native::owns(&dir) {
            return Ok(None);
        }
        Ok(tx::read_restored_meta(&dir)?.map(|meta| (meta.snapshot, meta.hardware)))
    }

    /// Validate and lease a kept disk folder during `kept-disks --restore`, before the machine is
    /// registered in the library again. Leaves `restored-meta.json` intact until [`finish_kept_restore`].
    pub fn lease_for_restore(path: &Path, machine: &Machine) -> Result<DiskLease, Error> {
        #[cfg(not(target_os = "linux"))]
        if super::native::owns(&directory(path, machine.id)?) {
            return super::native::lease(path, machine);
        }
        lease_inner(path, machine, None, true)
    }

    /// Clear `restored-meta.json` after `kept-disks --restore` has committed the machine to the library.
    pub fn finish_kept_restore(path: &Path, machine: &Machine) -> Result<(), Error> {
        let dir = directory(path, machine.id)?;
        #[cfg(not(target_os = "linux"))]
        if super::native::owns(&dir) {
            return Ok(());
        }
        tx::finish_restored_hardware_for_restore(path, &dir, machine.id, &machine.config)
    }

    /// With `grow_from`, the machine carries the target capacity. Accept a disk
    /// still at the old capacity, or one an interrupted run left partly grown.
    fn lease_or_grow(path: &Path, machine: &Machine, grow_from: Option<u32>) -> Result<DiskLease, Error> {
        lease_inner(path, machine, grow_from, false)
    }

    fn lease_inner(
        path: &Path,
        machine: &Machine,
        grow_from: Option<u32>,
        restoring_kept: bool,
    ) -> Result<DiskLease, Error> {
        let dir = directory(path, machine.id)?;
        #[cfg(not(target_os = "linux"))]
        if super::native::owns(&dir) {
            return super::qemu_only();
        }
        let image = dir.join(IMAGE);
        let lock = private_file(&dir.join(SPEC))?;
        let lock = crate::Locked::try_new(lock).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                Error::Disk("This disk is already in use".into())
            } else {
                Error::File(e)
            }
        })?;
        if machine.disk.is_none() && dir.join(PENDING_CLONE).try_exists()? {
            return Err(Error::Disk("The pending clone's machine ID is already used by another definition.".into()));
        }
        if lock.0.metadata()?.len() > 4096 {
            return Err(Error::Disk("Oversized disk metadata".into()));
        }
        clean_disposable(&dir)?;
        tx::recover(&dir)?;
        if grow_from.is_none() && machine.disk.is_some() {
            if restoring_kept {
                tx::check_restored_hardware_for_restore(&dir, &machine.config)?;
            } else {
                tx::check_restored_hardware(path, &dir, machine.id, &machine.config)?;
            }
        }
        let spec_stamp = stamp(&lock.0)?;
        let spec: Spec = serde_json::from_reader(&lock.0)?;
        #[cfg(target_os = "linux")]
        if spec.linked.is_some() {
            return Err(Error::Disk(LINKED_OPERATION.into()));
        }
        let known =
            |disk: &Disk| *disk == spec.disk || grow_from.is_some_and(|gib| Disk { gib, ..disk.clone() } == spec.disk);
        if spec.version != 1 || spec.machine != machine.id {
            return Err(Error::Disk("Disk identity does not match the library".into()));
        }
        if let Some(disk) = machine.disk.as_ref().filter(|disk| !known(disk)) {
            // grow() records its target here before the inventory. Fail closed until it finishes.
            if spec.disk.gib > grow_from.unwrap_or(disk.gib)
                && (Disk { gib: spec.disk.gib, ..disk.clone() }) == spec.disk
            {
                return Err(Error::Disk(format!(
                    "A resize of this disk to {0} GiB was interrupted. Resize it to {0} GiB again to finish.",
                    spec.disk.gib
                )));
            }
            return Err(Error::Disk("Disk identity does not match the library".into()));
        }
        let mut expected = machine.clone();
        expected.config.disk_gib = if grow_from.is_some() { spec.disk.gib } else { expected.config.disk_gib };
        expected.disk = Some(spec.disk.clone());
        expected.validate_disk()?;
        if spec.disk.firmware != Firmware::Uefi && !spec.secure_boot.is_off() {
            return Err(Error::Disk("Disk and firmware mismatch".into()));
        }
        let secure_boot = spec.secure_boot;
        let efi = match (spec.disk.firmware, spec.code) {
            (Firmware::Bios, None) => None,
            (Firmware::Uefi, Some(code)) => {
                let vars = dir.join(VARS);
                let pair = firmware::pairs_for(spec.disk.architecture)
                    .map_err(Error::Disk)?
                    .into_iter()
                    .find(|pair| pair.code == Path::new(&code) && pair.secure == secure_boot)
                    .ok_or_else(|| {
                        Error::Disk(format!(
                            "This disk was created with the UEFI firmware {code}, which is missing or no longer a \
                             usable pair. Restore it, or set {} and {} to that code file and its variables file.",
                            firmware::CODE_ENV,
                            firmware::VARS_ENV
                        ))
                    })?;
                finish_restore(&dir, &vars, &image)?;
                if private_file(&vars)?.metadata()?.len() != firmware::image(&pair.vars)?.1 {
                    return Err(Error::Disk("Incorrect UEFI variable storage size".into()));
                }
                Some((code.into(), vars))
            }
            _ => return Err(Error::Disk("Disk and firmware mismatch".into())),
        };
        let stamp = stamp(&private_file(&image)?)?;
        let mut disk = spec.disk;
        let details = match (inspect_details(&image, &disk), grow_from) {
            // An interrupted grow recorded its target before replacing the image.
            (Err(_), Some(gib)) if gib != disk.gib => {
                disk.gib = gib;
                inspect_details(&image, &disk)?
            }
            (result, _) => result?,
        };
        let snapshots: Vec<String> = details.iter().map(|snapshot| snapshot.name.clone()).collect();
        tx::prune_orphan_meta(&dir, &snapshots)?;
        let encrypted = encrypted(&image)?;
        // Checking an encrypted image needs its passphrase. Recovery then relies on the inspection above.
        if machine.disk.is_none() && !encrypted {
            command(&["check", "-q", "-f", "qcow2"], &image)?;
        }
        let mut metas = Vec::with_capacity(snapshots.len());
        for snap_name in &snapshots {
            metas.push((snap_name.as_str(), tx::read_meta(&dir, snap_name)?));
        }
        let mut data = Vec::with_capacity(machine.data_disks.len());
        let mut data_stamps = Vec::with_capacity(machine.data_disks.len());
        let mut data_snapshots = Vec::with_capacity(machine.data_disks.len());
        for extra in &machine.data_disks {
            let path = super::data_image(&dir, extra.id);
            let data_stamp = private_file(&path)
                .and_then(|file| self::stamp(&file))
                .map_err(|e| Error::Disk(format!("Data disk {} is unavailable. {e}", extra.id)))?;
            let found = inspect(&path, &Disk { id: extra.id, gib: extra.gib, ..disk.clone() })
                .map_err(|e| Error::Disk(format!("Data disk {} is unavailable. {e}", extra.id)))?;
            if !found.iter().all(|name| snapshots.contains(name)) {
                return Err(Error::Disk(format!("Data disk {} has unexpected snapshots", extra.id)));
            }
            for (snap_name, meta) in &metas {
                let expected_on_extra = meta.as_ref().is_some_and(|m| m.data_disks.iter().any(|d| d.id == extra.id));
                if found.iter().any(|n| n == snap_name) != expected_on_extra {
                    return Err(Error::Disk(format!(
                        "Data disk {} is out of step with snapshot “{snap_name}”",
                        extra.id
                    )));
                }
            }
            data.push(path);
            data_stamps.push(data_stamp);
            data_snapshots.push(found);
        }
        Ok(DiskLease {
            dir,
            image,
            disk,
            encrypted,
            data,
            data_disks: machine.data_disks.clone(),
            data_stamps,
            data_snapshots,
            hardware: boxcraft_model::SnapshotHardware::from_definition(&machine.config),
            efi,
            secure_boot,
            _lock: Some(lock),
            #[cfg(not(target_os = "linux"))]
            native: None,
            snapshots,
            details,
            stamp,
            spec_stamp,
        })
    }

    pub fn purge_snapshot_meta(dir: &Path, name: &str) -> Result<(), Error> {
        tx::purge_snapshot_meta(dir, name)
    }

    fn remove_private_dir(path: &Path, label: &str) -> Result<bool, Error> {
        match fs::symlink_metadata(path) {
            Ok(md) => {
                if md.file_type().is_symlink() || !md.is_dir() || !os::owned(&md) {
                    return Err(Error::Disk(format!("Unexpected {label} directory at {}.", path.display())));
                }
                for entry in fs::read_dir(path)? {
                    let entry = entry?;
                    let child = entry.path();
                    let child_md = fs::symlink_metadata(&child)?;
                    if child_md.file_type().is_symlink() || !child_md.is_file() || !os::owned(&child_md) {
                        return Err(Error::Disk(format!(
                            "Unexpected entry inside {label} directory at {}.",
                            child.display()
                        )));
                    }
                    fs::remove_file(&child)?;
                }
                fs::remove_dir(path)?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn remove_disposable_files(dir: &Path) -> Result<bool, Error> {
        let mut removed = false;
        let mut files = vec![dir.join(super::DISPOSABLE_SYSTEM), dir.join(super::DISPOSABLE_VARS)];
        for index in 0..3 {
            files.push(dir.join(super::disposable_data_name(index)));
        }
        for path in files {
            match fs::symlink_metadata(&path) {
                Ok(md) => {
                    if md.file_type().is_symlink() || !md.is_file() || !os::owned(&md) {
                        return Err(Error::Disk(format!(
                            "Unexpected disposable entry at {}. Move it out and retry.",
                            path.display()
                        )));
                    }
                    fs::remove_file(&path)?;
                    removed = true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        removed |= remove_private_dir(&dir.join(super::DISPOSABLE_TPM), "disposable TPM")?;
        removed |= remove_private_dir(&dir.join(super::DISPOSABLE_STAGING), "disposable staging")?;
        if removed {
            os::sync_dir(dir)?;
        }
        Ok(removed)
    }

    /// Remove any leftover disposable overlays once no QEMU process holds the disposable system
    /// image's write lock. If a disposable guest is still running, `qemu-img info` (without `-U`)
    /// fails with `IN_USE` so offline disk operations never modify the base disk underneath it.
    /// An incomplete or truncated owned overlay left by an interrupted creation is still cleaned up.
    pub fn clean_disposable(dir: &Path) -> Result<bool, Error> {
        let system = dir.join(super::DISPOSABLE_SYSTEM);
        if system.try_exists()? {
            private_file(&system)?;
            match command(&["info", "--output=json", "-f", "qcow2"], &system) {
                Ok(_) => {}
                Err(Error::Disk(msg)) if msg == IN_USE || msg.starts_with("Cannot start qemu-img") => {
                    return Err(Error::Disk(msg));
                }
                Err(Error::Disk(_)) => {}
                Err(other) => return Err(other),
            }
        }
        remove_disposable_files(dir)
    }

    /// Create fresh private QCOW2 overlays for the system disk and attached data disks, plus private
    /// copies of UEFI `vars.fd` and `tpm/` state, under an active [`DiskLease`].
    pub fn prepare_disposable(lease: &DiskLease) -> Result<super::DisposableOverlays, Error> {
        if lease.encrypted {
            return Err(Error::Disk(
                "Disposable disk runs are not available for encrypted disks. Remove the disk encryption first.".into(),
            ));
        }
        clean_disposable(&lease.dir)?;
        free_space(&lease.dir, GIB)?;
        let result = (|| -> Result<super::DisposableOverlays, Error> {
            let staging = lease.dir.join(super::DISPOSABLE_STAGING);
            os::create_dir(&staging)?;
            let create_overlay = |name: &str, gib: u32| -> Result<PathBuf, Error> {
                let staged = staging.join(name);
                run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
                    .args(["create", "-q", "-f", "qcow2"])
                    .arg(&staged)
                    .arg(format!("{gib}G")))?;
                let file = private_file(&staged)?;
                os::restrict(&staged)?;
                drop(file);
                let final_path = lease.dir.join(name);
                // Atomically publish without replacing any existing file or symlink at the destination.
                os::rename_new(&staged, &final_path)?;
                Ok(final_path)
            };
            let system = create_overlay(super::DISPOSABLE_SYSTEM, lease.disk.gib)?;
            let mut data = Vec::with_capacity(lease.data_disks.len());
            for (index, extra) in lease.data_disks.iter().enumerate() {
                let overlay = create_overlay(&super::disposable_data_name(index), extra.gib)?;
                data.push(overlay);
            }
            fs::remove_dir(&staging)?;
            let efi = match &lease.efi {
                Some((code, vars)) => {
                    let disp_vars = lease.dir.join(super::DISPOSABLE_VARS);
                    copy_vars(vars, &disp_vars)?;
                    os::restrict(&disp_vars)?;
                    Some((code.clone(), disp_vars))
                }
                None => None,
            };
            let base_tpm = lease.dir.join("tpm");
            if base_tpm.try_exists()? {
                let md = fs::symlink_metadata(&base_tpm)?;
                if md.file_type().is_symlink() || !md.is_dir() || !os::private(&md) {
                    return Err(Error::Disk("Unexpected TPM state entry. Check the machine directory.".into()));
                }
                let disp_tpm = lease.dir.join(super::DISPOSABLE_TPM);
                os::create_dir(&disp_tpm)?;
                for entry in fs::read_dir(&base_tpm)? {
                    let entry = entry?;
                    let src = entry.path();
                    let child_md = fs::symlink_metadata(&src)?;
                    if child_md.file_type().is_symlink() || !child_md.is_file() || !os::owned(&child_md) {
                        return Err(Error::Disk("Unexpected TPM state entry. Check the machine directory.".into()));
                    }
                    let dst = disp_tpm.join(entry.file_name());
                    let mut out = os::create_new(&dst)?;
                    std::io::copy(&mut File::open(&src)?, &mut out)?;
                    out.sync_all()?;
                }
            }
            os::sync_dir(&lease.dir)?;
            Ok(super::DisposableOverlays { image: system, data, efi })
        })();
        if result.is_err() {
            let _ = remove_disposable_files(&lease.dir);
        }
        result
    }

    /// Commit any restored snapshot hardware settings recorded in `restored-meta.json` into the
    /// inventory under the machine's `spec.json` lock, then clear the marker. When
    /// `retrying_snapshot` is `Some(name)`, returns `Ok(true)` if an earlier restore of `name`
    /// finished on disk and only needed its inventory commit completed.
    pub fn apply_restored_hardware(
        path: &Path,
        library: &mut Library,
        id: MachineId,
        retrying_snapshot: Option<&str>,
    ) -> Result<bool, Error> {
        let dir = directory(path, id)?;
        #[cfg(not(target_os = "linux"))]
        if super::native::owns(&dir) {
            return Ok(false);
        }
        let spec_file = match private_file(&dir.join(SPEC)) {
            Ok(file) => file,
            Err(Error::File(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        let _lock = crate::Locked::try_new(spec_file).map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                Error::Disk("This disk is already in use".into())
            } else {
                Error::File(e)
            }
        })?;
        tx::recover(&dir)?;
        let Some(restored) = tx::read_restored_meta(&dir)? else {
            return Ok(false);
        };
        if let Some(wanted) = retrying_snapshot
            && wanted != restored.snapshot
        {
            return Err(Error::Disk(format!(
                "A restore of snapshot “{0}” stopped before updating the machine's settings. Restore “{0}” again first.",
                restored.snapshot
            )));
        }
        let mut next = library.clone();
        let has_net = |name: &str| library.network(name).is_some();
        let machine =
            next.machines.iter_mut().find(|m| m.id == id).ok_or_else(|| Error::Disk("Missing machine".into()))?;
        restored.hardware.apply_to(&mut machine.config);
        if machine.config.network == boxcraft_model::Network::Named && !has_net(&machine.config.virtual_network) {
            machine.config.network = boxcraft_model::Network::Disconnected;
            machine.config.virtual_network.clear();
        }
        machine.validate_disk()?;
        next.validate()?;
        if next != *library {
            crate::save(path, library, &next)?;
            *library = next;
        } else {
            // Confirm the persisted inventory matches the caller's view before clearing the marker.
            let _guard = crate::hold(path)?;
            if crate::load(path)? != *library {
                return Err(Error::Conflict);
            }
        }
        fs::remove_file(dir.join(tx::RESTORED_META))?;
        os::sync_dir(&dir)?;
        Ok(true)
    }

    /// Create the empty image for the last data disk `next` records, beside the system disk and under
    /// its lease. The image is staged, checked and published without replacing a file, then the
    /// inventory is committed. A failed commit removes the new, still unused image.
    pub fn add_data_disk(path: &Path, previous: &Library, next: &Library, id: MachineId) -> Result<(), Error> {
        let find = |library: &'_ Library| library.machines.iter().find(|m| m.id == id).cloned();
        let (Some(before), Some(new)) = (find(previous), find(next).and_then(|m| m.data_disks.last().cloned())) else {
            return Err(Error::Disk("Missing disk".into()));
        };
        let mut created = None;
        let result = commit_volume(path, previous, next, || {
            let lease = lease_or_grow(path, &before, None)?;
            free_space(&lease.dir, GIB)?;
            let (stage, file) = os::StagedFile::create(&lease.dir, tx::TX_ALLOC_DATA)?;
            drop(file);
            run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
                .args(["create", "-q", "-f", "qcow2"])
                .arg(stage.path())
                .arg(format!("{}G", new.gib)))?;
            private_file(stage.path())?;
            os::restrict(stage.path())?;
            if !inspect(stage.path(), &Disk { id: new.id, gib: new.gib, ..lease.disk.clone() })?.is_empty() {
                return Err(Error::Disk("Unexpected snapshots on the new disk".into()));
            }
            recheck(&lease)?;
            let image = super::data_image(&lease.dir, new.id);
            stage.publish_new(&image)?;
            created = Some(image);
            os::sync_dir(&lease.dir)?;
            Ok(())
        });
        if let (Err(_), Some(image)) = (&result, created) {
            // No inventory names the new image and no guest has written to it.
            let _ = fs::remove_file(image);
        }
        result
    }

    /// Grow a powered-off disk to the capacity `next` records. spec.json takes
    /// the target first and is the journal: until the inventory agrees, every
    /// other lease fails closed and repeating this request finishes the work.
    pub fn grow(path: &Path, previous: &Library, next: &Library, id: MachineId) -> Result<(), Error> {
        let (Some(from), Some(machine)) = (
            previous.machines.iter().find(|m| m.id == id).and_then(|m| m.disk.as_ref()),
            next.machines.iter().find(|m| m.id == id),
        ) else {
            return Err(Error::Disk("Missing disk".into()));
        };
        let target = machine.disk.clone().ok_or_else(|| Error::Disk("Missing disk".into()))?;
        let mut published = false;
        let result = commit_volume(path, previous, next, || {
            let lease = lease_or_grow(path, machine, Some(from.gib))?;
            if lease.disk == target {
                published = true; // an earlier run stopped just before the inventory commit
                return Ok(());
            }
            if !lease.snapshots.is_empty() {
                // Restoring an older snapshot would bring back the smaller capacity.
                return Err(Error::Disk("Delete this disk's snapshots before resizing it".into()));
            }
            // As with snapshots, edit and check a private copy, then replace the image.
            let stage = stage_snapshot(&lease)?;
            inspect(&stage, &lease.disk)?;
            run(boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
                .args(["resize", "-q", "-f", "qcow2"])
                .arg(&stage)
                .arg(format!("{}G", target.gib)))?;
            os::flush(&stage)?;
            if !inspect(&stage, &target)?.is_empty() {
                return Err(Error::Disk("Unexpected snapshot result. Original disk preserved.".into()));
            }
            command(&["check", "-q", "-f", "qcow2"], &stage)?;
            recheck(&lease)?;
            let spec = Spec {
                version: 1,
                machine: id,
                disk: target.clone(),
                code: lease.efi.as_ref().map(|(code, _)| code.to_string_lossy().into_owned()),
                secure_boot: lease.secure_boot,
                #[cfg(target_os = "linux")]
                linked: None,
            };
            let (journal, mut file) = os::StagedFile::create(&lease.dir, tx::TX_SPEC)?;
            file.write_all(&serde_json::to_vec_pretty(&spec)?)?;
            file.sync_all()?;
            // The lease locks the old spec.json inode. Lock its replacement before it takes the name.
            let _relock = crate::Locked::try_new(file.try_clone()?)?;
            drop(file);
            journal.replace(&lease.dir.join(SPEC))?;
            published = true;
            stage.replace(&lease.image)?;
            os::sync_dir(&lease.dir)?;
            Ok(())
        });
        match result {
            Err(error) if published => Err(Error::Disk(format!(
                "{error} The resize is unfinished and the disk stays locked. Reload, then resize it to {} GiB again.",
                target.gib
            ))),
            result => result,
        }
    }

    /// A private copy of an image to edit at the known filename `staged_name`. It is closed, because
    /// qemu-img on Windows cannot open a file this process still holds open for writing, and it is
    /// deleted unless it replaces the target (or swept on the next open if the process is killed).
    fn stage_image_from(
        dir: &Path,
        image: &Path,
        expected_stamp: &FileStamp,
        staged_name: &str,
    ) -> Result<os::StagedFile, Error> {
        free_space(dir, GIB)?;
        let src = private_file(image)?;
        if stamp(&src)? != *expected_stamp {
            return Err(Error::Disk("Disk changed before snapshot preparation. Reload and retry.".into()));
        }
        os::stage_image_as(dir, &src, staged_name)
    }

    fn stage_snapshot(lease: &DiskLease) -> Result<os::StagedFile, Error> {
        stage_image_from(&lease.dir, &lease.image, &lease.stamp, tx::TX_STAGE_SYSTEM)
    }

    fn validate_restore_meta(lease: &DiskLease, name: &str) -> Result<Option<tx::RestoredMeta>, Error> {
        let restored = match tx::read_meta(&lease.dir, name)? {
            Some(meta) => {
                if meta.disk != lease.disk || meta.secure_boot != lease.secure_boot {
                    return Err(Error::Disk(format!(
                        "Snapshot “{name}” was taken with a different disk capacity or Secure Boot setting. Nothing was changed."
                    )));
                }
                if meta.data_disks != lease.data_disks {
                    return Err(Error::Disk(format!(
                        "Snapshot “{name}” was taken with a different data disk topology ({} data disk(s) then, {} now). Match the attached data disks before restoring.",
                        meta.data_disks.len(),
                        lease.data_disks.len()
                    )));
                }
                let mut probe_config = boxcraft_model::Definition {
                    name: "Probe".into(),
                    disk_gib: lease.disk.gib,
                    architecture: lease.disk.architecture,
                    firmware: lease.disk.firmware,
                    secure_boot: lease.secure_boot,
                    ..Default::default()
                };
                meta.hardware.apply_to(&mut probe_config);
                let probe = Machine {
                    id: MachineId::new_v4(),
                    config: probe_config,
                    disk: Some(lease.disk.clone()),
                    forwards: Vec::new(),
                    shares: Vec::new(),
                    data_disks: lease.data_disks.clone(),
                    created: None,
                };
                probe.config.validate().map_err(|e| {
                    Error::Disk(format!(
                        "Snapshot “{name}” has invalid saved hardware settings ({e}). Nothing was changed."
                    ))
                })?;
                probe.validate_disk().map_err(|e| {
                    Error::Disk(format!("Snapshot “{name}” has mismatched disk settings ({e}). Nothing was changed."))
                })?;
                Library { machines: vec![probe], ..Default::default() }.validate().map_err(|e| {
                    Error::Disk(format!(
                        "Snapshot “{name}” has invalid saved storage settings ({e}). Nothing was changed."
                    ))
                })?;
                Some(tx::RestoredMeta { snapshot: name.to_owned(), hardware: meta.hardware })
            }
            None => {
                if !lease.data_disks.is_empty() {
                    return Err(Error::Disk(format!(
                        "Snapshot “{name}” was taken without the attached data disks. Remove the added data disks before restoring it."
                    )));
                }
                None
            }
        };
        for (extra, have) in lease.data_disks.iter().zip(&lease.data_snapshots) {
            if !have.iter().any(|s| s == name) {
                return Err(Error::Disk(format!(
                    "Data disk {} does not contain snapshot “{name}”. Nothing was changed.",
                    extra.id
                )));
            }
        }
        Ok(restored)
    }

    pub(super) fn snapshot(
        lease: &DiskLease,
        name: &str,
        action: SnapshotAction,
        description: Option<&str>,
    ) -> Result<(), Error> {
        #[cfg(not(target_os = "linux"))]
        if lease.native.is_some() {
            return super::native::snapshot(lease, name, action, description);
        }
        validate_name(name)?;
        let mut names = lease.snapshots()?;
        let exists = names.iter().any(|n| n == name);
        let mut restored = None;
        let flag = match action {
            SnapshotAction::Create if exists => {
                return Err(Error::Disk("A snapshot with this name already exists".into()));
            }
            SnapshotAction::Create => {
                if names.len() >= MAX_SNAPSHOTS {
                    return Err(Error::Disk("Snapshot limit reached".into()));
                }
                names.push(name.to_owned());
                "-c"
            }
            _ if !exists => return Err(Error::Disk("Snapshot not found".into())),
            SnapshotAction::Restore => {
                if let Some((_, vars)) = &lease.efi {
                    saved_vars_for(&lease.dir, vars, name)?;
                }
                restored = validate_restore_meta(lease, name)?;
                "-a"
            }
            SnapshotAction::Delete => {
                names.retain(|s| s != name);
                "-d"
            }
        };
        let gone = [name.to_owned()];
        let change = match action {
            SnapshotAction::Create => {
                Change { create: Some(name), create_description: description, ..Default::default() }
            }
            SnapshotAction::Restore => Change { restore: Some(name), ..Default::default() },
            SnapshotAction::Delete => Change { delete: &gone, ..Default::default() },
        };
        edit_snapshots(lease, names, &[(flag, name)], &change, restored)
    }

    pub(super) fn auto_snapshot(lease: &DiskLease, name: &str, keep: usize) -> Result<Vec<String>, Error> {
        validate_name(name)?;
        #[cfg(not(target_os = "linux"))]
        if lease.native.is_some() {
            return super::qemu_only();
        }
        let mut names = lease.snapshots()?;
        if names.iter().any(|n| n == name) {
            return Err(Error::Disk("A snapshot with this name already exists".into()));
        }
        names.push(name.to_owned());
        // The timestamp names sort by age.
        let mut automatic: Vec<String> = names.iter().filter(|n| super::is_automatic(n)).cloned().collect();
        automatic.sort_unstable();
        automatic.truncate(automatic.len().saturating_sub(keep.max(1)));
        names.retain(|n| !automatic.contains(n));
        if names.len() > MAX_SNAPSHOTS {
            return Err(Error::Disk("Snapshot limit reached".into()));
        }
        let mut steps = vec![("-c", name)];
        steps.extend(automatic.iter().map(|old| ("-d", old.as_str())));
        edit_snapshots(
            lease,
            names,
            &steps,
            &Change { create: Some(name), delete: &automatic, ..Default::default() },
            None,
        )?;
        Ok(automatic)
    }

    pub(super) fn rename_snapshot(lease: &DiskLease, from: &str, to: &str) -> Result<(), Error> {
        // validate_name rejects ':', so the parked current disk cannot collide with a user's name.
        const PARK: &str = "boxcraft:rename";
        #[cfg(not(target_os = "linux"))]
        if lease.native.is_some() {
            return super::native::rename_snapshot(lease, from, to);
        }
        validate_name(to)?;
        let mut names = lease.snapshots()?;
        if names.iter().any(|n| n == to) {
            return Err(Error::Disk("A snapshot with this name already exists".into()));
        }
        // Saving the point again keeps its disk but would silently drop a running guest's memory.
        let info: serde_json::Value =
            serde_json::from_slice(&command(&["info", "--output=json", "-f", "qcow2"], &lease.image)?)?;
        if info["snapshots"].as_array().into_iter().flatten().any(|s| s["name"] == from && s["vm-state-size"] != 0) {
            return Err(Error::Disk(
                "This snapshot holds memory, which renaming would discard. Take a new snapshot instead.".into(),
            ));
        }
        let old = names.iter_mut().find(|n| *n == from).ok_or_else(|| Error::Disk("Snapshot not found".into()))?;
        *old = to.to_owned();
        // qemu-img cannot rename an internal snapshot. On the staged copy, park the current disk,
        // save the old point again under the new name, then put the current disk back.
        let steps = [("-c", PARK), ("-a", from), ("-c", to), ("-d", from), ("-a", PARK), ("-d", PARK)];
        edit_snapshots(lease, names, &steps, &Change { rename: Some((from, to)), ..Default::default() }, None)
    }

    fn data_disk_plan<'a>(
        have: &[String],
        steps: &[(&'a str, &'a str)],
        change: &Change<'a>,
    ) -> (Vec<(&'a str, &'a str)>, Vec<String>) {
        const PARK: &str = "boxcraft:rename";
        let mut expected = have.to_vec();
        if let Some((from, to)) = change.rename {
            if let Some(pos) = expected.iter().position(|s| s == from) {
                expected[pos] = to.to_owned();
                let ops = vec![("-c", PARK), ("-a", from), ("-c", to), ("-d", from), ("-a", PARK), ("-d", PARK)];
                return (ops, expected);
            }
            return (Vec::new(), expected);
        }
        let mut ops = Vec::new();
        for &(flag, target) in steps {
            match flag {
                "-c" => {
                    expected.push(target.to_owned());
                    ops.push((flag, target));
                }
                "-a" => ops.push((flag, target)),
                "-d" if expected.iter().any(|s| s == target) => {
                    expected.retain(|s| s != target);
                    ops.push((flag, target));
                }
                _ => {}
            }
        }
        (ops, expected)
    }

    /// Copy `from` to a deterministic staging file `staged` inside `dir` and flush it.
    fn stage_file_copy(dir: &Path, from: &Path, staged: &str) -> Result<(), Error> {
        let (stage, file) = os::StagedFile::create(dir, tx::TX_COPY_TMP)?;
        os::copy_image(dir, &private_file(from)?, &file)?;
        file.sync_all()?;
        drop(file);
        stage.replace(&dir.join(staged))?;
        Ok(())
    }

    /// Run qemu-img snapshot steps across private copies of the system disk and every affected
    /// data disk, verify every copy, and publish the whole group atomically through [`tx::commit`].
    fn edit_snapshots(
        lease: &DiskLease,
        mut names: Vec<String>,
        steps: &[(&str, &str)],
        change: &Change,
        restored: Option<tx::RestoredMeta>,
    ) -> Result<(), Error> {
        let mut tree_prepared = false;
        let result = (|| -> Result<(), Error> {
            // Never run an in-place snapshot operation on a published image.
            // Keep the metadata lease through validation, journal commit and directory flush.
            let stage_sys = stage_snapshot(lease)?;
            if inspect(&stage_sys, &lease.disk)? != lease.snapshots {
                return Err(Error::Disk("Snapshot list changed. Original disk preserved.".into()));
            }
            for (flag, name) in steps {
                snapshot_command(flag, name, &stage_sys)?;
            }
            os::flush(&stage_sys)?;
            let mut actual_sys = inspect(&stage_sys, &lease.disk)?;
            names.sort_unstable();
            actual_sys.sort_unstable();
            if actual_sys != names {
                return Err(Error::Disk("Unexpected snapshot result. Original disk preserved.".into()));
            }
            command(&["check", "-q", "-f", "qcow2"], &stage_sys)?;

            let mut staged_data = Vec::new();
            for (((extra, path), expected_stamp), have) in
                lease.data_disks.iter().zip(&lease.data).zip(&lease.data_stamps).zip(&lease.data_snapshots)
            {
                let (data_steps, mut expected_data) = data_disk_plan(have, steps, change);
                if data_steps.is_empty() {
                    continue;
                }
                let identity = Disk { id: extra.id, gib: extra.gib, ..lease.disk.clone() };
                let stage_data = stage_image_from(&lease.dir, path, expected_stamp, &tx::tx_stage_data_name(extra.id))?;
                if inspect(&stage_data, &identity)? != *have {
                    return Err(Error::Disk("Data disk snapshot list changed. Original disks preserved.".into()));
                }
                for (flag, name) in &data_steps {
                    snapshot_command(flag, name, &stage_data)?;
                }
                os::flush(&stage_data)?;
                let mut actual_data = inspect(&stage_data, &identity)?;
                expected_data.sort_unstable();
                actual_data.sort_unstable();
                if actual_data != expected_data {
                    return Err(Error::Disk("Unexpected data disk snapshot result. Original disks preserved.".into()));
                }
                command(&["check", "-q", "-f", "qcow2"], &stage_data)?;
                staged_data.push((extra.id, stage_data));
            }

            recheck(lease)?;

            stage_sys.replace(&lease.dir.join(tx::TX_SYSTEM))?;
            let mut replacements = Vec::new();
            let mut deletions = Vec::new();

            for (extra_id, stage_data) in staged_data {
                let staged_name = tx::tx_data_name(extra_id);
                stage_data.replace(&lease.dir.join(&staged_name))?;
                replacements.push((staged_name, tx::data_rel_name(extra_id)));
            }

            if let Some(created) = change.create {
                let meta = tx::SnapshotMeta {
                    version: 1,
                    disk: lease.disk.clone(),
                    data_disks: lease.data_disks.clone(),
                    secure_boot: lease.secure_boot,
                    hardware: lease.hardware.clone(),
                };
                tx::stage_meta_file(&lease.dir, &meta)?;
                replacements.push((tx::TX_SAVE_META.to_owned(), tx::saved_meta_rel(created)));
                if let Some((_, vars)) = &lease.efi {
                    stage_file_copy(&lease.dir, vars, tx::TX_SAVE_VARS)?;
                    replacements.push((tx::TX_SAVE_VARS.to_owned(), tx::saved_vars_rel(created)));
                }
            }

            if let Some((from, to)) = change.rename {
                let old_meta = tx::saved_meta_path(&lease.dir, from);
                if tx::ensure_private_subdir(&lease.dir, tx::SNAPSHOT_META, false)? && tx::lstat_exists(&old_meta)? {
                    stage_file_copy(&lease.dir, &old_meta, tx::TX_SAVE_META)?;
                    replacements.push((tx::TX_SAVE_META.to_owned(), tx::saved_meta_rel(to)));
                    deletions.push(tx::saved_meta_rel(from));
                }
                let old_vars = saved_vars(&lease.dir, from);
                if lease.efi.is_some()
                    && tx::ensure_private_subdir(&lease.dir, SNAPSHOT_VARS, false)?
                    && tx::lstat_exists(&old_vars)?
                {
                    stage_file_copy(&lease.dir, &old_vars, tx::TX_SAVE_VARS)?;
                    replacements.push((tx::TX_SAVE_VARS.to_owned(), tx::saved_vars_rel(to)));
                    deletions.push(tx::saved_vars_rel(from));
                }
            }

            if let (Some(restoring), Some((_, vars))) = (change.restore, &lease.efi) {
                let saved = saved_vars_for(&lease.dir, vars, restoring)?;
                stage_file_copy(&lease.dir, &saved, tx::TX_VARS)?;
                replacements.push((tx::TX_VARS.to_owned(), VARS.to_owned()));
            }

            for deleted in change.delete {
                deletions.push(tx::saved_meta_rel(deleted));
                if lease.efi.is_some() {
                    deletions.push(tx::saved_vars_rel(deleted));
                }
            }

            let plan = tree::prepare_offline(&lease.dir, &lease.snapshots, change)?;
            tree_prepared = true;
            let journal = tx::Journal::from_change(
                lease.snapshots.clone(),
                names,
                change,
                plan,
                replacements,
                deletions,
                restored,
            );
            tx::commit(&lease.dir, &lease.image, &journal)
        })();
        if result.is_err() {
            // Leave tree reconciliation to journal recovery once the journal is on disk so a
            // post-commit failure cannot undo a committed rename before roll-forward runs.
            if !lease.dir.join(tx::SNAPSHOT_TX).exists() && (tree_prepared || change.create_description.is_none()) {
                tree::failed(&lease.dir, &lease.snapshots, change);
            }
            let _ = tx::recover(&lease.dir);
        }
        result
    }

    /// Where the variables file saved with snapshot `name` is kept.
    pub(super) fn saved_vars(dir: &Path, name: &str) -> PathBuf {
        let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
        dir.join(SNAPSHOT_VARS).join(format!("{hex}.fd"))
    }

    /// The variables file saved with snapshot `name`. A snapshot made by hand with qemu-img has none,
    /// and restoring its disk alone would pair it with the variables of another moment.
    pub(super) fn saved_vars_for(dir: &Path, vars: &Path, name: &str) -> Result<PathBuf, Error> {
        if !tx::ensure_private_subdir(dir, SNAPSHOT_VARS, false)? {
            return Err(Error::Disk(
                "This snapshot has no saved UEFI variables, so restoring it would pair its disk with variables from another moment. Nothing was changed.".into(),
            ));
        }
        let saved = saved_vars(dir, name);
        let size = private_file(vars)?.metadata()?.len();
        match private_file(&saved) {
            Ok(file) if file.metadata()?.len() == size => Ok(saved),
            _ => Err(Error::Disk(
                "This snapshot has no saved UEFI variables, so restoring it would pair its disk with variables from another moment. Nothing was changed.".into(),
            )),
        }
    }

    /// Copy `from` over `to` through a private staging file beside `to`. The copy keeps the file's
    /// holes, since an Arm64 variables file is 64 MiB of mostly nothing.
    pub(super) fn copy_vars(from: &Path, to: &Path) -> Result<(), Error> {
        let folder = to.parent().ok_or_else(|| Error::Disk("Missing machine folder".into()))?;
        let (stage, file) = os::StagedFile::create(folder, tx::TX_VARS_STAGE)?;
        os::copy_image(folder, &private_file(from)?, &file)?;
        file.sync_all()?;
        drop(file);
        stage.replace(to)?;
        Ok(os::sync_dir(folder)?)
    }

    /// Finish or undo a restore that stopped between its two files. When the image is no longer the
    /// one the journal names, the restored image was published, so its variables go in place too.
    /// Otherwise the image is the old one and keeps the variables it had. Changes nothing when no
    /// restore was under way.
    fn finish_restore(dir: &Path, vars: &Path, image: &Path) -> Result<(), Error> {
        let (journal, staged) = (dir.join(RESTORE_JOURNAL), dir.join(RESTORING_VARS));
        let replaced: Option<FileStamp> = match fs::read(&journal) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let published = match &replaced {
            Some(replaced) => stamp(&private_file(image)?)? != *replaced,
            None => false,
        };
        let staged_exists = staged.try_exists()?;
        if replaced.is_none() && !staged_exists {
            return Ok(());
        }
        if staged_exists {
            if published {
                private_file(&staged)?;
                fs::rename(&staged, vars)?;
            } else {
                fs::remove_file(&staged)?;
            }
        }
        os::sync_dir(dir)?;
        if replaced.is_some() {
            fs::remove_file(&journal)?;
            os::sync_dir(dir)?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::{Error, Library, Machine, MachineId, commit_volume, fs};
        use boxcraft_model::Definition;

        /// A restore replaces the image, then the variables file. Whatever point it stopped at, the
        /// next lease leaves the image and the variables from the same moment.
        #[test]
        fn an_interrupted_restore_never_leaves_a_disk_with_variables_from_another_moment() {
            use super::{RESTORE_JOURNAL, RESTORING_VARS, finish_restore, os, stamp};
            use std::io::Write;
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path();
            let (image, vars) = (dir.join("disk.qcow2"), dir.join("vars.fd"));
            let write = |path: &std::path::Path, bytes: &[u8]| {
                let _ = fs::remove_file(path);
                os::create_new(path).unwrap().write_all(bytes).unwrap();
            };
            // Stopped before the image was published: the old disk keeps its variables.
            write(&image, b"now");
            write(&vars, b"vars now");
            write(&dir.join(RESTORING_VARS), b"vars then");
            let journal = serde_json::to_vec(&stamp(&fs::File::open(&image).unwrap()).unwrap()).unwrap();
            write(&dir.join(RESTORE_JOURNAL), &journal);
            finish_restore(dir, &vars, &image).unwrap();
            assert_eq!(fs::read(&vars).unwrap(), b"vars now");
            assert!(!dir.join(RESTORING_VARS).exists() && !dir.join(RESTORE_JOURNAL).exists());
            // Stopped after the restored image took the old one's name: its variables follow it.
            write(&dir.join(RESTORING_VARS), b"vars then");
            write(&dir.join(RESTORE_JOURNAL), &journal);
            write(&dir.join("staged"), b"then");
            fs::rename(dir.join("staged"), &image).unwrap();
            finish_restore(dir, &vars, &image).unwrap();
            assert_eq!(fs::read(&vars).unwrap(), b"vars then");
            assert!(!dir.join(RESTORING_VARS).exists() && !dir.join(RESTORE_JOURNAL).exists());
            // With no restore under way nothing changes.
            finish_restore(dir, &vars, &image).unwrap();
            assert_eq!(fs::read(&vars).unwrap(), b"vars then");
        }

        /// A snapshot made by hand with qemu-img has no saved variables, so its disk is never restored alone.
        #[test]
        fn a_snapshot_without_saved_variables_is_not_restored() {
            use super::{SNAPSHOT_VARS, os, saved_vars, saved_vars_for};
            use std::io::Write;
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path();
            let vars = dir.join("vars.fd");
            os::create_new(&vars).unwrap().write_all(b"variables").unwrap();
            assert!(saved_vars_for(dir, &vars, "Manual").is_err());
            os::create_dir(&dir.join(SNAPSHOT_VARS)).unwrap();
            os::create_new(&saved_vars(dir, "Short")).unwrap().write_all(b"var").unwrap();
            assert!(saved_vars_for(dir, &vars, "Short").is_err(), "a file of another size is not this firmware's");
            os::create_new(&saved_vars(dir, "Taken")).unwrap().write_all(b"VARIABLES").unwrap();
            assert_eq!(saved_vars_for(dir, &vars, "Taken").unwrap(), saved_vars(dir, "Taken"));
            assert_ne!(saved_vars(dir, "a b"), saved_vars(dir, "a_b"));
        }

        #[test]
        fn external_inventory_change_after_directory_publication_survives() {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("lab.json");
            let external = temp.path().join("external.json");
            let before = Library::default();
            let changed = Library {
                machines: vec![Machine {
                    id: MachineId::new_v4(),
                    config: Definition { name: "Other".into(), ..Default::default() },
                    disk: None,
                    forwards: vec![],
                    shares: vec![],
                    data_disks: vec![],
                    created: None,
                }],
                ..Default::default()
            };
            crate::save(&path, &before, &before).unwrap();
            crate::save(&external, &before, &changed).unwrap();
            let stage = tempfile::tempdir_in(temp.path()).unwrap();
            fs::write(stage.path().join("spec.json"), b"pending").unwrap();
            let published = temp.path().join("published");
            let result = commit_volume(&path, &before, &before, || {
                fs::rename(stage.path(), &published)?;
                // A non-BoxCraft writer ignores the advisory inventory lock.
                fs::rename(&external, &path)?;
                Ok(())
            });
            assert!(matches!(result, Err(Error::Conflict)));
            assert_eq!(crate::load(&path).unwrap(), changed);
            assert_eq!(fs::read(published.join("spec.json")).unwrap(), b"pending");
            crate::save(&path, &changed, &changed).unwrap(); // the inventory lock was released
        }

        #[cfg(unix)]
        #[test]
        fn a_folder_a_session_ran_in_can_be_deleted_and_a_foreign_entry_is_named() {
            let session_entries = |dir: &std::path::Path, _: bool, _: &[std::path::PathBuf]| {
                crate::storage::folder::check(dir, crate::storage::Engine::Qemu, false)
            };
            use std::os::unix::net::UnixListener;
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path();
            // What a stopped QEMU session leaves beside the disk, as a start and a power off write it.
            for name in ["disk.qcow2", "spec.json", "runtime.json", "launch.json", "boxcraft.log"] {
                fs::write(dir.join(name), b"{}").unwrap();
            }
            for name in ["startup.lock", "command.lock", "console.lock", "agent.lock"] {
                fs::write(dir.join(name), b"").unwrap();
            }
            let sockets =
                ["display", "monitor", "commands", "agent"].map(|name| UnixListener::bind(dir.join(name)).unwrap());
            session_entries(dir, false, &[]).unwrap();
            drop(sockets);
            session_entries(dir, false, &[]).unwrap();
            let refused = |name: &str| {
                let Err(Error::Disk(message)) = session_entries(dir, false, &[]) else { panic!("{name} was accepted") };
                assert!(message.contains(name), "{message}");
            };
            // Someone else's file, and BoxCraft's own names in a form it never writes.
            fs::write(dir.join("notes.txt"), b"mine").unwrap();
            refused("notes.txt");
            fs::remove_file(dir.join("notes.txt")).unwrap();
            let outside = tempfile::NamedTempFile::new().unwrap();
            fs::remove_file(dir.join("launch.json")).unwrap();
            std::os::unix::fs::symlink(outside.path(), dir.join("launch.json")).unwrap();
            refused("launch.json");
            fs::remove_file(dir.join("launch.json")).unwrap();
            fs::hard_link(dir.join("runtime.json"), dir.join("launch.json")).unwrap();
            assert!(session_entries(dir, false, &[]).is_err());
            fs::remove_file(dir.join("launch.json")).unwrap();
            fs::remove_file(dir.join("display")).unwrap();
            fs::write(dir.join("display"), b"not a socket").unwrap();
            refused("display");
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn linked_raw_disk_refuses_ordinary_leases_mutation_and_replacement() {
            use super::{
                LinkedBase, delete_unlisted, grow, hold_linked_for_edit, import_linked_disk, lease, linked_source,
                linked_start,
            };
            if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
                eprintln!("qemu-img is not installed; disk-tool fixture unavailable");
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            let library = temp.path().join("lab.json");
            let (before, after, id) = super::super::tests::fixture(&library);
            let original = temp.path().join("original.raw");
            let data = [0x35; 2 * 512];
            fs::write(&original, data).unwrap();
            import_linked_disk(&library, &before, &after, id, LinkedBase::open(&original).unwrap()).unwrap();
            let machine = &after.machines[0];
            assert_eq!(linked_source(&library, id).unwrap(), Some(original.canonicalize().unwrap()));
            assert_eq!(linked_source(&library, MachineId::new_v4()).unwrap(), None);
            let edit_hold = hold_linked_for_edit(&library, machine).unwrap();
            assert!(linked_start(&library, machine).is_err(), "cannot start while an edit holds spec.json");
            assert!(hold_linked_for_edit(&library, machine).is_err(), "a second edit cannot lock spec.json");
            drop(edit_hold);
            let open = linked_start(&library, machine).unwrap();
            assert_eq!(open.base.path(), original.canonicalize().unwrap());
            use std::io::Read;
            let mut handle = open.base.open_handle().unwrap();
            let mut bytes = Vec::new();
            handle.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, data);
            assert!(linked_start(&library, machine).is_err(), "a second process may not start the same overlay");
            assert!(hold_linked_for_edit(&library, machine).is_err(), "cannot edit while linked start holds lock");
            drop(open);
            assert!(lease(&library, machine).unwrap_err().to_string().contains("read-only"));
            let mut larger = after.clone();
            larger.machines[0].config.disk_gib = 2;
            larger.machines[0].disk.as_mut().unwrap().gib = 2;
            assert!(grow(&library, &after, &larger, id).unwrap_err().to_string().contains("read-only"));
            assert_eq!(crate::load(&library).unwrap(), after);
            // Replacing a path with the exact same bytes is still a different file.
            let retained = temp.path().join("retained.raw");
            fs::rename(&original, &retained).unwrap();
            fs::write(&original, data).unwrap();
            assert!(linked_start(&library, machine).is_err());
            let empty = super::Library::default();
            crate::save(&library, &after, &empty).unwrap();
            let deleted = delete_unlisted(&library, &empty, id).unwrap();
            assert!(!deleted.path.exists());
            assert_eq!(fs::read(&original).unwrap(), data);
            assert_eq!(fs::read(&retained).unwrap(), data);
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn linked_import_rejects_oversized_spec_before_publish_and_gives_valid_recovery_hint() {
            use super::{LinkedBase, directory, import_linked_disk};
            if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
                eprintln!("qemu-img is not installed; disk-tool fixture unavailable");
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            // Build a valid path below Linux's 4096-byte PATH_MAX (~3850 bytes) whose serialized
            // `Spec` JSON exceeds MAX_SPEC_BYTES (4096).
            let mut deep = temp.path().to_path_buf();
            let seg = "a".repeat(200);
            while deep.as_os_str().len() + 220 < 3950 {
                deep.push(&seg);
            }
            fs::create_dir_all(&deep).unwrap();
            let raw = deep.join("oversized.raw");
            fs::write(&raw, [0; 512]).unwrap();
            let library = temp.path().join("oversized.json");
            let (before, after, id) = super::super::tests::fixture(&library);
            let err = import_linked_disk(&library, &before, &after, id, LinkedBase::open(&raw).unwrap())
                .unwrap_err()
                .to_string();
            assert!(err.contains("4096-byte limit"), "{err}");
            assert!(!directory(&library, id).unwrap().exists(), "no directory published on oversized spec");
            assert_eq!(crate::load(&library).unwrap(), before, "inventory left unchanged");
            // Make the library's parent directory read-only while `.machines` stays writable so
            // publication succeeds and the inventory write fails afterward; verify the recovery hint.
            use std::os::unix::fs::PermissionsExt;
            let parent = temp.path().join("locked");
            fs::create_dir(&parent).unwrap();
            let library = parent.join("conflict.json");
            let (before, after, id) = super::super::tests::fixture(&library);
            let machines = super::directory(&library, id).unwrap().parent().unwrap().to_path_buf();
            fs::create_dir(&machines).unwrap();
            fs::set_permissions(&machines, fs::Permissions::from_mode(0o700)).unwrap();
            let raw = temp.path().join("conflict.raw");
            fs::write(&raw, [0; 512]).unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();
            let enforced = fs::OpenOptions::new().write(true).create_new(true).open(parent.join(".probe")).is_err();
            let _ = fs::remove_file(parent.join(".probe"));
            let result = import_linked_disk(&library, &before, &after, id, LinkedBase::open(&raw).unwrap());
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
            if enforced {
                let err = result.expect_err("read-only library parent must fail inventory write").to_string();
                assert!(err.contains(&format!("kept-disks --restore {id} --name")), "{err}");
                assert!(!err.contains("--recover"), "{err}");
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn linked_base_never_accepts_a_library_disk_or_an_external_alias() {
            use std::os::unix::fs::symlink;
            let temp = tempfile::tempdir().unwrap();
            let original = temp.path().join("some.raw");
            fs::write(&original, [0; 512]).unwrap();
            let symlink_path = temp.path().join("alias.raw");
            symlink(&original, &symlink_path).unwrap();
            assert!(super::LinkedBase::open(&symlink_path).is_err());
            let inside = temp.path().join("lab.json.machines");
            fs::create_dir(&inside).unwrap();
            let managed = inside.join("disk.raw");
            fs::write(&managed, [0; 512]).unwrap();
            assert!(super::LinkedBase::open(&managed).is_err());
            let hardlink_path = temp.path().join("hard.raw");
            fs::hard_link(&original, &hardlink_path).unwrap();
            assert!(super::LinkedBase::open(&original).is_err());
        }

        #[test]
        fn reflink_clone_only_accepts_plain_standalone_qcow2_headers() {
            let mut header = [0; 104];
            header[..8].copy_from_slice(b"QFI\xfb\x00\x00\x00\x03");
            assert!(super::plain_clone_header(&header));
            for offset in [8, 19, 35, 63, 71, 79, 87, 95] {
                header[offset] = 1;
                assert!(!super::plain_clone_header(&header), "feature byte {offset}");
                header[offset] = 0;
            }
        }

        #[test]
        fn full_history_clone_header_allows_snapshots_and_rejects_backing_or_external_files() {
            let mut header = [0; 104];
            header[..8].copy_from_slice(b"QFI\xfb\x00\x00\x00\x03");
            assert!(super::full_history_clone_header(&header));
            // Internal snapshots, compatible features, autoclear features and compression/extended-L2 are allowed.
            for (offset, val) in [(63, 2), (71, 0x10), (79, 0x08), (79, 0x10), (87, 1), (95, 1)] {
                header[offset] = val;
                assert!(super::full_history_clone_header(&header), "allowed byte {offset}={val}");
                header[offset] = 0;
            }
            // Backing file, encryption, dirty, corrupt, external data file and unknown incompatible flags are refused.
            for (offset, val) in [(8, 1), (19, 1), (35, 1), (79, 0x01), (79, 0x02), (79, 0x04), (79, 0x20)] {
                header[offset] = val;
                assert!(!super::full_history_clone_header(&header), "forbidden byte {offset}={val}");
                header[offset] = 0;
            }
        }

        #[test]
        fn reflink_clone_does_not_copy_snapshot_history_or_modify_the_source() {
            use super::{SnapshotAction, allocate, command, inspect, lease, try_fast_clone};
            // This is a disk-tool test, not a hardware virtualization test.
            // Linux CI and coverage install qemu-utils; on a contributor's
            // machine without qemu-img explicitly report the unavailable fixture.
            if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
                eprintln!("qemu-img is not installed; disk-tool fixture unavailable");
                return;
            }
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("lab.json");
            let (before, after, id) = super::super::tests::fixture(&path);
            allocate(&path, &before, &after, id).unwrap();
            let source = lease(&path, &after.machines[0]).unwrap();
            let image = temp.path().join("copy.qcow2");
            if try_fast_clone(temp.path(), &image, &source).unwrap() {
                eprintln!("filesystem reflink clone succeeded");
                command(&["check", "-q", "-f", "qcow2"], &image).unwrap();
                super::run(
                    boxcraft_model::tools::command(boxcraft_model::tools::Tool::QemuImg)
                        .args(["compare", "-q", "-f", "qcow2", "-F", "qcow2"])
                        .arg(&source.image)
                        .arg(&image),
                )
                .unwrap();
                super::snapshot_command("-c", "Child", &image).unwrap();
                assert_eq!(inspect(&image, &source.disk).unwrap(), ["Child"]);
                assert!(inspect(&source.image, &source.disk).unwrap().is_empty());
                fs::remove_file(&image).unwrap();
            } else {
                assert!(!image.exists());
            }

            // A non-BoxCraft writer could ignore the lease. An altered source
            // must not produce a destination, even on a reflink filesystem.
            let writer = fs::OpenOptions::new().write(true).open(&source.image).unwrap();
            let original_length = writer.metadata().unwrap().len();
            writer.set_len(original_length + 512).unwrap();
            assert!(try_fast_clone(temp.path(), &image, &source).unwrap_err().to_string().contains("changed"));
            assert!(!image.exists());
            writer.set_len(original_length).unwrap();
            drop(writer);
            drop(source);

            let source = lease(&path, &after.machines[0]).unwrap();
            source.snapshot("Parent", SnapshotAction::Create).unwrap();
            let source = lease(&path, &after.machines[0]).unwrap();
            assert!(!try_fast_clone(temp.path(), &image, &source).unwrap());
            assert!(!image.exists());

            // The normal copy operation still produces a standalone disk
            // when the fast path is refused for a snapshot-bearing source.
            let mut cloned = after.clone();
            let id = MachineId::new_v4();
            let mut copy = after.machines[0].clone();
            copy.id = id;
            copy.config.name = "Independent copy".into();
            copy.disk.as_mut().unwrap().id = MachineId::new_v4();
            cloned.machines.push(copy);
            super::copy_disk(&path, &after, &cloned, id, &source).unwrap();
            assert_eq!(source.snapshots().unwrap(), ["Parent"]);
            assert!(lease(&path, &cloned.machines[1]).unwrap().snapshots().unwrap().is_empty());
        }

        #[cfg(unix)]
        #[test]
        #[ignore = "requires a local sparse filesystem with SEEK_DATA and 1 GiB free"]
        fn fallback_preserves_holes_and_data_at_distant_offsets() {
            use super::{GIB, os::sparse_copy};
            use std::os::unix::fs::{FileExt, MetadataExt};
            let temp = tempfile::tempdir().unwrap();
            let src = tempfile::tempfile_in(temp.path()).unwrap();
            let dst = tempfile::tempfile_in(temp.path()).unwrap();
            src.set_len(2 * GIB).unwrap();
            let offsets = [0, 256 * 1024 - 1, GIB + 137, 2 * GIB - 1024 * 1024];
            for at in offsets {
                src.write_all_at(b"marker", at).unwrap();
            }
            sparse_copy(temp.path(), &src, &dst).unwrap();
            let md = dst.metadata().unwrap();
            assert_eq!(md.len(), 2 * GIB);
            assert!(md.blocks() * 512 < 4 * 1024 * 1024);
            let mut bytes = [0; 6];
            for at in offsets {
                dst.read_exact_at(&mut bytes, at).unwrap();
                assert_eq!(&bytes, b"marker");
            }
            for at in [GIB, 2 * GIB - 6] {
                dst.read_exact_at(&mut bytes, at).unwrap();
                assert_eq!(bytes, [0; 6]);
            }
        }

        #[test]
        fn removal_lock_probe_skips_damaged_and_non_standalone_images_and_detects_in_use_errors() {
            use super::{
                Error, IMAGE, IN_USE, check_qemu_images_unlocked, is_standalone_qcow2_header, os,
                probe_result_is_in_use,
            };
            use std::io::Write;
            let mut valid_header = [0u8; 104];
            valid_header[..8].copy_from_slice(b"QFI\xfb\x00\x00\x00\x03");
            assert!(is_standalone_qcow2_header(&valid_header));
            let mut backed_header = valid_header;
            backed_header[15] = 1;
            assert!(!is_standalone_qcow2_header(&backed_header));
            let mut incompat_header = valid_header;
            incompat_header[79] = 4;
            assert!(!is_standalone_qcow2_header(&incompat_header));

            assert!(probe_result_is_in_use(&Err(Error::Disk(IN_USE.into()))));
            assert!(!probe_result_is_in_use(&Err(Error::Disk("Image is not in qcow2 format".into()))));
            assert!(!probe_result_is_in_use(&Ok(Vec::new())));

            let dir = tempfile::tempdir().unwrap();
            os::create_new(&dir.path().join(IMAGE)).unwrap().write_all(b"corrupt").unwrap();
            os::create_new(&dir.path().join("data-00000000-0000-0000-0000-000000000001.qcow2"))
                .unwrap()
                .write_all(&backed_header)
                .unwrap();
            os::create_new(&dir.path().join("notes.txt")).unwrap().write_all(b"ignored").unwrap();
            check_qemu_images_unlocked(dir.path(), "Nothing was deleted.").unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::validate_name;

    /// A 1 GiB BIOS machine in a new library, before its disk exists.
    #[cfg(qcow_store)]
    pub(super) fn fixture(path: &std::path::Path) -> (super::Library, super::Library, super::MachineId) {
        use boxcraft_model::{Architecture, Firmware};
        fixture_with(path, Architecture::X86_64, Firmware::Bios)
    }

    #[cfg(qcow_store)]
    fn fixture_with(
        path: &std::path::Path,
        architecture: boxcraft_model::Architecture,
        firmware: boxcraft_model::Firmware,
    ) -> (super::Library, super::Library, super::MachineId) {
        use boxcraft_model::Definition;
        let id = super::MachineId::new_v4();
        let machine = super::Machine {
            id,
            config: Definition { name: "Lab".into(), disk_gib: 1, architecture, firmware, ..Default::default() },
            disk: None,
            forwards: vec![],
            shares: vec![],
            data_disks: vec![],
            created: None,
        };
        let before = super::Library { machines: vec![machine.clone()], ..Default::default() };
        let disk = super::Disk { id: super::MachineId::new_v4(), gib: 1, architecture, firmware };
        let after =
            super::Library { machines: vec![super::Machine { disk: Some(disk), ..machine }], ..Default::default() };
        crate::save(path, &super::Library::default(), &before).unwrap();
        (before, after, id)
    }

    #[cfg(qcow_store)]
    #[test]
    fn the_engine_of_a_disk_is_read_from_its_folder() {
        use super::{Engine, engine, os};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let (_, _, id) = fixture(&path);
        assert_eq!(engine(&path, id).unwrap(), None, "no folder, no disk");
        let dir = super::directory(&path, id).unwrap();
        os::create_dir(dir.parent().unwrap()).unwrap();
        os::create_dir(&dir).unwrap();
        assert_eq!(engine(&path, id).unwrap(), None, "an empty folder holds no disk");
        std::fs::write(dir.join("spec.json"), b"{}").unwrap();
        assert_eq!(engine(&path, id).unwrap(), Some(Engine::Qemu));
        // The host's own engine keeps a disk it made, whatever else is in the folder.
        #[cfg(target_os = "macos")]
        std::fs::write(dir.join("apple-disk.json"), b"{}").unwrap();
        #[cfg(target_os = "windows")]
        std::fs::write(dir.join("hyperv-disk.json"), b"{}").unwrap();
        let native = if cfg!(target_os = "macos") {
            Engine::Apple
        } else if cfg!(target_os = "windows") {
            Engine::HyperV
        } else {
            Engine::Qemu
        };
        assert_eq!(engine(&path, id).unwrap(), Some(native));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), if native == Engine::Qemu { 1 } else { 2 }, "read only");
    }

    /// A disposable run's overlays are made beside the disk and removed whole, and nothing foreign is followed.
    #[cfg(all(qcow_store, unix))]
    #[test]
    #[ignore = "requires qemu-img"]
    fn disposable_overlays_leave_the_disk_alone_and_a_foreign_entry_is_refused() {
        use super::{DISPOSABLE_SYSTEM, DISPOSABLE_VARS, allocate, clean_disposable, lease, prepare_disposable};
        use boxcraft_model::{Architecture, Firmware};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let architecture = if cfg!(target_arch = "aarch64") { Architecture::Aarch64 } else { Architecture::X86_64 };
        let (before, after, id) = fixture_with(&path, architecture, Firmware::Uefi);
        allocate(&path, &before, &after, id).unwrap();
        let held = lease(&path, &after.machines[0]).unwrap();
        let vars = held.efi.clone().unwrap().1;
        let kept = (std::fs::read(&held.image).unwrap(), std::fs::read(&vars).unwrap());
        let overlays = prepare_disposable(&held).unwrap();
        assert_eq!(overlays.image, held.dir.join(DISPOSABLE_SYSTEM));
        let private = overlays.efi.unwrap().1;
        assert_eq!(private, held.dir.join(DISPOSABLE_VARS));
        // The guest's firmware writes its copy, never the machine's variables.
        assert_ne!(private, vars);
        assert_eq!(std::fs::read(&private).unwrap(), kept.1);
        assert!(clean_disposable(&held.dir).unwrap());
        assert!(!clean_disposable(&held.dir).unwrap(), "nothing is left to remove");
        assert!(!overlays.image.exists() && !private.exists());
        // A link planted under an overlay's name is neither written through nor deleted.
        let outside = temp.path().join("outside");
        std::fs::write(&outside, b"mine").unwrap();
        std::os::unix::fs::symlink(&outside, held.dir.join(DISPOSABLE_SYSTEM)).unwrap();
        assert!(prepare_disposable(&held).is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"mine");
        std::fs::remove_file(held.dir.join(DISPOSABLE_SYSTEM)).unwrap();
        assert_eq!((std::fs::read(&held.image).unwrap(), std::fs::read(&vars).unwrap()), kept);
    }

    /// The snapshot tree over the real qemu-img: the record is written around each published image.
    #[cfg(qcow_store)]
    #[test]
    #[ignore = "requires qemu-img"]
    fn a_qcow2_snapshot_tree_follows_restores_deletes_renames_pruning_and_hand_made_snapshots() {
        use super::{SnapshotAction, allocate, lease};
        let temp = tempfile::Builder::new().prefix("boxcraft, snapshots ").tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let (before, after, id) = fixture(&path);
        allocate(&path, &before, &after, id).unwrap();
        let open = || lease(&path, &after.machines[0]).unwrap();
        let shape = || {
            let tree = open().snapshot_tree().unwrap();
            let parent = |parent: &Option<String>, known: bool| match parent {
                Some(name) => name.clone(),
                None if known => "-".into(),
                None => "?".into(),
            };
            let mut parts: Vec<String> =
                tree.nodes.iter().map(|n| format!("{}<{}", n.name, parent(&n.parent, n.parent_known))).collect();
            parts.push(format!("current<{}", parent(&tree.current.parent, tree.current.parent_known)));
            assert!(tree.nodes.iter().all(|n| n.taken.is_some() && !n.memory));
            parts.join(" ")
        };
        assert_eq!(shape(), "current<-");
        open().snapshot("A", SnapshotAction::Create).unwrap();
        open().snapshot("B", SnapshotAction::Create).unwrap();
        open().snapshot("A", SnapshotAction::Restore).unwrap();
        open().snapshot("C", SnapshotAction::Create).unwrap();
        assert_eq!(shape(), "A<- B<A C<A current<C");
        // A refused edit leaves the record as it was.
        assert!(open().snapshot("Missing", SnapshotAction::Restore).is_err());
        assert!(open().snapshot("C", SnapshotAction::Create).is_err());
        assert_eq!(shape(), "A<- B<A C<A current<C");
        open().rename_snapshot("A", "Base").unwrap();
        assert_eq!(shape(), "Base<- B<Base C<Base current<C");
        open().snapshot("Base", SnapshotAction::Delete).unwrap();
        assert_eq!(shape(), "B<- C<- current<C");
        // Pruning the automatic snapshot the next one was taken from moves that one up.
        open().auto_snapshot("Auto 2026-12-20 08.31.55", 1).unwrap();
        assert_eq!(open().auto_snapshot("Auto 2026-12-21 08.31.55", 1).unwrap(), ["Auto 2026-12-20 08.31.55"]);
        assert_eq!(shape(), "B<- C<- Auto 2026-12-21 08.31.55<C current<Auto 2026-12-21 08.31.55");
        // One made with qemu-img by hand is listed with an unknown parent.
        let image = open().image.clone();
        super::platform::snapshot_command("-c", "Manual", &image).unwrap();
        assert_eq!(shape(), "B<- C<- Auto 2026-12-21 08.31.55<C Manual<? current<Auto 2026-12-21 08.31.55");
    }

    #[cfg(qcow_store)]
    #[test]
    fn rotating_an_automatic_snapshot_at_the_cap_keeps_the_tree() {
        use super::{MAX_SNAPSHOTS, SnapshotAction, allocate, lease};

        if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
            eprintln!("qemu-img is not installed; disk-tool fixture unavailable");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let (before, after, id) = fixture(&path);
        allocate(&path, &before, &after, id).unwrap();
        let open = || lease(&path, &after.machines[0]).unwrap();
        const OLD: &str = "Auto 2026-12-20 08.31.55";
        const NEW: &str = "Auto 2026-12-21 08.31.55";
        for index in 0..MAX_SNAPSHOTS - 1 {
            open().snapshot(&format!("Manual {index:03}"), SnapshotAction::Create).unwrap();
        }
        open().describe_snapshot("Manual 010", "Keep these notes").unwrap();
        open().auto_snapshot(OLD, 1).unwrap();
        assert_eq!(open().snapshot_tree().unwrap().nodes.len(), MAX_SNAPSHOTS);
        assert_eq!(open().auto_snapshot(NEW, 1).unwrap(), [OLD]);

        let tree = open().snapshot_tree().unwrap();
        assert_eq!(tree.nodes.len(), MAX_SNAPSHOTS);
        assert!(tree.note.is_none());
        assert!(tree.node(OLD).is_none());
        let manual = tree.node("Manual 010").unwrap();
        assert_eq!(manual.description, "Keep these notes");
        assert_eq!(manual.parent.as_deref(), Some("Manual 009"));
        let last_manual = format!("Manual {:03}", MAX_SNAPSHOTS - 2);
        assert_eq!(tree.node(NEW).unwrap().parent.as_deref(), Some(last_manual.as_str()));
        assert_eq!(tree.current.parent.as_deref(), Some(NEW));
    }

    /// A UEFI disk's snapshots keep its variables file, over the real qemu-img and this computer's
    /// UEFI firmware: a restore brings back the variables of the snapshot's moment, after a rename too.
    #[cfg(qcow_store)]
    #[test]
    #[ignore = "requires qemu-img and UEFI firmware for this computer's architecture"]
    fn a_uefi_snapshot_restores_its_variables_with_its_disk() {
        use super::{SnapshotAction, allocate, lease};
        use boxcraft_model::{Architecture, Firmware};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let architecture = if cfg!(target_arch = "aarch64") { Architecture::Aarch64 } else { Architecture::X86_64 };
        let (before, after, id) = fixture_with(&path, architecture, Firmware::Uefi);
        allocate(&path, &before, &after, id).unwrap();
        let open = || lease(&path, &after.machines[0]).unwrap();
        let vars = open().efi.clone().unwrap().1;
        let original = std::fs::read(&vars).unwrap();
        let mut changed = original.clone();
        changed[0] ^= 0xff;
        open().snapshot("Clean", SnapshotAction::Create).unwrap();
        std::fs::write(&vars, &changed).unwrap();
        open().snapshot("Changed", SnapshotAction::Create).unwrap();
        open().snapshot("Clean", SnapshotAction::Restore).unwrap();
        assert_eq!(std::fs::read(&vars).unwrap(), original);
        open().rename_snapshot("Changed", "Later").unwrap();
        open().snapshot("Later", SnapshotAction::Restore).unwrap();
        assert_eq!(std::fs::read(&vars).unwrap(), changed);
        open().snapshot("Later", SnapshotAction::Delete).unwrap();
        assert_eq!(open().snapshots().unwrap(), ["Clean"]);
        // One made with qemu-img by hand has no saved variables, so its disk is not restored alone.
        let image = open().image.clone();
        super::platform::snapshot_command("-c", "Manual", &image).unwrap();
        let stamp = std::fs::metadata(&image).unwrap().modified().unwrap();
        assert!(open().snapshot("Manual", SnapshotAction::Restore).is_err());
        assert_eq!(std::fs::metadata(&image).unwrap().modified().unwrap(), stamp, "the disk is untouched");
        assert_eq!(std::fs::read(&vars).unwrap(), changed);
        // Only the saved variables of remaining snapshots are kept.
        let saved = open().dir.join("snapshot-vars");
        assert_eq!(std::fs::read_dir(&saved).unwrap().count(), 1);
    }

    /// What `remove` leaves behind: a folder with a disk identity and no definition. The image is
    /// never opened, so stand-in bytes do.
    #[cfg(qcow_store)]
    #[test]
    fn a_folder_without_a_definition_is_listed_and_deleted_whole_or_not_at_all() {
        use super::{Library, MachineId, delete_unlisted, os, unlisted};
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let (registered, _, id) = fixture(&path);
        let root = super::directory(&path, id).unwrap().parent().unwrap().to_path_buf();
        os::create_dir(&root).unwrap();
        let folder = |id: MachineId| {
            let dir = root.join(id.to_string());
            os::create_dir(&dir).unwrap();
            let disk = MachineId::new_v4();
            let spec = format!(
                r#"{{"version":1,"machine":"{id}","disk":{{"id":"{disk}","gib":1,"architecture":"x86_64","firmware":"bios"}},"code":null}}"#
            );
            for (name, bytes) in [("spec.json", spec.as_bytes()), ("disk.qcow2", &[7; 1 << 16][..])] {
                std::io::Write::write_all(&mut os::create_new(&dir.join(name)).unwrap(), bytes).unwrap();
            }
            dir
        };
        let (kept, other) = (MachineId::new_v4(), MachineId::new_v4());
        let (used, dir, second) = (folder(id), folder(kept), folder(other));
        // Names that are not a machine folder's are left out, as is the folder a definition points to.
        os::create_dir(&root.join(format!("{}.trash", MachineId::new_v4()))).unwrap();
        os::create_dir(&root.join("allocating-x")).unwrap();
        let listed: Vec<_> = unlisted(&path, &registered).unwrap().into_iter().map(|f| (f.id, f.path)).collect();
        let mut expected = vec![(kept, dir.clone()), (other, second.clone())];
        expected.sort();
        assert_eq!(listed, expected);
        assert_eq!(unlisted(&path, &Library::default()).unwrap().len(), 3, "without the definition all three");

        // A registered folder, a stale view of the library and a stranger's file are each refused, by name.
        assert!(delete_unlisted(&path, &registered, id).is_err());
        assert!(matches!(delete_unlisted(&path, &Library::default(), kept), Err(super::Error::Conflict)));
        std::fs::write(second.join("notes.txt"), b"mine").unwrap();
        assert!(delete_unlisted(&path, &registered, other).unwrap_err().to_string().contains("notes.txt"));
        assert!(used.join("disk.qcow2").is_file() && second.join("notes.txt").is_file() && dir.is_dir());

        // A disk in use, by a running guest or another BoxCraft, holds the lock on its identity file.
        let held = std::fs::File::open(dir.join("spec.json")).unwrap();
        held.lock().unwrap();
        assert!(delete_unlisted(&path, &registered, kept).unwrap_err().to_string().contains("in use"));
        // Unlocked first: a process another test starts can hold a copy of the open file, and with it the lock.
        held.unlock().unwrap();
        drop(held);

        // Everything BoxCraft keeps there goes: data disks, the TPM folder, logs and the saved definition.
        std::fs::write(super::data_image(&dir, MachineId::new_v4()), [1; 4096]).unwrap();
        std::fs::write(dir.join("definition.json"), b"{}").unwrap();
        std::fs::write(dir.join("boxcraft.log"), b"log").unwrap();
        os::create_dir(&dir.join("tpm")).unwrap();
        std::fs::write(dir.join("tpm").join("tpm2-00.permall"), [2; 4096]).unwrap();
        // A link inside a folder is refused, and what it points at outside stays.
        #[cfg(unix)]
        {
            let outside = temp.path().join("precious");
            std::fs::write(&outside, b"keep").unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("tpm").join("planted")).unwrap();
            assert!(delete_unlisted(&path, &registered, kept).unwrap_err().to_string().contains("link"));
            std::fs::remove_file(dir.join("tpm").join("planted")).unwrap();
            assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        }

        // A deletion that stops partway leaves the `.deleting` folder, listed, and the next one finishes it.
        // Directory order is filesystem-defined, so `disk.qcow2` may already have gone before `tpm` stopped.
        #[cfg(unix)]
        let min_freed = {
            use std::os::unix::fs::PermissionsExt;
            let tpm = dir.join("tpm");
            std::fs::set_permissions(&tpm, std::fs::Permissions::from_mode(0o500)).unwrap();
            let stopped = delete_unlisted(&path, &registered, kept).unwrap_err().to_string();
            assert!(stopped.contains("Deleting stopped"), "{stopped}");
            let doomed = root.join(format!("{kept}.deleting"));
            std::fs::set_permissions(doomed.join("tpm"), std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(!dir.exists() && doomed.is_dir());
            let left = unlisted(&path, &registered).unwrap();
            assert!(left.iter().any(|f| f.id == kept && f.deleting && f.path == doomed), "{left:?}");
            if doomed.join("disk.qcow2").exists() { 1 << 16 } else { 4096 }
        };
        #[cfg(not(unix))]
        let min_freed = 1 << 16;
        let deleted = delete_unlisted(&path, &registered, kept).unwrap();
        assert!(deleted.bytes_freed >= min_freed, "{deleted:?}");
        assert!(!dir.exists() && !root.join(format!("{kept}.deleting")).exists());
        assert_eq!(unlisted(&path, &registered).unwrap().len(), 1, "only the refused folder is left");
        assert!(delete_unlisted(&path, &registered, kept).is_err(), "nothing is left to delete");

        // Removing the foreign file makes the other folder deletable whole and reports its disk's space.
        std::fs::remove_file(second.join("notes.txt")).unwrap();
        let whole = delete_unlisted(&path, &registered, other).unwrap();
        assert!(whole.bytes_freed >= 1 << 16, "{whole:?}");
        assert!(unlisted(&path, &registered).unwrap().is_empty());
    }

    /// The QCOW2 disk operations with the real qemu-img, on every host that keeps such disks.
    #[cfg(qcow_store)]
    #[test]
    #[ignore = "requires qemu-img"]
    fn a_qcow2_disk_is_created_snapshotted_grown_cloned_exported_and_deletable() {
        use super::{
            Disk, Engine, Library, SnapshotAction, add_data_disk, allocate, copy_disk, data_image, grow, lease,
        };
        use boxcraft_model::DataDisk;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let (before, after, id) = fixture(&path);
        allocate(&path, &before, &after, id).unwrap();
        let machine = |library: &Library| library.machines[0].clone();
        assert_eq!(super::engine(&path, id).unwrap(), Some(Engine::Qemu));
        assert!(!super::is_encrypted(&path, id).unwrap());
        let disk = lease(&path, &machine(&after)).unwrap();
        assert_eq!((disk.engine(), disk.snapshots().unwrap()), (Engine::Qemu, vec![]));
        assert!(lease(&path, &machine(&after)).is_err(), "one lease at a time");
        disk.snapshot("Before", SnapshotAction::Create).unwrap();
        lease(&path, &machine(&after)).unwrap().rename_snapshot("Before", "Clean").unwrap();
        lease(&path, &machine(&after)).unwrap().snapshot("Clean", SnapshotAction::Restore).unwrap();
        assert_eq!(lease(&path, &machine(&after)).unwrap().snapshots().unwrap(), ["Clean"]);
        assert_eq!(
            lease(&path, &machine(&after)).unwrap().auto_snapshot("Auto 2026-12-20 08.31.55", 1).unwrap().len(),
            0
        );
        for name in ["Clean", "Auto 2026-12-20 08.31.55"] {
            lease(&path, &machine(&after)).unwrap().snapshot(name, SnapshotAction::Delete).unwrap();
        }
        // Grow to 2 GiB, then add a data disk beside it.
        let mut grown = after.clone();
        grown.machines[0].config.disk_gib = 2;
        grown.machines[0].disk.as_mut().unwrap().gib = 2;
        grow(&path, &after, &grown, id).unwrap();
        let mut extra = grown.clone();
        extra.machines[0].data_disks.push(DataDisk { id: super::MachineId::new_v4(), gib: 1 });
        add_data_disk(&path, &grown, &extra, id).unwrap();
        let disk = lease(&path, &machine(&extra)).unwrap();
        assert_eq!((disk.disk.gib, disk.data.len()), (2, 1));
        assert!(data_image(&disk.dir, extra.machines[0].data_disks[0].id).is_file());
        // A clone is an independent machine with the same sectors, including attached data disks.
        let mut cloned = extra.clone();
        let copy = super::MachineId::new_v4();
        let mut source = machine(&extra);
        source.config.name = "Copy".into();
        let cloned_data_disks =
            source.data_disks.iter().map(|data| DataDisk { id: super::MachineId::new_v4(), gib: data.gib }).collect();
        cloned.machines.push(super::Machine {
            id: copy,
            disk: Some(Disk { id: super::MachineId::new_v4(), ..source.disk.clone().unwrap() }),
            data_disks: cloned_data_disks,
            ..source
        });
        copy_disk(&path, &extra, &cloned, copy, &disk).unwrap();
        let cloned_lease = lease(&path, &cloned.machines[1]).unwrap();
        assert_eq!((cloned_lease.disk.gib, cloned_lease.data.len()), (2, 1));
        drop(cloned_lease);
        // Each VirtualBox, Hyper-V and VMware format is written beside the library, and what the disk
        // operations left in the folder is all BoxCraft's, so removing the machine can delete it.
        for name in ["out.vdi", "out.vhd", "out.vmdk"] {
            assert!(disk.export_disk(&temp.path().join(name)).unwrap().image.is_file(), "{name}");
        }
        drop(disk);
        super::hold_for_removal(&path, id).unwrap().deletable().unwrap();
    }

    #[cfg(qcow_store)]
    #[test]
    fn removal_hold_blocks_concurrent_hold_and_unlocks_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let id = super::MachineId::new_v4();
        let dir = super::directory(&path, id).unwrap();
        super::os::create_dir(dir.parent().unwrap()).unwrap();
        super::os::create_dir(&dir).unwrap();
        let spec = serde_json::json!({
            "version": 1,
            "machine": id,
            "disk": { "id": super::MachineId::new_v4(), "gib": 1, "architecture": "x86_64", "firmware": "bios" }
        });
        std::io::Write::write_all(
            &mut super::os::create_new(&dir.join("spec.json")).unwrap(),
            spec.to_string().as_bytes(),
        )
        .unwrap();

        let first = super::hold_for_removal(&path, id).unwrap();
        let busy = super::hold_for_removal(&path, id).unwrap_err();
        assert!(busy.to_string().contains("in use"), "{busy}");
        drop(first);
        let second = super::hold_for_removal(&path, id).unwrap();
        assert_eq!(second.dir, dir);
    }

    #[cfg(qcow_store)]
    #[test]
    fn disposable_overlays_prepare_clean_and_recover_from_incomplete_images() {
        use super::{add_data_disk, allocate, clean_disposable, lease, prepare_disposable};
        use boxcraft_model::DataDisk;
        if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
            eprintln!("qemu-img is not installed; disk-tool fixture unavailable");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let (before, after, id) = fixture(&path);
        allocate(&path, &before, &after, id).unwrap();
        let mut with_data = after.clone();
        with_data.machines[0].data_disks.push(DataDisk { id: super::MachineId::new_v4(), gib: 1 });
        add_data_disk(&path, &after, &with_data, id).unwrap();

        let mut leased = lease(&path, &with_data.machines[0]).unwrap();
        // Attach synthetic UEFI vars and TPM state to exercise full overlay preparation and cleanup.
        let vars = leased.dir.join("vars.fd");
        std::fs::write(&vars, vec![0xA5u8; 64]).unwrap();
        super::os::restrict(&vars).unwrap();
        leased.efi = Some((temp.path().join("OVMF_CODE.fd"), vars));
        let tpm_dir = leased.dir.join("tpm");
        super::os::create_dir(&tpm_dir).unwrap();
        let tpm_file = tpm_dir.join("swtpm-00.permall");
        std::fs::write(&tpm_file, b"tpm-state").unwrap();
        super::os::restrict(&tpm_file).unwrap();

        // Encrypted disks refuse disposable mode without suggesting cloning.
        leased.encrypted = true;
        let enc_err = prepare_disposable(&leased).err().unwrap().to_string();
        assert!(enc_err.contains("Remove the disk encryption first") && !enc_err.contains("Clone"), "{enc_err}");
        leased.encrypted = false;

        let overlays = prepare_disposable(&leased).unwrap();
        assert!(overlays.image.is_file() && overlays.data.len() == 1 && overlays.data[0].is_file());
        assert!(overlays.efi.as_ref().is_some_and(|(_, disp_vars)| disp_vars.is_file()));
        assert!(leased.dir.join(super::DISPOSABLE_TPM).join("swtpm-00.permall").is_file());
        assert!(!leased.dir.join(super::DISPOSABLE_STAGING).exists());
        assert!(super::disposable_left(&leased.dir));

        // Cleanup removes all disposable artifacts cleanly.
        assert!(clean_disposable(&leased.dir).unwrap());
        assert!(!super::disposable_left(&leased.dir));
        assert!(!clean_disposable(&leased.dir).unwrap());

        // An empty/truncated owned overlay (simulated crash) is still removed instead of deadlocking the machine.
        let broken = leased.dir.join(super::DISPOSABLE_SYSTEM);
        std::fs::write(&broken, b"not-qcow2").unwrap();
        super::os::restrict(&broken).unwrap();
        assert!(super::disposable_left(&leased.dir));
        assert!(clean_disposable(&leased.dir).unwrap());
        assert!(!broken.exists());

        // Unexpected symlinks at disposable paths are refused rather than unlinked or followed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let target = temp.path().join("outside");
            std::fs::write(&target, b"keep").unwrap();
            let link = leased.dir.join(super::DISPOSABLE_VARS);
            symlink(&target, &link).unwrap();
            assert!(clean_disposable(&leased.dir).is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"keep");
            std::fs::remove_file(&link).unwrap();

            // Unexpected entries at or inside disposable-tpm and disposable-staging are refused.
            let tpm_link = leased.dir.join(super::DISPOSABLE_TPM);
            symlink(&target, &tpm_link).unwrap();
            assert!(clean_disposable(&leased.dir).is_err());
            std::fs::remove_file(&tpm_link).unwrap();

            super::os::create_dir(&tpm_link).unwrap();
            let nested = tpm_link.join("nested-link");
            symlink(&target, &nested).unwrap();
            assert!(clean_disposable(&leased.dir).is_err());
            std::fs::remove_file(&nested).unwrap();
            std::fs::remove_dir(&tpm_link).unwrap();

            // Unsearchable directory must never report disposable files as confirmed absent.
            let locked = temp.path().join("unsearchable");
            std::fs::create_dir(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
            let reported = super::disposable_left(&locked);
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(reported, "unreadable directory must not be reported as clean");
        }
    }

    #[test]
    fn names_cannot_be_snapshot_numbers_or_option_flags() {
        for value in ["", " ", "1", "-a", "a/b", "lab\n", "hello ", "x:port", "á", "&", "..", &"a".repeat(65)] {
            assert!(validate_name(value).is_err(), "{value:?}");
        }
        assert!(validate_name("Before update 2.0-final_2").is_ok());
        assert!(validate_name(&"a".repeat(64)).is_ok());
    }

    #[cfg(qcow_store)]
    #[test]
    fn pending_clone_recovers_long_notes_in_both_marker_formats() {
        use super::{allocate, directory, os, pending_clone, platform::MAX_PENDING_CLONE_BYTES};
        use std::io::Write;

        if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
            eprintln!("qemu-img is not installed; disk-tool fixture unavailable");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let (before, mut after, id) = fixture(&path);
        after.machines[0].config.notes = "機".repeat(2000);
        allocate(&path, &before, &after, id).unwrap();
        let marker = directory(&path, id).unwrap().join("clone.pending.json");
        let machine = &after.machines[0];
        for payload in [
            serde_json::to_vec(machine).unwrap(),
            serde_json::to_vec(&serde_json::json!({ "machine": machine, "allow_unknown_parents": true })).unwrap(),
        ] {
            assert!(payload.len() > 4096);
            os::create_new(&marker).unwrap().write_all(&payload).unwrap();
            let (recovered, lease) = pending_clone(&path, id).unwrap();
            assert_eq!(&recovered, machine);
            drop(lease);
            std::fs::remove_file(&marker).unwrap();
        }

        // A file over the limit is refused even when its JSON would otherwise be valid.
        let mut over_limit = serde_json::to_vec(machine).unwrap();
        over_limit.resize(MAX_PENDING_CLONE_BYTES as usize + 1, b' ');
        os::create_new(&marker).unwrap().write_all(&over_limit).unwrap();
        assert!(
            matches!(pending_clone(&path, id), Err(super::Error::Disk(reason)) if reason == "Oversized clone metadata")
        );
    }

    #[cfg(qcow_store)]
    #[test]
    fn pending_full_history_clone_allows_unknown_parents_while_legacy_imports_still_require_tree() {
        use super::{CloneMode, SnapshotAction, allocate, copy_disk_with_mode, lease, pending_clone};
        if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
            eprintln!("qemu-img is not installed; disk-tool fixture unavailable");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let (before, after, id) = fixture(&path);
        allocate(&path, &before, &after, id).unwrap();
        lease(&path, &after.machines[0]).unwrap().snapshot("Manual", SnapshotAction::Create).unwrap();

        // Remove snapshots.json to mirror a legacy or hand-snapshotted BIOS disk with unknown parents.
        let src_dir = super::directory(&path, id).unwrap();
        let _ = std::fs::remove_file(src_dir.join("snapshots.json"));

        // Clone with full history into a second machine, then simulate an interrupted registration by
        // saving a pending clone marker (both new full-history format and legacy import format).
        let src_lease = lease(&path, &after.machines[0]).unwrap();
        let copy_id = super::MachineId::new_v4();
        let mut copy_machine = after.machines[0].clone();
        copy_machine.id = copy_id;
        copy_machine.config.name = "RecoveredCopy".into();
        copy_machine.disk.as_mut().unwrap().id = super::MachineId::new_v4();
        let mut next = after.clone();
        next.machines.push(copy_machine.clone());
        copy_disk_with_mode(&path, &after, &next, copy_id, &src_lease, CloneMode::FullHistory).unwrap();
        drop(src_lease);

        let copy_dir = super::directory(&path, copy_id).unwrap();
        assert!(!copy_dir.join("snapshots.json").exists());
        let pending_path = copy_dir.join("clone.pending.json");

        // 1. Legacy import marker with snapshots and no snapshots.json is still refused.
        let mut legacy = super::os::create_new(&pending_path).unwrap();
        std::io::Write::write_all(&mut legacy, &serde_json::to_vec(&copy_machine).unwrap()).unwrap();
        drop(legacy);
        assert!(pending_clone(&path, copy_id).is_err());
        std::fs::remove_file(&pending_path).unwrap();

        // 2. Full-history clone marker allows unknown-parent history without snapshots.json.
        let mut clone_marker = super::os::create_new(&pending_path).unwrap();
        let payload = serde_json::json!({ "machine": &copy_machine, "allow_unknown_parents": true });
        std::io::Write::write_all(&mut clone_marker, &serde_json::to_vec(&payload).unwrap()).unwrap();
        drop(clone_marker);
        let (recovered, recovered_lease) = pending_clone(&path, copy_id).unwrap();
        assert_eq!(recovered.id, copy_id);
        assert_eq!(recovered_lease.snapshots, ["Manual"]);
        drop(recovered_lease);

        // 3. Even a full-history clone marker still rejects a corrupt snapshots.json.
        let mut corrupt = super::os::create_new(&copy_dir.join("snapshots.json")).unwrap();
        std::io::Write::write_all(&mut corrupt, b"{not valid json").unwrap();
        drop(corrupt);
        assert!(pending_clone(&path, copy_id).is_err());
    }

    #[cfg(qcow_store)]
    #[test]
    fn crash_leftovers_from_snapshot_staging_are_cleaned_and_allow_machine_deletion() {
        use super::{SnapshotAction, allocate, delete_unlisted, hold_for_removal, lease, os, tx};
        use std::io::Write;
        if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
            eprintln!("qemu-img is not installed; disk-tool fixture unavailable");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lab.json");
        let (before, after, id) = fixture(&path);
        allocate(&path, &before, &after, id).unwrap();
        let dir = super::directory(&path, id).unwrap();

        // Simulate a kill at each snapshot staging point: image copy, metadata temp,
        // snapshots.json atomic temp, journal temp, restored-meta temp, copy temp.
        let leftovers = [
            tx::TX_STAGE_SYSTEM,
            tx::TX_SAVE_META_TMP,
            ".snapshots.json.9999-0.craft_tmp",
            tx::TX_JOURNAL_TMP,
            tx::TX_RESTORED_META_TMP,
            tx::TX_COPY_TMP,
        ];
        for name in leftovers {
            os::create_new(&dir.join(name)).unwrap().write_all(b"partial").unwrap();
        }
        // Even before another snapshot runs, deletion recognizes BoxCraft's own crash leftovers.
        hold_for_removal(&path, id).unwrap().deletable().unwrap();

        // The next snapshot operation sweeps every leftover under the disk lock.
        lease(&path, &after.machines[0]).unwrap().snapshot("s2", SnapshotAction::Create).unwrap();
        for name in leftovers {
            assert!(!dir.join(name).exists(), "{name} survived next snapshot");
        }

        // Foreign files still stay untouched and block deleting the machine folder.
        let foreign = dir.join("snapshot-unfinished");
        os::create_new(&foreign).unwrap().write_all(b"user-file").unwrap();
        assert!(hold_for_removal(&path, id).unwrap().deletable().is_err());
        lease(&path, &after.machines[0]).unwrap().snapshot("s3", SnapshotAction::Create).unwrap();
        assert_eq!(std::fs::read(&foreign).unwrap(), b"user-file");
        std::fs::remove_file(&foreign).unwrap();

        // Once the foreign file is moved out, removing the machine deletes the folder cleanly.
        let empty = super::Library::default();
        crate::save(&path, &after, &empty).unwrap();
        delete_unlisted(&path, &empty, id).unwrap();
        assert!(!dir.exists());
    }
}
