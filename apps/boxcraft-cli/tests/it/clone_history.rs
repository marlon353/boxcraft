//! End-to-end CLI tests for multi-disk current-state and `--with-snapshots` full-history clones.
use super::boxcraft;
use serde_json::Value;
use std::{fs, path::Path, process::Output};

fn check(output: Output) -> Value {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn stamp_qcow2(image: &Path, byte: u8, dir: &Path) {
    let raw = dir.join("pattern.raw");
    fs::write(&raw, [byte; 512]).unwrap();
    let out = std::process::Command::new("qemu-img")
        .args(["convert", "-n", "-f", "raw", "-O", "qcow2"])
        .arg(&raw)
        .arg(image)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

fn verify_qcow2_first_sector(image: &Path, expected_byte: u8, dir: &Path) {
    let raw = dir.join("check.raw");
    let _ = fs::remove_file(&raw);
    let out = std::process::Command::new("qemu-img")
        .args(["convert", "-f", "qcow2", "-O", "raw"])
        .arg(image)
        .arg(&raw)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let mut file = fs::File::open(&raw).unwrap();
    let mut sector = [0u8; 512];
    std::io::Read::read_exact(&mut file, &mut sector).unwrap();
    assert_eq!(sector, [expected_byte; 512], "unexpected sector contents in {}", image.display());
}

#[test]
fn multi_disk_current_and_full_history_clones_stay_independent_and_restore_branches() {
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        eprintln!("qemu-img is not installed; clone history fixture unavailable");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let library = dir.join("lab.json");
    let cli = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    // Create a BIOS machine with 1 system disk + 1 data disk, forwards, and branched offline checkpoints.
    let created = check(cli(&[
        "create",
        "Origin",
        "--architecture",
        "x86_64",
        "--firmware",
        "bios",
        "--cpus",
        "1",
        "--memory-mib",
        "512",
        "--disk-gib",
        "1",
    ]));
    let id = created["id"].as_str().unwrap();
    check(cli(&["disk", id, "--engine", "qemu"]));
    let added = check(cli(&["data-disk", id, "--add", "1"]));
    let data_id = added["data_disks"][0]["id"].as_str().unwrap();
    check(cli(&["forward", id, "--rule", "tcp:2222:22"]));

    let origin_folder = dir.join("lab.json.machines").join(id);
    let origin_sys = origin_folder.join("disk.qcow2");
    let origin_data = origin_folder.join(format!("data-{data_id}.qcow2"));

    // State 1 (Root): sys=0x11, data=0xa1, 1 CPU / 512 MiB.
    stamp_qcow2(&origin_sys, 0x11, dir);
    stamp_qcow2(&origin_data, 0xa1, dir);
    check(cli(&["snapshot", id, "create", "Root"]));
    check(cli(&["snapshot", id, "describe", "Root", "--description", "Base install"]));

    let host_cpus = std::thread::available_parallelism().map(usize::from).unwrap_or(1);
    let cpus_a = host_cpus.min(2).to_string();
    let cpus_b = host_cpus.min(3).to_string();
    let cpus_a_u64 = host_cpus.min(2) as u64;
    let cpus_b_u64 = host_cpus.min(3) as u64;

    // BranchA: sys=0x22, data=0xa2, capped CPUs / 1024 MiB.
    check(cli(&["edit", id, "--cpus", &cpus_a, "--memory-mib", "1024"]));
    stamp_qcow2(&origin_sys, 0x22, dir);
    stamp_qcow2(&origin_data, 0xa2, dir);
    check(cli(&["snapshot", id, "create", "BranchA"]));

    // Branch back to Root -> BranchB: sys=0x33, data=0xa3, capped CPUs / 1536 MiB.
    check(cli(&["snapshot", id, "restore", "Root", "--confirm"]));
    check(cli(&["edit", id, "--cpus", &cpus_b, "--memory-mib", "1536"]));
    stamp_qcow2(&origin_sys, 0x33, dir);
    stamp_qcow2(&origin_data, 0xa3, dir);
    check(cli(&["snapshot", id, "create", "BranchB"]));

    // Working tip on top of BranchB: sys=0x44, data=0xa4.
    stamp_qcow2(&origin_sys, 0x44, dir);
    stamp_qcow2(&origin_data, 0xa4, dir);

    // 1. Default current-state clone copies BOTH disks with fresh IDs, clears forwards, drops snapshots.
    let current = check(cli(&["clone", id, "Current Copy"]));
    let cur_id = current["id"].as_str().unwrap();
    let cur_data_id = current["data_disks"][0]["id"].as_str().unwrap();
    assert_ne!(cur_id, id);
    assert_ne!(current["disk"]["id"], created["disk"]["id"]);
    assert_ne!(cur_data_id, data_id);
    assert!(current.get("forwards").is_none());
    assert!(current.get("shares").is_none());
    let cur_tree = check(cli(&["snapshot", cur_id, "list"]));
    assert_eq!(cur_tree["tree"], serde_json::json!([]));
    let cur_folder = dir.join("lab.json.machines").join(cur_id);
    verify_qcow2_first_sector(&cur_folder.join("disk.qcow2"), 0x44, dir);
    verify_qcow2_first_sector(&cur_folder.join(format!("data-{cur_data_id}.qcow2")), 0xa4, dir);

    // 2. Full-history clone copies BOTH disks, branched snapshot DAG, descriptions, and remapped metadata.
    let hist = check(cli(&["clone", id, "History Copy", "--with-snapshots"]));
    let hist_id = hist["id"].as_str().unwrap();
    let hist_data_id = hist["data_disks"][0]["id"].as_str().unwrap();
    assert_ne!(hist_id, id);
    assert_ne!(hist_data_id, data_id);
    assert!(hist.get("forwards").is_none());
    assert!(hist.get("shares").is_none());

    let hist_folder = dir.join("lab.json.machines").join(hist_id);
    let hist_sys = hist_folder.join("disk.qcow2");
    let hist_data = hist_folder.join(format!("data-{hist_data_id}.qcow2"));
    verify_qcow2_first_sector(&hist_sys, 0x44, dir);
    verify_qcow2_first_sector(&hist_data, 0xa4, dir);

    let hist_tree = check(cli(&["snapshot", hist_id, "list"]));
    assert_eq!(hist_tree["current"]["parent"], "BranchB");
    let nodes = hist_tree["tree"].as_array().unwrap();
    let node = |name: &str| nodes.iter().find(|n| n["name"] == name).unwrap();
    assert_eq!(node("Root")["parent"], Value::Null);
    assert_eq!(node("Root")["description"], "Base install");
    assert_eq!(node("BranchA")["parent"], "Root");
    assert_eq!(node("BranchB")["parent"], "Root");

    // Delete the original machine AND its files first to prove the full-history clone is 100% independent.
    check(cli(&["remove", id, "--delete-files", "--confirm"]));
    assert!(!origin_folder.exists());

    let hist_hw = || {
        let list = check(cli(&["list"]));
        let entry = list.as_array().unwrap().iter().find(|m| m["id"] == hist_id).unwrap();
        (entry["config"]["cpus"].as_u64().unwrap(), entry["config"]["memory_mib"].as_u64().unwrap())
    };

    // Restoring every branch on the independent clone updates BOTH disks and historical CPU/RAM!
    check(cli(&["snapshot", hist_id, "restore", "Root", "--confirm"]));
    verify_qcow2_first_sector(&hist_sys, 0x11, dir);
    verify_qcow2_first_sector(&hist_data, 0xa1, dir);
    assert_eq!(hist_hw(), (1, 512));

    check(cli(&["snapshot", hist_id, "restore", "BranchA", "--confirm"]));
    verify_qcow2_first_sector(&hist_sys, 0x22, dir);
    verify_qcow2_first_sector(&hist_data, 0xa2, dir);
    assert_eq!(hist_hw(), (cpus_a_u64, 1024));

    check(cli(&["snapshot", hist_id, "restore", "BranchB", "--confirm"]));
    verify_qcow2_first_sector(&hist_sys, 0x33, dir);
    verify_qcow2_first_sector(&hist_data, 0xa3, dir);
    assert_eq!(hist_hw(), (cpus_b_u64, 1536));

    // Creating a new snapshot on the clone works cleanly on top of the cloned tree.
    check(cli(&["snapshot", hist_id, "create", "AfterClone"]));
    let after = check(cli(&["snapshot", hist_id, "list"]));
    assert_eq!(after["current"]["parent"], "AfterClone");
}

#[test]
fn uefi_full_history_clone_copies_and_restores_saved_variables_independently() {
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        return;
    }
    let arch = if cfg!(all(target_os = "macos", target_arch = "aarch64")) { "aarch64" } else { "x86_64" };
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let library = dir.join("lab.json");
    let cli = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    let created = check(cli(&[
        "create",
        "UefiOrigin",
        "--architecture",
        arch,
        "--firmware",
        "uefi",
        "--cpus",
        "1",
        "--memory-mib",
        "512",
        "--disk-gib",
        "1",
    ]));
    let id = created["id"].as_str().unwrap();
    let alloc = cli(&["disk", id, "--engine", "qemu"]);
    if !alloc.status.success() {
        let stderr = String::from_utf8_lossy(&alloc.stderr);
        if !required && (stderr.contains("firmware") || stderr.contains("QEMU")) {
            eprintln!("UEFI firmware unavailable: {stderr}");
            return;
        }
        panic!("UEFI disk allocation failed: {stderr}");
    }

    let origin_folder = dir.join("lab.json.machines").join(id);
    let origin_vars = origin_folder.join("vars.fd");
    let mut vars_v1 = fs::read(&origin_vars).unwrap();
    vars_v1[0] ^= 0x5a;
    fs::write(&origin_vars, &vars_v1).unwrap();
    check(cli(&["snapshot", id, "create", "Snap1"]));

    let mut vars_v2 = vars_v1.clone();
    vars_v2[0] ^= 0xff;
    fs::write(&origin_vars, &vars_v2).unwrap();

    let hist = check(cli(&["clone", id, "UefiHistory", "--with-snapshots"]));
    let hist_id = hist["id"].as_str().unwrap();
    let hist_folder = dir.join("lab.json.machines").join(hist_id);
    let hist_vars = hist_folder.join("vars.fd");
    assert_eq!(fs::read(&hist_vars).unwrap(), vars_v2);

    // Restoring Snap1 on the clone puts back vars_v1 while leaving the source untouched.
    check(cli(&["snapshot", hist_id, "restore", "Snap1", "--confirm"]));
    assert_eq!(fs::read(&hist_vars).unwrap(), vars_v1);
    assert_eq!(fs::read(&origin_vars).unwrap(), vars_v2);
}
