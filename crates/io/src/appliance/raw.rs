//! Trust is explicit; no URLs or native appliance devices are resolved.
use super::{MAX_DESCRIPTOR, envelope};
use crate::Error;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};

pub(crate) const MAX_DISK: u64 = 128 * 1024 * 1024 * 1024;
pub(crate) const TOO_LARGE: Error = Error::Appliance("Disk images larger than 128 GiB cannot be imported");
const MAX_AUX_META: u64 = 256 * 1024;
const MAX_AUX_NVRAM: u64 = 16 * 1024 * 1024;
const MAX_AUX_ISO: u64 = 8 * 1024 * 1024 * 1024;
const TAR_BLOCK: usize = 512;
const INVALID: Error = Error::Appliance("Expected one OVF virtual system with one raw or stream-optimized VMDK disk");
const BAD_ARCHIVE: Error = Error::Appliance("Expected a complete descriptor-first OVA with simple regular members");
const BAD_NAME: Error = Error::Appliance("Appliance member names must be local filenames, without paths or URLs");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Format {
    Raw,
    StreamVmdk,
}

pub(crate) struct Descriptor {
    pub format: Format,
    pub name: String,
    pub file: String,
    pub size: Option<u64>,
    pub capacity: Option<u64>,
    pub declared: super::Declared,
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub(super) fn basename(name: &str) -> Result<&str, Error> {
    if name.is_empty()
        || name.len() > 255
        || name.starts_with('.')
        || name.starts_with('-')
        || name.ends_with('.')
        || name.chars().next().is_some_and(char::is_whitespace)
        || name.chars().last().is_some_and(char::is_whitespace)
        || is_windows_reserved_name(name)
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '%' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        Err(BAD_NAME)
    } else {
        Ok(name)
    }
}

pub(crate) fn read_descriptor(input: impl Read) -> Result<Descriptor, Error> {
    let mut data = Vec::new();
    input.take(MAX_DESCRIPTOR as u64 + 1).read_to_end(&mut data)?;
    let root = envelope(&data)?;
    let system = root.child("ovf:VirtualSystem").ok_or(INVALID)?;
    if root.find_all("ovf:VirtualSystem").count() != 1 {
        return Err(INVALID);
    }
    let name = system
        .child_text("ovf:Name")
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| system.attr("ovf:id").unwrap_or("Imported appliance").to_owned());
    let mut disks = root.children("ovf:DiskSection").flat_map(|s| s.children("ovf:Disk"));
    let disk = disks.next().ok_or(INVALID)?;
    if disks.next().is_some() || disk.attr("ovf:parentRef").is_some() {
        return Err(INVALID);
    }
    // Interpret the format identifier only; it is never resolved as a URL.
    let format = match disk.attr("ovf:format") {
        Some(value) if value.eq_ignore_ascii_case("raw") => Format::Raw,
        Some(
            "http://www.vmware.com/interfaces/specifications/vmdk.html#streamOptimized"
            | "https://www.vmware.com/interfaces/specifications/vmdk.html#streamOptimized",
        ) => Format::StreamVmdk,
        _ => return Err(INVALID),
    };
    let id = disk.attr("ovf:fileRef").filter(|id| !id.is_empty()).ok_or(INVALID)?;
    let mut references = root
        .children("ovf:References")
        .flat_map(|s| s.children("ovf:File"))
        .filter(|file| file.attr("ovf:id") == Some(id));
    let file = references.next().ok_or(INVALID)?;
    if references.next().is_some() || file.attr("ovf:compression").is_some() || file.attr("ovf:chunkSize").is_some() {
        return Err(INVALID);
    }
    let href = basename(file.attr("ovf:href").ok_or(INVALID)?)?;
    let size = file.attr("ovf:size").map(str::parse::<u64>).transpose().map_err(|_| INVALID)?;
    let capacity = super::disk_capacity(disk).map_err(|()| INVALID)?;
    Ok(Descriptor { format, name, file: href.to_owned(), size, capacity, declared: super::declared(system) })
}

pub(crate) fn check_disk(desc: &Descriptor, size: u64) -> Result<(), Error> {
    if size == 0
        || size > MAX_DISK
        || !size.is_multiple_of(512)
        || desc.size.is_some_and(|expected| expected != size)
        || (desc.format == Format::Raw && desc.capacity.is_some_and(|capacity| capacity != size))
    {
        return Err(Error::Appliance("Expected a sector-aligned disk up to 128 GiB matching its declared file size"));
    }
    Ok(())
}

fn allowed_aux_member(name: &str, size: u64) -> bool {
    let lower = name.to_ascii_lowercase();
    (size <= MAX_AUX_META && (lower.ends_with(".mf") || lower.ends_with(".cert")))
        || (size <= MAX_AUX_NVRAM && lower.ends_with(".nvram"))
        || (size <= MAX_AUX_ISO && lower.ends_with(".iso"))
}

/// Use the shared TAR parser for checksum/name/length inspection, then seek
/// over the padded data. No media is copied until the whole archive is checked.
pub(crate) fn ova(input: &mut (impl Read + Seek)) -> Result<(Descriptor, u64, u64), Error> {
    let end = input.seek(SeekFrom::End(0))?;
    if end > MAX_DISK + MAX_AUX_ISO + 32 * 1024 * 1024 {
        return Err(BAD_ARCHIVE);
    }
    input.seek(SeekFrom::Start(0))?;
    let mut names = HashSet::new();
    let mut descriptor: Option<Descriptor> = None;
    let mut found = None;
    let mut header = [0; TAR_BLOCK];
    for _ in 0..16 {
        // VirtualBox ends an OVA at its last member, without end-of-archive blocks.
        // Each member was already checked against the file length, so nothing is cut short.
        let at_end = input.stream_position()? == end;
        if !at_end {
            input.read_exact(&mut header)?;
        }
        if at_end || header == [0; TAR_BLOCK] {
            let pos = input.stream_position()?;
            let padding =
                end.checked_sub(pos).filter(|n| at_end || (512..=1024 * 1024).contains(n)).ok_or(BAD_ARCHIVE)?;
            let mut tail = vec![0; padding as usize];
            input.read_exact(&mut tail)?;
            if tail.iter().any(|&byte| byte != 0) {
                return Err(BAD_ARCHIVE);
            }
            let descriptor = descriptor.ok_or(BAD_ARCHIVE)?;
            let (offset, length) = found.ok_or(Error::Appliance("The OVA's disk is missing"))?;
            return Ok((descriptor, offset, length));
        }
        if !matches!(header[156], 0 | b'0') {
            return Err(BAD_ARCHIVE);
        }
        let listing = craft_tar::tar(&header, 1).ok_or(BAD_ARCHIVE)?;
        let member = listing.members.first().ok_or(BAD_ARCHIVE)?;
        let name = basename(&member.name)?;
        if member.kind != craft_tar::MemberKind::File || !names.insert(name.to_ascii_lowercase()) {
            return Err(BAD_ARCHIVE);
        }
        let start = input.stream_position()?;
        let padded = member.size.checked_add(511).ok_or(BAD_ARCHIVE)? & !511;
        let next = start.checked_add(padded).filter(|&next| next <= end).ok_or(BAD_ARCHIVE)?;
        if let Some(ref desc) = descriptor {
            if name == desc.file {
                check_disk(desc, member.size)?;
                found = Some((start, member.size));
            } else if !allowed_aux_member(name, member.size) {
                return Err(BAD_ARCHIVE);
            }
        } else {
            if !name.to_ascii_lowercase().ends_with(".ovf") || member.size > MAX_DESCRIPTOR as u64 {
                return Err(BAD_ARCHIVE);
            }
            descriptor = Some(read_descriptor((&mut *input).take(member.size))?);
        }
        input.seek(SeekFrom::Start(next))?;
    }
    Err(BAD_ARCHIVE)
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
