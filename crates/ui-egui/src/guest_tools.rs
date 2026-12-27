//! Install hints, and what a running guest's agent answered. The text comes from the engine so the CLI says the same thing.
use super::*;
use boxcraft_engine::{GUEST_PACKAGES, GUEST_TOOLS_SCOPE, NO_GUEST_AGENT, guest_tools};

fn format_agent_status(info: &boxcraft_engine::GuestInfo) -> String {
    match info.agent_version.as_deref() {
        Some(version) => format!("Detected (v{version})"),
        None => "Detected".to_owned(),
    }
}

fn format_agent_capabilities(caps: boxcraft_engine::GuestAgentCapabilities) -> String {
    let entries = [
        (caps.file_transfer, "Files"),
        (caps.exec, "Commands"),
        (caps.time_sync, "Time sync"),
        (caps.shutdown, "Shutdown"),
    ];
    let enabled: Vec<_> = entries.iter().filter(|(on, _)| *on).map(|(_, label)| *label).collect();
    let disabled: Vec<_> = entries.iter().filter(|(on, _)| !*on).map(|(_, label)| *label).collect();
    match (enabled.is_empty(), disabled.is_empty()) {
        (false, true) => enabled.join(", "),
        (false, false) => format!("{} — disabled in guest: {}", enabled.join(", "), disabled.join(", ")),
        (true, false) => format!("None enabled — disabled in guest: {}", disabled.join(", ")),
        (true, true) => String::new(),
    }
}

/// The rows for a running guest. A session without an agent channel, or a busy channel, shows none.
fn agent_rows(agent: Option<&activity::Guest>) -> Vec<(&'static str, String)> {
    match agent {
        Some(Ok(info)) => [
            ("Guest agent", format_agent_status(info)),
            ("Agent capabilities", info.agent_capabilities.map(format_agent_capabilities).unwrap_or_default()),
            ("Reported OS", info.os.clone()),
            ("Hostname", info.hostname.clone()),
            ("IP addresses", info.addresses.join(", ")),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .collect(),
        Some(Err(error)) if error == NO_GUEST_AGENT => vec![("Guest agent", "Not answering".to_owned())],
        _ => Vec::new(),
    }
}

pub(super) fn show(
    ui: &mut Ui,
    guest: &str,
    agent: Option<&activity::Guest>,
    rollback: Option<&boxcraft_engine::DriverRollbackGuidance>,
    idle: bool,
) -> bool {
    Divider::horizontal().show(ui);
    ui.horizontal(|ui| {
        Icon::new(IconId::new("cube").into()).show(ui);
        Text::new("Guest tools").role(TypeRole::Title).show(ui);
    });
    for (key, value) in agent_rows(agent) {
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                ui.set_width(118.);
                caption(ui, key);
            });
            Text::new(value).show(ui);
        });
    }
    for (name, purpose) in GUEST_PACKAGES {
        caption(ui, &format!("{name} {purpose}."));
    }
    match guest_tools(guest) {
        Some(tools) => {
            Text::new(format!("Install inside the {} guest:", tools.family)).show(ui);
            SelectableText::new("Guest tools commands", tools.commands).mono().multiline().show(ui);
            if !tools.note.is_empty() {
                caption(ui, tools.note);
            }
            if action(ui, "Copy commands", "copy", Variant::SECONDARY) {
                ui.ctx().copy_text(tools.commands.to_owned());
            }
        }
        None => caption(
            ui,
            &format!(
                "No install commands for the guest OS \"{guest}\". Look for the packages above in the guest's package manager."
            ),
        ),
    }
    caption(ui, GUEST_TOOLS_SCOPE);
    let Some(rollback) = rollback else {
        return false;
    };
    ui.add_space(crate::gaps(ui).inline);
    Text::new("Driver and guest-tools rollback").role(TypeRole::BodyStrong).show(ui);
    let mut create_checkpoint = false;
    if rollback.checkpoint_supported {
        if let Some(scope) = rollback.checkpoint_scope {
            caption(ui, &format!("Pre-change checkpoint ({scope})."));
        }
        let mut button = Button::new("Create pre-change checkpoint")
            .icon(IconId::new("save"))
            .variant(Variant::SECONDARY)
            .enabled(idle);
        if !idle {
            button = button.tooltip(
                craft_ui::contract::TooltipSpec::new("Create pre-change checkpoint")
                    .disabled_text("Wait for the current task to finish first."),
            );
        }
        if button.show(ui).clicked() {
            create_checkpoint = true;
        }
    } else if let Some(reason) = rollback.checkpoint_unavailable_reason.as_deref() {
        caption(ui, reason);
    }
    caption(ui, rollback.policy_note);
    for step in &rollback.recovery_steps {
        caption(ui, &format!("• {step}"));
    }
    create_checkpoint
}

#[test]
fn rollback_guidance_offers_checkpoint_action_when_supported_and_explains_when_not() {
    use std::cell::Cell;
    use std::rc::Rc;

    let supported = boxcraft_engine::DriverRollbackGuidance {
        checkpoint_supported: true,
        checkpoint_scope: Some(
            "offline: system disk, attached data disks, UEFI variables, and portable hardware settings",
        ),
        checkpoint_unavailable_reason: None,
        suggested_checkpoint_name: "Before guest tools 2026-12-25 00.00.00".into(),
        pre_change_command: Some("boxcraft-cli guest-tools 00000000-0000-0000-0000-000000000000 --checkpoint".into()),
        restore_command: Some(
            "boxcraft-cli snapshot 00000000-0000-0000-0000-000000000000 restore \"Before guest tools\" --confirm"
                .into(),
        ),
        recovery_steps: vec![
            "Restore your pre-change checkpoint if an update breaks boot.".into(),
            "Switch temporarily to the basic display adapter if graphics break.".into(),
        ],
        policy_note: boxcraft_engine::DRIVER_CHECKPOINT_POLICY,
    };

    let clicked = Rc::new(Cell::new(false));
    let clicked_ref = Rc::clone(&clicked);
    let supported_ui = supported.clone();
    let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
        if show(ui, "Debian 13", None, Some(&supported_ui), true) {
            clicked_ref.set(true);
        }
    });
    fixture.window(egui::vec2(720., 760.));
    fixture.settle();
    let button = fixture.by_label("Create pre-change checkpoint").expect("checkpoint button");
    assert!(
        !fixture.tree().is_disabled_key(
            fixture
                .tree()
                .keys()
                .into_iter()
                .find(|k| fixture.tree().name_of(*k) == Some("Create pre-change checkpoint"))
                .unwrap()
        )
    );
    fixture.click(&button);
    fixture.settle();
    assert!(clicked.get(), "clicking Create pre-change checkpoint should request a checkpoint");

    // When busy (`idle = false`), the button stays visible but disabled and does not trigger.
    let busy_clicked = Rc::new(Cell::new(false));
    let busy_clicked_ref = Rc::clone(&busy_clicked);
    let mut busy_fixture = craft_ui::testing::Fixture::new(move |ui| {
        if show(ui, "Debian 13", None, Some(&supported), false) {
            busy_clicked_ref.set(true);
        }
    });
    busy_fixture.window(egui::vec2(720., 760.));
    busy_fixture.settle();
    let busy_key = busy_fixture
        .tree()
        .keys()
        .into_iter()
        .find(|k| busy_fixture.tree().name_of(*k) == Some("Create pre-change checkpoint"))
        .expect("disabled checkpoint button");
    assert!(busy_fixture.tree().is_disabled_key(busy_key));
    if let Some(target) = busy_fixture.target(busy_key) {
        busy_fixture.click(&target);
        busy_fixture.settle();
    }
    assert!(!busy_clicked.get(), "disabled checkpoint button must not fire");

    // When checkpoints are unavailable, omit the button and surface the honest reason and recovery steps.
    let unsupported = boxcraft_engine::DriverRollbackGuidance {
        checkpoint_supported: false,
        checkpoint_scope: None,
        checkpoint_unavailable_reason: Some("Attach a disk before taking a pre-change checkpoint.".into()),
        suggested_checkpoint_name: "Before guest tools 2026-12-25 00.00.00".into(),
        pre_change_command: None,
        restore_command: None,
        recovery_steps: vec!["Back up the guest disk before changing drivers.".into()],
        policy_note: boxcraft_engine::DRIVER_CHECKPOINT_POLICY,
    };
    let mut unsupported_fixture = craft_ui::testing::Fixture::new(move |ui| {
        assert!(!show(ui, "Debian 13", None, Some(&unsupported), true));
    });
    unsupported_fixture.window(egui::vec2(720., 760.));
    unsupported_fixture.settle();
    assert!(unsupported_fixture.by_label("Create pre-change checkpoint").is_none());
    let labels: Vec<String> = unsupported_fixture
        .tree()
        .keys()
        .into_iter()
        .filter_map(|k| unsupported_fixture.tree().name_of(k).map(str::to_owned))
        .collect();
    assert!(labels.iter().any(|l| l.contains("Attach a disk before taking a pre-change checkpoint.")), "{labels:?}");
    assert!(labels.iter().any(|l| l.contains("Back up the guest disk before changing drivers.")), "{labels:?}");
}

#[test]
fn desktop_details_caches_rollback_guidance_and_creates_driver_checkpoint() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let tmp = tempfile::tempdir().unwrap();
    let library = tmp.path().join("lab.json");
    let mut manager = Manager::open(Some(library.clone())).unwrap();
    let no_disk = manager
        .create(boxcraft_engine::Definition {
            name: "No Disk".into(),
            guest: "Debian 13".into(),
            disk_gib: 8,
            ..Default::default()
        })
        .unwrap();

    // First verify Desktop renders and caches rollback guidance for a machine without a disk.
    let app = Rc::new(RefCell::new(crate::shots::Late(None, library.clone(), None)));
    let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
    fixture.window(egui::vec2(1000., 1200.));
    fixture.settle();
    if PERSISTENT_HOST || HYPERV_MANAGED_HOST {
        let app_ref = app.borrow();
        let desktop = app_ref.0.as_ref().expect("desktop initialized");
        let cached = desktop.rollback.as_ref().expect("rollback guidance cached");
        assert_eq!(cached.key.id, no_disk);
        assert!(!cached.guidance.checkpoint_supported);
    }

    // On Linux x86-64 (where qemu-img is always available), test clicking the real desktop button
    // end-to-end through Request::DriverCheckpoint -> poll_storage -> saved QCOW2 snapshot.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let disk_id = manager
            .create(boxcraft_engine::Definition {
                name: "Linux Rollback".into(),
                guest: "Debian 13".into(),
                disk_gib: 8,
                firmware: boxcraft_engine::Firmware::Bios,
                ..Default::default()
            })
            .unwrap();
        manager.allocate_disk_on(disk_id, boxcraft_engine::EngineChoice::Qemu).unwrap();

        let app2 = Rc::new(RefCell::new(crate::shots::Late(None, library.clone(), None)));
        let mut fixture2 = craft_ui::shell::app::fixture(Rc::clone(&app2));
        fixture2.window(egui::vec2(1000., 1400.));
        fixture2.settle();
        app2.borrow_mut().0.as_mut().expect("desktop").select(Some(disk_id));
        fixture2.settle();
        {
            let app_ref = app2.borrow();
            let desktop = app_ref.0.as_ref().expect("desktop");
            let cached = desktop.rollback.as_ref().expect("rollback guidance cached for disk machine");
            assert_eq!(cached.key.id, disk_id);
            assert!(cached.guidance.checkpoint_supported);
        }
        let button = fixture2.by_label("Create pre-change checkpoint").expect("Create pre-change checkpoint button");
        fixture2.click(&button);
        // Poll frames until the background checkpoint job completes (typically < 100ms).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            fixture2.frame(vec![]);
            if app2.borrow().0.as_ref().is_some_and(|d| d.job.is_none()) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "driver checkpoint job timed out");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let msg = app2.borrow().0.as_ref().expect("desktop").message.clone();
        assert!(msg.starts_with("Saved pre-change rollback checkpoint \"Before guest tools "), "{msg}");
        manager.reload().unwrap();
        let snaps = manager.snapshots(disk_id).unwrap();
        assert!(snaps.iter().any(|name| name.starts_with("Before guest tools ")), "{snaps:?}");
    }
}

#[test]
fn only_a_silent_agent_is_called_not_answering() {
    let info = boxcraft_engine::GuestInfo {
        os: "Test 1".into(),
        hostname: String::new(),
        addresses: vec!["10.0.2.15".into()],
        ..Default::default()
    };
    assert_eq!(
        agent_rows(Some(&Ok(info))),
        [
            ("Guest agent", "Detected".to_owned()),
            ("Reported OS", "Test 1".into()),
            ("IP addresses", "10.0.2.15".into())
        ]
    );
    let versioned = boxcraft_engine::GuestInfo {
        os: "Rocky Linux 10".into(),
        hostname: "lab".into(),
        addresses: vec!["10.0.2.15".into()],
        agent_version: Some("9.1.0".into()),
        agent_capabilities: Some(boxcraft_engine::GuestAgentCapabilities {
            file_transfer: false,
            exec: false,
            time_sync: true,
            shutdown: true,
        }),
    };
    assert_eq!(
        agent_rows(Some(&Ok(versioned))),
        [
            ("Guest agent", "Detected (v9.1.0)".to_owned()),
            ("Agent capabilities", "Time sync, Shutdown — disabled in guest: Files, Commands".to_owned()),
            ("Reported OS", "Rocky Linux 10".into()),
            ("Hostname", "lab".into()),
            ("IP addresses", "10.0.2.15".into()),
        ]
    );
    assert_eq!(
        format_agent_capabilities(boxcraft_engine::GuestAgentCapabilities {
            file_transfer: true,
            exec: true,
            time_sync: true,
            shutdown: true,
        }),
        "Files, Commands, Time sync, Shutdown"
    );
    assert_eq!(
        format_agent_capabilities(boxcraft_engine::GuestAgentCapabilities::default()),
        "None enabled — disabled in guest: Files, Commands, Time sync, Shutdown"
    );
    assert_eq!(agent_rows(Some(&Err(NO_GUEST_AGENT.into()))), [("Guest agent", "Not answering".to_owned())]);
    assert!(agent_rows(Some(&Err("This session has no guest agent channel.".into()))).is_empty());
    assert!(agent_rows(None).is_empty());
}
