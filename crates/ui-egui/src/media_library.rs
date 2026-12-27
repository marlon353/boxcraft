//! Disks and media: every disk and disc of the library in one place, with what uses each and what can go.
//! The engine lists, checks and deletes. This page only shows its answers and asks before a deletion.
use crate::{action, activity, caption, gaps, heading};
use boxcraft_engine::{MachineId, Manager, MediaInventory, MediaItem, MediaKind, MediaPlace, local_label};
use craft_behavior::{ColumnKey, ColumnWidth, DisplayOrder, IconId, ItemSource, Selection};
use craft_theme::Variant;
use craft_ui::buttons::Button;
use craft_ui::choice::Segmented;
use craft_ui::contract::{
    Bind, CollectionEvent, ColumnEvent, ColumnSort, ColumnSpec, Entry, PopupKind, Props as _, Show as _,
    ShowCollection as _, ShowContainer as _, TooltipSpec, Trigger,
};
use craft_ui::display::Text;
use craft_ui::list::ListRow;
use craft_ui::menu::{Menu, MenuItem};
use craft_ui::runtime::focus::FocusRequest;
use craft_ui::table::{Table, sort_rows};
use craft_ui::text::{SelectableText, TextField};
use egui::Ui;
use std::path::PathBuf;

const NAME: ColumnKey = ColumnKey::new("name");
const KIND: ColumnKey = ColumnKey::new("kind");
const SIZE: ColumnKey = ColumnKey::new("size");
const HOST: ColumnKey = ColumnKey::new("host");
const USED: ColumnKey = ColumnKey::new("used");
const DETAIL: ColumnKey = ColumnKey::new("detail");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Tab {
    Disks,
    Discs,
    Trash,
}

impl Tab {
    fn of(item: &MediaItem) -> Self {
        match item.kind {
            MediaKind::TrashedDisk => Self::Trash,
            kind if kind.is_disk() => Self::Disks,
            _ => Self::Discs,
        }
    }

    /// What the table is called, and what it says while it has no rows.
    fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::Disks => (
                "Virtual disks",
                "No machine has a disk yet. A disk appears here once a machine creates or imports one.",
            ),
            Self::Discs => (
                "Discs and floppies",
                "No disc is kept in this library's Media folder and no machine points at one. Download ISO saves \
                 to your Downloads folder, so those files appear here once a machine uses them.",
            ),
            // Shown only while an earlier BoxCraft's Trash still holds a folder. Nothing moves there now.
            Self::Trash => ("Disks in Trash", "Trash is empty."),
        }
    }
}

/// What the user was asked to confirm. Nothing is deleted before the second button.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Confirm {
    /// A file in the Media folder, by its name there.
    File(String),
    Trash(MachineId),
    AllTrash,
    /// Delete the folder of a disk without a machine for good, or finish deleting one.
    Kept(MachineId),
    /// Make the folder of a disk without a machine a machine again, with the name in the field.
    Restore(MachineId),
}

pub(super) enum Event {
    Close,
    /// Select this machine in the manager.
    GoTo(MachineId),
    Reveal(PathBuf),
    /// Choose this disc for a machine, as Choose ISO does.
    Attach(MachineId, PathBuf),
    /// Something was deleted or refused: say so in the status line.
    Said(String),
    /// A kept disk is a machine again: select it and say so.
    Restored(MachineId, String),
}

pub(super) struct Page {
    inventory: MediaInventory,
    tab: Tab,
    sort: Option<ColumnSort>,
    selection: Selection<PathBuf>,
    confirm: Option<Confirm>,
    /// The question just appeared: the keyboard goes to its Cancel button once.
    focus_question: bool,
    /// The name a kept disk is restored under: its saved name, or empty when none was saved.
    restore_name: String,
}

/// The rows of one tab, in the order shown.
struct Rows<'a>(Vec<&'a MediaItem>);

impl DisplayOrder<PathBuf> for Rows<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn key(&self, at: usize) -> PathBuf {
        self.0[at].path.clone()
    }

    fn index_of(&self, key: &PathBuf) -> Option<usize> {
        self.0.iter().position(|item| item.path == *key)
    }

    fn text(&self, at: usize) -> Option<std::borrow::Cow<'_, str>> {
        self.0.get(at).map(|item| std::borrow::Cow::Borrowed(item.name.as_str()))
    }
}

impl ItemSource<PathBuf> for Rows<'_> {}

fn size(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "Unknown".to_owned(), activity::bytes)
}

fn used_by(item: &MediaItem) -> String {
    match item.used_by.as_slice() {
        [] if item.kind == MediaKind::TrashedDisk => item.trashed.as_ref().map_or_else(String::new, |from| {
            from.name.clone().unwrap_or_else(|| "A removed machine, name not recorded".into())
        }),
        [] => "Not used by any machine".into(),
        users => users
            .iter()
            .map(|user| match user.state {
                "off" => user.name.clone(),
                state => format!("{} ({state})", user.name),
            })
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn is_disc(item: &MediaItem) -> bool {
    matches!(item.kind, MediaKind::Disc | MediaKind::DriverDisc)
}

fn removed(item: &MediaItem) -> Option<u64> {
    item.trashed.as_ref().and_then(|from| from.removed)
}

/// The cell beside the sizes: who uses a disk or disc, or when a disk went to Trash.
fn used_cell(item: &MediaItem) -> String {
    match (&item.trashed, item.used_by.is_empty()) {
        (Some(_), _) => removed(item).map_or_else(|| "Not recorded".to_owned(), local_label),
        (None, true) => "Not used".into(),
        (None, false) => used_by(item),
    }
}

/// The last cell: the format of a disk, or where a disc is.
fn brief(item: &MediaItem) -> String {
    if item.kind.is_disk() || item.trashed.is_some() {
        return match (item.format, item.engine) {
            (Some(format), Some(engine)) => format!("{format}, {engine}"),
            (Some(format), None) => format.to_owned(),
            _ if item.kept_because.is_some() && item.trashed.is_some() => "Kept, select to see why".to_owned(),
            _ => "Unknown".to_owned(),
        };
    }
    let place = match (item.place, item.exists) {
        (MediaPlace::Library, _) => "Media folder",
        (MediaPlace::Outside, true) => "Outside the library",
        (MediaPlace::Outside, false) => "Outside the library, missing",
    };
    match &item.catalog {
        Some(found) => format!("{place}, named like {}", found.name),
        None => place.to_owned(),
    }
}

fn detail(item: &MediaItem) -> String {
    let mut parts = Vec::new();
    if let Some(from) = &item.trashed {
        parts.push(
            from.removed
                .map_or_else(|| "Removal time not recorded".to_owned(), |at| format!("Removed {}", local_label(at))),
        );
    }
    if let Some(format) = item.format {
        parts.push(match item.engine {
            Some(engine) => format!("{format}, {engine}"),
            None => format.to_owned(),
        });
    }
    if !item.kind.is_disk() && item.kind != MediaKind::TrashedDisk {
        parts.push(
            match (item.place, item.exists) {
                (MediaPlace::Library, _) => "In the Media folder",
                (MediaPlace::Outside, true) => "Outside the library",
                (MediaPlace::Outside, false) => "Outside the library, file missing",
            }
            .to_owned(),
        );
    }
    if let Some(found) = &item.catalog {
        parts.push(format!("Name and size of {} in the catalog, contents not checked", found.name));
    } else if is_disc(item) && item.exists {
        parts.push("Not in the catalog".to_owned());
    }
    parts.join("   ·   ")
}

impl Page {
    pub(super) fn new(manager: &Manager, session: &[(MachineId, PathBuf)]) -> Self {
        Self {
            inventory: manager.media_inventory(session),
            tab: Tab::Disks,
            sort: Some(ColumnSort::ascending(NAME)),
            selection: Selection::default(),
            confirm: None,
            focus_question: false,
            restore_name: String::new(),
        }
    }

    fn refresh(&mut self, manager: &mut Manager, session: &[(MachineId, PathBuf)]) {
        // Another client may have changed the library since this window read it.
        let _ = manager.reload();
        self.inventory = manager.media_inventory(session);
        self.confirm = None;
        let listed = |path: &PathBuf| self.inventory.items.iter().any(|item| item.path == *path);
        if !self.selection.items.iter().all(listed) {
            self.selection = Selection::default();
        }
    }

    fn selected(&self) -> Option<&MediaItem> {
        let path = self.selection.lead.as_ref().or(self.selection.items.first())?;
        self.inventory.items.iter().find(|item| item.path == *path && Tab::of(item) == self.tab)
    }

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        manager: &mut Manager,
        session: &[(MachineId, PathBuf)],
    ) -> Option<Event> {
        let mut event = None;
        heading(ui, "Disks and media");
        caption(
            ui,
            "Every disk and disc this library keeps or points at. BoxCraft deletes only what no machine uses, and \
             only inside the library's own folders.",
        );
        ui.add_space(gaps(ui).stack);
        let totals = self.inventory.totals;
        let count = |tab| self.inventory.items.iter().filter(|item| Tab::of(item) == tab).count();
        // Trash is listed while an earlier BoxCraft's Trash still holds a folder, so its space is not forgotten.
        let trash = count(Tab::Trash) > 0;
        let in_trash =
            if trash { format!("   ·   Trash {}", activity::bytes(totals.trash_bytes)) } else { String::new() };
        Text::new(format!(
            "Disks {}   ·   Media folder {}{in_trash}   ·   Can be freed {}",
            activity::bytes(totals.disks_bytes),
            activity::bytes(totals.media_bytes),
            activity::bytes(totals.reclaimable_bytes),
        ))
        .show(ui);
        for note in &self.inventory.notes {
            caption(ui, note);
        }
        ui.add_space(gaps(ui).stack);
        let mut tabs = vec![
            Entry::new(Tab::Disks, format!("Virtual disks ({})", count(Tab::Disks))),
            Entry::new(Tab::Discs, format!("Discs and floppies ({})", count(Tab::Discs))),
        ];
        if trash {
            tabs.push(Entry::new(Tab::Trash, format!("Trash ({})", count(Tab::Trash))));
        } else if self.tab == Tab::Trash {
            self.tab = Tab::Disks;
        }
        let before = self.tab;
        ui.horizontal_wrapped(|ui| {
            Segmented::new("Kind of storage", Bind::bound(&mut self.tab), &tabs).show(ui);
            ui.add_space(gaps(ui).stack);
            if action(ui, "Refresh", "refresh", Variant::GHOST) {
                self.refresh(manager, session);
            }
            if action(ui, "Close", "x_circle", Variant::GHOST) {
                event = Some(Event::Close);
            }
        });
        if before != self.tab {
            self.selection = Selection::default();
            self.confirm = None;
        }
        ui.add_space(gaps(ui).inline);
        self.table(ui);
        ui.add_space(gaps(ui).item);
        if let Some(Confirm::Restore(id)) = self.confirm {
            if let Some(said) = self.restoring(ui, manager, session, id) {
                event = Some(said);
            }
        } else if let Some(confirm) = self.confirm.clone() {
            if let Some(said) = self.confirmation(ui, manager, session, &confirm) {
                event = Some(said);
            }
        } else {
            if let Some(chosen) = self.actions(ui, manager) {
                event = Some(chosen);
            }
            self.focus_question = self.confirm.is_some();
        }
        event
    }

    fn table(&mut self, ui: &mut Ui) {
        let tab = self.tab;
        let mut rows: Vec<&MediaItem> = self.inventory.items.iter().filter(|item| Tab::of(item) == tab).collect();
        sort_rows(&mut rows, self.sort.as_ref(), |a, b, column| match column {
            c if *c == SIZE => a.logical_bytes.cmp(&b.logical_bytes),
            c if *c == HOST => a.disk_bytes.cmp(&b.disk_bytes),
            c if *c == USED && tab == Tab::Trash => removed(a).cmp(&removed(b)),
            c if *c == USED => used_cell(a).to_lowercase().cmp(&used_cell(b).to_lowercase()),
            c if *c == KIND => a.kind.label().cmp(b.kind.label()),
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        });
        let column =
            |key, header: &'static str| ColumnSpec::new(key, header, ColumnWidth::Content).sortable().resizable();
        // The text columns share the width by these parts, so the table fits a window at its smallest size and a
        // long name is cut with an ellipsis. The selected row is written out in full below the table.
        let last =
            |header: &'static str| ColumnSpec::new(DETAIL, header, ColumnWidth::Content).at_most(0.17).resizable();
        let on_disk = column(HOST, "On disk").numeric();
        let columns = match tab {
            Tab::Disks => vec![
                column(NAME, "Disk").at_most(0.26),
                column(KIND, "Kind").at_most(0.16),
                column(SIZE, "Capacity").numeric(),
                on_disk,
                column(USED, "Used by").at_most(0.17),
                last("Format"),
            ],
            Tab::Discs => vec![
                column(NAME, "File").at_most(0.26),
                column(KIND, "Kind").at_most(0.16),
                column(SIZE, "Size").numeric(),
                on_disk,
                column(USED, "Used by").at_most(0.17),
                last("Where"),
            ],
            Tab::Trash => vec![
                column(NAME, "Disk of").at_most(0.3),
                column(SIZE, "Capacity").numeric(),
                on_disk,
                column(USED, "Removed"),
                last("Format"),
            ],
        };
        let (label, empty) = tab.words();
        let source = Rows(rows);
        // The page scrolls as a whole, so the table gets a height of its own: its rows, within limits.
        let height = (source.0.len().max(3) as f32 * 30. + 48.).min(340.);
        let out = ui
            .allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                Table::<PathBuf>::new(label, columns)
                    .striped(true)
                    .sort(self.sort.clone())
                    .empty(empty)
                    .select(craft_ui::contract::SelectMode::Single)
                    .selection(Bind::bound(&mut self.selection))
                    .id_salt(("media", tab))
                    .show_items(ui, &source, &mut |key, icx| {
                        let item = source.0.iter().find(|item| item.path == *key).expect("a listed row");
                        let row = ListRow::new(item.name.clone())
                            .cells(icx.cells())
                            .striped(icx.row.striped)
                            .cell(SIZE, size(item.logical_bytes))
                            .cell(HOST, if item.exists { size(item.disk_bytes) } else { "Missing".into() })
                            .cell(USED, used_cell(item))
                            .cell(DETAIL, brief(item));
                        if tab == Tab::Trash { row } else { row.cell(KIND, item.kind.label()) }
                    })
            })
            .inner;
        for event in &out.events {
            match event {
                CollectionEvent::Column(ColumnEvent::Sort { key, descending, .. }) => {
                    self.sort = Some(ColumnSort::new(key.clone(), *descending));
                }
                CollectionEvent::Selection { .. } => self.confirm = None,
                _ => {}
            }
        }
    }

    /// The buttons for the selected row. A button that is off says why when pointed at, and the same
    /// reason is written out below for a keyboard or a screen reader.
    fn actions(&mut self, ui: &mut Ui, manager: &Manager) -> Option<Event> {
        let mut event = None;
        let trash: Vec<_> = self.inventory.items.iter().filter(|item| item.trashed.is_some()).collect();
        let emptiable = trash.iter().filter(|item| item.deletable()).count();
        let Some(item) = self.selected().cloned() else {
            caption(ui, "Select a row to see where it is and what can be done with it.");
            if self.tab == Tab::Trash && !trash.is_empty() {
                ui.add_space(gaps(ui).inline);
                let reason = "BoxCraft leaves every folder in Trash alone. Select one to see why.";
                if danger(ui, "Empty Trash…", emptiable > 0, reason) {
                    self.confirm = Some(Confirm::AllTrash);
                }
                if emptiable == 0 {
                    caption(ui, reason);
                }
            }
            return None;
        };
        path_line(ui, &item.path);
        let kept_disk = matches!(item.kind, MediaKind::LeftoverDisk | MediaKind::PartlyDeletedDisk);
        if kept_disk {
            // One plain sentence: what the folder is and what can be done with it.
            let frees = size(item.disk_bytes);
            caption(
                ui,
                &if item.kind == MediaKind::PartlyDeletedDisk {
                    format!("Deleting it stopped partway. Delete it again to free the remaining {frees}.")
                } else {
                    format!("Kept when its machine was removed. Restore it, or delete it to free {frees}.")
                },
            );
        } else {
            caption(ui, &format!("{}   ·   {}", item.kind.label(), detail(&item)));
            let whose = if item.trashed.is_some() { "Belonged to" } else { "Used by" };
            caption(ui, &format!("{whose}: {}", used_by(&item)));
            if let Some(reason) = &item.kept_because {
                caption(ui, reason);
            }
        }
        ui.add_space(gaps(ui).inline);
        ui.horizontal_wrapped(|ui| {
            if item.exists && action(ui, "Show in file manager", "folder_open", Variant::SECONDARY) {
                event = Some(Event::Reveal(item.path.clone()));
            }
            for user in item.used_by.iter().take(3) {
                let label = format!("Go to {}", user.name);
                if Button::new(label).icon(IconId::new("arrow_right")).variant(Variant::SECONDARY).show(ui).clicked() {
                    event = Some(Event::GoTo(user.id));
                }
            }
            if is_disc(&item) && item.exists && !manager.machines().is_empty() {
                let button = Button::new("Choose for a machine")
                    .icon(IconId::new("folder_open"))
                    .popup(PopupKind::Menu)
                    .variant(Variant::SECONDARY)
                    .show(ui);
                Menu::new("Choose this disc for a machine").opened_by(&button.response, Trigger::Click).show(
                    ui,
                    |ui, _| {
                        for machine in manager.machines() {
                            if MenuItem::new(machine.config.name.clone()).show(ui).ran {
                                event = Some(Event::Attach(machine.id, item.path.clone()));
                            }
                        }
                    },
                );
            }
            let kept = item.kept_because.as_deref().unwrap_or_default();
            match (&item.trashed, item.place) {
                (Some(from), _) => {
                    if danger(ui, "Delete for good…", item.deletable(), kept) {
                        self.confirm = Some(Confirm::Trash(from.machine));
                    }
                    if trash.len() > 1
                        && danger(ui, "Empty Trash…", emptiable > 0, "BoxCraft leaves every folder in Trash alone.")
                    {
                        self.confirm = Some(Confirm::AllTrash);
                    }
                }
                (None, _) if kept_disk => {
                    if let Some(id) = item.machine
                        && item.kind == MediaKind::LeftoverDisk
                        && item.engine.is_some()
                        && action(ui, "Restore as a machine…", "plus", Variant::SECONDARY)
                    {
                        let saved = manager.kept_disks().ok().and_then(|kept| kept.into_iter().find(|k| k.id == id));
                        self.restore_name = saved.and_then(|kept| kept.name).unwrap_or_default();
                        self.confirm = Some(Confirm::Restore(id));
                    }
                    if let Some(id) = item.machine
                        && danger(ui, "Delete…", item.deletable(), kept)
                    {
                        self.confirm = Some(Confirm::Kept(id));
                    }
                    // Why it cannot go, beside the button and without pointing at it.
                    if !item.deletable() {
                        caption(ui, kept);
                    }
                }
                (None, MediaPlace::Library)
                    if !item.kind.is_disk() && danger(ui, "Delete…", item.deletable(), kept) =>
                {
                    self.confirm = Some(Confirm::File(item.name.clone()));
                }
                _ => {}
            }
        });
        event
    }

    /// The question before a deletion, with what goes and how much it frees.
    fn confirmation(
        &mut self,
        ui: &mut Ui,
        manager: &mut Manager,
        session: &[(MachineId, PathBuf)],
        confirm: &Confirm,
    ) -> Option<Event> {
        let trash = || self.inventory.items.iter().filter(|item| item.trashed.is_some() && item.deletable());
        let whose = |item: &MediaItem| match &item.trashed.as_ref().and_then(|from| from.name.clone()) {
            Some(name) => name.clone(),
            None => format!("a removed machine ({})", item.name),
        };
        let (question, about, button) = match confirm {
            Confirm::File(name) => {
                let bytes =
                    self.inventory.items.iter().find(|item| item.name == *name).and_then(|item| item.disk_bytes);
                (
                    format!("Delete {name} for good?"),
                    format!(
                        "This frees {} in the Media folder and cannot be undone. No machine uses the file.",
                        size(bytes)
                    ),
                    "Delete file",
                )
            }
            Confirm::Trash(id) => {
                let item = trash().find(|item| item.trashed.as_ref().is_some_and(|from| from.machine == *id))?;
                (
                    format!("Delete the disk of {} for good?", whose(item)),
                    format!(
                        "This frees {} and cannot be undone. The disk, its snapshots, firmware variables and TPM \
                         state in its Trash folder are deleted.",
                        size(item.disk_bytes)
                    ),
                    "Delete disk for good",
                )
            }
            Confirm::Kept(id) => {
                let item = self.inventory.items.iter().find(|item| item.kind.is_disk() && item.machine == Some(*id))?;
                (
                    format!("Delete {} for good?", item.name),
                    format!(
                        "This frees {} at once and cannot be undone. The disk, its snapshots, firmware variables and \
                         logs are deleted with the folder.",
                        size(item.disk_bytes)
                    ),
                    "Delete disk",
                )
            }
            Confirm::Restore(_) => return None,
            Confirm::AllTrash => {
                let names: Vec<_> = trash().map(whose).collect();
                let bytes = trash().map(|item| item.disk_bytes.unwrap_or(0)).sum();
                let kept = self.inventory.items.iter().filter(|item| item.trashed.is_some()).count() - names.len();
                (
                    format!("Delete {} from Trash for good?", plural(names.len())),
                    format!(
                        "This frees {} and cannot be undone. The disks belonged to: {}.{}",
                        activity::bytes(bytes),
                        names.join(", "),
                        match kept {
                            0 => String::new(),
                            1 => " 1 folder that BoxCraft leaves alone stays in Trash.".to_owned(),
                            kept => format!(" {kept} folders that BoxCraft leaves alone stay in Trash."),
                        }
                    ),
                    "Empty Trash",
                )
            }
        };
        Text::new(question).show(ui);
        caption(ui, &about);
        if let Some(item) = self.selected().filter(|_| *confirm != Confirm::AllTrash) {
            path_line(ui, &item.path);
        }
        ui.add_space(gaps(ui).inline);
        let (mut go, mut cancel) = (false, false);
        let focus = !ui.is_sizing_pass() && std::mem::take(&mut self.focus_question);
        ui.horizontal_wrapped(|ui| {
            go = action(ui, button, "trash", Variant::DANGER);
            let stay = Button::new("Cancel").icon(IconId::new("x_circle")).variant(Variant::SECONDARY).show(ui);
            // The keyboard lands on the button that deletes nothing.
            if focus {
                stay.response.request_focus();
            }
            cancel = stay.clicked();
        });
        if cancel {
            self.confirm = None;
        }
        if !go {
            return None;
        }
        // shortcut: deletes on the UI thread. A folder is a handful of files, so this returns at once;
        // move it to a job if a Trash folder ever takes long enough to stall a frame.
        let said = match confirm {
            Confirm::File(name) => match manager.remove_media_file(name, session) {
                Ok(removed) => format!("Deleted {name}. {} freed.", activity::bytes(removed.freed_bytes)),
                Err(error) => error,
            },
            Confirm::Restore(_) => return None,
            Confirm::Kept(id) => {
                let name = self.selected().map_or_else(|| id.to_string(), |item| item.name.clone());
                match manager.delete_kept_disk(*id) {
                    Ok(deleted) => format!("Deleted {name}. {} freed.", activity::bytes(deleted.bytes_freed)),
                    Err(error) => error,
                }
            }
            Confirm::Trash(_) | Confirm::AllTrash => {
                let only = if let Confirm::Trash(id) = confirm { Some(*id) } else { None };
                match manager.empty_trash(only) {
                    Ok(outcomes) => {
                        let gone = outcomes.iter().filter(|outcome| outcome.deleted);
                        let freed = gone.clone().map(|outcome| outcome.bytes).sum();
                        let kept: Vec<_> = outcomes.iter().filter_map(|outcome| outcome.reason.clone()).collect();
                        let mut said =
                            format!("Deleted {} from Trash. {} freed.", plural(gone.count()), activity::bytes(freed));
                        if !kept.is_empty() {
                            said += &format!(" Kept {}: {}", plural(kept.len()), kept.join(" "));
                        }
                        said
                    }
                    Err(error) => error,
                }
            }
        };
        self.refresh(manager, session);
        Some(Event::Said(said))
    }
}

impl Page {
    /// The name a kept disk becomes a machine under, before anything changes. The engine checks the
    /// disk and the name, so a refusal is said in the status line and nothing is registered.
    fn restoring(
        &mut self,
        ui: &mut Ui,
        manager: &mut Manager,
        session: &[(MachineId, PathBuf)],
        id: MachineId,
    ) -> Option<Event> {
        Text::new("Make this disk a machine again?").show(ui);
        caption(
            ui,
            "The machine is registered in place, powered off and disconnected from the network. Nothing is \
             copied and the disk is not changed. A disk kept before BoxCraft saved definitions gets a new \
             machine's settings and needs a name.",
        );
        if let Some(item) = self.selected() {
            path_line(ui, &item.path);
        }
        ui.add_space(gaps(ui).inline);
        let focus = !ui.is_sizing_pass() && std::mem::take(&mut self.focus_question);
        let field = TextField::new("Machine name", Bind::bound(&mut self.restore_name)).placeholder("Machine name");
        // The keyboard lands in the name, which is what this question asks for. Enter restores.
        let field = if focus { field.submits().request_focus(FocusRequest::Take) } else { field.submits() };
        let submitted = field.show(ui).submitted;
        let (mut go, mut cancel) = (submitted, false);
        ui.horizontal_wrapped(|ui| {
            go |= action(ui, "Restore machine", "plus", Variant::PRIMARY);
            cancel = action(ui, "Cancel", "x_circle", Variant::SECONDARY);
        });
        if cancel {
            self.confirm = None;
        }
        if !go {
            return None;
        }
        let name = Some(self.restore_name.trim().to_owned()).filter(|name| !name.is_empty());
        match manager.restore_kept_disk(id, name) {
            Ok(restored) => {
                self.refresh(manager, session);
                Some(Event::Restored(
                    restored.id,
                    format!("{} is a machine again. {}", restored.name, restored.notes.join(" ")),
                ))
            }
            Err(error) => Some(Event::Said(error)),
        }
    }
}

/// Where an item is, wrapped over as many lines as the path needs. The text can be selected and
/// copied, and a screen reader gets it as the value of a label named Path.
fn path_line(ui: &mut Ui, path: &std::path::Path) {
    let text = path.display().to_string();
    SelectableText::new("Path", &text).multiline().show(ui);
}

fn plural(count: usize) -> String {
    if count == 1 { "1 disk".into() } else { format!("{count} disks") }
}

/// A red button that also says why when it is off and pointed at. Each caller writes the reason out too.
fn danger(ui: &mut Ui, label: &'static str, enabled: bool, reason: &str) -> bool {
    let mut button = Button::new(label).icon(IconId::new("trash")).variant(Variant::DANGER).enabled(enabled);
    if !enabled {
        button = button.tooltip(TooltipSpec::new(label).disabled_text(reason.to_owned()));
    }
    button.show(ui).clicked()
}

impl crate::Desktop {
    /// The discs this window holds for its machines. Off Linux they are saved nowhere else.
    fn session_discs(&self) -> Vec<(MachineId, PathBuf)> {
        self.media.iter().map(|(id, path)| (*id, path.clone())).collect()
    }

    pub(super) fn open_media_library(&mut self) {
        // Another client may have removed a machine or deleted a disk since this window read the library.
        if let Err(error) = self.manager.reload() {
            self.message = error.to_string();
        }
        self.files = Some(Page::new(&self.manager, &self.session_discs()));
    }

    pub(super) fn media_library_page(&mut self, ui: &mut Ui) {
        let session = self.session_discs();
        let Some(page) = &mut self.files else { return };
        match page.show(ui, &mut self.manager, &session) {
            Some(Event::Close) => self.files = None,
            Some(Event::GoTo(id)) => self.select(Some(id)),
            Some(Event::Reveal(path)) => {
                self.reveal(path.clone());
                self.message = format!("Shown in the file manager: {}", path.display());
            }
            Some(Event::Said(text)) => self.message = text,
            Some(Event::Restored(id, text)) => {
                self.select(Some(id));
                self.message = text;
            }
            Some(Event::Attach(id, path)) => {
                let name = self.manager.get(id).map(|machine| machine.config.name.clone()).unwrap_or_default();
                let file = path.file_name().map(|file| file.to_string_lossy().into_owned()).unwrap_or_default();
                self.attach(Some(id), path);
                // A refusal to save the disc is already in the status line.
                if self.message.is_empty() {
                    self.message = format!("{file} chosen for {name}.");
                }
                let session = self.session_discs();
                if let Some(page) = &mut self.files {
                    page.refresh(&mut self.manager, &session);
                }
            }
            None => {}
        }
    }
}

/// Nothing leaves Trash on the first button, and Cancel keeps it.
#[test]
fn a_disk_in_trash_is_deleted_only_after_the_question_is_answered() {
    use crate::shots::Late;
    use std::cell::RefCell;
    use std::rc::Rc;
    let folder = tempfile::tempdir().expect("scratch folder");
    let library = folder.path().join("library.json");
    let trash = folder.path().join("library.json.machines").join(format!("{}.trash", MachineId::new_v4()));
    std::fs::create_dir_all(&trash).expect("trash folder");
    #[cfg(unix)]
    for dir in [trash.parent().expect("machines folder"), trash.as_path()] {
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).expect("private");
    }
    std::fs::write(trash.join("disk.qcow2"), [7; 64]).expect("disk");
    let app = Rc::new(RefCell::new(Late(None, library, None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.settle();
    app.borrow_mut().0.as_mut().expect("desktop").open_media_library();
    fixture.settle();
    let mut click = |label: &str| {
        let target = fixture.by_label(label).unwrap_or_else(|| panic!("{label} on the page"));
        fixture.click(&target);
        fixture.settle();
    };
    click("Trash (1)");
    click(&trash.file_stem().expect("id").to_string_lossy());
    click("Delete for good…");
    assert!(trash.join("disk.qcow2").is_file());
    click("Cancel");
    assert!(trash.join("disk.qcow2").is_file());
    click("Delete for good…");
    click("Delete disk for good");
    assert!(!trash.exists());
    assert!(app.borrow().0.as_ref().expect("desktop").message.contains("Deleted 1 disk"));
}

/// A kept disk is deleted from its row after a question that says what it frees, and then its row and its
/// space leave the page.
#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn a_kept_disk_is_deleted_from_its_row_and_the_totals_follow() {
    use crate::shots::Late;
    use std::cell::RefCell;
    use std::rc::Rc;
    let folder = tempfile::tempdir().expect("scratch folder");
    let library = folder.path().join("library.json");
    let (id, disk) = (MachineId::new_v4(), MachineId::new_v4());
    let kept = folder.path().join("library.json.machines").join(id.to_string());
    std::fs::create_dir_all(&kept).expect("kept folder");
    for dir in [kept.parent().expect("machines folder"), kept.as_path()] {
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).expect("private");
    }
    let spec = format!(
        r#"{{"version":1,"machine":"{id}","disk":{{"id":"{disk}","gib":1,"architecture":"x86_64","firmware":"bios"}},"code":null}}"#
    );
    for (name, bytes) in [("spec.json", spec.as_bytes()), ("disk.qcow2", &[7; 1 << 16][..])] {
        std::fs::write(kept.join(name), bytes).expect(name);
        std::fs::set_permissions(kept.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o600)).expect(name);
    }
    let app = Rc::new(RefCell::new(Late(None, library, None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 700.));
    fixture.settle();
    app.borrow_mut().0.as_mut().expect("desktop").open_media_library();
    fixture.settle();
    let names = |fixture: &craft_ui::testing::Fixture| -> Vec<String> {
        let tree = fixture.tree();
        tree.keys().into_iter().filter_map(|key| tree.name_of(key).map(str::to_owned)).collect()
    };
    assert!(!names(&fixture).iter().any(|name| name.starts_with("Trash")), "no Trash without old items");
    let mut click = |label: &str| {
        let target = fixture.by_label(label).unwrap_or_else(|| panic!("{label} on the page"));
        fixture.click(&target);
        fixture.settle();
    };
    click(&id.to_string());
    click("Delete…");
    click("Cancel");
    assert!(kept.join("disk.qcow2").is_file());
    click("Delete…");
    click("Delete disk");
    assert!(!kept.exists());
    let said = app.borrow().0.as_ref().expect("desktop").message.clone();
    assert!(said.contains("freed"), "{said}");
    assert!(!names(&fixture).iter().any(|name| name == &id.to_string()), "the row is gone");
    assert!(names(&fixture).iter().any(|name| name.starts_with("Disks 0 B")), "{:?}", names(&fixture));
}
