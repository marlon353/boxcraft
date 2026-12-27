//! Native macOS storage uses an owned sparse raw image and its EFI variable file.
use super::{Disk, DiskLease, Error, Library, Machine, MachineId, Path, PathBuf, SnapshotAction};
use boxcraft_model::{Architecture, Firmware};
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

const IMAGE: &str = "disk.raw";
const EFI: &str = "apple-efi";
pub(super) const SPEC: &str = "apple-disk.json";
/// The platform of a macOS guest: its hardware model, its machine identifier and its auxiliary
/// storage. The helper (crates/host/native/main.swift) publishes all three once an install finishes.
const MAC_PLATFORM: [&str; 3] = ["mac-hardware-model", "mac-machine-id", "mac-aux"];
const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    version: u8,
    machine: MachineId,
    disk: Disk,
}

pub(super) const ENGINE: super::Engine = super::Engine::Apple;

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

pub fn directory(path: &Path, id: MachineId) -> Result<PathBuf, Error> {
    let mut root = std::path::absolute(path)?.into_os_string();
    root.push(".machines");
    let root = PathBuf::from(root);
    let dir = root.join(id.to_string());
    for part in [&root, &dir] {
        match fs::symlink_metadata(part) {
            Ok(md) if md.is_dir() && md.uid() == rustix::process::geteuid().as_raw() && md.mode() & 0o077 == 0 => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(_) => return Err(disk_error("Expected private BoxCraft machine directories")),
        }
    }
    Ok(dir)
}

fn owned_file(path: &Path) -> Result<File, Error> {
    let md = fs::symlink_metadata(path)?;
    let private = |md: &fs::Metadata| {
        md.is_file() && md.nlink() == 1 && md.uid() == rustix::process::geteuid().as_raw() && md.mode() & 0o077 == 0
    };
    if !private(&md) {
        return Err(disk_error("Expected a private regular BoxCraft disk file"));
    }
    let fd = OpenOptions::new().read(true).custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32).open(path)?;
    let opened = fd.metadata()?;
    if !private(&opened) || md.ino() != opened.ino() || md.dev() != opened.dev() {
        return Err(disk_error("BoxCraft disk file changed while opening"));
    }
    Ok(fd)
}

pub fn allocate(path: &Path, previous: &Library, next: &Library, id: MachineId) -> Result<(), Error> {
    let disk = next
        .machines
        .iter()
        .find(|m| m.id == id)
        .and_then(|m| m.disk.clone())
        .ok_or_else(|| disk_error("Missing disk allocation definition"))?;
    if !matches!((disk.architecture, disk.firmware), (Architecture::Aarch64, Firmware::Uefi)) {
        return Err(disk_error("Apple silicon disks require Arm64 and UEFI"));
    }
    crate::save_prepared(path, previous, next, || {
        let dir = directory(path, id)?;
        let root = dir.parent().expect("machine directory has a parent");
        match DirBuilder::new().mode(0o700).create(root) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        directory(path, id)?;
        // Exclusive directory creation: never open or overwrite an existing machine's files.
        DirBuilder::new().mode(0o700).create(&dir)?;
        let result = (|| {
            let image = OpenOptions::new().create_new(true).write(true).mode(0o600).open(dir.join(IMAGE))?;
            image.set_len(u64::from(disk.gib) * GIB)?;
            image.sync_all()?;
            let mut spec = OpenOptions::new().create_new(true).write(true).mode(0o600).open(dir.join(SPEC))?;
            let bytes = serde_json::to_vec(&Spec { version: 1, machine: id, disk })?;
            spec.write_all(&bytes)?;
            spec.sync_all()?;
            File::open(&dir)?.sync_all()?;
            File::open(root)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            // Only paths inside the directory this call created; never remove unrelated files.
            let _ = fs::remove_file(dir.join(SPEC));
            let _ = fs::remove_file(dir.join(IMAGE));
            let _ = fs::remove_dir(dir);
        }
        result
    })
}

pub fn apple_disk_busy(path: &Path, id: MachineId) -> Result<bool, Error> {
    let lock = owned_file(&directory(path, id)?.join(SPEC))?;
    match crate::Locked::try_new(lock) {
        Ok(_held) => Ok(false),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(true),
        Err(e) => Err(e.into()),
    }
}

pub fn lease(path: &Path, machine: &Machine) -> Result<DiskLease, Error> {
    let dir = directory(path, machine.id)?;
    let image = dir.join(IMAGE);
    let apple_lock = owned_file(&dir.join(SPEC))?;
    apple_lock.try_lock().map_err(std::io::Error::from).map_err(|e| {
        if e.kind() == ErrorKind::WouldBlock { disk_error("This disk is already in use") } else { Error::File(e) }
    })?;
    let mut bytes = Vec::new();
    (&apple_lock).take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err(disk_error("Oversized disk metadata"));
    }
    let spec: Spec = serde_json::from_slice(&bytes)?;
    if spec.version != 1
        || spec.machine != machine.id
        || machine.disk.as_ref().is_some_and(|disk| disk != &spec.disk)
        || !matches!((spec.disk.architecture, spec.disk.firmware), (Architecture::Aarch64, Firmware::Uefi))
    {
        return Err(disk_error("Apple disk identity does not match the library"));
    }
    let mut expected = machine.clone();
    expected.disk = Some(spec.disk.clone());
    expected.validate_disk()?;
    if owned_file(&image)?.metadata()?.len() != u64::from(spec.disk.gib) * GIB {
        return Err(disk_error("Apple disk size does not match the library"));
    }
    let vars = dir.join(EFI);
    match owned_file(&vars) {
        Ok(_) => {}
        Err(Error::File(e)) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(DiskLease::native(dir, image, spec.disk, apple_lock, Vec::new()))
}

impl DiskLease {
    /// Duplicate the open file description. The native helper keeps it as stdin
    /// so the exclusive lease survives the app exiting first.
    pub fn apple_boot_files(&self) -> Result<(PathBuf, File), Error> {
        let lock = self.native.as_ref().ok_or_else(|| disk_error("This is not an Apple disk"))?;
        Ok((self.dir.join(EFI), lock.try_clone()?))
    }

    /// Whether macOS is installed on this disk: its platform files are all there, each private. None of
    /// them means no install has finished. Some of them, or one that is not a private file, is refused.
    pub fn apple_macos(&self) -> Result<bool, Error> {
        self.native.as_ref().ok_or_else(|| disk_error("This is not an Apple disk"))?;
        let mut found = 0;
        for name in MAC_PLATFORM {
            match owned_file(&self.dir.join(name)) {
                Ok(_) => found += 1,
                Err(Error::File(e)) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        match found {
            0 => Ok(false),
            3 => Ok(true),
            _ => Err(disk_error("The macOS platform files of this machine are incomplete")),
        }
    }

    /// Remove what an install that was stopped left behind: the helper's unpublished auxiliary storage.
    pub fn apple_install_leftovers(&self) -> Result<(), Error> {
        for entry in fs::read_dir(&self.dir)? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            let temporary = name.strip_prefix("mac-aux-").or_else(|| name.strip_prefix("mac-"));
            if temporary.is_some_and(|rest| rest.parse::<MachineId>().is_ok()) {
                fs::remove_file(self.dir.join(&*name))?;
            }
        }
        Ok(())
    }
}

fn unsupported<T>() -> Result<T, Error> {
    Err(disk_error("Cloning and snapshots are not available for Apple disks"))
}

pub fn copy_disk(_: &Path, _: &Library, _: &Library, _: MachineId, _: &DiskLease) -> Result<(), Error> {
    unsupported()
}

pub(super) fn snapshot(_: &DiskLease, name: &str, _: SnapshotAction, _: Option<&str>) -> Result<(), Error> {
    super::validate_name(name)?;
    unsupported()
}

pub(super) fn rename_snapshot(_: &DiskLease, _: &str, to: &str) -> Result<(), Error> {
    super::validate_name(to)?;
    unsupported()
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_model::Definition;
    use std::os::unix::fs::symlink;

    #[test]
    fn allocation_is_sparse_exclusive_and_bound_to_the_original_machine() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("library.json");
        let id = MachineId::new_v4();
        let disk =
            Disk { id: MachineId::new_v4(), gib: 4, architecture: Architecture::Aarch64, firmware: Firmware::Uefi };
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
            disk: Some(disk),
            forwards: vec![],
            shares: vec![],
            data_disks: vec![],
            created: None,
        };
        let before = Library::default();
        let after = Library { machines: vec![machine.clone()], ..Default::default() };
        allocate(&path, &before, &after, id).unwrap();
        assert_eq!(crate::load(&path).unwrap(), after);
        let locked = lease(&path, &machine).unwrap();
        let image = locked.image.clone();
        let info = fs::metadata(&image).unwrap();
        assert_eq!(info.len(), 4 * GIB);
        // APFS should not allocate the logical length for an empty raw image.
        assert!(info.blocks() * 512 < info.len());
        assert!(lease(&path, &machine).unwrap_err().to_string().contains("already in use"));
        let (_, duplicate) = locked.apple_boot_files().unwrap();
        drop(locked);
        assert!(lease(&path, &machine).is_err());
        drop(duplicate);
        let valid = lease(&path, &machine).unwrap();
        assert!(allocate(&path, &after, &after, id).is_err());
        drop(valid);
        let mut different = machine.clone();
        different.disk.as_mut().unwrap().id = MachineId::new_v4();
        assert!(lease(&path, &different).unwrap_err().to_string().contains("identity"));
        fs::rename(&image, image.with_extension("original")).unwrap();
        symlink(image.with_extension("original"), &image).unwrap();
        assert!(lease(&path, &machine).unwrap_err().to_string().contains("private regular"));
    }

    #[test]
    fn macos_is_installed_only_when_every_platform_file_is_private_and_present() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("library.json");
        let id = MachineId::new_v4();
        let disk =
            Disk { id: MachineId::new_v4(), gib: 1, architecture: Architecture::Aarch64, firmware: Firmware::Uefi };
        let config = Definition {
            name: "Mac".into(),
            disk_gib: 1,
            architecture: Architecture::Aarch64,
            firmware: Firmware::Uefi,
            ..Definition::default()
        };
        let machine = Machine {
            id,
            config,
            disk: Some(disk),
            forwards: vec![],
            shares: vec![],
            data_disks: vec![],
            created: None,
        };
        let after = Library { machines: vec![machine.clone()], ..Default::default() };
        allocate(&path, &Library::default(), &after, id).unwrap();
        let leased = lease(&path, &machine).unwrap();
        let private = |name: &str| {
            OpenOptions::new().write(true).create_new(true).mode(0o600).open(leased.dir.join(name)).unwrap();
        };
        assert!(!leased.apple_macos().unwrap());
        // A stopped install leaves its temporary files, which are cleared, and nothing else is touched.
        private(&format!("mac-aux-{}", MachineId::new_v4()));
        private(&format!("mac-{}", MachineId::new_v4()));
        private("mac-notes");
        leased.apple_install_leftovers().unwrap();
        let mut left: Vec<_> =
            fs::read_dir(&leased.dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, [SPEC, IMAGE, "mac-notes"]);
        private(MAC_PLATFORM[0]);
        assert!(leased.apple_macos().unwrap_err().to_string().contains("incomplete"));
        private(MAC_PLATFORM[1]);
        symlink(leased.dir.join(MAC_PLATFORM[0]), leased.dir.join(MAC_PLATFORM[2])).unwrap();
        assert!(leased.apple_macos().is_err());
        fs::remove_file(leased.dir.join(MAC_PLATFORM[2])).unwrap();
        private(MAC_PLATFORM[2]);
        assert!(leased.apple_macos().unwrap());
    }
}
