//! Export a powered-off machine as an appliance or a standalone disk. The file name's extension
//! chooses the format, the engine does the work in a background job, and its refusals are shown as given.
use super::*;
use crate::drives::{Request, Response};
use boxcraft_engine::{
    ApplianceExport, ArchiveExportOptions, DiskEngine, ExportOptions, Firmware, archive_export_notes, export_notes,
};
use craft_ui::choice::Checkbox;
use craft_ui::display::Elide;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    Archive,
    Ova,
    LooseOvf,
    /// A standalone disk. The engine picks VDI, VHD or VMDK from the same extension.
    Disk,
}

#[derive(Debug, PartialEq)]
pub(super) struct Target {
    path: PathBuf,
    kind: Kind,
    /// What the person agreed to leave behind, from the page's tick.
    options: ExportOptions,
    /// Include UEFI variables (`vars.fd` and per-snapshot variables) when exporting a `.boxcraft` archive.
    include_uefi_vars: bool,
}

impl Target {
    /// Read the format from the chosen name. An export never replaces a file, so an existing one is
    /// turned down here, before the engine is asked.
    fn choose(path: PathBuf) -> Result<Self, String> {
        let extension = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
        let kind = match extension.as_deref() {
            Some("boxcraft") => Kind::Archive,
            Some("ova") => Kind::Ova,
            Some("ovf") => Kind::LooseOvf,
            Some("vdi" | "vhd" | "vmdk") => Kind::Disk,
            _ => {
                return Err(
                    "End the file name in .boxcraft, .ova, .ovf, .vdi, .vhd or .vmdk to choose the format.".into()
                );
            }
        };
        // The engine writes a loose appliance as a new folder holding the descriptor and its disk.
        let path = if kind == Kind::LooseOvf { path.with_extension("") } else { path };
        if std::fs::symlink_metadata(&path).is_ok() {
            return Err(format!(
                "{} already exists. An export never replaces anything. Choose a new name.",
                path.display()
            ));
        }
        Ok(Self { path, kind, options: ExportOptions::default(), include_uefi_vars: false })
    }

    fn describe(&self) -> &'static str {
        match self.kind {
            Kind::Archive => {
                "One portable BoxCraft archive holding all disks, offline snapshots, portable settings and optional UEFI variables."
            }
            Kind::Ova => "One appliance file holding the disk and the basic hardware.",
            Kind::LooseOvf => "A new folder with this name, holding appliance.ovf and its disk, disk.vmdk.",
            Kind::Disk => "A standalone disk file with no machine settings.",
        }
    }

    /// Run the export and say what was written, or return the engine's refusal.
    pub(super) fn run(self, manager: &Manager, id: MachineId) -> Result<String, String> {
        self.write(manager, id).map_err(|reason| format!("The export did not finish. {reason}"))
    }

    fn write(self, manager: &Manager, id: MachineId) -> Result<String, String> {
        if self.kind == Kind::Archive {
            let export = manager.export_archive(
                id,
                &self.path,
                ArchiveExportOptions {
                    without_tpm: self.options.without_tpm,
                    include_uefi_vars: self.include_uefi_vars,
                },
            )?;
            return Ok(format!("Portable archive exported to {}. {}", export.path.display(), export.carried.join(" ")));
        }
        let export = match self.kind {
            Kind::Archive => unreachable!(),
            Kind::Ova => manager.export_appliance(id, &self.path, ApplianceExport::Ova, self.options)?,
            Kind::LooseOvf => manager.export_appliance(id, &self.path, ApplianceExport::LooseOvf, self.options)?,
            Kind::Disk => manager.export_disk(id, &self.path, self.options)?,
        };
        // The page listed what is left out in full. The status line repeats it in short.
        let machine = manager.get(id).map_err(|error| error.to_string())?;
        let config = &machine.config;
        let mut left = vec![
            if self.kind == Kind::Disk { "machine settings, snapshots" } else { "snapshots, network settings" }
                .to_owned(),
        ];
        if self.kind == Kind::Disk && !machine.data_disks.is_empty() {
            left.push(if machine.data_disks.len() == 1 {
                "1 attached data disk".into()
            } else {
                format!("{} attached data disks", machine.data_disks.len())
            });
        }
        if config.firmware == Firmware::Uefi {
            left.push("the UEFI variables (a copy starts through the fallback loader on the disk only)".into());
        }
        if config.tpm {
            left.push("the TPM and its state".into());
        }
        Ok(format!(
            "{} exported as {} to {}. Not in it: {}.",
            if self.kind == Kind::Disk { "Disk" } else { "Appliance" },
            export.format.to_uppercase(),
            export.path.display(),
            left.join(", ")
        ))
    }
}

/// A file name the save dialog can suggest for this machine.
fn suggested(name: &str) -> String {
    let stem: String = name.chars().map(|c| if c.is_alphanumeric() || " ._-".contains(c) { c } else { '-' }).collect();
    let stem = stem.trim_matches([' ', '.']);
    format!("{}.ova", if stem.is_empty() { "Machine" } else { stem })
}

pub(super) fn dialog(name: &str) -> FileDialog {
    FileDialog::save()
        .title(format!("Export {name}"))
        .file_name(suggested(name))
        .filter("BoxCraft portable archive (.boxcraft)", &["boxcraft"])
        .filter("Appliance in one file (.ova)", &["ova"])
        .filter("Appliance descriptor and disk (.ovf)", &["ovf"])
        .filter("VDI disk (.vdi)", &["vdi"])
        .filter("VHD disk (.vhd)", &["vhd"])
        .filter("VMDK disk (.vmdk)", &["vmdk"])
}

#[derive(Default)]
pub(super) struct Form {
    target: Option<Target>,
    error: String,
    /// The tick that lets a machine with a TPM be exported without the TPM's state.
    without_tpm: bool,
    /// Include UEFI variables when exporting a UEFI machine as a `.boxcraft` portable archive.
    include_uefi_vars: bool,
}

impl Form {
    /// The save dialog answered.
    pub(super) fn chosen(&mut self, path: PathBuf) {
        match Target::choose(path) {
            Ok(target) => {
                self.target = Some(target);
                self.error.clear();
            }
            Err(error) => {
                self.target = None;
                self.error = error;
            }
        }
    }

    /// `engine` is the one this machine's disk belongs to. Only QEMU's disks can be exported, so
    /// another engine's disk is told so here instead of after a destination is chosen.
    pub(super) fn show(&mut self, ui: &mut Ui, machine: &Machine, engine: Option<DiskEngine>) -> Response {
        heading(ui, &format!("Export   ·   {}", machine.config.name));
        caption(
            ui,
            "Write a copy of this powered-off machine for another program or computer. The machine and its disk stay as they are.",
        );
        ui.add_space(space(ui).pad.regular);
        section(ui, "Formats");
        for (extension, about) in [
            (
                ".boxcraft",
                "A portable BoxCraft archive: all disks, offline snapshot tree, portable settings and optional UEFI variables.",
            ),
            (".ova", "An appliance in one file: the disk, the architecture, the firmware and the basic hardware."),
            (".ovf", "The same appliance as a new folder holding the descriptor and its disk file."),
            (".vdi  .vhd  .vmdk", "The system disk alone, for a machine you set up yourself in the other program."),
        ] {
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(118.);
                    Text::new(extension).show(ui);
                });
                caption(ui, about);
            });
        }
        caption(
            ui,
            "Encrypted disks are refused. Machines with attached data disks can be exported as a .boxcraft archive (OVA/OVF holds one disk only; bare disk files write the system disk only).",
        );
        ui.add_space(space(ui).pad.regular);
        // The engine's own account of this machine, for the format chosen so far.
        let is_archive = self.target.as_ref().is_some_and(|target| target.kind == Kind::Archive);
        let appliance = self.target.as_ref().is_none_or(|target| target.kind != Kind::Disk);
        let (carried, left) = if is_archive {
            archive_export_notes(&machine.config, machine.data_disks.len(), self.include_uefi_vars)
        } else {
            export_notes(&machine.config, machine.data_disks.len(), appliance)
        };
        section(
            ui,
            if is_archive {
                "In a portable archive of this machine"
            } else if appliance {
                "In an appliance of this machine"
            } else {
                "In a disk file of this machine"
            },
        );
        for line in carried {
            Text::new(line).show(ui);
        }
        ui.add_space(gaps(ui).stack);
        section(ui, "Not exported");
        for line in left {
            Text::new(line).show(ui);
        }
        ui.add_space(space(ui).pad.regular);
        section(ui, "Destination");
        let mut result = Response::None;
        let foreign = engine.filter(|engine| *engine != DiskEngine::Qemu);
        if let Some(engine) = foreign {
            Text::new(format!(
                "This machine's disk belongs to {}, which BoxCraft does not convert. Only a QEMU disk can be exported.",
                engine.label()
            ))
            .show(ui);
            return if Button::new("Back").show(ui).clicked() { Response::Back } else { result };
        }
        match &self.target {
            Some(target) => {
                // A path has no spaces to wrap at. Cut on one line, it keeps its file name and shows whole when pointed at.
                Text::new(target.path.display().to_string()).elide(Elide::Path).show(ui);
                caption(ui, target.describe());
            }
            None => caption(ui, "No file chosen yet. The file name's ending chooses the format."),
        }
        if !self.error.is_empty() {
            problem(ui, &self.error);
        }
        if is_archive && machine.config.firmware == Firmware::Uefi {
            ui.add_space(crate::gaps(ui).inline);
            Checkbox::new(Bind::bound(&mut self.include_uefi_vars))
                .label("Include UEFI variables (boot entries and keys)")
                .show(ui);
            caption(
                ui,
                "Off by default. Includes vars.fd and per-snapshot firmware variables so custom boot entries travel with the archive.",
            );
        }
        let tpm = machine.config.tpm;
        if tpm {
            ui.add_space(gaps(ui).stack);
            Checkbox::new(Bind::bound(&mut self.without_tpm)).label("Export without the TPM and its state").show(ui);
            caption(
                ui,
                "TPM state is never exported, so this machine is exported only with this ticked. The copy arrives with the TPM off and its guest loses what is listed above. This machine keeps its TPM.",
            );
        }
        ui.add_space(gaps(ui).stack);
        ui.horizontal_wrapped(|ui| {
            let choose = if self.target.is_some() { Variant::SECONDARY } else { Variant::PRIMARY };
            if action(ui, "Choose file…", "save", choose) {
                result = Response::ChooseExport;
            }
            if Button::new("Export")
                .icon(IconId::new("drive"))
                .variant(Variant::PRIMARY)
                .enabled(self.target.is_some() && (!tpm || self.without_tpm))
                .show(ui)
                .clicked()
                && let Some(mut target) = self.target.take()
            {
                target.options = ExportOptions { without_tpm: tpm && self.without_tpm };
                target.include_uefi_vars =
                    is_archive && machine.config.firmware == Firmware::Uefi && self.include_uefi_vars;
                result = Response::Run(Request::Export(target));
            }
            if super::cancel(ui) {
                result = Response::Back;
            }
        });
        result
    }
}

/// For the offscreen walk and tests: where the chosen file would be written.
#[cfg(test)]
impl Form {
    pub(super) fn destination(&self) -> Option<&std::path::Path> {
        self.target.as_ref().map(|target| target.path.as_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_name_chooses_the_format_and_an_existing_file_is_never_a_destination() {
        let dir = tempfile::tempdir().unwrap();
        for (name, kind) in [
            ("Lab.boxcraft", Kind::Archive),
            ("Lab.BOXCRAFT", Kind::Archive),
            ("Lab.ova", Kind::Ova),
            ("Lab.OVF", Kind::LooseOvf),
            ("Lab.vdi", Kind::Disk),
            ("Lab.vhd", Kind::Disk),
            ("Lab.Vmdk", Kind::Disk),
        ] {
            let target = Target::choose(dir.path().join(name)).unwrap();
            assert_eq!(target.kind, kind, "{name}");
            assert!(!target.describe().is_empty());
            // A loose appliance is a folder named without the ending. Every other format keeps the name.
            let written = if kind == Kind::LooseOvf { "Lab" } else { name };
            assert_eq!(target.path, dir.path().join(written));
        }
        std::fs::create_dir(dir.path().join("Folder")).unwrap();
        assert!(Target::choose(dir.path().join("Folder.ovf")).unwrap_err().contains("already exists"));
        for name in ["Lab", "Lab.qcow2", "Lab.ova.txt"] {
            assert!(Target::choose(dir.path().join(name)).unwrap_err().contains(".ova"), "{name}");
        }
        let taken = dir.path().join("Taken.ova");
        std::fs::write(&taken, b"kept").unwrap();
        let mut form = Form::default();
        form.chosen(dir.path().join("New.vdi"));
        assert!(form.destination().is_some() && form.error.is_empty());
        // A refused choice also drops the earlier one, so Export cannot write somewhere no longer shown.
        form.chosen(taken.clone());
        assert!(form.destination().is_none() && form.error.contains("already exists"), "{}", form.error);
        assert_eq!(std::fs::read(&taken).unwrap(), b"kept");
    }

    #[test]
    fn the_suggested_file_name_has_no_path_separators() {
        for name in ["Lab", "a/b\\c:d", "..", ""] {
            let file = suggested(name);
            assert!(file.ends_with(".ova") && file.len() > 4, "{file}");
            assert_eq!(std::path::Path::new(&file).file_name().and_then(|f| f.to_str()), Some(file.as_str()), "{name}");
        }
    }

    #[test]
    fn portable_archive_export_form_offers_uefi_vars_opt_in_and_emits_archive_target() {
        use craft_ui::testing::Fixture;
        use std::{cell::RefCell, rc::Rc};

        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("Lab.boxcraft");
        let machine = Machine {
            id: MachineId::new_v4(),
            config: Definition { name: "Lab".into(), firmware: Firmware::Uefi, tpm: true, ..Default::default() },
            disk: None,
            data_disks: Vec::new(),
            forwards: Vec::new(),
            shares: Vec::new(),
            created: None,
        };
        let mut form = Form::default();
        form.chosen(archive_path.clone());
        let state = Rc::new(RefCell::new(form));
        let last = Rc::new(RefCell::new(Response::None));
        let (s_ref, l_ref) = (Rc::clone(&state), Rc::clone(&last));
        let mut fixture = Fixture::new(move |ui| {
            let r = s_ref.borrow_mut().show(ui, &machine, Some(DiskEngine::Qemu));
            if !matches!(r, Response::None) {
                *l_ref.borrow_mut() = r;
            }
        });
        fixture.room(egui::vec2(960., 760.)).settle();
        let uefi_cb = fixture.by_label("Include UEFI variables (boot entries and keys)").expect("UEFI vars checkbox");
        fixture.click(&uefi_cb);
        fixture.settle();
        assert!(state.borrow().include_uefi_vars);
        let tpm_cb = fixture.by_label("Export without the TPM and its state").expect("TPM checkbox");
        fixture.click(&tpm_cb);
        fixture.settle();
        let export_btn = fixture.by_label("Export").expect("Export button");
        fixture.click(&export_btn);
        fixture.settle();
        assert!(matches!(
            &*last.borrow(),
            Response::Run(Request::Export(target))
                if target.kind == Kind::Archive
                    && target.path == archive_path
                    && target.include_uefi_vars
                    && target.options.without_tpm
        ));

        // Exercise Target::write for Kind::Archive on both error and success paths.
        let lib = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(lib)).unwrap();
        let no_disk_id = manager
            .create(Definition { name: "NoDisk".into(), cpus: 1, memory_mib: 512, disk_gib: 1, ..Default::default() })
            .unwrap();
        let err = Target::choose(dir.path().join("nodisk.boxcraft")).unwrap().run(&manager, no_disk_id).unwrap_err();
        assert!(err.contains("The export did not finish"), "{err}");

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if std::process::Command::new("qemu-img").arg("--version").output().is_ok() {
            let id = manager
                .create(Definition {
                    name: "Ready".into(),
                    cpus: 1,
                    memory_mib: 512,
                    disk_gib: 1,
                    firmware: Firmware::Bios,
                    ..Default::default()
                })
                .unwrap();
            manager.allocate_disk_on(id, boxcraft_engine::EngineChoice::Qemu).unwrap();
            let out = dir.path().join("ready.boxcraft");
            let msg = Target::choose(out.clone()).unwrap().run(&manager, id).unwrap();
            assert!(msg.contains("Portable archive exported to") && out.is_file(), "{msg}");
        }
    }

    #[test]
    fn disk_export_form_and_result_name_omitted_data_disks() {
        use boxcraft_engine::DataDisk;
        use craft_ui::testing::Fixture;
        use std::{cell::RefCell, rc::Rc};

        let dir = tempfile::tempdir().unwrap();
        let vdi_path = dir.path().join("Lab.vdi");
        let machine = Machine {
            id: MachineId::new_v4(),
            config: Definition { name: "Lab".into(), firmware: Firmware::Bios, ..Default::default() },
            disk: None,
            data_disks: vec![DataDisk { id: MachineId::new_v4(), gib: 2 }],
            forwards: Vec::new(),
            shares: Vec::new(),
            created: None,
        };
        let mut form = Form::default();
        form.chosen(vdi_path);
        let state = Rc::new(RefCell::new(form));
        let s_ref = Rc::clone(&state);
        let mut fixture = Fixture::new(move |ui| {
            let _ = s_ref.borrow_mut().show(ui, &machine, Some(DiskEngine::Qemu));
        });
        fixture.room(egui::vec2(960., 760.)).settle();
        let tree = fixture.tree();
        let texts: Vec<&str> = tree.keys().into_iter().filter_map(|k| tree.name_of(k)).collect();
        assert!(texts.iter().any(|t| t.contains("1 attached data disk")), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("A machine with data disks or an encrypted disk is refused")));

        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if std::process::Command::new("qemu-img").arg("--version").output().is_ok() {
            let lib = dir.path().join("lab.json");
            let mut manager = Manager::open(Some(lib)).unwrap();
            let id = manager
                .create(Definition {
                    name: "DataLab".into(),
                    cpus: 1,
                    memory_mib: 512,
                    disk_gib: 1,
                    firmware: Firmware::Bios,
                    ..Default::default()
                })
                .unwrap();
            manager.allocate_disk_on(id, boxcraft_engine::EngineChoice::Qemu).unwrap();
            manager.add_data_disk(id, 2).unwrap();
            let out = dir.path().join("datalab.vdi");
            let msg = Target::choose(out.clone()).unwrap().run(&manager, id).unwrap();
            assert!(msg.contains("1 attached data disk") && out.is_file(), "{msg}");
        }
    }
}
