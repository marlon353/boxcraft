//! `snapshots.json` beside the disk: which snapshot each snapshot was taken from, and which one the
//! current disk state descends from. The image only keeps a flat list, so this is BoxCraft's own record.
//!
//! The disk is the only authority on which snapshots exist. Every read reconciles the record with the
//! names found on disk: a snapshot without a record is shown with an unknown parent, and a record
//! without a snapshot is ignored, and removed by the next edit, its children moving to its parent. The record can therefore neither
//! hide a snapshot nor invent one, whatever was written last before a crash:
//!
//! - **Create** writes the record first. If the snapshot never appears, the next read drops the record
//!   and the current state falls back to where it was.
//! - **Delete** changes the disk first. The next read drops the record if the write after it was lost.
//! - **Rename** writes the record first and keeps the old name in it until the disk has the new one, so
//!   an unfinished rename is undone on the next read.
//! - **Restore** cannot be told from the names. It is marked as pending first, and while the mark
//!   stands the current state's parent is reported as unknown.
use boxcraft_model::MachineId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// A bounded screenshot of the guest immediately before a live checkpoint.
#[derive(Debug, PartialEq, Eq)]
pub struct SnapshotPreview {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl SnapshotPreview {
    pub const MAX_WIDTH: u32 = 320;
    pub const MAX_HEIGHT: u32 = 200;
}

pub(super) const FILE: &str = "snapshots.json";
/// Far more than 128 entries with 64-byte names need.
const MAX_BYTES: u64 = 256 * 1024;
const UNREADABLE: &str =
    "The record of how these snapshots relate could not be read, so parents are unknown until new snapshots are taken.";

/// What a snapshot, or the current disk state, was taken from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Origin {
    /// Made before this record existed, or outside BoxCraft.
    #[default]
    Unknown,
    /// The disk before any snapshot that still exists.
    Root,
    Snapshot(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    /// Seconds since 1970 UTC. A rename keeps it, although the image then records the time of the rename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    taken: Option<u64>,
    #[serde(default)]
    parent: Origin,
    /// The name this snapshot had before a rename that may not have reached the disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    renamed_from: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    description: String,
    /// Local sidecar identifier, not the snapshot name. Renames keep the same file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preview: Option<MachineId>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    version: u32,
    #[serde(default)]
    current: Origin,
    /// A restore that was started and not seen to finish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restoring: Option<String>,
    #[serde(default)]
    snapshots: BTreeMap<String, Entry>,
}

/// A snapshot as the disk reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OnDisk {
    pub name: String,
    /// When the image says it was saved, where it says so.
    pub taken: Option<u64>,
    pub memory: bool,
}

/// One snapshot in the tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SnapshotNode {
    pub name: String,
    /// The snapshot this one was taken from. None with `parent_known` means it was taken from a disk
    /// state no remaining snapshot holds.
    pub parent: Option<String>,
    /// False for a snapshot made by an older BoxCraft or by another tool.
    pub parent_known: bool,
    /// Seconds since 1970 UTC.
    pub taken: Option<u64>,
    /// It also holds the memory and devices of a running guest.
    pub memory: bool,
    pub automatic: bool,
    /// Optional text kept in the local snapshot record, not in the disk image.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(skip)]
    preview: Option<MachineId>,
    /// Nesting below a root, which has 0.
    pub depth: usize,
}

impl SnapshotNode {
    /// A preview may be absent, unreadable, or removed by a later edit. These do not affect the snapshot.
    pub fn preview(&self, dir: &Path) -> Option<SnapshotPreview> {
        #[cfg(qcow_store)]
        {
            super::snapshot_preview::read(dir, self.preview?).ok()
        }
        #[cfg(not(qcow_store))]
        {
            let _ = (dir, self.preview);
            None
        }
    }
}

/// Where the machine's present disk state comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CurrentState {
    pub parent: Option<String>,
    pub parent_known: bool,
}

/// The snapshots of one disk in display order, each below the one it was taken from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SnapshotTree {
    pub nodes: Vec<SnapshotNode>,
    pub current: CurrentState,
    /// Why some parents are unknown, when the record was unreadable or a restore was interrupted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A row of the tree as a list shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row<'a> {
    Snapshot(&'a SnapshotNode),
    /// The present disk state, `depth` deep below its parent.
    Current {
        depth: usize,
    },
}

impl SnapshotTree {
    /// Every snapshot, and the current state as the first row below the snapshot it descends from.
    /// With an unknown or no parent the current state is the last row at the top level.
    pub fn rows(&self) -> Vec<Row<'_>> {
        let mut rows = Vec::with_capacity(self.nodes.len() + 1);
        for node in &self.nodes {
            rows.push(Row::Snapshot(node));
            if self.current.parent.as_deref() == Some(node.name.as_str()) {
                rows.push(Row::Current { depth: node.depth + 1 });
            }
        }
        if rows.len() == self.nodes.len() {
            rows.push(Row::Current { depth: 0 });
        }
        rows
    }

    pub fn node(&self, name: &str) -> Option<&SnapshotNode> {
        self.nodes.iter().find(|node| node.name == name)
    }
}

/// One snapshot edit, as the record needs to know it. An automatic snapshot creates one and deletes others.
#[derive(Clone, Copy, Debug, Default)]
pub struct Change<'a> {
    pub create: Option<&'a str>,
    pub create_description: Option<&'a str>,
    pub restore: Option<&'a str>,
    pub delete: &'a [String],
    pub rename: Option<(&'a str, &'a str)>,
}

/// What `before` decided, so that `after` can write it again if a reader dropped it meanwhile.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created: Option<Entry>,
}

impl Record {
    fn origin(&self, name: &str) -> Origin {
        self.snapshots.get(name).map_or(Origin::Unknown, |entry| entry.parent.clone())
    }

    /// Forget `name`. What was taken from it now counts as taken from its parent.
    fn remove(&mut self, name: &str) {
        let parent = self.origin(name);
        self.snapshots.remove(name);
        self.repoint(name, &parent);
    }

    fn repoint(&mut self, from: &str, to: &Origin) {
        let old = Origin::Snapshot(from.to_owned());
        for entry in self.snapshots.values_mut().filter(|entry| entry.parent == old) {
            entry.parent = to.clone();
        }
        if self.current == old {
            self.current = to.clone();
        }
    }

    fn rename(&mut self, from: &str, to: &str, pending: bool) {
        let mut entry = self.snapshots.remove(from).unwrap_or_default();
        entry.renamed_from = pending.then(|| from.to_owned());
        self.snapshots.insert(to.to_owned(), entry);
        self.repoint(from, &Origin::Snapshot(to.to_owned()));
        if self.restoring.as_deref() == Some(from) {
            self.restoring = Some(to.to_owned());
        }
    }

    /// Make the record agree with the names on disk. Idempotent.
    fn reconcile(&mut self, disk: &BTreeSet<&str>) {
        self.version = 1;
        // A rename that never reached the disk goes back to the old name.
        let undo: Vec<(String, String)> = self
            .snapshots
            .iter()
            .filter(|(name, _)| !disk.contains(name.as_str()))
            .filter_map(|(name, entry)| Some((name.clone(), entry.renamed_from.clone()?)))
            .filter(|(_, old)| disk.contains(old.as_str()) && !self.snapshots.contains_key(old))
            .collect();
        for (name, old) in undo {
            self.rename(&name, &old, false);
        }
        let gone: Vec<String> = self.snapshots.keys().filter(|name| !disk.contains(name.as_str())).cloned().collect();
        for name in gone {
            self.remove(&name);
        }
        for entry in self.snapshots.values_mut() {
            entry.renamed_from = None;
        }
        // A parent that is not on disk and has no record of its own leads nowhere.
        let known = |origin: &Origin| !matches!(origin, Origin::Snapshot(name) if !disk.contains(name.as_str()));
        for entry in self.snapshots.values_mut().filter(|entry| !known(&entry.parent)) {
            entry.parent = Origin::Unknown;
        }
        // A damaged record could name a snapshot as its own ancestor. Cut each such loop once.
        let names: Vec<String> = self.snapshots.keys().cloned().collect();
        for name in names {
            let mut seen = BTreeSet::from([name.clone()]);
            let mut at = self.origin(&name);
            while let Origin::Snapshot(parent) = at {
                if !seen.insert(parent.clone()) {
                    if let Some(entry) = self.snapshots.get_mut(&name) {
                        entry.parent = Origin::Unknown;
                    }
                    break;
                }
                at = self.origin(&parent);
            }
        }
        if !known(&self.current) {
            self.current = Origin::Unknown;
        }
        if self.restoring.as_deref().is_some_and(|name| !disk.contains(name)) {
            self.restoring = None;
        }
        // With no snapshot left there is nothing the current state could descend from.
        if disk.is_empty() {
            self.current = Origin::Root;
            self.restoring = None;
        }
    }

    fn tree(&self, disk: &[OnDisk], note: Option<String>) -> SnapshotTree {
        let taken = |at: usize| self.snapshots.get(&disk[at].name).and_then(|entry| entry.taken).or(disk[at].taken);
        let parent = |at: usize| match self.origin(&disk[at].name) {
            Origin::Snapshot(name) => disk.iter().position(|d| d.name == name),
            _ => None,
        };
        // Oldest first, and in the disk's order where the time is the same or unknown.
        let mut order: Vec<usize> = (0..disk.len()).collect();
        order.sort_by_key(|&at| (taken(at), at));
        let mut nodes = Vec::with_capacity(disk.len());
        let mut stack: Vec<(usize, usize)> =
            order.iter().rev().filter(|&&at| parent(at).is_none()).map(|&at| (at, 0)).collect();
        while let Some((at, depth)) = stack.pop() {
            let origin = self.origin(&disk[at].name);
            nodes.push(SnapshotNode {
                name: disk[at].name.clone(),
                parent_known: origin != Origin::Unknown,
                parent: if let Origin::Snapshot(name) = origin { Some(name) } else { None },
                taken: taken(at),
                memory: disk[at].memory,
                automatic: super::is_automatic(&disk[at].name),
                description: self
                    .snapshots
                    .get(&disk[at].name)
                    .map_or_else(String::new, |entry| entry.description.clone()),
                preview: self.snapshots.get(&disk[at].name).and_then(|entry| entry.preview),
                depth,
            });
            stack.extend(
                order.iter().rev().filter(|&&child| parent(child) == Some(at)).map(|&child| (child, depth + 1)),
            );
        }
        let interrupted = self.restoring.as_ref().map(|name| {
            format!(
                "A restore of “{name}” was interrupted, so it is unknown which snapshot the current state comes from. Restore a snapshot again or take a new one to settle it."
            )
        });
        let current = match (&self.current, &interrupted) {
            (Origin::Snapshot(name), None) => CurrentState { parent: Some(name.clone()), parent_known: true },
            (Origin::Root, None) => CurrentState { parent: None, parent_known: true },
            _ => CurrentState::default(),
        };
        SnapshotTree { nodes, current, note: interrupted.or(note) }
    }
}

fn now() -> Option<u64> {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs())
}

/// The record, or an empty one with a note when the file is not a readable record.
fn load(dir: &Path) -> (Record, Option<String>) {
    let path = dir.join(FILE);
    let Ok(metadata) = std::fs::symlink_metadata(&path) else { return (Record::default(), None) };
    let record = (metadata.is_file() && metadata.len() <= MAX_BYTES)
        .then(|| std::fs::read(&path).ok())
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
        .filter(|record| record.version == 1 && record.snapshots.len() <= super::MAX_SNAPSHOTS);
    match record {
        Some(record) => (record, None),
        None => (Record::default(), Some(UNREADABLE.into())),
    }
}

/// Best effort: a record that cannot be written leaves snapshots with an unknown parent, nothing worse.
fn save(dir: &Path, record: &Record) {
    if let Ok(bytes) = serde_json::to_vec_pretty(record) {
        let _ = craft_atomic::atomic_write(&dir.join(FILE), &bytes);
    }
}

fn edit(dir: &Path, disk: &[String], change: impl FnOnce(&mut Record)) {
    let (mut record, unreadable) = load(dir);
    let before = record.clone();
    record.reconcile(&disk.iter().map(String::as_str).collect());
    change(&mut record);
    if record != before || unreadable.is_some() {
        save(dir, &record);
    }
}

/// A newly staged imported tree must be durable before its disk is published.
#[cfg(qcow_store)]
pub(super) fn imported<'a>(
    dir: &Path,
    nodes: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    current: &str,
) -> Result<(), super::Error> {
    use std::io::Write;
    let mut record = Record { version: 1, current: Origin::Snapshot(current.into()), ..Default::default() };
    for (name, parent) in nodes {
        if parent.is_some_and(|p| !record.snapshots.contains_key(p))
            || record
                .snapshots
                .insert(
                    name.into(),
                    Entry { parent: parent.map_or(Origin::Root, |p| Origin::Snapshot(p.into())), ..Default::default() },
                )
                .is_some()
        {
            return Err(super::Error::Appliance("Invalid imported snapshot tree"));
        }
    }
    if !record.snapshots.contains_key(current) {
        return Err(super::Error::Appliance("Invalid imported current snapshot"));
    }
    let mut file = super::os::create_new(&dir.join(FILE))?;
    file.write_all(&serde_json::to_vec_pretty(&record)?)?;
    file.sync_all()?;
    Ok(())
}

/// Copy a reconciled snapshot tree record from `source_dir` into a freshly staged clone folder.
/// Refuses an unreadable record so a full-history clone never drops parent relationships silently.
#[cfg(qcow_store)]
pub(super) fn copy_for_clone(source_dir: &Path, stage_dir: &Path, disk: &[String]) -> Result<(), super::Error> {
    use std::io::Write;
    if !source_dir.join(FILE).try_exists()? {
        return Ok(());
    }
    let (mut record, unreadable) = load(source_dir);
    if let Some(note) = unreadable {
        return Err(super::Error::Disk(note));
    }
    record.reconcile(&disk.iter().map(String::as_str).collect());
    record.version = 1;
    record.restoring = None;
    for entry in record.snapshots.values_mut() {
        entry.preview = None;
    }
    let mut file = super::os::create_new(&stage_dir.join(FILE))?;
    file.write_all(&serde_json::to_vec_pretty(&record)?)?;
    file.sync_all()?;
    Ok(())
}

/// Read the tree of the snapshots `disk` reports. Listing writes nothing, so read-only clients stay
/// read-only: records of snapshots that are gone are left out here and removed by the next edit.
pub fn list(dir: &Path, disk: &[OnDisk]) -> SnapshotTree {
    let (mut record, note) = load(dir);
    record.reconcile(&disk.iter().map(|d| d.name.as_str()).collect());
    // A note about parents means nothing without snapshots.
    record.tree(disk, note.filter(|_| !disk.is_empty()))
}

/// Set metadata on a known snapshot. Unlike lifecycle bookkeeping, report any write failure.
pub(super) fn describe(dir: &Path, disk: &[String], name: &str, text: &str) -> Result<(), super::Error> {
    if !disk.iter().any(|known| known == name) {
        return Err(super::Error::Disk(format!("No snapshot named {name:?}")));
    }
    let description = clean_description(text)?;
    let (mut record, unreadable) = load(dir);
    if let Some(note) = unreadable {
        return Err(super::Error::Disk(note));
    }
    record.reconcile(&disk.iter().map(String::as_str).collect());
    if description.is_empty() && !record.snapshots.contains_key(name) {
        return Ok(());
    }
    record.snapshots.entry(name.into()).or_default().description = description.into();
    save_description_record(dir, &record)
}

pub(super) fn clean_description(text: &str) -> Result<&str, super::Error> {
    let description = text.trim();
    if description.chars().count() > 256 || text.chars().any(char::is_control) {
        return Err(super::Error::Disk("Use up to 256 characters on one line for a snapshot description".into()));
    }
    Ok(description)
}

fn save_description_record(dir: &Path, record: &Record) -> Result<(), super::Error> {
    let bytes = serde_json::to_vec_pretty(record)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(super::Error::Disk("The snapshot record is too large to save another description".into()));
    }
    craft_atomic::atomic_write(&dir.join(FILE), &bytes)?;
    Ok(())
}

/// For a requested description, save the record before publishing the disk change. A write failure
/// must not silently drop the user's text. An unpublished snapshot remains invisible on reload.
#[cfg(any(qcow_store, target_os = "windows"))]
pub(super) fn prepare_offline(dir: &Path, disk: &[String], change: &Change) -> Result<Plan, super::Error> {
    let (Some(name), Some(description)) = (change.create, change.create_description) else {
        return Ok(before(dir, disk, change));
    };
    let (mut record, unreadable) = load(dir);
    if let Some(note) = unreadable {
        return Err(super::Error::Disk(note));
    }
    record.reconcile(&disk.iter().map(String::as_str).collect());
    let entry =
        Entry { taken: now(), parent: record.current.clone(), description: description.into(), ..Default::default() };
    record.snapshots.insert(name.into(), entry.clone());
    record.current = Origin::Snapshot(name.into());
    record.restoring = None;
    save_description_record(dir, &record)?;
    Ok(Plan { created: Some(entry) })
}

/// Call just before the disk changes, with the names on disk now.
pub fn before(dir: &Path, disk: &[String], change: &Change) -> Plan {
    before_with_preview(dir, disk, change, None)
}

/// Stage a preview only for a live create. A capture or thumbnail write failure leaves the checkpoint usable.
/// The record is reconciled against the disk before any reader can show a staged preview.
pub fn before_with_preview(dir: &Path, disk: &[String], change: &Change, picture: Option<&SnapshotPreview>) -> Plan {
    #[cfg(qcow_store)]
    let preview = change.create.and(picture).and_then(|picture| super::snapshot_preview::write(dir, picture).ok());
    #[cfg(not(qcow_store))]
    let preview = {
        let _ = picture;
        None
    };
    let mut plan = Plan::default();
    edit(dir, disk, |record| {
        if let Some(name) = change.create {
            let mut entry = Entry { taken: now(), parent: record.current.clone(), preview, ..Default::default() };
            if change.delete.is_empty() {
                record.snapshots.insert(name.to_owned(), entry.clone());
                record.current = Origin::Snapshot(name.to_owned());
                record.restoring = None;
            } else {
                // A create-and-prune is replayed from the journal. Do not write a transient extra
                // entry to the tree: at the cap, the next load would reject the entire record.
                while let Origin::Snapshot(parent) = &entry.parent {
                    if !change.delete.iter().any(|name| name == parent) {
                        break;
                    }
                    entry.parent = record.origin(parent);
                }
            }
            plan.created = Some(entry);
        }
        if let Some((from, to)) = change.rename {
            record.rename(from, to, true);
        }
        if let Some(name) = change.restore {
            record.restoring = Some(name.to_owned());
        }
    });
    plan
}

/// Call once the disk has changed, with the names on disk then.
pub fn after(dir: &Path, disk: &[String], change: &Change, plan: &Plan) {
    edit(dir, disk, |record| {
        if let (Some(name), Some(entry)) = (change.create, &plan.created) {
            record.snapshots.entry(name.to_owned()).or_insert_with(|| entry.clone());
            record.current = Origin::Snapshot(name.to_owned());
        }
        if let Some(name) = change.restore {
            record.current = Origin::Snapshot(name.to_owned());
            record.restoring = None;
        }
        // Deleted names are no longer on disk, so reconciling has already moved their children up.
    });
    prune_previews(dir);
}

/// Call when the edit failed with the disk unchanged, with the names on disk.
pub fn failed(dir: &Path, disk: &[String], change: &Change) {
    edit(dir, disk, |record| {
        if change.restore.is_some() {
            record.restoring = None;
        }
    });
    prune_previews(dir);
}

fn prune_previews(dir: &Path) {
    #[cfg(qcow_store)]
    {
        let (record, note) = load(dir);
        if note.is_none() && record.version == 1 {
            // Use only the durable record, not a speculative edit that may have failed to save.
            let keep = record.snapshots.values().filter_map(|entry| entry.preview).collect();
            super::snapshot_preview::prune(dir, &keep);
        }
    }
    #[cfg(not(qcow_store))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::{btree_map, vec};
    use proptest::option;
    use proptest::prelude::{Just, Strategy, any, prop_assert, prop_assert_eq, prop_oneof, proptest};
    use proptest::sample::{select, subsequence};

    #[cfg(any(qcow_store, target_os = "windows"))]
    #[test]
    fn a_described_create_refuses_to_replace_an_unreadable_snapshot_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(&path, b"unreadable snapshot record").unwrap();
        let create = Change { create: Some("New"), create_description: Some("Keep this note"), ..Default::default() };
        assert!(prepare_offline(dir.path(), &[], &create).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"unreadable snapshot record");
    }

    #[cfg(qcow_store)]
    #[test]
    fn preview_follows_rename_is_not_cloned_and_is_removed_with_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let copy = tempfile::tempdir().unwrap();
        let picture = SnapshotPreview { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 0, 255, 255] };
        let create = Change { create: Some("Before"), ..Default::default() };
        let plan = before_with_preview(dir.path(), &[], &create, Some(&picture));
        assert!(list(dir.path(), &[]).nodes.is_empty());
        after(dir.path(), &["Before".into()], &create, &plan);
        let visible = |name: &str| [OnDisk { name: name.into(), memory: true, taken: None }];
        let tree = list(dir.path(), &visible("Before"));
        let node = tree.node("Before").unwrap();
        assert_eq!(node.preview(dir.path()), Some(picture));
        assert_eq!(serde_json::to_value(node).unwrap().get("preview"), None);
        let folder = dir.path().join(super::super::tx::SNAPSHOT_META);
        let path = std::fs::read_dir(&folder).unwrap().next().unwrap().unwrap().path();
        let rename = Change { rename: Some(("Before", "Renamed")), ..Default::default() };
        let plan = before(dir.path(), &["Before".into()], &rename);
        assert!(list(dir.path(), &visible("Before")).node("Before").unwrap().preview(dir.path()).is_some());
        after(dir.path(), &["Renamed".into()], &rename, &plan);
        let renamed = list(dir.path(), &visible("Renamed"));
        assert!(renamed.node("Renamed").unwrap().preview(dir.path()).is_some());
        copy_for_clone(dir.path(), copy.path(), &["Renamed".into()]).unwrap();
        let copied = list(copy.path(), &visible("Renamed"));
        assert!(copied.node("Renamed").unwrap().preview.is_none());
        assert!(!copy.path().join(super::super::tx::SNAPSHOT_META).exists());
        std::fs::write(folder.join("other.png"), b"not ours").unwrap();
        let gone = ["Renamed".into()];
        let delete = Change { delete: &gone, ..Default::default() };
        let plan = before(dir.path(), &gone, &delete);
        after(dir.path(), &[], &delete, &plan);
        assert!(!path.exists());
        assert_eq!(std::fs::read(folder.join("other.png")).unwrap(), b"not ours");
    }

    #[cfg(qcow_store)]
    #[test]
    fn a_failed_create_leaves_no_preview_and_an_offline_create_does_not_make_one() {
        let dir = tempfile::tempdir().unwrap();
        let picture = SnapshotPreview { width: 1, height: 1, rgba: vec![255; 4] };
        let create = Change { create: Some("Base"), ..Default::default() };
        before_with_preview(dir.path(), &[], &create, Some(&picture));
        failed(dir.path(), &[], &create);
        let folder = dir.path().join(super::super::tx::SNAPSHOT_META);
        assert!(std::fs::read_dir(folder).unwrap().next().is_none());
        let plan = before(dir.path(), &[], &create);
        after(dir.path(), &["Base".into()], &create, &plan);
        let disk = [OnDisk { name: "Base".into(), ..Default::default() }];
        assert!(list(dir.path(), &disk).node("Base").unwrap().preview(dir.path()).is_none());
    }

    #[test]
    fn description_is_metadata_and_follows_a_snapshot_through_rename() {
        let dir = tempfile::tempdir().unwrap();
        let before = ["Before".to_owned()];
        let after = ["Later".to_owned()];
        let current = |name: &str| OnDisk { name: name.to_owned(), ..Default::default() };
        assert!(describe(dir.path(), &before, "Missing", "no").is_err());
        describe(dir.path(), &before, "Before", "Before updates").unwrap();
        let node = list(dir.path(), &[current("Before")]);
        assert_eq!(node.nodes[0].description, "Before updates");
        assert!(!node.nodes[0].parent_known);
        let rename = Change { rename: Some(("Before", "Later")), ..Default::default() };
        let plan = super::before(dir.path(), &before, &rename);
        super::after(dir.path(), &after, &rename, &plan);
        assert_eq!(list(dir.path(), &[current("Later")]).nodes[0].description, "Before updates");
        assert!(describe(dir.path(), &after, "Later", "not\none line").is_err());
        describe(dir.path(), &after, "Later", "").unwrap();
        assert!(list(dir.path(), &[current("Later")]).nodes[0].description.is_empty());
        let unreadable = b"not a snapshot record";
        std::fs::write(dir.path().join(FILE), unreadable).unwrap();
        assert!(describe(dir.path(), &after, "Later", "leave the old record alone").is_err());
        assert_eq!(std::fs::read(dir.path().join(FILE)).unwrap(), unreadable);
    }

    #[cfg(qcow_store)]
    #[test]
    fn copy_for_clone_preserves_reconciled_tree_and_refuses_corrupt_record() {
        let mut src = Fixture::new();
        src.create("Root");
        src.create("BranchA");
        src.restore("Root");
        src.create("BranchB");
        describe(src.path(), &src.disk, "BranchA", "Experiment A").unwrap();

        // Copy valid branched tree with description intact.
        let dst = tempfile::tempdir().unwrap();
        copy_for_clone(src.path(), dst.path(), &src.disk).unwrap();
        let on_disk: Vec<OnDisk> =
            src.disk.iter().map(|name| OnDisk { name: name.clone(), ..Default::default() }).collect();
        let cloned = list(dst.path(), &on_disk);
        assert_eq!(cloned.current.parent.as_deref(), Some("BranchB"));
        assert!(cloned.current.parent_known);
        assert_eq!(cloned.node("BranchA").unwrap().parent.as_deref(), Some("Root"));
        assert_eq!(cloned.node("BranchA").unwrap().description, "Experiment A");
        assert_eq!(cloned.node("BranchB").unwrap().parent.as_deref(), Some("Root"));

        // Corrupt source record fails closed rather than silently dropping parent history.
        let corrupt = tempfile::tempdir().unwrap();
        std::fs::write(corrupt.path().join(FILE), b"not json").unwrap();
        let dst2 = tempfile::tempdir().unwrap();
        assert!(copy_for_clone(corrupt.path(), dst2.path(), &src.disk).is_err());
        assert!(!dst2.path().join(FILE).exists());
    }

    struct Fixture {
        dir: tempfile::TempDir,
        disk: Vec<String>,
    }

    impl Fixture {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap(), disk: Vec::new() }
        }
        fn path(&self) -> &Path {
            self.dir.path()
        }
        fn create(&mut self, name: &str) {
            let change = Change { create: Some(name), ..Default::default() };
            let plan = before(self.path(), &self.disk, &change);
            self.disk.push(name.into());
            after(self.path(), &self.disk, &change, &plan);
        }
        fn restore(&mut self, name: &str) {
            let change = Change { restore: Some(name), ..Default::default() };
            let plan = before(self.path(), &self.disk, &change);
            after(self.path(), &self.disk, &change, &plan);
        }
        fn delete(&mut self, name: &str) {
            let gone = [name.to_owned()];
            let change = Change { delete: &gone, ..Default::default() };
            let plan = before(self.path(), &self.disk, &change);
            self.disk.retain(|n| n != name);
            after(self.path(), &self.disk, &change, &plan);
        }
        fn rename(&mut self, from: &str, to: &str) {
            let change = Change { rename: Some((from, to)), ..Default::default() };
            let plan = before(self.path(), &self.disk, &change);
            self.disk.iter_mut().filter(|n| *n == from).for_each(|n| *n = to.into());
            after(self.path(), &self.disk, &change, &plan);
        }
        fn tree(&self) -> SnapshotTree {
            let disk: Vec<OnDisk> =
                self.disk.iter().map(|name| OnDisk { name: name.clone(), ..Default::default() }).collect();
            list(self.path(), &disk)
        }
        /// "name<parent" per node in display order, then the current state's parent. "?" is unknown, "-" none.
        fn shape(&self) -> String {
            let tree = self.tree();
            let show = |parent: &Option<String>, known: bool| match parent {
                Some(name) => name.clone(),
                None if known => "-".into(),
                None => "?".into(),
            };
            let mut parts: Vec<String> =
                tree.nodes.iter().map(|n| format!("{}<{}", n.name, show(&n.parent, n.parent_known))).collect();
            parts.push(format!("current<{}", show(&tree.current.parent, tree.current.parent_known)));
            parts.join(" ")
        }
    }

    #[test]
    fn branches_follow_restores_and_survive_deleting_and_renaming_an_ancestor() {
        let mut f = Fixture::new();
        assert_eq!(f.shape(), "current<-");
        f.create("A");
        f.create("B");
        assert_eq!(f.shape(), "A<- B<A current<B");
        f.restore("A");
        f.create("C");
        assert_eq!(f.shape(), "A<- B<A C<A current<C");
        let tree = f.tree();
        assert_eq!(tree.nodes.iter().map(|n| n.depth).collect::<Vec<_>>(), [0, 1, 1]);
        // The current state sits right below the snapshot it descends from.
        assert_eq!(tree.rows()[3], Row::Current { depth: 2 });
        f.rename("A", "Base");
        assert_eq!(f.shape(), "Base<- B<Base C<Base current<C");
        f.delete("Base");
        assert_eq!(f.shape(), "B<- C<- current<C");
        // Deleting the snapshot under the current state moves the current state up, here to no snapshot.
        f.delete("C");
        assert_eq!(f.shape(), "B<- current<-");
        f.delete("B");
        assert_eq!(f.shape(), "current<-");
    }

    #[test]
    fn a_snapshot_keeps_its_time_across_a_rename_and_falls_back_to_the_disk_time() {
        let mut f = Fixture::new();
        f.create("A");
        let taken = f.tree().nodes[0].taken.unwrap();
        f.rename("A", "B");
        assert_eq!(f.tree().nodes[0].taken, Some(taken));
        let disk = [
            OnDisk { name: "B".into(), taken: Some(1), memory: false },
            OnDisk { name: "Old".into(), taken: Some(7), memory: true },
            OnDisk { name: "Auto 2026-12-20 08.31.55".into(), taken: Some(3), memory: false },
        ];
        let tree = list(f.path(), &disk);
        let old = tree.node("Old").unwrap();
        assert_eq!((old.taken, old.memory, old.parent_known, old.automatic), (Some(7), true, false, false));
        assert!(tree.node("Auto 2026-12-20 08.31.55").unwrap().automatic);
        assert_eq!(tree.node("B").unwrap().taken, Some(taken));
    }

    #[test]
    fn snapshots_made_elsewhere_are_roots_with_an_unknown_parent() {
        let mut f = Fixture::new();
        // An older build left snapshots and no record: nothing is known, not even for the current state.
        f.disk = vec!["Old".into(), "Older".into()];
        assert_eq!(f.shape(), "Old<? Older<? current<?");
        // A new snapshot settles the current state but cannot know its own parent.
        f.create("New");
        assert_eq!(f.shape(), "Old<? Older<? New<? current<New");
        f.create("Next");
        // One made by hand later is listed too.
        f.disk.push("Manual".into());
        assert_eq!(f.shape(), "Old<? Older<? Manual<? New<? Next<New current<Next");
        // Deleting a snapshot of unknown origin leaves its children with an unknown parent.
        f.delete("New");
        assert_eq!(f.shape(), "Old<? Older<? Manual<? Next<? current<Next");
    }

    #[test]
    fn a_crash_at_any_point_neither_loses_nor_invents_a_snapshot() {
        let mut f = Fixture::new();
        f.create("A");
        f.create("B");

        // Create: the record was written, the snapshot never reached the disk.
        before(f.path(), &f.disk, &Change { create: Some("Lost"), ..Default::default() });
        assert_eq!(f.shape(), "A<- B<A current<B");
        // Create: the disk has it, the second write was lost. The first already said everything.
        before(f.path(), &f.disk, &Change { create: Some("C"), ..Default::default() });
        f.disk.push("C".into());
        assert_eq!(f.shape(), "A<- B<A C<B current<C");

        // Delete: the disk lost it, the record was never updated.
        f.disk.retain(|n| n != "B");
        assert_eq!(f.shape(), "A<- C<A current<C");

        // Rename: the record has the new name, the disk still the old one.
        before(f.path(), &f.disk, &Change { rename: Some(("A", "Base")), ..Default::default() });
        assert_eq!(f.shape(), "A<- C<A current<C");
        // Rename: the disk has the new name, the second write was lost.
        before(f.path(), &f.disk, &Change { rename: Some(("A", "Base")), ..Default::default() });
        f.disk[0] = "Base".into();
        assert_eq!(f.shape(), "Base<- C<Base current<C");

        // Restore: the names cannot tell whether it happened, so the current state's parent is unknown.
        before(f.path(), &f.disk, &Change { restore: Some("Base"), ..Default::default() });
        assert_eq!(f.shape(), "Base<- C<Base current<?");
        assert!(f.tree().note.unwrap().contains("interrupted"));
        // A restore that failed with the disk untouched clears the doubt, and so does the next one that finishes.
        failed(f.path(), &f.disk, &Change { restore: Some("Base"), ..Default::default() });
        assert_eq!(f.shape(), "Base<- C<Base current<C");
        before(f.path(), &f.disk, &Change { restore: Some("Base"), ..Default::default() });
        f.restore("Base");
        assert_eq!((f.shape().as_str(), f.tree().note), ("Base<- C<Base current<Base", None));
    }

    #[test]
    fn another_edit_that_drops_an_unfinished_create_does_not_lose_its_parent() {
        let mut f = Fixture::new();
        f.create("A");
        f.create("Spare");
        f.restore("A");
        let change = Change { create: Some("B"), ..Default::default() };
        let plan = before(f.path(), &f.disk, &change);
        // Another program deletes a snapshot while a running guest is still saving this one.
        f.delete("Spare");
        assert_eq!(f.shape(), "A<- current<A");
        f.disk.push("B".into());
        after(f.path(), &f.disk, &change, &plan);
        assert_eq!(f.shape(), "A<- B<A current<B");
    }

    #[test]
    fn an_automatic_snapshot_that_prunes_its_own_parent_moves_up() {
        let mut f = Fixture::new();
        f.create("Auto 2026-12-20 08.31.55");
        let pruned = ["Auto 2026-12-20 08.31.55".to_owned()];
        let change = Change { create: Some("Auto 2026-12-21 08.31.55"), delete: &pruned, ..Default::default() };
        let before_shape = f.shape();
        before(f.path(), &f.disk, &change);
        assert_eq!(f.shape(), before_shape);
        failed(f.path(), &f.disk, &change);
        assert_eq!(f.shape(), before_shape);

        let plan = before(f.path(), &f.disk, &change);
        f.disk = vec!["Auto 2026-12-21 08.31.55".into()];
        after(f.path(), &f.disk, &change, &plan);
        let after_shape = "Auto 2026-12-21 08.31.55<- current<Auto 2026-12-21 08.31.55";
        assert_eq!(f.shape(), after_shape);
        after(f.path(), &f.disk, &change, &plan);
        assert_eq!(f.shape(), after_shape);
    }

    #[test]
    fn a_malformed_record_is_treated_as_absent_with_a_note_and_replaced_by_the_next_edit() {
        let mut f = Fixture::new();
        f.create("A");
        f.create("B");
        let file = f.path().join(FILE);
        for junk in [&b"{ not json"[..], br#"{"version":2,"snapshots":{}}"#, br#"["A"]"#, b""] {
            std::fs::write(&file, junk).unwrap();
            let tree = f.tree();
            assert_eq!(f.shape(), "A<? B<? current<?", "{junk:?}");
            assert!(tree.note.unwrap().contains("could not be read"));
            // Listing leaves the unreadable file for inspection.
            assert_eq!(std::fs::read(&file).unwrap(), junk);
        }
        f.create("C");
        assert_eq!((f.shape().as_str(), f.tree().note), ("A<? B<? C<? current<C", None));
        // Without snapshots there is nothing to be unsure about.
        std::fs::write(&file, b"junk").unwrap();
        assert_eq!(
            list(f.path(), &[]),
            SnapshotTree { current: CurrentState { parent: None, parent_known: true }, ..Default::default() }
        );
    }

    const NAMES: [&str; 6] = ["A", "B", "C", "D", "E", "F"];

    fn name() -> impl Strategy<Value = String> {
        select(&NAMES[..]).prop_map(str::to_owned)
    }

    fn origin() -> impl Strategy<Value = Origin> {
        prop_oneof![Just(Origin::Unknown), Just(Origin::Root), name().prop_map(Origin::Snapshot)]
    }

    /// Any record a crash, an older build or a damaged file could leave: parents, the current state,
    /// renames and restores may name anything, including loops and snapshots that are not on disk.
    fn record() -> impl Strategy<Value = Record> {
        let entry = (option::of(0_u64..10), origin(), option::of(name()))
            .prop_map(|(taken, parent, renamed_from)| Entry { taken, parent, renamed_from, ..Default::default() });
        (origin(), option::of(name()), btree_map(name(), entry, 0..=NAMES.len()))
            .prop_map(|(current, restoring, snapshots)| Record { version: 1, current, restoring, snapshots })
    }

    fn disk() -> impl Strategy<Value = Vec<OnDisk>> {
        let snapshot = (option::of(0_u64..10), any::<bool>());
        (subsequence(&NAMES[..], 0..=NAMES.len()).prop_shuffle(), vec(snapshot, NAMES.len())).prop_map(
            |(names, details)| {
                names
                    .into_iter()
                    .zip(details)
                    .map(|(name, (taken, memory))| OnDisk { name: name.to_owned(), taken, memory })
                    .collect()
            },
        )
    }

    proptest! {
        // Each shrinking step that loops costs the whole deadline, so shrinking is cut short.
        #![proptest_config(proptest::test_runner::Config { max_shrink_time: 20_000, ..craft_testkit::prop::config(256) })]

        #[test]
        fn any_record_lists_each_snapshot_once_below_its_parent_and_reconciles_idempotently(
            record in record(),
            disk in disk(),
        ) {
            // A loop the reconcile misses would spin forever, so it runs against a deadline.
            let (send, receive) = std::sync::mpsc::channel();
            let names = disk.clone();
            std::thread::spawn(move || {
                let mut once = record;
                once.reconcile(&names.iter().map(|d| d.name.as_str()).collect());
                let mut twice = once.clone();
                twice.reconcile(&names.iter().map(|d| d.name.as_str()).collect());
                let tree = once.tree(&names, None);
                let _ = send.send((once, twice, tree));
            });
            // Six snapshots take microseconds; a second means a loop.
            let outcome = receive.recv_timeout(std::time::Duration::from_secs(1));
            prop_assert!(outcome.is_ok(), "reconciling or building the tree did not finish: {:?}", outcome.err());
            let (once, twice, tree) = outcome.unwrap();
            prop_assert_eq!(&once, &twice);
            let mut listed: Vec<&str> = tree.nodes.iter().map(|n| n.name.as_str()).collect();
            let mut expected: Vec<&str> = disk.iter().map(|d| d.name.as_str()).collect();
            listed.sort_unstable();
            expected.sort_unstable();
            prop_assert_eq!(listed, expected);
            for (at, node) in tree.nodes.iter().enumerate() {
                match &node.parent {
                    None => prop_assert_eq!(node.depth, 0),
                    Some(parent) => {
                        let above = tree.nodes[..at].iter().rposition(|n| &n.name == parent);
                        prop_assert!(above.is_some(), "{} is not listed below {}", node.name, parent);
                        let above = above.unwrap();
                        prop_assert_eq!(node.depth, tree.nodes[above].depth + 1);
                        // Everything between the parent and this node belongs to the parent's subtree.
                        prop_assert!(tree.nodes[above + 1..at].iter().all(|n| n.depth > tree.nodes[above].depth));
                    }
                }
            }
        }
    }

    #[test]
    fn a_record_with_a_loop_or_a_missing_parent_still_lists_every_snapshot_once() {
        let mut f = Fixture::new();
        f.disk = vec!["A".into(), "B".into(), "C".into()];
        let record = r#"{"version":1,"current":{"snapshot":"Gone"},"snapshots":{
            "A":{"parent":{"snapshot":"B"}},"B":{"parent":{"snapshot":"A"}},
            "C":{"parent":{"snapshot":"Gone"}},"C2":{"parent":"root","renamed_from":"C"}}}"#;
        std::fs::write(f.path().join(FILE), record).unwrap();
        let tree = f.tree();
        let mut names: Vec<&str> = tree.nodes.iter().map(|n| n.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["A", "B", "C"]);
        assert_eq!(tree.current, CurrentState::default());
        assert_eq!(tree.rows().len(), 4);
    }
}
