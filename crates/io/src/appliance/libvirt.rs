//! Read metadata and local disk references for one cold libvirt/QEMU domain XML file
//! (such as GNOME Boxes or virt-manager domain definitions) based on the published libvirt
//! domain XML format (<https://libvirt.org/formatdomain.html>). Never opens disks or resolves
//! external entities, URLs, or block devices.
use super::Error;
use crate::storage::VirtualBoxMetadata;
use boxcraft_model::{Architecture, Firmware};
use craft_xml::{Doctype, El, Limits, Options};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_LIBVIRT_XML: usize = 1024 * 1024;
const MAX_DISKS: usize = 4;
const INVALID: Error = Error::Appliance("Expected a cold libvirt QEMU/KVM domain XML with 1 to 4 local file disks");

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

    fn from_driver(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "raw" => Some(Self::Raw),
            "qcow2" => Some(Self::Qcow2),
            "vdi" => Some(Self::Vdi),
            "vpc" | "vhd" => Some(Self::Vhd),
            "vmdk" => Some(Self::Vmdk),
            _ => None,
        }
    }

    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        match ext.to_ascii_lowercase().as_str() {
            "raw" | "img" => Some(Self::Raw),
            "qcow2" => Some(Self::Qcow2),
            "vdi" => Some(Self::Vdi),
            "vhd" => Some(Self::Vhd),
            "vmdk" => Some(Self::Vmdk),
            _ => None,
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

fn clean_label(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty() && trimmed.chars().count() <= 80 && !trimmed.chars().any(char::is_control))
        .then(|| trimmed.to_owned())
}

fn parse_memory_mib(node: &El) -> Result<u32, Error> {
    let raw = node.text().trim().parse::<u64>().map_err(|_| INVALID)?;
    if raw == 0 {
        return Err(INVALID);
    }
    let unit = node.attr("unit").unwrap_or("KiB");
    let mib = match unit.to_ascii_lowercase().as_str() {
        "b" | "bytes" => raw.div_ceil(1024 * 1024),
        "k" | "kib" => raw.div_ceil(1024),
        "kb" => raw.checked_mul(1000).ok_or(INVALID)?.div_ceil(1024 * 1024),
        "m" | "mib" => raw,
        "mb" => raw.checked_mul(1_000_000).ok_or(INVALID)?.div_ceil(1024 * 1024),
        "g" | "gib" => raw.checked_mul(1024).ok_or(INVALID)?,
        "gb" => raw.checked_mul(1_000_000_000).ok_or(INVALID)?.div_ceil(1024 * 1024),
        "t" | "tib" => raw.checked_mul(1024 * 1024).ok_or(INVALID)?,
        "tb" => raw.checked_mul(1_000_000_000_000).ok_or(INVALID)?.div_ceil(1024 * 1024),
        _ => return Err(Error::Appliance("Unsupported memory unit in libvirt domain XML")),
    };
    u32::try_from(mib).ok().filter(|n| (4..=16_777_216).contains(n)).ok_or(INVALID)
}

fn parse_vcpus(xml: &El) -> Result<u16, Error> {
    let Some(node) = xml.child("vcpu") else { return Ok(1) };
    let max = node.text().trim().parse::<u16>().ok().filter(|n| (1..=1024).contains(n)).ok_or(INVALID)?;
    match node.attr("current") {
        Some(raw) => {
            let current = raw.trim().parse::<u16>().ok().filter(|n| (1..=max).contains(n)).ok_or(INVALID)?;
            Ok(current)
        }
        None => Ok(max),
    }
}

fn validate_local_disk_path(raw: &str) -> Result<PathBuf, Error> {
    if raw.is_empty() || raw.len() > 4096 || raw.chars().any(char::is_control) {
        return Err(Error::Appliance("Libvirt disk source path is invalid"));
    }
    if raw.starts_with("\\\\") || raw.starts_with("//") {
        return Err(Error::Appliance("Network share and device paths are not supported in libvirt domain XML"));
    }
    if raw.split(['/', '\\']).any(|part| part == "..") {
        return Err(Error::Appliance("Libvirt disk source must be an absolute local path without '..'"));
    }
    let path = PathBuf::from(raw);
    if path.components().any(|c| match c {
        Component::Prefix(prefix) => matches!(
            prefix.kind(),
            std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..) | std::path::Prefix::DeviceNS(..)
        ),
        _ => false,
    }) {
        return Err(Error::Appliance("Network share and device paths are not supported in libvirt domain XML"));
    }
    let is_abs = path.is_absolute() || raw.starts_with('/');
    if !is_abs || path.components().any(|c| matches!(c, Component::ParentDir)) || path.file_name().is_none() {
        return Err(Error::Appliance("Libvirt disk source must be an absolute local path without '..'"));
    }
    Ok(path)
}

fn parse_firmware(os: &El) -> Firmware {
    if os.attr("firmware").is_some_and(|v| v.eq_ignore_ascii_case("efi")) || os.child("nvram").is_some() {
        return Firmware::Uefi;
    }
    if let Some(loader) = os.child("loader") {
        let lower = loader.text().to_ascii_lowercase();
        if loader.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("pflash"))
            || lower.contains("ovmf")
            || lower.contains("aavmf")
            || lower.contains("efi")
        {
            return Firmware::Uefi;
        }
    }
    Firmware::Bios
}

pub(crate) fn read(input: impl Read) -> Result<Machine, Error> {
    let mut bytes = Vec::new();
    input.take((MAX_LIBVIRT_XML + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_LIBVIRT_XML {
        return Err(Error::Appliance("Libvirt domain XML exceeds 1 MiB"));
    }
    let mut options = Options::default().strict().with_limits(Limits {
        max_input: MAX_LIBVIRT_XML,
        max_depth: 64,
        max_nodes: 20_000,
        max_elements: 10_000,
        max_attrs: 128,
        max_attrs_total: 20_000,
    });
    options.doctype = Doctype::Reject;
    let xml = options.parse(&bytes).map_err(|error| Error::Disk(format!("Invalid libvirt domain XML: {error}")))?;
    if !xml.is("domain") {
        return Err(INVALID);
    }
    match xml.attr("type") {
        Some(kind) if kind.eq_ignore_ascii_case("kvm") || kind.eq_ignore_ascii_case("qemu") => {}
        _ => {
            return Err(Error::Appliance(
                "Only libvirt QEMU/KVM domain XML files (<domain type='kvm|qemu'>) are supported",
            ));
        }
    }

    let name = xml
        .child_text("title")
        .as_deref()
        .and_then(clean_label)
        .or_else(|| xml.child_text("name").as_deref().and_then(clean_label))
        .ok_or(INVALID)?;

    let cpus = parse_vcpus(&xml)?;
    let memory_mib = xml.child("memory").ok_or(INVALID).and_then(parse_memory_mib)?;

    let os = xml.child("os").ok_or(INVALID)?;
    let os_type = os.child("type").ok_or(INVALID)?;
    if !os_type.text().trim().eq_ignore_ascii_case("hvm") {
        return Err(Error::Appliance("Only HVM libvirt domains can be imported"));
    }
    let architecture = match os_type.attr("arch") {
        Some("x86_64") => Some(Architecture::X86_64),
        Some("i686" | "i386") => Some(Architecture::X86),
        Some("aarch64") => Some(Architecture::Aarch64),
        None => None,
        Some(_) => return Err(Error::Appliance("Unsupported libvirt guest architecture")),
    };
    let firmware = parse_firmware(os);
    if architecture == Some(Architecture::Aarch64) && firmware != Firmware::Uefi {
        return Err(Error::Appliance("An Arm64 machine needs UEFI firmware"));
    }

    let devices = xml.child("devices").ok_or(INVALID)?;
    let mut disks: Vec<(Option<u32>, usize, DiskSpec)> = Vec::new();
    let mut seen_paths = HashSet::new();
    let mut seen_boot_orders = HashSet::new();

    for disk in devices.children("disk") {
        let device = disk.attr("device").unwrap_or("disk");
        if device.eq_ignore_ascii_case("cdrom") || device.eq_ignore_ascii_case("floppy") {
            continue;
        }
        if !device.eq_ignore_ascii_case("disk") {
            return Err(Error::Appliance("Physical or LUN libvirt disks cannot be imported"));
        }
        if !disk.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("file")) {
            return Err(Error::Appliance("Only local file-backed libvirt disks can be imported"));
        }
        if disk.child("encryption").is_some() {
            return Err(Error::Appliance("Encrypted libvirt disks cannot be imported"));
        }
        if disk.children("backingStore").any(|b| b.child("source").is_some()) {
            return Err(Error::Appliance(
                "Libvirt disks with backing files cannot be imported; flatten the disk first",
            ));
        }
        let boot_order = match disk.child("boot") {
            Some(boot) => {
                let order = boot
                    .attr("order")
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .filter(|&n| n >= 1)
                    .ok_or(Error::Appliance("Invalid disk boot order in libvirt domain XML"))?;
                if !seen_boot_orders.insert(order) {
                    return Err(Error::Appliance("Duplicate disk boot order in libvirt domain XML"));
                }
                Some(order)
            }
            None => None,
        };
        let source = disk.child("source").ok_or(INVALID)?;
        let raw_file =
            source.attr("file").ok_or(Error::Appliance("Only local file-backed libvirt disks can be imported"))?;
        let path = validate_local_disk_path(raw_file)?;
        if !seen_paths.insert(path.clone()) {
            return Err(Error::Appliance("Multiple libvirt disk entries reference the same file"));
        }
        let format = match disk.child("driver").and_then(|d| d.attr("type")) {
            Some(driver_type) => DiskFormat::from_driver(driver_type)
                .ok_or(Error::Appliance("Unsupported libvirt disk driver format"))?,
            None => DiskFormat::from_path(&path).ok_or(Error::Appliance("Unsupported libvirt disk format"))?,
        };
        if disks.len() >= MAX_DISKS {
            return Err(Error::Appliance("Libvirt import supports at most 4 local disks"));
        }
        let index = disks.len();
        disks.push((boot_order, index, DiskSpec { path, format }));
    }
    if disks.is_empty() {
        return Err(Error::Appliance("Choose a libvirt domain XML with at least one local disk"));
    }
    disks.sort_by_key(|(boot_order, index, _)| (boot_order.is_none(), boot_order.unwrap_or(u32::MAX), *index));
    let disks = disks.into_iter().map(|(_, _, spec)| spec).collect();

    Ok(Machine { disks, settings: VirtualBoxMetadata { name, architecture, guest: None, cpus, memory_mib, firmware } })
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

        // Plain BIOS x86 domain with GiB units and extension-inferred format.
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

        // Arm64 requires UEFI; Arm64 with firmware='efi' succeeds.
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

        // Duplicate disk paths, >4 disks, and 0 disks are rejected cleanly.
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

        // Verify remaining memory unit conversions (including lowercase suffixes) and vhd/vpc driver formats.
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

        // Boot-time vcpu current attribute overrides max when valid and rejects mismatches/zeros.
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

        // Explicit disk boot order selects the system disk and rejects duplicates/invalid orders.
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

        // Windows UNC / network share and device paths are rejected before filesystem access.
        for share in [r"\\server\share\disk.qcow2", "//server/share/disk.qcow2", r"\\.\PhysicalDrive0"] {
            let unc_xml = GNOME_BOXES_XML.replace("/home/user/.local/share/gnome-boxes/images/fedora42", share);
            assert!(
                read(Cursor::new(unc_xml)).unwrap_err().to_string().contains("Network share"),
                "expected share rejection for {share}"
            );
        }
    }
}
