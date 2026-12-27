//! Read metadata for one cold VirtualBox machine via `craft-vbox`, enforcing
//! BoxCraft's snapshot naming policy on top of the format parser.
use super::Error;
use crate::storage::VirtualBoxMetadata;
use boxcraft_model::{Architecture, Firmware, MachineId};
use std::io::Read;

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

fn map_error(err: craft_vbox::Error) -> Error {
    match err {
        craft_vbox::Error::Invalid => {
            Error::Appliance("Expected one standalone VirtualBox machine with locally registered disks")
        }
        craft_vbox::Error::Xml(msg) => Error::Disk(format!("Invalid VirtualBox settings XML: {msg}")),
        craft_vbox::Error::SavedOrEncryptedState => Error::Appliance(
            "Shut down the VirtualBox VM before importing; saved or encrypted VM state cannot be migrated",
        ),
        craft_vbox::Error::UnsupportedArchitecture => Error::Appliance("Unsupported VirtualBox platform architecture"),
        craft_vbox::Error::UnsupportedFirmware => Error::Appliance("Unsupported VirtualBox firmware type"),
        craft_vbox::Error::Arm64RequiresUefi => Error::Appliance("An Arm64 machine needs UEFI firmware"),
        craft_vbox::Error::UnsupportedMedia => {
            Error::Appliance("Linked, encrypted or special VirtualBox media are not supported")
        }
        craft_vbox::Error::UnsafeDiskLocation => {
            Error::Appliance("VirtualBox disk location must be a nearby filename without paths or URLs")
        }
        craft_vbox::Error::UnsupportedDiskFormat => {
            Error::Appliance("Choose a VirtualBox machine with nearby supported VDI, VHD or sparse VMDK disks")
        }
        craft_vbox::Error::TooManyDisks { .. } => {
            Error::Appliance("BoxCraft currently supports at most four disks per imported machine")
        }
        craft_vbox::Error::MultipleControllers => {
            Error::Appliance("Multiple disk controllers need an explicit boot-disk mapping before import")
        }
        craft_vbox::Error::UnsupportedSnapshot => Error::Appliance(
            "Snapshot import requires a powered-off VM with matching local VDI, VHD or sparse VMDK disks and cold disk-only checkpoints",
        ),
        craft_vbox::Error::InvalidSnapshotName => Error::Appliance(
            "Snapshot names must be unique supported names and cannot use BoxCraft automatic snapshot names",
        ),
        craft_vbox::Error::SnapshotTopologyChanged => Error::Appliance(
            "VirtualBox snapshots change attached disk slots; only checkpoints with matching disk topology can be imported",
        ),
        craft_vbox::Error::Io(io_err) => Error::File(io_err),
        _ => Error::Appliance("Expected one standalone VirtualBox machine with locally registered disks"),
    }
}

pub(crate) fn read(input: impl Read) -> Result<Machine, Error> {
    let parsed = craft_vbox::read_machine(input).map_err(map_error)?;
    let architecture = parsed
        .architecture
        .map(|arch| match arch {
            craft_vbox::Architecture::Aarch64 => Ok(Architecture::Aarch64),
            _ => Err(Error::Appliance("Unsupported VirtualBox platform architecture")),
        })
        .transpose()?;
    let firmware = match parsed.firmware {
        craft_vbox::Firmware::Bios => Firmware::Bios,
        craft_vbox::Firmware::Uefi => Firmware::Uefi,
        _ => return Err(Error::Appliance("Unsupported VirtualBox firmware type")),
    };
    let snapshots = parsed
        .snapshots
        .map(|snaps| {
            let media = snaps
                .media
                .into_iter()
                .map(|m| {
                    let format = match m.format {
                        craft_vbox::MediumFormat::Vdi => MediumFormat::Vdi,
                        craft_vbox::MediumFormat::Vhd => MediumFormat::Vhd,
                        craft_vbox::MediumFormat::Vmdk => MediumFormat::Vmdk,
                        _ => {
                            return Err(Error::Appliance(
                                "Snapshot import requires a powered-off VM with matching local VDI, VHD or sparse VMDK disks and cold disk-only checkpoints",
                            ));
                        }
                    };
                    Ok(Medium {
                        id: MachineId::from_bytes(m.id),
                        parent: m.parent.map(MachineId::from_bytes),
                        file: m.file,
                        format,
                    })
                })
                .collect::<Result<Vec<_>, Error>>()?;
            let mut snapshots = Vec::with_capacity(snaps.snapshots.len());
            for s in snaps.snapshots {
                crate::storage::validate_name(&s.name)?;
                if crate::storage::is_automatic(&s.name) {
                    return Err(Error::Appliance(
                        "Snapshot names must be unique supported names and cannot use BoxCraft automatic snapshot names",
                    ));
                }
                snapshots.push(Snapshot {
                    name: s.name,
                    parent: s.parent,
                    media: s.media.into_iter().map(MachineId::from_bytes).collect(),
                    cpus: s.cpus,
                    memory_mib: s.memory_mib,
                });
            }
            Ok(ColdSnapshots {
                media,
                snapshots,
                current: snaps.current.into_iter().map(MachineId::from_bytes).collect(),
                current_parent: snaps.current_parent,
            })
        })
        .transpose()?;

    Ok(Machine {
        files: parsed.files,
        settings: VirtualBoxMetadata {
            name: parsed.name,
            architecture,
            guest: parsed.guest,
            cpus: parsed.cpus,
            memory_mib: parsed.memory_mib,
            firmware,
        },
        snapshots,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = include_str!("../../../../scripts/fixtures/virtualbox-single-disk.vbox");
    const SNAPSHOT_LIMIT: usize = craft_vbox::SNAPSHOT_LIMIT;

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
        assert!(read(xml.replacen(r#"port="2""#, r#"port="3""#, 1).as_bytes()).is_err());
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
        let mixed_chain = xml.replace(
            r#"location="Snapshots/sys-cur.vhd" format="VHD""#,
            r#"location="Snapshots/sys-cur.vdi" format="VDI""#,
        );
        assert!(read(mixed_chain.as_bytes()).is_err());
        let bad_ext = xml.replace(r#"location="Snapshots/sys-cur.vhd""#, r#"location="Snapshots/sys-cur.vdi""#);
        assert!(read(bad_ext.as_bytes()).is_err());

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

        let braced = xml
            .replace(r#"location="sys.vhd""#, r#"location="Büro (1).vhd""#)
            .replace(r#"location="Snapshots/sys-cur.vhd""#, &format!(r#"location="Snapshots/{S_CUR}.vhd""#))
            .replace(r#"location="data.vdi""#, r#"location="_lab.vdi""#)
            .replace(r#"location="Snapshots/data-cur.vdi""#, &format!(r#"location="Snapshots/{D_CUR}.vdi""#));
        let parsed_braced = read(braced.as_bytes()).unwrap();
        assert_eq!(parsed_braced.files, vec![format!("Snapshots/{S_CUR}.vhd"), format!("Snapshots/{D_CUR}.vdi")]);
    }
}
