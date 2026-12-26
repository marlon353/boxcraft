//! The contributor credits on the About page: who made BoxCraft, and the AI models that helped.
//! The tables come from the engine, which the build bakes in. Nothing is read or fetched here.
use super::{caption, gaps, section};
use boxcraft_engine::credits::{
    CONTRIBUTORS, Contributor, MODELS, NameMode, SortKey, TOTAL_COMMITS, day, grouped, sorted,
};
use craft_behavior::ColumnWidth;
use craft_behavior::IconId;
use craft_theme::Variant;
use craft_ui::buttons::{Button, Link};
use craft_ui::choice::Segmented;
use craft_ui::contract::{Bind, Entry, Gap, Props as _, Show as _, ShowContainer as _};
use craft_ui::display::Text;
use craft_ui::layout::GridFit;
use craft_ui::layout_components::Grid;
use craft_ui::pickers::ComboBox;
use egui::Ui;

/// How the list is shown in this window. Not saved.
pub(super) struct View {
    names: NameMode,
    key: SortKey,
    ascending: bool,
}

impl Default for View {
    fn default() -> Self {
        let key = SortKey::default();
        Self { names: NameMode::default(), key, ascending: key.default_ascending() }
    }
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", grouped(n), if n == 1 { one } else { many })
}

impl View {
    pub(super) fn show(&mut self, ui: &mut Ui) {
        self.contributors(ui, CONTRIBUTORS, TOTAL_COMMITS);
        ui.add_space(gaps(ui).item);
        models(ui);
    }

    fn contributors(&mut self, ui: &mut Ui, all: &[Contributor], commits: u64) {
        section(ui, "Contributors");
        if all.is_empty() {
            caption(ui, "No contributor data was built into this copy.");
            return;
        }
        caption(
            ui,
            &format!(
                "{}   ·   {}. Everyone is credited by GitHub username. A display or real name is shown only for people who added one themselves.",
                plural(all.len() as u64, "contributor", "contributors"),
                plural(commits, "commit", "commits"),
            ),
        );
        let names: Vec<_> = NameMode::ALL.into_iter().map(|mode| Entry::new(mode, mode.label())).collect();
        // The picker holds text, so the key travels as its label.
        let keys: Vec<_> =
            SortKey::ALL.into_iter().map(|key| Entry::new(key.label().to_owned(), key.label())).collect();
        ui.horizontal_wrapped(|ui| {
            Segmented::new("Contributor names", Bind::bound(&mut self.names), &names).show(ui);
            ui.add_space(gaps(ui).stack);
            let mut chosen = self.key.label().to_owned();
            ComboBox::new("Sort contributors by", Bind::bound(&mut chosen), &keys)
                .id_salt("Sort contributors by")
                .show(ui);
            if let Some(key) = SortKey::ALL.into_iter().find(|key| key.label() == chosen && *key != self.key) {
                self.key = key;
                self.ascending = key.default_ascending();
            }
            // The icon marks this as the control that turns the order round, not a caption.
            let (order, icon) =
                if self.ascending { ("Ascending", "sort_ascending") } else { ("Descending", "sort_descending") };
            if Button::new(order).icon(IconId::new(icon)).variant(Variant::GHOST).show(ui).clicked() {
                self.ascending = !self.ascending;
            }
        });
        ui.add_space(gaps(ui).tight);
        table(7).show(ui, |ui, _| {
            for title in
                ["Name", "Merged PRs", "Commits", "Lines added", "Lines deleted", "First commit", "Last commit"]
            {
                caption(ui, title);
            }
            for person in sorted(all, self.names, self.key, self.ascending) {
                // The link opens the profile itself and tells assistive technology where it leads.
                Link::new(person.name(self.names)).url(person.profile_url()).tooltip(person.summary()).show(ui);
                for cell in [
                    grouped(person.prs),
                    grouped(person.commits),
                    grouped(person.lines_added),
                    grouped(person.lines_deleted),
                    day(person.first_commit).to_owned(),
                    day(person.last_commit).to_owned(),
                ] {
                    Text::new(cell).show(ui);
                }
            }
        });
    }
}

/// A table of `columns` columns, each as wide as its widest cell, that keeps its columns in a narrow window.
fn table(columns: usize) -> Grid {
    Grid::of_columns(vec![ColumnWidth::Content; columns]).fit(GridFit::Fixed).gap(Gap::Item)
}

fn models(ui: &mut Ui) {
    section(ui, "AI models");
    if MODELS.is_empty() {
        caption(ui, "No model credits were built into this copy.");
        return;
    }
    caption(ui, "Named in the Co-Authored-By lines of commits.");
    table(5).show(ui, |ui, _| {
        for title in ["Company", "Model", "Version", "Commits", "Share of commits"] {
            caption(ui, title);
        }
        for model in MODELS {
            for cell in [
                model.company.to_owned(),
                model.model.to_owned(),
                model.version.to_owned(),
                grouped(model.commits),
                share(model.commits, model.share(TOTAL_COMMITS)),
            ] {
                Text::new(cell).show(ui);
            }
        }
    });
}

/// A share in whole percent. A model with commits is never shown as 0%.
fn share(commits: u64, percent: u64) -> String {
    if commits > 0 && percent == 0 { "<1%".into() } else { format!("{percent}%") }
}

#[test]
fn a_small_share_is_not_shown_as_nothing() {
    assert_eq!(share(1, 0), "<1%");
    assert_eq!(share(0, 0), "0%");
    assert_eq!(share(40, 21), "21%");
}

#[test]
fn a_new_sort_key_starts_in_its_natural_direction() {
    let view = View::default();
    assert_eq!((view.names, view.key, view.ascending), (NameMode::Username, SortKey::FirstCommit, true));
    assert_eq!(plural(1, "commit", "commits"), "1 commit");
    assert_eq!(plural(1200, "commit", "commits"), "1,200 commits");
}
