//! Settings a start from disk refuses on this host, refused already when they are saved.
use super::{Definition, MachineId, Manager};

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) fn no_native_ac97(config: &Definition) -> Result<(), String> {
    if config.wants_ac97() {
        return Err("AC97 is only offered for x86 or x86-64 QEMU disk guests. Choose Default in Settings → Sound → Sound model, or turn Sound off.".into());
    }
    Ok(())
}

pub(crate) fn tpm_non_qemu_error(engine: crate::DiskEngine) -> String {
    match engine {
        crate::DiskEngine::Apple => {
            "Apple's Virtualization framework does not provide a TPM. Turn the TPM off, or use a QEMU disk on an Arm64 machine."
                .into()
        }
        _ => "BoxCraft provides a TPM for QEMU disks on Linux x86-64 and Arm64 on Apple silicon only. Turn the TPM off to use this disk."
            .into(),
    }
}

fn tpm_refusal(
    saved: Option<&Definition>,
    next: &Definition,
    engine: Option<crate::DiskEngine>,
) -> Option<(&'static str, String)> {
    if next.tpm
        && !saved.is_some_and(|config| config.tpm)
        && let Some(engine) = engine
        && engine != crate::DiskEngine::Qemu
    {
        return Some(("tpm", tpm_non_qemu_error(engine)));
    }
    None
}

fn watchdog_refusal(
    saved: Option<&Definition>,
    next: &Definition,
    resolved_arch: crate::Architecture,
    engine: Option<crate::DiskEngine>,
) -> Option<(&'static str, String)> {
    if !next.watchdog {
        return None;
    }
    let had_watchdog = saved.is_some_and(|config| config.watchdog);
    if !had_watchdog && engine.is_some_and(|engine| engine != crate::DiskEngine::Qemu) {
        return Some(("watchdog", super::storage::WATCHDOG_QEMU.into()));
    }
    let was_arm_watchdog =
        had_watchdog && saved.is_some_and(|config| config.architecture.resolved() == crate::Architecture::Aarch64);
    if resolved_arch == crate::Architecture::Aarch64 && !was_arm_watchdog {
        return Some(("watchdog", boxcraft_model::Invalid::WatchdogArchitecture.to_string()));
    }
    None
}

impl Manager {
    /// The first setting of `next` that a start from this machine's disk refuses here and that `saved` did not
    /// already have: the member of the definition it is about and the reason `start` gives. A definition saved on
    /// another host or by an older version keeps its other settings editable and is refused at start instead.
    /// Only a QEMU disk is checked: the one the machine has, or without one the one it would get here.
    pub(crate) fn unstartable(
        &self,
        id: Option<MachineId>,
        saved: Option<&Definition>,
        next: &Definition,
    ) -> Option<(&'static str, String)> {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if !saved.is_some_and(Definition::wants_ac97)
            && let Err(why) = no_native_ac97(next)
            && !self.qemu_runs(id, next)
        {
            return Some(("sound_model", why));
        }
        let engine = id.and_then(|id| self.disk_engine(id));
        if let Some(refused) = watchdog_refusal(saved, next, next.architecture.resolved(), engine) {
            return Some(refused);
        }
        if let Some(refused) = tpm_refusal(saved, next, engine) {
            return Some(refused);
        }
        if next.network == crate::Network::Named {
            let was_named = saved.is_some_and(|config| config.network == crate::Network::Named);
            if !was_named && engine.is_some_and(|e| e != crate::DiskEngine::Qemu) {
                return Some((
                    "network",
                    "Named virtual networks are offered for QEMU disk guests only. Choose Disconnected, NAT or another supported mode."
                        .into(),
                ));
            }
            let was_named_internal = was_named
                && saved.is_some_and(|config| {
                    self.network(&config.virtual_network).is_some_and(|n| n.mode == crate::VirtualNetworkMode::Internal)
                });
            if !cfg!(target_os = "linux")
                && !was_named_internal
                && self.network(&next.virtual_network).is_some_and(|n| n.mode == crate::VirtualNetworkMode::Internal)
                && self.qemu_runs(id, next)
            {
                return Some((
                    "network",
                    "An Internal virtual network for a QEMU disk guest needs a Linux x86-64 host so far. Choose another network to start it here."
                        .into(),
                ));
            }
        }
        let before = saved.map(unsupported).unwrap_or_default();
        let added = unsupported(next).into_iter().find(|refusal| !before.contains(refusal))?;
        self.qemu_runs(id, next).then_some(added)
    }

    /// Whether QEMU runs this machine's disk on this host: the disk it has, or without one the disk it would get.
    pub fn runs_on_qemu(&self, id: MachineId) -> bool {
        self.get(id).is_ok_and(|machine| self.qemu_runs(Some(id), &machine.config))
    }

    fn qemu_runs(&self, id: Option<MachineId>, config: &Definition) -> bool {
        match id.filter(|&id| self.get(id).is_ok_and(|machine| machine.disk.is_some())) {
            Some(id) => self.disk_engine(id) == Some(crate::DiskEngine::Qemu),
            None => matches!(crate::storage::new_disk(config, crate::EngineChoice::Automatic), Ok((_, true))),
        }
    }
}

/// What a QEMU disk guest of this definition cannot have on this host, from the check every start makes.
fn unsupported(config: &Definition) -> Vec<(&'static str, String)> {
    #[cfg(qemu_host)]
    return boxcraft_host::managed::unsupported(config);
    #[cfg(not(qemu_host))]
    {
        let _ = config;
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use crate::{Definition, Disk, Manager};
    use std::fs;

    #[test]
    fn qemu_disk_features_are_offered_only_for_a_disk_qemu_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), memory_mib: 512, ..Default::default() }).unwrap();
        let config = manager.get(id).unwrap().config.clone();
        let disk = Disk { id, gib: 1, architecture: config.architecture, firmware: config.firmware };
        manager.library.machines.iter_mut().find(|m| m.id == id).unwrap().disk = Some(disk.clone());
        let Ok(folder) = boxcraft_io::storage::directory(&path, id) else { return };
        for part in [folder.parent().unwrap(), &folder] {
            fs::create_dir(part).unwrap();
            #[cfg(unix)]
            fs::set_permissions(part, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        }
        // Use a regular QEMU identity. Disk features now distinguish it from a linked raw disk.
        fs::write(
            folder.join("spec.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "machine": id,
                "disk": disk,
                "code": null,
            }))
            .unwrap(),
        )
        .unwrap();
        // Linux x86-64 and an Apple silicon Mac give a QEMU disk guest a serial port, data disks, a kept disc and a
        // remote display.
        let host = cfg!(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ));
        let qemu = manager.disk_engine(id) == Some(crate::DiskEngine::Qemu);
        assert_eq!(manager.serial_port(id).is_ok(), host && qemu);
        assert_eq!(manager.data_disks(id).is_ok(), host && qemu);
        assert_eq!(manager.kept_disc(id).is_ok(), host && qemu);
        assert_eq!(manager.remote_display_offered(id).is_ok(), host && qemu);
        // The Arm board has no floppy controller.
        let arm = config.architecture.resolved() == crate::Architecture::Aarch64;
        assert_eq!(manager.floppy_drive(id).is_ok(), host && qemu && !arm);
        // The host's own engine keeps the disk it made, and gives it none of them.
        let native = if cfg!(target_os = "macos") {
            "apple-disk.json"
        } else if cfg!(target_os = "windows") {
            "hyperv-disk.json"
        } else {
            return;
        };
        fs::write(folder.join(native), b"{}").unwrap();
        assert!(manager.disk_engine(id).is_some_and(|engine| engine != crate::DiskEngine::Qemu));
        let refused = [
            manager.serial_port(id),
            manager.data_disks(id),
            manager.kept_disc(id),
            manager.floppy_drive(id),
            manager.remote_display_offered(id),
        ];
        for why in refused.into_iter().map(Result::unwrap_err) {
            assert!(why.contains("runs this machine's disk"), "{why}");
        }
        // A machine saved with data disks is not leased, so never started, where they would be left out.
        manager.library.machines.iter_mut().find(|m| m.id == id).unwrap().data_disks =
            vec![crate::DataDisk { id: crate::MachineId::new_v4(), gib: 1 }];
        let refused = manager.lease(id).unwrap_err();
        assert!(refused.contains("data disks") && refused.contains("runs this machine's disk"), "{refused}");
        // Turning TPM on for a non-QEMU disk (Apple Virtualization or Hyper-V) is refused on edit.
        let tpm_refused = manager.unstartable(Some(id), Some(&config), &Definition { tpm: true, ..config.clone() });
        assert!(matches!(tpm_refused, Some(("tpm", ref msg)) if msg.contains("TPM")), "{tpm_refused:?}");
        // Existing TPM machines keep other edits working.
        let with_tpm = Definition { tpm: true, ..config.clone() };
        assert!(
            manager
                .unstartable(Some(id), Some(&with_tpm), &Definition { name: "Renamed".into(), ..with_tpm.clone() })
                .is_none()
        );
    }

    #[test]
    fn non_qemu_tpm_errors_name_apple_virtualization_accurately() {
        let base = Definition { name: "Arm".into(), ..Default::default() };
        let with_tpm = Definition { tpm: true, ..base.clone() };
        let renamed = Definition { name: "Renamed".into(), ..with_tpm.clone() };

        let apple = super::tpm_refusal(Some(&base), &with_tpm, Some(crate::DiskEngine::Apple)).unwrap();
        assert_eq!(apple.0, "tpm");
        assert!(apple.1.contains("Apple's Virtualization framework") && apple.1.contains("QEMU disk"), "{}", apple.1);

        let hyperv = super::tpm_refusal(Some(&base), &with_tpm, Some(crate::DiskEngine::HyperV)).unwrap();
        assert_eq!(hyperv.0, "tpm");
        assert!(hyperv.1.contains("QEMU disks") && !hyperv.1.contains("Linux x86-64 hosts only"), "{}", hyperv.1);

        assert!(super::tpm_refusal(Some(&with_tpm), &renamed, Some(crate::DiskEngine::Apple)).is_none());
        assert!(super::tpm_refusal(Some(&base), &with_tpm, Some(crate::DiskEngine::Qemu)).is_none());
        assert!(super::tpm_refusal(Some(&base), &with_tpm, None).is_none());
        assert!(super::tpm_refusal(Some(&base), &base, Some(crate::DiskEngine::Apple)).is_none());
    }

    #[test]
    fn watchdog_is_refused_for_diskless_arm64_and_non_qemu_disks_while_preserving_existing_edits() {
        use crate::{Architecture, DiskEngine};
        let base = Definition { name: "Arm".into(), ..Default::default() };
        let with_wd = Definition { watchdog: true, ..base.clone() };
        let explicit_arm = Definition { architecture: Architecture::Aarch64, watchdog: true, ..base.clone() };

        // Diskless create or edit resolving to Arm64 refuses enabling the watchdog.
        let on_create = super::watchdog_refusal(None, &with_wd, Architecture::Aarch64, None).unwrap();
        assert_eq!(on_create.0, "watchdog");
        assert!(on_create.1.contains("Arm64"), "{}", on_create.1);
        assert!(super::watchdog_refusal(Some(&base), &with_wd, Architecture::Aarch64, None).is_some());

        // Control: x86-64 diskless machine accepts watchdog; turning watchdog off always succeeds.
        assert!(super::watchdog_refusal(None, &with_wd, Architecture::X86_64, None).is_none());
        assert!(super::watchdog_refusal(Some(&explicit_arm), &base, Architecture::Aarch64, None).is_none());

        // Existing Arm64 watchdog definition stays editable for unrelated fields.
        let renamed = Definition { name: "Renamed".into(), ..explicit_arm.clone() };
        assert!(super::watchdog_refusal(Some(&explicit_arm), &renamed, Architecture::Aarch64, None).is_none());

        // Non-QEMU disk refuses enabling watchdog.
        let apple =
            super::watchdog_refusal(Some(&base), &with_wd, Architecture::X86_64, Some(DiskEngine::Apple)).unwrap();
        assert_eq!(apple.0, "watchdog");
        assert!(apple.1.contains("x86 QEMU"), "{}", apple.1);
    }
}
