//! Preview an appliance without touching its disks; only an explicit import starts a background copy.
use super::*;
use boxcraft_engine::{Appliance, Architecture, Firmware, import_check, import_notes, name_taken};
use craft_ui::choice::Checkbox;
use craft_ui::display::Elide;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};

pub(super) struct Preview {
    path: PathBuf,
    appliance: Appliance,
    form: ImportForm,
    /// Whether this host can import the chosen architecture and firmware, asked once per choice.
    host: Option<((Architecture, Firmware), Result<(), String>)>,
    result: Option<Receiver<Result<MachineId, String>>>,
    error: String,
}

#[derive(Default)]
struct ImportForm {
    name: String,
    architecture: Option<Architecture>,
    firmware: Option<Firmware>,
    trusted: bool,
}

struct ImportRequest {
    name: String,
    architecture: Architecture,
    firmware: Firmware,
}

impl ImportForm {
    fn request(&self, enabled: bool) -> Option<ImportRequest> {
        let (architecture, firmware) = (self.architecture?, self.firmware?);
        let name = self.name.trim();
        if enabled
            && self.trusted
            && !name.is_empty()
            && name.chars().count() <= 80
            && !name.chars().any(char::is_control)
            && matches!(
                (architecture, firmware),
                (Architecture::X86, Firmware::Bios)
                    | (Architecture::X86_64, Firmware::Bios | Firmware::Uefi)
                    | (Architecture::Aarch64, Firmware::Uefi)
            )
        {
            Some(ImportRequest { name: name.to_owned(), architecture, firmware })
        } else {
            None
        }
    }
}

impl Preview {
    pub(super) fn new(path: PathBuf, appliance: Appliance, manager: &Manager) -> Self {
        // The appliance's own name, or a free one made from it when a machine already has it.
        let name = manager.free_name(appliance.systems.first().map_or("", String::as_str));
        // What the descriptor says is the starting choice, and stays a choice.
        let declared = appliance.machine.clone().unwrap_or_default();
        let form = ImportForm {
            name,
            architecture: declared.architecture,
            firmware: declared.firmware,
            ..ImportForm::default()
        };
        Self { path, appliance, form, host: None, result: None, error: String::new() }
    }

    /// The host's answer for the current choice, in the engine's words.
    fn host_refusal(&mut self) -> Option<String> {
        let choice = (self.form.architecture?, self.form.firmware?);
        if self.host.as_ref().is_none_or(|(asked, _)| *asked != choice) {
            self.host = Some((choice, import_check(self.form.name.trim(), choice.0, choice.1)));
        }
        self.host.as_ref().and_then(|(_, answer)| answer.clone().err())
    }

    pub(super) fn importing(&self) -> bool {
        self.result.is_some()
    }

    pub(super) fn show(&mut self, ui: &mut Ui, manager: &Manager, idle: bool) -> bool {
        heading(ui, "Appliance preview");
        Text::new(self.path.display().to_string()).shade(Shade::Muted).elide(Elide::Path).show(ui);
        if self.importing() {
            Text::new("Copying the virtual disk…").role(TypeRole::Title).show(ui);
            caption(ui, "Large disks can take a few minutes. The source files will not be changed.");
            return false;
        }
        ui.add_space(space(ui).inset.page_gap);
        section(ui, "Declared resources");
        Text::new(format!(
            "Systems  {}    ·    Disks  {}    ·    Networks  {}",
            self.appliance.systems.len(),
            self.appliance.disks,
            self.appliance.networks,
        ))
        .show(ui);
        caption(ui, "Preview only. Files and signatures have not been verified.");
        let unsaid = "Not said";
        let mut rows = Vec::new();
        if let Some(machine) = self.appliance.machine.as_ref().filter(|m| **m != Default::default()) {
            rows.extend([
                ("Architecture", machine.architecture.map_or(unsaid, Architecture::label).to_owned()),
                ("Firmware", machine.firmware.map_or(unsaid, Firmware::label).to_owned()),
                ("Guest label", machine.guest.as_deref().unwrap_or(unsaid).to_owned()),
                ("Processors", machine.cpus.map_or_else(|| unsaid.to_owned(), |n| n.to_string())),
                ("Memory", machine.memory_mib.map_or_else(|| unsaid.to_owned(), |n| format!("{n} MiB"))),
            ]);
        }
        if let Some(bytes) = self.appliance.disk_bytes {
            rows.push(("Disk size", activity::bytes(bytes)));
        }
        for (key, value) in rows {
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(118.);
                    caption(ui, key);
                });
                Text::new(value).show(ui);
            });
        }
        ui.add_space(space(ui).pad.regular);
        section(ui, "Virtual systems");
        for name in self.appliance.systems.iter().take(128) {
            Text::new(name.chars().take(160).collect::<String>()).show(ui);
        }
        if self.appliance.systems.len() > 128 {
            caption(ui, "Showing the first 128 systems. Use the CLI to list all systems.");
        }
        ui.add_space(gaps(ui).section);
        let single_disk = self.appliance.systems.len() == 1 && self.appliance.disks == 1;
        // An import makes a QEMU disk. The Windows desktop does not manage those yet.
        let imports = PERSISTENT_HOST || APPLE_MANAGED_HOST;
        if imports && single_disk {
            self.show_form(ui, manager, idle);
        } else if !imports {
            caption(
                ui,
                "You can inspect this appliance here. The desktop imports appliances on Linux x86-64 and on Apple silicon Macs. Where QEMU runs disks, boxcraft-cli import-appliance imports it on this computer.",
            );
        } else {
            caption(ui, "Import requires one virtual machine and one disk.");
        }
        ui.add_space(gaps(ui).stack);
        !self.importing() && action(ui, "Close preview", "x_circle", Variant::SECONDARY)
    }

    fn show_form(&mut self, ui: &mut Ui, manager: &Manager, idle: bool) {
        section(ui, "Import a copy");
        if APPLE_MANAGED_HOST {
            caption(ui, crate::existing::IMPORT_ENGINE);
        }
        caption(ui, "Supported disks: uncompressed raw or a single self-contained stream-optimized VMDK.");
        caption(
            ui,
            "Import copies the disk and creates a powered-off machine with the processor count, memory and guest label the appliance states. Network devices and other appliance settings are not applied.",
        );
        TextField::new("Machine name", Bind::bound(&mut self.form.name)).placeholder("Machine name").show(ui);
        // Said at the field, before Import, which stays off until the name is free.
        let wanted = self.form.name.trim();
        let taken = manager.has_name(wanted);
        if taken {
            problem(ui, &name_taken(wanted, &manager.free_name(wanted)));
        }
        ui.horizontal_wrapped(|ui| {
            Text::new("Architecture").show(ui);
            for architecture in [Architecture::X86, Architecture::X86_64, Architecture::Aarch64] {
                if crate::existing::choice(ui, architecture.label(), self.form.architecture == Some(architecture)) {
                    self.form.architecture = Some(architecture);
                    // The Arm board starts with UEFI only, and a 32-bit PC with BIOS only.
                    match (architecture, self.form.firmware) {
                        (Architecture::Aarch64, _) => self.form.firmware = Some(Firmware::Uefi),
                        (Architecture::X86, Some(Firmware::Uefi)) => self.form.firmware = None,
                        _ => {}
                    }
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            Text::new("Firmware").show(ui);
            for firmware in [Firmware::Bios, Firmware::Uefi] {
                let offered = match self.form.architecture {
                    Some(Architecture::X86) => firmware == Firmware::Bios,
                    Some(Architecture::Aarch64) => firmware == Firmware::Uefi,
                    _ => true,
                };
                let chosen = self.form.firmware == Some(firmware);
                let variant = if chosen { Variant::PRIMARY } else { Variant::SECONDARY };
                if Button::new(firmware.label()).selected(chosen).variant(variant).enabled(offered).show(ui).clicked() {
                    self.form.firmware = Some(firmware);
                }
            }
        });
        if let (Some(architecture), Some(firmware)) = (self.form.architecture, self.form.firmware) {
            let left_out = self.appliance.machine.as_ref().is_some_and(|machine| machine.tpm_left_out);
            ui.add_space(gaps(ui).inline);
            section(ui, "Not carried over");
            for line in import_notes(architecture, firmware, left_out) {
                Text::new(line).show(ui);
            }
            ui.add_space(gaps(ui).inline);
        }
        Checkbox::new(Bind::bound(&mut self.form.trusted)).label("I trust this appliance’s source").show(ui);
        if !idle {
            caption(ui, "End or detach the running session before importing.");
        }
        // The engine's own reason, shown before the copy is asked for and again if the import refuses.
        let refusal = self.host_refusal();
        if let Some(reason) = &refusal {
            Text::new(format!("This import is not available here. {reason}")).show(ui);
        }
        if !self.error.is_empty() {
            problem(ui, &self.error);
        }
        let request = self.form.request(idle && refusal.is_none() && !taken);
        if Button::new("Import appliance")
            .icon(IconId::new("drive"))
            .enabled(request.is_some())
            .variant(Variant::PRIMARY)
            .show(ui)
            .clicked()
            && let Some(request) = request
        {
            self.start(manager.path(), request, ui.ctx().clone());
        }
    }

    fn start(&mut self, library: &Path, request: ImportRequest, ctx: Context) {
        let (tx, rx) = mpsc::channel();
        let path = self.path.clone();
        let library = library.to_owned();
        self.result = Some(rx);
        self.error.clear();
        std::thread::spawn(move || {
            let result = Manager::open(Some(library)).map_err(|error| error.to_string()).and_then(|mut manager| {
                manager.import_appliance(
                    &path,
                    Some(request.name),
                    Some(request.architecture),
                    Some(request.firmware),
                    None,
                )
            });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
}

impl Desktop {
    pub(super) fn poll_appliance_import(&mut self, ctx: &Context) {
        let Some(preview) = self.preview.as_mut() else { return };
        let Some(result) = &preview.result else { return };
        if ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.message = "Wait for the appliance copy to finish before closing.".into();
        }
        let outcome = match result.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The appliance import worker stopped unexpectedly.".into()),
            Ok(outcome) => outcome,
        };
        preview.result = None;
        match outcome {
            Ok(id) => match self.manager.reload() {
                Ok(()) => {
                    self.select(Some(id));
                    self.message = "Appliance imported. Review its settings before starting.".into();
                }
                Err(error) => {
                    preview.error = format!("The disk copy was imported. Reload the library to see it: {error}")
                }
            },
            Err(error) => preview.error = error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_trusted_source_and_explicit_compatible_boot_settings() {
        let mut form = ImportForm { name: "  Imported Lab  ".into(), ..Default::default() };
        assert!(form.request(true).is_none());
        form.trusted = true;
        form.architecture = Some(Architecture::X86);
        form.firmware = Some(Firmware::Uefi);
        assert!(form.request(true).is_none());
        form.firmware = Some(Firmware::Bios);
        assert!(form.request(false).is_none());
        let request = form.request(true).unwrap();
        assert_eq!(request.name, "Imported Lab");
        assert_eq!(request.architecture, Architecture::X86);
        assert_eq!(request.firmware, Firmware::Bios);
        form.trusted = false;
        assert!(form.request(true).is_none());
        // The Arm board is UEFI only.
        form.trusted = true;
        (form.architecture, form.firmware) = (Some(Architecture::Aarch64), Some(Firmware::Bios));
        assert!(form.request(true).is_none());
        form.firmware = Some(Firmware::Uefi);
        assert!(form.request(true).is_some());
    }
}
