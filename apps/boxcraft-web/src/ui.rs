//! `craft-ui` interface for the remote-server-only BoxCraft browser client.
use crate::state::{AppState, ConnectedHost, Outgoing, describe_backend};
use boxcraft_model::MachineId;
use craft_behavior::IconId;
use craft_theme::variant::Tone;
use craft_theme::{TypeRole, Variant};
use craft_ui::buttons::Button;
use craft_ui::contract::{Bind, Props as _, Show as _, Sizing};
use craft_ui::display::{Badge, Divider, Icon, Text};
use craft_ui::notices::Notice;
use craft_ui::text::{SelectableText, TextField};
use egui::{ScrollArea, Ui};
use std::time::Duration;

pub fn show(ui: &mut Ui, state: &mut AppState, now_secs: f64) -> Option<Outgoing> {
    let mut outgoing = None;
    ScrollArea::vertical().show(ui, |ui| {
        egui::Frame::NONE.inner_margin(20).show(ui, |ui| {
            ui.set_max_width(ui.available_width().min(820.0));
            header(ui, state, &mut outgoing);
            ui.add_space(10.0);
            Divider::horizontal().show(ui);
            ui.add_space(12.0);
            if let Some(error) = &state.error {
                Notice::new(Tone::Bad, error.clone()).show(ui);
                ui.add_space(10.0);
            }
            if let Some(notice) = &state.notice {
                Notice::new(Tone::Info, notice.clone()).show(ui);
                ui.add_space(10.0);
            }
            if state.connected.is_some() {
                connected_view(ui, state, now_secs, &mut outgoing);
            } else {
                connect_view(ui, state, &mut outgoing);
            }
        });
    });
    outgoing
}

fn header(ui: &mut Ui, state: &mut AppState, outgoing: &mut Option<Outgoing>) {
    ui.horizontal_wrapped(|ui| {
        Text::new("BoxCraft Web").role(TypeRole::Display).show(ui);
        Badge::new("Remote only").show(ui);
        if state.busy {
            Badge::new("Working…").show(ui);
        }
        if let Some(host) = &state.connected {
            let server_label = host.server.base_url();
            Text::new(server_label).role(TypeRole::Caption).show(ui);
            if Button::new("Refresh").variant(Variant::GHOST).enabled(!state.busy).show(ui).clicked() {
                *outgoing = state.request_connect();
            }
            if Button::new("Disconnect").variant(Variant::GHOST).show(ui).clicked() {
                state.disconnect();
            }
        } else if state.busy && Button::new("Cancel").variant(Variant::GHOST).show(ui).clicked() {
            state.cancel_connect();
        }
    });
}

fn connect_view(ui: &mut Ui, state: &mut AppState, outgoing: &mut Option<Outgoing>) {
    Text::new("Connect to a remote BoxCraft server").role(TypeRole::Title).show(ui);
    ui.add_space(4.0);
    Text::new(
        "Web browsers cannot run local hypervisors. BoxCraft Web connects to a remote `boxcraft-server web` instance over authenticated HTTP(S) to inspect and control its virtual machines.",
    )
    .role(TypeRole::Caption)
    .show(ui);
    ui.add_space(14.0);

    let busy = state.busy;
    let url_submit = ui
        .allocate_ui(egui::vec2(ui.available_width(), 30.0), |ui| {
            TextField::new("Server URL", Bind::bound(&mut state.server_input))
                .id_salt("server_url")
                .placeholder("http://127.0.0.1:8698 or https://vm-host.example.com")
                .sizing(Sizing::Fill)
                .enabled(!busy)
                .submits()
                .show(ui)
                .submitted
        })
        .inner;
    ui.add_space(8.0);
    let token_submit = ui
        .allocate_ui(egui::vec2(ui.available_width(), 30.0), |ui| {
            TextField::new("Bearer token", Bind::bound(&mut *state.token_input))
                .id_salt("bearer_token")
                .placeholder("Paste the token from --token-file (kept in memory only)")
                .masked()
                .sizing(Sizing::Fill)
                .enabled(!busy)
                .submits()
                .show(ui)
                .submitted
        })
        .inner;
    ui.add_space(12.0);
    let clicked = Button::new("Connect").variant(Variant::PRIMARY).enabled(!busy).show(ui).clicked();
    if clicked || url_submit || token_submit {
        *outgoing = state.request_connect();
    }

    ui.add_space(18.0);
    Divider::horizontal().show(ui);
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        Icon::new(IconId::new("terminal").into()).show(ui);
        Text::new("Start a server on your virtualization host").role(TypeRole::Title).show(ui);
    });
    ui.add_space(4.0);
    Text::new(
        "Serve both the RPC API and this browser app on the same origin (no CORS needed), or pass --allow-origin for a separately hosted page:",
    )
    .role(TypeRole::Caption)
    .show(ui);
    ui.add_space(6.0);
    SelectableText::new(
        "Server command",
        "boxcraft-server web --token-file ~/.config/boxcraft-web.token --static-dir ./boxcraft-web --allow-power",
    )
    .mono()
    .show(ui);
}

fn connected_view(ui: &mut Ui, state: &mut AppState, now_secs: f64, outgoing: &mut Option<Outgoing>) {
    let busy = state.busy;
    let Some(host) = state.connected.as_mut() else {
        return;
    };
    host_summary(ui, host);
    ui.add_space(14.0);
    Divider::horizontal().show(ui);
    ui.add_space(12.0);

    Text::new(format!("Remote machines ({})", host.machines.len())).role(TypeRole::Title).show(ui);
    ui.add_space(6.0);
    if host.machines.is_empty() {
        Text::new("This server's library currently has no virtual machines.").role(TypeRole::Caption).show(ui);
        return;
    }

    let mut check_id: Option<MachineId> = None;
    let mut control_req: Option<(MachineId, boxcraft_remote::RemoteControl)> = None;
    let mut preview_req: Option<MachineId> = None;

    for machine in &host.machines {
        let id = machine.id;
        let is_selected = host.selected == Some(id);
        ui.push_id(id, |ui| {
            egui::Frame::NONE.inner_margin(8).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    Text::new(machine.config.name.clone()).role(TypeRole::Title).show(ui);
                    if !machine.config.guest.is_empty() {
                        Badge::new(machine.config.guest.clone()).show(ui);
                    }
                    if machine.disk.is_some() {
                        Badge::new("Disk attached").show(ui);
                    }
                });
                Text::new(format!(
                    "{} vCPU · {} MiB RAM · {}",
                    machine.config.cpus, machine.config.memory_mib, machine.id
                ))
                .role(TypeRole::Caption)
                .show(ui);

                if let Some(remaining) = host.fresh_remaining_secs(id, now_secs)
                    && let Some(status) = host.fresh_status(id, now_secs)
                {
                    ui.ctx().request_repaint_after(Duration::from_secs_f64(remaining.max(0.05)));
                    let state_label = status.state.as_deref().unwrap_or("unknown");
                    Text::new(format!("Reported state: {state_label}")).show(ui);
                } else if is_selected && host.checked.as_ref().is_some_and(|c| c.status.id == id) {
                    Text::new("Status expired (older than 15 s). Check status again before sending controls.")
                        .role(TypeRole::Caption)
                        .show(ui);
                }

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if Button::new("Check status").variant(Variant::SECONDARY).enabled(!busy).show(ui).clicked() {
                        check_id = Some(id);
                    }
                    if host.report.operations.preview
                        && host
                            .fresh_status(id, now_secs)
                            .is_some_and(|status| matches!(status.state.as_deref(), Some("running" | "paused")))
                        && Button::new("Guest preview").variant(Variant::SECONDARY).enabled(!busy).show(ui).clicked()
                    {
                        preview_req = Some(id);
                    }
                    for &control in host.controls_for(id, now_secs) {
                        if Button::new(control.label()).variant(Variant::PRIMARY).enabled(!busy).show(ui).clicked() {
                            control_req = Some((id, control));
                        }
                    }
                });
                if let Some(frame) = state.preview.as_mut().filter(|frame| frame.id == id && is_selected) {
                    Text::new("Guest screen preview").role(TypeRole::Title).show(ui);
                    Text::new("Still image; read-only. Choose Guest preview to refresh.")
                        .role(TypeRole::Caption)
                        .show(ui);
                    let texture = frame.texture.get_or_insert_with(|| {
                        ui.ctx().load_texture(
                            "boxcraft-guest-preview",
                            egui::ColorImage::from_rgb([frame.width, frame.height], &frame.rgb),
                            egui::TextureOptions::LINEAR,
                        )
                    });
                    let width = (frame.width as f32).min(ui.available_width());
                    let height = width * frame.height as f32 / frame.width as f32;
                    ui.add(
                        egui::Image::new((texture.id(), egui::vec2(width, height))).alt_text("Guest screen preview"),
                    );
                }
            });
            Divider::horizontal().show(ui);
        });
    }

    if let Some(id) = check_id {
        if let Some(host) = state.connected.as_mut() {
            host.selected = Some(id);
        }
        *outgoing = state.request_status(id);
    } else if let Some((id, control)) = control_req {
        *outgoing = state.request_control(id, control, now_secs);
    } else if let Some(id) = preview_req {
        *outgoing = state.request_preview(id, now_secs);
    }
}

fn host_summary(ui: &mut Ui, host: &ConnectedHost) {
    let info = &host.report.host;
    let ops = &host.report.operations;
    Text::new("Remote host").role(TypeRole::Title).show(ui);
    ui.add_space(4.0);
    Text::new(format!("{} ({}) · Backend: {} · {}", info.os, info.arch, info.backend, describe_backend(&info.status)))
        .show(ui);
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        Badge::new(if ops.managed_state { "Managed state" } else { "Definitions only" }).show(ui);
        Badge::new(if ops.power { "Power enabled" } else { "Read-only" }).show(ui);
        Badge::new(if ops.preview { "Still preview enabled" } else { "Preview disabled" }).show(ui);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::CheckedStatus;
    use boxcraft_model::{Architecture, Definition, Disk, Firmware, Machine};
    use boxcraft_remote::{
        BackendStatus, Capabilities, HostReport, MachineStatus, RemoteControl, ServerHost, ServerUrl,
    };
    use std::cell::RefCell;
    use std::rc::Rc;
    use zeroize::Zeroizing;

    fn sample_machine(name: &str, guest: &str, with_disk: bool) -> Machine {
        Machine {
            id: MachineId::new_v4(),
            config: Definition { name: name.into(), guest: guest.into(), ..Default::default() },
            disk: with_disk.then(|| Disk {
                id: MachineId::new_v4(),
                gib: 20,
                architecture: Architecture::X86_64,
                firmware: Firmware::Bios,
            }),
            forwards: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            created: Some(0),
        }
    }

    fn sample_report(managed_state: bool, power: bool) -> HostReport {
        HostReport {
            host: ServerHost {
                os: "linux".into(),
                arch: "x86_64".into(),
                backend: "KVM".into(),
                status: BackendStatus::Available,
            },
            operations: Capabilities { managed_state, start_from_disk: power, power, preview: false },
        }
    }

    #[test]
    fn disconnected_view_shows_banners_and_emits_connect_on_click() {
        let state = Rc::new(RefCell::new(AppState::new("http://127.0.0.1:8698".into())));
        {
            let mut s = state.borrow_mut();
            s.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
            s.error = Some("Previous connection failed".into());
            s.notice = Some("Saved server URL".into());
        }
        let emitted: Rc<RefCell<Option<Outgoing>>> = Rc::new(RefCell::new(None));
        let state_ref = Rc::clone(&state);
        let emitted_ref = Rc::clone(&emitted);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            let mut s = state_ref.borrow_mut();
            if let Some(out) = show(ui, &mut s, 10.0) {
                *emitted_ref.borrow_mut() = Some(out);
            }
        });
        fixture.window(egui::vec2(960., 760.));
        fixture.settle();

        let connect = fixture.by_label("Connect").expect("Connect button");
        fixture.click(&connect);
        fixture.settle();

        assert!(matches!(*emitted.borrow(), Some(Outgoing::Connect { .. })));
        assert!(state.borrow().busy);

        // Render busy state and verify Cancel releases a stalled first connection.
        fixture.idle(1);
        let cancel = fixture.by_label("Cancel").expect("Cancel button");
        fixture.click(&cancel);
        fixture.settle();
        assert!(!state.borrow().busy);
    }

    #[test]
    fn guest_preview_button_requests_and_displays_read_only_image() {
        let machine = sample_machine("Preview VM", "Debian", true);
        let id = machine.id;
        let disk = machine.disk.clone();
        let state = Rc::new(RefCell::new(AppState::new("https://vm-host.example.com".into())));
        {
            let mut s = state.borrow_mut();
            let mut report = sample_report(true, false);
            report.operations.preview = true;
            s.connected = Some(ConnectedHost {
                server: ServerUrl::parse("https://vm-host.example.com").unwrap(),
                report,
                machines: vec![machine],
                selected: Some(id),
                checked: Some(CheckedStatus {
                    status: MachineStatus { id, state: Some("running".into()), disk },
                    checked_at_secs: 100.0,
                }),
            });
        }
        let emitted = Rc::new(RefCell::new(None));
        let state_ref = Rc::clone(&state);
        let emitted_ref = Rc::clone(&emitted);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            if let Some(out) = show(ui, &mut state_ref.borrow_mut(), 101.0) {
                *emitted_ref.borrow_mut() = Some(out);
            }
        });
        fixture.window(egui::vec2(960., 760.));
        fixture.settle();
        let button = fixture.by_label("Guest preview").expect("Preview button");
        fixture.click(&button);
        fixture.settle();
        let Some(Outgoing::Preview { generation, .. }) = emitted.borrow_mut().take() else {
            panic!("expected preview")
        };
        state.borrow_mut().apply(crate::state::Incoming::Preview {
            generation,
            id,
            result: Ok(boxcraft_remote::GuestPreview::from_rgba(id, 2, 2, &[255; 16]).unwrap()),
        });
        fixture.settle();
        assert!(fixture.by_label("Still image; read-only. Choose Guest preview to refresh.").is_some());
        assert!(state.borrow().preview.as_ref().unwrap().texture.is_some());
    }

    #[test]
    fn connected_empty_view_supports_refresh_and_disconnect() {
        let state = Rc::new(RefCell::new(AppState::new("http://127.0.0.1:8698".into())));
        {
            let mut s = state.borrow_mut();
            s.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
            s.connected = Some(ConnectedHost {
                server: ServerUrl::parse("http://127.0.0.1:8698").unwrap(),
                report: sample_report(false, false),
                machines: Vec::new(),
                selected: None,
                checked: None,
            });
        }
        let emitted: Rc<RefCell<Option<Outgoing>>> = Rc::new(RefCell::new(None));
        let state_ref = Rc::clone(&state);
        let emitted_ref = Rc::clone(&emitted);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            let mut s = state_ref.borrow_mut();
            if let Some(out) = show(ui, &mut s, 20.0) {
                *emitted_ref.borrow_mut() = Some(out);
            }
        });
        fixture.window(egui::vec2(960., 760.));
        fixture.settle();

        let refresh = fixture.by_label("Refresh").expect("Refresh button");
        fixture.click(&refresh);
        fixture.settle();
        assert!(matches!(*emitted.borrow(), Some(Outgoing::Connect { .. })));

        state.borrow_mut().busy = false;
        fixture.settle();
        let disconnect = fixture.by_label("Disconnect").expect("Disconnect button");
        fixture.click(&disconnect);
        fixture.settle();
        assert!(state.borrow().connected.is_none());
    }

    #[test]
    fn connected_machines_view_checks_status_and_triggers_controls() {
        let machine = sample_machine("Lab VM", "Debian 12", true);
        let id = machine.id;
        let disk = machine.disk.clone();
        let state = Rc::new(RefCell::new(AppState::new("http://127.0.0.1:8698".into())));
        {
            let mut s = state.borrow_mut();
            s.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
            s.connected = Some(ConnectedHost {
                server: ServerUrl::parse("http://127.0.0.1:8698").unwrap(),
                report: sample_report(true, true),
                machines: vec![machine],
                selected: Some(id),
                checked: Some(CheckedStatus {
                    status: MachineStatus { id, state: Some("running".into()), disk: disk.clone() },
                    checked_at_secs: 100.0,
                }),
            });
        }
        let now = Rc::new(RefCell::new(105.0_f64));
        let emitted: Rc<RefCell<Option<Outgoing>>> = Rc::new(RefCell::new(None));
        let state_ref = Rc::clone(&state);
        let now_ref = Rc::clone(&now);
        let emitted_ref = Rc::clone(&emitted);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            let mut s = state_ref.borrow_mut();
            let t = *now_ref.borrow();
            if let Some(out) = show(ui, &mut s, t) {
                *emitted_ref.borrow_mut() = Some(out);
            }
        });
        fixture.window(egui::vec2(960., 760.));
        fixture.settle();

        // Click a fresh power control ("Pause").
        let pause = fixture.by_label("Pause").expect("Pause button");
        fixture.click(&pause);
        fixture.settle();
        assert!(matches!(*emitted.borrow(), Some(Outgoing::Control { control: RemoteControl::Pause, .. })));

        // Advance time past the 15 s status window so the expired banner renders, then click Check status.
        {
            let mut s = state.borrow_mut();
            s.busy = false;
            if let Some(host) = s.connected.as_mut() {
                host.checked =
                    Some(CheckedStatus { status: MachineStatus { id, state: None, disk }, checked_at_secs: 100.0 });
            }
        }
        *now.borrow_mut() = 120.0;
        *emitted.borrow_mut() = None;
        fixture.settle();

        let check = fixture.by_label("Check status").expect("Check status button");
        fixture.click(&check);
        fixture.settle();
        assert!(matches!(*emitted.borrow(), Some(Outgoing::CheckStatus { id: got, .. }) if got == id));
    }
}
