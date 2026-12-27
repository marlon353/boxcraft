//! Trust is explicit; no URLs or native appliance devices are resolved.
use super::{inspect_options, map_declared, map_ovf_error};
use crate::Error;
use std::io::{Read, Seek};

pub(crate) const MAX_DISK: u64 = craft_ovf::DEFAULT_MAX_DISK_BYTES;
pub(crate) const TOO_LARGE: Error = Error::Appliance("Disk images larger than 128 GiB cannot be imported");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Format {
    Raw,
    StreamVmdk,
}

pub(crate) struct Descriptor {
    pub format: Format,
    pub name: String,
    pub file: String,
    pub capacity: Option<u64>,
    pub declared: super::Declared,
    raw: craft_ovf::SingleDiskDescriptor,
}

fn from_ovf(raw: craft_ovf::SingleDiskDescriptor) -> Result<Descriptor, Error> {
    let format = match raw.format {
        craft_ovf::DiskFormat::Raw => Format::Raw,
        craft_ovf::DiskFormat::StreamVmdk => Format::StreamVmdk,
        _ => {
            return Err(Error::Appliance("Expected one OVF virtual system with one raw or stream-optimized VMDK disk"));
        }
    };
    Ok(Descriptor {
        format,
        name: raw.name.clone(),
        file: raw.file.clone(),
        capacity: raw.capacity,
        declared: map_declared(raw.declared.clone()),
        raw,
    })
}

#[cfg(test)]
pub(super) fn basename(name: &str) -> Result<&str, Error> {
    craft_ovf::validate_local_filename(name).map_err(map_ovf_error)
}

pub(crate) fn read_descriptor(input: impl Read) -> Result<Descriptor, Error> {
    let raw = craft_ovf::read_single_disk_descriptor(input, &inspect_options()).map_err(map_ovf_error)?;
    from_ovf(raw)
}

pub(crate) fn check_disk(desc: &Descriptor, size: u64) -> Result<(), Error> {
    craft_ovf::check_disk_size(&desc.raw, size, MAX_DISK).map_err(map_ovf_error)
}

/// Use the shared OVF/OVA inspector to validate checksum/name/length before
/// copying any media.
pub(crate) fn ova(input: &mut (impl Read + Seek)) -> Result<(Descriptor, u64, u64), Error> {
    let options = craft_ovf::OvaOptions::new(MAX_DISK, inspect_options());
    let (raw, offset, length) = craft_ovf::scan_ova(input, &options).map_err(map_ovf_error)?;
    Ok((from_ovf(raw)?, offset, length))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn descriptor(href: &str) -> String {
        format!(
            r#"<Envelope xmlns="http://schemas.dmtf.org/ovf/envelope/1" xmlns:o="http://schemas.dmtf.org/ovf/envelope/1">
            <References><File o:id="d" o:href="{href}" o:size="1024"/></References>
            <DiskSection><Disk o:diskId="disk" o:fileRef="d" o:format="raw" o:capacity="1" o:capacityAllocationUnits="byte * 2^10"/></DiskSection>
            <VirtualSystem o:id="unit"><Name>Test VM</Name></VirtualSystem></Envelope>"#,
        )
    }

    fn member(name: &str, flag: u8, bytes: &[u8]) -> Vec<u8> {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[124..136].copy_from_slice(format!("{:011o}\0", bytes.len()).as_bytes());
        header[148..156].fill(b' ');
        header[156] = flag;
        header[257..263].copy_from_slice(b"ustar\0");
        let sum = header.iter().map(|&b| u32::from(b)).sum::<u32>();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let mut output = header.to_vec();
        output.extend_from_slice(bytes);
        output.resize(output.len().next_multiple_of(512), 0);
        output
    }

    #[test]
    fn descriptor_checks_references_and_geometry() {
        let input = descriptor("machine.raw");
        let desc = read_descriptor(input.as_bytes()).unwrap();
        assert_eq!(desc.name, "Test VM");
        assert_eq!(desc.file, "machine.raw");
        assert!(check_disk(&desc, 1024).is_ok());
        assert!(check_disk(&desc, 512).is_err());
        for href in ["../disk.raw", "/abs.raw", "https://example.org/a.raw", "%2e%2e.raw", "a\\b.raw"] {
            assert!(read_descriptor(descriptor(href).as_bytes()).is_err());
        }
        assert!(read_descriptor(input.replace("format=\"raw\"", "format=\"vmdk\"").as_bytes()).is_err());
    }

    #[test]
    fn archive_validates_exact_range_and_rejects_links_duplicates_and_truncation() {
        let head = member("machine.ovf", b'0', descriptor("machine.raw").as_bytes());
        let disk = [73; 1024];
        let mut valid = head.clone();
        valid.extend(member("machine.raw", b'0', &disk));
        valid.extend([0; 1024]);
        let (_, offset, len) = ova(&mut Cursor::new(&valid)).unwrap();
        assert_eq!(&valid[offset as usize..(offset + len) as usize], &disk);
        for flag in *b"12xS" {
            let mut invalid = head.clone();
            invalid.extend(member("machine.raw", flag, &disk));
            invalid.extend([0; 1024]);
            assert!(ova(&mut Cursor::new(invalid)).is_err());
        }
        let mut duplicate = valid[..valid.len() - 1024].to_vec();
        duplicate.extend(member("MACHINE.RAW", b'0', &disk));
        duplicate.extend([0; 1024]);
        assert!(ova(&mut Cursor::new(duplicate)).is_err());
        // VirtualBox omits the end-of-archive blocks. A cut inside a member is still refused.
        let bare = &valid[..valid.len() - 1024];
        assert_eq!(ova(&mut Cursor::new(bare)).unwrap().2, 1024);
        assert!(ova(&mut Cursor::new(&bare[..bare.len() - 512])).is_err());
        assert!(ova(&mut Cursor::new(&head)).is_err(), "a descriptor alone has no disk");

        // Regular .nvram and .iso auxiliary members (as VirtualBox EFI/ISO exports include) are skipped.
        for (aux_name, aux_data) in [("Lab.nvram", vec![0u8; 8684]), ("tools.iso", vec![0u8; 2048])] {
            let mut with_aux = head.clone();
            with_aux.extend(member("machine.raw", b'0', &disk));
            with_aux.extend(member(aux_name, b'0', &aux_data));
            with_aux.extend([0; 1024]);
            let (_, off, len) = ova(&mut Cursor::new(&with_aux)).unwrap();
            assert_eq!(&with_aux[off as usize..(off + len) as usize], &disk, "{aux_name}");
        }

        // Extra disk files or non-regular auxiliary members are still refused.
        let mut extra_disk = head.clone();
        extra_disk.extend(member("machine.raw", b'0', &disk));
        extra_disk.extend(member("second.vmdk", b'0', &disk));
        extra_disk.extend([0; 1024]);
        assert!(ova(&mut Cursor::new(extra_disk)).is_err());

        let mut symlink_nvram = head.clone();
        symlink_nvram.extend(member("machine.raw", b'0', &disk));
        symlink_nvram.extend(member("Lab.nvram", b'2', &[]));
        symlink_nvram.extend([0; 1024]);
        assert!(ova(&mut Cursor::new(symlink_nvram)).is_err());
    }

    #[test]
    fn basename_accepts_ordinary_local_and_uuid_filenames_while_rejecting_paths_urls_and_reserved_names() {
        for good in [
            "machine.raw",
            "Debian(1).vmdk",
            "_lab.vmdk",
            "Büro.vdi",
            "Win10 Clone (1).vdi",
            "{98c2bac9-1234-4567-89ab-cdef01234567}.vdi",
            "disk[0]+backup.vhd",
        ] {
            assert_eq!(basename(good).unwrap(), good, "{good}");
        }
        let too_long = "a".repeat(256);
        for bad in [
            "",
            ".",
            "..",
            ".hidden.vdi",
            "-flag.vmdk",
            "disk.vdi ",
            " disk.vdi",
            "disk.vdi.",
            "../disk.raw",
            "/abs.raw",
            "a/b.raw",
            "a\\b.raw",
            "https://example.org/a.raw",
            "C:disk.vmdk",
            "%2e%2e.raw",
            "bad\0.vdi",
            "bad\n.vdi",
            "bad*.vdi",
            "bad?.vdi",
            "bad\"quote.vmdk",
            "CON.vmdk",
            "nul.vdi",
            "LPT1",
            too_long.as_str(),
        ] {
            assert!(basename(bad).is_err(), "{bad:?}");
        }
    }
}
