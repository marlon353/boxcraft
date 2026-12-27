//! Portable native `.boxcraft` machine archive format.
//!
//! Stores a powered-off QEMU machine as a manifest-first POSIX ustar archive carrying:
//! - `manifest.json` (first member, <= 1 MiB): sanitized portable `Definition`, disk inventory with
//!   SHA-256 digests, offline snapshot DAG metadata references, optional UEFI variable references,
//!   and explicit exclusions.
//! - `disk.qcow2` and attached `data-N.qcow2` standalone QCOW2 v3 images with offline snapshots intact.
//! - `snapshots.json` and per-snapshot `meta-NNN.json` records when snapshots exist.
//! - Optional `vars.fd` and `vars-NNN.fd` UEFI variable stores only when requested explicitly.
//!
//! TPM state, encrypted disks, live-memory snapshots, host-local paths, shared folders, port
//! forwarding rules, credentials, remote display settings, logs, and captures are never exported.

use super::Error;
use boxcraft_model::{Architecture, Clipboard, Definition, Firmware, Network, SecureBoot};
use serde::{Deserialize, Serialize};
#[cfg(any(test, qcow_store))]
use sha2::{Digest, Sha256};
use std::collections::HashSet;
#[cfg(any(test, qcow_store))]
use std::fs;
use std::fs::File;
#[cfg(qcow_store)]
use std::io;
#[cfg(any(test, qcow_store))]
use std::io::Write;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[cfg(qcow_store)]
use super::{DiskLease, SNAPSHOT_VARS, data_image, os, platform, tree, tx};
#[cfg(qcow_store)]
use boxcraft_model::{DataDisk, Disk, Library, Machine, MachineId};
#[cfg(qcow_store)]
use std::collections::HashMap;
#[cfg(qcow_store)]
use std::path::PathBuf;

pub const ARCHIVE_EXTENSION: &str = "boxcraft";
const ARCHIVE_FORMAT: &str = "boxcraft-archive";
const ARCHIVE_VERSION: u32 = 1;
const MANIFEST_NAME: &str = "manifest.json";
const SYSTEM_DISK_NAME: &str = "disk.qcow2";
const SNAPSHOTS_TREE_NAME: &str = "snapshots.json";
const VARS_NAME: &str = "vars.fd";
const TAR_BLOCK: usize = 512;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_META_BYTES: u64 = 256 * 1024;
const MAX_VARS_BYTES: u64 = 128 * 1024 * 1024;
#[cfg(qcow_store)]
const MAX_MEMBERS: usize = 300;
const MAX_USTAR_MEMBER: u64 = 0o77_777_777_777;
const MAX_DATA_DISKS: usize = 3;
const MAX_SNAPSHOTS: usize = 128;

const BAD_ARCHIVE: Error =
    Error::Appliance("Expected a manifest-first .boxcraft archive containing only verified regular files");

/// Options controlling what a portable native `.boxcraft` export includes or leaves out.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ArchiveExportOptions {
    /// Export a machine that has a TPM without its TPM state. The imported machine has TPM off.
    pub without_tpm: bool,
    /// Include current and per-snapshot UEFI variables (`vars.fd`) for a UEFI machine.
    pub include_uefi_vars: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveFileRef {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveDiskEntry {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    pub gib: u32,
    pub file: ArchiveFileRef,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveSnapshotRef {
    pub name: String,
    pub file: ArchiveFileRef,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ArchiveUefiVars {
    NotIncluded,
    Included {
        current: ArchiveFileRef,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        snapshots: Vec<ArchiveSnapshotRef>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveManifest {
    pub version: u32,
    pub format: String,
    pub machine: Definition,
    pub architecture: Architecture,
    pub firmware: Firmware,
    #[serde(default, skip_serializing_if = "SecureBoot::is_off")]
    pub secure_boot: SecureBoot,
    pub disks: Vec<ArchiveDiskEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshots: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_tree: Option<ArchiveFileRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshot_meta: Vec<ArchiveSnapshotRef>,
    pub uefi_variables: ArchiveUefiVars,
    #[serde(default)]
    pub tpm_excluded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusions: Vec<String>,
}

/// Read-only inspection summary of a `.boxcraft` portable archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ArchiveSummary {
    pub kind: &'static str,
    pub version: u32,
    pub name: String,
    pub guest: String,
    pub architecture: Architecture,
    pub firmware: Firmware,
    pub secure_boot: SecureBoot,
    pub cpus: u16,
    pub memory_mib: u32,
    pub disk_gib: u32,
    pub data_disk_gib: Vec<u32>,
    pub snapshots: Vec<String>,
    pub uefi_variables_included: bool,
    pub tpm_excluded: bool,
    pub exclusions: Vec<String>,
}

/// Returns true when `path` has the `.boxcraft` extension.
pub fn is_archive_path(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case(ARCHIVE_EXTENSION))
}

/// Strip host-local settings, network attachment, clipboard sharing, and TPM from an exported definition.
pub fn sanitize_definition(config: &Definition, architecture: Architecture, firmware: Firmware) -> Definition {
    let mut portable = config.clone();
    portable.architecture = architecture;
    portable.firmware = firmware;
    portable.network = Network::Disconnected;
    portable.bridge.clear();
    portable.virtual_network.clear();
    portable.render_node = None;
    portable.usb_devices.clear();
    portable.clipboard = Clipboard::default();
    portable.microphone = false;
    portable.tpm = false;
    portable.overcommit = false;
    portable.remote_display = None;
    portable.autostart = false;
    portable.keep_running_on_close = false;
    portable.host_sleep = boxcraft_model::HostSleep::KeepRunning;
    portable.idle_pause_minutes = None;
    portable.gpu_partition = false;
    portable
}

fn valid_hex_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_flat_member(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

#[cfg(any(test, qcow_store))]
fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn validate_file_ref(entry: &ArchiveFileRef, expected_name: &str, max_bytes: u64) -> Result<(), Error> {
    if entry.path != expected_name
        || !valid_flat_member(&entry.path)
        || entry.bytes == 0
        || entry.bytes > max_bytes
        || !valid_hex_sha256(&entry.sha256)
    {
        return Err(BAD_ARCHIVE);
    }
    Ok(())
}

fn validate_manifest(manifest: &ArchiveManifest) -> Result<Vec<ArchiveFileRef>, Error> {
    if manifest.version != ARCHIVE_VERSION || manifest.format != ARCHIVE_FORMAT {
        return Err(Error::Appliance("Unsupported .boxcraft archive version or format"));
    }
    if manifest.machine.tpm || manifest.machine.network != Network::Disconnected {
        return Err(Error::Appliance("Portable archive manifest must keep network disconnected and TPM off"));
    }
    if manifest.machine.architecture != manifest.architecture || manifest.machine.firmware != manifest.firmware {
        return Err(BAD_ARCHIVE);
    }
    manifest.machine.validate().map_err(|err| Error::Disk(format!("Invalid machine settings in archive: {err}")))?;
    if manifest.disks.is_empty() || manifest.disks.len() > 1 + MAX_DATA_DISKS {
        return Err(BAD_ARCHIVE);
    }
    if manifest.snapshots.len() > MAX_SNAPSHOTS {
        return Err(BAD_ARCHIVE);
    }
    let mut snap_set = HashSet::new();
    for name in &manifest.snapshots {
        super::validate_name(name)?;
        if !snap_set.insert(name.as_str()) {
            return Err(BAD_ARCHIVE);
        }
    }

    let mut expected = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut push_expected = |file: &ArchiveFileRef| -> Result<(), Error> {
        if !seen_paths.insert(file.path.clone()) {
            return Err(BAD_ARCHIVE);
        }
        expected.push(file.clone());
        Ok(())
    };

    for (idx, disk) in manifest.disks.iter().enumerate() {
        if idx == 0 {
            if disk.role != "system" || disk.index.is_some() || disk.gib != manifest.machine.disk_gib {
                return Err(BAD_ARCHIVE);
            }
            validate_file_ref(&disk.file, SYSTEM_DISK_NAME, MAX_USTAR_MEMBER)?;
        } else {
            let data_index = idx - 1;
            if disk.role != "data" || disk.index != Some(data_index) || disk.gib == 0 || disk.gib > 4096 {
                return Err(BAD_ARCHIVE);
            }
            validate_file_ref(&disk.file, &format!("data-{data_index}.qcow2"), MAX_USTAR_MEMBER)?;
        }
        push_expected(&disk.file)?;
    }

    if let Some(tree_ref) = &manifest.snapshot_tree {
        validate_file_ref(tree_ref, SNAPSHOTS_TREE_NAME, MAX_META_BYTES)?;
        push_expected(tree_ref)?;
    }

    let mut meta_snaps = HashSet::new();
    for (idx, meta) in manifest.snapshot_meta.iter().enumerate() {
        if !snap_set.contains(meta.name.as_str()) || !meta_snaps.insert(meta.name.as_str()) {
            return Err(BAD_ARCHIVE);
        }
        validate_file_ref(&meta.file, &format!("meta-{idx:03}.json"), MAX_META_BYTES)?;
        push_expected(&meta.file)?;
    }

    match &manifest.uefi_variables {
        ArchiveUefiVars::NotIncluded => {}
        ArchiveUefiVars::Included { current, snapshots } => {
            if manifest.firmware != Firmware::Uefi {
                return Err(Error::Appliance("BIOS archive cannot include UEFI variables"));
            }
            validate_file_ref(current, VARS_NAME, MAX_VARS_BYTES)?;
            push_expected(current)?;
            if snapshots.len() != manifest.snapshots.len() {
                return Err(BAD_ARCHIVE);
            }
            let mut vars_snaps = HashSet::new();
            for (idx, entry) in snapshots.iter().enumerate() {
                if !snap_set.contains(entry.name.as_str()) || !vars_snaps.insert(entry.name.as_str()) {
                    return Err(BAD_ARCHIVE);
                }
                validate_file_ref(&entry.file, &format!("vars-{idx:03}.fd"), MAX_VARS_BYTES)?;
                push_expected(&entry.file)?;
            }
        }
    }

    Ok(expected)
}

fn read_manifest_from(input: &mut (impl Read + Seek)) -> Result<ArchiveManifest, Error> {
    let end = input.seek(SeekFrom::End(0))?;
    if end < (TAR_BLOCK * 2) as u64 {
        return Err(BAD_ARCHIVE);
    }
    input.seek(SeekFrom::Start(0))?;
    let mut header = [0u8; TAR_BLOCK];
    input.read_exact(&mut header)?;
    if !matches!(header[156], 0 | b'0') {
        return Err(BAD_ARCHIVE);
    }
    let listing = craft_tar::tar(&header, 1).ok_or(BAD_ARCHIVE)?;
    let member = listing.members.first().ok_or(BAD_ARCHIVE)?;
    if member.kind != craft_tar::MemberKind::File
        || member.name != MANIFEST_NAME
        || member.size == 0
        || member.size > MAX_MANIFEST_BYTES
    {
        return Err(BAD_ARCHIVE);
    }
    let data_end = (TAR_BLOCK as u64).checked_add(member.size).ok_or(BAD_ARCHIVE)?;
    if data_end > end {
        return Err(BAD_ARCHIVE);
    }
    let mut raw = vec![0u8; member.size as usize];
    input.read_exact(&mut raw)?;
    let manifest: ArchiveManifest =
        serde_json::from_slice(&raw).map_err(|err| Error::Disk(format!("Invalid archive manifest: {err}")))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Inspect a `.boxcraft` archive read-only without extracting any disk bytes or mutating any library.
pub fn inspect_archive(path: &Path) -> Result<ArchiveSummary, Error> {
    if !is_archive_path(path) {
        return Err(Error::Appliance("Choose a portable archive ending in .boxcraft"));
    }
    let mut file = File::open(path)?;
    let manifest = read_manifest_from(&mut file)?;
    Ok(summary_from_manifest(&manifest))
}

fn summary_from_manifest(manifest: &ArchiveManifest) -> ArchiveSummary {
    let data_disk_gib = manifest.disks.iter().skip(1).map(|d| d.gib).collect();
    ArchiveSummary {
        kind: "boxcraft_archive",
        version: manifest.version,
        name: manifest.machine.name.clone(),
        guest: manifest.machine.guest.clone(),
        architecture: manifest.architecture,
        firmware: manifest.firmware,
        secure_boot: manifest.secure_boot,
        cpus: manifest.machine.cpus,
        memory_mib: manifest.machine.memory_mib,
        disk_gib: manifest.machine.disk_gib,
        data_disk_gib,
        snapshots: manifest.snapshots.clone(),
        uefi_variables_included: matches!(manifest.uefi_variables, ArchiveUefiVars::Included { .. }),
        tpm_excluded: manifest.tpm_excluded,
        exclusions: manifest.exclusions.clone(),
    }
}

#[cfg(any(test, qcow_store))]
fn write_tar_member(out: &mut impl Write, name: &str, mut content: impl Read, length: u64) -> Result<String, Error> {
    if !valid_flat_member(name) || length == 0 || length > MAX_USTAR_MEMBER {
        return Err(Error::Appliance("Archive member exceeds POSIX ustar limits or has an invalid name"));
    }
    let mut header = [0u8; TAR_BLOCK];
    header[..name.len()].copy_from_slice(name.as_bytes());
    header[100..108].copy_from_slice(b"0000600\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    header[124..136].copy_from_slice(format!("{length:011o}\0").as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..265].copy_from_slice(b"ustar\x0000");
    let sum = header.iter().map(|&b| u32::from(b)).sum::<u32>();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.write_all(&header)?;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut remaining = length;
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = content.read(&mut buf[..want])?;
        if n == 0 {
            return Err(Error::Appliance("Archive source file was truncated during export"));
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    let mut extra = [0u8; 1];
    if content.read(&mut extra)? != 0 {
        return Err(Error::Appliance("Archive source file grew during export"));
    }
    let pad = ((TAR_BLOCK as u64 - length % TAR_BLOCK as u64) % TAR_BLOCK as u64) as usize;
    if pad > 0 {
        out.write_all(&[0u8; TAR_BLOCK][..pad])?;
    }
    Ok(encode_hex(&hasher.finalize()))
}

#[cfg(qcow_store)]
fn hash_and_len(path: &Path) -> Result<(u64, String), Error> {
    let mut file = platform::private_file(path)?;
    let len = file.metadata()?.len();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    if total != len {
        return Err(Error::Disk("Source file changed while hashing for archive export".into()));
    }
    Ok((len, encode_hex(&hasher.finalize())))
}

#[cfg(qcow_store)]
fn absent(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.into()),
    }
}

#[cfg(qcow_store)]
pub(super) fn export_archive(
    lease: &DiskLease,
    config: &Definition,
    destination: &Path,
    options: ArchiveExportOptions,
) -> Result<(PathBuf, ArchiveManifest), Error> {
    if !is_archive_path(destination) {
        return Err(Error::Appliance("Choose a portable archive destination ending in .boxcraft"));
    }
    if lease.encrypted {
        return Err(Error::Disk(
            "Encrypted disks cannot be exported to a portable archive. Decrypt the disk first.".into(),
        ));
    }
    if lease.details.iter().any(|snap| snap.memory) {
        return Err(Error::Disk(
            "Live-memory snapshots cannot be exported to a portable archive. Delete memory snapshots first.".into(),
        ));
    }
    if options.include_uefi_vars && lease.disk.firmware != Firmware::Uefi {
        return Err(Error::Appliance("UEFI variables can only be included for a UEFI machine"));
    }

    let file_name = destination.file_name().ok_or_else(|| Error::Disk("Choose an archive filename".into()))?;
    let parent = destination.parent().filter(|part| !part.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let parent = os::plain(parent.canonicalize()?);
    let managed_root = os::plain(lease.dir.parent().expect("managed disk parent").canonicalize()?);
    if parent.starts_with(managed_root) {
        return Err(Error::Disk("Export outside the private managed-disk directory".into()));
    }
    let destination = parent.join(file_name);
    if !absent(&destination)? {
        return Err(Error::Disk("The requested archive destination already exists".into()));
    }
    super::check_export_pid(&lease.dir, "archive")?;
    platform::recheck(lease)?;

    // Validate QCOW2 v3 standalone header and integrity on system disk and every data disk.
    let mut disk_entries = Vec::with_capacity(1 + lease.data.len());
    let mut members_to_pack: Vec<(String, PathBuf, ArchiveFileRef)> = Vec::new();
    let mut total_bytes = 0u64;

    let all_disks: Vec<(&Path, u32, String, Option<usize>)> =
        std::iter::once((lease.image.as_path(), lease.disk.gib, "system".to_owned(), None))
            .chain(
                lease
                    .data
                    .iter()
                    .zip(&lease.data_disks)
                    .enumerate()
                    .map(|(idx, (path, d))| (path.as_path(), d.gib, "data".to_owned(), Some(idx))),
            )
            .collect();

    for (path, gib, role, index) in all_disks {
        let mut f = platform::private_file(path)?;
        let mut header = [0u8; 104];
        f.read_exact(&mut header)?;
        if !platform::full_history_clone_header(&header) {
            return Err(Error::Disk(
                "Portable archive export requires standalone QCOW2 v3 images without backing or external data files."
                    .into(),
            ));
        }
        drop(f);
        platform::command(&["check", "-q", "-f", "qcow2"], path)?;
        let (bytes, sha256) = hash_and_len(path)?;
        if bytes > MAX_USTAR_MEMBER {
            return Err(Error::Appliance("Disk image exceeds the 8 GiB POSIX ustar archive member limit"));
        }
        total_bytes = total_bytes.saturating_add(bytes);
        let member_name = match index {
            None => SYSTEM_DISK_NAME.to_owned(),
            Some(i) => format!("data-{i}.qcow2"),
        };
        let file_ref = ArchiveFileRef { path: member_name.clone(), bytes, sha256 };
        disk_entries.push(ArchiveDiskEntry { role, index, gib, file: file_ref.clone() });
        members_to_pack.push((member_name, path.to_path_buf(), file_ref));
    }

    // Optional snapshot tree record (`snapshots.json`).
    let tree_path = lease.dir.join(tree::FILE);
    let snapshot_tree = if !lease.snapshots.is_empty() && tree_path.is_file() {
        let (bytes, sha256) = hash_and_len(&tree_path)?;
        if bytes > MAX_META_BYTES {
            return Err(Error::Disk("Snapshot tree record exceeds archive limit".into()));
        }
        total_bytes = total_bytes.saturating_add(bytes);
        let file_ref = ArchiveFileRef { path: SNAPSHOTS_TREE_NAME.to_owned(), bytes, sha256 };
        members_to_pack.push((SNAPSHOTS_TREE_NAME.to_owned(), tree_path, file_ref.clone()));
        Some(file_ref)
    } else {
        None
    };

    // Per-snapshot metadata records (`snapshot-meta/<hex>.json`).
    let mut snapshot_meta = Vec::new();
    if !lease.snapshots.is_empty() && tx::ensure_private_subdir(&lease.dir, tx::SNAPSHOT_META, false)? {
        for name in &lease.snapshots {
            let meta_path = tx::saved_meta_path(&lease.dir, name);
            if !meta_path.is_file() {
                continue;
            }
            // Validate readability before archiving.
            let _ = tx::read_meta(&lease.dir, name)?;
            let (bytes, sha256) = hash_and_len(&meta_path)?;
            if bytes > MAX_META_BYTES {
                return Err(Error::Disk("Snapshot metadata record exceeds archive limit".into()));
            }
            total_bytes = total_bytes.saturating_add(bytes);
            let member_name = format!("meta-{:03}.json", snapshot_meta.len());
            let file_ref = ArchiveFileRef { path: member_name.clone(), bytes, sha256 };
            snapshot_meta.push(ArchiveSnapshotRef { name: name.clone(), file: file_ref.clone() });
            members_to_pack.push((member_name, meta_path, file_ref));
        }
    }

    // Optional UEFI variables (`vars.fd` and per-snapshot `snapshot-vars/<hex>.fd`).
    let uefi_variables = if options.include_uefi_vars {
        let vars_path = lease.dir.join(platform::VARS);
        let (bytes, sha256) = hash_and_len(&vars_path)?;
        if bytes > MAX_VARS_BYTES {
            return Err(Error::Disk("UEFI variables file exceeds archive limit".into()));
        }
        total_bytes = total_bytes.saturating_add(bytes);
        let current = ArchiveFileRef { path: VARS_NAME.to_owned(), bytes, sha256 };
        members_to_pack.push((VARS_NAME.to_owned(), vars_path.clone(), current.clone()));
        let mut snap_vars = Vec::with_capacity(lease.snapshots.len());
        for (idx, name) in lease.snapshots.iter().enumerate() {
            let src = platform::saved_vars_for(&lease.dir, &vars_path, name)?;
            let (sbytes, ssha) = hash_and_len(&src)?;
            if sbytes > MAX_VARS_BYTES {
                return Err(Error::Disk("Saved UEFI variables file exceeds archive limit".into()));
            }
            total_bytes = total_bytes.saturating_add(sbytes);
            let member_name = format!("vars-{idx:03}.fd");
            let file_ref = ArchiveFileRef { path: member_name.clone(), bytes: sbytes, sha256: ssha };
            snap_vars.push(ArchiveSnapshotRef { name: name.clone(), file: file_ref.clone() });
            members_to_pack.push((member_name, src, file_ref));
        }
        ArchiveUefiVars::Included { current, snapshots: snap_vars }
    } else {
        ArchiveUefiVars::NotIncluded
    };

    let mut exclusions = vec![
        "Host-local network mode, port forwarding rules, shared folders, optical/floppy paths, remote display, render node, autostart, logs, traffic captures, and suspend state.".to_owned(),
    ];
    if config.tpm {
        exclusions.push("TPM 2.0 secrets and state (imported machine has TPM disabled).".to_owned());
    }
    if lease.disk.firmware == Firmware::Uefi && !options.include_uefi_vars {
        exclusions.push(
            "UEFI variables (not requested via --include-uefi-vars; import initializes fresh firmware variables)."
                .to_owned(),
        );
    }

    let manifest = ArchiveManifest {
        version: ARCHIVE_VERSION,
        format: ARCHIVE_FORMAT.to_owned(),
        machine: sanitize_definition(config, lease.disk.architecture, lease.disk.firmware),
        architecture: lease.disk.architecture,
        firmware: lease.disk.firmware,
        secure_boot: lease.secure_boot,
        disks: disk_entries,
        snapshots: lease.snapshots.clone(),
        snapshot_tree,
        snapshot_meta,
        uefi_variables,
        tpm_excluded: config.tpm,
        exclusions,
    };
    validate_manifest(&manifest)?;
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    if manifest_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(Error::Appliance("Archive manifest exceeds 1 MiB"));
    }

    platform::free_space(&parent, total_bytes.saturating_add(512 * 1024 * 1024))?;
    let stage = os::stage_dir(&parent, ".boxcraft-archive-")?;
    let staged_archive = stage.path().join(file_name);
    let mut out = os::create_new(&staged_archive)?;
    write_tar_member(&mut out, MANIFEST_NAME, manifest_bytes.as_slice(), manifest_bytes.len() as u64)?;
    for (name, src_path, expected) in &members_to_pack {
        let src_file = platform::private_file(src_path)?;
        let written_sha = write_tar_member(&mut out, name, src_file, expected.bytes)?;
        if written_sha != expected.sha256 {
            return Err(Error::Disk(format!("Source file {name} changed during archive write")));
        }
    }
    out.write_all(&[0u8; TAR_BLOCK * 2])?;
    out.sync_all()?;
    platform::recheck(lease)?;
    os::restrict(&staged_archive)?;
    drop(out);
    os::rename_new(&staged_archive, &destination)?;
    os::sync_dir(&parent)?;
    Ok((destination, manifest))
}

fn verify_uefi_vars_size(actual: u64, expected: u64) -> Result<(), Error> {
    if actual != expected {
        return Err(Error::Disk(format!(
            "Archived UEFI variables ({actual} bytes) do not match this computer's firmware variable size ({expected} bytes). Export without UEFI variables or select matching firmware before importing."
        )));
    }
    Ok(())
}

#[cfg(qcow_store)]
pub(super) fn import_archive(
    library_path: &Path,
    previous: &Library,
    archive_path: &Path,
    name_override: Option<String>,
) -> Result<(Library, MachineId, ArchiveSummary), Error> {
    if !is_archive_path(archive_path) {
        return Err(Error::Appliance("Choose a portable archive ending in .boxcraft"));
    }
    let mut input = File::open(archive_path)?;
    let end = input.seek(SeekFrom::End(0))?;
    let manifest = read_manifest_from(&mut input)?;
    let expected_list = validate_manifest(&manifest)?;
    let summary = summary_from_manifest(&manifest);

    let mut config = sanitize_definition(&manifest.machine, manifest.architecture, manifest.firmware);
    if let Some(name) = name_override {
        config.name = name;
    }
    config.validate().map_err(|err| Error::Disk(err.to_string()))?;

    let new_machine_id = MachineId::new_v4();
    let new_system_disk = Disk {
        id: MachineId::new_v4(),
        gib: manifest.disks[0].gib,
        architecture: manifest.architecture,
        firmware: manifest.firmware,
    };
    let new_data_disks: Vec<DataDisk> =
        manifest.disks.iter().skip(1).map(|d| DataDisk { id: MachineId::new_v4(), gib: d.gib }).collect();

    let machine = Machine {
        id: new_machine_id,
        config: config.clone(),
        disk: Some(new_system_disk.clone()),
        data_disks: new_data_disks.clone(),
        forwards: Vec::new(),
        shares: Vec::new(),
        created: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs()),
    };
    let mut next = previous.clone();
    next.machines.push(machine.clone());

    let dir = platform::directory(library_path, new_machine_id)?;
    let parent = dir.parent().expect("machines parent");

    let (pair, secure_boot) = if new_system_disk.firmware == Firmware::Uefi {
        let wanted = manifest.secure_boot;
        let pairs = boxcraft_model::firmware::pairs_for(new_system_disk.architecture).map_err(Error::Disk)?;
        let pair = pairs
            .into_iter()
            .find(|p| p.secure == wanted)
            .ok_or_else(|| Error::Disk(boxcraft_model::firmware::missing(wanted)))?;
        (Some((pair.code, pair.vars)), pair.secure)
    } else {
        (None, SecureBoot::Off)
    };

    if let Some((_, template)) = &pair
        && let ArchiveUefiVars::Included { current, snapshots } = &manifest.uefi_variables
    {
        let expected = fs::metadata(template)?.len();
        verify_uefi_vars_size(current.bytes, expected)?;
        for entry in snapshots {
            verify_uefi_vars_size(entry.file.bytes, expected)?;
        }
    }

    let total_expected_bytes: u64 = expected_list.iter().map(|f| f.bytes).sum();
    let expected_map: HashMap<&str, &ArchiveFileRef> =
        expected_list.iter().map(|entry| (entry.path.as_str(), entry)).collect();

    platform::commit_volume(library_path, previous, &next, || {
        if dir.try_exists()? {
            return Err(Error::Disk(format!("Existing disk files at {}", dir.display())));
        }
        if !parent.try_exists()? {
            os::create_dir(parent)?;
        }
        platform::free_space(parent, total_expected_bytes.saturating_add(512 * 1024 * 1024))?;
        let stage = os::stage_dir(parent, "allocating-")?;
        let extract_dir = stage.path().join("extracted");
        os::create_dir(&extract_dir)?;

        // Stream and SHA-256 verify every tar member from byte 0.
        input.seek(SeekFrom::Start(0))?;
        let mut seen = HashSet::new();
        let mut header = [0u8; TAR_BLOCK];
        let mut saw_manifest = false;
        let mut count = 0usize;
        loop {
            let pos = input.stream_position()?;
            if pos == end {
                break;
            }
            if count >= MAX_MEMBERS {
                return Err(BAD_ARCHIVE);
            }
            input.read_exact(&mut header)?;
            if header == [0u8; TAR_BLOCK] {
                let tail_pos = input.stream_position()?;
                let remaining = end.checked_sub(tail_pos).ok_or(BAD_ARCHIVE)?;
                if remaining > 1024 * 1024 {
                    return Err(BAD_ARCHIVE);
                }
                let mut tail = vec![0u8; remaining as usize];
                input.read_exact(&mut tail)?;
                if tail.iter().any(|&b| b != 0) {
                    return Err(BAD_ARCHIVE);
                }
                break;
            }
            if !matches!(header[156], 0 | b'0') {
                return Err(BAD_ARCHIVE);
            }
            let listing = craft_tar::tar(&header, 1).ok_or(BAD_ARCHIVE)?;
            let member = listing.members.first().ok_or(BAD_ARCHIVE)?;
            if member.kind != craft_tar::MemberKind::File || !valid_flat_member(&member.name) {
                return Err(BAD_ARCHIVE);
            }
            if !seen.insert(member.name.clone()) {
                return Err(BAD_ARCHIVE);
            }
            let data_start = input.stream_position()?;
            let padded = member.size.checked_add((TAR_BLOCK - 1) as u64).ok_or(BAD_ARCHIVE)? & !(TAR_BLOCK as u64 - 1);
            let next_pos = data_start.checked_add(padded).filter(|&p| p <= end).ok_or(BAD_ARCHIVE)?;

            if !saw_manifest {
                if member.name != MANIFEST_NAME {
                    return Err(BAD_ARCHIVE);
                }
                saw_manifest = true;
                input.seek(SeekFrom::Start(next_pos))?;
                count += 1;
                continue;
            }

            let Some(expected) = expected_map.get(member.name.as_str()) else {
                return Err(BAD_ARCHIVE);
            };
            if member.size != expected.bytes {
                return Err(Error::Appliance("Archive member size does not match manifest"));
            }

            let dst_file_path = extract_dir.join(&member.name);
            let mut dst = os::create_new(&dst_file_path)?;
            let mut hasher = Sha256::new();
            let mut buf = [0u8; 64 * 1024];
            let mut left = member.size;
            while left > 0 {
                let want = (left as usize).min(buf.len());
                let n = input.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(BAD_ARCHIVE);
                }
                hasher.update(&buf[..n]);
                dst.write_all(&buf[..n])?;
                left -= n as u64;
            }
            dst.sync_all()?;
            drop(dst);
            os::restrict(&dst_file_path)?;
            let actual_sha = encode_hex(&hasher.finalize());
            if actual_sha != expected.sha256 {
                return Err(Error::Appliance("Archive integrity check failed: member SHA-256 mismatch"));
            }
            input.seek(SeekFrom::Start(next_pos))?;
            count += 1;
        }

        if !saw_manifest || expected_map.keys().any(|name| !seen.contains(*name)) {
            return Err(Error::Appliance("Archive is missing one or more files listed in its manifest"));
        }

        // Parse and validate per-snapshot metadata before checking individual data disks so
        // snapshots taken before a data disk was added do not require that snapshot on the disk.
        let mut parsed_meta: Vec<(String, tx::SnapshotMeta)> = Vec::with_capacity(manifest.snapshot_meta.len());
        let mut data_disk_count_by_snap: HashMap<String, usize> = HashMap::with_capacity(manifest.snapshot_meta.len());
        let mut source_data_ids: Vec<Option<MachineId>> = vec![None; new_data_disks.len()];
        for entry in &manifest.snapshot_meta {
            let extracted_meta = extract_dir.join(&entry.file.path);
            let raw = fs::read(&extracted_meta)?;
            fs::remove_file(&extracted_meta)?;
            let meta: tx::SnapshotMeta = serde_json::from_slice(&raw)
                .map_err(|err| Error::Disk(format!("Invalid snapshot metadata in archive: {err}")))?;
            if meta.disk.gib != new_system_disk.gib
                || meta.disk.architecture != new_system_disk.architecture
                || meta.disk.firmware != new_system_disk.firmware
            {
                return Err(Error::Appliance(
                    "Archived snapshot metadata system disk geometry disagrees with manifest",
                ));
            }
            if meta.data_disks.len() > new_data_disks.len() {
                return Err(Error::Appliance("Archived snapshot metadata disk count disagrees with manifest"));
            }
            for (slot, saved_disk) in meta.data_disks.iter().enumerate() {
                if saved_disk.gib != new_data_disks[slot].gib {
                    return Err(Error::Appliance("Archived snapshot metadata disk geometry disagrees with manifest"));
                }
                match source_data_ids[slot] {
                    Some(expected_id) if expected_id != saved_disk.id => {
                        return Err(Error::Appliance("Archived snapshot metadata disagrees on data disk identity"));
                    }
                    None => source_data_ids[slot] = Some(saved_disk.id),
                    _ => {}
                }
            }
            data_disk_count_by_snap.insert(entry.name.clone(), meta.data_disks.len());
            parsed_meta.push((entry.name.clone(), meta));
        }

        // Validate and place system disk and every data disk.
        let system_dst = stage.path().join(platform::IMAGE);
        fs::rename(extract_dir.join(SYSTEM_DISK_NAME), &system_dst)?;
        validate_extracted_qcow2(&system_dst, &new_system_disk, &manifest.snapshots)?;
        os::restrict(&system_dst)?;

        for (idx, data_disk) in new_data_disks.iter().enumerate() {
            let src = extract_dir.join(format!("data-{idx}.qcow2"));
            let dst = data_image(stage.path(), data_disk.id);
            fs::rename(src, &dst)?;
            let identity = Disk { id: data_disk.id, gib: data_disk.gib, ..new_system_disk.clone() };
            let expected_snaps = expected_data_disk_snapshots(&manifest.snapshots, &data_disk_count_by_snap, idx);
            validate_extracted_qcow2(&dst, &identity, &expected_snaps)?;
            os::restrict(&dst)?;
        }

        // Place snapshot tree (`snapshots.json`) if archived.
        if manifest.snapshot_tree.is_some() {
            let dst = stage.path().join(tree::FILE);
            fs::rename(extract_dir.join(SNAPSHOTS_TREE_NAME), &dst)?;
            os::restrict(&dst)?;
        }

        // Remap per-snapshot metadata (`snapshot-meta/<hex>.json`) to new machine/disk UUIDs,
        // preserving each snapshot's historical data-disk count.
        if !parsed_meta.is_empty() {
            tx::ensure_private_subdir(stage.path(), tx::SNAPSHOT_META, true)?;
            for (name, mut meta) in parsed_meta {
                let count = meta.data_disks.len();
                meta.disk = new_system_disk.clone();
                meta.data_disks = new_data_disks[..count].to_vec();
                meta.secure_boot = secure_boot;
                let mut file = os::create_new(&tx::saved_meta_path(stage.path(), &name))?;
                file.write_all(&serde_json::to_vec_pretty(&meta)?)?;
                file.sync_all()?;
            }
            os::sync_dir(&stage.path().join(tx::SNAPSHOT_META))?;
        }

        // Set up UEFI variables (archived or freshly initialized from host firmware template).
        if let Some((_, template)) = &pair {
            let expected_vars_len = fs::metadata(template)?.len();
            let vars = stage.path().join(platform::VARS);
            match &manifest.uefi_variables {
                ArchiveUefiVars::Included { current, snapshots } => {
                    let current_src = extract_dir.join(&current.path);
                    verify_uefi_vars_size(fs::metadata(&current_src)?.len(), expected_vars_len)?;
                    fs::rename(&current_src, &vars)?;
                    os::restrict(&vars)?;
                    if !snapshots.is_empty() {
                        let saved_dir = stage.path().join(SNAPSHOT_VARS);
                        os::create_dir(&saved_dir)?;
                        for entry in snapshots {
                            let snap_src = extract_dir.join(&entry.file.path);
                            verify_uefi_vars_size(fs::metadata(&snap_src)?.len(), expected_vars_len)?;
                            let dst = platform::saved_vars(stage.path(), &entry.name);
                            fs::rename(&snap_src, &dst)?;
                            os::restrict(&dst)?;
                        }
                        os::sync_dir(&saved_dir)?;
                    }
                }
                ArchiveUefiVars::NotIncluded => {
                    platform::write_vars(template, &vars, false)?;
                    if !manifest.snapshots.is_empty() {
                        let saved_dir = stage.path().join(SNAPSHOT_VARS);
                        os::create_dir(&saved_dir)?;
                        for name in &manifest.snapshots {
                            platform::copy_vars(&vars, &platform::saved_vars(stage.path(), name))?;
                        }
                        os::sync_dir(&saved_dir)?;
                    }
                }
            }
        }

        // Remove empty extraction staging directory before publishing the machine folder.
        fs::remove_dir(&extract_dir)?;

        let spec = platform::Spec {
            version: 1,
            machine: new_machine_id,
            disk: new_system_disk.clone(),
            code: pair.map(|(code, _)| code.to_string_lossy().into_owned()),
            secure_boot,
            #[cfg(target_os = "linux")]
            linked: None,
        };
        let mut spec_file = os::create_new(&stage.path().join(platform::SPEC))?;
        spec_file.write_all(&serde_json::to_vec_pretty(&spec)?)?;
        spec_file.sync_all()?;
        drop(spec_file);

        let mut marker = os::create_new(&stage.path().join(platform::PENDING_CLONE))?;
        let marker_bytes = serde_json::to_vec(&platform::PendingMarker::Clone {
            machine: machine.clone(),
            allow_unknown_parents: true,
        })?;
        marker.write_all(&marker_bytes)?;
        marker.sync_all()?;
        drop(marker);

        os::sync_dir(stage.path())?;
        os::rename_new(stage.path(), &dir)?;
        os::sync_dir(parent)?;
        Ok(())
    })?;

    let _ = platform::clear_pending(&dir);
    Ok((next, new_machine_id, summary))
}

/// Snapshots expected on `data-{disk_index}.qcow2`: every snapshot whose saved metadata included
/// that disk slot, plus any snapshot lacking saved metadata (fail closed if metadata is omitted).
#[cfg(any(test, qcow_store))]
fn expected_data_disk_snapshots(
    manifest_snapshots: &[String],
    data_disk_count_by_snap: &HashMap<String, usize>,
    disk_index: usize,
) -> Vec<String> {
    manifest_snapshots
        .iter()
        .filter(|name| data_disk_count_by_snap.get(name.as_str()).is_none_or(|&count| disk_index < count))
        .cloned()
        .collect()
}

#[cfg(qcow_store)]
fn validate_extracted_qcow2(path: &Path, disk: &Disk, expected_snapshots: &[String]) -> Result<(), Error> {
    let mut f = platform::private_file(path)?;
    let mut header = [0u8; 104];
    f.read_exact(&mut header)?;
    if !platform::full_history_clone_header(&header) {
        return Err(Error::Appliance(
            "Archived disk is not a standalone QCOW2 v3 image (backing files, encryption, and external data are refused)",
        ));
    }
    drop(f);
    platform::command(&["check", "-q", "-f", "qcow2"], path)?;
    let details = platform::inspect_details(path, disk)?;
    if details.iter().any(|snap| snap.memory) {
        return Err(Error::Appliance("Archived disk contains live-memory snapshots, which cannot be imported"));
    }
    let names: Vec<String> = details.into_iter().map(|snap| snap.name).collect();
    if names != expected_snapshots {
        return Err(Error::Appliance("Archived disk snapshot list does not match manifest"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_model::{Clipboard, Network, RemoteDisplay};
    use std::io::Cursor;

    fn sample_manifest() -> ArchiveManifest {
        let mut def = Definition {
            name: "ArchiveLab".into(),
            guest: "Fedora".into(),
            cpus: 2,
            memory_mib: 2048,
            disk_gib: 1,
            network: Network::Nat,
            bridge: "br0".into(),
            render_node: Some("/dev/dri/renderD128".into()),
            clipboard: Clipboard { to_guest: true, to_host: true, automatic: true },
            tpm: true,
            overcommit: true,
            remote_display: Some(RemoteDisplay { address: None, port: 5900 }),
            autostart: true,
            keep_running_on_close: true,
            host_sleep: boxcraft_model::HostSleep::Pause,
            gpu_partition: true,
            ..Definition::default()
        };
        def = sanitize_definition(&def, Architecture::X86_64, Firmware::Bios);
        ArchiveManifest {
            version: ARCHIVE_VERSION,
            format: ARCHIVE_FORMAT.to_owned(),
            machine: def,
            architecture: Architecture::X86_64,
            firmware: Firmware::Bios,
            secure_boot: SecureBoot::Off,
            disks: vec![ArchiveDiskEntry {
                role: "system".into(),
                index: None,
                gib: 1,
                file: ArchiveFileRef { path: SYSTEM_DISK_NAME.into(), bytes: 512, sha256: "a".repeat(64) },
            }],
            snapshots: Vec::new(),
            snapshot_tree: None,
            snapshot_meta: Vec::new(),
            uefi_variables: ArchiveUefiVars::NotIncluded,
            tpm_excluded: true,
            exclusions: vec!["TPM excluded".into()],
        }
    }

    fn make_archive(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        for (name, bytes) in members {
            write_tar_member(&mut buf, name, *bytes, bytes.len() as u64).unwrap();
        }
        buf.extend_from_slice(&[0u8; TAR_BLOCK * 2]);
        buf
    }

    #[test]
    fn sanitize_strips_host_local_settings_and_tpm() {
        let raw = Definition {
            name: "Work".into(),
            guest: "Debian".into(),
            cpus: 4,
            memory_mib: 4096,
            disk_gib: 20,
            network: Network::Nat,
            bridge: "br0".into(),
            render_node: Some("/dev/dri/renderD128".into()),
            clipboard: Clipboard { to_guest: true, to_host: true, automatic: true },
            tpm: true,
            overcommit: true,
            remote_display: Some(RemoteDisplay { address: None, port: 5910 }),
            autostart: true,
            keep_running_on_close: true,
            host_sleep: boxcraft_model::HostSleep::Pause,
            idle_pause_minutes: Some(45),
            gpu_partition: true,
            sound: true,
            microphone: true,
            ..Definition::default()
        };
        let clean = sanitize_definition(&raw, Architecture::X86_64, Firmware::Uefi);
        assert_eq!(clean.network, Network::Disconnected);
        assert!(!clean.tpm);
        assert!(!clean.autostart);
        assert!(!clean.keep_running_on_close);
        assert_eq!(clean.host_sleep, boxcraft_model::HostSleep::KeepRunning);
        assert_eq!(clean.idle_pause_minutes, None);
        assert!(!clean.overcommit);
        assert!(!clean.gpu_partition);
        assert!(clean.bridge.is_empty());
        assert!(clean.render_node.is_none());
        assert!(clean.remote_display.is_none());
        assert_eq!(clean.clipboard, Clipboard::default());
        assert!(clean.sound, "portable hardware settings are preserved");
        assert!(!clean.microphone, "host microphone permission is never exported");
        assert_eq!((clean.cpus, clean.memory_mib, clean.disk_gib), (4, 4096, 20));
    }

    #[test]
    fn inspect_reads_manifest_and_rejects_malformed_or_traversal_archives() {
        let manifest = sample_manifest();
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let archive_bytes = make_archive(&[(MANIFEST_NAME, &manifest_bytes), (SYSTEM_DISK_NAME, &[0u8; 512])]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.boxcraft");
        fs::write(&path, &archive_bytes).unwrap();
        let summary = inspect_archive(&path).unwrap();
        assert_eq!(summary.name, "ArchiveLab");
        assert_eq!(summary.disk_gib, 1);
        assert!(summary.tpm_excluded);
        assert!(!summary.uefi_variables_included);

        // Wrong extension refused unread.
        let wrong_ext = dir.path().join("lab.tar");
        fs::write(&wrong_ext, &archive_bytes).unwrap();
        assert!(inspect_archive(&wrong_ext).is_err());

        // Manifest must be first member.
        let wrong_order = make_archive(&[(SYSTEM_DISK_NAME, &[0u8; 512]), (MANIFEST_NAME, &manifest_bytes)]);
        assert!(read_manifest_from(&mut Cursor::new(&wrong_order)).is_err());

        // Traversal member path or bad SHA-256 in manifest is rejected.
        let mut bad_path = manifest.clone();
        bad_path.disks[0].file.path = "../escape.qcow2".into();
        let bad_bytes = serde_json::to_vec(&bad_path).unwrap();
        let bad_archive = make_archive(&[(MANIFEST_NAME, &bad_bytes)]);
        assert!(read_manifest_from(&mut Cursor::new(&bad_archive)).is_err());

        let mut bad_sha = manifest.clone();
        bad_sha.disks[0].file.sha256 = "not-hex".into();
        let bad_sha_bytes = serde_json::to_vec(&bad_sha).unwrap();
        assert!(read_manifest_from(&mut Cursor::new(&make_archive(&[(MANIFEST_NAME, &bad_sha_bytes)]))).is_err());

        // BIOS archive claiming UEFI variables is refused.
        let mut bios_uefi = manifest.clone();
        bios_uefi.uefi_variables = ArchiveUefiVars::Included {
            current: ArchiveFileRef { path: VARS_NAME.into(), bytes: 64, sha256: "b".repeat(64) },
            snapshots: Vec::new(),
        };
        let bios_uefi_bytes = serde_json::to_vec(&bios_uefi).unwrap();
        assert!(read_manifest_from(&mut Cursor::new(&make_archive(&[(MANIFEST_NAME, &bios_uefi_bytes)]))).is_err());

        // Manifest claiming TPM on or NAT network is refused.
        let mut tpm_on = manifest;
        tpm_on.machine.tpm = true;
        let tpm_bytes = serde_json::to_vec(&tpm_on).unwrap();
        assert!(read_manifest_from(&mut Cursor::new(&make_archive(&[(MANIFEST_NAME, &tpm_bytes)]))).is_err());
    }

    #[test]
    fn expected_data_disk_snapshots_handles_disks_added_after_earlier_snapshots_and_fails_closed() {
        let snaps = vec!["s1".to_owned(), "s2".to_owned(), "s3".to_owned()];
        // s1 had 0 data disks, s2 had 1 data disk, s3 had 2 data disks.
        let counts = HashMap::from([("s1".to_owned(), 0), ("s2".to_owned(), 1), ("s3".to_owned(), 2)]);
        assert_eq!(expected_data_disk_snapshots(&snaps, &counts, 0), vec!["s2", "s3"]);
        assert_eq!(expected_data_disk_snapshots(&snaps, &counts, 1), vec!["s3"]);
        assert!(expected_data_disk_snapshots(&snaps, &counts, 2).is_empty());

        // snapshot-disk order (data disk added after s1, no later snapshot): disk 0 expects no snapshots.
        let only_s1 = vec!["s1".to_owned()];
        let counts_s1 = HashMap::from([("s1".to_owned(), 0)]);
        assert!(expected_data_disk_snapshots(&only_s1, &counts_s1, 0).is_empty());

        // Missing snapshot metadata fails closed: disk 0 still expects that snapshot.
        let missing_s2_meta = HashMap::from([("s1".to_owned(), 0)]);
        assert_eq!(expected_data_disk_snapshots(&snaps, &missing_s2_meta, 0), vec!["s2", "s3"]);
    }

    #[cfg(qcow_store)]
    #[test]
    fn import_archive_accepts_earlier_snapshot_before_data_disk_and_rejects_missing_covered_snapshot() {
        if !std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path().join("sys.qcow2");
        let data = dir.path().join("data.qcow2");
        for path in [&sys, &data] {
            assert!(
                std::process::Command::new("qemu-img")
                    .args(["create", "-f", "qcow2"])
                    .arg(path)
                    .arg("1G")
                    .status()
                    .unwrap()
                    .success()
            );
        }
        for (path, snap) in [(&sys, "s1"), (&sys, "s2"), (&data, "s2")] {
            assert!(
                std::process::Command::new("qemu-img")
                    .args(["snapshot", "-c", snap])
                    .arg(path)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let sys_id = MachineId::new_v4();
        let data_id = MachineId::new_v4();
        let sys_disk = Disk { id: sys_id, gib: 1, architecture: Architecture::X86_64, firmware: Firmware::Bios };
        let hw = boxcraft_model::SnapshotHardware::from_definition(&Definition {
            name: "ArchiveLab".into(),
            cpus: 1,
            memory_mib: 512,
            disk_gib: 1,
            ..Default::default()
        });
        let meta_s1 = serde_json::to_vec(&tx::SnapshotMeta {
            version: 1,
            disk: sys_disk.clone(),
            data_disks: Vec::new(),
            secure_boot: SecureBoot::Off,
            hardware: hw.clone(),
        })
        .unwrap();
        let meta_s2 = serde_json::to_vec(&tx::SnapshotMeta {
            version: 1,
            disk: sys_disk,
            data_disks: vec![DataDisk { id: data_id, gib: 1 }],
            secure_boot: SecureBoot::Off,
            hardware: hw,
        })
        .unwrap();

        let pack = |data_path: &Path, archive_path: &Path| {
            let sys_bytes = fs::read(&sys).unwrap();
            let data_bytes = fs::read(data_path).unwrap();
            let sha = |b: &[u8]| encode_hex(&Sha256::digest(b));
            let mut manifest = sample_manifest();
            manifest.tpm_excluded = false;
            manifest.machine.tpm = false;
            manifest.machine.network = Network::Disconnected;
            manifest.machine.clipboard = Clipboard::default();
            manifest.machine.bridge.clear();
            manifest.machine.render_node = None;
            manifest.machine.remote_display = None;
            manifest.machine.autostart = false;
            manifest.machine.overcommit = false;
            manifest.disks = vec![
                ArchiveDiskEntry {
                    role: "system".into(),
                    index: None,
                    gib: 1,
                    file: ArchiveFileRef {
                        path: SYSTEM_DISK_NAME.into(),
                        bytes: sys_bytes.len() as u64,
                        sha256: sha(&sys_bytes),
                    },
                },
                ArchiveDiskEntry {
                    role: "data".into(),
                    index: Some(0),
                    gib: 1,
                    file: ArchiveFileRef {
                        path: "data-0.qcow2".into(),
                        bytes: data_bytes.len() as u64,
                        sha256: sha(&data_bytes),
                    },
                },
            ];
            manifest.snapshots = vec!["s1".into(), "s2".into()];
            manifest.snapshot_meta = vec![
                ArchiveSnapshotRef {
                    name: "s1".into(),
                    file: ArchiveFileRef {
                        path: "meta-000.json".into(),
                        bytes: meta_s1.len() as u64,
                        sha256: sha(&meta_s1),
                    },
                },
                ArchiveSnapshotRef {
                    name: "s2".into(),
                    file: ArchiveFileRef {
                        path: "meta-001.json".into(),
                        bytes: meta_s2.len() as u64,
                        sha256: sha(&meta_s2),
                    },
                },
            ];
            let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
            let bytes = make_archive(&[
                (MANIFEST_NAME, &manifest_bytes),
                (SYSTEM_DISK_NAME, &sys_bytes),
                ("data-0.qcow2", &data_bytes),
                ("meta-000.json", &meta_s1),
                ("meta-001.json", &meta_s2),
            ]);
            fs::write(archive_path, bytes).unwrap();
        };

        // Valid archive (data-0 holds s2, not s1): imports cleanly.
        let lib_path = dir.path().join("lab.json");
        let empty = Library::default();
        crate::save(&lib_path, &empty, &empty).unwrap();
        let good_archive = dir.path().join("good.boxcraft");
        pack(&data, &good_archive);
        let (next, imported_id, _) = import_archive(&lib_path, &empty, &good_archive, None).unwrap();
        assert_eq!(next.machines.len(), 1);
        assert_eq!(next.machines[0].id, imported_id);

        // Control: delete covered snapshot s2 from data-0.qcow2, update manifest size & SHA-256, repack.
        // Import MUST still refuse because s2's metadata includes data-0!
        assert!(
            std::process::Command::new("qemu-img")
                .args(["snapshot", "-d", "s2"])
                .arg(&data)
                .status()
                .unwrap()
                .success()
        );
        let missing_snap_archive = dir.path().join("missing-s2.boxcraft");
        pack(&data, &missing_snap_archive);
        let err = import_archive(&lib_path, &next, &missing_snap_archive, Some("Tampered".into())).unwrap_err();
        assert!(err.to_string().contains("snapshot list does not match manifest"), "{err}");
    }

    #[test]
    fn verify_uefi_vars_size_accepts_matching_and_names_mismatched_sizes() {
        verify_uefi_vars_size(540_672, 540_672).unwrap();
        let err = verify_uefi_vars_size(131_072, 540_672).unwrap_err().to_string();
        assert!(err.contains("UEFI variables") && err.contains("131072") && err.contains("540672"), "{err}");
    }

    #[cfg(qcow_store)]
    #[test]
    fn import_archive_refuses_mismatched_uefi_vars_size_and_accepts_matching_or_excluded() {
        if !std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
            return;
        }
        let Ok(pairs) = boxcraft_model::firmware::pairs_for(Architecture::X86_64) else { return };
        let Some(pair) = pairs.into_iter().find(|p| p.secure == SecureBoot::Off) else { return };
        let matching_vars = fs::read(&pair.vars).unwrap();
        let mismatched_len = if matching_vars.len() == 131_072 { 540_672 } else { 131_072 };
        let mismatched_vars = vec![0u8; mismatched_len];

        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path().join("sys.qcow2");
        assert!(
            std::process::Command::new("qemu-img")
                .args(["create", "-f", "qcow2"])
                .arg(&sys)
                .arg("1G")
                .status()
                .unwrap()
                .success()
        );
        let sys_bytes = fs::read(&sys).unwrap();
        let sha = |b: &[u8]| encode_hex(&Sha256::digest(b));
        let write_archive = |archive_path: &Path, vars: Option<&[u8]>| {
            let mut manifest = sample_manifest();
            manifest.firmware = Firmware::Uefi;
            manifest.secure_boot = SecureBoot::Off;
            manifest.tpm_excluded = false;
            manifest.machine.firmware = Firmware::Uefi;
            manifest.machine.tpm = false;
            manifest.machine.network = Network::Disconnected;
            manifest.machine.clipboard = Clipboard::default();
            manifest.machine.bridge.clear();
            manifest.machine.render_node = None;
            manifest.machine.remote_display = None;
            manifest.machine.autostart = false;
            manifest.machine.overcommit = false;
            manifest.disks = vec![ArchiveDiskEntry {
                role: "system".into(),
                index: None,
                gib: 1,
                file: ArchiveFileRef {
                    path: SYSTEM_DISK_NAME.into(),
                    bytes: sys_bytes.len() as u64,
                    sha256: sha(&sys_bytes),
                },
            }];
            manifest.snapshots.clear();
            manifest.snapshot_meta.clear();
            manifest.snapshot_tree = None;
            manifest.uefi_variables = match vars {
                Some(bytes) => ArchiveUefiVars::Included {
                    current: ArchiveFileRef { path: VARS_NAME.into(), bytes: bytes.len() as u64, sha256: sha(bytes) },
                    snapshots: Vec::new(),
                },
                None => ArchiveUefiVars::NotIncluded,
            };
            let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
            let mut members: Vec<(&str, &[u8])> =
                vec![(MANIFEST_NAME, &manifest_bytes), (SYSTEM_DISK_NAME, &sys_bytes)];
            if let Some(bytes) = vars {
                members.push((VARS_NAME, bytes));
            }
            fs::write(archive_path, make_archive(&members)).unwrap();
        };

        let lib_path = dir.path().join("lab.json");
        let empty = Library::default();
        crate::save(&lib_path, &empty, &empty).unwrap();

        // Mismatched UEFI vars archive is refused before registering anything.
        let bad_archive = dir.path().join("bad-vars.boxcraft");
        write_archive(&bad_archive, Some(&mismatched_vars));
        let err = import_archive(&lib_path, &empty, &bad_archive, Some("Mismatched".into())).unwrap_err().to_string();
        assert!(err.contains("UEFI variables") && err.contains(&mismatched_len.to_string()), "{err}");
        assert!(crate::load(&lib_path).unwrap().machines.is_empty());

        // Matching UEFI vars archive imports and leases cleanly.
        let good_archive = dir.path().join("good-vars.boxcraft");
        write_archive(&good_archive, Some(&matching_vars));
        let (next, imported_id, summary) =
            import_archive(&lib_path, &empty, &good_archive, Some("Matching".into())).unwrap();
        assert!(summary.uefi_variables_included);
        let machine = next.machines.iter().find(|m| m.id == imported_id).unwrap();
        crate::storage::lease(&lib_path, machine).unwrap();

        // Archive without UEFI vars imports with fresh template variables.
        let plain_archive = dir.path().join("no-vars.boxcraft");
        write_archive(&plain_archive, None);
        let (next2, plain_id, plain_summary) =
            import_archive(&lib_path, &next, &plain_archive, Some("Plain".into())).unwrap();
        assert!(!plain_summary.uefi_variables_included);
        let plain_machine = next2.machines.iter().find(|m| m.id == plain_id).unwrap();
        crate::storage::lease(&lib_path, plain_machine).unwrap();
    }
}
