use boxcraft_io::storage::inspect_archive;
use boxcraft_io::storage::tree::{OnDisk, Row};
use boxcraft_io::{Error, capture, inspect, load, save, starts, volume_id};
use boxcraft_model::{
    Architecture, Clipboard, Definition, DisplayAdapter, Firmware, Forward, Library, Machine, MachineId, Network,
    Transport,
};
use proptest::collection::vec;
use proptest::prelude::{Strategy, any, prop_assert, prop_assert_eq, prop_oneof, proptest};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

const SAFE_NAME: &str = "[a-zA-Z0-9][a-zA-Z0-9 ._-]{0,30}[a-zA-Z0-9]";

fn valid_definition(name: String) -> impl Strategy<Value = Definition> {
    (
        prop_oneof![
            proptest::strategy::Just(Architecture::Native),
            proptest::strategy::Just(Architecture::X86_64),
            proptest::strategy::Just(Architecture::Aarch64),
        ],
        1_u16..=8,
        256_u32..=8192,
        1_u32..=64,
        prop_oneof![
            proptest::strategy::Just(Firmware::Auto),
            proptest::strategy::Just(Firmware::Bios),
            proptest::strategy::Just(Firmware::Uefi),
        ],
        prop_oneof![
            proptest::strategy::Just(DisplayAdapter::Auto),
            proptest::strategy::Just(DisplayAdapter::Vga),
            proptest::strategy::Just(DisplayAdapter::Virtio),
        ],
        prop_oneof![
            proptest::strategy::Just(Network::Disconnected),
            proptest::strategy::Just(Network::Nat),
            proptest::strategy::Just(Network::HostOnly),
            proptest::strategy::Just(Network::Internal),
        ],
        (any::<bool>(), any::<bool>(), any::<bool>()),
        (any::<bool>(), any::<bool>(), any::<bool>()),
    )
        .prop_map(
            move |(
                architecture,
                cpus,
                memory_mib,
                disk_gib,
                firmware,
                display,
                network,
                (sound, balloon, favorite),
                (to_guest, to_host, automatic),
            )| {
                let clipboard = Clipboard { to_guest, to_host, automatic };
                Definition {
                    name: name.clone(),
                    guest: "Debian".into(),
                    architecture,
                    cpus,
                    memory_mib,
                    disk_gib,
                    firmware,
                    display,
                    network,
                    sound,
                    balloon,
                    clipboard,
                    favorite,
                    ..Definition::default()
                }
            },
        )
}

fn valid_library() -> impl Strategy<Value = Library> {
    vec(SAFE_NAME, 0..=6).prop_flat_map(|raw_names| {
        let mut seen = BTreeSet::new();
        let unique: Vec<String> = raw_names.into_iter().filter(|n| seen.insert(n.to_lowercase())).collect();
        let defs: Vec<_> = unique.into_iter().map(valid_definition).collect();
        defs.prop_map(|configs| {
            let machines = configs
                .into_iter()
                .enumerate()
                .map(|(i, config)| Machine {
                    id: MachineId::from_u128((i as u128) + 100),
                    config,
                    disk: None,
                    forwards: vec![Forward { protocol: Transport::Tcp, host_port: 20000 + i as u16, guest_port: 22 }],
                    shares: Vec::new(),
                    data_disks: Vec::new(),
                    created: Some(1_700_000_000 + i as u64),
                })
                .collect();
            Library { machines, ..Default::default() }
        })
    })
}

/// Build a single POSIX ustar header + padded payload (for `.boxcraft` / `.ova` fault-injection tests).
fn ustar_archive(name: &str, typeflag: u8, payload: &[u8]) -> Vec<u8> {
    let mut header = [0u8; 512];
    let name_bytes = name.as_bytes();
    let copy_len = name_bytes.len().min(99);
    header[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
    header[100..108].copy_from_slice(b"0000600\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    header[124..136].copy_from_slice(format!("{:011o}\0", payload.len()).as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].fill(b' ');
    header[156] = typeflag;
    header[257..265].copy_from_slice(b"ustar\x0000");
    let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());

    let padded = payload.len().div_ceil(512) * 512;
    let mut out = Vec::with_capacity(512 + padded + 1024);
    out.extend_from_slice(&header);
    out.extend_from_slice(payload);
    out.resize(512 + padded + 1024, 0);
    out
}

/// Dispatch arbitrary bytes to every real read-only parser for the chosen format.
fn dispatch_untrusted_parser(ext: &str, path: &Path) {
    match ext {
        "ovf" | "ova" => {
            let _ = inspect(path);
            let _ = boxcraft_io::storage::open_raw_appliance(path);
        }
        "vbox" => {
            let _ = boxcraft_io::storage::open_virtualbox(path);
        }
        "vmx" => {
            let _ = boxcraft_io::storage::open_vmware(path);
        }
        "xml" => {
            let _ = boxcraft_io::storage::open_libvirt(path);
        }
        "vdi" | "vhd" | "vmdk" | "qcow2" | "raw" | "img" => {
            let _ = boxcraft_io::storage::open_standalone_disk(path);
        }
        "boxcraft" => {
            let _ = inspect_archive(path);
        }
        "pcap" => {
            let _ = capture::summarize(path, 64 * 1024);
        }
        "iso" => {
            let _ = volume_id(path);
        }
        _ => unreachable!("unexpected extension {ext}"),
    }
}

proptest! {
    #![proptest_config(craft_testkit::prop::config(64))]

    #[test]
    fn library_save_and_load_round_trip_normalizes_and_detects_stale_conflicts(
        library in valid_library(),
        cut_pct in 1_usize..=99,
    ) {
        prop_assert!(library.validate().is_ok());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.json");

        // Save from empty default library, then load back and compare normalized state.
        let empty = Library::default();
        save(&path, &empty, &library).unwrap();
        let loaded = load(&path).unwrap();

        let mut expected = library;
        for machine in &mut expected.machines {
            machine.config.clipboard = machine.config.clipboard.normalized();
        }
        prop_assert_eq!(loaded.clone(), expected);

        // Saving again with a stale `previous` (if non-empty) must return Conflict and leave disk intact.
        if !loaded.machines.is_empty() {
            let before = fs::read(&path).unwrap();
            let err = save(&path, &empty, &empty).unwrap_err();
            prop_assert!(matches!(err, Error::Conflict), "{err:?}");
            prop_assert_eq!(fs::read(&path).unwrap(), before);
        }

        // Any proper truncated prefix of the saved JSON fails cleanly without panicking.
        let full = fs::read(&path).unwrap();
        let cut = (full.len() * cut_pct / 100).clamp(1, full.len() - 1);
        let broken = dir.path().join("truncated.json");
        fs::write(&broken, &full[..cut]).unwrap();
        prop_assert!(load(&broken).is_err());
    }

    #[test]
    fn arbitrary_bytes_never_panic_library_load_or_untrusted_parsers(
        ext in prop_oneof![
            proptest::strategy::Just("ovf"),
            proptest::strategy::Just("ova"),
            proptest::strategy::Just("vbox"),
            proptest::strategy::Just("vmx"),
            proptest::strategy::Just("xml"),
            proptest::strategy::Just("vdi"),
            proptest::strategy::Just("vhd"),
            proptest::strategy::Just("vmdk"),
            proptest::strategy::Just("qcow2"),
            proptest::strategy::Just("raw"),
            proptest::strategy::Just("img"),
            proptest::strategy::Just("boxcraft"),
            proptest::strategy::Just("pcap"),
            proptest::strategy::Just("iso"),
        ],
        bytes in vec(any::<u8>(), 0..=4096),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let lib_path = dir.path().join("fuzz.json");
        fs::write(&lib_path, &bytes).unwrap();
        let _ = load(&lib_path);

        let sample_path = dir.path().join(format!("sample.{ext}"));
        fs::write(&sample_path, &bytes).unwrap();
        dispatch_untrusted_parser(ext, &sample_path);

        // Inspecting an untrusted file must never create extra files or mutate the input.
        prop_assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        prop_assert_eq!(fs::read(&sample_path).unwrap(), bytes);
    }

    #[test]
    fn mutated_disk_headers_never_panic_or_mutate_sources(
        kind in prop_oneof![
            proptest::strategy::Just("qcow2"),
            proptest::strategy::Just("vdi"),
            proptest::strategy::Just("vhd"),
            proptest::strategy::Just("vmdk"),
        ],
        version in 0_u32..=5,
        cluster_bits in 0_u32..=32,
        virtual_size in any::<u64>(),
        flags_a in any::<u64>(),
        flags_b in any::<u64>(),
        tail in vec(any::<u8>(), 0..=2048),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(format!("mutated.{kind}"));
        let mut buf = Vec::new();
        match kind {
            "qcow2" => {
                // Craft a QCOW2 header starting with the real magic so deeper validation paths run.
                buf.resize(112, 0);
                buf[0..4].copy_from_slice(b"QFI\xfb");
                buf[4..8].copy_from_slice(&version.to_be_bytes());
                buf[8..16].copy_from_slice(&(flags_a & 0xfff).to_be_bytes());
                buf[16..20].copy_from_slice(&((flags_a >> 16) as u32 & 0xfff).to_be_bytes());
                buf[20..24].copy_from_slice(&cluster_bits.to_be_bytes());
                buf[24..32].copy_from_slice(&virtual_size.to_be_bytes());
                buf[32..36].copy_from_slice(&((flags_b & 3) as u32).to_be_bytes());
                buf[36..40].copy_from_slice(&((flags_b >> 8) as u32 & 0x1fff).to_be_bytes());
                buf[40..48].copy_from_slice(&(flags_b & 0x1_ffff).to_be_bytes());
                buf[48..56].copy_from_slice(&(flags_a & 0x1_ffff).to_be_bytes());
                buf[60..64].copy_from_slice(&((flags_b >> 24) as u32 & 3).to_be_bytes());
                buf[72..80].copy_from_slice(&(flags_a & 0x3f).to_be_bytes());
                buf[100..104].copy_from_slice(&104_u32.to_be_bytes());
                buf.extend_from_slice(&tail);
            }
            "vdi" => {
                buf.resize(512, 0);
                let banner = b"<<< Oracle VM VirtualBox Disk Image >>>\n";
                buf[..banner.len()].copy_from_slice(banner);
                buf[64..68].copy_from_slice(&0xbeda_107f_u32.to_le_bytes());
                buf[68..72].copy_from_slice(&((version << 16) | 1).to_le_bytes());
                buf[72..76].copy_from_slice(&400_u32.to_le_bytes());
                buf[76..80].copy_from_slice(&(1 + (flags_a as u32 % 4)).to_le_bytes());
                buf[340..344].copy_from_slice(&((flags_a as u32) & 0x1_ffff).to_le_bytes());
                buf[344..348].copy_from_slice(&((flags_b as u32) & 0x1_ffff).to_le_bytes());
                buf[368..376].copy_from_slice(&virtual_size.to_le_bytes());
                buf[376..380].copy_from_slice(&((flags_a as u32) & 0x10_0000).to_le_bytes());
                buf[384..388].copy_from_slice(&((flags_b as u32) & 0x1_0000).to_le_bytes());
                buf.extend_from_slice(&tail);
            }
            "vhd" => {
                // Dynamic header prefix + trailing 512-byte "conectix" footer.
                buf.extend_from_slice(&tail);
                let mut footer = [0u8; 512];
                footer[0..8].copy_from_slice(b"conectix");
                footer[8..12].copy_from_slice(&2_u32.to_be_bytes());
                footer[12..16].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
                footer[16..24].copy_from_slice(&(flags_a & 0x1_ffff).to_be_bytes());
                footer[40..48].copy_from_slice(&virtual_size.to_be_bytes());
                footer[48..56].copy_from_slice(&virtual_size.to_be_bytes());
                footer[60..64].copy_from_slice(&(2 + (version % 3)).to_be_bytes());
                buf.extend_from_slice(&footer);
            }
            "vmdk" => {
                buf.resize(512, 0);
                buf[0..4].copy_from_slice(b"KDMV");
                buf[4..8].copy_from_slice(&version.to_le_bytes());
                buf[8..12].copy_from_slice(&(flags_a as u32).to_le_bytes());
                buf[12..20].copy_from_slice(&virtual_size.to_le_bytes());
                buf[20..28].copy_from_slice(&(flags_b & 0x1_ffff).to_le_bytes());
                buf[28..36].copy_from_slice(&1_u64.to_le_bytes());
                buf[36..44].copy_from_slice(&((flags_a & 0xff).max(1)).to_le_bytes());
                buf.extend_from_slice(&tail);
            }
            _ => unreachable!(),
        }
        fs::write(&path, &buf).unwrap();
        let _ = boxcraft_io::storage::open_standalone_disk(&path);
        prop_assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        prop_assert_eq!(fs::read(&path).unwrap(), buf);
    }

    #[test]
    fn mutated_virtualbox_and_libvirt_xml_never_panic_or_accept_escapes(
        cpus in any::<i32>(),
        ram in any::<i64>(),
        escape_path in prop_oneof![
            proptest::strategy::Just("../outside.vdi"),
            proptest::strategy::Just("/etc/passwd"),
            proptest::strategy::Just("sub/../../escape.qcow2"),
            proptest::strategy::Just("local.vdi"),
        ],
        firmware_tag in prop_oneof![
            proptest::strategy::Just("BIOS"),
            proptest::strategy::Just("EFI"),
            proptest::strategy::Just("EFI64"),
            proptest::strategy::Just("UNKNOWN"),
        ],
        extra_attr in "[a-zA-Z0-9_.:/-]{0,24}",
    ) {
        let dir = tempfile::tempdir().unwrap();

        // 1. VirtualBox XML with cyclic HardDisk parent links and potentially escaping locations.
        let vbox_path = dir.path().join("hostile.vbox");
        let vbox_xml = format!(
            r#"<?xml version="1.0"?>
<VirtualBox xmlns="http://www.virtualbox.org/" version="1.19-linux">
  <Machine uuid="{{11111111-1111-4111-8111-111111111111}}" name="Hostile" OSType="Debian_64">
    <MediaRegistry>
      <HardDisks>
        <HardDisk uuid="{{aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa}}" location="{escape_path}" format="VDI">
          <HardDisk uuid="{{aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa}}" location="cycle.vdi" format="VDI"/>
        </HardDisk>
      </HardDisks>
    </MediaRegistry>
    <Hardware>
      <CPU count="{cpus}"/>
      <Memory RAMSize="{ram}"/>
      <Firmware type="{firmware_tag}"/>
    </Hardware>
    <StorageControllers>
      <StorageController name="SATA" type="AHCI">
        <AttachedDevice type="HardDisk" port="0" device="0">
          <Image uuid="{{aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa}}"/>
        </AttachedDevice>
      </StorageController>
    </StorageControllers>
  </Machine>
</VirtualBox>"#
        );
        fs::write(&vbox_path, &vbox_xml).unwrap();
        // Duplicate/cyclic UUIDs or missing/escaping disks must always be refused without side effects.
        prop_assert!(boxcraft_io::storage::open_virtualbox(&vbox_path).is_err());

        // 2. Libvirt domain XML with fuzzed CPU/RAM/firmware and potentially escaping disk paths.
        let xml_path = dir.path().join("hostile.xml");
        let libvirt_xml = format!(
            r#"<domain type='kvm'>
  <name>HostileLibvirt</name>
  <vcpu>{cpus}</vcpu>
  <memory unit='MiB'>{ram}</memory>
  <os firmware='{extra_attr}'><type arch='x86_64'>hvm</type></os>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'/>
      <source file='{escape_path}'/>
      <target dev='vda' bus='virtio'/>
    </disk>
  </devices>
</domain>"#
        );
        fs::write(&xml_path, &libvirt_xml).unwrap();
        let _ = boxcraft_io::storage::open_libvirt(&xml_path);

        prop_assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        prop_assert_eq!(fs::read(&vbox_path).unwrap(), vbox_xml.as_bytes());
        prop_assert_eq!(fs::read(&xml_path).unwrap(), libvirt_xml.as_bytes());
    }

    #[test]
    fn mutated_boxcraft_archives_never_panic_or_accept_malformed_manifests(
        member_name in prop_oneof![
            proptest::strategy::Just("manifest.json"),
            proptest::strategy::Just("../manifest.json"),
            proptest::strategy::Just("/manifest.json"),
            proptest::strategy::Just("subdir/manifest.json"),
            proptest::strategy::Just("disk.qcow2"),
        ],
        typeflag in prop_oneof![
            proptest::strategy::Just(b'0'),
            proptest::strategy::Just(b'2'),
            proptest::strategy::Just(b'5'),
        ],
        payload in vec(any::<u8>(), 0..=1024),
        truncate_at in 0_usize..=2048,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample.boxcraft");
        let mut archive = ustar_archive(member_name, typeflag, &payload);
        if truncate_at < archive.len() {
            archive.truncate(truncate_at);
        }
        fs::write(&path, &archive).unwrap();

        // Random payload or non-regular/non-manifest-first tar must never panic and must not mutate dir.
        let result = inspect_archive(&path);
        if member_name != "manifest.json" || typeflag != b'0' || payload.is_empty() {
            prop_assert!(result.is_err());
        }
        prop_assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        prop_assert_eq!(fs::read(&path).unwrap(), archive);
    }

    #[test]
    fn snapshot_tree_list_preserves_every_on_disk_snapshot_under_corrupted_or_cyclic_metadata(
        raw_names in vec("[a-zA-Z0-9_-]{1,12}", 0..=8),
        corrupt_json in prop_oneof![
            vec(any::<u8>(), 0..=512),
            // Cyclic parent links in valid JSON: A -> B -> A must never hang or drop nodes.
            proptest::strategy::Just(
                br#"{"version":1,"current":{"snapshot":"s0"},"snapshots":{"s0":{"parent":"s1"},"s1":{"parent":"s0"}}}"#.to_vec()
            ),
            // Self-referential parent and dangling current pointer.
            proptest::strategy::Just(
                br#"{"version":1,"current":{"snapshot":"missing"},"snapshots":{"s0":{"parent":"s0"}}}"#.to_vec()
            ),
        ],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("snapshots.json");
        fs::write(&record, &corrupt_json).unwrap();

        let mut seen = BTreeSet::new();
        let on_disk: Vec<OnDisk> = raw_names
            .into_iter()
            .filter(|n| seen.insert(n.clone()))
            .enumerate()
            .map(|(idx, name)| OnDisk { name, taken: Some(1_700_000_000 + idx as u64), memory: idx % 2 == 1 })
            .collect();

        let tree = boxcraft_io::storage::tree::list(dir.path(), &on_disk);
        let node_names: BTreeSet<&str> = tree.nodes.iter().map(|n| n.name.as_str()).collect();
        let expected: BTreeSet<&str> = on_disk.iter().map(|d| d.name.as_str()).collect();
        prop_assert_eq!(tree.nodes.len(), on_disk.len());
        prop_assert_eq!(node_names, expected.clone());

        let rows = tree.rows();
        prop_assert_eq!(rows.len(), on_disk.len() + 1);
        let mut row_names = BTreeSet::new();
        let mut current_count = 0usize;
        for row in rows {
            match row {
                Row::Snapshot(node) => {
                    prop_assert!(row_names.insert(node.name.as_str()));
                }
                Row::Current { .. } => current_count += 1,
            }
        }
        prop_assert_eq!(current_count, 1);
        prop_assert_eq!(row_names, expected);
        // Listing must remain read-only and never alter snapshots.json.
        prop_assert_eq!(fs::read(&record).unwrap(), corrupt_json);
        prop_assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn library_fault_injection_preserves_existing_data_across_stray_temps_oversized_saves_and_corrupt_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let lib_path = dir.path().join("library.boxcraft.json");

    let mut initial = Library::default();
    let machine = Machine {
        id: MachineId::from_u128(1),
        config: Definition { name: "Stable VM".into(), guest: "Alpine".into(), ..Definition::default() },
        disk: None,
        forwards: Vec::new(),
        shares: Vec::new(),
        data_disks: Vec::new(),
        created: Some(1_700_000_000),
    };
    initial.machines.push(machine);
    save(&lib_path, &Library::default(), &initial).unwrap();
    let original_bytes = fs::read(&lib_path).unwrap();

    // 1. Leftover partial temp files from an interrupted atomic write do not corrupt load or next save.
    let stray = dir.path().join(".library.boxcraft.json.99999-0.craft_tmp");
    fs::write(&stray, b"{\"version\":2,\"library\":truncated").unwrap();
    assert_eq!(load(&lib_path).unwrap(), initial);

    // 2. Corrupted or oversized .starts.json sidecar degrades safely without harming the library.
    let starts_file = dir.path().join("library.boxcraft.json.starts.json");
    for corrupt in [&b"{not-json"[..], &b"\xff\xfe\x00"[..], &vec![b' '; 300 * 1024][..]] {
        fs::write(&starts_file, corrupt).unwrap();
        assert!(starts(&lib_path).is_empty());
        assert_eq!(load(&lib_path).unwrap(), initial);
    }

    // 3. An oversized save (> 2 MiB) fails with Error::Size and preserves the existing library byte-for-byte.
    let mut oversized = initial.clone();
    for i in 0..1000_u128 {
        oversized.machines.push(Machine {
            id: MachineId::from_u128(1000 + i),
            config: Definition {
                name: format!("Bulk VM {i:04}"),
                guest: "Linux".into(),
                notes: "x".repeat(2000),
                ..Definition::default()
            },
            disk: None,
            forwards: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            created: Some(1_700_000_000),
        });
    }
    let err = save(&lib_path, &initial, &oversized).unwrap_err();
    assert!(matches!(err, Error::Size), "expected Error::Size, got {err:?}");
    assert_eq!(fs::read(&lib_path).unwrap(), original_bytes);

    // 4. On Unix (non-root), an unwritable library directory refuses save cleanly while keeping the existing file.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode<'a>(&'a Path);
        impl Drop for RestoreMode<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o700));
            }
        }

        let ro_dir = dir.path().join("readonly");
        fs::create_dir(&ro_dir).unwrap();
        let ro_lib = ro_dir.join("library.boxcraft.json");
        save(&ro_lib, &Library::default(), &initial).unwrap();
        let saved_before = fs::read(&ro_lib).unwrap();

        let _guard = RestoreMode(&ro_dir);
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let probe = ro_dir.join("write-probe");
        let enforced = match fs::write(&probe, b"probe") {
            Ok(()) => {
                let _ = fs::remove_file(&probe);
                false
            }
            Err(_) => true,
        };
        if enforced {
            let mut next = initial.clone();
            next.machines[0].config.notes = "updated".into();
            let err = save(&ro_lib, &initial, &next).unwrap_err();
            assert!(matches!(err, Error::File(_)), "expected Error::File, got {err:?}");
            assert_eq!(fs::read(&ro_lib).unwrap(), saved_before);
        }
    }
}

#[cfg(qcow_store)]
#[test]
fn storage_fault_injection_refuses_foreign_files_and_finishes_interrupted_deletions() {
    let dir = tempfile::tempdir().unwrap();
    let lib_path = dir.path().join("library.boxcraft.json");
    let empty = Library::default();
    save(&lib_path, &empty, &empty).unwrap();

    let make_private_dir = |path: &Path| {
        fs::create_dir_all(path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    };
    let write_private_file = |path: &Path, bytes: &[u8]| {
        fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
    };

    // 1. A kept machine folder with an unexpected foreign file is refused and every file stays intact.
    let foreign_id = MachineId::from_u128(0xfeed_0001);
    let foreign_dir = boxcraft_io::storage::directory(&lib_path, foreign_id).unwrap();
    make_private_dir(foreign_dir.parent().unwrap());
    make_private_dir(&foreign_dir);
    write_private_file(&foreign_dir.join("disk.qcow2"), b"keep-me");
    write_private_file(&foreign_dir.join("user-notes.txt"), b"do-not-delete");

    assert!(boxcraft_io::storage::deletable_unlisted(&lib_path, foreign_id).is_err());
    assert!(boxcraft_io::storage::delete_unlisted(&lib_path, &empty, foreign_id).is_err());
    assert_eq!(fs::read(foreign_dir.join("disk.qcow2")).unwrap(), b"keep-me");
    assert_eq!(fs::read(foreign_dir.join("user-notes.txt")).unwrap(), b"do-not-delete");

    // 2. An interrupted deletion (<id>.deleting leftover) containing only BoxCraft files finishes cleanly.
    let interrupted_id = MachineId::from_u128(0xfeed_0002);
    let normal_dir = boxcraft_io::storage::directory(&lib_path, interrupted_id).unwrap();
    let mut deleting_name = normal_dir.as_os_str().to_owned();
    deleting_name.push(".deleting");
    let deleting_dir = std::path::PathBuf::from(deleting_name);
    make_private_dir(&deleting_dir);
    write_private_file(&deleting_dir.join("disk.qcow2"), b"partial-delete");

    let deleted = boxcraft_io::storage::delete_unlisted(&lib_path, &empty, interrupted_id);
    assert!(deleted.is_ok(), "interrupted .deleting folder should finish cleanly: {deleted:?}");
    assert!(!deleting_dir.exists());
}
