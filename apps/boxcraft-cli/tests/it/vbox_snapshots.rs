//! Exercise the public import, snapshot and recovery commands with tiny synthetic VDI layers.
//! The coverage runner installs qemu-utils and OVMF. No guest or VBox installation is needed.
use super::boxcraft;
use serde_json::Value;
use std::{fs, path::Path, process::Output};

const BASE: &str = "00000000-0000-0000-0000-000000000001";
const CHILD: &str = "00000000-0000-0000-0000-000000000002";
const CURRENT: &str = "00000000-0000-0000-0000-000000000003";
const REV_BASE: &str = "00000000-0000-0000-0000-000000000004";
const REV_CHILD: &str = "00000000-0000-0000-0000-000000000005";
const REV_CURRENT: &str = "00000000-0000-0000-0000-000000000006";
const SNAP_BASE: &str = "00000000-0000-0000-0000-000000000007";
const SNAP_CHILD: &str = "00000000-0000-0000-0000-000000000008";

fn uuid_bytes(id: &str) -> [u8; 16] {
    let hex: String = id.chars().filter(|c| *c != '-').collect();
    let mut bytes = [0; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    bytes[..4].reverse();
    bytes[4..6].reverse();
    bytes[6..8].reverse();
    bytes
}

fn vdi(id: &str, revision: &str, parent: Option<(&str, &str)>, map: [u32; 3], blocks: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; 1024 + blocks.len() * 512];
    for (offset, value) in [
        (64, 0xbeda_107f_u32),
        (68, 0x10001),
        (72, 384),
        (76, if parent.is_some() { 4 } else { 1 }),
        (340, 512),
        (344, 1024),
        (360, 512),
        (368, 1536),
        (376, 512),
        (384, 3),
        (388, blocks.len() as u32),
        (512, map[0]),
        (516, map[1]),
        (520, map[2]),
    ] {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    bytes[392..408].copy_from_slice(&uuid_bytes(id));
    bytes[408..424].copy_from_slice(&uuid_bytes(revision));
    if let Some((parent, revision)) = parent {
        bytes[424..440].copy_from_slice(&uuid_bytes(parent));
        bytes[440..456].copy_from_slice(&uuid_bytes(revision));
    }
    for (data, byte) in bytes[1024..].chunks_mut(512).zip(blocks) {
        data.fill(*byte);
    }
    bytes
}

fn check(output: Output) -> Value {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cold_uefi_import_requires_explicit_choice_and_recovers_every_checkpoint() {
    let arm = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    let architecture = if arm { "aarch64" } else { "x86_64" };
    let platform = if arm { "ARM" } else { "x86" };
    // Linux Sonar installs both packages; a developer Mac may not have QEMU. Report
    // missing prerequisites instead of silently simulating a firmware or QEMU install.
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        eprintln!("qemu-img is not installed; UEFI checkpoint fixture unavailable");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let path = dir.join("guest.vbox");
    let library = dir.join("lab.json");
    fs::create_dir(dir.join("Snapshots")).unwrap();
    let free = u32::MAX;
    let zero = u32::MAX - 1;
    let files = [
        ("base.vdi", vdi(BASE, REV_BASE, None, [0, 1, zero], &[1, 2])),
        ("Snapshots/child.vdi", vdi(CHILD, REV_CHILD, Some((BASE, REV_BASE)), [free, zero, 0], &[3])),
        ("Snapshots/work.vdi", vdi(CURRENT, REV_CURRENT, Some((CHILD, REV_CHILD)), [free, 0, free], &[4])),
    ];
    for (name, bytes) in &files {
        fs::write(dir.join(name), bytes).unwrap();
    }
    let attach = |id| {
        format!(
            r#"<StorageControllers><StorageController name="SATA"><AttachedDevice type="HardDisk"><Image uuid="{{{id}}}"/></AttachedDevice></StorageController></StorageControllers>"#
        )
    };
    let hardware = format!(
        r#"<Platform architecture="{platform}"><CPU count="2"/></Platform><Hardware><Firmware type="EFI"/><Memory RAMSize="1024"/></Hardware>"#
    );
    let xml = format!(
        r#"<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="Cold checkpoints" currentSnapshot="{{{SNAP_CHILD}}}"><MediaRegistry><HardDisks><HardDisk uuid="{{{BASE}}}" location="base.vdi" format="VDI"><HardDisk uuid="{{{CHILD}}}" location="Snapshots/child.vdi" format="VDI"><HardDisk uuid="{{{CURRENT}}}" location="Snapshots/work.vdi" format="VDI"/></HardDisk></HardDisk></HardDisks></MediaRegistry>{hardware}{}<Snapshot name="Root" uuid="{{{SNAP_BASE}}}">{hardware}{}<Snapshots><Snapshot name="Child" uuid="{{{SNAP_CHILD}}}">{hardware}{}</Snapshot></Snapshots></Snapshot></Machine></VirtualBox>"#,
        attach(CURRENT),
        attach(BASE),
        attach(CHILD),
    );
    fs::write(&path, &xml).unwrap();
    let cli = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();
    let metadata = check(cli(&["inspect", path.to_str().unwrap()]));
    assert_eq!(metadata["fresh_snapshot_firmware_required"], true);
    assert_eq!(metadata["snapshot_names"], serde_json::json!(["Root", "Child"]));
    let args = ["import-virtualbox", path.to_str().unwrap(), "--architecture", architecture, "--trust-source"];
    let denied = cli(&args);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("--fresh-snapshot-firmware"));
    assert!(!library.exists());
    let other = if arm { "x86_64" } else { "aarch64" };
    let mismatch = cli(&[
        "import-virtualbox",
        path.to_str().unwrap(),
        "--architecture",
        other,
        "--trust-source",
        "--fresh-snapshot-firmware",
    ]);
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("architecture recorded"));
    assert!(!library.exists());
    let mut args = args.to_vec();
    args.push("--fresh-snapshot-firmware");
    let outcome = cli(&args);
    if !outcome.status.success() {
        let stderr = String::from_utf8_lossy(&outcome.stderr);
        // On non-CI developer systems, firmware may be absent. Do not swallow
        // arbitrary importer failures. CI provides the package and must pass.
        if !required
            && (stderr.contains("firmware was not found")
                || stderr.contains("firmware pair")
                || stderr.contains("Install your distribution")
                || stderr.contains("Install or reinstall QEMU"))
        {
            eprintln!("UEFI firmware fixture unavailable: {stderr}");
            return;
        }
    }
    let imported = check(outcome);
    let id = imported["id"].as_str().unwrap();
    let folder = dir.join("lab.json.machines").join(id);
    let image = folder.join("disk.qcow2");
    let vars = folder.join("vars.fd");
    let saved = folder.join("snapshot-vars");
    let fresh = fs::read(&vars).unwrap();
    let root_vars = saved.join("526f6f74.fd");
    let child_vars = saved.join("4368696c64.fd");
    assert_eq!(fs::read(&root_vars).unwrap(), fresh);
    assert_eq!(fs::read(&child_vars).unwrap(), fresh);
    let verify = |state: [u8; 3]| {
        let expected = dir.join("expected.raw");
        fs::write(&expected, state.into_iter().flat_map(|n| [n; 512]).collect::<Vec<_>>()).unwrap();
        let output = std::process::Command::new("qemu-img")
            .args(["compare", "-q", "-f", "raw", "-F", "qcow2"])
            .arg(&expected)
            .arg(&image)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    verify([1, 4, 3]);
    let snapshot = |action, name| cli(&["snapshot", id, action, name, "--confirm"]);
    let mut changed = fresh.clone();
    changed[0] ^= 0xff;
    fs::write(&vars, &changed).unwrap();
    check(snapshot("restore", "Root"));
    verify([1, 2, 0]);
    assert_eq!(fs::read(&vars).unwrap(), fresh);
    check(snapshot("restore", "Child"));
    verify([1, 0, 3]);
    assert_eq!(fs::read(&vars).unwrap(), fresh);
    check(cli(&["snapshot", id, "rename", "Child", "--to", "Renamed"]));
    let renamed = saved.join("52656e616d6564.fd");
    assert!(!child_vars.exists());
    assert_eq!(fs::read(&renamed).unwrap(), fresh);

    // Simulate a crash after the staged folder was published but before inventory
    // commit, with one missing checkpoint store. Recovery must refuse until every
    // state is available; then the same normal command registers the whole tree.
    let original_library: Value = serde_json::from_slice(&fs::read(&library).unwrap()).unwrap();
    let mut empty = original_library.clone();
    empty["library"]["machines"] = serde_json::json!([]);
    fs::write(&library, serde_json::to_vec(&empty).unwrap()).unwrap();
    let pending = folder.join("clone.pending.json");
    fs::write(&pending, serde_json::to_vec(&imported["machine"]).unwrap()).unwrap();
    restrict(&pending);
    fs::rename(&renamed, saved.join("missing.fd")).unwrap();
    let refused = cli(&["disk", id, "--recover"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no saved UEFI variables"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(fs::read(&library).unwrap(), serde_json::to_vec(&empty).unwrap());
    fs::rename(saved.join("missing.fd"), &renamed).unwrap();
    check(cli(&["disk", id, "--recover"]));
    assert!(!pending.exists());
    check(snapshot("restore", "Renamed"));
    verify([1, 0, 3]);
    check(snapshot("delete", "Root"));
    assert!(!root_vars.exists());
    assert!(fs::read(&renamed).is_ok());
    for (name, bytes) in files {
        assert_eq!(fs::read(dir.join(name)).unwrap(), bytes);
    }
    assert_eq!(fs::read_to_string(path).unwrap(), xml);
}

#[test]
fn multi_disk_branched_cold_import_restores_every_disk_branch_and_historical_hardware() {
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        eprintln!("qemu-img is not installed; multi-disk checkpoint fixture unavailable");
        return;
    }

    const S_ROOT: &str = "00000000-0000-0000-0000-000000000101";
    const S_A: &str = "00000000-0000-0000-0000-000000000102";
    const S_B: &str = "00000000-0000-0000-0000-000000000103";
    const S_CUR: &str = "00000000-0000-0000-0000-000000000104";
    const RS_ROOT: &str = "00000000-0000-0000-0000-000000000111";
    const RS_A: &str = "00000000-0000-0000-0000-000000000112";
    const RS_B: &str = "00000000-0000-0000-0000-000000000113";
    const RS_CUR: &str = "00000000-0000-0000-0000-000000000114";

    const D_ROOT: &str = "00000000-0000-0000-0000-000000000201";
    const D_A: &str = "00000000-0000-0000-0000-000000000202";
    const D_B: &str = "00000000-0000-0000-0000-000000000203";
    const D_CUR: &str = "00000000-0000-0000-0000-000000000204";
    const RD_ROOT: &str = "00000000-0000-0000-0000-000000000211";
    const RD_A: &str = "00000000-0000-0000-0000-000000000212";
    const RD_B: &str = "00000000-0000-0000-0000-000000000213";
    const RD_CUR: &str = "00000000-0000-0000-0000-000000000214";

    const SNAP_ROOT: &str = "00000000-0000-0000-0000-000000000301";
    const SNAP_A: &str = "00000000-0000-0000-0000-000000000302";
    const SNAP_B: &str = "00000000-0000-0000-0000-000000000303";

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let path = dir.join("multi.vbox");
    let library = dir.join("lab.json");
    fs::create_dir(dir.join("Snapshots")).unwrap();
    let free = u32::MAX;
    let zero = u32::MAX - 1;
    let files = [
        ("sys.vdi", vdi(S_ROOT, RS_ROOT, None, [0, 1, zero], &[1, 2])),
        ("Snapshots/sys-a.vdi", vdi(S_A, RS_A, Some((S_ROOT, RS_ROOT)), [free, 0, 1], &[3, 4])),
        ("Snapshots/sys-b.vdi", vdi(S_B, RS_B, Some((S_ROOT, RS_ROOT)), [free, 0, zero], &[5])),
        ("Snapshots/sys-cur.vdi", vdi(S_CUR, RS_CUR, Some((S_B, RS_B)), [free, 0, 1], &[6, 7])),
        ("data.vdi", vdi(D_ROOT, RD_ROOT, None, [0, 1, zero], &[10, 20])),
        ("Snapshots/data-a.vdi", vdi(D_A, RD_A, Some((D_ROOT, RD_ROOT)), [free, 0, 1], &[30, 40])),
        ("Snapshots/data-b.vdi", vdi(D_B, RD_B, Some((D_ROOT, RD_ROOT)), [free, 0, 1], &[50, 60])),
        ("Snapshots/data-cur.vdi", vdi(D_CUR, RD_CUR, Some((D_B, RD_B)), [free, 0, free], &[70])),
    ];
    for (name, bytes) in &files {
        fs::write(dir.join(name), bytes).unwrap();
    }
    // Intentionally put the data disk ahead of the system disk in both MediaRegistry and StorageController
    // so slot ordering by port (0 before 2) is verified end to end.
    let attach = |sys, data| {
        format!(
            r#"<StorageControllers><StorageController name="SATA"><AttachedDevice type="HardDisk" port="2" device="0"><Image uuid="{{{data}}}"/></AttachedDevice><AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{{{sys}}}"/></AttachedDevice></StorageController></StorageControllers>"#
        )
    };
    let hw = |cpus, ram| {
        format!(
            r#"<Platform architecture="x86"><CPU count="{cpus}"/></Platform><Hardware><Memory RAMSize="{ram}"/></Hardware>"#
        )
    };
    let xml = format!(
        r#"<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="Branched Multi" currentSnapshot="{{{SNAP_B}}}"><MediaRegistry><HardDisks><HardDisk uuid="{{{D_ROOT}}}" location="data.vdi" format="VDI"><HardDisk uuid="{{{D_A}}}" location="Snapshots/data-a.vdi" format="VDI"/><HardDisk uuid="{{{D_B}}}" location="Snapshots/data-b.vdi" format="VDI"><HardDisk uuid="{{{D_CUR}}}" location="Snapshots/data-cur.vdi" format="VDI"/></HardDisk></HardDisk><HardDisk uuid="{{{S_ROOT}}}" location="sys.vdi" format="VDI"><HardDisk uuid="{{{S_A}}}" location="Snapshots/sys-a.vdi" format="VDI"/><HardDisk uuid="{{{S_B}}}" location="Snapshots/sys-b.vdi" format="VDI"><HardDisk uuid="{{{S_CUR}}}" location="Snapshots/sys-cur.vdi" format="VDI"/></HardDisk></HardDisk></HardDisks></MediaRegistry>{}{}<Snapshot name="Root" uuid="{{{SNAP_ROOT}}}">{}{}<Snapshots><Snapshot name="BranchA" uuid="{{{SNAP_A}}}">{}{}</Snapshot><Snapshot name="BranchB" uuid="{{{SNAP_B}}}">{}{}</Snapshot></Snapshots></Snapshot></Machine></VirtualBox>"#,
        hw(2, 1536),
        attach(S_CUR, D_CUR),
        hw(1, 512),
        attach(S_ROOT, D_ROOT),
        hw(2, 1024),
        attach(S_A, D_A),
        hw(4, 2048),
        attach(S_B, D_B),
    );
    fs::write(&path, &xml).unwrap();
    let cli = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    let inspected = check(cli(&["inspect", path.to_str().unwrap()]));
    assert_eq!(inspected["disk_bytes"], 1536);
    assert_eq!(inspected["data_disk_bytes"], serde_json::json!([1536]));
    assert_eq!(inspected["snapshot_names"], serde_json::json!(["Root", "BranchA", "BranchB"]));
    assert_eq!(inspected["fresh_snapshot_firmware_required"], false);

    let imported =
        check(cli(&["import-virtualbox", path.to_str().unwrap(), "--architecture", "x86_64", "--trust-source"]));
    let id = imported["id"].as_str().unwrap();
    let data_id = imported["machine"]["data_disks"][0]["id"].as_str().unwrap();
    let folder = dir.join("lab.json.machines").join(id);
    let sys_image = folder.join("disk.qcow2");
    let data_image = folder.join(format!("data-{data_id}.qcow2"));

    let verify_image = |image: &Path, state: [u8; 3]| {
        let expected = dir.join("expected.raw");
        fs::write(&expected, state.into_iter().flat_map(|n| [n; 512]).collect::<Vec<_>>()).unwrap();
        let output = std::process::Command::new("qemu-img")
            .args(["compare", "-q", "-f", "raw", "-F", "qcow2"])
            .arg(&expected)
            .arg(image)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}: {}", image.display(), String::from_utf8_lossy(&output.stderr));
    };
    let verify_both = |sys_state: [u8; 3], data_state: [u8; 3]| {
        verify_image(&sys_image, sys_state);
        verify_image(&data_image, data_state);
    };
    let machine_hw = || {
        let list = check(cli(&["list"]));
        let entry = list.as_array().unwrap().iter().find(|m| m["id"] == id).unwrap();
        (entry["config"]["cpus"].as_u64().unwrap(), entry["config"]["memory_mib"].as_u64().unwrap())
    };

    // Current state matches BranchB's child on both disks and keeps Current's hardware.
    verify_both([1, 6, 7], [10, 70, 60]);
    assert_eq!(machine_hw(), (2, 1536));

    // Check branched parent relationships in snapshot list.
    let tree = check(cli(&["snapshot", id, "list"]));
    assert_eq!(tree["current"]["parent"], "BranchB");
    let nodes = tree["tree"].as_array().unwrap();
    let parent_of = |name: &str| nodes.iter().find(|n| n["name"] == name).unwrap()["parent"].clone();
    assert_eq!(parent_of("Root"), Value::Null);
    assert_eq!(parent_of("BranchA"), "Root");
    assert_eq!(parent_of("BranchB"), "Root");

    // Restoring each branch updates both disks AND restores that checkpoint's historical CPU and RAM.
    check(cli(&["snapshot", id, "restore", "Root", "--confirm"]));
    verify_both([1, 2, 0], [10, 20, 0]);
    assert_eq!(machine_hw(), (1, 512));

    check(cli(&["snapshot", id, "restore", "BranchA", "--confirm"]));
    verify_both([1, 3, 4], [10, 30, 40]);
    assert_eq!(machine_hw(), (2, 1024));

    check(cli(&["snapshot", id, "restore", "BranchB", "--confirm"]));
    verify_both([1, 5, 0], [10, 50, 60]);
    assert_eq!(machine_hw(), (4, 2048));

    // Independent later edits and a new checkpoint leave earlier imported branches intact.
    check(cli(&["edit", id, "--cpus", "3", "--memory-mib", "768"]));
    check(cli(&["snapshot", id, "create", "AfterBranchB"]));
    check(cli(&["snapshot", id, "restore", "BranchA", "--confirm"]));
    verify_both([1, 3, 4], [10, 30, 40]);
    assert_eq!(machine_hw(), (2, 1024));
    check(cli(&["snapshot", id, "restore", "AfterBranchB", "--confirm"]));
    verify_both([1, 5, 0], [10, 50, 60]);
    assert_eq!(machine_hw(), (3, 768));

    // Every source VDI and .vbox file stays untouched.
    for (name, bytes) in files {
        assert_eq!(fs::read(dir.join(name)).unwrap(), bytes);
    }
    assert_eq!(fs::read_to_string(path).unwrap(), xml);
}

fn vhd_checksum(bytes: &[u8], skip: usize) -> u32 {
    !bytes[..skip].iter().chain(&bytes[skip + 4..]).map(|&b| u32::from(b)).sum::<u32>()
}

fn vhd_footer(kind: u32, size: u64, data_offset: u64, uid: [u8; 16]) -> [u8; 512] {
    let mut footer = [0; 512];
    footer[..8].copy_from_slice(b"conectix");
    footer[8..12].copy_from_slice(&2_u32.to_be_bytes());
    footer[12..16].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    footer[16..24].copy_from_slice(&data_offset.to_be_bytes());
    footer[40..48].copy_from_slice(&size.to_be_bytes());
    footer[48..56].copy_from_slice(&size.to_be_bytes());
    footer[60..64].copy_from_slice(&kind.to_be_bytes());
    footer[68..84].copy_from_slice(&uid);
    let sum = vhd_checksum(&footer, 64);
    footer[64..68].copy_from_slice(&sum.to_be_bytes());
    footer
}

fn vhd_fixed(sectors: &[u8], uid: [u8; 16]) -> Vec<u8> {
    let size = (sectors.len() * 512) as u64;
    let mut bytes: Vec<u8> = sectors.iter().flat_map(|&b| [b; 512]).collect();
    bytes.extend_from_slice(&vhd_footer(2, size, u64::MAX, uid));
    bytes
}

fn vhd_sparse(
    size: u64,
    block: usize,
    uid: [u8; 16],
    parent_uid: Option<[u8; 16]>,
    blocks: &[Option<Vec<Option<u8>>>],
) -> Vec<u8> {
    let kind = if parent_uid.is_some() { 4 } else { 3 };
    let footer = vhd_footer(kind, size, 512, uid);
    let count = blocks.len();
    let bat_bytes = (count * 4).next_multiple_of(512);
    let mut bytes = vec![0; 512 + 1024 + bat_bytes];
    bytes[..512].copy_from_slice(&footer);
    let h = &mut bytes[512..1536];
    h[..8].copy_from_slice(b"cxsparse");
    h[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
    h[16..24].copy_from_slice(&1536_u64.to_be_bytes());
    h[24..28].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
    h[28..32].copy_from_slice(&(count as u32).to_be_bytes());
    h[32..36].copy_from_slice(&(block as u32).to_be_bytes());
    if let Some(parent) = parent_uid {
        h[40..56].copy_from_slice(&parent);
        // Non-empty Parent Unicode Name and locator entries must never be opened or followed.
        h[64..74].copy_from_slice(&[0, b'/', 0, b'b', 0, b'a', 0, b'd', 0, b'!']);
        h[576..580].copy_from_slice(b"W2ru");
        h[580..584].copy_from_slice(&512_u32.to_be_bytes());
        h[584..588].copy_from_slice(&16_u32.to_be_bytes());
        h[592..600].copy_from_slice(&1536_u64.to_be_bytes());
    }
    let sum = vhd_checksum(h, 36);
    h[36..40].copy_from_slice(&sum.to_be_bytes());
    let bitmap_bytes = (block / 512).div_ceil(8).next_multiple_of(512);
    let mut table = vec![u32::MAX; count];
    for (idx, entry) in blocks.iter().enumerate() {
        let Some(sectors) = entry else { continue };
        table[idx] = (bytes.len() / 512) as u32;
        let mut stored = vec![0; bitmap_bytes + block];
        let (bitmap, payload) = stored.split_at_mut(bitmap_bytes);
        for (s, val) in sectors.iter().enumerate() {
            let dst = &mut payload[s * 512..(s + 1) * 512];
            match val {
                Some(byte) => {
                    bitmap[s / 8] |= 0x80 >> (s % 8);
                    dst.fill(*byte);
                }
                None => dst.fill(0xee),
            }
        }
        bytes.extend_from_slice(&stored);
    }
    for (idx, entry) in table.iter().enumerate() {
        bytes[1536 + idx * 4..1540 + idx * 4].copy_from_slice(&entry.to_be_bytes());
    }
    bytes.extend_from_slice(&footer);
    bytes
}

fn uuid_bytes_be(id: &str) -> [u8; 16] {
    let hex: String = id.chars().filter(|c| *c != '-').collect();
    let mut bytes = [0; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    bytes
}

#[test]
fn multi_disk_branched_vhd_cold_import_restores_every_disk_branch_and_ignores_locators() {
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        eprintln!("qemu-img is not installed; VHD multi-disk checkpoint fixture unavailable");
        return;
    }

    const S_ROOT: &str = "10000000-0000-0000-0000-000000000101";
    const S_A: &str = "10000000-0000-0000-0000-000000000102";
    const S_B: &str = "10000000-0000-0000-0000-000000000103";
    const S_CUR: &str = "10000000-0000-0000-0000-000000000104";

    const D_ROOT: &str = "20000000-0000-0000-0000-000000000201";
    const D_A: &str = "20000000-0000-0000-0000-000000000202";
    const D_B: &str = "20000000-0000-0000-0000-000000000203";
    const D_CUR: &str = "20000000-0000-0000-0000-000000000204";

    const SNAP_ROOT: &str = "30000000-0000-0000-0000-000000000301";
    const SNAP_A: &str = "30000000-0000-0000-0000-000000000302";
    const SNAP_B: &str = "30000000-0000-0000-0000-000000000303";

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let path = dir.join("vhd-multi.vbox");
    let library = dir.join("lab.json");
    fs::create_dir(dir.join("Snapshots")).unwrap();

    // System disk: Fixed VHD base (big-endian UUID) + 1024-byte-block differencing children.
    // Data disk: Dynamic VHD base (mixed-endian UUID, 1024-byte blocks) + 512-byte-block differencing children.
    let files = [
        ("sys.vhd", vhd_fixed(&[1, 2, 3, 4], uuid_bytes_be(S_ROOT))),
        (
            "Snapshots/sys-a.vhd",
            vhd_sparse(
                2048,
                1024,
                uuid_bytes_be(S_A),
                Some(uuid_bytes_be(S_ROOT)),
                &[Some(vec![None, Some(0)]), Some(vec![Some(13), None])],
            ),
        ),
        (
            "Snapshots/sys-b.vhd",
            vhd_sparse(
                2048,
                1024,
                uuid_bytes_be(S_B),
                Some(uuid_bytes_be(S_ROOT)),
                &[None, Some(vec![Some(23), Some(24)])],
            ),
        ),
        (
            "Snapshots/sys-cur.vhd",
            vhd_sparse(2048, 1024, uuid_bytes_be(S_CUR), Some(uuid_bytes_be(S_B)), &[Some(vec![Some(31), None]), None]),
        ),
        (
            "data.vhd",
            vhd_sparse(
                2048,
                1024,
                uuid_bytes(D_ROOT),
                None,
                &[Some(vec![Some(10), None]), Some(vec![Some(30), Some(40)])],
            ),
        ),
        (
            "Snapshots/data-a.vhd",
            vhd_sparse(
                2048,
                512,
                uuid_bytes(D_A),
                Some(uuid_bytes(D_ROOT)),
                &[None, Some(vec![Some(20)]), None, Some(vec![Some(0)])],
            ),
        ),
        (
            "Snapshots/data-b.vhd",
            vhd_sparse(2048, 512, uuid_bytes(D_B), Some(uuid_bytes(D_ROOT)), &[None, None, Some(vec![Some(50)]), None]),
        ),
        (
            "Snapshots/data-cur.vhd",
            vhd_sparse(2048, 512, uuid_bytes(D_CUR), Some(uuid_bytes(D_B)), &[None, None, None, Some(vec![Some(60)])]),
        ),
    ];
    for (name, bytes) in &files {
        fs::write(dir.join(name), bytes).unwrap();
    }

    let attach = |sys, data| {
        format!(
            r#"<StorageControllers><StorageController name="SATA"><AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{{{sys}}}"/></AttachedDevice><AttachedDevice type="HardDisk" port="1" device="0"><Image uuid="{{{data}}}"/></AttachedDevice></StorageController></StorageControllers>"#
        )
    };
    let hw = |cpus, ram| {
        format!(
            r#"<Platform architecture="x86"><CPU count="{cpus}"/></Platform><Hardware><Memory RAMSize="{ram}"/></Hardware>"#
        )
    };
    let xml = format!(
        r#"<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="VHD Multi" currentSnapshot="{{{SNAP_B}}}"><MediaRegistry><HardDisks><HardDisk uuid="{{{S_ROOT}}}" location="sys.vhd" format="VHD"><HardDisk uuid="{{{S_A}}}" location="Snapshots/sys-a.vhd" format="VHD"/><HardDisk uuid="{{{S_B}}}" location="Snapshots/sys-b.vhd" format="VHD"><HardDisk uuid="{{{S_CUR}}}" location="Snapshots/sys-cur.vhd" format="VHD"/></HardDisk></HardDisk><HardDisk uuid="{{{D_ROOT}}}" location="data.vhd" format="VHD"><HardDisk uuid="{{{D_A}}}" location="Snapshots/data-a.vhd" format="VHD"/><HardDisk uuid="{{{D_B}}}" location="Snapshots/data-b.vhd" format="VHD"><HardDisk uuid="{{{D_CUR}}}" location="Snapshots/data-cur.vhd" format="VHD"/></HardDisk></HardDisk></HardDisks></MediaRegistry>{}{}<Snapshot name="Root" uuid="{{{SNAP_ROOT}}}">{}{}<Snapshots><Snapshot name="BranchA" uuid="{{{SNAP_A}}}">{}{}</Snapshot><Snapshot name="BranchB" uuid="{{{SNAP_B}}}">{}{}</Snapshot></Snapshots></Snapshot></Machine></VirtualBox>"#,
        hw(2, 1024),
        attach(S_CUR, D_CUR),
        hw(1, 512),
        attach(S_ROOT, D_ROOT),
        hw(2, 768),
        attach(S_A, D_A),
        hw(4, 2048),
        attach(S_B, D_B),
    );
    fs::write(&path, &xml).unwrap();
    let cli = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    let inspected = check(cli(&["inspect", path.to_str().unwrap()]));
    assert_eq!(inspected["disk_bytes"], 2048);
    assert_eq!(inspected["data_disk_bytes"], serde_json::json!([2048]));
    assert_eq!(inspected["snapshot_names"], serde_json::json!(["Root", "BranchA", "BranchB"]));

    let imported =
        check(cli(&["import-virtualbox", path.to_str().unwrap(), "--architecture", "x86_64", "--trust-source"]));
    let id = imported["id"].as_str().unwrap();
    let data_id = imported["machine"]["data_disks"][0]["id"].as_str().unwrap();
    let folder = dir.join("lab.json.machines").join(id);
    let sys_image = folder.join("disk.qcow2");
    let data_image = folder.join(format!("data-{data_id}.qcow2"));

    let verify_image = |image: &Path, state: [u8; 4]| {
        let expected = dir.join("expected.raw");
        fs::write(&expected, state.into_iter().flat_map(|n| [n; 512]).collect::<Vec<_>>()).unwrap();
        let output = std::process::Command::new("qemu-img")
            .args(["compare", "-q", "-f", "raw", "-F", "qcow2"])
            .arg(&expected)
            .arg(image)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}: {}", image.display(), String::from_utf8_lossy(&output.stderr));
    };
    let verify_both = |sys_state: [u8; 4], data_state: [u8; 4]| {
        verify_image(&sys_image, sys_state);
        verify_image(&data_image, data_state);
    };
    let machine_hw = || {
        let list = check(cli(&["list"]));
        let entry = list.as_array().unwrap().iter().find(|m| m["id"] == id).unwrap();
        (entry["config"]["cpus"].as_u64().unwrap(), entry["config"]["memory_mib"].as_u64().unwrap())
    };

    verify_both([31, 2, 23, 24], [10, 0, 50, 60]);
    assert_eq!(machine_hw(), (2, 1024));

    check(cli(&["snapshot", id, "restore", "Root", "--confirm"]));
    verify_both([1, 2, 3, 4], [10, 0, 30, 40]);
    assert_eq!(machine_hw(), (1, 512));

    check(cli(&["snapshot", id, "restore", "BranchA", "--confirm"]));
    verify_both([1, 0, 13, 4], [10, 20, 30, 0]);
    assert_eq!(machine_hw(), (2, 768));

    check(cli(&["snapshot", id, "restore", "BranchB", "--confirm"]));
    verify_both([1, 2, 23, 24], [10, 0, 50, 40]);
    assert_eq!(machine_hw(), (4, 2048));

    for (name, bytes) in files {
        assert_eq!(fs::read(dir.join(name)).unwrap(), bytes);
    }
    assert_eq!(fs::read_to_string(path).unwrap(), xml);
}

#[derive(Clone, Copy)]
enum VmdkGrain {
    Unallocated,
    Zeroed,
    Data(u8),
}

#[allow(clippy::too_many_arguments)]
fn vmdk_sparse(
    capacity_sectors: u64,
    grain_sectors: u64,
    cid: u32,
    parent_cid: u32,
    image_uuid: &str,
    parent_uuid: Option<&str>,
    parent_hint: Option<&str>,
    zeroed_flag: bool,
    grains: &[VmdkGrain],
) -> Vec<u8> {
    const SECTOR: usize = 512;
    const GT_ENTRIES: usize = 512;
    const GT_SECTORS: u64 = 4;
    let num_grains = capacity_sectors.div_ceil(grain_sectors) as usize;
    assert_eq!(grains.len(), num_grains);
    let gd_entries = num_grains.div_ceil(GT_ENTRIES);
    let gd_sectors = (gd_entries * 4).div_ceil(SECTOR) as u64;
    let desc_offset = 1u64;
    let desc_sectors = 2u64;
    let gd_offset = desc_offset + desc_sectors;
    let mut next_sector = gd_offset + gd_sectors;

    let mut gt_sectors = vec![0u32; gd_entries];
    for (gt_idx, slot) in gt_sectors.iter_mut().enumerate() {
        let start = gt_idx * GT_ENTRIES;
        let end = (start + GT_ENTRIES).min(num_grains);
        if grains[start..end].iter().any(|g| !matches!(g, VmdkGrain::Unallocated)) {
            *slot = next_sector as u32;
            next_sector += GT_SECTORS;
        }
    }
    let over_head = next_sector;

    let mut desc = format!(
        "# Disk DescriptorFile\nversion=1\nCID={cid:08x}\nparentCID={parent_cid:08x}\ncreateType=\"monolithicSparse\"\n"
    );
    if let Some(hint) = parent_hint {
        desc.push_str(&format!("parentFileNameHint=\"{hint}\"\n"));
    }
    desc.push_str(&format!("RW {capacity_sectors} SPARSE \"disk.vmdk\"\n"));
    desc.push_str(&format!("ddb.uuid.image=\"{image_uuid}\"\n"));
    if let Some(p) = parent_uuid {
        desc.push_str(&format!("ddb.uuid.parent=\"{p}\"\n"));
    }

    let mut data = vec![0u8; over_head as usize * SECTOR];
    let h = &mut data[..SECTOR];
    let version: u32 = if zeroed_flag { 2 } else { 1 };
    let flags: u32 = if zeroed_flag { 0x5 } else { 0x1 };
    h[..4].copy_from_slice(b"KDMV");
    h[4..8].copy_from_slice(&version.to_le_bytes());
    h[8..12].copy_from_slice(&flags.to_le_bytes());
    h[12..20].copy_from_slice(&capacity_sectors.to_le_bytes());
    h[20..28].copy_from_slice(&grain_sectors.to_le_bytes());
    h[28..36].copy_from_slice(&desc_offset.to_le_bytes());
    h[36..44].copy_from_slice(&desc_sectors.to_le_bytes());
    h[44..48].copy_from_slice(&(GT_ENTRIES as u32).to_le_bytes());
    h[56..64].copy_from_slice(&gd_offset.to_le_bytes());
    h[64..72].copy_from_slice(&over_head.to_le_bytes());
    h[73..77].copy_from_slice(b"\n \r\n");

    data[desc_offset as usize * SECTOR..][..desc.len()].copy_from_slice(desc.as_bytes());
    for (i, &gt_sector) in gt_sectors.iter().enumerate() {
        data[gd_offset as usize * SECTOR + i * 4..][..4].copy_from_slice(&gt_sector.to_le_bytes());
    }

    let grain_bytes = grain_sectors as usize * SECTOR;
    for (gt_idx, &gt_sector) in gt_sectors.iter().enumerate() {
        if gt_sector == 0 {
            continue;
        }
        let gt_off = gt_sector as usize * SECTOR;
        let start = gt_idx * GT_ENTRIES;
        let end = (start + GT_ENTRIES).min(num_grains);
        for (local, g) in grains[start..end].iter().enumerate() {
            let gte: u32 = match *g {
                VmdkGrain::Unallocated => 0,
                VmdkGrain::Zeroed => 1,
                VmdkGrain::Data(fill) => {
                    let sector = (data.len() / SECTOR) as u32;
                    data.extend(std::iter::repeat_n(fill, grain_bytes));
                    sector
                }
            };
            data[gt_off + local * 4..][..4].copy_from_slice(&gte.to_le_bytes());
        }
    }
    data
}

#[test]
fn multi_disk_branched_vmdk_cold_import_restores_every_disk_branch_and_ignores_hints() {
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        eprintln!("qemu-img is not installed; VMDK multi-disk checkpoint fixture unavailable");
        return;
    }

    const S_ROOT: &str = "10000000-0000-0000-0000-000000000801";
    const S_A: &str = "10000000-0000-0000-0000-000000000802";
    const S_B: &str = "10000000-0000-0000-0000-000000000803";
    const S_CUR: &str = "10000000-0000-0000-0000-000000000804";

    const D_ROOT: &str = "20000000-0000-0000-0000-000000000901";
    const D_A: &str = "20000000-0000-0000-0000-000000000902";
    const D_B: &str = "20000000-0000-0000-0000-000000000903";
    const D_CUR: &str = "20000000-0000-0000-0000-000000000904";

    const SNAP_ROOT: &str = "30000000-0000-0000-0000-000000000a01";
    const SNAP_A: &str = "30000000-0000-0000-0000-000000000a02";
    const SNAP_B: &str = "30000000-0000-0000-0000-000000000a03";

    let host_cpus = std::thread::available_parallelism().map(usize::from).unwrap_or(1);
    let cpus_cur = host_cpus.min(2) as u64;
    let cpus_a = host_cpus.min(2) as u64;
    let cpus_b = host_cpus.min(4) as u64;

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let path = dir.join("vmdk-multi.vbox");
    let library = dir.join("lab.json");
    fs::create_dir(dir.join("Snapshots")).unwrap();

    // 32 sectors (16 KiB) per disk = four 4 KiB blocks.
    // System disk: 8-sector grains; BranchA explicitly zeros grain 1 via GTE=1.
    // Data disk: 16-sector base grains + 8-sector child grains + hostile parentFileNameHint.
    let files = [
        (
            "sys.vmdk",
            vmdk_sparse(
                32,
                8,
                0x1001_0001,
                0xffff_ffff,
                S_ROOT,
                Some("00000000-0000-0000-0000-000000000000"),
                None,
                false,
                &[VmdkGrain::Data(1), VmdkGrain::Data(2), VmdkGrain::Data(3), VmdkGrain::Data(4)],
            ),
        ),
        (
            "Snapshots/sys-a.vmdk",
            vmdk_sparse(
                32,
                8,
                0x1001_0002,
                0x1001_0001,
                S_A,
                Some(S_ROOT),
                Some("../escape-a.vmdk"),
                true,
                &[VmdkGrain::Unallocated, VmdkGrain::Zeroed, VmdkGrain::Data(13), VmdkGrain::Unallocated],
            ),
        ),
        (
            "Snapshots/sys-b.vmdk",
            vmdk_sparse(
                32,
                8,
                0x1001_0003,
                0x1001_0001,
                S_B,
                Some(S_ROOT),
                Some("/etc/hosts"),
                false,
                &[VmdkGrain::Unallocated, VmdkGrain::Unallocated, VmdkGrain::Data(23), VmdkGrain::Data(24)],
            ),
        ),
        (
            "Snapshots/sys-cur.vmdk",
            vmdk_sparse(
                32,
                8,
                0x1001_0004,
                0x1001_0003,
                S_CUR,
                Some(S_B),
                Some("sys-b.vmdk"),
                false,
                &[VmdkGrain::Data(31), VmdkGrain::Unallocated, VmdkGrain::Unallocated, VmdkGrain::Unallocated],
            ),
        ),
        (
            "data.vmdk",
            vmdk_sparse(
                32,
                16,
                0x2002_0001,
                0xffff_ffff,
                D_ROOT,
                None,
                None,
                false,
                &[VmdkGrain::Data(10), VmdkGrain::Data(30)],
            ),
        ),
        (
            "Snapshots/data-a.vmdk",
            vmdk_sparse(
                32,
                8,
                0x2002_0002,
                0x2002_0001,
                D_A,
                Some(D_ROOT),
                Some("../escape-data.vmdk"),
                true,
                &[VmdkGrain::Unallocated, VmdkGrain::Data(20), VmdkGrain::Unallocated, VmdkGrain::Zeroed],
            ),
        ),
        (
            "Snapshots/data-b.vmdk",
            vmdk_sparse(
                32,
                8,
                0x2002_0003,
                0x2002_0001,
                D_B,
                Some(D_ROOT),
                Some("data.vmdk"),
                false,
                &[VmdkGrain::Unallocated, VmdkGrain::Unallocated, VmdkGrain::Data(50), VmdkGrain::Unallocated],
            ),
        ),
        (
            "Snapshots/data-cur.vmdk",
            vmdk_sparse(
                32,
                8,
                0x2002_0004,
                0x2002_0003,
                D_CUR,
                Some(D_B),
                Some("data-b.vmdk"),
                false,
                &[VmdkGrain::Unallocated, VmdkGrain::Unallocated, VmdkGrain::Unallocated, VmdkGrain::Data(60)],
            ),
        ),
    ];
    for (name, bytes) in &files {
        fs::write(dir.join(name), bytes).unwrap();
    }

    let attach = |sys, data| {
        format!(
            r#"<StorageControllers><StorageController name="SATA"><AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{{{sys}}}"/></AttachedDevice><AttachedDevice type="HardDisk" port="1" device="0"><Image uuid="{{{data}}}"/></AttachedDevice></StorageController></StorageControllers>"#
        )
    };
    let hw = |cpus: u64, ram: u64| {
        format!(
            r#"<Platform architecture="x86"><CPU count="{cpus}"/></Platform><Hardware><Memory RAMSize="{ram}"/></Hardware>"#
        )
    };
    let xml = format!(
        r#"<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="VMDK Multi" currentSnapshot="{{{SNAP_B}}}"><MediaRegistry><HardDisks><HardDisk uuid="{{{S_ROOT}}}" location="sys.vmdk" format="VMDK"><HardDisk uuid="{{{S_A}}}" location="Snapshots/sys-a.vmdk" format="VMDK"/><HardDisk uuid="{{{S_B}}}" location="Snapshots/sys-b.vmdk" format="VMDK"><HardDisk uuid="{{{S_CUR}}}" location="Snapshots/sys-cur.vmdk" format="VMDK"/></HardDisk></HardDisk><HardDisk uuid="{{{D_ROOT}}}" location="data.vmdk" format="VMDK"><HardDisk uuid="{{{D_A}}}" location="Snapshots/data-a.vmdk" format="VMDK"/><HardDisk uuid="{{{D_B}}}" location="Snapshots/data-b.vmdk" format="VMDK"><HardDisk uuid="{{{D_CUR}}}" location="Snapshots/data-cur.vmdk" format="VMDK"/></HardDisk></HardDisk></HardDisks></MediaRegistry>{}{}<Snapshot name="Root" uuid="{{{SNAP_ROOT}}}">{}{}<Snapshots><Snapshot name="BranchA" uuid="{{{SNAP_A}}}">{}{}</Snapshot><Snapshot name="BranchB" uuid="{{{SNAP_B}}}">{}{}</Snapshot></Snapshots></Snapshot></Machine></VirtualBox>"#,
        hw(cpus_cur, 1024),
        attach(S_CUR, D_CUR),
        hw(1, 512),
        attach(S_ROOT, D_ROOT),
        hw(cpus_a, 768),
        attach(S_A, D_A),
        hw(cpus_b, 2048),
        attach(S_B, D_B),
    );
    fs::write(&path, &xml).unwrap();
    let cli = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    let inspected = check(cli(&["inspect", path.to_str().unwrap()]));
    assert_eq!(inspected["disk_bytes"], 32 * 512);
    assert_eq!(inspected["data_disk_bytes"], serde_json::json!([32 * 512]));
    assert_eq!(inspected["snapshot_names"], serde_json::json!(["Root", "BranchA", "BranchB"]));

    let imported =
        check(cli(&["import-virtualbox", path.to_str().unwrap(), "--architecture", "x86_64", "--trust-source"]));
    let id = imported["id"].as_str().unwrap();
    let data_id = imported["machine"]["data_disks"][0]["id"].as_str().unwrap();
    let folder = dir.join("lab.json.machines").join(id);
    let sys_image = folder.join("disk.qcow2");
    let data_image = folder.join(format!("data-{data_id}.qcow2"));

    let verify_image = |image: &Path, blocks: [u8; 4]| {
        let expected = dir.join("expected.raw");
        fs::write(&expected, blocks.into_iter().flat_map(|n| [n; 4096]).collect::<Vec<_>>()).unwrap();
        let output = std::process::Command::new("qemu-img")
            .args(["compare", "-q", "-f", "raw", "-F", "qcow2"])
            .arg(&expected)
            .arg(image)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}: {}", image.display(), String::from_utf8_lossy(&output.stderr));
    };
    let verify_both = |sys_state: [u8; 4], data_state: [u8; 4]| {
        verify_image(&sys_image, sys_state);
        verify_image(&data_image, data_state);
    };
    let machine_hw = || {
        let list = check(cli(&["list"]));
        let entry = list.as_array().unwrap().iter().find(|m| m["id"] == id).unwrap();
        (entry["config"]["cpus"].as_u64().unwrap(), entry["config"]["memory_mib"].as_u64().unwrap())
    };

    verify_both([31, 2, 23, 24], [10, 10, 50, 60]);
    assert_eq!(machine_hw(), (cpus_cur, 1024));

    check(cli(&["snapshot", id, "restore", "Root", "--confirm"]));
    verify_both([1, 2, 3, 4], [10, 10, 30, 30]);
    assert_eq!(machine_hw(), (1, 512));

    check(cli(&["snapshot", id, "restore", "BranchA", "--confirm"]));
    verify_both([1, 0, 13, 4], [10, 20, 30, 0]);
    assert_eq!(machine_hw(), (cpus_a, 768));

    check(cli(&["snapshot", id, "restore", "BranchB", "--confirm"]));
    verify_both([1, 2, 23, 24], [10, 10, 50, 30]);
    assert_eq!(machine_hw(), (cpus_b, 2048));

    for (name, bytes) in files {
        assert_eq!(fs::read(dir.join(name)).unwrap(), bytes);
    }
    assert_eq!(fs::read_to_string(path).unwrap(), xml);
}

fn restrict(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}
