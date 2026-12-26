//! Manager-side disk operations. Keep file transfers, image tools and VM startup off the frame loop.
use super::*;
use crate::install::{Account, Review};
use boxcraft_engine::{LiveSession, Machine, SnapshotAction, SnapshotRow, SnapshotTree};
use craft_behavior::{DisplayOrder, ItemSource, Selection};
use craft_ui::choice::Checkbox;
use craft_ui::contract::ShowCollection as _;
use craft_ui::list::{List, ListRow};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};
use std::time::Instant;
use zeroize::Zeroizing;

pub(super) enum Page {
    Forwarding(network::Rules),
    Shares(shares::Folders),
    Install(Review),
    /// The install of a macOS guest from Apple's restore image.
    InstallMacos(crate::macos::Review),
    /// Recorded traffic files, with their summaries.
    Captures(Captures),
    Snapshots(Snapshots),
    Clone {
        name: String,
        with_snapshots: bool,
    },
    Encryption(crate::encryption::Form),
    Log(Result<String, String>),
    /// What the guest wrote to its serial port. Reached from the troubleshooting log.
    Serial(Result<String, String>),
    Raw(crate::raw::Raw),
    RemoteDisplay(crate::remote_display::Page),
    Export(crate::export::Form),
}

pub(super) enum Request {
    /// Create an empty disk for the engine picked on the review page.
    Allocate(boxcraft_engine::EngineChoice),
    Recover,
    Clone {
        name: String,
        with_snapshots: bool,
    },
    Start {
        installer: Option<PathBuf>,
        devices: Passthrough,
        /// The engine of the disk this start creates first, for a machine that has none.
        engine: boxcraft_engine::EngineChoice,
    },
    /// Start a QEMU disk guest against temporary overlays that are discarded when it stops.
    StartDisposable {
        devices: Passthrough,
    },
    /// Start from disk as `boxcraft-cli start` does. The guest runs with no console in this window.
    StartBackground {
        devices: Passthrough,
    },
    Install {
        iso: PathBuf,
        account: Account,
        online: bool,
    },
    InstallWindows {
        iso: PathBuf,
        account: Account,
        answers: crate::install::Windows,
    },
    /// Install macOS from the local restore image, or from Apple's latest downloaded into `directory` first,
    /// then start the first boot in the console, with unattended setup when `setup` has the answers.
    InstallMacos {
        image: boxcraft_engine::RestoreImage,
        ipsw: Option<PathBuf>,
        directory: PathBuf,
        setup: Option<crate::macos::MacSetup>,
    },
    Connect,
    List,
    Snapshot(SnapshotAction, String),
    Rename(String, String),
    Describe(String, String),
    Power(Control),
    /// Save the running guest's memory to its folder and stop it.
    Suspend,
    Resize(u32),
    AddDataDisk(u32),
    RemoveDataDisk(MachineId),
    AllocateEncrypted(Zeroizing<String>),
    /// Start an encrypted disk. The passphrase is used for this start and dropped.
    Unlock {
        installer: Option<PathBuf>,
        devices: Passthrough,
        passphrase: Zeroizing<String>,
        /// Leave the guest running without a console, as `StartBackground` does.
        background: bool,
    },
    /// Encrypt (new only), decrypt (old only) or change the passphrase.
    Encryption {
        old: Option<Zeroizing<String>>,
        new: Option<Zeroizing<String>>,
    },
    /// Write an appliance or a standalone disk at the chosen destination.
    Export(crate::export::Target),
    /// Copy the host's GPU driver into the running Hyper-V guest.
    GpuDrivers,
    /// Create an explicit pre-change rollback checkpoint before installing or upgrading guest tools or drivers.
    DriverCheckpoint,
}

enum Outcome {
    /// The request and, after a resume, what happened to the guest clock.
    Power(Control, String),
    Suspended,
    Allocated,
    Recovered,
    Resized(u32),
    DataDisks(&'static str),
    Encryption(&'static str),
    Cloned(MachineId),
    Console(LiveSession),
    /// The guest runs outside this window. With what happened to its clock after a resume.
    Background {
        resumed: bool,
        clock: String,
    },
    Snapshots {
        tree: SnapshotTree,
        restored: bool,
    },
    Described(Result<SnapshotTree, String>),
    /// A snapshot restore committed on disk and in the library, but refreshing the snapshot tree failed.
    RestoreCommittedListFailed(String),
    /// What was written and where.
    Exported(String),
    /// A finished request, in words.
    Done(String),
}

type ResultOfJob = Result<Outcome, String>;

pub(super) struct Job {
    machine: Machine,
    phase: Arc<Mutex<String>>,
    cancel: Option<Arc<AtomicBool>>,
    result: Receiver<ResultOfJob>,
    /// A start from disk, after which a saved remote display asks for its password.
    start: bool,
    /// A macOS install, which can be cancelled while it downloads and installs.
    macos: bool,
    /// A description save returns to the existing snapshot page, also after a failed write.
    describe: bool,
}

impl Job {
    fn launch(library: PathBuf, machine: Machine, request: Request) -> Self {
        let text = match &request {
            Request::Allocate(_) | Request::AllocateEncrypted(_) => "Creating a virtual disk…",
            Request::Encryption { .. } => {
                "Rewriting and verifying the virtual disk. Large disks may take a few minutes."
            }
            Request::Recover => "Checking the disk before recovery…",
            Request::Clone { with_snapshots: true, .. } => {
                "Copying the virtual disks and offline snapshot history. Large disks may take a few minutes."
            }
            Request::Clone { .. } => "Copying the virtual disk. Large disks may take a few minutes.",
            Request::Start { .. } | Request::Unlock { .. } => "Starting the machine…",
            Request::StartDisposable { .. } => "Starting a disposable session…",
            Request::StartBackground { .. } => "Starting the machine in the background…",
            Request::Install { .. } | Request::InstallWindows { .. } => "Preparing guided setup…",
            Request::InstallMacos { .. } => "Preparing the macOS install…",
            Request::Connect => "Connecting to the running machine…",
            Request::List => "Reading disk snapshots…",
            Request::Snapshot(..) | Request::Rename(..) | Request::Describe(..) => "Updating disk snapshots…",
            Request::Power(_) => "Sending the power request…",
            Request::Suspend => "Saving the guest's memory to disk…",
            Request::Resize(_) => "Resizing the virtual disk. Large disks may take a few minutes.",
            Request::AddDataDisk(_) => "Creating a data disk…",
            Request::RemoveDataDisk(_) => "Removing the data disk…",
            Request::Export(_) => "Exporting the virtual disk. Large disks may take a few minutes.",
            Request::GpuDrivers => "Copying the GPU driver into the guest. This may take a few minutes.",
            Request::DriverCheckpoint => "Creating pre-change rollback checkpoint…",
        };
        let phase = Arc::new(Mutex::new(text.to_owned()));
        // A Windows install may first download the driver disc, which can be cancelled like a recipe's preparation.
        let cancel =
            matches!(request, Request::Install { .. } | Request::InstallWindows { .. } | Request::InstallMacos { .. })
                .then(|| Arc::new(AtomicBool::new(false)));
        let macos = matches!(request, Request::InstallMacos { .. });
        let describe = matches!(request, Request::Describe(..));
        let start = matches!(request, Request::Start { .. } | Request::StartDisposable { .. });
        let (sender, result) = mpsc::channel();
        let message = Arc::clone(&phase);
        let stop = cancel.clone();
        let expected = machine.clone();
        std::thread::spawn(move || {
            let update = &mut |step: &str| {
                if let Ok(mut phase) = message.lock() {
                    *phase = step.to_owned();
                }
                !stop.as_ref().is_some_and(|s| s.load(Ordering::Acquire))
            };
            let result = run(&expected, &library, request, update);
            let _ = sender.send(result);
        });
        Self { machine, phase, cancel, result, start, macos, describe }
    }

    pub fn show(&self, ui: &mut Ui) {
        heading(ui, &self.machine.config.name);
        ui.add_space(space(ui).pad.regular);
        if let Ok(phase) = self.phase.lock() {
            // The spinner says the work goes on while the words stay the same.
            ui.horizontal(|ui| {
                craft_ui::display::Spinner::new().show(ui);
                Text::new(phase.clone()).role(TypeRole::Title).show(ui);
            });
        }
        if let Some(flag) = &self.cancel {
            if flag.load(Ordering::Acquire) {
                caption(ui, "Cancellation requested. Waiting for the current step.");
            } else {
                caption(
                    ui,
                    if self.macos {
                        "You can cancel the download or the install. A cancelled install leaves a disk with no macOS, which the next install uses."
                    } else {
                        "You can cancel preparation before the installer starts."
                    },
                );
                if action(ui, if self.macos { "Cancel" } else { "Cancel preparation" }, "x_circle", Variant::SECONDARY)
                {
                    flag.store(true, Ordering::Release);
                }
            }
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if let Some(flag) = &self.cancel {
            flag.store(true, Ordering::Release);
        }
    }
}

fn run(
    expected: &Machine,
    path: &std::path::Path,
    request: Request,
    progress: &mut dyn FnMut(&str) -> bool,
) -> ResultOfJob {
    let mut manager = Manager::open(Some(path.to_owned())).map_err(|e| e.to_string())?;
    let id = expected.id;
    if manager.get(id).map_err(|e| e.to_string())? != expected {
        return Err("Machine settings changed. Review them and try again.".into());
    }
    match request {
        Request::Allocate(engine) => manager.allocate_disk_on(id, engine).map(|_| Outcome::Allocated),
        Request::AllocateEncrypted(passphrase) => {
            manager.allocate_encrypted_disk(id, &passphrase).map(|_| Outcome::Allocated)
        }
        Request::Unlock { installer, devices, passphrase, background } => {
            let session = manager.start_encrypted(id, installer.as_deref(), &devices, &passphrase)?;
            Ok(if background { leave_running(&manager, id, session, false) } else { Outcome::Console(session) })
        }
        Request::StartBackground { devices } => {
            if !BACKGROUND_HOST {
                return Err("On this computer a guest runs only while its console is open.".into());
            }
            let resumed = manager.is_suspended(id);
            // No console is kept and the guest outlives its caller. A Hyper-V disk guest's VM runs on in Hyper-V.
            let session = manager.start(id, None, &devices)?;
            Ok(leave_running(&manager, id, session, resumed))
        }
        Request::Encryption { old, new } => manager
            .set_disk_passphrase(id, old.as_ref().map(|p| p.as_str()), new.as_ref().map(|p| p.as_str()))
            .map(|()| {
                Outcome::Encryption(match (old, new) {
                    (Some(_), Some(_)) => "Passphrase changed.",
                    (Some(_), None) => "Encryption removed. The disk is stored unencrypted.",
                    _ => "Disk encrypted. Its passphrase is needed at every start and is not saved.",
                })
            }),
        Request::Recover => manager.recover_disk(id).map(|_| Outcome::Recovered),
        Request::Clone { name, with_snapshots } => {
            let mode = if with_snapshots {
                boxcraft_engine::CloneMode::FullHistory
            } else {
                boxcraft_engine::CloneMode::CurrentState
            };
            manager.clone_machine_with_mode(id, name, mode).map(Outcome::Cloned)
        }
        Request::Start { installer, devices, engine } => {
            if expected.disk.is_none() {
                let iso = installer.as_ref().ok_or("Select installer media first.")?;
                if !iso.is_file() || !iso.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("iso")) {
                    return Err("Choose a regular .iso file before creating the disk.".into());
                }
                manager.allocate_disk_on(id, engine)?;
            }
            manager.start_desktop(id, installer.as_deref(), &devices).map(Outcome::Console)
        }
        Request::StartDisposable { devices } => manager.start_desktop_disposable(id, &devices).map(Outcome::Console),
        Request::Install { iso, account, online } => {
            let account = boxcraft_engine::guided::Account {
                user: &account.user,
                hostname: &account.host,
                password: &account.password,
            };
            manager.install(id, &iso, &account, online, progress).map(Outcome::Console)
        }
        Request::InstallWindows { iso, account, answers } => {
            // The machine gets the VirtIO driver disc, with the guest agent, by itself, as
            // `boxcraft-cli install` does: made from the drivers this package carries, or
            // downloaded once into the Media folder. The review page said which before Install was pressed.
            let drivers = if manager.windows_wants_drivers(id) {
                let mut last = String::new();
                Some(manager.driver_disc(&mut |phase, done, total| {
                    let step = match done.saturating_mul(100).checked_div(total) {
                        Some(percent) => format!("VirtIO driver disc: {phase} ({percent}%)"),
                        None => format!("VirtIO driver disc: {phase}"),
                    };
                    if step == last {
                        return progress(&step);
                    }
                    last = step;
                    progress(&last)
                })?)
            } else {
                None
            };
            progress("Preparing guided setup…");
            manager.install_windows(id, &iso, &answers.answers(&account), drivers.as_ref()).map(Outcome::Console)
        }
        Request::InstallMacos { image, ipsw, directory, setup } => {
            let ipsw = match ipsw {
                Some(ipsw) => ipsw,
                None => {
                    let mut last = String::new();
                    manager.download_macos_install(id, &image, &directory, &mut |phase, done, total| {
                        let step = match done.saturating_mul(100).checked_div(total) {
                            Some(percent) => {
                                format!("Downloading macOS {} from Apple: {phase} ({percent}%)", image.version)
                            }
                            None => format!("Downloading macOS {} from Apple: {phase}", image.version),
                        };
                        if step != last {
                            last = step;
                        }
                        progress(&last)
                    })?
                }
            };
            progress(&format!("Installing macOS {}…", image.version));
            manager.install_macos(id, &ipsw, &mut |percent| {
                progress(&format!("Installing macOS {} ({percent}%)", image.version))
            })?;
            progress("Starting the first boot…");
            match setup {
                Some(answers) => manager.start_macos_setup(
                    id,
                    &boxcraft_engine::MacAccount {
                        user: &answers.user,
                        full_name: &answers.full_name,
                        password: &answers.password,
                        autologin: answers.autologin,
                        remote_login: answers.remote_login,
                    },
                    answers.license,
                    true,
                ),
                None => manager.start_desktop(id, None, &Passthrough::default()),
            }
            .map(Outcome::Console)
        }
        Request::Connect => manager.reconnect(id).map(Outcome::Console),
        Request::Power(action) => manager.control(id, action.clone()).map(|()| {
            // A paused guest's clock stood still.
            let clock = match action {
                // Only a QEMU session has the guest agent that sets the clock.
                Control::Resume if manager.can_reconnect(id) => {
                    manager.sync_time(id).map_or_else(|e| e, |()| "Guest clock set from this computer.".into())
                }
                _ => String::new(),
            };
            Outcome::Power(action, clock)
        }),
        Request::Suspend => manager.suspend(id).map(|()| Outcome::Suspended),
        Request::Resize(gib) => manager.resize_disk(id, gib).map(|disk| Outcome::Resized(disk.gib)),
        Request::AddDataDisk(gib) => manager
            .add_data_disk(id, gib)
            .map(|_| Outcome::DataDisks("Data disk added. Partition and format it inside the guest.")),
        Request::RemoveDataDisk(disk) => {
            manager.remove_data_disk(id, disk).map(|()| Outcome::DataDisks("Data disk removed and its file deleted."))
        }
        Request::Export(target) => target.run(&manager, id).map(Outcome::Exported),
        Request::GpuDrivers => manager.copy_gpu_drivers(id).map(|copied| {
            Outcome::Done(format!(
                "Copied {} driver files ({} MiB) to {} in the guest. Restart the guest: Device Manager then lists the GPU under Display adapters.",
                copied.files,
                copied.bytes >> 20,
                copied.guest_folder
            ))
        }),
        Request::DriverCheckpoint => manager.create_driver_checkpoint(id, None, None).map(|checkpoint| {
            Outcome::Done(format!(
                "Saved pre-change rollback checkpoint \"{}\" ({}). Restore it from Snapshots if a driver or guest-tools update breaks the guest.",
                checkpoint.name, checkpoint.scope
            ))
        }),
        Request::List => manager.snapshot_tree(id).map(|tree| Outcome::Snapshots { tree, restored: false }),
        Request::Snapshot(operation, name) => {
            let restored = operation == SnapshotAction::Restore;
            let before = restored
                .then(|| manager.get(id).ok().map(|m| boxcraft_engine::SnapshotHardware::from_definition(&m.config)))
                .flatten();
            if let Err(error) = manager.snapshot(id, &name, operation) {
                if restored
                    && let Some(before) = before
                    && manager.reload().is_ok()
                    && manager
                        .get(id)
                        .ok()
                        .is_some_and(|m| boxcraft_engine::SnapshotHardware::from_definition(&m.config) != before)
                {
                    return Ok(Outcome::RestoreCommittedListFailed(format!(
                        "Snapshot hardware was committed, but finishing restore failed: {error}"
                    )));
                }
                return Err(error);
            }
            match manager.snapshot_tree(id) {
                Ok(tree) => Ok(Outcome::Snapshots { tree, restored }),
                Err(error) if restored => Ok(Outcome::RestoreCommittedListFailed(format!(
                    "Snapshot restored, but reading the snapshot list failed: {error}"
                ))),
                Err(error) => Err(error),
            }
        }
        Request::Describe(name, text) => {
            manager.describe_snapshot(id, &name, &text)?;
            Ok(Outcome::Described(manager.snapshot_tree(id)))
        }
        Request::Rename(from, to) => {
            manager.rename_snapshot(id, &from, &to)?;
            manager.snapshot_tree(id).map(|tree| Outcome::Snapshots { tree, restored: false })
        }
    }
}

/// Let go of a guest that was just started, so it runs on with no console in this window.
fn leave_running(manager: &Manager, id: MachineId, mut session: LiveSession, resumed: bool) -> Outcome {
    session.release_console();
    if !session.persistent() {
        // A detached helper of the host's own engine is this process's child. Collect it when its guest stops.
        std::thread::spawn(move || {
            let _ = session.wait();
        });
    }
    // A resumed guest's clock stood still. Only a QEMU session has the guest agent that sets it.
    let clock = if resumed && manager.can_reconnect(id) {
        manager.sync_time(id).map_or_else(|e| e, |()| "Guest clock set from this computer.".into())
    } else {
        String::new()
    };
    Outcome::Background { resumed, clock }
}

/// What the manager says once a guest's memory is saved and its QEMU has stopped.
pub(super) const SUSPENDED: &str = "Machine suspended. Start it to resume where it stopped.";

/// What the manager says after a start in the background: how to see the guest again, truthfully for its engine.
fn background_started(resumed: bool, reconnect: bool) -> &'static str {
    match (resumed, reconnect) {
        (false, true) => "Machine started in the background. Reconnect opens its console.",
        (true, true) => "Machine resumed in the background. Reconnect opens its console.",
        // A guest of the host's own engine that runs detached has a control channel and no console.
        (_, false) => {
            "Machine started in the background. This window cannot open its console: the preview shows its screen and its power buttons work. To use it here, shut it down and choose Start VM."
        }
    }
}

#[test]
fn a_background_start_says_how_to_see_the_guest_again() {
    for resumed in [false, true] {
        assert!(background_started(resumed, true).contains("Reconnect"));
        let detached = background_started(resumed, false);
        assert!(!detached.contains("Reconnect") && detached.contains("shut it down"), "{detached}");
    }
    assert_ne!(background_started(true, true), background_started(false, true));
}

fn should_prompt_background_remote_display(
    host_supported: bool,
    reconnect: bool,
    selected: bool,
    has_remote_display: bool,
) -> bool {
    host_supported && reconnect && selected && has_remote_display
}

#[test]
fn background_start_prompts_remote_display_password_on_linux_and_apple_silicon() {
    use boxcraft_engine::Definition;

    assert!(should_prompt_background_remote_display(true, true, true, true));
    assert!(!should_prompt_background_remote_display(false, true, true, true));
    assert!(!should_prompt_background_remote_display(true, false, true, true));
    assert!(!should_prompt_background_remote_display(true, true, false, true));
    assert!(!should_prompt_background_remote_display(true, true, true, false));

    let dir = tempfile::tempdir().unwrap();
    let mut manager = Manager::open(Some(dir.path().join("library.json"))).unwrap();
    let id = manager
        .create(Definition {
            name: "Remote".into(),
            cpus: 1,
            memory_mib: 512,
            remote_display: Some(boxcraft_engine::RemoteDisplay { port: 5901, address: None }),
            ..Default::default()
        })
        .unwrap();
    let machine = manager.get(id).unwrap().clone();
    let ctx = Context::default();
    let mut desktop = Desktop::new(&ctx, manager, None);
    desktop.select(Some(id));
    let (tx, result) = mpsc::channel();
    tx.send(Ok(Outcome::Background { resumed: false, clock: String::new() })).unwrap();
    desktop.job = Some(Job {
        machine,
        phase: Default::default(),
        cancel: None,
        result,
        start: true,
        macos: false,
        describe: false,
    });
    let mut output = ctx.run_ui(Default::default(), |ui| desktop.poll_storage(ui.ctx()));
    output.textures_delta.clear();
    assert!(desktop.job.is_none());
    assert!(!desktop.message.is_empty());
    assert!(desktop.page.is_none());
}

impl Desktop {
    pub(super) fn busy(&self) -> bool {
        self.editor.is_some()
            || self.catalog.is_some()
            || self.page.is_some()
            || self.job.is_some()
            || self.preview.as_ref().is_some_and(crate::appliance::Preview::importing)
            || self.existing.is_some()
    }

    pub(super) fn status(&self, id: MachineId) -> &'static str {
        if let Some(r) = self.guest(id) {
            return r.status();
        }
        if self.job.as_ref().is_some_and(|job| job.machine.id == id) {
            return "Working";
        }
        if !self.background.contains(&id) {
            if self.suspended.contains(&id) { "Suspended" } else { "Powered off" }
        } else if self.paused(id) {
            "Paused"
        } else {
            "In background"
        }
    }

    pub(super) fn review(&mut self, id: MachineId) {
        if let Ok(machine) = self.manager.get(id) {
            self.message.clear();
            let media = self.media.get(&id).cloned();
            // A macOS guest that has no disk yet installs from Apple's restore image.
            self.page =
                Some(if APPLE_MANAGED_HOST && boxcraft_engine::is_macos(&machine.config) && machine.disk.is_none() {
                    let fallback = self.manager.path().parent().unwrap_or(std::path::Path::new(".")).to_owned();
                    Page::InstallMacos(crate::macos::Review::new(
                        media,
                        boxcraft_engine::catalog::download_directory(&fallback),
                    ))
                } else {
                    Page::Install(Review::new(machine, media))
                });
        }
    }

    pub(super) fn begin(&mut self, id: MachineId, request: Request) {
        if self.job.is_some() {
            self.message = "Wait for the current operation to finish.".into();
            return;
        }
        // A suspend stops the guest of the open console itself, so it does not wait for that session to end.
        let own = matches!(request, Request::Suspend | Request::GpuDrivers | Request::DriverCheckpoint)
            && self.session.as_ref().is_some_and(|r| r.id == id);
        if !BACKGROUND_HOST && self.session.is_some() && !own {
            self.message = "Finish or detach the current session first.".into();
            return;
        }
        // Every start of an encrypted disk first asks for its passphrase.
        if PERSISTENT_HOST
            && let Some((installer, devices, background)) = match &request {
                Request::Start { installer, devices, .. } => Some((installer.clone(), devices.clone(), false)),
                Request::StartBackground { devices } => Some((None, devices.clone(), true)),
                _ => None,
            }
            && self.manager.disk_encrypted(id) == Ok(true)
        {
            self.message.clear();
            let mut form = crate::encryption::Form::unlock(installer, devices);
            form.background = background;
            self.page = Some(Page::Encryption(form));
            return;
        }
        if let Ok(machine) = self.manager.get(id) {
            self.message.clear();
            self.job = Some(Job::launch(self.manager.path().to_owned(), machine.clone(), request));
        }
    }

    pub(super) fn storage_page(&mut self, ui: &mut Ui) {
        if let Some(job) = &self.job {
            job.show(ui);
            return;
        }
        let Some(id) = self.selection else { return };
        let Ok(m) = self.manager.get(id) else { return };
        let powered_off = self.status(id) == "Powered off";
        let response = match &mut self.page {
            Some(Page::Forwarding(rules)) => {
                let named_mode = (m.config.network == boxcraft_engine::Network::Named)
                    .then(|| self.manager.network(&m.config.virtual_network).map(|n| n.mode))
                    .flatten();
                rules.show(ui, m, named_mode)
            }
            Some(Page::Shares(folders)) => folders.show(ui, m),
            Some(Page::Install(review)) => review.show(ui, m, self.manager.path(), self.manager.disk_engine(id)),
            Some(Page::InstallMacos(review)) => review.show(ui, m, &self.manager),
            Some(Page::Captures(captures)) => captures.show(ui, &m.config.name),
            Some(Page::Snapshots(view)) => view.show(ui, m, &self.manager, powered_off),
            Some(Page::Clone { name, with_snapshots }) => clone_view(ui, name, with_snapshots, m, &self.manager),
            Some(Page::Encryption(form)) => form.show(ui, m, &mut self.message),
            Some(Page::Log(log)) => {
                log_view(ui, log, &m.config.name, Some(m.config.serial == boxcraft_engine::Serial::Log))
            }
            Some(Page::Serial(log)) => log_view(ui, log, &m.config.name, None),
            Some(Page::Raw(raw)) => raw.show(ui, &self.manager, m),
            Some(Page::RemoteDisplay(page)) => page.show(ui, m),
            Some(Page::Export(form)) => form.show(ui, m, self.manager.disk_engine(id)),
            None => return,
        };
        match response {
            Response::SaveRules(rules) => match self.manager.set_forwards(id, rules) {
                Ok(()) => {
                    self.page = None;
                    self.refresh_settings(id);
                    self.message = "Port forwarding rules saved.".into();
                }
                Err(error) => self.message = error.to_string(),
            },
            Response::SaveShares(shares) => match self.manager.set_shares(id, shares) {
                Ok(()) => {
                    self.page = None;
                    self.refresh_settings(id);
                    self.message = "Shared folders saved. Mount them from inside the guest after it starts.".into();
                }
                Err(error) => self.message = error.to_string(),
            },
            Response::SaveAuto(keep) => {
                self.message = match self.manager.set_auto_snapshots(id, keep) {
                    Ok(()) if keep == 0 => "Automatic snapshots are off. Existing ones were kept.".into(),
                    Ok(()) => {
                        format!("The newest {keep} automatic snapshots will be kept, one taken before each start.")
                    }
                    Err(error) => error,
                }
            }
            Response::Captures(delete) => {
                if let Some(name) = delete {
                    self.message = match self.manager.delete_capture(id, &name) {
                        Ok(()) => format!("Deleted {name}"),
                        Err(error) => error,
                    };
                }
                self.page = Some(Page::Captures(Captures::open(&self.manager, id)));
            }
            Response::RevealCaptures => {
                if let Ok(dir) = self.manager.captures_dir(id) {
                    self.reveal(dir);
                }
            }
            Response::ChooseFolder => {
                self.dialogs.ask(FileDialog::folder().title("Choose a host folder to share"), Pick::SharedFolder)
            }
            Response::SaveRaw(json) => match (self.manager.set_raw_config(id, &json), &mut self.page) {
                (Ok(()), _) => {
                    self.select(Some(id));
                    self.message = "Configuration saved.".into();
                }
                (Err(error), Some(Page::Raw(raw))) => raw.error = error,
                (Err(error), _) => self.message = error,
            },
            Response::SaveLog => {
                if let Some(Page::Log(Ok(text)) | Page::Serial(Ok(text))) = &self.page {
                    let (title, suffix) = match self.page {
                        Some(Page::Serial(_)) => ("Save serial log", "serial log"),
                        _ => ("Save troubleshooting log", "log"),
                    };
                    let name = format!("{} {suffix}.txt", m.config.name);
                    self.dialogs.ask(
                        FileDialog::save().title(title).file_name(name).filter("Text", &["txt"]),
                        Pick::Log(text.clone()),
                    );
                }
            }
            Response::ChooseExport => self.dialogs.ask(crate::export::dialog(&m.config.name), Pick::Export),
            Response::SerialLog => self.page = Some(Page::Serial(self.manager.serial_log(id))),
            Response::Run(request) => self.begin(id, request),
            Response::RemoteDisplay(action) => {
                use crate::remote_display::Action;
                let result = match action {
                    Action::On { setting, password, exposure_confirmed } => {
                        self.manager.set_remote_display(id, Some(setting)).map_err(|e| e.to_string()).and_then(|()| {
                            if !self.manager.is_running(id) {
                                return Ok("Remote display saved. BoxCraft asks for the password after the next start from disk.".into());
                            }
                            let opened = self.manager.open_remote_display(id, &password, exposure_confirmed);
                            opened.map(|address| {
                                format!("Remote display listening on {address}. The password was not saved.")
                            })
                        })
                    }
                    Action::Off => self.manager.turn_off_remote_display(id).map(|()| {
                        "Remote display turned off. Nothing listens and its clients were disconnected.".into()
                    }),
                };
                match (result, &mut self.page) {
                    (Ok(message), _) => {
                        self.leave_page(id);
                        self.message = message;
                    }
                    (Err(error), Some(Page::RemoteDisplay(page))) => {
                        page.listening = self.manager.remote_display(id).ok().flatten();
                        page.error = error;
                    }
                    (Err(error), _) => self.message = error,
                }
            }
            Response::Open(place) => self.open_owner(place),
            Response::Back => self.leave_page(id),
            Response::None => {}
        }
    }

    /// Close the page. One that interrupted a start continues to the console.
    fn leave_page(&mut self, id: MachineId) {
        // A page opened from Settings goes back to it, with the edits made there.
        if self.editor.as_ref().is_some_and(|editor| editor.id == Some(id)) {
            self.page = None;
            self.refresh_settings(id);
            return;
        }
        let resume = matches!(&self.page, Some(Page::RemoteDisplay(page)) if page.at_start);
        self.select(Some(id));
        if resume && let Some(running) = &mut self.session {
            running.visible = running.session.console().is_some();
        }
    }

    pub(super) fn poll_storage(&mut self, ctx: &Context) {
        // Console → Suspend. The manager shows the progress and then the suspended machine.
        if let Some(active) = &mut self.session
            && std::mem::take(&mut active.suspend_request)
        {
            let id = active.id;
            active.visible = false;
            self.begin(id, Request::Suspend);
        }
        if let Some(job) = self.job.as_ref() {
            ctx.request_repaint_after(Duration::from_millis(100));
            if ctx.input(|i| i.viewport().close_requested()) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.message = "Wait for the current operation or cancel preparation before closing.".into();
            }
            let outcome = match job.result.try_recv() {
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err("The operation stopped unexpectedly.".into()),
                Ok(result) => result,
            };
            let id = job.machine.id;
            let name = job.machine.config.name.clone();
            let started = job.start;
            let describe = job.describe;
            self.job = None;
            let reload = self.manager.reload();
            self.rollback = None;
            self.next_probe = None;
            if !describe {
                self.page = None;
            }
            self.devices = None;
            self.selected_devices = Passthrough::default();
            let mut restored_hardware = false;
            self.message = match outcome {
                Ok(Outcome::Allocated) if self.media.contains_key(&id) => {
                    "Disk created. Choose Boot installer to install an operating system.".into()
                }
                Ok(Outcome::Allocated) => "Disk created. Choose an ISO to install an operating system.".into(),
                Ok(Outcome::Recovered) => "Existing disk recovered. The machine is powered off.".into(),
                Ok(Outcome::Resized(gib)) => {
                    format!("Disk resized to {gib} GiB. Extend the partitions and filesystems inside the guest.")
                }
                Ok(Outcome::DataDisks(text) | Outcome::Encryption(text)) => text.into(),
                Ok(Outcome::Exported(text) | Outcome::Done(text)) => text,
                Ok(Outcome::Cloned(copy)) => {
                    if self.manager.get(copy).is_ok() {
                        self.filter.clear();
                        self.select(Some(copy));
                    }
                    "Independent copy created. The original machine is unchanged.".into()
                }
                Ok(Outcome::Console(session)) => {
                    self.starts = self.manager.last_starts();
                    // A saved remote display stays closed until its password is given for this session.
                    let ask = started
                        && session.persistent()
                        && !session.installing()
                        && self.manager.remote_display_offered(id).is_ok();
                    let mut running = Running::new(id, name, session);
                    if ask
                        && self.selection == Some(id)
                        && let Ok(machine) = self.manager.get(id)
                        && machine.config.remote_display.is_some()
                    {
                        let mut page = crate::remote_display::Page::new(machine, true, None);
                        page.at_start = true;
                        self.page = Some(Page::RemoteDisplay(page));
                        running.visible = false;
                    }
                    // The guest that was in front keeps running behind this one.
                    self.set_aside();
                    self.outside.forget_picture(id);
                    self.session = Some(running);
                    String::new()
                }
                Ok(Outcome::Background { resumed, clock }) => {
                    self.starts = self.manager.last_starts();
                    self.outside.forget_picture(id);
                    // Shown at once. The probe below confirms it and learns whether a console can be opened.
                    self.background.insert(id);
                    let reconnect = self.manager.can_reconnect(id);
                    // A saved remote display stays closed until its password is given for this session.
                    let (host, sel) = (PERSISTENT_HOST || APPLE_MANAGED_HOST, self.selection == Some(id));
                    if let Ok(m) = self.manager.get(id)
                        && should_prompt_background_remote_display(
                            host,
                            reconnect,
                            sel,
                            m.config.remote_display.is_some(),
                        )
                    {
                        self.page = Some(Page::RemoteDisplay(crate::remote_display::Page::new(m, true, None)));
                    }
                    format!("{} {clock}", background_started(resumed, reconnect)).trim_end().to_owned()
                }
                Ok(Outcome::Snapshots { tree, restored }) => {
                    restored_hardware = restored;
                    self.page = Some(Page::Snapshots(Snapshots { tree, ..Default::default() }));
                    String::new()
                }
                Ok(Outcome::Described(tree)) => match tree {
                    Ok(tree) => {
                        if self.selection == Some(id)
                            && let Some(Page::Snapshots(view)) = &mut self.page
                        {
                            view.tree = tree;
                            view.description = None;
                        }
                        "Snapshot description saved.".into()
                    }
                    Err(error) => format!("Description saved, but reading the snapshot list failed: {error}"),
                },
                Ok(Outcome::RestoreCommittedListFailed(message)) => {
                    restored_hardware = true;
                    message
                }
                Ok(Outcome::Suspended) => {
                    self.meter = Default::default();
                    self.suspended.insert(id);
                    SUSPENDED.into()
                }
                Ok(Outcome::Power(action, clock)) => {
                    self.meter = Default::default();
                    // Cutting the power of a suspended guest discards its saved state.
                    let discarded = action == Control::PowerOff && self.suspended.remove(&id);
                    // The guest did what was asked. The next probe confirms it.
                    self.outside.settle(id, action == Control::Pause);
                    let done = match action {
                        _ if discarded => "Saved state discarded. The machine starts from its disk.",
                        Control::Pause => "Machine paused. It keeps its memory and its disk open.",
                        Control::Resume => "Machine resumed.",
                        Control::Shutdown => "Shutdown requested. The guest decides when to power off.",
                        Control::Reset => "Machine reset.",
                        _ => "Machine powered off.",
                    };
                    format!("{done} {clock}").trim_end().to_owned()
                }
                Err(error) => {
                    // A power-off that failed leaves the machine running, so nothing is removed later.
                    if self.remove_when_off.is_some_and(|pending| pending.id == id) {
                        self.remove_when_off = None;
                    }
                    error
                }
            };
            // Settings stays open across a data disk change, with its other unsaved edits.
            if let (Some(editor), Ok(machine)) = (&mut self.editor, self.manager.get(id))
                && editor.id == Some(id)
            {
                editor.data_disks = machine.data_disks.clone();
                editor.data_disk_limit = machine.data_disk_limit();
                editor.disk_usage = self.manager.disk_usage(id).ok();
                if restored_hardware {
                    editor.reload_hardware(&machine.config);
                }
            }
            self.refresh_settings(id);
            if let Err(error) = reload {
                self.message = format!("{}  Reload failed. {error}", self.message);
            } else if self.manager.get(id).is_err() && (!describe || self.selection == Some(id)) {
                self.page = None;
                self.selection = self.manager.machines().first().map(|m| m.id);
            }
        }
        if self.next_probe.is_none_or(|when| Instant::now() >= when) {
            self.background.clear();
            self.outside.reconnectable.clear();
            self.suspended.clear();
            // A live guest started by the CLI has no disk and is reconnected the same way.
            for m in self.manager.machines() {
                if self.manager.is_suspended(m.id) {
                    self.suspended.insert(m.id);
                }
                if self.session.iter().chain(&self.parked).all(|r| r.id != m.id) && self.manager.is_running(m.id) {
                    self.background.insert(m.id);
                    if self.manager.can_reconnect(m.id) {
                        self.outside.reconnectable.insert(m.id);
                    }
                }
            }
            if BACKGROUND_HOST {
                self.outside.ask_paused(ctx, &self.manager, &self.background);
            }
            self.next_probe = Some(Instant::now() + Duration::from_secs(2));
            // A background guest that was asked to power off for removal has now stopped.
            if let Some(id) = self.remove_when_off.map(|pending| pending.id)
                && self.job.is_none()
                && !self.background.contains(&id)
                && self.guest(id).is_none()
            {
                self.remove_stopped();
            }
        }
        if BACKGROUND_HOST && !self.manager.machines().is_empty() {
            ctx.request_repaint_after(Duration::from_secs(2));
        }
    }
}

pub(super) enum Response {
    Back,
    SaveRules(Vec<boxcraft_engine::Forward>),
    SaveShares(Vec<boxcraft_engine::Share>),
    ChooseFolder,
    /// Read the captures again, after deleting the named one.
    Captures(Option<String>),
    RevealCaptures,
    SaveAuto(u8),
    SaveRaw(String),
    /// Leave the configuration page for the place that changes a setting.
    Open(boxcraft_engine::Place),
    SaveLog,
    /// Ask where to write the export.
    ChooseExport,
    SerialLog,
    RemoteDisplay(crate::remote_display::Action),
    Run(Request),
    None,
}

#[derive(Default)]
pub(super) struct Snapshots {
    tree: SnapshotTree,
    /// The selected row: a snapshot's name, or `CURRENT_ROW`.
    selection: Selection<String>,
    proposal: String,
    confirm: Option<(SnapshotAction, String)>,
    rename: Option<(String, String)>,
    description: Option<Description>,
    preview: Option<(String, Option<egui::TextureHandle>)>,
}

struct Description {
    name: String,
    original: String,
    draft: String,
}

impl Description {
    fn show(&mut self, ui: &mut Ui, powered_off: bool) -> Response {
        Text::new(format!("Edit description for “{}”", self.name)).show(ui);
        TextField::new("Snapshot description", Bind::bound(&mut self.draft)).sizing(Sizing::FillWidth).show(ui);
        caption(ui, "Use up to 256 characters on one line. Leave it empty to clear the description.");
        if !powered_off {
            caption(ui, "Power off the guest to change a snapshot description.");
        }
        let text = self.draft.trim();
        let ready = powered_off
            && text != self.original
            && text.chars().count() <= 256
            && !self.draft.chars().any(char::is_control);
        let mut result = Response::None;
        ui.horizontal_wrapped(|ui| {
            if super::cancel(ui) {
                result = Response::Back;
            }
            if Button::new("Save description").variant(Variant::PRIMARY).enabled(ready).show(ui).clicked() {
                result = Response::Run(Request::Describe(self.name.clone(), text.to_owned()));
            }
        });
        result
    }
}

impl Snapshots {
    fn show(&mut self, ui: &mut Ui, machine: &Machine, manager: &Manager, powered_off: bool) -> Response {
        let keep = machine.config.auto_snapshots;
        heading(ui, &format!("{}   ·   Snapshots", machine.config.name));
        caption(
            ui,
            if HYPERV_MANAGED_HOST {
                "A snapshot is a full copy of the powered-off disk, kept in the machine's folder. Each one takes as much space as the disk file, and large disks take a few minutes to copy."
            } else if APPLE_MANAGED_HOST {
                "A snapshot records the system disk, attached data disks, UEFI variables and hardware settings of a powered-off guest. Power the guest off to take, restore or list snapshots: only a Linux host snapshots a running one."
            } else {
                "A snapshot of a powered-off guest records its system disk, attached data disks, UEFI variables and hardware settings. One taken while a single-disk BIOS guest runs in the background also records memory and devices, and restoring it there resumes from that moment."
            },
        );
        ui.add_space(space(ui).pad.regular);
        if let Some((operation, name)) = &self.confirm {
            let restore = matches!(operation, SnapshotAction::Restore);
            let prompt = if restore {
                format!(
                    "Restore “{name}”? Changes made to this machine's disks and hardware settings after that snapshot will be lost."
                )
            } else {
                format!("Delete “{name}”? This snapshot cannot be recovered. The current disk stays unchanged.")
            };
            Text::new(prompt).show(ui);
            let mut result = Response::None;
            ui.horizontal_wrapped(|ui| {
                if super::cancel(ui) {
                    self.confirm = None;
                }
                if action(ui, if restore { "Restore" } else { "Delete snapshot" }, "warning", Variant::DANGER)
                    && let Some((op, name)) = self.confirm.take()
                {
                    result = Response::Run(Request::Snapshot(op, name));
                }
            });
            return result;
        }
        if let Some((from, to)) = &mut self.rename {
            Text::new(format!("Rename “{from}”. Its saved disk contents and the current disk stay unchanged."))
                .show(ui);
            TextField::new("New snapshot name", Bind::bound(to)).sizing(Sizing::FillWidth).show(ui);
            caption(ui, "Start with a letter. Use up to 64 letters, numbers, spaces, dots, dashes or underscores.");
            let ready = !to.trim().is_empty() && to.trim() != from;
            let mut result = Response::None;
            ui.horizontal_wrapped(|ui| {
                if super::cancel(ui) {
                    self.rename = None;
                }
                if Button::new("Rename snapshot").variant(Variant::PRIMARY).enabled(ready).show(ui).clicked()
                    && let Some((from, to)) = self.rename.take()
                {
                    result = Response::Run(Request::Rename(from, to.trim().to_owned()));
                }
            });
            return result;
        }
        if let Some(description) = &mut self.description {
            return match description.show(ui, powered_off) {
                Response::Back => {
                    self.description = None;
                    Response::None
                }
                response => response,
            };
        }
        let mut result = Response::None;
        ui.horizontal_wrapped(|ui| {
            if action(ui, "Back", "arrow_left_fixed", Variant::GHOST) {
                result = Response::Back;
            }
            if action(ui, "Refresh", "refresh", Variant::SECONDARY) {
                result = Response::Run(Request::List);
            }
        });
        Divider::horizontal().show(ui);
        section(ui, "New snapshot");
        craft_ui::layout_components::Row::new().fill_width().gap(craft_ui::contract::Gap::Inline).show(ui, |ui, _| {
            TextField::new("Snapshot name", Bind::bound(&mut self.proposal))
                .placeholder("Before updates")
                .sizing(Sizing::FillWidth)
                .show(ui);
            if Button::new("Create")
                .icon(IconId::new("plus"))
                .variant(Variant::PRIMARY)
                .enabled(!self.proposal.trim().is_empty())
                .show(ui)
                .clicked()
            {
                result = Response::Run(Request::Snapshot(SnapshotAction::Create, self.proposal.trim().to_owned()));
            }
        });
        caption(
            ui,
            "The snapshot records the current state and becomes its parent. Start with a letter. Use up to 64 letters, numbers, spaces, dots, dashes or underscores.",
        );
        // Windows snapshots are full disk copies, so the policy is for the QEMU disks of Linux and a Mac.
        if PERSISTENT_HOST || APPLE_MANAGED_HOST {
            ui.add_space(space(ui).pad.regular);
            section(ui, "Automatic snapshots");
            ui.horizontal_wrapped(|ui| {
                for (label, count) in [("Off", 0), ("Keep 3", 3), ("Keep 5", 5), ("Keep 10", 10)] {
                    let variant = if count == keep { Variant::PRIMARY } else { Variant::SECONDARY };
                    if Button::new(label).variant(variant).show(ui).clicked() && count != keep {
                        result = Response::SaveAuto(count);
                    }
                }
            });
            if ![0, 3, 5, 10].contains(&keep) {
                caption(ui, &format!("Currently keeping the newest {keep}."));
            }
            caption(
                ui,
                "When on, BoxCraft saves the powered-off disk before each start from disk, named “Auto” with the date and time in UTC, and deletes the oldest automatic snapshots beyond the number kept. Snapshots you create or rename are never deleted. If space is low or the snapshot fails, the guest still starts and the troubleshooting log says why. Nothing is saved while the guest runs. Change this while the guest is powered off.",
            );
        }
        ui.add_space(space(ui).pad.regular);
        section(ui, "Snapshot tree");
        if let Some(note) = &self.tree.note {
            ui.horizontal_top(|ui| {
                Icon::new(IconId::new("warning").into()).show(ui);
                ui.vertical(|ui| Text::new(note.clone()).show(ui));
            });
        }
        if self.tree.nodes.is_empty() {
            caption(ui, "No snapshots yet.");
            return result;
        }
        caption(
            ui,
            "Each snapshot sits below the one it was taken from, and “Current state” below the snapshot it is based on. Restoring a snapshot replaces the current state: the current state is discarded unless you snapshot it first.",
        );
        ui.add_space(gaps(ui).inline);
        let rows = self.tree.rows();
        let tree = &self.tree;
        List::<String>::new("Snapshot tree")
            .tree(true)
            .natural_height(true)
            .selection(Bind::bound(&mut self.selection))
            .show_items(ui, &TreeRows(&rows), &mut |key, _| match tree.node(key) {
                Some(node) => {
                    let mut row = ListRow::new(node.name.clone())
                        .depth(node.depth)
                        .icon(IconId::new("camera").into())
                        .detail(if node.parent_known {
                            taken(node.taken)
                        } else {
                            format!("{}   ·   Parent unknown", taken(node.taken))
                        })
                        .accessible_name(snapshot_name(node));
                    if node.automatic {
                        row = row.trailing("Automatic");
                    }
                    if node.memory {
                        row = row.trailing("Includes memory");
                    }
                    row
                }
                None => ListRow::new("Current state")
                    .depth(
                        rows.iter()
                            .find_map(|row| match row {
                                SnapshotRow::Current { depth } => Some(*depth),
                                SnapshotRow::Snapshot(_) => None,
                            })
                            .unwrap_or(0),
                    )
                    .strong(true)
                    .icon(IconId::new("drive").into())
                    .detail(current_detail(tree))
                    .trailing("You are here")
                    .accessible_name(format!("Current state, {}", current_detail(tree))),
            });
        ui.add_space(gaps(ui).inline);
        let chosen = self.selection.items.first().filter(|name| tree.node(name).is_some()).cloned();
        ui.horizontal_wrapped(|ui| {
            let ready = chosen.is_some();
            if Button::new("Restore").icon(IconId::new("refresh")).enabled(ready).show(ui).clicked()
                && let Some(name) = &chosen
            {
                self.confirm = Some((SnapshotAction::Restore, name.clone()));
            }
            if Button::new("Rename").variant(Variant::GHOST).enabled(ready).show(ui).clicked()
                && let Some(name) = &chosen
            {
                self.rename = Some((name.clone(), name.clone()));
            }
            if Button::new("Edit description").variant(Variant::GHOST).enabled(ready && powered_off).show(ui).clicked()
                && let Some(node) = chosen.as_deref().and_then(|name| tree.node(name))
            {
                self.description = Some(Description {
                    name: node.name.clone(),
                    original: node.description.clone(),
                    draft: node.description.clone(),
                });
            }
            if Button::new("Delete")
                .icon(IconId::new("trash"))
                .variant(Variant::GHOST)
                .enabled(ready)
                .show(ui)
                .clicked()
                && let Some(name) = &chosen
            {
                self.confirm = Some((SnapshotAction::Delete, name.clone()));
            }
        });
        if let Some(node) = chosen.as_deref().and_then(|name| tree.node(name))
            && !node.description.is_empty()
        {
            Text::new(format!("Description: {}", node.description)).show(ui);
        }
        if let Some(node) = chosen.as_deref().and_then(|name| tree.node(name)) {
            if self.preview.as_ref().is_none_or(|(name, _)| name != &node.name) {
                let texture = manager.snapshot_preview(machine.id, node).map(|picture| {
                    let size = [picture.width as usize, picture.height as usize];
                    let image = egui::ColorImage::from_rgba_unmultiplied(size, &picture.rgba);
                    ui.ctx().load_texture("Snapshot preview", image, egui::TextureOptions::LINEAR)
                });
                self.preview = Some((node.name.clone(), texture));
            }
            if let Some((_, Some(texture))) = &self.preview {
                let label = format!("Guest display before the snapshot {}", node.name);
                let size = texture.size_vec2();
                let tex_id = texture.id();
                let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.));
                let aspect = craft_ui::list::ThumbAspect::of_size(size.x, size.y);
                ui.scope(|ui| {
                    ui.set_max_width(ui.available_width().min(size.x));
                    craft_ui::display::Picture::painter(label, aspect, move |painter, rect| {
                        painter.picture(tex_id, rect, uv, 0.);
                    })
                    .extent(craft_ui::display::PictureSize::Fill)
                    .show(ui);
                });
            } else if !node.memory {
                caption(ui, "No guest display preview for this snapshot.");
            } else {
                caption(ui, "No screenshot was saved with this snapshot.");
            }
        } else {
            self.preview = None;
        }
        caption(
            ui,
            &match &chosen {
                Some(name) if tree.node(name).is_some_and(|node| node.automatic) => {
                    format!("Selected: {name}. It is automatic: rename it to keep it from being replaced.")
                }
                Some(name) => format!("Selected: {name}."),
                None if self.selection.items.is_empty() => {
                    "Select a snapshot to see its details and actions. The arrow keys move through the tree.".to_owned()
                }
                None => "The current state is what the disk holds now. Create a snapshot above to keep it.".to_owned(),
            },
        );
        result
    }
}

/// The key of the current state's row. No snapshot has an empty name.
const CURRENT_ROW: &str = "";

/// The rows of the tree in display order, for the list widget.
struct TreeRows<'a>(&'a [SnapshotRow<'a>]);

impl DisplayOrder<String> for TreeRows<'_> {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn key(&self, at: usize) -> String {
        match self.0[at] {
            SnapshotRow::Snapshot(node) => node.name.clone(),
            SnapshotRow::Current { .. } => CURRENT_ROW.to_owned(),
        }
    }

    fn index_of(&self, key: &String) -> Option<usize> {
        (0..self.0.len()).find(|&at| self.key(at) == *key)
    }

    fn depth(&self, at: usize) -> usize {
        match self.0[at] {
            SnapshotRow::Snapshot(node) => node.depth,
            SnapshotRow::Current { depth } => depth,
        }
    }

    fn text(&self, at: usize) -> Option<std::borrow::Cow<'_, str>> {
        Some(match self.0[at] {
            SnapshotRow::Snapshot(node) => node.name.as_str().into(),
            SnapshotRow::Current { .. } => "Current state".into(),
        })
    }
}

impl ItemSource<String> for TreeRows<'_> {}

fn taken(secs: Option<u64>) -> String {
    secs.map_or_else(|| "Time unknown".to_owned(), |secs| format!("Taken {}", boxcraft_engine::local_label(secs)))
}

/// What a screen reader says for a snapshot's row. It starts with the name the row shows.
fn snapshot_name(node: &boxcraft_engine::SnapshotNode) -> String {
    let mut name = format!("{}, snapshot, {}", node.name, taken(node.taken).to_lowercase().replace("utc", "UTC"));
    name.push_str(&match (&node.parent, node.parent_known) {
        (Some(parent), _) => format!(", child of {parent}"),
        (None, true) => ", no parent".to_owned(),
        (None, false) => ", parent unknown".to_owned(),
    });
    if node.memory {
        name.push_str(", includes memory");
    }
    if node.automatic {
        name.push_str(", automatic");
    }
    name
}

fn current_detail(tree: &SnapshotTree) -> String {
    match (&tree.current.parent, tree.current.parent_known) {
        (Some(parent), _) => format!("Based on {parent}"),
        (None, true) => "Not based on a snapshot".to_owned(),
        (None, false) => "Parent unknown".to_owned(),
    }
}

/// Whether this disk takes snapshots, which its engine decides and not the host.
pub(super) fn snapshots_supported(machine: &Machine, engine: Option<boxcraft_engine::DiskEngine>) -> bool {
    use boxcraft_engine::DiskEngine;
    // A Hyper-V guest keeps no firmware variables between boots, so its disk is its whole state. A
    // QCOW2 snapshot of a UEFI disk keeps its variables file beside it. Apple's raw image has none.
    machine.disk.is_some() && matches!(engine, Some(DiskEngine::HyperV | DiskEngine::Qemu))
}

/// Whether this disk can be copied into a clone: a QCOW2 disk or a Hyper-V VHDX, never Apple's raw image.
pub(super) fn clone_supported(engine: Option<boxcraft_engine::DiskEngine>) -> bool {
    matches!(engine, Some(boxcraft_engine::DiskEngine::Qemu | boxcraft_engine::DiskEngine::HyperV))
}

/// `serial` is None on the serial log page, and otherwise says whether to offer that page.
fn log_view(ui: &mut Ui, log: &Result<String, String>, machine: &str, serial: Option<bool>) -> Response {
    heading(ui, &format!("{}   ·   {machine}", if serial.is_some() { "Troubleshooting log" } else { "Serial log" }));
    caption(
        ui,
        if serial.is_none() {
            "The last 64 KiB this VM's guest wrote to its serial port, with the end of the previous boot first. The guest chooses this text, so it can contain passwords or keys. Read it before you copy or save it. Kept in the VM's folder, up to 2 MiB. Open this page again to refresh it."
        } else {
            "Records when this VM was started, asked to stop or failed to start, and what QEMU printed while starting. Host paths outside the VM's folder are hidden. The guest screen, keystrokes and passwords are never recorded. Kept in the VM's folder, up to 128 KiB."
        },
    );
    ui.add_space(space(ui).pad.regular);
    let mut result = Response::None;
    ui.horizontal_wrapped(|ui| {
        if action(ui, "Back", "arrow_left_fixed", Variant::GHOST) {
            result = Response::Back;
        }
        if let Ok(text) = log
            && !text.is_empty()
            && action(ui, "Copy log", "copy", Variant::SECONDARY)
        {
            ui.ctx().copy_text(text.clone());
        }
        if log.as_ref().is_ok_and(|text| !text.is_empty()) && action(ui, "Save log…", "save", Variant::SECONDARY) {
            result = Response::SaveLog;
        }
        if serial == Some(true) && action(ui, "Serial log", "file", Variant::SECONDARY) {
            result = Response::SerialLog;
        }
    });
    Divider::horizontal().show(ui);
    match log {
        Ok(text) if text.is_empty() && serial.is_none() => {
            caption(ui, "The guest has written nothing to its serial port yet.")
        }
        Ok(text) if text.is_empty() => caption(ui, "Nothing recorded yet. Entries appear after the next start."),
        Ok(text) => {
            let label = if serial.is_some() { "Troubleshooting log" } else { "Serial log" };
            drop(SelectableText::new(label, text).mono().multiline().show(ui))
        }
        Err(error) => problem(ui, error),
    }
    result
}

/// Recorded traffic files, the one whose deletion awaits confirmation, and what each holds. The
/// summaries are read off the frame loop, since a VM's captures can add up to gigabytes.
pub(super) struct Captures {
    list: Result<Vec<boxcraft_engine::TrafficCapture>, String>,
    confirm: Option<String>,
    summaries: HashMap<String, Result<boxcraft_engine::CaptureSummary, String>>,
    reading: Option<Receiver<Result<Vec<boxcraft_engine::SummarizedCapture>, String>>>,
}

impl Captures {
    pub(super) fn open(manager: &Manager, id: MachineId) -> Self {
        let list = manager.captures(id);
        let reading = list.as_ref().is_ok_and(|list| !list.is_empty()).then(|| {
            let (sender, reading) = mpsc::channel();
            let library = manager.path().to_owned();
            std::thread::spawn(move || {
                let summaries = Manager::open(Some(library))
                    .map_err(|e| e.to_string())
                    .and_then(|manager| manager.summarized_captures(id));
                let _ = sender.send(summaries);
            });
            reading
        });
        Self { list, confirm: None, summaries: HashMap::new(), reading }
    }

    fn receive(&mut self, ui: &Ui) {
        let Some(reading) = &self.reading else { return };
        match reading.try_recv() {
            Ok(Ok(found)) => {
                for entry in found {
                    let summary = match (entry.summary, entry.summary_unavailable) {
                        (Some(summary), _) => Ok(summary),
                        (None, reason) => Err(reason.unwrap_or_default()),
                    };
                    self.summaries.insert(entry.capture.name, summary);
                }
                self.reading = None;
            }
            Ok(Err(error)) => {
                if let Ok(list) = &self.list {
                    for capture in list {
                        self.summaries.insert(capture.name.clone(), Err(error.clone()));
                    }
                }
                self.reading = None;
            }
            Err(TryRecvError::Empty) => ui.ctx().request_repaint_after(std::time::Duration::from_millis(100)),
            Err(TryRecvError::Disconnected) => self.reading = None,
        }
    }

    fn show(&mut self, ui: &mut Ui, machine: &str) -> Response {
        self.receive(ui);
        let Self { list, confirm, summaries, reading } = self;
        heading(ui, &format!("Traffic captures   ·   {machine}"));
        caption(
            ui,
            &format!(
                "Network traffic recorded from this VM's console with Devices → Start traffic capture, as pcap files for Wireshark or tcpdump. A capture holds everything the guest sent and received, including passwords, cookies and personal data sent without encryption. Keep the files private and read them before you share one. Each stops at {} and a VM keeps up to 16. They stay in the VM's folder. Removing the VM and choosing to delete its files deletes the captures for good. Captures are never copied into a clone or a support bundle.",
                activity::bytes(boxcraft_engine::CAPTURE_LIMIT)
            ),
        );
        ui.add_space(space(ui).pad.regular);
        let mut result = Response::None;
        ui.horizontal_wrapped(|ui| {
            if action(ui, "Back", "arrow_left_fixed", Variant::GHOST) {
                result = Response::Back;
            }
            if action(ui, "Refresh", "refresh", Variant::SECONDARY) {
                result = Response::Captures(None);
            }
            if list.as_ref().is_ok_and(|list| !list.is_empty())
                && action(ui, "Show folder", "folder", Variant::SECONDARY)
            {
                result = Response::RevealCaptures;
            }
        });
        Divider::horizontal().show(ui);
        match list {
            Ok(list) if list.is_empty() => caption(ui, "No captures yet."),
            Ok(list) => {
                for capture in list {
                    ui.push_id(&capture.name, |ui| {
                        ui.horizontal(|ui| {
                            Text::new(capture.name.clone()).show(ui);
                            caption(ui, &activity::bytes(capture.bytes));
                            if capture.recording {
                                Badge::new("Recording").show(ui);
                            } else if confirm.as_ref() != Some(&capture.name) {
                                if action(ui, "Delete…", "trash", Variant::GHOST) {
                                    *confirm = Some(capture.name.clone());
                                }
                            } else {
                                if action(ui, "Delete for good", "trash", Variant::DANGER) {
                                    result = Response::Captures(confirm.take());
                                }
                                if action(ui, "Cancel", "x_circle", Variant::SECONDARY) {
                                    *confirm = None;
                                }
                            }
                        });
                        match summaries.get(&capture.name) {
                            Some(Ok(summary)) => {
                                caption(ui, &capture_summary(summary));
                                if let Some(why) = &summary.incomplete {
                                    caption(ui, why);
                                }
                            }
                            Some(Err(reason)) => caption(ui, reason),
                            None if reading.is_some() => caption(ui, "Reading the capture…"),
                            None => {}
                        }
                    });
                }
            }
            Err(error) => problem(ui, error),
        }
        result
    }
}

/// One line on what a capture holds: frames, bytes on the wire, when, and the most common protocols.
fn capture_summary(summary: &boxcraft_engine::CaptureSummary) -> String {
    // RFC 3339 to the second, in UTC.
    let time = |stamp: &Option<String>| {
        stamp.as_deref().and_then(|s| s.get(..19)).map(|s| format!("{} UTC", s.replacen('T', " ", 1)))
    };
    let frames = if summary.frames == 1 { "1 frame".to_owned() } else { format!("{} frames", summary.frames) };
    let mut parts = vec![frames, format!("{} on the wire", activity::bytes(summary.bytes))];
    match (time(&summary.first_frame), time(&summary.last_frame)) {
        (Some(first), Some(last)) if first == last => parts.push(first),
        (Some(first), Some(last)) => parts.push(format!("{first} to {last}")),
        _ => {}
    }
    if !summary.protocols.is_empty() {
        let protocols: Vec<_> = summary.protocols.iter().map(|p| format!("{} {}", p.protocol, p.frames)).collect();
        parts.push(protocols.join(", "));
    }
    parts.join("   ·   ")
}

fn clone_view(
    ui: &mut Ui,
    name: &mut String,
    with_snapshots: &mut bool,
    source: &Machine,
    manager: &Manager,
) -> Response {
    clone_view_with_engine(ui, name, with_snapshots, source, manager, manager.disk_engine(source.id))
}

fn clone_view_with_engine(
    ui: &mut Ui,
    name: &mut String,
    with_snapshots: &mut bool,
    source: &Machine,
    manager: &Manager,
    engine: Option<boxcraft_engine::DiskEngine>,
) -> Response {
    let qemu_disk = engine == Some(boxcraft_engine::DiskEngine::Qemu);
    if !qemu_disk {
        *with_snapshots = false;
    }
    heading(ui, &format!("Clone   ·   {}", source.config.name));
    caption(
        ui,
        "Copy the virtual disks and machine settings into an independent machine. Port forwarding rules, shared folders and TPM state stay with the original.",
    );
    ui.add_space(space(ui).pad.regular);
    section(ui, "Name of copy");
    // Opened from Clone or its shortcut, the page starts in its one field.
    let focus = super::opened(ui, ui.make_persistent_id("clone opened"));
    let field =
        TextField::new("Name of copy", Bind::bound(name)).placeholder("New machine name").sizing(Sizing::FillWidth);
    if focus { field.request_focus(craft_ui::runtime::focus::FocusRequest::Take) } else { field }.show(ui);
    ui.add_space(space(ui).pad.regular);
    section(ui, "Full clone");
    let extra = match source.data_disks.len() {
        0 => String::new(),
        1 => format!(" + 1 data disk ({} GiB)", source.data_disks[0].gib),
        n => {
            let total: u32 = source.data_disks.iter().map(|d| d.gib).sum();
            format!(" + {n} data disks ({total} GiB total)")
        }
    };
    Text::new(format!(
        "{} GiB {}{extra}   ·   {} MiB memory   ·   {} {}",
        source.config.disk_gib,
        super::disk_format(engine),
        source.config.memory_mib,
        source.config.cpus,
        super::virtual_cpus(source.config.cpus)
    ))
    .show(ui);
    if qemu_disk {
        ui.add_space(craft_ui::runtime::env::Env::of(ui).tokens.space.gap.inline);
        Checkbox::new(Bind::bound(with_snapshots)).label("Include offline snapshot history").show(ui);
        caption(
            ui,
            if *with_snapshots {
                "Copies all attached QCOW2 disks together with their offline checkpoints, snapshot tree, saved UEFI variables and snapshot metadata. Live-memory snapshots are refused."
            } else {
                "Copies only the current state of the system and attached data disks; snapshot history stays with the original."
            },
        );
    }
    caption(
        ui,
        "The copy receives a new machine ID and fresh disk IDs. Guest accounts, passwords and hostnames are copied with the disk.",
    );
    let suggestion = name.trim();
    let duplicate = manager.machines().iter().any(|m| m.config.name.to_lowercase() == suggestion.to_lowercase());
    if duplicate {
        caption(ui, "Choose a name that isn’t already in your library.");
    }
    let mut result = Response::None;
    ui.add_space(space(ui).pad.regular);
    ui.horizontal_wrapped(|ui| {
        if Button::new("Create full clone")
            .icon(IconId::new("drive"))
            .variant(Variant::PRIMARY)
            .enabled(!duplicate && !suggestion.is_empty())
            .show(ui)
            .clicked()
        {
            result = Response::Run(Request::Clone {
                name: suggestion.to_owned(),
                with_snapshots: qemu_disk && *with_snapshots,
            });
        }
        if super::cancel(ui) {
            result = Response::Back;
        }
    });
    result
}

#[test]
fn what_a_disk_offers_follows_its_engine_and_not_the_host() {
    use boxcraft_engine::{Architecture, Definition, Disk, DiskEngine, Firmware};
    let disk = |firmware| Machine {
        id: MachineId::new_v4(),
        config: Definition::default(),
        disk: Some(Disk { id: MachineId::new_v4(), gib: 8, firmware, architecture: Architecture::X86_64 }),
        forwards: vec![],
        shares: vec![],
        data_disks: vec![],
        created: None,
    };
    let (bios, uefi) = (disk(Firmware::Bios), disk(Firmware::Uefi));
    // QEMU and Hyper-V snapshot either firmware's disk, Apple's raw image none.
    assert!(snapshots_supported(&bios, Some(DiskEngine::Qemu)) && snapshots_supported(&uefi, Some(DiskEngine::Qemu)));
    assert!(snapshots_supported(&uefi, Some(DiskEngine::HyperV)));
    assert!(!snapshots_supported(&bios, Some(DiskEngine::Apple)) && !snapshots_supported(&bios, None));
    let mut none = bios.clone();
    none.disk = None;
    assert!(!snapshots_supported(&none, Some(DiskEngine::Qemu)));
    assert!(
        clone_supported(Some(DiskEngine::Qemu)) && !clone_supported(Some(DiskEngine::Apple)) && !clone_supported(None)
    );
}

#[test]
fn clone_page_shows_data_disks_and_toggles_snapshot_history_for_qemu_disks() {
    use boxcraft_engine::{Architecture, DataDisk, Definition, Disk, DiskEngine, Firmware};
    use craft_ui::testing::Fixture;
    use std::{cell::RefCell, rc::Rc};

    let tmp = tempfile::tempdir().unwrap();
    let library = tmp.path().join("lab.json");
    let mut manager = Manager::open(Some(library)).unwrap();
    let id = manager.create(Definition { name: "Origin".into(), disk_gib: 8, ..Default::default() }).unwrap();
    let mut source = manager.get(id).unwrap().clone();
    source.disk =
        Some(Disk { id: MachineId::new_v4(), gib: 8, firmware: Firmware::Bios, architecture: Architecture::X86_64 });
    source.data_disks.push(DataDisk { id: MachineId::new_v4(), gib: 12 });

    let name = Rc::new(RefCell::new("Origin copy".to_owned()));
    let with_snapshots = Rc::new(RefCell::new(false));
    let response = Rc::new(RefCell::new(Response::None));
    let (name_c, snaps_c, resp_c) = (Rc::clone(&name), Rc::clone(&with_snapshots), Rc::clone(&response));
    let source_q = source.clone();
    let mut fixture = Fixture::new(move |ui| {
        let r = clone_view_with_engine(
            ui,
            &mut name_c.borrow_mut(),
            &mut snaps_c.borrow_mut(),
            &source_q,
            &manager,
            Some(DiskEngine::Qemu),
        );
        if !matches!(r, Response::None) {
            *resp_c.borrow_mut() = r;
        }
    });
    fixture.room(egui::vec2(720., 540.)).settle();
    let texts: Vec<String> = fixture.texts().iter().map(|run| run.text.clone()).collect();
    assert!(texts.iter().any(|t| t.contains("1 data disk (12 GiB)")), "{texts:?}");
    let tree = fixture.tree();
    let checkbox = tree
        .keys()
        .into_iter()
        .find(|key| tree.name_of(*key) == Some("Include offline snapshot history"))
        .expect("snapshot history checkbox for QEMU disk");
    let target = fixture.target(checkbox).unwrap();
    fixture.click(&target);
    fixture.settle();
    assert!(*with_snapshots.borrow());
    let submit = fixture
        .tree()
        .keys()
        .into_iter()
        .find(|key| fixture.tree().name_of(*key) == Some("Create full clone"))
        .expect("Create full clone button");
    let target = fixture.target(submit).unwrap();
    fixture.click(&target);
    fixture.settle();
    assert!(matches!(
        &*response.borrow(),
        Response::Run(Request::Clone { name, with_snapshots: true }) if name == "Origin copy"
    ));

    // Non-QEMU disks (Hyper-V) do not offer offline snapshot history cloning and reset the flag.
    let tmp2 = tempfile::tempdir().unwrap();
    let mut hv_manager = Manager::open(Some(tmp2.path().join("hv.json"))).unwrap();
    let hv_id = hv_manager.create(Definition { name: "HV".into(), disk_gib: 8, ..Default::default() }).unwrap();
    let hv_source = hv_manager.get(hv_id).unwrap().clone();
    let hv_name = Rc::new(RefCell::new("HV copy".to_owned()));
    let hv_snaps = Rc::new(RefCell::new(true));
    let (hv_n, hv_s) = (Rc::clone(&hv_name), Rc::clone(&hv_snaps));
    let mut hv_fixture = Fixture::new(move |ui| {
        let _ = clone_view_with_engine(
            ui,
            &mut hv_n.borrow_mut(),
            &mut hv_s.borrow_mut(),
            &hv_source,
            &hv_manager,
            Some(DiskEngine::HyperV),
        );
    });
    hv_fixture.room(egui::vec2(720., 540.)).settle();
    assert!(!*hv_snaps.borrow());
    assert!(
        hv_fixture
            .tree()
            .keys()
            .into_iter()
            .all(|key| hv_fixture.tree().name_of(key) != Some("Include offline snapshot history"))
    );
}

#[test]
fn snapshot_description_editor_can_clear_but_cannot_change_a_running_guest() {
    use craft_ui::testing::Fixture;
    use std::{cell::RefCell, rc::Rc};

    let editor = Rc::new(RefCell::new(Description {
        name: "Before updates".into(),
        original: "Old notes".into(),
        draft: String::new(),
    }));
    let powered_off = Rc::new(RefCell::new(false));
    let result = Rc::new(RefCell::new(Response::None));
    let (draft, off, response) = (editor.clone(), powered_off.clone(), result.clone());
    let mut fixture = Fixture::new(move |ui| {
        let submitted = draft.borrow_mut().show(ui, *off.borrow());
        if !matches!(submitted, Response::None) {
            *response.borrow_mut() = submitted;
        }
    });
    fixture.room(egui::vec2(720., 540.)).settle();
    let save = |fixture: &mut Fixture| {
        let tree = fixture.tree();
        let key = tree.keys().into_iter().find(|key| tree.name_of(*key) == Some("Save description")).unwrap();
        fixture.click(&fixture.target(key).unwrap());
        fixture.settle();
    };
    save(&mut fixture);
    assert!(matches!(*result.borrow(), Response::None));
    *powered_off.borrow_mut() = true;
    editor.borrow_mut().draft = "a".repeat(257);
    fixture.settle();
    save(&mut fixture);
    assert!(matches!(*result.borrow(), Response::None));
    editor.borrow_mut().draft.clear();
    fixture.settle();
    save(&mut fixture);
    assert!(matches!(
        &*result.borrow(),
        Response::Run(Request::Describe(name, text)) if name == "Before updates" && text.is_empty()
    ));
}

#[test]
fn snapshot_description_completion_keeps_the_view_and_only_updates_the_selected_machine() {
    use boxcraft_engine::Definition;

    let dir = tempfile::tempdir().unwrap();
    let mut manager = Manager::open(Some(dir.path().join("library.json"))).unwrap();
    let mut machine = |name: &str| {
        let id =
            manager.create(Definition { name: name.into(), cpus: 1, memory_mib: 512, ..Default::default() }).unwrap();
        manager.get(id).unwrap().clone()
    };
    let original = machine("Original");
    let other = machine("Other");
    let ctx = Context::default();
    let mut desktop = Desktop::new(&ctx, manager, None);
    let report = |desktop: &mut Desktop, outcome: ResultOfJob| {
        let (tx, result) = mpsc::channel();
        tx.send(outcome).unwrap();
        desktop.job = Some(Job {
            machine: original.clone(),
            phase: Default::default(),
            cancel: None,
            result,
            start: false,
            macos: false,
            describe: true,
        });
        let mut output = ctx.run_ui(Default::default(), |ui| desktop.poll_storage(ui.ctx()));
        // This headless test does not paint the frame or use its font atlas.
        output.textures_delta.clear();
    };
    let open = |desktop: &mut Desktop, id, draft: &str| {
        desktop.select(Some(id));
        desktop.page = Some(Page::Snapshots(Snapshots {
            description: Some(Description {
                name: "Before updates".into(),
                original: String::new(),
                draft: draft.into(),
            }),
            ..Default::default()
        }));
    };
    let tree = SnapshotTree { note: Some("Refreshed tree".into()), ..Default::default() };
    open(&mut desktop, original.id, "Keep this draft");
    report(&mut desktop, Err("Could not write the description".into()));
    assert!(
        matches!(
            &desktop.page,
            Some(Page::Snapshots(view)) if view.description.as_ref().is_some_and(|d| d.draft == "Keep this draft")
        ),
        "a failed save must keep the page and draft"
    );
    assert_eq!(desktop.message, "Could not write the description");

    report(&mut desktop, Ok(Outcome::Described(Ok(tree.clone()))));
    assert!(
        matches!(
            &desktop.page,
            Some(Page::Snapshots(view)) if view.description.is_none() && view.tree == tree
        ),
        "a successful save must update the tree and keep the page open"
    );

    open(&mut desktop, other.id, "Other machine draft");
    report(&mut desktop, Ok(Outcome::Described(Ok(tree))));
    assert_eq!(desktop.selection, Some(other.id));
    assert!(
        matches!(
            &desktop.page,
            Some(Page::Snapshots(view)) if view.tree == SnapshotTree::default()
                && view.description.as_ref().is_some_and(|d| d.draft == "Other machine draft")
        ),
        "a late completion must not change a different machine's page"
    );
}
