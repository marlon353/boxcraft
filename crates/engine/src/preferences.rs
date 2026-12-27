//! Application preferences: one per-user `config.toml`, kept through craft-settings. They are not
//! part of a machine library. Every client reads and changes them here, so the desktop and the CLI
//! check a value the same way.
use crate::{Definition, Network};
use craft_settings::{LoadReport, Location, OpenOptions, Settings, SettingsStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// What BoxCraft does unless a machine or a command says otherwise.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub updates: Updates,
    pub new_machines: NewMachines,
    pub closing: Closing,
    pub console: ConsoleInput,
    pub activity: ActivityPreferences,
    pub confirmations: Confirmations,
    pub machine_settings: MachineSettings,
    pub library: LibraryChoice,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivityPreferences {
    pub interval: ActivityInterval,
    /// Show CPU history in visible running QEMU guest rows on Linux.
    pub show_list_cpu: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActivityInterval {
    #[default]
    ThreeSeconds,
    FiveSeconds,
    TenSeconds,
}

impl ActivityInterval {
    pub const ALL: [Self; 3] = [Self::ThreeSeconds, Self::FiveSeconds, Self::TenSeconds];

    pub fn label(self) -> &'static str {
        match self {
            Self::ThreeSeconds => "3 seconds",
            Self::FiveSeconds => "5 seconds",
            Self::TenSeconds => "10 seconds",
        }
    }

    pub fn duration(self) -> std::time::Duration {
        std::time::Duration::from_secs(match self {
            Self::ThreeSeconds => 3,
            Self::FiveSeconds => 5,
            Self::TenSeconds => 10,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Updates {
    /// Ask GitHub for a newer release when the desktop opens. Off: nothing is contacted unless asked.
    pub check_at_start: bool,
}

/// What a new machine starts with before an installer or the user says more.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NewMachines {
    /// NAT or disconnected. The other modes need a host that has them, so a machine chooses those itself.
    pub network: Network,
    /// Hardware for media BoxCraft does not recognise. A recognised installer suggests its own.
    pub cpus: u16,
    pub memory_mib: u32,
    pub disk_gib: u32,
}

impl Default for NewMachines {
    fn default() -> Self {
        let model = Definition::default();
        Self { network: model.network, cpus: model.cpus, memory_mib: model.memory_mib, disk_gib: model.disk_gib }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnClose {
    /// Ask whether to keep the guest running or cut its power.
    #[default]
    Ask,
    /// Leave a guest that can run without the window running, without the question.
    KeepRunning,
}

impl OnClose {
    pub const ALL: [Self; 2] = [Self::Ask, Self::KeepRunning];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::KeepRunning => "Keep running",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Closing {
    /// For a machine whose own "keep running when the window closes" is off.
    pub running_guests: OnClose,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConsoleScaling {
    #[default]
    Always,
    FullScreenOnly,
    Never,
}

impl ConsoleScaling {
    pub const ALL: [Self; 3] = [Self::Always, Self::FullScreenOnly, Self::Never];

    pub fn label(self) -> &'static str {
        match self {
            Self::Always => "Always",
            Self::FullScreenOnly => "Only in full screen",
            Self::Never => "Never",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConsoleReleaseShortcut {
    #[default]
    CtrlAlt,
    CtrlAltShift,
}

impl ConsoleReleaseShortcut {
    pub const ALL: [Self; 2] = [Self::CtrlAlt, Self::CtrlAltShift];

    pub fn label(self) -> &'static str {
        match self {
            Self::CtrlAlt => "Ctrl+Alt",
            Self::CtrlAltShift => "Ctrl+Alt+Shift",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConsoleInput {
    /// A click on the guest display gives the guest the keyboard and pointer. Off: only the capture key does.
    pub capture_on_click: bool,
    /// When to fit the image by default, unless the user picks a view for this console.
    pub scaling: ConsoleScaling,
    pub release_shortcut: ConsoleReleaseShortcut,
}

impl Default for ConsoleInput {
    fn default() -> Self {
        Self {
            capture_on_click: true,
            scaling: ConsoleScaling::default(),
            release_shortcut: ConsoleReleaseShortcut::default(),
        }
    }
}

/// Advanced controls for a machine's saved definition.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MachineSettings {
    pub show_raw: bool,
}

/// Questions asked before a running guest loses unsaved work. Removing a machine, discarding a
/// saved state and closing the window always ask.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Confirmations {
    pub reset: bool,
    pub power_off: bool,
}

impl Default for Confirmations {
    fn default() -> Self {
        Self { reset: true, power_off: true }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryChoice {
    /// The library file both clients open when no `--library` is given. Empty: the per-user default.
    pub path: String,
}

impl Settings for Preferences {
    const APP_ID: &'static str = "boxcraft";
    // The folder BoxCraft's library already sits in on a Mac, and the platform's own spelling elsewhere.
    const FOLDER_NAME: &'static str = if cfg!(target_os = "macos") {
        "ai.storyteller.BoxCraft"
    } else if cfg!(target_os = "windows") {
        "BoxCraft"
    } else {
        "boxcraft"
    };
    const SCHEMA_VERSION: u32 = 1;
}

/// The variable that names another preferences folder. Set but empty: nothing is read or written,
/// which is what tests and scripts want.
pub const PREFERENCES_DIR_ENV: &str = "BOXCRAFT_CONFIG_DIR";

impl Preferences {
    /// Every key, as `section.name`, sorted.
    pub fn keys() -> Vec<String> {
        let mut keys = Vec::new();
        if let Value::Object(sections) = Self::default().json() {
            for (section, values) in sections {
                for name in values.as_object().into_iter().flat_map(|values| values.keys()) {
                    keys.push(format!("{section}.{name}"));
                }
            }
        }
        keys
    }

    /// The preferences as the CLI prints them.
    pub fn json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_default()
    }

    /// Each value that is out of range, by key. The one place a preference is checked.
    fn problems(&self) -> Vec<(&'static str, String)> {
        use boxcraft_model::Invalid;
        let mut found = Vec::new();
        let new = &self.new_machines;
        if !matches!(new.network, Network::Nat | Network::Disconnected) {
            found.push(("new_machines.network", "Choose nat or disconnected.".to_owned()));
        }
        // This computer's bounds, the ones a machine gets at create, then the model's own limits, one field at
        // a time so each is named. A new machine with no --cpus or --memory-mib would otherwise be refused
        // for a value the user never typed there.
        let model = Definition { name: "New".into(), ..Default::default() };
        for (key, here, candidate) in [
            ("new_machines.cpus", boxcraft_host::cpus_here(new.cpus), Definition { cpus: new.cpus, ..model.clone() }),
            (
                "new_machines.memory_mib",
                boxcraft_host::memory_here(new.memory_mib),
                Definition { memory_mib: new.memory_mib, ..model.clone() },
            ),
            ("new_machines.disk_gib", Ok(()), Definition { disk_gib: new.disk_gib, ..model.clone() }),
        ] {
            if let Err(why) = here {
                found.push((key, why));
            } else if let Err(error @ (Invalid::Cpus | Invalid::Memory | Invalid::Disk | Invalid::Topology)) =
                candidate.validate()
            {
                found.push((key, format!("{error}.")));
            }
        }
        let path = &self.library.path;
        if !path.is_empty() && (!Path::new(path).is_absolute() || path.chars().any(char::is_control)) {
            found
                .push(("library.path", "Give the full path of a library file, or nothing for the default.".to_owned()));
        }
        found
    }

    pub fn validate(&self) -> Result<(), String> {
        match self.problems().into_iter().next() {
            Some((key, problem)) => Err(format!("{key}: {problem}")),
            None => Ok(()),
        }
    }

    /// These preferences with `key` set to `value`, checked. `key` is `section.name`.
    pub fn with(&self, key: &str, value: Value) -> Result<Self, String> {
        let mut json = self.json();
        let slot = key
            .split_once('.')
            .and_then(|(section, name)| json.get_mut(section)?.get_mut(name))
            .ok_or_else(|| format!("No preference is named {key}. Choose one of: {}", Self::keys().join(", ")))?;
        *slot = value;
        let next: Self = serde_json::from_value(json).map_err(|error| format!("{key}: {error}"))?;
        next.validate()?;
        if next.library.path != self.library.path && !next.library.path.is_empty() {
            library_choice(Path::new(&next.library.path))?;
        }
        Ok(next)
    }

    /// As [`Self::with`], from text a person typed: `true`, `2` or a bare word such as `nat` or a path.
    pub fn with_text(&self, key: &str, text: &str) -> Result<Self, String> {
        let typed = serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()));
        match self.with(key, typed.clone()) {
            // `123` for a text preference is still text.
            Err(first) if !typed.is_string() => self.with(key, Value::String(text.to_owned())).map_err(|_| first),
            result => result,
        }
    }

    /// These preferences with one key, one section or, for `None`, everything back at its default.
    pub fn reset(&self, key: Option<&str>) -> Result<Self, String> {
        let Some(key) = key else { return Ok(Self::default()) };
        let (mut json, defaults) = (self.json(), Self::default().json());
        match key.split_once('.') {
            Some((section, name)) => match defaults.get(section).and_then(|values| values.get(name)) {
                Some(default) => self.with(key, default.clone()),
                None => Err(format!("No preference is named {key}. Choose one of: {}", Self::keys().join(", "))),
            },
            None => match (json.get_mut(key), defaults.get(key)) {
                (Some(slot), Some(default)) => {
                    *slot = default.clone();
                    serde_json::from_value(json).map_err(|error| format!("{key}: {error}"))
                }
                _ => Err(format!("No preference section is named {key}.")),
            },
        }
    }

    /// The definition a new machine starts from.
    pub fn new_machine(&self) -> Definition {
        let new = &self.new_machines;
        Definition {
            network: new.network,
            cpus: new.cpus,
            memory_mib: new.memory_mib,
            disk_gib: new.disk_gib,
            ..Default::default()
        }
    }

    /// The definition a new machine starts from in `manager`'s library: a preferred disk larger than the
    /// library's volume can hold falls back to the default size when that one fits, with why.
    pub fn new_machine_in(&self, manager: &crate::Manager) -> (Definition, Option<String>) {
        let mut new = self.new_machine();
        let fallback = Definition::default().disk_gib;
        if let Some(why) = manager.disk_space_shortfall(new.disk_gib)
            && new.disk_gib > fallback
            && manager.disk_space_shortfall(fallback).is_none()
        {
            let note = format!(
                "{why} A new machine starts with a {fallback} GiB disk instead of the {} GiB in your preferences.",
                new.disk_gib
            );
            new.disk_gib = fallback;
            return (new, Some(note));
        }
        (new, None)
    }

    /// Whether closing the desktop window leaves this machine's guest running without the question.
    /// The machine's own setting can only add to the preference: it has no way to say "ask".
    pub fn keeps_running_on_close(&self, machine: &Definition) -> bool {
        machine.keep_running_on_close || self.closing.running_guests == OnClose::KeepRunning
    }

    /// Whether this power request is asked about first. Only a reset and a power cut can go unasked.
    pub fn asks_before(&self, request: &crate::Control) -> bool {
        match request {
            crate::Control::Reset => self.confirmations.reset,
            crate::Control::PowerOff => self.confirmations.power_off,
            _ => false,
        }
    }

    /// The library to open when no `--library` is given. `None` is the per-user default.
    pub fn library(&self) -> Option<PathBuf> {
        (!self.library.path.is_empty()).then(|| PathBuf::from(&self.library.path))
    }
}

/// The library that opens when neither `--library` nor the preferences name one.
pub fn default_library() -> Option<PathBuf> {
    boxcraft_io::library_path(None).ok()
}

/// Whether `path` can be the library: an existing library file that loads, or a new file in a folder
/// that exists. Nothing is created or changed.
pub fn library_choice(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("library.path: give the full path of a library file".into());
    }
    if path.exists() {
        if !path.is_file() {
            return Err(format!("library.path: {} is not a file", path.display()));
        }
        return boxcraft_io::load(path)
            .map(drop)
            .map_err(|error| format!("library.path: {} is not a BoxCraft library. {error}", path.display()));
    }
    match path.parent() {
        Some(folder) if folder.is_dir() && path.file_name().is_some() => Ok(()),
        _ => Err(format!("library.path: the folder of {} does not exist", path.display())),
    }
}

/// What a load found that the user should see. Empty for a clean file or none.
fn load_notes(report: &LoadReport) -> Vec<String> {
    let mut notes = Vec::new();
    match (&report.broken_moved_to, &report.damaged) {
        (Some(kept), _) => notes.push(format!(
            "The preferences file could not be read, so the defaults are in use. The unreadable file was kept as {}.",
            kept.display()
        )),
        (None, Some(damaged)) => notes.push(format!(
            "The preferences file {} could not be read, so the defaults are in use. It was left as it is.",
            damaged.display()
        )),
        _ => {}
    }
    for error in &report.section_errors {
        notes.push(format!(
            "The preference {} was not valid, so its default is in use. {}",
            error.section, error.message
        ));
    }
    if let Some(reason) = &report.read_only {
        notes.push(format!("Preferences cannot be saved. {reason}"));
    }
    notes.extend(report.warning.clone());
    notes
}

/// Loaded values with every out-of-range one back at its default, and a note for each.
fn in_range(loaded: Preferences, notes: &mut Vec<String>) -> Preferences {
    let (mut json, defaults) = (loaded.json(), Preferences::default().json());
    let problems = loaded.problems();
    if problems.is_empty() {
        return loaded;
    }
    for (key, problem) in problems {
        notes.push(format!("The preference {key} was not valid here, so its default is in use. {problem}"));
        if let Some((section, name)) = key.split_once('.')
            && let Some(slot) = json.get_mut(section).and_then(|values| values.get_mut(name))
            && let Some(default) = defaults.get(section).and_then(|values| values.get(name))
        {
            *slot = default.clone();
        }
    }
    serde_json::from_value(json).unwrap_or_default()
}

/// The preferences and the file they are saved to.
pub struct PreferenceStore {
    store: SettingsStore<Preferences>,
    notes: Vec<String>,
}

impl PreferenceStore {
    /// The user's own preferences, or the folder `BOXCRAFT_CONFIG_DIR` names. Never fails: what went
    /// wrong is in [`Self::notes`]. A file that is not TOML is renamed beside itself, not overwritten.
    pub fn open() -> Self {
        Self::opened(Location::Auto)
    }

    /// Preferences kept in `folder`, whatever the environment says.
    pub fn open_at(folder: impl Into<PathBuf>) -> Self {
        Self::opened(Location::Dir(folder.into()))
    }

    /// The defaults, saved nowhere. What a test or an embedded desktop starts with.
    pub fn in_memory() -> Self {
        Self::opened(Location::Memory)
    }

    fn opened(location: Location) -> Self {
        let (mut store, report) = SettingsStore::<Preferences>::open_with(OpenOptions::new(location));
        let mut notes = load_notes(&report);
        let checked = in_range(store.get().clone(), &mut notes);
        // As loaded, not as edited: nothing is written until the user changes a preference.
        store.update_loaded(|loaded| *loaded = checked);
        Self { store, notes }
    }

    /// The user's preferences without creating, probing or renaming anything, for a command that only
    /// reads them: the values, what the load found wrong, and the file they would be saved in.
    pub fn read() -> (Preferences, Vec<String>, Option<PathBuf>) {
        Self::read_location(Location::Auto)
    }

    /// Read preferences from `folder` without creating, probing or renaming anything.
    pub fn read_at(folder: impl Into<PathBuf>) -> (Preferences, Vec<String>, Option<PathBuf>) {
        Self::read_location(Location::Dir(folder.into()))
    }

    fn read_location(location: Location) -> (Preferences, Vec<String>, Option<PathBuf>) {
        let (loaded, report) = SettingsStore::<Preferences>::read(&OpenOptions::new(location));
        let mut notes = load_notes(&report);
        (in_range(loaded, &mut notes), notes, report.dir.map(|folder| folder.join("config.toml")))
    }

    pub fn get(&self) -> &Preferences {
        self.store.get()
    }

    /// Where the preferences are saved. `None` when they are kept in memory only.
    pub fn file(&self) -> Option<&Path> {
        self.store.path()
    }

    /// What the load found wrong, for the user to read.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Check `next`, make it current and save it now. Keys this version does not know stay in the file.
    pub fn replace(&mut self, next: Preferences) -> Result<(), String> {
        next.validate()?;
        self.store.set(next);
        self.store.flush().map_err(|error| format!("Preferences were not saved. {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(folder: &Path) -> PathBuf {
        folder.join("config.toml")
    }

    /// A virtual CPU count other than the default that this computer can run, when it has more than one CPU.
    fn cpus_here() -> u16 {
        boxcraft_host::cpu_count().and_then(|n| u16::try_from(n).ok()).unwrap_or(2).clamp(1, 2)
    }

    #[test]
    fn console_release_shortcut_keeps_old_preferences_and_round_trips() {
        let mut old: Preferences =
            serde_json::from_value(serde_json::json!({"console":{"capture_on_click":false}})).unwrap();
        old.new_machines.memory_mib = 512;
        assert_eq!(old.json()["console"]["release_shortcut"], "ctrl-alt");
        let mut store = PreferenceStore::in_memory();
        store.replace(old.with_text("console.release_shortcut", "ctrl-alt-shift").unwrap()).unwrap();
        assert_eq!(store.get().json()["console"]["release_shortcut"], "ctrl-alt-shift");
        assert_eq!(
            store.get().reset(Some("console.release_shortcut")).unwrap().json()["console"]["release_shortcut"],
            "ctrl-alt"
        );
        assert!(store.get().with_text("console.release_shortcut", "not-a-choice").is_err());
    }

    #[test]
    fn console_scaling_opens_old_preferences_and_round_trips_each_choice() {
        let old: Preferences =
            serde_json::from_value(serde_json::json!({"console":{"capture_on_click":false}})).unwrap();
        assert_eq!(old.json()["console"]["scaling"], "always");
        assert!(!old.console.capture_on_click);
        for word in ["always", "full-screen-only", "never"] {
            let mut base = old.clone();
            base.new_machines.memory_mib = 512;
            let next = base.with_text("console.scaling", word).unwrap();
            assert_eq!(next.json()["console"]["scaling"], word);
        }
    }

    #[test]
    fn a_change_is_read_back_and_keys_this_version_does_not_know_stay_in_the_file() {
        let folder = tempfile::tempdir().unwrap();
        // A newer BoxCraft, or the user, wrote a section, a key and a comment this version has no field for.
        std::fs::write(
            file(folder.path()),
            "schema_version = 1\n\n[console]\n# mine\ncapture_on_click = false\nlater = \"kept\"\n\n[future]\nanswer = 42\n",
        )
        .unwrap();
        let mut store = PreferenceStore::open_at(folder.path());
        assert!(store.notes().is_empty(), "{:?}", store.notes());
        assert!(!store.get().console.capture_on_click);
        let next = store.get().with_text("new_machines.disk_gib", "64").unwrap();
        store.replace(next).unwrap();

        let reopened = PreferenceStore::open_at(folder.path());
        assert_eq!(reopened.get().new_machines.disk_gib, 64);
        assert!(!reopened.get().console.capture_on_click);
        let saved = std::fs::read_to_string(file(folder.path())).unwrap();
        for kept in ["later = \"kept\"", "[future]", "answer = 42", "# mine"] {
            assert!(saved.contains(kept), "{kept} was dropped from:\n{saved}");
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_gives_the_defaults_a_note_and_is_kept() {
        let folder = tempfile::tempdir().unwrap();
        let damaged = "[console\ncapture_on_click = maybe";
        std::fs::write(file(folder.path()), damaged).unwrap();
        let store = PreferenceStore::open_at(folder.path());
        assert_eq!(*store.get(), Preferences::default());
        assert!(store.notes().iter().any(|note| note.contains("could not be read")), "{:?}", store.notes());
        // Opening wrote no new file over it, and the text is still on disk under another name.
        assert!(!file(folder.path()).exists());
        let kept: Vec<_> = std::fs::read_dir(folder.path())
            .unwrap()
            .filter_map(|entry| std::fs::read_to_string(entry.unwrap().path()).ok())
            .collect();
        assert!(kept.iter().any(|text| text == damaged), "{kept:?}");
    }

    #[test]
    fn overview_sampling_interval_keeps_old_preferences_and_round_trips() {
        let mut old: Preferences =
            serde_json::from_value(serde_json::json!({"console":{"capture_on_click":false}})).unwrap();
        old.new_machines.memory_mib = 512;
        assert_eq!(old.json()["activity"]["interval"], "three-seconds");
        let mut store = PreferenceStore::in_memory();
        store.replace(old.with_text("activity.interval", "ten-seconds").unwrap()).unwrap();
        assert_eq!(store.get().json()["activity"]["interval"], "ten-seconds");
        assert_eq!(
            store.get().reset(Some("activity.interval")).unwrap().json()["activity"]["interval"],
            "three-seconds"
        );
        assert!(store.get().with_text("activity.interval", "not-a-choice").is_err());
    }

    #[test]
    fn raw_tab_is_off_for_older_profiles_and_round_trips() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(file(folder.path()), "schema_version = 1\n[new_machines]\nmemory_mib = 512\n").unwrap();
        let mut store = PreferenceStore::open_at(folder.path());
        assert_eq!(store.get().json()["machine_settings"]["show_raw"], false);
        store.replace(store.get().with_text("machine_settings.show_raw", "true").unwrap()).unwrap();
        let mut reloaded = PreferenceStore::open_at(folder.path());
        assert_eq!(reloaded.get().json()["machine_settings"]["show_raw"], true);
        reloaded.replace(reloaded.get().reset(Some("machine_settings.show_raw")).unwrap()).unwrap();
        assert_eq!(PreferenceStore::open_at(folder.path()).get().json()["machine_settings"]["show_raw"], false);
    }

    #[test]
    fn list_cpu_graph_is_off_for_older_profiles_and_round_trips() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(file(folder.path()), "schema_version = 1\n[new_machines]\nmemory_mib = 512\n").unwrap();
        let mut store = PreferenceStore::open_at(folder.path());
        assert_eq!(store.get().json()["activity"]["show_list_cpu"], false);
        store.replace(store.get().with_text("activity.show_list_cpu", "true").unwrap()).unwrap();
        let mut reloaded = PreferenceStore::open_at(folder.path());
        assert_eq!(reloaded.get().json()["activity"]["show_list_cpu"], true);
        reloaded.replace(reloaded.get().reset(Some("activity.show_list_cpu")).unwrap()).unwrap();
        assert_eq!(PreferenceStore::open_at(folder.path()).get().json()["activity"]["show_list_cpu"], false);
    }

    #[test]
    fn a_value_out_of_range_or_of_the_wrong_kind_falls_back_alone_and_says_so() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            file(folder.path()),
            "schema_version = 1\n[new_machines]\ncpus = 0\nmemory_mib = 4096\nnetwork = \"bridged\"\n[updates]\ncheck_at_start = \"yes\"\n[confirmations]\nreset = false\n",
        )
        .unwrap();
        let store = PreferenceStore::open_at(folder.path());
        let loaded = store.get();
        let defaults = Preferences::default();
        assert_eq!(loaded.new_machines.cpus, defaults.new_machines.cpus);
        assert_eq!(loaded.new_machines.network, Network::Nat);
        assert_eq!(loaded.updates, defaults.updates);
        // The values that were fine are kept.
        assert_eq!(loaded.new_machines.memory_mib, 4096);
        assert!(!loaded.confirmations.reset);
        for key in ["new_machines.cpus", "new_machines.network", "check_at_start"] {
            assert!(store.notes().iter().any(|note| note.contains(key)), "{key} is not in {:?}", store.notes());
        }
        assert!(loaded.validate().is_ok());
    }

    #[test]
    fn every_change_is_checked_by_the_same_rules_whatever_makes_it() {
        let defaults = Preferences::default();
        for (key, bad) in [
            ("new_machines.cpus", "0"),
            ("new_machines.cpus", "many"),
            ("new_machines.memory_mib", "2"),
            ("new_machines.disk_gib", "0"),
            ("new_machines.network", "bridged"),
            ("new_machines.network", "wifi"),
            ("closing.running_guests", "never"),
            ("updates.check_at_start", "perhaps"),
            ("library.path", "relative/library.json"),
            ("updates.nothing", "true"),
            ("nothing", "true"),
        ] {
            let refused = defaults.with_text(key, bad);
            assert!(refused.is_err(), "{key} = {bad} was accepted");
            assert!(refused.unwrap_err().contains(key.split('.').next_back().unwrap()), "{key}");
        }
        let changed = defaults
            .with_text("new_machines.network", "disconnected")
            .and_then(|p| p.with_text("closing.running_guests", "keep-running"))
            .and_then(|p| p.with_text("confirmations.power_off", "false"))
            .unwrap();
        assert_eq!(changed.new_machines.network, Network::Disconnected);
        assert_eq!(changed.closing.running_guests, OnClose::KeepRunning);
        // A store refuses what `with` would, so no caller can save an unchecked value.
        let mut store = PreferenceStore::in_memory();
        let mut unchecked = defaults.clone();
        unchecked.new_machines.cpus = 0;
        assert!(store.replace(unchecked).is_err());
        assert_eq!(*store.get(), defaults);
        // One key, one section or everything goes back.
        assert_eq!(changed.reset(Some("new_machines.network")).unwrap().new_machines, defaults.new_machines);
        assert_ne!(changed.reset(Some("new_machines.network")).unwrap(), defaults);
        assert_eq!(changed.reset(Some("closing")).unwrap().closing, defaults.closing);
        assert_eq!(changed.reset(None).unwrap(), defaults);
        assert!(changed.reset(Some("closing.nothing")).is_err() && changed.reset(Some("nothing")).is_err());
        // Each key the CLI lists can be set to its own default.
        for key in Preferences::keys() {
            assert!(defaults.reset(Some(&key)).is_ok(), "{key}");
        }
    }

    #[test]
    fn a_new_machine_and_the_power_questions_follow_the_preferences() {
        let defaults = Preferences::default();
        assert_eq!(defaults.new_machine(), Definition::default());
        let cpus = cpus_here();
        let mine = defaults
            .with_text("new_machines.network", "disconnected")
            .and_then(|p| p.with_text("new_machines.cpus", &cpus.to_string()))
            .and_then(|p| p.with_text("new_machines.memory_mib", "1024"))
            .and_then(|p| p.with_text("new_machines.disk_gib", "64"))
            .unwrap();
        let new = mine.new_machine();
        assert_eq!((new.network, new.cpus, new.memory_mib, new.disk_gib), (Network::Disconnected, cpus, 1024, 64));
        assert!(Definition { name: "New".into(), ..new }.validate().is_ok());

        // The machine's own choice still keeps it running. The preference covers the machines without one.
        let (plain, keeps) = (Definition::default(), Definition { keep_running_on_close: true, ..Default::default() });
        assert!(!defaults.keeps_running_on_close(&plain) && defaults.keeps_running_on_close(&keeps));
        let keep_all = defaults.with_text("closing.running_guests", "keep-running").unwrap();
        assert!(keep_all.keeps_running_on_close(&plain) && keep_all.keeps_running_on_close(&keeps));

        use crate::Control;
        assert!(defaults.asks_before(&Control::Reset) && defaults.asks_before(&Control::PowerOff));
        let quiet = defaults.with_text("confirmations.reset", "false").unwrap();
        assert!(!quiet.asks_before(&Control::Reset) && quiet.asks_before(&Control::PowerOff));
    }

    #[test]
    fn hardware_this_computer_cannot_run_is_refused_when_set_and_falls_back_when_loaded() {
        let defaults = Preferences::default();
        let host = (boxcraft_host::cpu_count(), boxcraft_host::memory().total_mib);
        let over = [
            host.0
                .and_then(|n| u16::try_from(n + 1).ok())
                .filter(|&n| n <= 1024)
                .map(|n| ("new_machines.cpus", n.to_string())),
            host.1
                .and_then(|mib| u32::try_from(mib + 1).ok())
                .filter(|&mib| mib <= 16_777_216)
                .map(|mib| ("new_machines.memory_mib", mib.to_string())),
        ];
        for (key, value) in over.into_iter().flatten() {
            // The same bound a machine gets at create, in words that say what this computer has.
            let refused = defaults.with_text(key, &value).unwrap_err();
            assert!(refused.contains("This computer has") && refused.contains(&format!("not {value}")), "{refused}");
            // A file saved on a bigger computer opens with the default and a note, so New starts with what fits.
            let folder = tempfile::tempdir().unwrap();
            let (section, name) = key.split_once('.').unwrap();
            std::fs::write(file(folder.path()), format!("schema_version = 1\n[{section}]\n{name} = {value}\n"))
                .unwrap();
            let store = PreferenceStore::open_at(folder.path());
            assert_eq!(store.get().new_machines, defaults.new_machines);
            assert!(
                store.notes().iter().any(|note| note.contains(key) && note.contains("This computer has")),
                "{:?}",
                store.notes()
            );
            let mut manager = crate::Manager::open(Some(folder.path().join("library.json"))).unwrap();
            assert!(manager.create(Definition { name: "New".into(), ..store.get().new_machine() }).is_ok());
        }
        // Above this computer but past the model's own limit too: the host's words, not the fixed range.
        if let Some(total) = host.1 {
            let refused = defaults.with_text("new_machines.memory_mib", "20489999").unwrap_err();
            assert!(refused.contains(&format!("has {total} MiB")), "{refused}");
        }
    }

    #[test]
    fn a_preferred_disk_the_volume_cannot_hold_falls_back_on_the_new_form_with_a_note() {
        let folder = tempfile::tempdir().unwrap();
        let manager = crate::Manager::open(Some(folder.path().join("library.json"))).unwrap();
        let Some(free) = manager.free_bytes() else { return };
        let defaults = Preferences::default();
        let fallback = defaults.new_machine().disk_gib;
        let huge = u32::try_from(free / (1 << 30) + 1).unwrap_or(u32::MAX).min(1_048_576);
        let preferred = defaults.with_text("new_machines.disk_gib", &huge.to_string()).unwrap();
        let (new, note) = preferred.new_machine_in(&manager);
        if manager.disk_space_shortfall(fallback).is_none() && huge > fallback {
            assert!(new.disk_gib < huge && manager.disk_space_shortfall(new.disk_gib).is_none());
            assert!(note.is_some_and(|note| note.contains(&huge.to_string())));
        }
        // A size that fits is kept as it is.
        assert_eq!(defaults.new_machine_in(&manager), (defaults.new_machine(), None));
    }

    #[test]
    fn the_library_choice_must_load_or_be_a_new_file_in_a_folder_that_exists() {
        let folder = tempfile::tempdir().unwrap();
        let library = folder.path().join("library.json");
        assert!(library_choice(&library).is_ok(), "a new file in an existing folder");
        let mut manager = crate::Manager::open(Some(library.clone())).unwrap();
        manager.create(Definition { name: "Kept".into(), ..Default::default() }).unwrap();
        assert!(library_choice(&library).is_ok(), "a library that loads");
        let other = folder.path().join("notes.json");
        std::fs::write(&other, "{\"not\": \"a library\"}").unwrap();
        assert!(library_choice(&other).is_err());
        assert!(library_choice(folder.path()).is_err(), "a folder is not a library file");
        assert!(library_choice(&folder.path().join("missing").join("library.json")).is_err());
        // The same check guards the preference, and clearing it needs no file.
        let defaults = Preferences::default();
        assert!(defaults.with_text("library.path", other.to_str().unwrap()).is_err());
        let chosen = defaults.with_text("library.path", library.to_str().unwrap()).unwrap();
        assert_eq!(chosen.library(), Some(library));
        assert_eq!(chosen.with_text("library.path", "").unwrap().library(), None);
    }
}
