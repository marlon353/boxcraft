//! Read the settings of one cold VMware machine from its .vmx file via `craft-vmx`.
use super::Error;
use crate::storage::VirtualBoxMetadata;
use boxcraft_model::Firmware;
use std::io::{Read, Seek};

pub(crate) struct Machine {
    pub file: String,
    pub settings: VirtualBoxMetadata,
}

fn map_error(err: craft_vmx::Error) -> Error {
    match err {
        craft_vmx::Error::InvalidSyntax => Error::Appliance("Expected VMware .vmx settings as key = \"value\" lines"),
        craft_vmx::Error::TooLarge { .. } => Error::Appliance("VMware settings exceed 1 MiB"),
        craft_vmx::Error::Encrypted => {
            Error::Appliance("Encrypted VMware machines cannot be imported. Remove encryption in VMware first")
        }
        craft_vmx::Error::Suspended => {
            Error::Appliance("This VMware machine is suspended. Resume it and shut it down before importing")
        }
        craft_vmx::Error::UnsupportedArchitecture => {
            Error::Appliance("Only x86-family VMware machines can be imported")
        }
        craft_vmx::Error::InvalidEncoding => {
            Error::Appliance("The VMware machine name is not UTF-8. Only UTF-8 and ASCII names are read")
        }
        craft_vmx::Error::UnsupportedFirmware => Error::Appliance("Unsupported VMware firmware type"),
        craft_vmx::Error::RawDisk => Error::Appliance("Raw and physical VMware disks cannot be imported"),
        craft_vmx::Error::DiskCount => Error::Appliance("Choose a VMware machine with exactly one virtual disk"),
        craft_vmx::Error::UnsafeDiskLocation => {
            Error::Appliance("VMware disk location must be a nearby filename without paths or URLs")
        }
        craft_vmx::Error::NonVmdkDisk => Error::Appliance("Choose a VMware machine with a nearby .vmdk disk"),
        craft_vmx::Error::DiskHasParent => Error::Appliance(
            "This VMware disk depends on a parent disk. Delete the machine's snapshots in VMware, or make a full clone of a linked clone, then import",
        ),
        craft_vmx::Error::SplitDisk => Error::Appliance(
            "This VMware disk is split into multiple files. Convert it to a single growable file first (vmware-vdiskmanager -r SOURCE.vmdk -t 0 NEW.vmdk)",
        ),
        craft_vmx::Error::PreallocatedDisk => Error::Appliance(
            "This VMware disk is preallocated. Convert it to a single growable file first (vmware-vdiskmanager -r SOURCE.vmdk -t 0 NEW.vmdk)",
        ),
        craft_vmx::Error::UnsupportedDiskLayout => {
            Error::Appliance("Unsupported VMware disk layout. Expected one growable .vmdk file")
        }
        craft_vmx::Error::Io(io_err) => Error::File(io_err),
        _ => Error::Appliance("Expected VMware .vmx settings as key = \"value\" lines"),
    }
}

pub(crate) fn read(input: impl Read) -> Result<Machine, Error> {
    let parsed = craft_vmx::read_machine(input).map_err(map_error)?;
    let firmware = match parsed.firmware {
        craft_vmx::Firmware::Bios => Firmware::Bios,
        craft_vmx::Firmware::Uefi => Firmware::Uefi,
        _ => return Err(Error::Appliance("Unsupported VMware firmware type")),
    };
    Ok(Machine {
        file: parsed.disk_file,
        settings: VirtualBoxMetadata {
            name: parsed.name,
            architecture: None,
            guest: None,
            cpus: parsed.cpus,
            memory_mib: parsed.memory_mib,
            firmware,
        },
    })
}

/// Name why a VMware disk cannot be copied. The sparse decoder still validates every accepted disk.
pub(crate) fn check_disk(disk: impl Read + Seek) -> Result<(), Error> {
    craft_vmx::check_vmdk_layout(disk).map_err(map_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::{any, prop_assert_eq, proptest};
    use std::io::Cursor;

    const SAMPLE: &str = include_str!("../../../../scripts/fixtures/vmware-single-disk.vmx");

    proptest! {
        #![proptest_config(craft_testkit::prop::config(256))]

        #[test]
        fn an_escaped_value_unescapes_to_itself(chars in vec((any::<char>(), any::<bool>(), any::<bool>()), 0..40)) {
            let mut escaped = String::new();
            for &(c, escape, upper) in &chars {
                if c == '|' || (escape && c.is_ascii()) {
                    let code = c as u8;
                    escaped.push_str(&if upper { format!("|{code:02X}") } else { format!("|{code:02x}") });
                } else {
                    escaped.push(c);
                }
            }
            let original: String = chars.iter().map(|&(c, _, _)| c).collect();
            prop_assert_eq!(craft_vmx::unescape(&escaped).unwrap(), original);
        }
    }

    fn reason(vmx: &str) -> String {
        read(vmx.as_bytes()).err().map(|error| error.to_string()).unwrap_or_default()
    }

    #[test]
    fn reads_name_cpus_memory_firmware_and_the_one_disk() {
        let vm = read(SAMPLE.as_bytes()).unwrap();
        let m = vm.settings;
        assert_eq!(
            (m.name.as_str(), vm.file.as_str(), m.cpus, m.memory_mib, m.firmware),
            ("Lab \"VM\" #1", "Lab Disk.vmdk", 2, 2048, Firmware::Uefi)
        );
        let plain = SAMPLE
            .replace("\r\n", "\n")
            .replace("firmware = \"efi\"\n", "")
            .replace("numvcpus = \"2\"\n", "")
            .replace("memsize = \"2048\"", "MemSize = 1024")
            .replace('\n', "\r\n");
        let m = read(format!("\u{feff}{plain}").as_bytes()).unwrap().settings;
        assert_eq!((m.cpus, m.memory_mib, m.firmware), (1, 1024, Firmware::Bios));
    }

    #[test]
    fn reads_utf8_names_and_refuses_names_in_a_legacy_code_page() {
        let named = SAMPLE.replace("Lab |22VM|22 |231", "Büro");
        assert_eq!(read(named.as_bytes()).unwrap().settings.name, "Büro");
        let legacy = named.replace("UTF-8", "windows-1252");
        assert!(reason(&legacy).contains("not UTF-8"));
        let mut latin = SAMPLE.replace("Lab |22VM|22 |231", "B\u{1}ro").into_bytes();
        let at = latin.iter().position(|&b| b == 1).unwrap();
        latin[at] = 0xfc;
        assert!(read(latin.as_slice()).is_err());
        let mut note = legacy.replace("Büro", "Office").replace("Synthetic", "Synth\u{1}tic").into_bytes();
        let at = note.iter().position(|&b| b == 1).unwrap();
        note[at] = 0xe9;
        assert_eq!(read(note.as_slice()).unwrap().settings.name, "Office");
    }

    #[test]
    fn refuses_each_unsupported_machine_with_its_reason() {
        for (before, after, expected) in [
            ("memsize", "checkpoint.vmState = \"Lab.vmss\"\nmemsize", "suspended"),
            ("memsize", "encryption.keySafe = \"vmware:key/list/x\"\nmemsize", "Encrypted"),
            ("memsize", "vtpm.present = \"TRUE\"\nmemsize", "Encrypted"),
            ("memsize", "nvme0:0.present = \"TRUE\"\nnvme0:0.fileName = \"Second.vmdk\"\nmemsize", "exactly one"),
            ("scsi0:0.present = \"TRUE\"", "scsi0:0.present = \"FALSE\"", "exactly one"),
            ("memsize", "scsi0:0.deviceType = \"rawDisk\"\nmemsize", "Raw and physical"),
            ("Lab Disk.vmdk", "../Lab Disk.vmdk", "nearby filename"),
            ("Lab Disk.vmdk", "/vmfs/volumes/x/Lab Disk.vmdk", "nearby filename"),
            ("Lab Disk.vmdk", "C:\\VMs\\Lab Disk.vmdk", "nearby filename"),
            ("Lab Disk.vmdk", "Lab Disk.vdi", ".vmdk disk"),
            ("firmware = \"efi\"", "firmware = \"coreboot\"", "firmware"),
            ("other-64", "arm-other-64", "x86-family"),
            ("memsize = \"2048\"", "memsize = \"lots\"", "key = \"value\""),
            ("memsize", "displayName = \"Twice\"\nmemsize", "key = \"value\""),
            ("\"TRUE\"", "\"TRUE", "key = \"value\""),
            ("|231", "|ZZ", "key = \"value\""),
        ] {
            assert!(SAMPLE.contains(before), "{before}");
            let found = reason(&SAMPLE.replacen(before, after, 1));
            assert!(found.contains(expected), "{after}: {found}");
        }
        assert!(read(vec![b'#'; craft_vmx::MAX_VMX_BYTES as usize + 1].as_slice()).is_err());
    }

    fn sparse(descriptor: &str) -> Cursor<Vec<u8>> {
        let mut data = vec![0; 3 * 512];
        data[..4].copy_from_slice(b"KDMV");
        data[28..36].copy_from_slice(&1_u64.to_le_bytes());
        data[36..44].copy_from_slice(&2_u64.to_le_bytes());
        data[512..512 + descriptor.len()].copy_from_slice(descriptor.as_bytes());
        Cursor::new(data)
    }

    #[test]
    fn names_why_a_disk_layout_is_refused() {
        let text = |kind: &str, parent: &str| {
            format!("# Disk DescriptorFile\nversion=1\nCID=fffffffe\nparentCID={parent}\ncreateType=\"{kind}\"\n")
        };
        for kind in ["monolithicSparse", "streamOptimized"] {
            check_disk(sparse(&text(kind, "ffffffff"))).unwrap();
        }
        let refused = |disk: Cursor<Vec<u8>>| check_disk(disk).unwrap_err().to_string();
        assert!(refused(sparse(&text("monolithicSparse", "1234abcd"))).contains("parent disk"));
        let hint = text("monolithicSparse", "ffffffff") + "parentFileNameHint=\"Base.vmdk\"\n";
        assert!(refused(sparse(&hint)).contains("parent disk"));
        for (kind, expected) in [
            ("twoGbMaxExtentSparse", "split into multiple files"),
            ("monolithicFlat", "preallocated"),
            ("twoGbMaxExtentFlat", "preallocated"),
            ("fullDevice", "Raw and physical"),
            ("partitionedDevice", "Raw and physical"),
            ("vmfs", "Unsupported VMware disk layout"),
        ] {
            let found = refused(Cursor::new(text(kind, "ffffffff").into_bytes()));
            assert!(found.contains(expected), "{kind}: {found}");
        }
        assert!(refused(Cursor::new(vec![0; 4096])).contains("Unsupported VMware disk layout"));
        let mut oversized = sparse(&text("monolithicSparse", "ffffffff"));
        oversized.get_mut()[36..44].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(check_disk(oversized).is_err());
    }
}
