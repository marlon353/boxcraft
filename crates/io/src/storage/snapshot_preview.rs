//! Optional private PNG sidecars. Snapshot names never become paths, and only the tree record
//! maps a snapshot to an image. Cloning can copy the tree without its local preview IDs.
use super::{Error, os, platform::private_file, tree::SnapshotPreview, tx};
use boxcraft_model::MachineId;
use std::collections::BTreeSet;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 512 * 1024;
const PREFIX: &str = "preview-";
const SUFFIX: &str = ".png";
const INVALID: &str = "Invalid snapshot preview";

fn path(dir: &Path, id: MachineId) -> PathBuf {
    dir.join(tx::SNAPSHOT_META).join(format!("{PREFIX}{id}{SUFFIX}"))
}

fn pixel_bytes(width: u32, height: u32) -> Option<usize> {
    (width > 0 && height > 0 && width <= SnapshotPreview::MAX_WIDTH && height <= SnapshotPreview::MAX_HEIGHT)
        .then(|| width as usize * height as usize * 4)
}

pub(super) fn write(dir: &Path, picture: &SnapshotPreview) -> Result<MachineId, Error> {
    if pixel_bytes(picture.width, picture.height) != Some(picture.rgba.len()) {
        return Err(Error::Disk(INVALID.into()));
    }
    let mut png = Vec::new();
    craft_png::write_8bit(&mut png, picture.width, picture.height, craft_png::Layout::Rgba, &picture.rgba)
        .map_err(|_| Error::Disk(INVALID.into()))?;
    if png.len() as u64 > MAX_BYTES {
        return Err(Error::Disk(INVALID.into()));
    }
    tx::ensure_private_subdir(dir, tx::SNAPSHOT_META, true)?;
    let id = MachineId::new_v4();
    let dest = path(dir, id);
    let mut file = os::create_new(&dest)?;
    if let Err(error) = file.write_all(&png).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(dest);
        return Err(error.into());
    }
    let _ = os::sync_dir(&dir.join(tx::SNAPSHOT_META));
    Ok(id)
}

pub(super) fn read(dir: &Path, id: MachineId) -> Result<SnapshotPreview, Error> {
    if !tx::ensure_private_subdir(dir, tx::SNAPSHOT_META, false)? {
        return Err(Error::Disk(INVALID.into()));
    }
    let file = private_file(&path(dir, id))?;
    if file.metadata()?.len() > MAX_BYTES {
        return Err(Error::Disk(INVALID.into()));
    }
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_limits(png::Limits { bytes: 1024 * 1024 });
    let mut reader = decoder.read_info().map_err(|_| Error::Disk(INVALID.into()))?;
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    let bytes = pixel_bytes(width, height).ok_or_else(|| Error::Disk(INVALID.into()))?;
    if info.animation_control.is_some()
        || info.bit_depth != png::BitDepth::Eight
        || info.color_type != png::ColorType::Rgba
        || reader.output_buffer_size() != Some(bytes)
    {
        return Err(Error::Disk(INVALID.into()));
    }
    let mut rgba = vec![0; bytes];
    reader.next_frame(&mut rgba).map_err(|_| Error::Disk(INVALID.into()))?;
    Ok(SnapshotPreview { width, height, rgba })
}

pub(super) fn prune(dir: &Path, keep: &BTreeSet<MachineId>) {
    if !tx::ensure_private_subdir(dir, tx::SNAPSHOT_META, false).unwrap_or(false) {
        return;
    }
    let folder = dir.join(tx::SNAPSHOT_META);
    let Ok(entries) = std::fs::read_dir(&folder) else { return };
    let mut changed = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)) else {
            continue;
        };
        let Ok(id) = stem.parse::<MachineId>() else { continue };
        if stem != id.to_string() || keep.contains(&id) {
            continue;
        }
        let target = entry.path();
        if private_file(&target).is_ok() && std::fs::remove_file(target).is_ok() {
            changed = true;
        }
    }
    if changed {
        let _ = os::sync_dir(&folder);
    }
}
