//! Add a machine or disk made elsewhere. Choosing a file reads its settings and disk header and shows
//! what was found; only Import copies the disk, in the background, and the source is never changed.
use super::*;
use boxcraft_engine::{Architecture, Existing, ExistingKind, Firmware, import_check, inspect_existing};
use craft_ui::choice::Checkbox;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};

pub(super) struct Review {
    path: PathBuf,
    found: Existing,
    form: Form,
    /// Whether this host can import the chosen architecture and firmware, asked once per choice.
    host: Option<((Architecture, Firmware), Result<(), String>)>,
    result: Option<Receiver<Result<MachineId, String>>>,
    error: String,
}

#[derive(Default)]
struct Form {
    name: String,
    architecture: Option<Architecture>,
    firmware: Option<Firmware>,
    /// The guest label of a standalone disk, which records none. Empty leaves the engine's own.
    guest: String,
    trusted: bool,
    needs_fresh_snapshot_firmware: bool,
    fresh_snapshot_firmware: bool,
}

#[derive(Debug, PartialEq)]
struct Request {
    name: String,
    architecture: Architecture,
    firmware: Firmware,
    guest: Option<String>,
    fresh_snapshot_firmware: bool,
}

impl Form {
    /// A machine file brings its firmware. A disk records none, so it starts unchosen.
    fn new(found: &Existing) -> Self {
        Self {
            name: found.name.clone(),
            architecture: found.architecture,
            firmware: found.firmware,
            needs_fresh_snapshot_firmware: found.fresh_snapshot_firmware_required,
            ..Self::default()
        }
    }

    /// What Import would ask of the engine. None until every choice the source cannot answer is made
    /// and the source is acknowledged as trusted and shut down.
    fn request(&self, enabled: bool) -> Option<Request> {
        let (architecture, firmware) = (self.architecture?, self.firmware?);
        let name = self.name.trim();
        let label = |text: &str| text.chars().count() <= 80 && !text.chars().any(char::is_control);
        let named = !name.is_empty() && label(name);
        let guest = self.guest.trim();
        (enabled
            && self.trusted
            && named
            && label(guest)
            && (!self.needs_fresh_snapshot_firmware || self.fresh_snapshot_firmware))
            .then(|| Request {
                name: name.to_owned(),
                architecture,
                firmware,
                guest: (!guest.is_empty()).then(|| guest.to_owned()),
                fresh_snapshot_firmware: self.fresh_snapshot_firmware,
            })
    }
}

/// What an import means on an Apple silicon Mac, where the review page of a new disk offers two engines
/// and an import has one.
pub(super) const IMPORT_ENGINE: &str = "Disk engine   ·   QEMU. An import always makes a QEMU disk, so there is no engine to choose. On this Mac an Arm64 guest then runs on Apple's hypervisor, and an x86 guest under software emulation, which is slow.";

/// One of a row of exclusive choices. The chosen one is filled and reported as selected.
pub(super) fn choice(ui: &mut Ui, label: &'static str, chosen: bool) -> bool {
    let variant = if chosen { Variant::PRIMARY } else { Variant::SECONDARY };
    Button::new(label).selected(chosen).variant(variant).show(ui).clicked()
}

/// The file types the dialog offers, as the engine tells them apart.
pub(super) fn dialog() -> FileDialog {
    FileDialog::open()
        .title("Add an existing machine or disk")
        .filter("Machines and disks", &["boxcraft", "vbox", "vmx", "xml", "img", "raw", "qcow2", "vdi", "vhd", "vmdk"])
        .filter("BoxCraft portable archive (.boxcraft)", &["boxcraft"])
        .filter("VirtualBox machine (.vbox)", &["vbox"])
        .filter("VMware machine (.vmx)", &["vmx"])
        .filter("Libvirt / QEMU domain (.xml)", &["xml"])
        .filter("Raw disk (.img, .raw)", &["img", "raw"])
        .filter("Virtual disk (.qcow2, .vdi, .vhd, .vmdk)", &["qcow2", "vdi", "vhd", "vmdk"])
}

fn import_scope_copy(kind: ExistingKind) -> (&'static str, &'static str) {
    match kind {
        ExistingKind::Archive => (
            "Carried over: all disks, the offline snapshot tree and per-snapshot hardware metadata, sanitized portable machine settings, and any included UEFI variables, verified against the archive's SHA-256 manifest.",
            "Not carried over: network attachment, port forwards, shared folders, clipboard sharing, TPM state, remote display and other host-local settings. The new machine arrives powered off and disconnected from the network.",
        ),
        ExistingKind::VirtualBox => (
            "Carried over: the name, processor count, memory, firmware, a recorded guest OS hint, and the contents of the supported disks beside the settings file. The lowest-numbered disk slot becomes the system disk.",
            "Not carried over: network adapters and port rules, shared folders, USB, sound and display settings, boot order, optical and floppy media. The new machine is powered off and disconnected from the network.",
        ),
        ExistingKind::Libvirt => (
            "Carried over: the name, processor count, memory, firmware and the contents of up to four supported local disks referenced by the XML, including paths outside the XML's folder. An explicit disk boot order picks the system disk; otherwise the first listed disk is used.",
            "Not carried over: network adapters and port rules, shared folders, USB, sound, display and TPM settings, libvirt NVRAM variables, optical and floppy media. The new machine is powered off and disconnected from the network.",
        ),
        ExistingKind::Vmware => (
            "Carried over: the name, processor count, memory, firmware and the contents of the one disk beside the settings file.",
            "Not carried over: network adapters and port rules, shared folders, USB, sound and display settings, optical and floppy media, the guest type and further disks. The new machine is powered off and disconnected from the network.",
        ),
        ExistingKind::Disk => (
            "Carried over: the contents of the disk. The new machine gets default processors and memory.",
            "Not carried over: anything else, because a disk file records no machine settings. The new machine is powered off and disconnected from the network.",
        ),
    }
}

fn offered_architectures(found: &Existing) -> &'static [Architecture] {
    if found.kind == ExistingKind::Archive {
        match found.architecture {
            Some(Architecture::X86) => &[Architecture::X86],
            Some(Architecture::X86_64) => &[Architecture::X86_64],
            Some(Architecture::Aarch64) => &[Architecture::Aarch64],
            _ => &[Architecture::X86, Architecture::X86_64, Architecture::Aarch64],
        }
    } else if found.architecture == Some(Architecture::Aarch64) {
        &[Architecture::Aarch64]
    } else if matches!(found.kind, ExistingKind::VirtualBox | ExistingKind::Vmware) {
        &[Architecture::X86, Architecture::X86_64]
    } else {
        &[Architecture::X86, Architecture::X86_64, Architecture::Aarch64]
    }
}

impl Review {
    fn new(path: PathBuf, found: Existing) -> Self {
        let form = Form::new(&found);
        Self { path, found, form, host: None, result: None, error: String::new() }
    }

    pub(super) fn importing(&self) -> bool {
        self.result.is_some()
    }

    /// The host's answer for the current choice. A disk guest's firmware and bitness decide it.
    fn host_refusal(&mut self) -> Option<String> {
        let choice = (self.form.architecture?, self.form.firmware?);
        if self.host.as_ref().is_none_or(|(asked, _)| *asked != choice) {
            self.host = Some((choice, import_check(self.form.name.trim(), choice.0, choice.1)));
        }
        self.host.as_ref().and_then(|(_, answer)| answer.clone().err())
    }

    /// True when the page should close.
    pub(super) fn show(&mut self, ui: &mut Ui, library: &Path, idle: bool) -> bool {
        let machine = self.found.kind != ExistingKind::Disk;
        heading(ui, if machine { "Add existing machine" } else { "Add existing disk" });
        caption(ui, &self.path.display().to_string());
        if self.importing() {
            Text::new("Copying the virtual disk…").role(TypeRole::Title).show(ui);
            caption(ui, "Large disks can take a few minutes. The source files will not be changed.");
            return false;
        }
        caption(
            ui,
            "Read from the file only: nothing was started, mounted, copied or changed. An import copies the disk into a new QEMU disk in your library and leaves the source as it is.",
        );
        ui.add_space(gaps(ui).item);
        section(ui, "Found");
        let unknown = "Not recorded in a disk file";
        let (cpus, memory) =
            (self.found.cpus.map(|n| n.to_string()), self.found.memory_mib.map(|n| format!("{n} MiB")));
        for (key, value) in [
            ("Source", self.found.kind.label()),
            ("Name", if machine { self.found.name.as_str() } else { unknown }),
            ("Firmware", self.found.firmware.map_or(unknown, Firmware::label)),
            ("Guest OS", self.found.guest.as_deref().unwrap_or(unknown)),
            ("Processors", cpus.as_deref().unwrap_or(unknown)),
            ("Memory", memory.as_deref().unwrap_or(unknown)),
            ("Disk size", &activity::bytes(self.found.disk_bytes)),
        ] {
            ui.horizontal_top(|ui| {
                ui.vertical(|ui| {
                    ui.set_width(118.);
                    caption(ui, key);
                });
                Text::new(value.to_owned()).show(ui);
            });
        }
        if !machine && !self.found.disk_bytes.is_multiple_of(1 << 30) {
            caption(ui, "The managed disk capacity rounds up to a whole GiB.");
        }
        for bytes in &self.found.data_disk_bytes {
            ui.horizontal(|ui| {
                caption(ui, "Data disk");
                Text::new(activity::bytes(*bytes)).show(ui);
            });
        }
        if self.found.kind == ExistingKind::Archive && self.found.firmware == Some(Firmware::Uefi) {
            ui.horizontal_top(|ui| {
                caption(ui, "UEFI variables");
                Text::new(if self.found.uefi_variables_included { "Included" } else { "Fresh on import" }).show(ui);
            });
        }
        if !self.found.snapshot_names.is_empty() {
            caption(ui, "Disk snapshots to preserve");
            for name in &self.found.snapshot_names {
                Text::new(name.clone()).show(ui);
            }
            Text::new(if self.found.kind == ExistingKind::Archive {
                "Offline snapshot disk contents, branch relationships and saved snapshot hardware settings are kept."
            } else {
                "Snapshot disk contents and branch relationships are kept. Saved RAM and past hardware settings are not imported."
            })
            .show(ui);
        }
        ui.add_space(gaps(ui).stack);
        section(ui, "What an import does");
        let (carried_over, not_carried_over) = import_scope_copy(self.found.kind);
        Text::new(carried_over).show(ui);
        Text::new(not_carried_over).show(ui);
        ui.add_space(gaps(ui).stack);
        section(ui, "Import a copy");
        if APPLE_MANAGED_HOST {
            caption(ui, IMPORT_ENGINE);
        }
        TextField::new("Machine name", Bind::bound(&mut self.form.name)).placeholder("Machine name").show(ui);
        ui.horizontal_wrapped(|ui| {
            // The VirtualBox Arm platform specifies Arm64; older x86 settings still need bitness.
            Text::new("Architecture").show(ui);
            for &architecture in offered_architectures(&self.found) {
                if choice(ui, architecture.label(), self.form.architecture == Some(architecture)) {
                    self.form.architecture = Some(architecture);
                    // The Arm board starts with UEFI only.
                    if architecture == Architecture::Aarch64 {
                        self.form.firmware = Some(Firmware::Uefi);
                    }
                }
            }
        });
        if !machine {
            ui.horizontal_wrapped(|ui| {
                Text::new("Firmware").show(ui);
                for firmware in [Firmware::Bios, Firmware::Uefi] {
                    if choice(ui, firmware.label(), self.form.firmware == Some(firmware)) {
                        self.form.firmware = Some(firmware);
                    }
                }
            });
            caption(ui, "Choose the firmware the disk was installed with. The other will not find its boot loader.");
            TextField::new("Guest label", Bind::bound(&mut self.form.guest))
                .placeholder("Guest label, such as Windows 11 or Debian")
                .show(ui);
            caption(
                ui,
                "Optional. On Arm64 the label chooses the disk devices: one that starts with Windows gets an NVMe disk and a USB disc drive, which Windows has drivers for, and any other gets VirtIO.",
            );
        }
        if let (Some(architecture), Some(firmware)) = (self.form.architecture, self.form.firmware) {
            ui.add_space(gaps(ui).inline);
            section(ui, "Also not carried over");
            for line in boxcraft_engine::import_notes_with_vars(
                architecture,
                firmware,
                self.found.uefi_variables_included,
                self.found.tpm_excluded,
            ) {
                Text::new(line).show(ui);
            }
            ui.add_space(gaps(ui).inline);
        }
        if self.form.needs_fresh_snapshot_firmware {
            Text::new("UEFI boot entries, enrolled firmware keys and TPM state are not imported. Every imported snapshot will start with fresh QEMU firmware variables. You may need to repair the boot loader or provide a recovery key.").show(ui);
            Checkbox::new(Bind::bound(&mut self.form.fresh_snapshot_firmware))
                .label("Import disk checkpoints with fresh firmware variables")
                .show(ui);
        }
        Checkbox::new(Bind::bound(&mut self.form.trusted))
            .label(if self.found.kind == ExistingKind::Archive {
                "I reviewed this archive summary and trust its source"
            } else if machine {
                "The source machine is shut down, and I trust its settings and disk"
            } else {
                "No machine has this disk open, and I trust its source"
            })
            .show(ui);
        if !idle {
            caption(ui, "End or detach the running session before importing.");
        }
        // The engine's own reason, shown before the copy is asked for and again if the import refuses.
        let refusal = self.host_refusal();
        if let Some(reason) = &refusal {
            Text::new(format!("This import is not available here. {reason}")).show(ui);
        }
        if !self.error.is_empty() {
            Text::new(self.error.clone()).show(ui);
        }
        let request = self.form.request(idle && refusal.is_none());
        let mut close = false;
        ui.horizontal_wrapped(|ui| {
            if Button::new("Import")
                .icon(IconId::new("drive"))
                .enabled(request.is_some())
                .variant(Variant::PRIMARY)
                .show(ui)
                .clicked()
                && let Some(request) = request
            {
                self.start(library, request, ui.ctx().clone());
            }
            close = super::cancel(ui);
        });
        close
    }

    fn start(&mut self, library: &Path, request: Request, ctx: Context) {
        let (tx, rx) = mpsc::channel();
        let (path, library) = (self.path.clone(), library.to_owned());
        self.result = Some(rx);
        self.error.clear();
        std::thread::spawn(move || {
            let result = Manager::open(Some(library)).map_err(|error| error.to_string()).and_then(|mut manager| {
                if request.fresh_snapshot_firmware {
                    return manager.import_virtualbox_with_fresh_firmware(
                        &path,
                        Some(request.name),
                        request.architecture,
                        true,
                    );
                }
                manager.import_existing(
                    &path,
                    Some(request.name),
                    request.architecture,
                    Some(request.firmware),
                    request.guest,
                )
            });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
}

impl Desktop {
    /// Show what the chosen file holds. A file the engine refuses opens no page and says why.
    pub(super) fn review_existing(&mut self, path: PathBuf) {
        match inspect_existing(&path) {
            Ok(found) => {
                // Close whatever page was open and keep the selection to come back to.
                self.select(self.selection);
                self.existing = Some(Review::new(path, found));
            }
            Err(error) => self.message = error,
        }
    }

    pub(super) fn existing_page(&mut self, ui: &mut Ui) {
        let Some(review) = &mut self.existing else { return };
        if review.show(ui, self.manager.path(), self.session.is_none()) {
            self.existing = None;
        }
    }

    pub(super) fn poll_existing_import(&mut self, ctx: &Context) {
        let Some(review) = self.existing.as_mut() else { return };
        let Some(result) = &review.result else { return };
        if ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.message = "Wait for the disk copy to finish before closing.".into();
        }
        let outcome = match result.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The import worker stopped unexpectedly.".into()),
            Ok(outcome) => outcome,
        };
        review.result = None;
        match outcome {
            Ok(id) => match self.manager.reload() {
                Ok(()) => {
                    self.existing = None;
                    self.filter.clear();
                    self.select(Some(id));
                    self.message =
                        "Machine added. It is powered off and disconnected from the network. Review its settings before starting.".into();
                }
                Err(error) => review.error = format!("The disk was imported. Reload the library to see it: {error}"),
            },
            Err(error) => review.error = error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(kind: ExistingKind, firmware: Option<Firmware>) -> Existing {
        Existing {
            kind,
            name: "Legacy VM".into(),
            disk_bytes: 1 << 30,
            data_disk_bytes: Vec::new(),
            snapshot_names: Vec::new(),
            fresh_snapshot_firmware_required: false,
            uefi_variables_included: false,
            tpm_excluded: false,
            architecture: None,
            guest: None,
            firmware,
            cpus: None,
            memory_mib: None,
        }
    }

    #[test]
    fn import_waits_for_the_trust_tick_and_every_choice_the_source_cannot_answer() {
        // A machine file answers the firmware, so only the bitness and the acknowledgement are asked.
        let mut form = Form::new(&found(ExistingKind::VirtualBox, Some(Firmware::Uefi)));
        assert_eq!(form.request(true), None);
        form.architecture = Some(Architecture::X86_64);
        assert_eq!(form.request(true), None, "not yet acknowledged");
        form.trusted = true;
        assert_eq!(form.request(false), None, "a refusing host or a running session keeps Import off");
        let request = form.request(true).unwrap();
        assert_eq!((request.name.as_str(), request.firmware), ("Legacy VM", Firmware::Uefi));
        form.name = "   ".into();
        assert_eq!(form.request(true), None);

        let mut arm = found(ExistingKind::VirtualBox, Some(Firmware::Uefi));
        arm.architecture = Some(Architecture::Aarch64);
        let mut arm = Form::new(&arm);
        arm.trusted = true;
        assert_eq!(arm.request(true).unwrap().architecture, Architecture::Aarch64);

        let mut snapshot = found(ExistingKind::VirtualBox, Some(Firmware::Uefi));
        snapshot.snapshot_names.push("Root".into());
        snapshot.fresh_snapshot_firmware_required = true;
        let mut form = Form::new(&snapshot);
        form.architecture = Some(Architecture::X86_64);
        form.trusted = true;
        assert!(form.request(true).is_none());
        form.fresh_snapshot_firmware = true;
        assert!(form.request(true).unwrap().fresh_snapshot_firmware);

        // A disk records no firmware, and none is guessed for it.
        let mut disk = Form::new(&found(ExistingKind::Disk, None));
        (disk.architecture, disk.trusted) = (Some(Architecture::X86), true);
        assert_eq!(disk.request(true), None);
        disk.firmware = Some(Firmware::Bios);
        assert_eq!(disk.request(true).unwrap().guest, None, "an empty label is left to the engine");
        disk.guest = " Windows 11 ".into();
        assert_eq!(disk.request(true).unwrap().guest.as_deref(), Some("Windows 11"));
    }

    /// The worker Import starts, on a machine written by hand and a disk made by qemu-img. On Windows run
    /// it alone: a desktop in the same process keeps Hyper-V disks there, and then the engine refuses.
    #[test]
    #[ignore = "requires qemu-img and a QEMU that runs an x86-64 BIOS disk on this host"]
    fn import_copies_a_synthetic_machine_in_the_background_and_leaves_its_source_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (raw, disk, vbox) =
            (dir.path().join("baseline.raw"), dir.path().join("Old Disk.vdi"), dir.path().join("Guest.vbox"));
        std::fs::write(&raw, [7u8; 128 * 1024]).unwrap();
        let mut convert = std::process::Command::new("qemu-img");
        convert.args(["convert", "-f", "raw", "-O", "vdi"]).args([&raw, &disk]);
        assert!(convert.status().unwrap().success());
        let layout = include_str!("../../../scripts/fixtures/virtualbox-single-disk.vbox");
        std::fs::write(&vbox, layout.replace(r#"type="EFI""#, r#"type="BIOS""#)).unwrap();
        let before = (std::fs::read(&disk).unwrap(), std::fs::read(&vbox).unwrap());

        let library = dir.path().join("library.json");
        let mut review = Review::new(vbox.clone(), inspect_existing(&vbox).unwrap());
        assert_eq!((review.found.cpus, review.found.firmware), (Some(3), Some(Firmware::Bios)));
        assert!(!library.exists(), "looking at the file made no library");
        (review.form.architecture, review.form.trusted) = (Some(Architecture::X86_64), true);
        assert_eq!(review.host_refusal(), None);
        let request = review.form.request(true).unwrap();
        review.start(&library, request, Context::default());
        assert!(review.importing());
        let id = review.result.take().unwrap().recv_timeout(Duration::from_secs(60)).unwrap().unwrap();
        let manager = Manager::open(Some(library)).unwrap();
        let machine = manager.get(id).unwrap();
        assert_eq!((machine.config.name.as_str(), machine.config.cpus), ("Legacy VM", 3));
        assert_eq!(machine.config.network, boxcraft_engine::Network::Disconnected);
        assert!(machine.disk.is_some() && manager.machine_state(id).unwrap() == "off");
        assert_eq!((std::fs::read(&disk).unwrap(), std::fs::read(&vbox).unwrap()), before);
    }

    /// The keys reach the manager without a click: adding needs Shift, a file the engine refuses opens
    /// no review, and export's key does nothing for a machine that has no disk.
    #[test]
    fn the_add_key_asks_for_a_file_and_the_export_key_waits_for_a_disk() {
        use craft_keymap::{Chord, Key, Mods};
        use std::{cell::RefCell, rc::Rc};
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library.json");
        let mut manager = Manager::open(Some(library.clone())).unwrap();
        manager.create(Definition { name: "Keys".into(), ..Default::default() }).unwrap();
        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, b"not a machine").unwrap();
        let app = Rc::new(RefCell::new(crate::shots::Late(None, library, None)));
        let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
        fixture.window(egui::vec2(1000., 700.));
        fixture.settle();
        let asked = Rc::new(std::cell::Cell::new(0));
        let count = Rc::clone(&asked);
        app.borrow_mut().0.as_mut().unwrap().dialogs.set_override(Some(Box::new(move |_| {
            count.set(count.get() + 1);
            Answer::Paths(vec![notes.clone()])
        })));
        for chord in [Chord::new(Mods::CMD, Key::A), Chord::new(Mods::CMD, Key::E)] {
            fixture.chord(chord);
            fixture.settle();
        }
        {
            let app = app.borrow();
            let desktop = app.0.as_ref().unwrap();
            assert_eq!(asked.get(), 0, "select-all's key asks for no file");
            assert!(desktop.page.is_none() && desktop.existing.is_none());
        }
        fixture.chord(Chord::new(Mods { shift: true, ..Mods::CMD }, Key::A));
        fixture.settle();
        let app = app.borrow();
        let desktop = app.0.as_ref().unwrap();
        assert_eq!(asked.get(), 1);
        assert!(desktop.existing.is_none() && desktop.message.contains(".vbox"), "{}", desktop.message);
        assert_eq!(desktop.manager.machines().len(), 1);
    }

    #[test]
    fn the_host_is_asked_once_per_choice_of_architecture_and_firmware() {
        let mut review = Review::new("Guest.vbox".into(), found(ExistingKind::VirtualBox, Some(Firmware::Bios)));
        assert_eq!(review.host_refusal(), None, "nothing to ask before the bitness is chosen");
        assert!(review.host.is_none());
        review.form.architecture = Some(Architecture::X86_64);
        let first = review.host_refusal();
        assert_eq!(review.host.as_ref().map(|(asked, _)| *asked), Some((Architecture::X86_64, Firmware::Bios)));
        // Drawing the next frame reads the remembered answer, which is the engine's own.
        assert_eq!(review.host.as_ref().and_then(|(_, answer)| answer.clone().err()), first);
        assert_eq!(review.host_refusal(), first);
        review.form.architecture = Some(Architecture::X86);
        review.host_refusal();
        assert_eq!(review.host.as_ref().map(|(asked, _)| asked.0), Some(Architecture::X86));
    }

    #[test]
    fn libvirt_review_describes_referenced_disks_and_offers_arm64_when_architecture_is_omitted() {
        let (carried, omitted) = import_scope_copy(ExistingKind::Libvirt);
        assert!(carried.contains("up to four") && carried.contains("outside the XML"));
        assert!(!omitted.contains("further disks"));
        let (_, vmware_omitted) = import_scope_copy(ExistingKind::Vmware);
        assert!(vmware_omitted.contains("further disks"));
        let libvirt = found(ExistingKind::Libvirt, Some(Firmware::Uefi));
        assert_eq!(offered_architectures(&libvirt), &[Architecture::X86, Architecture::X86_64, Architecture::Aarch64]);
        let vbox = found(ExistingKind::VirtualBox, Some(Firmware::Bios));
        assert_eq!(offered_architectures(&vbox), &[Architecture::X86, Architecture::X86_64]);

        let mut archive = found(ExistingKind::Archive, Some(Firmware::Uefi));
        archive.architecture = Some(Architecture::X86_64);
        archive.uefi_variables_included = true;
        archive.tpm_excluded = true;
        archive.snapshot_names.push("Baseline".into());
        assert_eq!(offered_architectures(&archive), &[Architecture::X86_64]);
        let (arch_carried, arch_omitted) = import_scope_copy(ExistingKind::Archive);
        assert!(arch_carried.contains("SHA-256") && arch_omitted.contains("TPM"));
        let mut form = Form::new(&archive);
        assert!(form.request(true).is_none());
        form.trusted = true;
        let req = form.request(true).unwrap();
        assert_eq!((req.architecture, req.firmware), (Architecture::X86_64, Firmware::Uefi));

        // Render the portable archive review page through craft_ui::testing::Fixture.
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lab.json");
        let review = std::rc::Rc::new(std::cell::RefCell::new(Review::new("Lab.boxcraft".into(), archive)));
        let r_ref = std::rc::Rc::clone(&review);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            let _ = r_ref.borrow_mut().show(ui, &lib, true);
        });
        fixture.room(egui::vec2(960., 760.)).settle();
        let texts: Vec<String> = fixture.texts().iter().map(|run| run.text.clone()).collect();
        assert!(texts.iter().any(|t| t.contains("BoxCraft portable archive")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("UEFI variables")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("Included")), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("Baseline")), "{texts:?}");
        assert!(
            fixture.by_label("I reviewed this archive summary and trust its source").is_some(),
            "archive trust checkbox must be present"
        );
    }
}
