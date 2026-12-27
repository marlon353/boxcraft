//! Durable multi-file transaction journal and metadata records for offline QCOW2 checkpoints.
//!
//! One named offline checkpoint covers `disk.qcow2`, every attached `data-<id>.qcow2` data disk,
//! UEFI `vars.fd` where applicable, and the machine's portable hardware and storage-topology record
//! under `snapshot-meta/<hex>.json`.
//!
//! Every image and metadata target is first prepared, verified and flushed under a fixed `tx-*`
//! staging name inside the leased machine folder, then listed in `snapshot-tx.json` (`SNAPSHOT_TX`)
//! and synced before any published file is touched. Renaming `tx-system.qcow2` over `disk.qcow2` is
//! the single atomic commit point:
//!
//! - While `tx-system.qcow2` still exists alongside `snapshot-tx.json`, no published disk has been
//!   replaced. Recovery reverts the pending tree state while the journal can still be replayed. It
//!   then removes `snapshot-tx.json` before cleaning `tx-*` so rollback cannot look like a commit.
//! - Once `tx-system.qcow2` is gone alongside `snapshot-tx.json`, the system disk was committed.
//!   Recovery idempotently renames any remaining `tx-*` files into place, deletes retired metadata
//!   and variable files, updates `snapshots.json`, records any pending restored hardware settings,
//!   syncs the directory and removes `snapshot-tx.json` last.
use super::os;
use super::platform::private_file;
use super::tree::{self, Change, Plan};
use super::{Error, SNAPSHOT_VARS};
use boxcraft_model::{DataDisk, Definition, Disk, MachineId, SecureBoot, SnapshotHardware};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub(super) const SNAPSHOT_META: &str = "snapshot-meta";
pub(super) const SNAPSHOT_TX: &str = "snapshot-tx.json";
pub(super) const RESTORED_META: &str = "restored-meta.json";
pub(super) const TX_SYSTEM: &str = "tx-system.qcow2";
pub(super) const TX_STAGE_SYSTEM: &str = "tx-stage-system.qcow2";
pub(super) const TX_VARS: &str = "tx-vars.fd";
pub(super) const TX_SAVE_VARS: &str = "tx-save-vars.fd";
pub(super) const TX_SAVE_META: &str = "tx-save-meta.json";
pub(super) const TX_SAVE_META_TMP: &str = "tx-save-meta.tmp";
pub(super) const TX_RESTORED_META_TMP: &str = "tx-restored-meta.tmp";
pub(super) const TX_JOURNAL_TMP: &str = "tx-journal.tmp";
pub(super) const TX_COPY_TMP: &str = "tx-copy.tmp";
pub(super) const TX_VARS_STAGE: &str = "tx-vars-stage.fd";
pub(super) const TX_VARS_ASIDE: &str = "tx-vars-aside.fd";
pub(super) const TX_SPEC: &str = "tx-spec.json.tmp";
pub(super) const TX_ENCRYPT: &str = "tx-encrypt.qcow2";
pub(super) const TX_ALLOC_DATA: &str = "tx-alloc-data.qcow2";

const MAX_META_BYTES: u64 = 64 * 1024;
const MAX_JOURNAL_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SnapshotMeta {
    pub version: u32,
    pub disk: Disk,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_disks: Vec<DataDisk>,
    #[serde(default, skip_serializing_if = "SecureBoot::is_off")]
    pub secure_boot: SecureBoot,
    pub hardware: SnapshotHardware,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RestoredMeta {
    pub snapshot: String,
    pub hardware: SnapshotHardware,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journal {
    pub version: u32,
    pub replacements: Vec<(String, String)>,
    pub deletions: Vec<String>,
    pub before_names: Vec<String>,
    pub after_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_create: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_restore: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tree_delete: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_rename: Option<(String, String)>,
    pub plan: Plan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored: Option<RestoredMeta>,
}

impl Journal {
    pub fn from_change(
        before_names: Vec<String>,
        after_names: Vec<String>,
        change: &Change<'_>,
        plan: Plan,
        replacements: Vec<(String, String)>,
        deletions: Vec<String>,
        restored: Option<RestoredMeta>,
    ) -> Self {
        Self {
            version: 1,
            replacements,
            deletions,
            before_names,
            after_names,
            tree_create: change.create.map(str::to_owned),
            tree_restore: change.restore.map(str::to_owned),
            tree_delete: change.delete.to_vec(),
            tree_rename: change.rename.map(|(from, to)| (from.to_owned(), to.to_owned())),
            plan,
            restored,
        }
    }

    fn change(&self) -> Change<'_> {
        Change {
            create: self.tree_create.as_deref(),
            create_description: None, // The description is already stored in `plan` for replay.
            restore: self.tree_restore.as_deref(),
            delete: &self.tree_delete,
            rename: self.tree_rename.as_ref().map(|(from, to)| (from.as_str(), to.as_str())),
        }
    }

    fn validate(&self) -> Result<(), Error> {
        if self.version != 1 {
            return Err(Error::Disk("Unsupported snapshot transaction journal version".into()));
        }
        if self.replacements.len() > 32 || self.deletions.len() > 512 {
            return Err(Error::Disk("Oversized snapshot transaction journal".into()));
        }
        for (staged, target) in &self.replacements {
            if !valid_staged(staged) || !valid_target(target) {
                return Err(Error::Disk("Invalid path in snapshot transaction journal".into()));
            }
        }
        for deletion in &self.deletions {
            if !valid_deletion(deletion) {
                return Err(Error::Disk("Invalid deletion entry in snapshot transaction journal".into()));
            }
        }
        Ok(())
    }
}

pub(super) fn hex_name(name: &str) -> String {
    name.bytes().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn tx_data_name(id: MachineId) -> String {
    format!("tx-data-{id}.qcow2")
}

pub(super) fn tx_stage_data_name(id: MachineId) -> String {
    format!("tx-stage-data-{id}.qcow2")
}

pub(super) fn data_rel_name(id: MachineId) -> String {
    format!("data-{id}.qcow2")
}

pub(super) fn saved_meta_rel(name: &str) -> String {
    format!("{SNAPSHOT_META}/{}.json", hex_name(name))
}

pub(super) fn saved_vars_rel(name: &str) -> String {
    format!("{SNAPSHOT_VARS}/{}.fd", hex_name(name))
}

pub(super) fn saved_meta_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(SNAPSHOT_META).join(format!("{}.json", hex_name(name)))
}

/// Non-symlink-following existence probe: returns `true` for any directory entry (including a
/// dangling or live symlink) so callers can inspect or reject it without following links.
pub(super) fn lstat_exists(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Verify that `dir/name` is a real private directory owned by the current user (never a symlink),
/// optionally creating it when absent.
pub(super) fn ensure_private_subdir(dir: &Path, name: &str, create: bool) -> Result<bool, Error> {
    let sub = dir.join(name);
    match fs::symlink_metadata(&sub) {
        Ok(md) if md.file_type().is_dir() && os::private(&md) => Ok(true),
        Ok(_) => Err(Error::Disk(format!("Expected a private directory owned by you at {}", sub.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if create {
                os::create_dir(&sub)?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        Err(e) => Err(e.into()),
    }
}

fn read_bounded(file: fs::File, limit: u64, oversized_msg: &'static str) -> Result<Vec<u8>, Error> {
    let len = file.metadata()?.len();
    if len > limit {
        return Err(Error::Disk(oversized_msg.into()));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(Error::Disk(oversized_msg.into()));
    }
    Ok(bytes)
}

fn is_uuid_file(name: &str, prefix: &str, suffix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(suffix))
        .and_then(|id| id.parse::<MachineId>().ok().filter(|parsed| parsed.to_string() == id))
        .is_some()
}

fn is_hex_filename(name: &str, ext: &str) -> bool {
    let Some(hex) = name.strip_suffix(ext) else {
        return false;
    };
    !hex.is_empty()
        && hex.len() <= 128
        && hex.len().is_multiple_of(2)
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_hex_subpath(rel: &str, folder: &str, ext: &str) -> bool {
    rel.strip_prefix(folder).and_then(|r| r.strip_prefix('/')).is_some_and(|rest| is_hex_filename(rest, ext))
}

fn valid_staged(rel: &str) -> bool {
    matches!(rel, TX_VARS | TX_SAVE_VARS | TX_SAVE_META) || is_uuid_file(rel, "tx-data-", ".qcow2")
}

fn valid_target(rel: &str) -> bool {
    rel == "vars.fd"
        || is_uuid_file(rel, "data-", ".qcow2")
        || is_hex_subpath(rel, SNAPSHOT_VARS, ".fd")
        || is_hex_subpath(rel, SNAPSHOT_META, ".json")
}

fn valid_deletion(rel: &str) -> bool {
    is_hex_subpath(rel, SNAPSHOT_VARS, ".fd") || is_hex_subpath(rel, SNAPSHOT_META, ".json")
}

fn is_staging_entry(name: &str) -> bool {
    matches!(
        name,
        TX_SYSTEM
            | TX_STAGE_SYSTEM
            | TX_VARS
            | TX_SAVE_VARS
            | TX_SAVE_META
            | TX_SAVE_META_TMP
            | TX_RESTORED_META_TMP
            | TX_JOURNAL_TMP
            | TX_COPY_TMP
            | TX_VARS_STAGE
            | TX_VARS_ASIDE
            | TX_SPEC
            | TX_ENCRYPT
            | TX_ALLOC_DATA
    ) || is_uuid_file(name, "tx-data-", ".qcow2")
        || is_uuid_file(name, "tx-stage-data-", ".qcow2")
}

fn clean_stray_staging(dir: &Path) -> Result<(), Error> {
    let mut removed = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if is_staging_entry(name) || super::folder::is_snapshots_craft_tmp(name) {
            let path = entry.path();
            drop(private_file(&path)?);
            fs::remove_file(&path)?;
            removed = true;
        }
    }
    if removed {
        os::sync_dir(dir)?;
    }
    Ok(())
}

pub(super) fn read_meta(dir: &Path, name: &str) -> Result<Option<SnapshotMeta>, Error> {
    if !ensure_private_subdir(dir, SNAPSHOT_META, false)? {
        return Ok(None);
    }
    let path = saved_meta_path(dir, name);
    let file = match private_file(&path) {
        Ok(file) => file,
        Err(Error::File(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let bytes = read_bounded(file, MAX_META_BYTES, "Oversized snapshot metadata")?;
    let meta: SnapshotMeta = serde_json::from_slice(&bytes)?;
    if meta.version != 1 {
        return Err(Error::Disk("Unsupported snapshot metadata version".into()));
    }
    Ok(Some(meta))
}

/// Remove any saved offline metadata record for `name` (for example, when a running guest replaces
/// or deletes a checkpoint via QMP).
pub(super) fn purge_snapshot_meta(dir: &Path, name: &str) -> Result<(), Error> {
    if !ensure_private_subdir(dir, SNAPSHOT_META, false)? {
        return Ok(());
    }
    let path = saved_meta_path(dir, name);
    if lstat_exists(&path)? {
        drop(private_file(&path)?);
        fs::remove_file(&path)?;
        let _ = os::sync_dir(&dir.join(SNAPSHOT_META));
    }
    Ok(())
}

/// Remove `snapshot-meta/<hex>.json` records whose snapshot name is no longer present on the system
/// disk (for example, after an interrupted running-guest QMP deletion).
pub(super) fn prune_orphan_meta(dir: &Path, live_snapshots: &[String]) -> Result<(), Error> {
    if !ensure_private_subdir(dir, SNAPSHOT_META, false)? {
        return Ok(());
    }
    let keep: BTreeSet<String> = live_snapshots.iter().map(|name| format!("{}.json", hex_name(name))).collect();
    let meta_dir = dir.join(SNAPSHOT_META);
    let mut removed = false;
    for entry in fs::read_dir(&meta_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if is_hex_filename(name, ".json") && !keep.contains(name) {
            let path = entry.path();
            drop(private_file(&path)?);
            fs::remove_file(&path)?;
            removed = true;
        }
    }
    if removed {
        let _ = os::sync_dir(&meta_dir);
    }
    Ok(())
}

pub(super) fn stage_meta_file(dir: &Path, meta: &SnapshotMeta) -> Result<(), Error> {
    let dst = dir.join(TX_SAVE_META);
    if lstat_exists(&dst)? {
        drop(private_file(&dst)?);
    }
    let (stage, mut file) = os::StagedFile::create(dir, TX_SAVE_META_TMP)?;
    file.write_all(&serde_json::to_vec_pretty(meta)?)?;
    file.sync_all()?;
    drop(file);
    stage.replace(&dst)?;
    Ok(())
}

fn write_restored_meta(dir: &Path, restored: &RestoredMeta) -> Result<(), Error> {
    let dst = dir.join(RESTORED_META);
    if lstat_exists(&dst)? {
        drop(private_file(&dst)?);
    }
    let (stage, mut file) = os::StagedFile::create(dir, TX_RESTORED_META_TMP)?;
    file.write_all(&serde_json::to_vec_pretty(restored)?)?;
    file.sync_all()?;
    drop(file);
    stage.replace(&dst)?;
    Ok(())
}

pub(super) fn read_restored_meta(dir: &Path) -> Result<Option<RestoredMeta>, Error> {
    let path = dir.join(RESTORED_META);
    let file = match private_file(&path) {
        Ok(file) => file,
        Err(Error::File(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let bytes = read_bounded(file, MAX_META_BYTES, "Oversized restored snapshot metadata")?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

/// Verify a pending `restored-meta.json` during `kept-disks --restore` before the machine is back
/// in the library. `restore_kept_disk` intentionally sets `network` to `Disconnected` for safety,
/// so that field may differ when `current.network == Network::Disconnected`.
pub(super) fn check_restored_hardware_for_restore(dir: &Path, current: &Definition) -> Result<(), Error> {
    let Some(restored) = read_restored_meta(dir)? else {
        return Ok(());
    };
    let mut actual = SnapshotHardware::from_definition(current);
    if current.network == boxcraft_model::Network::Disconnected {
        actual.network = restored.hardware.network;
    }
    if actual != restored.hardware {
        return Err(Error::Disk(format!(
            "A restore of snapshot “{0}” finished on disk before the machine's settings were updated. Restore “{0}” again to finish.",
            restored.snapshot
        )));
    }
    Ok(())
}

/// Remove `restored-meta.json` once `kept-disks --restore` has persisted the machine in the library.
pub(super) fn finish_restored_hardware_for_restore(
    library_path: &Path,
    dir: &Path,
    id: MachineId,
    current: &Definition,
) -> Result<(), Error> {
    if read_restored_meta(dir)?.is_none() {
        return Ok(());
    }
    check_restored_hardware_for_restore(dir, current)?;
    let persisted = crate::load(library_path)?;
    if !persisted.machines.iter().any(|m| m.id == id) {
        return Err(Error::Conflict);
    }
    let path = dir.join(RESTORED_META);
    drop(private_file(&path)?);
    fs::remove_file(&path)?;
    os::sync_dir(dir)?;
    Ok(())
}

/// Ensure no unapplied hardware settings remain from a restore whose disks already committed.
/// Only remove the marker once the current persisted inventory also holds the restored settings,
/// so a stale in-memory definition cannot clear a pending update before conflict checking runs.
pub(super) fn check_restored_hardware(
    library_path: &Path,
    dir: &Path,
    id: MachineId,
    current: &Definition,
) -> Result<(), Error> {
    let Some(restored) = read_restored_meta(dir)? else {
        return Ok(());
    };
    if SnapshotHardware::from_definition(current) != restored.hardware {
        return Err(Error::Disk(format!(
            "A restore of snapshot “{0}” finished on disk before the machine's settings were updated. Restore “{0}” again to finish.",
            restored.snapshot
        )));
    }
    let persisted = crate::load(library_path)?;
    let matches_disk = persisted
        .machines
        .iter()
        .find(|m| m.id == id)
        .is_some_and(|m| SnapshotHardware::from_definition(&m.config) == restored.hardware);
    if !matches_disk {
        return Err(Error::Conflict);
    }
    let path = dir.join(RESTORED_META);
    drop(private_file(&path)?);
    fs::remove_file(&path)?;
    os::sync_dir(dir)?;
    Ok(())
}

/// Recover an interrupted snapshot transaction in `dir`. Must run under the `spec.json` lock.
pub(super) fn recover(dir: &Path) -> Result<(), Error> {
    let tx_path = dir.join(SNAPSHOT_TX);
    let file = match private_file(&tx_path) {
        Ok(file) => file,
        Err(Error::File(e)) if e.kind() == std::io::ErrorKind::NotFound => return clean_stray_staging(dir),
        Err(e) => return Err(e),
    };
    let bytes = read_bounded(file, MAX_JOURNAL_BYTES, "Oversized snapshot transaction journal")?;
    let journal: Journal = serde_json::from_slice(&bytes)?;
    journal.validate()?;

    if lstat_exists(&dir.join(TX_SYSTEM))? {
        // Commit point (`tx-system.qcow2 -> disk.qcow2`) was not reached: roll back.
        // Clear the pending tree state while recovery can still replay the journal. Then remove the
        // journal before `tx-system.qcow2` so a second interruption cannot look like a commit.
        tree::failed(dir, &journal.before_names, &journal.change());
        fs::remove_file(&tx_path)?;
        os::sync_dir(dir)?;
        return clean_stray_staging(dir);
    }

    // Commit point was reached: make the system-disk rename durable before publishing any
    // follow-up targets, then roll forward all remaining prepared files and cleanup.
    os::sync_dir(dir)?;
    for subdir in [SNAPSHOT_VARS, SNAPSHOT_META] {
        let prefix = format!("{subdir}/");
        let needs_create = journal.replacements.iter().any(|(_, dst)| dst.starts_with(&prefix));
        let needs_check = needs_create || journal.deletions.iter().any(|del| del.starts_with(&prefix));
        if needs_check {
            ensure_private_subdir(dir, subdir, needs_create)?;
        }
    }
    for (staged, target) in &journal.replacements {
        let src = dir.join(staged);
        if lstat_exists(&src)? {
            drop(private_file(&src)?);
            let dst = dir.join(target);
            if lstat_exists(&dst)? {
                drop(private_file(&dst)?);
            }
            fs::rename(&src, &dst)?;
        }
    }
    for deletion in &journal.deletions {
        let del_path = dir.join(deletion);
        if lstat_exists(&del_path)? {
            drop(private_file(&del_path)?);
            fs::remove_file(&del_path)?;
        }
    }
    if let Some(restored) = &journal.restored {
        write_restored_meta(dir, restored)?;
    }
    tree::after(dir, &journal.after_names, &journal.change(), &journal.plan);
    for subdir in [SNAPSHOT_VARS, SNAPSHOT_META] {
        if ensure_private_subdir(dir, subdir, false)? {
            os::sync_dir(&dir.join(subdir))?;
        }
    }
    os::sync_dir(dir)?;
    fs::remove_file(&tx_path)?;
    os::sync_dir(dir)?;
    // Best-effort sweep of scratch files after the transaction is durably retired: a cleanup
    // failure here must never report a committed transaction as failed or trigger rollback.
    let _ = clean_stray_staging(dir);
    Ok(())
}

/// Write `snapshot-tx.json`, execute the single system-disk rename commit point, and roll forward
/// the remaining prepared targets through [`recover`].
pub(super) fn commit(dir: &Path, system_target: &Path, journal: &Journal) -> Result<(), Error> {
    journal.validate()?;
    let tx_system = dir.join(TX_SYSTEM);
    drop(private_file(&tx_system)?);
    drop(private_file(system_target)?);
    for (staged, target) in &journal.replacements {
        drop(private_file(&dir.join(staged))?);
        for subdir in [SNAPSHOT_VARS, SNAPSHOT_META] {
            let prefix = format!("{subdir}/");
            if target.starts_with(&prefix) {
                ensure_private_subdir(dir, subdir, false)?;
            }
        }
    }
    let tx_dst = dir.join(SNAPSHOT_TX);
    if lstat_exists(&tx_dst)? {
        drop(private_file(&tx_dst)?);
    }
    let (stage, mut file) = os::StagedFile::create(dir, TX_JOURNAL_TMP)?;
    file.write_all(&serde_json::to_vec_pretty(journal)?)?;
    file.sync_all()?;
    drop(file);
    stage.replace(&tx_dst)?;
    os::sync_dir(dir)?;

    if let Err(err) = fs::rename(&tx_system, system_target) {
        let _ = recover(dir);
        return Err(err.into());
    }
    recover(dir).map_err(|e| {
        Error::Disk(format!(
            "Snapshot committed to the system disk, and remaining files will finish recovering on the next open ({e})."
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_rolls_back_before_the_system_disk_commit_point_and_rolls_forward_after_it() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let write = |path: &Path, bytes: &[u8]| {
            if let Some(parent) = path.parent()
                && !parent.exists()
            {
                os::create_dir(parent).unwrap();
            }
            let _ = fs::remove_file(path);
            os::create_new(path).unwrap().write_all(bytes).unwrap();
        };

        let data_id = MachineId::new_v4();
        let system = dir.join("disk.qcow2");
        let data = dir.join(data_rel_name(data_id));
        let vars = dir.join("vars.fd");
        write(&system, b"sys-old");
        write(&data, b"data-old");
        write(&vars, b"vars-old");

        // Reject unsafe relative paths in a damaged journal before touching any file.
        let mut hostile = Journal::from_change(
            vec![],
            vec![],
            &Change::default(),
            Plan::default(),
            vec![(TX_VARS.into(), "../vars.fd".into())],
            vec![],
            None,
        );
        assert!(hostile.validate().is_err());
        hostile.replacements.clear();
        hostile.deletions.push("../spec.json".into());
        assert!(hostile.validate().is_err());

        // 1. Interrupted before `tx-system.qcow2 -> disk.qcow2`: rollback leaves every published
        //    file untouched and cleans up all staging files and the journal.
        let hw = SnapshotHardware::from_definition(&Definition { cpus: 2, memory_mib: 2048, ..Default::default() });
        let restored = RestoredMeta { snapshot: "Base".into(), hardware: hw };
        write(&dir.join(TX_SYSTEM), b"sys-new");
        write(&dir.join(tx_data_name(data_id)), b"data-new");
        write(&dir.join(TX_VARS), b"vars-new");
        let change = Change { restore: Some("Base"), ..Default::default() };
        let plan = tree::before(dir, &["Base".to_owned()], &change);
        let journal = Journal::from_change(
            vec!["Base".into()],
            vec!["Base".into()],
            &change,
            plan,
            vec![(tx_data_name(data_id), data_rel_name(data_id)), (TX_VARS.into(), "vars.fd".into())],
            vec![],
            Some(restored.clone()),
        );
        write(&dir.join(SNAPSHOT_TX), &serde_json::to_vec(&journal).unwrap());
        recover(dir).unwrap();
        assert_eq!(fs::read(&system).unwrap(), b"sys-old");
        assert_eq!(fs::read(&data).unwrap(), b"data-old");
        assert_eq!(fs::read(&vars).unwrap(), b"vars-old");
        assert!(!dir.join(SNAPSHOT_TX).exists() && !dir.join(TX_SYSTEM).exists() && !dir.join(RESTORED_META).exists());

        // 2. Interrupted right after `tx-system.qcow2 -> disk.qcow2` (the commit point): recovery
        //    rolls forward the data disk, UEFI variables, deletions and restored hardware marker.
        let old_meta_rel = saved_meta_rel("Pruned");
        write(&dir.join(&old_meta_rel), b"{}");
        write(&dir.join(TX_SYSTEM), b"sys-new");
        write(&dir.join(tx_data_name(data_id)), b"data-new");
        write(&dir.join(TX_VARS), b"vars-new");
        let pruned = ["Pruned".to_owned()];
        let commit_change = Change { restore: Some("Base"), delete: &pruned, ..Default::default() };
        let commit_plan = tree::before(dir, &["Base".to_owned(), "Pruned".to_owned()], &commit_change);
        let commit_journal = Journal::from_change(
            vec!["Base".into(), "Pruned".into()],
            vec!["Base".into()],
            &commit_change,
            commit_plan,
            vec![(tx_data_name(data_id), data_rel_name(data_id)), (TX_VARS.into(), "vars.fd".into())],
            vec![old_meta_rel.clone()],
            Some(restored),
        );
        write(&dir.join(SNAPSHOT_TX), &serde_json::to_vec(&commit_journal).unwrap());
        // Simulate completing the single commit rename, then crashing before any follow-up step.
        fs::rename(dir.join(TX_SYSTEM), &system).unwrap();
        recover(dir).unwrap();

        assert_eq!(fs::read(&system).unwrap(), b"sys-new");
        assert_eq!(fs::read(&data).unwrap(), b"data-new");
        assert_eq!(fs::read(&vars).unwrap(), b"vars-new");
        assert!(!dir.join(&old_meta_rel).exists());
        assert!(!dir.join(SNAPSHOT_TX).exists());
        assert!(dir.join(RESTORED_META).is_file());

        // A differing definition fails closed; a stale matching definition cannot clear the marker
        // while persisted inventory still differs; once persisted inventory matches, it clears.
        let lib_path = temp.path().join("library.json");
        let machine_id = MachineId::new_v4();
        let save_def = |def: Definition| {
            let previous = crate::load(&lib_path).unwrap();
            let machine = boxcraft_model::Machine {
                id: machine_id,
                config: def,
                disk: None,
                data_disks: vec![],
                forwards: vec![],
                shares: vec![],
                created: None,
            };
            crate::save(
                &lib_path,
                &previous,
                &boxcraft_model::Library { machines: vec![machine], ..Default::default() },
            )
            .unwrap();
        };
        let drifted = Definition { name: "Test".into(), cpus: 4, memory_mib: 4096, ..Default::default() };
        let matching = Definition { name: "Test".into(), cpus: 2, memory_mib: 2048, ..Default::default() };
        save_def(drifted.clone());
        assert!(
            check_restored_hardware(&lib_path, dir, machine_id, &drifted).unwrap_err().to_string().contains("Base")
        );
        assert!(matches!(check_restored_hardware(&lib_path, dir, machine_id, &matching), Err(Error::Conflict)));
        assert!(dir.join(RESTORED_META).is_file(), "stale caller must not clear pending marker");
        save_def(matching.clone());
        check_restored_hardware(&lib_path, dir, machine_id, &matching).unwrap();
        assert!(!dir.join(RESTORED_META).exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_metadata_or_variable_directories_and_orphan_records_are_handled_safely() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = temp.path();

        // A symlink in place of `snapshot-meta` is rejected before reading or writing inside it.
        std::os::unix::fs::symlink(outside.path(), dir.join(SNAPSHOT_META)).unwrap();
        assert!(read_meta(dir, "Clean").is_err());
        assert!(purge_snapshot_meta(dir, "Clean").is_err());
        assert!(prune_orphan_meta(dir, &[]).is_err());
        fs::remove_file(dir.join(SNAPSHOT_META)).unwrap();

        // Orphaned metadata from an external/live deletion is pruned while live checkpoints stay.
        os::create_dir(&dir.join(SNAPSHOT_META)).unwrap();
        os::create_new(&saved_meta_path(dir, "Keep")).unwrap().write_all(b"{}").unwrap();
        os::create_new(&saved_meta_path(dir, "Gone")).unwrap().write_all(b"{}").unwrap();
        prune_orphan_meta(dir, &["Keep".into()]).unwrap();
        assert!(saved_meta_path(dir, "Keep").is_file());
        assert!(!saved_meta_path(dir, "Gone").exists());
        purge_snapshot_meta(dir, "Keep").unwrap();
        assert!(!saved_meta_path(dir, "Keep").exists());
    }

    #[test]
    fn recover_sweeps_every_staged_file_and_craft_tmp_while_preserving_foreign_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let data_id = MachineId::new_v4();
        let write = |name: &str, bytes: &[u8]| {
            os::create_new(&dir.join(name)).unwrap().write_all(bytes).unwrap();
        };

        let leftovers = [
            TX_SYSTEM.to_owned(),
            TX_STAGE_SYSTEM.to_owned(),
            tx_data_name(data_id),
            tx_stage_data_name(data_id),
            TX_VARS.to_owned(),
            TX_SAVE_VARS.to_owned(),
            TX_SAVE_META.to_owned(),
            TX_SAVE_META_TMP.to_owned(),
            TX_RESTORED_META_TMP.to_owned(),
            TX_JOURNAL_TMP.to_owned(),
            TX_COPY_TMP.to_owned(),
            TX_VARS_STAGE.to_owned(),
            TX_VARS_ASIDE.to_owned(),
            TX_SPEC.to_owned(),
            TX_ENCRYPT.to_owned(),
            TX_ALLOC_DATA.to_owned(),
            ".snapshots.json.4242-0.craft_tmp".to_owned(),
        ];
        for name in &leftovers {
            write(name, b"partial");
        }
        write("snapshot-unfinished", b"foreign");
        write(".notes.12345-0.craft_tmp", b"other-temp");
        write("disk.qcow2", b"published");

        recover(dir).unwrap();
        for name in &leftovers {
            assert!(!dir.join(name).exists(), "{name} should have been swept");
        }
        assert_eq!(fs::read(dir.join("snapshot-unfinished")).unwrap(), b"foreign");
        assert_eq!(fs::read(dir.join(".notes.12345-0.craft_tmp")).unwrap(), b"other-temp");
        assert_eq!(fs::read(dir.join("disk.qcow2")).unwrap(), b"published");

        // Roll-forward also sweeps any scratch temp files left after the commit point.
        write(TX_RESTORED_META_TMP, b"partial");
        write(".snapshots.json.4242-1.craft_tmp", b"partial");
        let change = Change::default();
        let journal = Journal::from_change(vec![], vec![], &change, Plan::default(), vec![], vec![], None);
        write(SNAPSHOT_TX, &serde_json::to_vec(&journal).unwrap());
        recover(dir).unwrap();
        assert!(!dir.join(SNAPSHOT_TX).exists());
        assert!(!dir.join(TX_RESTORED_META_TMP).exists());
        assert!(!dir.join(".snapshots.json.4242-1.craft_tmp").exists());
        assert_eq!(fs::read(dir.join("snapshot-unfinished")).unwrap(), b"foreign");

        // A symlink at a known staging name is refused and never unlinked.
        #[cfg(unix)]
        {
            let target = temp.path().join("outside");
            fs::write(&target, b"keep").unwrap();
            let link = dir.join(TX_STAGE_SYSTEM);
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(recover(dir).is_err());
            assert_eq!(fs::read(&target).unwrap(), b"keep");
            fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    fn corrupted_or_truncated_journal_and_restored_meta_preserve_existing_disks() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            let _ = fs::remove_file(&path);
            os::create_new(&path).unwrap().write_all(bytes).unwrap();
        };

        write("disk.qcow2", b"published-system-disk");
        write("vars.fd", b"published-uefi-vars");

        // Truncated, malformed, wrong-version, and oversized journals must fail recovery without deleting disks.
        for bad_journal in [
            &b""[..],
            &b"{\"version\":1,\"replacements\":"[..],
            &b"{\"version\":99,\"replacements\":[],\"deletions\":[],\"before_names\":[],\"after_names\":[],\"plan\":{}}"[..],
            &vec![b' '; (MAX_JOURNAL_BYTES as usize) + 64][..],
        ] {
            write(SNAPSHOT_TX, bad_journal);
            assert!(recover(dir).is_err());
            assert_eq!(fs::read(dir.join("disk.qcow2")).unwrap(), b"published-system-disk");
            assert_eq!(fs::read(dir.join("vars.fd")).unwrap(), b"published-uefi-vars");
        }
        fs::remove_file(dir.join(SNAPSHOT_TX)).unwrap();

        // Malformed or oversized restored-meta.json fails cleanly and preserves disks.
        for bad_meta in [&b"{truncated"[..], &vec![b' '; (MAX_META_BYTES as usize) + 64][..]] {
            write(RESTORED_META, bad_meta);
            assert!(read_restored_meta(dir).is_err());
            assert_eq!(fs::read(dir.join("disk.qcow2")).unwrap(), b"published-system-disk");
            assert_eq!(fs::read(dir.join("vars.fd")).unwrap(), b"published-uefi-vars");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "tx_crash.rs"]
mod crash;
