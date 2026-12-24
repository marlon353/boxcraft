//! Read the settings of one cold VMware machine from its .vmx file without opening media.
//! Based on the public key names; not validated against files written by a VMware product.
use super::{Error, raw::basename};
use crate::storage::VirtualBoxMetadata;
use boxcraft_model::Firmware;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};

const MAX_VMX: u64 = 1024 * 1024;
const INVALID: Error = Error::Appliance("Expected VMware .vmx settings as key = \"value\" lines");

pub(crate) struct Machine {
    pub file: String,
    pub settings: VirtualBoxMetadata,
}

// VMware writes a character it cannot keep inside quotes as a bar and two hex digits.
fn unescape(value: &str) -> Result<String, Error> {
    let mut out = String::new();
    let mut rest = value;
    while let Some(at) = rest.find('|') {
        out.push_str(&rest[..at]);
        let code = rest.get(at + 1..at + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok()).filter(u8::is_ascii);
        out.push(char::from(code.ok_or(INVALID)?));
        rest = &rest[at + 3..];
    }
    out.push_str(rest);
    Ok(out)
}

fn parse(text: &str) -> Result<HashMap<String, String>, Error> {
    let mut keys = HashMap::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')) {
        let (key, value) = line.split_once('=').ok_or(INVALID)?;
        let value = value.trim();
        let value = match value.strip_prefix('"') {
            Some(quoted) => quoted.strip_suffix('"').ok_or(INVALID)?,
            None => value,
        };
        let key = key.trim().to_ascii_lowercase();
        // Two values for one key would let a reader and VMware disagree about the machine.
        if key.is_empty() || value.contains('"') || keys.insert(key, unescape(value)?).is_some() {
            return Err(INVALID);
        }
    }
    Ok(keys)
}

pub(crate) fn read(input: impl Read) -> Result<Machine, Error> {
    let mut bytes = Vec::new();
    input.take(MAX_VMX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_VMX {
        return Err(Error::Appliance("VMware settings exceed 1 MiB"));
    }
    // A legacy code page decodes with replacement marks; only the values used below must be clean.
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
    let keys = parse(&text)?;
    let get = |key: &str| keys.get(key).map(String::as_str).filter(|value| !value.is_empty());
    let on = |key: &str| get(key).is_some_and(|value| value.eq_ignore_ascii_case("true"));
    if keys.keys().any(|key| key.starts_with("encryption.")) || on("vtpm.present") {
        return Err(Error::Appliance(
            "Encrypted VMware machines cannot be imported. Remove encryption in VMware first",
        ));
    }
    if get("checkpoint.vmstate").is_some() {
        return Err(Error::Appliance("This VMware machine is suspended. Resume it and shut it down before importing"));
    }
    if get("guestos").is_some_and(|os| os.to_ascii_lowercase().starts_with("arm")) {
        return Err(Error::Appliance("Only x86-family VMware machines can be imported"));
    }
    let utf8 =
        get(".encoding").is_none_or(|name| name.eq_ignore_ascii_case("utf-8") || name.eq_ignore_ascii_case("utf8"));
    let name = get("displayname").map(str::trim).filter(|name| !name.is_empty()).ok_or(INVALID)?;
    if name.contains('\u{fffd}') || !utf8 && !name.is_ascii() {
        return Err(Error::Appliance("The VMware machine name is not UTF-8. Only UTF-8 and ASCII names are read"));
    }
    let cpus = get("numvcpus").unwrap_or("1").parse::<u16>().ok().filter(|n| (1..=1024).contains(n)).ok_or(INVALID)?;
    let memory_mib =
        get("memsize").and_then(|s| s.parse::<u32>().ok()).filter(|n| (4..=16_777_216).contains(n)).ok_or(INVALID)?;
    let firmware = match get("firmware").map(str::to_ascii_lowercase).as_deref() {
        None | Some("bios") => Firmware::Bios,
        Some("efi") => Firmware::Uefi,
        _ => return Err(Error::Appliance("Unsupported VMware firmware type")),
    };
    let mut file = None;
    for (key, _) in keys.iter().filter(|(key, value)| key.ends_with(".present") && value.eq_ignore_ascii_case("true")) {
        let slot = key.trim_end_matches(".present");
        if !["scsi", "sata", "nvme", "ide"].iter().any(|bus| slot.starts_with(bus)) || !slot.contains(':') {
            continue; // Controllers, network cards, floppies and the like.
        }
        let kind = get(&format!("{slot}.devicetype")).unwrap_or("disk").to_ascii_lowercase();
        if kind.contains("cdrom") {
            continue; // Optical drives and their discs are not carried over.
        }
        if kind == "rawdisk" {
            return Err(Error::Appliance("Raw and physical VMware disks cannot be imported"));
        }
        if file.replace(get(&format!("{slot}.filename")).ok_or(INVALID)?).is_some() {
            return Err(Error::Appliance("Choose a VMware machine with exactly one virtual disk"));
        }
    }
    let file = file.ok_or(Error::Appliance("Choose a VMware machine with exactly one virtual disk"))?;
    basename(file)
        .map_err(|_| Error::Appliance("VMware disk location must be a nearby filename without paths or URLs"))?;
    if !file.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("vmdk")) {
        return Err(Error::Appliance("Choose a VMware machine with a nearby .vmdk disk"));
    }
    Ok(Machine {
        file: file.to_owned(),
        settings: VirtualBoxMetadata {
            name: name.to_owned(),
            architecture: None,
            guest: None,
            cpus,
            memory_mib,
            firmware,
        },
    })
}

/// Name why a VMware disk cannot be copied. The sparse decoder still validates every accepted disk.
pub(crate) fn check_disk(mut disk: impl Read + Seek) -> Result<(), Error> {
    const UNSUPPORTED: Error = Error::Appliance("Unsupported VMware disk layout. Expected one growable .vmdk file");
    let mut head = Vec::new();
    disk.by_ref().take(64 * 1024).read_to_end(&mut head)?;
    let text = if head.starts_with(b"KDMV") {
        // Sparse extent header: descriptor offset and size in sectors, little-endian.
        let field = |at: usize| head.get(at..at + 8).map(|b| u64::from_le_bytes(b.try_into().expect("eight bytes")));
        let (Some(offset), Some(size)) = (field(28), field(36)) else { return Err(UNSUPPORTED) };
        if size > 128 {
            return Err(UNSUPPORTED);
        }
        let mut text = Vec::new();
        disk.seek(SeekFrom::Start(offset.checked_mul(512).ok_or(UNSUPPORTED)?))?;
        disk.take(size * 512).read_to_end(&mut text)?;
        text
    } else if head.starts_with(b"# Disk DescriptorFile") {
        head
    } else {
        return Err(UNSUPPORTED);
    };
    let text = String::from_utf8_lossy(&text);
    let value = |key: &str| {
        text.lines().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name.trim() == key).then(|| value.trim().trim_matches('"').to_owned())
        })
    };
    if value("parentCID").is_some_and(|cid| !cid.eq_ignore_ascii_case("ffffffff"))
        || value("parentFileNameHint").is_some()
    {
        return Err(Error::Appliance(
            "This VMware disk depends on a parent disk. Delete the machine's snapshots in VMware, or make a full clone of a linked clone, then import",
        ));
    }
    match value("createType").as_deref() {
        Some("monolithicSparse" | "streamOptimized") => Ok(()),
        Some("twoGbMaxExtentSparse") => Err(Error::Appliance(
            "This VMware disk is split into multiple files. Convert it to a single growable file first (vmware-vdiskmanager -r SOURCE.vmdk -t 0 NEW.vmdk)",
        )),
        Some("monolithicFlat" | "twoGbMaxExtentFlat") => Err(Error::Appliance(
            "This VMware disk is preallocated. Convert it to a single growable file first (vmware-vdiskmanager -r SOURCE.vmdk -t 0 NEW.vmdk)",
        )),
        Some("fullDevice" | "partitionedDevice") => {
            Err(Error::Appliance("Raw and physical VMware disks cannot be imported"))
        }
        _ => Err(UNSUPPORTED),
    }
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

        /// Each character comes with whether to write it as a bar code and whether its hex digits
        /// are upper case. A bar is always written as a code, and only ASCII can be one.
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
            prop_assert_eq!(unescape(&escaped).unwrap(), original);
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
        // Defaults, unquoted values, key case, a byte order mark and Windows line endings.
        // A Windows checkout may already hold the fixture with CRLF, so start from LF.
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
        // Legacy bytes in a value that is not used do not block an ASCII name.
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
        assert!(read(vec![b'#'; MAX_VMX as usize + 1].as_slice()).is_err());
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
