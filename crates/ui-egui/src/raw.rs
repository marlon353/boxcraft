//! One machine's configuration in plain words, grouped by the place that changes each setting. The
//! same definition is editable in the optional Raw settings tab. The engine validates and saves it.
use super::*;
use crate::drives::Response;
use boxcraft_engine::{
    CpuModel, Here, HostCpuReport, Place, Refusal, Runner, Setting, cached_cpu_models, describe_for_with_cpu_report,
};
use craft_ui::text::SelectableText;

pub(super) struct Raw {
    /// The JSON as edited in the Raw settings tab.
    text: String,
    /// The JSON of the saved definition.
    saved: String,
    /// The text the engine last checked.
    checked: String,
    /// Guest state the last validation used, from the desktop's background probe.
    checked_running: Option<bool>,
    /// The edited definition in plain words, once the engine accepts it.
    draft: Option<Vec<Setting>>,
    /// Why the engine refuses the edited definition.
    refusal: Option<Refusal>,
    /// Why a save failed after the definition passed its checks.
    pub error: String,
    /// The start command for the saved definition, or why there is none.
    qemu: Option<Result<String, String>>,
    /// What runs this machine here, found once: it decides which settings this computer reads.
    runner: Runner,
    /// Cached or background-probed host CPU model report; never blocks the UI thread.
    cpu_report: Option<HostCpuReport>,
    cpu_probe: Option<std::sync::mpsc::Receiver<HostCpuReport>>,
}

/// The groups in page order, with the Settings button of those that have one.
const GROUPS: [(Place, &str, &str); 9] = [
    (Place::General, "General", "Open General settings…"),
    (Place::System, "System", "Open System settings…"),
    (Place::Display, "Display", "Open Display settings…"),
    (Place::Storage, "Storage", "Open Storage settings…"),
    (Place::Sound, "Sound", "Open Sound settings…"),
    (Place::Network, "Network", "Open Network settings…"),
    (Place::Ports, "Serial port", "Open Serial port settings…"),
    (Place::Devices, "Devices", "Open Devices settings…"),
    (Place::Security, "Security", "Open Security settings…"),
];

/// The button that opens a setting's own page, where this host has that page for this machine.
fn own_page(place: Place, disk: bool, forwarding: bool, remote: bool) -> Option<&'static str> {
    match place {
        Place::Forwarding if forwarding => Some("Port forwarding…"),
        Place::Shares if SHARES_HOST => Some("Shared folders…"),
        Place::RemoteDisplay if remote && disk => Some("Remote display…"),
        _ => None,
    }
}

/// Whether this computer reads the setting for this machine. One it cannot honour yet stays with the
/// settings in use, because the machine does not start while it is on.
fn used_here(setting: &Setting) -> bool {
    setting.here != Here::Unused
}

/// The settings whose value differs, as (label, saved value, edited value).
fn changes<'a>(saved: &'a [Setting], edited: &'a [Setting]) -> Vec<(&'static str, &'a str, &'a str)> {
    let before = |key| saved.iter().find(|setting| setting.key == key).map(|setting| setting.value.as_str());
    edited
        .iter()
        .filter_map(|now| Some((now.label, before(now.key)?, now.value.as_str())))
        .filter(|(_, before, now)| before != now)
        .collect()
}

/// The label column: a share of the page, so a narrow window keeps room for the values.
fn label_width(ui: &Ui) -> f32 {
    (ui.available_width() * 0.3).clamp(110., 190.)
}

/// The small print under a value.
fn note(ui: &mut Ui, text: &str) {
    Text::new(text.to_owned()).role(TypeRole::Caption).shade(Shade::Muted).show(ui);
}

fn title(ui: &mut Ui, text: &'static str) {
    Text::new(text).role(TypeRole::Title).show(ui);
    ui.add_space(gaps(ui).inline);
}

fn problem(ui: &mut Ui, message: &str) {
    ui.horizontal_top(|ui| {
        Icon::new(IconId::new("x_circle").into()).tone(Tone::Bad).show(ui);
        ui.vertical(|ui| Text::new(message.to_owned()).show(ui));
    });
}

/// One saved setting, its value and what it means here.
fn row(ui: &mut Ui, setting: &Setting) {
    let label = label_width(ui);
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width(label);
            Text::new(setting.label).show(ui);
        });
        ui.vertical(|ui| {
            Text::new(setting.value.clone()).role(TypeRole::BodyStrong).show(ui);
            note(ui, setting.about);
            match (setting.here, setting.here.note()) {
                (Here::Refused, Some(text)) => problem(ui, &text),
                (_, Some(text)) => note(ui, &text),
                _ => {}
            }
        });
    });
    ui.add_space(gaps(ui).inline);
}

/// One option per line, quoted so the text can be pasted into a shell.
fn shell(argv: &[String]) -> String {
    let mut line = String::new();
    for arg in argv {
        if !line.is_empty() {
            line.push_str(if arg.starts_with('-') { " \\\n  " } else { " " });
        }
        if !arg.is_empty() && arg.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,@+".contains(c)) {
            line.push_str(arg);
        } else {
            line.push_str(&format!("'{}'", arg.replace('\'', "'\\''")));
        }
    }
    line
}

impl Raw {
    pub fn new(manager: &Manager, id: MachineId) -> Result<Self, String> {
        let disk = manager.get(id).map_err(|e| e.to_string())?.disk.is_some();
        // A disk of Apple's framework or of Hyper-V starts without QEMU, so it has no command to preview. For
        // any other disk the engine gives the command, or why there is none, such as a host that never runs QEMU.
        // The preview inspects the disk once here, never on the frame loop.
        let native = manager.disk_engine(id).is_some_and(|engine| engine != boxcraft_engine::DiskEngine::Qemu);
        let qemu = (disk && !native).then(|| manager.qemu_preview(id).map(|argv| shell(&argv)));
        Self::with_preview(manager, id, qemu)
    }

    pub fn for_settings(manager: &Manager, id: MachineId) -> Result<Self, String> {
        Self::with_preview(manager, id, None)
    }

    fn with_preview(manager: &Manager, id: MachineId, qemu: Option<Result<String, String>>) -> Result<Self, String> {
        let saved = manager.raw_config(id)?;
        Ok(Self {
            text: saved.clone(),
            checked: saved.clone(),
            checked_running: None,
            saved,
            draft: None,
            refusal: None,
            error: String::new(),
            qemu,
            runner: manager.runner(id),
            cpu_report: cached_cpu_models(),
            cpu_probe: None,
        })
    }

    pub(super) fn edited(&self) -> bool {
        self.text != self.saved
    }

    fn poll_cpu_report(&mut self, ctx: &egui::Context, needs_probe: bool) {
        if let Some(rx) = &self.cpu_probe {
            match rx.try_recv() {
                Ok(report) => {
                    self.cpu_report = Some(report);
                    self.cpu_probe = None;
                    if self.draft.is_some() {
                        self.checked.clear();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.cpu_probe = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if needs_probe && self.cpu_report.is_none() && self.cpu_probe.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let wake = ctx.clone();
            self.cpu_probe = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(boxcraft_engine::cpu_models());
                wake.request_repaint();
            });
        }
    }

    /// Ask the engine again when the draft or the observed guest state changes, never every frame.
    fn check(&mut self, manager: &Manager, id: MachineId, running: bool) {
        self.check_on_change(running, |text| manager.check_raw_config(id, text));
    }

    fn check_on_change(&mut self, running: bool, validate: impl FnOnce(&str) -> Result<Machine, Refusal>) {
        if self.text == self.checked && self.checked_running == Some(running) {
            return;
        }
        self.checked.clone_from(&self.text);
        self.checked_running = Some(running);
        self.error.clear();
        (self.draft, self.refusal) = if !self.edited() {
            (None, None)
        } else {
            match validate(&self.text) {
                Ok(edited) => {
                    (Some(describe_for_with_cpu_report(&edited, self.runner, self.cpu_report.as_ref())), None)
                }
                Err(refusal) => (None, Some(refusal)),
            }
        };
    }

    pub fn show(&mut self, ui: &mut Ui, manager: &Manager, machine: &Machine) -> Response {
        let needs_probe = machine.config.processor.mitigations
            || matches!(machine.config.processor.model, CpuModel::HostModel | CpuModel::Named(_));
        self.poll_cpu_report(ui.ctx(), needs_probe);
        let shown = describe_for_with_cpu_report(machine, self.runner, self.cpu_report.as_ref());
        let forwarding = manager.forwarding(machine.id).is_ok();
        let remote = manager.remote_display_offered(machine.id).is_ok();
        let mut result = Response::None;
        heading(ui, &format!("Configuration   ·   {}", machine.config.name));
        caption(
            ui,
            "Everything BoxCraft has saved for this machine, in plain words. Each group has a button that opens the place to change it.",
        );
        ui.add_space(gaps(ui).stack);
        // The Done button stays in view under the list.
        let list = (ui.available_height() - 44.).max(120.);
        craft_ui::layout_components::Stack::new()
            .fill_width()
            .room_height(list)
            .scroll(craft_ui::contract::Scroll::vertical())
            .show(ui, |ui, _| {
                let rows = |ui: &mut Ui, place: Place, here: bool| {
                    for setting in shown.iter().filter(|s| s.place == place && used_here(s) == here) {
                        row(ui, setting);
                    }
                };
                let any = |place: Place, here: bool| shown.iter().any(|s| s.place == place && used_here(s) == here);
                for (place, title, button) in GROUPS {
                    if !any(place, true) {
                        continue;
                    }
                    let label = label_width(ui);
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width(label);
                            Text::new(title).role(TypeRole::Title).show(ui);
                        });
                        let open = Button::new(button).icon(IconId::new("settings")).variant(Variant::SECONDARY);
                        if open.show(ui).clicked() {
                            result = Response::Open(place);
                        }
                    });
                    ui.add_space(gaps(ui).inline);
                    rows(ui, place, true);
                    ui.add_space(space(ui).inset.page_gap);
                }
                title(ui, "Connections and snapshots");
                for place in [Place::Forwarding, Place::Shares, Place::RemoteDisplay, Place::Snapshots] {
                    if !any(place, true) {
                        continue;
                    }
                    rows(ui, place, true);
                    if let Some(button) = own_page(place, machine.disk.is_some(), forwarding, remote) {
                        let label = label_width(ui);
                        ui.horizontal(|ui| {
                            // Under the value, where the row's own text is.
                            ui.add_space(label + ui.spacing().item_spacing.x);
                            if Button::new(button).variant(Variant::SECONDARY).show(ui).clicked() {
                                result = Response::Open(place);
                            }
                        });
                        ui.add_space(gaps(ui).stack);
                    }
                }
                caption(
                    ui,
                    // Linux and a Mac take them by itself before a start from a QEMU disk. Windows keeps the page.
                    if DISK_COPY_HOST {
                        "Automatic snapshots are set on the Snapshots page, from the Machine menu."
                    } else if APPLE_MANAGED_HOST {
                        "For a disk QEMU runs, automatic snapshots are set on the Snapshots page, from the Machine menu. The saved number is kept."
                    } else {
                        "This computer cannot take snapshots. The saved number is kept for one that can."
                    },
                );
                ui.add_space(space(ui).inset.page_gap);
                if shown.iter().any(|setting| !used_here(setting)) {
                    title(ui, "Kept for Linux computers");
                    caption(
                        ui,
                        "BoxCraft on a Linux computer uses these settings. For this machine, this computer keeps them as saved and does not read them.",
                    );
                    ui.add_space(gaps(ui).inline);
                    for place in GROUPS.map(|group| group.0).into_iter().chain([Place::Forwarding, Place::RemoteDisplay]) {
                        rows(ui, place, false);
                    }
                    ui.add_space(space(ui).inset.page_gap);
                }
                title(ui, "Identity");
                rows(ui, Place::Fixed, true);
                caption(ui, "BoxCraft sets these once. They cannot be changed.");
                ui.add_space(space(ui).inset.page_gap);
                if let Some(qemu) = &self.qemu {
                    Divider::horizontal().show(ui);
                    section(ui, "QEMU command (preview, read-only)");
                    caption(
                        ui,
                        "What BoxCraft would run for a start from disk with the saved definition, in the machine's disk \
                         folder. Installer media and passthrough devices are not included, and \
                         SESSION stands for a token chosen at each start. Host checks can still refuse a start.",
                    );
                    match qemu {
                        Ok(line) => {
                            SelectableText::new("QEMU command preview", line).mono().multiline().show(ui);
                        }
                        Err(reason) => caption(ui, &format!("No preview. {reason}")),
                    }
                }
            });
        Divider::horizontal().show(ui);
        if Button::new("Done").show(ui).clicked() {
            result = Response::Back;
        }
        result
    }

    /// Render the same engine-validated JSON editor inline, without another settings pane.
    pub fn show_json(
        &mut self,
        ui: &mut Ui,
        manager: &Manager,
        id: MachineId,
        form_clean: bool,
        running: bool,
    ) -> Option<String> {
        let machine = manager.get(id).ok()?;
        caption(
            ui,
            "This is the saved machine definition. The ID, disks, creation time and shared folders cannot change here.",
        );
        caption(
            ui,
            "Hardware and network edits take effect at the next start. While the guest runs, only settings that can change live may be saved.",
        );
        ui.add_space(gaps(ui).stack);
        TextField::new("Machine definition (JSON)", Bind::bound(&mut self.text))
            .mono()
            .lines(14)
            .max_lines(14)
            .tab_inserts(true)
            .limit(65_536)
            .sizing(Sizing::FillWidth)
            .show(ui);
        self.poll_cpu_report(ui.ctx(), true);
        self.check(manager, id, running);
        let saved = describe_for_with_cpu_report(machine, self.runner, self.cpu_report.as_ref());
        let changed = self.draft.as_ref().map_or_else(Vec::new, |draft| changes(&saved, draft));
        let edited = self.text != self.saved;
        if !form_clean {
            problem(
                ui,
                "Other Settings tabs have unsaved changes. Undo those changes to save JSON, or copy and discard the JSON draft before saving the other settings.",
            );
        }
        if let Some(refusal) = &self.refusal {
            let setting = refusal.setting.as_deref().and_then(|path| saved.iter().find(|setting| setting.holds(path)));
            if let Some(setting) = setting {
                problem(ui, &format!("{}: {}", setting.label, refusal.message));
            } else {
                problem(ui, &refusal.message);
            }
        } else if !self.error.is_empty() {
            problem(ui, &self.error);
        } else if !changed.is_empty() {
            Text::new("Saving will change:").show(ui);
            for (label, was, now) in &changed {
                Text::new(format!("{label}: {was} → {now}")).show(ui);
            }
        } else if edited {
            caption(ui, "The edited JSON means the same as the saved settings.");
        }
        ui.horizontal_wrapped(|ui| {
            let edited = self.text != self.saved;
            let save = Button::new("Save JSON").icon(IconId::new("check")).variant(Variant::PRIMARY);
            if save.enabled(form_clean && edited && self.refusal.is_none()).show(ui).clicked() {
                return Some(self.text.clone());
            }
            if Button::new("Discard JSON changes").enabled(edited).show(ui).clicked() {
                self.text.clone_from(&self.saved);
            }
            None
        })
        .inner
    }

    pub fn save(&self, manager: &mut Manager, id: MachineId, json: &str) -> Result<(), String> {
        if manager.raw_config(id)? != self.saved {
            return Err(
                "The saved definition changed while this tab was open. Reopen Settings before editing it again.".into(),
            );
        }
        manager.set_raw_config(id, json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_engine::{Definition, describe_for};

    #[test]
    fn a_raw_tab_refuses_to_overwrite_a_definition_that_changed_since_it_opened() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), memory_mib: 512, ..Default::default() }).unwrap();
        let raw = Raw::for_settings(&manager, id).unwrap();
        let draft = raw.saved.replace("Lab", "Raw draft");
        let mut saved = manager.get(id).unwrap().config.clone();
        saved.name = "Saved later".into();
        manager.update(id, saved).unwrap();
        assert!(raw.save(&mut manager, id, &draft).is_err());
        assert_eq!(manager.get(id).unwrap().config.name, "Saved later");
    }

    #[test]
    fn settings_review_rechecks_unchanged_json_on_guest_state_changes_only() {
        let folder = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(folder.path().join("lab.json"))).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), memory_mib: 512, ..Default::default() }).unwrap();
        let mut raw = Raw::for_settings(&manager, id).unwrap();
        raw.text = raw.saved.replace("Lab", "JSON draft");
        raw.check_on_change(true, |_| Err(Refusal { message: "Guest running".into(), setting: None }));
        assert!(raw.refusal.is_some());
        raw.check_on_change(true, |_| panic!("the same running state and draft are already checked"));
        raw.check_on_change(false, |text| manager.check_raw_config(id, text));
        assert!(raw.refusal.is_none() && raw.draft.is_some(), "a stopped guest allows the unchanged draft");
        raw.check_on_change(false, |_| panic!("the same stopped state and draft are already checked"));
        raw.check_on_change(true, |_| Err(Refusal { message: "Guest running".into(), setting: None }));
        assert!(raw.refusal.is_some() && raw.draft.is_none());
    }

    #[test]
    fn preview_quotes_arguments_that_a_shell_would_split() {
        let argv = ["qemu", "-m", "64M", "-blockdev", "{\"a\":\"it's\"}", "-name", ""].map(String::from);
        assert_eq!(shell(&argv), "qemu \\\n  -m 64M \\\n  -blockdev '{\"a\":\"it'\\''s\"}' \\\n  -name ''");
    }

    #[test]
    fn edited_json_is_shown_in_plain_words_before_it_is_saved_and_a_refusal_keeps_the_saved_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        let mut page = Raw::new(&manager, id).unwrap();
        let saved = describe_for(manager.get(id).unwrap(), manager.runner(id));
        page.check(&manager, id, false);
        assert!(page.draft.is_none() && page.refusal.is_none(), "an untouched page shows the saved settings");

        page.text = page.saved.replace("\"cpus\": 1", "\"cpus\": 2").replace("\"nat\"", "\"disconnected\"");
        page.check(&manager, id, false);
        let draft = page.draft.as_deref().expect("a valid edit is described");
        assert_eq!(changes(&saved, draft), [("Virtual CPUs", "1", "2"), ("Network", "NAT", "Disconnected")]);
        assert_eq!(manager.get(id).unwrap().config.cpus, 1, "describing an edit saves nothing");

        page.text = page.saved.replace("\"cpus\": 1", "\"cpus\": 0");
        page.check(&manager, id, false);
        assert!(page.draft.is_none(), "a refused edit is never shown as the machine's settings");
        let refusal = page.refusal.as_ref().expect("the refusal");
        let about: Vec<_> = saved.iter().filter(|s| refusal.setting.as_deref().is_some_and(|p| s.holds(p))).collect();
        assert_eq!(about.len(), 1, "the problem is shown beside one setting");
        assert_eq!(about[0].label, "Virtual CPUs");

        // Different spacing is the same definition: nothing to save, and nothing marked as changed.
        page.text = page.saved.replace("  ", " ");
        page.check(&manager, id, false);
        assert!(changes(&saved, page.draft.as_deref().expect("still valid")).is_empty());
        page.text.clone_from(&page.saved);
        page.check(&manager, id, false);
        assert!(page.draft.is_none() && page.refusal.is_none());
    }
}
