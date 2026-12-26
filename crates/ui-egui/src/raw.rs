//! One machine's configuration in plain words, grouped by the place that changes each setting. The
//! definition as JSON is under Advanced. The engine describes, validates and saves it.
use super::*;
use crate::drives::Response;
use boxcraft_engine::{Here, Place, Refusal, Runner, Setting, describe_for};
use craft_ui::text::SelectableText;

pub(super) struct Raw {
    /// The JSON as edited under Advanced.
    text: String,
    /// The JSON of the saved definition.
    saved: String,
    /// The text the engine last checked.
    checked: String,
    /// The edited definition in plain words, once the engine accepts it.
    draft: Option<Vec<Setting>>,
    /// Why the engine refuses the edited definition.
    refusal: Option<Refusal>,
    /// Why a save failed after the definition passed its checks.
    pub error: String,
    advanced: bool,
    /// The start command for the saved definition, or why there is none.
    qemu: Option<Result<String, String>>,
    /// What runs this machine here, found once: it decides which settings this computer reads.
    runner: Runner,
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

/// One setting: its label, its value, what it means, and what is wrong with the edited JSON when it is about this one.
fn row(ui: &mut Ui, setting: &Setting, was: Option<&str>, refusal: Option<&Refusal>) {
    let label = label_width(ui);
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width(label);
            Text::new(setting.label).show(ui);
        });
        ui.vertical(|ui| {
            ui.horizontal_wrapped(|ui| {
                Text::new(setting.value.clone()).role(TypeRole::BodyStrong).show(ui);
                if was.is_some() {
                    Badge::new("Not saved yet").show(ui);
                }
            });
            if let Some(was) = was {
                note(ui, &format!("Saved: {was}"));
            }
            note(ui, setting.about);
            match (setting.here, setting.here.note()) {
                (Here::Refused, Some(text)) => problem(ui, &text),
                (_, Some(text)) => note(ui, &text),
                _ => {}
            }
            if let Some(refusal) = refusal.filter(|r| r.setting.as_deref().is_some_and(|path| setting.holds(path))) {
                problem(ui, &refusal.message);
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
        let saved = manager.raw_config(id)?;
        Ok(Self {
            text: saved.clone(),
            checked: saved.clone(),
            saved,
            draft: None,
            refusal: None,
            error: String::new(),
            advanced: false,
            qemu,
            runner: manager.runner(id),
        })
    }

    /// Ask the engine about the edited JSON, once per edit and never per frame.
    fn check(&mut self, manager: &Manager, id: MachineId) {
        if self.text == self.checked {
            return;
        }
        self.checked.clone_from(&self.text);
        self.error.clear();
        (self.draft, self.refusal) = match manager.check_raw_config(id, &self.text) {
            _ if self.text == self.saved => (None, None),
            Ok(edited) => (Some(describe_for(&edited, self.runner)), None),
            Err(refusal) => (None, Some(refusal)),
        };
    }

    pub fn show(&mut self, ui: &mut Ui, manager: &Manager, machine: &Machine) -> Response {
        self.check(manager, machine.id);
        let saved = describe_for(machine, self.runner);
        let shown = self.draft.as_ref().unwrap_or(&saved);
        let changed = changes(&saved, shown);
        let edited = self.text != self.saved;
        let forwarding = manager.forwarding(machine.id).is_ok();
        let remote = manager.remote_display_offered(machine.id).is_ok();
        let mut result = Response::None;
        heading(ui, &format!("Configuration   ·   {}", machine.config.name));
        caption(
            ui,
            "Everything BoxCraft has saved for this machine, in plain words. Each group has a button that opens the place to change it.",
        );
        if edited {
            ui.horizontal_wrapped(|ui| {
                Icon::new(IconId::new("warning").into()).show(ui);
                Text::new(match (&self.refusal, changed.len()) {
                    (Some(_), _) => {
                        "The JSON under Advanced has a problem, so this page shows the saved settings.".to_owned()
                    }
                    (None, 1) => "Showing 1 change from the JSON under Advanced. It is not saved yet.".to_owned(),
                    (None, count) => {
                        format!("Showing {count} changes from the JSON under Advanced. They are not saved yet.")
                    }
                })
                .show(ui);
            });
        }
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
                        let was = changed.iter().find(|(label, ..)| *label == setting.label).map(|(_, was, _)| *was);
                        row(ui, setting, was, self.refusal.as_ref());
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
                        // Settings would open on the saved values, not on the edited JSON.
                        let open = Button::new(button).icon(IconId::new("settings")).variant(Variant::SECONDARY);
                        if open.enabled(!edited).show(ui).clicked() {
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
                            if Button::new(button).variant(Variant::SECONDARY).enabled(!edited).show(ui).clicked() {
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
                        "BoxCraft on a Linux computer uses these settings. For this machine, this computer keeps them as saved and does not read them. They can be changed under Advanced.",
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
                Section::new("Advanced: edit as JSON").id_salt("advanced-json").open(Bind::bound(&mut self.advanced)).show(
                    ui,
                    |ui, _| {
                        caption(
                            ui,
                            "The same settings as this machine's entry in the BoxCraft library. Saving applies the same checks as Settings. The ID, the disk entry, data disks, the creation time and shared folders cannot be changed here, and an attached disk fixes capacity, architecture and firmware.",
                        );
                        ui.add_space(gaps(ui).inline);
                        TextField::new("Machine definition (JSON)", Bind::bound(&mut self.text))
                            .mono()
                            .lines(14)
                            .max_lines(14)
                            .tab_inserts(true)
                            .limit(65_536)
                            .sizing(Sizing::FillWidth)
                            .show(ui);
                        if let Some(refusal) = &self.refusal {
                            problem(ui, &refusal.message);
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
                            let save = Button::new("Save JSON").icon(IconId::new("check")).variant(Variant::PRIMARY);
                            if save.enabled(edited && self.refusal.is_none()).show(ui).clicked() {
                                result = Response::SaveRaw(self.text.clone());
                            }
                            if Button::new("Discard JSON changes").enabled(edited).show(ui).clicked() {
                                self.text.clone_from(&self.saved);
                            }
                        });
                        if let Some(qemu) = &self.qemu {
                            Divider::horizontal().show(ui);
                            section(ui, "QEMU command (preview, read-only)");
                            caption(
                                ui,
                                "What BoxCraft would run for a start from disk with the saved definition, in the machine's disk \
                                 folder. Unsaved edits above, installer media and passthrough devices are not included, and \
                                 SESSION stands for a token chosen at each start. Host checks can still refuse a start.",
                            );
                            match qemu {
                                Ok(line) => {
                                    SelectableText::new("QEMU command preview", line).mono().multiline().show(ui);
                                }
                                Err(reason) => caption(ui, &format!("No preview. {reason}")),
                            }
                        }
                    },
                );
            });
        Divider::horizontal().show(ui);
        if Button::new("Done").show(ui).clicked() {
            result = Response::Back;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_engine::Definition;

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
        page.check(&manager, id);
        assert!(page.draft.is_none() && page.refusal.is_none(), "an untouched page shows the saved settings");

        page.text = page.saved.replace("\"cpus\": 1", "\"cpus\": 2").replace("\"nat\"", "\"disconnected\"");
        page.check(&manager, id);
        let draft = page.draft.as_deref().expect("a valid edit is described");
        assert_eq!(changes(&saved, draft), [("Virtual CPUs", "1", "2"), ("Network", "NAT", "Disconnected")]);
        assert_eq!(manager.get(id).unwrap().config.cpus, 1, "describing an edit saves nothing");

        page.text = page.saved.replace("\"cpus\": 1", "\"cpus\": 0");
        page.check(&manager, id);
        assert!(page.draft.is_none(), "a refused edit is never shown as the machine's settings");
        let refusal = page.refusal.as_ref().expect("the refusal");
        let about: Vec<_> = saved.iter().filter(|s| refusal.setting.as_deref().is_some_and(|p| s.holds(p))).collect();
        assert_eq!(about.len(), 1, "the problem is shown beside one setting");
        assert_eq!(about[0].label, "Virtual CPUs");

        // Different spacing is the same definition: nothing to save, and nothing marked as changed.
        page.text = page.saved.replace("  ", " ");
        page.check(&manager, id);
        assert!(changes(&saved, page.draft.as_deref().expect("still valid")).is_empty());
        page.text.clone_from(&page.saved);
        page.check(&manager, id);
        assert!(page.draft.is_none() && page.refusal.is_none());
    }
}
