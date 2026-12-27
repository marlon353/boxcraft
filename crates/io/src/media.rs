//! Optical media a user keeps attached, as host-local state beside the library.
//! The portable inventory never holds host media paths.
use super::{Error, Locked};
use boxcraft_model::MachineId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX: u64 = 1024 * 1024;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    version: u32,
    optical: BTreeMap<MachineId, PathBuf>,
    // Left out while empty, so a library without floppies stays readable by builds that predate them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    floppy: BTreeMap<MachineId, Floppy>,
}

/// The floppy image kept in a machine's drive A: on this computer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Floppy {
    pub image: PathBuf,
    /// The guest may write to the image file. Otherwise the disk is write-protected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub writable: bool,
}

use boxcraft_model::FLOPPY_BYTES;

fn sibling(library: &Path, suffix: &str) -> PathBuf {
    let mut name = library.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn read(library: &Path) -> Result<Saved, Error> {
    let path = sibling(library, ".media.json");
    let invalid =
        || Error::Disk(format!("Invalid saved media file {}. Delete it to forget saved discs.", path.display()));
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Saved { version: 1, ..Saved::default() }),
        Err(err) => return Err(err.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    let saved: Saved = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if bytes.len() as u64 > MAX || saved.version != 1 {
        return Err(invalid());
    }
    Ok(saved)
}

/// A host-local kernel reference, kept separately so older builds can still open saved optical media.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Kernels {
    paths: BTreeMap<MachineId, PathBuf>,
}

fn kernels(library: &Path) -> Result<Kernels, Error> {
    let path = sibling(library, ".kernels.json");
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Kernels::default()),
        Err(err) => return Err(err.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    let invalid = || Error::Disk(format!("Invalid saved kernel settings {}", path.display()));
    if bytes.len() as u64 > MAX {
        return Err(invalid());
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

pub fn kernel(library: &Path, id: MachineId) -> Result<Option<PathBuf>, Error> {
    Ok(kernels(library)?.paths.remove(&id))
}

/// Every host-local direct boot kernel saved on this computer, by machine.
pub fn all_kernels(library: &Path) -> Result<BTreeMap<MachineId, PathBuf>, Error> {
    Ok(kernels(library)?.paths)
}

pub fn check_kernel(path: &Path) -> Result<(), Error> {
    if !path.is_absolute()
        || path.to_str().is_none()
        || !path.metadata().is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    {
        return Err(Error::Disk(format!("{} is not an existing nonempty regular kernel file", path.display())));
    }
    Ok(())
}

/// Save or clear one machine's host-local direct boot kernel. Reads the current inventory under the
/// library lock before pruning removed machines so concurrent creates are never dropped.
pub fn set_kernel(library: &Path, id: MachineId, path: Option<&Path>) -> Result<(), Error> {
    let path = path.map(std::path::absolute).transpose()?;
    if let Some(path) = &path {
        check_kernel(path)?;
    }
    let lock = File::options().create(true).truncate(false).write(true).open(sibling(library, ".lock"))?;
    let _guard = Locked::wait(lock)?;
    let current = crate::load(library)?;
    let mut saved = kernels(library)?;
    saved.paths.retain(|machine, _| *machine == id || current.machines.iter().any(|m| m.id == *machine));
    match path {
        Some(path) => {
            saved.paths.insert(id, path);
        }
        None => {
            saved.paths.remove(&id);
        }
    }
    let bytes = serde_json::to_vec_pretty(&saved)?;
    if bytes.len() as u64 > MAX {
        return Err(Error::Disk(format!(
            "Saved kernel settings {} exceed the {MAX}-byte limit",
            sibling(library, ".kernels.json").display()
        )));
    }
    craft_atomic::atomic_write(&sibling(library, ".kernels.json"), &bytes)?;
    Ok(())
}

/// The disc saved for a machine on this computer, if any. The file is not opened.
pub fn optical(library: &Path, id: MachineId) -> Result<Option<PathBuf>, Error> {
    Ok(read(library)?.optical.remove(&id))
}

/// Every disc and floppy image saved on this computer, by machine.
#[derive(Default)]
pub struct SavedMedia {
    pub optical: BTreeMap<MachineId, PathBuf>,
    pub floppy: BTreeMap<MachineId, Floppy>,
}

/// What every machine has saved in its drives. The files are not opened.
pub fn saved(library: &Path) -> Result<SavedMedia, Error> {
    let saved = read(library)?;
    Ok(SavedMedia { optical: saved.optical, floppy: saved.floppy })
}

/// A saved disc must be an existing regular file named .iso. A link to one is accepted.
pub fn check_iso(path: &Path) -> Result<(), Error> {
    if !path.is_absolute()
        || path.to_str().is_none()
        || !path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("iso"))
        || !path.metadata().is_ok_and(|meta| meta.is_file())
    {
        return Err(Error::Disk(format!("{} is not an existing regular .iso file", path.display())));
    }
    Ok(())
}

/// Save or clear one machine's disc. Entries for machines `known` no longer reports are dropped.
pub fn set_optical(
    library: &Path,
    id: MachineId,
    iso: Option<&Path>,
    known: impl Fn(MachineId) -> bool,
) -> Result<(), Error> {
    let iso = iso.map(std::path::absolute).transpose()?;
    if let Some(iso) = &iso {
        check_iso(iso)?;
    }
    update(library, known, |saved| match iso {
        Some(iso) => drop(saved.optical.insert(id, iso)),
        None => drop(saved.optical.remove(&id)),
    })
}

/// The floppy image saved for a machine on this computer, if any. The file is not opened.
pub fn floppy(library: &Path, id: MachineId) -> Result<Option<Floppy>, Error> {
    Ok(read(library)?.floppy.remove(&id))
}

/// A floppy image must be an existing regular file of a standard floppy size. Only its size is read:
/// the image is never mounted, parsed or run. A link to one is accepted.
pub fn check_floppy(path: &Path) -> Result<(), Error> {
    let size = path.metadata().ok().filter(|meta| meta.is_file()).map(|meta| meta.len());
    if !path.is_absolute() || path.to_str().is_none() || !size.is_some_and(|size| FLOPPY_BYTES.contains(&size)) {
        return Err(Error::Disk(format!(
            "{} is not an existing raw floppy image of a standard size, from 160 KB to 2.88 MB",
            path.display()
        )));
    }
    Ok(())
}

/// Save or clear one machine's floppy image. Entries for machines `known` no longer reports are dropped.
pub fn set_floppy(
    library: &Path,
    id: MachineId,
    floppy: Option<(&Path, bool)>,
    known: impl Fn(MachineId) -> bool,
) -> Result<(), Error> {
    let floppy = match floppy {
        Some((image, writable)) => Some(Floppy { image: std::path::absolute(image)?, writable }),
        None => None,
    };
    if let Some(floppy) = &floppy {
        check_floppy(&floppy.image)?;
    }
    update(library, known, |saved| match floppy {
        Some(floppy) => drop(saved.floppy.insert(id, floppy)),
        None => drop(saved.floppy.remove(&id)),
    })
}

fn update(library: &Path, known: impl Fn(MachineId) -> bool, change: impl FnOnce(&mut Saved)) -> Result<(), Error> {
    // The inventory's lock file also serializes writers of this file.
    let lock = File::options().create(true).truncate(false).write(true).open(sibling(library, ".lock"))?;
    let _guard = Locked::wait(lock)?;
    let mut saved = read(library)?;
    saved.optical.retain(|machine, _| known(*machine));
    saved.floppy.retain(|machine, _| known(*machine));
    change(&mut saved);
    craft_atomic::atomic_write(&sibling(library, ".media.json"), &serde_json::to_vec_pretty(&saved)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_kernel_stays_host_local_and_rejects_bad_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library.json");
        let id = MachineId::new_v4();
        let other = MachineId::new_v4();
        let gone = MachineId::new_v4();
        let kernel_file = dir.path().join("vmlinuz");
        let empty = dir.path().join("empty");
        std::fs::write(&kernel_file, b"sample").unwrap();
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(kernel(&library, id).unwrap(), None);
        set_kernel(&library, id, Some(&kernel_file)).unwrap();
        assert!(!library.exists() && !sibling(&library, ".media.json").exists());
        assert!(set_kernel(&library, id, Some(&empty)).is_err());
        assert!(set_kernel(&library, id, Some(dir.path())).is_err());
        assert_eq!(kernel(&library, id).unwrap(), Some(kernel_file.clone()));
        assert_eq!(all_kernels(&library).unwrap().get(&id), Some(&kernel_file));
        // Pruning reads the current inventory under the lock: live siblings survive while deleted machines drop.
        let mut live = boxcraft_model::Library::default();
        for (mid, name) in [(id, "First"), (other, "Second")] {
            live.machines.push(boxcraft_model::Machine {
                id: mid,
                config: boxcraft_model::Definition { name: name.into(), ..Default::default() },
                created: Some(1),
                disk: None,
                data_disks: Vec::new(),
                forwards: Vec::new(),
                shares: Vec::new(),
            });
        }
        crate::save(&library, &boxcraft_model::Library::default(), &live).unwrap();
        set_kernel(&library, gone, Some(&kernel_file)).unwrap();
        set_kernel(&library, other, Some(&kernel_file)).unwrap();
        assert_eq!(kernel(&library, id).unwrap(), Some(kernel_file.clone()));
        assert_eq!(kernel(&library, other).unwrap(), Some(kernel_file.clone()));
        assert_eq!(kernel(&library, gone).unwrap(), None, "deleted machine entry is pruned");
        set_kernel(&library, id, None).unwrap();
        assert_eq!(kernel(&library, id).unwrap(), None);
        assert_eq!(kernel(&library, other).unwrap(), Some(kernel_file.clone()));
        assert_eq!(std::fs::read(kernel_file).unwrap(), b"sample");
    }

    #[test]
    fn a_saved_disc_survives_reopening_and_stays_out_of_the_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("lab.json");
        let (id, other, gone) = (MachineId::new_v4(), MachineId::new_v4(), MachineId::new_v4());
        let iso = dir.path().join("Installer.ISO");
        std::fs::write(&iso, b"disc").unwrap();
        assert_eq!(optical(&library, id).unwrap(), None);
        for bad in [dir.path().join("missing.iso"), dir.path().to_owned(), dir.path().join("lab.json")] {
            assert!(set_optical(&library, id, Some(&bad), |_| true).is_err(), "{}", bad.display());
        }
        assert!(!sibling(&library, ".media.json").exists());
        set_optical(&library, gone, Some(&iso), |_| true).unwrap();
        set_optical(&library, id, Some(&iso), |machine| machine != gone).unwrap();
        assert_eq!(optical(&library, id).unwrap(), Some(iso.clone()));
        assert_eq!(optical(&library, gone).unwrap(), None, "a removed machine's entry is dropped");
        assert_eq!(optical(&library, other).unwrap(), None);
        assert!(!library.exists(), "the inventory is never written");
        // The saved path is not trusted later: the caller checks it again before use.
        std::fs::remove_file(&iso).unwrap();
        assert!(check_iso(&optical(&library, id).unwrap().unwrap()).is_err());
        set_optical(&library, id, None, |_| true).unwrap();
        assert_eq!(optical(&library, id).unwrap(), None);
        std::fs::write(sibling(&library, ".media.json"), b"{\"version\":2,\"optical\":{}}").unwrap();
        assert!(optical(&library, id).is_err());
        assert!(set_optical(&library, id, None, |_| true).is_err());
    }

    #[test]
    fn a_saved_floppy_is_checked_by_size_alone_and_leaves_an_untouched_file_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("lab.json");
        let (id, gone) = (MachineId::new_v4(), MachineId::new_v4());
        let iso = dir.path().join("disc.iso");
        std::fs::write(&iso, b"disc").unwrap();
        set_optical(&library, id, Some(&iso), |_| true).unwrap();
        let before = std::fs::read(sibling(&library, ".media.json")).unwrap();
        assert!(!String::from_utf8_lossy(&before).contains("floppy"), "no floppy key until one is saved");
        let image = |name: &str, bytes: u64| {
            let path = dir.path().join(name);
            File::create(&path).unwrap().set_len(bytes).unwrap();
            path
        };
        for bad in
            [image("short.img", 1_474_559), image("empty.img", 0), image("big.img", 4_000_000), dir.path().into()]
        {
            assert!(set_floppy(&library, id, Some((&bad, false)), |_| true).is_err(), "{}", bad.display());
        }
        assert_eq!(std::fs::read(sibling(&library, ".media.json")).unwrap(), before);
        for (name, bytes) in [("a.img", 1_474_560), ("old.ima", 368_640), ("dmf.vfd", 1_720_320), ("ed", 2_949_120)] {
            let path = image(name, bytes);
            set_floppy(&library, id, Some((&path, name == "a.img")), |_| true).unwrap();
            assert_eq!(floppy(&library, id).unwrap(), Some(Floppy { image: path, writable: name == "a.img" }));
        }
        set_floppy(&library, gone, Some((&dir.path().join("a.img"), false)), |_| true).unwrap();
        set_floppy(&library, id, None, |machine| machine != gone).unwrap();
        assert_eq!((floppy(&library, id).unwrap(), floppy(&library, gone).unwrap()), (None, None));
        assert_eq!(optical(&library, id).unwrap(), Some(iso), "the saved disc is kept");
        assert_eq!(std::fs::read(sibling(&library, ".media.json")).unwrap(), before);
        // The saved path is not trusted later: the caller checks it again before use.
        set_floppy(&library, id, Some((&dir.path().join("a.img"), false)), |_| true).unwrap();
        std::fs::remove_file(dir.path().join("a.img")).unwrap();
        assert!(check_floppy(&floppy(&library, id).unwrap().unwrap().image).is_err());
    }
}
