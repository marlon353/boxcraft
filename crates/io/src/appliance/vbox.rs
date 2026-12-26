//! Read metadata for one cold VirtualBox machine without opening media.
use super::{Error, MAX_DESCRIPTOR, raw::basename};
use crate::storage::VirtualBoxMetadata;
use boxcraft_model::{Architecture, Firmware, MachineId};
use craft_xml::{Canonical, Doctype, El, Limits, Options};
use std::{collections::HashMap, io::Read};

// VirtualBox 7 writes the virtualbox.org namespace. Older settings files used innotek.de.
const NS: Canonical<'static> =
    Canonical::new(&[("vbox", "http://www.virtualbox.org/"), ("vbox", "http://www.innotek.de/VirtualBox-settings")]);
const INVALID: Error = Error::Appliance("Expected one standalone VirtualBox machine with locally registered disks");

pub(crate) struct Machine {
    pub files: Vec<String>,
    pub settings: VirtualBoxMetadata,
    pub snapshots: Option<ColdSnapshots>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MediumFormat {
    Vdi,
    Vhd,
    Vmdk,
}

pub(crate) struct Medium {
    pub id: MachineId,
    pub parent: Option<MachineId>,
    pub file: String,
    pub format: MediumFormat,
}

pub(crate) struct Snapshot {
    pub id: MachineId,
    pub name: String,
    pub parent: Option<String>,
    /// Medium UUID attached to each disk slot at this checkpoint, in sorted slot order.
    pub media: Vec<MachineId>,
    pub cpus: u16,
    pub memory_mib: u32,
}

pub(crate) struct ColdSnapshots {
    pub media: Vec<Medium>,
    pub snapshots: Vec<Snapshot>,
    /// Current medium UUID attached to each disk slot, in sorted slot order.
    pub current: Vec<MachineId>,
    pub current_parent: String,
}

const MAX_DISKS: usize = 4;
const SNAPSHOT_LIMIT: usize = 32;
const SNAPSHOT_DISK: Error = Error::Appliance(
    "Snapshot import requires a powered-off VM with matching local VDI, VHD or sparse VMDK disks and cold disk-only checkpoints",
);

fn optional<'a>(node: &'a El, name: &'static str) -> Result<Option<&'a El>, Error> {
    let mut all = node.children(name);
    let first = all.next();
    if all.next().is_some() {
        return Err(INVALID);
    }
    Ok(first)
}

fn one<'a>(node: &'a El, name: &'static str) -> Result<&'a El, Error> {
    optional(node, name)?.ok_or(INVALID)
}

fn uuid(node: &El) -> Result<MachineId, Error> {
    node.attr("uuid").and_then(|id| id.parse().ok()).filter(|id: &MachineId| !id.is_nil()).ok_or(INVALID)
}

pub(crate) fn read(input: impl Read) -> Result<Machine, Error> {
    let mut bytes = Vec::new();
    input.take((MAX_DESCRIPTOR + 1) as u64).read_to_end(&mut bytes)?;
    let mut options = Options::canonical(&NS).strict().with_limits(Limits {
        max_input: MAX_DESCRIPTOR,
        max_depth: 2 * SNAPSHOT_LIMIT + 16,
        max_nodes: 40_000,
        max_elements: 20_000,
        max_attrs: 128,
        max_attrs_total: 40_000,
    });
    options.doctype = Doctype::Reject;
    let xml =
        options.parse(&bytes).map_err(|error| Error::Disk(format!("Invalid VirtualBox settings XML: {error}")))?;
    let minor: u8 = xml
        .attr("version")
        .and_then(|s| s.split('-').next())
        .and_then(|s| s.strip_prefix("1."))
        .and_then(|s| s.parse().ok())
        .filter(|n| (14..=22).contains(n))
        .ok_or(INVALID)?;
    if !xml.is("vbox:VirtualBox") {
        return Err(INVALID);
    }
    let machine = one(&xml, "vbox:Machine")?;
    if ["stateFile", "stateKeyId", "stateKeyStore"]
        .into_iter()
        .any(|key| machine.attr(key).is_some_and(|v| !v.is_empty()))
    {
        return Err(Error::Appliance(
            "Shut down the VirtualBox VM before importing; saved or encrypted VM state cannot be migrated",
        ));
    }
    let name = machine.attr("name").filter(|v| !v.trim().is_empty()).ok_or(INVALID)?;
    let hardware = one(machine, "vbox:Hardware")?;
    let platform = optional(machine, "vbox:Platform")?;
    let architecture = match platform.and_then(|p| p.attr("architecture")) {
        Some(value) if value.eq_ignore_ascii_case("ARM") => Some(Architecture::Aarch64),
        Some(value) if value.eq_ignore_ascii_case("x86") => None,
        None if minor < 20 && platform.is_none() => None,
        _ => return Err(Error::Appliance("Unsupported VirtualBox platform architecture")),
    };
    // OSType is a hint, not proof of the installed OS. Keep the source label so the
    // Arm Windows profile can choose its NVMe devices instead of the Linux defaults.
    let guest = machine
        .attr("OSType")
        .filter(|s| !s.is_empty() && s.trim() == *s && s.chars().count() <= 80 && !s.chars().any(char::is_control))
        .map(str::to_owned);
    let cpus = optional(platform.unwrap_or(hardware), "vbox:CPU")?
        .and_then(|cpu| cpu.attr("count"))
        .unwrap_or("1")
        .parse::<u16>()
        .ok()
        .filter(|n| (1..=1024).contains(n))
        .ok_or(INVALID)?;
    let memory_mib = one(hardware, "vbox:Memory")?
        .attr("RAMSize")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|n| (4..=16_777_216).contains(n))
        .ok_or(INVALID)?;
    let firmware = match optional(hardware, "vbox:Firmware")?.and_then(|f| f.attr("type")) {
        None | Some("BIOS") => Firmware::Bios,
        Some("EFI" | "EFI64") => Firmware::Uefi,
        _ => return Err(Error::Appliance("Unsupported VirtualBox firmware type")),
    };
    if architecture == Some(Architecture::Aarch64) && firmware != Firmware::Uefi {
        return Err(Error::Appliance("An Arm64 machine needs UEFI firmware"));
    }
    let registry = one(one(machine, "vbox:MediaRegistry")?, "vbox:HardDisks")?;
    if machine.attr("currentSnapshot").is_some_and(|v| !v.is_empty())
        || machine.find_all("vbox:Snapshot").next().is_some()
    {
        let snapshots = cold_snapshots(machine, hardware, registry, (firmware, architecture))?;
        let files = snapshots
            .current
            .iter()
            .map(|id| Ok(snapshots.media.iter().find(|m| m.id == *id).ok_or(INVALID)?.file.clone()))
            .collect::<Result<Vec<_>, Error>>()?;
        return Ok(Machine {
            files,
            settings: VirtualBoxMetadata { name: name.to_owned(), architecture, guest, cpus, memory_mib, firmware },
            snapshots: Some(snapshots),
        });
    }
    let mut registered: HashMap<MachineId, &str> = HashMap::new();
    for disk in registry.children("vbox:HardDisk") {
        if disk.children("vbox:HardDisk").next().is_some()
            || disk.children("vbox:Property").next().is_some()
            || disk.attr("type").is_some_and(|kind| kind != "Normal")
            || disk.attr("autoReset").is_some_and(|value| value != "false")
        {
            return Err(Error::Appliance("Linked, encrypted or special VirtualBox media are not supported"));
        }
        let file = disk.attr("location").ok_or(INVALID)?;
        basename(file).map_err(|_| {
            Error::Appliance("VirtualBox disk location must be a nearby filename without paths or URLs")
        })?;
        let ext = file.rsplit_once('.').map(|(_, ext)| ext).unwrap_or_default();
        if !["VDI", "VHD", "VMDK"].iter().any(|kind| {
            ext.eq_ignore_ascii_case(kind) && disk.attr("format").is_some_and(|fmt| fmt.eq_ignore_ascii_case(kind))
        }) {
            return Err(Error::Appliance(
                "Choose a VirtualBox machine with nearby supported VDI, VHD or sparse VMDK disks",
            ));
        }
        // Duplicate IDs and names must not allow two virtual disks to alias one source.
        if registered.values().any(|name| name.eq_ignore_ascii_case(file))
            || registered.insert(uuid(disk)?, file).is_some()
        {
            return Err(INVALID);
        }
        if registered.len() > 4 {
            return Err(Error::Appliance("BoxCraft currently supports at most four disks per imported machine"));
        }
    }
    let storage = match (optional(machine, "vbox:StorageControllers")?, optional(hardware, "vbox:StorageControllers")?)
    {
        (Some(storage), None) | (None, Some(storage)) => storage,
        _ => return Err(INVALID),
    };
    let mut attached = Vec::new();
    for (controller, sc) in storage.children("vbox:StorageController").enumerate() {
        for device in sc.children("vbox:AttachedDevice") {
            if device.children("vbox:HostDrive").next().is_some() {
                return Err(INVALID);
            }
            match device.attr("type") {
                Some("HardDisk") => {
                    let id = uuid(one(device, "vbox:Image")?)?;
                    let port = device.attr("port").unwrap_or("0").parse::<u16>().map_err(|_| INVALID)?;
                    let unit = device.attr("device").unwrap_or("0").parse::<u16>().map_err(|_| INVALID)?;
                    let file = registered.remove(&id).ok_or(INVALID)?;
                    if attached.iter().any(|&(c, p, u, _)| (c, p, u) == (controller, port, unit)) {
                        return Err(INVALID);
                    }
                    attached.push((controller, port, unit, file));
                }
                Some("DVD" | "Floppy") if device.children("vbox:Image").next().is_none() => {}
                _ => return Err(INVALID),
            }
        }
    }
    if attached.is_empty() || !registered.is_empty() {
        return Err(INVALID);
    }
    // There is no cross-controller boot-disk order in the target model yet.
    if attached.iter().any(|(controller, _, _, _)| *controller != attached[0].0) {
        return Err(Error::Appliance("Multiple disk controllers need an explicit boot-disk mapping before import"));
    }
    attached.sort_unstable_by_key(|&(controller, port, unit, _)| (controller, port, unit));
    Ok(Machine {
        files: attached.into_iter().map(|(_, _, _, file)| file.to_owned()).collect(),
        settings: VirtualBoxMetadata { name: name.to_owned(), architecture, guest, cpus, memory_mib, firmware },
        snapshots: None,
    })
}

fn snapshot_media(
    node: &El,
    parent: Option<(MachineId, MediumFormat)>,
    tree_count: &mut usize,
    out: &mut Vec<Medium>,
) -> Result<(), Error> {
    if *tree_count > SNAPSHOT_LIMIT
        || out.len() >= MAX_DISKS * (SNAPSHOT_LIMIT + 1)
        || node.children("vbox:Property").next().is_some()
        || node.attr("type").is_some_and(|kind| kind != "Normal")
        || node.attr("autoReset").is_some_and(|value| value != "false")
    {
        return Err(SNAPSHOT_DISK);
    }
    let format = match node.attr("format") {
        Some(kind) if kind.eq_ignore_ascii_case("VDI") => MediumFormat::Vdi,
        Some(kind) if kind.eq_ignore_ascii_case("VHD") => MediumFormat::Vhd,
        Some(kind) if kind.eq_ignore_ascii_case("VMDK") => MediumFormat::Vmdk,
        _ => return Err(SNAPSHOT_DISK),
    };
    if parent.is_some_and(|(_, parent_format)| parent_format != format) {
        return Err(SNAPSHOT_DISK);
    }
    let file = node.attr("location").ok_or(INVALID)?;
    let leaf = if parent.is_some() {
        file.strip_prefix("Snapshots/").or_else(|| file.strip_prefix("Snapshots\\")).unwrap_or(file)
    } else {
        file
    };
    basename(leaf).map_err(|_| SNAPSHOT_DISK)?;
    let expected_ext = match format {
        MediumFormat::Vdi => "vdi",
        MediumFormat::Vhd => "vhd",
        MediumFormat::Vmdk => "vmdk",
    };
    if !leaf.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case(expected_ext)) {
        return Err(SNAPSHOT_DISK);
    }
    let path = if leaf == file { file.to_owned() } else { format!("Snapshots/{leaf}") };
    let id = uuid(node)?;
    if out.iter().any(|m| m.id == id || m.file.eq_ignore_ascii_case(&path)) {
        return Err(INVALID);
    }
    *tree_count += 1;
    out.push(Medium { id, parent: parent.map(|(pid, _)| pid), file: path, format });
    for child in node.children("vbox:HardDisk") {
        snapshot_media(child, Some((id, format)), tree_count, out)?;
    }
    Ok(())
}

type Slot = (String, u16, u16, MachineId);

fn snapshot_attachments(node: &El, hardware: &El) -> Result<Vec<Slot>, Error> {
    let storage = match (optional(node, "vbox:StorageControllers")?, optional(hardware, "vbox:StorageControllers")?) {
        (Some(storage), None) | (None, Some(storage)) => storage,
        _ => return Err(SNAPSHOT_DISK),
    };
    let mut attached: Vec<(usize, Slot)> = Vec::new();
    for (controller_idx, sc) in storage.children("vbox:StorageController").enumerate() {
        for device in sc.children("vbox:AttachedDevice") {
            if device.children("vbox:HostDrive").next().is_some() {
                return Err(SNAPSHOT_DISK);
            }
            match device.attr("type") {
                Some("HardDisk") => {
                    let controller = sc.attr("name").or(sc.attr("type")).ok_or(INVALID)?.to_owned();
                    let port = device.attr("port").unwrap_or("0").parse::<u16>().map_err(|_| INVALID)?;
                    let unit = device.attr("device").unwrap_or("0").parse::<u16>().map_err(|_| INVALID)?;
                    let id = uuid(one(device, "vbox:Image")?)?;
                    if attached.iter().any(|&(c, (_, p, u, _))| (c, p, u) == (controller_idx, port, unit)) {
                        return Err(INVALID);
                    }
                    attached.push((controller_idx, (controller, port, unit, id)));
                    if attached.len() > MAX_DISKS {
                        return Err(Error::Appliance(
                            "BoxCraft currently supports at most four disks per imported machine",
                        ));
                    }
                }
                Some("DVD" | "Floppy") if device.children("vbox:Image").next().is_none() => {}
                _ => return Err(SNAPSHOT_DISK),
            }
        }
    }
    if attached.is_empty() {
        return Err(SNAPSHOT_DISK);
    }
    if attached.iter().any(|(c, _)| *c != attached[0].0) {
        return Err(Error::Appliance("Multiple disk controllers need an explicit boot-disk mapping before import"));
    }
    attached.sort_unstable_by_key(|&(c, (_, port, unit, _))| (c, port, unit));
    Ok(attached.into_iter().map(|(_, slot)| slot).collect())
}

fn snapshot_nodes(
    node: &El,
    parent: Option<&Snapshot>,
    slots: &[Slot],
    media: &[Medium],
    profile: (Firmware, Option<Architecture>),
    out: &mut Vec<Snapshot>,
) -> Result<(), Error> {
    if out.len() >= SNAPSHOT_LIMIT
        || ["stateFile", "stateKeyId", "stateKeyStore"]
            .into_iter()
            .any(|key| node.attr(key).is_some_and(|v| !v.is_empty()))
    {
        return Err(SNAPSHOT_DISK);
    }
    let id = uuid(node)?;
    let name = node.attr("name").ok_or(INVALID)?.to_owned();
    crate::storage::validate_name(&name)?;
    if crate::storage::is_automatic(&name) || out.iter().any(|s| s.id == id || s.name.eq_ignore_ascii_case(&name)) {
        return Err(Error::Appliance(
            "Snapshot names must be unique supported names and cannot use BoxCraft automatic snapshot names",
        ));
    }
    let hardware = one(node, "vbox:Hardware")?;
    let firmware = match optional(hardware, "vbox:Firmware")?.and_then(|f| f.attr("type")) {
        None | Some("BIOS") => Firmware::Bios,
        Some("EFI" | "EFI64") => Firmware::Uefi,
        _ => return Err(SNAPSHOT_DISK),
    };
    let platform = optional(node, "vbox:Platform")?;
    let architecture = match platform.and_then(|p| p.attr("architecture")) {
        Some(value) if value.eq_ignore_ascii_case("ARM") => Some(Architecture::Aarch64),
        Some(value) if value.eq_ignore_ascii_case("x86") => None,
        None => None,
        _ => return Err(SNAPSHOT_DISK),
    };
    if (firmware, architecture) != profile {
        return Err(SNAPSHOT_DISK);
    }
    let cpus = optional(platform.unwrap_or(hardware), "vbox:CPU")?
        .and_then(|cpu| cpu.attr("count"))
        .unwrap_or("1")
        .parse::<u16>()
        .ok()
        .filter(|n| (1..=1024).contains(n))
        .ok_or(INVALID)?;
    let memory_mib = one(hardware, "vbox:Memory")?
        .attr("RAMSize")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|n| (4..=16_777_216).contains(n))
        .ok_or(INVALID)?;
    let state = snapshot_attachments(node, hardware)?;
    if state.len() != slots.len()
        || state.iter().zip(slots).any(|((c1, p1, u1, _), (c2, p2, u2, _))| (c1, p1, u1) != (c2, p2, u2))
    {
        return Err(Error::Appliance(
            "VirtualBox snapshots change attached disk slots; only checkpoints with matching disk topology can be imported",
        ));
    }
    let mut snap_media = Vec::with_capacity(state.len());
    for (index, (_, _, _, medium_id)) in state.iter().enumerate() {
        let medium = media.iter().find(|m| m.id == *medium_id).ok_or(INVALID)?;
        if medium.parent != parent.map(|p| p.media[index]) {
            return Err(SNAPSHOT_DISK);
        }
        snap_media.push(medium.id);
    }
    let snapshot = Snapshot { id, name, parent: parent.map(|p| p.name.clone()), media: snap_media, cpus, memory_mib };
    out.push(Snapshot {
        id: snapshot.id,
        name: snapshot.name.clone(),
        parent: snapshot.parent.clone(),
        media: snapshot.media.clone(),
        cpus: snapshot.cpus,
        memory_mib: snapshot.memory_mib,
    });
    if let Some(children) = optional(node, "vbox:Snapshots")? {
        for child in children.children("vbox:Snapshot") {
            snapshot_nodes(child, Some(&snapshot), slots, media, profile, out)?;
        }
    }
    Ok(())
}

fn cold_snapshots(
    machine: &El,
    hardware: &El,
    registry: &El,
    profile: (Firmware, Option<Architecture>),
) -> Result<ColdSnapshots, Error> {
    if machine.attr("snapshotFolder").is_some_and(|folder| folder != "Snapshots") {
        return Err(SNAPSHOT_DISK);
    }
    let mut media = Vec::new();
    let mut root_disks = 0usize;
    for disk in registry.children("vbox:HardDisk") {
        root_disks += 1;
        if root_disks > MAX_DISKS {
            return Err(Error::Appliance("BoxCraft currently supports at most four disks per imported machine"));
        }
        let mut tree_count = 0usize;
        snapshot_media(disk, None, &mut tree_count, &mut media)?;
    }
    if root_disks == 0 {
        return Err(SNAPSHOT_DISK);
    }
    let slots = snapshot_attachments(machine, hardware)?;
    if slots.len() != root_disks {
        return Err(SNAPSHOT_DISK);
    }
    let current_snapshot: MachineId = machine.attr("currentSnapshot").ok_or(INVALID)?.parse().map_err(|_| INVALID)?;
    let mut snapshots = Vec::new();
    snapshot_nodes(one(machine, "vbox:Snapshot")?, None, &slots, &media, profile, &mut snapshots)?;
    if snapshots.len() != machine.find_all("vbox:Snapshot").count() {
        return Err(INVALID);
    }
    let parent = snapshots.iter().find(|s| s.id == current_snapshot).ok_or(INVALID)?;
    let mut current = Vec::with_capacity(slots.len());
    for (index, (_, _, _, medium_id)) in slots.iter().enumerate() {
        let medium = media.iter().find(|m| m.id == *medium_id).ok_or(INVALID)?;
        if medium.parent != Some(parent.media[index]) {
            return Err(SNAPSHOT_DISK);
        }
        current.push(medium.id);
    }
    let used: std::collections::HashSet<_> =
        snapshots.iter().flat_map(|s| s.media.iter().copied()).chain(current.iter().copied()).collect();
    if used.len() != media.len() || used.len() != (snapshots.len() + 1) * slots.len() {
        return Err(SNAPSHOT_DISK);
    }
    Ok(ColdSnapshots { current, current_parent: parent.name.clone(), media, snapshots })
}
#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = include_str!("../../../../scripts/fixtures/virtualbox-single-disk.vbox");

    #[test]
    fn reads_modern_and_legacy_known_settings() {
        let vm = read(SAMPLE.as_bytes()).unwrap();
        let m = vm.settings;
        assert_eq!(
            (m.name.as_str(), vm.files[0].as_str(), m.cpus, m.memory_mib, m.firmware),
            ("Legacy VM", "Old Disk.vdi", 3, 3072, Firmware::Uefi)
        );
        let legacy = SAMPLE
            .replace("1.20-linux", "1.14-linux")
            .replace(r#"<Platform architecture="x86"><CPU count="3"/><x86><CPU/></x86></Platform>"#, "")
            .replace("<Hardware>", "<Hardware><CPU/>")
            .replace(r#"<Firmware type="EFI"/>"#, "");
        let m = read(legacy.as_bytes()).unwrap().settings;
        assert_eq!((m.cpus, m.firmware), (1, Firmware::Bios));
        let current = SAMPLE.replace("http://www.innotek.de/VirtualBox-settings", "http://www.virtualbox.org/");
        assert_eq!(read(current.as_bytes()).unwrap().settings.name, "Legacy VM");
        assert!(read(SAMPLE.replace("innotek.de", "example.invalid").as_bytes()).is_err());
    }

    #[test]
    fn reads_arm64_platform_and_guest_hint_without_guessing_x86_bitness() {
        let arm = SAMPLE
            .replace(r#"architecture="x86""#, r#"architecture="ARM""#)
            .replace("<x86>", "<arm>")
            .replace("</x86>", "</arm>")
            .replace("<Machine name=", "<Machine OSType=\"Windows11_arm64\" name=");
        let settings = read(arm.as_bytes()).unwrap().settings;
        assert_eq!(settings.architecture, Some(Architecture::Aarch64));
        assert_eq!(settings.guest.as_deref(), Some("Windows11_arm64"));
        assert_eq!(settings.firmware, Firmware::Uefi);
        assert!(read(arm.replace(r#"type="EFI""#, r#"type="BIOS""#).as_bytes()).is_err());
        assert_eq!(read(SAMPLE.as_bytes()).unwrap().settings.architecture, None);
    }

    #[test]
    fn follows_attached_disk_slots_not_media_registry_order() {
        let second_uuid = "{64b16922-aa4a-4e9e-a659-0f9429511c1a}";
        let xml = SAMPLE.replace(
            "</HardDisks>",
            &format!(r#"<HardDisk uuid="{second_uuid}" location="Data.vhd" format="VHD" type="Normal"/></HardDisks>"#),
        ).replace(
            r#"<AttachedDevice type="HardDisk">"#,
            r#"<AttachedDevice type="HardDisk" port="2" device="0">"#,
        ).replace(
            "</StorageController>",
            &format!(r#"<AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{second_uuid}"/></AttachedDevice></StorageController>"#),
        );
        let vm = read(xml.as_bytes()).unwrap();
        assert_eq!(vm.files, ["Data.vhd", "Old Disk.vdi"]);
        assert!(read(xml.replace("port=\"2\"", "port=\"0\"").as_bytes()).is_err());
    }

    #[test]
    fn rejects_nonlocal_unmatched_and_non_cold_inputs() {
        for (before, after) in [
            ("Old Disk.vdi", "../disk.vdi"),
            ("Old Disk.vdi", "/tmp/disk.vdi"),
            ("Old Disk.vdi", "https://example.invalid/disk.vdi"),
            ("Old Disk.vdi", "C:\\disk.vdi"),
            ("architecture=\"x86\"", "architecture=\"unknown\""),
            ("<Machine", "<Machine stateFile=\"saved.sav\""),
            ("</Hardware>", "<Snapshot/></Hardware>"),
            ("format=\"VDI\"", "format=\"RAW\""),
            ("type=\"Normal\"/>", "type=\"Normal\"><HardDisk/></HardDisk>"),
            ("type=\"DVD\"/>", "type=\"DVD\"><HostDrive src=\"/dev/dvd\"/></AttachedDevice>"),
            ("<Image uuid=\"{e416031d", "<Image uuid=\"{f416031d"),
        ] {
            assert!(read(SAMPLE.replace(before, after).as_bytes()).is_err(), "{after}");
        }
    }

    #[test]
    fn cold_disk_tree_keeps_current_parent_and_refuses_bad_checkpoints() {
        const BASE: &str = "{00000000-0000-0000-0000-000000000001}";
        const CHILD: &str = "{00000000-0000-0000-0000-000000000002}";
        const SNAP: &str = "{00000000-0000-0000-0000-000000000003}";
        let storage = |id| {
            format!(
                r#"<StorageControllers><StorageController name="SATA"><AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{id}"/></AttachedDevice></StorageController></StorageControllers>"#
            )
        };
        let fixture = format!(
            r#"<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="Tree" currentSnapshot="{SNAP}"><MediaRegistry><HardDisks><HardDisk uuid="{BASE}" location="base.vdi" format="VDI"><HardDisk uuid="{CHILD}" location="Snapshots/child.vdi" format="VDI"/></HardDisk></HardDisks></MediaRegistry><Platform architecture="x86"><CPU count="2"/></Platform><Hardware><Memory RAMSize="1024"/></Hardware>{}<Snapshot name="Root" uuid="{SNAP}"><Hardware><CPU count="2"/><Memory RAMSize="1024"/></Hardware>{}</Snapshot></Machine></VirtualBox>"#,
            storage(CHILD),
            storage(BASE)
        );
        let plan = read(fixture.as_bytes()).unwrap().snapshots.unwrap();
        assert_eq!(plan.current_parent, "Root");
        assert_eq!(plan.snapshots[0].parent, None);
        assert_eq!(plan.media[1].parent, Some(BASE.parse().unwrap()));
        let arm = fixture
            .replace("architecture=\"x86\"", "architecture=\"ARM\"")
            .replace("<Hardware>", "<Hardware><Firmware type=\"EFI\"/>")
            .replace(
                "<Hardware><Firmware type=\"EFI\"/><CPU count=\"2\"/>",
                "<Platform architecture=\"ARM\"><CPU count=\"2\"/></Platform><Hardware><Firmware type=\"EFI\"/>",
            );
        let parsed = read(arm.as_bytes()).unwrap();
        assert_eq!(parsed.settings.architecture, Some(Architecture::Aarch64));
        assert_eq!(parsed.settings.firmware, Firmware::Uefi);
        assert!(parsed.snapshots.is_some());
        assert!(read(arm.replacen("type=\"EFI\"", "type=\"BIOS\"", 1).as_bytes()).is_err());
        assert!(read(arm.replacen("architecture=\"ARM\"", "architecture=\"x86\"", 1).as_bytes()).is_err());
        for bad in [
            fixture.replace("Snapshots/child.vdi", "../child.vdi"),
            fixture.replace("<Snapshot ", "<Snapshot stateFile=\"online.sav\" "),
            fixture.replacen("RAMSize=\"1024\"", "RAMSize=\"0\"", 1),
            fixture.replace("currentSnapshot", "unknownSnapshot"),
        ] {
            assert!(read(bad.as_bytes()).is_err(), "{bad}");
        }
        // Historical CPU/RAM differences in snapshots are preserved rather than refused.
        let varied = fixture.replacen(
            r#"<CPU count="2"/><Memory RAMSize="1024"/>"#,
            r#"<CPU count="1"/><Memory RAMSize="512"/>"#,
            1,
        );
        let varied_plan = read(varied.as_bytes()).unwrap().snapshots.unwrap();
        assert_eq!((varied_plan.snapshots[0].cpus, varied_plan.snapshots[0].memory_mib), (1, 512));
    }

    #[test]
    fn multi_disk_branched_cold_snapshots_follow_slot_order_and_refuse_topology_changes() {
        const S_ROOT: &str = "{00000000-0000-0000-0000-000000000011}";
        const S_A: &str = "{00000000-0000-0000-0000-000000000012}";
        const S_B: &str = "{00000000-0000-0000-0000-000000000013}";
        const S_CUR: &str = "{00000000-0000-0000-0000-000000000014}";
        const D_ROOT: &str = "{00000000-0000-0000-0000-000000000021}";
        const D_A: &str = "{00000000-0000-0000-0000-000000000022}";
        const D_B: &str = "{00000000-0000-0000-0000-000000000023}";
        const D_CUR: &str = "{00000000-0000-0000-0000-000000000024}";
        const SNAP_ROOT: &str = "{00000000-0000-0000-0000-000000000031}";
        const SNAP_A: &str = "{00000000-0000-0000-0000-000000000032}";
        const SNAP_B: &str = "{00000000-0000-0000-0000-000000000033}";
        let attach = |sys, data| {
            format!(
                r#"<StorageControllers><StorageController name="SATA"><AttachedDevice type="HardDisk" port="2" device="0"><Image uuid="{data}"/></AttachedDevice><AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{sys}"/></AttachedDevice></StorageController></StorageControllers>"#
            )
        };
        let xml = format!(
            r#"<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="Multi" currentSnapshot="{SNAP_B}"><MediaRegistry><HardDisks><HardDisk uuid="{D_ROOT}" location="data.vdi" format="VDI"><HardDisk uuid="{D_A}" location="Snapshots/da.vdi" format="VDI"/><HardDisk uuid="{D_B}" location="Snapshots/db.vdi" format="VDI"><HardDisk uuid="{D_CUR}" location="Snapshots/dcur.vdi" format="VDI"/></HardDisk></HardDisk><HardDisk uuid="{S_ROOT}" location="sys.vdi" format="VDI"><HardDisk uuid="{S_A}" location="Snapshots/sa.vdi" format="VDI"/><HardDisk uuid="{S_B}" location="Snapshots/sb.vdi" format="VDI"><HardDisk uuid="{S_CUR}" location="Snapshots/scur.vdi" format="VDI"/></HardDisk></HardDisk></HardDisks></MediaRegistry><Platform architecture="x86"><CPU count="2"/></Platform><Hardware><Memory RAMSize="1536"/></Hardware>{}<Snapshot name="Root" uuid="{SNAP_ROOT}"><Hardware><CPU count="1"/><Memory RAMSize="512"/></Hardware>{}<Snapshots><Snapshot name="BranchA" uuid="{SNAP_A}"><Hardware><CPU count="2"/><Memory RAMSize="1024"/></Hardware>{}</Snapshot><Snapshot name="BranchB" uuid="{SNAP_B}"><Hardware><CPU count="4"/><Memory RAMSize="2048"/></Hardware>{}</Snapshot></Snapshots></Snapshot></Machine></VirtualBox>"#,
            attach(S_CUR, D_CUR),
            attach(S_ROOT, D_ROOT),
            attach(S_A, D_A),
            attach(S_B, D_B),
        );
        let parsed = read(xml.as_bytes()).unwrap();
        assert_eq!(parsed.files, ["Snapshots/scur.vdi", "Snapshots/dcur.vdi"]);
        let plan = parsed.snapshots.unwrap();
        assert_eq!(plan.current_parent, "BranchB");
        assert_eq!(plan.current, [S_CUR.parse::<MachineId>().unwrap(), D_CUR.parse::<MachineId>().unwrap()]);
        assert_eq!(plan.snapshots.len(), 3);
        assert_eq!(
            (plan.snapshots[0].name.as_str(), plan.snapshots[0].cpus, plan.snapshots[0].memory_mib),
            ("Root", 1, 512)
        );
        assert_eq!(
            (plan.snapshots[1].name.as_str(), plan.snapshots[1].parent.as_deref(), plan.snapshots[1].cpus),
            ("BranchA", Some("Root"), 2)
        );
        assert_eq!(
            (plan.snapshots[2].name.as_str(), plan.snapshots[2].parent.as_deref(), plan.snapshots[2].memory_mib),
            ("BranchB", Some("Root"), 2048)
        );
        // Changing disk slot port between snapshots must be refused.
        assert!(read(xml.replacen(r#"port="2""#, r#"port="3""#, 1).as_bytes()).is_err());
        // Cross-controller snapshot layouts must be refused.
        let split_ctrl = xml.replace(
            &format!(r#"<AttachedDevice type="HardDisk" port="2" device="0"><Image uuid="{D_CUR}"/></AttachedDevice>"#),
            &format!(r#"</StorageController><StorageController name="IDE"><AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{D_CUR}"/></AttachedDevice>"#),
        );
        assert!(read(split_ctrl.as_bytes()).is_err());
    }

    #[test]
    fn linear_snapshot_history_reaches_the_thirty_two_checkpoint_limit() {
        let make_chain = |count: usize| -> String {
            let uuid = |prefix: u8, idx: usize| format!("{{00000000-0000-0000-00{prefix:02x}-{idx:012x}}}");
            let mut media = String::new();
            for i in 0..=count {
                let loc = if i == 0 { "disk.vdi".to_owned() } else { format!("Snapshots/d{i}.vdi") };
                media.push_str(&format!(r#"<HardDisk uuid="{}" location="{loc}" format="VDI">"#, uuid(1, i + 1)));
            }
            for _ in 0..=count {
                media.push_str("</HardDisk>");
            }
            let attach = |disk_id: String| {
                format!(
                    r#"<StorageControllers><StorageController name="SATA"><AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{disk_id}"/></AttachedDevice></StorageController></StorageControllers>"#
                )
            };
            let mut snaps = String::new();
            for i in 0..count {
                let name = format!("S{}", i + 1);
                snaps.push_str(&format!(
                    r#"<Snapshot name="{name}" uuid="{}"><Hardware><CPU count="1"/><Memory RAMSize="512"/></Hardware>{}"#,
                    uuid(2, i + 1),
                    attach(uuid(1, i + 1)),
                ));
                if i + 1 < count {
                    snaps.push_str("<Snapshots>");
                }
            }
            for i in (0..count).rev() {
                if i + 1 < count {
                    snaps.push_str("</Snapshots>");
                }
                snaps.push_str("</Snapshot>");
            }
            format!(
                r#"<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="Deep" currentSnapshot="{}"><MediaRegistry><HardDisks>{media}</HardDisks></MediaRegistry><Platform architecture="x86"><CPU count="1"/></Platform><Hardware><Memory RAMSize="512"/></Hardware>{}{snaps}</Machine></VirtualBox>"#,
                uuid(2, count),
                attach(uuid(1, count + 1)),
            )
        };
        let max_valid = read(make_chain(SNAPSHOT_LIMIT).as_bytes()).unwrap();
        let plan = max_valid.snapshots.unwrap();
        assert_eq!(plan.snapshots.len(), SNAPSHOT_LIMIT);
        assert_eq!(plan.current_parent, format!("S{SNAPSHOT_LIMIT}"));
        assert!(read(make_chain(SNAPSHOT_LIMIT + 1).as_bytes()).is_err());
    }

    #[test]
    fn cold_vhd_and_mixed_slot_snapshot_trees_are_accepted_while_mixed_chain_formats_are_refused() {
        const S_BASE: &str = "{00000000-0000-0000-0000-000000000401}";
        const S_CUR: &str = "{00000000-0000-0000-0000-000000000402}";
        const D_BASE: &str = "{00000000-0000-0000-0000-000000000403}";
        const D_CUR: &str = "{00000000-0000-0000-0000-000000000404}";
        const SNAP: &str = "{00000000-0000-0000-0000-000000000405}";
        let attach = |sys, data| {
            format!(
                r#"<StorageControllers><StorageController name="SATA"><AttachedDevice type="HardDisk" port="0" device="0"><Image uuid="{sys}"/></AttachedDevice><AttachedDevice type="HardDisk" port="1" device="0"><Image uuid="{data}"/></AttachedDevice></StorageController></StorageControllers>"#
            )
        };
        let xml = format!(
            r#"<VirtualBox xmlns="http://www.virtualbox.org/" version="1.20-linux"><Machine name="VHD Tree" currentSnapshot="{SNAP}"><MediaRegistry><HardDisks><HardDisk uuid="{S_BASE}" location="sys.vhd" format="VHD"><HardDisk uuid="{S_CUR}" location="Snapshots/sys-cur.vhd" format="VHD"/></HardDisk><HardDisk uuid="{D_BASE}" location="data.vdi" format="VDI"><HardDisk uuid="{D_CUR}" location="Snapshots/data-cur.vdi" format="VDI"/></HardDisk></HardDisks></MediaRegistry><Platform architecture="x86"><CPU count="2"/></Platform><Hardware><Memory RAMSize="1024"/></Hardware>{}<Snapshot name="Root" uuid="{SNAP}"><Hardware><CPU count="2"/><Memory RAMSize="1024"/></Hardware>{}</Snapshot></Machine></VirtualBox>"#,
            attach(S_CUR, D_CUR),
            attach(S_BASE, D_BASE),
        );
        let parsed = read(xml.as_bytes()).unwrap();
        let plan = parsed.snapshots.unwrap();
        let fmt = |id: &str| plan.media.iter().find(|m| m.id == id.parse::<MachineId>().unwrap()).unwrap().format;
        assert_eq!(fmt(S_BASE), MediumFormat::Vhd);
        assert_eq!(fmt(S_CUR), MediumFormat::Vhd);
        assert_eq!(fmt(D_BASE), MediumFormat::Vdi);
        assert_eq!(fmt(D_CUR), MediumFormat::Vdi);
        // Mixing VHD parent with VDI child (or mismatched extension/format) must be refused.
        let mixed_chain = xml.replace(
            r#"location="Snapshots/sys-cur.vhd" format="VHD""#,
            r#"location="Snapshots/sys-cur.vdi" format="VDI""#,
        );
        assert!(read(mixed_chain.as_bytes()).is_err());
        let bad_ext = xml.replace(r#"location="Snapshots/sys-cur.vhd""#, r#"location="Snapshots/sys-cur.vdi""#);
        assert!(read(bad_ext.as_bytes()).is_err());

        // Cold VMDK snapshot chains (including alongside VDI/VHD slots) are accepted; mixing inside one chain is refused.
        let vmdk_xml =
            xml.replace(r#"location="sys.vhd" format="VHD""#, r#"location="sys.vmdk" format="VMDK""#).replace(
                r#"location="Snapshots/sys-cur.vhd" format="VHD""#,
                r#"location="Snapshots/sys-cur.vmdk" format="VMDK""#,
            );
        let parsed_vmdk = read(vmdk_xml.as_bytes()).unwrap().snapshots.unwrap();
        let vmdk_fmt =
            |id: &str| parsed_vmdk.media.iter().find(|m| m.id == id.parse::<MachineId>().unwrap()).unwrap().format;
        assert_eq!(vmdk_fmt(S_BASE), MediumFormat::Vmdk);
        assert_eq!(vmdk_fmt(S_CUR), MediumFormat::Vmdk);
        assert_eq!(vmdk_fmt(D_BASE), MediumFormat::Vdi);
        let mixed_vmdk = vmdk_xml.replace(
            r#"location="Snapshots/sys-cur.vmdk" format="VMDK""#,
            r#"location="Snapshots/sys-cur.vdi" format="VDI""#,
        );
        assert!(read(mixed_vmdk.as_bytes()).is_err());

        // VirtualBox's conventional braced-UUID snapshot filenames and ordinary local filenames are accepted.
        let braced = xml
            .replace(r#"location="sys.vhd""#, r#"location="Büro (1).vhd""#)
            .replace(r#"location="Snapshots/sys-cur.vhd""#, &format!(r#"location="Snapshots/{S_CUR}.vhd""#))
            .replace(r#"location="data.vdi""#, r#"location="_lab.vdi""#)
            .replace(r#"location="Snapshots/data-cur.vdi""#, &format!(r#"location="Snapshots/{D_CUR}.vdi""#));
        let parsed_braced = read(braced.as_bytes()).unwrap();
        assert_eq!(parsed_braced.files, vec![format!("Snapshots/{S_CUR}.vhd"), format!("Snapshots/{D_CUR}.vdi")]);
    }
}

// Only ordinary disks in the machine directory or its conventional Snapshots folder.
