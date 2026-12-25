use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};

/// The CLI with no preferences file: what a new machine gets must not depend on the developer's own.
fn boxcraft() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_boxcraft-cli"));
    command.env("BOXCRAFT_CONFIG_DIR", "");
    command
}

#[test]
fn preferences_are_set_checked_and_reset_and_a_new_machine_starts_from_them() {
    let dir = tempfile::tempdir().unwrap();
    let (library, folder) = (dir.path().join("lab.json"), dir.path().join("preferences"));
    let cli = |args: &[&str]| {
        let mut command = boxcraft();
        command.env("BOXCRAFT_CONFIG_DIR", &folder).arg("--library").arg(&library).args(args);
        command.output().unwrap()
    };
    let json = |args: &[&str]| -> Value {
        let output = cli(args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    // Reading creates nothing, and says where a change would be saved.
    let before = json(&["preferences"]);
    assert!(!folder.exists());
    assert!(before["file"].as_str().unwrap().starts_with(folder.to_str().unwrap()));
    let plain = json(&["create", "Before"]);

    let set = json(&["preferences", "set", "new_machines.network", "disconnected"]);
    assert_eq!(set["preferences"]["new_machines"]["network"], "disconnected");
    json(&["preferences", "set", "new_machines.memory_mib", "4096"]);
    // A refused value changes nothing and names the preference.
    let refused = cli(&["preferences", "set", "new_machines.cpus", "0"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("new_machines.cpus"));
    assert!(!cli(&["preferences", "set", "new_machines.network", "bridged"]).status.success());
    let saved = json(&["preferences"]);
    assert_eq!(saved["preferences"]["new_machines"]["cpus"], before["preferences"]["new_machines"]["cpus"]);
    assert_eq!(saved["preferences"]["new_machines"]["network"], "disconnected");

    // A new machine starts from the preferences, an option still wins, and a recognised installer keeps its own hardware.
    let mine = json(&["create", "After"]);
    assert_ne!(mine["config"]["network"], plain["config"]["network"]);
    assert_eq!(mine["config"]["network"], "disconnected");
    assert_eq!(mine["config"]["memory_mib"], 4096);
    assert_eq!(json(&["create", "Chosen", "--network", "nat"])["config"]["network"], "nat");
    let iso = dir.path().join("debian-13-amd64-netinst.iso");
    std::fs::write(&iso, []).unwrap();
    let debian = json(&["create", "Debian", "--iso", iso.to_str().unwrap()]);
    assert_eq!(debian["config"]["guest"], "Debian");
    assert_ne!(debian["config"]["memory_mib"], 4096);
    assert_eq!(debian["config"]["network"], "disconnected");

    // Without the file the same command gives what it gave before any preference was set.
    let isolated = boxcraft().arg("--library").arg(&library).args(["create", "Isolated"]).output().unwrap();
    let isolated: Value = serde_json::from_slice(&isolated.stdout).unwrap();
    assert_eq!(isolated["config"]["network"], plain["config"]["network"]);
    assert_eq!(isolated["config"]["memory_mib"], plain["config"]["memory_mib"]);

    let reset = json(&["preferences", "reset"]);
    assert_eq!(reset["preferences"], before["preferences"]);
}

#[test]
fn the_library_in_the_preferences_opens_when_no_library_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let (library, folder) = (dir.path().join("chosen.json"), dir.path().join("preferences"));
    let cli = |args: &[&str]| {
        let mut command = boxcraft();
        command.env("BOXCRAFT_CONFIG_DIR", &folder).args(args);
        command.output().unwrap()
    };
    let named = boxcraft().arg("--library").arg(&library).args(["create", "Elsewhere"]).output().unwrap();
    assert!(named.status.success());
    assert!(cli(&["preferences", "set", "library.path", library.to_str().unwrap()]).status.success());
    let listed: Value = serde_json::from_slice(&cli(&["list"]).stdout).unwrap();
    assert_eq!(listed[0]["config"]["name"], "Elsewhere");
    // A file that is not a library is refused when it is chosen, not when the next command opens it.
    let other = dir.path().join("notes.json");
    std::fs::write(&other, "{}").unwrap();
    let refused = cli(&["preferences", "set", "library.path", other.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("not a BoxCraft library"));
}

#[test]
fn cli_and_read_only_rpc_share_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab.json");
    let cli = || {
        let mut command = boxcraft();
        command.arg("--library").arg(&path);
        command
    };
    let create = cli().args(["create", "Sandbox", "--network", "host-only"]).output().unwrap();
    assert!(create.status.success());
    let machine: Value = serde_json::from_slice(&create.stdout).unwrap();
    let id = machine["id"].as_str().unwrap();
    assert!(cli().args(["edit", id, "--cpus", "2"]).output().unwrap().status.success());
    assert!(!cli().args(["create", "sandbox"]).output().unwrap().status.success());

    let mut server = cli().arg("rpc").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = server.stdin.take().unwrap();
    input
        .write_all(
            br#"{"jsonrpc":"2.0","method":"host.info"}
{"jsonrpc":"2.0","method":"machine.list","id":1}
{"jsonrpc":"2.0","method":"machine.remove","id":2}
{
"#,
        )
        .unwrap();
    drop(input);
    let output = server.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies: Vec<Value> =
        std::str::from_utf8(&output.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["result"][0]["config"]["cpus"], 2);
    assert_eq!(replies[0]["result"][0]["config"]["network"], "host-only");
    assert_eq!(replies[1]["error"]["code"], -32601);
    assert_eq!(replies[2]["error"]["code"], -32700);
    assert!(cli().args(["remove", id]).output().unwrap().status.success());
    assert_eq!(cli().arg("list").output().unwrap().stdout, b"[]\n");
}

#[test]
fn installer_suggestions_respect_overrides_and_do_not_store_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab.json");
    let iso = dir.path().join("ubuntu-24.04-live-server-amd64.iso");
    std::fs::write(&iso, []).unwrap();
    let result = boxcraft()
        .arg("--library")
        .arg(&path)
        .args(["create", "lab", "--iso"])
        .arg(&iso)
        .args(["--cpus", "1"])
        .output()
        .unwrap();
    assert!(result.status.success());
    let machine: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(machine["config"]["name"], "lab");
    assert_eq!(machine["config"]["guest"], "Ubuntu Server");
    assert_eq!(machine["config"]["cpus"], 1);
    assert!(!std::fs::read_to_string(&path).unwrap().contains(".iso"));
}

#[test]
fn mcp_cli_grants_and_single_machine_inventory_are_enforced_over_stdio() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab.json");
    let cli = || {
        let mut command = boxcraft();
        command.arg("--library").arg(&path);
        command
    };
    let create = |name: &str| {
        let result = cli().args(["create", name]).output().unwrap();
        assert!(result.status.success());
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["id"].as_str().unwrap().to_owned()
    };
    let id = create("Visible");
    let other = create("Hidden");
    let before = std::fs::read(&path).unwrap();
    let folder = dir.path().to_str().unwrap().to_owned();
    let roots = || ["--automation-read-root", &folder, "--automation-write-root", &folder];
    // Without both roots the server answers nothing, whatever else it is granted.
    for given in [&[][..], &roots()[..2], &roots()[2..]] {
        let refused = cli().arg("mcp").args(given).arg("--allow-write").stdin(Stdio::null()).output().unwrap();
        assert!(!refused.status.success());
        assert!(refused.stdout.is_empty());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("--automation-read-root"));
    }
    let request = |flags: &[&str]| {
        let mut process =
            cli().arg("mcp").args(roots()).args(flags).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut input = process.stdin.take().unwrap();
        for message in [
            json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","method":"tools/list","id":2}),
            json!({"jsonrpc":"2.0","method":"resources/read","params":{"uri":"boxcraft://machines"},"id":3}),
            json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"get_machine","arguments":{"id":other}},"id":4}),
        ] {
            writeln!(input, "{message}").unwrap();
        }
        drop(input);
        let output = process.wait_with_output().unwrap();
        assert!(output.status.success());
        let replies: Vec<Value> = std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], "boxcraft");
        let tools = replies[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let inventory: Value =
            serde_json::from_str(replies[2]["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
        (tools, inventory, replies[3]["result"].clone())
    };
    let (tools, inventory, reply) = request(&[]);
    assert_eq!(tools.len(), 14);
    for name in ["power", "screenshot", "send_key", "create_machine"] {
        assert!(!tools.iter().any(|item| item == name));
    }
    assert_eq!(inventory["machines"].as_array().unwrap().len(), 2);
    assert!(reply.to_string().contains("Hidden"));
    // Each of these is refused for its grants, with the roots in place.
    let refused = |flags: &[&str]| !cli().arg("mcp").args(roots()).args(flags).output().unwrap().status.success();
    assert!(refused(&["--allow-input"]));
    let (tools, inventory, reply) = request(&["--allow-input", "--allow-capture", "--machine", &id]);
    assert!(tools.iter().any(|item| item == "send_key"));
    assert!(tools.iter().any(|item| item == "screenshot"));
    assert!(!tools.iter().any(|item| item == "power"));
    assert_eq!(inventory["machines"].as_array().unwrap().len(), 1);
    assert_eq!(inventory["machines"][0]["id"], id);
    assert_eq!(reply["isError"], true);
    assert!(!reply.to_string().contains("Hidden"));
    assert!(refused(&["--allow-input", "--allow-library-input", "--machine", &id]));
    // The guest agent is granted like input: for one machine, or by its own flag for the library.
    assert!(refused(&["--allow-guest-agent"]));
    assert!(refused(&["--allow-guest-agent", "--allow-library-guest-agent", "--machine", &id]));
    let (tools, _, _) = request(&["--allow-library-guest-agent"]);
    assert!(tools.iter().any(|item| item == "guest_exec"));
    assert!(!tools.iter().any(|item| item == "send_key" || item == "screenshot" || item == "power"));
    let (tools, _, _) = request(&["--allow-capture", "--allow-write", "--allow-library-input"]);
    assert!(tools.iter().any(|item| item == "wait_for_display"));
    assert!(!tools.iter().any(|item| item == "guest_exec" || item == "guest_info"));
    // Input for the whole library needs no machine and leaves every machine in view.
    let (tools, inventory, _) = request(&["--allow-library-input"]);
    assert!(tools.iter().any(|item| item == "send_key"));
    assert!(!tools.iter().any(|item| item == "power"));
    assert_eq!(inventory["machines"].as_array().unwrap().len(), 2);
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn guided_setup_rejects_extra_password_lines_without_echoing_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab.json");
    let mut child = boxcraft()
        .arg("--library")
        .arg(&path)
        .args([
            "install",
            "00000000-0000-4000-8000-000000000000",
            "unused.iso",
            "--user",
            "fixture",
            "--hostname",
            "guest",
            "--password-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"synthetic-value\nextra\n").unwrap();
    let result = child.wait_with_output().unwrap();
    let error = std::str::from_utf8(&result.stderr).unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty() && error.contains("exactly one password line"));
    assert!(!error.contains("synthetic-value"));
    assert!(!path.exists());
}

// Hosts with no backend for forwards or shares used to save them and do nothing.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
#[test]
fn forwards_and_shares_are_refused_where_no_backend_applies_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab.json");
    let cli = |args: &[&str]| boxcraft().arg("--library").arg(&path).args(args).output().unwrap();
    let machine: Value = serde_json::from_slice(&cli(&["create", "Sandbox"]).stdout).unwrap();
    let id = machine["id"].as_str().unwrap();
    let forward = ["forward", id, "--rule", "tcp:2222:22"];
    // Apple silicon forwards ports to the QEMU disk the CLI makes, and serves folders. The folder need not
    // exist: the refusal comes before it is resolved.
    let refused = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        assert!(cli(&forward).status.success());
        vec![]
    } else {
        vec![forward, ["share", id, "--folder", "docs=/host/folder"]]
    };
    for args in refused {
        let output = cli(&args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Linux x86-64"), "{args:?}");
        // Reading and clearing still work.
        assert!(cli(&args[..2]).status.success());
        assert!(cli(&[args[0], id, "--clear"]).status.success());
    }
}

#[test]
fn a_closed_output_pipe_ends_the_cli_without_a_panic_or_message() {
    let dir = tempfile::tempdir().unwrap();
    for command in [&["catalog"][..], &["list"], &["credits"]] {
        // The reader is gone before the CLI starts, so its first write to stdout fails.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let result = Command::new(env!("CARGO_BIN_EXE_boxcraft-cli"))
            .arg("--library")
            .arg(dir.path().join("lab.json"))
            .args(command)
            .stdout(writer)
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(result.status.success(), "{command:?}");
        assert!(result.stderr.is_empty(), "{command:?}: {}", String::from_utf8_lossy(&result.stderr));
    }
}

// `disk --engine` names the engine of a new disk. A named engine that cannot run the machine is
// refused with the reason, and no disk of the other engine is made in its place.
#[test]
fn disk_engine_is_refused_by_name_where_it_cannot_run_the_machine() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab.json");
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_boxcraft-cli")).arg("--library").arg(&path).args(args).output().unwrap()
    };
    let create = |name: &str, architecture: &str| {
        // A small disk, so a runner short of space still makes the one asked for by name.
        let made: Value =
            serde_json::from_slice(&cli(&["create", name, "--architecture", architecture, "--disk-gib", "2"]).stdout)
                .unwrap();
        made["id"].as_str().unwrap().to_owned()
    };
    let x86 = create("Old PC", "x86");
    let unknown = cli(&["disk", &x86, "--engine", "fastest"]);
    assert!(!unknown.status.success() && String::from_utf8_lossy(&unknown.stderr).contains("auto, qemu or native"));
    // A 32-bit PC is nothing Apple's framework runs, and Linux has no engine of its own.
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        let refused = cli(&["disk", &x86, "--engine", "native"]);
        let reason = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(!refused.status.success(), "{reason}");
        let expected =
            if cfg!(target_os = "linux") { "QEMU runs every disk here" } else { "Apple Virtualization cannot run" };
        assert!(reason.contains(expected), "{reason}");
        let listed: Value = serde_json::from_slice(&cli(&["list"]).stdout).unwrap();
        assert!(listed[0]["disk"].is_null(), "a refusal made no disk: {listed}");
    }
    // Apple's own engine by name needs no QEMU, and the answer says which engine the disk belongs to.
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        let arm = create("Arm", "aarch64");
        let made = cli(&["disk", &arm, "--engine", "native"]);
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let disk: Value = serde_json::from_slice(&made.stdout).unwrap();
        assert_eq!(disk["engine"], "Apple Virtualization");
        assert!(std::path::Path::new(disk["directory"].as_str().unwrap()).join("disk.raw").is_file());
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn catalog_and_plan_distinguish_guided_recipes_from_manual_and_foreign_media() {
    let run = |args: &[&str]| -> Value {
        let output = boxcraft().args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let catalog = run(&["catalog"]);
    let rows = catalog.as_array().unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (id, recipe, here) in
        [("alpine-extended", true, true), ("alpine", false, false), ("debian", true, true), ("debian-arm", true, false)]
    {
        let row = rows.iter().find(|row| row["id"] == id).unwrap();
        // A sparse placeholder exercises the size-based hint, not integrity or guest setup.
        let path = dir.path().join(row["filename"].as_str().unwrap());
        std::fs::File::create(&path).unwrap().set_len(row["iso_size"].as_u64().unwrap()).unwrap();
        let plan = run(&["plan", path.to_str().unwrap()]);
        assert_eq!(row["guided_recipe"], recipe, "catalog recipe for {id}");
        assert_eq!(row["guided_here"], here, "catalog host support for {id}");
        assert_eq!(plan["guided_recipe"], recipe, "plan recipe for {id}");
        assert_eq!(plan["guided_here"], here, "plan host support for {id}");
        let hint = plan["guidance"].as_str().unwrap();
        if here {
            assert!(hint.contains("size") && hint.contains("digest"), "{id}: {hint}");
        } else if !recipe {
            assert!(hint.contains("manual install"), "{id}: {hint}");
        } else {
            assert!(hint.contains("Arm64"), "{id}: {hint}");
        }
    }
}

#[test]
fn firmware_boot_menu_can_be_saved_and_reset_without_baking_in_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("library.json");
    let json = |args: &[&str]| -> Value {
        let output = boxcraft().arg("--library").arg(&path).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let plan = json(&["create", "Default boot menu", "--memory-mib", "512", "--architecture", "x86-64"]);
    assert!(plan["config"].get("boot_menu").is_none());
    let id = plan["id"].as_str().unwrap();
    assert_eq!(json(&["edit", id, "--boot-menu", "hide"])["config"]["boot_menu"], "hide");
    let settings = json(&["config", id, "--explain"]);
    assert!(
        settings["settings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["setting"] == "config.boot_menu" && row["value"] == "Hide")
    );
    assert!(json(&["edit", id, "--boot-menu", "default"])["config"].get("boot_menu").is_none());
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn an_edit_refused_for_secure_boot_saves_none_of_its_other_changes() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let cli = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();
    let made = cli(&["create", "Lab", "--architecture", "x86_64", "--firmware", "uefi"]);
    let made: Value = serde_json::from_slice(&made.stdout).unwrap();
    let id = made["id"].as_str().unwrap();
    // The entry of a disk is enough: neither QEMU nor its files are needed to be refused.
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&library).unwrap()).unwrap();
    saved["library"]["machines"][0]["disk"] =
        serde_json::json!({"id": id, "gib": made["config"]["disk_gib"], "architecture": "x86_64", "firmware": "uefi"});
    std::fs::write(&library, serde_json::to_vec(&saved).unwrap()).unwrap();
    let refused = cli(&["edit", id, "--notes", "Added", "--secure-boot", "capable"]);
    assert!(!refused.status.success());
    let listed: Value = serde_json::from_slice(&cli(&["list"]).stdout).unwrap();
    assert!(listed[0]["config"]["notes"].is_null(), "{}", String::from_utf8_lossy(&refused.stderr));
}

#[test]
fn guest_watchdog_is_saved_and_explained_only_when_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab.json");
    let call = |args: &[&str]| boxcraft().arg("--library").arg(&path).args(args).output().unwrap();
    let json = |args: &[&str]| -> Value {
        let output = call(args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let default = json(&["create", "Default watchdog", "--memory-mib", "512"]);
    assert!(default["config"].get("watchdog").is_none());
    let saved = json(&["create", "Watchdog", "--architecture", "x86_64", "--memory-mib", "512", "--watchdog", "true"]);
    let id = saved["id"].as_str().unwrap();
    assert_eq!(saved["config"]["watchdog"], true);
    let explain = json(&["config", id, "--explain"]);
    let setting =
        explain["settings"].as_array().unwrap().iter().find(|row| row["setting"] == "config.watchdog").unwrap();
    assert_eq!(setting["value"], "On");
    let refused = call(&["edit", id, "--guest-reset", "power-off"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("needs On guest reset set to Restart"));
    let disabled = json(&["edit", id, "--watchdog", "false", "--guest-reset", "power-off"]);
    assert!(disabled["config"].get("watchdog").is_none());
    assert_eq!(disabled["config"]["guest_reset"], "shutdown");
}

#[test]
fn guest_reset_policy_is_saved_by_create_and_edit_without_changing_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lab.json");
    let json = |args: &[&str]| -> Value {
        let output = boxcraft().arg("--library").arg(&path).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let omitted = json(&["create", "Default reset", "--memory-mib", "512"]);
    assert!(omitted["config"].get("guest_reset").is_none());
    let saved = json(&["create", "Power off on reset", "--memory-mib", "512", "--guest-reset", "power-off"]);
    let id = saved["id"].as_str().unwrap();
    assert_eq!(saved["config"]["guest_reset"], "shutdown");
    let explain = json(&["config", id, "--explain"]);
    let setting = explain["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|setting| setting["setting"] == "config.guest_reset")
        .unwrap();
    assert_eq!(setting["value"], "Power off");
    if cfg!(target_os = "linux") {
        assert_eq!(setting["here"], "used");
    }
    assert!(json(&["edit", id, "--guest-reset", "restart"])["config"].get("guest_reset").is_none());
}

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    target_os = "windows",
    all(target_os = "macos", target_arch = "aarch64")
))]
#[test]
fn inspect_reports_a_standalone_raw_disk_without_creating_a_library() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    // Bigger than the OVF preview limit, aligned and containing an ordinary boot signature.
    let mut bytes = vec![0; 5 * 1024 * 1024];
    bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    for name in ["disk.img", "disk.RAW"] {
        let source = dir.path().join(name);
        std::fs::write(&source, &bytes).unwrap();
        let output = boxcraft().arg("--library").arg(&library).arg("inspect").arg(&source).output().unwrap();
        assert!(output.status.success(), "{name}: {}", String::from_utf8_lossy(&output.stderr));
        let inspected: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(inspected["kind"], "disk", "{name}");
        assert_eq!(inspected["disk_bytes"].as_u64(), Some(bytes.len() as u64));
        assert!(inspected["firmware"].is_null(), "no firmware guessed from raw sectors");
        assert!(!library.exists());
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
    }
}

#[test]
fn start_disposable_refuses_installer_and_diskless_machines() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let created = boxcraft().args(["--library", library.to_str().unwrap(), "create", "Disp"]).output().unwrap();
    assert!(created.status.success());
    let id = serde_json::from_slice::<Value>(&created.stdout).unwrap()["id"].as_str().unwrap().to_owned();
    let iso = dir.path().join("disc.iso");
    std::fs::write(&iso, b"iso").unwrap();

    let combo = boxcraft()
        .args([
            "--library",
            library.to_str().unwrap(),
            "start",
            &id,
            "--disposable",
            "--installer",
            iso.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!combo.status.success());
    assert!(String::from_utf8_lossy(&combo.stderr).contains("installer"));

    let no_disk =
        boxcraft().args(["--library", library.to_str().unwrap(), "start", &id, "--disposable"]).output().unwrap();
    assert!(!no_disk.status.success());
    let no_disk_err = String::from_utf8_lossy(&no_disk.stderr);
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64")
    ))]
    const EXPECTED_NO_DISK: &str = "No disk";
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64")
    )))]
    const EXPECTED_NO_DISK: &str = "this host does not run";
    assert!(no_disk_err.contains(EXPECTED_NO_DISK), "{no_disk_err}");

    let status = boxcraft().args(["--library", library.to_str().unwrap(), "status", &id]).output().unwrap();
    assert!(status.status.success());
    let parsed: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(parsed["state"], "off");
    assert!(parsed.get("disposable").is_none());
}

#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
mod clone_history;
#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
mod vbox_snapshots;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn host_reports_the_selected_qemu_vnc_support_without_starting_a_guest() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let qemu = dir.path().join("qemu-system-x86_64");
    let launch = dir.path().join("launched");
    for (options, expected) in [
        ("printf '%s\\n' '-machine type' '-display type' '-vnc display'", Value::Bool(true)),
        ("printf '%s\\n' '-machine type' '-display type'", Value::Bool(false)),
        ("exit 1", Value::Null),
    ] {
        std::fs::write(
            &qemu,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n --version) echo 'QEMU emulator version 11.1.3' ;;\n -help) {options} ;;\n -no-user-config) case \"$*\" in *\"-machine none\"*\"-sandbox \"*) cat >/dev/null; exit 0 ;; *) : > \"$QEMU_LAUNCH_SENTINEL\"; exit 99 ;; esac ;;\n *) : > \"$QEMU_LAUNCH_SENTINEL\"; exit 99 ;;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&qemu, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output =
            boxcraft().env("PATH", dir.path()).env("QEMU_LAUNCH_SENTINEL", &launch).arg("host").output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let host: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(host["qemu"]["path"], qemu.to_str().unwrap());
        assert_eq!(host["qemu"]["seccomp_sandbox"], Value::Bool(true));
        assert_eq!(host["qemu_vnc"], expected);
        assert!(!launch.exists(), "host started the fake guest");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn landlock_trampoline_confines_filesystem_access_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let allowed = dir.path().join("vm-dir");
    let secret_dir = dir.path().join("sibling-secret");
    let ro_file = dir.path().join("readonly.iso");
    std::fs::create_dir(&allowed).unwrap();
    std::fs::create_dir(&secret_dir).unwrap();
    let secret = secret_dir.join("key.txt");
    std::fs::write(&secret, "top-secret").unwrap();
    std::fs::write(&ro_file, "public-iso").unwrap();

    // Missing separator or invalid policy must fail closed without executing any target binary.
    let bad_sep = boxcraft()
        .env("BOXCRAFT_LANDLOCK_POLICY", "{}")
        .args(["__boxcraft-landlock-exec", "/bin/true"])
        .output()
        .unwrap();
    assert_eq!(bad_sep.status.code(), Some(126));

    let bad_json = boxcraft()
        .env("BOXCRAFT_LANDLOCK_POLICY", "not-json")
        .args(["__boxcraft-landlock-exec", "--", "/bin/true"])
        .output()
        .unwrap();
    assert_eq!(bad_json.status.code(), Some(126));

    let missing_prog =
        boxcraft().env("BOXCRAFT_LANDLOCK_POLICY", "{}").args(["__boxcraft-landlock-exec", "--"]).output().unwrap();
    assert_eq!(missing_prog.status.code(), Some(126));

    // Only assert kernel enforcement when the running kernel enables Landlock LSM.
    let host_out = boxcraft().arg("host").output().unwrap();
    assert!(host_out.status.success());
    let host: Value = serde_json::from_slice(&host_out.stdout).unwrap();
    if host["qemu"]["landlock_sandbox"] != Value::Bool(true) {
        return;
    }

    let missing_required = serde_json::json!({
        "read_exec": ["/usr", "/lib", "/lib64", "/bin"],
        "system_read_only": ["/etc"],
        "read_only": [dir.path().join("does-not-exist.iso")],
        "read_write": [allowed],
        "devices": ["/dev/null"]
    });
    let bad_req = boxcraft()
        .env("BOXCRAFT_LANDLOCK_POLICY", missing_required.to_string())
        .args(["__boxcraft-landlock-exec", "--", "/bin/true"])
        .output()
        .unwrap();
    assert_eq!(bad_req.status.code(), Some(126));

    let policy = serde_json::json!({
        "read_exec": ["/usr", "/lib", "/lib64", "/lib32", "/bin", "/sbin"],
        "system_read_only": ["/etc", "/proc", "/sys"],
        "read_only": [ro_file],
        "read_write": [allowed],
        "devices": ["/dev/null", "/dev/zero", "/dev/urandom"]
    });
    let policy_str = policy.to_string();

    // Allowed read-only file succeeds, allowed read-write dir creates & reads, and policy env is stripped.
    let script = format!(
        "set -e; test -z \"$BOXCRAFT_LANDLOCK_POLICY\"; cat '{}'; echo ok > '{}/ok.txt'; cat '{}/ok.txt'",
        ro_file.display(),
        allowed.display(),
        allowed.display()
    );
    let ok = boxcraft()
        .env("BOXCRAFT_LANDLOCK_POLICY", &policy_str)
        .args(["__boxcraft-landlock-exec", "--", "/bin/sh", "-c", &script])
        .output()
        .unwrap();
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(stdout.contains("public-iso") && stdout.contains("ok"), "{stdout}");

    // Writing to the read-only ISO is refused by the kernel.
    let write_ro = boxcraft()
        .env("BOXCRAFT_LANDLOCK_POLICY", &policy_str)
        .args(["__boxcraft-landlock-exec", "--", "/bin/sh", "-c", &format!("echo x >> '{}'", ro_file.display())])
        .output()
        .unwrap();
    assert!(!write_ro.status.success());

    // Reading or writing outside allowed directories (sibling secret) is refused by the kernel.
    let read_secret = boxcraft()
        .env("BOXCRAFT_LANDLOCK_POLICY", &policy_str)
        .args(["__boxcraft-landlock-exec", "--", "/bin/sh", "-c", &format!("cat '{}'", secret.display())])
        .output()
        .unwrap();
    assert!(!read_secret.status.success());
    assert!(!String::from_utf8_lossy(&read_secret.stdout).contains("top-secret"));

    let write_secret = boxcraft()
        .env("BOXCRAFT_LANDLOCK_POLICY", &policy_str)
        .args([
            "__boxcraft-landlock-exec",
            "--",
            "/bin/sh",
            "-c",
            &format!("echo pwn > '{}/pwn.txt'", secret_dir.display()),
        ])
        .output()
        .unwrap();
    assert!(!write_secret.status.success());
    assert!(!secret_dir.join("pwn.txt").exists());
}
