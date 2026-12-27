//! One machine's definition as JSON for advanced edits. Inventory rules still apply.
use super::{Machine, MachineId, Manager};
use boxcraft_model::Invalid;

/// Why an edited definition is refused, in plain words, and the member of the definition it is about when
/// there is one, such as `config.cpus`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Refusal {
    pub message: String,
    pub setting: Option<String>,
}

impl Refusal {
    fn plain(message: impl Into<String>) -> Self {
        Self { message: message.into(), setting: None }
    }
}

/// The member a model rule is about.
/// `edited` differs from `current` only in what a running guest lets change.
fn only_running_changes(current: &Machine, edited: &Machine) -> bool {
    *edited == Machine { config: super::running_changes(&current.config, &edited.config), ..current.clone() }
}

fn setting_of(invalid: &Invalid, edited: &Machine) -> Option<String> {
    let setting = match invalid {
        Invalid::DiskProfile => match &edited.disk {
            Some(disk) if disk.architecture != edited.config.architecture => "config.architecture",
            Some(disk) if disk.firmware != edited.config.firmware => "config.firmware",
            _ => "config.disk_gib",
        },
        other => rule_setting(other)?,
    };
    Some(setting.into())
}

/// The member of a machine a model rule is about, such as `config.cpus`, so a form can show the refusal beside the
/// field that edits it. An attached disk's profile is about its capacity here; [`Refusal`] also names the
/// architecture or firmware when the edited JSON changed those.
pub fn rule_setting(invalid: &Invalid) -> Option<&'static str> {
    Some(match invalid {
        Invalid::Label("Name") | Invalid::Duplicate => "config.name",
        Invalid::Label("Guest OS") => "config.guest",
        Invalid::Label(_) => "config.group",
        Invalid::Notes => "config.notes",
        Invalid::Cpus => "config.cpus",
        Invalid::Topology => "config.processor.sockets",
        Invalid::CpuModel(_) => "config.processor.model",
        Invalid::MachineType(_) => "config.machine_type",
        Invalid::CpuAffinity => "config.cpu_affinity",
        Invalid::Memory => "config.memory_mib",
        Invalid::Disk => "config.disk_gib",
        Invalid::DiskSerial => "config.disk_serial",
        Invalid::AutoSnapshots => "config.auto_snapshots",
        Invalid::NetworkDelay => "config.network_delay_ms",
        Invalid::Bridge => "config.bridge",
        Invalid::VirtualNetwork(_) => "config.virtual_network",
        Invalid::SecureBoot => "config.secure_boot",
        Invalid::WatchdogArchitecture | Invalid::WatchdogReset => "config.watchdog",
        Invalid::Microphone => "config.microphone",
        Invalid::IdlePauseMinutes => "config.idle_pause_minutes",
        Invalid::Monitors(_) => "config.monitors",
        Invalid::Display(_) => "config.display",
        Invalid::RenderNode => "config.render_node",
        Invalid::Vram(_) => "config.vram_mib",
        Invalid::Firmware(_) => "config.firmware",
        Invalid::RemotePort => "config.remote_display",
        Invalid::DiskProfile => "config.disk_gib",
        Invalid::ForwardFormat | Invalid::ForwardPorts | Invalid::ForwardLimit | Invalid::ForwardConflict(..) => {
            "forwards"
        }
        Invalid::Share(_) => "shares",
        Invalid::UsbDevice(_) => "config.usb_devices",
        Invalid::DataDisk(_) => "data_disks",
        Invalid::DiskIdentity | Invalid::Identity | Invalid::Full => return None,
    })
}

/// The member that holds the given line and column of the text, such as `config.processor.sockets`.
/// Lines and columns count from 1 and columns count bytes, as the JSON reader reports them.
fn member_at(json: &str, line: usize, column: usize) -> Option<String> {
    // One entry per open object or list: the name of the member being read in it.
    let mut open: Vec<Option<String>> = Vec::new();
    let (mut text, mut quoted, mut escaped) = (String::new(), false, false);
    'lines: for (row, content) in json.lines().enumerate().take(line) {
        for (at, c) in content.char_indices() {
            if row + 1 == line && at >= column {
                break 'lines;
            }
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => {
                    quoted = !quoted;
                    if quoted {
                        text.clear();
                    }
                }
                _ if quoted => text.push(c),
                '{' | '[' => open.push(None),
                '}' | ']' => {
                    open.pop();
                }
                ':' => {
                    if let Some(member) = open.last_mut() {
                        *member = Some(text.clone());
                    }
                }
                _ => {}
            }
        }
    }
    let path: Vec<String> = open.into_iter().flatten().collect();
    (!path.is_empty()).then(|| path.join("."))
}

/// What the JSON reader calls a value (`u16`, `string "4"`, `a boolean`), as a user would say it.
fn kind(reader: &str) -> &str {
    let first = reader.trim_start_matches("a ").split([' ', '`']).next().unwrap_or_default();
    match first {
        "u8" | "u16" | "u32" | "u64" => "a whole number",
        "integer" => "a number",
        "floating" => "a number with a decimal point or an exponent",
        "string" => "text in quotes",
        "boolean" => "true or false",
        "null" | "unit" => "nothing",
        "map" | "struct" => "a group in braces",
        "sequence" => "a list in brackets",
        _ => reader,
    }
}

/// A JSON reader error in plain words, with the line and the member it is about.
fn unreadable(json: &str, error: &serde_json::Error) -> Refusal {
    let (line, full) = (error.line(), error.to_string());
    let detail = full.rsplit_once(" at line ").map_or(full.as_str(), |(detail, _)| detail);
    let quoted = |text: &str| text.split('`').nth(1).unwrap_or_default().to_owned();
    let mut setting = member_at(json, line, error.column());
    let name = setting.as_deref().and_then(|path| path.rsplit('.').next()).unwrap_or("this setting").to_owned();
    let message = if !error.is_data() {
        setting = None;
        format!(
            "Line {line}: this is not complete JSON ({detail}). Look for a missing comma, quote or bracket near that line."
        )
    } else if detail.starts_with("unknown field") {
        setting = None;
        format!(
            "Line {line}: BoxCraft has no setting named “{}” there. Check the spelling, or remove it.",
            quoted(detail)
        )
    } else if detail.starts_with("unknown variant") {
        let choices: Vec<&str> = detail.split('`').skip(3).step_by(2).collect();
        format!("Line {line}: “{}” is not a choice for {name}. Use one of: {}.", quoted(detail), choices.join(", "))
    } else if detail.starts_with("missing field") {
        setting = None;
        format!("“{}” is missing. Put it back, or discard your changes to start again.", quoted(detail))
    } else if let Some((found, expected)) =
        detail.strip_prefix("invalid type: ").and_then(|d| d.split_once(", expected "))
    {
        format!("Line {line}: {name} needs {}, not {}.", kind(expected), kind(found))
    } else if let Some((found, expected)) =
        detail.strip_prefix("invalid value: ").and_then(|d| d.split_once(", expected "))
    {
        let found = found.split('`').nth(1).unwrap_or(found);
        format!("Line {line}: {found} is out of range for {name}, which needs {}.", kind(expected))
    } else {
        format!("Line {line}: {name} cannot be read. {detail}.")
    };
    Refusal { message, setting }
}

impl Manager {
    /// The stored definition, exactly as the inventory holds it.
    pub fn raw_config(&self, id: MachineId) -> Result<String, String> {
        serde_json::to_string_pretty(self.get(id).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    }

    /// Check an edited definition against everything a save checks, without saving. The ID, the disk entry,
    /// the creation time and shared folders are fixed, and an attached disk still fixes capacity, architecture and firmware.
    pub fn check_raw_config(&self, id: MachineId, json: &str) -> Result<Machine, Refusal> {
        let fixed = |setting: &str, message: &str| Refusal { message: message.into(), setting: Some(setting.into()) };
        let current = self.get(id).map_err(|e| Refusal::plain(e.to_string()))?;
        if json.len() > 65_536 {
            return Err(Refusal::plain("A machine definition is at most 64 KiB of JSON"));
        }
        let edited: Machine = serde_json::from_str(json).map_err(|e| unreadable(json, &e))?;
        if edited.id != id {
            return Err(fixed("id", "The machine ID cannot be changed"));
        }
        if edited.disk != current.disk {
            return Err(fixed(
                "disk",
                "The disk entry cannot be edited. Attach, recover or remove a disk with its own command.",
            ));
        }
        if edited.data_disks != current.data_disks {
            return Err(fixed(
                "data_disks",
                "Data disks cannot be edited here. Add or remove one with its own command.",
            ));
        }
        if current.disk.is_some() && edited.config.secure_boot != current.config.secure_boot {
            return Err(fixed("config.secure_boot", super::SECURE_BOOT_OWN_STEP));
        }
        if edited.created != current.created {
            return Err(fixed("created", "The creation time cannot be edited"));
        }
        if edited.shares != current.shares {
            return Err(fixed(
                "shares",
                "Shared folders cannot be edited here. Their own page and command check each host folder.",
            ));
        }
        // A running guest takes what Settings and the CLI save while it runs, and nothing else.
        let labels_only = only_running_changes(current, &edited);
        if self.is_running(id) && !labels_only {
            return Err(Refusal::plain(
                "This machine is running. Only notes, group, favorite, autostart and the close choice can change now. Power it off first to change the rest.",
            ));
        }
        if edited.config.cpus != current.config.cpus {
            boxcraft_host::cpus_fit(&edited.config).map_err(|message| fixed("config.cpus", &message))?;
        }
        if edited.config.memory_mib != current.config.memory_mib {
            boxcraft_host::memory_exists(&edited.config).map_err(|message| fixed("config.memory_mib", &message))?;
        }
        let mut next = self.library.clone();
        let slot = next.machines.iter_mut().find(|m| m.id == id).ok_or_else(|| Refusal::plain("Machine not found"))?;
        *slot = edited.clone();
        next.validate()
            .and_then(|()| super::firmware_change(Some(&current.config), &edited.config))
            .map_err(|invalid| Refusal { setting: setting_of(&invalid, &edited), message: invalid.to_string() })?;
        if let Some((setting, why)) = self.unstartable(Some(id), Some(&current.config), &edited.config) {
            return Err(fixed(&format!("config.{setting}"), &why));
        }
        Ok(edited)
    }

    /// Replace the settings and forwarding rules of a stopped machine, after the checks of `check_raw_config`.
    pub fn set_raw_config(&mut self, id: MachineId, json: &str) -> Result<(), String> {
        let edited = self.check_raw_config(id, json).map_err(|refusal| refusal.message)?;
        let current = self.get(id).map_err(|e| e.to_string())?;
        let labels_only = only_running_changes(current, &edited);
        let _lease = if labels_only { None } else { self.edit_guard(id).map_err(|e| e.to_string())? };
        let mut next = self.library.clone();
        *next.machines.iter_mut().find(|m| m.id == id).ok_or("Machine not found")? = edited;
        self.commit(next).map_err(|e| e.to_string())
    }

    /// Preview of the QEMU arguments for a start from disk with the saved definition, built by the
    /// code that starts a QEMU disk guest on this host: KVM on Linux, the Windows Hypervisor Platform
    /// on Windows, and on an Apple silicon Mac Apple's hypervisor for Arm64 and emulation for x86.
    /// Media and devices chosen at start and the saved disc are not part of it, and nothing is launched.
    #[cfg(qemu_host)]
    pub fn qemu_preview(&self, id: MachineId) -> Result<Vec<String>, String> {
        if self.is_running(id) {
            return Err("Shut down the machine to preview its start command".into());
        }
        if let Some(engine) = self.disk_engine(id).filter(|engine| *engine != crate::DiskEngine::Qemu) {
            return Err(format!(
                "This machine's disk belongs to {}, which starts it without QEMU, so there is no QEMU command to preview.",
                engine.label()
            ));
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if self.has_linked_disk(id)? {
            let machine = self.get(id).map_err(|e| e.to_string())?;
            let linked = boxcraft_io::storage::linked_start(&self.path, machine).map_err(|e| e.to_string())?;
            if boxcraft_io::load(&self.path).map_err(|e| e.to_string())? != self.library {
                return Err(boxcraft_io::Error::Conflict.to_string());
            }
            let virtual_network = (machine.config.network == crate::Network::Named)
                .then(|| self.network(&machine.config.virtual_network))
                .flatten();
            return boxcraft_host::managed::preview_linked(
                &boxcraft_host::managed::Boot {
                    id,
                    config: &machine.config,
                    dir: &linked.dir,
                    image: &linked.image,
                    key: None,
                    data: &[],
                    forwards: &machine.forwards,
                    shares: &machine.shares,
                    efi: None,
                    devices: &Default::default(),
                    optical: None,
                    installer: false,
                    disc_prompt: false,
                    floppy: None,
                    kernel: None,
                    setup: None,
                    virtual_network,
                },
                linked.base.path(),
            );
        }
        let lease = self.lease(id)?;
        let machine = self.get(id).map_err(|e| e.to_string())?;
        let virtual_network = (machine.config.network == crate::Network::Named)
            .then(|| self.network(&machine.config.virtual_network))
            .flatten();
        boxcraft_host::managed::preview(&boxcraft_host::managed::Boot {
            id,
            config: &machine.config,
            dir: &lease.dir,
            image: &lease.image,
            // The preview names the secret object. It never holds a passphrase.
            key: lease.encrypted.then_some(""),
            data: &lease.data,
            forwards: &machine.forwards,
            shares: &machine.shares,
            efi: lease.efi.as_ref(),
            devices: &Default::default(),
            optical: None,
            installer: false,
            disc_prompt: false,
            floppy: None,
            kernel: self.checked_boot_kernel(id)?.as_deref(),
            setup: None,
            virtual_network,
        })
    }

    #[cfg(not(qemu_host))]
    pub fn qemu_preview(&self, _: MachineId) -> Result<Vec<String>, String> {
        Err("BoxCraft starts QEMU disk guests only on Linux x86-64, an Apple silicon Mac or Windows x64".into())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Definition, Manager, Network};
    use serde_json::{Value, json};

    #[test]
    fn raw_edits_pass_the_same_checks_as_the_inventory_and_keep_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        let other = manager.create(Definition { name: "Other".into(), ..Default::default() }).unwrap();
        let mut stale = Manager::open(Some(path.clone())).unwrap();
        let raw = manager.raw_config(id).unwrap();
        let change = |edit: &dyn Fn(&mut Value)| {
            let mut value: Value = serde_json::from_str(&raw).unwrap();
            edit(&mut value);
            value.to_string()
        };
        let valid = change(&|v| {
            v["config"]["memory_mib"] = json!(4096);
            v["config"]["network"] = json!("nat");
            v["forwards"] = json!([{"protocol": "tcp", "host_port": 2222, "guest_port": 22}]);
        });
        let disk = json!({"id": other, "gib": 30, "architecture": "x86_64", "firmware": "bios"});
        let before = std::fs::read(&path).unwrap();
        for (bad, reason) in [
            (change(&|v| v["notes"] = json!("x")), "no setting named “notes”"),
            (change(&|v| v["config"]["cpu_model"] = json!("host")), "no setting named “cpu_model”"),
            (change(&|v| v["id"] = json!(other)), "ID"),
            (change(&|v| v["created"] = json!(1)), "creation time"),
            (change(&|v| v["disk"] = disk.clone()), "disk entry"),
            (change(&|v| v["data_disks"] = json!([{"id": other, "gib": 1}])), "Data disks"),
            (change(&|v| v["shares"] = json!([{"tag": "docs", "path": "/", "read_only": true}])), "Shared folders"),
            (change(&|v| v["config"]["cpus"] = json!(0)), "virtual CPUs"),
            (change(&|v| v["config"]["name"] = json!("other")), "name already exists"),
            (
                change(&|v| v["forwards"] = json!([{"protocol": "tcp", "host_port": 80, "guest_port": 22}])),
                "host ports",
            ),
            ("{".into(), "not complete JSON"),
        ] {
            let error = manager.set_raw_config(id, &bad).unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        stale.set_raw_config(id, &valid).unwrap();
        // A writer that loaded the library before that save must reload first.
        assert!(manager.set_raw_config(id, &valid).is_err());
        manager.reload().unwrap();
        let machine = manager.get(id).unwrap();
        assert_eq!((machine.config.memory_mib, machine.config.network), (4096, Network::Nat));
        assert_eq!(machine.forwards.len(), 1);
        assert_eq!(manager.raw_config(id).unwrap(), serde_json::to_string_pretty(machine).unwrap());
        assert!(manager.qemu_preview(id).is_err(), "no disk, no command");
    }

    #[test]
    fn a_refused_edit_names_its_setting_and_line_in_plain_words_and_saves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        manager.create(Definition { name: "Other".into(), ..Default::default() }).unwrap();
        let raw = manager.raw_config(id).unwrap();
        let before = std::fs::read(&path).unwrap();
        let line = |needle: &str| raw.lines().position(|l| l.contains(needle)).unwrap() + 1;
        let cpus = format!("Line {}: ", line("\"cpus\""));
        let network = format!("Line {}: ", line("\"network\""));
        for (from, to, setting, words) in [
            // What the reader refuses: a wrong kind of value, a number out of range, a choice that does not exist.
            (
                "\"cpus\": 1",
                "\"cpus\": \"four\"",
                Some("config.cpus"),
                vec![cpus.as_str(), "cpus needs a whole number, not text"],
            ),
            (
                "\"cpus\": 1",
                "\"cpus\": 70000",
                Some("config.cpus"),
                vec![cpus.as_str(), "70000 is out of range for cpus"],
            ),
            ("\"cpus\": 1", "\"cpus\": {}", Some("config.cpus"), vec!["a group in braces"]),
            (
                "\"cpus\": 1",
                "\"cpus\": 1.0",
                Some("config.cpus"),
                vec!["a whole number, not a number with a decimal point"],
            ),
            ("\"cpus\": 1", "\"cpus\": 1e0", Some("config.cpus"), vec!["a decimal point or an exponent"]),
            (
                "\"nat\"",
                "\"wifi\"",
                Some("config.network"),
                vec![network.as_str(), "“wifi” is not a choice for network", "nat, host-only"],
            ),
            ("\"cpus\": 1,", "\"cpus\": 1", None, vec!["not complete JSON", "missing comma"]),
            ("\"cpus\": 1,", "", None, vec!["“cpus” is missing"]),
            // What the model refuses, with the setting the rule is about.
            ("\"cpus\": 1", "\"cpus\": 0", Some("config.cpus"), vec!["virtual CPUs"]),
            ("\"memory_mib\": 2048", "\"memory_mib\": 1", Some("config.memory_mib"), vec!["memory"]),
            ("\"name\": \"Lab\"", "\"name\": \"Other\"", Some("config.name"), vec!["already exists"]),
        ] {
            let edited = raw.replacen(from, to, 1);
            assert_ne!(edited, raw, "{from} is not in the definition");
            let refusal = manager.check_raw_config(id, &edited).unwrap_err();
            assert_eq!(refusal.setting.as_deref(), setting, "{}", refusal.message);
            for word in words {
                assert!(refusal.message.contains(word), "{}", refusal.message);
            }
            // The reader's own vocabulary stays out of the message.
            assert!(!["u16", "invalid type", "variant", "column"].iter().any(|term| refusal.message.contains(term)));
            // Saving gives the same answer, and the check alone never writes.
            assert_eq!(manager.set_raw_config(id, &edited).unwrap_err(), refusal.message);
        }
        let accepted = manager.check_raw_config(id, &raw.replacen("\"cpus\": 1", "\"cpus\": 2", 1)).unwrap();
        assert_eq!(accepted.config.cpus, 2);
        assert_eq!(manager.get(id).unwrap().config.cpus, 1);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    #[ignore = "requires qemu-img"]
    fn an_attached_disk_fixes_its_profile_and_previews_without_starting() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), disk_gib: 1, ..Default::default() }).unwrap();
        manager.allocate_disk(id).unwrap();
        let raw = manager.raw_config(id).unwrap();
        let error = manager.set_raw_config(id, &raw.replace("\"disk_gib\": 1", "\"disk_gib\": 2")).unwrap_err();
        assert!(error.contains("attached disk fixes"), "{error}");
        manager.set_raw_config(id, &raw.replace("\"cpus\": 1", "\"cpus\": 2")).unwrap();
        let argv = manager.qemu_preview(id).unwrap();
        assert!(argv[0].ends_with("qemu-system-x86_64"), "{}", argv[0]);
        assert!(argv.windows(2).any(|pair| pair == ["-smp", "2"]));
        assert!(argv.contains(&"BoxCraft-SESSION".to_owned()));
        assert!(!dir.path().read_dir().unwrap().flatten().any(|e| e.path().join("runtime.json").exists()));
    }

    // The preview is the Mac's own QEMU start command: Apple's hypervisor for Arm64, emulation for x86.
    // A disk of Apple's framework is started without QEMU, and the refusal names that engine.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    #[ignore = "requires QEMU with its Arm64 UEFI firmware"]
    fn a_mac_previews_its_own_qemu_start_and_names_the_engine_of_another_disk() {
        use crate::{Architecture, EngineChoice};
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let machine = |name: &str, architecture| Definition {
            name: name.into(),
            architecture,
            disk_gib: 1,
            cpus: 2,
            ..Default::default()
        };
        let arm = manager.create(machine("Arm", Architecture::Aarch64)).unwrap();
        manager.allocate_disk_on(arm, EngineChoice::Qemu).unwrap();
        let argv = manager.qemu_preview(arm).unwrap();
        assert!(argv[0].ends_with("qemu-system-aarch64"), "{}", argv[0]);
        assert!(argv.windows(2).any(|pair| pair == ["-accel", "hvf"]), "{argv:?}");
        assert!(argv.windows(2).any(|pair| pair == ["-smp", "2"]), "{argv:?}");
        assert!(argv.contains(&"BoxCraft-SESSION".to_owned()));
        let pc = manager.create(machine("PC", Architecture::X86_64)).unwrap();
        manager.allocate_disk_on(pc, EngineChoice::Qemu).unwrap();
        let argv = manager.qemu_preview(pc).unwrap();
        assert!(argv[0].ends_with("qemu-system-x86_64"), "{}", argv[0]);
        assert!(argv.windows(2).any(|pair| pair == ["-accel", "tcg"]), "{argv:?}");
        for id in [arm, pc] {
            assert!(!manager.disk_dir(id).unwrap().join("runtime.json").exists(), "nothing was started");
        }
        let apple = manager.create(machine("Apple", Architecture::Aarch64)).unwrap();
        manager.allocate_disk_on(apple, EngineChoice::Native).unwrap();
        let error = manager.qemu_preview(apple).unwrap_err();
        assert!(error.contains("Apple Virtualization") && !error.contains("Linux"), "{error}");
    }

    #[test]
    fn a_refusal_names_its_setting_after_text_that_is_not_ascii_on_the_same_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id = manager.create(Definition { name: "é".repeat(60), ..Default::default() }).unwrap();
        // The whole definition on one line, as a tool that does not indent writes it.
        let raw: String = manager.raw_config(id).unwrap().lines().map(str::trim).collect();
        let edited = raw.replacen("\"cpus\": 1", "\"cpus\": \"four\"", 1);
        let refusal = manager.check_raw_config(id, &edited).unwrap_err();
        assert_eq!(refusal.setting.as_deref(), Some("config.cpus"), "{}", refusal.message);
    }

    #[test]
    fn raw_config_maps_invalid_idle_pause_minutes_to_its_setting() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        let mut raw: serde_json::Value = serde_json::from_str(&manager.raw_config(id).unwrap()).unwrap();
        raw["config"]["idle_pause_minutes"] = 0.into();
        let refusal = manager.check_raw_config(id, &raw.to_string()).unwrap_err();
        assert_eq!(refusal.setting.as_deref(), Some("config.idle_pause_minutes"));
    }
}
