use boxcraft_engine::{Architecture, Definition, Disk, Firmware, MachineId, Manager};
use std::fs;

#[test]
fn v1_records_migrate_only_on_successful_mutation() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("old.json");
    let old = r#"{"version":1,"library":{"machines":[{"id":"65bc9389-4bac-427e-a76d-d568e72a105e","config":{"name":"Legacy","guest":"Linux","cpus":1,"memory_mib":2048,"disk_gib":30,"network":"disconnected"}}]}}"#;
    fs::write(&path, old).unwrap();
    let mut manager = Manager::open(Some(path.clone())).unwrap();
    let machine = manager.machines()[0].clone();
    assert!(machine.disk.is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), old);
    manager.update(machine.id, machine.config.clone()).unwrap();
    assert!(fs::read_to_string(&path).unwrap().contains("\"version\": 2"));
    manager.reload().unwrap();
    assert_eq!(manager.machines(), &[machine]);
}

#[test]
fn disk_size_and_boot_profile_cannot_drift() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("lab.json");
    let mut manager = Manager::open(Some(path)).unwrap();
    let id = manager
        .create(Definition {
            name: "lab".into(),
            architecture: Architecture::X86_64,
            firmware: Firmware::Bios,
            ..Default::default()
        })
        .unwrap();
    let disk = Disk { id: MachineId::new_v4(), gib: 30, firmware: Firmware::Bios, architecture: Architecture::X86_64 };
    let mut m = manager.get(id).unwrap().clone();
    m.disk = Some(disk);
    assert!(m.validate_disk().is_ok());
    m.config.disk_gib = 31;
    assert!(m.validate_disk().is_err());
    m.config.disk_gib = 30;
    m.config.architecture = Architecture::X86;
    assert!(m.validate_disk().is_err());
}

/// A live session holds no disk lease, and its status request can fail while another client uses it.
/// Neither may let a client forget or edit the machine. The session here is what QEMU leaves beside
/// the machine folders: its identity, and the pid of a process that carries its name.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn a_machine_is_not_forgotten_while_its_live_session_runs_with_or_without_a_disk() {
    use std::os::unix::fs::DirBuilderExt;
    let tmp = tempfile::tempdir().unwrap();
    let mut manager = Manager::open(Some(tmp.path().join("lab.json"))).unwrap();
    let config = |name: &str| Definition {
        name: name.into(),
        disk_gib: 1,
        architecture: Architecture::Aarch64,
        firmware: Firmware::Uefi,
        ..Default::default()
    };
    let (plain, disk) = (manager.create(config("plain")).unwrap(), manager.create(config("disk")).unwrap());
    manager.allocate_disk(disk).unwrap();
    for id in [plain, disk] {
        let live = manager.disk_dir(id).unwrap().with_file_name(format!("{id}.live"));
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&live).unwrap();
        let mut session = std::process::Command::new("/bin/sh")
            .args(["-c", "read line", &format!("BoxCraft-{id}")])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        fs::write(
            live.join("runtime.json"),
            format!(r#"{{"id":"{id}","token":"{id}","guided":false,"optical":false,"live":true}}"#),
        )
        .unwrap();
        fs::write(live.join("qemu.pid"), session.id().to_string()).unwrap();
        // No control socket answers, as while another client holds the channel.
        assert!(manager.machine_state(id).is_err());
        assert!(manager.is_running(id));
        let refused = manager.remove(id).unwrap_err().to_string();
        assert!(refused.contains("is running"), "{refused}");
        assert!(manager.set_shares(id, Vec::new()).is_err());
        // What only organizes the list changes while it runs, from the JSON configuration as from an edit.
        let mut json: serde_json::Value = serde_json::from_str(&manager.raw_config(id).unwrap()).unwrap();
        json["config"]["notes"] = "lab".into();
        manager.set_raw_config(id, &json.to_string()).unwrap();
        let mut grouped = manager.get(id).unwrap().config.clone();
        grouped.group = "lab".into();
        manager.update(id, grouped.clone()).unwrap();
        // Anything else waits for a power-off, by either way in.
        json["config"]["name"] = "renamed".into();
        let refused = manager.set_raw_config(id, &json.to_string()).unwrap_err();
        assert!(refused.contains("running"), "{refused}");
        grouped.cpus += 1;
        assert!(manager.update(id, grouped).unwrap_err().to_string().contains("running"));
        let kept = &manager.get(id).unwrap().config;
        assert!(kept.notes == "lab" && kept.group == "lab" && kept.name != "renamed", "{kept:?}");
        session.kill().unwrap();
        session.wait().unwrap();
        assert!(!manager.is_running(id));
        manager.remove(id).unwrap();
    }
    assert!(manager.machines().is_empty());
}

/// A running disk guest keeps its disk from every other opener, so an operation that asked for the disk
/// before the machine's state failed with the disk layer's reason and no advice. The second client's lease
/// here stands for the running QEMU's hold on the image, and the session is what QEMU leaves in the folder.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn a_running_disk_guest_is_named_as_the_reason_before_its_disk_is_asked_for() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("lab.json");
    let mut manager = Manager::open(Some(path.clone())).unwrap();
    let id = manager
        .create(Definition {
            name: "busy".into(),
            disk_gib: 1,
            architecture: Architecture::Aarch64,
            firmware: Firmware::Uefi,
            ..Default::default()
        })
        .unwrap();
    manager.allocate_disk(id).unwrap();
    if manager.disk_engine(id) != Some(boxcraft_engine::DiskEngine::Qemu) {
        eprintln!("skipped: this host made the disk without QEMU, whose session this test stands in for");
        return;
    }
    let dir = manager.disk_dir(id).unwrap();
    let held = Manager::open(Some(path)).unwrap().lease(id).unwrap();
    let busy = manager.lease(id).unwrap_err();
    let mut session = std::process::Command::new("/bin/sh")
        .args(["-c", "read line", &format!("BoxCraft-{id}")])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    fs::write(
        dir.join("runtime.json"),
        format!(r#"{{"id":"{id}","token":"{id}","guided":false,"optical":false,"live":false}}"#),
    )
    .unwrap();
    fs::write(dir.join("qemu.pid"), session.id().to_string()).unwrap();
    assert!(manager.is_running(id));
    let mut edited = manager.get(id).unwrap().config.clone();
    edited.cpus += 1;
    let out = tmp.path().join("out.vmdk");
    let refusals = [
        manager.update(id, edited).unwrap_err().to_string(),
        manager.set_shares(id, Vec::new()).unwrap_err().to_string(),
        manager.clone_machine(id, "copy".into()).unwrap_err(),
        manager.export_disk(id, &out, Default::default()).unwrap_err(),
        manager.remove(id).unwrap_err().to_string(),
        manager.remove_deleting_files(id).unwrap_err(),
    ];
    session.kill().unwrap();
    session.wait().unwrap();
    for refusal in &refusals {
        assert!(!refusal.contains(&busy), "{refusal}");
        assert!(refusal.contains("running") || refusal.contains("Shut down"), "{refusal}");
    }
    assert!(!out.exists());
    assert_eq!(manager.machines().len(), 1);
    drop(held);
    fs::remove_file(dir.join("qemu.pid")).unwrap();
    manager.remove(id).unwrap();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img and qemu-io"]
fn disk_roundtrip_snapshot_and_exclusive_access() {
    use boxcraft_engine::SnapshotAction::*;
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("machines,lab.json");
    let mut owner = Manager::open(Some(path.clone())).unwrap();
    let id = owner.create(Definition { name: "sample".into(), disk_gib: 1, ..Default::default() }).unwrap();
    let old = fs::read(&path).unwrap();
    let disk = owner.allocate_disk(id).unwrap();
    assert!(owner.allocate_disk(id).is_err());
    let mut peer = Manager::open(Some(path.clone())).unwrap();
    let lease = owner.lease(id).unwrap();
    assert!(peer.lease(id).is_err());
    assert!(peer.remove(id).is_err());
    assert!(peer.snapshot(id, "busy", Create).is_err());
    let image = lease.image.clone();
    drop(lease);
    let run = |operation: &str| {
        let result = Command::new("qemu-io").args(["-f", "qcow2", "-c", operation]).arg(&image).output().unwrap();
        assert!(result.status.success(), "{result:?}");
    };
    run("write -P 0x55 0 512");
    owner.snapshot(id, "Before", Create).unwrap();
    assert!(owner.snapshot(id, "Before", Create).is_err());
    assert_eq!(owner.snapshots(id).unwrap(), vec!["Before"]);
    run("write -P 0xaa 0 512");
    owner.snapshot(id, "Other", Create).unwrap();
    assert!(owner.rename_snapshot(id, "Before", "Other").is_err());
    assert!(owner.rename_snapshot(id, "Missing", "Golden").is_err());
    assert!(owner.rename_snapshot(id, "Before", "bad:name").is_err());
    owner.rename_snapshot(id, "Before", "Golden").unwrap();
    assert_eq!(owner.snapshots(id).unwrap(), vec!["Other", "Golden"]);
    run("read -P 0xaa 0 512"); // the current disk is untouched
    owner.snapshot(id, "Other", Delete).unwrap();
    owner.rename_snapshot(id, "Golden", "Before").unwrap();
    owner.snapshot(id, "Before", Restore).unwrap();
    run("read -P 0x55 0 512");
    owner.snapshot(id, "Before", Delete).unwrap();
    assert!(owner.snapshots(id).unwrap().is_empty());
    fs::write(path, old).unwrap(); // Crash window after directory publication.
    assert!(owner.lease(id).is_err());
    owner.reload().unwrap();
    assert!(owner.allocate_disk(id).is_err());
    assert_eq!(owner.recover_disk(id).unwrap(), disk);
    owner.remove(id).unwrap();
    run("read -P 0x55 0 512");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img"]
fn automatic_snapshots_prune_only_older_automatic_ones() {
    use boxcraft_engine::SnapshotAction::Create;
    let tmp = tempfile::tempdir().unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("lab.json"))).unwrap();
    let id = owner
        .create(Definition { name: "sample".into(), disk_gib: 1, firmware: Firmware::Bios, ..Default::default() })
        .unwrap();
    owner.allocate_disk(id).unwrap();
    owner.set_auto_snapshots(id, 2).unwrap();
    assert!(owner.set_auto_snapshots(id, 33).is_err());
    owner.snapshot(id, "Mine", Create).unwrap();
    assert!(owner.snapshot(id, "Auto 2026-01-01 00.00.00", Create).is_err());
    assert!(owner.rename_snapshot(id, "Mine", "Auto 2026-01-01 00.00.00").is_err());
    let auto = |second: u8, keep| {
        owner.lease(id).unwrap().auto_snapshot(&format!("Auto 2026-01-01 00.00.0{second}"), keep).unwrap()
    };
    assert!(auto(1, 2).is_empty());
    assert!(auto(2, 2).is_empty());
    owner.rename_snapshot(id, "Auto 2026-01-01 00.00.01", "Kept by me").unwrap();
    assert!(auto(3, 2).is_empty());
    assert_eq!(auto(4, 2), ["Auto 2026-01-01 00.00.02"]);
    assert!(owner.lease(id).unwrap().auto_snapshot("Auto 2026-01-01 00.00.04", 2).is_err());
    assert_eq!(auto(5, 1), ["Auto 2026-01-01 00.00.03", "Auto 2026-01-01 00.00.04"]);
    assert_eq!(owner.snapshots(id).unwrap(), ["Mine", "Kept by me", "Auto 2026-01-01 00.00.05"]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img"]
fn a_refused_start_leaves_the_automatic_snapshots_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("lab.json"))).unwrap();
    let id = owner
        .create(Definition { name: "sample".into(), disk_gib: 1, firmware: Firmware::Bios, ..Default::default() })
        .unwrap();
    owner.allocate_disk(id).unwrap();
    owner.set_auto_snapshots(id, 1).unwrap();
    owner.lease(id).unwrap().auto_snapshot("Auto 2026-01-01 00.00.01", 1).unwrap();
    let disc = tmp.path().join("saved.iso");
    fs::write(&disc, vec![0; 65_536]).unwrap();
    owner.set_optical(id, Some(&disc)).unwrap();
    fs::remove_file(&disc).unwrap();
    // The one snapshot kept holds the disk before the last session. Trying again must not replace it.
    assert!(owner.start(id, None, &Default::default()).err().unwrap().contains("saved.iso"));
    assert_eq!(owner.snapshots(id).unwrap(), ["Auto 2026-01-01 00.00.01"]);
    owner.set_optical(id, None).unwrap();
    let unplugged = boxcraft_engine::Passthrough { usb: Some("usb:255:255".into()), ..Default::default() };
    assert!(owner.start(id, None, &unplugged).is_err());
    assert_eq!(owner.snapshots(id).unwrap(), ["Auto 2026-01-01 00.00.01"]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img"]
fn removing_with_files_deletes_only_owned_data_and_refuses_what_is_not_boxcrafts() {
    use boxcraft_engine::{DiskRemoval, SnapshotAction};
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let library = tmp.path().join("lab.json");
    let mut mgr = Manager::open(Some(library.clone())).unwrap();
    let existing = mgr
        .create(Definition { name: "Keep disk".into(), disk_gib: 1, memory_mib: 512, ..Default::default() })
        .unwrap();
    mgr.allocate_disk(existing).unwrap();
    let keep_dir = mgr.disk_dir(existing).unwrap();
    mgr.remove(existing).unwrap();
    assert!(keep_dir.join("disk.qcow2").is_file());

    let id = mgr
        .create(Definition { name: "Delete disk".into(), disk_gib: 1, memory_mib: 512, ..Default::default() })
        .unwrap();
    mgr.allocate_disk(id).unwrap();
    mgr.snapshot(id, "Baseline", SnapshotAction::Create).unwrap();
    let dir = mgr.disk_dir(id).unwrap();
    let source = fs::read(dir.join("disk.qcow2")).unwrap();
    let before = fs::read(&library).unwrap();
    let iso = tmp.path().join("untouched.iso");
    fs::write(&iso, b"external media").unwrap();

    let own = Manager::open(Some(library.clone())).unwrap();
    let consumer = own.lease(id).unwrap();
    assert!(mgr.remove_deleting_files(id).is_err());
    drop(consumer);
    fs::write(dir.join("qemu.pid"), b"9999999").unwrap();
    assert!(mgr.remove_deleting_files(id).is_err());
    fs::remove_file(dir.join("qemu.pid")).unwrap();
    symlink(&iso, dir.join("install.log")).unwrap();
    assert!(mgr.remove_deleting_files(id).is_err());
    fs::remove_file(dir.join("install.log")).unwrap();

    // A file BoxCraft does not keep there stops the deletion before anything changes and is named.
    fs::write(dir.join("notes.txt"), b"not BoxCraft's").unwrap();
    assert!(mgr.remove_deleting_files(id).unwrap_err().contains("notes.txt"));
    assert_eq!(fs::read(&library).unwrap(), before);
    assert_eq!(fs::read(dir.join("disk.qcow2")).unwrap(), source);
    fs::remove_file(dir.join("notes.txt")).unwrap();
    // A start's own record does not.
    fs::write(dir.join("launch.json"), b"{}").unwrap();
    let result = mgr.remove_deleting_files(id).unwrap();
    assert!(matches!(&result, DiskRemoval::Deleted { path, bytes_freed } if *path == dir && *bytes_freed > 0));
    assert!(mgr.get(id).is_err());
    mgr.reload().unwrap();
    assert!(mgr.get(id).is_err());
    assert!(!dir.exists() && !dir.with_extension("deleting").exists());
    assert!(keep_dir.join("disk.qcow2").is_file());
    assert_eq!(fs::read(&iso).unwrap(), b"external media");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn allocation_rejects_redirected_machine_directories() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("library.json");
    let mut owner = Manager::open(Some(path.clone())).unwrap();
    let id = owner.create(Definition { name: "lab".into(), ..Default::default() }).unwrap();
    let before = fs::read(&path).unwrap();
    let destination = owner.disk_dir(id).unwrap();
    symlink(tmp.path(), destination.parent().unwrap()).unwrap();
    assert!(owner.allocate_disk(id).is_err());
    assert!(!tmp.path().join(id.to_string()).exists());
    assert_eq!(fs::read(path).unwrap(), before);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img and qemu-system-x86_64 with TCG"]
fn detached_qemu_blocks_library_changes_and_snapshots() {
    use boxcraft_engine::SnapshotAction::{Create, Restore};
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Command, Stdio};
    struct Guard(Child);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("library.json");
    let mut owner = Manager::open(Some(path)).unwrap();
    let id = owner.create(Definition { name: "lab".into(), disk_gib: 1, ..Default::default() }).unwrap();
    owner.allocate_disk(id).unwrap();
    owner.snapshot(id, "original", Create).unwrap();
    let lease = owner.lease(id).unwrap();
    let qemu = Command::new("qemu-system-x86_64")
        .current_dir(&lease.dir)
        .args([
            "-nodefaults",
            "-no-user-config",
            "-machine",
            "none",
            "-accel",
            "tcg",
            "-display",
            "none",
            "-S",
            "-qmp",
            "stdio",
            "-drive",
            "file=disk.qcow2,format=qcow2,if=none,file.locking=on,id=disk",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = Guard(qemu);
    // Hold the startup lease until QEMU owns the write lock, as in the real provider.
    // Probing the image during startup could prevent QEMU from opening it.
    let mut stdout = BufReader::new(child.0.stdout.take().unwrap());
    let mut response = String::new();
    stdout.read_line(&mut response).unwrap();
    assert!(response.contains("\"QMP\""));
    child.0.stdin.as_mut().unwrap().write_all(b"{\"execute\":\"qmp_capabilities\"}\n").unwrap();
    response.clear();
    stdout.read_line(&mut response).unwrap();
    assert!(response.contains("\"return\""));
    drop(lease);
    assert!(child.0.try_wait().unwrap().is_none());
    assert!(owner.lease(id).is_err());
    assert!(owner.snapshot(id, "original", Restore).is_err());
    assert!(owner.clone_machine(id, "Copy".into()).is_err());
    assert!(
        owner
            .update(
                id,
                Definition {
                    name: "edit".into(),
                    disk_gib: 1,
                    firmware: Firmware::Bios,
                    architecture: Architecture::X86_64,
                    ..Default::default()
                }
            )
            .is_err()
    );
    assert!(owner.remove(id).is_err());
    assert!(owner.remove_deleting_files(id).is_err());
    let disk_path = owner.disk_dir(id).unwrap().join("disk.qcow2");
    assert!(disk_path.is_file(), "refused deletion must leave the in-use disk intact");
    drop(child);
    owner.lease(id).unwrap();
    // A damaged image that is not locked by QEMU must still be removable and deletable.
    fs::write(&disk_path, b"corrupt").unwrap();
    let removal = owner.remove_deleting_files(id).unwrap();
    assert!(matches!(removal, boxcraft_engine::DiskRemoval::Deleted { .. }), "{removal:?}");
    assert!(!disk_path.exists());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img and qemu-io"]
fn clone_is_an_independent_copy_of_current_disk_sectors() {
    use boxcraft_engine::SnapshotAction::Create;
    use std::path::Path;
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("library.json");
    let mut owner = Manager::open(Some(path.clone())).unwrap();
    let id = owner.create(Definition { name: "Source".into(), disk_gib: 1, ..Default::default() }).unwrap();
    assert!(owner.clone_machine(id, "Copy".into()).is_err());
    let disk = owner.allocate_disk(id).unwrap();
    let before = fs::read(&path).unwrap();
    assert!(owner.clone_machine(id, "source".into()).is_err());
    let seen = owner.lease(id).unwrap();
    assert!(owner.clone_machine(id, "Copy".into()).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    let original = seen.image.clone();
    drop(seen);
    let run = |image: &Path, operation: &str| {
        let result = Command::new("qemu-io").args(["-f", "qcow2", "-c", operation]).arg(image).output().unwrap();
        assert!(result.status.success(), "{result:?}");
    };
    owner.snapshot(id, "Before", Create).unwrap();
    run(&original, "write -P 0x55 0 512");
    let clone = owner.clone_machine(id, "Copy".into()).unwrap();
    owner.reload().unwrap();
    assert_ne!(id, clone);
    let copied = owner.lease(clone).unwrap();
    assert_ne!(copied.disk.id, disk.id);
    assert!(copied.snapshots().unwrap().is_empty());
    assert_eq!(owner.snapshots(id).unwrap(), vec!["Before"]);
    run(&copied.image, "read -P 0x55 0 512");
    run(&copied.image, "write -P 0x77 0 512");
    run(&original, "read -P 0x55 0 512");
    run(&original, "write -P 0xaa 0 512");
    run(&copied.image, "read -P 0x77 0 512");
    assert_eq!(owner.get(clone).unwrap().config.name, "Copy");
    assert_eq!(owner.get(id).unwrap().config.name, "Source");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img and UEFI firmware BoxCraft can find"]
fn efi_clone_has_a_separate_variable_store() {
    use boxcraft_engine::SnapshotAction::{Create, Restore};
    let tmp = tempfile::tempdir().unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("library.json"))).unwrap();
    let id = owner
        .create(Definition { name: "Source".into(), firmware: Firmware::Uefi, disk_gib: 1, ..Default::default() })
        .unwrap();
    owner.allocate_disk(id).unwrap();
    let source = owner.lease(id).unwrap().efi.unwrap().1;
    let original = fs::read(&source).unwrap();
    owner.snapshot(id, "EFI", Create).unwrap();
    let mut bytes = original.clone();
    bytes[0] ^= 1;
    fs::write(&source, &bytes).unwrap();
    let clone = owner.clone_machine(id, "Copy".into()).unwrap();
    let copy = owner.lease(clone).unwrap().efi.unwrap().1;
    assert_ne!(source, copy);
    assert_eq!(fs::read(&copy).unwrap(), bytes);
    assert!(owner.snapshots(clone).unwrap().is_empty());
    fs::write(&copy, []).unwrap();
    assert_eq!(fs::read(&source).unwrap(), bytes);
    assert!(owner.lease(clone).is_err());
    owner.lease(id).unwrap();
    owner.snapshot(id, "EFI", Restore).unwrap();
    assert_eq!(fs::read(&source).unwrap(), original);
}

#[test]
fn secure_boot_needs_uefi_and_a_machine_without_a_disk_just_saves_it() {
    use boxcraft_engine::SecureBoot;
    let tmp = tempfile::tempdir().unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("library.json"))).unwrap();
    // x86-64, which has BIOS on every host. Native is Arm64 on an Arm64 computer, where BIOS is refused.
    let lab = |firmware| Definition {
        name: "Lab".into(),
        architecture: Architecture::X86_64,
        firmware,
        ..Default::default()
    };
    let id = owner.create(lab(Firmware::Bios)).unwrap();
    assert!(owner.set_secure_boot(id, SecureBoot::Capable, false).unwrap_err().contains("needs UEFI"));
    owner.update(id, lab(Firmware::Uefi)).unwrap();
    // No disk, so no variables file to replace and nothing to confirm.
    owner.set_secure_boot(id, SecureBoot::Enforcing, false).unwrap();
    assert_eq!(owner.get(id).unwrap().config.secure_boot, SecureBoot::Enforcing);
    owner.set_secure_boot(id, SecureBoot::Off, false).unwrap();
    assert!(!fs::read_to_string(tmp.path().join("library.json")).unwrap().contains("secure_boot"));
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img and a Secure Boot firmware descriptor without enrolled keys, as QEMU installs"]
fn a_secure_boot_change_replaces_the_variables_file_only_when_confirmed_and_keeps_the_old_one() {
    use boxcraft_engine::{
        DiskRemoval, SecureBoot,
        SnapshotAction::{Create, Delete},
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("library.json"))).unwrap();
    let uefi = Definition { name: "Source".into(), firmware: Firmware::Uefi, disk_gib: 1, ..Default::default() };
    let id = owner.create(uefi.clone()).unwrap();
    owner.allocate_disk(id).unwrap();
    let dir = owner.disk_dir(id).unwrap();
    let (plain, vars) = owner.lease(id).unwrap().efi.unwrap();
    let template = fs::read(&vars).unwrap();
    // Stands for the boot entries a guest saved.
    let mut written = template.clone();
    written[0] ^= 1;
    fs::write(&vars, &written).unwrap();
    let spec = fs::read(dir.join("spec.json")).unwrap();
    assert!(!String::from_utf8_lossy(&spec).contains("secure_boot"));

    // Neither an ordinary edit nor an unconfirmed request touches the disk.
    let secure = Definition { secure_boot: SecureBoot::Capable, ..uefi.clone() };
    assert!(owner.update(id, secure).unwrap_err().to_string().contains("replaces its UEFI variables file"));
    assert!(owner.set_secure_boot(id, SecureBoot::Capable, false).unwrap_err().contains("boot entries"));
    assert_eq!((fs::read(&vars).unwrap(), fs::read(dir.join("spec.json")).unwrap()), (written.clone(), spec.clone()));
    assert_eq!(owner.get(id).unwrap().config.secure_boot, SecureBoot::Off);

    owner.set_secure_boot(id, SecureBoot::Capable, true).unwrap();
    let lease = owner.lease(id).unwrap();
    let code = lease.efi.clone().unwrap().0;
    assert_eq!(
        (lease.secure_boot, owner.get(id).unwrap().config.secure_boot),
        (SecureBoot::Capable, SecureBoot::Capable)
    );
    assert_ne!(code, plain);
    let kept = dir.join("vars.fd.before-secure-boot");
    assert_eq!(fs::read(&kept).unwrap(), written);
    assert_ne!(fs::read(&vars).unwrap(), written);
    assert_eq!(fs::read(&vars).unwrap().len(), written.len());
    drop(lease);
    Manager::open(Some(tmp.path().join("library.json"))).unwrap().lease(id).unwrap();

    // A clone keeps the build and the variables.
    let clone = owner.clone_machine(id, "Copy".into()).unwrap();
    let copy = owner.lease(clone).unwrap();
    assert_eq!((copy.secure_boot, copy.efi.clone().unwrap().0), (SecureBoot::Capable, code));
    assert_eq!(fs::read(copy.efi.clone().unwrap().1).unwrap(), fs::read(&vars).unwrap());
    assert!(!owner.disk_dir(clone).unwrap().join("vars.fd.before-secure-boot").exists());
    drop(copy);
    // A snapshot keeps variables made for this build, so the build cannot change under it.
    // A combined confirmed update must leave all other fields unchanged when Secure Boot is refused.
    owner.snapshot(id, "EFI", Create).unwrap();
    assert!(owner.set_secure_boot(id, SecureBoot::Off, true).unwrap_err().contains("snapshots"));
    let combined_blocked = Definition {
        name: "Blocked".into(),
        notes: "Should not save".into(),
        secure_boot: SecureBoot::Off,
        ..owner.get(id).unwrap().config.clone()
    };
    assert!(owner.update_with_secure_boot(id, combined_blocked, true).unwrap_err().contains("snapshots"));
    assert_eq!(owner.get(id).unwrap().config.name, "Source");
    assert!(owner.get(id).unwrap().config.notes.is_empty());
    assert_eq!(owner.get(id).unwrap().config.secure_boot, SecureBoot::Capable);
    owner.snapshot(id, "EFI", Delete).unwrap();
    // The sectors still export. The variables file is not part of a disk export.
    owner.export_disk(id, &tmp.path().join("out.vdi"), Default::default()).unwrap();

    // Encryption covers the disk image only, so the change works on an encrypted disk too. Changing back
    // before a start brings the earlier file back, and combined edits commit atomically together.
    owner.set_disk_passphrase(id, None, Some("synthetic passphrase")).unwrap();
    let combined_ok = Definition {
        notes: "Updated with Secure Boot".into(),
        secure_boot: SecureBoot::Off,
        ..owner.get(id).unwrap().config.clone()
    };
    owner.update_with_secure_boot(id, combined_ok, true).unwrap();
    assert_eq!(owner.get(id).unwrap().config.notes, "Updated with Secure Boot");
    assert_eq!(owner.get(id).unwrap().config.secure_boot, SecureBoot::Off);
    assert_eq!(fs::read(&vars).unwrap(), written);
    assert!(!kept.exists() && dir.join("vars.fd.without-keys").is_file());
    assert_eq!(owner.lease(id).unwrap().efi.unwrap().0, plain);
    assert_eq!(fs::read(dir.join("spec.json")).unwrap(), spec);

    // Removing the machine with its files deletes the kept file with the disk.
    assert!(matches!(owner.remove_deleting_files(id).unwrap(), DiskRemoval::Deleted { .. }));
    assert!(!dir.exists());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn stale_request_and_conflicting_files_are_preserved_without_opening_an_image() {
    use std::os::unix::fs::DirBuilderExt;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("inventory.json");
    let mut owner = Manager::open(Some(path.clone())).unwrap();
    let id = owner.create(Definition { name: "Original".into(), ..Default::default() }).unwrap();
    let dir = owner.disk_dir(id).unwrap();
    let mut stale = Manager::open(Some(path.clone())).unwrap();
    owner.update(id, Definition { name: "Renamed".into(), ..Default::default() }).unwrap();
    let before = fs::read(&path).unwrap();
    assert!(stale.allocate_disk(id).is_err());
    assert!(!dir.exists());

    fs::DirBuilder::new().mode(0o700).recursive(true).create(&dir).unwrap();
    let image = dir.join("disk.qcow2");
    fs::write(&image, b"existing file").unwrap();
    assert!(owner.allocate_disk(id).is_err());
    assert!(owner.recover_disk(id).is_err());
    assert_eq!(fs::read(&image).unwrap(), b"existing file");
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn recovery_rejects_an_external_or_backed_image_before_provider_inspection() {
    use std::os::unix::fs::DirBuilderExt;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("inventory.json");
    let mut owner = Manager::open(Some(path.clone())).unwrap();
    let id = owner.create(Definition { name: "Original".into(), ..Default::default() }).unwrap();
    let dir = owner.disk_dir(id).unwrap();
    fs::DirBuilder::new().mode(0o700).recursive(true).create(&dir).unwrap();
    let spec = format!(
        r#"{{"version":1,"machine":"{id}","disk":{{"id":"{}","gib":30,"architecture":"x86_64","firmware":"bios"}},"code":null}}"#,
        MachineId::new_v4()
    );
    fs::write(dir.join("spec.json"), spec).unwrap();
    for (offset, bit) in [(15, 128), (19, 12), (79, 4)] {
        let mut header = [0u8; 104];
        header[..8].copy_from_slice(b"QFI\xfb\x00\x00\x00\x03");
        header[offset] = bit;
        fs::write(dir.join("disk.qcow2"), header).unwrap();
        assert!(owner.recover_disk(id).unwrap_err().contains("standalone QCOW2"));
    }
    assert!(owner.get(id).unwrap().disk.is_none());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img and Linux symlink handling"]
fn failed_inventory_commit_recovers_only_the_published_machine_and_clone() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let path = root.join("lab.json");
    let mut owner = Manager::open(Some(path.clone())).unwrap();
    let source = owner.create(Definition { name: "Source".into(), disk_gib: 1, ..Default::default() }).unwrap();
    owner.allocate_disk(source).unwrap();
    owner.set_forwards(source, vec!["tcp:2222:22".parse().unwrap()]).unwrap();
    let original = owner.get(source).unwrap().clone();
    let target = owner.create(Definition { name: "New".into(), disk_gib: 1, ..Default::default() }).unwrap();
    let before = fs::read(&path).unwrap();

    // Linux can read through exactly 40 symlinks. The pinned craft-atomic
    // resolver refuses to write after following the final link. This forces a
    // real failure *after* both directories are durable, even when run as root.
    let saved = root.join("original.json");
    fs::rename(&path, &saved).unwrap();
    let mut link = path.clone();
    for index in 1..40 {
        let target = root.join(format!("link-{index}"));
        symlink(&target, &link).unwrap();
        link = target;
    }
    symlink(&saved, link).unwrap();
    assert_eq!(fs::read(&path).unwrap(), before);
    let failure = owner.allocate_disk(target).unwrap_err();
    assert!(failure.contains("--recover") && failure.contains(&target.to_string()), "{failure}");
    let failure = owner.clone_machine(source, "Copy".into()).unwrap_err();
    assert!(failure.contains("--recover"), "{failure}");
    let mut clones = fs::read_dir(root.join("lab.json.machines"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|dir| dir.join("clone.pending.json").exists());
    let dir = clones.next().expect("published clone");
    assert!(clones.next().is_none());
    let clone: MachineId = dir.file_name().unwrap().to_str().unwrap().parse().unwrap();
    assert!(failure.contains(&clone.to_string()));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(owner.get(target).unwrap().disk.is_none());
    assert!(owner.get(clone).is_err());
    let image = owner.disk_dir(target).unwrap().join("disk.qcow2");
    let image_before = fs::read(&image).unwrap();
    fs::remove_file(&path).unwrap();
    fs::rename(saved, &path).unwrap();

    // Another writer changes the same target machine and adds a conflicting name before the first client recovers.
    let mut peer = Manager::open(Some(path.clone())).unwrap();
    let mut target_edit = peer.get(target).unwrap().config.clone();
    target_edit.notes = "edited by peer".into();
    peer.update(target, target_edit).unwrap();
    let other = peer.create(Definition { name: "Copy".into(), disk_gib: 1, ..Default::default() }).unwrap();
    let changed = fs::read(&path).unwrap();
    assert!(owner.recover_disk(target).is_err());
    assert!(owner.recover_disk(clone).is_err());
    assert_eq!(fs::read(&path).unwrap(), changed);
    owner.reload().unwrap();
    assert_eq!(owner.get(target).unwrap().config.notes, "edited by peer");
    assert!(owner.allocate_disk(target).is_err());
    assert!(owner.recover_disk(clone).is_err()); // same name as another entry
    assert!(dir.join("clone.pending.json").is_file());
    let marker = fs::read(dir.join("clone.pending.json")).unwrap();
    assert_eq!(fs::read(&path).unwrap(), changed);
    // A foreign diskless entry could also collide on the target UUID. It
    // must never inherit the pending clone, even with the same boot profile.
    let collision = std::str::from_utf8(&changed).unwrap().replace(&other.to_string(), &clone.to_string());
    fs::write(&path, &collision).unwrap();
    owner.reload().unwrap();
    assert!(owner.recover_disk(clone).unwrap_err().contains("already used"));
    assert_eq!(fs::read_to_string(&path).unwrap(), collision);
    fs::write(&path, changed).unwrap();
    owner.reload().unwrap();
    owner.update(other, Definition { name: "Unrelated".into(), ..Default::default() }).unwrap();
    let expected_other = owner.get(other).unwrap().clone();
    let new_disk = owner.recover_disk(target).unwrap();
    let cloned_disk = owner.recover_disk(clone).unwrap();
    owner.reload().unwrap();
    assert_eq!(owner.machines().len(), 4);
    assert_eq!(owner.get(source).unwrap(), &original);
    assert_eq!(owner.get(other).unwrap(), &expected_other);
    assert_eq!(owner.lease(target).unwrap().disk, new_disk);
    assert_eq!(owner.lease(clone).unwrap().disk, cloned_disk);
    assert!(owner.get(clone).unwrap().forwards.is_empty());
    assert_eq!(fs::read(image).unwrap(), image_before);
    assert!(!dir.join("clone.pending.json").exists());
    assert!(owner.recover_disk(target).is_err());
    // A crash after committing the library can leave the marker behind.
    // Even then an explicit removal must retire it before forgetting the VM.
    fs::write(dir.join("clone.pending.json"), marker).unwrap();
    owner.remove(clone).unwrap();
    assert!(!dir.join("clone.pending.json").exists());
    assert!(owner.recover_disk(clone).is_err());
    assert!(dir.join("disk.qcow2").is_file());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img and flock"]
fn interrupted_clients_release_locks_without_unlinking_lock_files() {
    use boxcraft_engine::SnapshotAction::Create;
    use std::io::{Read, Write};
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::process::{Command, Stdio};

    fn interrupt(path: &Path, busy: impl FnOnce()) {
        let inode = fs::metadata(path).unwrap().ino();
        let mut child = Command::new("flock")
            .args(["--exclusive", "--no-fork"])
            .arg(path)
            .arg("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // The child can echo the byte only after acquiring the same flock.
        child.stdin.as_mut().unwrap().write_all(b"x").unwrap();
        child.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
        busy();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(fs::metadata(path).unwrap().ino(), inode);
    }

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("lab.json");
    let mut owner = Manager::open(Some(path.clone())).unwrap();
    let id = owner.create(Definition { name: "Source".into(), disk_gib: 1, ..Default::default() }).unwrap();
    interrupt(&tmp.path().join("lab.json.lock"), || assert!(owner.allocate_disk(id).is_err()));
    let disk = owner.allocate_disk(id).unwrap();
    let dir = owner.disk_dir(id).unwrap();
    let spec = dir.join("spec.json");
    let old_spec = fs::metadata(&spec).unwrap().ino();
    let old_image = fs::metadata(dir.join("disk.qcow2")).unwrap().ino();
    interrupt(&spec, || {
        assert!(owner.lease(id).is_err());
        assert!(owner.snapshot(id, "Busy", Create).is_err());
        assert!(owner.clone_machine(id, "Busy".into()).is_err());
    });
    owner.snapshot(id, "Recovered", Create).unwrap();
    assert_eq!(owner.snapshots(id).unwrap(), ["Recovered"]);
    assert_eq!(owner.lease(id).unwrap().disk, disk);
    assert_eq!(fs::metadata(&spec).unwrap().ino(), old_spec);
    assert_ne!(fs::metadata(dir.join("disk.qcow2")).unwrap().ino(), old_image);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img"]
fn snapshot_does_not_overwrite_a_replaced_image_or_use_an_abandoned_stage() {
    use boxcraft_engine::SnapshotAction::Create;
    let tmp = tempfile::tempdir().unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("lab.json"))).unwrap();
    let id =
        owner.create(Definition { name: "Source".into(), disk_gib: 1, memory_mib: 512, ..Default::default() }).unwrap();
    owner.allocate_disk(id).unwrap();
    let lease = owner.lease(id).unwrap();
    let image = lease.image.clone();
    let dir = lease.dir.clone();
    let other = dir.join("new-image");
    fs::copy(&image, &other).unwrap();
    fs::rename(&other, &image).unwrap();
    let before = fs::read(&image).unwrap();
    assert!(lease.snapshot("Conflict", Create).unwrap_err().to_string().contains("changed"));
    assert_eq!(fs::read(&image).unwrap(), before);
    // Replacing the lock file disconnects the file descriptor from its path.
    // The final identity check must discard even a valid, completed stage.
    let lease = owner.lease(id).unwrap();
    let spec = dir.join("spec.json");
    fs::copy(&spec, &other).unwrap();
    fs::rename(&other, &spec).unwrap();
    assert!(lease.snapshot("Lost lock", Create).unwrap_err().to_string().contains("changed"));
    assert_eq!(fs::read(&image).unwrap(), before);
    // The snapshot tree is persisted beside the disk. The failed stage must not leave any
    // additional image, journal or staging file behind.
    let mut files: Vec<_> = fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    files.sort();
    assert_eq!(files, ["disk.qcow2", "snapshots.json", "spec.json"]);
    let stale = dir.join("snapshot-unfinished");
    fs::write(&stale, b"partial").unwrap();
    assert!(owner.snapshots(id).unwrap().is_empty());
    owner.snapshot(id, "Verified", Create).unwrap();
    assert_eq!(owner.snapshots(id).unwrap(), ["Verified"]);
    assert_eq!(fs::read(stale).unwrap(), b"partial");
}

#[test]
fn resize_never_shrinks_and_a_failed_grow_leaves_the_inventory_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("library.json");
    let entry = r#"{"version":2,"library":{"machines":[{"id":"65bc9389-4bac-427e-a76d-d568e72a105e","config":{"name":"Lab","guest":"Linux","cpus":1,"memory_mib":2048,"disk_gib":30,"network":"disconnected","architecture":"x86_64","firmware":"bios"},"disk":{"id":"e891432b-7319-4e9e-855c-3e1807b18d74","gib":30,"architecture":"x86_64","firmware":"bios"}}]}}"#;
    fs::write(&path, entry).unwrap();
    let mut manager = Manager::open(Some(path.clone())).unwrap();
    let id = manager.machines()[0].id;
    for gib in [0, 29, 30] {
        assert!(manager.resize_disk(id, gib).unwrap_err().contains("never shrink"), "{gib}");
    }
    // No disk files exist, so the grow fails before anything is written.
    assert!(manager.resize_disk(id, 31).is_err());
    assert_eq!(manager.get(id).unwrap().config.disk_gib, 30);
    assert_eq!(fs::read_to_string(&path).unwrap(), entry);
    let blank = manager.create(Definition { name: "Blank".into(), ..Default::default() }).unwrap();
    assert!(manager.resize_disk(blank, 40).unwrap_err().contains("No disk"));
}

/// A sparse disk that fills up must not run the library's volume out of space, so a capacity above the
/// free space is refused before anything is written. A definition allocates nothing and is still saved.
#[test]
fn a_disk_larger_than_the_free_space_is_refused_and_named_while_its_definition_is_saved() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("library.json");
    let entry = r#"{"version":2,"library":{"machines":[{"id":"65bc9389-4bac-427e-a76d-d568e72a105e","config":{"name":"Lab","guest":"Linux","cpus":1,"memory_mib":2048,"disk_gib":30,"network":"disconnected","architecture":"x86_64","firmware":"bios"},"disk":{"id":"e891432b-7319-4e9e-855c-3e1807b18d74","gib":30,"architecture":"x86_64","firmware":"bios"}}]}}"#;
    fs::write(&path, entry).unwrap();
    let mut manager = Manager::open(Some(path.clone())).unwrap();
    // Hosts that cannot report free space keep the old behaviour, and nothing here can show it.
    let Some(free) = manager.free_bytes() else { return };
    let Some(over) = u32::try_from((free >> 30) + 31).ok().filter(|gib| *gib <= 1_048_576) else { return };
    assert_eq!(manager.disk_space_shortfall(1), None);
    let grown = manager.resize_disk(manager.machines()[0].id, over).unwrap_err();
    assert!(grown.contains("GiB free") && grown.contains(&over.to_string()), "{grown}");
    assert_eq!(fs::read_to_string(&path).unwrap(), entry);

    let planned = manager.create(Definition { name: "Planned".into(), disk_gib: over, ..Default::default() }).unwrap();
    assert!(manager.disk_space_shortfall(over).is_some());
    let refused = manager.allocate_disk(planned).unwrap_err();
    assert!(refused.contains("GiB free"), "{refused}");
    assert!(manager.get(planned).unwrap().disk.is_none());
    assert!(!path.with_file_name("library.json.machines").join(planned.to_string()).exists());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires qemu-img and qemu-io"]
fn resize_grows_a_disk_refuses_snapshots_and_finishes_after_an_interruption() {
    use boxcraft_engine::SnapshotAction::{Create, Delete};
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("library.json");
    let mut owner = Manager::open(Some(path.clone())).unwrap();
    let id = owner.create(Definition { name: "Grow".into(), disk_gib: 1, ..Default::default() }).unwrap();
    owner.allocate_disk(id).unwrap();
    let dir = owner.disk_dir(id).unwrap();
    let (image, spec) = (dir.join("disk.qcow2"), dir.join("spec.json"));
    let io = |operation: &str| {
        let result = Command::new("qemu-io").args(["-f", "qcow2", "-c", operation]).arg(&image).output().unwrap();
        assert!(result.status.success() && result.stderr.is_empty(), "{result:?}");
    };
    io("write -P 0x5a 1073741312 512"); // the last sector of the original disk

    owner.snapshot(id, "Before", Create).unwrap();
    assert!(owner.resize_disk(id, 2).unwrap_err().contains("snapshots"));
    owner.snapshot(id, "Before", Delete).unwrap();
    assert_eq!(owner.get(id).unwrap().config.disk_gib, 1);

    assert_eq!(owner.resize_disk(id, 2).unwrap().gib, 2);
    let grown = owner.get(id).unwrap();
    assert_eq!((grown.config.disk_gib, grown.disk.as_ref().unwrap().gib), (2, 2));
    io("read -P 0x5a 1073741312 512");
    io("read -P 0 1073741824 512");
    io("write -P 0x33 2147483136 512");
    assert!(owner.resize_disk(id, 1).is_err());
    owner.lease(id).unwrap();

    // Stopped after recording the target: spec.json is ahead of the image and the inventory.
    fs::write(&spec, fs::read_to_string(&spec).unwrap().replace("\"gib\": 2", "\"gib\": 3")).unwrap();
    assert!(owner.lease(id).unwrap_err().contains("interrupted"));
    assert!(owner.resize_disk(id, 4).unwrap_err().contains("interrupted"));
    assert_eq!(owner.resize_disk(id, 3).unwrap().gib, 3);
    io("read -P 0x33 2147483136 512");

    // Stopped just before the inventory commit: the disk is grown, the library is not.
    let before = fs::read(&path).unwrap();
    owner.resize_disk(id, 4).unwrap();
    fs::write(&path, before).unwrap();
    owner.reload().unwrap();
    assert_eq!(owner.get(id).unwrap().config.disk_gib, 3);
    assert!(owner.lease(id).unwrap_err().contains("interrupted"));
    let bytes = fs::read(&image).unwrap();
    assert_eq!(owner.resize_disk(id, 4).unwrap().gib, 4);
    assert_eq!(fs::read(&image).unwrap(), bytes);
    owner.snapshot(id, "After", Create).unwrap();
    io("read -P 0x33 2147483136 512");
}

/// The whole unattended Windows install, passed with Windows 11 build 26300.9457. The disk goes
/// with the test, so sign-in from disk is checked by hand: see docs/GUIDED-SETUP.md.
/// BOXCRAFT_WINDOWS_SECURE_BOOT=capable or enforcing installs on UEFI with Secure Boot firmware and
/// the TPM, where Setup runs its own checks. Unset installs on BIOS with those checks skipped.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
#[ignore = "requires KVM, xorriso, 70 GiB in /var/tmp and stock en-US x64 Windows media in BOXCRAFT_WINDOWS_ISO"]
fn windows_installs_unattended_and_the_new_account_signs_in() {
    use boxcraft_engine::guided::{Account, windows::Answers};
    let var = |name: &str| std::env::var(name).ok();
    let iso = std::path::PathBuf::from(var("BOXCRAFT_WINDOWS_ISO").expect("set BOXCRAFT_WINDOWS_ISO"));
    let (edition, key) = (var("BOXCRAFT_WINDOWS_EDITION"), var("BOXCRAFT_WINDOWS_KEY"));
    let secure_boot: boxcraft_engine::SecureBoot =
        var("BOXCRAFT_WINDOWS_SECURE_BOOT").map_or_else(Default::default, |mode| mode.parse().unwrap());
    let tmp = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("library.json"))).unwrap();
    let id = owner
        .create(Definition {
            name: "Windows".into(),
            architecture: Architecture::X86_64,
            firmware: if secure_boot.is_off() { Firmware::Bios } else { Firmware::Uefi },
            secure_boot,
            tpm: !secure_boot.is_off(),
            cpus: 2,
            memory_mib: 4096,
            disk_gib: 64,
            ..Default::default()
        })
        .unwrap();
    let answers = Answers {
        account: Account { user: "tester", hostname: "boxcraft-test", password: "Synthetic test 1!" },
        edition: edition.as_deref(),
        product_key: key.as_deref(),
        // Setting the variable is the tester's own acceptance of the Microsoft licence terms.
        accept_license: var("BOXCRAFT_WINDOWS_ACCEPT_LICENSE").as_deref() == Some("yes"),
        unverified_media: true,
    };
    drop(owner.install_windows(id, &iso, &answers, None).unwrap());
    let started = std::time::Instant::now();
    while owner.is_running(id) && started.elapsed().as_secs() < 2 * 60 * 60 {
        std::thread::sleep(std::time::Duration::from_secs(10));
    }
    // The marker is written by the first sign-in of the new account, after the last restart.
    let finished = owner.install_finished(id);
    if owner.is_running(id) {
        owner.control(id, boxcraft_engine::Control::PowerOff).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
    // The temporary library is removed with the test, disk included.
    assert!(finished, "Setup stopped, or ran for two hours, without reporting completion");
}

/// Which of Setup's checks the answer file skips is decided from the machine alone, before any disk
/// exists: an Arm64 machine on a Mac never has Secure Boot firmware, and keeps a TPM it was given.
#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn guided_windows_setup_names_the_checks_it_skips_or_refuses_the_machine() {
    use boxcraft_engine::guided::windows::Target;
    let tmp = tempfile::tempdir().unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("library.json"))).unwrap();
    // Each host creates only machines it can run: Arm64 with UEFI on the Mac, x86-64 with BIOS on Linux.
    let mac = cfg!(target_os = "macos");
    let mut target = |name: &str, change: &dyn Fn(&mut Definition)| {
        let mut config = Definition {
            name: name.into(),
            guest: "Windows 11".into(),
            architecture: if mac { Architecture::Aarch64 } else { Architecture::X86_64 },
            firmware: if mac { Firmware::Uefi } else { Firmware::Bios },
            cpus: 2,
            memory_mib: 4096,
            disk_gib: 64,
            ..Default::default()
        };
        change(&mut config);
        let id = owner.create(config).unwrap();
        owner.windows_target(id)
    };
    let plain = target("plain", &|_| {});
    if mac {
        assert_eq!(plain, Ok(Target::Arm { tpm: false, secure_boot: false }));
        assert_eq!(target("tpm", &|config| config.tpm = true), Ok(Target::Arm { tpm: true, secure_boot: false }));
        // The board gives only a guest labelled Windows the devices Windows has drivers for.
        assert!(target("other", &|config| config.guest = "Other".into()).is_err());
        // An x86-64 machine runs under emulation here, which guided setup does not use.
        assert!(target("x64", &|config| config.architecture = Architecture::X86_64).is_err());
    } else {
        assert_eq!(plain, Ok(Target::Bios));
    }
    assert!(target("small", &|config| config.disk_gib = 32).unwrap_err().contains("64 GiB"));
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "requires qemu-img and the Arm64 UEFI firmware that ships with QEMU"]
fn an_arm64_uefi_machine_with_a_tpm_round_trips_without_its_tpm_and_variables_and_keeps_its_guest_label() {
    use boxcraft_engine::{ApplianceExport, ExportOptions, Network};
    let tmp = tempfile::tempdir().unwrap();
    let mut source = Manager::open(Some(tmp.path().join("source.json"))).unwrap();
    let config = Definition {
        name: "Windows".into(),
        guest: "Windows 11".into(),
        architecture: Architecture::Aarch64,
        firmware: Firmware::Uefi,
        cpus: 2,
        memory_mib: 4096,
        disk_gib: 1,
        network: Network::Nat,
        tpm: true,
        ..Default::default()
    };
    let id = source.create(config.clone()).unwrap();
    source.allocate_disk(id).unwrap();
    // Mark the variables file, so a copy of it in the import would be noticed.
    let variables = source.lease(id).unwrap().efi.unwrap().1;
    let mut marked = fs::read(&variables).unwrap();
    *marked.last_mut().unwrap() ^= 1;
    fs::write(&variables, &marked).unwrap();

    // Nothing is written until the TPM is knowingly left behind, and the source keeps it.
    let (ova, vmdk) = (tmp.path().join("out.ova"), tmp.path().join("out.vmdk"));
    assert!(source.export_appliance(id, &ova, ApplianceExport::Ova, ExportOptions::default()).is_err());
    assert!(source.export_disk(id, &vmdk, ExportOptions::default()).is_err());
    assert!(!ova.exists() && !vmdk.exists());
    let agreed = ExportOptions { without_tpm: true };
    let exported = source.export_appliance(id, &ova, ApplianceExport::Ova, agreed).unwrap();
    assert!(exported.not_carried.iter().any(|line| line.contains("TPM")), "{:?}", exported.not_carried);
    source.export_disk(id, &vmdk, agreed).unwrap();
    assert_eq!(source.get(id).unwrap().config, config);
    assert_eq!(fs::read(&variables).unwrap(), marked);

    // The appliance answers every question itself. The copy has no TPM, new variables and no network.
    assert!(boxcraft_engine::inspect(&ova).unwrap().machine.unwrap().tpm_left_out);
    let mut target = Manager::open(Some(tmp.path().join("target.json"))).unwrap();
    let copy = target.import_appliance(&ova, None, None, None, None).unwrap();
    let expected = Definition { tpm: false, network: Network::Disconnected, ..config.clone() };
    assert_eq!(target.get(copy).unwrap().config, expected);
    let fresh = target.lease(copy).unwrap().efi.unwrap().1;
    assert_eq!(fs::read(&fresh).unwrap().len(), marked.len());
    assert_ne!(fs::read(&fresh).unwrap(), marked);
    // Again, it would take a name the library has. Refused before any copy, naming the clash and a free name.
    let again = target.import_appliance(&ova, None, None, None, None).unwrap_err();
    let free = target.free_name(&config.name);
    assert!(free != config.name && again.contains(&config.name) && again.contains(&free), "{again}");
    assert_eq!(target.machines().len(), 1);

    // A disk file says nothing, so the label that picks the Arm board's devices is given with it.
    assert!(target.import_standalone_disk(&vmdk, None, Architecture::Aarch64, Firmware::Bios, None).is_err());
    assert_eq!(target.machines().len(), 1);
    let label = Some("Windows 11".to_owned());
    let disk = target.import_standalone_disk(&vmdk, None, Architecture::Aarch64, Firmware::Uefi, label).unwrap();
    let machine = target.get(disk).unwrap();
    assert_eq!((machine.config.guest.as_str(), machine.config.tpm), ("Windows 11", false));
    assert_eq!(machine.config.network, Network::Disconnected);
}

/// The driver disc goes to every machine guided Windows setup runs on, and only the pinned
/// disc is ever attached: another file is refused before a disk exists.
#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn guided_windows_setup_takes_only_the_pinned_disc_or_a_matching_bundle() {
    use boxcraft_engine::guided::{Account, windows::Answers};
    let tmp = tempfile::tempdir().unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("library.json"))).unwrap();
    let mac = cfg!(target_os = "macos");
    let id = owner
        .create(Definition {
            name: "Windows".into(),
            guest: "Windows 11".into(),
            architecture: if mac { Architecture::Aarch64 } else { Architecture::X86_64 },
            firmware: if mac { Firmware::Uefi } else { Firmware::Bios },
            cpus: 2,
            memory_mib: 4096,
            disk_gib: 64,
            ..Default::default()
        })
        .unwrap();
    assert!(owner.windows_wants_drivers(id));
    let answers = Answers {
        account: Account { user: "tester", hostname: "lab", password: "Synthetic test 1!" },
        edition: None,
        product_key: None,
        accept_license: false,
        unverified_media: true,
    };
    let other = tmp.path().join(boxcraft_engine::catalog::virtio_win().filename);
    std::fs::write(&other, b"not the disc").unwrap();
    let pinned = boxcraft_engine::DriverDisc::Pinned(other.clone());
    let refused = owner.install_windows(id, &other, &answers, Some(&pinned)).err().unwrap();
    assert!(refused.contains("not the pinned VirtIO driver disc"), "{refused}");
    assert!(owner.get(id).unwrap().disk.is_none());
    assert_eq!(std::fs::read(&other).unwrap(), b"not the disc");
    // A bundle whose files do not match the manifest built into BoxCraft is refused before a disk exists.
    let bundle = tmp.path().join("virtio-win");
    std::fs::create_dir_all(&bundle).unwrap();
    let damaged = boxcraft_engine::DriverDisc::Bundled(bundle);
    let refused = owner.install_windows(id, &other, &answers, Some(&damaged)).err().unwrap();
    assert!(refused.contains("is missing"), "{refused}");
    assert!(owner.get(id).unwrap().disk.is_none());
}

#[test]
fn guided_windows_install_validates_answers_before_preparing_driver_disc() {
    use boxcraft_engine::guided::Account;
    use boxcraft_engine::install::{Refusal, Report, Request};

    // Only Linux x86-64 and Apple silicon Macs run guided Windows setup.
    if !cfg!(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64"))) {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let mut owner = Manager::open(Some(tmp.path().join("library.json"))).unwrap();
    let mac = cfg!(target_os = "macos");
    let id = owner
        .create(Definition {
            name: "Windows".into(),
            guest: "Windows 11".into(),
            architecture: if mac { Architecture::Aarch64 } else { Architecture::X86_64 },
            firmware: if mac { Firmware::Uefi } else { Firmware::Bios },
            cpus: 2,
            memory_mib: 4096,
            disk_gib: 64,
            ..Default::default()
        })
        .unwrap();

    // Synthetic 48 KiB Windows ISO with volume label + El Torito boot catalog.
    let iso = tmp.path().join("win.iso");
    let mut image = vec![0u8; 24 * 2048];
    let label: &[u8] = if mac { b"CCCOMA_A64FRE_EN-US_DV9" } else { b"CCCOMA_X64FRE_EN-US_DV9" };
    let platform: u8 = if mac { 0xef } else { 0x00 };
    image[16 * 2048..16 * 2048 + 7].copy_from_slice(b"\x01CD001\x01");
    image[16 * 2048 + 40..16 * 2048 + 40 + label.len()].copy_from_slice(label);
    image[17 * 2048..17 * 2048 + 30].copy_from_slice(b"\0CD001\x01EL TORITO SPECIFICATION");
    image[17 * 2048 + 71] = 19;
    let catalog = &mut image[19 * 2048..];
    catalog[0] = 1;
    catalog[1] = platform;
    let sum = u16::from_le_bytes([1, platform]).wrapping_add(0xaa55);
    catalog[28..30].copy_from_slice(&sum.wrapping_neg().to_le_bytes());
    catalog[30..32].copy_from_slice(&[0x55, 0xaa]);
    catalog[32] = 0x88;
    catalog[38] = 4;
    catalog[40] = 20;
    std::fs::write(&iso, &image).unwrap();

    // Corrupt driver disc in Media/ so reaching driver preparation fails deterministically without network access.
    let media_dir = tmp.path().join("Media");
    std::fs::create_dir_all(&media_dir).unwrap();
    std::fs::write(media_dir.join(boxcraft_engine::catalog::virtio_win().filename), b"wrong").unwrap();

    let run = |owner: &mut Manager, hostname: &str, product_key: Option<&str>| {
        let mut prepared_drivers = false;
        let result = owner.guided_install(
            id,
            &Request {
                iso: &iso,
                account: Account { user: "labuser", hostname, password: "Synthetic test 1!" },
                online: false,
                edition: None,
                product_key,
                accept_license: true,
                unverified_media: true,
                no_virtio_drivers: false,
            },
            &mut |event| {
                if matches!(event, Report::PreparingDrivers) {
                    prepared_drivers = true;
                }
                true
            },
        );
        (prepared_drivers, result.err().expect("refused"))
    };

    // Long computer name and malformed product key must be refused before driver disc preparation.
    let (prepared, err) = run(&mut owner, "sixteen-letters-x", None);
    assert!(!prepared, "driver disc must not be prepared when computer name is invalid");
    assert!(matches!(err, Refusal::Other(ref msg) if msg.contains("15 characters")), "{err:?}");

    let (prepared, err) = run(&mut owner, "lab", Some("BAD"));
    assert!(!prepared, "driver disc must not be prepared when product key is invalid");
    assert!(matches!(err, Refusal::Other(ref msg) if msg.contains("product key")), "{err:?}");

    // Control: valid answers reach driver disc preparation and report the corrupt Media file.
    let (prepared, err) = run(&mut owner, "lab", None);
    assert!(prepared, "valid answers should proceed to driver disc preparation");
    assert!(matches!(err, Refusal::Other(ref msg) if msg.contains("VirtIO driver disc")), "{err:?}");
    assert!(owner.get(id).unwrap().disk.is_none());
}

/// Real multi-disk `qemu-img` staging, check and journal syncs exceed 1 s in debug builds because
/// each checkpoint edit clones, snapshots, verifies and flushes both QCOW2 images.
#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn multi_disk_checkpoint_restores_all_disks_and_hardware_metadata_and_refuses_topology_or_writable_floppy_drift() {
    use boxcraft_engine::{DiskEngine, EngineChoice, Network, SnapshotAction, disk_engines};
    use boxcraft_model::tools::{self, Tool};

    let required = match std::env::var("BOXCRAFT_QEMU_REQUIRED").ok().as_deref() {
        None | Some("") => false,
        Some("1") => true,
        Some(other) => panic!("BOXCRAFT_QEMU_REQUIRED must be 1 or unset, got {other:?}"),
    };
    let config = Definition {
        name: "MultiDisk".into(),
        architecture: Architecture::X86_64,
        firmware: Firmware::Bios,
        cpus: 1,
        memory_mib: 1024,
        disk_gib: 1,
        network: Network::Disconnected,
        notes: "initial note".into(),
        ..Default::default()
    };
    let qemu_ready = tools::find(Tool::QemuImg).is_some()
        && disk_engines(&config).iter().any(|offer| offer.engine == DiskEngine::Qemu && offer.firmware.is_ok());
    if !qemu_ready {
        assert!(!required, "QEMU disk tools required by BOXCRAFT_QEMU_REQUIRED=1");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("lab.json");
    let mut manager = Manager::open(Some(lib.clone())).unwrap();
    let id = manager.create(config).unwrap();
    manager.allocate_disk_on(id, EngineChoice::Qemu).unwrap();

    let dirty_disk = |target: &std::path::Path, byte: u8| {
        let overlay = tmp.path().join("overlay.qcow2");
        let patch_raw = tmp.path().join("patch.raw");
        let _ = fs::remove_file(&overlay);
        fs::write(&patch_raw, vec![byte; 4096]).unwrap();
        assert!(
            tools::command(Tool::QemuImg)
                .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
                .arg(target)
                .arg(&overlay)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            tools::command(Tool::QemuImg)
                .args(["convert", "-n", "-f", "raw", "-O", "qcow2"])
                .arg(&patch_raw)
                .arg(&overlay)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            tools::command(Tool::QemuImg)
                .args(["commit", "-q", "-f", "qcow2"])
                .arg(&overlay)
                .status()
                .unwrap()
                .success()
        );
        let _ = fs::remove_file(&overlay);
    };
    let read_prefix = |target: &std::path::Path| -> Vec<u8> {
        let out = tmp.path().join("readback.raw");
        let _ = fs::remove_file(&out);
        let status = tools::command(Tool::QemuImg)
            .args(["dd", "-f", "qcow2", "-O", "raw", "bs=4096", "count=1"])
            .arg(format!("if={}", target.display()))
            .arg(format!("of={}", out.display()))
            .status()
            .unwrap();
        assert!(status.success());
        fs::read(&out).unwrap()
    };

    // Take an early single-disk checkpoint before attaching a data disk.
    manager.snapshot(id, "SingleOnly", SnapshotAction::Create).unwrap();

    let extra = manager.add_data_disk(id, 1).unwrap();
    let dir = manager.disk_dir(id).unwrap();
    let sys_img = dir.join("disk.qcow2");
    let data_img = boxcraft_io::storage::data_image(&dir, extra.id);

    // Restoring the single-disk checkpoint while a data disk is attached is refused as topology drift.
    let mismatch = manager.snapshot(id, "SingleOnly", SnapshotAction::Restore).unwrap_err();
    assert!(mismatch.contains("data disk"), "{mismatch}");

    dirty_disk(&sys_img, 0x41);
    dirty_disk(&data_img, 0x42);

    // Attach a writable write-through floppy: creating a checkpoint must refuse until it is read-only or cleared.
    let flop = tmp.path().join("boot.img");
    fs::write(&flop, vec![0u8; 1_474_560]).unwrap();
    manager.set_floppy(id, Some((&flop, true))).unwrap();
    let floppy_err = manager.snapshot(id, "Clean", SnapshotAction::Create).unwrap_err();
    assert!(floppy_err.contains("writable floppy"), "{floppy_err}");
    manager.set_floppy(id, Some((&flop, false))).unwrap();

    // Create the multi-disk checkpoint `Clean` with 1 CPU, 1024 MiB RAM, Disconnected.
    manager.snapshot(id, "Clean", SnapshotAction::Create).unwrap();
    assert!(manager.remove_data_disk(id, extra.id).unwrap_err().contains("snapshots"));

    // Modify guest hardware settings AND user notes, and overwrite both disks with new sector data.
    let mut edited = manager.get(id).unwrap().config.clone();
    edited.cpus = 2;
    edited.memory_mib = 2048;
    edited.network = Network::Nat;
    edited.notes = "keep my organisation note".into();
    manager.update(id, edited).unwrap();

    dirty_disk(&sys_img, 0x91);
    dirty_disk(&data_img, 0x92);
    assert_eq!(read_prefix(&sys_img), vec![0x91; 4096]);
    assert_eq!(read_prefix(&data_img), vec![0x92; 4096]);

    // Rename, automatic snapshot and restore across both disks + portable hardware metadata.
    manager.rename_snapshot(id, "Clean", "Baseline").unwrap();
    manager.set_auto_snapshots(id, 1).unwrap();
    manager.set_floppy(id, None).unwrap();

    // Exercise automatic pre-start checkpoints across both disks, with pruning at `keep = 1`.
    for ts in ["Auto 2026-12-20 08.00.01", "Auto 2026-12-20 08.00.02"] {
        manager.lease(id).unwrap().auto_snapshot(ts, 1).unwrap();
    }
    let snaps = manager.snapshots(id).unwrap();
    assert!(!snaps.iter().any(|s| s == "Auto 2026-12-20 08.00.01"), "{snaps:?}");
    assert!(snaps.iter().any(|s| s == "Baseline") && snaps.iter().any(|s| s == "Auto 2026-12-20 08.00.02"));

    // Corrupting saved `SnapshotHardware` (`cpus: 0`) must refuse BEFORE touching disks or wedging `restored-meta.json`.
    let baseline_hex: String = "Baseline".bytes().map(|b| format!("{b:02x}")).collect();
    let baseline_meta_path = dir.join("snapshot-meta").join(format!("{baseline_hex}.json"));
    let good_meta = fs::read_to_string(&baseline_meta_path).unwrap();
    fs::write(&baseline_meta_path, good_meta.replace("\"cpus\": 1", "\"cpus\": 0")).unwrap();
    let bad_hw = manager.snapshot(id, "Baseline", SnapshotAction::Restore).unwrap_err();
    assert!(bad_hw.contains("invalid saved hardware"), "{bad_hw}");
    assert!(!dir.join("restored-meta.json").exists());
    assert_eq!(read_prefix(&sys_img), vec![0x91; 4096]);
    fs::write(&baseline_meta_path, &good_meta).unwrap();

    manager.snapshot(id, "Baseline", SnapshotAction::Restore).unwrap();
    let after = &manager.get(id).unwrap().config;
    assert_eq!((after.cpus, after.memory_mib, after.network), (1, 1024, Network::Disconnected));
    assert_eq!(after.notes, "keep my organisation note", "organisation notes stay untouched by restore");
    assert_eq!(read_prefix(&sys_img), vec![0x41; 4096]);
    assert_eq!(read_prefix(&data_img), vec![0x42; 4096]);

    // Simulate a crash after the disk journal committed `Baseline` and before the library JSON
    // recorded the restored hardware settings: `lease` fails closed until `Restore` is repeated.
    let mut drifted = manager.get(id).unwrap().config.clone();
    drifted.cpus = 2;
    manager.update(id, drifted).unwrap();
    fs::write(
        dir.join("restored-meta.json"),
        serde_json::to_vec(&serde_json::json!({
            "snapshot": "Baseline",
            "hardware": boxcraft_model::SnapshotHardware::from_definition(&Definition {
                cpus: 1,
                memory_mib: 1024,
                network: Network::Disconnected,
                ..manager.get(id).unwrap().config.clone()
            }),
        }))
        .unwrap(),
    )
    .unwrap();
    let pending_err = manager.lease(id).unwrap_err();
    assert!(pending_err.contains("Baseline"), "{pending_err}");
    manager.snapshot(id, "Baseline", SnapshotAction::Restore).unwrap();
    assert_eq!(manager.get(id).unwrap().config.cpus, 1);
    assert!(!dir.join("restored-meta.json").exists());

    // Deleting every checkpoint that includes the data disk makes it removable again, even while
    // `SingleOnly` (taken before the data disk existed) stays on the system disk.
    for s in ["Baseline", "Auto 2026-12-20 08.00.02"] {
        manager.snapshot(id, s, SnapshotAction::Delete).unwrap();
    }
    manager.remove_data_disk(id, extra.id).unwrap();
    assert!(manager.get(id).unwrap().data_disks.is_empty());
    manager.snapshot(id, "SingleOnly", SnapshotAction::Restore).unwrap();
}
