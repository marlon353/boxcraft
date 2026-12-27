//! Stage host folder shares until the whole list can be saved. The guest mounts them itself.
use super::*;
use crate::drives::Response;
use boxcraft_engine::{Machine, Share};
use craft_ui::choice::Checkbox;

#[derive(Default)]
pub(super) struct Folders {
    rows: Vec<Row>,
    next_id: usize,
    error: String,
    /// This machine's engine serves folders over virtiofs. Otherwise it serves them over 9p.
    virtiofs: bool,
}

struct Row {
    id: usize,
    share: Share,
}

impl Folders {
    pub fn new(saved: &[Share], virtiofs: bool) -> Self {
        let mut folders = Self { virtiofs, ..Self::default() };
        for share in saved {
            folders.push(share.clone());
        }
        folders
    }

    fn push(&mut self, share: Share) {
        self.rows.push(Row { id: self.next_id, share });
        self.next_id += 1;
    }

    /// A folder chosen in the system dialog. The tag starts as the folder name and stays editable.
    pub fn add(&mut self, path: &std::path::Path) {
        let name = path.file_name().map(|name| name.to_string_lossy()).unwrap_or_default();
        let tag: String =
            name.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).take(31).collect();
        let tag = tag.trim_start_matches(['-', '_']).to_owned();
        self.push(Share { tag, path: path.to_string_lossy().into_owned(), read_only: true });
        self.error.clear();
    }

    fn read(&self) -> Result<Vec<Share>, String> {
        self.rows
            .iter()
            .enumerate()
            .map(|(n, row)| {
                let share = Share { path: row.share.path.trim().into(), ..row.share.clone() };
                share.validate().map(|()| share).map_err(|e| format!("Folder {}. {e}.", n + 1))
            })
            .collect()
    }

    pub fn show(&mut self, ui: &mut Ui, machine: &Machine) -> Response {
        let virtiofs = self.virtiofs;
        heading(ui, &format!("Shared folders   ·   {}", machine.config.name));
        let kind = if virtiofs { "virtiofs" } else { "9p" };
        caption(
            ui,
            &format!(
                "Offer host folders to this machine on its next start from disk. A Linux guest with {kind} support mounts each one with the command shown. Nothing is mounted automatically. Live ISO and guided setup never receive host folders."
            ),
        );
        ui.add_space(space(ui).pad.regular);
        section(ui, "Host folder and guest tag");
        caption(
            ui,
            "Folders are read-only unless you clear the box. A writable folder lets the guest create, change and delete files there as your host account.",
        );
        Divider::horizontal().show(ui);
        let mut remove = None;
        for (i, row) in self.rows.iter_mut().enumerate() {
            if ui.push_id(row.id, |ui| row.show(ui, virtiofs)).inner {
                remove = Some(i);
            }
        }
        if let Some(i) = remove {
            self.rows.remove(i);
            self.error.clear();
        }
        if self.rows.is_empty() {
            caption(ui, "No folders shared.");
        }
        let mut result = Response::None;
        ui.horizontal_wrapped(|ui| {
            if Button::new("Add folder…")
                .icon(IconId::new("plus"))
                .variant(Variant::SECONDARY)
                .enabled(self.rows.len() < Share::MAX)
                .show(ui)
                .clicked()
            {
                result = Response::ChooseFolder;
            }
            // The system folder dialog can be unavailable. A typed path is checked the same way on save.
            if Button::new("Enter a path").enabled(self.rows.len() < Share::MAX).show(ui).clicked() {
                self.push(Share { tag: String::new(), path: String::new(), read_only: true });
            }
            caption(ui, &format!("{} of {} folders", self.rows.len(), Share::MAX));
        });
        Divider::horizontal().show(ui);
        if !self.error.is_empty() {
            problem(ui, &self.error);
        }
        ui.horizontal_wrapped(|ui| {
            if action(ui, "Save folders", "check", Variant::PRIMARY) {
                match self.read() {
                    Ok(shares) => result = Response::SaveShares(shares),
                    Err(e) => self.error = e,
                }
            }
            if super::cancel(ui) {
                result = Response::Back;
            }
        });
        result
    }
}

impl Row {
    fn show(&mut self, ui: &mut Ui, virtiofs: bool) -> bool {
        let share = &mut self.share;
        ui.horizontal_wrapped(|ui| {
            TextField::new("Tag", Bind::bound(&mut share.tag))
                .id_salt("Tag")
                .placeholder("Tag")
                .width_chars(14)
                .show(ui);
            TextField::new("Host folder", Bind::bound(&mut share.path))
                .id_salt("Host folder")
                .placeholder("Host folder")
                .width_chars(38)
                .show(ui);
            Checkbox::new(Bind::bound(&mut share.read_only)).label("Read-only").show(ui);
        });
        let command = share.validate().is_ok().then(|| share.mount_command(virtiofs));
        if let Some(command) = &command {
            caption(ui, &format!("In the guest:  {command}"));
        }
        let remove = ui
            .horizontal_wrapped(|ui| {
                if let Some(command) = command
                    && action(ui, "Copy command", "copy", Variant::GHOST)
                {
                    ui.ctx().copy_text(command);
                }
                action(ui, "Remove", "trash", Variant::GHOST)
            })
            .inner;
        ui.add_space(gaps(ui).inline);
        remove
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chosen_folder_starts_read_only_and_invalid_rows_block_the_whole_save() {
        let mut folders = Folders::default();
        folders.add(std::path::Path::new("/srv/_My Docs (2026)"));
        let saved = folders.read().unwrap();
        assert_eq!(saved[0].tag, "MyDocs2026");
        assert!(saved[0].read_only);
        folders.add(std::path::Path::new("/srv/…"));
        assert!(folders.read().unwrap_err().starts_with("Folder 2."));
        folders.rows[1].share.tag = "other".into();
        folders.rows[1].share.read_only = false;
        assert_eq!(folders.read().unwrap()[1].to_string(), "other:rw=/srv/…");
    }
}
