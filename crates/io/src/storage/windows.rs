//! Hyper-V storage uses one owned dynamically expanding VHDX and its identity file.
use super::tree::{self, Change};
use super::{Disk, DiskLease, Error, Library, Machine, MachineId, Path, PathBuf, SnapshotAction};
use boxcraft_model::{Architecture, Firmware};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};

/// The machine folder's VHDX, which the temporary Hyper-V VM attaches.
pub const IMAGE: &str = "disk.vhdx";
pub(super) const SPEC: &str = "hyperv-disk.json";
const STAGE: &str = "staging.tmp";
const SIGNATURE: &[u8; 8] = b"vhdxfile";
const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    version: u8,
    machine: MachineId,
    disk: Disk,
}

pub(super) const ENGINE: super::Engine = super::Engine::HyperV;

/// Whether the disk in this machine folder is this engine's: its identity file is there.
pub(super) fn owns(dir: &Path) -> bool {
    dir.join(SPEC).symlink_metadata().is_ok()
}

/// The disk a machine folder of this engine holds, as its identity file describes it.
pub(super) fn folder_disk(dir: &Path, id: MachineId) -> Result<Disk, Error> {
    let mut bytes = Vec::new();
    owned_file(&dir.join(SPEC))?.take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err(disk_error("Oversized disk metadata"));
    }
    let spec: Spec = serde_json::from_slice(&bytes)?;
    if spec.version != 1 || spec.machine != id {
        return Err(disk_error("Disk identity does not match its folder"));
    }
    Ok(spec.disk)
}

fn disk_error(message: &str) -> Error {
    Error::Disk(message.into())
}

fn supported(disk: &Disk) -> bool {
    matches!(
        (disk.architecture, disk.firmware),
        (Architecture::X86, Firmware::Bios) | (Architecture::X86_64, Firmware::Bios | Firmware::Uefi)
    )
}

// shortcut: no owner or ACL check. The directories inherit the permissions of the library's
// folder, so keep the library in a private folder. Add an ACL check for shared computers.
pub fn directory(path: &Path, id: MachineId) -> Result<PathBuf, Error> {
    let mut root = std::path::absolute(path)?.into_os_string();
    root.push(".machines");
    let root = PathBuf::from(root);
    let dir = root.join(id.to_string());
    for part in [&root, &dir] {
        match fs::symlink_metadata(part) {
            // Links and junctions are not directories here.
            Ok(md) if md.is_dir() => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(_) => return Err(disk_error("Expected real BoxCraft machine directories")),
        }
    }
    Ok(dir)
}

fn owned_file(path: &Path) -> Result<File, Error> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(disk_error("Expected a regular BoxCraft disk file"));
    }
    Ok(File::open(path)?)
}

/// Hyper-V writes the image itself, so the file is one its own tools accept.
fn new_vhdx(image: &Path, bytes: u64) -> Result<(), Error> {
    use std::os::windows::process::CommandExt;
    let root = std::env::var_os("SystemRoot").ok_or_else(|| disk_error("SystemRoot is unavailable"))?;
    let output = std::process::Command::new(PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        // The path and size travel as data, never as PowerShell code.
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg("$ErrorActionPreference = 'Stop'; Import-Module Hyper-V; $null = New-VHD -Path $env:BOXCRAFT_VHDX -SizeBytes ([uint64]$env:BOXCRAFT_BYTES) -Dynamic")
        .env("BOXCRAFT_VHDX", image)
        .env("BOXCRAFT_BYTES", bytes.to_string())
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let reason = detail.lines().find(|line| !line.trim().is_empty()).unwrap_or("no reason given");
        // Hyper-V gives no reason for a path it finds too long, the one cause seen so far.
        let length = image.as_os_str().len();
        let hint = if length >= 260 {
            format!(
                " The disk path has {length} characters and Hyper-V takes fewer than 260. Keep the library in a folder with a shorter path."
            )
        } else {
            String::new()
        };
        return Err(Error::Disk(format!(
            "Hyper-V could not create the disk: {}{hint}",
            reason.chars().take(220).collect::<String>()
        )));
    }
    Ok(())
}

pub fn allocate(path: &Path, previous: &Library, next: &Library, id: MachineId) -> Result<(), Error> {
    allocate_with(path, previous, next, id, new_vhdx)
}

fn allocate_with(
    path: &Path,
    previous: &Library,
    next: &Library,
    id: MachineId,
    create: impl FnOnce(&Path, u64) -> Result<(), Error>,
) -> Result<(), Error> {
    let disk = next
        .machines
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.disk.clone())
        .ok_or_else(|| disk_error("Missing disk allocation definition"))?;
    if !supported(&disk) {
        return Err(disk_error("Hyper-V disks require 64-bit x86 with BIOS or UEFI, or 32-bit x86 with BIOS"));
    }
    crate::save_prepared(path, previous, next, || {
        let dir = directory(path, id)?;
        match fs::create_dir(dir.parent().expect("machine directory has a parent")) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        directory(path, id)?;
        // Exclusive directory creation: never open or overwrite an existing machine's files.
        fs::create_dir(&dir)?;
        let image = dir.join(IMAGE);
        let result = (|| {
            create(&image, u64::from(disk.gib) * GIB)?;
            image_file(&image)?;
            let mut spec = OpenOptions::new().create_new(true).write(true).open(dir.join(SPEC))?;
            spec.write_all(&serde_json::to_vec(&Spec { version: 1, machine: id, disk })?)?;
            spec.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            // Only paths inside the directory this call created; never remove unrelated files.
            let _ = fs::remove_file(dir.join(SPEC));
            let _ = fs::remove_file(image);
            let _ = fs::remove_dir(dir);
        }
        result
    })
}

fn image_file(image: &Path) -> Result<(), Error> {
    let mut signature = [0; 8];
    owned_file(image)?.read_exact(&mut signature)?;
    if &signature != SIGNATURE {
        return Err(disk_error("The BoxCraft disk is not a VHDX image"));
    }
    Ok(())
}

fn lock(path: &Path, id: MachineId) -> Result<Option<File>, Error> {
    let file = owned_file(&directory(path, id)?.join(SPEC))?;
    match file.try_lock().map_err(std::io::Error::from) {
        Ok(()) => Ok(Some(file)),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A running guest keeps the identity file locked, in this process or another.
pub fn disk_busy(path: &Path, id: MachineId) -> Result<bool, Error> {
    Ok(lock(path, id)?.is_none())
}

pub fn lease(path: &Path, machine: &Machine) -> Result<DiskLease, Error> {
    let dir = directory(path, machine.id)?;
    let image = dir.join(IMAGE);
    let hyperv_lock = lock(path, machine.id)?.ok_or_else(|| disk_error("This disk is already in use"))?;
    // Windows byte locks are mandatory, so read through the handle that holds the lock.
    let mut bytes = Vec::new();
    (&hyperv_lock).take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err(disk_error("Oversized disk metadata"));
    }
    let spec: Spec = serde_json::from_slice(&bytes)?;
    if spec.version != 1
        || spec.machine != machine.id
        || machine.disk.as_ref().is_some_and(|disk| disk != &spec.disk)
        || !supported(&spec.disk)
    {
        return Err(disk_error("Hyper-V disk identity does not match the library"));
    }
    let mut expected = machine.clone();
    expected.disk = Some(spec.disk.clone());
    expected.validate_disk()?;
    // The capacity inside the image is checked by Hyper-V before every boot.
    image_file(&image)?;
    let snapshots = saved(&dir)?;
    Ok(DiskLease::native(dir, image, spec.disk, hyperv_lock, snapshots))
}

impl DiskLease {
    /// Duplicate the locked handle so the exclusive lease can outlive this value: the
    /// desktop session keeps it, and a detached Hyper-V console inherits it.
    pub fn hyperv_lock(&self) -> Result<File, Error> {
        Ok(self.native.as_ref().ok_or_else(|| disk_error("This is not a Hyper-V disk"))?.try_clone()?)
    }
}

// A snapshot is a whole copy of the powered-off image kept beside it. Hyper-V checkpoints
// belong to a registered VM, and a differencing chain would make every boot depend on its parents.
fn snapshot_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("snapshot-{name}.vhdx"))
}

fn saved(dir: &Path) -> Result<Vec<String>, Error> {
    let mut names: Vec<String> = fs::read_dir(dir)?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter_map(|file| file.strip_prefix("snapshot-")?.strip_suffix(".vhdx").map(str::to_owned))
        .filter(|name| super::validate_name(name).is_ok())
        .collect();
    names.sort_by_key(|name| name.to_ascii_lowercase());
    Ok(names)
}

fn same(a: File, b: File) -> Result<bool, Error> {
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (BufReader::with_capacity(1 << 20, a), BufReader::with_capacity(1 << 20, b));
    loop {
        let (x, y) = (a.fill_buf()?, b.fill_buf()?);
        let n = x.len().min(y.len());
        if n == 0 {
            return Ok(x.is_empty() && y.is_empty());
        }
        if x[..n] != y[..n] {
            return Ok(false);
        }
        a.consume(n);
        b.consume(n);
    }
}

/// Copy a whole image to a private staging path, flush it and read it back against the source.
// shortcut: no free-space check, a full volume fails the copy and the stage is removed.
// Add a check when the io crate gains a Windows volume query.
fn copy_verified(source: &Path, stage: &Path) -> Result<(), Error> {
    image_file(source)?;
    let result = (|| {
        fs::copy(source, stage)?;
        File::options().write(true).open(stage)?.sync_all()?;
        if !same(owned_file(source)?, owned_file(stage)?)? {
            return Err(disk_error("The copy does not match its source. The original disk is unchanged."));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(stage);
    }
    result
}

/// The rename is the only step that changes a published file, so an interruption keeps the old one.
fn publish(stage: &Path, target: &Path) -> Result<(), Error> {
    fs::rename(stage, target).inspect_err(|_| drop(fs::remove_file(stage)))?;
    Ok(())
}

/// An independent copy in a new directory with its own identity file and no snapshots.
pub fn copy_disk(
    path: &Path,
    previous: &Library,
    next: &Library,
    id: MachineId,
    source: &DiskLease,
) -> Result<(), Error> {
    let disk = next
        .machines
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.disk.clone())
        .ok_or_else(|| disk_error("Missing clone definition"))?;
    let dir = directory(path, id)?;
    let stage = dir.with_file_name(format!("allocating-{id}"));
    let mut made = None;
    let result = crate::save_prepared(path, previous, next, || {
        if dir.try_exists()? {
            return Err(disk_error("A folder for the new machine already exists"));
        }
        // Exclusive directory creation: only files this call wrote are ever removed.
        fs::create_dir(&stage)?;
        made = Some(stage.clone());
        copy_verified(&source.image, &stage.join(IMAGE))?;
        let mut spec = OpenOptions::new().create_new(true).write(true).open(stage.join(SPEC))?;
        spec.write_all(&serde_json::to_vec(&Spec { version: 1, machine: id, disk })?)?;
        spec.sync_all()?;
        // Windows refuses to rename a directory that holds an open file.
        drop(spec);
        // The copy can take minutes. Publish only if the inventory is still the one that was read.
        if crate::load(path)? != *previous {
            return Err(Error::Conflict);
        }
        fs::rename(&stage, &dir)?;
        made = Some(dir.clone());
        Ok(())
    });
    if let (Err(_), Some(made)) = (&result, made) {
        let _ = fs::remove_file(made.join(SPEC));
        let _ = fs::remove_file(made.join(IMAGE));
        let _ = fs::remove_dir(made);
    }
    result
}

pub(super) fn snapshot(
    lease: &DiskLease,
    name: &str,
    action: SnapshotAction,
    description: Option<&str>,
) -> Result<(), Error> {
    super::validate_name(name)?;
    let file = snapshot_file(&lease.dir, name);
    let stage = lease.dir.join(STAGE);
    // Left by an interrupted edit. The lease makes it ours to discard.
    let _ = fs::remove_file(&stage);
    match action {
        // Windows file names ignore case.
        SnapshotAction::Create if lease.snapshots.iter().any(|n| n.eq_ignore_ascii_case(name)) => {
            Err(disk_error("A snapshot with this name already exists"))
        }
        SnapshotAction::Create if lease.snapshots.len() >= super::MAX_SNAPSHOTS => {
            Err(disk_error("Snapshot limit reached"))
        }
        SnapshotAction::Create => {
            copy_verified(&lease.image, &stage)?;
            let change = Change { create: Some(name), create_description: description, ..Default::default() };
            let result = recorded(lease, &change, || publish(&stage, &file));
            if result.is_err() {
                let _ = fs::remove_file(&stage);
            }
            result
        }
        _ if !lease.snapshots.iter().any(|n| n == name) => Err(disk_error("Snapshot not found")),
        SnapshotAction::Restore => {
            copy_verified(&file, &stage)?;
            let change = Change { restore: Some(name), ..Default::default() };
            let result = recorded(lease, &change, || publish(&stage, &lease.image));
            if result.is_err() {
                let _ = fs::remove_file(&stage);
            }
            result
        }
        SnapshotAction::Delete => {
            let gone = [name.to_owned()];
            recorded(lease, &Change { delete: &gone, ..Default::default() }, || Ok(fs::remove_file(file)?))
        }
    }
}

/// Make one rename or removal that changes the snapshots, with the snapshot tree's record written
/// around it as `tree` explains. A failed step has left the files as they were.
fn recorded(lease: &DiskLease, change: &Change, step: impl FnOnce() -> Result<(), Error>) -> Result<(), Error> {
    let plan = tree::prepare_offline(&lease.dir, &lease.snapshots, change)?;
    if let Err(error) = step() {
        tree::failed(&lease.dir, &lease.snapshots, change);
        return Err(error);
    }
    // Read the folder again: it is the authority on which snapshots exist. If it cannot be read now,
    // the record keeps what `before` wrote and the next read reconciles it.
    if let Ok(names) = saved(&lease.dir) {
        tree::after(&lease.dir, &names, change, &plan);
    }
    Ok(())
}

pub(super) fn rename_snapshot(lease: &DiskLease, from: &str, to: &str) -> Result<(), Error> {
    super::validate_name(to)?;
    if lease.snapshots.iter().any(|n| n.eq_ignore_ascii_case(to)) {
        return Err(disk_error("A snapshot with this name already exists"));
    }
    if !lease.snapshots.iter().any(|n| n == from) {
        return Err(disk_error("Snapshot not found"));
    }
    recorded(lease, &Change { rename: Some((from, to)), ..Default::default() }, || {
        Ok(fs::rename(snapshot_file(&lease.dir, from), snapshot_file(&lease.dir, to))?)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_model::Definition;

    fn fake(image: &Path, _: u64) -> Result<(), Error> {
        Ok(fs::write(image, SIGNATURE)?)
    }

    #[test]
    fn allocation_is_exclusive_recoverable_and_bound_to_the_original_machine() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("library.json");
        let id = MachineId::new_v4();
        let disk =
            Disk { id: MachineId::new_v4(), gib: 4, architecture: Architecture::X86_64, firmware: Firmware::Uefi };
        let cfg = Definition {
            name: "isolated fixture".into(),
            disk_gib: disk.gib,
            architecture: disk.architecture,
            firmware: disk.firmware,
            ..Definition::default()
        };
        let machine = Machine {
            id,
            config: cfg,
            disk: Some(disk.clone()),
            forwards: vec![],
            shares: vec![],
            data_disks: vec![],
            created: None,
        };
        let before = Library::default();
        let after = Library { machines: vec![machine.clone()], ..Default::default() };
        let dir = directory(&path, id).unwrap();

        // A failed image leaves nothing behind and no inventory entry.
        assert!(allocate_with(&path, &before, &after, id, |_, _| Err(disk_error("no Hyper-V"))).is_err());
        assert!(allocate_with(&path, &before, &after, id, |image, _| Ok(fs::write(image, b"not a disk")?)).is_err());
        assert!(!dir.exists());
        assert_eq!(crate::load(&path).unwrap(), before);

        let mut size = 0;
        allocate_with(&path, &before, &after, id, |image, bytes| {
            size = bytes;
            fake(image, bytes)
        })
        .unwrap();
        assert_eq!(size, 4 * GIB);
        assert_eq!(crate::load(&path).unwrap(), after);

        // One holder at a time, including a duplicate that outlives the lease.
        assert!(!disk_busy(&path, id).unwrap());
        let locked = lease(&path, &machine).unwrap();
        assert!(disk_busy(&path, id).unwrap());
        assert!(lease(&path, &machine).unwrap_err().to_string().contains("already in use"));
        let duplicate = locked.hyperv_lock().unwrap();
        drop(locked);
        assert!(lease(&path, &machine).is_err());
        drop(duplicate);

        // An existing directory is never replaced, and its image stays as it was.
        assert!(allocate_with(&path, &after, &after, id, |image, _| Ok(fs::write(image, b"replaced")?)).is_err());
        assert_eq!(fs::read(dir.join(IMAGE)).unwrap(), SIGNATURE);

        // Recovery after a lost inventory commit reads the profile back from the directory.
        let mut diskless = machine.clone();
        diskless.disk = None;
        assert_eq!(lease(&path, &diskless).unwrap().disk, disk);

        let mut different = machine.clone();
        different.disk.as_mut().unwrap().id = MachineId::new_v4();
        assert!(lease(&path, &different).unwrap_err().to_string().contains("identity"));
        different.id = MachineId::new_v4();
        assert!(lease(&path, &different).is_err());
        fs::write(dir.join(IMAGE), b"not a disk").unwrap();
        assert!(lease(&path, &machine).unwrap_err().to_string().contains("VHDX"));
    }

    fn fixture(path: &Path, content: &'static [u8]) -> (Library, Machine) {
        let disk =
            Disk { id: MachineId::new_v4(), gib: 4, architecture: Architecture::X86_64, firmware: Firmware::Uefi };
        let cfg = Definition {
            name: "isolated fixture".into(),
            disk_gib: disk.gib,
            architecture: disk.architecture,
            firmware: disk.firmware,
            ..Definition::default()
        };
        let machine = Machine {
            id: MachineId::new_v4(),
            config: cfg,
            disk: Some(disk),
            forwards: vec![],
            shares: vec![],
            data_disks: vec![],
            created: None,
        };
        let library = Library { machines: vec![machine.clone()], ..Default::default() };
        allocate_with(path, &Library::default(), &library, machine.id, |image, _| {
            Ok(fs::write(image, [SIGNATURE.as_slice(), content].concat())?)
        })
        .unwrap();
        (library, machine)
    }

    #[test]
    fn snapshots_are_whole_copies_that_restore_rename_and_delete_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("library.json");
        let (_, machine) = fixture(&path, b"one");
        let dir = directory(&path, machine.id).unwrap();
        let image = dir.join(IMAGE);
        let open = || lease(&path, &machine).unwrap();
        let edit = |name: &str, action| snapshot(&open(), name, action, None);
        let one = fs::read(&image).unwrap();

        edit("Base", SnapshotAction::Create).unwrap();
        assert!(edit("base", SnapshotAction::Create).unwrap_err().to_string().contains("already exists"));
        assert!(edit("../x", SnapshotAction::Create).is_err());
        fs::write(&image, [SIGNATURE.as_slice(), b"two"].concat()).unwrap();
        edit("Later", SnapshotAction::Create).unwrap();
        assert_eq!(open().snapshots, ["Base", "Later"]);

        // A running guest holds the lock, so no edit can start.
        let running = open();
        assert!(lease(&path, &machine).is_err());
        drop(running);

        edit("Base", SnapshotAction::Restore).unwrap();
        assert_eq!(fs::read(&image).unwrap(), one);
        assert!(edit("Missing", SnapshotAction::Restore).unwrap_err().to_string().contains("not found"));

        assert!(rename_snapshot(&open(), "Base", "later").is_err());
        rename_snapshot(&open(), "Base", "Clean").unwrap();
        assert_eq!(open().snapshots, ["Clean", "Later"]);
        edit("Later", SnapshotAction::Restore).unwrap();
        assert_ne!(fs::read(&image).unwrap(), one);
        edit("Clean", SnapshotAction::Restore).unwrap();
        assert_eq!(fs::read(&image).unwrap(), one);

        // A damaged snapshot is refused and the current disk stays.
        fs::write(snapshot_file(&dir, "Later"), b"not a disk").unwrap();
        assert!(edit("Later", SnapshotAction::Restore).unwrap_err().to_string().contains("VHDX"));
        assert_eq!(fs::read(&image).unwrap(), one);

        // A stage left by an interrupted edit is never listed and is cleared by the next edit.
        fs::write(dir.join(STAGE), b"partial").unwrap();
        assert_eq!(open().snapshots, ["Clean", "Later"]);
        edit("Later", SnapshotAction::Delete).unwrap();
        edit("Clean", SnapshotAction::Delete).unwrap();
        assert!(open().snapshots.is_empty());
        assert!(!dir.join(STAGE).exists());
        assert_eq!(fs::read(&image).unwrap(), one);
    }

    #[test]
    fn a_clone_is_a_verified_independent_copy_without_snapshots() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("library.json");
        let (library, machine) = fixture(&path, b"source");
        snapshot(&lease(&path, &machine).unwrap(), "Base", SnapshotAction::Create, None).unwrap();
        let mut copy = machine.clone();
        copy.id = MachineId::new_v4();
        copy.config.name = "copy".into();
        copy.disk.as_mut().unwrap().id = MachineId::new_v4();
        let mut next = library.clone();
        next.machines.push(copy.clone());
        let dir = directory(&path, copy.id).unwrap();
        let source = lease(&path, &machine).unwrap();

        // A stale inventory publishes nothing.
        assert!(copy_disk(&path, &Library::default(), &next, copy.id, &source).is_err());
        assert!(!dir.exists());
        assert_eq!(fs::read_dir(dir.parent().unwrap()).unwrap().count(), 1);

        copy_disk(&path, &library, &next, copy.id, &source).unwrap();
        assert_eq!(crate::load(&path).unwrap(), next);
        assert_eq!(fs::read(dir.join(IMAGE)).unwrap(), fs::read(&source.image).unwrap());
        let cloned = lease(&path, &copy).unwrap();
        assert_eq!(cloned.disk, copy.disk.clone().unwrap());
        assert!(cloned.snapshots.is_empty());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);

        // An existing folder is never replaced, and a change to the clone stays in the clone.
        fs::write(dir.join(IMAGE), [SIGNATURE.as_slice(), b"changed"].concat()).unwrap();
        assert!(copy_disk(&path, &next, &next, copy.id, &source).is_err());
        assert!(fs::read(dir.join(IMAGE)).unwrap().ends_with(b"changed"));
        assert!(fs::read(&source.image).unwrap().ends_with(b"source"));
    }

    #[test]
    fn only_x86_profiles_hyper_v_can_boot_are_allocated() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("library.json");
        let id = MachineId::new_v4();
        let disk =
            Disk { id: MachineId::new_v4(), gib: 4, architecture: Architecture::Aarch64, firmware: Firmware::Uefi };
        let cfg =
            Definition { disk_gib: 4, architecture: disk.architecture, firmware: disk.firmware, ..Default::default() };
        let after = Library {
            machines: vec![Machine {
                id,
                config: cfg,
                disk: Some(disk),
                forwards: vec![],
                shares: vec![],
                data_disks: vec![],
                created: None,
            }],
            ..Default::default()
        };
        assert!(allocate_with(&path, &Library::default(), &after, id, fake).unwrap_err().to_string().contains("x86"));
        assert!(!directory(&path, id).unwrap().exists());
    }
}
