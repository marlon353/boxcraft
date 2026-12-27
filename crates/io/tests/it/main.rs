mod resilience;

use boxcraft_io::inspect;
use std::fs;

const DESCRIPTOR: &str = r#"<Envelope xmlns="http://schemas.dmtf.org/ovf/envelope/1" xmlns:x="http://schemas.dmtf.org/ovf/envelope/1">
  <DiskSection><Disk/></DiskSection>
  <NetworkSection><Network/></NetworkSection>
  <VirtualSystemCollection><VirtualSystem><Name>One &amp; Two</Name><Devices><Network/></Devices></VirtualSystem>
  <VirtualSystem x:id="three"/></VirtualSystemCollection>
</Envelope>"#;

#[test]
fn namespace_aware_appliance_preview() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.ovf");
    fs::write(&path, DESCRIPTOR).unwrap();
    let preview = inspect(&path).unwrap();
    assert_eq!(preview.systems, ["One & Two", "three"]);
    assert_eq!((preview.networks, preview.disks), (1, 1));
}

#[test]
fn reject_wrong_namespace_dtd_truncation_and_oversized_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.ovf");
    for data in [
        DESCRIPTOR.replace("schemas.dmtf.org", "other.example"),
        format!("<!DOCTYPE Envelope>{DESCRIPTOR}"),
        DESCRIPTOR.replace("</Envelope>", ""),
        " ".repeat(4 * 1024 * 1024 + 1) + DESCRIPTOR,
    ] {
        fs::write(&path, data).unwrap();
        assert!(inspect(&path).is_err());
    }
}

#[test]
fn ova_previews_only_the_first_regular_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.ova");
    let mut archive = vec![0u8; 2048];
    archive[..8].copy_from_slice(b"test.ovf");
    archive[124..136].copy_from_slice(format!("{:011o}\0", DESCRIPTOR.len()).as_bytes());
    archive[512..512 + DESCRIPTOR.len()].copy_from_slice(DESCRIPTOR.as_bytes());
    for kind in *b"02" {
        archive[156] = kind;
        archive[148..156].fill(b' ');
        let sum: u32 = archive[..512].iter().copied().map(u32::from).sum();
        archive[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        fs::write(&path, &archive).unwrap();
        if kind == b'0' {
            assert_eq!(inspect(&path).unwrap().systems.len(), 2);
        } else {
            assert!(inspect(&path).is_err());
        }
    }
    fs::write(&path, &archive[..255]).unwrap();
    assert!(inspect(&path).is_err());
}

/// One system with a hardware section and one disk, as another product writes them.
fn hardware(cpus: &str, memory: &str, units: &str, capacity: &str) -> String {
    format!(
        r#"<Envelope xmlns="http://schemas.dmtf.org/ovf/envelope/1" xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1" xmlns:rasd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData">
  <DiskSection><Disk ovf:diskId="d" {capacity}/></DiskSection>
  <VirtualSystem ovf:id="vm"><VirtualHardwareSection>
    <Item><rasd:ResourceType>3</rasd:ResourceType><rasd:VirtualQuantity>{cpus}</rasd:VirtualQuantity></Item>
    <Item><rasd:AllocationUnits>{units}</rasd:AllocationUnits><rasd:ResourceType>4</rasd:ResourceType><rasd:VirtualQuantity>{memory}</rasd:VirtualQuantity></Item>
  </VirtualHardwareSection></VirtualSystem>
</Envelope>"#
    )
}

#[test]
fn preview_states_processors_memory_and_disk_capacity_in_every_unit_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.ovf");
    let read = |text: String| {
        fs::write(&path, text).unwrap();
        let preview = inspect(&path).unwrap();
        let machine = preview.machine.unwrap();
        (machine.cpus, machine.memory_mib, preview.disk_bytes)
    };
    let gib = r#"ovf:capacity="2" ovf:capacityAllocationUnits="byte * 2^30""#;
    let (cpus, memory, disk) = read(hardware("2", "512", "byte * 2^20", gib));
    assert_eq!((cpus, memory, disk), (Some(2), Some(512), Some(2 << 30)));
    // The same memory and disk, spelled the way older exporters do.
    for (count, units) in [("512", "MegaBytes"), ("524288", "KiloBytes"), ("536870912", "byte")] {
        let plain = r#"ovf:capacity="2147483648""#;
        assert_eq!(read(hardware("2", count, units, plain)), (cpus, memory, disk), "{units}");
    }
    assert_eq!(read(hardware("2", "1", "GigaBytes", "")), (cpus, Some(1024), None));
}

#[test]
fn hostile_hardware_values_are_left_unsaid_and_never_fail_the_preview() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.ovf");
    let gib = r#"ovf:capacity="2" ovf:capacityAllocationUnits="byte * 2^30""#;
    for (cpus, memory, units) in [
        ("0", "0", "byte * 2^20"),
        ("-1", "-512", "byte * 2^20"),
        ("70000", "99999999999999999999999999", "byte * 2^20"),
        ("18446744073709551615", "18446744073709551615", "GigaBytes"),
        ("1e3", "512.5", "byte * 2^20"),
        ("", "", ""),
        ("two", "lots", "byte * 2^9999"),
        ("2", "512", "bytes * 10^6"),
    ] {
        fs::write(&path, hardware(cpus, memory, units, gib)).unwrap();
        let preview = inspect(&path).unwrap();
        let machine = preview.machine.unwrap();
        assert!(machine.memory_mib.is_none(), "{memory} {units}");
        assert_eq!(machine.cpus.is_some(), cpus == "2", "{cpus}");
        assert!(preview.disk_bytes.is_some());
    }
    for capacity in [
        r#"ovf:capacity="0""#,
        r#"ovf:capacity="-1""#,
        r#"ovf:capacity="18446744073709551615" ovf:capacityAllocationUnits="byte * 2^30""#,
        r#"ovf:capacity="2" ovf:capacityAllocationUnits="byte * 2^64""#,
        r#"ovf:capacity="2" ovf:capacityAllocationUnits="byte * 2^4294967296""#,
        r#"ovf:capacity="2" ovf:capacityAllocationUnits="sectors""#,
        r#"ovf:capacity="""#,
    ] {
        fs::write(&path, hardware("2", "512", "byte * 2^20", capacity)).unwrap();
        let preview = inspect(&path).unwrap();
        assert!(preview.disk_bytes.is_none(), "{capacity}");
        assert_eq!(preview.machine.unwrap().memory_mib, Some(512));
    }
    // Two disks: no one capacity describes the appliance.
    let two = hardware("2", "512", "byte * 2^20", gib).replace("</DiskSection>", "<Disk/></DiskSection>");
    fs::write(&path, two).unwrap();
    assert!(inspect(&path).unwrap().disk_bytes.is_none());
}
