//! The snapshots of a machine as a tree: each below the snapshot it was taken from, with the snapshot
//! the present disk state descends from. The desktop, the CLI and the MCP server all list this.
use super::{MachineId, Manager};
#[cfg(any(target_os = "linux", test))]
use boxcraft_io::storage::tree;
pub use boxcraft_io::storage::tree::{CurrentState, Row as SnapshotRow, SnapshotNode, SnapshotPreview, SnapshotTree};

impl Manager {
    /// Read the optional local screenshot for a row returned by this machine's snapshot tree.
    pub fn snapshot_preview(&self, id: MachineId, node: &SnapshotNode) -> Option<SnapshotPreview> {
        node.preview(&self.disk_dir(id).ok()?)
    }

    /// A running Linux guest answers over QMP. Otherwise the disk must be free.
    pub fn snapshot_tree(&self, id: MachineId) -> Result<SnapshotTree, String> {
        self.without_tpm(id, "Snapshots")?;
        self.without_encryption(id, "A snapshot")?;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if self.is_running(id) {
            // QMP is asked for names and saved memory only, so a snapshot without a record shows no time here.
            let disk: Vec<tree::OnDisk> = self
                .live_snapshots(id)?
                .into_iter()
                .map(|(name, memory)| tree::OnDisk { name, taken: None, memory })
                .collect();
            return Ok(tree::list(&self.disk_dir(id)?, &disk));
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        if self.is_running(id) {
            return Err(super::storage::SNAPSHOT_OFFLINE.into());
        }
        self.lease(id)?.snapshot_tree().map_err(|e| e.to_string())
    }
}

/// What the CLI and the MCP server print for a tree. `snapshots` and `automatic` are the names alone, as
/// before the tree existed; `tree` has one object per snapshot in display order.
pub fn snapshot_listing(tree: &SnapshotTree) -> serde_json::Value {
    let names = |automatic: bool| -> Vec<&str> {
        tree.nodes.iter().filter(|node| node.automatic || !automatic).map(|node| node.name.as_str()).collect()
    };
    let mut listing = serde_json::json!({
        "snapshots": names(false),
        "automatic": names(true),
        "tree": tree.nodes,
        "current": tree.current,
    });
    if let Some(note) = &tree.note {
        listing["note"] = note.as_str().into();
    }
    listing
}

/// Size the primary guest display without retaining a full-size frame on disk.
#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), test))]
pub(crate) fn thumbnail(frame: super::Frame) -> Option<SnapshotPreview> {
    let (source_width, source_height) = (frame.width, frame.height);
    if source_width == 0
        || source_height == 0
        || source_width.checked_mul(source_height)?.checked_mul(4)? != frame.pixels.len()
    {
        return None;
    }
    let factor = (SnapshotPreview::MAX_WIDTH as f64 / source_width as f64)
        .min(SnapshotPreview::MAX_HEIGHT as f64 / source_height as f64)
        .min(1.);
    let width = ((source_width as f64 * factor).round() as usize).max(1);
    let height = ((source_height as f64 * factor).round() as usize).max(1);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = y * source_height / height * source_width;
        for x in 0..width {
            let pixel = (row + x * source_width / width) * 4;
            rgba.extend_from_slice(&frame.pixels[pixel..pixel + 4]);
        }
    }
    Some(SnapshotPreview { width: width as u32, height: height as u32, rgba })
}

/// Run one snapshot job of a running guest with the tree's record written around it. `names` are the
/// snapshots on its disk before the job.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn recorded(
    dir: &std::path::Path,
    mut names: Vec<String>,
    name: &str,
    action: super::SnapshotAction,
    picture: Option<&SnapshotPreview>,
    job: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    use super::SnapshotAction::{Create, Delete, Restore};
    let gone = [name.to_owned()];
    let change = match action {
        Create => tree::Change { create: Some(name), ..Default::default() },
        Restore => tree::Change { restore: Some(name), ..Default::default() },
        Delete => tree::Change { delete: &gone, ..Default::default() },
    };
    let plan = tree::before_with_preview(dir, &names, &change, picture);
    match job() {
        Ok(()) => {
            match action {
                Create => names.push(name.to_owned()),
                Delete => names.retain(|n| n != name),
                Restore => {}
            }
            tree::after(dir, &names, &change, &plan);
            Ok(())
        }
        // A failed load may or may not have rolled the disk back, so that doubt stays on record.
        Err(error) => {
            if action != Restore {
                tree::failed(dir, &names, &change);
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{recorded, tree};
    use crate::SnapshotAction::{Create, Delete, Restore};

    #[test]
    fn live_thumbnail_keeps_aspect_ratio_and_refuses_invalid_frames() {
        let frame = crate::Frame { width: 640, height: 480, pixels: vec![255; 640 * 480 * 4] };
        let picture = super::thumbnail(frame).unwrap();
        assert_eq!((picture.width, picture.height), (267, 200));
        assert_eq!(picture.rgba.len(), 267 * 200 * 4);
        assert_eq!(super::thumbnail(crate::Frame::default()), None);
        assert_eq!(super::thumbnail(crate::Frame { width: 1, height: 1, pixels: vec![0] }), None);
    }

    #[test]
    fn the_printed_listing_keeps_the_flat_names_beside_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let auto = "Auto 2026-12-20 08.31.55";
        recorded(dir.path(), Vec::new(), "Base", Create, None, || Ok(())).unwrap();
        recorded(dir.path(), vec!["Base".into()], auto, Create, None, || Ok(())).unwrap();
        let disk = ["Base", auto].map(|name| tree::OnDisk { name: name.into(), taken: None, memory: false });
        let listing = super::snapshot_listing(&tree::list(dir.path(), &disk));
        assert_eq!(listing["snapshots"], serde_json::json!(["Base", auto]));
        assert_eq!(listing["automatic"], serde_json::json!([auto]));
        assert_eq!(listing["tree"][1]["parent"], "Base");
        assert_eq!(listing["current"]["parent"], auto);
        assert!(listing.get("note").is_none());
    }

    #[test]
    fn jobs_of_a_running_guest_build_the_same_tree_and_a_failed_load_leaves_the_parent_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let mut disk: Vec<String> = Vec::new();
        let list = |disk: &[String]| {
            let on_disk: Vec<_> =
                disk.iter().map(|name| tree::OnDisk { name: name.clone(), taken: None, memory: true }).collect();
            tree::list(dir.path(), &on_disk)
        };
        for name in ["A", "B"] {
            recorded(dir.path(), disk.clone(), name, Create, None, || Ok(())).unwrap();
            disk.push(name.into());
        }
        recorded(dir.path(), disk.clone(), "A", Restore, None, || Ok(())).unwrap();
        assert_eq!(list(&disk).current.parent.as_deref(), Some("A"));
        // A save QEMU refused changes nothing.
        recorded(dir.path(), disk.clone(), "C", Create, None, || Err("refused".into())).unwrap_err();
        assert_eq!(list(&disk).current.parent.as_deref(), Some("A"));
        recorded(dir.path(), disk.clone(), "B", Restore, None, || Err("load failed".into())).unwrap_err();
        let doubt = list(&disk);
        assert!(!doubt.current.parent_known && doubt.note.is_some());
        recorded(dir.path(), disk.clone(), "A", Delete, None, || Ok(())).unwrap();
        disk.remove(0);
        let tree = list(&disk);
        assert_eq!((tree.nodes.len(), tree.nodes[0].parent.as_deref(), tree.nodes[0].parent_known), (1, None, true));
    }
}
