//! A descriptor-first single-disk OVF appliance in a POSIX ustar archive.
use super::{BOXCRAFT_NS, RASD_NS, TPM_LEFT_OUT, VMW_NS};
use crate::Error;
use boxcraft_model::{Architecture, Definition, Disk, Firmware};
use std::io::{self, Read, Write};

pub(crate) const DESCRIPTOR_NAME: &str = "appliance.ovf";
pub(crate) const DISK_NAME: &str = "disk.vmdk";
const MAX_USTAR_MEMBER: u64 = 0o77_777_777_777;

/// `disk` gives the architecture and firmware the disk was installed with. `tpm_left_out` records
/// that the source machine had a TPM whose state is not in the appliance.
pub(crate) fn descriptor(
    config: &Definition,
    disk: &Disk,
    capacity: u64,
    length: u64,
    tpm_left_out: bool,
) -> Result<String, Error> {
    // OVF has no architecture field. VirtualBox's guest-type hint tells a 32-bit from a 64-bit x86
    // guest; no hint is written for Arm64, and BoxCraft's own section names all three.
    let (arch, hint, controller) = match disk.architecture {
        Architecture::X86 => ("x86", Some("Other"), IDE),
        Architecture::X86_64 => ("x86_64", Some("Other_64"), IDE),
        Architecture::Aarch64 => ("aarch64", None, SATA),
        Architecture::Native => return Err(Error::Appliance("An appliance needs a disk with a known architecture")),
    };
    let (firmware, uefi) = match disk.firmware {
        Firmware::Bios => ("bios", false),
        Firmware::Uefi => ("uefi", true),
        Firmware::Auto => return Err(Error::Appliance("An appliance needs a disk with BIOS or UEFI firmware")),
    };
    if !config.name.chars().chain(config.guest.chars()).all(craft_xml::is_xml_char) {
        return Err(Error::Appliance("The machine or guest name contains a character XML cannot represent"));
    }
    let name = craft_xml::esc(&config.name);
    let guest = craft_xml::esc(&config.guest);
    let cpus = config.cpus;
    let memory = config.memory_mib;
    let label = Architecture::label(disk.architecture);
    let boot = disk.firmware.label();
    let hint =
        hint.map_or(String::new(), |kind| format!("\n      <vbox:OSType ovf:required=\"false\">{kind}</vbox:OSType>"));
    let efi =
        if uefi { "\n      <vmw:Config ovf:required=\"false\" vmw:key=\"firmware\" vmw:value=\"efi\"/>" } else { "" };
    // The variables file stays with the source machine: it belongs to one firmware build.
    let variables = if uefi { "\n      <boxcraft:UefiVariables>not-exported</boxcraft:UefiVariables>" } else { "" };
    let tpm = if tpm_left_out { format!("\n      <boxcraft:Tpm>{TPM_LEFT_OUT}</boxcraft:Tpm>") } else { String::new() };
    // OVF 1.x: CPU (3), memory (4), a disk controller (IDE 5, or 20 with AHCI for SATA) and the disk (17).
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Envelope xmlns="http://schemas.dmtf.org/ovf/envelope/1"
          xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1"
          xmlns:vssd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_VirtualSystemSettingData"
          xmlns:rasd="{RASD_NS}"
          xmlns:vbox="http://www.virtualbox.org/ovf/machine"
          xmlns:vmw="{VMW_NS}"
          xmlns:boxcraft="{BOXCRAFT_NS}">
  <References><File ovf:id="file1" ovf:href="{DISK_NAME}" ovf:size="{length}"/></References>
  <DiskSection>
    <Info>Virtual disks</Info>
    <Disk ovf:diskId="disk1" ovf:fileRef="file1" ovf:capacity="{capacity}" ovf:capacityAllocationUnits="byte"
          ovf:format="http://www.vmware.com/interfaces/specifications/vmdk.html#streamOptimized"/>
  </DiskSection>
  <VirtualSystem ovf:id="boxcraft-vm">
    <Info>Powered-off {label} machine for {boot} boot</Info>
    <Name>{name}</Name>
    <OperatingSystemSection ovf:id="1">
      <Info>Guest operating system</Info>
      <Description>{guest}</Description>{hint}
    </OperatingSystemSection>
    <VirtualHardwareSection>
      <Info>Virtual hardware</Info>
      <System>
        <vssd:ElementName>Virtual Hardware Family</vssd:ElementName>
        <vssd:InstanceID>0</vssd:InstanceID>
        <vssd:VirtualSystemIdentifier>boxcraft-vm</vssd:VirtualSystemIdentifier>
        <vssd:VirtualSystemType>virtualbox-2.2</vssd:VirtualSystemType>
      </System>
      <Item>
        <rasd:AllocationUnits>count</rasd:AllocationUnits>
        <rasd:ElementName>Virtual CPUs</rasd:ElementName>
        <rasd:InstanceID>1</rasd:InstanceID>
        <rasd:ResourceType>3</rasd:ResourceType>
        <rasd:VirtualQuantity>{cpus}</rasd:VirtualQuantity>
      </Item>
      <Item>
        <rasd:AllocationUnits>byte * 2^20</rasd:AllocationUnits>
        <rasd:ElementName>Memory</rasd:ElementName>
        <rasd:InstanceID>2</rasd:InstanceID>
        <rasd:ResourceType>4</rasd:ResourceType>
        <rasd:VirtualQuantity>{memory}</rasd:VirtualQuantity>
      </Item>
      <Item>
        <rasd:Address>0</rasd:Address>
{controller}
      </Item>
      <Item>
        <rasd:AddressOnParent>0</rasd:AddressOnParent>
        <rasd:ElementName>Virtual Disk</rasd:ElementName>
        <rasd:HostResource>ovf:/disk/disk1</rasd:HostResource>
        <rasd:InstanceID>4</rasd:InstanceID>
        <rasd:Parent>3</rasd:Parent>
        <rasd:ResourceType>17</rasd:ResourceType>
      </Item>{efi}
    </VirtualHardwareSection>
    <boxcraft:MachineSection ovf:required="false">
      <Info>BoxCraft machine settings</Info>
      <boxcraft:Architecture>{arch}</boxcraft:Architecture>
      <boxcraft:Firmware>{firmware}</boxcraft:Firmware>
      <boxcraft:Guest>{guest}</boxcraft:Guest>{variables}{tpm}
    </boxcraft:MachineSection>
  </VirtualSystem>
</Envelope>
"#
    ))
}

const IDE: &str = "        <rasd:ElementName>IDE Controller</rasd:ElementName>
        <rasd:InstanceID>3</rasd:InstanceID>
        <rasd:ResourceSubType>PIIX4</rasd:ResourceSubType>
        <rasd:ResourceType>5</rasd:ResourceType>";
// The Arm board has no IDE ports. The item is a hint for other products: BoxCraft chooses the
// devices of an imported machine from its architecture and guest label.
const SATA: &str = "        <rasd:ElementName>SATA Controller</rasd:ElementName>
        <rasd:InstanceID>3</rasd:InstanceID>
        <rasd:ResourceSubType>AHCI</rasd:ResourceSubType>
        <rasd:ResourceType>20</rasd:ResourceType>";

pub(crate) fn write_archive(mut output: impl Write, ovf: &[u8], image: impl Read, length: u64) -> Result<(), Error> {
    if length == 0 || length > MAX_USTAR_MEMBER {
        return Err(Error::Appliance("The compressed VMDK exceeds the OVA ustar member limit"));
    }
    member(&mut output, DESCRIPTOR_NAME, ovf, ovf.len() as u64)?;
    member(&mut output, DISK_NAME, image, length)?;
    output.write_all(&[0; 1024])?;
    Ok(())
}

// craft-tar currently reads archives. Write only the fixed regular-file names
// above, with no extensions or variable owner, path, or device data.
fn member(out: &mut impl Write, name: &str, content: impl Read, length: u64) -> Result<(), Error> {
    let mut header = [0; 512];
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
    if io::copy(&mut content.take(length), out)? != length {
        return Err(Error::Appliance("The staged OVA member was truncated"));
    }
    out.write_all(&[0; 512][..((512 - length % 512) % 512) as usize])?;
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
