//! Deleting a machine folder for good, whole. What BoxCraft keeps in a machine folder of each engine is
//! checked before anything goes, and the deletion itself can be finished by a retry after an interruption.
//!
//! A deletion first renames the folder to `<machine ID>.deleting`. Only a deletion makes a folder of that
//! name, so one that is left means a deletion began and stopped, and the next deletion of that ID finishes it.
use super::{Engine, Error, os};
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};

/// How deep the folders BoxCraft keeps in a machine folder go: `tpm`, `captures` and `snapshot-vars` hold files.
const DEPTH: usize = 4;
/// The most entries checked in one folder tree. A machine folder holds a few dozen.
const ENTRIES: usize = 20_000;

/// The name a machine folder takes when its deletion begins.
pub(super) fn doomed(dir: &Path) -> PathBuf {
    dir.with_extension("deleting")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    File,
    Folder,
    Socket,
    Pipe,
    Other,
}

fn kind(meta: &Metadata) -> Kind {
    if meta.is_file() && !os::is_socket(meta) {
        Kind::File
    } else if meta.is_dir() {
        Kind::Folder
    } else if os::is_socket(meta) {
        Kind::Socket
    } else if os::is_fifo(meta) {
        Kind::Pipe
    } else {
        Kind::Other
    }
}

/// A name BoxCraft gives with a UUID in it, such as `data-<disk ID>.qcow2`: exactly that, the UUID as BoxCraft writes it.
fn with_id(name: &str, prefix: &str, suffix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .and_then(|id| id.parse::<boxcraft_model::MachineId>().ok().filter(|parsed| parsed.to_string() == id))
        .is_some()
}

/// A staging file `craft_atomic::atomic_write` creates beside `snapshots.json`:
/// `.snapshots.json.<pid>-<n>.craft_tmp`, where `<pid>` and `<n>` are canonical decimal integers.
pub(super) fn is_snapshots_craft_tmp(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'));
    let Some(tail) = name.strip_prefix(".snapshots.json.").and_then(|rest| rest.strip_suffix(".craft_tmp")) else {
        return false;
    };
    let Some((pid, n)) = tail.split_once('-') else { return false };
    digits(pid) && digits(n) && pid.parse::<u32>().is_ok() && n.parse::<u64>().is_ok()
}

/// Whether BoxCraft puts an entry of this name and kind in a machine folder whose disk `engine` runs.
/// `efi` is a QEMU disk with UEFI firmware, whose variables live beside it.
pub(super) fn ours(engine: Engine, name: &str, kind: Kind, efi: bool) -> bool {
    use Kind::{File, Folder, Pipe, Socket};
    // What every engine's session and removal leave: its records and logs, and the definition `remove` saves.
    let shared = kind == File
        && matches!(
            name,
            "runtime.json"
                | "launch.json"
                | "install.log"
                | "install-port.log"
                | "startup.lock"
                | "console.lock"
                | "command.lock"
                | "agent.lock"
                | "boxcraft.log"
                | "boxcraft.log.1"
                | "snapshots.json"
                | "trashed.json"
                | "definition.json"
                | "definition.json.partial"
                | "sleep-paused"
        );
    shared
        || match engine {
            Engine::Qemu => match kind {
                File => {
                    matches!(
                        name,
                        "disk.qcow2"
                            | "spec.json"
                            | "clone.pending.json"
                            | "qemu.err"
                            | "serial.log"
                            | "serial.log.1"
                            | "snapshot-tx.json"
                            | "snapshot.lock"
                            | "restored-meta.json"
                            | "tx-system.qcow2"
                            | "tx-stage-system.qcow2"
                            | "tx-save-meta.json"
                            | "tx-save-meta.tmp"
                            | "tx-restored-meta.tmp"
                            | "tx-journal.tmp"
                            | "tx-copy.tmp"
                            | "tx-spec.json.tmp"
                            | "tx-encrypt.qcow2"
                            | "tx-alloc-data.qcow2"
                            | "disposable-system.qcow2"
                            | "disposable-data-0.qcow2"
                            | "disposable-data-1.qcow2"
                            | "disposable-data-2.qcow2"
                    ) || with_id(name, "data-", ".qcow2")
                        || with_id(name, "tx-data-", ".qcow2")
                        || with_id(name, "tx-stage-data-", ".qcow2")
                        || is_snapshots_craft_tmp(name)
                        || efi
                            && matches!(
                                name,
                                "vars.fd"
                                    | "disposable-vars.fd"
                                    | "vars.fd.restoring"
                                    | "restore.json"
                                    | "tx-vars.fd"
                                    | "tx-save-vars.fd"
                                    | "tx-vars-stage.fd"
                                    | "tx-vars-aside.fd"
                                    | "vars.fd.before-secure-boot"
                                    | "vars.fd.without-keys"
                                    | "vars.fd.with-keys"
                            )
                }
                Folder => {
                    matches!(name, "tpm" | "disposable-tpm" | "disposable-staging" | "captures" | "snapshot-meta")
                        || efi && name == "snapshot-vars"
                }
                Socket => {
                    matches!(name, "display" | "display2" | "monitor" | "commands" | "agent" | "tpm.sock" | "serial")
                }
                Pipe => name == "serial.fifo",
                _ => false,
            },
            // The raw image, its identity and EFI variables, a macOS guest's platform files and the temporary
            // files the helper (crates/host/native/main.swift) publishes them from, its background log and socket.
            Engine::Apple => match kind {
                File => {
                    matches!(
                        name,
                        "disk.raw"
                            | "apple-disk.json"
                            | "apple-efi"
                            | "helper.log"
                            | "mac-hardware-model"
                            | "mac-machine-id"
                            | "mac-aux"
                    ) || with_id(name, "mac-", "")
                        || with_id(name, "mac-aux-", "")
                        || with_id(name, "efi-", "")
                }
                Socket => name == "apple-console",
                _ => false,
            },
            // The VHDX, its identity, whole-copy snapshots and the copy an interrupted snapshot edit leaves.
            Engine::HyperV => {
                kind == File
                    && (matches!(name, "disk.vhdx" | "hyperv-disk.json" | "staging.tmp")
                        || name
                            .strip_prefix("snapshot-")
                            .and_then(|rest| rest.strip_suffix(".vhdx"))
                            .is_some_and(|snapshot| super::validate_name(snapshot).is_ok()))
            }
        }
}

/// Why a folder must stay: an entry that is not BoxCraft's, a link, a file of another account or shared with
/// another name, or a tree deeper or larger than a machine folder is. Reads names and metadata only.
pub(super) fn check(dir: &Path, engine: Engine, efi: bool) -> Result<(), Error> {
    check_with(dir, |name, kind| ours(engine, name, kind, efi))
}

/// The same check of a folder whose deletion began and stopped. Its identity file may be gone already, so
/// what any engine keeps is accepted.
pub(super) fn check_begun(dir: &Path) -> Result<(), Error> {
    check_with(dir, |name, kind| {
        [Engine::Qemu, Engine::Apple, Engine::HyperV].into_iter().any(|engine| ours(engine, name, kind, true))
    })
}

fn check_with(dir: &Path, ours: impl Fn(&str, Kind) -> bool) -> Result<(), Error> {
    let refuse = |what: String| Err(Error::Disk(format!("{what} Nothing was deleted.")));
    let mut seen = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let shown = name.to_string_lossy();
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            return refuse(format!("{shown} in the machine folder is a link. Move it out, then delete again."));
        }
        if !os::owned(&meta) {
            return refuse(format!("{shown} in the machine folder belongs to another account."));
        }
        let kind = kind(&meta);
        if !name.to_str().is_some_and(|name| ours(name, kind)) {
            return refuse(match shown.as_ref() {
                "qemu.pid" => "A QEMU may still run this disk: qemu.pid is in its folder. Shut the guest down, then \
                               delete again."
                    .to_owned(),
                "hyperv-background" => "A Hyper-V VM may still use this disk: hyperv-background is in its folder. \
                                        Open BoxCraft so that it removes the VM, then delete again."
                    .to_owned(),
                "suspend.state" | "suspend.json" => "The guest of this disk is suspended. Resume it and shut it \
                                                     down, or discard its saved state, then delete again."
                    .to_owned(),
                _ => format!(
                    "{shown} in the machine folder is not a file BoxCraft keeps there. Move it out, then delete again."
                ),
            });
        }
        if kind == Kind::File && !os::unlinked(&meta) {
            return refuse(format!("{shown} in the machine folder has another name elsewhere."));
        }
        if kind == Kind::Folder {
            inside(&entry.path(), 1, &mut seen).or_else(refuse)?;
        }
    }
    Ok(())
}

/// The inside of a folder BoxCraft keeps in a machine folder: no link, nothing of another account.
fn inside(dir: &Path, depth: usize, seen: &mut usize) -> Result<(), String> {
    if depth > DEPTH {
        return Err(format!("{} is nested deeper than BoxCraft nests a machine folder.", dir.display()));
    }
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}.", dir.display()))? {
        let path = entry.map_err(|e| format!("{}: {e}.", dir.display()))?.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}.", path.display()))?;
        *seen += 1;
        if *seen > ENTRIES {
            return Err(format!("The machine folder holds more than {ENTRIES} files."));
        }
        if meta.file_type().is_symlink() {
            return Err(format!("{} is a link. Move it out, then delete again.", path.display()));
        }
        if !os::owned(&meta) {
            return Err(format!("{} belongs to another account.", path.display()));
        }
        if meta.is_dir() {
            inside(&path, depth + 1, seen)?;
        }
    }
    Ok(())
}

fn allocated(meta: &Metadata) -> u64 {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::blocks(meta) * 512;
    #[cfg(not(unix))]
    meta.len()
}

/// Delete a folder that a deletion renamed, and everything in it, and return the host space its files took.
/// A link is deleted itself, never what it points at. The identity and definition files go last, so a folder
/// whose deletion stops is still listed under its name. An error says where it stopped and where the rest is.
pub(super) fn finish(folder: &Path) -> Result<u64, Error> {
    let mut freed = 0;
    empty(folder, folder, 0, &mut freed)?;
    fs::remove_dir(folder).map_err(|e| stopped(folder, folder, &e))?;
    if let Some(parent) = folder.parent() {
        let _ = os::sync_dir(parent);
    }
    Ok(freed)
}

fn stopped(folder: &Path, at: &Path, error: &std::io::Error) -> Error {
    Error::Disk(format!(
        "Deleting stopped at {}: {error}. What is left is in {}. Delete the disk again to finish.",
        at.display(),
        folder.display()
    ))
}

fn empty(folder: &Path, dir: &Path, depth: usize, freed: &mut u64) -> Result<(), Error> {
    if depth > DEPTH {
        return Err(Error::Disk(format!("{} is nested deeper than BoxCraft nests a machine folder.", dir.display())));
    }
    let mut last = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| stopped(folder, dir, &e))? {
        let path = entry.map_err(|e| stopped(folder, dir, &e))?.path();
        let record = depth == 0 && path.extension().is_some_and(|ending| ending == "json");
        if record {
            last.push(path);
        } else {
            remove(folder, &path, depth, freed)?;
        }
    }
    for path in last {
        remove(folder, &path, depth, freed)?;
    }
    Ok(())
}

fn remove(folder: &Path, path: &Path, depth: usize, freed: &mut u64) -> Result<(), Error> {
    let meta = fs::symlink_metadata(path).map_err(|e| stopped(folder, path, &e))?;
    let link = meta.file_type().is_symlink();
    if meta.is_dir() && !link {
        empty(folder, path, depth + 1, freed)?;
        return fs::remove_dir(path).map_err(|e| stopped(folder, path, &e));
    }
    let bytes = if meta.is_file() { allocated(&meta) } else { 0 };
    // Windows removes a link to a folder as a folder.
    let gone = fs::remove_file(path).or_else(|e| if link { fs::remove_dir(path) } else { Err(e) });
    gone.map_err(|e| stopped(folder, path, &e))?;
    *freed += bytes;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_engine_keeps_only_its_own_names_and_none_of_the_others() {
        let id = boxcraft_model::MachineId::new_v4();
        let mine = [
            (Engine::Qemu, "disk.qcow2", Kind::File),
            (Engine::Qemu, &*format!("data-{id}.qcow2"), Kind::File),
            (Engine::Qemu, &*format!("tx-data-{id}.qcow2"), Kind::File),
            (Engine::Qemu, &*format!("tx-stage-data-{id}.qcow2"), Kind::File),
            (Engine::Qemu, "snapshot-tx.json", Kind::File),
            (Engine::Qemu, "restored-meta.json", Kind::File),
            (Engine::Qemu, "tx-system.qcow2", Kind::File),
            (Engine::Qemu, "tx-stage-system.qcow2", Kind::File),
            (Engine::Qemu, "tx-save-meta.json", Kind::File),
            (Engine::Qemu, "tx-save-meta.tmp", Kind::File),
            (Engine::Qemu, "tx-restored-meta.tmp", Kind::File),
            (Engine::Qemu, "tx-journal.tmp", Kind::File),
            (Engine::Qemu, "tx-copy.tmp", Kind::File),
            (Engine::Qemu, "tx-spec.json.tmp", Kind::File),
            (Engine::Qemu, "tx-encrypt.qcow2", Kind::File),
            (Engine::Qemu, "tx-alloc-data.qcow2", Kind::File),
            (Engine::Qemu, ".snapshots.json.12345-0.craft_tmp", Kind::File),
            (Engine::Qemu, "snapshot-meta", Kind::Folder),
            (Engine::Qemu, "tpm", Kind::Folder),
            (Engine::Qemu, "monitor", Kind::Socket),
            (Engine::Apple, "disk.raw", Kind::File),
            (Engine::Apple, "helper.log", Kind::File),
            (Engine::Apple, &*format!("mac-aux-{id}"), Kind::File),
            (Engine::Apple, "apple-console", Kind::Socket),
            (Engine::HyperV, "disk.vhdx", Kind::File),
            (Engine::HyperV, "snapshot-Clean install.vhdx", Kind::File),
            (Engine::HyperV, "definition.json", Kind::File),
        ];
        for (engine, name, kind) in mine {
            assert!(ours(engine, name, kind, false), "{engine:?} {name}");
        }
        let foreign = [
            (Engine::Qemu, "notes.txt", Kind::File),
            (Engine::Qemu, "snapshot-unfinished", Kind::File),
            (Engine::Qemu, "snapshot-6bWjYF", Kind::File),
            (Engine::Qemu, "meta-abcdef", Kind::File),
            (Engine::Qemu, "tx-journal-abcdef", Kind::File),
            (Engine::Qemu, ".notes.12345-0.craft_tmp", Kind::File),
            (Engine::Qemu, ".snapshots.json.01-0.craft_tmp", Kind::File),
            (Engine::Qemu, ".snapshots.json.abc-0.craft_tmp", Kind::File),
            (Engine::Qemu, "disk.raw", Kind::File),
            (Engine::Qemu, "disk.qcow2", Kind::Folder),
            (Engine::Qemu, "monitor", Kind::File),
            (Engine::Qemu, "vars.fd", Kind::File),
            (Engine::Qemu, "tx-vars-stage.fd", Kind::File),
            (Engine::Qemu, "tx-vars-aside.fd", Kind::File),
            (Engine::Qemu, "qemu.pid", Kind::File),
            (Engine::Qemu, "helper.log", Kind::File),
            (Engine::Qemu, "data-1.qcow2", Kind::File),
            (Engine::Apple, "disk.qcow2", Kind::File),
            (Engine::Apple, "notes.txt", Kind::File),
            (Engine::Apple, "mac-notes", Kind::File),
            (Engine::Apple, "tpm", Kind::Folder),
            (Engine::HyperV, "snapshot-../x.vhdx", Kind::File),
            (Engine::HyperV, "hyperv-background", Kind::File),
            (Engine::HyperV, "disk.qcow2", Kind::File),
        ];
        for (engine, name, kind) in foreign {
            assert!(!ours(engine, name, kind, false), "{engine:?} {name}");
        }
        assert!(ours(Engine::Qemu, "vars.fd", Kind::File, true), "a UEFI disk keeps its variables");
        assert!(ours(Engine::Qemu, "tx-vars-stage.fd", Kind::File, true));
        assert!(ours(Engine::Qemu, "tx-vars-aside.fd", Kind::File, true));
    }

    #[test]
    fn apple_folder_deletion_check_accepts_helper_log_and_refuses_foreign_files() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["disk.raw", "apple-disk.json", "apple-efi", "helper.log"] {
            fs::write(dir.path().join(name), b"fixture").unwrap();
        }
        check(dir.path(), Engine::Apple, false).unwrap();

        fs::write(dir.path().join("notes.txt"), b"user note").unwrap();
        let err = check(dir.path(), Engine::Apple, false).unwrap_err().to_string();
        assert!(err.contains("notes.txt") && err.contains("Nothing was deleted"), "{err}");
    }
}
