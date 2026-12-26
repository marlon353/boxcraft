use super::{Architecture, Definition, Firmware, MachineId, Manager};
pub use boxcraft_io::storage::{
    ApplianceExport, ArchiveExportOptions, ArchiveSummary, inspect_archive, is_archive_path,
};
use std::path::{Path, PathBuf};

/// What the person asking for an export has agreed to leave behind.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExportOptions {
    /// Export a machine that has a TPM without the TPM's state. The copy arrives with the TPM off.
    pub without_tpm: bool,
}

/// What an export wrote, and in plain sentences what is in it and what is not.
#[derive(Debug, serde::Serialize)]
pub struct Exported {
    pub path: PathBuf,
    /// `ova`, `ovf`, `vdi`, `vhd` or `vmdk`.
    pub format: &'static str,
    pub carried: Vec<String>,
    pub not_carried: Vec<String>,
}

/// What a guest loses when its machine arrives without the TPM it was set up with.
pub const TPM_LOSS: &str = "Whatever the guest sealed to its TPM cannot be opened by the copy. For Windows that is the BitLocker key of an encrypted drive, so the copy asks for the BitLocker recovery key at start unless BitLocker or device encryption was turned off first, and Windows Hello PINs and passkeys, which have to be set up again. Windows 11 checks for a TPM when it is installed, not at each start.";

/// The fallback loader the firmware of a machine with new variables starts.
fn fallback_loader(architecture: Architecture) -> &'static str {
    match architecture.resolved() {
        Architecture::Aarch64 => r"\EFI\BOOT\BOOTAA64.EFI",
        _ => r"\EFI\BOOT\BOOTX64.EFI",
    }
}

/// Why a UEFI machine that arrives without its variables file may not start, without claiming that it will.
pub fn uefi_variables_note(architecture: Architecture) -> String {
    format!(
        "The UEFI variables file, which holds the boot entries, the boot order and Secure Boot keys. The machine an import makes gets new variables, so its firmware finds only the fallback loader on the disk, {}. Windows and most Linux installers put one there. BoxCraft has not looked for it on this disk: a guest that registered only its own boot entry will not start until its loader is copied there.",
        fallback_loader(architecture)
    )
}

/// What an appliance (`appliance`) or a bare disk export of this machine holds and leaves out.
/// The export itself reports the same sentences.
pub fn export_notes(config: &Definition, data_disks: usize, appliance: bool) -> (Vec<String>, Vec<String>) {
    let mut carried =
        vec!["The current contents of the system disk, compared with the source sector by sector.".into()];
    let mut left = Vec::new();
    if appliance {
        carried.push(format!(
            "The name, the guest label ({}), {} processor{} and {} MiB of memory.",
            config.guest,
            config.cpus,
            if config.cpus == 1 { "" } else { "s" },
            config.memory_mib
        ));
        carried.push(format!(
            "The architecture ({}) and firmware ({}). Other products read the firmware and ignore the architecture and guest label, which only BoxCraft writes.",
            config.architecture.resolved().label(),
            config.firmware.label()
        ));
        left.push("Snapshots, the network setting and port rules, shared folders, discs and floppies, and every other hardware setting such as the display adapter, disk controller and sound. An import leaves the machine powered off and disconnected from the network.".into());
    } else {
        left.push("The machine's settings: a disk file records none. Whoever imports it has to name the architecture, the firmware and, for a machine whose devices follow its guest label, the label.".into());
        left.push("Snapshots.".into());
        if data_disks == 1 {
            left.push("1 attached data disk: a bare disk export writes the system disk only.".into());
        } else if data_disks > 1 {
            left.push(format!("{data_disks} attached data disks: a bare disk export writes the system disk only."));
        }
    }
    if config.firmware == Firmware::Uefi {
        left.push(uefi_variables_note(config.architecture));
    }
    if !config.secure_boot.is_off() {
        left.push("The Secure Boot setting. An imported machine has Secure Boot off.".into());
    }
    if config.tpm {
        left.push(format!(
            "The TPM and its state, which stay with this machine. An imported machine has the TPM off. {TPM_LOSS}"
        ));
    }
    (carried, left)
}

/// What a portable native `.boxcraft` archive of this machine holds and leaves out.
pub fn archive_export_notes(
    config: &Definition,
    data_disks: usize,
    include_uefi_vars: bool,
) -> (Vec<String>, Vec<String>) {
    let disk_summary = if data_disks == 0 {
        "The system disk".to_owned()
    } else if data_disks == 1 {
        "The system disk and 1 attached data disk".to_owned()
    } else {
        format!("The system disk and {data_disks} attached data disks")
    };
    let mut carried = vec![
        format!(
            "{disk_summary}, with the full offline snapshot tree and per-snapshot hardware metadata, SHA-256 verified on import."
        ),
        format!(
            "Sanitized portable machine settings: guest label ({}), {} processor{}, {} MiB of memory, {} architecture and {} firmware.",
            config.guest,
            config.cpus,
            if config.cpus == 1 { "" } else { "s" },
            config.memory_mib,
            config.architecture.resolved().label(),
            config.firmware.label(),
        ),
    ];
    let mut left = vec![
        "Network attachment, port forwards, shared folders, clipboard sharing, remote display, render node, CPU placement, autostart, logs and traffic captures. An imported copy arrives powered off and disconnected.".into(),
    ];
    if config.firmware == Firmware::Uefi {
        if include_uefi_vars {
            carried.push("The UEFI variables file (vars.fd and any per-snapshot firmware variables).".into());
        } else {
            left.push(uefi_variables_note(config.architecture));
        }
    }
    if config.tpm {
        left.push(format!(
            "The TPM and its state, which stay with this machine. An imported machine has the TPM off. {TPM_LOSS}"
        ));
    }
    (carried, left)
}

impl Manager {
    /// TPM state is never written to an export. A machine with a TPM is exported only when the
    /// caller has agreed to leave the TPM behind.
    // Only the QEMU hosts export (Linux aarch64 and FreeBSD build without them).
    #[cfg(qemu_host)]
    fn export_tpm(&self, id: MachineId, what: &str, options: ExportOptions) -> Result<bool, String> {
        let tpm = self.get(id).map_err(|e| e.to_string())?.config.tpm;
        if tpm && !options.without_tpm {
            return Err(format!(
                "{what} cannot include this machine's TPM state, and nothing was written. To export without it, pass --without-tpm or tick \"Export without the TPM\" in the desktop: the copy arrives with the TPM off. {TPM_LOSS} This machine keeps its TPM and its state either way."
            ));
        }
        Ok(tpm)
    }

    /// Export a standalone VirtualBox disk from an explicitly selected VM
    /// without changing its managed storage, inventory or power state.
    #[cfg(qemu_host)]
    pub fn export_disk(&self, id: MachineId, destination: &Path, options: ExportOptions) -> Result<Exported, String> {
        self.export_tpm(id, "A disk export", options)?;
        self.without_encryption(id, "A disk export")?;
        self.stopped(id, "Shut down the machine before exporting its disk")?;
        let lease = self.lease(id)?;
        let machine = self.get(id).map_err(|e| e.to_string())?;
        let (carried, not_carried) = export_notes(&machine.config, machine.data_disks.len(), false);
        let export = lease.export_disk(destination).map_err(|err| err.to_string())?;
        Ok(Exported { path: export.image, format: export.format, carried, not_carried })
    }

    /// Cold-export the current disk view and the basic hardware as an appliance. A UEFI machine's
    /// variables file is not part of it: see [`uefi_variables_note`].
    #[cfg(qemu_host)]
    pub fn export_appliance(
        &self,
        id: MachineId,
        destination: &Path,
        mode: ApplianceExport,
        options: ExportOptions,
    ) -> Result<Exported, String> {
        let tpm_left_out = self.export_tpm(id, "An appliance export", options)?;
        self.without_encryption(id, "An appliance export")?;
        self.stopped(id, "Shut down the machine before exporting its appliance")?;
        let lease = self.lease(id)?;
        let machine = self.get(id).map_err(|e| e.to_string())?;
        if !machine.data_disks.is_empty() {
            return Err("Appliance export holds one disk. A machine with data disks cannot be exported.".into());
        }
        let (carried, not_carried) = export_notes(&machine.config, 0, true);
        let path =
            lease.export_appliance(&machine.config, destination, mode, tpm_left_out).map_err(|e| e.to_string())?;
        let format = if mode == ApplianceExport::Ova { "ova" } else { "ovf" };
        Ok(Exported { path, format, carried, not_carried })
    }

    /// Export a powered-off QEMU machine as a portable native `.boxcraft` archive carrying all
    /// disks, offline snapshot DAG, sanitized portable hardware settings, and optional UEFI variables.
    /// TPM secrets, credentials, and host-local settings are never exported.
    #[cfg(qemu_host)]
    pub fn export_archive(
        &self,
        id: MachineId,
        destination: &Path,
        options: ArchiveExportOptions,
    ) -> Result<Exported, String> {
        let tpm_left_out =
            self.export_tpm(id, "A portable archive export", ExportOptions { without_tpm: options.without_tpm })?;
        self.without_encryption(id, "A portable archive export")?;
        self.stopped(id, "Shut down the machine before exporting its portable archive")?;
        let lease = self.lease(id)?;
        let machine = self.get(id).map_err(|e| e.to_string())?;
        let (path, manifest) =
            lease.export_archive(&machine.config, destination, options).map_err(|e| e.to_string())?;

        let mut carried = vec![format!(
            "System disk ({} GiB){} with {} offline snapshot{} and sanitized portable hardware settings.",
            lease.disk.gib,
            if machine.data_disks.is_empty() {
                String::new()
            } else {
                format!(" and {} data disk(s)", machine.data_disks.len())
            },
            manifest.snapshots.len(),
            if manifest.snapshots.len() == 1 { "" } else { "s" }
        )];
        if options.include_uefi_vars {
            carried.push("UEFI variables (vars.fd and per-snapshot firmware variables).".into());
        }
        let mut not_carried = manifest.exclusions;
        if tpm_left_out && !not_carried.iter().any(|item| item.contains("TPM")) {
            not_carried.push(format!("TPM state. {TPM_LOSS}"));
        }
        Ok(Exported { path, format: "boxcraft", carried, not_carried })
    }

    #[cfg(not(qemu_host))]
    pub fn export_archive(&self, _: MachineId, _: &Path, _: ArchiveExportOptions) -> Result<Exported, String> {
        Err("Portable archive export requires a QEMU disk, on Linux x86-64, an Apple silicon Mac or Windows x64".into())
    }

    /// Import a verified `.boxcraft` portable archive into a new powered-off, disconnected machine
    /// with fresh machine and disk identities and its offline snapshot DAG intact.
    #[cfg(qemu_host)]
    pub fn import_archive(&mut self, path: &Path, name: Option<String>) -> Result<(MachineId, ArchiveSummary), String> {
        let summary = inspect_archive(path).map_err(|e| e.to_string())?;
        let target_name = name.clone().unwrap_or_else(|| summary.name.clone());
        if self.has_name(&target_name) {
            return Err(super::name_taken(target_name.trim(), &self.free_name(&target_name)));
        }
        if !summary.data_disk_gib.is_empty()
            && !cfg!(any(
                all(target_os = "linux", target_arch = "x86_64"),
                all(target_os = "macos", target_arch = "aarch64")
            ))
        {
            return Err("Importing archives with data disks requires Linux x86-64 or an Apple silicon Mac".into());
        }
        super::storage::import_profile(summary.architecture, summary.firmware)?;
        let probe = Definition {
            name: target_name,
            guest: summary.guest.clone(),
            architecture: summary.architecture,
            firmware: summary.firmware,
            secure_boot: summary.secure_boot,
            cpus: summary.cpus,
            memory_mib: summary.memory_mib,
            disk_gib: summary.disk_gib,
            ..Definition::default()
        };
        super::storage::qemu_import(&probe)?;
        let (next, id, imported_summary) =
            boxcraft_io::storage::import_archive(&self.path, &self.library, path, name).map_err(|e| e.to_string())?;
        self.library = next;
        Ok((id, imported_summary))
    }

    #[cfg(not(qemu_host))]
    pub fn import_archive(&mut self, _: &Path, _: Option<String>) -> Result<(MachineId, ArchiveSummary), String> {
        Err("Portable archive import requires QEMU on Linux x86-64, an Apple silicon Mac or Windows x64".into())
    }

    #[cfg(not(qemu_host))]
    pub fn export_appliance(
        &self,
        _: MachineId,
        _: &Path,
        _: ApplianceExport,
        _: ExportOptions,
    ) -> Result<Exported, String> {
        Err("Appliance export requires a QEMU disk, on Linux x86-64, an Apple silicon Mac or Windows x64".into())
    }

    #[cfg(not(qemu_host))]
    pub fn export_disk(&self, _: MachineId, _: &Path, _: ExportOptions) -> Result<Exported, String> {
        Err("Disk export requires a QEMU disk, on Linux x86-64, an Apple silicon Mac or Windows x64".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows_on_arm() -> Definition {
        Definition {
            name: "Lab".into(),
            guest: "Windows 11".into(),
            architecture: Architecture::Aarch64,
            firmware: Firmware::Uefi,
            tpm: true,
            ..Default::default()
        }
    }

    // The refusal is the engine's on every host that exports at all.
    #[cfg(qemu_host)]
    #[test]
    fn a_machine_with_a_tpm_is_exported_only_when_asked_to_leave_the_tpm_behind() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id = manager.create(windows_on_arm()).unwrap();
        let out = dir.path().join("out.ova");
        for refusal in [
            manager.export_appliance(id, &out, ApplianceExport::Ova, ExportOptions::default()).unwrap_err(),
            manager.export_disk(id, &dir.path().join("out.vmdk"), ExportOptions::default()).unwrap_err(),
            manager.export_archive(id, &dir.path().join("out.boxcraft"), ArchiveExportOptions::default()).unwrap_err(),
        ] {
            assert!(refusal.contains("--without-tpm") && refusal.contains("BitLocker"), "{refusal}");
        }
        // With the opt-in the TPM no longer refuses. This machine has no disk, which is the next reason.
        let agreed = ExportOptions { without_tpm: true };
        let next = manager.export_appliance(id, &out, ApplianceExport::Ova, agreed).unwrap_err();
        assert!(!next.contains("TPM"), "{next}");
        assert!(!out.exists());
        let next_archive = manager
            .export_archive(
                id,
                &dir.path().join("out.boxcraft"),
                ArchiveExportOptions { without_tpm: true, include_uefi_vars: false },
            )
            .unwrap_err();
        assert!(!next_archive.contains("TPM"), "{next_archive}");
        assert!(!dir.path().join("out.boxcraft").exists());
    }

    #[test]
    fn the_notes_name_the_fallback_loader_and_what_a_guest_loses_without_its_tpm() {
        let config = windows_on_arm();
        let (carried, left) = export_notes(&config, 0, true);
        let all = left.join("\n");
        assert!(carried.iter().any(|line| line.contains("Arm64") && line.contains("UEFI")), "{carried:?}");
        assert!(all.contains(r"\EFI\BOOT\BOOTAA64.EFI") && all.contains("has not looked"), "{all}");
        assert!(all.contains("TPM off") && all.contains("BitLocker") && all.contains("Windows Hello"), "{all}");
        // A BIOS machine without a TPM is told about neither, and an x86-64 UEFI one about its own loader.
        let bios = Definition { firmware: Firmware::Bios, architecture: Architecture::X86_64, tpm: false, ..config };
        let plain = export_notes(&bios, 0, true).1.join("\n");
        assert!(!plain.contains("TPM") && !plain.contains("UEFI"), "{plain}");
        let pc = Definition { firmware: Firmware::Uefi, ..bios };
        assert!(export_notes(&pc, 0, false).1.join("\n").contains(r"\EFI\BOOT\BOOTX64.EFI"));
        assert!(!export_notes(&pc, 0, false).1.join("\n").contains("data disk"));
        assert!(export_notes(&pc, 1, false).1.join("\n").contains("1 attached data disk"));
        assert!(export_notes(&pc, 2, false).1.join("\n").contains("2 attached data disks"));

        let (arch_carried, arch_left) = archive_export_notes(&windows_on_arm(), 2, false);
        assert!(arch_carried.iter().any(|l| l.contains("2 attached data disks") && l.contains("snapshot tree")));
        assert!(arch_left.iter().any(|l| l.contains(r"\EFI\BOOT\BOOTAA64.EFI")));
        assert!(arch_left.iter().any(|l| l.contains("TPM")));

        let (uefi_carried, uefi_left) = archive_export_notes(&pc, 1, true);
        assert!(uefi_carried.iter().any(|l| l.contains("1 attached data disk")));
        assert!(uefi_carried.iter().any(|l| l.contains("vars.fd")));
        assert!(!uefi_left.iter().any(|l| l.contains("fallback loader")));
    }
}
