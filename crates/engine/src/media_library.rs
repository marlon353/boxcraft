//! Every disk and disc this library keeps or points at, and what is deleted for good from here: an unused
//! file in the library's Media folder, the folder of a disk a removed machine kept, and a folder that an
//! earlier BoxCraft moved to its Trash.
//!
//! Listing reads names, sizes and the small identity files. It never opens a disk image or a disc,
//! follows no link and stops at fixed limits. Deleting is refused for anything a machine uses, for a
//! link, and for every path that is not directly inside the library's own two folders.
use super::{MachineId, Manager};
use boxcraft_io::{catalog, media, storage};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The most entries read from the Media folder or from the machine folders.
const FOLDER_LIMIT: usize = 2048;
/// The most files and folders counted, or deleted, inside one machine folder.
const TREE_LIMIT: usize = 20_000;
const TREE_DEPTH: usize = 8;
/// Identity and session records are small. A larger file is not read.
const RECORD_LIMIT: u64 = 256 * 1024;
/// Written into a folder as it reaches Trash, so the list can say whose disk it was.
const TRASHED: &str = "trashed.json";
const FLOPPY_ENDINGS: [&str; 5] = ["img", "ima", "flp", "vfd", "dsk"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    /// The disk a machine starts from.
    SystemDisk,
    DataDisk,
    /// A machine folder left by a definition that was removed without its disk.
    LeftoverDisk,
    /// A machine folder whose deletion began and stopped. Deleting it again finishes.
    PartlyDeletedDisk,
    /// A machine folder in BoxCraft Trash, where a removal before this version moved its disk.
    TrashedDisk,
    /// An optical disc image.
    Disc,
    /// The pinned disc of guest drivers that guided Windows setup downloads to the Media folder.
    DriverDisc,
    Floppy,
    /// Anything else in the Media folder, such as an interrupted download.
    OtherFile,
}

impl MediaKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::SystemDisk => "System disk",
            Self::DataDisk => "Data disk",
            Self::LeftoverDisk => "Kept disk",
            Self::PartlyDeletedDisk => "Partly deleted disk",
            Self::TrashedDisk => "Disk in Trash",
            Self::Disc => "Disc image",
            Self::DriverDisc => "Driver disc",
            Self::Floppy => "Floppy image",
            Self::OtherFile => "Other file",
        }
    }

    pub fn is_disk(self) -> bool {
        matches!(self, Self::SystemDisk | Self::DataDisk | Self::LeftoverDisk | Self::PartlyDeletedDisk)
    }
}

/// Whether BoxCraft keeps the file itself or a machine merely points at it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaPlace {
    Library,
    Outside,
}

/// A machine that uses an item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MediaUse {
    pub id: MachineId,
    pub name: String,
    /// `off`, `running` or `suspended`.
    pub state: &'static str,
    /// What the item is to that machine, such as `system disk` or `saved disc`.
    pub role: &'static str,
}

/// The pinned catalog entry a disc has the file name and size of. `checksum_verified` stays false
/// here: the listing never reads a disc, so only `download` can say that the contents match.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CatalogMatch {
    pub id: &'static str,
    pub name: &'static str,
    pub checksum_verified: bool,
}

/// Whose disk a Trash folder holds. The name and time are absent for a folder trashed by a build
/// that did not record them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TrashedFrom {
    pub machine: MachineId,
    pub name: Option<String>,
    /// Seconds since the Unix epoch.
    pub removed: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MediaItem {
    pub kind: MediaKind,
    pub place: MediaPlace,
    pub name: String,
    /// The machine ID a folder is named after, for a disk in Trash or without a machine.
    pub machine: Option<MachineId>,
    /// The file, or the folder for a disk in Trash or without a machine.
    pub path: PathBuf,
    /// False for a file a machine points at that is no longer there.
    pub exists: bool,
    /// What the guest sees: a disk's capacity, or a disc's length.
    pub logical_bytes: Option<u64>,
    /// The host space the file occupies, or all files of the folder.
    pub disk_bytes: Option<u64>,
    pub format: Option<&'static str>,
    /// What runs a disk.
    pub engine: Option<&'static str>,
    /// Empty when no machine uses the item.
    pub used_by: Vec<MediaUse>,
    pub catalog: Option<CatalogMatch>,
    pub trashed: Option<TrashedFrom>,
    /// Why this item cannot be deleted here. None for an item `media remove` or `empty-trash` takes.
    pub kept_because: Option<String>,
}

impl MediaItem {
    pub fn deletable(&self) -> bool {
        self.kept_because.is_none()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MediaTotals {
    /// Host space of the disks of machines and of disks without a machine.
    pub disks_bytes: u64,
    /// Host space of the files in the Media folder.
    pub media_bytes: u64,
    pub trash_bytes: u64,
    /// What deleting every deletable item would free.
    pub reclaimable_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct MediaInventory {
    pub media_folder: PathBuf,
    pub machines_folder: PathBuf,
    pub items: Vec<MediaItem>,
    pub totals: MediaTotals,
    /// What could not be read or was left out at a limit.
    pub notes: Vec<String>,
}

/// One folder of Trash after `empty_trash`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TrashOutcome {
    pub machine: MachineId,
    pub name: Option<String>,
    pub path: PathBuf,
    pub deleted: bool,
    /// Host space freed, or what the folder still occupies when it was kept.
    pub bytes: u64,
    /// Why the folder was kept.
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MediaRemoved {
    pub path: PathBuf,
    pub freed_bytes: u64,
}

fn allocated(meta: &Metadata) -> u64 {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::blocks(meta) * 512;
    #[cfg(not(unix))]
    meta.len()
}

/// The owner and filesystem of an entry. Only Unix reports them.
fn owner_and_device(meta: &Metadata) -> (u32, u64) {
    #[cfg(unix)]
    return (std::os::unix::fs::MetadataExt::uid(meta), std::os::unix::fs::MetadataExt::dev(meta));
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}

fn can_change_folder(meta: &Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::mode(meta) & 0o300 == 0o300;
    #[cfg(not(unix))]
    !meta.permissions().readonly()
}

/// The same file, also when one path reaches it through a link.
fn same_file(a: &Path, b: &Path) -> bool {
    a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

fn ending(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

fn kind_of_file(path: &Path, len: Option<u64>) -> MediaKind {
    let ending = ending(path);
    if ending == "iso" {
        MediaKind::Disc
    } else if FLOPPY_ENDINGS.contains(&ending.as_str())
        && len.is_none_or(|len| boxcraft_model::FLOPPY_BYTES.contains(&len))
    {
        MediaKind::Floppy
    } else {
        MediaKind::OtherFile
    }
}

fn format_of(kind: MediaKind) -> Option<&'static str> {
    match kind {
        MediaKind::Disc | MediaKind::DriverDisc => Some("ISO"),
        MediaKind::Floppy => Some("Raw floppy"),
        _ => None,
    }
}

/// The pinned image a file has the name and length of, and whether that image is a driver disc.
fn catalog_match(path: &Path, len: u64) -> Option<(CatalogMatch, bool)> {
    let name = path.file_name()?.to_str()?;
    let found = |images: &'static [catalog::Image]| {
        images.iter().find(|image| image.filename == name && image.iso_size == len).map(|image| CatalogMatch {
            id: image.id,
            name: image.name,
            checksum_verified: false,
        })
    };
    found(catalog::IMAGES).map(|image| (image, false)).or_else(|| found(catalog::DRIVER_DISCS).map(|disc| (disc, true)))
}

/// A disc image that matches the pinned driver disc is listed as one.
fn disc_kind(kind: MediaKind, found: &Option<(CatalogMatch, bool)>) -> MediaKind {
    let drivers = kind == MediaKind::Disc && found.as_ref().is_some_and(|(_, drivers)| *drivers);
    if drivers { MediaKind::DriverDisc } else { kind }
}

/// A small JSON record in a machine folder. A link, a large file or anything unreadable gives None.
fn record(path: &Path) -> Option<serde_json::Value> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > RECORD_LIMIT {
        return None;
    }
    let mut text = Vec::new();
    fs::File::open(path).ok()?.take(RECORD_LIMIT).read_to_end(&mut text).ok()?;
    serde_json::from_slice(&text).ok()
}

/// The image in a machine folder with its format and engine, and the capacity its identity file records.
fn disk_in(dir: &Path) -> (Option<(&'static str, storage::Engine)>, Option<u64>) {
    let found = [
        ("disk.qcow2", "spec.json", "QCOW2", storage::Engine::Qemu),
        ("disk.raw", "apple-disk.json", "Raw image", storage::Engine::Apple),
        ("disk.vhdx", "hyperv-disk.json", "VHDX", storage::Engine::HyperV),
    ]
    .into_iter()
    .find(|(image, ..)| fs::symlink_metadata(dir.join(image)).is_ok_and(|meta| meta.is_file()));
    let Some((_, identity, format, engine)) = found else { return (None, None) };
    let gib = record(&dir.join(identity)).and_then(|spec| spec.get("disk")?.get("gib")?.as_u64());
    (Some((format, engine)), gib.map(|gib| gib << 30))
}

fn format_label(engine: storage::Engine) -> &'static str {
    match engine {
        storage::Engine::Qemu => "QCOW2",
        storage::Engine::Apple => "Raw image",
        storage::Engine::HyperV => "VHDX",
    }
}

fn image_name(engine: storage::Engine) -> &'static str {
    match engine {
        storage::Engine::Qemu => "disk.qcow2",
        storage::Engine::Apple => "disk.raw",
        storage::Engine::HyperV => "disk.vhdx",
    }
}

/// Every string a JSON record holds, such as the arguments a guest was started with.
fn strings(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(text) => out.push(text.clone()),
        serde_json::Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
        serde_json::Value::Object(members) => members.values().for_each(|item| strings(item, out)),
        _ => {}
    }
}

/// What a walk of one machine folder found: the host space of its files and how many entries it has.
struct Tree {
    bytes: u64,
    /// Files before folders, each folder after everything inside it, so deleting in this order works.
    entries: Vec<(PathBuf, bool)>,
}

/// Walk a machine folder without following a link. The error is the reason the folder must be left
/// alone: a link inside it, a file of another user or on another filesystem, a folder that cannot be
/// changed, or more entries than BoxCraft deletes in one go.
fn survey(root: &Path) -> Result<Tree, String> {
    let top = fs::symlink_metadata(root).map_err(|e| format!("{}: {e}", root.display()))?;
    if !top.is_dir() {
        return Err(format!("{} is not a folder", root.display()));
    }
    let home = owner_and_device(&top);
    let mut tree = Tree { bytes: 0, entries: Vec::new() };
    walk(root, &top, home, 0, &mut tree)?;
    Ok(tree)
}

fn walk(dir: &Path, meta: &Metadata, home: (u32, u64), depth: usize, tree: &mut Tree) -> Result<(), String> {
    if depth > TREE_DEPTH {
        return Err(format!("{} is nested deeper than a machine folder is", dir.display()));
    }
    if !can_change_folder(meta) {
        return Err(format!("{} cannot be changed by this account", dir.display()));
    }
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("{} is a link", path.display()));
        }
        if owner_and_device(&meta) != home {
            return Err(format!("{} belongs to another account or another filesystem", path.display()));
        }
        if tree.entries.len() >= TREE_LIMIT {
            return Err(format!("it holds more than {TREE_LIMIT} files"));
        }
        if meta.is_dir() {
            walk(&path, &meta, home, depth + 1, tree)?;
            tree.entries.push((path, true));
        } else {
            if meta.is_file() {
                tree.bytes += allocated(&meta);
            }
            tree.entries.push((path, false));
        }
    }
    Ok(())
}

/// The guest's data goes last, so a deletion that stops early still has the disk it stopped at.
fn deleted_last(path: &Path) -> bool {
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    name.starts_with("disk.") || name.starts_with("data-") || name.starts_with("vars.fd") || name.ends_with(".json")
}

/// Record whose disk a folder holds, and when, as a removal before this version did when it moved the
/// folder to Trash. Nothing moves to Trash now: the tests make such folders with it.
#[cfg(test)]
pub(crate) fn note_trashed(trash: &Path, owner: Option<(&str, &str)>) {
    let path = trash.join(TRASHED);
    // A folder that was in Trash before may carry an older record. Only a regular file is replaced.
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        let _ = fs::remove_file(&path);
    }
    let (name, guest) = owner.unzip();
    let record = serde_json::json!({"version": 1, "name": name, "guest": guest, "removed": super::now()});
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    if let Ok(file) = options.open(path) {
        let _ = serde_json::to_writer(file, &record);
    }
}

impl Manager {
    /// The folder the desktop downloads installer discs to when the system has no Downloads folder.
    pub fn media_folder(&self) -> PathBuf {
        std::path::absolute(&self.path).unwrap_or_else(|_| self.path.clone()).with_file_name("Media")
    }

    fn machines_folder(&self) -> PathBuf {
        let mut root = std::path::absolute(&self.path).unwrap_or_else(|_| self.path.clone()).into_os_string();
        root.push(".machines");
        root.into()
    }

    fn state_of(&self, id: MachineId) -> &'static str {
        if self.is_suspended(id) {
            "suspended"
        } else if self.is_running(id) {
            "running"
        } else {
            "off"
        }
    }

    /// The discs, floppies, saved kernels and linked raw disks machines point at: the ones saved on
    /// this computer, the ones `session` names (what a desktop window holds for its machines), linked
    /// raw sources of active machines and kept overlays, and what a running or suspended guest was
    /// started with. Any failure to read reference metadata is recorded in `unreadable` as well as
    /// `notes` so media deletion fails closed.
    fn discs_in_use(
        &self,
        session: &[(MachineId, PathBuf)],
        notes: &mut Vec<String>,
        unreadable: &mut Vec<String>,
    ) -> Vec<(PathBuf, MediaUse)> {
        let mut note_unreadable = |message: String| {
            notes.push(message.clone());
            unreadable.push(message);
        };
        let media::SavedMedia { optical, floppy } = media::saved(&self.path).unwrap_or_else(|error| {
            note_unreadable(format!("The saved discs could not be read. {error}"));
            Default::default()
        });
        let mut uses = Vec::new();
        let mut add = |id: MachineId, path: PathBuf, role: &'static str, state: &'static str| {
            if let Ok(machine) = self.get(id) {
                uses.push((path, MediaUse { id, name: machine.config.name.clone(), state, role }));
            }
        };
        let states: BTreeMap<MachineId, &'static str> =
            self.machines().iter().map(|machine| (machine.id, self.state_of(machine.id))).collect();
        let state = |id: MachineId| states.get(&id).copied().unwrap_or("off");
        for (id, path) in optical {
            add(id, path, "saved disc", state(id));
        }
        for (id, saved) in floppy {
            add(id, saved.image, "saved floppy", state(id));
        }
        let saved_kernels = media::all_kernels(&self.path).unwrap_or_else(|error| {
            note_unreadable(format!("The saved boot kernels could not be read. {error}"));
            Default::default()
        });
        for (id, path) in saved_kernels {
            add(id, path, "saved kernel", state(id));
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        for machine in self.machines().iter().filter(|machine| machine.disk.is_some()) {
            match storage::linked_source_required(&self.path, machine.id) {
                Ok(Some(path)) => add(machine.id, path, "linked raw disk", state(machine.id)),
                Ok(None) => {}
                Err(error) => {
                    note_unreadable(format!("The disk identity of {} could not be read. {error}", machine.config.name))
                }
            }
        }
        for (id, path) in session {
            add(*id, path.clone(), "chosen disc", state(*id));
        }
        // A start with --installer names a disc that is saved nowhere else.
        for (&id, &state) in states.iter().filter(|(_, state)| **state != "off") {
            let Ok(dir) = self.disk_dir(id) else { continue };
            let mut found = Vec::new();
            for folder in [dir.clone(), dir.with_file_name(format!("{id}.live"))] {
                for name in ["launch.json", "runtime.json", "suspend.json"] {
                    if let Some(value) = record(&folder.join(name)) {
                        strings(&value, &mut found);
                    }
                }
            }
            for text in found {
                // The disc is recorded as a path of its own, and inside QEMU arguments such as `file=PATH,…`.
                for part in std::iter::once(text.as_str()).chain(text.split([',', '=', '"'])) {
                    let is_media = ["iso"].iter().chain(&FLOPPY_ENDINGS).any(|e| *e == ending(Path::new(part)));
                    if is_media && Path::new(part).is_absolute() {
                        add(id, PathBuf::from(part), "disc of this session", state);
                    }
                }
            }
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        match self.kept_disks() {
            Ok(kept) => {
                for folder in kept.into_iter().filter(|folder| !folder.partly_deleted) {
                    match storage::linked_source(&self.path, folder.id) {
                        Ok(Some(path)) => {
                            let name = folder.name.unwrap_or_else(|| folder.id.to_string());
                            uses.push((path, MediaUse { id: folder.id, name, state: "kept", role: "linked raw disk" }));
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let name = folder.name.unwrap_or_else(|| folder.id.to_string());
                            note_unreadable(format!("The kept disk identity of {name} could not be read. {error}"));
                        }
                    }
                }
            }
            Err(error) => {
                note_unreadable(format!("Disks without a machine could not be checked for linked sources. {error}"));
            }
        }
        uses
    }

    /// Everything this library keeps on disk or points at. `session` adds discs chosen in a desktop
    /// window that are saved nowhere, so they count as used.
    pub fn media_inventory(&self, session: &[(MachineId, PathBuf)]) -> MediaInventory {
        self.media_inventory_checked(session).0
    }

    fn media_inventory_checked(&self, session: &[(MachineId, PathBuf)]) -> (MediaInventory, Vec<String>) {
        let mut notes = Vec::new();
        let mut unreadable_uses = Vec::new();
        let mut items = Vec::new();
        let (media_folder, machines_folder) = (self.media_folder(), self.machines_folder());
        let mut uses = self.discs_in_use(session, &mut notes, &mut unreadable_uses);

        // Disks of the machines in the library.
        for machine in self.machines() {
            let Some(disk) = &machine.disk else { continue };
            let user = |role| MediaUse {
                id: machine.id,
                name: machine.config.name.clone(),
                state: self.state_of(machine.id),
                role,
            };
            let Ok(dir) = self.disk_dir(machine.id) else {
                notes.push(format!("The disk folder of {} could not be read.", machine.config.name));
                continue;
            };
            let engine = self.disk_engine(machine.id);
            let image = dir.join(engine.map_or("disk.qcow2", image_name));
            let meta = fs::symlink_metadata(&image).ok().filter(Metadata::is_file);
            items.push(MediaItem {
                kind: MediaKind::SystemDisk,
                place: MediaPlace::Library,
                name: format!("{} — system disk", machine.config.name),
                machine: None,
                path: image,
                exists: meta.is_some(),
                logical_bytes: Some(u64::from(disk.gib) << 30),
                disk_bytes: meta.as_ref().map(allocated),
                format: engine.map(format_label),
                engine: engine.map(storage::Engine::label),
                used_by: vec![user("system disk")],
                catalog: None,
                trashed: None,
                kept_because: Some(format!(
                    "The system disk of {}. Remove the machine and delete its files to free it.",
                    machine.config.name
                )),
            });
            for (at, data) in machine.data_disks.iter().enumerate() {
                let image = storage::data_image(&dir, data.id);
                let meta = fs::symlink_metadata(&image).ok().filter(Metadata::is_file);
                items.push(MediaItem {
                    kind: MediaKind::DataDisk,
                    place: MediaPlace::Library,
                    name: format!("{} — data disk {}", machine.config.name, at + 1),
                    machine: None,
                    path: image,
                    exists: meta.is_some(),
                    logical_bytes: Some(u64::from(data.gib) << 30),
                    disk_bytes: meta.as_ref().map(allocated),
                    format: Some("QCOW2"),
                    engine: Some(storage::Engine::Qemu.label()),
                    used_by: vec![user("data disk")],
                    catalog: None,
                    trashed: None,
                    kept_because: Some(format!(
                        "A data disk of {}. Remove it in that machine's Settings, under Storage.",
                        machine.config.name
                    )),
                });
            }
        }

        // Machine folders no definition points at, and Trash.
        match fs::symlink_metadata(&machines_folder) {
            Ok(meta) if meta.is_dir() => {
                self.kept_folders(&mut items, &mut notes);
                self.scan_machine_folders(&machines_folder, &mut items, &mut notes);
            }
            Ok(_) => notes.push(format!("{} is not a folder, so no disk was listed.", machines_folder.display())),
            Err(_) => {}
        }

        // The library's own Media folder.
        match fs::symlink_metadata(&media_folder) {
            Ok(meta) if meta.is_dir() => self.scan_media(&media_folder, &mut uses, &mut items, &mut notes),
            Ok(_) => notes.push(format!("{} is not a folder, so its files were not listed.", media_folder.display())),
            Err(_) => {}
        }

        // What is left are files outside the library that a machine points at.
        let mut outside: Vec<MediaItem> = Vec::new();
        for (path, user) in uses {
            if let Some(item) = outside.iter_mut().find(|item| same_file(&item.path, &path)) {
                if !item.used_by.contains(&user) {
                    item.used_by.push(user);
                }
                continue;
            }
            // Metadata only. A link to a file is what the saved disc accepts, so it is followed here.
            let meta = fs::metadata(&path).ok().filter(Metadata::is_file);
            let found = meta.as_ref().and_then(|meta| catalog_match(&path, meta.len()));
            let kind = match user.role {
                "saved floppy" => MediaKind::Floppy,
                _ => disc_kind(kind_of_file(&path, meta.as_ref().map(Metadata::len)), &found),
            };
            outside.push(MediaItem {
                kind,
                place: MediaPlace::Outside,
                machine: None,
                name: path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into()),
                exists: meta.is_some(),
                logical_bytes: meta.as_ref().map(Metadata::len),
                disk_bytes: meta.as_ref().map(allocated),
                format: format_of(kind),
                engine: None,
                catalog: found.map(|(found, _)| found),
                used_by: vec![user],
                trashed: None,
                kept_because: Some("Outside the library. BoxCraft never deletes a file it does not keep.".into()),
                path,
            });
        }
        items.extend(outside);
        if let Some(problem) = unreadable_uses.first() {
            for item in items.iter_mut().filter(|item| {
                item.place == MediaPlace::Library
                    && !item.kind.is_disk()
                    && item.trashed.is_none()
                    && item.kept_because.is_none()
            }) {
                item.kept_because = Some(format!("Cannot confirm whether this file is in use: {problem}"));
            }
        }

        // Folders are read in no particular order. Disks first, then discs, each by name.
        items.sort_by_key(|item| (item.kind as u8, item.name.to_lowercase(), item.path.clone()));
        let mut totals = MediaTotals::default();
        for item in items.iter().filter(|item| item.place == MediaPlace::Library) {
            let bytes = item.disk_bytes.unwrap_or(0);
            match item.kind {
                MediaKind::TrashedDisk => totals.trash_bytes += bytes,
                kind if kind.is_disk() => totals.disks_bytes += bytes,
                _ => totals.media_bytes += bytes,
            }
            if item.deletable() {
                totals.reclaimable_bytes += bytes;
            }
        }
        (MediaInventory { media_folder, machines_folder, items, totals, notes }, unreadable_uses)
    }

    /// The machine folders no definition points at, as `kept_disks` finds them, and those whose deletion
    /// stopped. Each can be deleted from here unless its check says why not: a disk in use, a file
    /// BoxCraft did not put there or a link.
    fn kept_folders(&self, items: &mut Vec<MediaItem>, notes: &mut Vec<String>) {
        let kept = match self.kept_disks() {
            Ok(kept) => kept,
            Err(error) => return notes.push(format!("Disks without a machine could not be listed. {error}")),
        };
        for folder in kept.into_iter().take(FOLDER_LIMIT) {
            let (disk, logical) = disk_in(&folder.path);
            // A folder whose deletion stopped was checked before it began, and is finished as it is.
            let kept_because = if folder.partly_deleted { None } else { self.kept_disk_refusal(folder.id) };
            items.push(MediaItem {
                kind: if folder.partly_deleted { MediaKind::PartlyDeletedDisk } else { MediaKind::LeftoverDisk },
                place: MediaPlace::Library,
                // The name `remove` saved with the folder, or its ID for a folder kept before that.
                name: folder.name.clone().unwrap_or_else(|| folder.id.to_string()),
                machine: Some(folder.id),
                path: folder.path,
                exists: true,
                logical_bytes: logical,
                disk_bytes: Some(folder.bytes_on_host),
                format: disk.map(|(format, _)| format),
                engine: disk.map(|(_, engine)| engine.label()).or(folder.engine),
                used_by: Vec::new(),
                catalog: None,
                trashed: None,
                kept_because,
            });
        }
    }

    fn scan_machine_folders(&self, root: &Path, items: &mut Vec<MediaItem>, notes: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(root) else {
            notes.push(format!("{} could not be read.", root.display()));
            return;
        };
        let mut seen = 0;
        for entry in entries.flatten() {
            seen += 1;
            if seen > FOLDER_LIMIT {
                notes.push(format!("Only the first {FOLDER_LIMIT} entries of {} were read.", root.display()));
                break;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
            // Only `<machine ID>.trash`. Folders without a definition come from `kept_disks`.
            let Some(Ok(id)) = name.strip_suffix(".trash").map(str::parse::<MachineId>) else { continue };
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            let link = meta.file_type().is_symlink();
            if !link && !meta.is_dir() {
                continue;
            }
            let tree = if link { Err(format!("{} is a link", path.display())) } else { survey(&path) };
            let (disk, logical) = if link { (None, None) } else { disk_in(&path) };
            let saved = (!link).then(|| record(&path.join(TRASHED))).flatten();
            let said = |key: &str| saved.as_ref().and_then(|saved| saved.get(key)?.as_str().map(str::to_owned));
            let owner = said("name");
            let kept_because = if link {
                Some("A link, not a folder BoxCraft moved to Trash. BoxCraft does not follow or delete it.".into())
            } else if self.get(id).is_ok() {
                Some("A machine with this ID is in the library again. Remove it before emptying this folder.".into())
            } else {
                tree.as_ref().err().map(|reason| format!("BoxCraft leaves this folder alone: {reason}."))
            };
            items.push(MediaItem {
                kind: MediaKind::TrashedDisk,
                place: MediaPlace::Library,
                name: owner.clone().unwrap_or_else(|| id.to_string()),
                machine: Some(id),
                path,
                exists: true,
                logical_bytes: logical,
                disk_bytes: tree.as_ref().ok().map(|tree| tree.bytes),
                format: disk.map(|(format, _)| format),
                engine: disk.map(|(_, engine)| engine.label()),
                used_by: Vec::new(),
                catalog: None,
                trashed: Some(TrashedFrom {
                    machine: id,
                    name: owner,
                    removed: saved.as_ref().and_then(|saved| saved.get("removed")?.as_u64()),
                }),
                kept_because,
            });
        }
    }

    fn scan_media(
        &self,
        folder: &Path,
        uses: &mut Vec<(PathBuf, MediaUse)>,
        items: &mut Vec<MediaItem>,
        notes: &mut Vec<String>,
    ) {
        let Ok(entries) = fs::read_dir(folder) else {
            notes.push(format!("{} could not be read.", folder.display()));
            return;
        };
        let mut seen = 0;
        for entry in entries.flatten() {
            seen += 1;
            if seen > FOLDER_LIMIT {
                notes.push(format!("Only the first {FOLDER_LIMIT} entries of {} were read.", folder.display()));
                break;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            let link = meta.file_type().is_symlink();
            // Folders are not entered: BoxCraft puts files here, nothing deeper.
            if !link && !meta.is_file() {
                continue;
            }
            let len = (!link).then_some(meta.len());
            let found = len.and_then(|len| catalog_match(&path, len));
            let kind = disc_kind(kind_of_file(&path, len), &found);
            let mut used_by: Vec<MediaUse> = Vec::new();
            // A link is matched by its own path only, never by what it points at.
            uses.retain(|(used, user)| {
                let same = if link { *used == path } else { same_file(used, &path) };
                if same && !used_by.contains(user) {
                    used_by.push(user.clone());
                }
                !same
            });
            let kept_because = if link {
                Some("A link, not a file BoxCraft keeps. BoxCraft does not follow or delete it.".to_owned())
            } else if let Some(user) = used_by.first() {
                let others = if used_by.len() > 1 { " and others" } else { "" };
                Some(match user.state {
                    "off" if user.role == "linked raw disk" => format!(
                        "Used by {}{others} as its linked raw disk. Remove that machine and delete its overlay first.",
                        user.name
                    ),
                    "kept" => format!(
                        "Used by kept disk {}{others} as its {}. Delete that kept disk first.",
                        user.name, user.role
                    ),
                    "off" => format!("Used by {}{others} as its {}. Clear it there first.", user.name, user.role),
                    "suspended" => format!(
                        "Used by {}{others}, which is suspended. Resume it and shut it down, or discard its saved state, first.",
                        user.name
                    ),
                    state => format!("Used by {}{others}, which is {state}. Power it off first.", user.name),
                })
            } else if catalog::is_downloading(&path) {
                Some("Part of a download that is still running. Cancel the download or let it finish first.".into())
            } else {
                None
            };
            items.push(MediaItem {
                kind,
                place: MediaPlace::Library,
                machine: None,
                name: path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
                exists: true,
                logical_bytes: len,
                disk_bytes: (!link).then(|| allocated(&meta)),
                format: format_of(kind),
                engine: None,
                catalog: found.map(|(found, _)| found),
                used_by,
                trashed: None,
                kept_because,
                path,
            });
        }
    }

    /// Delete one file from the library's Media folder for good. `name` is its file name there, never
    /// a path. Refused for a link, a folder, and a file any machine uses. `session` is as for
    /// [`Manager::media_inventory`].
    pub fn remove_media_file(&self, name: &str, session: &[(MachineId, PathBuf)]) -> Result<MediaRemoved, String> {
        let plain = {
            let mut parts = Path::new(name).components();
            matches!((parts.next(), parts.next()), (Some(std::path::Component::Normal(part)), None) if part == name)
        };
        if !plain || name.chars().any(char::is_control) {
            return Err(format!(
                "{name:?} is not a file name. Give the name of a file in the library's Media folder, without a folder."
            ));
        }
        let folder = self.media_folder();
        let nothing = "Nothing was deleted.";
        if !fs::symlink_metadata(&folder).is_ok_and(|meta| meta.is_dir()) {
            return Err(format!("{} is not a folder of this library. {nothing}", folder.display()));
        }
        let path = folder.join(name);
        // Another client may have attached this disc since this one loaded the library.
        let fresh = Manager::open(Some(self.path.clone())).map_err(|e| e.to_string())?;
        let (inventory, unreadable_uses) = fresh.media_inventory_checked(session);
        let item = inventory
            .items
            .iter()
            .find(|item| item.place == MediaPlace::Library && item.path == path && !item.kind.is_disk())
            .ok_or_else(|| format!("There is no file named {name} in {}. {nothing}", folder.display()))?;
        if let Some(reason) = &item.kept_because {
            return Err(format!("{reason} {nothing}"));
        }
        if let Some(problem) = unreadable_uses.first() {
            return Err(format!("Cannot confirm whether {name} is still in use: {problem} {nothing}"));
        }
        // The listing is a moment old. Look again at what the name is now.
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}. {nothing}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} is no longer a regular file. {nothing}", path.display()));
        }
        let freed_bytes = allocated(&meta);
        fs::remove_file(&path).map_err(|e| format!("{} could not be deleted. {e}", path.display()))?;
        Ok(MediaRemoved { path, freed_bytes })
    }

    /// Delete folders from BoxCraft Trash for good: the one that held `only`'s disk, or all of them.
    /// Nothing moves to Trash any more. This empties what a removal before this version moved there.
    ///
    /// A folder is checked completely before its first file goes: it must be a real folder directly
    /// inside the library's machine folder, hold no link and nothing of another account or filesystem,
    /// belong to no machine of the library and be open in no other BoxCraft. A folder that fails a
    /// check is kept whole and reported with the reason. With `only`, that is an error.
    pub fn empty_trash(&self, only: Option<MachineId>) -> Result<Vec<TrashOutcome>, String> {
        let fresh = Manager::open(Some(self.path.clone())).map_err(|e| e.to_string())?;
        let inventory = fresh.media_inventory(&[]);
        let mut outcomes = Vec::new();
        for item in inventory.items {
            let Some(from) = item.trashed.clone() else { continue };
            if only.is_some_and(|id| id != from.machine) {
                continue;
            }
            let result = match &item.kept_because {
                Some(reason) => Err(reason.clone()),
                None => fresh.delete_trash_folder(from.machine, &item.path),
            };
            let (deleted, bytes, reason) = match result {
                Ok(bytes) => (true, bytes, None),
                Err(reason) => (false, item.disk_bytes.unwrap_or(0), Some(reason)),
            };
            outcomes.push(TrashOutcome {
                machine: from.machine,
                name: from.name,
                path: item.path,
                deleted,
                bytes,
                reason,
            });
        }
        match (only, outcomes.first()) {
            (Some(id), None) => Err(format!("BoxCraft Trash holds no disk of machine {id}. Nothing was deleted.")),
            (Some(_), Some(TrashOutcome { deleted: false, reason, .. })) => {
                Err(format!("{} Nothing was deleted.", reason.clone().unwrap_or_default()))
            }
            _ => Ok(outcomes),
        }
    }

    /// Returns the host space freed.
    fn delete_trash_folder(&self, id: MachineId, listed: &Path) -> Result<u64, String> {
        // The path is built again from the library and the ID, as the move to Trash built it, and
        // the machine folder above it is checked to be this account's private folder.
        let folder = storage::directory(&self.path, id).map_err(|e| e.to_string())?.with_extension("trash");
        if folder != listed {
            return Err(format!("{} is not a Trash folder of this library", listed.display()));
        }
        if self.get(id).is_ok() {
            return Err("A machine with this ID is in the library".into());
        }
        // A BoxCraft that works on a disk holds the lock on its identity file.
        let identity = folder.join("spec.json");
        let lock = match fs::symlink_metadata(&identity) {
            Ok(meta) if meta.is_file() => {
                let file = fs::File::open(&identity).map_err(|e| format!("{}: {e}", identity.display()))?;
                match file.try_lock() {
                    Ok(()) => Some(file),
                    Err(fs::TryLockError::WouldBlock) => {
                        return Err("This disk is in use by another BoxCraft or by a running guest".into());
                    }
                    Err(fs::TryLockError::Error(error)) => return Err(format!("{}: {error}", identity.display())),
                }
            }
            _ => None,
        };
        let mut tree = survey(&folder).map_err(|reason| format!("BoxCraft leaves this folder alone: {reason}"))?;
        // Windows does not delete a file that is open.
        #[cfg(windows)]
        drop(lock);
        tree.entries.sort_by_key(|(path, folder)| (*folder, deleted_last(path)));
        let stopped = |path: &Path, error: std::io::Error| {
            format!(
                "Deleting stopped at {}: {error}. What is left of the folder is still at {}",
                path.display(),
                folder.display()
            )
        };
        for (path, is_folder) in &tree.entries {
            // Nothing may have become a link since the walk.
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() != *is_folder => {
                    return Err(format!(
                        "{} changed while it was being deleted. What is left is still at {}",
                        path.display(),
                        folder.display()
                    ));
                }
                Ok(_) if *is_folder => fs::remove_dir(path).map_err(|e| stopped(path, e))?,
                Ok(_) => fs::remove_file(path).map_err(|e| stopped(path, e))?,
                Err(error) => return Err(stopped(path, error)),
            }
        }
        #[cfg(not(windows))]
        drop(lock);
        fs::remove_dir(&folder).map_err(|e| stopped(&folder, e))?;
        Ok(tree.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Definition;

    fn library() -> (tempfile::TempDir, Manager) {
        let tmp = tempfile::tempdir().unwrap();
        let manager = Manager::open(Some(tmp.path().join("lab.json"))).unwrap();
        (tmp, manager)
    }

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).unwrap();
        #[cfg(unix)]
        for dir in [path.parent().unwrap(), path] {
            fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        }
    }

    /// What a move to Trash leaves: the image, its identity file and whose it was.
    fn trashed(manager: &Manager, name: &str) -> (MachineId, PathBuf) {
        let id = MachineId::new_v4();
        let folder = manager.machines_folder().join(format!("{id}.trash"));
        private_dir(&folder);
        fs::write(folder.join("disk.qcow2"), vec![7; 8192]).unwrap();
        let spec = serde_json::json!({"version": 1, "machine": id, "disk": {"id": MachineId::new_v4(), "gib": 4}});
        fs::write(folder.join("spec.json"), spec.to_string()).unwrap();
        note_trashed(&folder, Some((name, "Linux")));
        (id, folder)
    }

    fn media(manager: &Manager, name: &str, bytes: usize) -> PathBuf {
        fs::create_dir_all(manager.media_folder()).unwrap();
        let path = manager.media_folder().join(name);
        fs::write(&path, vec![1; bytes]).unwrap();
        path
    }

    fn item<'a>(inventory: &'a MediaInventory, path: &Path) -> &'a MediaItem {
        inventory.items.iter().find(|item| item.path == path).unwrap_or_else(|| panic!("{} listed", path.display()))
    }

    #[test]
    fn an_empty_library_lists_nothing_and_reclaims_nothing() {
        let (_tmp, manager) = library();
        let inventory = manager.media_inventory(&[]);
        assert!(inventory.items.is_empty() && inventory.notes.is_empty());
        assert_eq!(inventory.totals, MediaTotals::default());
        assert!(manager.empty_trash(None).unwrap().is_empty());
    }

    #[test]
    fn files_are_classified_by_where_they_are_and_who_uses_them() {
        let (tmp, mut manager) = library();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        let spare = media(&manager, "spare.iso", 4096);
        let chosen = media(&manager, "chosen.iso", 4096);
        let floppy = media(&manager, "boot.img", 1_474_560);
        let partial = media(&manager, "download.part", 10);
        let outside = tmp.path().join("elsewhere.iso");
        fs::write(&outside, [0; 100]).unwrap();
        let gone = tmp.path().join("gone.iso");
        fs::create_dir(manager.media_folder().join("folder")).unwrap();
        let (_, trash) = trashed(&manager, "Old lab");
        let leftover = manager.machines_folder().join(MachineId::new_v4().to_string());
        private_dir(&leftover);
        fs::write(leftover.join("disk.raw"), [0; 512]).unwrap();
        fs::write(leftover.join("apple-disk.json"), r#"{"version":1,"disk":{"gib":8}}"#).unwrap();

        let session = [(id, chosen.clone()), (id, outside.clone()), (id, gone.clone())];
        let inventory = manager.media_inventory(&session);
        let kinds = [&spare, &chosen, &floppy, &partial, &outside, &gone, &trash, &leftover]
            .map(|path| (item(&inventory, path).kind, item(&inventory, path).place));
        use MediaKind::{Disc, Floppy, LeftoverDisk, OtherFile, TrashedDisk};
        use MediaPlace::{Library, Outside};
        assert_eq!(
            kinds,
            [
                (Disc, Library),
                (Disc, Library),
                (Floppy, Library),
                (OtherFile, Library),
                (Disc, Outside),
                (Disc, Outside),
                (TrashedDisk, Library),
                (LeftoverDisk, Library)
            ]
        );
        // The folder inside Media is not entered or listed.
        assert_eq!(inventory.items.len(), 8);
        // Only what no machine uses, inside the library, can go: two Media files and the Trash folder.
        let deletable: Vec<_> = inventory.items.iter().filter(|item| item.deletable()).map(|item| &item.path).collect();
        assert_eq!(deletable.len(), 4, "{deletable:?}");
        assert!(deletable.iter().all(|path| [&spare, &floppy, &partial, &trash].contains(path)));
        assert_eq!(item(&inventory, &chosen).used_by[0].name, "Lab");
        assert!(item(&inventory, &outside).exists && !item(&inventory, &gone).exists);
        assert!(item(&inventory, &outside).kept_because.as_ref().unwrap().contains("Outside the library"));
        let old = item(&inventory, &trash);
        assert_eq!((old.name.as_str(), old.logical_bytes, old.format), ("Old lab", Some(4 << 30), Some("QCOW2")));
        let left = item(&inventory, &leftover);
        assert_eq!((left.logical_bytes, left.engine), (Some(8 << 30), Some("Apple Virtualization")));
        assert!(left.used_by.is_empty() && !left.deletable());
        assert_eq!(inventory.totals.trash_bytes, old.disk_bytes.unwrap());
        assert!(inventory.totals.reclaimable_bytes >= old.disk_bytes.unwrap());
        assert!(inventory.totals.reclaimable_bytes < inventory.totals.media_bytes + inventory.totals.trash_bytes);
    }

    /// A machine's own disks are listed with the capacity the library records and are never offered for deletion.
    #[cfg(qemu_host)]
    #[test]
    fn a_machines_system_and_data_disks_are_listed_as_used_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("lab.json");
        let (id, disk, data) = (MachineId::new_v4(), MachineId::new_v4(), MachineId::new_v4());
        let library = serde_json::json!({"version": 2, "library": {"machines": [{
            "id": id,
            "config": {"name": "Lab", "guest": "Linux", "cpus": 1, "memory_mib": 1024, "disk_gib": 6,
                       "network": "disconnected", "architecture": "x86_64", "firmware": "bios"},
            "disk": {"id": disk, "gib": 6, "architecture": "x86_64", "firmware": "bios"},
            "data_disks": [{"id": data, "gib": 3}],
        }]}});
        fs::write(&path, library.to_string()).unwrap();
        let manager = Manager::open(Some(path)).unwrap();
        let folder = manager.machines_folder().join(id.to_string());
        private_dir(&folder);
        fs::write(folder.join("spec.json"), "{}").unwrap();
        fs::write(folder.join("disk.qcow2"), vec![1; 8192]).unwrap();
        fs::write(storage::data_image(&folder, data), vec![1; 4096]).unwrap();

        let inventory = manager.media_inventory(&[]);
        let rows: Vec<_> = inventory
            .items
            .iter()
            .map(|item| (item.kind, item.logical_bytes, item.used_by[0].name.as_str(), item.deletable()))
            .collect();
        assert_eq!(
            rows,
            [(MediaKind::SystemDisk, Some(6 << 30), "Lab", false), (MediaKind::DataDisk, Some(3 << 30), "Lab", false)]
        );
        assert_eq!(item(&inventory, &folder.join("disk.qcow2")).format, Some("QCOW2"));
        assert!(inventory.totals.disks_bytes > 0 && inventory.totals.reclaimable_bytes == 0);
        // The folder of a machine in the library is not a leftover, and emptying Trash does not see it.
        assert!(manager.empty_trash(None).unwrap().is_empty());
        assert!(manager.empty_trash(Some(id)).is_err() && folder.join("disk.qcow2").is_file());
    }

    /// A disc is matched to the catalog by name and size alone, and says that its contents were not read.
    #[test]
    fn a_disc_named_and_sized_like_a_catalog_image_is_matched_but_not_called_verified() {
        let (_tmp, manager) = library();
        let image = &catalog::IMAGES[0];
        fs::create_dir_all(manager.media_folder()).unwrap();
        // A sparse file of the pinned length: no installer was downloaded for this test.
        let path = manager.media_folder().join(image.filename);
        fs::File::create(&path).unwrap().set_len(image.iso_size).unwrap();
        let other = media(&manager, "renamed.iso", 16);
        let drivers = manager.media_folder().join(catalog::virtio_win().filename);
        fs::File::create(&drivers).unwrap().set_len(catalog::virtio_win().iso_size).unwrap();
        let inventory = manager.media_inventory(&[]);
        assert_eq!(item(&inventory, &drivers).kind, MediaKind::DriverDisc);
        let found = item(&inventory, &path).catalog.clone().expect("matched");
        assert_eq!((found.id, found.checksum_verified), (image.id, false));
        assert_eq!(item(&inventory, &path).logical_bytes, Some(image.iso_size));
        assert_eq!(item(&inventory, &other).catalog, None);
    }

    /// A disk that was started once keeps `launch.json`, and one that was in Trash before keeps its record.
    /// Neither stops its deletion, and emptying Trash leaves a kept disk alone.
    #[cfg(qemu_host)]
    #[test]
    fn a_disk_without_a_machine_is_deleted_with_its_launch_record_and_frees_its_space() {
        let (_tmp, manager) = library();
        let (id, disk) = (MachineId::new_v4(), MachineId::new_v4());
        let folder = manager.machines_folder().join(id.to_string());
        private_dir(&folder);
        let spec = serde_json::json!({"version": 1, "machine": id, "code": null,
            "disk": {"id": disk, "gib": 2, "architecture": "x86_64", "firmware": "bios"}});
        fs::write(folder.join("spec.json"), spec.to_string()).unwrap();
        fs::write(folder.join("disk.qcow2"), vec![7; 8192]).unwrap();
        fs::write(folder.join("launch.json"), r#"{"args":["qemu"]}"#).unwrap();
        note_trashed(&folder, Some(("Earlier name", "Linux")));

        let listed = manager.media_inventory(&[]);
        let kept = item(&listed, &folder);
        assert_eq!((kept.kind, kept.machine, kept.logical_bytes), (MediaKind::LeftoverDisk, Some(id), Some(2 << 30)));
        assert!(kept.deletable(), "{:?}", kept.kept_because);
        assert!(listed.totals.reclaimable_bytes >= kept.disk_bytes.unwrap(), "its space counts as freeable");
        // Not in Trash, so emptying Trash leaves it alone.
        assert!(manager.empty_trash(None).unwrap().is_empty() && folder.join("disk.qcow2").is_file());

        // A file BoxCraft did not put there is named, beside the row and in the refusal, and nothing goes.
        fs::write(folder.join("notes.txt"), b"mine").unwrap();
        let refused = item(&manager.media_inventory(&[]), &folder).kept_because.clone().unwrap();
        assert!(refused.contains("notes.txt"), "{refused}");
        assert!(manager.delete_kept_disk(id).unwrap_err().contains("notes.txt") && folder.join("disk.qcow2").is_file());
        fs::remove_file(folder.join("notes.txt")).unwrap();

        let deleted = manager.delete_kept_disk(id).unwrap();
        assert!(deleted.bytes_freed >= 8192 && !folder.exists(), "{deleted:?}");
        let after = manager.media_inventory(&[]);
        assert!(after.items.iter().all(|item| item.machine != Some(id)));
        assert!(after.totals.disks_bytes < listed.totals.disks_bytes);
    }

    /// An Apple Virtualization disk a removal kept, with the definition it saved and from before definitions
    /// were saved, is deleted like a QEMU disk, and not while its guest holds the disk.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn a_kept_apple_disk_is_deleted_with_or_without_its_saved_definition_and_not_while_in_use() {
        let (_tmp, manager) = library();
        let apple = |definition: bool| {
            let (id, disk) = (MachineId::new_v4(), MachineId::new_v4());
            let folder = manager.machines_folder().join(id.to_string());
            private_dir(&folder);
            let spec = serde_json::json!({"version": 1, "machine": id,
                "disk": {"id": disk, "gib": 1, "architecture": "aarch64", "firmware": "uefi"}});
            for (name, bytes) in [
                ("apple-disk.json", spec.to_string().into_bytes()),
                ("disk.raw", vec![3; 1 << 16]),
                ("apple-efi", vec![4; 4096]),
                ("mac-hardware-model", vec![5; 64]),
            ] {
                fs::write(folder.join(name), bytes).unwrap();
                fs::set_permissions(folder.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            }
            if definition {
                let machine = crate::Machine {
                    id,
                    config: Definition { name: "macOS 27".into(), ..Default::default() },
                    disk: None,
                    forwards: Vec::new(),
                    shares: Vec::new(),
                    data_disks: Vec::new(),
                    created: None,
                };
                crate::storage::keep_definition(&folder, &machine).unwrap();
            }
            (id, folder)
        };
        let (named, named_folder) = apple(true);
        let (bare, bare_folder) = apple(false);
        let listed = manager.media_inventory(&[]);
        assert_eq!(item(&listed, &named_folder).name, "macOS 27");
        assert_eq!(item(&listed, &bare_folder).name, bare.to_string(), "listed by its folder ID");
        for folder in [&named_folder, &bare_folder] {
            let row = item(&listed, folder);
            assert_eq!(
                (row.kind, row.engine, row.deletable()),
                (MediaKind::LeftoverDisk, Some("Apple Virtualization"), true)
            );
        }

        // A running guest holds the lock on the identity file.
        let held = fs::File::open(named_folder.join("apple-disk.json")).unwrap();
        held.lock().unwrap();
        let refused = item(&manager.media_inventory(&[]), &named_folder).kept_because.clone().unwrap();
        assert!(refused.contains("in use"), "{refused}");
        assert!(manager.delete_kept_disk(named).is_err() && named_folder.join("disk.raw").is_file());
        // Unlocked first, for the reason given in the trash test below.
        held.unlock().unwrap();
        drop(held);

        for (id, folder) in [(named, &named_folder), (bare, &bare_folder)] {
            let deleted = manager.delete_kept_disk(id).unwrap();
            assert!(deleted.bytes_freed >= 1 << 16 && !folder.exists(), "{deleted:?}");
        }
        assert!(manager.media_inventory(&[]).items.is_empty());
    }

    #[test]
    fn a_disc_a_machine_uses_is_kept_and_an_unused_one_is_deleted() {
        let (_tmp, mut manager) = library();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        let (used, spare) = (media(&manager, "used.iso", 64), media(&manager, "spare.iso", 64));
        let refused = manager.remove_media_file("used.iso", &[(id, used.clone())]).unwrap_err();
        assert!(refused.contains("Used by Lab") && refused.contains("Nothing was deleted"), "{refused}");
        assert!(used.exists());
        assert_eq!(manager.remove_media_file("spare.iso", &[(id, used.clone())]).unwrap().path, spare);
        assert!(!spare.exists() && used.exists());
        // Once the machine lets go of it, the same request deletes it.
        manager.remove_media_file("used.iso", &[]).unwrap();
        assert!(!used.exists());
    }

    #[test]
    fn a_running_download_is_kept_and_an_interrupted_one_can_be_deleted() {
        let (_tmp, manager) = library();
        // What the catalog downloader keeps in the folder: the bytes so far and the file it holds locked.
        let part = media(&manager, "alpine.iso.4096.part", 64);
        let claim = media(&manager, "alpine.iso.boxcraft-lock", 0);
        let direct = media(&manager, "own.iso.boxcraft-partial", 64);
        let other = media(&manager, "debian.iso.4096.part", 64);
        let held = [&claim, &direct].map(|path| {
            let file = fs::File::open(path).unwrap();
            file.lock().unwrap();
            file
        });
        let listed = manager.media_inventory(&[]);
        for path in [&part, &claim, &direct] {
            assert!(!item(&listed, path).deletable(), "{}", path.display());
            let name = path.file_name().unwrap().to_str().unwrap();
            let refused = manager.remove_media_file(name, &[]).unwrap_err();
            assert!(refused.contains("download") && path.exists(), "{refused}");
        }
        assert!(item(&listed, &other).deletable(), "nothing downloads this one");
        // Once the download has stopped, what it left can go. Unlocked first, because a process that another test
        // starts can hold a copy of the open files for a moment.
        held.iter().for_each(|file| file.unlock().unwrap());
        drop(held);
        for name in ["alpine.iso.4096.part", "own.iso.boxcraft-partial"] {
            manager.remove_media_file(name, &[]).unwrap();
        }
        assert!(!part.exists() && !direct.exists());
    }

    #[test]
    fn hostile_names_delete_nothing() {
        let (tmp, manager) = library();
        let inside = media(&manager, "keep.iso", 64);
        let outside = tmp.path().join("outside.iso");
        fs::write(&outside, [0; 64]).unwrap();
        fs::create_dir(manager.media_folder().join("folder.iso")).unwrap();
        let absolute = outside.to_string_lossy().into_owned();
        for name in
            ["../outside.iso", "..", ".", "", "/", "Media/keep.iso", "./keep.iso", "keep.iso/", "a\0b", &absolute]
        {
            let refused = manager.remove_media_file(name, &[]).unwrap_err();
            assert!(refused.contains("not a file name"), "{name:?}: {refused}");
        }
        for name in ["missing.iso", "folder.iso"] {
            assert!(manager.remove_media_file(name, &[]).unwrap_err().contains("Nothing was deleted"));
        }
        assert!(inside.exists() && outside.exists() && manager.media_folder().join("folder.iso").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn links_planted_in_media_or_trash_are_listed_and_never_followed() {
        use std::os::unix::fs::symlink;
        let (tmp, manager) = library();
        let victim = tmp.path().join("victim");
        fs::create_dir(&victim).unwrap();
        fs::write(victim.join("precious.iso"), [9; 64]).unwrap();
        fs::write(victim.join("disk.qcow2"), [9; 64]).unwrap();
        media(&manager, "real.iso", 64);
        let link = manager.media_folder().join("link.iso");
        symlink(victim.join("precious.iso"), &link).unwrap();
        // A whole Trash folder that is a link, and a real one with a link inside it.
        let (_, real) = trashed(&manager, "Real");
        let fake = manager.machines_folder().join(format!("{}.trash", MachineId::new_v4()));
        symlink(&victim, &fake).unwrap();
        let (holding, holder) = trashed(&manager, "Holder");
        symlink(victim.join("disk.qcow2"), holder.join("captures")).unwrap();

        let inventory = manager.media_inventory(&[]);
        for path in [&link, &fake, &holder] {
            let reason = item(&inventory, path).kept_because.clone().expect("kept");
            assert!(reason.contains("link"), "{reason}");
        }
        assert_eq!(item(&inventory, &link).disk_bytes, None);
        assert!(manager.remove_media_file("link.iso", &[]).unwrap_err().contains("A link"));
        assert!(manager.empty_trash(Some(holding)).unwrap_err().contains("Nothing was deleted"));
        // Emptying everything deletes the one real folder and reports the two it kept.
        let outcomes = manager.empty_trash(None).unwrap();
        let deleted: Vec<_> = outcomes.iter().filter(|outcome| outcome.deleted).map(|outcome| &outcome.path).collect();
        assert_eq!(deleted, [&real]);
        assert_eq!(outcomes.iter().filter(|outcome| outcome.reason.is_some()).count(), 2);
        assert!(!real.exists() && link.is_symlink() && fake.is_symlink());
        assert!(holder.join("disk.qcow2").is_file() && holder.join("spec.json").is_file());
        assert!(victim.join("precious.iso").is_file() && victim.join("disk.qcow2").is_file());
    }

    #[test]
    fn emptying_trash_frees_the_folder_and_says_how_much() {
        let (_tmp, manager) = library();
        let (first, one) = trashed(&manager, "One");
        let (_, two) = trashed(&manager, "Two");
        fs::create_dir(one.join("tpm")).unwrap();
        fs::write(one.join("tpm/state"), [1; 4096]).unwrap();
        let listed = item(&manager.media_inventory(&[]), &one).disk_bytes.unwrap();
        let outcomes = manager.empty_trash(Some(first)).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!((outcomes[0].deleted, outcomes[0].bytes, outcomes[0].name.as_deref()), (true, listed, Some("One")));
        assert!(!one.exists() && two.join("disk.qcow2").is_file());
        // A second request finds nothing of that machine.
        assert!(manager.empty_trash(Some(first)).unwrap_err().contains("holds no disk"));
        assert_eq!(manager.empty_trash(None).unwrap().len(), 1);
        assert!(!two.exists() && manager.machines_folder().is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn a_trash_folder_that_cannot_be_emptied_completely_keeps_every_file() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, mut manager) = library();
        // A folder inside it that this account cannot change: deleting would stop halfway.
        let (locked, folder) = trashed(&manager, "Locked");
        fs::create_dir(folder.join("captures")).unwrap();
        fs::write(folder.join("captures/a.pcap"), [1; 64]).unwrap();
        fs::set_permissions(folder.join("captures"), fs::Permissions::from_mode(0o500)).unwrap();
        // A disk another BoxCraft is working on.
        let (busy, held) = trashed(&manager, "Busy");
        let lock = fs::File::open(held.join("spec.json")).unwrap();
        lock.lock().unwrap();
        // A folder whose machine is in the library again.
        let back = manager.create(Definition { name: "Back".into(), ..Default::default() }).unwrap();
        let again = manager.machines_folder().join(format!("{back}.trash"));
        private_dir(&again);
        fs::write(again.join("disk.qcow2"), [1; 64]).unwrap();

        let before = |folder: &Path| fs::read_dir(folder).unwrap().count();
        let counts = [before(&folder), before(&held), before(&again)];
        for (id, word) in [(locked, "cannot be changed"), (busy, "in use"), (back, "in the library")] {
            let refused = manager.empty_trash(Some(id)).unwrap_err();
            assert!(refused.contains(word) && refused.contains("Nothing was deleted"), "{refused}");
        }
        let outcomes = manager.empty_trash(None).unwrap();
        assert!(outcomes.len() == 3 && outcomes.iter().all(|outcome| !outcome.deleted && outcome.reason.is_some()));
        assert_eq!(counts, [before(&folder), before(&held), before(&again)]);
        assert!(folder.join("captures/a.pcap").is_file() && folder.join("disk.qcow2").is_file());
        fs::set_permissions(folder.join("captures"), fs::Permissions::from_mode(0o700)).unwrap();
        // A process another test starts can hold a copy of the open file until its `exec`. Closing ours would
        // leave the lock with that copy, unlocking does not.
        lock.unlock().unwrap();
        drop(lock);
        assert!(manager.empty_trash(Some(busy)).unwrap()[0].deleted);
    }

    #[test]
    fn saved_boot_kernel_in_media_folder_is_tracked_and_refused_for_deletion() {
        let (_tmp, mut manager) = library();
        let id = manager.create(Definition { name: "KernelLab".into(), ..Default::default() }).unwrap();
        let media = manager.media_folder();
        fs::create_dir_all(&media).unwrap();
        let kernel = media.join("vmlinuz");
        fs::write(&kernel, b"fake-kernel").unwrap();
        media::set_kernel(manager.path(), id, Some(&kernel)).unwrap();

        let inv = manager.media_inventory(&[]);
        let listed = item(&inv, &kernel);
        assert_eq!(listed.used_by.len(), 1);
        assert_eq!(listed.used_by[0].role, "saved kernel");
        let refused = manager.remove_media_file("vmlinuz", &[]).unwrap_err();
        assert!(refused.contains("saved kernel") && refused.contains("Nothing was deleted"), "{refused}");
        assert!(kernel.is_file());

        media::set_kernel(manager.path(), id, None).unwrap();
        manager.remove_media_file("vmlinuz", &[]).unwrap();
        assert!(!kernel.exists());
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn linked_raw_disk_in_media_folder_is_protected_while_attached_and_while_kept() {
        if boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg).is_none() {
            eprintln!("qemu-img is not installed; skipping linked raw disk media protection test");
            return;
        }
        let (_tmp, mut manager) = library();
        let raw = media(&manager, "legacy.raw", 2 * 512);
        let id = manager.link_raw_disk(&raw, Some("Linked".into()), None, &Definition::default()).unwrap();

        let inv = manager.media_inventory(&[]);
        let listed = item(&inv, &raw);
        assert_eq!(listed.used_by.len(), 1);
        assert_eq!(listed.used_by[0].role, "linked raw disk");
        let refused = manager.remove_media_file("legacy.raw", &[]).unwrap_err();
        assert!(refused.contains("linked raw disk") && refused.contains("Nothing was deleted"), "{refused}");
        assert!(raw.is_file());

        // Removing the definition keeps the overlay; the linked source must stay protected while the overlay is kept.
        manager.remove(id).unwrap();
        let inv = manager.media_inventory(&[]);
        let listed = item(&inv, &raw);
        assert_eq!(listed.used_by.len(), 1);
        assert_eq!(listed.used_by[0].state, "kept");
        let refused = manager.remove_media_file("legacy.raw", &[]).unwrap_err();
        assert!(refused.contains("kept disk") && refused.contains("Nothing was deleted"), "{refused}");
        assert!(raw.is_file());

        // Deleting the kept overlay releases the reference so media cleanup can now delete the file.
        manager.delete_kept_disk(id).unwrap();
        manager.remove_media_file("legacy.raw", &[]).unwrap();
        assert!(!raw.exists());
    }
}
