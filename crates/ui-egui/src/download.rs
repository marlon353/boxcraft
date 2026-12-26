//! Network and hashing work happens outside the frame loop.
use super::*;
use boxcraft_engine::Architecture;
use boxcraft_engine::catalog::{self, IMAGES, Image, TransferRate};
use boxcraft_engine::osinfo::{self, Reference};
use craft_behavior::Proposal;
use craft_ui::contract::{PopupKind, ShowContainer as _, Trigger};
use craft_ui::display::{Divider, Elide, Progress};
use craft_ui::menu::{Menu, MenuItem};
use craft_ui::runtime::access::{Politeness, announce};
use craft_ui::runtime::env::Env;
use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver},
};

craft_ui::words! {
    /// The words of the Download page.
    struct DownloadWords {
        /// The search field's name and its placeholder, one text so the name is what the field shows.
        search: "isoDownload.search" = "Search installers";
        /// A transfer's rate: `{mib}` is mebibytes per second, as `4.2`.
        rate: template "isoDownload.rate" = "{mib} MiB/s";
        /// The time a transfer still needs: `{time}` is `1:29:55` or `0:42`.
        time_left: template "isoDownload.timeLeft" = "{time} left";
        /// Announced when an image has downloaded, or a file already here passed its check, and opens in setup.
        ready: template "isoDownload.ready" = "{name} is ready";
        /// Announced when a transfer fails: `{error}` says why.
        failed: template "isoDownload.failed" = "{name} did not download: {error}";
    }
}

#[derive(Default)]
pub(super) struct Catalog {
    query: String,
    filters: Filters,
    job: Option<Job>,
    error: String,
    osinfo: Vec<Reference>,
    osinfo_job: Option<Receiver<Result<Vec<Reference>, String>>>,
    osinfo_status: String,
    osinfo_page: usize,
    osinfo_started: bool,
    cache: HashMap<&'static str, PathBuf>,
    cache_scan: Option<CacheScan>,
    destination: Option<PathBuf>,
}

/// A transfer's phase, bytes done and total, as its worker last reported them.
type Reported = Arc<Mutex<(&'static str, u64, u64)>>;

struct Job {
    name: String,
    pinned: bool,
    progress: Reported,
    cancel: Arc<AtomicBool>,
    result: Receiver<Result<PathBuf, String>>,
    started: Instant,
    rate: TransferRate,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct CacheScan {
    cancel: Arc<AtomicBool>,
    result: Receiver<HashMap<&'static str, PathBuf>>,
}

impl Drop for CacheScan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Desktop {
    /// Closing the window during a transfer would end it without removing its partial file, so the window
    /// stays open until the download finishes or Cancel download removes it.
    pub(super) fn poll_download(&mut self, ctx: &Context) {
        if self.catalog.as_ref().is_some_and(|catalog| catalog.job.is_some())
            && ctx.input(|input| input.viewport().close_requested())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.message = "Wait for the download to finish or choose Cancel download before closing.".into();
        }
    }
}

pub(super) enum Event {
    Close,
    Use { path: PathBuf, pinned: bool },
}

const WINDOWS_INSTALLERS: &[(&str, Architecture, &str)] = &[
    ("Windows 11 (Arm64)", Architecture::Aarch64, "https://www.microsoft.com/en-us/software-download/windows11arm64"),
    ("Windows 11 (x86-64)", Architecture::X86_64, "https://www.microsoft.com/en-us/software-download/windows11"),
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Architectures {
    #[default]
    ThisComputer,
    All,
    Exact(Architecture),
}

impl Architectures {
    const OPTIONS: [Self; 5] = [
        Self::ThisComputer,
        Self::All,
        Self::Exact(Architecture::Aarch64),
        Self::Exact(Architecture::X86_64),
        Self::Exact(Architecture::X86),
    ];

    fn label(self) -> &'static str {
        match self {
            Self::ThisComputer => "For this computer",
            Self::All => "All architectures",
            Self::Exact(arch) => arch.label(),
        }
    }

    fn includes(self, arch: Architecture, host: Architecture, legacy_x86: bool) -> bool {
        match self {
            Self::ThisComputer => arch == host || (arch == Architecture::X86 && legacy_x86),
            Self::All => true,
            Self::Exact(wanted) => wanted == arch,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Filters {
    arch: Architectures,
    popular: bool,
    downloaded: bool,
}

impl Filters {
    fn includes_arch(self, arch: Architecture) -> bool {
        self.arch.includes(
            arch,
            Architecture::Native.resolved(),
            cfg!(all(target_arch = "x86_64", any(target_os = "linux", target_os = "windows"))),
        )
    }

    fn includes_microsoft_link(self, arch: Architecture) -> bool {
        // These leave the app for Microsoft's site and do not suggest host compatibility.
        !self.downloaded && (self.arch == Architectures::ThisComputer || self.includes_arch(arch))
    }

    fn includes_source(self, popular: bool, cached: bool) -> bool {
        (!self.popular || popular) && (!self.downloaded || cached)
    }

    fn summary(self) -> String {
        let mut summary = self.arch.label().to_owned();
        if self.popular {
            summary.push_str(" · Popular only");
        }
        if self.downloaded {
            summary.push_str(" · Downloaded only");
        }
        summary
    }

    fn show(&mut self, ui: &mut Ui) {
        let button = Button::new("Filters")
            .icon(IconId::new("funnel"))
            .popup(PopupKind::Menu)
            .variant(Variant::SECONDARY)
            .show(ui);
        Menu::new("Installer filters").opened_by(&button.response, Trigger::Click).show(ui, |ui, _| {
            MenuItem::new("Architecture").enabled(false).show(ui);
            for choice in Architectures::OPTIONS {
                if MenuItem::new(choice.label()).radio_mark(self.arch == choice).keep_open(true).show(ui).ran {
                    self.arch = choice;
                }
            }
            Divider::horizontal().show(ui);
            if MenuItem::new("Popular only").check(self.popular).keep_open(true).show(ui).ran {
                self.popular = !self.popular;
            }
            if MenuItem::new("Downloaded only").check(self.downloaded).keep_open(true).show(ui).ran {
                self.downloaded = !self.downloaded;
            }
            Divider::horizontal().show(ui);
            if MenuItem::new("Reset filters").enabled(*self != Self::default()).show(ui).ran {
                *self = Self::default();
            }
        });
    }
}

impl Catalog {
    fn load_osinfo(&mut self, ctx: Context) {
        let (tx, rx) = mpsc::channel();
        self.osinfo_job = Some(rx);
        self.osinfo.clear();
        self.osinfo_page = 0;
        self.osinfo_started = true;
        self.osinfo_status = "Loading more installers…".into();
        std::thread::spawn(move || {
            let _ = tx.send(osinfo::bundled());
            ctx.request_repaint();
        });
    }

    pub(super) fn show(&mut self, ui: &mut Ui, dir: PathBuf) -> Option<Event> {
        let bounds = ui.available_rect_before_wrap();
        let (width, columns) = catalog_layout(bounds.width());
        let left = bounds.left() + (bounds.width() - width) / 2.;
        let content =
            egui::Rect::from_min_max(egui::pos2(left, bounds.top()), egui::pos2(left + width, bounds.bottom()));
        ui.scope_builder(egui::UiBuilder::new().max_rect(content), |ui| {
            ui.set_width(width);
            self.show_contents(ui, dir, columns)
        })
        .inner
    }

    fn load_cache(&mut self, destination: &Path, legacy: PathBuf, ctx: Context) {
        let dirs = [destination.to_path_buf(), legacy];
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, result) = mpsc::channel();
        self.cache_scan = Some(CacheScan { cancel, result });
        std::thread::spawn(move || {
            let mut matches = HashMap::new();
            for image in IMAGES {
                if worker_cancel.load(Ordering::Relaxed) {
                    return;
                }
                let mut progress = |_, _, _| !worker_cancel.load(Ordering::Relaxed);
                let locations = if dirs[0] == dirs[1] { &dirs[..1] } else { &dirs[..] };
                for dir in locations {
                    if matches!(catalog::verify_cached(image.id, dir, &mut progress), Ok(Some(_))) {
                        matches.insert(image.id, dir.clone());
                        break;
                    }
                }
            }
            let _ = tx.send(matches);
            ctx.request_repaint();
        });
    }

    fn show_contents(&mut self, ui: &mut Ui, legacy: PathBuf, columns: usize) -> Option<Event> {
        let destination = if let Some(dst) = &self.destination {
            dst.clone()
        } else {
            let dst = catalog::download_directory(&legacy);
            self.load_cache(&dst, legacy.clone(), ui.ctx().clone());
            self.destination = Some(dst.clone());
            dst
        };
        if let Some(scan) = &self.cache_scan {
            match scan.result.try_recv() {
                Ok(matches) => {
                    self.cache = matches;
                    self.cache_scan = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.cache_scan = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if !self.osinfo_started {
            self.load_osinfo(ui.ctx().clone());
        }
        heading(ui, "Download an operating system");
        caption(ui, "Find an installer for your virtual machine.");
        ui.add_space(space(ui).pad.regular);
        if let Some(job) = &mut self.job {
            let (phase, n, total) = *job.progress.lock().unwrap();
            let pinned = job.pinned;
            let words = Env::of(ui).words::<DownloadWords>();
            // Sampled every frame, also while nothing arrives, so a stall slows the rate down.
            job.rate.sample(phase, job.started.elapsed().as_secs_f64(), n);
            Text::new(job.name.clone()).role(TypeRole::Title).show(ui);
            let mut detail = if total == 0 && n == 0 {
                phase.to_owned()
            } else if total == 0 {
                format!("{phase}   ·   {:.0} MiB", n as f64 / 1048576.)
            } else {
                format!(
                    "{phase}   ·   {:.0} / {:.0} MiB   ·   {:.1}%",
                    n as f64 / 1048576.,
                    total as f64 / 1048576.,
                    n as f64 * 100. / total as f64
                )
            };
            if let Some(rate) = job.rate.per_second() {
                let mib = format!("{:.1}", rate / 1048576.);
                detail += &format!("   ·   {}", words.rate.fill(&[("mib", &mib)]));
            }
            if let Some(left) = job.rate.left(total) {
                // A part second still to go reads as a whole one, so a running transfer never says 0:00.
                let left = Duration::from_secs(left.as_secs() + u64::from(left.subsec_nanos() > 0));
                let time = Env::of(ui).format().clock(left);
                detail += &format!("   ·   {}", words.time_left.fill(&[("time", &time)]));
            }
            caption(ui, &detail);
            // The same progress for assistive technology: a progress indicator named by the image and its phase,
            // with its fraction as the value. A transfer of unknown size has no end, so it reports none.
            let bar = if total == 0 { Progress::indeterminate() } else { Progress::new(n as f32 / total as f32) };
            bar.label(format!("{}: {phase}", job.name)).sizing(Sizing::FillWidth).show(ui);
            if action(ui, "Cancel download", "x_circle", Variant::SECONDARY) {
                job.cancel.store(true, Ordering::Relaxed);
            }
            ui.ctx().request_repaint_after(Duration::from_millis(150));
            let name = job.name.as_str();
            match job.result.try_recv() {
                Ok(Ok(path)) => {
                    announce(ui.ctx(), words.ready.fill(&[("name", name)]), Politeness::Polite);
                    self.job = None;
                    return Some(Event::Use { path, pinned });
                }
                Ok(Err(e)) => {
                    // A cancel the person asked for is no surprise; a failure interrupts.
                    if job.cancel.load(Ordering::Relaxed) {
                        announce(ui.ctx(), e.clone(), Politeness::Polite);
                    } else {
                        announce(ui.ctx(), words.failed.fill(&[("name", name), ("error", &e)]), Politeness::Assertive);
                    }
                    self.error = e;
                    if pinned {
                        // Re-evaluate the affordance if a file disappeared or changed since the background scan.
                        self.load_cache(&destination, legacy.clone(), ui.ctx().clone());
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(_) => {
                    self.error = "Download worker stopped".into();
                    let error = self.error.as_str();
                    announce(ui.ctx(), words.failed.fill(&[("name", name), ("error", error)]), Politeness::Assertive);
                }
            }
            self.job = None;
        }
        if ui
            .horizontal(|ui| {
                if action(ui, "Back", "arrow_left_fixed", Variant::GHOST) {
                    self.error.clear();
                    return true;
                }
                let previous = self.filters;
                self.filters.show(ui);
                if previous != self.filters {
                    self.osinfo_page = 0;
                }
                let search = Env::of(ui).words::<DownloadWords>().search.clone();
                let search = TextField::search(search.clone(), Bind::bound(&mut self.query))
                    .placeholder(search)
                    .sizing(Sizing::FillWidth)
                    .show(ui);
                if search.response.changed() {
                    self.osinfo_page = 0;
                }
                false
            })
            .inner
        {
            return Some(Event::Close);
        }
        caption(ui, &self.filters.summary());
        if !self.error.is_empty() {
            problem(ui, &self.error);
        }
        if let Some(job) = &self.osinfo_job {
            match job.try_recv() {
                Ok(Ok(rows)) => {
                    self.osinfo_status.clear();
                    self.osinfo = rows;
                    osinfo::sort_for_browse(&mut self.osinfo);
                    self.osinfo_job = None;
                }
                Ok(Err(e)) => {
                    self.osinfo_status = format!("Could not load the included installer catalog: {e}");
                    self.osinfo_job = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.osinfo_status = "Catalog reader stopped.".into();
                    self.osinfo_job = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.filters.includes_source(false, false) && !self.osinfo_status.is_empty() {
            caption(ui, &self.osinfo_status);
        }
        let query = self.query.to_lowercase();
        let mut found = false;
        for section in ["Popular installers", "More current installers", "Older releases"] {
            let mut rows: Vec<_> = IMAGES
                .iter()
                .filter(|image| {
                    image_section(image.id) == section
                        && self
                            .filters
                            .includes_source(section == "Popular installers", self.cache.contains_key(image.id))
                        && self.filters.includes_arch(image.arch)
                        && image.name.to_lowercase().contains(&query)
                })
                .map(Installer::Pinned)
                .collect();
            if section == "Popular installers" && !self.filters.downloaded {
                rows.extend(
                    catalog::ROLLING_INSTALLERS
                        .iter()
                        .filter(|image| {
                            self.filters.includes_arch(image.arch) && image.name.to_lowercase().contains(&query)
                        })
                        .map(Installer::Rolling),
                );
                rows.extend(
                    WINDOWS_INSTALLERS
                        .iter()
                        .filter(|(name, arch, _)| {
                            self.filters.includes_microsoft_link(*arch) && name.to_lowercase().contains(&query)
                        })
                        .copied()
                        .map(|(name, _, url)| Installer::Windows { name, url }),
                );
            }
            if rows.is_empty() {
                continue;
            }
            found = true;
            ui.add_space(gaps(ui).stack);
            heading(ui, section);
            let mut picked = None;
            installer_rows(ui, &rows, columns, |ui, installer| match *installer {
                Installer::Pinned(image) => {
                    let cached = self.cache.get(image.id);
                    let checking = cached.is_none()
                        && self.cache_scan.is_some()
                        && (destination.join(image.filename).is_file() || legacy.join(image.filename).is_file());
                    let domain = image.url.split('/').nth(2).unwrap_or_default();
                    let details = format!(
                        "{}   ·   {:.0} MiB   ·   {domain}",
                        image.arch.label(),
                        image.download_size as f64 / 1048576.
                    );
                    let item = format!(
                        "{} ({}, {:.0} MiB)",
                        image.name,
                        image.arch.label(),
                        image.download_size as f64 / 1048576.
                    );
                    if installer_row(ui, image.name, image.name, &details, |ui| {
                        iso_action(ui, &item, cached.is_some(), checking)
                    }) {
                        picked = Some(Transfer::Pinned { image, cached: cached.cloned() });
                    }
                }
                Installer::Rolling(image) => {
                    let domain = image.url.split('/').nth(2).unwrap_or_default();
                    let details = format!("{}   ·   Rolling nightly   ·   {domain}", image.arch.label());
                    let item = format!("{} ({})", image.name, image.arch.label());
                    if installer_row(ui, image.name, image.name, &details, |ui| iso_action(ui, &item, false, false)) {
                        picked = Some(Transfer::Rolling(image));
                    }
                }
                Installer::Windows { name, url } => {
                    // This one leaves the app for Microsoft's site, and its button says so.
                    installer_row(ui, "Windows", name, "Microsoft download page", |ui| {
                        if iso_button("Open page", format!("Open page for {name}"), "globe").show(ui).clicked() {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                        }
                    });
                }
            });
            if let Some(picked) = picked {
                self.start_transfer(picked, destination, ui.ctx().clone());
                return None;
            }
        }
        if self.filters.includes_source(false, false) && !self.osinfo.is_empty() {
            const PAGE: usize = 40;
            let matching: Vec<_> = self
                .osinfo
                .iter()
                .filter(|entry| {
                    self.filters.includes_arch(entry.arch)
                        && !entry.name.to_ascii_lowercase().contains("windows 11")
                        && catalog::iso_filename(&entry.url).is_ok()
                        && entry.name.to_lowercase().contains(&query)
                        && !IMAGES.iter().any(|image| {
                            image.arch == entry.arch && entry.url.rsplit('/').next() == Some(image.filename)
                        })
                })
                .collect();
            found |= !matching.is_empty();
            let pages = matching.len().div_ceil(PAGE);
            self.osinfo_page = self.osinfo_page.min(pages.saturating_sub(1));
            if !matching.is_empty() {
                ui.add_space(gaps(ui).stack);
                heading(ui, "More downloads");

                if pages > 1 {
                    ui.horizontal(|ui| {
                        if Button::new("Previous page").enabled(self.osinfo_page > 0).show(ui).clicked() {
                            self.osinfo_page -= 1;
                        }
                        caption(ui, &format!("Page {} of {pages}", self.osinfo_page + 1));
                        if Button::new("Next page").enabled(self.osinfo_page + 1 < pages).show(ui).clicked() {
                            self.osinfo_page += 1;
                        }
                    });
                }
                let start = self.osinfo_page * PAGE;
                let mut picked = None;
                installer_rows(ui, &matching[start..(start + PAGE).min(matching.len())], columns, |ui, entry| {
                    let domain = entry.url.split('/').nth(2).unwrap_or_default();
                    let details = format!("{}   ·   {domain}", entry.arch.label());
                    let item = format!("{} ({})", entry.name, entry.arch.label());
                    if installer_row(ui, entry.distro(), &entry.name, &details, |ui| {
                        iso_action(ui, &item, false, false)
                    }) {
                        picked = Some(Transfer::Direct { name: entry.name.clone(), url: entry.url.clone() });
                    }
                });
                if let Some(picked) = picked {
                    self.start_transfer(picked, destination, ui.ctx().clone());
                    return None;
                }
            }
        }
        if !found {
            caption(ui, "No matching installers. Change the search or the filters.")
        }
        None
    }

    fn start_transfer(&mut self, pick: Transfer, destination: PathBuf, ctx: Context) {
        self.error.clear();
        let (name, pinned, total) = match &pick {
            Transfer::Pinned { image, cached } => {
                (image.name.to_owned(), true, if cached.is_some() { image.iso_size } else { image.download_size })
            }
            Transfer::Rolling(image) => (image.name.to_owned(), false, 0),
            Transfer::Direct { name, .. } => (name.clone(), false, 0),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(("Connecting", 0, total)));
        let (tx, result) = mpsc::channel();
        self.job = Some(Job {
            name,
            pinned,
            progress: progress.clone(),
            cancel: cancel.clone(),
            result,
            started: Instant::now(),
            rate: TransferRate::default(),
        });
        ctx.request_repaint();
        std::thread::spawn(move || {
            let mut notify = |phase, done, total| {
                *progress.lock().unwrap() = (phase, done, total);
                !cancel.load(Ordering::Relaxed)
            };
            let result = match pick {
                Transfer::Pinned { image, cached: Some(dir) } => catalog::verify_cached(image.id, &dir, &mut notify)
                    .and_then(|path| path.ok_or_else(|| "The local ISO was moved or removed.".into())),
                Transfer::Pinned { image, cached: None } => catalog::download(image.id, &destination, &mut notify),
                Transfer::Rolling(image) => catalog::download(image.id, &destination, &mut notify),
                Transfer::Direct { url, .. } => catalog::download_iso(&url, &destination, &mut notify),
            }
            .map_err(|e| e.to_string());
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
}

enum Installer {
    Pinned(&'static Image),
    Rolling(&'static catalog::RollingImage),
    Windows { name: &'static str, url: &'static str },
}

enum Transfer {
    Pinned { image: &'static Image, cached: Option<PathBuf> },
    Rolling(&'static catalog::RollingImage),
    Direct { name: String, url: String },
}

/// The action button of the installer row for `item`. Its face shows only the action; its accessible name adds the
/// item, so a screen reader moving between rows can tell which installer each button acts on.
fn iso_action(ui: &mut Ui, item: &str, cached: bool, checking: bool) -> bool {
    let (label, icon) = if cached {
        ("Launch", "play_filled")
    } else if checking {
        ("Checking…", "check")
    } else {
        ("Download", "arrow_line_down")
    };
    let name = format!("{label} {item}");
    let mut button = iso_button(label, name.clone(), icon).enabled(!checking);
    if button.measure_in(ui, Proposal::Ideal).x > ui.available_width() {
        craft_ui::buttons::IconButton::new(IconId::new(icon))
            .label(name)
            .tooltip(label)
            .variant(Variant::SECONDARY)
            .enabled(!checking)
            .show(ui)
            .clicked()
    } else {
        button.show(ui).clicked()
    }
}

/// A row's action button painting `label`, with the longer accessible `name` that starts with it.
fn iso_button(label: &'static str, name: String, icon: &'static str) -> Button<'static> {
    Button::new(name).painted(label).icon(IconId::new(icon)).variant(Variant::SECONDARY).room_for("Download")
}

fn catalog_layout(available: f32) -> (f32, usize) {
    if available >= 1120. { (available.min(1360.), 2) } else { (available.min(920.), 1) }
}

fn installer_rows<T>(ui: &mut Ui, entries: &[T], columns: usize, mut row: impl FnMut(&mut Ui, &T)) {
    if columns == 1 {
        for entry in entries {
            row(ui, entry);
        }
    } else {
        const TWO_COLUMNS: &[craft_behavior::ColumnWidth] =
            &[craft_behavior::ColumnWidth::fill(1.0), craft_behavior::ColumnWidth::fill(1.0)];
        craft_ui::layout_components::Grid::new(TWO_COLUMNS)
            .fit(craft_ui::layout::GridFit::Fixed)
            .gap(craft_ui::contract::Gap::CardColumn)
            .show(ui, |ui, _| {
                for entry in entries {
                    craft_ui::layout_components::Stack::new()
                        .fill_width()
                        .gap(craft_ui::contract::Gap::Row)
                        .show(ui, |ui, _| row(ui, entry));
                }
            });
    }
}

fn installer_row<R>(ui: &mut Ui, distro: &str, name: &str, details: &str, button: impl FnOnce(&mut Ui) -> R) -> R {
    Divider::horizontal().show(ui);
    ui.horizontal(|ui| {
        crate::guest_icons::show_sized(ui, distro, name, 36.);
        ui.vertical(|ui| {
            ui.set_width((ui.available_width() - 164.).max(100.));
            Text::new(name.to_owned()).role(TypeRole::Title).show(ui);
            // One line: a narrow row cuts the end instead of leaving a separator hanging before the wrap.
            Text::new(details.to_owned()).shade(Shade::Muted).elide(Elide::End).show(ui);
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), button).inner
    })
    .inner
}

fn image_section(id: &str) -> &'static str {
    match id {
        "ubuntu-2610" | "ubuntu-2610-arm" | "ubuntu-2604" | "ubuntu-2604-arm" | "fedora-45" | "fedora-45-arm"
        | "debian" | "debian-arm" | "freebsd" | "freebsd-arm" | "freebsd-151" | "freebsd-151-arm" | "silverblue-45"
        | "silverblue-45-arm" | "tumbleweed" | "tumbleweed-arm" | "freedos" | "alpine" | "alpine-arm" | "alpine-32" => {
            "Popular installers"
        }
        "ubuntu"
        | "ubuntu-arm"
        | "ubuntu-server"
        | "ubuntu-server-arm"
        | "fedora"
        | "fedora-arm"
        | "silverblue"
        | "silverblue-arm"
        | "android-bliss-14-foss" => "Older releases",
        _ => "More current installers",
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn launch_reserves_the_download_button_width() {
        let ctx = Context::default();
        let mut frame = ctx.run_ui(egui::RawInput::default(), |ui| {
            let download = iso_button("Download", "Download FreeDOS 1.4".into(), "arrow_line_down")
                .measure_in(ui, Proposal::Ideal);
            let launch =
                iso_button("Launch", "Launch FreeDOS 1.4".into(), "play_filled").measure_in(ui, Proposal::Ideal);
            assert_eq!(launch.x, download.x);
        });
        frame.textures_delta.clear();
    }

    #[test]
    fn cancel_download_sits_under_the_progress_bar_inside_the_window() {
        let folder = tempfile::tempdir().expect("scratch folder");
        let dir = folder.path().to_path_buf();
        let (sender, result) = mpsc::channel();
        let mut catalog = Catalog {
            job: Some(Job {
                name: "Installer".into(),
                pinned: false,
                progress: Arc::new(Mutex::new(("Downloading", 1 << 20, 4 << 20))),
                cancel: Arc::new(AtomicBool::new(false)),
                result,
                started: Instant::now(),
                rate: TransferRate::default(),
            }),
            osinfo_started: true,
            destination: Some(dir.clone()),
            ..Catalog::default()
        };
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            let _worker = &sender;
            catalog.show(ui, dir.clone());
        });
        let window = egui::vec2(1280., 900.);
        fixture.window(window);
        fixture.settle();
        let bar = fixture.by_label("Installer: Downloading").expect("progress bar");
        let cancel = fixture.by_label("Cancel download").expect("Cancel download");
        let page = egui::Rect::from_min_size(egui::Pos2::ZERO, window);
        assert!(page.contains_rect(cancel.rect), "Cancel download {:?} leaves the window", cancel.rect);
        assert!(cancel.rect.top() >= bar.rect.bottom(), "Cancel download overlaps the bar");
        // Directly under the bar: closer to it than the button is tall.
        assert!(
            cancel.rect.top() - bar.rect.bottom() < cancel.rect.height(),
            "a gap of {} between the bar and Cancel download",
            cancel.rect.top() - bar.rect.bottom()
        );
    }

    /// Each row's button is named by the installer it acts on, not only by its action, so the buttons a screen
    /// reader lists can be told apart.
    #[test]
    fn row_buttons_name_the_installer_they_act_on() {
        let folder = tempfile::tempdir().expect("scratch folder");
        let dir = folder.path().to_path_buf();
        let mut catalog = Catalog {
            osinfo_started: true,
            destination: Some(dir.clone()),
            filters: Filters { arch: Architectures::All, ..Filters::default() },
            ..Catalog::default()
        };
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            catalog.show(ui, dir.clone());
        });
        fixture.window(egui::vec2(1280., 900.));
        fixture.settle();
        let tree = fixture.tree();
        let names: Vec<String> = tree
            .keys()
            .into_iter()
            .filter(|key| tree.role_of(*key).is_some_and(|role| format!("{role:?}").ends_with("(Button)")))
            .filter_map(|key| tree.name_of(key).map(str::to_owned))
            .filter(|name| ["Download", "Launch", "Open page"].iter().any(|action| name.starts_with(action)))
            .collect();
        assert!(names.iter().filter(|name| name.starts_with("Download")).count() > 1, "{names:?}");
        assert!(names.iter().any(|name| name.starts_with("Open page")), "{names:?}");
        let mut distinct = names.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), names.len(), "row buttons share a name: {names:?}");
        assert!(
            names.iter().any(|name| name == "Download KDE Linux Nightly (x86-64)"),
            "missing rolling KDE Linux Nightly button: {names:?}"
        );
        let image = IMAGES.iter().find(|image| image_section(image.id) == "Popular installers").expect("an image");
        assert!(
            names.iter().any(|name| name.starts_with("Download") && name.contains(image.name)),
            "no button names {}: {names:?}",
            image.name
        );
    }

    #[test]
    fn catalog_stays_single_column_until_two_columns_fit() {
        assert_eq!(catalog_layout(550.), (550., 1));
        assert_eq!(catalog_layout(1050.), (920., 1));
        assert_eq!(catalog_layout(1120.), (1120., 2));
        assert_eq!(catalog_layout(2400.), (1360., 2));
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    #[test]
    fn architecture_options_preserve_the_host_default_and_support_explicit_choices() {
        use Architecture::*;
        assert!(Architectures::ThisComputer.includes(Aarch64, Aarch64, false));
        assert!(!Architectures::ThisComputer.includes(X86_64, Aarch64, false));
        assert!(Architectures::ThisComputer.includes(X86, X86_64, true));
        assert!(!Architectures::ThisComputer.includes(X86, X86_64, false));
        for arch in [Aarch64, X86_64, X86] {
            assert!(Architectures::All.includes(arch, Aarch64, false));
            for candidate in [Aarch64, X86_64, X86] {
                assert_eq!(Architectures::Exact(arch).includes(candidate, Aarch64, false), arch == candidate);
            }
        }
    }

    #[test]
    fn microsoft_links_obey_explicit_architectures_but_remain_visible_by_default() {
        let filters = Filters::default();
        assert!(filters.includes_microsoft_link(Architecture::Aarch64));
        assert!(filters.includes_microsoft_link(Architecture::X86_64));
        let filters = Filters { arch: Architectures::Exact(Architecture::Aarch64), ..filters };
        assert!(filters.includes_microsoft_link(Architecture::Aarch64));
        assert!(!filters.includes_microsoft_link(Architecture::X86_64));
        assert!(!Filters { downloaded: true, ..filters }.includes_microsoft_link(Architecture::Aarch64));
    }

    #[test]
    fn downloaded_and_popular_filters_compose_and_exclude_unverified_candidates() {
        let filters = Filters { downloaded: true, ..Filters::default() };
        assert!(filters.includes_source(false, true));
        assert!(!filters.includes_source(true, false));
        let filters = Filters { popular: true, ..filters };
        assert!(filters.includes_source(true, true));
        assert!(!filters.includes_source(false, true));
        assert!(!filters.includes_source(true, false));
        assert_eq!(filters.summary(), "For this computer · Popular only · Downloaded only");
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A transfer in flight that the test reports progress and a result for.
    fn transfer(catalog: &Rc<RefCell<Catalog>>) -> (Reported, mpsc::Sender<Result<PathBuf, String>>) {
        let progress = Arc::new(Mutex::new(("Downloading", 0, 400 << 20)));
        let (tx, result) = mpsc::channel();
        catalog.borrow_mut().job = Some(Job {
            name: "FreeDOS 1.4".into(),
            pinned: true,
            progress: progress.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            result,
            started: Instant::now(),
            rate: TransferRate::default(),
        });
        (progress, tx)
    }

    /// Closing the window would end the transfer and leave its partial file behind, so a close waits for it.
    #[test]
    fn the_window_stays_open_while_a_download_runs_and_says_why() {
        let folder = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let manager = Manager::open(Some(folder.path().join("library.json"))).unwrap();
        let mut desktop = Desktop::new(&ctx, manager, None);
        let close = |desktop: &mut Desktop| {
            let mut input = egui::RawInput::default();
            input.viewports.entry(egui::ViewportId::ROOT).or_default().events.push(egui::ViewportEvent::Close);
            let mut output = ctx.run_ui(input, |ui| desktop.poll_download(ui.ctx()));
            // Nothing paints here, so the font atlas the frame made is not wanted.
            output.textures_delta.clear();
            output
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|viewport| viewport.commands.contains(&egui::ViewportCommand::CancelClose))
        };
        desktop.catalog = Some(Catalog::default());
        assert!(!close(&mut desktop), "the download page held the window with nothing downloading");

        let catalog = Rc::new(RefCell::new(Catalog::default()));
        let (_progress, _result) = transfer(&catalog);
        desktop.catalog = Some(catalog.take());
        assert!(close(&mut desktop), "the window closed during a download");
        assert!(desktop.message.contains("Cancel download"), "{}", desktop.message);
    }

    fn fixture(catalog: &Rc<RefCell<Catalog>>, folder: &Path) -> craft_ui::testing::Fixture {
        let (shown, folder) = (Rc::clone(catalog), folder.to_path_buf());
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            shown.borrow_mut().show(ui, folder.clone());
        });
        fixture.window(egui::vec2(1000., 700.));
        fixture
    }

    /// What the live region says this frame.
    fn said(fixture: &craft_ui::testing::Fixture) -> Vec<String> {
        let tree = fixture.tree();
        let live = tree.update().nodes.iter().filter(|(_, node)| node.live().is_some());
        live.filter_map(|(_, node)| node.label().map(str::to_owned)).filter(|text| !text.is_empty()).collect()
    }

    /// A download is a progress indicator named by its image whose value follows the bytes, and its end is
    /// announced: politely when the image is ready, at once when it fails.
    #[test]
    fn a_download_reports_its_progress_and_announces_how_it_ended() {
        let folder = std::env::temp_dir().join(format!("boxcraft-progress-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("scratch folder");
        let catalog = Rc::new(RefCell::new(Catalog { destination: Some(folder.clone()), ..Catalog::default() }));
        let (progress, tx) = transfer(&catalog);
        let mut fixture = fixture(&catalog, &folder);
        let value = |fixture: &craft_ui::testing::Fixture| {
            let tree = fixture.tree();
            let bars: Vec<_> = tree
                .keys()
                .into_iter()
                .filter(|key| tree.role_of(*key).is_some_and(|role| format!("{role:?}").contains("ProgressIndicator")))
                .collect();
            assert_eq!(bars.len(), 1, "one progress indicator");
            assert!(tree.name_of(bars[0]).is_some_and(|name| name.starts_with("FreeDOS 1.4")));
            tree.numeric_of(bars[0]).and_then(|numeric| numeric.value)
        };
        fixture.idle(2);
        let start = value(&fixture).expect("a value");
        progress.lock().unwrap().1 = 100 << 20;
        fixture.idle(2);
        assert!(value(&fixture).expect("a value") > start, "the value did not follow the bytes");
        tx.send(Ok(folder.join("freedos.iso"))).expect("send");
        fixture.frame(vec![]);
        assert!(said(&fixture).iter().any(|text| text.contains("FreeDOS 1.4")), "{:?}", said(&fixture));

        let (_, tx) = transfer(&catalog);
        fixture.advance(1.).idle(2);
        tx.send(Err("The server closed the connection.".into())).expect("send");
        fixture.frame(vec![]);
        let tree = fixture.tree();
        let failure = tree.update().nodes.iter().find(|(_, node)| {
            node.live().is_some() && node.label().is_some_and(|text| text.contains("The server closed the connection."))
        });
        let (_, node) = failure.expect("the failure is announced");
        assert_eq!(format!("{:?}", node.live()), "Some(Assertive)");
        drop(fixture);
        let _ = std::fs::remove_dir_all(folder);
    }
}
