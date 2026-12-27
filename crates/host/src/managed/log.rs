//! A bounded troubleshooting log in the machine directory. It records BoxCraft's
//! start, stop and failure lines and what QEMU prints while starting. It never
//! holds the command line, guest display or serial output, or host paths outside
//! the machine directory.
use super::{Instance, checked_path};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

const CAP: u64 = 64 * 1024;
const NAME: &str = "boxcraft.log";
const OLD: &str = "boxcraft.log.1";
const HIDDEN: &str = "<host path>";

/// The current UTC time, as `2026-12-20 08:31:55Z`. Automatic snapshot and capture names are made
/// from it, so it never follows the host's time zone.
pub fn stamp() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ").to_string()
}

/// Keep names inside the machine directory, hide every other absolute path.
fn scrub(dir: &Path, known: &[&Path], text: &str) -> String {
    let dir = dir.to_string_lossy();
    let mut text = text.replace(&format!("{dir}/"), "").replace(&*dir, "<machine folder>");
    // Paths BoxCraft passed may contain spaces, which the scan below cannot delimit.
    for path in known {
        text = text.replace(&*path.to_string_lossy(), HIDDEN);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut prev = ' ';
    while let Some(c) = chars.next() {
        let starts = c == '/'
            && (prev.is_whitespace() || "'\"=:,([<".contains(prev))
            && chars.peek().is_some_and(|n| n.is_alphanumeric() || "._~".contains(*n));
        if starts {
            while chars.next_if(|n| !n.is_whitespace() && !"'\",:)]>".contains(*n)).is_some() {}
            out.push_str(HIDDEN);
        } else {
            out.push(c);
        }
        prev = c;
    }
    out
}

fn append(dir: &Path, entry: &str) -> io::Result<()> {
    let path = checked_path(dir, NAME, false)?;
    if path.metadata().is_ok_and(|m| m.len() + entry.len() as u64 > CAP) {
        fs::rename(&path, checked_path(dir, OLD, false)?)?;
    }
    let mut options = File::options();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(entry.as_bytes())
}

/// Best effort. A full disk or odd directory must never block a guest operation.
pub fn record(dir: &Path, known: &[&Path], event: &str) {
    let event: String = scrub(dir, known, event.trim()).chars().take(2000).collect();
    let _ = append(dir, &format!("{} {}\n", stamp(), event.replace('\n', "\n    ")));
}

fn text(dir: &Path) -> io::Result<String> {
    let mut data = Vec::new();
    for name in [OLD, NAME] {
        match File::open(checked_path(dir, name, false)?) {
            Ok(file) => drop(file.take(2 * CAP).read_to_end(&mut data)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

/// QEMU runs detached, so its exit is written when the next start or reader notices it.
pub(super) fn note_stop(dir: &Path, run: &Instance) {
    let Ok(log) = text(dir) else { return };
    let last = log.lines().rev().find(|line| !line.starts_with(' ')).unwrap_or("");
    if last.is_empty() || last.contains(" Start failed.") || last.contains(" Guest stopped") {
        return;
    }
    match run.try_wait() {
        Ok(Some(exit)) if exit.success() => record(dir, &[], "Guest stopped. QEMU exited normally before this entry."),
        Ok(Some(_)) => record(dir, &[], "Guest stopped. QEMU ended without an orderly exit before this entry."),
        _ => {}
    }
}

/// Read existing launch logs without recording or rotating stop entries.
pub fn read_only(dir: &Path) -> Result<String, String> {
    text(dir).map_err(|e| e.to_string())
}

/// The last launches, oldest first. At most two files of 64 KiB.
pub fn read(dir: &Path, id: boxcraft_model::MachineId) -> Result<String, String> {
    if let Ok(run) = Instance::load(dir, id) {
        note_stop(dir, &run);
    }
    text(dir).map_err(|e| e.to_string())
}

#[cfg(unix)]
#[test]
fn log_hides_outside_paths_rotates_and_notes_an_observed_stop() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let iso = Path::new("/home/someone/My ISOs/alpine.iso");
    let noisy = format!(
        "qemu: -drive file={0}: Could not open '{0}': No such file\n{1}/disk.qcow2 I/O error, see /usr/share/OVMF/x.fd, http://example.org/a",
        iso.display(),
        dir.display()
    );
    assert_eq!(
        scrub(dir, &[iso], &noisy),
        "qemu: -drive file=<host path>: Could not open '<host path>': No such file\ndisk.qcow2 I/O error, see <host path>, http://example.org/a"
    );
    record(dir, &[iso], &format!("Start failed. {noisy}"));
    let log = read(dir, boxcraft_model::MachineId::new_v4()).unwrap();
    assert!(log.contains("Z Start failed. qemu") && log.contains("\n    disk.qcow2") && !log.contains("someone"));

    let id = boxcraft_model::MachineId::new_v4();
    let run = Instance {
        dir: dir.into(),
        token: id,
        id,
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
    serde_json::to_writer(File::create(dir.join("runtime.json")).unwrap(), &run).unwrap();
    record(dir, &[], "QEMU started.");
    assert!(!read_only(dir).unwrap().contains("Guest stopped"), "read_only must not append stop entries");
    assert!(read(dir, id).unwrap().ends_with("Guest stopped. QEMU exited normally before this entry.\n"));
    assert_eq!(read(dir, id).unwrap().matches("Guest stopped").count(), 1);

    for _ in 0..200 {
        record(dir, &[], &"x".repeat(1999));
    }
    let sizes = [NAME, OLD].map(|name| dir.join(name).metadata().unwrap().len());
    assert!(sizes.iter().all(|size| *size <= CAP), "{sizes:?}");
    std::os::unix::fs::symlink("/etc/hostname", dir.join("link")).unwrap();
    fs::rename(dir.join("link"), dir.join(NAME)).unwrap();
    assert!(read(dir, id).is_err(), "a linked log is never followed");
}
