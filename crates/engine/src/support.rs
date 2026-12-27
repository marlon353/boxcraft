//! A redacted support bundle: a ZIP of text files describing this installation and the chosen
//! machines. BoxCraft only writes the file. Every entry is text, so the preview is the content.
use crate::{Host, MachineId, Manager};
use serde_json::{Value, json};
use std::{fs, io::Write, path::Path, process::Command};

const README: &str = "BoxCraft support bundle

BoxCraft wrote this file on your computer and sent it nowhere.
Read it before you share it.

Included
- installation.json: BoxCraft version, host OS, architecture and memory,
  the hypervisor probe and its reason, versions of the tools BoxCraft
  runs, and the GPU passthrough and 3D display readiness reports where
  the host has them.
- machines/N/machine.json: the definition with its name and guest label
  as you typed them, its disk engine, display render backend status,
  path-free live CPU/memory/disk/network counters when running, and the
  names and sizes of the files in the machine folder.
- machines/N/boxcraft.log: the troubleshooting log, where the host keeps
  one.

Removed or replaced
- Your home folder, the library folder and shared-folder paths.
- MAC addresses, and the part of each machine ID the MAC address is
  derived from.
- The notes of a machine, which can hold anything you typed there.

Never included
- Guest disk contents, firmware variables, snapshots, screenshots, serial
  output, captured network traffic, the clipboard, installer media and
  passwords.

Machine names, guest labels, share tags, port forwards and the remote
display port and address are included as saved. QEMU messages in a log can name host devices.
";

const TOOLS: &[(&str, &str)] = if cfg!(target_os = "linux") {
    &[
        ("qemu-system-x86_64", "--version"),
        ("qemu-system-aarch64", "--version"),
        ("qemu-img", "--version"),
        ("swtpm", "--version"),
        ("xorriso", "-version"),
        ("openssl", "version"),
    ]
} else if cfg!(target_os = "macos") {
    &[
        ("qemu-system-aarch64", "--version"),
        ("qemu-system-x86_64", "--version"),
        ("qemu-img", "--version"),
        ("swtpm", "--version"),
    ]
} else if cfg!(target_os = "windows") {
    &[("qemu-system-x86_64", "--version"), ("qemu-img", "--version")]
} else {
    &[]
};
const MAX_FOLDER_ENTRIES: usize = 1000;

/// What a bundle holds, as (archive name, text). Nothing is written until save.
pub struct SupportBundle {
    files: Vec<(String, String)>,
}

impl SupportBundle {
    pub fn files(&self) -> &[(String, String)] {
        &self.files
    }

    /// Every entry in full, in archive order.
    pub fn preview(&self) -> String {
        self.files.iter().map(|(name, text)| format!("=== {name} ({} bytes) ===\n{text}\n", text.len())).collect()
    }

    /// Write the archive to a new file. An existing file is replaced only when asked.
    pub fn save(&self, destination: &Path, replace: bool) -> Result<(), String> {
        let mut zip = craft_zip::Writer::new();
        for (name, text) in &self.files {
            zip.add(name, text.as_bytes(), craft_zip::Compression::Deflated).map_err(|e| e.to_string())?;
        }
        let bytes = zip.finish().map_err(|e| e.to_string())?;
        let mut file = fs::File::options()
            .write(true)
            .create_new(!replace)
            .create(replace)
            .truncate(replace)
            .open(destination)
            .map_err(|e| format!("Could not create {}. {e}", destination.display()))?;
        file.write_all(&bytes).and_then(|()| file.sync_all()).map_err(|e| e.to_string())
    }
}

/// Text replacements, longest first so a library inside the home folder keeps its own label.
struct Redactor(Vec<(String, String)>);

impl Redactor {
    fn text(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for (secret, label) in &self.0 {
            text = text.replace(secret, label);
        }
        mask_macs(&text)
    }

    fn value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(map) => {
                for (key, item) in map.iter_mut() {
                    let key = key.to_ascii_lowercase();
                    if ["password", "secret", "token", "credential"].iter().any(|word| key.contains(word)) {
                        *item = json!("<removed>");
                    } else {
                        self.value(item);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Six hex pairs joined by colons or hyphens.
fn mask_macs(text: &str) -> String {
    let bytes = text.as_bytes();
    let is_mac = |w: &[u8]| {
        matches!(w[2], b':' | b'-')
            && w.iter().enumerate().all(|(i, c)| if i % 3 == 2 { *c == w[2] } else { c.is_ascii_hexdigit() })
    };
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        if bytes.len() - at >= 17 && is_mac(&bytes[at..at + 17]) {
            out.push_str("<mac address>");
            at += 17;
        } else {
            out.push(c);
            at += c.len_utf8();
        }
    }
    out
}

fn tool_version(program: &str, flag: &str, host_qemu: Option<&boxcraft_host::Qemu>) -> String {
    if program == boxcraft_model::tools::Tool::native_qemu().name()
        && let Some(qemu) = host_qemu
    {
        return qemu.version.clone();
    }
    let tool = boxcraft_model::tools::Tool::ALL.into_iter().find(|tool| tool.name() == program);
    let mut cmd = match tool {
        Some(tool) => match boxcraft_model::tools::find(tool) {
            Some(found) => Command::new(found.path),
            None => {
                #[cfg(target_os = "windows")]
                if tool == boxcraft_model::tools::Tool::QemuImg
                    && let Some(qemu) = host_qemu
                {
                    Command::new(qemu.path.with_file_name("qemu-img.exe"))
                } else {
                    Command::new(tool.name())
                }
                #[cfg(not(target_os = "windows"))]
                Command::new(tool.name())
            }
        },
        None => Command::new(program),
    };
    #[cfg(target_os = "windows")]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    match cmd.arg(flag).stdin(std::process::Stdio::null()).output() {
        Ok(out) => String::from_utf8_lossy(&[out.stdout, out.stderr].concat())
            .lines()
            .find(|line| !line.trim().is_empty())
            .map_or_else(|| "no version printed".into(), |line| line.trim().chars().take(200).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "not found".into(),
        Err(e) => format!("could not run ({:?})", e.kind()),
    }
}

/// Read-only display render backend summary for one machine definition.
fn render_backend(config: &boxcraft_model::Definition) -> Value {
    match boxcraft_host::renderer(config) {
        Some(Ok(renderer)) => json!({"mode": config.display.label(), "status": "ready", "renderer": renderer}),
        Some(Err(reason)) => json!({"mode": config.display.label(), "status": "unavailable", "reason": reason}),
        None => json!({"mode": config.display.label(), "status": "2d"}),
    }
}

/// Names, kinds and sizes only. No file in the machine folder is opened.
fn folder(dir: &Path) -> Value {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return json!("no machine folder"),
        Err(e) => return json!(format!("could not list ({:?})", e.kind())),
    };
    let mut list: Vec<_> = entries
        .filter_map(Result::ok)
        .take(MAX_FOLDER_ENTRIES)
        .map(|entry| {
            // DirEntry metadata does not follow links.
            let (kind, bytes) = match entry.metadata() {
                Ok(md) if md.is_file() => ("file", Some(md.len())),
                Ok(md) if md.is_dir() => ("folder", None),
                _ => ("other", None),
            };
            (entry.file_name().to_string_lossy().into_owned(), kind, bytes)
        })
        .collect();
    list.sort();
    json!(
        list.into_iter()
            .map(|(name, kind, bytes)| json!({"name": name, "kind": kind, "bytes": bytes}))
            .collect::<Vec<_>>()
    )
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).expect("JSON values serialize") + "\n"
}

impl Manager {
    /// Gather the bundle for one machine or, with None, the whole library. Reads only: nothing
    /// is written, started or sent. Show it to the user before saving.
    pub fn support_bundle(&self, machine: Option<MachineId>) -> Result<SupportBundle, String> {
        let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).ok();
        self.support_bundle_for(machine, home.as_deref())
    }

    /// Read live path-free activity counters only when a QEMU guest (disk or live session) is
    /// actively running and serving its command socket, so collecting a bundle never creates lock
    /// files or writes troubleshooting log lines for stopped or crashed machines.
    fn bundle_activity(&self, id: MachineId) -> Option<crate::Activity> {
        #[cfg(qemu_host)]
        {
            self.instance(id).ok()?.peek_activity().ok()
        }
        #[cfg(not(qemu_host))]
        {
            let _ = id;
            None
        }
    }

    /// Read path-free, hostname-free guest agent version and capability status only when the QEMU
    /// guest is already confirmed running, so stopped machines stay untouched and hostnames/IPs are
    /// never read for support bundles.
    fn bundle_guest_agent(&self, id: MachineId) -> Option<crate::GuestAgentStatus> {
        #[cfg(qemu_host)]
        {
            self.instance(id).ok()?.peek_guest_agent()
        }
        #[cfg(not(qemu_host))]
        {
            let _ = id;
            None
        }
    }

    fn support_bundle_for(&self, only: Option<MachineId>, home: Option<&str>) -> Result<SupportBundle, String> {
        let machines = match only {
            Some(id) => vec![self.get(id).map_err(|e| e.to_string())?],
            None => self.machines().iter().collect(),
        };
        let mut hide = Vec::new();
        if let Some(home) = home.filter(|home| home.trim_matches(['/', '\\']).len() > 1) {
            hide.push((home.to_owned(), "<home>".to_owned()));
        }
        if let Some(parent) = std::path::absolute(&self.path).ok().and_then(|path| Some(path.parent()?.to_owned()))
            && parent.parent().is_some()
        {
            hide.push((parent.to_string_lossy().into_owned(), "<library folder>".to_owned()));
        }
        for machine in self.machines() {
            // The NAT adapter's MAC address is the end of the machine ID.
            let id = machine.id.to_string();
            hide.push((id.clone(), format!("{}-<rest removed>", &id[..8])));
            hide.extend(machine.shares.iter().map(|share| (share.path.clone(), "<shared folder>".to_owned())));
        }
        hide.sort_by_key(|(secret, _)| std::cmp::Reverse(secret.len()));
        let redactor = Redactor(hide);

        let host = Host::probe();
        let gpu = crate::gpu_readiness();
        let tools: serde_json::Map<_, _> = TOOLS
            .iter()
            .map(|(program, flag)| ((*program).to_owned(), json!(tool_version(program, flag, host.qemu.as_ref()))))
            .collect();
        let mut installation = json!({
            "boxcraft": crate::BUILD_VERSION,
            "host": host,
            "tools": tools,
            "gpu_readiness": if gpu.supported || gpu.partitioning.is_some() { json!(gpu) } else { json!("not available on this host") },
            "readiness_3d": crate::readiness_3d(false),
            "library": {"machines": self.machines().len(), "included": machines.len()},
        });
        redactor.value(&mut installation);
        let mut files =
            vec![("README.txt".to_owned(), README.to_owned()), ("installation.json".to_owned(), pretty(&installation))];

        for (index, machine) in machines.into_iter().enumerate() {
            let mut definition = json!(machine);
            for share in definition["shares"].as_array_mut().into_iter().flatten() {
                share["path"] = json!("<shared folder>");
            }
            if !machine.config.notes.is_empty() {
                definition["config"]["notes"] = json!("<removed>");
            }
            let log = self.launch_log_read_only(machine.id);
            let activity = self.bundle_activity(machine.id);
            let guest_agent = activity.as_ref().and_then(|_| self.bundle_guest_agent(machine.id));
            let mut entry = json!({
                "definition": definition,
                "disk_engine": self.disk_engine(machine.id).map(boxcraft_io::storage::Engine::label),
                "render_backend": render_backend(&machine.config),
                "activity": activity,
                "guest_agent": guest_agent,
                "folder": match self.disk_dir(machine.id) {
                    Ok(dir) => folder(&dir),
                    Err(error) => json!(error),
                },
                "troubleshooting_log": match &log {
                    Ok(_) => "boxcraft.log".to_owned(),
                    Err(error) => format!("not included: {error}"),
                },
            });
            redactor.value(&mut entry);
            let prefix = format!("machines/{}", index + 1);
            files.push((format!("{prefix}/machine.json"), pretty(&entry)));
            if let Ok(log) = log {
                files.push((format!("{prefix}/boxcraft.log"), redactor.text(&log)));
            }
        }
        Ok(SupportBundle { files })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Definition, Share};

    #[test]
    fn redaction_hides_paths_macs_and_credential_keys() {
        let redactor = Redactor(vec![("/home/alice".into(), "<home>".into())]);
        assert_eq!(
            redactor.text("open /home/alice/vm at 08:32:01Z nic 52:54:00:A1:b2:c3, 52-54-00-a1-b2-c3 é"),
            "open <home>/vm at 08:32:01Z nic <mac address>, <mac address> é"
        );
        let mut value = json!({"a": [{"Password": "hunter2", "note": "/home/alice/x"}], "api_token": 7});
        redactor.value(&mut value);
        assert_eq!(value, json!({"a": [{"Password": "<removed>", "note": "<home>/x"}], "api_token": "<removed>"}));
    }

    #[test]
    fn bundle_keeps_names_and_sizes_and_leaves_out_paths_macs_and_disk_contents() {
        let root = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(root.path().join("lab.json"))).unwrap();
        let notes = "router login is hunter2".to_owned();
        let id = manager.create(Definition { name: "QA desktop".into(), notes, ..Definition::default() }).unwrap();
        manager.create(Definition { name: "Unselected VM".into(), ..Definition::default() }).unwrap();
        let share = "/home/alice/Private Docs";
        // Shares and a disk are set in memory: saving would resolve and allocate on this host.
        let machine = &mut manager.library.machines[0];
        machine.shares.push(Share { tag: "docs".into(), path: share.into(), read_only: true });
        machine.disk = Some(crate::Disk {
            id: MachineId::new_v4(),
            gib: machine.config.disk_gib,
            architecture: crate::Architecture::X86_64,
            firmware: crate::Firmware::Bios,
        });
        let listed = manager.disk_dir(id).is_ok_and(|dir| {
            fs::create_dir_all(&dir).unwrap();
            #[cfg(unix)]
            for part in [dir.parent().unwrap(), &dir] {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(part, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(dir.join("disk.qcow2"), "GUEST-DISK-CONTENT").unwrap();
            fs::write(
                dir.join("boxcraft.log"),
                "2026-01-01 00:00:00Z Start failed. nic 52:54:00:a1:b2:c3 /home/alice/a.iso\n2026-01-01 00:00:01Z QEMU started.\n",
            )
            .unwrap();
            // A stopped runtime.json must not cause bundle collection to append "Guest stopped"
            // or create command.lock.
            fs::write(
                dir.join("runtime.json"),
                json!({
                    "dir": dir,
                    "token": id,
                    "id": id,
                    "guided": false,
                    "optical": false,
                    "floppy": false,
                    "network": false,
                    "clipboard": boxcraft_model::Clipboard::default(),
                    "live": false,
                    "disposable": false,
                    "emulated": false,
                    "balloon": false
                })
                .to_string(),
            )
            .unwrap();
            #[cfg(qemu_host)]
            assert!(
                boxcraft_host::managed::Instance::load(&dir, id).is_ok(),
                "stopped runtime.json fixture must load cleanly so peek_activity is exercised"
            );
            true
        });

        let bundle = manager.support_bundle_for(Some(id), Some("/home/alice")).unwrap();
        let file = root.path().join("bundle.zip");
        bundle.save(&file, false).unwrap();
        assert!(bundle.save(&file, false).is_err(), "an existing file is kept");
        let bytes = fs::read(&file).unwrap();
        let mut zip =
            craft_zip::Archive::open(&bytes, craft_zip::Limits { max_entries: 16, max_total_bytes: 1 << 20 }).unwrap();
        let names: Vec<String> = zip.names().map(|name| name.into_owned()).collect();
        let mut all = String::new();
        for name in &names {
            all += &String::from_utf8(zip.read(name, 1 << 20).unwrap().unwrap()).unwrap();
        }
        assert_eq!(
            all,
            bundle.files().iter().map(|(_, text)| text.as_str()).collect::<String>(),
            "the preview is the file"
        );
        assert_eq!(names[..3], ["README.txt", "installation.json", "machines/1/machine.json"]);

        let derived_mac = &id.to_string()[30..];
        for secret in [
            "/home/alice",
            "alice",
            share,
            "Private Docs",
            "52:54:00",
            derived_mac,
            &root.path().to_string_lossy(),
            "GUEST-DISK-CONTENT",
            "Unselected VM",
            "hunter2",
        ] {
            assert!(!all.contains(secret), "{secret} in {all}");
        }
        for kept in
            ["\"name\": \"QA desktop\"", "\"tag\": \"docs\"", "<shared folder>", &id.to_string()[..8], "\"boxcraft\""]
        {
            assert!(all.contains(kept), "{kept} missing from {all}");
        }
        if listed {
            assert!(all.contains("\"name\": \"disk.qcow2\"") && all.contains("\"bytes\": 18"), "{all}");
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert!(
            names.contains(&"machines/1/boxcraft.log".to_owned()) && all.contains("Start failed. nic <mac address> ")
        );

        let whole = manager.support_bundle_for(None, None).unwrap();
        assert!(whole.preview().contains("=== machines/2/machine.json") && whole.preview().contains("Unselected VM"));
        assert!(manager.support_bundle_for(Some(MachineId::new_v4()), None).is_err());

        // Diagnostics include render_backend, disk_engine, activity (null when stopped), and
        // cross-platform tool versions without mutating the machine folder.
        let machine_json: Value =
            serde_json::from_str(&bundle.files().iter().find(|(n, _)| n == "machines/1/machine.json").unwrap().1)
                .unwrap();
        assert_eq!(machine_json["render_backend"]["status"], "2d");
        assert_eq!(machine_json["activity"], Value::Null);
        assert!(machine_json.get("disk_engine").is_some());
        if listed {
            let dir = manager.disk_dir(id).unwrap();
            assert!(!dir.join("command.lock").exists());
            assert!(
                !fs::read_to_string(dir.join("boxcraft.log")).unwrap().contains("Guest stopped"),
                "bundle collection must not append stop entries"
            );
        }
        let install_json: Value =
            serde_json::from_str(&bundle.files().iter().find(|(n, _)| n == "installation.json").unwrap().1).unwrap();
        assert_eq!(install_json["tools"].as_object().unwrap().len(), TOOLS.len());
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        assert!(!TOOLS.is_empty());

        // 3D display configs report either ready + renderer or unavailable + reason.
        let gl_def = Definition { display: crate::DisplayAdapter::Virgl, ..Definition::default() };
        let gl_report = render_backend(&gl_def);
        assert!(matches!(gl_report["status"].as_str(), Some("ready" | "unavailable")), "{gl_report}");

        // Native QEMU tool version reuses the probed Host::qemu entry without spawning again.
        let fake_qemu = boxcraft_host::Qemu {
            path: std::path::PathBuf::from("/nonexistent/qemu"),
            version: "11.2.0 (test)".into(),
            origin: boxcraft_model::tools::Origin::Bundled,
            seccomp_sandbox: None,
            landlock_sandbox: None,
        };
        assert_eq!(
            tool_version(boxcraft_model::tools::Tool::native_qemu().name(), "--version", Some(&fake_qemu)),
            "11.2.0 (test)"
        );
        assert_eq!(tool_version("definitely-missing-boxcraft-tool-xyz", "--version", None), "not found");
    }
}
