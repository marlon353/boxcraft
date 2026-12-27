//! Suspend to disk. QEMU writes the paused guest's memory and device state to a file in the machine
//! folder and quits. The next start runs the same QEMU arguments, loads the file and deletes it
//! before the guest runs again, so a saved state is never loaded twice. Nothing is written into the
//! disk image, so this works with either firmware and leaves the snapshot list alone.
use super::{Boot, Instance, Monitor, checked_path, execute, lock, log, regular, request, text, wants_tpm};
use boxcraft_model::{Definition, MachineId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant, UNIX_EPOCH},
};

/// Memory and device state, as QEMU's migration stream.
const STATE: &str = "suspend.state";
/// Written last and removed first: the saved state counts only while this exists.
const META: &str = "suspend.json";
/// What the running QEMU was started with.
const LAUNCH: &str = "launch.json";
const LIMIT: u64 = 256 * 1024;
/// Writing a large guest's memory can keep QEMU from answering for a while.
const PATIENCE: Duration = Duration::from_secs(120);

pub const NOT_SUSPENDED: &str = "This machine has no saved state.";
const CHANGED: &str = "This machine's settings or media changed after it was suspended, so its saved state no longer fits. Undo the change, or discard the saved state to start it from its disk.";
const DISK_CHANGED: &str = "This machine's disk changed after it was suspended. Resuming would run old memory on a different disk and damage it. Discard the saved state to start it from its disk.";

/// What a start recorded, so that a suspended guest gets the same virtual hardware back.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(super) struct Launch {
    /// The session these arguments started. A record left by an earlier session is never used.
    token: MachineId,
    /// QEMU and its arguments, with the session name replaced.
    args: Vec<String>,
    /// The disc in the drive at start, which is not always the saved one.
    pub(super) optical: Option<PathBuf>,
    pub(super) installer: bool,
    /// The start kept a serial log to answer the disc's key prompt, which is part of its hardware.
    #[serde(default)]
    pub(super) disc_prompt: bool,
    #[serde(default)]
    pub(super) pxe: bool,
    /// Why this session cannot be suspended, as the end of "because …".
    blocker: Option<String>,
    /// True when the guest booted with passthrough PCI/USB devices in its launch command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    boot_devices: bool,
    /// True while one or more hot-plugged host USB devices are currently attached.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hotplug_usb: bool,
}

/// Size and modification time of a file the guest writes.
type Stamp = (u64, u128);

#[derive(Serialize, Deserialize)]
pub(super) struct Saved {
    pub(super) launch: Launch,
    /// The QEMU that wrote the state. Another version may lay out its devices differently.
    qemu: String,
    /// The guest's writable files once QEMU had closed them. None when they could not be read.
    files: Option<Vec<Stamp>>,
}

fn read<T: DeserializeOwned>(dir: &Path, name: &str) -> Result<Option<T>, String> {
    let path = checked_path(dir, name, false).map_err(text)?;
    match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(text(e)),
        Ok(file) => serde_json::from_reader(file.take(LIMIT)).map(Some).map_err(text),
    }
}

fn write<T: Serialize>(dir: &Path, name: &str, value: &T) -> Result<(), String> {
    let path = checked_path(dir, name, false).map_err(text)?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(text)?;
    serde_json::to_writer(file.as_file_mut(), value).map_err(text)?;
    file.as_file().sync_all().map_err(text)?;
    file.persist(path).map_err(text)?;
    Ok(())
}

fn remove(dir: &Path, name: &str) -> Result<(), String> {
    match fs::remove_file(checked_path(dir, name, false).map_err(text)?) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(text(e)),
        _ => Ok(()),
    }
}

fn stamps(files: &[&Path]) -> Option<Vec<Stamp>> {
    files
        .iter()
        .map(|path| {
            let meta = path.metadata().ok()?;
            Some((meta.len(), meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos()))
        })
        .collect()
}

/// The files a guest writes, in the order their stamps are kept: the system disk, the data disks
/// and the UEFI variables.
pub fn written<'a>(image: &'a Path, data: &'a [PathBuf], efi: Option<&'a (PathBuf, PathBuf)>) -> Vec<&'a Path> {
    std::iter::once(image).chain(data.iter().map(PathBuf::as_path)).chain(efi.map(|(_, vars)| vars.as_path())).collect()
}

/// Whether a complete saved state waits in this machine folder.
pub fn saved(dir: &Path) -> bool {
    regular(&dir.join(META)).is_ok() && regular(&dir.join(STATE)).is_ok()
}

/// Delete the saved state. The guest's disk is as it was when the guest was suspended, as after a power cut.
pub fn discard(dir: &Path) -> Result<(), String> {
    remove(dir, META)?;
    remove(dir, STATE)
}

/// Record the guest's writable files once QEMU has closed them. A resume refuses a disk that changed since.
pub fn seal(dir: &Path, files: &[&Path]) -> Result<(), String> {
    let mut saved: Saved = read(dir, META)?.ok_or(NOT_SUSPENDED)?;
    saved.files = stamps(files);
    write(dir, META, &saved)
}

pub(super) const DEVICES_BLOCKER: &str = "it uses devices of this computer";

/// The running session can no longer be reproduced by a start, for example after its floppy was
/// swapped. `reason` ends the sentence "… cannot be suspended to disk because".
pub fn block(dir: &Path, reason: &str) {
    if let Ok(Some(mut launch)) = read::<Launch>(dir, LAUNCH) {
        launch.blocker.get_or_insert_with(|| reason.to_owned());
        let _ = write(dir, LAUNCH, &launch);
    }
}

/// Track whether hot-plugged host USB devices are currently attached, independently of boot-time
/// passthrough or persistent media-change blockers (such as floppy swaps).
pub fn set_hotplug_usb(dir: &Path, attached: bool) -> Result<(), String> {
    if let Some(mut launch) = read::<Launch>(dir, LAUNCH)? {
        launch.hotplug_usb = attached;
        write(dir, LAUNCH, &launch)?;
    }
    Ok(())
}

impl Launch {
    pub(super) fn new(plan: &Boot<'_>, run: &Instance, cmd: &Command, pxe: bool) -> Self {
        let name = run.name();
        let has_usb_host = cmd.get_args().any(|arg| arg.to_str().is_some_and(|s| s.starts_with("usb-host,")));
        let boot_devices = !plan.devices.is_empty() || has_usb_host;
        let blocker = [
            (plan.setup.is_some(), "guided setup is running in it"),
            (plan.key.is_some(), "its disk is encrypted and the saved memory would not be"),
            (boot_devices, DEVICES_BLOCKER),
            (wants_tpm(plan), "its TPM keeps its state outside QEMU"),
            (
                plan.kernel.is_some() && !plan.installer && plan.setup.is_none() && !pxe,
                "it started with a direct boot kernel",
            ),
        ]
        .iter()
        .find_map(|(blocked, why)| blocked.then(|| (*why).to_owned()));
        Self {
            token: run.token,
            args: std::iter::once(cmd.get_program())
                .chain(cmd.get_args())
                .map(|arg| arg.to_string_lossy().replace(&name, "BoxCraft-SESSION"))
                .collect(),
            optical: plan.optical.map(Path::to_path_buf),
            installer: plan.installer,
            disc_prompt: plan.disc_prompt,
            pxe,
            blocker,
            boot_devices,
            hotplug_usb: false,
        }
    }

    /// The definition with the guest agent channel this start had, when it is left to the guest's label. Another
    /// BoxCraft version may read the label differently, and the saved memory needs the same hardware.
    pub(super) fn agent_kept(&self, config: &Definition) -> Definition {
        let had = self.args.iter().any(|arg| super::AGENT.last().is_some_and(|port| arg == port));
        Definition { guest_agent: config.guest_agent.or(Some(had)), ..config.clone() }
    }

    /// Best effort: a session without this record still runs, and says so when asked to suspend.
    pub(super) fn record(&self, dir: &Path) {
        if let Err(error) = write(dir, LAUNCH, self) {
            log::record(dir, &[], &format!("This session cannot be suspended to disk. {error}"));
        }
    }
}

impl Saved {
    pub(super) fn load(dir: &Path) -> Result<Self, String> {
        if !saved(dir) {
            return Err(NOT_SUSPENDED.into());
        }
        read(dir, META)?.ok_or_else(|| NOT_SUSPENDED.into())
    }

    /// Refuse a start that would give the saved memory other hardware or another disk.
    pub(super) fn fits(&self, now: &Launch, files: &[&Path]) -> Result<(), String> {
        // The serial log of a socket port and the host `-sandbox` seccomp policy are host-side
        // choices, not virtual guest hardware, so a state saved before they existed still resumes.
        let guest = |args: &[String]| -> Vec<String> {
            let mut out = Vec::with_capacity(args.len());
            let mut iter = args.iter();
            while let Some(arg) = iter.next() {
                if arg == "-sandbox" {
                    let _ = iter.next();
                    continue;
                }
                out.push(arg.replace(super::serial::SOCKET_LOG, ""));
            }
            out
        };
        if guest(&now.args) != guest(&self.launch.args) {
            return Err(CHANGED.into());
        }
        if self.files.as_ref().is_some_and(|then| stamps(files).as_ref() != Some(then)) {
            return Err(DISK_CHANGED.into());
        }
        Ok(())
    }

    /// Load the state into a QEMU started with `INCOMING`, delete it, and only then let the guest run.
    /// On an error the caller stops that QEMU, which has not run the guest or written to its disk.
    pub(super) fn restore(&self, run: &Instance) -> Result<(), String> {
        const KEPT: &str = "The guest was not started. Its disk is unchanged and its saved state was kept: start it again to retry, or discard the saved state to start from the disk.";
        let _lock = lock(&run.dir, "command.lock")?;
        let mut stream = run.monitor("commands").map_err(text)?;
        stream.get_ref().set_read_timeout(Some(PATIENCE)).map_err(text)?;
        let qemu = version(&mut stream)?;
        if qemu != self.qemu {
            return Err(format!(
                "This machine was suspended by QEMU {} and this computer now runs QEMU {qemu}, which cannot be trusted to read that state. {KEPT}",
                self.qemu
            ));
        }
        let state = run.dir.join(STATE);
        let mut arguments = json!({"channels":channel(&state)?, "exit-on-error":false});
        let mut loading = execute(&mut stream, json!({"execute":"migrate-incoming","arguments":arguments}));
        if loading.as_ref().is_err_and(|e| e.to_string().contains("exit-on-error")) {
            // Before QEMU 9.1 a failed load always ends QEMU, which is reported as a lost connection.
            arguments = json!({"channels":channel(&state)?});
            loading = execute(&mut stream, json!({"execute":"migrate-incoming","arguments":arguments}));
        }
        loading.map_err(text).and_then(|_| finish(&mut stream)).map_err(|e| format!("Resume failed. {e} {KEPT}"))?;
        // From here the state must never be loaded again: the guest is about to change its disk.
        discard(&run.dir).map_err(|e| format!("Resume failed: the saved state could not be removed. {e} {KEPT}"))?;
        execute(&mut stream, json!({"execute":"cont"})).map_err(|e| {
            format!("The guest was restored but is still paused. Resume it from the power commands. {e}")
        })?;
        log::record(&run.dir, &[], "Resumed from the saved state.");
        Ok(())
    }
}

/// Starts QEMU waiting for a saved state, with the guest held until `Saved::restore` lets it run.
pub(super) const INCOMING: [&str; 3] = ["-incoming", "defer", "-S"];

fn version(stream: &mut Monitor) -> Result<String, String> {
    let reply = request(stream, "query-version").map_err(text)?;
    let part = |name: &str| reply["qemu"][name].as_u64().ok_or("QEMU did not report its version");
    Ok(format!("{}.{}.{} {}", part("major")?, part("minor")?, part("micro")?, reply["package"].as_str().unwrap_or(""))
        .trim()
        .to_owned())
}

fn channel(state: &Path) -> Result<Value, String> {
    let filename = state.to_str().ok_or("Use UTF-8 disk paths")?;
    Ok(json!([{"channel-type":"main","addr":{"transport":"file","filename":filename,"offset":0}}]))
}

/// Wait until QEMU has written or read the whole state.
fn finish(stream: &mut Monitor) -> Result<(), String> {
    let started = Instant::now();
    loop {
        let progress = request(stream, "query-migrate").map_err(|e| format!("QEMU stopped answering ({e})."))?;
        match progress["status"].as_str() {
            Some("completed") => return Ok(()),
            Some("failed" | "cancelled") => {
                let reason = progress["error-desc"].as_str().unwrap_or("QEMU gave no reason");
                return Err(format!("{}.", reason.trim_end_matches('.').chars().take(400).collect::<String>()));
            }
            // An hour is far beyond any guest's memory at disk speed.
            _ if started.elapsed() > Duration::from_secs(3600) => return Err("QEMU did not finish in an hour.".into()),
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

pub(super) const OPTICAL_EJECTED: &str = "its optical disc was ejected while it ran";

pub(super) fn optical_ejected_error(had_optical: bool, blocks: &Value) -> Option<String> {
    if had_optical
        && blocks
            .as_array()
            .is_some_and(|devices| !devices.iter().any(|d| d["removable"] == true && d["inserted"].is_object()))
    {
        return Some(format!(
            "This guest cannot be suspended to disk because {OPTICAL_EJECTED}. Shut it down instead."
        ));
    }
    None
}

impl Instance {
    /// Save the guest's memory and devices to the machine folder and stop QEMU. A failure before the
    /// state is complete leaves the guest running as it was. The disk is not written by this.
    pub fn suspend(&self) -> Result<(), String> {
        const RUNS: &str = "The guest keeps running.";
        if self.live {
            return Err("A live session has no disk to resume from, so it cannot be suspended to disk.".into());
        }
        if self.guided {
            return Err("Guided setup cannot be suspended to disk. Wait for it to finish.".into());
        }
        if self.disposable {
            return Err(
                "A disposable session discards its changes when it stops, so it cannot be suspended to disk.".into()
            );
        }
        let _lock = lock(&self.dir, "command.lock")?;
        let launch = read::<Launch>(&self.dir, LAUNCH)?.filter(|launch| launch.token == self.token).ok_or(
            "This guest was started by a BoxCraft without suspend to disk. Shut it down and start it again to be able to suspend it.",
        )?;
        if let Some(why) = &launch.blocker {
            return Err(format!("This guest cannot be suspended to disk because {why}. Shut it down instead."));
        }
        if launch.hotplug_usb {
            return Err(format!(
                "This guest cannot be suspended to disk because {DEVICES_BLOCKER}. Shut it down instead."
            ));
        }
        let mut stream = self.monitor("commands").map_err(text)?;
        let before = request(&mut stream, "query-status").map_err(text)?;
        let paused = match before["status"].as_str() {
            Some("running") => false,
            Some("paused") => true,
            other => return Err(format!("A guest in state {} cannot be suspended.", other.unwrap_or("unknown"))),
        };
        if launch.optical.is_some()
            && let Ok(blocks) = request(&mut stream, "query-block")
            && let Some(err) = optical_ejected_error(true, &blocks)
        {
            return Err(err);
        }
        let qemu = version(&mut stream)?;
        // An earlier state is gone before a new one is written, so a half-written file never counts.
        discard(&self.dir)?;
        let state = checked_path(&self.dir, STATE, false).map_err(text)?;
        let channel = channel(&state)?;
        stream.get_ref().set_read_timeout(Some(PATIENCE)).map_err(text)?;
        let go_on = |stream: &mut Monitor, error: String| {
            let _ = remove(&self.dir, STATE);
            let resumed = paused || execute(stream, json!({"execute":"cont"})).is_ok();
            let error = format!("{}.", error.trim_end_matches('.'));
            let message = if resumed {
                format!("Suspend failed. {error} {RUNS}")
            } else {
                format!("Suspend failed and the guest is paused. Resume it from the power commands. {error}")
            };
            log::record(&self.dir, &[], &message);
            message
        };
        if let Err(error) = execute(&mut stream, json!({"execute":"stop"})) {
            return Err(go_on(&mut stream, text(error)));
        }
        // The default limit is for a network link. This writes to a local file.
        let fast = json!({"execute":"migrate-set-parameters","arguments":{"max-bandwidth":1u64 << 40}});
        let _ = execute(&mut stream, fast);
        let written = execute(&mut stream, json!({"execute":"migrate","arguments":{"channels":channel}}))
            .map_err(text)
            .and_then(|_| finish(&mut stream))
            .and_then(|()| File::options().write(true).open(&state).and_then(|file| file.sync_all()).map_err(text));
        if let Err(error) = written {
            return Err(go_on(&mut stream, error));
        }
        // QEMU has flushed and released the disk. Once it is gone the state is the only copy of the guest's memory.
        if let Err(error) = execute(&mut stream, json!({"execute":"quit"})) {
            return Err(go_on(&mut stream, format!("QEMU did not stop ({error}).")));
        }
        drop(stream);
        let started = Instant::now();
        while self.running() && started.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(50));
        }
        if self.running() {
            let _ = remove(&self.dir, STATE);
            return Err("QEMU saved the guest's state but did not stop within a minute, so the state was not kept. Power the guest off or resume it.".into());
        }
        write(&self.dir, META, &Saved { launch, qemu, files: None }).map_err(|error| {
            let _ = remove(&self.dir, STATE);
            let message = format!(
                "The guest was stopped but its saved state could not be recorded, so it starts from its disk as after a power cut. {error}"
            );
            log::record(&self.dir, &[], &message);
            message
        })?;
        log::record(&self.dir, &[], "Suspended to disk.");
        Ok(())
    }
}

#[cfg(test)]
fn launch(args: &[&str]) -> Launch {
    Launch {
        token: MachineId::new_v4(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        optical: None,
        installer: false,
        disc_prompt: false,
        pxe: false,
        blocker: None,
        boot_devices: false,
        hotplug_usb: false,
    }
}

#[test]
fn hotplug_usb_unblock_restores_suspend_only_when_no_boot_devices_or_other_blocker() {
    let dir = tempfile::tempdir().unwrap();
    // Without launch.json, updating the hot-plug guard is a no-op.
    set_hotplug_usb(dir.path(), true).unwrap();
    let base = launch(&["qemu-system-x86_64"]);
    write(dir.path(), LAUNCH, &base).unwrap();
    set_hotplug_usb(dir.path(), true).unwrap();
    let after_attach = read::<Launch>(dir.path(), LAUNCH).unwrap().unwrap();
    assert!(after_attach.hotplug_usb && after_attach.blocker.is_none());
    set_hotplug_usb(dir.path(), false).unwrap();
    let after_detach = read::<Launch>(dir.path(), LAUNCH).unwrap().unwrap();
    assert!(!after_detach.hotplug_usb && after_detach.blocker.is_none());

    // A media-change blocker recorded while USB is attached stays intact after USB detaches.
    set_hotplug_usb(dir.path(), true).unwrap();
    block(dir.path(), "its floppy image was changed while it ran");
    set_hotplug_usb(dir.path(), false).unwrap();
    let after_floppy = read::<Launch>(dir.path(), LAUNCH).unwrap().unwrap();
    assert!(!after_floppy.hotplug_usb);
    assert_eq!(after_floppy.blocker.as_deref(), Some("its floppy image was changed while it ran"));

    // Boot-time devices keep suspend blocked even after detaching hot-plugged USB.
    let with_boot = Launch { boot_devices: true, blocker: Some(DEVICES_BLOCKER.into()), ..base.clone() };
    write(dir.path(), LAUNCH, &with_boot).unwrap();
    set_hotplug_usb(dir.path(), false).unwrap();
    assert_eq!(read::<Launch>(dir.path(), LAUNCH).unwrap().unwrap().blocker.as_deref(), Some(DEVICES_BLOCKER));

    // Independent blockers (such as encryption) stay untouched.
    let encrypted = Launch { blocker: Some("its disk is encrypted".into()), ..base };
    write(dir.path(), LAUNCH, &encrypted).unwrap();
    set_hotplug_usb(dir.path(), true).unwrap();
    set_hotplug_usb(dir.path(), false).unwrap();
    assert_eq!(read::<Launch>(dir.path(), LAUNCH).unwrap().unwrap().blocker.as_deref(), Some("its disk is encrypted"));

    // Corrupted launch metadata propagates an error so attach_usb does not silently succeed unguarded.
    fs::write(dir.path().join(LAUNCH), "{not json").unwrap();
    assert!(set_hotplug_usb(dir.path(), true).is_err());
}

#[cfg(test)]
fn folder_with_state(launch: &Launch) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk.qcow2");
    fs::write(&disk, b"disk").unwrap();
    fs::write(dir.path().join(STATE), b"memory").unwrap();
    write(dir.path(), META, &Saved { launch: launch.clone(), qemu: "11.2.0".into(), files: None }).unwrap();
    (dir, disk)
}

#[test]
fn a_saved_state_counts_only_when_complete_and_is_gone_after_a_discard() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!saved(dir.path()));
    assert_eq!(Saved::load(dir.path()).err().as_deref(), Some(NOT_SUSPENDED));
    // An interrupted suspend leaves memory without its record, which must never be resumed.
    fs::write(dir.path().join(STATE), b"memory").unwrap();
    assert!(!saved(dir.path()));
    let (dir, disk) = folder_with_state(&launch(&["qemu"]));
    assert!(saved(dir.path()));
    // An interrupted discard removes the record first, so what is left does not count either.
    fs::remove_file(dir.path().join(META)).unwrap();
    assert!(!saved(dir.path()) && dir.path().join(STATE).exists());
    discard(dir.path()).unwrap();
    assert!(!dir.path().join(STATE).exists());
    discard(dir.path()).unwrap();
    assert_eq!(fs::read(disk).unwrap(), b"disk");
}

#[test]
fn a_resume_is_refused_when_the_arguments_or_the_disk_changed_since_the_suspend() {
    let then = launch(&["qemu", "-m", "512M", "-name", "BoxCraft-SESSION"]);
    let (dir, disk) = folder_with_state(&then);
    // A new session has a new token and the same arguments.
    let same = Launch { token: MachineId::new_v4(), ..then.clone() };
    let files = [disk.as_path()];
    // Without stamps only the arguments are compared.
    Saved::load(dir.path()).unwrap().fits(&same, &files).unwrap();
    seal(dir.path(), &files).unwrap();
    let saved = Saved::load(dir.path()).unwrap();
    saved.fits(&same, &files).unwrap();
    let more_memory = Launch { args: vec!["qemu".into(), "-m".into(), "1024M".into()], ..same.clone() };
    assert_eq!(saved.fits(&more_memory, &files).err().as_deref(), Some(CHANGED));
    // A socket port that now also keeps its log is the same port to the guest.
    let port = |chardev: &str| launch(&["qemu", "-chardev", chardev, "-name", "BoxCraft-SESSION"]);
    let before = "socket,id=serial0,path=serial,server=on,wait=off";
    let (old, _) = folder_with_state(&port(before));
    let logged = port(&format!("{before}{}", super::serial::SOCKET_LOG));
    Saved::load(old.path()).unwrap().fits(&Launch { token: MachineId::new_v4(), ..logged }, &[]).unwrap();
    // Host-side `-sandbox` confinement changes neither guest hardware nor migration layout.
    let sandboxed = launch(&[
        "qemu",
        "-m",
        "512M",
        "-name",
        "BoxCraft-SESSION",
        "-sandbox",
        "on,obsolete=deny,resourcecontrol=deny",
    ]);
    saved.fits(&sandboxed, &files).unwrap();
    let (from_sandboxed, _) = folder_with_state(&sandboxed);
    Saved::load(from_sandboxed.path()).unwrap().fits(&same, &[]).unwrap();
    // Another disk state under the saved memory would damage the disk: a restored snapshot, a resize.
    fs::write(&disk, b"another disk").unwrap();
    assert_eq!(saved.fits(&same, &files).err().as_deref(), Some(DISK_CHANGED));
    fs::remove_file(&disk).unwrap();
    assert_eq!(saved.fits(&same, &files).err().as_deref(), Some(DISK_CHANGED));
    // Refusing changed nothing: the state is still there for a retry or a discard.
    assert!(super::suspend::saved(dir.path()));
}

#[test]
fn a_session_without_its_own_launch_record_or_with_a_blocker_is_not_suspended() {
    let dir = tempfile::tempdir().unwrap();
    let id = MachineId::new_v4();
    let run: Instance = serde_json::from_value(json!({"id":id,"token":id,"guided":false,"optical":false})).unwrap();
    let run = Instance { dir: dir.path().into(), ..run };
    // No record at all, then one left by an earlier session of the same machine.
    assert!(run.suspend().unwrap_err().contains("start it again"));
    launch(&["qemu"]).record(dir.path());
    assert!(run.suspend().unwrap_err().contains("start it again"));
    let own = Launch { token: id, ..launch(&["qemu"]) };
    own.record(dir.path());
    block(dir.path(), "its floppy disk was changed while it ran");
    block(dir.path(), "a later reason does not replace the first");
    let error = run.suspend().unwrap_err();
    assert!(error.contains("because its floppy disk was changed while it ran"), "{error}");
    assert!(!saved(dir.path()));
    for refused in [Instance { live: true, ..run.clone() }, Instance { disposable: true, ..run }, {
        let guided: Instance =
            serde_json::from_value(json!({"id":id,"token":id,"guided":true,"optical":false})).unwrap();
        Instance { dir: dir.path().into(), ..guided }
    }] {
        assert!(refused.suspend().is_err());
    }
}

#[cfg(unix)]
#[test]
fn the_state_files_are_never_followed_through_a_link() {
    let (dir, _) = folder_with_state(&launch(&["qemu"]));
    let target = dir.path().join("elsewhere");
    fs::write(&target, b"kept").unwrap();
    fs::remove_file(dir.path().join(STATE)).unwrap();
    std::os::unix::fs::symlink(&target, dir.path().join(STATE)).unwrap();
    assert!(!saved(dir.path()));
    assert!(discard(dir.path()).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"kept");
}

#[test]
fn a_resumed_guest_keeps_the_agent_channel_its_label_had_when_it_was_suspended() {
    for guest in ["Debian", "Windows XP"] {
        let config = Definition { guest: guest.into(), ..Default::default() };
        assert!(launch(&super::AGENT).agent_kept(&config).agent_channel(), "{guest}");
        assert!(!launch(&["-S"]).agent_kept(&config).agent_channel(), "{guest}");
        // A choice made for the machine is a setting like any other.
        let chosen = Definition { guest_agent: Some(false), ..config };
        assert!(!launch(&super::AGENT).agent_kept(&chosen).agent_channel(), "{guest}");
    }
}

#[test]
fn ejecting_an_optical_disc_blocks_suspend_and_empty_tray_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let id = MachineId::new_v4();
    let run: Instance = serde_json::from_value(json!({"id":id,"token":id,"guided":false,"optical":true})).unwrap();
    let run = Instance { dir: dir.path().into(), ..run };
    Launch { token: id, optical: Some(PathBuf::from("/tmp/disc.iso")), ..launch(&["qemu"]) }.record(dir.path());
    block(dir.path(), OPTICAL_EJECTED);
    let err = run.suspend().unwrap_err();
    assert!(err.contains("optical disc was ejected while it ran"), "{err}");

    let empty_tray = json!([{"removable": true}]);
    let inserted = json!([{"removable": true, "inserted": {"file": "/tmp/disc.iso"}}]);
    assert!(optical_ejected_error(true, &empty_tray).is_some_and(|m| m.contains(OPTICAL_EJECTED)));
    assert!(optical_ejected_error(true, &inserted).is_none());
    assert!(optical_ejected_error(false, &empty_tray).is_none());
}

#[cfg(unix)]
#[test]
fn qmp_eject_and_guest_ejected_tray_both_refuse_suspend() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::process::{Command, Stdio};

    let dir = tempfile::tempdir().unwrap();
    let id = MachineId::new_v4();
    let run: Instance = serde_json::from_value(json!({"id":id,"token":id,"guided":false,"optical":true})).unwrap();
    let run = Instance { dir: dir.path().into(), ..run };
    let initial = Launch { token: id, optical: Some(PathBuf::from("/tmp/disc.iso")), ..launch(&["qemu"]) };
    initial.record(dir.path());

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "managed::a_process_that_waits", &run.name()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    fs::write(dir.path().join("qemu.pid"), child.id().to_string()).unwrap();
    let seen = (0..100).any(|_| {
        let up = run.running();
        if !up {
            std::thread::sleep(Duration::from_millis(20));
        }
        up
    });
    assert!(seen);

    let listener = UnixListener::bind(dir.path().join("commands")).unwrap();
    let session_name = run.name();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            writeln!(stream, r#"{{"QMP":{{"version":{{}}}}}}"#).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let reply = match req["execute"].as_str() {
                    Some("query-name") => json!({"return":{"name": session_name}}),
                    Some("query-status") => json!({"return":{"status":"running"}}),
                    Some("query-block") => json!({"return":[{"removable":true}]}),
                    _ => json!({"return":{}}),
                };
                writeln!(stream, "{reply}").unwrap();
            }
        }
    });

    // 1. Ejecting through Instance::control records the suspend blocker.
    run.control(super::Control::Eject).unwrap();
    let blocked = run.suspend().unwrap_err();
    assert!(blocked.contains(OPTICAL_EJECTED), "{blocked}");

    // 2. Without a recorded blocker (e.g. guest-initiated eject), suspend inspects query-block.
    initial.record(dir.path());
    let detected = run.suspend().unwrap_err();
    assert!(detected.contains(OPTICAL_EJECTED), "{detected}");

    let _ = server.join();
    let _ = child.kill();
    let _ = child.wait();
}
