//! Settings a start from disk refuses on this host, refused already when they are saved.
use super::{Definition, MachineId, Manager};

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub(crate) fn no_native_ac97(config: &Definition) -> Result<(), String> {
    if config.wants_ac97() {
        return Err("AC97 is only offered for x86 or x86-64 QEMU disk guests. Choose Default in Settings → Sound → Sound model, or turn Sound off.".into());
    }
    Ok(())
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
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        let config = manager.get(id).unwrap().config.clone();
        let disk = Disk { id, gib: 1, architecture: config.architecture, firmware: config.firmware };
        manager.library.machines.iter_mut().find(|m| m.id == id).unwrap().disk = Some(disk);
        let Ok(folder) = boxcraft_io::storage::directory(&path, id) else { return };
        for part in [folder.parent().unwrap(), &folder] {
            fs::create_dir(part).unwrap();
            #[cfg(unix)]
            fs::set_permissions(part, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        }
        fs::write(folder.join("spec.json"), b"{}").unwrap();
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
    }
}
