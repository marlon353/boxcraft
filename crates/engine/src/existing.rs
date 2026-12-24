//! Bring in a machine or disk made elsewhere. Looking at one reads its settings and disk header and
//! copies nothing; only an explicit import writes, and it never changes the source.
use super::{Architecture, Definition, Firmware, MachineId, Manager};
use boxcraft_io::storage;
use std::path::Path;

/// What kind of file an existing machine or disk is, told by its extension.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExistingKind {
    /// A `.vbox` settings file with its disk beside it.
    #[serde(rename = "virtualbox")]
    VirtualBox,
    /// A `.vmx` settings file with its disk beside it.
    Vmware,
    /// A standalone `.img`, `.raw`, `.vdi`, `.vhd` or `.vmdk` disk, which records no machine settings.
    Disk,
}

impl ExistingKind {
    pub fn of(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "vbox" => Some(Self::VirtualBox),
            "vmx" => Some(Self::Vmware),
            "img" | "raw" | "vdi" | "vhd" | "vmdk" => Some(Self::Disk),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::VirtualBox => "VirtualBox machine",
            Self::Vmware => "VMware machine",
            Self::Disk => "Standalone virtual disk",
        }
    }
}

/// What an import of this file would bring in. A standalone disk records only its size.
#[derive(Debug, serde::Serialize)]
pub struct Existing {
    pub kind: ExistingKind,
    pub name: String,
    /// The size of the disk as the guest sees it.
    pub disk_bytes: u64,
    pub data_disk_bytes: Vec<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub snapshot_names: Vec<String>,
    /// Import requires explicit acceptance of rebuilt UEFI stores for these checkpoints.
    pub fresh_snapshot_firmware_required: bool,
    pub architecture: Option<Architecture>,
    pub guest: Option<String>,
    pub firmware: Option<Firmware>,
    pub cpus: Option<u16>,
    pub memory_mib: Option<u32>,
}

const CHOOSE: &str = "Choose a .vbox or .vmx machine file, or a standalone .img, .raw, .vdi, .vhd or .vmdk disk";

/// Validate the file as an import would and say what it holds. Nothing is copied, started or changed.
pub fn inspect_existing(path: &Path) -> Result<Existing, String> {
    let kind = ExistingKind::of(path).ok_or(CHOOSE)?;
    let (disks, settings) = match kind {
        ExistingKind::VirtualBox => storage::open_virtualbox(path).map(|(disks, settings)| (disks, Some(settings))),
        ExistingKind::Vmware => storage::open_vmware(path).map(|(raw, settings)| (vec![raw], Some(settings))),
        ExistingKind::Disk => storage::open_standalone_disk(path).map(|raw| (vec![raw], None)),
    }
    .map_err(|error| error.to_string())?;
    let mut disks = disks.into_iter();
    let raw = disks.next().ok_or("The source has no system disk")?;
    let disk_bytes = raw.bytes;
    let snapshot_names = raw.snapshot_names();
    let data_disk_bytes = disks.map(|raw| raw.bytes).collect();
    Ok(match settings {
        Some(settings) => Existing {
            kind,
            name: settings.name,
            disk_bytes,
            data_disk_bytes,
            fresh_snapshot_firmware_required: settings.firmware == Firmware::Uefi && !snapshot_names.is_empty(),
            snapshot_names,
            architecture: settings.architecture,
            guest: settings.guest,
            firmware: Some(settings.firmware),
            cpus: Some(settings.cpus),
            memory_mib: Some(settings.memory_mib),
        },
        None => Existing {
            kind,
            name: raw.name,
            disk_bytes,
            data_disk_bytes,
            fresh_snapshot_firmware_required: false,
            snapshot_names,
            architecture: None,
            guest: None,
            firmware: None,
            cpus: None,
            memory_mib: None,
        },
    })
}

/// Whether this client can import a machine with this architecture and firmware on this host, and the
/// reason when it cannot. The import itself asks the same question again.
pub fn import_check(name: &str, architecture: Architecture, firmware: Firmware) -> Result<(), String> {
    super::storage::import_profile(architecture, firmware)?;
    super::storage::qemu_import(&Definition { name: name.to_owned(), architecture, firmware, ..Definition::default() })
}

/// What a machine made by an import does not get from its source, for the review before the import
/// and its result. `tpm_left_out` is an appliance's record that its source had a TPM.
pub fn import_notes(architecture: Architecture, firmware: Firmware, tpm_left_out: bool) -> Vec<String> {
    let mut notes = vec![
        "A network connection: the machine arrives powered off and disconnected. Choose its network in the machine's settings once you trust it.".to_owned(),
    ];
    if firmware == Firmware::Uefi {
        notes.push(super::uefi_variables_note(architecture));
    }
    if tpm_left_out {
        notes.push(format!(
            "The TPM of the machine this was exported from, whose state was left out on purpose. This machine has the TPM off. {}",
            super::TPM_LOSS
        ));
    }
    notes
}

impl Manager {
    /// Import whichever kind of file this is into a new powered-off machine. A machine file brings its
    /// own firmware. A standalone disk needs `firmware` and takes a `guest` label, which a machine
    /// file's import does not read.
    pub fn import_existing(
        &mut self,
        path: &Path,
        name: Option<String>,
        architecture: Architecture,
        firmware: Option<Firmware>,
        guest: Option<String>,
    ) -> Result<MachineId, String> {
        let kind = ExistingKind::of(path).ok_or(CHOOSE)?;
        if kind != ExistingKind::Disk && guest.is_some() {
            return Err(
                "A guest label is taken for a standalone disk only. A machine file's import does not read one.".into(),
            );
        }
        match kind {
            ExistingKind::VirtualBox => self.import_virtualbox(path, name, architecture),
            ExistingKind::Vmware => self.import_vmware(path, name, architecture),
            ExistingKind::Disk => {
                let firmware = firmware.ok_or("Choose the BIOS or UEFI firmware this disk was installed with")?;
                self.import_standalone_disk(path, name, architecture, firmware, guest)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_told_by_its_extension_and_anything_else_is_refused_unread() {
        for (name, kind) in [
            ("Guest.vbox", ExistingKind::VirtualBox),
            ("Guest.VMX", ExistingKind::Vmware),
            ("disk.vdi", ExistingKind::Disk),
            ("disk.Vhd", ExistingKind::Disk),
            ("disk.vmdk", ExistingKind::Disk),
        ] {
            assert_eq!(ExistingKind::of(Path::new(name)), Some(kind), "{name}");
        }
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        for name in ["appliance.ova", "disk.qcow2", "installer.iso", "vbox"] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"not a machine").unwrap();
            assert_eq!(ExistingKind::of(&path), None, "{name}");
            assert!(inspect_existing(&path).unwrap_err().contains("Choose"), "{name}");
            assert!(manager.import_existing(&path, None, Architecture::X86_64, Some(Firmware::Bios), None).is_err());
        }
        // A file with the right name and the wrong contents is refused, and a refusal registers nothing.
        let fake = dir.path().join("disk.vdi");
        std::fs::write(&fake, b"not a disk").unwrap();
        assert!(inspect_existing(&fake).is_err());
        assert!(
            manager.import_existing(&fake, None, Architecture::X86_64, None, None).unwrap_err().contains("firmware")
        );
        assert!(manager.import_existing(&fake, None, Architecture::X86_64, Some(Firmware::Bios), None).is_err());
        assert!(manager.machines().is_empty());
        assert_eq!(std::fs::read(&fake).unwrap(), b"not a disk");
    }
}
