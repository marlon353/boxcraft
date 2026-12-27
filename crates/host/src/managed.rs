//! Reconnectable Linux guests. QEMU owns the write lock, two private QMP sockets
//! and a display socket. A process ID is never sufficient authority to send control.
use crate::{
    AttachedUsb, Control, Device, Host, LiveSession, Notice, Passthrough, Status,
    console::qemu,
    live::{Process, add_devices},
};
use boxcraft_model::tools::{self, Tool};
use boxcraft_model::{
    Architecture, BootOrder, Clipboard, Clock, Definition, DiskController, Firmware, Forward, MachineId, Network, Share,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::{
    fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    net::UnixStream,
    process::ExitStatusExt,
};
use std::{
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[cfg(windows)]
use {std::os::windows::process::ExitStatusExt, uds_windows::UnixStream};

pub struct Setup<'a> {
    /// None boots the installer disc's own loader.
    pub kernel: Option<&'a Path>,
    pub initrd: Option<&'a Path>,
    /// Lets the installer restart the guest. Otherwise the first restart stops it.
    pub restarts: bool,
    pub append: &'a str,
    pub seed: Option<&'a Path>,
    /// A driver disc the installer reads from, attached read-only after the answer disc and never
    /// booted. Only the Arm board takes one, as a USB drive.
    pub drivers: Option<&'a Path>,
    /// The recipe downloads packages. Attach NAT with no port forwards for this install only.
    pub online: bool,
    /// Attach the machine's TPM during setup, for an installer that checks for one.
    pub tpm: bool,
}
pub struct Boot<'a> {
    pub id: MachineId,
    pub config: &'a Definition,
    pub dir: &'a Path,
    pub image: &'a Path,
    /// The passphrase of a LUKS-encrypted system disk. QEMU reads it from its standard input.
    pub key: Option<&'a str>,
    /// Data disks, attached after the system disk in the drive slots it and the optical drives leave free.
    pub data: &'a [PathBuf],
    pub forwards: &'a [Forward],
    pub shares: &'a [Share],
    pub efi: Option<&'a (PathBuf, PathBuf)>,
    pub devices: &'a Passthrough,
    pub optical: Option<&'a Path>,
    /// Boot the disc once before the disk. Otherwise the disc is only inserted.
    pub installer: bool,
    /// The installer disc is one whose UEFI loader waits a few seconds for a key. The start keeps a
    /// serial log so that `Instance::press_key_for_manual_disc` can tell when the firmware starts it.
    pub disc_prompt: bool,
    /// The image in drive A: and whether the guest may write to it. A floppy boots before the disk and the disc.
    pub floppy: Option<(&'a Path, bool)>,
    /// Host-local file for a normal BIOS disk boot, not used for a manual or guided install.
    pub kernel: Option<&'a Path>,
    pub setup: Option<Setup<'a>>,
    /// The library's virtual network when `config.network == Network::Named`.
    pub virtual_network: Option<&'a boxcraft_model::VirtualNetwork>,
}

/// The guided install's serial port log, where the guest writes its completion line.
const INSTALL_LOG: &str = "install.log";
/// The VirtIO serial port guided Windows on Arm setup writes its completion line to, and its log.
pub const INSTALL_PORT: &str = "boxcraft.install";
const INSTALL_PORT_LOG: &str = "install-port.log";

/// The guest's OS as its agent names it. Windows 11 keeps "Windows 10" in the registry name the agent
/// reports as `pretty-name`, and gives its own number as `version-id`, so that number wins.
fn os_name(os: &Value, clean: impl Fn(&Value) -> String) -> String {
    let pretty = clean(&os["pretty-name"]);
    if pretty.is_empty() {
        return format!("{} {}", clean(&os["name"]), clean(&os["version"])).trim().to_owned();
    }
    let windows = clean(&os["id"]) == "mswindows";
    match clean(&os["version-id"]) {
        version if windows && version != "10" && pretty.contains("Windows 10") => {
            pretty.replacen("Windows 10", &format!("Windows {version}"), 1)
        }
        _ => pretty,
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Instance {
    #[serde(skip)]
    dir: PathBuf,
    token: MachineId,
    id: MachineId,
    pub guided: bool,
    pub optical: bool,
    /// This QEMU process has a floppy drive, so its disk can be changed while it runs.
    #[serde(default)]
    pub floppy: bool,
    #[serde(default)]
    pub network: bool,
    /// The sharing this QEMU process was started with, not the saved setting.
    #[serde(default)]
    pub clipboard: Clipboard,
    /// A disposable ISO session with no disk.
    #[serde(default)]
    pub live: bool,
    /// A disposable disk session running against temporary disk, UEFI and TPM overlays.
    #[serde(default)]
    pub disposable: bool,
    #[serde(default)]
    pub emulated: bool,
    /// This QEMU process has a memory balloon device.
    #[serde(default)]
    pub balloon: bool,
    /// This QEMU process was started under Linux Landlock confinement (no access to `/dev/bus/usb`).
    #[serde(default)]
    pub confined: bool,
    /// QEMU USB bus name for host USB attachment (`pointer.0` on Q35/Arm64, `usb.0` when a dedicated xHCI exists).
    #[serde(default)]
    pub usb_bus: String,
}

const USB_STATE: &str = "usb.json";
const USB_STATE_LIMIT: u64 = 64 * 1024;

fn read_usb_state(dir: &Path) -> Result<Vec<AttachedUsb>, String> {
    let path = checked_path(dir, USB_STATE, false).map_err(text)?;
    match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(text(e)),
        Ok(file) => serde_json::from_reader(file.take(USB_STATE_LIMIT)).map_err(text),
    }
}

fn write_usb_state(dir: &Path, devices: &[AttachedUsb]) -> Result<(), String> {
    let path = checked_path(dir, USB_STATE, false).map_err(text)?;
    if devices.is_empty() {
        return match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(text(e)),
            _ => Ok(()),
        };
    }
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(text)?;
    serde_json::to_writer(file.as_file_mut(), devices).map_err(text)?;
    file.as_file().sync_all().map_err(text)?;
    file.persist(path).map_err(text)?;
    Ok(())
}

fn usb_host_device_arg(bus: &str, dev: &AttachedUsb) -> String {
    format!(
        "usb-host,id={},bus={bus},hostbus={},hostaddr={},vendorid=0x{},productid=0x{}",
        dev.id, dev.bus, dev.addr, dev.vendor, dev.product
    )
}

fn resolve_boot_usb(
    plan: &Boot<'_>,
    inventory: &[Device],
    linux_x86_64: bool,
) -> Result<(Vec<AttachedUsb>, Vec<String>), String> {
    if plan.setup.is_some() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut attached = Vec::new();
    let mut warnings = Vec::new();
    let mut claimed = Vec::new();
    if let Some(usb_id) = &plan.devices.usb {
        let single = Passthrough { usb: Some(usb_id.clone()), ..Default::default() };
        single.validate(inventory)?;
        if let Some((_, owner)) = plan.devices.held_usb.iter().find(|(id, _)| id == usb_id) {
            return Err(format!("USB device {usb_id} is already in use by {owner}."));
        }
        let (bus, addr, vendor, product) = crate::parse_usb_device_id(usb_id)?;
        let dev = inventory.iter().find(|d| !d.gpu && d.id == *usb_id);
        claimed.push(usb_id.clone());
        attached.push(AttachedUsb {
            id: format!("usb-{vendor}-{product}-b{bus}-a{addr}"),
            device_id: usb_id.clone(),
            vendor,
            product,
            bus,
            addr,
            port: dev.and_then(|d| d.port.clone()),
            label: dev.map(|d| d.label.clone()).unwrap_or_default(),
        });
    }
    if !plan.config.usb_devices.is_empty() {
        if !linux_x86_64 {
            warnings.push(
                "Saved USB passthrough devices are offered on Linux x86-64 hosts only; started without them.".into(),
            );
        } else if let Some(err) = &plan.devices.held_usb_error {
            warnings.push(format!("Started without saved USB passthrough devices because {err}"));
        } else {
            let (saved_attached, saved_warnings) =
                crate::resolve_saved_usb(&plan.config.usb_devices, inventory, &plan.devices.held_usb, &claimed);
            attached.extend(saved_attached);
            warnings.extend(saved_warnings);
        }
    }
    Ok((attached, warnings))
}

fn text(err: impl std::fmt::Display) -> String {
    err.to_string()
}
fn regular(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    Ok(())
}

// The engine verifies a private, user-owned machine directory. QEMU may
// truncate the pid or serial file and unlink old socket paths on startup.
fn checked_path(dir: &Path, name: &str, socket: bool) -> io::Result<PathBuf> {
    let path = dir.join(name);
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(md) => {
            if !expected(&md, socket, dir)? {
                return Err(io::Error::other(format!("Unexpected session entry {name}. Check the machine directory.")));
            }
        }
    }
    Ok(path)
}

#[cfg(unix)]
fn expected(md: &fs::Metadata, socket: bool, dir: &Path) -> io::Result<bool> {
    let kind_ok = if socket { md.file_type().is_socket() } else { md.is_file() };
    Ok(kind_ok && md.uid() == dir.metadata()?.uid() && md.nlink() == 1)
}

// The folder's access list keeps other accounts out. A Windows socket is a reparse point that is not a link.
#[cfg(windows)]
fn expected(md: &fs::Metadata, socket: bool, _: &Path) -> io::Result<bool> {
    let reparse = std::os::windows::fs::MetadataExt::file_attributes(md) & 0x400 != 0;
    Ok(md.is_file() && reparse == socket)
}

fn lock(dir: &Path, name: &str) -> Result<File, String> {
    lock_with(dir, name, true)
}

fn lock_waiting(dir: &Path, name: &str, attempts: usize) -> Result<File, String> {
    lock_with_attempts(dir, name, true, attempts)
}

fn lock_with(dir: &Path, name: &str, create: bool) -> Result<File, String> {
    // A periodic activity sample should not make a simultaneous power request fail.
    // Only wait for the short command channel, never the interactive console.
    // The desktop asks the guest agent every few seconds, which must not refuse a file copy.
    let attempts = match name {
        "command.lock" => 25,
        "agent.lock" => 150,
        _ => 0,
    };
    lock_with_attempts(dir, name, create, attempts)
}

fn lock_with_attempts(dir: &Path, name: &str, create: bool, attempts: usize) -> Result<File, String> {
    let mut options = File::options();
    options.write(true).create(create).truncate(false);
    #[cfg(unix)]
    if create {
        options.mode(0o600);
    }
    let file = options.open(checked_path(dir, name, false).map_err(text)?).map_err(text)?;
    for attempt in 0..=attempts {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if attempt < attempts => std::thread::sleep(Duration::from_millis(20)),
            Err(fs::TryLockError::Error(e)) => return Err(text(e)),
            Err(fs::TryLockError::WouldBlock) => break,
        }
    }
    Err("Another client is using this console or control channel".into())
}

// Open relative to a directory fd so long library paths don't exceed sockaddr_un.
#[cfg(target_os = "linux")]
fn connect(dir: &Path, name: &str) -> io::Result<UnixStream> {
    use std::os::fd::AsRawFd;
    let base = File::open(dir)?;
    UnixStream::connect(format!("/proc/self/fd/{}/{name}", base.as_raw_fd()))
}

// macOS has no /proc and its sockaddr_un holds 104 bytes, less than a library under
// ~/Library/Application Support needs. A link in a new private folder in the user's
// temporary directory gives connect a short path to the same socket.
#[cfg(target_os = "macos")]
fn connect(dir: &Path, name: &str) -> io::Result<UnixStream> {
    let path = dir.join(name);
    if path.as_os_str().len() < 104 {
        return UnixStream::connect(path);
    }
    let short = tempfile::Builder::new().prefix("bc").tempdir()?;
    std::os::unix::fs::symlink(&path, short.path().join("s"))?;
    UnixStream::connect(short.path().join("s"))
}

// A Windows socket path holds 108 bytes, enough for a library in the user's profile folder.
#[cfg(windows)]
fn connect(dir: &Path, name: &str) -> io::Result<UnixStream> {
    UnixStream::connect(dir.join(name))
}

pub(crate) fn socket(dir: &Path, name: &str) -> io::Result<UnixStream> {
    checked_path(dir, name, true)?;
    let stream = connect(dir, name)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    Ok(stream)
}

// Closing just the cloned writer leaves the monitor occupied by the blocking reader.
struct Writer(UnixStream);
impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

type Monitor = BufReader<UnixStream>;

const SLOW: &str = "QEMU did not answer in time. The machine may be busy: try again.";

// A socket read that ran out of time is WouldBlock on Unix and TimedOut on Windows.
fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

const REFUSED: &str = "The guest's control channel did not answer: QEMU refused the connection, so nothing was sent. Another BoxCraft window or command may be using the channel, or QEMU is still starting or has stopped. Try again in a moment. If it keeps happening, read the machine's log.";
const NO_CHANNEL: &str = "The guest's control channel did not answer: its socket is missing from the machine's folder, so nothing was sent. QEMU has most likely stopped. Wait for the machine to show as off, then start it again.";
const NO_DISPLAY: &str = "The guest's display did not answer, so no picture was taken. Another BoxCraft window or command may be using it, or QEMU is still starting or has stopped. Try again in a moment.";
const CLOSED: &str = "The guest's control channel closed before QEMU answered, so the request may not have taken effect. QEMU may be shutting down. Check the machine's state, then try again.";

/// What a failed connection or request on QEMU's control channel is called for the user: what happened and
/// what to try, instead of the operating system's words for it ("Connection refused (os error 61)").
/// QEMU's own answer to a command it turned down is passed on as it is.
fn channel(err: io::Error) -> String {
    use io::ErrorKind::*;
    match err.kind() {
        ConnectionRefused => REFUSED.into(),
        NotFound => NO_CHANNEL.into(),
        WouldBlock | TimedOut => SLOW.into(),
        ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof => CLOSED.into(),
        _ => err.to_string(),
    }
}

#[test]
fn a_control_channel_that_does_not_answer_is_described_without_the_bare_os_error() {
    use io::ErrorKind::*;
    let told = |kind: io::ErrorKind| channel(io::Error::from(kind));
    for kind in [ConnectionRefused, NotFound, WouldBlock, TimedOut, ConnectionReset, BrokenPipe, UnexpectedEof] {
        let text = told(kind);
        assert!(!text.contains("os error") && text != io::Error::from(kind).to_string(), "{kind:?}: {text}");
        assert!(text.contains("QEMU"), "{kind:?}: {text}");
    }
    // The kinds read differently.
    assert_ne!(told(ConnectionRefused), told(NotFound));
    assert_ne!(told(ConnectionRefused), told(TimedOut));
    // QEMU's answer to a command is not replaced.
    assert_eq!(channel(io::Error::other("Device 'net0' not found")), "Device 'net0' not found");
}

fn read_message(reader: &mut Monitor) -> io::Result<Value> {
    craft_qmp::read_message(reader)
}

fn request(reader: &mut Monitor, name: &str) -> io::Result<Value> {
    execute(reader, craft_qmp::command(name))
}
fn execute(reader: &mut Monitor, body: Value) -> io::Result<Value> {
    craft_qmp::execute(reader, &body)
}
fn execute_limited(reader: &mut Monitor, body: Value, limit: u64) -> io::Result<Value> {
    craft_qmp::execute_limited(reader, &body, limit)
}

// The USB keyboard QEMU gives a guest holds 16 key events and hands the guest one each time it
// polls, every 8 ms, or 10 ms on a full-speed port. An event that finds it full is dropped, and a
// dropped release leaves the key held, so the guest repeats it. One event per 12 ms keeps it from
// filling. QMP's send-key cannot be paced this way: it queues each key behind its hold time in
// QEMU's own key queue, which falls further behind with every key and drops events once it holds
// 1,024, so a long text lost a release about 1,000 characters in.
const KEY_EVENT_GAP: Duration = Duration::from_millis(12);

/// Type `keys` (a QEMU key and whether Shift is held) one character at a time, `gap` apart per key event.
/// Each character's presses and releases go in one command, so a press never reaches QEMU without its
/// release and no pause between them can start the guest's key repeat. A failure part-way is an error
/// that says how many characters were typed.
fn type_keys(stream: &mut Monitor, keys: &[(&str, bool)], gap: Duration) -> Result<usize, String> {
    let key = |code: &str, down: bool| json!({"type":"key","data":{"down":down,"key":{"type":"qcode","data":code}}});
    let mut due = std::time::Instant::now();
    for (typed, (code, shift)) in keys.iter().enumerate() {
        let mut events = Vec::new();
        if *shift {
            events.push(key("shift", true));
        }
        events.extend([key(code, true), key(code, false)]);
        if *shift {
            events.push(key("shift", false));
        }
        std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
        // The gap runs from when each character was due, so a late wake-up is made up on the next one,
        // but from now after a longer stall, so the keyboard never gets more than a few events at once.
        let now = std::time::Instant::now();
        due = if now > due + gap * 4 { now } else { due } + gap * events.len() as u32;
        let sent = execute(stream, json!({"execute":"input-send-event","arguments":{"events":events}}));
        if let Err(e) = sent {
            // An unanswered command may still have pressed the keys. Releasing a key that is up does nothing.
            let up: Vec<_> = events.iter().filter(|e| e["data"]["down"] == false).cloned().collect();
            let _ = execute(stream, json!({"execute":"input-send-event","arguments":{"events":up}}));
            let reason = if is_timeout(&e) { SLOW.to_owned() } else { e.to_string() };
            return Err(format!("Typing stopped after {typed} of {} characters. {reason}", keys.len()));
        }
    }
    // Return once the guest has had time to take the last keys, so the next input does not overtake them.
    std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
    Ok(keys.len())
}

/// QMP `input-send-event` payload releasing all modifier keys and pointer buttons so a remote
/// disconnect or focus loss cannot leave held input stuck in the guest.
fn release_input_events() -> Value {
    craft_qmp::release_all_input_events()
}

#[test]
fn release_input_events_release_every_modifier_and_pointer_button() {
    let command = release_input_events();
    assert_eq!(command["execute"], "input-send-event");
    let events = command["arguments"]["events"].as_array().unwrap();
    assert_eq!(events.len(), 11);
    assert!(events.iter().all(|event| event["data"]["down"] == false));
    assert_eq!(events.iter().filter(|event| event["type"] == "key").count(), 8);
    assert_eq!(events.iter().filter(|event| event["type"] == "btn").count(), 3);
}

#[test]
fn each_typed_character_is_pressed_and_released_in_one_command_and_a_failure_says_how_far_it_got() {
    let pair = || {
        let (host, guest) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        (BufReader::new(host), BufReader::new(guest))
    };
    // The fake refuses the fourth command it is sent.
    let fake = |mut guest: Monitor| {
        std::thread::spawn(move || {
            let mut calls = Vec::new();
            while let Ok(call) = read_message(&mut guest) {
                let answer = if calls.len() == 3 {
                    json!({"error":{"class":"GenericError","desc":"refused"}})
                } else {
                    json!({"return":{}})
                };
                calls.push(call);
                writeln!(guest.get_mut(), "{answer}").unwrap();
            }
            calls
        })
    };
    let keys = crate::keys::typed_qcodes("aA!").unwrap();
    let (mut host, guest) = pair();
    let seen = fake(guest);
    assert_eq!(type_keys(&mut host, &keys, Duration::ZERO), Ok(keys.len()));
    drop(host);
    let calls = seen.join().unwrap();
    assert_eq!(calls.len(), keys.len());
    for call in &calls {
        assert_eq!(call["execute"], "input-send-event");
        // Every key that goes down in a command comes up in the same command, after it went down.
        let mut held = Vec::new();
        for event in call["arguments"]["events"].as_array().unwrap() {
            let code = event["data"]["key"]["data"].as_str().unwrap();
            if event["data"]["down"] == true {
                held.push(code);
            } else {
                assert!(held.contains(&code));
                held.retain(|c| *c != code);
            }
        }
        assert!(held.is_empty() && !call["arguments"]["events"].as_array().unwrap().is_empty());
    }
    // A refusal part-way is an error naming how many characters were typed, and the keys are released.
    let keys = crate::keys::typed_qcodes("abcde").unwrap();
    let (mut host, guest) = pair();
    let seen = fake(guest);
    let err = type_keys(&mut host, &keys, Duration::ZERO).unwrap_err();
    assert!(err.contains("after 3 of 5") && err.contains("refused"), "{err}");
    drop(host);
    let last = seen.join().unwrap().pop().unwrap();
    assert!(last["arguments"]["events"].as_array().unwrap().iter().all(|e| e["data"]["down"] == false));
}

#[cfg(target_os = "linux")]
fn arguments(pid: u32) -> Option<Vec<Vec<u8>>> {
    let args = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(args.split(|b| *b == 0).map(<[u8]>::to_vec).collect())
}

// The session name has no spaces, so the words ps prints are enough to find it.
#[cfg(target_os = "macos")]
fn arguments(pid: u32) -> Option<Vec<Vec<u8>>> {
    let out = Command::new("/bin/ps").args(["-ww", "-o", "args=", "-p", &pid.to_string()]).output().ok()?;
    out.status.success().then(|| out.stdout.split(u8::is_ascii_whitespace).map(<[u8]>::to_vec).collect())
}

/// Whether the firmware's serial output says it has started an optical or USB installer drive.
/// A start from the disk, the network or the firmware's own shell is not one.
fn starts_disc(log: &[u8]) -> bool {
    log.split(|b| *b == b'\n').any(|line| {
        let line = String::from_utf8_lossy(line);
        // The Arm board's disc for Windows is a USB drive, which the firmware names a USB hard drive.
        line.contains("BdsDxe: starting") && ["DVD", "CD", "USB"].iter().any(|drive| line.contains(drive))
    })
}

/// The serial port of this start. A machine without one gets the capped log for a start that has
/// to see the firmware start the disc. A machine with its own port keeps it.
fn serial_port(plan: &Boot<'_>) -> boxcraft_model::Serial {
    use boxcraft_model::Serial;
    match plan.config.serial {
        Serial::Off if plan.disc_prompt && plan.setup.is_none() && cfg!(unix) => Serial::Log,
        port => port,
    }
}

impl Instance {
    /// Unique identifier for this running QEMU session (distinguishes restarts from the same run).
    pub fn session_token(&self) -> MachineId {
        self.token
    }

    pub fn load(dir: &Path, id: MachineId) -> Result<Self, String> {
        let path = dir.join("runtime.json");
        regular(&path).map_err(|_| "No managed session found")?;
        let mut run: Self = serde_json::from_reader(File::open(path).map_err(text)?.take(4096)).map_err(text)?;
        if run.id != id {
            return Err("The session belongs to a different machine".into());
        }
        run.dir = dir.to_path_buf();
        Ok(run)
    }
    pub fn installed(&self) -> bool {
        // The serial port's log, or for Windows on Arm, which has no driver for the board's serial
        // port, the VirtIO serial port guided setup gives it.
        [INSTALL_LOG, INSTALL_PORT_LOG].iter().any(|name| {
            let marker = self.dir.join(name);
            if regular(&marker).is_err() {
                return false;
            }
            let Ok(log) = File::open(marker) else { return false };
            let mut data = Vec::new();
            log.take(65536).read_to_end(&mut data).is_ok()
                && data.split(|b| *b == b'\n').any(|line| after_escapes(line.trim_ascii()) == b"BOXCRAFT_INSTALLED")
        })
    }
    /// A UEFI Windows disc waits about five seconds for a key and then gives up, and the firmware
    /// goes on to the empty disk. The firmware names each boot attempt on the serial port, so wait
    /// for the disc's and press Enter then. Only the first start gets the key: after Setup's
    /// restarts the prompt must run out so the disk boots.
    pub fn press_key_for_disc(&self) -> Result<(), String> {
        self.press_key_after_firmware("install.log")
    }
    /// The same for a manual installer start, which has the serial log `Boot::disc_prompt` asked for.
    pub fn press_key_for_manual_disc(&self) -> Result<(), String> {
        self.press_key_after_firmware(serial::NAME)
    }
    fn press_key_after_firmware(&self, name: &str) -> Result<(), String> {
        let log = self.dir.join(name);
        let started = std::time::Instant::now();
        loop {
            let mut data = Vec::new();
            if regular(&log).is_ok()
                && File::open(&log).is_ok_and(|file| file.take(65536).read_to_end(&mut data).is_ok())
                && starts_disc(&data)
            {
                break;
            }
            if started.elapsed() > Duration::from_secs(90) || !self.running() {
                return Err("The UEFI firmware did not report starting the installer disc, so its \"Press any key to boot from CD or DVD\" prompt was not answered.".into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        // The prompt is up within a second. Later presses reach the Windows loader, which ignores them.
        for _ in 0..3 {
            std::thread::sleep(Duration::from_secs(1));
            self.send_key(&"enter".parse()?)?;
        }
        Ok(())
    }
    fn name(&self) -> String {
        format!("BoxCraft-{}", self.token)
    }
    fn pid(&self) -> Option<u32> {
        let path = self.dir.join("qemu.pid");
        regular(&path).ok()?;
        fs::read_to_string(path).ok()?.trim().parse::<u32>().ok().filter(|pid| *pid > 0)
    }
    fn verified_pid(&self) -> Option<u32> {
        let pid = self.pid()?;
        #[cfg(unix)]
        {
            let name = self.name();
            if !arguments(pid).is_some_and(|args| args.iter().any(|arg| arg == name.as_bytes())) {
                return None;
            }
        }
        Some(pid)
    }
    pub fn running(&self) -> bool {
        // Windows shows no other process's arguments. QEMU answering on this private folder's display
        // socket shows it runs, and every control request then checks the session name over QMP.
        #[cfg(windows)]
        return self.pid().is_some() && socket(&self.dir, "display").is_ok();
        #[cfg(unix)]
        {
            self.verified_pid().is_some()
        }
    }
    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        if self.running() {
            return Ok(None);
        }
        // QEMU removes the pid file on orderly termination. A stale file
        // (e.g. a killed process) cannot confirm a clean guest shutdown.
        let interrupted = self.dir.join("qemu.pid").try_exists()?;
        #[cfg(unix)]
        let code = i32::from(interrupted) << 8;
        #[cfg(windows)]
        let code = u32::from(interrupted);
        Ok(Some(ExitStatus::from_raw(code)))
    }
    /// The user's words for a control channel that could not be opened. The cause goes to the machine's log.
    fn unanswered(&self, err: io::Error) -> String {
        if err.kind() != io::ErrorKind::Other {
            log::record(&self.dir, &[], &format!("QEMU's control channel could not be opened: {err}."));
        }
        channel(err)
    }
    fn monitor(&self, channel: &str) -> io::Result<Monitor> {
        if !self.running() {
            return Err(io::Error::other("Machine is not running"));
        }
        // A just-closed client may still occupy QEMU's single-client chardev.
        // Retry the greeting only, never an operation that could have taken effect.
        let mut attempts = 0;
        let mut reader = loop {
            let mut reader = BufReader::new(socket(&self.dir, channel)?);
            match read_message(&mut reader) {
                Ok(msg) if msg.get("QMP").is_some() => break reader,
                Err(e)
                    if attempts < 5
                        && matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset) =>
                {
                    std::thread::sleep(Duration::from_millis(40));
                    attempts += 1;
                }
                // Seen once on Windows right after another client left: anything but the greeting is read again.
                Ok(_) if attempts < 5 => {
                    std::thread::sleep(Duration::from_millis(40));
                    attempts += 1;
                }
                // A busy QEMU greets late. Each try already waited two seconds, so one more is the limit.
                Err(e) if attempts < 3 && is_timeout(&e) => attempts += 3,
                Err(e) if is_timeout(&e) => return Err(io::Error::new(io::ErrorKind::TimedOut, SLOW)),
                Err(e) => return Err(e),
                Ok(_) => return Err(io::Error::other("No QMP greeting")),
            }
        };
        request(&mut reader, "qmp_capabilities")?;
        if request(&mut reader, "query-name")?["name"] != self.name() {
            return Err(io::Error::other("QEMU session identity mismatch"));
        }
        Ok(reader)
    }
    pub fn send_key(&self, key: &crate::GuestKey) -> Result<(), String> {
        let _guard = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        if request(&mut stream, "query-status").map_err(channel)?["status"] != "running" {
            return Err("Guest input requires a running VM".into());
        }
        execute(&mut stream, craft_qmp::send_key(key.codes(), Some(60))).map_err(channel)?;
        Ok(())
    }
    /// Release all modifier keys and pointer buttons on a running guest so focus loss or disconnect
    /// cannot leave input held down.
    pub fn release_input(&self) -> Result<(), String> {
        let _guard = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        if request(&mut stream, "query-status").map_err(channel)?["status"] != "running" {
            return Err("Guest input requires a running VM".into());
        }
        execute(&mut stream, release_input_events()).map_err(channel)?;
        Ok(())
    }
    /// Type `text` on a US keyboard, one key after another. Returns how many characters went out.
    pub fn type_text(&self, typed: &str) -> Result<usize, String> {
        let keys = crate::keys::typed_qcodes(typed)?;
        let _guard = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        if request(&mut stream, "query-status").map_err(channel)?["status"] != "running" {
            return Err("Guest input requires a running VM".into());
        }
        type_keys(&mut stream, &keys, KEY_EVENT_GAP)
    }
    /// Replay a pointer gesture on a display `width` by `height` pixels: a click, a drag or the wheel.
    /// Needs the absolute pointer device every QEMU machine BoxCraft starts with a tablet has.
    pub fn pointer(&self, steps: &[crate::PointerStep], width: usize, height: usize) -> Result<(), String> {
        use crate::{PointerButton, PointerStep};
        crate::pointer::inside(steps, width, height)?;
        let _guard = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        if request(&mut stream, "query-status").map_err(channel)?["status"] != "running" {
            return Err("Guest input requires a running VM".into());
        }
        // QEMU's absolute axes run from 0 to 0x7fff across the display.
        let axis = |value: u16, size: usize| u64::from(value) * 0x7fff / (size.saturating_sub(1).max(1) as u64);
        let button = |name: &str, down: bool| json!({"type":"btn","data":{"down":down,"button":name}});
        // A button that is down when a step fails is let go, so the guest is not left mid-drag.
        let mut held = None;
        let mut replay = || -> Result<(), String> {
            for (index, step) in steps.iter().enumerate() {
                if index > 0 {
                    std::thread::sleep(crate::pointer::STEP_PAUSE);
                }
                let events = match *step {
                    PointerStep::Move(x, y) => json!([
                        {"type":"abs","data":{"axis":"x","value":axis(x, width)}},
                        {"type":"abs","data":{"axis":"y","value":axis(y, height)}}
                    ]),
                    PointerStep::Button(which, down) => {
                        let name = match which {
                            PointerButton::Left => "left",
                            PointerButton::Middle => "middle",
                            PointerButton::Right => "right",
                        };
                        held = down.then_some(name);
                        json!([button(name, down)])
                    }
                    // The wheel is a button to QEMU: a notch is one press.
                    PointerStep::Wheel(down) => {
                        let name = if down { "wheel-down" } else { "wheel-up" };
                        json!([button(name, true), button(name, false)])
                    }
                };
                execute(&mut stream, json!({"execute":"input-send-event","arguments":{"events":events}}))
                    .map_err(channel)?;
            }
            Ok(())
        };
        let done = replay();
        if let (Err(_), Some(name)) = (&done, held) {
            let _ = execute(
                &mut stream,
                json!({"execute":"input-send-event","arguments":{"events":[button(name, false)]}}),
            );
        }
        done
    }
    pub fn control(&self, action: Control) -> Result<(), String> {
        let _lock = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        let value = match action {
            Control::Link(up) if self.network => qemu::link(up),
            Control::Eject if self.optical && !self.guided => qemu::eject(),
            Control::Link(_) | Control::Eject => {
                return Err("This device is not available in the current session".into());
            }
            _ => {
                let name = match action {
                    Control::Pause => "stop",
                    Control::Resume => "cont",
                    Control::Shutdown => "system_powerdown",
                    Control::Reset => "system_reset",
                    Control::PowerOff => "quit",
                    _ => return Err("Use the console to send guest input".into()),
                };
                json!({"execute":name})
            }
        };
        execute(&mut stream, value).map_err(channel)?;
        if matches!(action, Control::Eject) {
            suspend::block(&self.dir, suspend::OPTICAL_EJECTED);
        }
        if matches!(action, Control::Shutdown | Control::Reset | Control::PowerOff) {
            log::record(&self.dir, &[], &format!("{action:?} requested."));
        }
        Ok(())
    }
    /// Replace the packet delay of this session's adapter without a restart. 0 removes it.
    pub fn network_delay(&self, ms: u16) -> Result<(), String> {
        if !self.network || self.guided {
            return Err("This device is not available in the current session".into());
        }
        let _lock = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        // Removing the filter releases what it holds. A session without one is not an error.
        match execute(&mut stream, json!({"execute":"object-del","arguments":{"id":"delay0"}})) {
            Err(e) if !e.to_string().contains("not found") => return Err(text(e)),
            _ => {}
        }
        if ms > 0 {
            execute(&mut stream, json!({"execute":"object-add","arguments":delay(ms)})).map_err(channel)?;
        }
        Ok(())
    }
    /// Change the disk in drive A: of the running guest, or eject it with `None`. The saved setting is left alone.
    pub fn change_floppy(&self, floppy: Option<(&Path, bool)>) -> Result<(), String> {
        if !self.floppy {
            return Err(
                "This session was started without a floppy drive. Save a floppy image, then start the machine again."
                    .into(),
            );
        }
        let value = match floppy {
            Some((path, writable)) => qemu::insert_floppy(&floppy_image(path)?, writable),
            None => qemu::eject_floppy(),
        };
        let _lock = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        execute(&mut stream, value).map_err(channel)?;
        Ok(())
    }
    /// Unique token identifying this live QEMU session instance.
    pub fn token(&self) -> MachineId {
        self.token
    }
    fn effective_usb_bus(&self) -> &str {
        if self.usb_bus.is_empty() { "pointer.0" } else { &self.usb_bus }
    }
    /// List host USB devices currently attached to this running guest, verified against QEMU's QOM tree.
    pub fn attached_usb(&self) -> Result<Vec<AttachedUsb>, String> {
        if !self.running() {
            return Ok(Vec::new());
        }
        let _startup = lock_waiting(&self.dir, "startup.lock", 25)?;
        let _lock = lock(&self.dir, "command.lock")?;
        let tracked = read_usb_state(&self.dir)?;
        if tracked.is_empty() {
            return Ok(Vec::new());
        }
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        let live_ids = query_peripheral_ids(&mut stream)?;
        let active: Vec<AttachedUsb> = tracked.into_iter().filter(|d| live_ids.contains(&d.id)).collect();
        let _ = write_usb_state(&self.dir, &active);
        Ok(active)
    }
    /// Attach a host USB device to this running QEMU disk guest via QMP `device_add`.
    pub fn attach_usb(&self, device: &Device, qdev_id: Option<&str>) -> Result<AttachedUsb, String> {
        if self.guided {
            return Err("Cannot attach USB devices while guided setup is running.".into());
        }
        if self.live {
            return Err("Hot-plugging USB devices is offered for persistent disk guests only.".into());
        }
        if device.gpu {
            return Err("Select a USB device, not a PCI GPU.".into());
        }
        if let Some(reason) = &device.blocked {
            return Err(reason.clone());
        }
        if self.confined {
            return Err(
                "This guest started with filesystem confinement because it had no saved USB devices. Save a USB device in Settings → Devices (or start with --usb) and restart the guest to pass through host USB devices."
                    .into(),
            );
        }
        let (bus, addr, vendor, product) = crate::parse_usb_device_id(&device.id)?;
        let vid = u16::from_str_radix(&vendor, 16).map_err(|_| "Invalid USB vendor ID".to_owned())?;
        let pid = u16::from_str_radix(&product, 16).map_err(|_| "Invalid USB product ID".to_owned())?;
        let fallback_id = format!("usb-{vendor}-{product}-b{bus}-a{addr}");
        let _startup = lock_waiting(&self.dir, "startup.lock", 25)?;
        let _lock = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        let live_ids = query_peripheral_ids(&mut stream)?;
        let mut tracked: Vec<AttachedUsb> =
            read_usb_state(&self.dir)?.into_iter().filter(|d| live_ids.contains(&d.id)).collect();
        if tracked.iter().any(|d| d.device_id == device.id) {
            return Err(format!("USB device {} is already attached to this guest.", device.id));
        }
        // Reuse a matching saved qdev ID only when it is free so a second matching physical device still attaches.
        let id = match qdev_id {
            Some(candidate) if !live_ids.contains(candidate) && !tracked.iter().any(|d| d.id == candidate) => {
                candidate.to_owned()
            }
            _ => fallback_id,
        };
        if live_ids.contains(&id) || tracked.iter().any(|d| d.id == id) {
            return Err(format!("USB device {} is already attached to this guest.", device.id));
        }
        execute(
            &mut stream,
            json!({
                "execute": "device_add",
                "arguments": {
                    "driver": "usb-host",
                    "id": id,
                    "bus": self.effective_usb_bus(),
                    "hostbus": bus,
                    "hostaddr": addr,
                    "vendorid": vid,
                    "productid": pid
                }
            }),
        )
        .map_err(channel)?;
        let attached = AttachedUsb {
            id,
            device_id: device.id.clone(),
            vendor,
            product,
            bus,
            addr,
            port: device.port.clone(),
            label: device.label.clone(),
        };
        tracked.push(attached.clone());
        if let Err(err) = write_usb_state(&self.dir, &tracked) {
            // Roll back the QEMU attachment if tracking persistence failed, and report honestly if rollback also fails.
            return match execute(&mut stream, json!({"execute": "device_del", "arguments": {"id": attached.id}})) {
                Ok(_) => Err(format!("Could not record attached USB device ({err}); detached it from the guest.")),
                Err(del_err) => {
                    let _ = suspend::set_hotplug_usb(&self.dir, true);
                    Err(format!(
                        "Could not record attached USB device ({err}), and rollback detach also failed ({}); the device may remain attached until the guest powers off.",
                        channel(del_err)
                    ))
                }
            };
        }
        if let Err(err) = suspend::set_hotplug_usb(&self.dir, true) {
            return match execute(&mut stream, json!({"execute": "device_del", "arguments": {"id": attached.id}})) {
                Ok(_) => {
                    tracked.pop();
                    let _ = write_usb_state(&self.dir, &tracked);
                    Err(format!("Could not update suspend guard ({err}); detached USB device from the guest."))
                }
                Err(del_err) => Err(format!(
                    "Could not update suspend guard ({err}), and rollback detach also failed ({}); the device may remain attached until the guest powers off.",
                    channel(del_err)
                )),
            };
        }
        let name = if attached.label.is_empty() { attached.device_id.as_str() } else { attached.label.as_str() };
        log::record(&self.dir, &[], &format!("USB device attached: {name} ({}).", attached.device_id));
        Ok(attached)
    }
    /// Detach a host USB device from this running QEMU disk guest via QMP `device_del`.
    pub fn detach_usb(&self, device_ref: &str) -> Result<AttachedUsb, String> {
        let needle = device_ref.trim();
        let _startup = lock_waiting(&self.dir, "startup.lock", 25)?;
        let _lock = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        let live_ids = query_peripheral_ids(&mut stream)?;
        let mut tracked: Vec<AttachedUsb> =
            read_usb_state(&self.dir)?.into_iter().filter(|d| live_ids.contains(&d.id)).collect();
        let pos = tracked
            .iter()
            .position(|d| {
                d.id == needle
                    || d.device_id == needle
                    || format!("{}:{}", d.vendor, d.product).eq_ignore_ascii_case(needle)
                    || d.port.as_deref().is_some_and(|p| {
                        format!("{}:{}@{}-{p}", d.vendor, d.product, d.bus).eq_ignore_ascii_case(needle)
                    })
            })
            .ok_or_else(|| format!("USB device {needle} is not attached to this guest."))?;
        let removed = tracked.remove(pos);
        execute(&mut stream, json!({"execute": "device_del", "arguments": {"id": removed.id}})).map_err(channel)?;
        write_usb_state(&self.dir, &tracked)?;
        if tracked.is_empty() {
            let _ = suspend::set_hotplug_usb(&self.dir, false);
        }
        let name = if removed.label.is_empty() { removed.device_id.as_str() } else { removed.label.as_str() };
        log::record(&self.dir, &[], &format!("USB device detached: {name} ({}).", removed.device_id));
        Ok(removed)
    }
    pub fn activity(&self) -> Result<crate::Activity, String> {
        self.activity_inner(true, true)
    }
    /// Read live activity counters only while this session is running and serving its command
    /// socket with an existing command lock, without creating files or writing log lines.
    pub fn peek_activity(&self) -> Result<crate::Activity, String> {
        if !self.running() || !self.dir.join("commands").exists() {
            return Err("Machine is not running".into());
        }
        self.activity_inner(false, false)
    }
    fn activity_inner(&self, create_lock: bool, log_errors: bool) -> Result<crate::Activity, String> {
        let _lock = lock_with(&self.dir, "command.lock", create_lock)?;
        let mut stream =
            self.monitor("commands").map_err(|e| if log_errors { self.unanswered(e) } else { channel(e) })?;
        let mut query = |name| request(&mut stream, name).map_err(channel);
        let status = query("query-status")?;
        let cpus = query("query-cpus-fast")?;
        let memory = query("query-memory-size-summary")?;
        let blocks = query("query-block")?;
        let counters = query("query-blockstats")?;
        let remote = query("query-vnc-servers").ok().and_then(|servers| remote::listening(&servers));
        let balloon = if self.balloon {
            let stats = json!({"execute":"qom-get","arguments":{"path":BALLOON_PATH,"property":"guest-stats"}});
            Some((query("query-balloon")?, execute(&mut stream, stats).map_err(channel)?))
        } else {
            None
        };
        let mut activity =
            sample((self.network, self.token), &status, &cpus, &memory, &blocks, &counters, balloon.as_ref())?;
        activity.remote_display = remote.map(|address| address.to_string());
        let pid = self.verified_pid();
        activity.host_rss_bytes = pid.and_then(host_rss_bytes);
        #[cfg(target_os = "linux")]
        if activity.state == "running" {
            activity.vcpu_time_ns = pid.and_then(|pid| linux_vcpu_time(Path::new("/proc"), pid, &cpus));
            activity.vcpu_session = activity.vcpu_time_ns.map(|_| self.token);
        }
        Ok(activity)
    }
    /// Ask the guest's balloon driver to leave the guest `mib` MiB. Returns what the guest holds right
    /// after the request; a guest gives memory back over seconds, and one without the driver never does.
    pub fn set_memory(&self, mib: u32) -> Result<u64, String> {
        if !self.balloon {
            return Err("This session has no memory balloon. Turn on the memory balloon in Settings → System (edit --balloon true), then start the machine from disk again.".into());
        }
        let _lock = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        let size = request(&mut stream, "query-memory-size-summary").map_err(channel)?["base-memory"]
            .as_u64()
            .ok_or("QEMU did not report the guest's memory size")?
            >> 20;
        let floor = boxcraft_model::balloon_floor_mib(u32::try_from(size).unwrap_or(u32::MAX));
        if !(u64::from(floor)..=size).contains(&u64::from(mib)) {
            return Err(format!("Choose a memory target of {floor}–{size} MiB for this guest."));
        }
        execute(&mut stream, json!({"execute":"balloon","arguments":{"value":u64::from(mib) << 20}}))
            .map_err(channel)?;
        let actual = request(&mut stream, "query-balloon").map_err(channel)?["actual"].as_u64();
        Ok(actual.ok_or("QEMU did not report the balloon size")? >> 20)
    }
    /// Hold one live snapshot edit across the disk job and its separate metadata updates.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub fn lock_live_snapshots(&self) -> Result<File, String> {
        lock(&self.dir, "snapshot.lock")
    }

    /// Snapshots on the running guest's system disk, and whether each also holds memory.
    pub fn snapshots(&self) -> Result<Vec<(String, bool)>, String> {
        let _lock = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        snapshot_list(&request(&mut stream, "query-named-block-nodes").map_err(channel)?)
    }
    /// Run `snapshot-save`, `snapshot-load` or `snapshot-delete` on the system disk and wait for the job.
    /// Save and load include memory and device state. Only the system disk is covered, so the
    /// caller must refuse guests with other writable state such as EFI variables.
    pub fn snapshot_job(&self, command: &str, tag: &str) -> Result<(), String> {
        let _lock = lock(&self.dir, "command.lock")?;
        let mut stream = self.monitor("commands").map_err(|e| self.unanswered(e))?;
        // QEMU answers nothing while it writes memory, which can outlast the usual timeout.
        stream.get_ref().set_read_timeout(None).map_err(text)?;
        // A fresh ID each time: a job left by an interrupted client must not block the next one.
        let job = format!("snapshot-{}", MachineId::new_v4());
        let mut arguments = json!({"job-id":job,"tag":tag,"devices":["system"]});
        if command != "snapshot-delete" {
            arguments["vmstate"] = json!("system");
        }
        execute(&mut stream, json!({"execute":command,"arguments":arguments})).map_err(channel)?;
        loop {
            let jobs = request(&mut stream, "query-jobs").map_err(channel)?;
            let state = jobs
                .as_array()
                .and_then(|jobs| jobs.iter().find(|j| j["id"] == job.as_str()))
                .ok_or("QEMU lost the snapshot job")?;
            if state["status"] == "concluded" {
                let _ = execute(&mut stream, json!({"execute":"job-dismiss","arguments":{"id":job}}));
                return state["error"].as_str().map_or(Ok(()), |error| Err(error.to_owned()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn stopped_state(&self) -> Result<Option<String>, String> {
        Ok(self.try_wait().map_err(text)?.map(|exit| if exit.success() { "off" } else { "interrupted" }.into()))
    }

    pub fn state(&self) -> Result<String, String> {
        if let Some(state) = self.stopped_state()? {
            return Ok(state);
        }
        let result = {
            let _lock = lock(&self.dir, "command.lock")?;
            self.monitor("commands").and_then(|mut stream| request(&mut stream, "query-status"))
        };
        self.status_result(result)
    }

    fn status_result(&self, result: io::Result<Value>) -> Result<String, String> {
        let error = match result {
            Ok(state) => return Ok(state["status"].as_str().unwrap_or("unknown").into()),
            Err(error) => error,
        };
        // QEMU closes QMP before removing its pid file. Recheck process
        // identity without holding the command lease or replaying commands.
        use io::ErrorKind::*;
        if matches!(
            error.kind(),
            ConnectionReset | ConnectionAborted | ConnectionRefused | BrokenPipe | UnexpectedEof | NotFound
        ) {
            for _ in 0..12 {
                if let Some(state) = self.stopped_state()? {
                    return Ok(state);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        self.stopped_state()?.ok_or_else(|| channel(error))
    }
    pub fn quit(&self) -> io::Result<()> {
        self.control(Control::PowerOff).map_err(io::Error::other)
    }
    pub fn capture(&self) -> Result<crate::Frame, String> {
        if !self.running() {
            return Err("Machine is not running".into());
        }
        // The same plain words when the display socket is the one that does not answer.
        let display = socket(&self.dir, "display").map_err(|e| match e.kind() {
            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound => NO_DISPLAY.into(),
            _ => text(e),
        })?;
        qemu::capture(display).map_err(text)
    }
    /// Copies one host file to a new guest path through the QEMU guest agent.
    pub fn send_file(&self, source: &Path, guest: &str) -> Result<u64, String> {
        self.send_file_with_progress(source, guest, &mut |_, _| true)
    }
    /// Copies one host file to a new guest path with chunk progress and cancellation support.
    pub fn send_file_with_progress(
        &self,
        source: &Path,
        guest: &str,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<u64, String> {
        guest_path(guest)?;
        if !source.metadata().map_err(text)?.is_file() {
            return Err("Choose a regular file to send".into());
        }
        let mut data = Vec::new();
        File::open(source).map_err(text)?.take(SEND_FILE_LIMIT + 1).read_to_end(&mut data).map_err(text)?;
        if data.len() as u64 > SEND_FILE_LIMIT {
            return Err(format!("Files over {} MiB cannot be sent", SEND_FILE_LIMIT >> 20));
        }
        let (_lock, mut stream) = self.agent_channel()?;
        transfer_with_progress(&mut stream, &data, guest, progress)
    }
    /// Copies one host directory (up to 64 MiB, 256 files, depth 16, rejecting all symlinks)
    /// into a new POSIX guest directory through the QEMU guest agent.
    pub fn send_dir(&self, source: &Path, guest_dir: &str) -> Result<crate::DirectoryTransfer, String> {
        self.send_dir_with_progress(source, guest_dir, &mut |_, _| true)
    }
    /// Copies one host directory into a guest directory with cumulative byte progress and cancellation.
    pub fn send_dir_with_progress(
        &self,
        source: &Path,
        guest_dir: &str,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<crate::DirectoryTransfer, String> {
        let base = guest_dir_path(guest_dir)?;
        let tree = collect_directory_tree(source)?;
        let (_lock, mut stream) = self.agent_channel()?;
        transfer_directory_with_progress(&mut stream, &tree, &base, progress)
    }
    fn agent_channel(&self) -> Result<(File, Monitor), String> {
        let lock = lock(&self.dir, "agent.lock")?;
        if !self.running() {
            return Err("Machine is not running".into());
        }
        let stream = match socket(&self.dir, "agent") {
            Ok(stream) => stream,
            // QEMU takes one agent client at a time. Until something in the guest opens the port it can miss
            // that the last client left, and it then refuses the next: a silent agent, not a missing channel.
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused && self.has_agent_port() => {
                return Err(NO_AGENT.into());
            }
            Err(_) => return Err(NO_AGENT_CHANNEL.into()),
        };
        Ok((lock, BufReader::new(stream)))
    }
    /// Whether this QEMU was started with the guest agent's port. A socket left by an earlier start says nothing.
    fn has_agent_port(&self) -> bool {
        let Ok(_guard) = lock(&self.dir, "command.lock") else { return false };
        let Ok(mut stream) = self.monitor("commands") else { return false };
        request(&mut stream, "query-chardev").is_ok_and(|devices| agent_port(&devices))
    }
    /// Asks the guest agent for the guest's OS, hostname, addresses, version, and capabilities.
    /// An answer also proves the agent runs.
    pub fn guest_info(&self) -> Result<crate::GuestInfo, String> {
        let (_lock, mut stream) = self.agent_channel()?;
        info(&mut stream)
    }
    /// Probes only the path-free, hostname-free guest agent version and capabilities of an actively
    /// running QEMU guest, using a short bounded timeout so a silent guest never stalls diagnostics.
    pub fn peek_guest_agent(&self) -> Option<crate::GuestAgentStatus> {
        if !self.running() || !self.dir.join("agent").exists() {
            return None;
        }
        let _lock = lock_with(&self.dir, "agent.lock", true).ok()?;
        let stream = socket(&self.dir, "agent").ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let mut reader = BufReader::new(stream);
        let status = agent_status(&mut reader).ok()?;
        (status.version.is_some() || status.capabilities.is_some()).then_some(status)
    }
    /// Copies one guest file of up to 64 MiB to a new host path through the QEMU guest agent.
    pub fn fetch_file(&self, guest: &str, dest: &Path) -> Result<u64, String> {
        self.fetch_file_with_progress(guest, dest, &mut |_, _| true)
    }
    /// Copies one guest file of up to 64 MiB to a new host path with chunk progress, cancellation,
    /// and durable host sync.
    pub fn fetch_file_with_progress(
        &self,
        guest: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<u64, String> {
        guest_path(guest)?;
        if dest.symlink_metadata().is_ok() {
            return Err("That host path already exists. Choose a new name.".into());
        }
        let data = {
            let (_lock, mut stream) = self.agent_channel()?;
            fetch_with_progress(&mut stream, guest, progress)?
        };
        let mut file = File::options().write(true).create_new(true).open(dest).map_err(text)?;
        file.write_all(&data).and_then(|()| file.sync_all()).map_err(|e| {
            let _ = fs::remove_file(dest);
            text(e)
        })?;
        Ok(data.len() as u64)
    }
    /// Copies one guest directory (up to 64 MiB, 256 files, depth 16, rejecting symbolic links)
    /// from a running disk guest to a new host directory through qemu-guest-agent.
    pub fn fetch_dir(&self, guest_dir: &str, dest: &Path) -> Result<crate::DirectoryTransfer, String> {
        self.fetch_dir_with_progress(guest_dir, dest, &mut |_, _| true)
    }
    /// Copies one guest directory to a new host directory with cumulative byte progress,
    /// cancellation, durable host file sync, and full cleanup on failure or cancellation.
    pub fn fetch_dir_with_progress(
        &self,
        guest_dir: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<crate::DirectoryTransfer, String> {
        let base = guest_dir_path(guest_dir)?;
        if dest.symlink_metadata().is_ok() {
            return Err("That host path already exists. Choose a new name.".into());
        }
        let (_lock, mut stream) = self.agent_channel()?;
        fetch_directory_with_progress(&mut stream, &base, dest, progress)
    }
    /// Runs one command as the guest agent's user, usually root, and waits up to a minute for it.
    pub fn guest_exec(&self, command: &[String]) -> Result<crate::GuestExec, String> {
        let (_lock, mut stream) = self.agent_channel()?;
        exec(&mut stream, command, Duration::from_secs(60))
    }
    /// Sets the guest's clock from this computer's through the guest agent. A paused guest's clock stands still,
    /// so call this after a resume. A guest without the agent is left alone and the reason is returned.
    pub fn sync_time(&self) -> Result<(), String> {
        let silent = |error: String| if error == NO_AGENT { TIME_SYNC_NEEDS_AGENT.into() } else { error };
        let (_lock, mut stream) = self.agent_channel().map_err(silent)?;
        set_time(&mut stream)
    }
    pub fn attach(self) -> Result<LiveSession, String> {
        let guard = lock(&self.dir, "console.lock")?;
        let mut stream = self.monitor("monitor").map_err(|e| self.unanswered(e))?;
        let status = request(&mut stream, "query-status").map_err(channel)?;
        let notice = match status["status"].as_str() {
            Some("running") => Notice::Running { at: std::time::Instant::now() },
            Some("paused") => Notice::Paused,
            Some("io-error") => Notice::Error("Guest stopped after an I/O error. Check disk space.".into()),
            _ => Notice::message(format!("Guest state {}", status["status"])),
        };
        stream.get_ref().set_read_timeout(None).map_err(text)?;
        let writer = stream.get_ref().try_clone().map_err(text)?;
        let display = socket(&self.dir, "display").map_err(text)?;
        // Only a guest started with two monitors listens here. A socket left by an earlier start refuses.
        let second = socket(&self.dir, SECOND_DISPLAY).ok();
        let console =
            qemu::attach(Writer(writer), stream, move || Ok(display), second, guard, Some(notice), self.clipboard);
        Ok(LiveSession {
            process: Process::Managed(self),
            console: Some(console),
            disk: None,
            emulated: false,
            hypervisor: false,
            notice: None,
            warnings: Vec::new(),
            #[cfg(target_os = "windows")]
            _disk_lock: None,
            #[cfg(target_os = "windows")]
            hyperv_disk: None,
        })
    }
}

fn query_peripheral_ids(stream: &mut Monitor) -> Result<std::collections::HashSet<String>, String> {
    let list = execute(stream, json!({"execute": "qom-list", "arguments": {"path": "/machine/peripheral"}}))
        .map_err(channel)?;
    Ok(list.as_array().into_iter().flatten().filter_map(|entry| entry["name"].as_str().map(str::to_owned)).collect())
}

/// Largest host file `Instance::send_file` accepts. The whole file is held in memory.
pub const SEND_FILE_LIMIT: u64 = 64 * 1024 * 1024;
const NO_AGENT: &str = crate::NO_GUEST_AGENT;
const NO_AGENT_CHANNEL: &str = "This session has no guest agent channel. Turn on the guest agent channel in Settings → Devices (edit --guest-agent true), then start the machine from disk again.";

/// Whether QEMU's answer to `query-chardev` lists the guest agent's port.
fn agent_port(chardevs: &Value) -> bool {
    chardevs.as_array().is_some_and(|all| all.iter().any(|device| device["label"] == "agent"))
}

#[test]
fn only_a_qemu_started_with_the_agent_port_counts_as_having_the_channel() {
    // What QEMU 11.2 answered for a guest whose agent port refused: the port is there and nothing has opened it.
    let with = json!([
        {"frontend-open":true,"filename":"unix:commands,server=on","label":"compat_monitor1"},
        {"frontend-open":false,"filename":"unix:agent,server=on","label":"agent"}
    ]);
    assert!(agent_port(&with));
    let without = json!([{"frontend-open":true,"filename":"unix:commands,server=on","label":"compat_monitor1"}]);
    assert!(!agent_port(&without) && !agent_port(&json!(null)));
}
const UNREADABLE: &str = "The guest agent sent an unreadable answer";

const DIR_MAX_DEPTH: usize = 16;
const DIR_MAX_FILES: usize = 256;
const DIR_MAX_DIRS: usize = 256;
const TRANSFER_CANCELLED: &str = "File transfer cancelled.";

fn guest_path(guest: &str) -> Result<(), String> {
    if guest.is_empty() || guest.len() > 4096 || guest.chars().any(char::is_control) {
        return Err("Enter the guest path for the file".into());
    }
    if guest.split(['/', '\\']).any(|part| part == "..") {
        return Err("Guest path must not contain '..' parent-directory traversal.".into());
    }
    Ok(())
}

fn guest_dir_path(guest_dir: &str) -> Result<String, String> {
    guest_path(guest_dir)?;
    if !guest_dir.starts_with('/') {
        return Err("Directory transfer expects an absolute POSIX guest path starting with '/'.".into());
    }
    if guest_dir.contains('\\') {
        return Err("Directory transfer expects a POSIX guest path without backslashes.".into());
    }
    let trimmed = guest_dir.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Choose a subdirectory inside the guest rather than '/'.".into());
    }
    if trimmed[1..].split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return Err("Guest directory path must not contain empty, '.', or '..' components.".into());
    }
    Ok(trimmed.to_owned())
}

#[derive(Debug)]
struct DirectoryTree {
    dirs: Vec<String>,
    files: Vec<(String, PathBuf, u64)>,
    total_bytes: u64,
}

fn collect_directory_tree(root: &Path) -> Result<DirectoryTree, String> {
    let root_meta = root.symlink_metadata().map_err(text)?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("Choose a regular directory (not a symbolic link) to send.".into());
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), String::new(), 0)];
    while let Some((current, prefix, depth)) = stack.pop() {
        let mut entries: Vec<_> =
            fs::read_dir(&current).map_err(text)?.collect::<io::Result<Vec<_>>>().map_err(text)?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let ft = entry.file_type().map_err(text)?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "Directory contains a non-UTF-8 file name, which cannot be sent.".to_owned())?;
            if name.is_empty()
                || matches!(name.as_str(), "." | "..")
                || name.contains(['/', '\\'])
                || name.chars().any(char::is_control)
            {
                return Err(format!("Refusing unsafe file name {name:?} inside the directory."));
            }
            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if ft.is_symlink() {
                return Err(format!("Refusing to transfer symbolic link {rel:?} inside the directory."));
            }
            if ft.is_dir() {
                let next_depth = depth + 1;
                if next_depth > DIR_MAX_DEPTH {
                    return Err(format!("Directory exceeds the maximum nesting depth of {DIR_MAX_DEPTH}."));
                }
                if dirs.len() >= DIR_MAX_DIRS {
                    return Err(format!("Directory exceeds the maximum of {DIR_MAX_DIRS} subdirectories."));
                }
                dirs.push(rel.clone());
                stack.push((entry.path(), rel, next_depth));
            } else if ft.is_file() {
                if files.len() >= DIR_MAX_FILES {
                    return Err(format!("Directory exceeds the maximum of {DIR_MAX_FILES} files."));
                }
                let size = entry.metadata().map_err(text)?.len();
                total_bytes = total_bytes.checked_add(size).filter(|&sum| sum <= SEND_FILE_LIMIT).ok_or_else(|| {
                    format!("Directory contents exceed the {} MiB transfer limit.", SEND_FILE_LIMIT >> 20)
                })?;
                files.push((rel, entry.path(), size));
            } else {
                return Err(format!("Refusing to transfer special file {rel:?} inside the directory."));
            }
        }
    }
    dirs.sort();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(DirectoryTree { dirs, files, total_bytes })
}

fn unbase64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut n, mut bits) = (0u32, 0);
    for b in text.bytes().filter(|b| *b != b'=') {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        n = n << 6 | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
        }
    }
    Some(out)
}

fn base64(data: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            out.push(if i <= chunk.len() { SET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

// The guest writes the answers, so only bounded text from them reaches the user.
fn agent(stream: &mut Monitor, name: &str, arguments: Value) -> Result<Value, String> {
    agent_limited(stream, name, arguments, 1024 * 1024)
}
fn agent_limited(stream: &mut Monitor, name: &str, arguments: Value, limit: u64) -> Result<Value, String> {
    execute_limited(stream, json!({"execute":name,"arguments":arguments}), limit).map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof => NO_AGENT.into(),
        _ => format!("Guest agent: {}", e.to_string().chars().take(200).collect::<String>()),
    })
}

/// What a guest without the agent gets in place of a time correction.
pub const TIME_SYNC_NEEDS_AGENT: &str =
    "The guest clock was not set. Time sync needs qemu-guest-agent running in the guest.";

fn set_time(stream: &mut Monitor) -> Result<(), String> {
    sync(stream).map_err(|_| TIME_SYNC_NEEDS_AGENT)?;
    // Read the host clock after the guest answered, so a slow answer does not date the value.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(text)?.as_nanos() as u64;
    match agent(stream, "guest-set-time", json!({"time":now})) {
        Ok(_) => Ok(()),
        Err(error) if error == NO_AGENT => Err(TIME_SYNC_NEEDS_AGENT.into()),
        Err(error) => Err(format!("The guest clock was not set. {error}")),
    }
}

/// An answer to this proves a guest agent is running.
fn sync(stream: &mut Monitor) -> Result<(), String> {
    // Answers to an earlier client's requests may still be queued, so match the id.
    let sync = MachineId::new_v4().as_u128() as u32;
    writeln!(stream.get_mut(), "{}", json!({"execute":"guest-sync","arguments":{"id":sync}})).map_err(|_| NO_AGENT)?;
    let mut answered = false;
    for _ in 0..64 {
        if read_message(stream).map_err(|_| NO_AGENT)?["return"] == sync {
            answered = true;
            break;
        }
    }
    if answered { Ok(()) } else { Err(NO_AGENT.into()) }
}

fn parse_guest_agent_info(value: &Value) -> crate::GuestAgentStatus {
    let version = value["version"]
        .as_str()
        .map(|s| s.chars().filter(|c| !c.is_control()).take(64).collect::<String>())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let capabilities = value["supported_commands"].as_array().map(|commands| {
        let mut enabled = std::collections::HashSet::new();
        for entry in commands.iter().take(512) {
            if entry["enabled"].as_bool() == Some(true)
                && let Some(name) = entry["name"].as_str()
            {
                enabled.insert(name);
            }
        }
        crate::GuestAgentCapabilities {
            file_transfer: ["guest-file-open", "guest-file-read", "guest-file-write", "guest-file-close"]
                .into_iter()
                .all(|cmd| enabled.contains(cmd)),
            exec: enabled.contains("guest-exec") && enabled.contains("guest-exec-status"),
            time_sync: enabled.contains("guest-set-time"),
            shutdown: enabled.contains("guest-shutdown"),
        }
    });
    crate::GuestAgentStatus { version, capabilities }
}

fn agent_status(stream: &mut Monitor) -> Result<crate::GuestAgentStatus, String> {
    sync(stream)?;
    let answer = match agent(stream, "guest-info", json!({})) {
        Err(silent) if silent == NO_AGENT => return Err(silent),
        answer => answer.unwrap_or_default(),
    };
    Ok(parse_guest_agent_info(&answer))
}

fn info(stream: &mut Monitor) -> Result<crate::GuestInfo, String> {
    sync(stream)?;
    // An agent may lack or block any one of these, which leaves that field empty.
    let ask = |stream: &mut Monitor, name: &str| match agent(stream, name, json!({})) {
        Err(silent) if silent == NO_AGENT => Err(silent),
        answer => Ok(answer.unwrap_or_default()),
    };
    let clean = |value: &Value| -> String {
        value.as_str().unwrap_or_default().chars().filter(|c| !c.is_control()).take(120).collect()
    };
    let os = os_name(&ask(stream, "guest-get-osinfo")?, clean);
    let hostname = clean(&ask(stream, "guest-get-host-name")?["host-name"]);
    let interfaces = ask(stream, "guest-network-get-interfaces")?;
    let addresses = interfaces
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|interface| interface["ip-addresses"].as_array().into_iter().flatten())
        .filter_map(|address| address["ip-address"].as_str()?.parse::<std::net::IpAddr>().ok())
        .filter(|ip| match ip {
            std::net::IpAddr::V4(ip) => !ip.is_loopback() && !ip.is_link_local(),
            std::net::IpAddr::V6(ip) => !ip.is_loopback() && ip.segments()[0] & 0xffc0 != 0xfe80,
        })
        .take(16)
        .map(|ip| ip.to_string())
        .collect();
    let status = parse_guest_agent_info(&ask(stream, "guest-info")?);
    Ok(crate::GuestInfo {
        os,
        hostname,
        addresses,
        agent_version: status.version,
        agent_capabilities: status.capabilities,
    })
}

#[cfg(test)]
fn fetch(stream: &mut Monitor, guest: &str) -> Result<Vec<u8>, String> {
    fetch_with_progress(stream, guest, &mut |_, _| true)
}

fn fetch_with_progress(
    stream: &mut Monitor,
    guest: &str,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<Vec<u8>, String> {
    fetch_with_progress_limit(stream, guest, SEND_FILE_LIMIT, progress)
}

fn fetch_with_progress_limit(
    stream: &mut Monitor,
    guest: &str,
    limit: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<Vec<u8>, String> {
    guest_path(guest)?;
    sync(stream)?;
    stream.get_ref().set_read_timeout(Some(Duration::from_secs(30))).map_err(text)?;
    let handle = agent(stream, "guest-file-open", json!({"path":guest,"mode":"rb"}))?;
    let mut data = Vec::new();
    let read = loop {
        let part = match agent(stream, "guest-file-read", json!({"handle":handle,"count":48 * 1024})) {
            Ok(part) => part,
            Err(error) => break Err(error),
        };
        let Some(bytes) = part["buf-b64"].as_str().and_then(unbase64) else { break Err(UNREADABLE.to_owned()) };
        data.extend_from_slice(&bytes);
        if data.len() as u64 > limit {
            break Err(format!("Files over {} MiB cannot be copied", SEND_FILE_LIMIT >> 20));
        }
        if !progress(data.len() as u64, 0) {
            break Err(TRANSFER_CANCELLED.to_owned());
        }
        if part["eof"] == true || bytes.is_empty() {
            break Ok(());
        }
    };
    let _ = agent(stream, "guest-file-close", json!({"handle":handle}));
    read.map(|()| data)
}

/// POSIX `sh` directory walker executed inside the guest with the target path passed as `$1`.
/// Uses subshell recursion (`walk() ( ... )`) so variables stay local on dash, BusyBox ash,
/// bash and FreeBSD sh without GNU extensions.
const GUEST_DIR_WALK_SCRIPT: &str = r#"set -eu
root=$1
[ ! -L "$root" ] || { printf 'SYMLINK_ROOT\n' >&2; exit 2; }
[ -d "$root" ] || { printf 'NOT_A_DIR\n' >&2; exit 3; }
walk() (
  dir=$1
  rel=$2
  depth=$3
  [ "$depth" -le 16 ] || { printf 'TOO_DEEP\n' >&2; exit 4; }
  [ -r "$dir" ] && [ -x "$dir" ] && ls -a -- "$dir" >/dev/null 2>&1 || { printf 'UNREADABLE_DIR\n' >&2; exit 5; }
  for entry in "$dir"/* "$dir"/.[!.]* "$dir"/..?*; do
    [ -e "$entry" ] || [ -L "$entry" ] || continue
    name=${entry##*/}
    if [ -n "$rel" ]; then r="$rel/$name"; else r="$name"; fi
    if [ -L "$entry" ]; then
      printf 'L\0%s\0' "$r"
    elif [ -d "$entry" ]; then
      printf 'D\0%s\0' "$r"
      walk "$entry" "$r" $((depth + 1))
    elif [ -f "$entry" ]; then
      printf 'F\0%s\0' "$r"
    else
      printf 'S\0%s\0' "$r"
    fi
  done
)
walk "$root" "" 0
"#;

struct RawGuestExec {
    exit_code: Option<i64>,
    signal: Option<i64>,
    stdout: Vec<u8>,
    stderr: String,
    truncated: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct GuestDirectoryListing {
    dirs: Vec<String>,
    files: Vec<String>,
}

fn validate_guest_relative_path(rel: &str) -> Result<usize, String> {
    if rel.is_empty() || rel.starts_with('/') || rel.ends_with('/') || rel.contains('\\') || rel.contains(':') {
        return Err(format!("Refusing unsafe relative path {rel:?} returned by the guest."));
    }
    let mut depth = 0usize;
    for part in rel.split('/') {
        if part.is_empty() || matches!(part, "." | "..") || part.chars().any(char::is_control) {
            return Err(format!("Refusing unsafe relative path {rel:?} returned by the guest."));
        }
        depth += 1;
    }
    Ok(depth)
}

fn parse_guest_directory_listing(outcome: &RawGuestExec) -> Result<GuestDirectoryListing, String> {
    if outcome.truncated {
        return Err("Guest directory listing exceeded the transfer limit.".into());
    }
    match outcome.exit_code {
        Some(0) => {}
        Some(2) => return Err("Choose a regular guest directory (not a symbolic link) to copy.".into()),
        Some(3) => return Err("Choose an existing regular directory inside the guest.".into()),
        Some(4) => return Err(format!("Directory exceeds the maximum nesting depth of {DIR_MAX_DEPTH}.")),
        Some(5) => return Err("Cannot read a directory inside the guest (permission denied or unreadable).".into()),
        _ => {
            let detail = outcome.stderr.trim();
            return Err(if detail.is_empty() {
                "Could not read the target directory inside the guest.".to_owned()
            } else {
                format!("Could not read the target directory inside the guest: {detail}")
            });
        }
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if !outcome.stdout.is_empty() {
        let Some(trimmed) = outcome.stdout.strip_suffix(b"\0") else {
            return Err("The guest returned a malformed directory listing.".into());
        };
        let mut fields = trimmed.split(|&b| b == 0);
        while let Some(kind_bytes) = fields.next() {
            let Some(rel_bytes) = fields.next() else {
                return Err("The guest returned a malformed directory listing.".into());
            };
            let rel = std::str::from_utf8(rel_bytes).map_err(|_| {
                "The guest directory contains a non-UTF-8 file name, which cannot be copied.".to_owned()
            })?;
            let depth = validate_guest_relative_path(rel)?;
            if !seen.insert(rel.to_owned()) {
                return Err(format!("The guest returned a duplicate directory entry {rel:?}."));
            }
            match kind_bytes {
                b"L" => return Err(format!("Refusing to copy symbolic link {rel:?} from the guest.")),
                b"S" => return Err(format!("Refusing to copy special file {rel:?} from the guest.")),
                b"D" => {
                    if depth > DIR_MAX_DEPTH {
                        return Err(format!("Directory exceeds the maximum nesting depth of {DIR_MAX_DEPTH}."));
                    }
                    if dirs.len() >= DIR_MAX_DIRS {
                        return Err(format!("Directory exceeds the maximum of {DIR_MAX_DIRS} subdirectories."));
                    }
                    dirs.push(rel.to_owned());
                }
                b"F" => {
                    if depth > DIR_MAX_DEPTH + 1 {
                        return Err(format!("Directory exceeds the maximum nesting depth of {DIR_MAX_DEPTH}."));
                    }
                    if files.len() >= DIR_MAX_FILES {
                        return Err(format!("Directory exceeds the maximum of {DIR_MAX_FILES} files."));
                    }
                    files.push(rel.to_owned());
                }
                _ => return Err("The guest returned an unknown directory entry type.".into()),
            }
        }
    }
    dirs.sort();
    files.sort();
    let dir_set: std::collections::BTreeSet<&str> = dirs.iter().map(String::as_str).collect();
    for rel in dirs.iter().chain(&files) {
        if let Some((parent, _)) = rel.rsplit_once('/')
            && !dir_set.contains(parent)
        {
            return Err(format!("The guest directory listing is missing parent folder {parent:?}."));
        }
    }
    Ok(GuestDirectoryListing { dirs, files })
}

fn create_private_staging_dir(dest: &Path) -> Result<PathBuf, String> {
    let parent = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let stage =
        parent.join(format!(".boxcraft-fetch-{}-{}", std::process::id(), boxcraft_model::MachineId::new_v4().simple()));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&stage).map_err(text)?;
    Ok(stage)
}

fn fetch_directory_with_progress(
    stream: &mut Monitor,
    guest_base: &str,
    dest: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<crate::DirectoryTransfer, String> {
    if dest.symlink_metadata().is_ok() {
        return Err("That host path already exists. Choose a new name.".into());
    }
    let cmd = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        GUEST_DIR_WALK_SCRIPT.to_owned(),
        "boxcraft-fetch-dir".to_owned(),
        guest_base.to_owned(),
    ];
    let outcome = exec_raw(stream, &cmd, Duration::from_secs(30))?;
    let listing = parse_guest_directory_listing(&outcome)?;
    let stage = create_private_staging_dir(dest)?;
    let result = (|| -> Result<crate::DirectoryTransfer, String> {
        for rel in &listing.dirs {
            fs::create_dir(stage.join(rel)).map_err(text)?;
        }
        let mut transferred_bytes = 0u64;
        for rel in &listing.files {
            let remaining = SEND_FILE_LIMIT.saturating_sub(transferred_bytes);
            let guest_file = format!("{guest_base}/{rel}");
            let base_done = transferred_bytes;
            let data =
                fetch_with_progress_limit(stream, &guest_file, remaining, &mut |done, _| progress(base_done + done, 0))
                    .map_err(|err| {
                        if err.starts_with("Files over") {
                            format!("Directory contents exceed the {} MiB transfer limit.", SEND_FILE_LIMIT >> 20)
                        } else {
                            err
                        }
                    })?;
            let host_file = stage.join(rel);
            let mut file = File::options().write(true).create_new(true).open(&host_file).map_err(text)?;
            file.write_all(&data).and_then(|()| file.sync_all()).map_err(text)?;
            transferred_bytes += data.len() as u64;
        }
        if listing.files.is_empty() && !progress(0, 0) {
            return Err(TRANSFER_CANCELLED.to_owned());
        }
        if dest.symlink_metadata().is_ok() {
            return Err("That host path already exists. Choose a new name.".into());
        }
        fs::rename(&stage, dest).map_err(text)?;
        Ok(crate::DirectoryTransfer {
            files: listing.files.len(),
            directories: 1 + listing.dirs.len(),
            bytes: transferred_bytes,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

const EXEC_OUTPUT_LIMIT: usize = 1024 * 1024;

fn exec_raw(stream: &mut Monitor, command: &[String], wait: Duration) -> Result<RawGuestExec, String> {
    let [path, args @ ..] = command else { return Err("Enter the command to run in the guest".into()) };
    sync(stream)?;
    let started = agent(stream, "guest-exec", json!({"path":path,"arg":args,"capture-output":true}))?;
    let pid = started["pid"].as_i64().ok_or(UNREADABLE)?;
    let start = std::time::Instant::now();
    loop {
        // The agent keeps up to 16 MiB of each stream and answers with both in base64 on one line.
        let status = agent_limited(stream, "guest-exec-status", json!({"pid":pid}), 48 * 1024 * 1024)?;
        if status["exited"] == true {
            let mut truncated = status["out-truncated"] == true || status["err-truncated"] == true;
            let mut take_bytes = |key: &str| {
                let mut bytes = status[key].as_str().and_then(unbase64).unwrap_or_default();
                if bytes.len() > EXEC_OUTPUT_LIMIT {
                    bytes.truncate(EXEC_OUTPUT_LIMIT);
                    truncated = true;
                }
                bytes
            };
            let stdout = take_bytes("out-data");
            let stderr = String::from_utf8_lossy(&take_bytes("err-data")).into_owned();
            return Ok(RawGuestExec {
                exit_code: status["exitcode"].as_i64(),
                signal: status["signal"].as_i64(),
                stdout,
                stderr,
                truncated,
            });
        }
        if start.elapsed() > wait {
            return Err(format!(
                "The command is still running in the guest as process {pid} after {} seconds. BoxCraft does not stop it and cannot return its output.",
                wait.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn exec(stream: &mut Monitor, command: &[String], wait: Duration) -> Result<crate::GuestExec, String> {
    let raw = exec_raw(stream, command, wait)?;
    Ok(crate::GuestExec {
        exit_code: raw.exit_code,
        signal: raw.signal,
        stdout: String::from_utf8_lossy(&raw.stdout).into_owned(),
        stderr: raw.stderr,
        truncated: raw.truncated,
    })
}

#[cfg(test)]
fn transfer(stream: &mut Monitor, data: &[u8], guest: &str) -> Result<u64, String> {
    transfer_with_progress(stream, data, guest, &mut |_, _| true)
}

fn transfer_with_progress(
    stream: &mut Monitor,
    data: &[u8],
    guest: &str,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<u64, String> {
    guest_path(guest)?;
    sync(stream)?;
    // A guest may take a while to flush a chunk to a slow disk.
    stream.get_ref().set_read_timeout(Some(Duration::from_secs(30))).map_err(text)?;
    if let Ok(handle) = agent(stream, "guest-file-open", json!({"path":guest,"mode":"r"})) {
        let _ = agent(stream, "guest-file-close", json!({"handle":handle}));
        return Err("That guest path already exists. Choose a new name.".into());
    }
    let handle = agent(stream, "guest-file-open", json!({"path":guest,"mode":"wb"}))?;
    let total = data.len() as u64;
    let mut sent = 0u64;
    let written = if data.is_empty() {
        if !progress(0, 0) { Err(TRANSFER_CANCELLED.to_owned()) } else { Ok(()) }
    } else {
        data.chunks(48 * 1024).try_for_each(|chunk| {
            let done = agent(stream, "guest-file-write", json!({"handle":handle,"buf-b64":base64(chunk)}))?;
            if done["count"].as_u64() != Some(chunk.len() as u64) {
                return Err("The guest stored only part of the file. Check free space in the guest.".to_owned());
            }
            sent += chunk.len() as u64;
            if !progress(sent, total) {
                return Err(TRANSFER_CANCELLED.to_owned());
            }
            Ok(())
        })
    };
    let flushed =
        if written.is_ok() { agent(stream, "guest-file-flush", json!({"handle":handle})).map(drop) } else { Ok(()) };
    let closed = agent(stream, "guest-file-close", json!({"handle":handle}));
    written?;
    flushed?;
    closed?;
    Ok(total)
}

fn transfer_directory_with_progress(
    stream: &mut Monitor,
    tree: &DirectoryTree,
    guest_base: &str,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<crate::DirectoryTransfer, String> {
    let mut targets = Vec::with_capacity(1 + tree.dirs.len());
    targets.push(guest_base.to_owned());
    for rel in &tree.dirs {
        targets.push(format!("{guest_base}/{rel}"));
    }
    for batch in targets.chunks(64) {
        let mut cmd = Vec::with_capacity(batch.len() + 3);
        cmd.push("mkdir".to_owned());
        cmd.push("-p".to_owned());
        cmd.push("--".to_owned());
        cmd.extend(batch.iter().cloned());
        let outcome = exec(stream, &cmd, Duration::from_secs(30))?;
        if outcome.exit_code != Some(0) {
            let detail = outcome.stderr.trim();
            return Err(if detail.is_empty() {
                "Could not create the target directory inside the guest.".to_owned()
            } else {
                format!("Could not create the target directory inside the guest: {detail}")
            });
        }
    }
    let mut transferred_bytes = 0u64;
    let total = tree.total_bytes;
    for (rel, host_path, _planned_size) in &tree.files {
        // Re-verify right before reading so a concurrent symlink swap cannot escape the directory.
        let meta = host_path.symlink_metadata().map_err(text)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!("Refusing to transfer changed or symbolic-link entry {rel:?}."));
        }
        let remaining = SEND_FILE_LIMIT.saturating_sub(transferred_bytes);
        let mut data = Vec::new();
        File::open(host_path).map_err(text)?.take(remaining + 1).read_to_end(&mut data).map_err(text)?;
        if data.len() as u64 > remaining {
            return Err(format!("Directory contents exceed the {} MiB transfer limit.", SEND_FILE_LIMIT >> 20));
        }
        let target = format!("{guest_base}/{rel}");
        let base_done = transferred_bytes;
        let written = transfer_with_progress(stream, &data, &target, &mut |done, _| progress(base_done + done, total))?;
        transferred_bytes += written;
    }
    Ok(crate::DirectoryTransfer { files: tree.files.len(), directories: targets.len(), bytes: transferred_bytes })
}

#[test]
fn a_file_reaches_the_guest_agent_and_a_silent_guest_is_reported() {
    assert_eq!([base64(b""), base64(b"f"), base64(b"fo"), base64(b"foobar")], ["", "Zg==", "Zm8=", "Zm9vYmFy"]);
    let pair = || {
        let (host, guest) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        (BufReader::new(host), BufReader::new(guest))
    };
    let (mut host, mut guest) = pair();
    let fake = std::thread::spawn(move || {
        writeln!(guest.get_mut(), "{}", json!({"return":"left over from an earlier client"})).unwrap();
        let mut seen = Vec::new();
        while let Ok(call) = read_message(&mut guest) {
            let (name, args) = (call["execute"].as_str().unwrap(), &call["arguments"]);
            let answer = match name {
                "guest-sync" => json!({"return":args["id"]}),
                "guest-file-open" if args["mode"] == "r" => json!({"error":{"class":"GenericError","desc":"missing"}}),
                "guest-file-open" => json!({"return":7}),
                "guest-file-write" => json!({"return":{"count":3,"eof":false}}),
                _ => json!({"return":{}}),
            };
            seen.push(format!("{name} {}", args["buf-b64"].as_str().or(args["path"].as_str()).unwrap_or("")));
            writeln!(guest.get_mut(), "{answer}").unwrap();
        }
        seen
    });
    assert_eq!(transfer(&mut host, b"abc", "/tmp/a").unwrap(), 3);
    drop(host);
    assert_eq!(
        fake.join().unwrap(),
        [
            "guest-sync ",
            "guest-file-open /tmp/a",
            "guest-file-open /tmp/a",
            "guest-file-write YWJj",
            "guest-file-flush ",
            "guest-file-close "
        ]
    );
    let (mut host, _guest) = pair();
    assert_eq!(transfer(&mut host, b"abc", "/tmp/a").unwrap_err(), NO_AGENT);
    // Time sync sends the host clock in nanoseconds, and a silent or refusing guest is reported, not retried.
    let (mut host, mut guest) = pair();
    let fake = std::thread::spawn(move || {
        let mut times = Vec::new();
        while let Ok(call) = read_message(&mut guest) {
            let answer = match call["execute"].as_str().unwrap() {
                "guest-sync" => json!({"return":call["arguments"]["id"]}),
                _ if times.is_empty() => json!({"return":{}}),
                _ => json!({"error":{"class":"GenericError","desc":"denied"}}),
            };
            times.extend(call["arguments"]["time"].as_u64());
            writeln!(guest.get_mut(), "{answer}").unwrap();
        }
        times
    });
    let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
    assert_eq!(set_time(&mut host), Ok(()));
    assert_eq!(set_time(&mut host).unwrap_err(), "The guest clock was not set. Guest agent: denied");
    drop(host);
    assert!(fake.join().unwrap()[0] >= before);
    let (mut host, _guest) = pair();
    assert_eq!(set_time(&mut host).unwrap_err(), TIME_SYNC_NEEDS_AGENT);
}

#[test]
fn guest_paths_reject_traversal_and_directory_transfers_enforce_symlinks_progress_and_cancellation() {
    // Traversal rejection on POSIX and Windows paths.
    for bad in ["", "../etc/passwd", "/tmp/../etc/shadow", r"C:\Users\..\Windows\win.ini", "/tmp/a\nb"] {
        assert!(guest_path(bad).is_err(), "{bad:?}");
    }
    for ok in ["/tmp/file.txt", "sub/file.txt", r"C:\Users\demo\file.txt", "/tmp/a..b"] {
        assert!(guest_path(ok).is_ok(), "{ok:?}");
    }
    for bad_dir in
        ["/", "///", "relative/dir", "/tmp/../escape", "/tmp//dup", "/tmp/./dot", r"\windows\path", r"/tmp\bad"]
    {
        assert!(guest_dir_path(bad_dir).is_err(), "{bad_dir:?}");
    }
    assert_eq!(guest_dir_path("/tmp/drop/").unwrap(), "/tmp/drop");

    // Host directory walk enforces regular tree, bounds (depth, dir count, file count), and rejects symlinks.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("bundle");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join("a.txt"), b"hello").unwrap();
    fs::write(root.join("nested/b.txt"), b"world!").unwrap();
    assert!(collect_directory_tree(&root.join("a.txt")).unwrap_err().contains("regular directory"));
    let tree = collect_directory_tree(&root).unwrap();
    assert_eq!(tree.dirs, ["nested"]);
    assert_eq!(tree.files.len(), 2);
    assert_eq!(tree.total_bytes, 11);

    let deep_root = dir.path().join("too-deep");
    let mut deep = deep_root.clone();
    for i in 0..=DIR_MAX_DEPTH {
        deep = deep.join(format!("d{i}"));
    }
    fs::create_dir_all(&deep).unwrap();
    assert!(collect_directory_tree(&deep_root).unwrap_err().contains("nesting depth"));

    let many_dirs = dir.path().join("too-many-dirs");
    fs::create_dir(&many_dirs).unwrap();
    for i in 0..=DIR_MAX_DIRS {
        fs::create_dir(many_dirs.join(format!("d{i}"))).unwrap();
    }
    assert!(collect_directory_tree(&many_dirs).unwrap_err().contains("subdirectories"));

    let many_files = dir.path().join("too-many-files");
    fs::create_dir(&many_files).unwrap();
    for i in 0..=DIR_MAX_FILES {
        fs::write(many_files.join(format!("f{i}.txt")), b"").unwrap();
    }
    assert!(collect_directory_tree(&many_files).unwrap_err().contains("files"));

    #[cfg(unix)]
    {
        let link_root = dir.path().join("link-root");
        std::os::unix::fs::symlink(&root, &link_root).unwrap();
        assert!(collect_directory_tree(&link_root).unwrap_err().contains("symbolic link"));

        let poisoned = dir.path().join("with-symlink");
        fs::create_dir_all(&poisoned).unwrap();
        std::os::unix::fs::symlink(root.join("a.txt"), poisoned.join("escape.txt")).unwrap();
        assert!(collect_directory_tree(&poisoned).unwrap_err().contains("symbolic link"));

        let ctrl_dir = dir.path().join("with-ctrl");
        fs::create_dir_all(&ctrl_dir).unwrap();
        fs::write(ctrl_dir.join("bad\nname"), b"x").unwrap();
        assert!(collect_directory_tree(&ctrl_dir).unwrap_err().contains("unsafe file name"));
    }

    // Mock guest-agent round-trip for directory upload: creates directories via mkdir -p --,
    // writes + flushes each file, and reports cumulative byte progress.
    let (host_sock, guest_sock) = UnixStream::pair().unwrap();
    host_sock.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let (mut host, mut guest) = (BufReader::new(host_sock), BufReader::new(guest_sock));
    let fake = std::thread::spawn(move || {
        let mut created_dirs = Vec::new();
        let mut written_paths = Vec::new();
        let mut flushes = 0usize;
        while let Ok(call) = read_message(&mut guest) {
            let (name, args) = (call["execute"].as_str().unwrap(), &call["arguments"]);
            let answer = match name {
                "guest-sync" => json!({"return": args["id"]}),
                "guest-exec" => {
                    created_dirs.push((args["path"].clone(), args["arg"].clone()));
                    json!({"return": {"pid": 9}})
                }
                "guest-exec-status" => json!({"return": {"exited": true, "exitcode": 0}}),
                "guest-file-open" if args["mode"] == "r" => {
                    json!({"error": {"class": "GenericError", "desc": "missing"}})
                }
                "guest-file-open" => {
                    written_paths.push(args["path"].as_str().unwrap().to_owned());
                    json!({"return": 12})
                }
                "guest-file-write" => {
                    let bytes = unbase64(args["buf-b64"].as_str().unwrap()).unwrap();
                    json!({"return": {"count": bytes.len(), "eof": false}})
                }
                "guest-file-flush" => {
                    flushes += 1;
                    json!({"return": {}})
                }
                _ => json!({"return": {}}),
            };
            writeln!(guest.get_mut(), "{answer}").unwrap();
        }
        (created_dirs, written_paths, flushes)
    });
    let mut progress_points = Vec::new();
    let summary = transfer_directory_with_progress(&mut host, &tree, "/tmp/drop", &mut |done, total| {
        progress_points.push((done, total));
        true
    })
    .unwrap();
    // Empty file transfer succeeds and reports (0, 0), and refuses when cancelled.
    let mut empty_progress = Vec::new();
    assert_eq!(
        transfer_with_progress(&mut host, &[], "/tmp/empty", &mut |done, total| {
            empty_progress.push((done, total));
            true
        })
        .unwrap(),
        0
    );
    assert_eq!(empty_progress, [(0, 0)]);
    assert!(
        transfer_with_progress(&mut host, &[], "/tmp/empty-cancel", &mut |_, _| false)
            .unwrap_err()
            .contains("cancelled")
    );
    drop(host);
    let (created_dirs, written_paths, flushes) = fake.join().unwrap();
    assert_eq!(summary, crate::DirectoryTransfer { files: 2, directories: 2, bytes: 11 });
    assert_eq!(created_dirs, vec![(json!("mkdir"), json!(["-p", "--", "/tmp/drop", "/tmp/drop/nested"]))]);
    assert_eq!(written_paths, ["/tmp/drop/a.txt", "/tmp/drop/nested/b.txt", "/tmp/empty", "/tmp/empty-cancel"]);
    assert_eq!(flushes, 3);
    assert_eq!(progress_points, [(5, 11), (11, 11)]);

    // Guest mkdir failure reports stderr detail when present and a generic message when absent.
    for (stderr_b64, expected_msg) in
        [(Some(base64(b"permission denied\n")), "permission denied"), (None, "Could not create")]
    {
        let (host_sock, guest_sock) = UnixStream::pair().unwrap();
        host_sock.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let (mut host, mut guest) = (BufReader::new(host_sock), BufReader::new(guest_sock));
        let fake_mkdir = std::thread::spawn(move || {
            while let Ok(call) = read_message(&mut guest) {
                let (name, args) = (call["execute"].as_str().unwrap(), &call["arguments"]);
                let answer = match name {
                    "guest-sync" => json!({"return": args["id"]}),
                    "guest-exec" => json!({"return": {"pid": 10}}),
                    "guest-exec-status" => match &stderr_b64 {
                        Some(err) => json!({"return": {"exited": true, "exitcode": 1, "err-data": err}}),
                        None => json!({"return": {"exited": true, "exitcode": 1}}),
                    },
                    _ => json!({"return": {}}),
                };
                writeln!(guest.get_mut(), "{answer}").unwrap();
            }
        });
        let err = transfer_directory_with_progress(&mut host, &tree, "/tmp/fail", &mut |_, _| true).unwrap_err();
        assert!(err.contains(expected_msg), "{err}");
        drop(host);
        fake_mkdir.join().unwrap();
    }

    // TOCTOU symlink swap after tree collection is refused before reading the file.
    #[cfg(unix)]
    {
        let swap_dir = dir.path().join("toctou");
        fs::create_dir(&swap_dir).unwrap();
        let victim = swap_dir.join("x.txt");
        fs::write(&victim, b"ok").unwrap();
        let swap_tree = collect_directory_tree(&swap_dir).unwrap();
        fs::remove_file(&victim).unwrap();
        std::os::unix::fs::symlink(root.join("a.txt"), &victim).unwrap();

        let (host_sock, guest_sock) = UnixStream::pair().unwrap();
        host_sock.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let (mut host, mut guest) = (BufReader::new(host_sock), BufReader::new(guest_sock));
        let fake_ok_mkdir = std::thread::spawn(move || {
            while let Ok(call) = read_message(&mut guest) {
                let (name, args) = (call["execute"].as_str().unwrap(), &call["arguments"]);
                let answer = match name {
                    "guest-sync" => json!({"return": args["id"]}),
                    "guest-exec" => json!({"return": {"pid": 11}}),
                    "guest-exec-status" => json!({"return": {"exited": true, "exitcode": 0}}),
                    _ => json!({"return": {}}),
                };
                writeln!(guest.get_mut(), "{answer}").unwrap();
            }
        });
        let err = transfer_directory_with_progress(&mut host, &swap_tree, "/tmp/toctou", &mut |_, _| true).unwrap_err();
        assert!(err.contains("symbolic-link"), "{err}");
        drop(host);
        fake_ok_mkdir.join().unwrap();
    }

    // Instance wrapper methods validate paths, sources, destinations, and running state before opening the channel.
    let id = MachineId::new_v4();
    let stopped = Instance {
        dir: dir.path().to_path_buf(),
        ..serde_json::from_value(json!({"id":id,"token":id,"guided":false,"optical":false})).unwrap()
    };
    assert!(stopped.send_file(&root.join("a.txt"), "/tmp/../bad").unwrap_err().contains(".."));
    assert!(stopped.send_file(&root, "/tmp/ok").unwrap_err().contains("regular file"));
    assert!(
        stopped
            .send_file_with_progress(&root.join("a.txt"), "/tmp/ok", &mut |_, _| true)
            .unwrap_err()
            .contains("not running")
    );
    assert!(stopped.send_dir(&root, "/tmp/../bad").unwrap_err().contains(".."));
    assert!(stopped.send_dir(&root.join("a.txt"), "/tmp/ok").unwrap_err().contains("regular directory"));
    assert!(stopped.send_dir_with_progress(&root, "/tmp/ok", &mut |_, _| true).unwrap_err().contains("not running"));
    assert!(stopped.fetch_file("/tmp/../bad", &dir.path().join("out")).unwrap_err().contains(".."));
    assert!(stopped.fetch_file("/tmp/ok", &root.join("a.txt")).unwrap_err().contains("already exists"));
    assert!(
        stopped
            .fetch_file_with_progress("/tmp/ok", &dir.path().join("new-out"), &mut |_, _| true)
            .unwrap_err()
            .contains("not running")
    );
    assert!(stopped.fetch_dir("/tmp/../bad", &dir.path().join("fetched")).unwrap_err().contains(".."));
    assert!(stopped.fetch_dir("/tmp/ok", &root).unwrap_err().contains("already exists"));
    assert!(
        stopped
            .fetch_dir_with_progress("/tmp/ok", &dir.path().join("fetched"), &mut |_, _| true)
            .unwrap_err()
            .contains("not running")
    );

    // Cancellation stops transfer immediately and closes the open guest handle without flushing.
    let (host_sock, guest_sock) = UnixStream::pair().unwrap();
    host_sock.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let (mut host, mut guest) = (BufReader::new(host_sock), BufReader::new(guest_sock));
    let fake_cancel = std::thread::spawn(move || {
        let mut ops = Vec::new();
        while let Ok(call) = read_message(&mut guest) {
            let (name, args) = (call["execute"].as_str().unwrap(), &call["arguments"]);
            ops.push(name.to_owned());
            let answer = match name {
                "guest-sync" => json!({"return": args["id"]}),
                "guest-file-open" if args["mode"] == "r" => {
                    json!({"error": {"class": "GenericError", "desc": "missing"}})
                }
                "guest-file-open" => json!({"return": 13}),
                "guest-file-write" => {
                    let bytes = unbase64(args["buf-b64"].as_str().unwrap()).unwrap();
                    json!({"return": {"count": bytes.len(), "eof": false}})
                }
                "guest-file-read" => json!({"return": {"count": 4, "buf-b64": base64(b"abcd"), "eof": false}}),
                _ => json!({"return": {}}),
            };
            writeln!(guest.get_mut(), "{answer}").unwrap();
        }
        ops
    });
    let big_payload = vec![0x41u8; 96 * 1024];
    let cancelled = transfer_with_progress(&mut host, &big_payload, "/tmp/cancel", &mut |_, _| false).unwrap_err();
    assert!(cancelled.contains("cancelled"), "{cancelled}");
    let fetch_cancelled = fetch_with_progress(&mut host, "/tmp/remote", &mut |_, _| false).unwrap_err();
    assert!(fetch_cancelled.contains("cancelled"), "{fetch_cancelled}");
    drop(host);
    let ops = fake_cancel.join().unwrap();
    assert!(ops.iter().filter(|op| op.as_str() == "guest-file-close").count() == 2, "{ops:?}");
    assert!(!ops.iter().any(|op| op == "guest-file-flush"), "{ops:?}");
}

#[test]
fn fetch_directory_validates_guest_listings_walks_posix_trees_and_cleans_up_on_cancel() {
    let ok = |stdout: &[u8]| RawGuestExec {
        exit_code: Some(0),
        signal: None,
        stdout: stdout.to_vec(),
        stderr: String::new(),
        truncated: false,
    };

    // Valid nested listing parses cleanly.
    let parsed = parse_guest_directory_listing(&ok(b"D\0sub\0F\0a.txt\0F\0sub/b.txt\0")).unwrap();
    assert_eq!(
        parsed,
        GuestDirectoryListing { dirs: vec!["sub".into()], files: vec!["a.txt".into(), "sub/b.txt".into()] }
    );
    assert_eq!(parse_guest_directory_listing(&ok(b"")).unwrap(), GuestDirectoryListing { dirs: vec![], files: vec![] });

    // Truncated, non-zero exit codes, non-UTF-8 names, malformed records, traversal, symlinks, special files, duplicates and missing parents are rejected.
    assert!(
        parse_guest_directory_listing(&RawGuestExec { truncated: true, ..ok(b"") })
            .unwrap_err()
            .contains("transfer limit")
    );
    for (code, stderr, expect) in [
        (2, "SYMLINK_ROOT\n", "symbolic link"),
        (3, "NOT_A_DIR\n", "existing regular directory"),
        (4, "TOO_DEEP\n", "nesting depth"),
        (5, "UNREADABLE_DIR\n", "permission denied"),
        (1, "other error\n", "other error"),
        (1, "", "Could not read"),
    ] {
        let err =
            parse_guest_directory_listing(&RawGuestExec { exit_code: Some(code), stderr: stderr.into(), ..ok(b"") })
                .unwrap_err();
        assert!(err.contains(expect), "{code}: {err}");
    }
    for (bad, expect) in [
        (&b"F\0no-trailing-nul"[..], "malformed"),
        (&b"F\0"[..], "malformed"),
        (&b"F\0bad\xff\0"[..], "non-UTF-8"),
        (&b"X\0a.txt\0"[..], "unknown"),
        (&b"L\0escape\0"[..], "symbolic link"),
        (&b"S\0fifo\0"[..], "special file"),
        (&b"F\0../escape\0"[..], "unsafe relative path"),
        (&b"F\0/abs\0"[..], "unsafe relative path"),
        (&b"F\0a\\b\0"[..], "unsafe relative path"),
        (&b"F\0C:ads\0"[..], "unsafe relative path"),
        (&b"F\0bad\nname\0"[..], "unsafe relative path"),
        (&b"F\0a.txt\0F\0a.txt\0"[..], "duplicate"),
        (&b"F\0missing/b.txt\0"[..], "missing parent"),
    ] {
        let err = parse_guest_directory_listing(&ok(bad)).unwrap_err();
        assert!(err.contains(expect), "{bad:?}: {err}");
    }
    let mut too_many_files = Vec::new();
    for i in 0..=DIR_MAX_FILES {
        too_many_files.extend_from_slice(format!("F\0f{i}.txt\0").as_bytes());
    }
    assert!(parse_guest_directory_listing(&ok(&too_many_files)).unwrap_err().contains("files"));
    let mut too_many_dirs = Vec::new();
    for i in 0..=DIR_MAX_DIRS {
        too_many_dirs.extend_from_slice(format!("D\0d{i}\0").as_bytes());
    }
    assert!(parse_guest_directory_listing(&ok(&too_many_dirs)).unwrap_err().contains("subdirectories"));

    // Verify the actual POSIX `sh` walk script locally against a real temp tree (including dotfiles, unreadable dirs & symlinks).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join(".hidden"), b"dot").unwrap();
        fs::write(src.join("nested/b.txt"), b"world").unwrap();
        let out = Command::new("/bin/sh")
            .args(["-c", GUEST_DIR_WALK_SCRIPT, "boxcraft-fetch-dir"])
            .arg(&src)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let listing = parse_guest_directory_listing(&RawGuestExec {
            exit_code: out.status.code().map(i64::from),
            signal: None,
            stdout: out.stdout,
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            truncated: false,
        })
        .unwrap();
        assert_eq!(listing.dirs, ["nested"]);
        assert_eq!(listing.files, [".hidden", "a.txt", "nested/b.txt"]);

        // An unreadable subdirectory must fail loudly instead of silently looking empty.
        let locked = src.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let enforced = fs::read_dir(&locked).is_err();
        if enforced {
            let out_locked = Command::new("/bin/sh")
                .args(["-c", GUEST_DIR_WALK_SCRIPT, "boxcraft-fetch-dir"])
                .arg(&src)
                .output()
                .unwrap();
            assert_eq!(out_locked.status.code(), Some(5));
            let err = parse_guest_directory_listing(&RawGuestExec {
                exit_code: out_locked.status.code().map(i64::from),
                signal: None,
                stdout: out_locked.stdout,
                stderr: String::from_utf8_lossy(&out_locked.stderr).into_owned(),
                truncated: false,
            })
            .unwrap_err();
            assert!(err.contains("permission denied"), "{err}");
        }
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir(&locked).unwrap();

        std::os::unix::fs::symlink(src.join("a.txt"), src.join("link")).unwrap();
        let out_sym = Command::new("/bin/sh")
            .args(["-c", GUEST_DIR_WALK_SCRIPT, "boxcraft-fetch-dir"])
            .arg(&src)
            .output()
            .unwrap();
        assert!(out_sym.status.success());
        let err = parse_guest_directory_listing(&RawGuestExec {
            exit_code: out_sym.status.code().map(i64::from),
            signal: None,
            stdout: out_sym.stdout,
            stderr: String::from_utf8_lossy(&out_sym.stderr).into_owned(),
            truncated: false,
        })
        .unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
    }

    // Mock guest-agent end-to-end fetch-dir: stages privately before publishing, writes nested files
    // durably, invokes progress for directory-only trees, and removes staging cleanly on cancel.
    let temp = tempfile::tempdir().unwrap();
    let dest = temp.path().join("out");
    let (host_sock, guest_sock) = UnixStream::pair().unwrap();
    host_sock.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let (mut host, mut guest) = (BufReader::new(host_sock), BufReader::new(guest_sock));
    let fake = std::thread::spawn(move || {
        let mut opened = Vec::new();
        let mut current = String::new();
        let mut listing_call = 0usize;
        while let Ok(call) = read_message(&mut guest) {
            let (name, args) = (call["execute"].as_str().unwrap(), &call["arguments"]);
            let answer = match name {
                "guest-sync" => json!({"return": args["id"]}),
                "guest-exec" => {
                    listing_call += 1;
                    json!({"return": {"pid": 42}})
                }
                "guest-exec-status" => {
                    let payload: &[u8] =
                        if listing_call == 3 { b"D\0empty-sub\0" } else { b"D\0sub\0F\0a.txt\0F\0sub/b.txt\0" };
                    json!({
                        "return": {
                            "exited": true,
                            "exitcode": 0,
                            "out-data": base64(payload)
                        }
                    })
                }
                "guest-file-open" => {
                    current = args["path"].as_str().unwrap().to_owned();
                    opened.push(current.clone());
                    json!({"return": 21})
                }
                "guest-file-read" => {
                    let payload: &[u8] = if current.ends_with("a.txt") { b"hello" } else { b"world!" };
                    json!({"return": {"count": payload.len(), "buf-b64": base64(payload), "eof": true}})
                }
                _ => json!({"return": {}}),
            };
            writeln!(guest.get_mut(), "{answer}").unwrap();
        }
        opened
    });
    let mut progress = Vec::new();
    let summary = fetch_directory_with_progress(&mut host, "/var/data", &dest, &mut |done, total| {
        progress.push((done, total));
        true
    })
    .unwrap();
    assert_eq!(summary, crate::DirectoryTransfer { files: 2, directories: 2, bytes: 11 });
    assert_eq!(progress, [(5, 0), (11, 0)]);
    assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"hello");
    assert_eq!(fs::read(dest.join("sub/b.txt")).unwrap(), b"world!");

    // Refuses to overwrite an existing destination directory.
    assert!(
        fetch_directory_with_progress(&mut host, "/var/data", &dest, &mut |_, _| true)
            .unwrap_err()
            .contains("already exists")
    );

    // Cancelling after the first file removes staging cleanly and never publishes the destination.
    let cancelled_dest = temp.path().join("cancelled");
    let mut chunks = 0usize;
    let err = fetch_directory_with_progress(&mut host, "/var/data", &cancelled_dest, &mut |_, _| {
        chunks += 1;
        chunks < 2
    })
    .unwrap_err();
    assert!(err.contains("cancelled"), "{err}");
    assert!(!cancelled_dest.exists(), "partial directory must not be published on cancel");

    // Cancelling a directory-only tree (no files) still invokes progress(0, 0) and cleans up staging.
    let dir_only_dest = temp.path().join("dir-only-cancelled");
    let mut dir_only_progress = Vec::new();
    let err = fetch_directory_with_progress(&mut host, "/var/empty", &dir_only_dest, &mut |done, total| {
        dir_only_progress.push((done, total));
        false
    })
    .unwrap_err();
    assert!(err.contains("cancelled"), "{err}");
    assert_eq!(dir_only_progress, [(0, 0)]);
    assert!(!dir_only_dest.exists());

    // No `.boxcraft-fetch-*` staging directories remain behind.
    let entries: Vec<_> = fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, ["out"]);
    drop(host);
    let opened = fake.join().unwrap();
    assert_eq!(opened, ["/var/data/a.txt", "/var/data/sub/b.txt", "/var/data/a.txt", "/var/data/sub/b.txt"]);
}

#[test]
fn guest_information_a_guest_file_and_a_command_come_back_through_the_agent() {
    for data in [&b""[..], b"f", b"fo", b"foo", b"\0\xff\xfe bytes"] {
        assert_eq!(unbase64(&base64(data)).unwrap(), data);
    }
    assert_eq!(unbase64("not base64!"), None);
    let (host, guest) = UnixStream::pair().unwrap();
    host.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let (mut host, mut guest) = (BufReader::new(host), BufReader::new(guest));
    let big = "x".repeat(EXEC_OUTPUT_LIMIT + 5);
    let fake = std::thread::spawn(move || {
        let (mut reads, mut polls) = (0, 0);
        while let Ok(call) = read_message(&mut guest) {
            let args = &call["arguments"];
            let answer = match call["execute"].as_str().unwrap() {
                "guest-sync" => json!({"return":args["id"]}),
                "guest-info" => json!({"return":{
                    "version":"9.1.0\u{7}",
                    "supported_commands":[
                        {"name":"guest-file-open","enabled":true},
                        {"name":"guest-file-read","enabled":true},
                        {"name":"guest-file-write","enabled":true},
                        {"name":"guest-file-close","enabled":true},
                        {"name":"guest-exec","enabled":true},
                        {"name":"guest-exec-status","enabled":true},
                        {"name":"guest-set-time","enabled":true},
                        {"name":"guest-shutdown","enabled":false}
                    ]
                }}),
                "guest-get-osinfo" => json!({"return":{"pretty-name":"Test\u{7} Linux 1","name":"ignored"}}),
                "guest-get-host-name" => json!({"error":{"class":"CommandNotFound","desc":"blocked"}}),
                "guest-network-get-interfaces" => json!({"return":[
                    {"name":"lo","ip-addresses":[{"ip-address":"127.0.0.1"},{"ip-address":"::1"}]},
                    {"name":"eth0","ip-addresses":[{"ip-address":"10.0.2.15"},{"ip-address":"fe80::1"},
                        {"ip-address":"fec0::5054:ff:fe12:3456"},{"ip-address":"<b>not an address</b>"}]}]}),
                "guest-file-open" if args["path"] == "/missing" => {
                    json!({"error":{"class":"GenericError","desc":"no such file"}})
                }
                "guest-file-open" => json!({"return":7}),
                "guest-file-read" => {
                    reads += 1;
                    json!({"return":{"count":3,"buf-b64":base64(b"abc"),"eof":reads == 2}})
                }
                "guest-exec" => json!({"return":{"pid":41}}),
                "guest-exec-status" => {
                    polls += 1;
                    if polls == 1 {
                        json!({"return":{"exited":false}})
                    } else {
                        json!({"return":{"exited":true,"exitcode":3,"out-data":base64(big.as_bytes()),"err-data":base64(b"oops")}})
                    }
                }
                _ => json!({"return":{}}),
            };
            writeln!(guest.get_mut(), "{answer}").unwrap();
        }
    });
    let seen = info(&mut host).unwrap();
    assert_eq!((seen.os.as_str(), seen.hostname.as_str()), ("Test Linux 1", ""));
    assert_eq!(seen.addresses, ["10.0.2.15", "fec0::5054:ff:fe12:3456"]);
    assert_eq!(seen.agent_version.as_deref(), Some("9.1.0"));
    assert_eq!(
        seen.agent_capabilities,
        Some(crate::GuestAgentCapabilities { file_transfer: true, exec: true, time_sync: true, shutdown: false })
    );
    let status = agent_status(&mut host).unwrap();
    assert_eq!(status.version.as_deref(), Some("9.1.0"));
    assert_eq!(status.capabilities, seen.agent_capabilities);

    // Partial or blocked guest-info responses leave missing fields absent without inventing false flags.
    let empty = parse_guest_agent_info(&json!({}));
    assert_eq!(empty, crate::GuestAgentStatus { version: None, capabilities: None });
    let policy_restricted = parse_guest_agent_info(&json!({
        "version": "  8.2.0  ",
        "supported_commands": [
            {"name": "guest-file-open", "enabled": false},
            {"name": "guest-exec", "enabled": false},
            {"name": "guest-set-time", "enabled": true},
            {"name": "guest-shutdown", "enabled": true}
        ]
    }));
    assert_eq!(policy_restricted.version.as_deref(), Some("8.2.0"));
    assert_eq!(
        policy_restricted.capabilities,
        Some(crate::GuestAgentCapabilities { file_transfer: false, exec: false, time_sync: true, shutdown: true })
    );
    assert_eq!(fetch(&mut host, "/etc/hostname").unwrap(), b"abcabc");
    assert_eq!(fetch(&mut host, "/missing").unwrap_err(), "Guest agent: no such file");
    let done = exec(&mut host, &["/bin/false".into(), "x".into()], Duration::from_secs(5)).unwrap();
    assert_eq!((done.exit_code, done.signal, done.stderr.as_str()), (Some(3), None, "oops"));
    assert!(done.truncated && done.stdout.len() == EXEC_OUTPUT_LIMIT);
    assert_eq!(exec(&mut host, &[], Duration::ZERO).unwrap_err(), "Enter the command to run in the guest");
    drop(host);
    fake.join().unwrap();
    let (host, _silent) = UnixStream::pair().unwrap();
    host.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let mut host = BufReader::new(host);
    assert_eq!(info(&mut host).unwrap_err(), NO_AGENT);
    assert_eq!(exec(&mut host, &["/bin/true".into()], Duration::ZERO).unwrap_err(), NO_AGENT);
}

/// The `-netdev` value for a Bridged QEMU disk guest: the saved bridge or tap device, or why it cannot start.
#[cfg(target_os = "linux")]
fn bridged(cfg: &Definition) -> Result<String, String> {
    crate::bridge::linux::start(&cfg.bridge)
}

/// QEMU bridges a disk guest on Linux only. On a Mac the reason is Apple's, see [`crate::bridge::MAC`].
#[cfg(not(target_os = "linux"))]
fn bridged(_: &Definition) -> Result<String, String> {
    Err(if cfg!(target_os = "macos") {
        crate::bridge::MAC
    } else {
        "Bridged networking for a disk QEMU runs is available on Linux only."
    }
    .into())
}

pub fn preflight(cfg: &Definition, guided: bool) -> Result<(), String> {
    if !guided && cfg.network == Network::Bridged {
        bridged(cfg)?;
    }
    cfg.validate().map_err(text)?;
    if !guided {
        ac97_supported(cfg)?;
    }
    // Guided setup's answers name the PC's SATA or IDE disk, and Windows Setup has no driver for the others.
    let bus = DiskBus::of(cfg);
    if guided
        && matches!(bus, DiskBus::VirtioBlock | DiskBus::Nvme)
        && cfg.architecture.resolved() != Architecture::Aarch64
    {
        return Err(format!(
            "Guided setup installs onto a SATA disk. Choose SATA under Settings → Storage → Disk controller for the installation, or install manually onto {}.",
            bus.label()
        ));
    }
    crate::cpus_fit(cfg)?;
    crate::memory_exists(cfg)?;
    crate::qemu_disk(cfg)?;
    if cfg.tpm && !guided {
        crate::tpm_for(cfg)?;
    }
    crate::secure_boot_available(cfg.secure_boot, cfg.architecture)?;
    super::live::nested_allowed(cfg)?;
    crate::cpu::check_cpu_model(cfg, crate::emulates(cfg), true)?;
    if !guided {
        check_cpu_placement(cfg)?;
    }
    // Off Linux, `qemu_disk` has checked the accelerator. What the saved settings ask for that this host
    // cannot give is refused here as `create` and `edit` refuse it. A manual installer start is told apart
    // by `unavailable_here`, which has the plan.
    if !cfg!(target_os = "linux") {
        crate::memory_free(cfg, crate::memory().available_mib)?;
        if cfg!(target_os = "macos") {
            preflight_coreaudio(guided, cfg, |tool| {
                tools::command(tool)
                    .args(["-audiodev", "help"])
                    .output()
                    .ok()
                    .map(|out| String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned())
            })?;
        }
        if guided {
            return Ok(());
        }
        return match unsupported(cfg).into_iter().find(|(setting, _)| *setting != "monitors") {
            Some((_, why)) => Err(why),
            None => Ok(()),
        };
    }
    match Host::probe().status {
        Status::Available { max_vcpus, .. } if usize::from(cfg.cpus) <= max_vcpus => {}
        Status::Available { max_vcpus, .. } => return Err(format!("KVM allows up to {max_vcpus} virtual CPUs")),
        Status::Unavailable { reason } => return Err(reason),
        _ => return Err("KVM unavailable".into()),
    }
    // A missing QEMU is reported by the launch itself.
    if let (true, false, Ok(out)) =
        (cfg.sound, guided, tools::command(Tool::QemuX86_64).args(["-audiodev", "help"]).output())
    {
        let server = std::env::var_os("PULSE_SERVER").is_some()
            || std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|dir| Path::new(&dir).join("pulse/native").exists());
        sound_backend(&String::from_utf8_lossy(&[out.stdout, out.stderr].concat()), server)?;
    }
    crate::memory_free(cfg, crate::memory().available_mib)
}

// The stats need the guest's driver. Polling costs the guest one small virtqueue message every five seconds.
const BALLOON: [&str; 2] = ["-device", "virtio-balloon-pci,id=balloon0,guest-stats-polling-interval=5"];
const BALLOON_PATH: &str = "/machine/peripheral/balloon0";

#[test]
fn a_guest_larger_than_available_host_memory_is_refused_unless_allowed() {
    let meminfo = "MemTotal:       16000000 kB\nMemFree:          100000 kB\nMemAvailable:    4194304 kB\n";
    let memory_fits = |cfg: &Definition, text: Option<&str>| {
        crate::memory_free(cfg, text.and_then(|text| crate::meminfo(text).available_mib))
    };
    let guest = |memory_mib, overcommit| Definition { memory_mib, overcommit, ..Default::default() };
    assert_eq!(memory_fits(&guest(4096, false), Some(meminfo)), Ok(()));
    let refused = memory_fits(&guest(4097, false), Some(meminfo)).unwrap_err();
    assert!(refused.contains("4097 MiB") && refused.contains("4096 MiB available"), "{refused}");
    assert_eq!(memory_fits(&guest(4097, true), Some(meminfo)), Ok(()));
    // Without a readable figure nothing is refused.
    assert_eq!(memory_fits(&guest(4097, false), None), Ok(()));
    assert_eq!(memory_fits(&guest(4097, false), Some("MemAvailable: lots\n")), Ok(()));
    assert_eq!(crate::meminfo(meminfo).total_mib, Some(15625));
}

// Playback-only keeps `in.voices=0` and uses `hda-output` so QEMU never opens a capture stream.
// Opt-in microphone switches to `hda-micro` with `in.voices=1`.
// PipeWire hosts serve the same PulseAudio socket through pipewire-pulse.
const SOUND_PLAYBACK: [&str; 4] = ["-device", "intel-hda", "-device", "hda-output,audiodev=sound"];
const SOUND_DUPLEX: [&str; 4] = ["-device", "intel-hda", "-device", "hda-micro,audiodev=sound"];

/// AC97 is a PCI device on the QEMU PC boards; the Arm board does not offer it.
pub fn ac97_supported(cfg: &Definition) -> Result<(), String> {
    if cfg.wants_ac97() && cfg.architecture.resolved() == Architecture::Aarch64 {
        return Err("AC97 needs an x86 or x86-64 QEMU disk guest. Choose Default in Settings → Sound → Sound model, or turn Sound off.".into());
    }
    Ok(())
}

/// AC97 has input pins, but host capture stays off (`in.voices=0`) unless `microphone` is opted in.
fn sound_devices(cfg: &Definition, guided: bool) -> Result<&'static [&'static str], String> {
    if !cfg.sound || guided {
        return Ok(&[]);
    }
    ac97_supported(cfg)?;
    Ok(if cfg.wants_ac97() {
        &["-device", "AC97,audiodev=sound"]
    } else if cfg.microphone {
        &SOUND_DUPLEX
    } else {
        &SOUND_PLAYBACK
    })
}

#[test]
fn only_an_enabled_pc_disk_sound_choice_adds_ac97() {
    use boxcraft_model::SoundModel;
    let mut pc = Definition { sound: true, architecture: Architecture::X86_64, ..Default::default() };
    assert_eq!(sound_devices(&pc, false).unwrap(), SOUND_PLAYBACK);
    pc.microphone = true;
    assert_eq!(sound_devices(&pc, false).unwrap(), SOUND_DUPLEX);
    pc.sound_model = SoundModel::Ac97;
    for arch in [Architecture::X86, Architecture::X86_64] {
        pc.architecture = arch;
        assert_eq!(sound_devices(&pc, false).unwrap(), ["-device", "AC97,audiodev=sound"]);
    }
    pc.architecture = Architecture::Aarch64;
    assert!(sound_devices(&pc, false).unwrap_err().contains("x86 or x86-64"));
    assert!(sound_devices(&pc, true).unwrap().is_empty());
    pc.sound = false;
    assert!(sound_devices(&pc, false).unwrap().is_empty());
}

/// QEMU's PulseAudio backend. Unless it is told the server, QEMU refuses to start when
/// `$XDG_RUNTIME_DIR/pulse/pid` is missing, as it is in a Flatpak sandbox, so `PULSE_SERVER` is passed on.
fn audiodev(server: Option<&str>, microphone: bool) -> String {
    let voices = u8::from(microphone);
    match server.filter(|server| !server.is_empty()) {
        Some(server) => format!("pa,id=sound,in.voices={voices},server={}", server.replace(',', ",,")),
        None => format!("pa,id=sound,in.voices={voices}"),
    }
}

#[test]
fn the_sound_server_of_the_environment_is_named_to_qemu() {
    assert_eq!(audiodev(None, false), "pa,id=sound,in.voices=0");
    assert_eq!(audiodev(Some(""), false), "pa,id=sound,in.voices=0");
    assert_eq!(audiodev(None, true), "pa,id=sound,in.voices=1");
    assert_eq!(
        audiodev(Some("unix:/run/flatpak/pulse/native"), false),
        "pa,id=sound,in.voices=0,server=unix:/run/flatpak/pulse/native"
    );
    assert_eq!(
        audiodev(Some("unix:/run/flatpak/pulse/native"), true),
        "pa,id=sound,in.voices=1,server=unix:/run/flatpak/pulse/native"
    );
    assert_eq!(audiodev(Some("a,b"), false), "pa,id=sound,in.voices=0,server=a,,b");
}

/// The `-audiodev` option of a QEMU disk boot: CoreAudio on a Mac and PulseAudio (or PipeWire's
/// PulseAudio socket) elsewhere. Capture stays off (`in.voices=0`) unless `microphone` is opted in.
fn sound_arg(server: Option<&str>, microphone: bool) -> String {
    sound_arg_for(cfg!(target_os = "macos"), server, microphone)
}

fn sound_arg_for(macos: bool, server: Option<&str>, microphone: bool) -> String {
    if macos { format!("coreaudio,id=sound,in.voices={}", u8::from(microphone)) } else { audiodev(server, microphone) }
}

fn preflight_coreaudio(
    guided: bool,
    cfg: &Definition,
    probe: impl FnOnce(Tool) -> Option<String>,
) -> Result<(), String> {
    if guided || !cfg.sound {
        return Ok(());
    }
    let tool = match cfg.architecture.resolved() {
        Architecture::Aarch64 => Tool::QemuAarch64,
        _ => Tool::QemuX86_64,
    };
    if let Some(drivers) = probe(tool) {
        coreaudio_backend(&drivers)?;
    }
    Ok(())
}

/// Why a guest with sound cannot start on Linux. `drivers` is the output of `qemu-system-x86_64 -audiodev help`.
fn sound_backend(drivers: &str, server: bool) -> Result<(), String> {
    if !drivers.lines().any(|line| line.trim() == "pa") {
        return Err("Sound is unavailable: this QEMU has no PulseAudio output. Install QEMU's PulseAudio audio module, or turn Sound off in Settings → Sound.".into());
    }
    if !server {
        return Err("Sound is unavailable: no PulseAudio or PipeWire sound server is running for this user. Start pipewire-pulse or PulseAudio, or turn Sound off in Settings → Sound.".into());
    }
    Ok(())
}

/// Why a guest with sound cannot start on a Mac. `drivers` is the output of `qemu-system-* -audiodev help`.
fn coreaudio_backend(drivers: &str) -> Result<(), String> {
    if !drivers.lines().any(|line| line.trim() == "coreaudio") {
        return Err("Sound is unavailable: this QEMU has no CoreAudio output. Install a QEMU built with CoreAudio, or turn Sound off in Settings → Sound.".into());
    }
    Ok(())
}

#[test]
fn sound_preflight_names_the_missing_backend() {
    let drivers = "Available audio drivers:\nnone\npa\npipewire\n";
    assert_eq!(sound_backend(drivers, true), Ok(()));
    assert!(sound_backend(drivers, false).unwrap_err().contains("sound server"));
    assert!(
        sound_backend("Available audio drivers:\nnone\nspa\nalsa\n", true).unwrap_err().contains("PulseAudio output")
    );
    assert_eq!(coreaudio_backend("Available audio drivers:\nnone\ncoreaudio\nwav\n"), Ok(()));
    assert!(coreaudio_backend("Available audio drivers:\nnone\nwav\n").unwrap_err().contains("CoreAudio output"));
    assert_eq!(sound_arg_for(true, Some("unix:/tmp/pulse"), false), "coreaudio,id=sound,in.voices=0");
    assert_eq!(sound_arg_for(true, Some("unix:/tmp/pulse"), true), "coreaudio,id=sound,in.voices=1");
    assert_eq!(sound_arg_for(false, None, false), "pa,id=sound,in.voices=0");
    assert_eq!(sound_arg_for(false, None, true), "pa,id=sound,in.voices=1");
    assert_eq!(sound_arg(None, false), sound_arg_for(cfg!(target_os = "macos"), None, false));
    assert_eq!(sound_arg(None, true), sound_arg_for(cfg!(target_os = "macos"), None, true));
    assert!(unsupported_microphone(false, false, true).is_some());
    assert!(unsupported_microphone(true, false, true).is_none());
    assert!(unsupported_microphone(false, true, true).is_none());
    assert!(unsupported_microphone(false, false, false).is_none());

    let arm_sound = Definition { architecture: Architecture::Aarch64, sound: true, ..Default::default() };
    let x86_sound = Definition { architecture: Architecture::X86_64, sound: true, ..Default::default() };
    assert_eq!(preflight_coreaudio(true, &arm_sound, |_| panic!("guided skips probe")), Ok(()));
    assert_eq!(preflight_coreaudio(false, &Definition::default(), |_| panic!("sound off skips probe")), Ok(()));
    assert_eq!(
        preflight_coreaudio(false, &arm_sound, |tool| {
            assert_eq!(tool, Tool::QemuAarch64);
            Some("none\ncoreaudio\n".into())
        }),
        Ok(())
    );
    assert!(
        preflight_coreaudio(false, &x86_sound, |tool| {
            assert_eq!(tool, Tool::QemuX86_64);
            Some("none\nwav\n".into())
        })
        .unwrap_err()
        .contains("CoreAudio output")
    );
    assert_eq!(preflight_coreaudio(false, &x86_sound, |_| None), Ok(()));
    assert!(unsupported_sound(false, false, true).unwrap().1.contains("Linux or macOS host"));
    assert!(unsupported_sound(false, true, true).is_none());
    assert!(unsupported_sound(true, false, true).is_none());
    assert!(unsupported_sound(false, false, false).is_none());
}

/// The resolved path of a floppy image. Only its size is read.
/// The line without the terminal control sequences in front of it. The Arm board's firmware clears
/// the screen on the serial port and ends no line, so a guest's first line there follows those.
fn after_escapes(mut line: &[u8]) -> &[u8] {
    while let Some(rest) = line.strip_prefix(b"\x1b[") {
        match rest.iter().position(|b| (0x40..=0x7e).contains(b)) {
            Some(end) => line = &rest[end + 1..],
            None => return line,
        }
    }
    line
}

fn floppy_image(path: &Path) -> Result<String, String> {
    let file = path.canonicalize().map_err(text)?;
    if !file.metadata().is_ok_and(|meta| meta.is_file() && boxcraft_model::FLOPPY_BYTES.contains(&meta.len())) {
        return Err("Choose a raw floppy image of a standard size, from 160 KB to 2.88 MB".into());
    }
    Ok(file.to_str().ok_or("Use UTF-8 paths")?.to_owned())
}

/// The driver disc of guided Windows setup on a PC: a USB drive, which Windows and its Setup read, as
/// its disc drives and disks can fill the IDE ports. It has no boot index, so firmware never tries it.
fn driver_drive(cmd: &mut Command, path: &Path) -> Result<(), String> {
    let mut disc = Command::new("");
    optical(&mut disc, path, 4, OpticalBus::Scsi { boot: 4, usb: true })?;
    for arg in disc.get_args() {
        cmd.arg(arg.to_string_lossy().trim_end_matches(",bootindex=4"));
    }
    Ok(())
}

/// Arm uses SCSI, or USB for a Windows installer without VirtIO drivers. A PC uses IDE or SATA.
enum OpticalBus {
    Pc,
    PcFirst { legacy: bool },
    Scsi { boot: u8, usb: bool },
}

fn optical(cmd: &mut Command, path: &Path, index: u8, bus: OpticalBus) -> Result<(), String> {
    let file = path.canonicalize().map_err(text)?;
    regular(&file).map_err(text)?;
    if !file.extension().is_some_and(|s| s.eq_ignore_ascii_case("iso")) {
        return Err("Choose an ISO image".into());
    }
    let name = file.to_str().ok_or("Use UTF-8 paths")?.replace(',', ",,");
    // Windows gives the resolved path a prefix QEMU does not take.
    let name = name.strip_prefix(r"\\?\").unwrap_or(&name);
    let lock = crate::portal_lock(name);
    let device = match bus {
        OpticalBus::Pc => None,
        OpticalBus::PcFirst { legacy } => {
            // The first optical drive occupies port 2 on Q35, or the secondary master on the legacy PC.
            let bus = if legacy { 1 } else { 2 };
            Some(format!("ide-cd,drive=optical{index},bus=ide.{bus},unit=0,bootindex=0"))
        }
        OpticalBus::Scsi { boot, usb: true } => {
            Some(format!("usb-storage,drive=optical{index},bus=pointer.0,removable=on,bootindex={boot}"))
        }
        OpticalBus::Scsi { boot, usb: false } => {
            Some(format!("scsi-cd,drive=optical{index},bus=scsi.0,bootindex={boot}"))
        }
    };
    if let Some(device) = device {
        cmd.arg("-drive")
            .arg(format!("if=none,id=optical{index},media=cdrom,readonly=on,format=raw,file={name}{lock}"))
            .arg("-device")
            .arg(device);
        return Ok(());
    }
    cmd.arg("-drive")
        .arg(format!("if=ide,index={index},id=optical{index},media=cdrom,readonly=on,format=raw,file={name}{lock}"));
    Ok(())
}

// It copies through a FIFO and a shell helper, which Windows lacks.
#[cfg(unix)]
pub mod capture;
pub mod log;
pub mod remote;
pub mod serial;
pub mod suspend;

#[derive(Clone, Copy)]
enum Backing<'a> {
    Disposable {
        system: &'a Path,
        data: &'a [PathBuf],
    },
    #[cfg(target_os = "linux")]
    LinkedRaw {
        /// Path QEMU opens (`/proc/self/fd/0` when launching with inherited stdin, or `canonical` in `preview_linked`).
        open: &'a Path,
        /// Canonical host path for Landlock read-only allowance and log redaction.
        canonical: &'a Path,
    },
}

pub fn start(plan: Boot<'_>) -> Result<LiveSession, String> {
    begin(plan, None, None, false, None)
}

/// Starts a linked-disk guest using an already-verified read-only file handle passed on QEMU's stdin
/// (`/proc/self/fd/0`). Passing the handle directly avoids TOCTOU path re-lookups and works under
/// Linux Landlock and Yama `ptrace_scope` restrictions that forbid reading `/proc/<parent>/fd`.
#[cfg(target_os = "linux")]
pub fn start_linked(plan: Boot<'_>, base: std::fs::File, canonical: &Path) -> Result<LiveSession, String> {
    if plan.key.is_some()
        || !plan.data.is_empty()
        || plan.setup.is_some()
        || plan.efi.is_some()
        || plan.optical.is_some()
        || plan.floppy.is_some()
        || plan.kernel.is_some()
        || !plan.devices.is_empty()
        || !plan.config.usb_devices.is_empty()
    {
        return Err("A linked disk can only boot on its own".into());
    }
    begin(plan, None, Some(Backing::LinkedRaw { open: Path::new("/proc/self/fd/0"), canonical }), false, Some(base))
}

/// Start an ordinary BIOS disk guest from its existing bridge or tap once.
pub fn start_pxe(plan: Boot<'_>) -> Result<LiveSession, String> {
    begin(plan, None, None, true, None)
}

/// Validate the PXE-specific constraints before the engine takes an automatic snapshot.
pub fn check_pxe(plan: &Boot<'_>) -> Result<(), String> {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
        || !matches!(plan.config.architecture.resolved(), Architecture::X86 | Architecture::X86_64)
        || plan.config.firmware != boxcraft_model::Firmware::Bios
    {
        return Err("PXE needs an x86 BIOS QEMU disk guest on a Linux x86-64 host".into());
    }
    if plan.config.network != Network::Bridged || network_card(plan.config).0 != "e1000" {
        return Err("PXE needs the e1000 network card on an existing bridge or tap with a trusted PXE server".into());
    }
    if plan.floppy.is_some() || plan.kernel.is_some() || plan.installer || plan.setup.is_some() {
        return Err(
            "Remove the floppy, clear any saved boot kernel and start without an installer to boot from PXE".into()
        );
    }
    Ok(())
}

fn disposable_notice(shares: &[Share]) -> &'static str {
    // A share the guest may write to is the one thing a disposable session still changes on this computer.
    if shares.iter().any(|share| !share.read_only) {
        "Disposable session: changes to the disks, the UEFI variables and the TPM are discarded when the guest stops. Shared folders the guest may write to still change on this computer."
    } else {
        "Disposable session: changes to the disks, the UEFI variables and the TPM are discarded when the guest stops."
    }
}

/// Start a QEMU disk guest against temporary per-run overlays (`plan.image`, `plan.data`, `plan.efi`)
/// backed read-only by `backing_image` and `backing_data`.
pub fn start_disposable<'a>(
    plan: Boot<'a>,
    backing_image: &'a Path,
    backing_data: &'a [PathBuf],
) -> Result<LiveSession, String> {
    let notice = disposable_notice(plan.shares);
    let mut session =
        begin(plan, None, Some(Backing::Disposable { system: backing_image, data: backing_data }), false, None)?;
    session.notice = Some(notice);
    Ok(session)
}

/// Start a suspended guest from its saved state. It gets the disc it was started with, whatever
/// `plan` names, and is refused when anything else about its hardware or its disk has changed.
/// Until the state is loaded and deleted the guest does not run, so a failure leaves both as they were.
pub fn resume(plan: Boot<'_>) -> Result<LiveSession, String> {
    let saved = suspend::Saved::load(plan.dir)?;
    let config = saved.launch.agent_kept(plan.config);
    let plan = Boot {
        config: &config,
        optical: saved.launch.optical.as_deref(),
        installer: saved.launch.installer,
        disc_prompt: saved.launch.disc_prompt,
        ..plan
    };
    begin(plan, Some(&saved), None, saved.launch.pxe, None)
}

fn begin<'a>(
    plan: Boot<'a>,
    saved: Option<&suspend::Saved>,
    backing: Option<Backing<'a>>,
    pxe: bool,
    stdin_file: Option<std::fs::File>,
) -> Result<LiveSession, String> {
    let (dir, cfg) = (plan.dir, plan.config);
    let mut known = vec![plan.image];
    known.extend(plan.data.iter().map(PathBuf::as_path));
    match backing {
        Some(Backing::Disposable { system, data }) => {
            known.push(system);
            known.extend(data.iter().map(PathBuf::as_path));
        }
        #[cfg(target_os = "linux")]
        Some(Backing::LinkedRaw { open, canonical }) => {
            known.push(open);
            known.push(canonical);
        }
        None => {}
    }
    known.extend(plan.optical);
    known.extend(plan.kernel);
    known.extend(plan.shares.iter().map(|share| Path::new(&share.path)));
    known.extend(plan.efi.iter().flat_map(|(code, vars)| [code.as_path(), vars.as_path()]));
    known.extend(plan.setup.iter().flat_map(|s| [s.kernel, s.initrd, s.seed, s.drivers]).flatten());
    if let Ok(run) = Instance::load(dir, plan.id) {
        log::note_stop(dir, &run);
    }
    let backing_note = match backing {
        Some(Backing::Disposable { .. }) => ", disposable overlay",
        #[cfg(target_os = "linux")]
        Some(Backing::LinkedRaw { .. }) => ", linked raw disk",
        None => "",
    };
    let summary = format!(
        "Start requested. {} CPUs, {} MiB, {:?} {:?}, {:?} network, {}{}{}.",
        cfg.cpus,
        cfg.memory_mib,
        cfg.architecture.resolved(),
        cfg.firmware,
        cfg.network,
        match plan.optical {
            Some(_) if plan.installer => "installer ISO attached",
            Some(_) => "saved ISO inserted",
            None => "no ISO",
        },
        match &plan.setup {
            Some(setup) if setup.online => ", guided setup with NAT and no port forwards",
            Some(_) => ", guided setup",
            None => "",
        },
        backing_note,
    );
    log::record(dir, &known, &summary);
    if saved.is_some() {
        log::record(dir, &known, "Resuming from the saved state.");
    }
    let result = launch(plan, &known, saved, backing, pxe, stdin_file);
    if let Err(error) = &result {
        log::record(dir, &known, &format!("Start failed. {error}"));
    }
    result
}

/// The QEMU that runs this machine on this host, its accelerator and its `-cpu` and `-smp` values:
/// KVM on Linux, the Windows Hypervisor Platform on Windows, and on an Apple silicon Mac Apple's
/// hypervisor for an Arm64 machine and software emulation for an x86 one.
fn accelerated(cfg: &Definition) -> Result<(Command, &'static str, String, String), String> {
    // A missing QEMU is reported by `preflight`, or by the launch itself.
    #[cfg(target_os = "windows")]
    let engine = {
        let (cpu, smp) = super::live::processor_args(cfg, crate::nested_virtualization().ok())?;
        let qemu = crate::windows::qemu().map_or_else(|_| Tool::QemuX86_64.name().into(), |found| found.path);
        Ok((Command::new(qemu), "whpx", cpu, smp))
    };
    #[cfg(target_os = "macos")]
    let engine = {
        // Apple Arm guests use the host CPU. Emulated x86-64 guests use the same model as a TCG live preview.
        let smp = match (cfg.processor.sockets, cfg.processor.threads) {
            (1, 1) => cfg.cpus.to_string(),
            (sockets, threads) => {
                format!("{},sockets={sockets},cores={},threads={threads}", cfg.cpus, cfg.cpus / (sockets * threads))
            }
        };
        match cfg.architecture.resolved() {
            Architecture::Aarch64 => {
                Ok((tools::command(Tool::QemuAarch64), "hvf", "host".into(), cfg.cpus.to_string()))
            }
            Architecture::X86 => Ok((tools::command(Tool::QemuX86_64), "tcg", "qemu32".into(), smp)),
            _ => {
                Ok((tools::command(Tool::QemuX86_64), "tcg", super::emulation::x86_64_cpu(&cfg.processor.model)?, smp))
            }
        }
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let engine = {
        let (cpu, smp) = super::live::processor_args(cfg, crate::nested_virtualization().ok())?;
        Ok((tools::command(Tool::QemuX86_64), "kvm", cpu, smp))
    };
    engine
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[test]
fn mac_qemu_disk_selects_the_saved_cpu_model_only_for_x86_64() {
    use boxcraft_model::{CpuModel, Processor};
    let args = |architecture, model| {
        let config =
            Definition { architecture, processor: Processor { model, ..Default::default() }, ..Default::default() };
        let (_, accel, cpu, _) = accelerated(&config).unwrap();
        (accel, cpu)
    };
    assert_eq!(args(Architecture::X86_64, CpuModel::Host), ("tcg", "max".into()));
    assert_eq!(args(Architecture::X86_64, CpuModel::Baseline), ("tcg", "Nehalem-v1,+nx".into()));
    assert_eq!(args(Architecture::X86, CpuModel::Baseline), ("tcg", "qemu32".into()));
    assert_eq!(args(Architecture::Aarch64, CpuModel::Baseline), ("hvf", "host".into()));
    let host_model = Definition {
        architecture: Architecture::X86_64,
        processor: Processor { model: CpuModel::HostModel, ..Default::default() },
        ..Default::default()
    };
    assert!(accelerated(&host_model).is_err());
}

fn unsupported_sound(linux: bool, macos: bool, sound: bool) -> Option<(&'static str, String)> {
    (sound && !linux && !macos).then(|| {
        (
            "sound",
            "Sound for a QEMU disk guest needs a Linux or macOS host so far. Turn Sound off in Settings → Sound."
                .into(),
        )
    })
}

fn unsupported_microphone(linux: bool, macos: bool, microphone: bool) -> Option<(&'static str, String)> {
    (microphone && !linux && !macos).then(|| {
        (
            "microphone",
            "Microphone input for a QEMU disk guest needs a Linux or macOS host so far. Turn Microphone off in Settings → Sound."
                .into(),
        )
    })
}

fn unsupported_priority(
    linux: bool,
    macos: bool,
    priority: boxcraft_model::CpuPriority,
) -> Option<(&'static str, String)> {
    (!priority.is_normal() && !linux && !macos).then(|| {
        (
            "cpu_priority",
            "CPU scheduling priority for a QEMU disk guest needs a Linux or macOS host so far. Set CPU scheduling priority to Normal in Settings → System."
                .into(),
        )
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn find_system_binary(name: &str) -> Option<PathBuf> {
    for dir in ["/usr/bin", "/bin"] {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    std::env::var_os("PATH")
        .and_then(|paths| std::env::split_paths(&paths).map(|dir| dir.join(name)).find(|candidate| candidate.is_file()))
}

/// Parse a kernel CPU list such as `0-511` or `0-3,6,256-300` without the 256-CPU affinity cap.
#[cfg(any(test, target_os = "linux"))]
fn parse_host_cpu_list(text: &str) -> Option<Vec<u16>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut cpus = std::collections::BTreeSet::new();
    for item in trimmed.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return None;
        }
        if let Some((start, end)) = item.split_once('-') {
            let start: u16 = start.trim().parse().ok()?;
            let end: u16 = end.trim().parse().ok()?;
            if start > end {
                return None;
            }
            for cpu in start..=end {
                cpus.insert(cpu);
            }
        } else {
            let cpu: u16 = item.parse().ok()?;
            cpus.insert(cpu);
        }
    }
    (!cpus.is_empty()).then(|| cpus.into_iter().collect())
}

#[cfg(any(test, target_os = "linux"))]
fn online_cpus_from(root: &Path) -> Option<Vec<u16>> {
    fs::read_to_string(root.join("sys/devices/system/cpu/online")).ok().and_then(|text| parse_host_cpu_list(&text))
}

#[cfg(any(test, target_os = "linux"))]
fn parse_cpus_allowed_list(status: &str) -> Option<Vec<u16>> {
    status.lines().find_map(|line| line.strip_prefix("Cpus_allowed_list:")).and_then(parse_host_cpu_list)
}

#[cfg(any(test, target_os = "linux"))]
fn allowed_cpus_from(root: &Path) -> Option<Vec<u16>> {
    fs::read_to_string(root.join("proc/self/status")).ok().and_then(|text| parse_cpus_allowed_list(&text))
}

#[cfg(any(test, target_os = "linux"))]
fn check_affinity_against(affinity: &[u16], online: &[u16]) -> Result<(), String> {
    if let Some(&missing) = affinity.iter().find(|cpu| !online.contains(cpu)) {
        return Err(format!(
            "Host CPU {missing} is not online on this computer (online CPUs: {}). Update Host CPU affinity in Settings → System.",
            boxcraft_model::format_cpu_affinity(online)
        ));
    }
    Ok(())
}

#[cfg(any(test, target_os = "linux"))]
fn check_affinity_allowed(affinity: &[u16], allowed: &[u16]) -> Result<(), String> {
    if let Some(&blocked) = affinity.iter().find(|cpu| !allowed.contains(cpu)) {
        return Err(format!(
            "Host CPU {blocked} is outside this process's allowed CPU set (allowed CPUs: {}). Update Host CPU affinity in Settings → System.",
            boxcraft_model::format_cpu_affinity(allowed)
        ));
    }
    Ok(())
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn check_cpu_placement_with(cfg: &Definition, root: &Path, has_bin: impl Fn(&str) -> bool) -> Result<(), String> {
    #[cfg(any(test, target_os = "linux"))]
    if cfg!(target_os = "linux") && !cfg.cpu_affinity.is_empty() {
        if let Some(online) = online_cpus_from(root) {
            check_affinity_against(&cfg.cpu_affinity, &online)?;
        }
        if let Some(allowed) = allowed_cpus_from(root) {
            check_affinity_allowed(&cfg.cpu_affinity, &allowed)?;
        }
        if !has_bin("taskset") {
            return Err(
                "Host CPU affinity requires `taskset` (util-linux), which was not found on this host. Install util-linux or clear Host CPU affinity."
                    .into(),
            );
        }
    }
    #[cfg(not(any(test, target_os = "linux")))]
    let _ = root;
    if !cfg.cpu_priority.is_normal() && !has_bin("nice") {
        return Err(
            "CPU scheduling priority requires `nice`, which was not found on this host. Set CPU scheduling priority to Normal."
                .into(),
        );
    }
    Ok(())
}

/// Check host support for saved CPU affinity and scheduling priority before starting QEMU.
pub fn check_cpu_placement(cfg: &Definition) -> Result<(), String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        check_cpu_placement_with(cfg, Path::new("/"), |name| find_system_binary(name).is_some())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = cfg;
        Ok(())
    }
}

/// Wrap `cmd` with unprivileged `nice` and/or `taskset` before `exec`, preserving working directory and env.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn build_cpu_placement_command(
    cmd: Command,
    nice_bin: Option<&Path>,
    taskset_bin: Option<&Path>,
    priority: boxcraft_model::CpuPriority,
    affinity: &[u16],
) -> Command {
    let want_nice = priority.nice_increment().zip(nice_bin);
    let want_taskset = (!affinity.is_empty()).then_some(taskset_bin).flatten();
    if want_nice.is_none() && want_taskset.is_none() {
        return cmd;
    }
    let mut wrapped = match (want_nice, want_taskset) {
        (Some((inc, nice)), Some(taskset)) => {
            let mut outer = Command::new(nice);
            outer
                .args(["-n", &inc.to_string()])
                .arg(taskset)
                .args(["-c", &boxcraft_model::format_cpu_affinity(affinity)])
                .arg(cmd.get_program())
                .args(cmd.get_args());
            outer
        }
        (Some((inc, nice)), None) => {
            let mut outer = Command::new(nice);
            outer.args(["-n", &inc.to_string()]).arg(cmd.get_program()).args(cmd.get_args());
            outer
        }
        (None, Some(taskset)) => {
            let mut outer = Command::new(taskset);
            outer
                .args(["-c", &boxcraft_model::format_cpu_affinity(affinity)])
                .arg(cmd.get_program())
                .args(cmd.get_args());
            outer
        }
        (None, None) => return cmd,
    };
    if let Some(dir) = cmd.get_current_dir() {
        wrapped.current_dir(dir);
    }
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => {
                wrapped.env(key, value);
            }
            None => {
                wrapped.env_remove(key);
            }
        }
    }
    wrapped
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn wrap_cpu_placement(cmd: Command, cfg: &Definition) -> Result<Command, String> {
    let nice_bin = if !cfg.cpu_priority.is_normal() {
        Some(find_system_binary("nice").ok_or_else(|| {
            "CPU scheduling priority requires `nice`, which was not found on this host. Set CPU scheduling priority to Normal."
                .to_owned()
        })?)
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let taskset_bin = if !cfg.cpu_affinity.is_empty() {
        Some(find_system_binary("taskset").ok_or_else(|| {
            "Host CPU affinity requires `taskset` (util-linux), which was not found on this host. Install util-linux or clear Host CPU affinity."
                .to_owned()
        })?)
    } else {
        None
    };
    #[cfg(not(target_os = "linux"))]
    let taskset_bin: Option<PathBuf> = None;
    Ok(build_cpu_placement_command(
        cmd,
        nice_bin.as_deref(),
        taskset_bin.as_deref(),
        cfg.cpu_priority,
        if cfg!(target_os = "linux") { &cfg.cpu_affinity } else { &[] },
    ))
}

#[cfg(test)]
#[test]
fn cpu_placement_checks_online_cpus_and_wraps_commands_without_losing_env_or_cwd() {
    use boxcraft_model::CpuPriority;

    assert_eq!(parse_host_cpu_list("0-3,6\n"), Some(vec![0, 1, 2, 3, 6]));
    assert_eq!(parse_host_cpu_list("0-511\n").unwrap().len(), 512);
    assert_eq!(parse_host_cpu_list(""), None);
    assert_eq!(parse_host_cpu_list("5-2"), None);
    assert_eq!(parse_cpus_allowed_list("Name:\tboxcraft\nCpus_allowed_list:\t0-1,4\n"), Some(vec![0, 1, 4]));

    let sysroot = tempfile::tempdir().unwrap();
    let cpu_dir = sysroot.path().join("sys/devices/system/cpu");
    fs::create_dir_all(&cpu_dir).unwrap();
    fs::write(cpu_dir.join("online"), "0-3,6,256-300\n").unwrap();
    let proc_dir = sysroot.path().join("proc/self");
    fs::create_dir_all(&proc_dir).unwrap();
    fs::write(proc_dir.join("status"), "Name:\tboxcraft\nCpus_allowed_list:\t0-2,300\n").unwrap();

    let online = online_cpus_from(sysroot.path()).unwrap();
    assert!(online.contains(&300));
    assert_eq!(allowed_cpus_from(sysroot.path()), Some(vec![0, 1, 2, 300]));
    assert!(check_affinity_against(&[0, 300], &online).is_ok());
    let err = check_affinity_against(&[0, 7], &[0, 1, 2, 3]).unwrap_err();
    assert!(err.contains("Host CPU 7") && err.contains("0-3"), "{err}");
    let cpuset_err = check_affinity_allowed(&[0, 3], &[0, 1, 2, 300]).unwrap_err();
    assert!(cpuset_err.contains("Host CPU 3") && cpuset_err.contains("allowed CPU set"), "{cpuset_err}");

    assert!(unsupported_priority(false, false, CpuPriority::Low).is_some());
    assert!(unsupported_priority(true, false, CpuPriority::Idle).is_none());
    assert!(unsupported_priority(false, true, CpuPriority::Low).is_none());

    let mut base = Command::new("/usr/bin/qemu-system-x86_64");
    base.args(["-smp", "2"]).current_dir("/tmp").env("BOXCRAFT_TEST", "1").env_remove("BOXCRAFT_REMOVED");
    let wrapped = build_cpu_placement_command(
        base,
        Some(Path::new("/usr/bin/nice")),
        Some(Path::new("/usr/bin/taskset")),
        CpuPriority::Low,
        &[0, 1],
    );
    assert_eq!(wrapped.get_program(), "/usr/bin/nice");
    let args: Vec<_> = wrapped.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(args, ["-n", "10", "/usr/bin/taskset", "-c", "0-1", "/usr/bin/qemu-system-x86_64", "-smp", "2"]);
    assert_eq!(wrapped.get_current_dir(), Some(Path::new("/tmp")));
    assert!(wrapped.get_envs().any(|(k, v)| k == "BOXCRAFT_TEST" && v == Some(std::ffi::OsStr::new("1"))));
    assert!(wrapped.get_envs().any(|(k, v)| k == "BOXCRAFT_REMOVED" && v.is_none()));

    // Nice-only and taskset-only wrapper arms.
    let nice_only = build_cpu_placement_command(
        Command::new("/usr/bin/qemu-system-x86_64"),
        Some(Path::new("/usr/bin/nice")),
        None,
        CpuPriority::Idle,
        &[],
    );
    assert_eq!(nice_only.get_program(), "/usr/bin/nice");
    let nice_args: Vec<_> = nice_only.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(nice_args, ["-n", "19", "/usr/bin/qemu-system-x86_64"]);

    let pin_only = build_cpu_placement_command(
        Command::new("/usr/bin/qemu-system-x86_64"),
        None,
        Some(Path::new("/usr/bin/taskset")),
        CpuPriority::Normal,
        &[0, 2],
    );
    assert_eq!(pin_only.get_program(), "/usr/bin/taskset");
    let pin_args: Vec<_> = pin_only.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(pin_args, ["-c", "0,2", "/usr/bin/qemu-system-x86_64"]);

    let mut plain = Command::new("/usr/bin/qemu-system-x86_64");
    plain.arg("-smp").arg("2");
    let unchanged = build_cpu_placement_command(plain, None, None, CpuPriority::Normal, &[]);
    assert_eq!(unchanged.get_program(), "/usr/bin/qemu-system-x86_64");

    // Empty sysroot does not fabricate fake CPU IDs from cpu_count().
    let empty_root = tempfile::tempdir().unwrap();
    assert_eq!(online_cpus_from(empty_root.path()), None);
    assert_eq!(allowed_cpus_from(empty_root.path()), None);

    // Synthetic placement preflight checks (independent of test-host CPU count).
    assert!(check_cpu_placement(&Definition::default()).is_ok());
    let low_only = Definition { cpu_priority: CpuPriority::Low, ..Default::default() };
    assert!(check_cpu_placement_with(&low_only, sysroot.path(), |_| false).unwrap_err().contains("`nice`"));
    assert!(check_cpu_placement_with(&low_only, sysroot.path(), |b| b == "nice").is_ok());
    #[cfg(target_os = "linux")]
    {
        assert!(find_system_binary("no-such-boxcraft-binary-xyz").is_none());
        let offline = Definition { cpu_affinity: vec![7], ..Default::default() };
        assert!(check_cpu_placement_with(&offline, sysroot.path(), |_| true).unwrap_err().contains("Host CPU 7"));
        let outside_cpuset = Definition { cpu_affinity: vec![3], ..Default::default() };
        assert!(
            check_cpu_placement_with(&outside_cpuset, sysroot.path(), |_| true)
                .unwrap_err()
                .contains("allowed CPU set")
        );
        let valid_high = Definition { cpu_affinity: vec![300], ..Default::default() };
        assert!(check_cpu_placement_with(&valid_high, sysroot.path(), |_| false).unwrap_err().contains("`taskset`"));
        assert!(check_cpu_placement_with(&valid_high, sysroot.path(), |b| b == "taskset").is_ok());
        let good_pin = Definition { cpu_priority: CpuPriority::Low, cpu_affinity: vec![0], ..Default::default() };
        if find_system_binary("nice").is_some() && find_system_binary("taskset").is_some() {
            let wrapped = wrap_cpu_placement(Command::new("/usr/bin/qemu-system-x86_64"), &good_pin).unwrap();
            assert!(wrapped.get_program().to_string_lossy().ends_with("nice"));
        }
        let plain_wrapped =
            wrap_cpu_placement(Command::new("/usr/bin/qemu-system-x86_64"), &Definition::default()).unwrap();
        assert_eq!(plain_wrapped.get_program(), "/usr/bin/qemu-system-x86_64");
    }
}

/// The saved settings a start from a QEMU disk refuses on this host, each with the member of the definition
/// it is about and the reason. `create`, `edit` and the raw configuration refuse them with the same reason
/// before they are saved, and every start refuses them again. What a start finds missing on the host,
/// such as swtpm, is not here: installing it fixes the start.
pub fn unsupported(cfg: &Definition) -> Vec<(&'static str, String)> {
    let mut refused = Vec::new();
    if cfg.watchdog && cfg.architecture.resolved() == Architecture::Aarch64 {
        refused.push(("watchdog", boxcraft_model::Invalid::WatchdogArchitecture.to_string()));
    }
    if cfg.machine_type != boxcraft_model::MachineType::Auto && cfg.architecture.resolved() == Architecture::Aarch64 {
        refused.push((
            "machine_type",
            "Machine type i440FX or Q35 is for x86-64 QEMU disk guests. Leave Machine type on Automatic for an Arm64 machine."
                .into(),
        ));
    }
    if let Err(why) = crate::cpu::check_cpu_model(cfg, crate::emulates(cfg), false) {
        refused.push(("processor.model", why));
    }
    if cfg.tpm
        && let Err(why) = crate::tpm_offered(cfg.architecture)
    {
        refused.push(("tpm", why));
    }
    if let Err(why) = ac97_supported(cfg) {
        refused.push(("sound_model", why));
    }
    if cfg!(target_os = "linux") {
        return refused;
    }
    // Sound, microphone and CPU scheduling priority have no checked backend on Windows QEMU yet.
    if let Some(entry) = unsupported_sound(false, cfg!(target_os = "macos"), cfg.sound) {
        refused.push(entry);
    }
    if let Some(entry) = unsupported_microphone(false, cfg!(target_os = "macos"), cfg.microphone) {
        refused.push(entry);
    }
    if let Some(entry) = unsupported_priority(false, cfg!(target_os = "macos"), cfg.cpu_priority) {
        refused.push(entry);
    }
    let linux_only = [
        (cfg.monitors == 2 && super::live::display_device(cfg) == "virtio-vga", "monitors", "A second monitor"),
        (!cfg.cpu_affinity.is_empty(), "cpu_affinity", "Host CPU affinity"),
        // A Mac's QEMU relays it over the display connection as on Linux. QEMU for Windows is untried.
        (!cfg.clipboard.is_off() && !cfg!(target_os = "macos"), "clipboard", "Clipboard sharing"),
        (cfg.balloon, "balloon", "The memory balloon"),
        // QEMU's VNC server listens on a Mac too. QEMU for Windows has not been checked.
        (cfg.remote_display.is_some() && !cfg!(target_os = "macos"), "remote_display", "The remote display"),
        // A Mac has the FIFO and the Unix socket the port writes to. QEMU for Windows has not been checked.
        (cfg.serial != Default::default() && !cfg!(target_os = "macos"), "serial", "A serial port"),
        // QEMU's multicast socket binds the group address; XNU refuses sendto() from it with EADDRNOTAVAIL.
        (cfg.network == Network::Internal, "network", "The Internal network"),
        (cfg.network_delay_ms > 0, "network_delay_ms", "A network delay"),
    ];
    refused.extend(
        linux_only
            .into_iter()
            .filter(|(wanted, ..)| *wanted)
            .map(|(_, setting, what)| (setting, linux_only_here(what))),
    );
    refused
}

fn linux_only_here(what: &str) -> String {
    format!(
        "{what} for a QEMU disk guest {} a Linux x86-64 host so far. Turn it off in this machine's settings to start it here.",
        if what == SHARES { "need" } else { "needs" }
    )
}

/// What a QEMU disk guest has on Linux only so far. Each is refused by name instead of being left out.
/// QEMU for macOS serves 9p folders as it does on Linux. QEMU for Windows has no such backend.
fn unavailable_here(plan: &Boot<'_>, run: &Instance) -> Result<(), String> {
    let cfg = plan.config;
    let guided = plan.setup.is_some();
    let refused = [
        (plan.key.is_some(), "Disk encryption"),
        (!plan.shares.is_empty() && !guided && cfg!(not(target_os = "macos")), SHARES),
        (!plan.devices.is_empty(), "Device passthrough"),
        // A Mac has the PC's floppy controller. QEMU for Windows has not been checked.
        (run.floppy && !cfg!(target_os = "macos"), "A floppy drive"),
        // Guided setup starts without most saved settings. These it keeps.
        (guided && wants_tpm(plan) && crate::tpm_for(cfg).is_err(), "A TPM"),
        (
            !guided
                && cfg.network == Network::Named
                && plan.virtual_network.is_some_and(|n| n.mode == boxcraft_model::VirtualNetworkMode::Internal),
            "An Internal virtual network",
        ),
        (guided && run.network && cfg.network == Network::Internal, "The Internal network"),
        (guided && cfg.network_delay_ms > 0, "A network delay"),
        // Guided setup here is on the Arm board: Windows from its disc, or Linux from the installer's
        // kernel. Windows boots no kernel handed to QEMU.
        (
            plan.setup.as_ref().is_some_and(|setup| {
                cfg.architecture.resolved() != Architecture::Aarch64 || (windows_arm(cfg) && setup.kernel.is_some())
            }),
            "Guided setup",
        ),
    ];
    if let Some((_, what)) = refused.iter().find(|(wanted, _)| *wanted) {
        return Err(linux_only_here(what));
    }
    if guided {
        return Ok(());
    }
    // The saved settings, as `create` and `edit` check them. A manual installer start shows one monitor.
    match unsupported(cfg).into_iter().find(|(setting, _)| *setting != "monitors" || two_monitors(plan)) {
        Some((_, why)) => Err(why),
        None => Ok(()),
    }
}

const SHARES: &str = "Shared folders";

/// Windows on Arm has drivers for NVMe and USB storage and none for VirtIO until the user adds them.
fn windows_arm(cfg: &Definition) -> bool {
    cfg.architecture.resolved() == Architecture::Aarch64 && cfg.guest.starts_with("Windows")
}

/// Where a QEMU disk guest finds its disks. The Arm board has no IDE or SATA ports, so there the board and
/// the guest decide and the saved disk controller is not read. The arguments and the configuration page
/// both ask here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiskBus {
    /// Windows brings an NVMe driver and none for VirtIO, so its Setup would find no disk.
    Nvme,
    VirtioBlock,
    Sata,
    Ide,
}

impl DiskBus {
    pub fn of(cfg: &Definition) -> Self {
        if windows_arm(cfg) {
            Self::Nvme
        } else if cfg.architecture.resolved() == Architecture::Aarch64 {
            Self::VirtioBlock
        } else if cfg.architecture.resolved() == Architecture::X86 {
            Self::Ide
        } else {
            match cfg.disk_controller {
                DiskController::Virtio => Self::VirtioBlock,
                DiskController::Nvme => Self::Nvme,
                DiskController::Ide => Self::Ide,
                DiskController::Sata => {
                    if cfg.legacy_pc() {
                        Self::Ide
                    } else {
                        Self::Sata
                    }
                }
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Nvme => "NVMe",
            Self::VirtioBlock => "VirtIO block",
            Self::Sata => "SATA",
            Self::Ide => "IDE",
        }
    }

    /// The device of the system disk. A disc that boots once comes before it on the Arm board. On the PC
    /// a VirtIO or NVMe disk has a fixed PCI slot, and when it is to boot first it is named to the firmware,
    /// so that OVMF tries it before the network once a change of controller has put its entry last. A start
    /// that boots a floppy or an installer first leaves the order to `-boot`, as a SATA disk does.
    fn system(self, pc: bool, first: bool, explicit_order: bool, serial: Option<&str>) -> String {
        let index = if first || explicit_order { ",bootindex=1" } else { "" };
        let addr = slot::SYSTEM_DISK;
        let nvme_serial = serial.unwrap_or("boxcraft-system");
        let other_serial = serial.map_or_else(String::new, |value| format!(",serial={value}"));
        match (self, pc) {
            (Self::Nvme, false) => format!("nvme,drive=system,serial={nvme_serial},bootindex=1"),
            (Self::VirtioBlock, false) => format!("virtio-blk-pci,drive=system,bootindex=1{other_serial}"),
            (Self::Nvme, true) => format!("nvme,drive=system,serial={nvme_serial},addr={addr:#04x}{index}"),
            (Self::VirtioBlock, true) => format!("{VIRTIO_BLOCK},drive=system,addr={addr:#04x}{index}{other_serial}"),
            (Self::Sata | Self::Ide, _) => {
                let index = if explicit_order { index } else { "" };
                format!("ide-hd,bus=ide.0,unit=0,drive=system{other_serial}{index}")
            }
        }
    }

    /// The device of data disk `index`, on the PC in the drive slot `(bus, unit)`, or for VirtIO and NVMe in
    /// the PCI slot after the system disk's.
    fn data(self, index: usize, (bus, unit): (u8, u8), pc: bool) -> String {
        let (addr, virtio) = match pc {
            true => (format!(",addr={:#04x}", usize::from(slot::SYSTEM_DISK) + 1 + index), VIRTIO_BLOCK),
            false => (String::new(), "virtio-blk-pci"),
        };
        match self {
            Self::Nvme => format!("nvme,drive=data{index},serial=boxcraft-data{index}{addr}"),
            Self::VirtioBlock => format!("{virtio},drive=data{index}{addr}"),
            Self::Sata | Self::Ide => format!("ide-hd,bus=ide.{bus},unit={unit},drive=data{index}"),
        }
    }
}

/// The PCI slots on bus 0 of the devices BoxCraft gives a fixed address, so that turning another device on or
/// off never moves them: some guests find a device by its slot. Every other device takes the lowest free slot
/// in the order of the arguments, as QEMU gives it, which is how machines saved before kept their layout.
/// Nothing that takes a free slot comes before them in the arguments and reaches slot 4: the display and the
/// agent's serial controller take at most slots 1 to 3.
pub mod slot {
    /// The random number generator, ahead of every other device.
    pub const RNG: u8 = 0x04;
    /// A VirtIO or NVMe system disk on the PC. Its data disks follow in the next three slots.
    pub const SYSTEM_DISK: u8 = 0x05;
    /// The opt-in guest watchdog, away from the low addresses used for automatic assignment.
    pub const WATCHDOG: u8 = 0x1e;
}

// The VirtIO devices added since the PC got a fixed layout are VirtIO 1.0 only, with the device IDs the
// standard gives them. A guest whose driver knows only those, as small systems' drivers often do, finds them,
// and so do every Linux since 4.0, Windows with its VirtIO drivers and OVMF. A guest that knows
// only the older transitional IDs does not, and keeps SATA. The Arm board's disks are as they always were.
const VIRTIO_BLOCK: &str = "virtio-blk-pci-non-transitional";

/// The random number generator: VirtIO entropy from the host's /dev/urandom, which never blocks. QEMU for
/// Windows has no such file and reads the system's generator instead.
fn rng_args() -> [String; 4] {
    let backend = if cfg!(windows) { "rng-builtin,id=rng0" } else { "rng-random,id=rng0,filename=/dev/urandom" };
    let device = format!("virtio-rng-pci-non-transitional,rng=rng0,addr={:#04x}", slot::RNG);
    ["-object".into(), backend.into(), "-device".into(), device]
}

/// The network card of a QEMU disk guest as (QEMU device, name for people). The Arm board's guests bring a
/// VirtIO network driver, not always one for the PC's e1000, so there the saved network card is not read.
/// Windows on Arm brings neither, nor one for e1000e, igb or the USB adapter, which it takes for a serial
/// port: it has a network only after its VirtIO driver is installed.
pub fn network_card(cfg: &Definition) -> (&'static str, &'static str) {
    if cfg.architecture.resolved() == Architecture::Aarch64 {
        ("virtio-net-pci", "VirtIO")
    } else {
        (cfg.network_card.device(), cfg.network_card.label())
    }
}

/// Whether a QEMU disk guest on this host gets the saved CPU model, nesting and sockets.
pub fn processor_read(cfg: &Definition) -> (bool, bool, bool) {
    let mac = cfg!(target_os = "macos");
    let arch = cfg.architecture.resolved();
    (!mac || arch == Architecture::X86_64, !mac, !(mac && arch == Architecture::Aarch64))
}

/// A setting that a QEMU disk guest has on a Linux x86-64 host only so far. Off Linux, a start from disk is
/// refused while the definition asks for one, by `unavailable_here` or by `preflight`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinuxOnly {
    SecondMonitor,
    Tpm,
    Clipboard,
    Balloon,
    RemoteDisplay,
    Serial,
    InternalNetwork,
    NetworkDelay,
    Sound,
    Microphone,
    SecureBoot,
    CpuAffinity,
    CpuPriority,
}

impl LinuxOnly {
    pub const ALL: [Self; 13] = [
        Self::SecondMonitor,
        Self::Tpm,
        Self::Clipboard,
        Self::Balloon,
        Self::RemoteDisplay,
        Self::Serial,
        Self::InternalNetwork,
        Self::NetworkDelay,
        Self::Sound,
        Self::Microphone,
        Self::SecureBoot,
        Self::CpuAffinity,
        Self::CpuPriority,
    ];

    /// Its name at the start of a refusal.
    pub fn name(self) -> &'static str {
        match self {
            Self::SecondMonitor => "A second monitor",
            Self::Tpm => "A TPM",
            Self::Clipboard => "Clipboard sharing",
            Self::Balloon => "The memory balloon",
            Self::RemoteDisplay => "The remote display",
            Self::Serial => "A serial port",
            Self::InternalNetwork => "The Internal network",
            Self::NetworkDelay => "A network delay",
            Self::Sound => "Sound",
            Self::Microphone => "Microphone input",
            Self::SecureBoot => "Secure Boot",
            Self::CpuAffinity => "Host CPU affinity",
            Self::CpuPriority => "CPU scheduling priority",
        }
    }

    /// The member of the machine's JSON definition that asks for it.
    pub fn key(self) -> &'static str {
        match self {
            Self::SecondMonitor => "config.monitors",
            Self::Tpm => "config.tpm",
            Self::Clipboard => "config.clipboard",
            Self::Balloon => "config.balloon",
            Self::RemoteDisplay => "config.remote_display",
            Self::Serial => "config.serial",
            Self::InternalNetwork => "config.network",
            Self::NetworkDelay => "config.network_delay_ms",
            Self::Sound => "config.sound",
            Self::Microphone => "config.microphone",
            Self::SecureBoot => "config.secure_boot",
            Self::CpuAffinity => "config.cpu_affinity",
            Self::CpuPriority => "config.cpu_priority",
        }
    }

    /// Whether this host could give a QEMU disk guest of this definition the feature at all: a start that
    /// asks for it is not refused by `unsupported`, the list `create`, `edit` and `start` share. An Arm64
    /// guest on a Mac gets a TPM from swtpm and Secure Boot from an Arm Secure Boot build when one is
    /// installed, and a Mac's QEMU shares the clipboard as Linux does.
    pub fn offered(self, cfg: &Definition) -> bool {
        match self {
            _ if cfg!(target_os = "linux") => true,
            Self::Tpm => crate::tpm_for(cfg).is_ok(),
            // An Arm64 guest on an Apple silicon Mac, with an Arm Secure Boot build installed.
            Self::SecureBoot => [boxcraft_model::SecureBoot::Capable, boxcraft_model::SecureBoot::Enforcing]
                .into_iter()
                .any(|mode| crate::secure_boot_available(mode, cfg.architecture).is_ok()),
            _ => {
                let member = self.key().trim_start_matches("config.");
                !unsupported(&self.asking(cfg)).iter().any(|(setting, _)| *setting == member)
            }
        }
    }

    /// The definition with this feature asked for, and the rest as saved.
    fn asking(self, cfg: &Definition) -> Definition {
        let mut asking = cfg.clone();
        match self {
            Self::SecondMonitor => {
                asking.monitors = 2;
                asking.display = boxcraft_model::DisplayAdapter::Virtio;
            }
            Self::Tpm => asking.tpm = true,
            Self::Clipboard => asking.clipboard.to_guest = true,
            Self::Balloon => asking.balloon = true,
            Self::RemoteDisplay if asking.remote_display.is_none() => {
                asking.remote_display = Some(boxcraft_model::RemoteDisplay { port: 5901, address: None });
            }
            Self::Serial if asking.serial == Default::default() => asking.serial = boxcraft_model::Serial::Log,
            Self::InternalNetwork => asking.network = Network::Internal,
            Self::NetworkDelay if asking.network_delay_ms == 0 => asking.network_delay_ms = 20,
            Self::Sound => asking.sound = true,
            Self::Microphone => {
                asking.sound = true;
                asking.microphone = true;
            }
            Self::CpuAffinity if asking.cpu_affinity.is_empty() => asking.cpu_affinity = vec![0],
            Self::CpuPriority if asking.cpu_priority.is_normal() => {
                asking.cpu_priority = boxcraft_model::CpuPriority::Low;
            }
            _ => {}
        }
        asking
    }

    /// Whether the saved definition asks for it.
    pub fn asked(self, cfg: &Definition) -> bool {
        match self {
            Self::SecondMonitor => second_monitor(cfg),
            Self::Tpm => cfg.tpm,
            Self::Clipboard => !cfg.clipboard.is_off(),
            Self::Balloon => cfg.balloon,
            Self::RemoteDisplay => cfg.remote_display.is_some(),
            Self::Serial => cfg.serial != Default::default(),
            Self::InternalNetwork => cfg.network == Network::Internal,
            Self::NetworkDelay => cfg.network_delay_ms > 0,
            Self::Sound => cfg.sound,
            Self::Microphone => cfg.microphone,
            Self::SecureBoot => !cfg.secure_boot.is_off(),
            Self::CpuAffinity => !cfg.cpu_affinity.is_empty(),
            Self::CpuPriority => !cfg.cpu_priority.is_normal(),
        }
    }
}

/// The QEMU invocation for a plan. Building it starts nothing and writes nothing.
#[cfg(test)]
fn command(plan: &Boot<'_>, run: &Instance) -> Result<Command, String> {
    command_with_backing_and_usb(plan, run, None, false, &[])
}

fn command_with_backing_and_usb(
    plan: &Boot<'_>,
    run: &Instance,
    backing: Option<Backing<'_>>,
    pxe: bool,
    attached_usb: &[AttachedUsb],
) -> Result<Command, String> {
    let cfg = plan.config;
    let arm = cfg.architecture.resolved() == Architecture::Aarch64;
    let windows_arm = windows_arm(cfg);
    let (mut cmd, accel, cpu, smp) = accelerated(cfg)?;
    // A 3D display draws offscreen on a host GPU and still reaches the console over the display socket.
    let gl = crate::gl::launch_args(cfg)?;
    let mut machine = String::from(match (arm, cfg.legacy_pc(), cfg.secure_boot.is_off()) {
        (true, ..) => "virt",
        (false, true, _) => "pc",
        (false, false, true) => "q35",
        // A Secure Boot build keeps its variables behind system management mode.
        (false, false, false) => "q35,smm=on",
    });
    if gl.as_ref().is_some_and(|gl| gl.memory.is_some()) {
        machine.push_str(&format!(",memory-backend={}", crate::gl::MEMORY_ID));
    }
    // A disk boot gets the closed remote display, ahead of BoxCraft's own display: QEMU's
    // display-update acts on the display created first. Guided setup never has one.
    if plan.setup.is_none() {
        cmd.args(remote::ARGS);
    }
    let legacy = cfg.architecture.resolved() == Architecture::X86;
    // The legacy PC has the IDE ports. A 64-bit guest that asks for IDE gets it with its own processor and pointer.
    let ide = cfg.legacy_pc();
    cmd.current_dir(plan.dir).args(["-no-user-config", "-nodefaults"]);
    // Ahead of every device that takes a free slot, so its own slot is never taken.
    if cfg.rng {
        cmd.args(rng_args());
    }
    if cfg.watchdog && plan.setup.is_none() && !plan.installer {
        if arm {
            return Err(boxcraft_model::Invalid::WatchdogArchitecture.to_string());
        }
        if cfg.guest_reset != boxcraft_model::GuestReset::Restart {
            return Err(boxcraft_model::Invalid::WatchdogReset.to_string());
        }
        cmd.arg("-device").arg(format!("i6300esb,addr={:#04x}", slot::WATCHDOG));
        cmd.args(["-action", "watchdog=reset"]);
    }
    // A detached QEMU is a forked process that never ran exec. Saving the state of Apple's interrupt
    // controller there first uses a system class, which the Objective-C runtime answers by ending the
    // process unless this is set. Without it a suspend to disk would cut the guest's power.
    #[cfg(target_os = "macos")]
    cmd.env("OBJC_DISABLE_INITIALIZE_FORK_SAFETY", "YES");
    // QEMU for Windows cannot detach. There it stays a child of the client that started it.
    #[cfg(unix)]
    cmd.arg("-daemonize");
    cmd.arg("-pidfile").arg(plan.dir.join("qemu.pid")).args([
        "-name",
        &run.name(),
        "-uuid",
        &plan.id.to_string(),
        "-accel",
        accel,
        "-machine",
        &machine,
        "-cpu",
        &cpu,
        "-smp",
        &smp,
        "-m",
        &format!("{}M", cfg.memory_mib),
        "-display",
        gl.as_ref().map_or("none", |gl| gl.display.as_str()),
        "-device",
        &match (arm, two_monitors(plan), &gl) {
            (_, _, Some(gl)) => gl.device.clone(),
            // Windows Setup brings no VirtIO graphics driver. Guided setup adds it for the starts from disk.
            (true, ..) if plan.setup.is_some() && cfg.guest.starts_with("Windows") => "ramfb".to_owned(),
            (true, ..) => super::emulation::arm_display_arg(cfg),
            (false, true, _) => match cfg.vram_mib {
                Some(mib) => format!("{TWO_HEADS},max_hostmem={mib}M"),
                None => TWO_HEADS.to_owned(),
            },
            (false, false, _) => super::live::display_device_arg(cfg),
        },
        "-qmp",
        "unix:monitor,server=on,wait=off",
        "-qmp",
        "unix:commands,server=on,wait=off",
        "-vnc",
        "unix:display",
    ]);
    if let Some(memory) = gl.as_ref().and_then(|gl| gl.memory.as_deref()) {
        cmd.args(["-object", memory]);
    }
    // The clipboard port sits on the agent's controller, so a guest that shares the clipboard keeps the channel.
    if cfg.agent_channel() || !run.clipboard.is_off() {
        cmd.args(AGENT);
    }
    // A floppy or an installer retains its existing one-shot behavior. A normal x86 boot with an
    // explicit order uses indices for both devices, including on firmware that ignores legacy order.
    let optical_first = !pxe
        && !arm
        && !run.floppy
        && !plan.installer
        && plan.setup.is_none()
        && plan.optical.is_some()
        && cfg.boot_order == BootOrder::Optical;
    if !arm {
        let order = match (run.floppy, plan.optical.is_some() && plan.installer) {
            // A floppy in the drive boots first and falls through to disk when ejected.
            (true, _) => "order=ac",
            (false, true) => "order=c,once=d",
            (false, false) if pxe => "order=c,once=n",
            (false, false) => "order=c",
        };
        let menu = if !plan.installer && plan.setup.is_none() && cfg.boot_menu == boxcraft_model::BootMenu::Hide {
            "off"
        } else {
            "on"
        };
        cmd.arg("-boot").arg(if optical_first { format!("menu={menu}") } else { format!("{order},menu={menu}") });
    }
    // QEMU locks the image against a second writer, except on Windows, where it cannot: there the
    // client that started the guest keeps the disk's lease for as long as QEMU runs.
    let file = |image: &Path| -> Result<Value, String> {
        let mut file = json!({"driver":"file","filename":image.to_str().ok_or("Use UTF-8 disk paths")?});
        if cfg!(unix) {
            file["locking"] = json!("on");
        }
        Ok(file)
    };
    let backing_node = |base: &Path| -> Result<Value, String> {
        Ok(json!({"driver":"qcow2","read-only":true,"backing":null,"file":file(base)?}))
    };
    let system_backing = match backing {
        Some(Backing::Disposable { system, .. }) => backing_node(system)?,
        #[cfg(target_os = "linux")]
        Some(Backing::LinkedRaw { open, .. }) => json!({"driver":"raw","read-only":true,"file":file(open)?}),
        None => Value::Null,
    };
    let mut system = json!({"driver":"qcow2","node-name":"system","backing":system_backing,"file":file(plan.image)?});
    if plan.key.is_some() {
        // The arguments only name the secret. `launch` writes the passphrase to standard input.
        cmd.args(["-object", "secret,id=disk-key,file=/dev/stdin"]);
        system["encrypt"] = json!({"format":"luks","key-secret":"disk-key"});
    }
    let bus = DiskBus::of(cfg);
    let (pc, first) = (!arm, !(pxe || run.floppy || plan.optical.is_some() && plan.installer));
    let disk_serial = cfg.checked_disk_serial().map_err(text)?;
    cmd.arg("-blockdev").arg(system.to_string()).arg("-device").arg(bus.system(pc, first, optical_first, disk_serial));
    // Q35 has six one-drive ports and the optical drives use ports 2 and 3. A legacy PC has two
    // two-drive IDE channels, and the optical drives fill the second. VirtIO and NVMe use PCI slots.
    let slots: &[(u8, u8)] = if bus == DiskBus::Ide { &[(0, 1)] } else { &[(1, 0), (4, 0), (5, 0)] };
    if plan.data.len() > slots.len() {
        return Err("This machine has more data disks than free drive slots".into());
    }
    if let Some(Backing::Disposable { data: base_data, .. }) = backing
        && base_data.len() != plan.data.len()
    {
        return Err("Disposable data disk overlays do not match attached data disks".into());
    }
    for (index, (image, &slot)) in plan.data.iter().zip(slots).enumerate() {
        let data_backing = match backing {
            Some(Backing::Disposable { data: base_data, .. }) => backing_node(&base_data[index])?,
            _ => Value::Null,
        };
        cmd.arg("-blockdev")
            .arg(
                json!({"driver":"qcow2","node-name":format!("data{index}"),"backing":data_backing,"file":file(image)?})
                    .to_string(),
            )
            .arg("-device")
            .arg(bus.data(index, slot, pc));
    }
    if arm {
        cmd.args(["-device", "qemu-xhci,id=pointer", "-device", "usb-kbd,bus=pointer.0"]);
        cmd.args(["-device", "usb-tablet,bus=pointer.0", "-device", "virtio-scsi-pci,id=scsi"]);
    } else {
        cmd.args(crate::tablet(legacy));
    }
    if let Some((code, vars)) = plan.efi {
        if !arm && !cfg.secure_boot.is_off() {
            // With this the guest can write the variables flash only from system management mode,
            // which is the firmware. QEMU's firmware descriptor format asks for it with requires-smm.
            // Arm has no such mode: its Secure Boot builds keep the variables in ordinary flash.
            cmd.args(["-global", "driver=cfi.pflash01,property=secure,value=on"]);
        }
        cmd.arg("-drive").arg(crate::pflash(0, code, "readonly=on")?);
        // The private variables file is always raw. A guest can write it, so its format is never probed.
        cmd.arg("-drive").arg(format!(
            "if=pflash,unit=1,format=raw,readonly=off,file={}",
            vars.to_str().ok_or("Use UTF-8 paths")?.replace(',', ",,")
        ));
    }
    if let Some(path) = plan.optical {
        let bus = if arm {
            OpticalBus::Scsi { boot: if plan.installer { 0 } else { 2 }, usb: windows_arm }
        } else if optical_first {
            OpticalBus::PcFirst { legacy: ide }
        } else {
            OpticalBus::Pc
        };
        optical(&mut cmd, path, 2, bus)?;
    }
    // QEMU's own default is base=utc, so an untouched machine keeps the arguments it always had.
    if cfg.clock == Clock::Local {
        cmd.args(["-rtc", "base=localtime"]);
    }
    if let Some((path, writable)) = plan.floppy.filter(|_| run.floppy) {
        let image = floppy_image(path)?;
        cmd.arg("-drive").arg(format!(
            "if=floppy,index=0,id=floppy0,format=raw,readonly={},file={}{}",
            if writable { "off" } else { "on" },
            image.replace(',', ",,"),
            crate::portal_lock(&image)
        ));
    }
    if two_monitors(plan) {
        cmd.args(["-vnc", "unix:display2,display=video0,head=1"]);
    }
    if !run.clipboard.is_off() {
        cmd.args(VDAGENT);
    }
    if wants_tpm(plan) {
        cmd.args(tpm_args(arm));
    }
    let sound = sound_devices(cfg, plan.setup.is_some())?;
    if !sound.is_empty() {
        cmd.arg("-audiodev").arg(sound_arg(std::env::var("PULSE_SERVER").ok().as_deref(), cfg.microphone)).args(sound);
    }
    if run.balloon {
        cmd.args(BALLOON);
    }
    let mut uses_bridge_helper = false;
    if run.network {
        let netdev = match (plan.setup.is_some(), cfg.network) {
            (true, _) => nat(&[], false)?,
            (false, Network::Internal) => internal(plan.dir.parent().unwrap_or(plan.dir)),
            (false, Network::Nat) => nat(plan.forwards, false)?,
            (false, Network::HostOnly) => nat(plan.forwards, true)?,
            (false, Network::Bridged) => bridged(cfg)?,
            (false, Network::Named) => named_network(plan)?,
            (false, Network::Disconnected) => return Err("A disconnected guest has no network adapter".into()),
        };
        uses_bridge_helper = netdev.starts_with("bridge,");
        let (model, _) = network_card(cfg);
        cmd.args(["-netdev", &netdev, "-device"])
            .arg(format!("{model},id=nic0,netdev=nat0,mac={}", super::live::mac(run.id)));
        if plan.setup.is_none() && cfg.network_delay_ms > 0 {
            cmd.arg("-object").arg(delay(cfg.network_delay_ms).to_string());
        }
    } else {
        cmd.args(["-nic", "none"]);
    }
    // `-sandbox on` sets PR_SET_NO_NEW_PRIVS, which prevents QEMU from running setuid
    // `qemu-bridge-helper`; skip seccomp only for bridge-helper networking (TAP keeps it).
    if !uses_bridge_helper
        && let Some(sandbox) = crate::sandbox::args(cmd.get_program(), true, plan.devices.gpu.is_some())
    {
        cmd.args(sandbox);
    }
    if plan.setup.is_none() {
        cmd.args(serial::args(serial_port(plan)));
        for (index, share) in plan.shares.iter().enumerate() {
            cmd.arg("-virtfs").arg(virtfs(share, index)?);
        }
    }
    // Guided setup decides for itself whether an installer needs to reboot.
    if !plan.setup.as_ref().map_or_else(
        || plan.installer || cfg.guest_reset == boxcraft_model::GuestReset::Restart,
        |setup| setup.restarts,
    ) {
        cmd.arg("-no-reboot");
    }
    if let Some(kernel) = plan.kernel.filter(|_| !plan.installer && plan.setup.is_none()) {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
            || cfg.architecture.resolved() != Architecture::X86_64
            || cfg.firmware != Firmware::Bios
            || cfg.secure_boot != boxcraft_model::SecureBoot::Off
        {
            return Err("Direct kernel boot needs an x86-64 QEMU disk guest with BIOS on Linux x86-64.".into());
        }
        if !kernel.is_absolute() || !kernel.metadata().is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
            return Err(format!("{} is not an existing nonempty regular kernel file", kernel.display()));
        }
        cmd.arg("-kernel").arg(kernel);
    }
    if let Some(setup) = &plan.setup {
        if let Some(seed) = setup.seed {
            // The answer disc is never booted. On the Arm board it comes after the installer and the disk.
            optical(
                &mut cmd,
                seed,
                3,
                if arm { OpticalBus::Scsi { boot: 3, usb: windows_arm } } else { OpticalBus::Pc },
            )?;
        }
        if let Some(drivers) = setup.drivers {
            if arm && !windows_arm {
                return Err("A driver disc is attached only for Windows.".into());
            }
            if arm {
                optical(&mut cmd, drivers, 4, OpticalBus::Scsi { boot: 4, usb: true })?;
                // Windows reports the end of setup here once the disc's VirtIO serial driver is in it.
                if !cmd.get_args().any(|arg| arg == "virtio-serial-pci") {
                    cmd.args(["-device", "virtio-serial-pci"]);
                }
                cmd.args(["-chardev", &format!("file,id=installport,path={INSTALL_PORT_LOG}")]);
                cmd.args(["-device", &format!("virtserialport,chardev=installport,name={INSTALL_PORT}")]);
            } else {
                driver_drive(&mut cmd, drivers)?;
            }
        }
        cmd.args(["-serial", "file:install.log"]);
        if let (Some(kernel), Some(initrd)) = (setup.kernel, setup.initrd) {
            cmd.arg("-kernel").arg(kernel).arg("-initrd").arg(initrd).args(["-append", setup.append]);
        }
    } else {
        if !attached_usb.is_empty() {
            let usb_bus = if !arm && legacy {
                cmd.args(["-device", "qemu-xhci,id=usb"]);
                "usb.0"
            } else {
                "pointer.0"
            };
            for dev in attached_usb {
                cmd.args(["-device", &usb_host_device_arg(usb_bus, dev)]);
            }
        }
        if plan.devices.gpu.is_some() {
            let gpu_only = Passthrough { gpu: plan.devices.gpu.clone(), ..Default::default() };
            gpu_only.validate(&crate::devices())?;
            crate::devices::locked_memory_fits(Path::new("/"), cfg.memory_mib)?;
            add_devices(&mut cmd, &gpu_only)?;
        }
    }
    Ok(cmd)
}

/// The arguments `start` would pass for the saved definition, without installer media or
/// passthrough devices. The session token in `-name` is new on every start, so it is a placeholder.
pub fn preview(plan: &Boot<'_>) -> Result<Vec<String>, String> {
    preview_with_backing(plan, None)
}

/// The arguments `start_linked` would pass for a linked raw disk, using `canonical` in place of the
/// runtime `/proc/<pid>/fd/<n>` descriptor. Nothing is launched.
#[cfg(target_os = "linux")]
pub fn preview_linked(plan: &Boot<'_>, canonical: &Path) -> Result<Vec<String>, String> {
    preview_with_backing(plan, Some(Backing::LinkedRaw { open: canonical, canonical }))
}

fn preview_with_backing(plan: &Boot<'_>, backing: Option<Backing<'_>>) -> Result<Vec<String>, String> {
    let run = unstarted(plan);
    let cmd = command_with_backing_and_usb(plan, &run, backing, false, &[])?;
    let token = run.name();
    Ok(std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|arg| arg.to_string_lossy().replace(&token, "BoxCraft-SESSION"))
        .collect())
}

/// Whether `start` would refuse this plan of a saved machine before it runs QEMU. Nothing is created or started.
pub fn check(plan: &Boot<'_>) -> Result<(), String> {
    preflight(plan.config, false)?;
    let run = unstarted(plan);
    if !cfg!(target_os = "linux") {
        unavailable_here(plan, &run)?;
    }
    let (attached_usb, _) =
        resolve_boot_usb(plan, &crate::devices(), cfg!(all(target_os = "linux", target_arch = "x86_64")))?;
    command_with_backing_and_usb(plan, &run, None, false, &attached_usb)?;
    let checks_forwards = match plan.config.network {
        Network::Nat | Network::HostOnly => true,
        Network::Named => plan.virtual_network.is_some_and(|n| n.mode != boxcraft_model::VirtualNetworkMode::Internal),
        _ => false,
    };
    if run.network && checks_forwards {
        check_forward_ports(plan.forwards)?;
    }
    Ok(())
}

/// The session `plan` would start, without a token of its own.
fn unstarted(plan: &Boot<'_>) -> Instance {
    Instance {
        dir: plan.dir.into(),
        token: MachineId::nil(),
        id: plan.id,
        guided: false,
        optical: false,
        floppy: plan.floppy.is_some(),
        network: wants_network(plan.config, None),
        clipboard: plan.config.clipboard,
        live: false,
        disposable: false,
        emulated: false,
        balloon: plan.config.balloon,
        confined: false,
        usb_bus: "pointer.0".into(),
    }
}

#[cfg(target_os = "linux")]
#[cfg(test)]
fn managed_fs_policy(plan: &Boot<'_>, run: &Instance, cmd: &Command) -> Option<crate::sandbox::FsPolicy> {
    managed_fs_policy_with_backing(plan, run, cmd, None)
}

#[cfg(target_os = "linux")]
fn managed_fs_policy_with_backing(
    plan: &Boot<'_>,
    run: &Instance,
    cmd: &Command,
    backing: Option<Backing<'_>>,
) -> Option<crate::sandbox::FsPolicy> {
    let cfg = plan.config;
    let uses_bridge_helper = cmd.get_args().any(|arg| arg.to_str().is_some_and(|text| text.starts_with("bridge,")));
    let tap_bridged = run.network && plan.setup.is_none() && cfg.network == Network::Bridged && !uses_bridge_helper;
    let has_passthrough = !plan.devices.is_empty() || (!cfg.usb_devices.is_empty() && plan.setup.is_none());
    if !crate::sandbox::managed_fs_eligible(
        uses_bridge_helper,
        run.floppy,
        has_passthrough,
        cfg.sound && plan.setup.is_none(),
        cfg.display.is_3d(),
    ) {
        return None;
    }
    let mut setup_files: Vec<&Path> = Vec::new();
    if let Some(setup) = &plan.setup {
        setup_files.extend(setup.seed);
        setup_files.extend(setup.drivers);
        setup_files.extend(setup.kernel);
        setup_files.extend(setup.initrd);
    } else if !plan.installer {
        setup_files.extend(plan.kernel);
    }
    if let Some(Backing::LinkedRaw { canonical, .. }) = backing {
        setup_files.push(canonical);
    }
    let data_paths: Vec<&Path> = plan.data.iter().map(PathBuf::as_path).collect();
    Some(crate::sandbox::FsPolicy::for_managed(
        Path::new(cmd.get_program()),
        plan.dir,
        plan.image,
        &data_paths,
        plan.efi.map(|(code, vars)| (code.as_path(), vars.as_path())),
        plan.optical,
        if plan.setup.is_none() { plan.shares } else { &[] },
        &setup_files,
        tap_bridged,
    ))
}

fn launch(
    plan: Boot<'_>,
    known: &[&Path],
    saved: Option<&suspend::Saved>,
    backing: Option<Backing<'_>>,
    pxe: bool,
    stdin_file: Option<std::fs::File>,
) -> Result<LiveSession, String> {
    if pxe {
        check_pxe(&plan)?;
    }
    let cfg = plan.config;
    preflight(cfg, plan.setup.is_some())?;
    if Instance::load(plan.dir, plan.id).is_ok_and(|run| run.running()) {
        return Err("This machine is already running. Reconnect to its console.".into());
    }
    let (attached_usb, mut usb_warnings) = if saved.is_some() && plan.devices.usb.is_none() {
        // A suspended guest cannot have boot-time USB passthrough, so keep saved hardware unchanged on resume.
        let warnings = if !cfg.usb_devices.is_empty() {
            vec![
                "Resumed from saved state without saved USB passthrough devices; attach them live or restart the guest to use them."
                    .into(),
            ]
        } else {
            Vec::new()
        };
        (Vec::new(), warnings)
    } else {
        resolve_boot_usb(&plan, &crate::devices(), cfg!(all(target_os = "linux", target_arch = "x86_64")))?
    };
    let arm = cfg.architecture.resolved() == Architecture::Aarch64;
    let legacy = cfg.architecture.resolved() == Architecture::X86;
    let usb_bus = if !arm && legacy && !attached_usb.is_empty() { "usb.0" } else { "pointer.0" };
    let run = Instance {
        dir: plan.dir.into(),
        token: MachineId::new_v4(),
        id: plan.id,
        guided: plan.setup.is_some(),
        optical: plan.optical.is_some(),
        floppy: plan.floppy.is_some() && plan.setup.is_none(),
        network: wants_network(cfg, plan.setup.as_ref()),
        clipboard: if plan.setup.is_some() { Clipboard::default() } else { cfg.clipboard },
        live: false,
        disposable: matches!(backing, Some(Backing::Disposable { .. })),
        // An x86 disk guest on an Apple silicon Mac. Saved with the session, so a client that reconnects says so too.
        emulated: crate::emulates(cfg),
        balloon: cfg.balloon && plan.setup.is_none(),
        confined: false,
        usb_bus: usb_bus.into(),
    };
    if !cfg!(target_os = "linux") {
        unavailable_here(&plan, &run)?;
    }
    let mut cmd = command_with_backing_and_usb(&plan, &run, backing, pxe, &attached_usb)?;
    let record = suspend::Launch::new(&plan, &run, &cmd, pxe);
    if let Some(saved) = saved {
        saved.fits(&record, &suspend::written(plan.image, plan.data, plan.efi))?;
        cmd.args(suspend::INCOMING);
    }
    if run.guided {
        checked_path(plan.dir, INSTALL_LOG, false).map_err(text)?;
        checked_path(plan.dir, INSTALL_PORT_LOG, false).map_err(text)?;
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    crate::vnc_probe::require(cmd.get_program())?;
    #[cfg(target_os = "linux")]
    let (cmd, confined) = match managed_fs_policy_with_backing(&plan, &run, &cmd, backing) {
        Some(policy) => (crate::sandbox::wrap_command(cmd, &policy, Some(plan.dir))?, true),
        None => (cmd, false),
    };
    #[cfg(not(target_os = "linux"))]
    let confined = false;
    let run = Instance { confined, ..run };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut cmd = if !run.guided { wrap_cpu_placement(cmd, cfg)? } else { cmd };
    let _guard = register(&run)?;
    let serial_pipe = if run.guided { None } else { serial::prepare(plan.dir, serial_port(&plan))? };
    if wants_tpm(&plan) {
        start_tpm_in(plan.dir, if run.disposable { DISPOSABLE_TPM_STATE } else { TPM_STATE })?;
    }
    #[cfg(windows)]
    let output = owned(&mut cmd, &run);
    #[cfg(unix)]
    let output = match (plan.key, stdin_file) {
        (None, Some(file)) => cmd.stdin(Stdio::from(file)).output(),
        (None, None) => cmd.stdin(Stdio::null()).output(),
        (Some(key), _) => {
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().and_then(|mut child| {
                if let Some(mut pipe) = child.stdin.take() {
                    // A QEMU that failed early has closed the pipe. Its exit status reports that.
                    let _ = pipe.write_all(key.as_bytes());
                }
                child.wait_with_output()
            })
        }
    }
    .map_err(|e| format!("Cannot start QEMU ({e})"));
    #[cfg(windows)]
    let _ = (plan.key, stdin_file);
    if !output.as_ref().is_ok_and(|output| output.status.success()) {
        // swtpm leaves when its only client does. Without QEMU, be that client.
        drop(socket(plan.dir, TPM_SOCKET));
    }
    let output = output?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        if error.contains("Invalid password") {
            return Err("Wrong passphrase. The machine was not started.".into());
        }
        if let Some(taken) = taken_port(&error, plan.forwards) {
            return Err(taken);
        }
        return Err(format!("QEMU startup failed. {}", error.trim().chars().take(550).collect::<String>()));
    }
    // Once detached, QEMU closes stderr, so only its startup messages can be kept.
    let warnings = String::from_utf8_lossy(&output.stderr);
    log::record(plan.dir, known, &format!("QEMU started. {}", warnings.trim()));
    for warning in &usb_warnings {
        log::record(plan.dir, known, warning);
    }
    if let Err(err) = write_usb_state(plan.dir, &attached_usb)
        && !attached_usb.is_empty()
    {
        let warning =
            format!("Could not record startup USB attachment state ({err}); live USB list may be incomplete.");
        log::record(plan.dir, known, &warning);
        usb_warnings.push(warning);
    }
    record.record(plan.dir);
    if let Some(saved) = saved
        && let Err(error) = saved.restore(&run)
    {
        // This QEMU holds the guest stopped. Never leave it behind to be taken for a running guest.
        let _ = run.quit();
        for _ in 0..200 {
            if !run.running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        return Err(error);
    }
    if let Some(pipe) = serial_pipe
        && let Err(error) = serial::drain(plan.dir, pipe)
    {
        log::record(plan.dir, known, &format!("The serial log is not being written. {error}"));
    }
    let mut session = run.attach().map_err(|err| format!("Guest launched. Reconnect to the console. {err}"))?;
    session.warnings = usb_warnings;
    Ok(session)
}

/// Start QEMU as a child that ends with this process, however this process ends, and wait until it
/// answers on its sockets. QEMU for Windows cannot detach, so the result stands in for the detached
/// start's: QEMU's messages so far, and failure when it stopped first.
#[cfg(windows)]
fn owned(cmd: &mut Command, run: &Instance) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt;
    // A pipe nobody reads would stop QEMU once it fills, so its messages go to a file.
    let messages = checked_path(&run.dir, "qemu.err", false).map_err(text)?;
    let log = File::create(&messages).map_err(text)?;
    let mut child = cmd
        .creation_flags(crate::windows::CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .map_err(|e| format!("Cannot start QEMU ({e})"))?;
    if let Err(e) = crate::windows::job(&child).map(std::mem::forget) {
        let _ = child.kill();
        return Err(format!("Cannot tie QEMU to this process ({e})"));
    }
    let mut status = None;
    for _ in 0..1500 {
        status = child.try_wait().map_err(text)?;
        if status.is_some() || run.running() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let stderr = fs::read(&messages).unwrap_or_default();
    match status {
        // `running` answered, so QEMU has its sockets. An exit code of 0 marks the start as good.
        None if run.running() => {
            Ok(std::process::Output { status: ExitStatus::from_raw(0), stdout: Vec::new(), stderr })
        }
        None => {
            let _ = child.kill();
            Err("QEMU did not open its control sockets within 30 seconds".into())
        }
        Some(status) => Ok(std::process::Output { status, stdout: Vec::new(), stderr }),
    }
}

/// The private socket of the second monitor, beside `display` in the machine folder.
const SECOND_DISPLAY: &str = "display2";
const TWO_HEADS: &str = "virtio-vga,id=video0,max_outputs=2";

/// A second monitor is for a disk boot on the VirtIO adapter. Guided setup and a start from the installer
/// disc keep one: an installer mirrors its picture, and the pointer mapping assumes an extended desktop.
#[test]
fn every_linux_only_setting_the_definition_asks_for_is_refused_off_linux_under_its_name() {
    use boxcraft_model::{Clipboard, RemoteDisplay, Serial};
    let (dir, devices) = (Path::new("/nonexistent"), Passthrough::default());
    let x86 = || Definition { architecture: Architecture::X86_64, ..Default::default() };
    let asking = [
        (
            LinuxOnly::SecondMonitor,
            Definition { monitors: 2, display: boxcraft_model::DisplayAdapter::Virtio, ..x86() },
        ),
        (
            LinuxOnly::Clipboard,
            Definition { clipboard: Clipboard { to_guest: true, to_host: false, automatic: false }, ..x86() },
        ),
        (LinuxOnly::Balloon, Definition { balloon: true, ..x86() }),
        (
            LinuxOnly::RemoteDisplay,
            Definition { remote_display: Some(RemoteDisplay { port: 5901, address: None }), ..x86() },
        ),
        (LinuxOnly::Serial, Definition { serial: Serial::Log, ..x86() }),
        (LinuxOnly::Sound, Definition { sound: true, ..x86() }),
        (LinuxOnly::InternalNetwork, Definition { network: Network::Internal, ..x86() }),
        (LinuxOnly::NetworkDelay, Definition { network_delay_ms: 20, ..x86() }),
    ];
    for (feature, config) in &asking {
        let plan = Boot {
            id: MachineId::nil(),
            config,
            dir,
            image: dir,
            data: &[],
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &devices,
            optical: None,
            installer: false,
            kernel: None,
            setup: None,
            key: None,
            floppy: None,
            disc_prompt: false,
            virtual_network: None,
        };
        let run = Instance {
            dir: dir.into(),
            token: MachineId::nil(),
            id: MachineId::nil(),
            guided: false,
            optical: false,
            floppy: false,
            network: wants_network(config, None),
            clipboard: config.clipboard,
            live: false,
            disposable: false,
            emulated: false,
            balloon: config.balloon,
            confined: false,
            usb_bus: "pointer.0".into(),
        };
        assert!(feature.asked(config) && !feature.asked(&x86()), "{feature:?}");
        // What this host offers, such as the clipboard on a Mac, starts. The rest is refused by name.
        if feature.offered(config) {
            assert_eq!(unavailable_here(&plan, &run), Ok(()), "{feature:?}");
            continue;
        }
        let refusal = unavailable_here(&plan, &run).unwrap_err();
        assert!(refusal.starts_with(feature.name()), "{feature:?}: {refusal}");
    }
    // The untouched machine asks for nothing and starts.
    assert!(LinuxOnly::ALL.iter().all(|feature| !feature.asked(&x86())));
    // The Arm board gives its guests VirtIO or NVMe whatever the PC's settings say.
    let arm =
        |guest: &str| Definition { architecture: Architecture::Aarch64, guest: guest.into(), ..Default::default() };
    assert_eq!((DiskBus::of(&arm("Alpine")), DiskBus::of(&arm("Windows 11"))), (DiskBus::VirtioBlock, DiskBus::Nvme));
    assert_eq!(DiskBus::of(&x86()).label(), x86().disk_controller.label());
    assert_ne!(network_card(&arm("Alpine")).1, arm("Alpine").network_card.label());
    assert_eq!(network_card(&x86()), (x86().network_card.device(), x86().network_card.label()));
}

/// Whether the definition asks for a second screen: two monitors on the VirtIO adapter, which has the heads.
fn second_monitor(cfg: &Definition) -> bool {
    cfg.monitors == 2 && super::live::display_device(cfg) == "virtio-vga"
}

fn two_monitors(plan: &Boot<'_>) -> bool {
    second_monitor(plan.config) && plan.setup.is_none() && !(plan.installer && plan.optical.is_some())
}

// The definitions here take this computer's architecture and check the PC's devices.
#[cfg(target_arch = "x86_64")]
#[test]
fn a_second_monitor_gets_its_own_private_socket_on_a_disk_boot_only() {
    let (dir, devices) = (Path::new("/nonexistent"), Passthrough::default());
    let two = Definition { monitors: 2, ..Default::default() };
    let boot = |config, setup| Boot {
        id: MachineId::nil(),
        config,
        dir,
        image: dir,
        data: &[],
        forwards: &[],
        shares: &[],
        efi: None,
        devices: &devices,
        optical: None,
        installer: false,
        disc_prompt: false,
        kernel: None,
        setup,
        key: None,
        floppy: None,
        virtual_network: None,
    };
    let args = preview(&boot(&two, None)).unwrap();
    let has = |a: &str, b: &str| args.windows(2).any(|pair| pair[0] == a && pair[1] == b);
    assert!(has("-device", TWO_HEADS) && has("-vnc", "unix:display"), "{args:?}");
    assert!(has("-vnc", "unix:display2,display=video0,head=1") && !args.iter().any(|arg| arg.contains("tcp")));
    // An untouched machine starts with the arguments it always had.
    let plain = Definition::default();
    let one = preview(&boot(&plain, None)).unwrap();
    assert!(!one.iter().any(|arg| arg.contains("display2") || arg.contains("max_outputs")), "{one:?}");
    let disc = Some(Path::new("/nonexistent.iso"));
    assert!(two_monitors(&Boot { optical: disc, ..boot(&two, None) }));
    assert!(!two_monitors(&Boot { optical: disc, installer: true, ..boot(&two, None) }));
    let setup = Setup {
        kernel: None,
        initrd: None,
        restarts: true,
        append: "",
        seed: None,
        drivers: None,
        online: false,
        tpm: false,
    };
    assert!(!two_monitors(&boot(&two, Some(setup))));
    let vga = Definition { display: boxcraft_model::DisplayAdapter::Vga, ..two.clone() };
    assert!(!two_monitors(&boot(&vga, None)));
    assert!(checked_path(dir, SECOND_DISPLAY, true).is_ok());
}

/// Off Linux a 3D display is refused before QEMU is built, with the reason, never started as 2D.
#[cfg(not(target_os = "linux"))]
#[test]
fn a_3d_display_is_refused_off_linux_instead_of_starting_without_it() {
    for display in [boxcraft_model::DisplayAdapter::Virgl, boxcraft_model::DisplayAdapter::Venus] {
        let config = Definition { name: "GL".into(), display, ..Default::default() };
        let (dir, devices) = (Path::new("/nonexistent"), Passthrough::default());
        let plan = Boot {
            id: MachineId::nil(),
            config: &config,
            dir,
            image: dir,
            data: &[],
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &devices,
            optical: None,
            installer: false,
            kernel: None,
            setup: None,
            key: None,
            floppy: None,
            disc_prompt: false,
            virtual_network: None,
        };
        let refused = preview(&plan).unwrap_err();
        assert!(refused.contains("Linux host") && refused.contains("Choose VirtIO"), "{refused}");
    }
}

// QEMU relays clipboard text between its display server and a spice-vdagent in the guest over
// one more port on the guest agent's controller. Without that agent the port stays closed.
// The guest agent answers only when the guest runs qemu-guest-agent. A system with no driver for the
// controller asks for one, so a machine can leave the channel out.
const AGENT: [&str; 6] = [
    "-device",
    "virtio-serial-pci",
    "-chardev",
    "socket,id=agent,path=agent,server=on,wait=off",
    "-device",
    "virtserialport,chardev=agent,name=org.qemu.guest_agent.0",
];

const VDAGENT: [&str; 4] = [
    "-chardev",
    "qemu-vdagent,id=vdagent,name=vdagent,clipboard=on,mouse=off",
    "-device",
    "virtserialport,chardev=vdagent,name=com.redhat.spice.0",
];

/// The folder in a machine directory where swtpm keeps the TPM's keys and counters.
pub const TPM_STATE: &str = "tpm";
const DISPOSABLE_TPM_STATE: &str = "disposable-tpm";
const TPM_SOCKET: &str = "tpm.sock";
// QEMU hands swtpm the data channel over this control socket, so nothing else listens.
/// The PC has the TPM on its ISA bus. The Arm board has none, so its TPM is a platform device. That
/// one goes without the physical presence interface, a 1 KiB memory window the firmware would use
/// for a request to clear the TPM: Apple's hypervisor maps whole 16 KiB pages only, and QEMU 11.2
/// stops at start with it.
fn tpm_args(arm: bool) -> [&'static str; 6] {
    let device = if arm { "tpm-tis-device,tpmdev=tpm0,ppi=off" } else { "tpm-tis,tpmdev=tpm0" };
    ["-chardev", "socket,id=tpm,path=tpm.sock", "-tpmdev", "emulator,id=tpm0,chardev=tpm", "-device", device]
}

/// Guided setup runs without the TPM, like shares and the clipboard, unless its installer checks for
/// one. The first disk boot adds it.
fn wants_tpm(plan: &Boot<'_>) -> bool {
    plan.config.tpm && plan.setup.as_ref().is_none_or(|setup| setup.tpm)
}

#[cfg(windows)]
fn start_tpm_in(_: &Path, _: &str) -> Result<(), String> {
    crate::tpm_available()
}

#[cfg(all(unix, test))]
fn start_tpm(dir: &Path) -> Result<(), String> {
    start_tpm_in(dir, TPM_STATE)
}

/// Run swtpm in the machine folder on a private control socket. It creates its state on first
/// use, locks it, and exits when QEMU closes the socket. The caller holds the startup lease.
#[cfg(unix)]
fn start_tpm_in(dir: &Path, state_dir: &str) -> Result<(), String> {
    let state = dir.join(state_dir);
    match fs::DirBuilder::new().mode(0o700).create(&state) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(text(e)),
        _ => {}
    }
    let md = state.symlink_metadata().map_err(text)?;
    if !md.is_dir() || md.uid() != dir.metadata().map_err(text)?.uid() || md.mode() & 0o077 != 0 {
        return Err("Unexpected TPM state entry. Check the machine directory.".into());
    }
    let swtpm_path = tools::find(Tool::Swtpm).ok_or_else(crate::no_swtpm)?.path;
    // Relative paths: swtpm keeps this working directory, and its options split on commas.
    let mut cmd = Command::new(&swtpm_path);
    cmd.current_dir(dir)
        .args(["socket", "--tpm2", "--daemon", "--tpmstate"])
        .arg(format!("dir={state_dir},mode=0600"))
        .arg("--ctrl")
        .arg(format!("type=unixio,path={TPM_SOCKET},mode=0600,terminate"))
        .stdin(Stdio::null());
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let policy = crate::sandbox::FsPolicy::for_swtpm(&swtpm_path, dir);
        crate::sandbox::wrap_command(cmd, &policy, Some(dir))?
    };
    let output = cmd.output().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => crate::no_swtpm(),
        _ => format!("Cannot start swtpm ({e})"),
    })?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(format!("swtpm startup failed. {}", error.trim().chars().take(400).collect::<String>()));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_tpm_is_attached_to_disk_boots_only_and_its_state_folder_must_be_private() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let (cfg, plain, devices) =
        (Definition { tpm: true, ..Default::default() }, Definition::default(), Passthrough::default());
    let boot = |config, setup| Boot {
        id: MachineId::nil(),
        config,
        dir,
        image: dir,
        key: None,
        data: &[],
        forwards: &[],
        shares: &[],
        efi: None,
        devices: &devices,
        optical: None,
        installer: false,
        disc_prompt: false,
        floppy: None,
        kernel: None,
        setup,
        virtual_network: None,
    };
    let setup = Setup {
        kernel: None,
        initrd: None,
        restarts: true,
        append: "",
        seed: None,
        drivers: None,
        online: false,
        tpm: false,
    };
    let args = |plan: &Boot<'_>| preview(plan).unwrap().join(" ");
    let with = args(&boot(&cfg, None));
    // The machine has this computer's architecture, which on a Mac is Arm64 with its own TPM device.
    let arm = cfg.architecture.resolved() == Architecture::Aarch64;
    assert!(with.contains(&tpm_args(arm).join(" ")), "{with}");
    assert!(!with.contains("tcp"), "{with}");
    assert!(!args(&boot(&plain, None)).contains("tpm"));
    assert!(wants_tpm(&boot(&cfg, None)) && !wants_tpm(&boot(&cfg, Some(setup))));
    // An installer that checks for a TPM gets the machine's during setup.
    let checks = Setup {
        kernel: None,
        initrd: None,
        restarts: true,
        append: "",
        seed: None,
        drivers: None,
        online: false,
        tpm: true,
    };
    assert!(wants_tpm(&boot(&cfg, Some(checks))));
    // Secure Boot turns on SMM and write protection of the variables flash, and only when asked for.
    fs::write(dir.join("code.fd"), [0; 64]).unwrap();
    let efi = (dir.join("code.fd"), dir.join("vars.fd"));
    // Named, because the native architecture of a Mac is Arm64, which has no Q35.
    let uefi = Definition {
        architecture: Architecture::X86_64,
        firmware: boxcraft_model::Firmware::Uefi,
        ..Default::default()
    };
    let secure = Definition { secure_boot: boxcraft_model::SecureBoot::Capable, ..uefi.clone() };
    let on = args(&Boot { efi: Some(&efi), ..boot(&secure, None) });
    assert!(on.contains("-machine q35,smm=on "), "{on}");
    assert!(on.contains("-global driver=cfi.pflash01,property=secure,value=on -drive if=pflash,unit=0"), "{on}");
    let off = args(&Boot { efi: Some(&efi), ..boot(&uefi, None) });
    assert!(off.contains("-machine q35 ") && !off.contains("smm") && !off.contains("secure"), "{off}");
    // Arm has no SMM: a protected flash there would be one its firmware could never write.
    let arm = Definition { architecture: Architecture::Aarch64, ..secure.clone() };
    let arm = args(&Boot { efi: Some(&efi), ..boot(&arm, None) });
    assert!(arm.contains("-machine virt") && !arm.contains("smm") && !arm.contains("property=secure"), "{arm}");
    // An encrypted disk names a secret read from standard input. The passphrase is never an argument.
    let keyed = args(&Boot { key: Some("synthetic-passphrase"), ..boot(&plain, None) });
    assert!(keyed.contains("-object secret,id=disk-key,file=/dev/stdin"), "{keyed}");
    assert!(keyed.contains(r#""encrypt":{"format":"luks","key-secret":"disk-key"}"#), "{keyed}");
    assert!(!keyed.contains("synthetic") && !args(&boot(&plain, None)).contains("secret"));
    // A link in place of the state folder is refused before swtpm could follow it.
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), dir.join(TPM_STATE)).unwrap();
    assert!(start_tpm(dir).unwrap_err().starts_with("Unexpected TPM state entry"));
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    fs::write(dir.join(TPM_SOCKET), "not a socket").unwrap();
    assert!(checked_path(dir, TPM_SOCKET, true).is_err());
}

/// Take the startup lease, check the session entries QEMU will replace and record the new identity.
fn register(run: &Instance) -> Result<File, String> {
    let guard = lock(&run.dir, "startup.lock")?;
    let _command = lock(&run.dir, "command.lock")?;
    for name in ["display", SECOND_DISPLAY, "commands", "monitor", "agent", TPM_SOCKET, serial::SOCKET] {
        checked_path(&run.dir, name, true).map_err(text)?;
    }
    checked_path(&run.dir, "qemu.pid", false).map_err(text)?;
    checked_path(&run.dir, "runtime.json", false).map_err(text)?;
    let mut file = tempfile::NamedTempFile::new_in(&run.dir).map_err(text)?;
    serde_json::to_writer(file.as_file_mut(), run).map_err(text)?;
    file.as_file().sync_all().map_err(text)?;
    file.persist(run.dir.join("runtime.json")).map_err(text)?;
    Ok(guard)
}

/// The identity, private sockets and pid file that let other BoxCraft clients find this QEMU.
fn session_args(cmd: &mut Command, run: &Instance) {
    cmd.current_dir(&run.dir).arg("-pidfile").arg(run.dir.join("qemu.pid")).args([
        "-name",
        &run.name(),
        "-qmp",
        "unix:monitor,server=on,wait=off",
        "-qmp",
        "unix:commands,server=on,wait=off",
        "-vnc",
        "unix:display",
    ]);
}

/// Run a disposable guest as a child of this process, with no window and no console attached here.
/// It ends with the caller's terminal session, unlike a detached disk guest. `cmd` holds the
/// machine and media; `dir` is a private folder for this machine's live session.
pub(crate) fn headless(
    mut cmd: Command,
    dir: &Path,
    id: MachineId,
    emulated: bool,
    fs_policy: Option<&crate::sandbox::FsPolicy>,
) -> Result<LiveSession, String> {
    if Instance::load(dir, id).is_ok_and(|run| run.running()) {
        return Err("This machine already has a live session. Reconnect to its console or power it off.".into());
    }
    let run = Instance {
        dir: dir.into(),
        token: MachineId::new_v4(),
        id,
        guided: false,
        optical: false,
        floppy: false,
        network: false,
        clipboard: Default::default(),
        live: true,
        disposable: false,
        emulated,
        balloon: false,
        confined: false,
        usb_bus: "pointer.0".into(),
    };
    session_args(&mut cmd, &run);
    #[cfg(target_os = "linux")]
    if let Some(policy) = fs_policy {
        cmd = crate::sandbox::wrap_command(cmd, policy, Some(dir))?;
        cmd.stdin(Stdio::null()).stdout(Stdio::null());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = fs_policy;
    let _guard = register(&run)?;
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, crate::windows::CREATE_NO_WINDOW);
    let mut child = cmd.spawn().map_err(|e| format!("Cannot start QEMU. Install qemu-system-x86_64 ({e})"))?;
    // On Windows, a job object ends QEMU with this process; on Unix, the caller stops it on exit or signal.
    #[cfg(windows)]
    if let Err(e) = crate::windows::job(&child).map(std::mem::forget) {
        let _ = child.kill();
        return Err(format!("Cannot tie QEMU to this process ({e})"));
    }
    // Hold the startup lease until the pid file names this QEMU and its display socket answers,
    // so a second start cannot replace its sockets and an immediate display call does not race startup.
    for _ in 0..500 {
        if live_startup_ready(&run) {
            break;
        }
        if let Some(status) = child.try_wait().map_err(text)? {
            return Err(format!("QEMU stopped during startup ({status})"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut session = LiveSession::local(child, None);
    session.emulated = emulated;
    Ok(session)
}

fn live_startup_ready(run: &Instance) -> bool {
    run.running() && socket(&run.dir, "display").is_ok()
}

#[test]
fn live_startup_ready_requires_both_running_process_and_answering_display_socket() {
    let dir = tempfile::tempdir().unwrap();
    let run = Instance {
        dir: dir.path().to_path_buf(),
        token: MachineId::new_v4(),
        id: MachineId::new_v4(),
        guided: false,
        optical: false,
        floppy: false,
        network: false,
        clipboard: Default::default(),
        live: true,
        disposable: false,
        emulated: false,
        balloon: false,
        confined: false,
        usb_bus: "pointer.0".into(),
    };
    assert!(!live_startup_ready(&run));
}

#[test]
fn a_headless_session_is_named_and_reachable_only_through_private_sockets() {
    let id = MachineId::new_v4();
    let run: Instance = serde_json::from_value(json!({"id":id,"token":id,"guided":false,"optical":false})).unwrap();
    assert!(!run.live && !run.emulated);
    let run = Instance { dir: "/x".into(), ..run };
    let mut cmd = Command::new("qemu");
    session_args(&mut cmd, &run);
    let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
    let name = format!("BoxCraft-{id}");
    let pid = Path::new("/x").join("qemu.pid");
    assert_eq!(
        args,
        [
            "-pidfile",
            pid.to_str().unwrap(),
            "-name",
            name.as_str(),
            "-qmp",
            "unix:monitor,server=on,wait=off",
            "-qmp",
            "unix:commands,server=on,wait=off",
            "-vnc",
            "unix:display"
        ]
    );
    assert_eq!(cmd.get_current_dir(), Some(Path::new("/x")));
}

/// QEMU's filter-buffer holds every packet of the adapter, in both directions, and releases them together
/// each interval. It is not a fixed latency and has no rate or loss setting. `position=head` keeps it on the
/// outer side of any filter added without a position, so a capture there sees packets when the guest does.
fn delay(ms: u16) -> Value {
    json!({"qom-type":"filter-buffer","id":"delay0","netdev":"nat0","queue":"all","position":"head","interval":u32::from(ms) * 1000})
}

/// Guided setup ignores the saved network: offline unless its recipe downloads packages.
fn wants_network(cfg: &Definition, setup: Option<&Setup<'_>>) -> bool {
    setup.map_or(cfg.network != Network::Disconnected, |setup| setup.online)
}

/// Host-only is the same user-mode stack with `restrict=on`: QEMU drops everything the guest sends
/// beyond the virtual subnet, so only DHCP and the loopback port forwards below still work.
fn nat(forwards: &[Forward], host_only: bool) -> Result<String, String> {
    let mut options = String::from(if host_only { "user,id=nat0,restrict=on" } else { "user,id=nat0" });
    for rule in forwards {
        rule.validate().map_err(text)?;
        options.push_str(&format!(",hostfwd={}:127.0.0.1:{}-:{}", rule.protocol, rule.host_port, rule.guest_port));
    }
    Ok(options)
}

fn port_in_use_message(rule: &Forward) -> String {
    let protocol = rule.protocol.to_string().to_uppercase();
    format!(
        "{protocol} port {} on this computer is already in use, by another program or another guest, so the machine was not started. Stop what uses it, or choose another host port for the rule to guest port {} in Port forwarding.",
        rule.host_port, rule.guest_port
    )
}

/// Probe whether any configured loopback forward port is already occupied before automatic snapshots run.
fn check_forward_ports(forwards: &[Forward]) -> Result<(), String> {
    use std::net::{Ipv4Addr, TcpListener, UdpSocket};
    for rule in forwards {
        let addr = (Ipv4Addr::LOCALHOST, rule.host_port);
        let bound = match rule.protocol {
            boxcraft_model::Transport::Tcp => TcpListener::bind(addr).map(drop),
            boxcraft_model::Transport::Udp => UdpSocket::bind(addr).map(drop),
        };
        if let Err(err) = bound
            && err.kind() == io::ErrorKind::AddrInUse
        {
            return Err(port_in_use_message(rule));
        }
    }
    Ok(())
}

/// QEMU cannot listen on a forwarded host port that another program, or another guest, already has.
fn taken_port(error: &str, forwards: &[Forward]) -> Option<String> {
    let rule = forwards.iter().find(|rule| {
        let hostfwd = format!("{}:127.0.0.1:{}-:{}", rule.protocol, rule.host_port, rule.guest_port);
        error.contains(&format!("Could not set up host forwarding rule '{hostfwd}'"))
    })?;
    Some(port_in_use_message(rule))
}

#[test]
fn check_forward_ports_rejects_busy_tcp_and_udp_loopback_ports() {
    use std::net::{Ipv4Addr, TcpListener, UdpSocket};
    // Sibling tests in this binary spawn child processes (`fork` + `exec`) in parallel; a child
    // forked while our listener was open can briefly hold a duplicate fd until `exec` closes it.
    let wait_free = |rule: Forward| {
        let mut last = Ok(());
        for _ in 0..50 {
            match check_forward_ports(&[rule]) {
                Ok(()) => return,
                Err(err) => {
                    last = Err(err);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        last.unwrap();
    };

    let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let tcp_port = tcp.local_addr().unwrap().port();
    let tcp_rule = Forward { protocol: boxcraft_model::Transport::Tcp, host_port: tcp_port, guest_port: 22 };
    let err = check_forward_ports(&[tcp_rule]).unwrap_err();
    assert!(err.contains(&format!("TCP port {tcp_port}")) && err.contains("already in use"), "{err}");
    drop(tcp);
    wait_free(tcp_rule);

    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let udp_port = udp.local_addr().unwrap().port();
    let udp_rule = Forward { protocol: boxcraft_model::Transport::Udp, host_port: udp_port, guest_port: 53 };
    let err = check_forward_ports(&[udp_rule]).unwrap_err();
    assert!(err.contains(&format!("UDP port {udp_port}")) && err.contains("already in use"), "{err}");
    drop(udp);
    wait_free(udp_rule);
}

/// Build the QEMU `-netdev` argument for a library-defined virtual network.
fn named_network(plan: &Boot<'_>) -> Result<String, String> {
    use boxcraft_model::VirtualNetworkMode;
    let net = plan
        .virtual_network
        .ok_or_else(|| format!("Virtual network {} was not found in this library.", plan.config.virtual_network))?;
    net.validate().map_err(text)?;
    if !net.active {
        return Err(format!("Virtual network {} is stopped. Start it before starting this machine.", net.name));
    }
    match net.mode {
        VirtualNetworkMode::Nat => named_user_net(net, plan.forwards, false),
        VirtualNetworkMode::Isolated => named_user_net(net, plan.forwards, true),
        VirtualNetworkMode::Internal => {
            if !cfg!(target_os = "linux") {
                return Err(linux_only_here("An Internal virtual network"));
            }
            Ok(internal_segment(plan.dir.parent().unwrap_or(plan.dir), Some(&net.name)))
        }
    }
}

fn named_user_net(
    net: &boxcraft_model::VirtualNetwork,
    forwards: &[Forward],
    isolated: bool,
) -> Result<String, String> {
    let mut options = String::from(if isolated { "user,id=nat0,restrict=on,ipv4=on" } else { "user,id=nat0,ipv4=on" });
    if let Some(subnet) = &net.ipv4_subnet {
        options.push_str(&format!(",net={subnet}"));
    }
    if let Some(start) = &net.dhcp_start {
        options.push_str(&format!(",dhcpstart={start}"));
    } else if let Ok(Some((bits, prefix))) = net.ipv4_cidr()
        && prefix >= 28
    {
        // QEMU's default `.15` offset lands on the broadcast address of a `/28` subnet; start at `.4`.
        options.push_str(&format!(",dhcpstart={}", std::net::Ipv4Addr::from(bits + 4)));
    }
    if let Some(v6) = &net.ipv6_subnet {
        options.push_str(&format!(",ipv6=on,ipv6-net={v6}"));
    }
    if let Some(domain) = &net.dns_domain {
        options.push_str(&format!(",dnssearch={domain},domainname={domain}"));
    }
    for rule in forwards {
        rule.validate().map_err(text)?;
        options.push_str(&format!(",hostfwd={}:127.0.0.1:{}-:{}", rule.protocol, rule.host_port, rule.guest_port));
    }
    Ok(options)
}

/// Internal guests of one library exchange Ethernet frames over a multicast group joined on the
/// loopback interface only, so nothing leaves this computer and no host interface gets an address.
/// The group and port come from the library's machine folder (and optional named network), so
/// separate libraries and separate named segments do not meet.
// shortcut: other local programs can join the group, move to a private Unix socket switch if that matters.
fn internal(library: &Path) -> String {
    internal_segment(library, None)
}

fn internal_segment(library: &Path, name: Option<&str>) -> String {
    let mut hash = library
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(*b)).wrapping_mul(0x0100_0193));
    if let Some(name) = name {
        hash = (hash ^ 0xff).wrapping_mul(0x0100_0193);
        for b in name.bytes().map(|b| b.to_ascii_lowercase()) {
            hash = (hash ^ u32::from(b)).wrapping_mul(0x0100_0193);
        }
    }
    format!(
        "socket,id=nat0,mcast=239.255.{}.{}:{},localaddr=127.0.0.1",
        hash >> 8 & 255,
        hash & 255,
        49152 + (hash >> 16) % 16384
    )
}

// QEMU serves 9p requests inside the exported folder. The guest decides whether to mount it.
// Without a privileged helper, security_model=none is the only one that keeps host files
// readable as ordinary files, so a writable share lets the guest act there as the host user.
fn virtfs(share: &Share, index: usize) -> Result<String, String> {
    share.validate().map_err(text)?;
    let path = Path::new(&share.path);
    // The engine saved a resolved path. A link or missing folder means it changed since review.
    if !path.is_dir() || path.canonicalize().ok().as_deref() != Some(path) {
        return Err(format!("Shared folder {} is missing or has moved. Review the shared folders.", share.tag));
    }
    Ok(format!(
        "local,id=share{index},mount_tag={},security_model=none,readonly={},path={}",
        share.tag,
        if share.read_only { "on" } else { "off" },
        share.path.replace(',', ",,")
    ))
}

#[cfg(unix)]
#[test]
fn shared_folders_are_read_only_unless_asked_and_must_still_be_the_saved_folder() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap().join("a,readonly=off");
    fs::create_dir(&dir).unwrap();
    let mut share = Share { tag: "docs".into(), path: dir.to_str().unwrap().into(), read_only: true };
    let escaped = share.path.replace(',', ",,");
    assert_eq!(
        virtfs(&share, 0).unwrap(),
        format!("local,id=share0,mount_tag=docs,security_model=none,readonly=on,path={escaped}")
    );
    share.read_only = false;
    assert!(virtfs(&share, 1).unwrap().starts_with("local,id=share1,mount_tag=docs,security_model=none,readonly=off,"));
    let link = dir.with_file_name("link");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    for (tag, path) in [("docs", link.as_path()), ("docs", &dir.join("missing")), ("docs,x=y", &dir)] {
        let bad = Share { tag: tag.into(), path: path.to_str().unwrap().into(), read_only: true };
        assert!(virtfs(&bad, 0).is_err());
    }
}

#[test]
fn forwarding_only_listens_on_loopback() {
    assert_eq!(nat(&[], false).unwrap(), "user,id=nat0");
    let rules = ["tcp:2222:22".parse().unwrap(), "udp:4000:9000".parse().unwrap()];
    assert_eq!(
        nat(&rules, false).unwrap(),
        "user,id=nat0,hostfwd=tcp:127.0.0.1:2222-:22,hostfwd=udp:127.0.0.1:4000-:9000"
    );
    assert_eq!(nat(&rules[..1], true).unwrap(), "user,id=nat0,restrict=on,hostfwd=tcp:127.0.0.1:2222-:22");
    // A host port QEMU could not listen on is named, with the rule it belongs to.
    for (rule, other) in [(rules[0], rules[1]), (rules[1], rules[0])] {
        let error = format!(
            "qemu-system-aarch64: -netdev {}: Could not set up host forwarding rule '{}:127.0.0.1:{}-:{}'",
            nat(&rules, false).unwrap(),
            rule.protocol,
            rule.host_port,
            rule.guest_port
        );
        let taken = taken_port(&error, &rules).unwrap();
        assert!(taken.contains(&rule.host_port.to_string()) && !taken.contains(&other.host_port.to_string()));
    }
    assert!(taken_port("Could not open 'disk.qcow2'", &rules).is_none());
    // An internal segment stays on loopback, is stable for a library and differs between libraries.
    let segment = internal(Path::new("/a/lab.json.machines"));
    assert!(segment.starts_with("socket,id=nat0,mcast=239.255.") && segment.ends_with(",localaddr=127.0.0.1"));
    assert_eq!(segment, internal(Path::new("/a/lab.json.machines")));
    assert_ne!(segment, internal(Path::new("/b/lab.json.machines")));
    // Named internal segments isolate different lab networks within the same library.
    let lab_a = internal_segment(Path::new("/a/lab.json.machines"), Some("lab-a"));
    let lab_b = internal_segment(Path::new("/a/lab.json.machines"), Some("lab-b"));
    assert_ne!(lab_a, segment);
    assert_ne!(lab_a, lab_b);
    assert_eq!(lab_a, internal_segment(Path::new("/a/lab.json.machines"), Some("LAB-A")));

    // Named NAT and Isolated user-mode netdevs carry subnet, DHCP start, IPv6, DNS domain and forwards.
    let vnet_nat = boxcraft_model::VirtualNetwork {
        name: "lab-nat".into(),
        mode: boxcraft_model::VirtualNetworkMode::Nat,
        ipv4_subnet: Some("192.168.100.0/24".into()),
        dhcp_start: Some("192.168.100.15".into()),
        ipv6_subnet: Some("fd00:100::/64".into()),
        dns_domain: Some("lab.internal".into()),
        active: true,
    };
    assert_eq!(
        named_user_net(&vnet_nat, &rules[..1], false).unwrap(),
        "user,id=nat0,ipv4=on,net=192.168.100.0/24,dhcpstart=192.168.100.15,ipv6=on,ipv6-net=fd00:100::/64,dnssearch=lab.internal,domainname=lab.internal,hostfwd=tcp:127.0.0.1:2222-:22"
    );
    assert_eq!(
        named_user_net(&vnet_nat, &[], true).unwrap(),
        "user,id=nat0,restrict=on,ipv4=on,net=192.168.100.0/24,dhcpstart=192.168.100.15,ipv6=on,ipv6-net=fd00:100::/64,dnssearch=lab.internal,domainname=lab.internal"
    );
    let slash28 = boxcraft_model::VirtualNetwork {
        name: "tiny".into(),
        mode: boxcraft_model::VirtualNetworkMode::Nat,
        ipv4_subnet: Some("192.168.100.128/28".into()),
        dhcp_start: None,
        ipv6_subnet: None,
        dns_domain: None,
        active: true,
    };
    assert_eq!(
        named_user_net(&slash28, &[], false).unwrap(),
        "user,id=nat0,ipv4=on,net=192.168.100.128/28,dhcpstart=192.168.100.132"
    );
    let stopped_cfg = Definition {
        name: "Lab".into(),
        network: Network::Named,
        virtual_network: "lab-nat".into(),
        ..Default::default()
    };
    let stopped_vnet = boxcraft_model::VirtualNetwork { active: false, ..vnet_nat.clone() };
    let devices = Passthrough::default();
    let boot = |vnet| Boot {
        id: MachineId::nil(),
        config: &stopped_cfg,
        dir: Path::new("/a/lab.json.machines/vm"),
        image: Path::new("/a/disk.qcow2"),
        key: None,
        data: &[],
        forwards: &[],
        shares: &[],
        efi: None,
        devices: &devices,
        optical: None,
        installer: false,
        disc_prompt: false,
        floppy: None,
        kernel: None,
        setup: None,
        virtual_network: vnet,
    };
    assert!(named_network(&boot(None)).unwrap_err().contains("not found"));
    assert!(named_network(&boot(Some(&stopped_vnet))).unwrap_err().contains("stopped"));
    assert!(named_network(&boot(Some(&vnet_nat))).unwrap().contains("net=192.168.100.0/24"));
    let internal_vnet = boxcraft_model::VirtualNetwork {
        name: "lab-a".into(),
        mode: boxcraft_model::VirtualNetworkMode::Internal,
        ipv4_subnet: None,
        dhcp_start: None,
        ipv6_subnet: None,
        dns_domain: None,
        active: true,
    };
    if cfg!(target_os = "linux") {
        assert_eq!(named_network(&boot(Some(&internal_vnet))).unwrap(), lab_a);
    } else {
        assert!(named_network(&boot(Some(&internal_vnet))).unwrap_err().contains("Linux"));
    }
    let port: u32 = segment.split([':', ',']).nth(3).unwrap().parse().unwrap();
    assert!((49152..65536).contains(&port));
    // Bridged without a usable bridge is refused before QEMU starts, with the reason.
    let bridged = Definition { network: Network::Bridged, ..Default::default() };
    assert!(preflight(&bridged, false).unwrap_err().contains("Bridged"));
    // A definition saved on a computer with more CPUs is refused before anything is looked up or started.
    if let Some(host) = crate::cpu_count().and_then(|n| u16::try_from(n).ok()).filter(|&n| n < 1024) {
        let big = Definition { name: "Lab".into(), cpus: host + 1, ..Default::default() };
        assert!(preflight(&big, false).unwrap_err().contains(&format!("has {host} CPU")));
    }
    // A definition saved on a computer with more memory is refused before anything is looked up or started.
    let total = crate::memory().total_mib.and_then(|mib| u32::try_from(mib).ok()).filter(|&mib| mib < 16_777_216);
    if let Some(total) = total {
        let big = Definition { name: "Lab".into(), memory_mib: total + 1, overcommit: true, ..Default::default() };
        assert!(preflight(&big, false).unwrap_err().contains(&format!("has {total} MiB")));
    }
}

#[cfg(unix)]
#[test]
fn session_files_reject_links_and_unexpected_socket_targets() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let original = dir.join("original");
    fs::write(&original, "preserve me").unwrap();
    std::os::unix::fs::symlink(&original, dir.join("startup.lock")).unwrap();
    fs::hard_link(&original, dir.join("qemu.pid")).unwrap();
    assert!(lock(dir, "startup.lock").is_err());
    assert!(checked_path(dir, "qemu.pid", false).is_err());
    fs::write(dir.join("display"), "unrelated file").unwrap();
    assert!(checked_path(dir, "display", true).is_err());
    assert_eq!(fs::read_to_string(original).unwrap(), "preserve me");
}

#[cfg(unix)]
#[test]
fn a_socket_path_longer_than_sockaddr_un_allows_is_still_reached() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("a".repeat(60)).join("b".repeat(60));
    fs::create_dir_all(&dir).unwrap();
    // Bind at a short path, then move the socket where no client could name it directly.
    let listener = std::os::unix::net::UnixListener::bind(root.path().join("s")).unwrap();
    fs::rename(root.path().join("s"), dir.join("display")).unwrap();
    let _client = socket(&dir, "display").unwrap();
    listener.accept().unwrap();
}

#[cfg(unix)]
#[test]
#[ignore = "started by a_running_process_is_found_by_its_session_name"]
fn a_process_that_waits() {
    std::thread::sleep(Duration::from_secs(30));
}

#[cfg(windows)]
#[test]
fn a_session_runs_while_its_display_socket_answers() {
    let root = tempfile::tempdir().unwrap();
    let id = MachineId::new_v4();
    let run = Instance {
        dir: root.path().into(),
        ..serde_json::from_value(json!({"id":id,"token":id,"guided":false,"optical":false})).unwrap()
    };
    fs::write(root.path().join("qemu.pid"), "4242").unwrap();
    assert!(!run.running());
    let listener = uds_windows::UnixListener::bind(root.path().join("display")).unwrap();
    assert!(run.running());
    // A crashed QEMU leaves its socket file behind, and nothing answers there.
    drop(listener);
    assert!(!run.running());
}

// Windows shows no process's arguments, so `running` asks the display socket instead.
#[cfg(unix)]
#[test]
fn a_running_process_is_found_by_its_session_name() {
    let root = tempfile::tempdir().unwrap();
    let id = MachineId::new_v4();
    let run = Instance {
        dir: root.path().into(),
        ..serde_json::from_value(json!({"id":id,"token":id,"guided":false,"optical":false})).unwrap()
    };
    // This test binary, waiting in the test below, with the session name as one more argument.
    // A shell or a multicall sleep could drop or reject it.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "managed::a_process_that_waits", &run.name()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    fs::write(root.path().join("qemu.pid"), child.id().to_string()).unwrap();
    // The kernel lets a spawner go before the new program's arguments are readable, as `headless` allows for.
    let seen = (0..100).any(|_| {
        let up = run.running();
        if !up {
            std::thread::sleep(Duration::from_millis(20));
        }
        up
    });
    assert!(seen);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!run.running());
}

#[test]
fn stale_pid_is_not_an_orderly_exit_or_permission_to_control() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let id = MachineId::new_v4();
    let token = MachineId::new_v4();
    fs::write(dir.join("runtime.json"), json!({"id":id,"token":token,"guided":false,"optical":false}).to_string())
        .unwrap();
    let session = Instance::load(dir, id).unwrap();
    assert_eq!(session.session_token(), token);
    assert_eq!(session.state().unwrap(), "off");
    assert_eq!(session.status_result(Err(io::ErrorKind::ConnectionReset.into())).unwrap(), "off");
    fs::write(dir.join("qemu.pid"), std::process::id().to_string()).unwrap();
    assert_eq!(session.state().unwrap(), "interrupted");
    assert_eq!(session.status_result(Err(io::ErrorKind::UnexpectedEof.into())).unwrap(), "interrupted");
    assert!(session.quit().is_err());
}

fn snapshot_list(nodes: &Value) -> Result<Vec<(String, bool)>, String> {
    let invalid = "QEMU returned an incomplete snapshot list";
    let disk = nodes
        .as_array()
        .and_then(|nodes| nodes.iter().find(|n| n["node-name"] == "system"))
        .ok_or("The system disk is not attached to this session")?;
    let mut list = Vec::new();
    for row in disk["image"]["snapshots"].as_array().into_iter().flatten() {
        let name = row["name"].as_str().ok_or(invalid)?;
        list.push((name.to_owned(), row["vm-state-size"].as_u64().ok_or(invalid)? > 0));
    }
    Ok(list)
}

#[test]
fn live_snapshot_list_reads_only_the_system_disk_and_marks_saved_memory() {
    let nodes = json!([
        {"node-name":"cdrom","image":{"snapshots":[{"name":"Other","vm-state-size":1}]}},
        {"node-name":"system","image":{"snapshots":[
            {"name":"Offline","vm-state-size":0},{"name":"Live","vm-state-size":4096}]}}
    ]);
    assert_eq!(snapshot_list(&nodes).unwrap(), [("Offline".to_owned(), false), ("Live".to_owned(), true)]);
    assert!(snapshot_list(&json!([{"node-name":"system","image":{}}])).unwrap().is_empty());
    assert!(snapshot_list(&json!([{"node-name":"cdrom"}])).is_err());
    assert!(snapshot_list(&json!([{"node-name":"system","image":{"snapshots":[{"name":"Odd"}]}}])).is_err());
}

// Parse `VmRSS:   123456 kB` from Linux `/proc/<pid>/status`. Reject zero, other units and overflow.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_rss(text: &str) -> Option<u64> {
    let rest = text.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    let mut parts = rest.split_whitespace();
    let kib = parts.next()?.parse::<u64>().ok().filter(|&value| value > 0)?;
    (parts.next() == Some("kB") && parts.next().is_none()).then(|| kib.checked_mul(1024))?
}

#[cfg(any(target_os = "linux", test))]
fn linux_host_rss(proc: &Path, pid: u32) -> Option<u64> {
    let text = fs::read_to_string(proc.join(pid.to_string()).join("status")).ok()?;
    parse_proc_status_rss(&text)
}

// Parse `/bin/ps -o rss= -p <pid>` output in KiB. Reject zero, extra tokens and overflow.
#[cfg(any(target_os = "macos", test))]
fn parse_ps_rss_bytes(text: &str) -> Option<u64> {
    let mut parts = text.split_whitespace();
    let kib = parts.next()?.parse::<u64>().ok().filter(|&value| value > 0)?;
    parts.next().is_none().then(|| kib.checked_mul(1024))?
}

/// Resident host memory of the checked QEMU process, in bytes.
fn host_rss_bytes(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        linux_host_rss(Path::new("/proc"), pid)
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/bin/ps").args(["-o", "rss=", "-p", &pid.to_string()]).output().ok()?;
        out.status.success().then(|| parse_ps_rss_bytes(&String::from_utf8_lossy(&out.stdout)))?
    }
    #[cfg(target_os = "windows")]
    {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};
        let mut system = System::new_with_specifics(RefreshKind::nothing()).ok()?;
        let target = Pid::from_u32(pid);
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[target]),
            true,
            ProcessRefreshKind::nothing().with_memory(),
        );
        let process = system.process(target)?;
        if !process.name().to_string_lossy().to_ascii_lowercase().starts_with("qemu-system-") {
            return None;
        }
        Some(process.memory()).filter(|&bytes| bytes > 0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
#[test]
fn host_rss_parsers_convert_kib_and_reject_malformed_or_zero_readings() {
    let proc = tempfile::tempdir().unwrap();
    let pid_dir = proc.path().join("42");
    fs::create_dir_all(&pid_dir).unwrap();
    fs::write(pid_dir.join("status"), "Name:\tqemu-system-x86_64\nVmSize:\t2097152 kB\nVmRSS:\t  524288 kB\n").unwrap();
    assert_eq!(linux_host_rss(proc.path(), 42), Some(512 << 20));
    assert_eq!(linux_host_rss(proc.path(), 99), None);
    assert_eq!(parse_proc_status_rss("VmRSS:\t0 kB\n"), None);
    assert_eq!(parse_proc_status_rss("VmRSS:\t100 MB\n"), None);
    assert_eq!(parse_proc_status_rss("VmRSS:\t100 kB extra\n"), None);
    assert_eq!(parse_proc_status_rss(&format!("VmRSS:\t{} kB\n", u64::MAX)), None);
    assert_eq!(parse_proc_status_rss("Name:\tqemu\n"), None);

    assert_eq!(parse_ps_rss_bytes("  262144 \n"), Some(256 << 20));
    assert_eq!(parse_ps_rss_bytes("0\n"), None);
    assert_eq!(parse_ps_rss_bytes("-5\n"), None);
    assert_eq!(parse_ps_rss_bytes("12 34\n"), None);
    assert_eq!(parse_ps_rss_bytes(&format!("{}\n", u64::MAX)), None);
}

// schedstat's first field is CPU execution time in nanoseconds. Read only threads of this
// QEMU process, listed by its checked command channel, and never invent a zero if one disappears.
#[cfg(target_os = "linux")]
fn linux_vcpu_time(proc: &Path, pid: u32, cpus: &Value) -> Option<u64> {
    let tasks = proc.join(pid.to_string()).join("task");
    let cpus = cpus.as_array().filter(|cpus| !cpus.is_empty())?;
    let mut seen = std::collections::BTreeSet::new();
    cpus.iter().try_fold(0u64, |total, cpu| {
        let thread = cpu["thread-id"].as_u64().filter(|&id| id != 0 && seen.insert(id))?;
        let data = fs::read_to_string(tasks.join(thread.to_string()).join("schedstat")).ok()?;
        total.checked_add(data.split_whitespace().next()?.parse().ok()?)
    })
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn vcpu_time_counts_only_complete_distinct_guest_threads() {
    let proc = tempfile::tempdir().unwrap();
    for (tid, ns) in [(7, 250), (8, 350), (9, 888)] {
        let task = proc.path().join(format!("4/task/{tid}"));
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("schedstat"), format!("{ns} 20 1\n")).unwrap();
    }
    let cpu = |tid| json!({"thread-id": tid});
    let time = |first, second| linux_vcpu_time(proc.path(), 4, &json!([cpu(first), cpu(second)]));
    assert_eq!(time(7, 8), Some(600));
    assert_eq!(time(7, 7), None);
    assert_eq!(time(7, 10), None);
}

fn sample(
    (nat, token): (bool, boxcraft_model::MachineId),
    status: &Value,
    cpus: &Value,
    memory: &Value,
    blocks: &Value,
    counters: &Value,
    balloon: Option<&(Value, Value)>,
) -> Result<crate::Activity, String> {
    let invalid = "QEMU returned an incomplete activity sample";
    // A live ISO session has no system disk and reports no disk traffic.
    let disk = counters.as_array().and_then(|devices| devices.iter().find(|d| d["node-name"] == "system"));
    let bytes = |name: &str| disk.map_or(Some(0), |d| d["stats"][name].as_u64()).ok_or(invalid);
    let optical_media =
        blocks.as_array().ok_or(invalid)?.iter().any(|d| d["removable"] == true && d["inserted"].is_object());
    Ok(crate::Activity {
        state: status["status"].as_str().ok_or(invalid)?.to_owned(),
        cpus: cpus.as_array().ok_or(invalid)?.len(),
        vcpu_time_ns: None,
        vcpu_session: None,
        memory_bytes: memory["base-memory"].as_u64().ok_or(invalid)?,
        host_rss_bytes: None,
        balloon_bytes: balloon.map(|(size, _)| size["actual"].as_u64().ok_or(invalid)).transpose()?,
        // QEMU reports all ones until the guest's driver sends its first statistics.
        guest_available_bytes: balloon
            .and_then(|(_, stats)| stats["stats"]["stat-available-memory"].as_u64())
            .filter(|bytes| *bytes != u64::MAX),
        nat,
        optical_media,
        read_bytes: bytes("rd_bytes")?,
        written_bytes: bytes("wr_bytes")?,
        disk_session: disk.map(|_| token),
        remote_display: None,
    })
}

#[test]
fn activity_uses_only_the_system_disk_and_excludes_private_paths() {
    let token = boxcraft_model::MachineId::new_v4();
    let probe = |counters: &Value| {
        sample(
            (true, token),
            &json!({"status":"paused"}),
            &json!([{}, {}]),
            &json!({"base-memory": 536870912}),
            &json!([{"removable":true,"inserted":{"file":"/private/path.iso"}}]),
            counters,
            None,
        )
    };
    let data = probe(&json!([
        {"node-name":"cdrom","stats":{"rd_bytes":99,"wr_bytes":99}},
        {"node-name":"system","stats":{"rd_bytes":5,"wr_bytes":17}}
    ]))
    .unwrap();
    assert!(data.optical_media && data.nat);
    assert_eq!((data.cpus, data.read_bytes, data.written_bytes), (2, 5, 17));
    assert_eq!(data.disk_session, Some(token));
    assert!(!serde_json::to_string(&data).unwrap().contains("private"));
    assert!(!serde_json::to_string(&data).unwrap().contains("disk_session"));
    let live = probe(&json!([{"node-name":"cdrom","stats":{"rd_bytes":99,"wr_bytes":99}}])).unwrap();
    assert_eq!((live.read_bytes, live.written_bytes), (0, 0));
    assert!(live.disk_session.is_none());
    assert!(probe(&json!([{"node-name":"system","stats":{"rd_bytes":1}}])).is_err());
    // No balloon, no balloon fields; absent host RSS stays omitted until populated.
    let raw = serde_json::to_string(&data).unwrap();
    assert!(!raw.contains("balloon") && !raw.contains("host_rss_bytes"));
    let mut with_rss = data;
    with_rss.host_rss_bytes = Some(128 << 20);
    assert!(serde_json::to_string(&with_rss).unwrap().contains("\"host_rss_bytes\":134217728"));
}

#[test]
fn activity_reports_the_balloon_and_guest_memory_only_once_the_driver_answers() {
    let probe = |balloon: &(Value, Value)| {
        sample(
            (false, boxcraft_model::MachineId::new_v4()),
            &json!({"status":"running"}),
            &json!([{}]),
            &json!({"base-memory": 2u64 << 30}),
            &json!([]),
            &json!([]),
            Some(balloon),
        )
    };
    let silent =
        probe(&(json!({"actual": 2u64 << 30}), json!({"stats":{"stat-available-memory":u64::MAX},"last-update":0})));
    let silent = silent.unwrap();
    assert_eq!((silent.balloon_bytes, silent.guest_available_bytes), (Some(2 << 30), None));
    let shrunk =
        probe(&(json!({"actual": 1u64 << 30}), json!({"stats":{"stat-available-memory":700u64 << 20}}))).unwrap();
    assert_eq!(
        (shrunk.memory_bytes, shrunk.balloon_bytes, shrunk.guest_available_bytes),
        (2 << 30, Some(1 << 30), Some(700 << 20))
    );
    assert!(probe(&(json!({}), json!({}))).is_err());
}

// The definitions here take this computer's architecture and check the PC's devices.
#[cfg(target_arch = "x86_64")]
#[test]
fn a_disc_installer_boots_its_own_loader_and_may_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let path = dir.path().join(name);
        fs::write(&path, b"").unwrap();
        path
    };
    let (image, iso, seed, kernel) = (file("disk.qcow2"), file("setup.iso"), file("seed.iso"), file("vmlinuz"));
    let config = Definition { serial: boxcraft_model::Serial::Socket, ..Default::default() };
    // Parsed like a saved session, so fields added later keep their defaults.
    let run: Instance =
        serde_json::from_value(json!({"id":MachineId::nil(),"token":MachineId::nil(),"guided":true,"optical":true}))
            .unwrap();
    let with = |kernel: Option<&Path>, restarts: bool, drivers: Option<&Path>| {
        let setup = Setup {
            kernel,
            initrd: kernel,
            restarts,
            append: "quiet ---",
            seed: Some(&seed),
            drivers,
            online: false,
            tpm: false,
        };
        let plan = Boot {
            id: run.id,
            config: &config,
            dir: dir.path(),
            image: &image,
            key: None,
            data: &[],
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &Passthrough::default(),
            optical: Some(&iso),
            installer: true,
            disc_prompt: false,
            floppy: None,
            kernel: None,
            setup: Some(setup),
            virtual_network: None,
        };
        let cmd = command(&plan, &run).unwrap();
        cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>()
    };
    let args = |kernel, restarts| with(kernel, restarts, None);
    let has = |args: &[String], part: &str| args.iter().any(|arg| arg.contains(part));
    let disc = args(None, true);
    assert!(!has(&disc, "-kernel") && !has(&disc, "-initrd") && !has(&disc, "-no-reboot") && !has(&disc, "quiet"));
    // The installer is tried once, then every restart boots the new disk. Nothing else is attached.
    for part in ["order=c,once=d", "index=2,id=optical2", "index=3,id=optical3", "file:install.log", "none"] {
        assert!(has(&disc, part), "{part}");
    }
    // An installer that only restarts when it is done, like bsdinstall, stops there instead.
    let once = args(None, false);
    assert!(!has(&once, "-kernel") && has(&once, "-no-reboot") && has(&once, "order=c,once=d"));
    let direct = args(Some(&kernel), false);
    assert!(has(&direct, "-kernel") && has(&direct, "-no-reboot") && has(&direct, "file:install.log"));
    // The marker file is the only serial port of an install, whatever the machine's own setting.
    assert!(!has(&disc, "serial0") && !has(&direct, "serial0"));
    // Windows' driver disc is one more drive, on USB, and nothing the firmware would start.
    let drivers = file("drivers.iso");
    let windows = with(None, true, Some(&drivers));
    assert!(windows.iter().any(|arg| arg == "usb-storage,drive=optical4,bus=pointer.0,removable=on"), "{windows:?}");
    assert!(has(&windows, "qemu-xhci,id=pointer") && has(&windows, "drivers.iso") && !has(&windows, "index=4"));
    assert!(!has(&windows, "boxcraft.install") && !has(&disc, "optical4"));
    // Without a boot index of its own the order stays: the installer once, then the disk.
    assert!(has(&windows, "order=c,once=d"));
}

#[test]
fn a_saved_system_disk_serial_changes_only_the_guest_visible_identifier() {
    for bus in [DiskBus::Nvme, DiskBus::VirtioBlock, DiskBus::Sata, DiskBus::Ide] {
        let default = bus.system(true, true, false, None);
        let labelled = bus.system(true, true, false, Some("LAB-A.42"));
        assert_eq!(labelled.matches("serial=").count(), 1, "{labelled}");
        assert!(labelled.split(',').any(|part| part == "serial=LAB-A.42"), "{labelled}");
        let other =
            |args: &str| args.split(',').filter(|part| !part.starts_with("serial=")).collect::<Vec<_>>().join(",");
        assert_eq!(other(&labelled), other(&default));
    }
}

#[test]
fn qemu_pc_disk_boot_menu_leaves_default_order_and_installer_unchanged() {
    use boxcraft_model::BootMenu;
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("disk.qcow2");
    std::fs::write(&image, "").unwrap();
    let options = |boot_menu, installer| {
        let config = Definition { architecture: Architecture::X86_64, boot_menu, ..Default::default() };
        let args = preview(&Boot {
            id: MachineId::nil(),
            config: &config,
            dir: dir.path(),
            image: &image,
            key: None,
            data: &[],
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &Passthrough::default(),
            optical: None,
            installer,
            disc_prompt: false,
            floppy: None,
            kernel: None,
            setup: None,
            virtual_network: None,
        })
        .unwrap();
        args.windows(2).find(|pair| pair[0] == "-boot").unwrap()[1].clone()
    };
    assert_eq!(options(BootMenu::Default, false), "order=c,menu=on");
    assert_eq!(options(BootMenu::Show, false), "order=c,menu=on");
    assert_eq!(options(BootMenu::Hide, false), "order=c,menu=off");
    assert_eq!(options(BootMenu::Hide, true), "order=c,menu=on");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn a_saved_kernel_is_only_used_for_an_ordinary_bios_boot() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("disk.qcow2");
    let kernel = dir.path().join("my kernel");
    fs::write(&kernel, b"sample").unwrap();
    let config = Definition { architecture: Architecture::X86_64, firmware: Firmware::Bios, ..Default::default() };
    let plan = Boot {
        id: MachineId::nil(),
        config: &config,
        dir: dir.path(),
        image: &image,
        key: None,
        data: &[],
        forwards: &[],
        shares: &[],
        efi: None,
        devices: &Passthrough::default(),
        optical: None,
        installer: false,
        disc_prompt: false,
        floppy: None,
        kernel: Some(&kernel),
        setup: None,
        virtual_network: None,
    };
    let args = preview(&plan).unwrap();
    assert!(args.windows(2).any(|pair| pair[0] == "-kernel" && pair[1] == kernel.to_str().unwrap()));
    let run = unstarted(&plan);
    let cmd = command(&plan, &run).unwrap();
    let policy = managed_fs_policy(&plan, &run, &cmd).unwrap();
    assert!(policy.read_only.iter().any(|p| p.ends_with("my kernel")), "{:?}", policy.read_only);
    assert!(!preview(&Boot { installer: true, setup: None, ..plan }).unwrap().iter().any(|arg| arg == "-kernel"));
    let uefi = Definition { firmware: Firmware::Uefi, ..config.clone() };
    assert!(preview(&Boot { config: &uefi, setup: None, ..plan }).is_err());
    let bridged = Definition { network: Network::Bridged, ..config.clone() };
    assert!(check_pxe(&Boot { config: &bridged, setup: None, ..plan }).unwrap_err().contains("boot kernel"));
    fs::remove_file(&kernel).unwrap();
    assert!(preview(&plan).unwrap_err().contains(kernel.to_str().unwrap()));
    assert!(!preview(&Boot { kernel: None, setup: None, ..plan }).unwrap().iter().any(|arg| arg == "-kernel"));
}

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
#[test]
fn pxe_uses_one_network_boot_without_changing_the_default_disk_order() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("disk.qcow2");
    let cfg = Definition {
        architecture: Architecture::X86_64,
        firmware: boxcraft_model::Firmware::Bios,
        disk_controller: DiskController::Virtio,
        network: Network::Nat,
        ..Default::default()
    };
    let plan = Boot {
        id: MachineId::nil(),
        config: &cfg,
        dir: dir.path(),
        image: &image,
        key: None,
        data: &[],
        forwards: &[],
        shares: &[],
        efi: None,
        devices: &Passthrough::default(),
        optical: None,
        installer: false,
        disc_prompt: false,
        floppy: None,
        kernel: None,
        setup: None,
        virtual_network: None,
    };
    // Render with a synthetic NAT adapter so this test does not need a host bridge or contact a PXE server.
    // Validate network policy separately before reaching the renderer on a real start.
    assert!(check_pxe(&plan).unwrap_err().contains("existing bridge or tap"));
    let bridged = Definition { network: Network::Bridged, ..cfg.clone() };
    check_pxe(&Boot { config: &bridged, setup: None, ..plan }).unwrap();
    let args = |pxe| {
        let run = unstarted(&plan);
        let cmd = command_with_backing_and_usb(&plan, &run, None, pxe, &[]).unwrap();
        cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>()
    };
    let disk = args(false);
    let network = args(true);
    assert!(disk.windows(2).any(|w| w[0] == "-boot" && w[1].starts_with("order=c,menu=")));
    assert!(network.windows(2).any(|w| w[0] == "-boot" && w[1].starts_with("order=c,once=n,menu=")));
    assert!(disk.iter().any(|a| a.contains("drive=system") && a.contains("bootindex")));
    assert!(!network.iter().any(|a| a.contains("bootindex")));
}

#[test]
fn optical_first_uses_explicit_firmware_order_only_for_attached_pc_disk_media() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("disk.qcow2");
    let iso = dir.path().join("boot.iso");
    let floppy = dir.path().join("boot.img");
    std::fs::write(&image, "").unwrap();
    std::fs::write(&iso, "").unwrap();
    File::create(&floppy).unwrap().set_len(1_474_560).unwrap();
    let options = |boot_order, controller, optical, installer, floppy| {
        let config = Definition {
            architecture: Architecture::X86_64,
            boot_order,
            disk_controller: controller,
            ..Default::default()
        };
        preview(&Boot {
            id: MachineId::nil(),
            config: &config,
            dir: dir.path(),
            image: &image,
            key: None,
            data: &[],
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &Passthrough::default(),
            optical,
            installer,
            disc_prompt: false,
            floppy,
            kernel: None,
            setup: None,
            virtual_network: None,
        })
        .unwrap()
    };
    let has = |args: &[String], bit: &str| args.iter().any(|arg| arg.contains(bit));
    for (controller, port) in [
        (DiskController::Sata, "ide.2"),
        (DiskController::Ide, "ide.1"),
        (DiskController::Nvme, "ide.2"),
        (DiskController::Virtio, "ide.2"),
    ] {
        let default = options(BootOrder::Default, controller, Some(&iso), false, None);
        let preferred = options(BootOrder::Optical, controller, Some(&iso), false, None);
        assert!(has(&default, "order=c,menu=on"));
        assert!(!has(&preferred, "order=c"));
        assert!(has(&preferred, &format!("ide-cd,drive=optical2,bus={port},unit=0,bootindex=0")));
        assert!(preferred.iter().any(|arg| arg.contains("drive=system") && arg.ends_with("bootindex=1")));
        for (media, install, floppy) in [
            (None, false, None),
            (Some(iso.as_path()), true, None),
            (Some(iso.as_path()), false, Some((floppy.as_path(), false))),
        ] {
            assert_eq!(
                options(BootOrder::Default, controller, media, install, floppy),
                options(BootOrder::Optical, controller, media, install, floppy)
            );
        }
    }
}

#[test]
fn watchdog_is_opt_in_for_x86_disk_boot_and_does_not_move_other_devices() {
    use boxcraft_model::GuestReset;
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("disk.qcow2");
    std::fs::write(&image, "").unwrap();
    let devices = Passthrough::default();
    let boot = |arch, watchdog, installer, setup, guest_reset| {
        let config = Definition { architecture: arch, watchdog, guest_reset, ..Default::default() };
        preview(&Boot {
            id: MachineId::nil(),
            config: &config,
            dir: dir.path(),
            image: &image,
            key: None,
            data: &[],
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &devices,
            optical: None,
            installer,
            disc_prompt: false,
            floppy: None,
            kernel: None,
            setup,
            virtual_network: None,
        })
    };
    let setup = || Setup {
        kernel: None,
        initrd: None,
        restarts: false,
        append: "",
        seed: None,
        drivers: None,
        online: false,
        tpm: false,
    };
    for arch in [Architecture::X86, Architecture::X86_64] {
        let without = boot(arch, false, false, None, GuestReset::Restart).unwrap();
        let with = boot(arch, true, false, None, GuestReset::Restart).unwrap();
        let position = with
            .windows(2)
            .position(|args| args[0] == "-device" && args[1].starts_with("i6300esb,addr="))
            .expect("only the opted-in disk boot gets a watchdog");
        assert_eq!(&with[position + 2..position + 4], ["-action", "watchdog=reset"]);
        assert_eq!([&with[..position], &with[position + 4..]].concat(), without);
        for (installer, guided) in [(true, false), (false, true)] {
            let with = boot(arch, true, installer, guided.then(setup), GuestReset::Restart).unwrap();
            let without = boot(arch, false, installer, guided.then(setup), GuestReset::Restart).unwrap();
            assert_eq!(with, without);
        }
    }
    assert!(boot(Architecture::Aarch64, true, false, None, GuestReset::Restart).unwrap_err().contains("x86 QEMU"));
    assert!(boot(Architecture::X86_64, true, false, None, GuestReset::Shutdown).unwrap_err().contains("Restart"));
}

#[test]
fn ordinary_qemu_disk_boot_can_power_off_on_guest_reset() {
    use boxcraft_model::GuestReset;
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("disk.qcow2");
    std::fs::write(&image, "").unwrap();
    let configuration = Definition { architecture: Architecture::X86_64, ..Default::default() };
    let disk_boot = |guest_reset, installer, setup| {
        let config = Definition { guest_reset, ..configuration.clone() };
        preview(&Boot {
            id: MachineId::nil(),
            config: &config,
            dir: dir.path(),
            image: &image,
            key: None,
            data: &[],
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &Passthrough::default(),
            optical: None,
            installer,
            disc_prompt: false,
            floppy: None,
            kernel: None,
            setup,
            virtual_network: None,
        })
        .unwrap()
        .iter()
        .any(|arg| arg == "-no-reboot")
    };
    let setup = |restarts| Setup {
        kernel: None,
        initrd: None,
        restarts,
        append: "",
        seed: None,
        drivers: None,
        online: false,
        tpm: false,
    };
    assert!(!disk_boot(GuestReset::Restart, false, None));
    assert!(disk_boot(GuestReset::Shutdown, false, None));
    assert!(!disk_boot(GuestReset::Shutdown, true, None));
    assert!(!disk_boot(GuestReset::Shutdown, true, Some(setup(true))));
    assert!(disk_boot(GuestReset::Restart, true, Some(setup(false))));
}

#[test]
fn data_disks_fill_the_free_drive_slots_and_a_saved_disc_is_inserted_without_booting_first() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let path = dir.path().join(name);
        fs::write(&path, b"").unwrap();
        path
    };
    let (image, iso) = (file("disk.qcow2"), file("saved.iso"));
    let data = [file("data-a.qcow2"), file("data-b.qcow2"), file("data-c.qcow2")];
    let run: Instance =
        serde_json::from_value(json!({"id":MachineId::nil(),"token":MachineId::nil(),"guided":false,"optical":true}))
            .unwrap();
    let with = |config: Definition, data: &[PathBuf], installer| {
        let plan = Boot {
            id: run.id,
            config: &config,
            dir: dir.path(),
            image: &image,
            key: None,
            data,
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &Passthrough::default(),
            optical: Some(&iso),
            installer,
            disc_prompt: false,
            floppy: None,
            kernel: None,
            setup: None,
            virtual_network: None,
        };
        command(&plan, &run).map(|cmd| cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>())
    };
    let args = |architecture, data: &[PathBuf], installer| {
        with(Definition { architecture, ..Default::default() }, data, installer)
    };
    let has = |args: &[String], part: &str| args.iter().any(|arg| arg.contains(part));
    let modern = args(Architecture::X86_64, &data, false).unwrap();
    for part in [
        "ide-hd,bus=ide.0,unit=0,drive=system",
        "ide-hd,bus=ide.1,unit=0,drive=data0",
        "ide-hd,bus=ide.4,unit=0,drive=data1",
        "ide-hd,bus=ide.5,unit=0,drive=data2",
        "data-c.qcow2",
        "index=2,id=optical2",
    ] {
        assert!(has(&modern, part), "{part}");
    }
    // A saved disc is inserted but the disk boots. Only an installer start boots the disc once.
    assert!(has(&modern, "order=c,menu=on") && !has(&modern, "once=d"));
    // An untouched clock adds nothing, which leaves QEMU's UTC base.
    assert!(!has(&modern, "-rtc"));
    assert!(has(&args(Architecture::X86_64, &data, true).unwrap(), "order=c,once=d"));
    let legacy = args(Architecture::X86, &data[..1], false).unwrap();
    assert!(has(&legacy, "ide-hd,bus=ide.0,unit=1,drive=data0"));
    // Both profiles get a tablet the console can place: on UHCI for a legacy PC, on xHCI otherwise.
    assert!(has(&legacy, "piix3-usb-uhci,id=pointer") && has(&legacy, "usb-tablet,bus=pointer.0"));
    assert!(has(&modern, "qemu-xhci,id=pointer") && has(&modern, "usb-tablet,bus=pointer.0"));
    assert!(args(Architecture::X86, &data[..2], false).unwrap_err().contains("free drive slots"));
    // A 64-bit guest set to IDE is on the legacy PC with its one free slot, and keeps its pointer.
    let machine = |args: &[String], name: &str| args.windows(2).any(|pair| pair[0] == "-machine" && pair[1] == name);
    let ide = Definition {
        architecture: Architecture::X86_64,
        disk_controller: boxcraft_model::DiskController::Ide,
        ..Default::default()
    };
    let old = with(ide.clone(), &data[..1], false).unwrap();
    assert!(machine(&old, "pc") && machine(&modern, "q35") && machine(&legacy, "pc"));
    assert!(has(&old, "ide-hd,bus=ide.0,unit=1,drive=data0") && has(&old, "qemu-xhci,id=pointer"));
    assert!(with(ide, &data[..2], false).unwrap_err().contains("free drive slots"));
    // The guest agent channel follows the guest label unless the machine says otherwise.
    let labelled = |guest: &str, guest_agent| {
        let config =
            Definition { guest: guest.into(), guest_agent, architecture: Architecture::X86_64, ..Default::default() };
        has(&with(config, &[], false).unwrap(), "org.qemu.guest_agent.0")
    };
    assert!(has(&modern, "virtio-serial-pci") && labelled("Debian", None) && !labelled("Debian", Some(false)));
    assert!(!labelled("ReactOS", None) && labelled("ReactOS", Some(true)));
    let dos = Definition { guest: "FreeDOS".into(), architecture: Architecture::X86_64, ..Default::default() };
    assert!(!has(&with(dos, &[], false).unwrap(), "virtio-serial"));
}

#[test]
fn virtio_and_nvme_disks_and_the_random_number_generator_keep_their_pci_slots() {
    use boxcraft_model::DiskController;
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let path = dir.path().join(name);
        fs::write(&path, b"").unwrap();
        path
    };
    let (image, iso) = (file("disk.qcow2"), file("saved.iso"));
    let data = [file("data-a.qcow2"), file("data-b.qcow2")];
    let run: Instance =
        serde_json::from_value(json!({"id":MachineId::nil(),"token":MachineId::nil(),"guided":false,"optical":true}))
            .unwrap();
    let busy_run: Instance = serde_json::from_value(
        json!({"id":MachineId::nil(),"token":MachineId::nil(),"guided":false,"optical":true,"network":true,"balloon":true}),
    )
    .unwrap();
    let start_with = |config: Definition, installer, run: &Instance| {
        let plan = Boot {
            id: run.id,
            config: &config,
            dir: dir.path(),
            image: &image,
            key: None,
            data: &data,
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &Passthrough::default(),
            optical: Some(&iso),
            installer,
            disc_prompt: false,
            floppy: None,
            kernel: None,
            setup: None,
            virtual_network: None,
        };
        let cmd = command(&plan, run).unwrap();
        cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>()
    };
    let start = |config, installer| start_with(config, installer, &run);
    let args = |config| start(config, false);
    let devices = |args: &[String]| -> Vec<String> {
        args.windows(2).filter(|pair| pair[0] == "-device").map(|pair| pair[1].clone()).collect()
    };
    let pinned = |args: &[String]| -> Vec<String> {
        devices(args).into_iter().filter(|device| device.contains(",addr=")).collect()
    };
    let x86 = |disk_controller| Definition {
        architecture: Architecture::X86_64,
        disk_controller,
        network: Network::Disconnected,
        ..Default::default()
    };
    for (controller, model) in [(DiskController::Virtio, VIRTIO_BLOCK), (DiskController::Nvme, "nvme")] {
        let plain = args(x86(controller));
        let listed = devices(&plain);
        assert!(listed.iter().any(|d| d.starts_with(&format!("{model},drive=system")) && d.contains(",addr=0x05")));
        assert!(listed.iter().any(|d| d.starts_with(&format!("{model},drive=data1")) && d.ends_with("addr=0x07")));
        assert!(!listed.iter().any(|d| d.starts_with("ide-hd")), "{listed:?}");
        // The CD stays on the board's SATA ports. The disk is named to the firmware only when it boots first, and
        // an installer start leaves the order to -boot, as a SATA disk does.
        assert!(plain.iter().any(|arg| arg.contains("if=ide,index=2,id=optical2")) && plain.contains(&"-boot".into()));
        let first =
            |args: &[String]| devices(args).iter().any(|d| d.contains("drive=system") && d.contains("bootindex"));
        assert!(first(&plain) && !first(&start(x86(controller), true)));
        // Turning other devices on or off moves none of the devices with a fixed slot.
        let busier = Definition {
            network: Network::Nat,
            guest_agent: Some(true),
            sound: true,
            balloon: true,
            ..x86(controller)
        };
        let busy = start_with(busier, false, &busy_run);
        assert!(devices(&busy).iter().any(|d| d.starts_with("e1000")), "{busy:?}");
        assert!(devices(&busy).iter().any(|d| d.contains("balloon")), "{busy:?}");
        assert_eq!(pinned(&busy), pinned(&plain));
        // Guided setup's answers name a SATA disk, so it is refused before anything is made.
        assert!(preflight(&Definition { name: "Lab".into(), ..x86(controller) }, true).unwrap_err().contains("SATA"));
        let quieter = Definition { guest_agent: Some(false), rng: false, ..x86(controller) };
        assert_eq!(pinned(&args(quieter)), pinned(&plain)[1..]);
    }
    // A new machine has the generator, ahead of every device that takes a free slot.
    let sata = args(x86(DiskController::Sata));
    assert_eq!(devices(&sata)[0], "virtio-rng-pci-non-transitional,rng=rng0,addr=0x04");
    // A machine saved before the setting has none, so its arguments stay as they were. Turning it on only adds it.
    let saved: Definition = serde_json::from_value(json!({
        "name":"Old", "guest":"Linux", "cpus":1, "memory_mib":512, "disk_gib":1, "network":"disconnected",
        "architecture":"x86_64"
    }))
    .unwrap();
    let old = args(saved.clone());
    assert!(!old.iter().any(|arg| arg.contains("rng")) && pinned(&old).is_empty(), "{old:?}");
    let with_rng = args(Definition { rng: true, ..saved });
    let at = with_rng.iter().position(|arg| arg == "-object").unwrap();
    assert_eq!([&with_rng[..at], &with_rng[at + 4..]].concat(), old);
    // A 32-bit machine is always on IDE, whatever is saved.
    assert_eq!(
        DiskBus::of(&Definition { architecture: Architecture::X86, ..x86(DiskController::Virtio) }),
        DiskBus::Ide
    );
}

// The definitions here take this computer's architecture and check the PC's devices.
#[cfg(target_arch = "x86_64")]
#[test]
fn disposable_command_wires_read_only_backing_nodes_and_notice() {
    assert!(!disposable_notice(&[]).contains("Shared folders"));
    assert!(
        !disposable_notice(&[Share { tag: "docs".into(), path: "/tmp".into(), read_only: true }])
            .contains("Shared folders")
    );
    assert!(
        disposable_notice(&[Share { tag: "docs".into(), path: "/tmp".into(), read_only: false }])
            .contains("Shared folders")
    );

    let cfg = Definition { name: "Disp".into(), architecture: Architecture::X86_64, ..Default::default() };
    let dir = Path::new("/tmp/vm");
    let overlay_sys = Path::new("/tmp/vm/disposable-system.qcow2");
    let base_sys = Path::new("/tmp/vm/disk.qcow2");
    let overlay_data = [PathBuf::from("/tmp/vm/disposable-data-0.qcow2")];
    let base_data = [PathBuf::from("/tmp/vm/data-0.qcow2")];
    let devices = Passthrough::default();
    let run = Instance {
        dir: dir.into(),
        token: MachineId::nil(),
        id: MachineId::nil(),
        guided: false,
        optical: false,
        floppy: false,
        network: false,
        clipboard: Default::default(),
        live: false,
        disposable: true,
        emulated: false,
        balloon: false,
        confined: false,
        usb_bus: "pointer.0".into(),
    };
    let plan = Boot {
        id: MachineId::new_v4(),
        config: &cfg,
        dir,
        image: overlay_sys,
        key: None,
        data: &overlay_data,
        forwards: &[],
        shares: &[],
        efi: None,
        devices: &devices,
        optical: None,
        installer: false,
        disc_prompt: false,
        floppy: None,
        kernel: None,
        setup: None,
        virtual_network: None,
    };
    let cmd = command_with_backing_and_usb(
        &plan,
        &run,
        Some(Backing::Disposable { system: base_sys, data: &base_data }),
        false,
        &[],
    )
    .unwrap();
    let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    let blockdevs: Vec<&String> = args.windows(2).filter(|pair| pair[0] == "-blockdev").map(|pair| &pair[1]).collect();
    assert!(blockdevs.iter().any(|b| b.contains("\"node-name\":\"system\"")
        && b.contains("\"read-only\":true")
        && b.contains("disk.qcow2")));
    assert!(blockdevs.iter().any(|b| b.contains("\"node-name\":\"data0\"")
        && b.contains("\"read-only\":true")
        && b.contains("data-0.qcow2")));

    let err = command_with_backing_and_usb(
        &plan,
        &run,
        Some(Backing::Disposable { system: base_sys, data: &[] }),
        false,
        &[],
    )
    .unwrap_err();
    assert!(err.contains("do not match"), "{err}");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn linked_raw_command_wires_read_only_backing_and_landlock_policy() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("legacy.raw");
    std::fs::write(&raw, [0; 512]).unwrap();
    let overlay = dir.path().join("disk.qcow2");
    let cfg = Definition {
        name: "Linked".into(),
        architecture: Architecture::X86_64,
        firmware: boxcraft_model::Firmware::Bios,
        ..Default::default()
    };
    let devices = Passthrough::default();
    let plan = Boot {
        id: MachineId::new_v4(),
        config: &cfg,
        dir: dir.path(),
        image: &overlay,
        key: None,
        data: &[],
        forwards: &[],
        shares: &[],
        efi: None,
        devices: &devices,
        optical: None,
        installer: false,
        disc_prompt: false,
        floppy: None,
        kernel: None,
        setup: None,
        virtual_network: None,
    };
    let run = unstarted(&plan);
    let pinned = Path::new("/proc/self/fd/0");
    let backing = Some(Backing::LinkedRaw { open: pinned, canonical: &raw });
    let cmd = command_with_backing_and_usb(&plan, &run, backing, false, &[]).unwrap();
    let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    let system = args.windows(2).find(|pair| pair[0] == "-blockdev").map(|pair| &pair[1]).unwrap();
    assert!(system.contains("\"driver\":\"raw\""), "{system}");
    assert!(system.contains("\"read-only\":true"), "{system}");
    assert!(system.contains("/proc/self/fd/0"), "{system}");
    let policy = managed_fs_policy_with_backing(&plan, &run, &cmd, backing).unwrap();
    assert!(policy.read_only.contains(&raw.canonicalize().unwrap()), "{:?}", policy.read_only);
    let preview = preview_linked(&plan, &raw).unwrap().join(" ");
    assert!(preview.contains("\"driver\":\"raw\"") && preview.contains("legacy.raw"), "{preview}");
    // Linked start refuses saved kernel and saved USB passthrough.
    let with_kernel = Boot { kernel: Some(&raw), setup: None, ..plan };
    let handle = std::fs::File::open(&raw).unwrap();
    assert!(start_linked(with_kernel, handle, &raw).err().expect("refused").contains("boot on its own"));
    let mut with_usb_cfg = cfg.clone();
    with_usb_cfg.usb_devices.push(boxcraft_model::UsbDevice {
        vendor: "1234".into(),
        product: "5678".into(),
        bus: None,
        port: None,
        label: "Key".into(),
    });
    let with_usb = Boot { config: &with_usb_cfg, setup: None, ..plan };
    let handle = std::fs::File::open(&raw).unwrap();
    assert!(start_linked(with_usb, handle, &raw).err().expect("refused").contains("boot on its own"));
}

#[cfg(target_arch = "x86_64")]
#[test]
fn guided_setup_reaches_the_network_only_for_an_online_recipe_and_never_forwards_ports() {
    let devices = Passthrough::default();
    let forwards = [Forward { protocol: boxcraft_model::Transport::Tcp, host_port: 2222, guest_port: 22 }];
    let card = std::cell::Cell::new(boxcraft_model::NetworkCard::E1000);
    let argv = |network: Network, setup: Option<bool>| {
        let cfg = Definition {
            network,
            network_card: card.get(),
            serial: boxcraft_model::Serial::Log,
            sound: true,
            network_delay_ms: 50,
            clock: Clock::Local,
            ..Default::default()
        };
        let path = Path::new("/nonexistent");
        let setup = setup.map(|online| Setup {
            kernel: Some(path),
            initrd: Some(path),
            restarts: false,
            append: "---",
            seed: None,
            drivers: None,
            online,
            tpm: false,
        });
        let network = wants_network(&cfg, setup.as_ref());
        let run = Instance {
            dir: path.into(),
            token: MachineId::nil(),
            id: MachineId::nil(),
            guided: true,
            optical: false,
            floppy: false,
            network,
            clipboard: Default::default(),
            live: false,
            disposable: false,
            emulated: false,
            balloon: setup.is_none(),
            confined: false,
            usb_bus: "pointer.0".into(),
        };
        let plan = Boot {
            id: run.id,
            config: &cfg,
            dir: path,
            image: path,
            key: None,
            data: &[],
            forwards: &forwards,
            shares: &[],
            efi: None,
            devices: &devices,
            optical: None,
            installer: false,
            disc_prompt: false,
            floppy: None,
            kernel: None,
            setup,
            virtual_network: None,
        };
        let cmd = command(&plan, &run).unwrap();
        cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>()
    };
    let has = |args: &[String], a: &str, b: &str| args.windows(2).any(|pair| pair[0] == a && pair[1] == b);
    // The saved NAT setting and its forwards apply to a disk boot only.
    assert!(has(&argv(Network::Nat, None), "-netdev", "user,id=nat0,hostfwd=tcp:127.0.0.1:2222-:22"));
    // The card is the e1000 until the machine names another.
    card.set(boxcraft_model::NetworkCard::Pcnet);
    assert!(argv(Network::Nat, None).iter().any(|arg| arg.starts_with("pcnet,id=nic0,netdev=nat0,mac=")));
    card.set(boxcraft_model::NetworkCard::E1000);
    assert!(argv(Network::Nat, None).iter().any(|arg| arg.starts_with("e1000,id=nic0,netdev=nat0,mac=")));
    // So does the saved serial port.
    let disk = argv(Network::Nat, None);
    assert!(has(&disk, "-chardev", "file,id=serial0,path=serial.fifo") && has(&disk, "-serial", "chardev:serial0"));
    assert!(!argv(Network::Nat, Some(true)).iter().any(|arg| arg.contains("serial0")));
    // A host-local clock is asked for by name.
    assert!(has(&disk, "-rtc", "base=localtime"));
    // A disk boot with sound plays through an output-only codec and opens no capture stream. An install has no card.
    let expected_sound = sound_arg(None, false);
    assert!(
        disk.iter().any(|arg| arg.starts_with(&expected_sound)) && has(&disk, "-device", "hda-output,audiodev=sound")
    );
    assert!(!disk.iter().any(|arg| arg.contains("hda-duplex") || arg.contains("hda-micro")));
    assert!(!argv(Network::Nat, Some(true)).iter().any(|arg| arg.contains("audiodev") || arg.contains("hda")));
    // Opt-in microphone switches to hda-micro with one input voice on disk boots only, never on guided setup.
    {
        let mic_cfg = Definition { sound: true, microphone: true, ..Default::default() };
        let path = Path::new("/nonexistent");
        let run = Instance {
            dir: path.into(),
            token: MachineId::nil(),
            id: MachineId::nil(),
            guided: false,
            optical: false,
            floppy: false,
            network: false,
            clipboard: Default::default(),
            live: false,
            disposable: false,
            emulated: false,
            balloon: false,
            confined: false,
            usb_bus: "pointer.0".into(),
        };
        let boot = Boot {
            id: run.id,
            config: &mic_cfg,
            dir: path,
            image: path,
            key: None,
            data: &[],
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &devices,
            optical: None,
            installer: false,
            disc_prompt: false,
            floppy: None,
            kernel: None,
            setup: None,
            virtual_network: None,
        };
        let mic_args: Vec<_> =
            command(&boot, &run).unwrap().get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        let expected_mic = sound_arg(None, true);
        assert!(
            mic_args.iter().any(|arg| arg.starts_with(&expected_mic))
                && has(&mic_args, "-device", "hda-micro,audiodev=sound")
        );
        assert!(!mic_args.iter().any(|arg| arg.contains("hda-output")));
        let setup_boot = Boot {
            setup: Some(Setup {
                kernel: Some(path),
                initrd: Some(path),
                restarts: false,
                append: "---",
                seed: None,
                drivers: None,
                online: false,
                tpm: false,
            }),
            ..boot
        };
        let setup_args: Vec<_> =
            command(&setup_boot, &run).unwrap().get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        assert!(!setup_args.iter().any(|arg| arg.contains("audiodev") || arg.contains("hda")));
    }
    // Only a session started with a balloon has the device.
    assert!(has(&disk, BALLOON[0], BALLOON[1]));
    assert!(!argv(Network::Nat, Some(true)).iter().any(|arg| arg.contains("balloon")));
    // The saved delay is one filter-buffer on the adapter, in microseconds, and never part of an install.
    let filter = r#"{"id":"delay0","interval":50000,"netdev":"nat0","position":"head","qom-type":"filter-buffer","queue":"all"}"#;
    assert!(has(&disk, "-object", filter));
    assert!(!argv(Network::Nat, Some(true)).iter().any(|arg| arg.contains("filter-buffer")));
    // A disk boot has the closed, password-only remote display, created before BoxCraft's own display,
    // and nothing in the arguments names an address or a password. Guided setup has no such display.
    let vnc: Vec<_> = disk.iter().filter(|arg| arg.contains("unix:display") || arg.contains("id=remote")).collect();
    assert_eq!(vnc, ["none,id=remote,password=on", "unix:display"]);
    assert_eq!(disk.iter().filter(|arg| *arg == "-vnc").count(), 2);
    for setup in [false, true] {
        let install = argv(Network::Nat, Some(setup));
        assert!(has(&install, "-vnc", "unix:display") && install.iter().filter(|arg| *arg == "-vnc").count() == 1);
    }
    let offline = argv(Network::Nat, Some(false));
    assert!(has(&offline, "-nic", "none") && !offline.iter().any(|arg| arg == "-netdev"));
    let online = argv(Network::Nat, Some(true));
    assert!(has(&online, "-netdev", "user,id=nat0") && !online.iter().any(|arg| arg.contains("hostfwd")));
    // Setup never inherits Host-only or Internal either, and a disk boot applies each saved mode.
    for (mode, disk) in [
        (Network::HostOnly, "user,id=nat0,restrict=on,hostfwd=tcp:127.0.0.1:2222-:22".to_owned()),
        (Network::Internal, internal(Path::new("/"))),
    ] {
        assert!(has(&argv(mode, None), "-netdev", &disk) && has(&argv(mode, None), "-object", filter));
        assert!(
            has(&argv(mode, Some(false)), "-nic", "none") && has(&argv(mode, Some(true)), "-netdev", "user,id=nat0")
        );
    }
}

// The definitions here take this computer's architecture and check the PC's devices.
#[cfg(target_arch = "x86_64")]
#[test]
fn a_floppy_is_drive_a_boots_first_and_is_write_protected_unless_asked() {
    let dir = tempfile::tempdir().unwrap();
    let sized = |name: &str, bytes: u64| {
        let path = dir.path().join(name);
        fs::File::create(&path).unwrap().set_len(bytes).unwrap();
        path
    };
    let (image, iso, disk, odd) =
        (sized("disk.qcow2", 0), sized("setup.iso", 0), sized("boot,1.img", 1_474_560), sized("odd.img", 1_000_000));
    let config = Definition::default();
    let args = |floppy: Option<(&Path, bool)>, optical: Option<&Path>, guided: bool| {
        let run: Instance = serde_json::from_value(
            json!({"id":MachineId::nil(),"token":MachineId::nil(),"guided":guided,"optical":optical.is_some(),"floppy":floppy.is_some() && !guided}),
        )
        .unwrap();
        let plan = Boot {
            id: run.id,
            config: &config,
            dir: dir.path(),
            image: &image,
            data: &[],
            forwards: &[],
            shares: &[],
            efi: None,
            devices: &Passthrough::default(),
            optical,
            installer: optical.is_some(),
            disc_prompt: false,
            floppy,
            kernel: None,
            setup: None,
            key: None,
            virtual_network: None,
        };
        command(&plan, &run).map(|cmd| cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>())
    };
    let has = |args: &[String], part: &str| args.iter().any(|arg| arg.contains(part));
    // No floppy: the arguments are those of a machine saved before the setting existed.
    let none = args(None, Some(&iso), false).unwrap();
    assert!(!has(&none, "floppy") && has(&none, "order=c,once=d,menu=on"));
    let protected = args(Some((&disk, false)), Some(&iso), false).unwrap();
    assert!(
        has(&protected, "if=floppy,index=0,id=floppy0,format=raw,readonly=on,file=") && has(&protected, "boot,,1.img")
    );
    assert!(
        has(&protected, "order=ac,menu=on") && !has(&protected, "once=d"),
        "the floppy boots before the installer disc"
    );
    assert!(has(&args(Some((&disk, true)), None, false).unwrap(), "id=floppy0,format=raw,readonly=off"));
    // A session recorded without a drive, such as guided setup, gets none.
    assert!(!has(&args(Some((&disk, false)), None, true).unwrap(), "floppy"));
    for bad in [odd.as_path(), dir.path(), &dir.path().join("missing.img")] {
        assert!(args(Some((bad, false)), None, false).is_err(), "{}", bad.display());
    }
    assert_eq!(qemu::eject_floppy()["arguments"], json!({"device":"floppy0","force":true}));
    let insert = qemu::insert_floppy("/a.img", false);
    assert_eq!(
        (insert["execute"].as_str(), insert["arguments"]["read-only-mode"].as_str()),
        (Some("blockdev-change-medium"), Some("read-only"))
    );
    assert_eq!(qemu::insert_floppy("/a.img", true)["arguments"]["read-only-mode"], "read-write");
}

#[test]
fn an_arm_disk_guest_gets_the_virt_board_with_virtio_drives_and_boot_indexes_and_unchecked_features_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let path = dir.path().join(name);
        fs::write(&path, b"").unwrap();
        path
    };
    let (image, iso, data) = (file("disk.qcow2"), file("setup.iso"), [file("data.qcow2")]);
    let efi = (file("code.fd"), file("vars.fd"));
    let config =
        Definition { architecture: Architecture::Aarch64, network: Network::Nat, cpus: 2, ..Default::default() };
    let run: Instance = serde_json::from_value(
        json!({"id":MachineId::nil(),"token":MachineId::nil(),"guided":false,"optical":true,"network":true}),
    )
    .unwrap();
    let devices = Passthrough::default();
    let plan = |installer: bool| Boot {
        id: run.id,
        config: &config,
        dir: dir.path(),
        image: &image,
        key: None,
        data: &data,
        forwards: &[],
        shares: &[],
        efi: Some(&efi),
        devices: &devices,
        optical: Some(&iso),
        installer,
        disc_prompt: false,
        floppy: None,
        kernel: None,
        setup: None,
        virtual_network: None,
    };
    let args = |installer: bool| {
        let cmd = command(&plan(installer), &run).unwrap();
        cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>()
    };
    let has = |args: &[String], part: &str| args.iter().any(|arg| arg.contains(part));
    let installer = args(true);
    // The Arm board has no IDE and no boot order. Its firmware starts the disc once, ahead of the disk.
    for part in [
        "virt",
        "virtio-blk-pci,drive=system,bootindex=1",
        "virtio-blk-pci,drive=data0",
        "scsi-cd,drive=optical2,bus=scsi.0,bootindex=0",
        "usb-kbd",
        "virtio-net-pci,id=nic0",
        "if=pflash,unit=1,format=raw,readonly=off",
    ] {
        assert!(has(&installer, part), "{part}");
    }
    assert!(!has(&installer, "ide") && !has(&installer, "-boot") && !has(&installer, "e1000"), "{installer:?}");
    // A saved disc is only inserted: the disk boots first.
    assert!(has(&args(false), "scsi-cd,drive=optical2,bus=scsi.0,bootindex=2"));
    // Windows has no VirtIO storage driver, so its disk is NVMe and its disc a USB drive.
    let windows_guest = Definition { guest: "Windows 11".into(), ..config.clone() };
    let cmd = command(&Boot { config: &windows_guest, ..plan(true) }, &run).unwrap();
    let windows: Vec<_> = cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    for part in [
        "nvme,drive=system,serial=boxcraft-system,bootindex=1",
        "nvme,drive=data0,serial=boxcraft-data0",
        "usb-storage,drive=optical2,bus=pointer.0,removable=on,bootindex=0",
    ] {
        assert!(has(&windows, part), "{part}");
    }
    assert!(!has(&windows, "virtio-blk") && !has(&windows, "scsi-cd"), "{windows:?}");
    // It has no VirtIO graphics driver either, so Automatic means the plain framebuffer for it and
    // VirtIO graphics for other guests. A display chosen by name is kept.
    assert!(has(&windows, "ramfb") && !has(&windows, "virtio-gpu"), "{windows:?}");
    assert!(has(&installer, "virtio-gpu-pci") && !has(&installer, "ramfb"), "{installer:?}");
    let chosen =
        Definition { guest: "Windows 11".into(), display: boxcraft_model::DisplayAdapter::Virtio, ..config.clone() };
    let cmd = command(&Boot { config: &chosen, ..plan(true) }, &run).unwrap();
    assert!(cmd.get_args().any(|arg| arg == "virtio-gpu-pci"));
    // The board has no ISA bus, so its TPM is the platform device.
    let with_tpm = Definition { guest: "Windows 11".into(), tpm: true, ..config.clone() };
    let cmd = command(&Boot { config: &with_tpm, ..plan(false) }, &run).unwrap();
    let with_tpm: Vec<_> = cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    assert!(has(&with_tpm, "tpm-tis-device,tpmdev=tpm0,ppi=off") && has(&with_tpm, "path=tpm.sock"), "{with_tpm:?}");
    assert!(!with_tpm.iter().any(|arg| arg.starts_with("tpm-tis,")), "{with_tpm:?}");
    // Guided Windows setup adds the answer disc as a second USB drive that is never booted first,
    // and is the only guided setup the board takes.
    let seed = file("seed.iso");
    let setup = || Setup {
        kernel: None,
        initrd: None,
        restarts: true,
        append: "",
        seed: Some(&seed),
        drivers: None,
        online: false,
        tpm: false,
    };
    let guided: Instance =
        serde_json::from_value(json!({"id":MachineId::nil(),"token":MachineId::nil(),"guided":true,"optical":true}))
            .unwrap();
    let answered = Boot { config: &windows_guest, setup: Some(setup()), ..plan(true) };
    let cmd = command(&answered, &guided).unwrap();
    let args: Vec<_> = cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    for part in [
        "usb-storage,drive=optical2,bus=pointer.0,removable=on,bootindex=0",
        "usb-storage,drive=optical3,bus=pointer.0,removable=on,bootindex=3",
        "file:install.log",
    ] {
        assert!(has(&args, part), "{part}");
    }
    assert!(has(&args, "none") && !has(&args, "netdev"), "{args:?}");
    assert!(!has(&args, "optical4") && !has(&args, "virtserialport,chardev=installport,name=boxcraft.install"));
    assert_eq!(unavailable_here(&answered, &guided), Ok(()));
    // Setup has no VirtIO graphics driver, so it keeps the framebuffer when guided setup has already
    // picked VirtIO graphics for the starts from disk that follow.
    let picked = Boot { config: &chosen, setup: Some(setup()), ..plan(true) };
    let args: Vec<_> =
        command(&picked, &guided).unwrap().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert!(has(&args, "ramfb") && !has(&args, "virtio-gpu-pci"), "{args:?}");
    // The driver disc is a third USB drive after the others, and setup still has no network adapter.
    let drivers = file("drivers.iso");
    let with_drivers = || Setup { drivers: Some(&drivers), ..setup() };
    let cmd = command(&Boot { config: &windows_guest, setup: Some(with_drivers()), ..plan(true) }, &guided).unwrap();
    let args: Vec<_> = cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    for part in [
        "usb-storage,drive=optical2,bus=pointer.0,removable=on,bootindex=0",
        "usb-storage,drive=optical3,bus=pointer.0,removable=on,bootindex=3",
        "usb-storage,drive=optical4,bus=pointer.0,removable=on,bootindex=4",
        "drivers.iso",
        "virtserialport,chardev=installport,name=boxcraft.install",
        "file,id=installport,path=install-port.log",
    ] {
        assert!(has(&args, part), "{part}");
    }
    assert!(has(&args, "none") && !has(&args, "netdev"), "{args:?}");
    // No other guest takes one: it is refused instead of being left out.
    assert!(command(&Boot { setup: Some(with_drivers()), ..plan(true) }, &guided).is_err());
    // Guided Linux setup boots the installer's kernel on the same VirtIO devices a disk boot gets,
    // with the answer disc on the SCSI controller after the installer, and nothing else.
    let kernel = file("vmlinuz");
    let linux =
        || Setup { kernel: Some(&kernel), initrd: Some(&kernel), restarts: false, append: "quiet ---", ..setup() };
    let installing = Boot { setup: Some(linux()), ..plan(true) };
    assert_eq!(unavailable_here(&installing, &guided), Ok(()));
    let cmd = command(&installing, &guided).unwrap();
    let args: Vec<_> = cmd.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    for part in [
        "-kernel",
        "virtio-blk-pci,drive=system,bootindex=1",
        "scsi-cd,drive=optical2,bus=scsi.0,bootindex=0",
        "scsi-cd,drive=optical3,bus=scsi.0,bootindex=3",
        "file:install.log",
        "-no-reboot",
    ] {
        assert!(has(&args, part), "{part}");
    }
    assert!(!has(&args, "usb-storage") && !has(&args, "netdev"), "{args:?}");
    // Windows takes no kernel, and a PC's guided setup is not offered on this host.
    let windows_kernel = Boot { config: &windows_guest, setup: Some(linux()), ..plan(true) };
    assert!(unavailable_here(&windows_kernel, &guided).unwrap_err().starts_with("Guided setup for a QEMU disk guest"));
    let pc = Definition { architecture: Architecture::X86_64, ..config.clone() };
    let pc_setup = Boot { config: &pc, setup: Some(linux()), ..plan(true) };
    assert!(unavailable_here(&pc_setup, &guided).unwrap_err().starts_with("Guided setup for a QEMU disk guest"));
    if cfg!(target_os = "macos") {
        assert!(has(&installer, "hvf") && !has(&installer, "tcg"));
    }
    // QEMU for Windows has no image locks and cannot detach.
    assert_eq!(has(&installer, r#""locking":"on""#), cfg!(unix));
    assert_eq!(has(&installer, "-daemonize"), cfg!(unix));
    // A manual start from a disc that waits for a key keeps a capped serial log to see the firmware
    // start it, on a machine with no serial port of its own. Other starts get no port they did not ask for.
    let waiting = Boot { disc_prompt: true, ..plan(true) };
    let cmd = command(&waiting, &run).unwrap();
    assert_eq!(cmd.get_args().any(|arg| arg == "chardev:serial0"), cfg!(unix));
    assert!(!has(&installer, "serial0"));
    assert_eq!(unavailable_here(&waiting, &run), Ok(()));
    // The key follows the firmware starting the disc, and nothing else it starts.
    assert!(starts_disc(b"BdsDxe: loading Boot0001\r\nBdsDxe: starting Boot0001 \"UEFI QEMU DVD-ROM\"\r\n"));
    assert!(starts_disc(b"BdsDxe: starting Boot0002 \"UEFI QEMU USB HARDDRIVE\" from PciRoot(0x0)\r\n"));
    for other in [
        &b"BdsDxe: loading Boot0001 \"UEFI QEMU DVD-ROM\"\r\n"[..],
        b"BdsDxe: starting Boot0003 \"UEFI NVMe disk\"\n",
        b"",
    ] {
        assert!(!starts_disc(other));
    }
    // What has only been checked on Linux is refused by name before QEMU starts, never left out.
    assert_eq!(unavailable_here(&plan(true), &run), Ok(()));
    // Off Linux, a start from disk refuses each saved setting with the reason `create` and `edit` give for it.
    // Linux has them all and never asks.
    // A Mac has the serial port too.
    for (config, what, refused) in [
        (
            Definition { balloon: true, ..config.clone() },
            "The memory balloon for a QEMU disk guest",
            cfg!(not(target_os = "linux")),
        ),
        (
            Definition { sound: true, ..config.clone() },
            "Sound for a QEMU disk guest",
            cfg!(not(any(target_os = "linux", target_os = "macos"))),
        ),
        (
            Definition { serial: boxcraft_model::Serial::Log, ..config.clone() },
            "A serial port for a QEMU disk guest",
            cfg!(not(any(target_os = "linux", target_os = "macos"))),
        ),
    ] {
        let saved = unsupported(&config).into_iter().next().map(|(_, why)| why);
        assert_eq!(saved.as_ref().is_some_and(|why| why.starts_with(what)), refused, "{saved:?}");
        assert_eq!(saved.is_some(), refused, "{saved:?}");
        assert_eq!(unavailable_here(&Boot { config: &config, ..plan(false) }, &run).err(), saved);
    }
    // A Mac's QEMU relays clipboard text over the console's display connection, as on Linux, and
    // the guest gets the agent port for it. One direction is enough.
    let sharing: Instance = serde_json::from_value(json!({
        "id":MachineId::nil(),"token":MachineId::nil(),"guided":false,"optical":false,"clipboard":{"to_host":true}
    }))
    .unwrap();
    // The start reads the saved setting, which a disk start copies into the instance. Linux never asks.
    let shared_clipboard = Definition { clipboard: sharing.clipboard, ..config.clone() };
    assert_eq!(
        unavailable_here(&Boot { config: &shared_clipboard, ..plan(true) }, &sharing).is_ok(),
        cfg!(any(target_os = "macos", target_os = "linux"))
    );
    let args: Vec<_> =
        command(&plan(true), &sharing).unwrap().get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
    assert!(has(&args, "virtserialport,chardev=vdagent,name=com.redhat.spice.0"), "{args:?}");
    // QEMU serves folders over 9p on a Mac as on Linux. Elsewhere they are refused, in the plural.
    let folder = dir.path().canonicalize().unwrap();
    let shares = [Share { tag: "docs".into(), path: folder.to_str().unwrap().into(), read_only: true }];
    let shared = Boot { shares: &shares, ..plan(false) };
    let refused = unavailable_here(&shared, &run);
    assert_eq!(refused.is_ok(), cfg!(target_os = "macos"), "{refused:?}");
    match refused {
        Ok(()) => {
            let cmd = command(&shared, &run).unwrap();
            let export = "mount_tag=docs,security_model=none,readonly=on";
            assert!(cmd.get_args().any(|arg| arg.to_string_lossy().contains(export)));
        }
        Err(refused) => assert!(refused.starts_with("Shared folders for a QEMU disk guest need a "), "{refused}"),
    }
}

#[test]
fn a_completion_line_on_the_install_port_counts_as_a_finished_install() {
    let root = tempfile::tempdir().unwrap();
    let id = MachineId::new_v4();
    let run = Instance {
        dir: root.path().into(),
        ..serde_json::from_value(json!({"id":id,"token":id,"guided":true,"optical":true})).unwrap()
    };
    assert!(!run.installed());
    // Windows on Arm writes nothing on the board's serial port, only on its VirtIO serial port.
    fs::write(root.path().join(INSTALL_LOG), "UEFI firmware lines\n").unwrap();
    fs::write(root.path().join(INSTALL_PORT_LOG), "noise\r\nBOXCRAFT_INSTALLED \r\n").unwrap();
    assert!(run.installed());
    fs::write(root.path().join(INSTALL_PORT_LOG), "BOXCRAFT_INSTALLED_NOT").unwrap();
    assert!(!run.installed());
    fs::remove_file(root.path().join(INSTALL_PORT_LOG)).unwrap();
    // As Fedora on the Arm board wrote it, right after the firmware cleared the screen.
    fs::write(
        root.path().join(INSTALL_LOG),
        "Tcg2 - Not Found\r\n\x1b[2J\x1b[001;001H\x1b[=3h\x1b[8;042;160tBOXCRAFT_INSTALLED\r\n",
    )
    .unwrap();
    assert!(run.installed());
    fs::write(root.path().join(INSTALL_LOG), "\x1b[2Jnot BOXCRAFT_INSTALLED\r\n\x1b[2J").unwrap();
    assert!(!run.installed());
}

#[test]
fn a_windows_guest_is_named_by_its_version_not_its_registry_name() {
    let clean = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    // As a Windows 11 guest's agent answered (qemu-ga 0.1.302, build 26300).
    let eleven = json!({"name":"Microsoft Windows","version":"Microsoft Windows 11","pretty-name":"Windows 10 Pro",
        "version-id":"11","id":"mswindows","kernel-release":"26300"});
    assert_eq!(os_name(&eleven, clean), "Windows 11 Pro");
    let ten = json!({"pretty-name":"Windows 10 Pro","version-id":"10","id":"mswindows"});
    assert_eq!(os_name(&ten, clean), "Windows 10 Pro");
    // Other guests keep their own name, and one without it is named from its parts.
    let linux = json!({"pretty-name":"Windows 10 lookalike","version-id":"11","id":"fedora"});
    assert_eq!(os_name(&linux, clean), "Windows 10 lookalike");
    assert_eq!(os_name(&json!({"name":"Alpine Linux","version":"3.25"}), clean), "Alpine Linux 3.25");
}

#[cfg(target_os = "linux")]
#[test]
fn managed_fs_policy_covers_setup_shares_tap_and_opts_out_incompatible_modes() {
    let dir = Path::new("/tmp/vm-dir");
    let image = dir.join("disk.qcow2");
    let extra = [PathBuf::from("/tmp/extra-data.qcow2")];
    let efi = (PathBuf::from("/usr/share/OVMF/OVMF_CODE.fd"), dir.join("vars.fd"));
    let shares = [
        Share { tag: "ro".into(), path: "/srv/ro".into(), read_only: true },
        Share { tag: "rw".into(), path: "/srv/rw".into(), read_only: false },
    ];
    let cfg = Definition { network: Network::Bridged, ..Default::default() };
    let run = Instance {
        dir: dir.to_path_buf(),
        token: MachineId::nil(),
        id: MachineId::nil(),
        guided: false,
        optical: true,
        floppy: false,
        network: true,
        clipboard: Default::default(),
        live: false,
        disposable: false,
        emulated: false,
        balloon: false,
        confined: false,
        usb_bus: "pointer.0".into(),
    };
    let plan = Boot {
        id: MachineId::nil(),
        config: &cfg,
        dir,
        image: &image,
        data: &extra,
        efi: Some(&efi),
        optical: Some(Path::new("/srv/boot.iso")),
        floppy: None,
        kernel: None,
        installer: false,
        disc_prompt: false,
        forwards: &[],
        shares: &shares,
        devices: &Passthrough::default(),
        setup: None,
        key: None,
        virtual_network: None,
    };
    let mut tap_cmd = Command::new("/usr/bin/qemu-system-x86_64");
    tap_cmd.args(["-netdev", "tap,id=nat0,ifname=tap0"]);
    let tap_policy = managed_fs_policy(&plan, &run, &tap_cmd).unwrap();
    assert!(tap_policy.devices.contains(&PathBuf::from("/dev/net/tun")));
    assert!(tap_policy.read_only.contains(&PathBuf::from("/srv/ro")));
    assert!(tap_policy.read_write.contains(&PathBuf::from("/srv/rw")));
    assert!(tap_policy.read_write.contains(&PathBuf::from("/tmp/extra-data.qcow2")));

    let mut helper_cmd = Command::new("/usr/bin/qemu-system-x86_64");
    helper_cmd.args(["-netdev", "bridge,id=nat0,br=br0"]);
    assert!(managed_fs_policy(&plan, &run, &helper_cmd).is_none());

    let setup = Setup {
        seed: Some(Path::new("/dev/shm/seed.iso")),
        drivers: Some(Path::new("/var/tmp/drivers.iso")),
        kernel: Some(Path::new("/var/tmp/vmlinuz")),
        initrd: Some(Path::new("/var/tmp/initrd")),
        append: "console=ttyS0",
        online: false,
        restarts: false,
        tpm: false,
    };
    let mut setup_plan = plan;
    setup_plan.setup = Some(setup);
    let setup_policy = managed_fs_policy(&setup_plan, &run, &tap_cmd).unwrap();
    assert!(setup_policy.read_only.contains(&PathBuf::from("/dev/shm/seed.iso")));
    assert!(setup_policy.read_only.contains(&PathBuf::from("/var/tmp/vmlinuz")));
    assert!(!setup_policy.read_only.contains(&PathBuf::from("/srv/ro")));

    // Saved USB devices opt out of Landlock confinement so QEMU can open /dev/bus/usb.
    let mut with_usb_cfg = cfg.clone();
    with_usb_cfg.usb_devices.push("1050:0407".parse().unwrap());
    let usb_plan = Boot { config: &with_usb_cfg, setup: None, ..setup_plan };
    assert!(managed_fs_policy(&usb_plan, &run, &tap_cmd).is_none());
}

#[cfg(all(test, unix))]
#[test]
fn qmp_usb_attach_list_and_detach_and_boot_args_work_on_disk_guests() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let id = MachineId::new_v4();
    let image = dir.path().join("disk.qcow2");
    fs::write(&image, b"qcow2").unwrap();

    let ready_dev = Device {
        id: "1:4:1050:0407".into(),
        label: "Security Key".into(),
        gpu: false,
        bus: Some(1),
        port: Some("1.2".into()),
        vendor: Some("1050".into()),
        product: Some("0407".into()),
        blocked: None,
        steps: Vec::new(),
        warnings: Vec::new(),
        guide: Vec::new(),
    };
    let blocked_dev =
        Device { blocked: Some("Input, storage and hub interfaces are protected".into()), ..ready_dev.clone() };

    // Boot resolution attaches saved device on pointer.0 (Q35) and warns on missing/non-Linux without failing.
    let cfg = Definition {
        name: "Lab".into(),
        usb_devices: vec![
            boxcraft_model::UsbDevice {
                vendor: "1050".into(),
                product: "0407".into(),
                bus: Some(1),
                port: Some("1.2".into()),
                label: "Key".into(),
            },
            "dead:beef".parse().unwrap(),
        ],
        ..Default::default()
    };
    let devices = Passthrough::default();
    let plan = Boot {
        id,
        config: &cfg,
        dir: dir.path(),
        image: &image,
        key: None,
        data: &[],
        forwards: &[],
        shares: &[],
        efi: None,
        devices: &devices,
        optical: None,
        installer: false,
        disc_prompt: false,
        floppy: None,
        kernel: None,
        setup: None,
        virtual_network: None,
    };
    let (attached, warnings) = resolve_boot_usb(&plan, std::slice::from_ref(&ready_dev), true).unwrap();
    assert_eq!(attached.len(), 1);
    assert_eq!(warnings.len(), 1);
    let (_, non_linux_warnings) = resolve_boot_usb(&plan, &[], false).unwrap();
    assert!(non_linux_warnings[0].contains("Linux x86-64"));
    // Unresolved sibling ownership skips saved USB devices safely with a warning.
    let busy_devices = Passthrough { held_usb_error: Some("sibling busy".into()), ..Passthrough::default() };
    let busy_plan = Boot { devices: &busy_devices, setup: None, ..plan };
    let (busy_attached, busy_warnings) = resolve_boot_usb(&busy_plan, std::slice::from_ref(&ready_dev), true).unwrap();
    assert!(busy_attached.is_empty());
    assert!(busy_warnings[0].contains("sibling busy"));
    // Explicit one-session --usb held by another guest is refused.
    let conflict_devices = Passthrough {
        usb: Some(ready_dev.id.clone()),
        held_usb: vec![(ready_dev.id.clone(), "Other VM".into())],
        ..Passthrough::default()
    };
    let conflict_plan = Boot { devices: &conflict_devices, setup: None, ..plan };
    assert!(resolve_boot_usb(&conflict_plan, std::slice::from_ref(&ready_dev), true).unwrap_err().contains("Other VM"));

    let run = unstarted(&plan);
    let cmd = command_with_backing_and_usb(&plan, &run, None, false, &attached).unwrap();
    let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert!(
        args.iter().any(|a| a
            == "usb-host,id=usb-1050-0407-b1-1_2,bus=pointer.0,hostbus=1,hostaddr=4,vendorid=0x1050,productid=0x0407"),
        "{args:?}"
    );

    // 32-bit x86 (which uses piix3-usb-uhci for its pointer) adds qemu-xhci,id=usb when host USB devices are attached.
    let legacy_cfg = Definition { architecture: Architecture::X86, ..cfg.clone() };
    let legacy_plan = Boot { config: &legacy_cfg, ..plan };
    let legacy_cmd = command_with_backing_and_usb(&legacy_plan, &run, None, false, &attached).unwrap();
    let legacy_args: Vec<String> = legacy_cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert!(legacy_args.iter().any(|a| a == "qemu-xhci,id=usb"));
    assert!(legacy_args.iter().any(|a| a.contains("bus=usb.0,hostbus=1,hostaddr=4")));

    // Guard errors for guided, live, GPU, confined, and blocked devices are refused clearly.
    let guided_run = Instance { guided: true, ..run.clone() };
    assert!(guided_run.attach_usb(&ready_dev, None).unwrap_err().contains("guided setup"));
    let live_run = Instance { live: true, ..run.clone() };
    assert!(live_run.attach_usb(&ready_dev, None).unwrap_err().contains("persistent disk"));
    let gpu_dev = Device { gpu: true, ..ready_dev.clone() };
    assert!(run.attach_usb(&gpu_dev, None).unwrap_err().contains("PCI GPU"));
    let confined_run = Instance { confined: true, ..run.clone() };
    assert!(confined_run.attach_usb(&ready_dev, None).unwrap_err().contains("filesystem confinement"));
    assert!(run.attach_usb(&blocked_dev, None).unwrap_err().contains("protected"));

    // Live QMP attach -> duplicate check -> attached_usb -> detach -> missing-detach over a real Unix socket.
    let qmp_path = dir.path().join("commands");
    let listener = UnixListener::bind(&qmp_path).unwrap();
    let mut waiter = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "managed::a_process_that_waits", &run.name()])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    fs::write(dir.path().join("qemu.pid"), waiter.id().to_string()).unwrap();

    let expected_name = run.name();
    let server = std::thread::spawn(move || {
        let mut present: Vec<String> = Vec::new();
        for _ in 0..6 {
            let (mut stream, _) = listener.accept().unwrap();
            writeln!(stream, r#"{{"QMP":{{"version":{{"qemu":{{"micro":0,"minor":0,"major":11}}}}}}}}"#).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 {
                let req: Value = serde_json::from_str(&line).unwrap();
                match req["execute"].as_str().unwrap_or_default() {
                    "qmp_capabilities" => writeln!(stream, r#"{{"return":{{}}}}"#).unwrap(),
                    "query-name" => writeln!(stream, "{}", json!({"return": {"name": expected_name}})).unwrap(),
                    "qom-list" => {
                        let entries: Vec<Value> =
                            present.iter().map(|name| json!({"name": name, "type": "child<usb-host>"})).collect();
                        writeln!(stream, "{}", json!({"return": entries})).unwrap();
                    }
                    "device_add" => {
                        let dev_id = req["arguments"]["id"].as_str().unwrap().to_owned();
                        assert_eq!(req["arguments"]["driver"], "usb-host");
                        assert_eq!(req["arguments"]["bus"], "pointer.0");
                        assert_eq!(req["arguments"]["hostbus"], 1);
                        assert_eq!(req["arguments"]["hostaddr"], 4);
                        present.push(dev_id);
                        writeln!(stream, r#"{{"return":{{}}}}"#).unwrap();
                    }
                    "device_del" => {
                        let dev_id = req["arguments"]["id"].as_str().unwrap();
                        present.retain(|item| item != dev_id);
                        writeln!(stream, r#"{{"return":{{}}}}"#).unwrap();
                    }
                    other => panic!("unexpected QMP command {other}"),
                }
                line.clear();
            }
        }
    });

    let live_attached = run.attach_usb(&ready_dev, None).unwrap();
    assert_eq!(live_attached.id, "usb-1050-0407-b1-a4");
    assert!(run.attach_usb(&ready_dev, None).unwrap_err().contains("already attached"));
    assert_eq!(run.attached_usb().unwrap(), vec![live_attached.clone()]);
    let detached = run.detach_usb("1050:0407@1-1.2").unwrap();
    assert_eq!(detached.id, live_attached.id);
    assert!(run.detach_usb("1050:0407").unwrap_err().contains("not attached"));
    // If persisting the hot-plug suspend guard fails, attach_usb rolls back both QEMU and tracked state.
    fs::write(dir.path().join("launch.json"), "{corrupt").unwrap();
    assert!(run.attach_usb(&ready_dev, None).unwrap_err().contains("suspend guard"));
    assert!(run.attached_usb().unwrap().is_empty());

    let _ = waiter.kill();
    let _ = waiter.wait();
    server.join().unwrap();
}
