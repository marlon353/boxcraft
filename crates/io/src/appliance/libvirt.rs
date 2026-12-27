//! Read metadata and local disk references for one cold libvirt/QEMU domain XML file
//! via `craft-libvirt-xml`.
use super::Error;
use crate::storage::VirtualBoxMetadata;
use boxcraft_model::{Architecture, Firmware};
use std::io::Read;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DiskFormat {
    Raw,
    Qcow2,
    Vdi,
    Vhd,
    Vmdk,
}

impl DiskFormat {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Qcow2 => "qcow2",
            Self::Vdi => "vdi",
            Self::Vhd => "vhd",
            Self::Vmdk => "vmdk",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DiskSpec {
    pub path: PathBuf,
    pub format: DiskFormat,
}

#[derive(Debug)]
pub(crate) struct Machine {
    pub disks: Vec<DiskSpec>,
    pub settings: VirtualBoxMetadata,
}

fn map_error(err: craft_libvirt_xml::Error) -> Error {
    match err {
        craft_libvirt_xml::Error::Malformed => {
            Error::Appliance("Expected a cold libvirt QEMU/KVM domain XML with 1 to 4 local file disks")
        }
        craft_libvirt_xml::Error::TooLarge { .. } => Error::Appliance("Libvirt domain XML exceeds 1 MiB"),
        craft_libvirt_xml::Error::Xml(msg) => Error::Disk(format!("Invalid libvirt domain XML: {msg}")),
        craft_libvirt_xml::Error::UnsupportedHypervisor => {
            Error::Appliance("Only libvirt QEMU/KVM domain XML files (<domain type='kvm|qemu'>) are supported")
        }
        craft_libvirt_xml::Error::UnsupportedOsType => Error::Appliance("Only HVM libvirt domains can be imported"),
        craft_libvirt_xml::Error::UnsupportedArchitecture => Error::Appliance("Unsupported libvirt guest architecture"),
        craft_libvirt_xml::Error::Arm64RequiresUefi => Error::Appliance("An Arm64 machine needs UEFI firmware"),
        craft_libvirt_xml::Error::UnsupportedMemoryUnit => {
            Error::Appliance("Unsupported memory unit in libvirt domain XML")
        }
        craft_libvirt_xml::Error::InvalidDiskPath => Error::Appliance("Libvirt disk source path is invalid"),
        craft_libvirt_xml::Error::NetworkOrDevicePath => {
            Error::Appliance("Network share and device paths are not supported in libvirt domain XML")
        }
        craft_libvirt_xml::Error::RelativeOrParentPath => {
            Error::Appliance("Libvirt disk source must be an absolute local path without '..'")
        }
        craft_libvirt_xml::Error::UnsupportedDeviceKind => {
            Error::Appliance("Physical or LUN libvirt disks cannot be imported")
        }
        craft_libvirt_xml::Error::NonFileDisk => {
            Error::Appliance("Only local file-backed libvirt disks can be imported")
        }
        craft_libvirt_xml::Error::EncryptedDisk => Error::Appliance("Encrypted libvirt disks cannot be imported"),
        craft_libvirt_xml::Error::BackingStoreUnsupported | craft_libvirt_xml::Error::ExternalDataStoreUnsupported => {
            Error::Appliance("Libvirt disks with backing files cannot be imported; flatten the disk first")
        }
        craft_libvirt_xml::Error::InvalidBootOrder => Error::Appliance("Invalid disk boot order in libvirt domain XML"),
        craft_libvirt_xml::Error::DuplicateBootOrder => {
            Error::Appliance("Duplicate disk boot order in libvirt domain XML")
        }
        craft_libvirt_xml::Error::DuplicateDiskPath => {
            Error::Appliance("Multiple libvirt disk entries reference the same file")
        }
        craft_libvirt_xml::Error::UnsupportedDriverFormat => Error::Appliance("Unsupported libvirt disk driver format"),
        craft_libvirt_xml::Error::UnsupportedDiskFormat => Error::Appliance("Unsupported libvirt disk format"),
        craft_libvirt_xml::Error::TooManyDisks { .. } => {
            Error::Appliance("Libvirt import supports at most 4 local disks")
        }
        craft_libvirt_xml::Error::NoDisks => {
            Error::Appliance("Choose a libvirt domain XML with at least one local disk")
        }
        craft_libvirt_xml::Error::Io(io_err) => Error::File(io_err),
        _ => Error::Appliance("Expected a cold libvirt QEMU/KVM domain XML with 1 to 4 local file disks"),
    }
}

pub(crate) fn read(input: impl Read) -> Result<Machine, Error> {
    let parsed = craft_libvirt_xml::read_domain(input).map_err(map_error)?;
    let architecture = parsed
        .architecture
        .map(|arch| match arch {
            craft_libvirt_xml::Architecture::X86 => Ok(Architecture::X86),
            craft_libvirt_xml::Architecture::X86_64 => Ok(Architecture::X86_64),
            craft_libvirt_xml::Architecture::Aarch64 => Ok(Architecture::Aarch64),
            _ => Err(Error::Appliance("Unsupported libvirt guest architecture")),
        })
        .transpose()?;
    let firmware = match parsed.firmware {
        craft_libvirt_xml::Firmware::Bios => Firmware::Bios,
        craft_libvirt_xml::Firmware::Uefi => Firmware::Uefi,
        _ => Firmware::Bios,
    };
    let disks = parsed
        .disks
        .into_iter()
        .map(|d| {
            let format = match d.format {
                craft_libvirt_xml::DiskFormat::Raw => DiskFormat::Raw,
                craft_libvirt_xml::DiskFormat::Qcow2 => DiskFormat::Qcow2,
                craft_libvirt_xml::DiskFormat::Vdi => DiskFormat::Vdi,
                craft_libvirt_xml::DiskFormat::Vhd => DiskFormat::Vhd,
                craft_libvirt_xml::DiskFormat::Vmdk => DiskFormat::Vmdk,
                _ => return Err(Error::Appliance("Unsupported libvirt disk format")),
            };
            Ok(DiskSpec { path: d.path, format })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(Machine {
        disks,
        settings: VirtualBoxMetadata {
            name: parsed.name,
            architecture,
            guest: None,
            cpus: parsed.cpus,
            memory_mib: parsed.memory_mib,
            firmware,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const GNOME_BOXES_XML: &str = r#"<domain type='kvm'>
  <name>fedora42</name>
  <title>Fedora 42 Workstation</title>
  <memory unit='KiB'>4194304</memory>
  <vcpu placement='static'>4</vcpu>
  <os>
    <type arch='x86_64' machine='pc-q35-8.2'>hvm</type>
    <loader readonly='yes' type='pflash'>/usr/share/edk2/ovmf/OVMF_CODE.fd</loader>
    <nvram>/home/user/.config/libvirt/qemu/nvram/fedora42_VARS.fd</nvram>
  </os>
  <devices>
    <disk type='file' device='disk'>
      <driver name='qemu' type='qcow2'/>
      <source file='/home/user/.local/share/gnome-boxes/images/fedora42'/>
      <target dev='vda' bus='virtio'/>
    </disk>
    <disk type='file' device='cdrom'>
      <driver name='qemu' type='raw'/>
      <source file='/home/user/Downloads/fedora.iso'/>
      <readonly/>
    </disk>
    <tpm model='tpm-crb'/>
  </devices>
</domain>"#;

    #[test]
    fn parses_gnome_boxes_and_virt_manager_domain_xml() {
        let vm = read(Cursor::new(GNOME_BOXES_XML)).unwrap();
        assert_eq!(vm.settings.name, "Fedora 42 Workstation");
        assert_eq!(vm.settings.cpus, 4);
        assert_eq!(vm.settings.memory_mib, 4096);
        assert_eq!(vm.settings.architecture, Some(Architecture::X86_64));
        assert_eq!(vm.settings.firmware, Firmware::Uefi);
        assert_eq!(
            vm.disks,
            vec![DiskSpec {
                path: PathBuf::from("/home/user/.local/share/gnome-boxes/images/fedora42"),
                format: DiskFormat::Qcow2,
            }]
        );

        let bios_xml = r#"<domain type='qemu'>
          <name>Legacy</name>
          <memory unit='GiB'>2</memory>
          <vcpu>2</vcpu>
          <os><type arch='i686'>hvm</type></os>
          <devices>
            <disk type='file' device='disk'>
              <source file='/tmp/legacy.vdi'/>
            </disk>
          </devices>
        </domain>"#;
        let bios = read(Cursor::new(bios_xml)).unwrap();
        assert_eq!(bios.settings.name, "Legacy");
        assert_eq!(bios.settings.architecture, Some(Architecture::X86));
        assert_eq!(bios.settings.firmware, Firmware::Bios);
        assert_eq!(bios.settings.memory_mib, 2048);
        assert_eq!(bios.disks[0].format, DiskFormat::Vdi);
    }

    #[test]
    fn rejects_dtd_non_kvm_encrypted_backed_block_relative_and_oversized_disks() {
        assert!(read(Cursor::new(format!("<!DOCTYPE domain []>{GNOME_BOXES_XML}"))).is_err());
        assert!(
            read(Cursor::new(GNOME_BOXES_XML.replace("type='kvm'", "type='lxc'")))
                .unwrap_err()
                .to_string()
                .contains("QEMU/KVM")
        );
        assert!(
            read(Cursor::new(
                GNOME_BOXES_XML.replace("<target dev='vda' bus='virtio'/>", "<encryption format='luks'/>")
            ))
            .unwrap_err()
            .to_string()
            .contains("Encrypted")
        );
        assert!(
            read(Cursor::new(GNOME_BOXES_XML.replace(
                "<target dev='vda' bus='virtio'/>",
                "<backingStore type='file'><source file='/tmp/base.qcow2'/></backingStore>"
            )))
            .unwrap_err()
            .to_string()
            .contains("backing files")
        );
        assert!(
            read(Cursor::new(GNOME_BOXES_XML.replace("type='file' device='disk'", "type='block' device='disk'")))
                .unwrap_err()
                .to_string()
                .contains("local file-backed")
        );
        assert!(
            read(Cursor::new(
                GNOME_BOXES_XML
                    .replace("/home/user/.local/share/gnome-boxes/images/fedora42", "/home/user/../etc/passwd")
            ))
            .unwrap_err()
            .to_string()
            .contains("'..'")
        );
        assert!(
            read(Cursor::new(GNOME_BOXES_XML.replace("arch='x86_64'", "arch='ppc64'")))
                .unwrap_err()
                .to_string()
                .contains("architecture")
        );
        assert!(
            read(Cursor::new(GNOME_BOXES_XML.replace("type='qcow2'", "type='qed'")))
                .unwrap_err()
                .to_string()
                .contains("driver format")
        );
        assert!(
            read(Cursor::new(GNOME_BOXES_XML.replace(">hvm<", ">linux<"))).unwrap_err().to_string().contains("HVM")
        );
        assert!(
            read(Cursor::new(GNOME_BOXES_XML.replace("device='disk'", "device='lun'")))
                .unwrap_err()
                .to_string()
                .contains("LUN")
        );
        assert!(
            read(Cursor::new(GNOME_BOXES_XML.replace("unit='KiB'", "unit='bogus'")))
                .unwrap_err()
                .to_string()
                .contains("memory unit")
        );
        assert!(read(Cursor::new("<notdomain/>")).is_err());
        assert!(
            read(Cursor::new(
                GNOME_BOXES_XML.replace("/home/user/.local/share/gnome-boxes/images/fedora42", "relative/disk.qcow2")
            ))
            .unwrap_err()
            .to_string()
            .contains("absolute")
        );

        let arm_bios = r#"<domain type='qemu'>
          <name>ArmBios</name>
          <memory unit='MiB'>1024</memory>
          <os><type arch='aarch64'>hvm</type></os>
          <devices><disk type='file' device='disk'><driver type='raw'/><source file='/tmp/a.img'/></disk></devices>
        </domain>"#;
        assert!(read(Cursor::new(arm_bios)).unwrap_err().to_string().contains("UEFI"));
        let arm_uefi = arm_bios.replace("<os>", "<os firmware='efi'>");
        let parsed_arm = read(Cursor::new(arm_uefi)).unwrap();
        assert_eq!(parsed_arm.settings.architecture, Some(Architecture::Aarch64));
        assert_eq!(parsed_arm.settings.firmware, Firmware::Uefi);
        assert_eq!(parsed_arm.settings.cpus, 1);
        assert_eq!(parsed_arm.disks[0].format, DiskFormat::Raw);

        let dup_xml = r#"<domain type='kvm'>
          <name>Dup</name>
          <memory unit='MB'>2048</memory>
          <os><type arch='x86_64'>hvm</type></os>
          <devices>
            <disk type='file' device='disk'><driver type='vmdk'/><source file='/tmp/a.vmdk'/></disk>
            <disk type='file' device='disk'><driver type='vmdk'/><source file='/tmp/a.vmdk'/></disk>
          </devices>
        </domain>"#;
        assert!(read(Cursor::new(dup_xml)).unwrap_err().to_string().contains("same file"));

        let no_disk_xml = r#"<domain type='kvm'>
          <name>Empty</name>
          <memory unit='GB'>1</memory>
          <os><type arch='x86_64'>hvm</type></os>
          <devices><disk type='file' device='floppy'><source file='/tmp/f.img'/></disk></devices>
        </domain>"#;
        assert!(read(Cursor::new(no_disk_xml)).unwrap_err().to_string().contains("at least one"));

        let five_disks_xml = r#"<domain type='kvm'>
          <name>TooMany</name>
          <memory unit='TiB'>1</memory>
          <os><type arch='x86_64'>hvm</type></os>
          <devices>
            <disk type='file' device='disk'><driver type='raw'/><source file='/tmp/1.raw'/></disk>
            <disk type='file' device='disk'><driver type='raw'/><source file='/tmp/2.raw'/></disk>
            <disk type='file' device='disk'><driver type='raw'/><source file='/tmp/3.raw'/></disk>
            <disk type='file' device='disk'><driver type='raw'/><source file='/tmp/4.raw'/></disk>
            <disk type='file' device='disk'><driver type='raw'/><source file='/tmp/5.raw'/></disk>
          </devices>
        </domain>"#;
        assert!(read(Cursor::new(five_disks_xml)).unwrap_err().to_string().contains("at most 4"));

        for (unit, raw, expected_mib) in [
            ("bytes", "10485760", 10),
            ("kib", "2097152", 2048),
            ("KB", "1048576", 1000),
            ("mib", "512", 512),
            ("MB", "1024", 977),
            ("gib", "2", 2048),
            ("GB", "2", 1908),
            ("TB", "1", 953_675),
        ] {
            let xml = format!(
                "<domain type='kvm'><name>Mem</name><memory unit='{unit}'>{raw}</memory><os><type>hvm</type></os><devices><disk type='file' device='disk'><driver type='vpc'/><source file='/tmp/d.vhd'/></disk></devices></domain>"
            );
            let parsed = read(Cursor::new(xml)).unwrap();
            assert_eq!(parsed.settings.memory_mib, expected_mib, "unit={unit}");
            assert_eq!(parsed.disks[0].format, DiskFormat::Vhd);
        }

        let current_vcpu = GNOME_BOXES_XML.replace("<vcpu placement='static'>4</vcpu>", "<vcpu current='2'>8</vcpu>");
        assert_eq!(read(Cursor::new(&current_vcpu)).unwrap().settings.cpus, 2);
        assert!(
            read(Cursor::new(
                GNOME_BOXES_XML.replace("<vcpu placement='static'>4</vcpu>", "<vcpu current='9'>8</vcpu>")
            ))
            .is_err()
        );
        assert!(
            read(Cursor::new(
                GNOME_BOXES_XML.replace("<vcpu placement='static'>4</vcpu>", "<vcpu current='0'>8</vcpu>")
            ))
            .is_err()
        );

        let ordered_xml = r#"<domain type='kvm'>
          <name>Ordered</name>
          <memory unit='MiB'>1024</memory>
          <os><type arch='x86_64'>hvm</type></os>
          <devices>
            <disk type='file' device='disk'><driver type='raw'/><source file='/tmp/data.raw'/></disk>
            <disk type='file' device='disk'><driver type='qcow2'/><source file='/tmp/boot.qcow2'/><boot order='1'/></disk>
            <disk type='file' device='disk'><driver type='raw'/><source file='/tmp/second.raw'/><boot order='2'/></disk>
          </devices>
        </domain>"#;
        let ordered = read(Cursor::new(ordered_xml)).unwrap();
        assert_eq!(
            ordered.disks.iter().map(|d| d.path.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            vec!["/tmp/boot.qcow2", "/tmp/second.raw", "/tmp/data.raw"]
        );
        let dup_boot = ordered_xml.replace("order='2'", "order='1'");
        assert!(read(Cursor::new(dup_boot)).unwrap_err().to_string().contains("Duplicate disk boot order"));
        let bad_boot = ordered_xml.replace("order='2'", "order='0'");
        assert!(read(Cursor::new(bad_boot)).unwrap_err().to_string().contains("Invalid disk boot order"));

        for share in [r"\\server\share\disk.qcow2", "//server/share/disk.qcow2", r"\\.\PhysicalDrive0"] {
            let unc_xml = GNOME_BOXES_XML.replace("/home/user/.local/share/gnome-boxes/images/fedora42", share);
            assert!(
                read(Cursor::new(unc_xml)).unwrap_err().to_string().contains("Network share"),
                "expected share rejection for {share}"
            );
        }
    }
}
