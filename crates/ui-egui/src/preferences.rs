//! The BoxCraft preferences page: what holds for every machine and library of this user. The values,
//! their limits and the file belong to the engine, so `boxcraft-cli preferences` shows and changes the
//! same ones. A change is saved as it is made.
use super::{Desktop, Pick, action, caption, gaps, heading, section};
use boxcraft_engine::{
    ConsoleReleaseShortcut, ConsoleScaling, Control, Definition, Manager, Network, OnClose, PreferenceStore,
    Preferences,
};
use craft_dialogs::FileDialog;
use craft_theme::Variant;
use craft_theme::variant::Tone;
use craft_ui::buttons::Button;
use craft_ui::choice::{Checkbox, Segmented};
use craft_ui::contract::{Bind, Entry, FieldLayout, Props as _, Show as _, ShowContainer as _, Sizing};
use craft_ui::display::{Divider, Text};
use craft_ui::form::{Field, FieldGroup, Help};
use craft_ui::notices::Notice;
use craft_ui::runtime::access::{Politeness, announce};
use craft_ui::text::TextField;
use egui::Ui;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Category {
    #[default]
    General,
    NewMachines,
    RunningGuests,
}

pub(super) struct Panel {
    store: PreferenceStore,
    /// Isolated default library inside the nightly profile root, when running as Nightly.
    default_library: Option<PathBuf>,
    /// Stable BoxCraft roots that a nightly profile must never open or save in preferences.
    forbidden_roots: Vec<PathBuf>,
    /// The page shows in place of the selected machine.
    pub(super) open: bool,
    category: Category,
    /// The hardware numbers as typed. A number that is refused stays here and is not saved.
    typed: [String; 3],
    /// Why what the page holds now is not saved: a number out of range, until it is typed again.
    problem: String,
    /// The hardware field `problem` is about, shown under that field rather than at the top of the page.
    field: Option<usize>,
    /// Why the last library choice was not taken. It stays until another change is made.
    refused: String,
    confirm_restore: bool,
}

impl Panel {
    pub(super) fn new(store: PreferenceStore) -> Self {
        Self::new_with_profile(store, None, Vec::new())
    }

    pub(super) fn new_with_profile(
        store: PreferenceStore,
        default_library: Option<PathBuf>,
        forbidden_roots: Vec<PathBuf>,
    ) -> Self {
        let mut panel = Self {
            store,
            default_library,
            forbidden_roots,
            open: false,
            category: Category::default(),
            typed: Default::default(),
            problem: String::new(),
            field: None,
            refused: String::new(),
            confirm_restore: false,
        };
        panel.retype();
        panel
    }

    pub(super) fn get(&self) -> &Preferences {
        self.store.get()
    }

    /// Show the saved hardware numbers in their fields again.
    fn retype(&mut self) {
        let new = &self.store.get().new_machines;
        self.typed = [new.cpus.to_string(), new.memory_mib.to_string(), new.disk_gib.to_string()];
    }

    fn show(&mut self) {
        self.open = true;
        self.confirm_restore = false;
        self.problem.clear();
        self.field = None;
        self.refused.clear();
        self.retype();
    }

    /// Save `next` when it differs. A refusal is shown on the page and changes nothing.
    fn apply(&mut self, next: Result<Preferences, String>) -> bool {
        // Nothing is written, and no file is made, until a value differs.
        let saved = next.and_then(|next| {
            if next == *self.store.get() {
                return Ok(false);
            }
            self.store.replace(next).map(|()| true)
        });
        match saved {
            Ok(changed) => {
                self.problem.clear();
                if changed {
                    self.refused.clear();
                }
                changed
            }
            Err(problem) => {
                self.problem = problem;
                false
            }
        }
    }
}

/// Resolves the existing prefix of `path` so symlink or `..` segments targeting a forbidden root are detected.
fn resolve_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut suffix = Vec::new();
    let mut cursor = path;
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(mut canonical) = std::fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                canonical.push(part);
            }
            return canonical;
        }
        cursor = parent;
    }
    path.to_path_buf()
}

fn normalize_for_overlap(path: &Path) -> PathBuf {
    let resolved = resolve_existing_prefix(path);
    #[cfg(target_os = "windows")]
    {
        let raw = resolved.to_string_lossy();
        let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            rest.to_owned()
        } else {
            raw.into_owned()
        };
        PathBuf::from(stripped.to_lowercase())
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from(resolved.to_string_lossy().to_lowercase())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        resolved
    }
}

/// Whether `path` overlaps any directory in `forbidden_roots`.
pub fn path_overlaps_any(path: &Path, forbidden_roots: &[PathBuf]) -> bool {
    let candidate = normalize_for_overlap(path);
    forbidden_roots.iter().filter(|root| !root.as_os_str().is_empty()).any(|root| {
        let forbidden = normalize_for_overlap(root);
        candidate.starts_with(&forbidden) || forbidden.starts_with(&candidate)
    })
}

/// The library the desktop opens: the one named on the command line, else the one chosen in the
/// preferences, else the per-user default. A chosen library that cannot be opened must not keep the
/// window from opening, so the default opens instead and the returned note says why.
pub fn open_library(
    named: Option<PathBuf>,
    preferences: &Preferences,
) -> Result<(Manager, Option<String>), boxcraft_engine::Error> {
    open_library_for_profile(named, preferences, None, &[])
}

/// Like [`open_library`], using `default_library` as the fallback when provided and refusing any
/// path that overlaps `forbidden_roots` (for isolated nightly builds).
pub fn open_library_for_profile(
    named: Option<PathBuf>,
    preferences: &Preferences,
    default_library: Option<PathBuf>,
    forbidden_roots: &[PathBuf],
) -> Result<(Manager, Option<String>), boxcraft_engine::Error> {
    if let Some(ref path) = named
        && path_overlaps_any(path, forbidden_roots)
    {
        return Err(boxcraft_engine::Error::ManagedDisk(format!(
            "BoxCraft Nightly refused to open a stable library path: {}",
            path.display()
        )));
    }
    let (path, note) = library_to_open(named, preferences, default_library, forbidden_roots);
    Ok((Manager::open(path)?, note))
}

/// Which library [`open_library_for_profile`] opens, `default_library` (or `None` for the stable
/// per-user default), and the note when that is a fallback.
fn library_to_open(
    named: Option<PathBuf>,
    preferences: &Preferences,
    default_library: Option<PathBuf>,
    forbidden_roots: &[PathBuf],
) -> (Option<PathBuf>, Option<String>) {
    match (named, preferences.library()) {
        (Some(path), _) => (Some(path), None),
        (None, None) => (default_library, None),
        (None, Some(chosen)) if path_overlaps_any(&chosen, forbidden_roots) => (
            default_library,
            Some(format!(
                "The library chosen in the preferences ({}) is inside a stable BoxCraft folder, so the nightly library is open instead.",
                chosen.display()
            )),
        ),
        (None, Some(chosen)) => match boxcraft_engine::library_choice(&chosen) {
            Ok(()) => (Some(chosen), None),
            Err(why) => (
                default_library,
                Some(format!(
                    "The library chosen in the preferences was not opened, so the default library is open. {why}"
                )),
            ),
        },
    }
}

impl Desktop {
    /// What the preferences ask of a start: say what their load found, with `note`, and check for an update.
    pub(super) fn start_with_preferences(&mut self, note: Option<String>) {
        let mut notes: Vec<_> = note.into_iter().chain(self.preferences.store.notes().iter().cloned()).collect();
        if self.nightly.as_ref().is_some_and(|n| n.previous_unclean) {
            notes.push("Previous BoxCraft Nightly session ended unexpectedly.".to_owned());
        }
        if !notes.is_empty() {
            self.message = notes.join("  ");
        }
        // The one contact BoxCraft makes without being asked each time, and only when this is on.
        if self.nightly.is_none() && self.preferences.get().updates.check_at_start {
            self.updates.check_at_start();
        }
    }

    /// What a new machine starts with: the preferences, with a disk this library's volume cannot hold put
    /// back to one it can, which the status line says.
    pub(super) fn new_machine(&mut self) -> Definition {
        let (new, note) = self.preferences.get().new_machine_in(&self.manager);
        if let Some(note) = note {
            self.message = note;
        }
        new
    }

    pub(super) fn open_preferences(&mut self) {
        self.preferences.show();
    }

    /// Hand every console in this window what the preferences say about input and questions.
    pub(super) fn apply_console_rules(&mut self) {
        let preferences = self.preferences.get();
        let rules = crate::console::Rules {
            click_captures: preferences.console.capture_on_click,
            release_shortcut: preferences.console.release_shortcut,
            ask_before_reset: preferences.asks_before(&Control::Reset),
            ask_before_power_off: preferences.asks_before(&Control::PowerOff),
        };
        for running in self.session.iter_mut().chain(&mut self.parked) {
            running.rules = rules;
            running.idle_pause_minutes =
                self.manager.get(running.id).ok().and_then(|machine| machine.config.idle_pause_minutes);
        }
    }

    /// Reset or cut the power of the selected background guest: after its question, or at once when the
    /// preferences turned that question off.
    pub(super) fn power_request(&mut self, control: Control) {
        if self.preferences.get().asks_before(&control) {
            self.confirm_power = Some(control);
        } else if let Some(id) = self.selection {
            self.begin(id, crate::drives::Request::Power(control));
        }
    }

    /// A library file was chosen on the preferences page. It opens at the next start.
    pub(super) fn choose_library(&mut self, path: &Path) {
        if path_overlaps_any(path, &self.preferences.forbidden_roots) {
            self.preferences.refused = "Nightly builds cannot open a stable BoxCraft library.".to_owned();
            return;
        }
        match self.preferences.get().with("library.path", path.to_string_lossy().into_owned().into()) {
            Ok(next) => {
                if self.preferences.apply(Ok(next)) {
                    self.message = format!("{} opens the next time BoxCraft starts.", path.display());
                }
            }
            Err(why) => self.preferences.refused = why,
        }
    }

    pub(super) fn preferences_page(&mut self, ui: &mut Ui) {
        heading(ui, if self.nightly.is_some() { "BoxCraft Nightly preferences" } else { "BoxCraft preferences" });
        caption(
            ui,
            "For every machine and library you use on this computer. A machine's own choices are in its Settings. A change is saved as you make it.",
        );
        ui.add_space(gaps(ui).item);
        for note in self.preferences.store.notes() {
            Notice::new(Tone::Warn, note.clone()).show(ui);
        }
        // A refused hardware number is shown under its own field.
        let general = if self.preferences.field.is_none() { self.preferences.problem.as_str() } else { "" };
        for problem in [general, self.preferences.refused.as_str()] {
            if !problem.is_empty() {
                Notice::new(Tone::Bad, format!("Not changed. {problem}")).announce(Politeness::Assertive).show(ui);
            }
        }
        let current = self.preferences.get().clone();
        let mut draft = current.clone();
        let (mut back, mut restore, mut reveal, mut pick) = (false, false, false, None);
        ui.horizontal_wrapped(|ui| {
            back = action(ui, "Back", "arrow_left_fixed", Variant::SECONDARY);
            if self.preferences.confirm_restore {
                Text::new("Put every preference back to its default?").show(ui);
                restore = action(ui, "Restore defaults", "refresh", Variant::DANGER);
                if Button::new("Cancel").show(ui).clicked() {
                    self.preferences.confirm_restore = false;
                }
            } else if Button::new("Restore defaults…")
                .variant(Variant::SECONDARY)
                .enabled(current != Preferences::default())
                .show(ui)
                .clicked()
            {
                self.preferences.confirm_restore = true;
            }
        });
        ui.add_space(gaps(ui).item);
        let categories = [
            Entry::new(Category::General, "General"),
            Entry::new(Category::NewMachines, "New machines"),
            Entry::new(Category::RunningGuests, "Running guests"),
        ];
        Segmented::new("Preferences category", Bind::bound(&mut self.preferences.category), &categories).show(ui);
        Divider::horizontal().show(ui);
        ui.add_space(gaps(ui).item);
        match self.preferences.category {
            Category::General => {
                section(ui, "Updates");
                if self.nightly.is_some() {
                    caption(
                        ui,
                        "Update checks and self-updates are disabled in BoxCraft Nightly so it never reads or changes stable update pins.",
                    );
                } else {
                    Checkbox::new(Bind::bound(&mut draft.updates.check_at_start))
                        .label("Check for updates when BoxCraft starts")
                        .show(ui);
                    caption(
                        ui,
                        "Off by default: BoxCraft contacts no service unless you ask. With this on, every start asks GitHub for the newest release and says nothing unless there is one. Help → Check for Updates… works either way.",
                    );
                }
                ui.add_space(gaps(ui).section);
                section(ui, "Machine settings");
                Checkbox::new(Bind::bound(&mut draft.machine_settings.show_raw))
                    .label("Show the Raw tab in machine settings")
                    .show(ui);
                ui.add_space(gaps(ui).section);
                section(ui, "Library");
                let open_now = self.manager.path().to_owned();
                let readout = |ui: &mut Ui, label: &'static str, path: &Path| {
                    let path = path.display().to_string();
                    Field::new(label).value(path.clone()).show(ui, |ui, _| Text::new(path.clone()).show(ui));
                };
                readout(ui, "Open now", &open_now);
                // Named on the command line, or changed since this window opened.
                let next = current
                    .library()
                    .or_else(|| self.preferences.default_library.clone())
                    .or_else(boxcraft_engine::default_library);
                if let Some(next) = next.filter(|next| *next != open_now) {
                    readout(ui, "At the next start", &next);
                }
                ui.horizontal_wrapped(|ui| {
                    reveal = action(ui, "Reveal", "folder", Variant::SECONDARY);
                    let idle = !self.dialogs.is_open() && self.dialogs.queued() == 0;
                    if Button::new("Open another library…").variant(Variant::SECONDARY).enabled(idle).show(ui).clicked()
                    {
                        pick = Some(
                            FileDialog::open()
                                .title("Choose a BoxCraft library file")
                                .filter("BoxCraft library", &["json"]),
                        );
                    }
                    if Button::new("New library…").variant(Variant::SECONDARY).enabled(idle).show(ui).clicked() {
                        pick = Some(
                            FileDialog::save()
                                .title("Choose where the new library file goes")
                                .file_name("library.boxcraft.json")
                                .filter("BoxCraft library", &["json"]),
                        );
                    }
                    if Button::new("Use the default library")
                        .variant(Variant::SECONDARY)
                        .enabled(!current.library.path.is_empty())
                        .show(ui)
                        .clicked()
                    {
                        draft.library.path.clear();
                    }
                });
                caption(
                    ui,
                    "The library is the file that lists your machines. Their disks are kept in the folder beside it. Another library opens the next time BoxCraft starts, and boxcraft-cli uses it too unless --library names one. Nothing is moved or copied.",
                );
                ui.add_space(gaps(ui).section);
                section(ui, "Preferences file");
                match self.preferences.store.file() {
                    Some(file) => caption(
                        ui,
                        &format!(
                            "{}   ·   boxcraft-cli preferences prints these values, and its set and reset change them.",
                            file.display()
                        ),
                    ),
                    None => {
                        caption(ui, "These preferences are not saved: this window keeps them only while it is open.")
                    }
                }
            }
            Category::NewMachines => {
                section(ui, "Network");
                let modes = [Entry::new(Network::Nat, "NAT"), Entry::new(Network::Disconnected, "Disconnected")];
                Field::new("Network mode")
                    .layout(FieldLayout::Above)
                    .help(Help::Text(
                        "NAT by default: the guest is online through this computer without any setup. Disconnected gives a new machine no network until you choose one in its Settings.".into(),
                    ))
                    .show(ui, |ui, _| {
                        Segmented::new("Network mode", Bind::bound(&mut draft.new_machines.network), &modes).show(ui)
                    });
                ui.add_space(gaps(ui).section);
                section(ui, "Hardware for an installer BoxCraft does not recognise");
                // What is wrong with each number, under its field: a refusal, or a disk the library's volume
                // cannot hold, which is saved and only warned about as Settings does at create.
                let mut below: [Option<Help>; 3] = Default::default();
                if let Some(slot) = below.get_mut(2)
                    && let Some(why) = self.manager.disk_space_shortfall(current.new_machines.disk_gib)
                {
                    *slot = Some(Help::Status(Tone::Warn, why.into()));
                }
                if let Some(slot) = self.preferences.field.and_then(|index| below.get_mut(index)) {
                    *slot = Some(Help::Status(Tone::Bad, format!("Not changed. {}", self.preferences.problem).into()));
                }
                let typed = &mut self.preferences.typed;
                // One label column, so the three fields start at the same place.
                FieldGroup::new("Hardware").show(ui, |ui, _| {
                    for ((label, text), help) in
                        ["Virtual CPUs", "Memory (MiB)", "Disk (GiB)"].into_iter().zip(typed.iter_mut()).zip(&below)
                    {
                        let field = Field::new(label);
                        let field = match help {
                            Some(help) => field.help(help.clone()),
                            None => field,
                        };
                        field.show(ui, |ui, _| {
                            TextField::new(label, Bind::bound(text)).id_salt(label).sizing(Sizing::Fill).show(ui)
                        });
                    }
                });
                caption(
                    ui,
                    "Also used for a machine made with no installer. A recognised installer suggests its own hardware, and you can change all of it before the machine is created.",
                );
            }
            Category::RunningGuests => {
                section(ui, "Closing the window");
                if super::BACKGROUND_HOST {
                    let choices = OnClose::ALL.map(|choice| Entry::new(choice, choice.label()));
                    Field::new("Guests that can run without the window")
                        .layout(FieldLayout::Above)
                        .help(Help::Text(
                            "Ask by default: closing the window asks whether to keep such a guest running or cut its power. Keep running leaves it running in the background without the question. A machine set to keep running in its own Settings always does. A guest that lives in this window still asks, because closing it cuts its power.".into(),
                        ))
                        .show(ui, |ui, _| {
                            Segmented::new(
                                "Guests that can run without the window",
                                Bind::bound(&mut draft.closing.running_guests),
                                &choices,
                            )
                            .show(ui)
                        });
                } else {
                    caption(
                        ui,
                        "On this computer every guest runs inside the window, so closing it always asks before a guest loses power.",
                    );
                }
                ui.add_space(gaps(ui).section);
                section(ui, "Activity overview");
                if cfg!(target_os = "linux") {
                    Checkbox::new(Bind::bound(&mut draft.activity.show_list_cpu))
                        .label("Show CPU graphs in the machine list")
                        .show(ui);
                }
                let choices = boxcraft_engine::ActivityInterval::ALL.map(|choice| Entry::new(choice, choice.label()));
                Field::new("Sample activity every")
                    .layout(FieldLayout::Above)
                    .help(Help::Text("Applies to the activity overview and any CPU graphs in the machine list. Three seconds is the default; a longer interval takes fewer samples.".into()))
                    .show(ui, |ui, _| {
                        Segmented::new("Sample activity every", Bind::bound(&mut draft.activity.interval), &choices).show(ui)
                    });
                ui.add_space(gaps(ui).section);
                section(ui, "Console");
                let choices = ConsoleScaling::ALL.map(|choice| Entry::new(choice, choice.label()));
                Field::new("Fit guest display to the window")
                    .layout(FieldLayout::Above)
                    .help(Help::Text("Always is the default. When the display is not fitted, it shows at actual size. The console's View menu can override the preference for that machine until BoxCraft closes or you change the preference.".into()))
                    .show(ui, |ui, _| {
                        Segmented::new("Fit guest display to the window", Bind::bound(&mut draft.console.scaling), &choices).show(ui)
                    });
                Checkbox::new(Bind::bound(&mut draft.console.capture_on_click))
                    .label("Click the guest display to send it input")
                    .show(ui);
                caption(
                    ui,
                    &crate::commands::host_keys(
                        "On by default. Off: a click on the display does nothing until you press Ctrl+G, so a stray click cannot hand the keyboard and pointer to the guest.",
                    ),
                );
                let choices = ConsoleReleaseShortcut::ALL
                    .map(|choice| Entry::new(choice, crate::commands::host_keys(choice.label())));
                Field::new("Release input shortcut")
                    .layout(FieldLayout::Above)
                    .help(Help::Text("Hold these keys together to take the keyboard and pointer back from the guest, or to return from the serial terminal.".into()))
                    .show(ui, |ui, _| {
                        Segmented::new("Release input shortcut", Bind::bound(&mut draft.console.release_shortcut), &choices).show(ui)
                    });
                ui.add_space(gaps(ui).section);
                section(ui, "Questions");
                Checkbox::new(Bind::bound(&mut draft.confirmations.reset))
                    .label("Ask before resetting a guest")
                    .show(ui);
                Checkbox::new(Bind::bound(&mut draft.confirmations.power_off))
                    .label("Ask before cutting a guest's power")
                    .show(ui);
                caption(
                    ui,
                    "On by default. Both lose the guest's unsaved work, and a power cut can damage its disk. Removing a machine, discarding a saved state and closing the window always ask.",
                );
            }
        }
        // The typed numbers join the draft only when all three read as numbers, so one bad field names itself.
        let typed = self.preferences.typed.clone();
        let saved = [
            current.new_machines.cpus.to_string(),
            current.new_machines.memory_mib.to_string(),
            current.new_machines.disk_gib.to_string(),
        ];
        let mut next = Ok(draft);
        let mut field = None;
        if typed != saved && typed.iter().all(|text| !text.trim().is_empty()) {
            for (index, (key, text)) in
                ["new_machines.cpus", "new_machines.memory_mib", "new_machines.disk_gib"].iter().zip(&typed).enumerate()
            {
                let Ok(draft) = next else { break };
                next = draft.with_text(key, text.trim()).map_err(|why| {
                    field = Some(index);
                    hardware_refusal(key, text.trim(), &why)
                });
            }
        }
        if restore {
            (next, field) = (Ok(Preferences::default()), None);
        }
        let before = self.preferences.problem.clone();
        if self.preferences.apply(next) {
            let show_raw = self.preferences.get().machine_settings.show_raw;
            if show_raw != current.machine_settings.show_raw
                && let Some(editor) = &mut self.editor
            {
                editor.sync_raw_preference(&self.manager, show_raw);
            }
            if restore {
                self.message = "Every preference is back at its default.".into();
            }
        }
        self.preferences.field = if self.preferences.problem.is_empty() { None } else { field };
        // The general notice at the top announces itself. One under a field is read out here, once.
        if self.preferences.field.is_some() && self.preferences.problem != before {
            announce(ui.ctx(), format!("Not changed. {}", self.preferences.problem), Politeness::Assertive);
        }
        if restore {
            self.preferences.confirm_restore = false;
            self.preferences.retype();
        }
        if let Some(dialog) = pick {
            self.dialogs.ask(dialog, Pick::Library);
        }
        if reveal && let Some(folder) = self.manager.path().parent() {
            self.reveal(folder.to_owned());
        }
        if back {
            self.preferences.open = false;
        }
    }
}

/// A refused hardware number in words, without the preference's key: the page names the field already.
fn hardware_refusal(key: &str, text: &str, why: &str) -> String {
    if text.parse::<u64>().is_err() {
        return "Type a whole number.".into();
    }
    let words = why.strip_prefix(key).and_then(|rest| rest.strip_prefix(": ")).unwrap_or(why);
    // The reader's own wording for a number wider than the field holds.
    if words.starts_with("invalid value") {
        return "That number is too large.".into();
    }
    words.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shots::Late;
    use craft_keymap::{Chord, Key, Mods};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::Ordering;

    /// The desktop on a scratch library with one machine, and on a scratch preferences folder holding `config`.
    fn desktop(config: &str) -> (tempfile::TempDir, Rc<RefCell<Late>>, craft_ui::testing::Fixture) {
        let folder = tempfile::tempdir().unwrap();
        let library = folder.path().join("library.json");
        let mut manager = Manager::open(Some(library.clone())).unwrap();
        manager.create(Definition { name: "Lab".into(), memory_mib: 512, ..Default::default() }).unwrap();
        let preferences = folder.path().join("preferences");
        std::fs::create_dir_all(&preferences).unwrap();
        if !config.is_empty() {
            std::fs::write(preferences.join("config.toml"), config).unwrap();
        }
        let app = Rc::new(RefCell::new(Late(None, library, Some(preferences))));
        let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
        fixture.window(egui::vec2(1000., 700.));
        fixture.settle();
        (folder, app, fixture)
    }

    fn click(fixture: &mut craft_ui::testing::Fixture, label: &str) {
        let target = fixture.by_label(label).unwrap_or_else(|| panic!("{label} is not on the page"));
        fixture.click(&target);
        fixture.settle();
    }

    /// The names of the widgets that are switched off, as the walk's accessibility listing marks them.
    fn disabled(fixture: &craft_ui::testing::Fixture) -> Vec<String> {
        let tree = fixture.tree();
        tree.keys()
            .into_iter()
            .filter(|key| tree.is_disabled_key(*key))
            .filter_map(|key| tree.name_of(key).map(str::to_owned))
            .collect()
    }

    #[test]
    fn raw_is_an_opt_in_settings_category_and_does_not_change_the_definition_on_open() {
        for enabled in [false, true] {
            let config = if enabled { "[machine_settings]\nshow_raw = true\n" } else { "" };
            let (folder, app, mut fixture) = desktop(config);
            let path = folder.path().join("library.json");
            let before = std::fs::read(&path).unwrap();
            {
                let mut app = app.borrow_mut();
                let desktop = app.0.as_mut().unwrap();
                desktop.select(Some(desktop.manager.machines()[0].id));
            }
            fixture.settle();
            click(&mut fixture, "Settings");
            assert_eq!(fixture.by_label("Raw").is_some(), enabled);
            if enabled {
                click(&mut fixture, "Raw");
                assert!(fixture.by_label("Machine definition (JSON)").is_some());
                assert!(disabled(&fixture).iter().any(|name| name == "Save JSON"));
            }
            assert_eq!(std::fs::read(path).unwrap(), before);
        }
    }

    fn open_machine_settings(app: &Rc<RefCell<Late>>, fixture: &mut craft_ui::testing::Fixture) {
        {
            let mut app = app.borrow_mut();
            let desktop = app.0.as_mut().unwrap();
            desktop.select(Some(desktop.manager.machines()[0].id));
        }
        fixture.settle();
        click(fixture, "Settings");
    }

    fn replace_raw_text(fixture: &mut craft_ui::testing::Fixture, text: &str) {
        click(fixture, "Machine definition (JSON)");
        fixture.chord(Chord::new(Mods::CMD, Key::A));
        fixture.type_text(text);
        fixture.settle();
    }

    #[test]
    fn settings_review_raw_toggle_refreshes_an_open_editor_without_losing_its_draft() {
        let (_folder, app, mut fixture) = desktop("[new_machines]\nmemory_mib = 512\n");
        fixture.window(egui::vec2(1050., 1000.));
        open_machine_settings(&app, &mut fixture);
        assert!(fixture.by_label("Raw").is_none());
        let toggle = |fixture: &mut craft_ui::testing::Fixture, show: bool| {
            // Open Preferences over this Editor, without driving unrelated shortcut routing.
            app.borrow_mut().0.as_mut().unwrap().open_preferences();
            fixture.settle();
            click(fixture, "Show the Raw tab in machine settings");
            assert_eq!(app.borrow().0.as_ref().unwrap().preferences.get().machine_settings.show_raw, show);
            click(fixture, "Back");
            assert!(!app.borrow().0.as_ref().unwrap().preferences.open);
        };
        toggle(&mut fixture, true);
        click(&mut fixture, "Raw");
        let draft = {
            let app = app.borrow();
            let desktop = app.0.as_ref().unwrap();
            desktop.manager.raw_config(desktop.selection.unwrap()).unwrap().replace("Lab", "JSON draft")
        };
        replace_raw_text(&mut fixture, &draft);
        assert!(!disabled(&fixture).iter().any(|name| name == "Discard JSON changes"));
        toggle(&mut fixture, false);
        assert!(fixture.by_label("Raw").is_none());
        assert!(fixture.by_label("Machine definition (JSON)").is_none());
        toggle(&mut fixture, true);
        click(&mut fixture, "Raw");
        assert!(
            !disabled(&fixture).iter().any(|name| name == "Discard JSON changes"),
            "the draft survived hiding the tab"
        );
    }

    #[test]
    fn settings_review_saving_the_form_cannot_discard_unrelated_json_edits() {
        let (_folder, app, mut fixture) = desktop("[machine_settings]\nshow_raw = true\n");
        fixture.window(egui::vec2(1050., 1000.));
        open_machine_settings(&app, &mut fixture);
        click(&mut fixture, "Name");
        fixture.chord(Chord::new(Mods::CMD, Key::A));
        fixture.type_text("Form draft");
        fixture.settle();
        click(&mut fixture, "Raw");
        let draft = {
            let app = app.borrow();
            let desktop = app.0.as_ref().unwrap();
            desktop.manager.raw_config(desktop.selection.unwrap()).unwrap().replace("Lab", "JSON draft")
        };
        replace_raw_text(&mut fixture, &draft);
        assert!(disabled(&fixture).iter().any(|name| name == "Save JSON"));
        assert!(!disabled(&fixture).iter().any(|name| name == "Discard JSON changes"));
        click(&mut fixture, "General");
        assert!(disabled(&fixture).iter().any(|name| name == "Save changes"));
        click(&mut fixture, "Save changes");
        {
            let app = app.borrow();
            let desktop = app.0.as_ref().unwrap();
            assert!(desktop.editor.is_some(), "the ordinary save cannot close Settings and lose the JSON draft");
            assert_eq!(desktop.manager.machines()[0].config.name, "Lab");
        }
        click(&mut fixture, "Raw");
        assert!(!disabled(&fixture).iter().any(|name| name == "Discard JSON changes"));
        click(&mut fixture, "Discard JSON changes");
        click(&mut fixture, "General");
        click(&mut fixture, "Save changes");
        let app = app.borrow();
        assert_eq!(app.0.as_ref().unwrap().manager.machines()[0].config.name, "Form draft");
    }

    #[test]
    fn settings_review_explicit_default_guest_agent_does_not_block_json_save() {
        let (_folder, app, mut fixture) = desktop("[machine_settings]\nshow_raw = true\n");
        let draft = {
            let mut app = app.borrow_mut();
            let desktop = app.0.as_mut().unwrap();
            let machine = &desktop.manager.machines()[0];
            let id = machine.id;
            let mut config = machine.config.clone();
            config.guest_agent = Some(boxcraft_engine::agent_by_default(&config.guest));
            config.notes = "Notes with trailing newline\n".into();
            desktop.manager.update(id, config).unwrap();
            assert!(desktop.manager.get(id).unwrap().config.guest_agent.is_some());
            desktop.manager.raw_config(id).unwrap().replace("Lab", "JSON draft")
        };
        open_machine_settings(&app, &mut fixture);
        click(&mut fixture, "Raw");
        replace_raw_text(&mut fixture, &draft);
        assert!(fixture.by_label("Save JSON").is_some());
        assert!(!disabled(&fixture).iter().any(|name| name == "Discard JSON changes"));
        assert!(
            !disabled(&fixture).iter().any(|name| name == "Save JSON"),
            "the untouched form does not block JSON save"
        );
    }

    #[test]
    fn settings_review_external_guest_start_refuses_to_discard_pending_non_live_edits() {
        let (_folder, app, mut fixture) = desktop("");
        fixture.window(egui::vec2(1050., 1000.));
        open_machine_settings(&app, &mut fixture);
        click(&mut fixture, "Name");
        fixture.chord(Chord::new(Mods::CMD, Key::A));
        fixture.type_text("Renamed while stopped");
        fixture.settle();
        {
            let mut app = app.borrow_mut();
            let desktop = app.0.as_mut().unwrap();
            let id = desktop.selection.unwrap();
            desktop.background.insert(id);
            desktop.next_probe = Some(std::time::Instant::now() + std::time::Duration::from_secs(3600));
        }
        fixture.settle();
        click(&mut fixture, "Save changes");
        let app = app.borrow();
        let desktop = app.0.as_ref().unwrap();
        assert!(desktop.editor.is_some(), "Settings stays open instead of dropping pending non-live edits");
        assert_eq!(desktop.manager.machines()[0].config.name, "Lab");
        assert!(desktop.message.contains("started while Settings was open"), "{}", desktop.message);
    }

    #[test]
    fn the_machine_buttons_are_off_on_a_page_about_the_whole_library_as_on_the_preferences() {
        let (_folder, app, mut fixture) = desktop("");
        let with = |app: &Rc<RefCell<Late>>, act: &dyn Fn(&mut Desktop)| act(app.borrow_mut().0.as_mut().unwrap());
        with(&app, &|desktop| {
            let id = desktop.manager.machines().first().map(|m| m.id).expect("a machine");
            desktop.select(Some(id));
        });
        fixture.settle();
        assert!(!disabled(&fixture).iter().any(|name| name == "Settings"), "a selected machine has Settings");

        fixture.chord(Chord::new(Mods::CMD, Key::Comma));
        fixture.settle();
        let preferences = disabled(&fixture);
        assert!(preferences.iter().any(|name| name == "Settings"), "{preferences:?}");

        with(&app, &|desktop| {
            desktop.preferences.open = false;
            desktop.open_media_library();
        });
        fixture.settle();
        let media = disabled(&fixture);
        for name in ["Settings", "Start VM"] {
            assert_eq!(preferences.contains(&name.to_owned()), media.contains(&name.to_owned()), "{name}: {media:?}");
        }
        assert!(media.iter().any(|name| name == "Settings"), "{media:?}");
        #[cfg(target_os = "macos")]
        with(&app, &|desktop| assert!(!desktop.choose_native_menu_item("boxcraft.settings")));
    }

    #[test]
    fn a_change_on_the_page_is_saved_at_once_refused_when_out_of_range_and_undone_by_restore_defaults() {
        let (folder, app, mut fixture) = desktop("");
        // This test covers saving, not scrolling. Leave room for the reset question below the other controls.
        fixture.window(egui::vec2(1000., 1000.));
        let file = folder.path().join("preferences").join("config.toml");
        let with = |app: &Rc<RefCell<Late>>, read: &dyn Fn(&mut Desktop)| read(app.borrow_mut().0.as_mut().unwrap());
        // The preferences key opens the page, and looking at it writes nothing.
        fixture.chord(Chord::new(Mods::CMD, Key::Comma));
        fixture.settle();
        with(&app, &|desktop| assert!(desktop.preferences.open));
        assert!(!file.exists());

        // With its question on, a reset waits for the answer.
        with(&app, &|desktop| {
            desktop.power_request(Control::Reset);
            assert_eq!(desktop.confirm_power, Some(Control::Reset));
            desktop.confirm_power = None;
        });
        click(&mut fixture, "Running guests");
        click(&mut fixture, "Ask before resetting a guest");
        with(&app, &|desktop| assert!(!desktop.preferences.get().asks_before(&Control::Reset)));
        assert!(std::fs::read_to_string(&file).unwrap().contains("reset = false"));
        // With it off the request goes out, and a power cut still asks.
        with(&app, &|desktop| {
            desktop.power_request(Control::Reset);
            assert_eq!(desktop.confirm_power, None);
            assert!(desktop.busy(), "the reset was not sent");
            desktop.power_request(Control::PowerOff);
            assert_eq!(desktop.confirm_power, Some(Control::PowerOff));
            desktop.confirm_power = None;
        });

        // A number out of range is refused under its own field, in words, and not saved. One in range is.
        click(&mut fixture, "New machines");
        with(&app, &|desktop| desktop.preferences.typed[0] = "0".into());
        fixture.settle();
        with(&app, &|desktop| {
            let problem = &desktop.preferences.problem;
            assert!(!problem.is_empty() && !problem.contains("new_machines"), "{problem}");
            assert_eq!(desktop.preferences.field, Some(0));
            assert_eq!(desktop.preferences.get().new_machines, Preferences::default().new_machines);
        });
        // More CPUs than this computer has is refused the same way, with what this computer has.
        if let Some(host) = boxcraft_engine::host_cpu_count() {
            with(&app, &|desktop| desktop.preferences.typed[0] = (host + 1).to_string());
            fixture.settle();
            with(&app, &|desktop| {
                assert!(desktop.preferences.problem.contains("This computer has"), "{}", desktop.preferences.problem);
                assert_eq!(desktop.preferences.field, Some(0));
            });
        }
        with(&app, &|desktop| desktop.preferences.typed[1] = "1024".into());
        with(&app, &|desktop| desktop.preferences.typed[0] = "1".into());
        fixture.settle();
        with(&app, &|desktop| {
            assert!(desktop.preferences.problem.is_empty() && desktop.preferences.field.is_none());
            assert_ne!(desktop.new_machine().memory_mib, Preferences::default().new_machines.memory_mib);
        });

        click(&mut fixture, "Restore defaults…");
        click(&mut fixture, "Restore defaults");
        with(&app, &|desktop| {
            assert_eq!(*desktop.preferences.get(), Preferences::default());
            assert_eq!(desktop.preferences.typed[0], Preferences::default().new_machines.cpus.to_string());
        });
        let saved = PreferenceStore::open_at(folder.path().join("preferences"));
        assert_eq!(*saved.get(), Preferences::default());
    }

    #[test]
    fn an_update_check_at_start_happens_only_when_the_preference_is_on() {
        let asked = |app: &Rc<RefCell<Late>>| app.borrow().0.as_ref().unwrap().updates.asked.load(Ordering::SeqCst);
        let (_on_folder, on, mut on_fixture) = desktop("schema_version = 1\n[updates]\ncheck_at_start = true\n");
        let (_off_folder, off, mut off_fixture) = desktop("");
        // The check runs on its own thread. The desktop that was not asked to check gets the same time.
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while asked(&on) == 0 && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(20));
            on_fixture.idle(1);
            off_fixture.idle(1);
        }
        assert_eq!(asked(&on), 1);
        assert_eq!(asked(&off), 0);
    }

    #[test]
    fn the_named_library_wins_and_a_chosen_one_that_cannot_open_falls_back_with_a_note() {
        let folder = tempfile::tempdir().unwrap();
        let (named, chosen) = (folder.path().join("named.json"), folder.path().join("chosen.json"));
        let prefer = |path: &Path| Preferences::default().with("library.path", path.to_str().unwrap().into()).unwrap();
        assert_eq!(library_to_open(Some(named.clone()), &prefer(&chosen), None, &[]), (Some(named), None));
        assert_eq!(library_to_open(None, &prefer(&chosen), None, &[]), (Some(chosen.clone()), None));
        assert_eq!(library_to_open(None, &Preferences::default(), None, &[]), (None, None));
        // The file was replaced by something else after it was chosen: the window still opens, and says so.
        let preferred = prefer(&chosen);
        std::fs::write(&chosen, "not a library").unwrap();
        let (path, note) = library_to_open(None, &preferred, None, &[]);
        assert_eq!(path, None);
        assert!(note.is_some_and(|note| note.contains("default library is open")));
    }

    #[test]
    fn nightly_profile_refuses_stable_library_paths_and_falls_back_to_isolated_default() {
        let folder = tempfile::tempdir().unwrap();
        let stable_dir = folder.path().join("stable-boxcraft");
        let nightly_dir = folder.path().join("nightly-boxcraft");
        std::fs::create_dir_all(&stable_dir).unwrap();
        std::fs::create_dir_all(&nightly_dir).unwrap();
        let stable_lib = stable_dir.join("library.boxcraft.json");
        let nightly_default = nightly_dir.join("library.boxcraft.json");
        let forbidden = vec![stable_dir.clone()];

        let prefs = Preferences::default().with("library.path", stable_lib.to_str().unwrap().into()).unwrap();
        let (resolved, note) = library_to_open(None, &prefs, Some(nightly_default.clone()), &forbidden);
        assert_eq!(resolved, Some(nightly_default));
        assert!(note.is_some_and(|n| n.contains("stable BoxCraft folder")));

        assert!(open_library_for_profile(Some(stable_lib), &Preferences::default(), None, &forbidden).is_err());
    }
}
