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
fn mcp_installer_plan_reports_the_same_guided_availability_as_cli() {
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    // Planning matches catalog sizes only. Sparse files exercise that hint without downloading media.
    let alpine = boxcraft_engine::catalog::IMAGES.iter().find(|image| image.id == "alpine-arm").unwrap();
    let extended = boxcraft_engine::catalog::IMAGES.iter().find(|image| image.id == "alpine-extended").unwrap();
    for (name, size, has_recipe) in [
        (alpine.filename, alpine.iso_size, false),
        (extended.filename, extended.iso_size, true),
        ("unknown.iso", 4096, false),
    ] {
        let iso = dir.path().join(name);
        std::fs::File::create(&iso).unwrap().set_len(size).unwrap();
        let cli = boxcraft().arg("plan").arg(&iso).output().unwrap();
        assert!(cli.status.success(), "{}", String::from_utf8_lossy(&cli.stderr));
        let cli: Value = serde_json::from_slice(&cli.stdout).unwrap();
        assert_eq!(cli["guided_recipe"], has_recipe, "{name}");
        assert_eq!(cli["guided_here"], has_recipe && cfg!(all(target_os = "linux", target_arch = "x86_64")), "{name}");
        if !has_recipe && size > 4096 {
            assert!(cli["guidance"].as_str().unwrap().contains("No guided setup recipe matches this image size"));
        }

        let mut server = boxcraft()
            .arg("mcp")
            .arg("--automation-read-root")
            .arg(dir.path())
            .arg("--automation-write-root")
            .arg(&out)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = server.stdin.take().unwrap();
        for message in [
            json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"plan_installer","arguments":{"iso":iso}},"id":2}),
        ] {
            writeln!(input, "{message}").unwrap();
        }
        drop(input);
        let response = server.wait_with_output().unwrap();
        assert!(response.status.success());
        let reply = std::str::from_utf8(&response.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|reply| reply["id"] == 2)
            .unwrap();
        let mcp: Value = serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        for key in ["guided_recipe", "guided_here", "guidance"] {
            assert_eq!(mcp[key], cli[key], "{name}: {key}");
        }
    }
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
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
    assert_eq!(tools.len(), 16);
    assert!(tools.iter().any(|item| item == "list_networks"));
    assert!(tools.iter().any(|item| item == "list_cpu_models"));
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
fn a_macos_account_password_is_read_whole_whatever_characters_it_has() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let made = Command::new(env!("CARGO_BIN_EXE_boxcraft-cli"))
        .arg("--library")
        .arg(&library)
        .args(["create", "Mac"])
        .output()
        .unwrap();
    let id = serde_json::from_slice::<Value>(&made.stdout).unwrap()["id"].as_str().unwrap().to_owned();
    // No macOS guest can be set up here, so the command stops right after it has read the password.
    let answer = |password: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_boxcraft-cli"))
            .arg("--library")
            .arg(&library)
            .args(["install-macos", &id, "--ipsw", "none.ipsw", "--user", "lab", "--full-name", "Lab"])
            .args(["--password-stdin", "--accept-license"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A refusal may come before the whole line is written.
        let _ = writeln!(child.stdin.take().unwrap(), "{password}");
        String::from_utf8(child.wait_with_output().unwrap().stderr).unwrap()
    };
    let longest = "é".repeat(128);
    assert!(answer(&longest).contains("macOS"), "{}", answer(&longest));
    // One more character is refused, not cut off: the account would get a password nobody typed.
    for long in [format!("{longest}é"), "a".repeat(129), format!("a{}", "é".repeat(200))] {
        assert!(answer(&long).contains("at most 128 characters"), "{}", answer(&long));
    }
}

#[test]
fn a_closed_output_pipe_ends_the_cli_without_a_panic_or_message() {
    let dir = tempfile::tempdir().unwrap();
    for command in [&["catalog"][..], &["list"], &["credits"], &["gpu-readiness", "--steps"]] {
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
    let kde = rows.iter().find(|row| row["id"] == "kde-nightly").expect("kde-nightly rolling entry");
    assert_eq!(kde["rolling"], true);
    assert_eq!(kde["guided_recipe"], false);
    assert_eq!(kde["guided_here"], false);
    assert!(kde.get("filename").is_none());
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

#[test]
fn optical_first_can_be_saved_and_reset_to_an_omitted_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("library.json");
    let json = |args: &[&str]| -> Value {
        let output = boxcraft().arg("--library").arg(&path).args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let saved = json(&[
        "create",
        "Optical first test",
        "--memory-mib",
        "512",
        "--architecture",
        "x86-64",
        "--boot-order",
        "optical",
    ]);
    let id = saved["id"].as_str().unwrap();
    assert_eq!(saved["config"]["boot_order"], "optical");
    assert!(
        json(&["config", id, "--explain"])["settings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["setting"] == "config.boot_order" && row["value"] == "Optical first")
    );
    assert!(json(&["edit", id, "--boot-order", "default"])["config"].get("boot_order").is_none());
}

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
    for args in [
        &["edit", id, "--name", "Unconfirmed", "--notes", "Added", "--secure-boot", "capable"][..],
        &["edit", id, "--name", "Confirmed", "--notes", "Added", "--secure-boot", "capable", "--replace-variables"][..],
    ] {
        let refused = cli(args);
        assert!(!refused.status.success(), "{args:?}");
        let listed: Value = serde_json::from_slice(&cli(&["list"]).stdout).unwrap();
        assert_eq!(listed[0]["config"]["name"], "Lab", "{}", String::from_utf8_lossy(&refused.stderr));
        assert!(listed[0]["config"]["notes"].is_null(), "{}", String::from_utf8_lossy(&refused.stderr));
        assert!(listed[0]["config"]["secure_boot"].is_null(), "{}", String::from_utf8_lossy(&refused.stderr));
    }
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
fn a_qemu_system_disk_serial_is_saved_validated_and_clearable() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("library.json");
    let run = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();
    let json = |args: &[&str]| -> Value {
        let output = run(args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let machine = json(&["create", "Lab", "--memory-mib", "512", "--disk-serial", "LAB-A.42"]);
    let id = machine["id"].as_str().unwrap();
    assert_eq!(machine["config"]["disk_serial"], "LAB-A.42");
    let invalid = run(&["edit", id, "--disk-serial", "wrong,drive=other"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Disk serial"));
    assert_eq!(json(&["config", id])["config"]["disk_serial"], "LAB-A.42");
    let cleared = json(&["edit", id, "--disk-serial", ""]);
    assert!(cleared["config"].get("disk_serial").is_none());
}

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

#[test]
fn cli_send_dir_fails_cleanly_on_a_stopped_machine() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let created = boxcraft().args(["--library", library.to_str().unwrap(), "create", "TransferTest"]).output().unwrap();
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    let id = serde_json::from_slice::<Value>(&created.stdout).unwrap()["id"].as_str().unwrap().to_owned();

    let payload = dir.path().join("payload");
    std::fs::create_dir(&payload).unwrap();
    std::fs::write(payload.join("a.txt"), b"hello").unwrap();

    let res = boxcraft()
        .args(["--library", library.to_str().unwrap(), "send-dir", &id, payload.to_str().unwrap(), "/tmp/drop"])
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(!String::from_utf8_lossy(&res.stderr).trim().is_empty());

    let fetch_dest = dir.path().join("fetched");
    let fetch_res = boxcraft()
        .args(["--library", library.to_str().unwrap(), "fetch-dir", &id, "/tmp/drop", fetch_dest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!fetch_res.status.success());
    assert!(!String::from_utf8_lossy(&fetch_res.stderr).trim().is_empty());
    assert!(!fetch_dest.exists());
}

#[test]
fn guest_tools_reports_rollback_guidance_and_creates_explicit_non_automatic_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let run = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();
    let json = |args: &[&str]| -> Value {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let created = json(&[
        "create",
        "DriverLab",
        "--guest",
        "Windows 11",
        "--architecture",
        "x86_64",
        "--firmware",
        "bios",
        "--disk-gib",
        "1",
    ]);
    let id = created["id"].as_str().unwrap();

    // Without a disk, guest-tools is read-only and reports rollback guidance honestly.
    let advice = json(&["guest-tools", id]);
    assert_eq!(advice["rollback"]["checkpoint_supported"], false);
    assert!(advice["rollback"]["checkpoint_unavailable_reason"].as_str().unwrap().contains("Attach a disk"));
    assert!(
        advice["rollback"]["recovery_steps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s.as_str().unwrap().contains("pnputil"))
    );
    assert!(advice.get("checkpoint").is_none());

    // Passing --note without --checkpoint or --checkpoint-name fails cleanly.
    let bad_note = run(&["guest-tools", id, "--note", "orphan note"]);
    assert!(!bad_note.status.success());
    assert!(String::from_utf8_lossy(&bad_note.stderr).contains("--checkpoint"));

    // Passing --checkpoint without a disk fails cleanly.
    assert!(!run(&["guest-tools", id, "--checkpoint"]).status.success());

    #[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
    {
        let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
        if !std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
            assert!(!required, "Linux CI must install qemu-utils");
            return;
        }
        let _ = json(&["disk", id, "--engine", "qemu"]);
        let _ = json(&["data-disk", id, "--add", "1"]);

        // Read-only query reports checkpoint_supported=true, creates no snapshots, and does not
        // fabricate a restore_command for a non-existent checkpoint.
        let ready = json(&["guest-tools", id]);
        assert_eq!(ready["rollback"]["checkpoint_supported"], true);
        assert!(ready["rollback"]["pre_change_command"].as_str().unwrap().contains("--checkpoint"));
        assert!(ready["rollback"].get("restore_command").is_none(), "{ready}");
        assert!(
            ready["rollback"]["recovery_steps"][0].as_str().unwrap().contains("<checkpoint name>"),
            "{}",
            ready["rollback"]["recovery_steps"][0]
        );
        assert_eq!(json(&["snapshot", id, "list"])["snapshots"].as_array().unwrap().len(), 0);

        // Explicit --checkpoint creates a non-automatic UTC checkpoint with the default description,
        // and both checkpoint.restore_command and rollback.restore_command name that exact checkpoint.
        let first = json(&["guest-tools", id, "--checkpoint"]);
        let first_name = first["checkpoint"]["name"].as_str().unwrap().to_owned();
        assert!(first_name.starts_with("Before guest tools "));
        assert!(first["checkpoint"]["description"].as_str().unwrap().contains("Pre-change rollback checkpoint"));
        assert!(first["checkpoint"]["restore_command"].as_str().unwrap().contains(&first_name));
        assert_eq!(first["rollback"]["restore_command"], first["checkpoint"]["restore_command"]);

        // A later read-only query reports the existing checkpoint's restore command, which actually restores it.
        let after_first = json(&["guest-tools", id]);
        assert_eq!(after_first["rollback"]["restore_command"], first["checkpoint"]["restore_command"]);
        assert!(
            after_first["rollback"]["recovery_steps"][0].as_str().unwrap().contains(&first_name),
            "{}",
            after_first["rollback"]["recovery_steps"][0]
        );
        let restored = run(&["snapshot", id, "restore", &first_name, "--confirm"]);
        assert!(restored.status.success(), "{}", String::from_utf8_lossy(&restored.stderr));

        // Custom --checkpoint-name and --note preserve manual naming and description, and both
        // restore commands in the reply agree.
        let second =
            json(&["guest-tools", id, "--checkpoint-name", "Before virtio 0.1.302", "--note", "Upgrade driver disc"]);
        assert_eq!(second["checkpoint"]["name"], "Before virtio 0.1.302");
        assert_eq!(second["checkpoint"]["description"], "Upgrade driver disc");
        assert_eq!(second["rollback"]["restore_command"], second["checkpoint"]["restore_command"]);
        assert!(
            second["rollback"]["recovery_steps"][0].as_str().unwrap().contains("Before virtio 0.1.302"),
            "{}",
            second["rollback"]["recovery_steps"][0]
        );

        // Custom --checkpoint-name without --note uses the default driver-checkpoint description,
        // so later read-only guest-tools queries continue pointing at it.
        let third = json(&["guest-tools", id, "--checkpoint-name", "Before virtio 0.1.303"]);
        assert_eq!(third["rollback"]["restore_command"], third["checkpoint"]["restore_command"]);
        let after_third = json(&["guest-tools", id]);
        assert_eq!(after_third["rollback"]["restore_command"], third["checkpoint"]["restore_command"]);

        // Reserved automatic snapshot names are refused.
        assert!(!run(&["guest-tools", id, "--checkpoint-name", "Auto 2026-12-20 08.31.55"]).status.success());

        // All three checkpoints appear in the snapshot tree as non-automatic with descriptions preserved.
        let listed = json(&["snapshot", id, "list"]);
        let tree = listed["tree"].as_array().unwrap();
        assert_eq!(tree.len(), 3);
        assert!(tree.iter().all(|node| node["automatic"] == false));
        let custom_node = tree.iter().find(|n| n["name"] == "Before virtio 0.1.302").unwrap();
        assert_eq!(custom_node["description"], "Upgrade driver disc");

        // The suggested restore command succeeds end-to-end across system + data disks.
        let restored = json(&["snapshot", id, "restore", "Before virtio 0.1.302", "--confirm"]);
        assert_eq!(restored["current"]["parent"], "Before virtio 0.1.302");
    }
}

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64"),
    target_os = "windows"
))]
#[test]
fn cli_inspects_and_imports_standalone_qcow2_disk_and_refuses_backed_images() {
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        return;
    }
    let qemu_img = "qemu-img";
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("disk.raw");
    let mut bytes = vec![0u8; 256 * 1024];
    bytes[0..512].fill(0x55);
    bytes[131072..131584].fill(0xA5);
    std::fs::write(&raw, &bytes).unwrap();

    let source = dir.path().join("guest.qcow2");
    let conv = Command::new(qemu_img)
        .args(["convert", "-c", "-f", "raw", "-O", "qcow2"])
        .arg(&raw)
        .arg(&source)
        .status()
        .unwrap();
    assert!(conv.success());
    let before = std::fs::read(&source).unwrap();

    // Read-only inspection reports the virtual size without creating any files.
    let inspected = boxcraft().args(["inspect", source.to_str().unwrap()]).output().unwrap();
    assert!(inspected.status.success(), "{}", String::from_utf8_lossy(&inspected.stderr));
    let info: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(info["kind"], "disk");
    assert_eq!(info["disk_bytes"], 256 * 1024);

    // Import copies sectors into a new standalone managed QCOW2 while leaving the source unchanged.
    let library = dir.path().join("lab.json");
    let imported = boxcraft()
        .args([
            "--library",
            library.to_str().unwrap(),
            "import-disk",
            source.to_str().unwrap(),
            "--name",
            "ImportedQcow2",
            "--architecture",
            "x86_64",
            "--firmware",
            "bios",
        ])
        .output()
        .unwrap();
    assert!(imported.status.success(), "{}", String::from_utf8_lossy(&imported.stderr));
    let created: Value = serde_json::from_slice(&imported.stdout).unwrap();
    let id = created["id"].as_str().unwrap();
    assert_eq!(created["machine"]["config"]["name"], "ImportedQcow2");
    assert_eq!(std::fs::read(&source).unwrap(), before, "source qcow2 must remain unchanged");

    // Verify guest-visible sectors match in the first 256 KiB (managed disk rounds up to 1 GiB).
    let mut machines_root = library.into_os_string();
    machines_root.push(".machines");
    let managed = std::path::PathBuf::from(machines_root).join(id).join("disk.qcow2");
    assert!(managed.is_file(), "managed disk missing at {}", managed.display());
    let dumped = dir.path().join("dumped.raw");
    let dump = Command::new(qemu_img)
        .args(["dd", "-f", "qcow2", "-O", "raw", "bs=65536", "count=4"])
        .arg(format!("if={}", managed.display()))
        .arg(format!("of={}", dumped.display()))
        .status()
        .unwrap();
    assert!(dump.success());
    assert_eq!(std::fs::read(&dumped).unwrap(), bytes);

    // A backed QCOW2 image is refused cleanly by inspect.
    let backed = dir.path().join("backed.qcow2");
    assert!(
        Command::new(qemu_img)
            .args(["create", "-f", "qcow2", "-b"])
            .arg(&source)
            .args(["-F", "qcow2"])
            .arg(&backed)
            .status()
            .unwrap()
            .success()
    );
    let refused = boxcraft().args(["inspect", backed.to_str().unwrap()]).output().unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("backing file"));
}

#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn cli_exports_inspects_and_imports_portable_archive_with_branched_snapshots_and_data_disks() {
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src_lib = dir.path().join("src.json");
    let dst_lib = dir.path().join("dst.json");
    let run = |lib: &std::path::Path, args: &[&str]| boxcraft().arg("--library").arg(lib).args(args).output().unwrap();
    let json = |lib: &std::path::Path, args: &[&str]| -> Value {
        let out = run(lib, args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // Create a multi-disk BIOS machine with NAT and a branched snapshot tree carrying historical RAM and descriptions.
    let created = json(
        &src_lib,
        &[
            "create",
            "PortableLab",
            "--guest",
            "Alpine Linux",
            "--architecture",
            "x86_64",
            "--firmware",
            "bios",
            "--memory-mib",
            "512",
            "--disk-gib",
            "1",
            "--network",
            "nat",
        ],
    );
    let src_id = created["id"].as_str().unwrap().to_owned();
    let _ = json(&src_lib, &["disk", &src_id, "--engine", "qemu"]);
    let _ = json(&src_lib, &["data-disk", &src_id, "--add", "1"]);

    // Base snapshot A (512 MiB), child B (1024 MiB), then restore A and branch C (768 MiB).
    let created = json(&src_lib, &["snapshot", &src_id, "create", "BaseA", "--description", "  Clean base  "]);
    assert_eq!(created["tree"][0]["description"], "Clean base");
    let invalid = run(&src_lib, &["snapshot", &src_id, "create", "Bad", "--description", "two\nlines"]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("one line"));
    assert_eq!(json(&src_lib, &["snapshot", &src_id, "list"])["snapshots"], serde_json::json!(["BaseA"]));
    let _ = json(&src_lib, &["edit", &src_id, "--memory-mib", "1024"]);
    let _ = json(&src_lib, &["snapshot", &src_id, "create", "BranchB"]);
    let _ = json(&src_lib, &["snapshot", &src_id, "restore", "BaseA", "--confirm"]);
    let _ = json(&src_lib, &["edit", &src_id, "--memory-mib", "768"]);
    let _ = json(&src_lib, &["snapshot", &src_id, "create", "BranchC"]);
    let _ = json(&src_lib, &["snapshot", &src_id, "describe", "BranchC", "--description", "Second branch"]);

    // Export portable native archive; BIOS rejects --include-uefi-vars cleanly.
    let archive_path = dir.path().join("portable-lab.boxcraft");
    let bad_uefi = run(&src_lib, &["export-archive", &src_id, archive_path.to_str().unwrap(), "--include-uefi-vars"]);
    assert!(!bad_uefi.status.success());
    assert!(!archive_path.exists());

    let exported = json(&src_lib, &["export-archive", &src_id, archive_path.to_str().unwrap()]);
    assert_eq!(exported["format"], "boxcraft");
    assert!(archive_path.is_file());

    // Read-only inspect reports portable metadata, data disks, and full snapshot list without mutating libraries.
    let inspected = boxcraft().args(["inspect", archive_path.to_str().unwrap()]).output().unwrap();
    assert!(inspected.status.success(), "{}", String::from_utf8_lossy(&inspected.stderr));
    let info: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(info["kind"], "boxcraft_archive");
    assert_eq!(info["name"], "PortableLab");
    assert_eq!(info["disk_gib"], 1);
    assert_eq!(info["data_disk_gib"], serde_json::json!([1]));
    assert_eq!(info["snapshots"].as_array().unwrap().len(), 3);
    assert_eq!(info["uefi_variables_included"], false);
    assert_eq!(info["tpm_excluded"], false);

    // Import into a brand-new library with fresh IDs and disconnected network.
    let imported = json(&dst_lib, &["import-archive", archive_path.to_str().unwrap(), "--trust-source"]);
    let dst_id = imported["id"].as_str().unwrap().to_owned();
    assert_ne!(dst_id, src_id);
    assert_eq!(imported["machine"]["config"]["name"], "PortableLab");
    assert_eq!(imported["machine"]["config"]["network"], "disconnected");
    assert_eq!(imported["machine"]["config"]["memory_mib"], 768);
    assert_eq!(imported["machine"]["data_disks"].as_array().unwrap().len(), 1);

    // Branched snapshot tree, descriptions, and historical RAM survive import across both branches!
    let listed = json(&dst_lib, &["snapshot", &dst_id, "list"]);
    let tree = listed["tree"].as_array().unwrap();
    assert_eq!(tree.len(), 3);
    assert_eq!(listed["current"]["parent"], "BranchC");
    let node_b = tree.iter().find(|n| n["name"] == "BranchB").unwrap();
    let node_c = tree.iter().find(|n| n["name"] == "BranchC").unwrap();
    assert_eq!(node_b["parent"], "BaseA");
    assert_eq!(node_c["parent"], "BaseA");
    assert_eq!(node_c["description"], "Second branch");

    let _ = json(&dst_lib, &["snapshot", &dst_id, "restore", "BranchB", "--confirm"]);
    let after_b = json(&dst_lib, &["list"]);
    assert_eq!(after_b[0]["config"]["memory_mib"], 1024);

    let _ = json(&dst_lib, &["snapshot", &dst_id, "restore", "BaseA", "--confirm"]);
    let after_a = json(&dst_lib, &["list"]);
    assert_eq!(after_a[0]["config"]["memory_mib"], 512);

    // Tampering with a single byte inside the archived disk payload must fail SHA-256 verification
    // without polluting the destination library.
    let mut tampered = std::fs::read(&archive_path).unwrap();
    let flip_index = tampered.len() - 1536;
    tampered[flip_index] ^= 0xFF;
    let bad_archive = dir.path().join("tampered.boxcraft");
    std::fs::write(&bad_archive, tampered).unwrap();
    let failed_import =
        run(&dst_lib, &["import-archive", bad_archive.to_str().unwrap(), "--trust-source", "--name", "TamperedCopy"]);
    assert!(!failed_import.status.success());
    let stderr = String::from_utf8_lossy(&failed_import.stderr);
    assert!(stderr.contains("SHA-256") || stderr.contains("integrity"), "{stderr}");
    assert_eq!(json(&dst_lib, &["list"]).as_array().unwrap().len(), 1);
}

#[cfg(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")))]
#[test]
fn cli_exports_and_imports_archive_when_data_disk_was_added_after_earlier_snapshot() {
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src_lib = dir.path().join("src.json");
    let dst_lib = dir.path().join("dst.json");
    let run = |lib: &std::path::Path, args: &[&str]| boxcraft().arg("--library").arg(lib).args(args).output().unwrap();
    let json = |lib: &std::path::Path, args: &[&str]| -> Value {
        let out = run(lib, args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // Case 1 (`snapshot-disk`): snapshot s1 before adding a data disk, then export and import.
    let c1 = json(
        &src_lib,
        &[
            "create",
            "SnapThenDisk",
            "--architecture",
            "x86_64",
            "--firmware",
            "bios",
            "--disk-gib",
            "1",
            "--memory-mib",
            "512",
            "--cpus",
            "1",
        ],
    );
    let id1 = c1["id"].as_str().unwrap().to_owned();
    let _ = json(&src_lib, &["disk", &id1, "--engine", "qemu"]);
    let _ = json(&src_lib, &["snapshot", &id1, "create", "s1"]);
    let _ = json(&src_lib, &["data-disk", &id1, "--add", "1"]);

    let archive1 = dir.path().join("snap-disk.boxcraft");
    let _ = json(&src_lib, &["export-archive", &id1, archive1.to_str().unwrap()]);
    let unix_now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let before = unix_now();
    let imp1 = json(&dst_lib, &["import-archive", archive1.to_str().unwrap(), "--trust-source"]);
    let after = unix_now();
    let created = imp1["machine"]["created"].as_u64().expect("imported machine has a creation time");
    assert!((before..=after).contains(&created));
    let inventory = json(&dst_lib, &["list"]);
    let reloaded = inventory.as_array().unwrap().iter().find(|machine| machine["id"] == imp1["id"]).unwrap();
    assert_eq!(reloaded["created"], created);
    let dst_id1 = imp1["id"].as_str().unwrap().to_owned();
    assert_eq!(imp1["machine"]["data_disks"].as_array().unwrap().len(), 1);
    let list1 = json(&dst_lib, &["snapshot", &dst_id1, "list"]);
    assert_eq!(list1["tree"].as_array().unwrap().len(), 1);
    let bad_restore1 = run(&dst_lib, &["snapshot", &dst_id1, "restore", "s1", "--confirm"]);
    assert!(!bad_restore1.status.success());
    assert!(
        String::from_utf8_lossy(&bad_restore1.stderr).contains("data disk"),
        "{}",
        String::from_utf8_lossy(&bad_restore1.stderr)
    );

    // Case 2 (`snapshot-disk-snapshot`): s1, add data disk, edit RAM, s2, then export and import.
    let _ = json(&src_lib, &["edit", &id1, "--memory-mib", "768"]);
    let _ = json(&src_lib, &["snapshot", &id1, "create", "s2"]);
    let archive2 = dir.path().join("snap-disk-snap.boxcraft");
    let _ = json(&src_lib, &["export-archive", &id1, archive2.to_str().unwrap()]);
    let imp2 =
        json(&dst_lib, &["import-archive", archive2.to_str().unwrap(), "--trust-source", "--name", "SnapDiskSnap"]);
    let dst_id2 = imp2["id"].as_str().unwrap().to_owned();
    assert_eq!(imp2["machine"]["data_disks"].as_array().unwrap().len(), 1);
    let list2 = json(&dst_lib, &["snapshot", &dst_id2, "list"]);
    let names2: Vec<&str> = list2["tree"].as_array().unwrap().iter().map(|n| n["name"].as_str().unwrap()).collect();
    assert_eq!(names2, vec!["s1", "s2"]);

    // s2 covered the data disk so restoring s2 succeeds; s1 predates the data disk so restoring s1 refuses.
    let _ = json(&dst_lib, &["edit", &dst_id2, "--memory-mib", "1024"]);
    let _ = json(&dst_lib, &["snapshot", &dst_id2, "restore", "s2", "--confirm"]);
    let after_s2 = json(&dst_lib, &["list"]);
    let restored = after_s2.as_array().unwrap().iter().find(|m| m["id"] == dst_id2).unwrap();
    assert_eq!(restored["config"]["memory_mib"], 768);

    let bad_restore2 = run(&dst_lib, &["snapshot", &dst_id2, "restore", "s1", "--confirm"]);
    assert!(!bad_restore2.status.success());
    assert!(
        String::from_utf8_lossy(&bad_restore2.stderr).contains("data disk"),
        "{}",
        String::from_utf8_lossy(&bad_restore2.stderr)
    );
}

#[cfg(any(
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "macos", target_arch = "aarch64"),
    target_os = "windows"
))]
#[test]
fn cli_inspects_and_imports_cold_libvirt_domain_xml_with_extensionless_qcow2_disk() {
    let required = cfg!(target_os = "linux") && std::env::var_os("CI").is_some();
    if !Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success()) {
        assert!(!required, "Linux CI must install qemu-utils");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("src.raw");
    let mut bytes = vec![0u8; 128 * 1024];
    bytes[0..512].fill(0x3C);
    bytes[65536..66048].fill(0x7E);
    std::fs::write(&raw, &bytes).unwrap();

    // GNOME Boxes stores QCOW2 disks without a .qcow2 extension, relying on <driver type='qcow2'/>.
    let disk_path = dir.path().join("boxes-fedora");
    assert!(
        Command::new("qemu-img")
            .args(["convert", "-f", "raw", "-O", "qcow2"])
            .arg(&raw)
            .arg(&disk_path)
            .status()
            .unwrap()
            .success()
    );
    let before = std::fs::read(&disk_path).unwrap();

    let xml_path = dir.path().join("fedora.xml");
    let xml = format!(
        "<domain type='kvm'>\
         <name>boxes-fedora</name>\
         <title>GNOME Boxes Fedora</title>\
         <memory unit='MiB'>1024</memory>\
         <vcpu>2</vcpu>\
         <os><type arch='x86_64'>hvm</type></os>\
         <devices>\
           <disk type='file' device='disk'>\
             <driver name='qemu' type='qcow2'/>\
             <source file='{}'/>\
             <target dev='vda' bus='virtio'/>\
           </disk>\
           <disk type='file' device='cdrom'>\
             <driver name='qemu' type='raw'/>\
             <source file='/nonexistent/installer.iso'/>\
             <readonly/>\
           </disk>\
         </devices>\
         </domain>",
        disk_path.display()
    );
    std::fs::write(&xml_path, &xml).unwrap();

    // Read-only inspect reports domain settings and virtual disk size.
    let inspected = boxcraft().args(["inspect", xml_path.to_str().unwrap()]).output().unwrap();
    assert!(inspected.status.success(), "{}", String::from_utf8_lossy(&inspected.stderr));
    let info: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(info["kind"], "libvirt");
    assert_eq!(info["name"], "GNOME Boxes Fedora");
    assert_eq!(info["cpus"], 2);
    assert_eq!(info["memory_mib"], 1024);
    assert_eq!(info["firmware"], "bios");
    assert_eq!(info["architecture"], "x86_64");
    assert_eq!(info["disk_bytes"], 128 * 1024);

    // Import copies sectors into a standalone powered-off disconnected machine and leaves source untouched.
    let library = dir.path().join("lab.json");
    let imported = boxcraft()
        .args(["--library", library.to_str().unwrap(), "import-libvirt", xml_path.to_str().unwrap(), "--trust-source"])
        .output()
        .unwrap();
    assert!(imported.status.success(), "{}", String::from_utf8_lossy(&imported.stderr));
    let created: Value = serde_json::from_slice(&imported.stdout).unwrap();
    assert_eq!(created["machine"]["config"]["name"], "GNOME Boxes Fedora");
    assert_eq!(created["machine"]["config"]["cpus"], 2);
    assert_eq!(created["machine"]["config"]["memory_mib"], 1024);
    assert_eq!(created["machine"]["config"]["network"], "disconnected");
    assert_eq!(std::fs::read(&disk_path).unwrap(), before, "source disk must stay unchanged");
}

#[test]
fn microphone_opt_in_requires_sound_shows_in_explain_and_qemu_preview_and_revokes() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let run = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    // Turning on microphone without sound is refused explicitly.
    let refused = run(&["create", "NoSoundMic", "--microphone", "true"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("Sound"));

    // Untouched default omits microphone.
    let plain_out = run(&["create", "PlainAudio", "--sound", "true"]);
    assert!(plain_out.status.success(), "{}", String::from_utf8_lossy(&plain_out.stderr));
    let plain: Value = serde_json::from_slice(&plain_out.stdout).unwrap();
    let id = plain["id"].as_str().unwrap();
    assert_eq!(plain["config"]["sound"], true);
    assert!(plain["config"].get("microphone").is_none());

    // Opting into microphone requires sound and surfaces in config --explain.
    let enabled_out = run(&["edit", id, "--microphone", "true"]);
    assert!(enabled_out.status.success(), "{}", String::from_utf8_lossy(&enabled_out.stderr));
    let enabled: Value = serde_json::from_slice(&enabled_out.stdout).unwrap();
    assert_eq!(enabled["config"]["microphone"], true);

    let explained_out = run(&["config", id, "--explain"]);
    assert!(explained_out.status.success(), "{}", String::from_utf8_lossy(&explained_out.stderr));
    let explained: Value = serde_json::from_slice(&explained_out.stdout).unwrap();
    let row = explained["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["setting"] == "config.microphone")
        .expect("config.microphone row in explain");
    assert_eq!(row["value"], "Shared with guest");

    // Revoking microphone explicitly keeps sound playback on.
    let revoked_out = run(&["edit", id, "--microphone", "false"]);
    assert!(revoked_out.status.success(), "{}", String::from_utf8_lossy(&revoked_out.stderr));
    let revoked: Value = serde_json::from_slice(&revoked_out.stdout).unwrap();
    assert_eq!(revoked["config"]["sound"], true);
    assert!(revoked["config"].get("microphone").is_none());

    // Re-enable microphone, then turning off sound cleanly clears microphone too.
    assert!(run(&["edit", id, "--microphone", "true"]).status.success());
    let sound_off_out = run(&["edit", id, "--sound", "false"]);
    assert!(sound_off_out.status.success(), "{}", String::from_utf8_lossy(&sound_off_out.stderr));
    let sound_off: Value = serde_json::from_slice(&sound_off_out.stdout).unwrap();
    assert!(sound_off["config"].get("sound").is_none());
    assert!(sound_off["config"].get("microphone").is_none());
}

#[test]
fn host_sleep_policy_cli_round_trips_and_handles_stopped_machines() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let run = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    let created_out = run(&["create", "SleepVM", "--on-host-sleep", "pause"]);
    assert!(created_out.status.success(), "{}", String::from_utf8_lossy(&created_out.stderr));
    let created: Value = serde_json::from_slice(&created_out.stdout).unwrap();
    let id = created["id"].as_str().unwrap();
    assert_eq!(created["config"]["host_sleep"], "pause");

    let rejected = run(&["create", "BadSleep", "--on-host-sleep", "power-off"]);
    assert!(!rejected.status.success());

    let explained_out = run(&["config", id, "--explain"]);
    assert!(explained_out.status.success(), "{}", String::from_utf8_lossy(&explained_out.stderr));
    let explained: Value = serde_json::from_slice(&explained_out.stdout).unwrap();
    let row = explained["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["setting"] == "config.host_sleep")
        .expect("config.host_sleep row in explain");
    assert_eq!(row["value"], "Pause");

    let prep_out = run(&["host-sleep", "prepare"]);
    assert!(prep_out.status.success(), "{}", String::from_utf8_lossy(&prep_out.stderr));
    let prep: Value = serde_json::from_slice(&prep_out.stdout).unwrap();
    assert_eq!(prep["action"], "prepare");
    assert_eq!(prep["machines"], serde_json::json!([]));

    let resume_out = run(&["host-sleep", "resume"]);
    assert!(resume_out.status.success(), "{}", String::from_utf8_lossy(&resume_out.stderr));
    let resumed: Value = serde_json::from_slice(&resume_out.stdout).unwrap();
    assert_eq!(resumed["action"], "resume");
    assert_eq!(resumed["machines"], serde_json::json!([]));

    let edited_out = run(&["edit", id, "--on-host-sleep", "keep-running"]);
    assert!(edited_out.status.success(), "{}", String::from_utf8_lossy(&edited_out.stderr));
    let edited: Value = serde_json::from_slice(&edited_out.stdout).unwrap();
    assert!(edited["config"].get("host_sleep").is_none());
}

#[test]
fn idle_pause_policy_round_trips_validates_and_clears_to_default() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let run = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    let created_out = run(&["create", "IdleVM", "--idle-pause-minutes", "15"]);
    assert!(created_out.status.success(), "{}", String::from_utf8_lossy(&created_out.stderr));
    let created: Value = serde_json::from_slice(&created_out.stdout).unwrap();
    let id = created["id"].as_str().unwrap();
    assert_eq!(created["config"]["idle_pause_minutes"], 15);

    let rejected = run(&["create", "BadIdle", "--idle-pause-minutes", "1441"]);
    assert!(!rejected.status.success());

    let explained_out = run(&["config", id, "--explain"]);
    assert!(explained_out.status.success(), "{}", String::from_utf8_lossy(&explained_out.stderr));
    let explained: Value = serde_json::from_slice(&explained_out.stdout).unwrap();
    let row = explained["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["setting"] == "config.idle_pause_minutes")
        .expect("config.idle_pause_minutes row in explain");
    assert_eq!(row["value"], "15 minutes");

    let cleared_out = run(&["edit", id, "--idle-pause-minutes", "0"]);
    assert!(cleared_out.status.success(), "{}", String::from_utf8_lossy(&cleared_out.stderr));
    let cleared: Value = serde_json::from_slice(&cleared_out.stdout).unwrap();
    assert!(cleared["config"].get("idle_pause_minutes").is_none());
}

#[test]
fn named_virtual_networks_cli_lifecycle_and_qemu_preview() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let run = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    // Create two non-overlapping named networks and reject an overlapping third.
    let created = run(&[
        "network",
        "create",
        "lab-a",
        "--mode",
        "nat",
        "--ipv4",
        "192.168.100.0/24",
        "--dhcp-start",
        "192.168.100.20",
        "--ipv6",
        "fd00:100::/64",
        "--dns-domain",
        "lab.internal",
    ]);
    assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    let net: Value = serde_json::from_slice(&created.stdout).unwrap();
    assert_eq!(net["name"], "lab-a");
    assert_eq!(net["active"], true);

    let overlap = run(&["network", "create", "overlap", "--mode", "isolated", "--ipv4", "192.168.100.128/25"]);
    assert!(!overlap.status.success());

    // Attach a machine and inspect config --explain and --qemu.
    let vm_out = run(&["create", "Web", "--disk-gib", "1", "--network", "named", "--virtual-network", "lab-a"]);
    assert!(vm_out.status.success(), "{}", String::from_utf8_lossy(&vm_out.stderr));
    let vm: Value = serde_json::from_slice(&vm_out.stdout).unwrap();
    let id = vm["id"].as_str().unwrap();
    assert_eq!(vm["config"]["network"], "named");
    assert_eq!(vm["config"]["virtual_network"], "lab-a");

    let explained: Value = serde_json::from_slice(&run(&["config", id, "--explain"]).stdout).unwrap();
    assert!(
        explained["settings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["setting"] == "config.virtual_network" && row["value"] == "lab-a"),
        "{explained}"
    );
    let has_qemu_img =
        std::process::Command::new("qemu-img").arg("--version").output().is_ok_and(|o| o.status.success());
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) && has_qemu_img {
        let allocated = run(&["disk", id, "--engine", "qemu"]);
        assert!(allocated.status.success(), "{}", String::from_utf8_lossy(&allocated.stderr));
        let preview = run(&["config", id, "--qemu"]);
        assert!(preview.status.success(), "{}", String::from_utf8_lossy(&preview.stderr));
        let cmd = String::from_utf8_lossy(&preview.stdout);
        assert!(cmd.contains("net=192.168.100.0/24"), "{cmd}");
        assert!(cmd.contains("dhcpstart=192.168.100.20"), "{cmd}");
        assert!(cmd.contains("ipv6=on,ipv6-net=fd00:100::/64"), "{cmd}");
        assert!(cmd.contains("dnssearch=lab.internal,domainname=lab.internal"), "{cmd}");
    }

    // Rename propagates to attached machine; stop and start toggle active; delete requires detach + --confirm.
    let renamed = run(&[
        "network",
        "edit",
        "lab-a",
        "--rename",
        "subnet-a",
        "--mode",
        "isolated",
        "--clear-ipv6",
        "--clear-dns-domain",
    ]);
    assert!(renamed.status.success(), "{}", String::from_utf8_lossy(&renamed.stderr));
    let stopped = run(&["network", "stop", "subnet-a"]);
    assert!(stopped.status.success(), "{}", String::from_utf8_lossy(&stopped.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&stopped.stdout).unwrap()["active"], false);
    assert!(run(&["network", "start", "subnet-a"]).status.success());

    let listed: Value = serde_json::from_slice(&run(&["network", "list"]).stdout).unwrap();
    assert_eq!(listed["networks"][0]["network"]["name"], "subnet-a");
    assert_eq!(listed["networks"][0]["machines"][0]["id"], id);

    // Delete refused without --confirm or while attached.
    assert!(!run(&["network", "delete", "subnet-a"]).status.success());
    assert!(!run(&["network", "delete", "subnet-a", "--confirm"]).status.success());

    assert!(run(&["edit", id, "--network", "disconnected", "--virtual-network", ""]).status.success());
    let deleted = run(&["network", "delete", "subnet-a", "--confirm"]);
    assert!(deleted.status.success(), "{}", String::from_utf8_lossy(&deleted.stderr));
    assert_eq!(
        serde_json::from_slice::<Value>(&run(&["network", "list"]).stdout).unwrap()["networks"],
        serde_json::json!([])
    );
}

#[test]
fn cpu_models_mitigations_and_machine_type_round_trip_and_explain() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let run = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    let probe_out = run(&["cpu-models"]);
    assert!(probe_out.status.success(), "{}", String::from_utf8_lossy(&probe_out.stderr));
    let probe: Value = serde_json::from_slice(&probe_out.stdout).unwrap();
    assert!(probe.get("supported").is_some());

    let created_out = run(&[
        "create",
        "CpuLab",
        "--architecture",
        "x86_64",
        "--cpu-model",
        "baseline",
        "--cpu-mitigations",
        "true",
        "--machine-type",
        "q35",
    ]);
    assert!(created_out.status.success(), "{}", String::from_utf8_lossy(&created_out.stderr));
    let created: Value = serde_json::from_slice(&created_out.stdout).unwrap();
    let id = created["id"].as_str().unwrap();
    assert_eq!(created["config"]["processor"]["model"], "baseline");
    assert_eq!(created["config"]["processor"]["mitigations"], true);
    assert_eq!(created["config"]["machine_type"], "q35");

    // Incompatible chipset + disk controller combinations are refused.
    assert!(!run(&["edit", id, "--machine-type", "pc"]).status.success());
    let pc_ide = run(&["edit", id, "--machine-type", "pc", "--disk-controller", "ide"]);
    assert!(pc_ide.status.success(), "{}", String::from_utf8_lossy(&pc_ide.stderr));
    assert!(!run(&["edit", id, "--machine-type", "q35"]).status.success());

    let explained: Value = serde_json::from_slice(&run(&["config", id, "--explain"]).stdout).unwrap();
    let settings = explained["settings"].as_array().unwrap();
    assert!(settings.iter().any(|r| r["setting"] == "config.machine_type" && r["value"] == "i440FX"));
    assert!(settings.iter().any(|r| r["setting"] == "config.processor.mitigations" && r["value"] == "On"));

    // On a Linux QEMU host, requesting an unrunnable model reported by QEMU is refused with QEMU's reason.
    if cfg!(target_os = "linux")
        && probe["supported"] == true
        && let Some(bad) = probe["models"]
            .as_array()
            .and_then(|arr| arr.iter().find(|m| m["runnable"] == false))
            .and_then(|m| m["name"].as_str())
    {
        let refused = run(&["edit", id, "--cpu-model", bad]);
        assert!(!refused.status.success());
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(stderr.contains(bad) && stderr.contains("missing host features"), "{stderr}");
    }
}

#[test]
fn device_usb_rules_save_explain_and_refuse_invalid_or_stopped_hotplug() {
    let dir = tempfile::tempdir().unwrap();
    let library = dir.path().join("lab.json");
    let run = |args: &[&str]| boxcraft().arg("--library").arg(&library).args(args).output().unwrap();

    let created: Value = serde_json::from_slice(&run(&["create", "UsbLab"]).stdout).unwrap();
    let id = created["id"].as_str().unwrap();

    // Save USB rules by vendor:product and by bus/port.
    let added = run(&["device", id, "usb-add", "1050:0407", "--label", "Security Key"]);
    assert!(added.status.success(), "{}", String::from_utf8_lossy(&added.stderr));
    let pinned = run(&["device", id, "usb-add", "1234:5678@1-2.1", "--label", "Serial Adapter"]);
    assert!(pinned.status.success(), "{}", String::from_utf8_lossy(&pinned.stderr));

    // Duplicate and malformed specs are refused.
    assert!(!run(&["device", id, "usb-add", "1050:0407"]).status.success());
    assert!(!run(&["device", id, "usb-add", "not-usb"]).status.success());

    // `device usb-list` and `config --explain` both reflect the saved rules.
    let listed: Value = serde_json::from_slice(&run(&["device", id, "usb-list"]).stdout).unwrap();
    assert_eq!(listed["saved"].as_array().unwrap().len(), 2);
    assert_eq!(listed["attached"], serde_json::json!([]));

    let explained: Value = serde_json::from_slice(&run(&["config", id, "--explain"]).stdout).unwrap();
    assert!(
        explained["settings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["setting"] == "config.usb_devices" && row["value"].as_str().unwrap().contains("1050:0407")),
        "{explained}"
    );

    // Hot-plug attach/detach on a stopped guest is refused cleanly.
    assert!(!run(&["device", id, "usb-attach", "1050:0407"]).status.success());
    assert!(!run(&["device", id, "usb-detach", "1050:0407"]).status.success());

    // Remove one rule, then clear the rest.
    let removed = run(&["device", id, "usb-remove", "1050:0407"]);
    assert!(removed.status.success(), "{}", String::from_utf8_lossy(&removed.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&removed.stdout).unwrap()["saved"].as_array().unwrap().len(), 1);
    let cleared = run(&["device", id, "usb-clear"]);
    assert!(cleared.status.success(), "{}", String::from_utf8_lossy(&cleared.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&cleared.stdout).unwrap()["saved"], serde_json::json!([]));
}
