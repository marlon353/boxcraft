//! A descriptor-first single-disk OVF appliance in a POSIX ustar archive.
use super::{BOXCRAFT_NS, map_ovf_error};
use crate::Error;
use boxcraft_model::{Architecture, Definition, Disk, Firmware};
use craft_ovf::{ExportExtension, ExportSpec};
use craft_tar::{MAX_USTAR_FILE_SIZE as MAX_USTAR_MEMBER, UstarWriteError, UstarWriter};
use std::io::{Read, Write};

pub(crate) const DESCRIPTOR_NAME: &str = craft_ovf::DEFAULT_DESCRIPTOR_NAME;
pub(crate) const DISK_NAME: &str = craft_ovf::DEFAULT_DISK_NAME;

/// `disk` gives the architecture and firmware the disk was installed with. `tpm_left_out` records
/// that the source machine had a TPM whose state is not in the appliance.
pub(crate) fn descriptor(
    config: &Definition,
    disk: &Disk,
    capacity: u64,
    length: u64,
    tpm_left_out: bool,
) -> Result<String, Error> {
    let arch = match disk.architecture {
        Architecture::X86 => craft_ovf::Architecture::X86,
        Architecture::X86_64 => craft_ovf::Architecture::X86_64,
        Architecture::Aarch64 => craft_ovf::Architecture::Aarch64,
        Architecture::Native => return Err(Error::Appliance("An appliance needs a disk with a known architecture")),
    };
    let firmware = match disk.firmware {
        Firmware::Bios => craft_ovf::Firmware::Bios,
        Firmware::Uefi => craft_ovf::Firmware::Uefi,
        Firmware::Auto => return Err(Error::Appliance("An appliance needs a disk with BIOS or UEFI firmware")),
    };
    let spec = ExportSpec::new("boxcraft-vm", &config.name, &config.guest, arch, firmware)
        .with_resources(config.cpus, config.memory_mib)
        .with_disk_sizes(capacity, length)
        .with_extension(ExportExtension::new("boxcraft", BOXCRAFT_NS, "BoxCraft machine settings", tpm_left_out));
    craft_ovf::write_descriptor(&spec).map_err(map_ovf_error)
}

fn map_tar_error(err: UstarWriteError) -> Error {
    match err {
        UstarWriteError::FileTooLarge { .. } => {
            Error::Appliance("The compressed VMDK exceeds the OVA ustar member limit")
        }
        UstarWriteError::TruncatedInput { .. } => Error::Appliance("The staged OVA member was truncated"),
        UstarWriteError::Io(io_err) => Error::File(io_err),
        _ => Error::Appliance("Failed to write OVA archive"),
    }
}

pub(crate) fn write_archive(output: impl Write, ovf: &[u8], image: impl Read, length: u64) -> Result<(), Error> {
    if length == 0 || length > MAX_USTAR_MEMBER {
        return Err(Error::Appliance("The compressed VMDK exceeds the OVA ustar member limit"));
    }
    let mut writer = UstarWriter::new(output);
    writer.append_file(DESCRIPTOR_NAME, 0o600, ovf, ovf.len() as u64).map_err(map_tar_error)?;
    writer.append_file(DISK_NAME, 0o600, image, length).map_err(map_tar_error)?;
    let _ = writer.finish().map_err(map_tar_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appliance::{Declared, raw};
    use boxcraft_model::MachineId;
    use proptest::collection;
    use proptest::prelude::{Strategy, any, prop_assert_eq, proptest};
    use proptest::sample::select;
    use std::io::Cursor;

    fn disk(architecture: Architecture, firmware: Firmware) -> Disk {
        Disk { id: MachineId::nil(), gib: 1, architecture, firmware }
    }

    #[test]
    fn archive_has_an_escaped_descriptor_and_exact_disk_range() {
        let config = Definition {
            name: "Lab < A & B >".into(),
            guest: "Linux & BSD".into(),
            cpus: 3,
            memory_mib: 3072,
            ..Definition::default()
        };
        let bytes = [17; 512];
        let x86_64 = disk(Architecture::X86_64, Firmware::Bios);
        let ovf = descriptor(&config, &x86_64, 4096, bytes.len() as u64, false).unwrap();
        let mut archive = Vec::new();
        write_archive(&mut archive, ovf.as_bytes(), bytes.as_slice(), bytes.len() as u64).unwrap();
        let (desc, offset, len) = raw::ova(&mut Cursor::new(&archive)).unwrap();
        assert_eq!(desc.name, config.name);
        assert_eq!(desc.capacity, Some(4096));
        assert_eq!(desc.file, DISK_NAME);
        assert_eq!(&archive[offset as usize..][..len as usize], &bytes);
        assert!(ovf.contains("<vbox:OSType ovf:required=\"false\">Other_64</vbox:OSType>"));
        assert!(write_archive(Vec::new(), ovf.as_bytes(), &[][..], MAX_USTAR_MEMBER + 1).is_err());
        assert!(write_archive(Vec::new(), ovf.as_bytes(), &bytes[..2], bytes.len() as u64).is_err());
    }

    #[test]
    fn every_disk_profile_reads_back_with_its_architecture_firmware_guest_and_resources() {
        let config = Definition {
            name: "Lab".into(),
            guest: "Windows 11 <Arm & more>".into(),
            cpus: 4,
            memory_mib: 8192,
            ..Definition::default()
        };
        for (architecture, firmware) in [
            (Architecture::X86, Firmware::Bios),
            (Architecture::X86_64, Firmware::Bios),
            (Architecture::X86_64, Firmware::Uefi),
            (Architecture::Aarch64, Firmware::Uefi),
        ] {
            let ovf = descriptor(&config, &disk(architecture, firmware), 4096, 512, false).unwrap();
            let read = raw::read_descriptor(ovf.as_bytes()).unwrap().declared;
            let expected = Declared {
                architecture: Some(architecture),
                firmware: Some(firmware),
                guest: Some(config.guest.clone()),
                cpus: Some(4),
                memory_mib: Some(8192),
                tpm_left_out: false,
            };
            assert_eq!(read, expected, "{ovf}");
            // The firmware is also written the way other products read it, and only for UEFI.
            assert_eq!(ovf.contains(r#"vmw:key="firmware" vmw:value="efi""#), firmware == Firmware::Uefi);
            assert_eq!(ovf.contains("UefiVariables>not-exported<"), firmware == Firmware::Uefi);
            // No VirtualBox guest type is guessed for Arm64, and the Arm board is given no IDE controller.
            let arm = architecture == Architecture::Aarch64;
            assert_eq!(ovf.contains("vbox:OSType"), !arm);
            assert_eq!(ovf.contains("IDE Controller"), !arm);
        }
        // A TPM that was left out is recorded, so the import can say so.
        let arm = disk(Architecture::Aarch64, Firmware::Uefi);
        let ovf = descriptor(&config, &arm, 4096, 512, true).unwrap();
        assert!(raw::read_descriptor(ovf.as_bytes()).unwrap().declared.tpm_left_out);
        // A disk whose profile was never resolved is not described.
        for unresolved in [disk(Architecture::Native, Firmware::Uefi), disk(Architecture::X86_64, Firmware::Auto)] {
            assert!(descriptor(&config, &unresolved, 4096, 512, false).is_err());
        }
    }

    // Names the reader keeps as written: no surrounding whitespace, and markup characters escaped.
    const NAME: &str = "[A-Za-z0-9<>&\"'_é漢-]([A-Za-z0-9<>&\"' _é漢-]{0,30}[A-Za-z0-9<>&\"'_é漢-])?";

    proptest! {
        #![proptest_config(craft_testkit::prop::config(256))]

        #[test]
        fn an_exported_appliance_reads_back_as_written(
            name in NAME,
            guest in NAME,
            cpus in 1_u16..=256,
            memory_mib in 4_u32..=1 << 20,
            (architecture, firmware) in select(vec![
                (Architecture::X86, Firmware::Bios),
                (Architecture::X86_64, Firmware::Bios),
                (Architecture::X86_64, Firmware::Uefi),
                (Architecture::Aarch64, Firmware::Uefi),
            ]),
            tpm_left_out in any::<bool>(),
            sectors in 1_u64..=1 << 20,
            bytes in (1_usize..=6).prop_flat_map(|n| collection::vec(any::<u8>(), n * 512)),
        ) {
            let config = Definition { name, guest, cpus, memory_mib, ..Definition::default() };
            let capacity = sectors * 512;
            let length = bytes.len() as u64;
            let ovf = descriptor(&config, &disk(architecture, firmware), capacity, length, tpm_left_out).unwrap();
            let mut archive = Vec::new();
            write_archive(&mut archive, ovf.as_bytes(), bytes.as_slice(), length).unwrap();
            let (desc, offset, len) = raw::ova(&mut Cursor::new(&archive)).unwrap();
            let expected = Declared {
                architecture: Some(architecture),
                firmware: Some(firmware),
                guest: Some(config.guest.clone()),
                cpus: Some(cpus),
                memory_mib: Some(memory_mib),
                tpm_left_out,
            };
            prop_assert_eq!(&desc.name, &config.name);
            prop_assert_eq!(desc.declared, expected);
            prop_assert_eq!(desc.capacity, Some(capacity));
            prop_assert_eq!(&archive[offset as usize..][..len as usize], bytes.as_slice());
        }
    }

    #[test]
    fn another_products_descriptor_gives_what_it_says_and_nothing_is_guessed() {
        let config = Definition { name: "Lab".into(), cpus: 2, memory_mib: 1024, ..Definition::default() };
        let ours = descriptor(&config, &disk(Architecture::X86_64, Firmware::Uefi), 4096, 512, false).unwrap();
        let start = ours.find("    <boxcraft:MachineSection").unwrap();
        let end = ours.find("</boxcraft:MachineSection>\n").unwrap() + "</boxcraft:MachineSection>\n".len();
        // Without BoxCraft's section the firmware still comes from the VMware key, and no architecture or guest.
        let foreign = format!("{}{}", &ours[..start], &ours[end..]);
        let read = raw::read_descriptor(foreign.as_bytes()).unwrap().declared;
        assert_eq!((read.firmware, read.architecture, &read.guest), (Some(Firmware::Uefi), None, &None));
        assert_eq!((read.cpus, read.memory_mib), (Some(2), Some(1024)));
        // Memory in OVF 1.0's named units reads the same. An unknown unit or a second item is not guessed at.
        let named = foreign
            .replace("byte * 2^20", "GigaBytes")
            .replace("<rasd:VirtualQuantity>1024<", "<rasd:VirtualQuantity>3<");
        assert_eq!(raw::read_descriptor(named.as_bytes()).unwrap().declared.memory_mib, Some(3072));
        let unknown = foreign.replace("byte * 2^20", "pages");
        assert_eq!(raw::read_descriptor(unknown.as_bytes()).unwrap().declared.memory_mib, None);
        let cpu = foreign.find("      <Item>").unwrap();
        let item_end = foreign[cpu..].find("</Item>\n").unwrap() + "</Item>\n".len();
        let twice = format!("{}{}{}", &foreign[..cpu], &foreign[cpu..cpu + item_end], &foreign[cpu..]);
        assert_eq!(raw::read_descriptor(twice.as_bytes()).unwrap().declared.cpus, None);
        // Values BoxCraft cannot use are treated as not said, so the import asks.
        let odd = ours
            .replace("Architecture>x86_64<", "Architecture>riscv64<")
            .replace("Firmware>uefi<", "Firmware>auto<")
            .replace(r#"vmw:value="efi""#, r#"vmw:value="coreboot""#)
            .replace("<rasd:VirtualQuantity>2<", "<rasd:VirtualQuantity>0<");
        let read = raw::read_descriptor(odd.as_bytes()).unwrap().declared;
        assert_eq!((read.architecture, read.firmware, read.cpus), (None, None, None));
    }
}
