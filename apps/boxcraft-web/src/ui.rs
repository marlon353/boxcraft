//! `craft-ui` interface for the remote-server-only BoxCraft browser client.
use crate::state::{
    AppState, ConnectedHost, MAX_RECONNECT_ATTEMPTS, Outgoing, RemoteInput, describe_backend, egui_key_to_guest_key,
};
use boxcraft_model::MachineId;
use boxcraft_remote::RemotePointerButton;
use craft_behavior::IconId;
use craft_theme::variant::Tone;
use craft_theme::{SpaceTokens, TypeRole, Variant};
use craft_ui::buttons::Button;
use craft_ui::choice::Checkbox;
use craft_ui::contract::{Bind, Pad, Props as _, Scroll, Show as _, ShowContainer as _, Sizing};
use craft_ui::display::{Badge, Divider, Icon, Picture, PictureSize, Text};
use craft_ui::layout_components::Stack;
use craft_ui::list::ThumbAspect;
use craft_ui::notices::Notice;
use craft_ui::runtime::env::Env;
use craft_ui::style::SurfaceKind;
use craft_ui::text::{SelectableText, TextField};
use egui::Ui;
use std::time::Duration;

fn space(ui: &Ui) -> SpaceTokens {
    Env::of(ui).tokens.space
}

pub fn show(ui: &mut Ui, state: &mut AppState, now_secs: f64) -> Vec<Outgoing> {
    let mut outgoing = Vec::new();
    let focused = ui.ctx().input(|input| input.focused);
    if state.was_focused
        && !focused
        && let Some(release) = state.on_window_focus_lost()
    {
        outgoing.push(release);
    }
    state.was_focused = focused;

    let column_max = Env::of(ui).tokens.size.page.column;
    Stack::new().fill().pad(Pad::Roomy).surface(SurfaceKind::Panel).scroll(Scroll::vertical()).show(ui, |ui, _| {
        ui.set_max_width(ui.available_width().min(column_max));
        let sp = space(ui);
        header(ui, state, &mut outgoing);
        ui.add_space(sp.gap.item);
        Divider::horizontal().show(ui);
        ui.add_space(sp.pad.regular);
        if let Some(error) = &state.error {
            Notice::new(Tone::Bad, error.clone()).show(ui);
            ui.add_space(sp.gap.item);
        }
        if let Some(notice) = &state.notice {
            Notice::new(Tone::Info, notice.clone()).show(ui);
            ui.add_space(sp.gap.item);
        }
        if state.connected.is_some() {
            connected_view(ui, state, now_secs, &mut outgoing);
        } else {
            connect_view(ui, state, &mut outgoing);
        }
    });

    if let Some(poll) = state.tick_live(now_secs) {
        outgoing.push(poll);
    }
    if state.live.is_some() {
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    outgoing
}

fn header(ui: &mut Ui, state: &mut AppState, outgoing: &mut Vec<Outgoing>) {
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
                if let Some(release) = state.stop_live() {
                    outgoing.push(release);
                }
                if let Some(req) = state.request_connect() {
                    outgoing.push(req);
                }
            }
            if Button::new("Disconnect").variant(Variant::GHOST).show(ui).clicked() {
                if let Some(release) = state.stop_live() {
                    outgoing.push(release);
                }
                state.disconnect();
            }
        } else if state.busy && Button::new("Cancel").variant(Variant::GHOST).show(ui).clicked() {
            state.cancel_connect();
        }
    });
}

fn connect_field(
    ui: &mut Ui,
    label: &'static str,
    value: &mut String,
    widget_id: &'static str,
    placeholder: &'static str,
    masked: bool,
    busy: bool,
) -> bool {
    let mut field = TextField::new(label, Bind::bound(value))
        .id_salt(widget_id)
        .placeholder(placeholder)
        .sizing(Sizing::FillWidth)
        .enabled(!busy)
        .submits();
    if masked {
        field = field.masked();
    }
    field.show(ui).submitted
}

fn connect_view(ui: &mut Ui, state: &mut AppState, outgoing: &mut Vec<Outgoing>) {
    let sp = space(ui);
    Text::new("Connect to a remote BoxCraft server").role(TypeRole::Title).show(ui);
    ui.add_space(sp.gap.tight);
    Text::new(
        "Web browsers cannot run local hypervisors. BoxCraft Web connects to a remote `boxcraft-server web` instance over authenticated HTTP(S) to inspect and control its virtual machines.",
    )
    .role(TypeRole::Caption)
    .show(ui);
    ui.add_space(sp.inset.page_gap);

    let busy = state.busy;
    ui.horizontal_wrapped(|ui| {
        let token_variant = if !state.pair_mode { Variant::PRIMARY } else { Variant::SECONDARY };
        let pair_variant = if state.pair_mode { Variant::PRIMARY } else { Variant::SECONDARY };
        if Button::new("Bearer token").variant(token_variant).enabled(!busy).show(ui).clicked() {
            state.pair_mode = false;
            state.error = None;
        }
        if Button::new("Pair with one-time code").variant(pair_variant).enabled(!busy).show(ui).clicked() {
            state.pair_mode = true;
            state.error = None;
        }
    });
    ui.add_space(sp.gap.item);

    let url_submit = connect_field(
        ui,
        "Server URL",
        &mut state.server_input,
        "server_url",
        "http://127.0.0.1:8698 or https://vm-host.example.com",
        false,
        busy,
    );
    ui.add_space(sp.gap.stack);
    if state.pair_mode {
        let fingerprint_submit = connect_field(
            ui,
            "Host fingerprint (required)",
            &mut state.fingerprint_input,
            "pair_host_fingerprint",
            "sha256:... from boxcraft-server pair create",
            false,
            busy,
        );
        ui.add_space(sp.gap.stack);
        let code_submit = connect_field(
            ui,
            "One-time pairing code",
            &mut state.pair_code_input,
            "pair_code",
            "XXXX-XXXX-XXXX-XXXX-XXXX-XXXX (single-use, expires in minutes)",
            true,
            busy,
        );
        ui.add_space(sp.pad.regular);
        let clicked = Button::new("Pair and connect").variant(Variant::PRIMARY).enabled(!busy).show(ui).clicked();
        if (clicked || url_submit || fingerprint_submit || code_submit)
            && let Some(req) = state.request_pair()
        {
            outgoing.push(req);
        }
    } else {
        let token_submit = connect_field(
            ui,
            "Bearer token",
            &mut state.token_input,
            "bearer_token",
            "Paste the token from --token-file or grant create (kept in memory only)",
            true,
            busy,
        );
        ui.add_space(sp.gap.stack);
        let fingerprint_submit = connect_field(
            ui,
            "Host fingerprint (optional)",
            &mut state.fingerprint_input,
            "host_fingerprint",
            "sha256:... from boxcraft-server grant fingerprint",
            false,
            busy,
        );
        ui.add_space(sp.pad.regular);
        let clicked = Button::new("Connect").variant(Variant::PRIMARY).enabled(!busy).show(ui).clicked();
        if (clicked || url_submit || token_submit || fingerprint_submit)
            && let Some(req) = state.request_connect()
        {
            outgoing.push(req);
        }
    }

    ui.add_space(sp.gap.section);
    Divider::horizontal().show(ui);
    ui.add_space(sp.pad.regular);
    ui.horizontal(|ui| {
        Icon::new(IconId::new("terminal").into()).show(ui);
        Text::new("Start a server on your virtualization host").role(TypeRole::Title).show(ui);
    });
    ui.add_space(sp.gap.tight);
    Text::new(
        "Serve both the RPC API and this browser app on the same origin (no CORS needed), or pass --allow-origin for a separately hosted page. Use --grants-file and `pair create` for short-lived scoped pairing codes:",
    )
    .role(TypeRole::Caption)
    .show(ui);
    ui.add_space(sp.gap.inline);
    let command = if state.pair_mode {
        "boxcraft-server pair create --grants-file ~/.config/boxcraft-grants.json --label \"Browser\" --allow-preview --allow-input"
    } else {
        "boxcraft-server web --grants-file ~/.config/boxcraft-grants.json --static-dir ./boxcraft-web --allow-power --allow-preview --allow-input"
    };
    SelectableText::new("Server command", command).mono().show(ui);
}

fn connected_view(ui: &mut Ui, state: &mut AppState, now_secs: f64, outgoing: &mut Vec<Outgoing>) {
    let busy = state.busy;
    let Some(host) = state.connected.as_mut() else {
        return;
    };
    let sp = space(ui);
    let interactive_console = host.report.operations.interactive_console;
    host_summary(ui, host);
    ui.add_space(sp.inset.page_gap);
    Divider::horizontal().show(ui);
    ui.add_space(sp.pad.regular);

    Text::new(format!("Remote machines ({})", host.machines.len())).role(TypeRole::Title).show(ui);
    ui.add_space(sp.gap.inline);
    if host.machines.is_empty() {
        Text::new("This server's library currently has no virtual machines.").role(TypeRole::Caption).show(ui);
        return;
    }

    let mut check_id: Option<MachineId> = None;
    let mut control_req: Option<(MachineId, boxcraft_remote::RemoteControl)> = None;
    let mut preview_req: Option<MachineId> = None;
    let mut start_live_req: Option<MachineId> = None;
    let mut stop_live_req = false;
    let mut live_actions = LiveActions::default();

    for machine in &host.machines {
        let id = machine.id;
        let is_selected = host.selected == Some(id);
        let is_live = state.live.as_ref().is_some_and(|live| live.id == id);
        ui.push_id(id, |ui| {
            Stack::new().fill_width().pad(Pad::Control).show(ui, |ui, _| {
                ui.horizontal_wrapped(|ui| {
                    Text::new(machine.config.name.clone()).role(TypeRole::Title).show(ui);
                    if !machine.config.guest.is_empty() {
                        Badge::new(machine.config.guest.clone()).show(ui);
                    }
                    if machine.disk.is_some() {
                        Badge::new("Disk attached").show(ui);
                    }
                    if is_live {
                        Badge::new("Live console").show(ui);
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
                } else if is_selected && host.checked.as_ref().is_some_and(|c| c.status.id == id) && !is_live {
                    Text::new("Status expired (older than 15 s). Check status again before sending controls.")
                        .role(TypeRole::Caption)
                        .show(ui);
                }

                ui.add_space(sp.gap.tight);
                let fresh_viewable = host
                    .fresh_status(id, now_secs)
                    .is_some_and(|status| matches!(status.state.as_deref(), Some("running" | "paused")));
                ui.horizontal_wrapped(|ui| {
                    if Button::new("Check status").variant(Variant::SECONDARY).enabled(!busy).show(ui).clicked() {
                        check_id = Some(id);
                    }
                    if host.report.operations.preview && fresh_viewable && !is_live {
                        if Button::new("Guest preview").variant(Variant::SECONDARY).enabled(!busy).show(ui).clicked() {
                            preview_req = Some(id);
                        }
                        if Button::new("Live console").variant(Variant::SECONDARY).enabled(!busy).show(ui).clicked() {
                            start_live_req = Some(id);
                        }
                    }
                    if is_live && Button::new("Stop live console").variant(Variant::SECONDARY).show(ui).clicked() {
                        stop_live_req = true;
                    }
                    for &control in host.controls_for(id, now_secs) {
                        if Button::new(control.label()).variant(Variant::PRIMARY).enabled(!busy).show(ui).clicked() {
                            control_req = Some((id, control));
                        }
                    }
                });

                if is_live {
                    live_console_section(
                        ui,
                        state.live.as_mut(),
                        state.preview.as_mut().filter(|frame| frame.id == id),
                        interactive_console,
                        &mut live_actions,
                    );
                } else if let Some(frame) = state.preview.as_mut().filter(|frame| frame.id == id && is_selected) {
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
                    let tex_id = texture.id();
                    let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
                    let aspect = ThumbAspect::of_size(frame.width as f32, frame.height as f32);
                    ui.scope(|ui| {
                        ui.set_max_width(ui.available_width().min(frame.width as f32));
                        Picture::painter("Guest screen preview", aspect, move |painter, rect| {
                            painter.picture(tex_id, rect, uv, 0.0);
                        })
                        .extent(PictureSize::Fill)
                        .show(ui);
                    });
                }
            });
            Divider::horizontal().show(ui);
        });
    }

    if let Some(id) = check_id {
        if let Some(release) = state.stop_live() {
            outgoing.push(release);
        }
        if let Some(host) = state.connected.as_mut() {
            host.selected = Some(id);
        }
        if let Some(req) = state.request_status(id) {
            outgoing.push(req);
        }
    } else if let Some((id, control)) = control_req {
        if let Some(release) = state.stop_live() {
            outgoing.push(release);
        }
        if let Some(req) = state.request_control(id, control, now_secs) {
            outgoing.push(req);
        }
    } else if let Some(id) = preview_req {
        if let Some(release) = state.stop_live() {
            outgoing.push(release);
        }
        if let Some(req) = state.request_preview(id, now_secs) {
            outgoing.push(req);
        }
    } else if let Some(id) = start_live_req {
        if let Some(release) = state.stop_live() {
            outgoing.push(release);
        }
        if let Some(req) = state.start_live(id, now_secs) {
            outgoing.push(req);
        }
    } else if stop_live_req {
        if let Some(req) = state.stop_live() {
            outgoing.push(req);
        }
    } else if live_actions.retry_live {
        if let Some(req) = state.retry_live_now(now_secs) {
            outgoing.push(req);
        }
    } else {
        if let Some(armed) = live_actions.arm_change
            && let Some(req) = state.set_input_armed(armed)
        {
            outgoing.push(req);
        }
        if live_actions.submit_text
            && let Some(req) = state.submit_type_buffer()
        {
            outgoing.push(req);
        }
        for input in live_actions.queued_inputs {
            if let Some(req) = state.queue_input(input) {
                outgoing.push(req);
            }
        }
    }
}

#[derive(Default)]
struct LiveActions {
    arm_change: Option<bool>,
    retry_live: bool,
    submit_text: bool,
    queued_inputs: Vec<RemoteInput>,
}

fn finish_pointer_drag(origin: (u16, u16), target: (u16, u16)) -> RemoteInput {
    if origin != target {
        RemoteInput::Drag { from_x: origin.0, from_y: origin.1, to_x: target.0, to_y: target.1 }
    } else {
        RemoteInput::Click { x: target.0, y: target.1, button: RemotePointerButton::Left, count: 1 }
    }
}

fn live_console_section(
    ui: &mut Ui,
    live: Option<&mut crate::state::LiveConsole>,
    preview: Option<&mut crate::state::PreviewFrame>,
    interactive_console: bool,
    actions: &mut LiveActions,
) {
    let Some(live) = live else { return };
    let sp = space(ui);
    ui.add_space(sp.gap.inline);
    Text::new("Live guest console").role(TypeRole::Title).show(ui);
    if let Some(reason) = &live.reconnecting_reason {
        ui.add_space(sp.gap.tight);
        Notice::new(
            Tone::Warn,
            format!(
                "Connection interrupted ({reason}). Reconnecting (attempt {}/{MAX_RECONNECT_ATTEMPTS})… Guest input is paused.",
                live.reconnect_attempts
            ),
        )
        .show(ui);
        ui.add_space(sp.gap.tight);
        if Button::new("Retry now").variant(Variant::SECONDARY).enabled(!live.in_flight).show(ui).clicked() {
            actions.retry_live = true;
        }
        ui.add_space(sp.gap.tight);
    }
    if interactive_console {
        let mut armed = live.input_armed;
        Checkbox::new(Bind::bound(&mut armed))
            .label("Allow guest keyboard and pointer input")
            .enabled(live.can_accept_input && live.reconnecting_reason.is_none())
            .show(ui);
        if armed != live.input_armed {
            actions.arm_change = Some(armed);
        }
        if live.input_armed {
            Text::new("Guest input is armed. Click or drag on the screen, scroll, type keys when no field is focused, or turn this off to release held keys.")
                .role(TypeRole::Caption)
                .show(ui);
        } else {
            Text::new(
                "View-only until you enable guest input above. Frame updates pause automatically if the guest stops.",
            )
            .role(TypeRole::Caption)
            .show(ui);
        }
    } else {
        Text::new("Live view-only stream. Start boxcraft-server web with --allow-input to enable guest keyboard and pointer input.")
            .role(TypeRole::Caption)
            .show(ui);
    }

    if let Some(error) = &live.last_input_error {
        Notice::new(Tone::Bad, error.clone()).show(ui);
        ui.add_space(sp.gap.tight);
    }

    let mut screen_id: Option<egui::Id> = None;
    if let Some(frame) = preview {
        let texture = frame.texture.get_or_insert_with(|| {
            ui.ctx().load_texture(
                "boxcraft-guest-live",
                egui::ColorImage::from_rgb([frame.width, frame.height], &frame.rgb),
                egui::TextureOptions::LINEAR,
            )
        });
        let max_w = ui.available_width().clamp(1.0, 780.0);
        let scale = (max_w / frame.width as f32).min(440.0 / frame.height as f32).min(1.5);
        let width = (frame.width as f32 * scale).max(1.0);
        let tex_id = texture.id();
        let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
        let aspect = ThumbAspect::of_size(frame.width as f32, frame.height as f32);
        let pic = ui
            .scope(|ui| {
                ui.set_max_width(width);
                Picture::painter("Live guest console screen", aspect, move |painter, rect| {
                    painter.picture(tex_id, rect, uv, 0.0);
                })
                .extent(PictureSize::Fill)
                .show(ui)
            })
            .inner;
        let response = ui.interact(pic.rect, ui.scope_id().with("live-console-screen"), egui::Sense::click_and_drag());
        screen_id = Some(response.id);
        if live.input_armed && !ui.is_sizing_pass() && response.rect.width() > 0.0 && response.rect.height() > 0.0 {
            let map_pos = |pos: egui::Pos2| {
                let nx = (pos.x - response.rect.left()) / response.rect.width();
                let ny = (pos.y - response.rect.top()) / response.rect.height();
                frame.map_point(nx, ny)
            };
            if response.drag_started_by(egui::PointerButton::Primary)
                && let Some(pos) =
                    ui.ctx().input(|input| input.pointer.press_origin()).or_else(|| response.interact_pointer_pos())
                && let Some(origin) = map_pos(pos)
            {
                response.request_focus();
                live.drag_origin = Some(origin);
            }
            if response.drag_stopped_by(egui::PointerButton::Primary)
                && let Some(origin) = live.drag_origin.take()
                && let Some(pos) =
                    response.interact_pointer_pos().or_else(|| ui.ctx().input(|input| input.pointer.latest_pos()))
                && let Some(target) = map_pos(pos)
            {
                actions.queued_inputs.push(finish_pointer_drag(origin, target));
            }
            if let Some(pos) = response.interact_pointer_pos()
                && let Some((x, y)) = map_pos(pos)
            {
                // Always send count=1 per physical click so two rapid clicks emit two guest presses
                // instead of three (first click + double_clicked count=2).
                let button = if response.clicked() {
                    Some(RemotePointerButton::Left)
                } else if response.middle_clicked() {
                    Some(RemotePointerButton::Middle)
                } else if response.secondary_clicked() {
                    Some(RemotePointerButton::Right)
                } else {
                    None
                };
                if let Some(button) = button {
                    response.request_focus();
                    actions.queued_inputs.push(RemoteInput::Click { x, y, button, count: 1 });
                }
            }
            if response.hovered()
                && let Some(pos) = ui.ctx().input(|input| input.pointer.hover_pos())
                && let Some((x, y)) = map_pos(pos)
            {
                let delta_y = ui.ctx().input(|input| input.smooth_scroll_delta.y);
                if delta_y != 0.0 {
                    live.scroll_accum += -delta_y;
                    let notches = (live.scroll_accum / 40.0).trunc().clamp(-10.0, 10.0) as i8;
                    if notches != 0 {
                        live.scroll_accum -= f32::from(notches) * 40.0;
                        actions.queued_inputs.push(RemoteInput::Scroll { x, y, notches });
                    }
                }
            } else {
                live.scroll_accum = 0.0;
            }
        } else if !ui.is_sizing_pass() {
            live.drag_origin = None;
        }
    } else {
        Text::new("Waiting for first guest frame…").role(TypeRole::Caption).show(ui);
    }

    if interactive_console && live.input_armed {
        ui.add_space(sp.gap.inline);
        ui.horizontal_wrapped(|ui| {
            for (label, key) in [
                ("Esc", "esc"),
                ("Enter", "enter"),
                ("Tab", "tab"),
                ("F2", "f2"),
                ("Ctrl+Alt+Backspace", "ctrl+alt+backspace"),
            ] {
                if Button::new(label).variant(Variant::SECONDARY).show(ui).clicked() {
                    actions.queued_inputs.push(RemoteInput::Key { key: key.into(), confirm: false });
                }
            }
            if Button::new("Release keys").variant(Variant::GHOST).show(ui).clicked() {
                actions.queued_inputs.push(RemoteInput::ReleaseKeys);
            }
        });
        ui.add_space(sp.gap.inline);
        let submitted = TextField::new("Type ASCII text into guest", Bind::bound(&mut live.type_buffer))
            .id_salt("remote_type_text")
            .placeholder("Type text and press Enter or Send text")
            .sizing(Sizing::FillWidth)
            .submits()
            .show(ui)
            .submitted;
        let send_clicked = Button::new("Send text")
            .variant(Variant::SECONDARY)
            .enabled(!live.type_buffer.is_empty())
            .show(ui)
            .clicked();
        if (submitted || send_clicked) && !live.type_buffer.is_empty() {
            actions.submit_text = true;
        }

        // Capture direct keyboard input when either nothing or the guest screen itself owns focus,
        // leaving browser form fields and buttons free to receive keyboard interaction normally.
        let guest_owns_keyboard = !ui.is_sizing_pass()
            && ui.ctx().memory(|memory| memory.focused().is_none_or(|focused| screen_id == Some(focused)));
        if guest_owns_keyboard {
            let events = ui.ctx().input(|input| input.events.clone());
            for event in events {
                match event {
                    egui::Event::Text(text) if !text.is_empty() => {
                        actions.queued_inputs.push(RemoteInput::TypeText { text });
                    }
                    egui::Event::Key { key, pressed: true, modifiers, .. } => {
                        if let Some(guest_key) = egui_key_to_guest_key(key, modifiers) {
                            actions.queued_inputs.push(RemoteInput::Key { key: guest_key, confirm: false });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn host_summary(ui: &mut Ui, host: &ConnectedHost) {
    let sp = space(ui);
    let info = &host.report.host;
    let ops = &host.report.operations;
    Text::new("Remote host").role(TypeRole::Title).show(ui);
    ui.add_space(sp.gap.tight);
    Text::new(format!("{} ({}) · Backend: {} · {}", info.os, info.arch, info.backend, describe_backend(&info.status)))
        .show(ui);
    ui.add_space(sp.gap.tight);
    ui.horizontal_wrapped(|ui| {
        Badge::new(if ops.managed_state { "Managed state" } else { "Definitions only" }).show(ui);
        Badge::new(if ops.power { "Power enabled" } else { "Read-only" }).show(ui);
        Badge::new(if ops.preview { "Preview enabled" } else { "Preview disabled" }).show(ui);
        Badge::new(if ops.interactive_console {
            "Interactive console enabled"
        } else if ops.input {
            "Input enabled (no preview)"
        } else {
            "Input disabled"
        })
        .show(ui);
        if host.host_fingerprint.is_some() {
            Badge::new(if host.pinned_fingerprint.is_some() { "Fingerprint verified" } else { "Fingerprint unpinned" })
                .show(ui);
        }
    });
    if let Some(fingerprint) = &host.host_fingerprint {
        ui.add_space(sp.gap.inline);
        SelectableText::new("Host fingerprint", fingerprint.as_str()).mono().show(ui);
    }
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
            operations: Capabilities { managed_state, start_from_disk: power, power, ..Capabilities::default() },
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
            if let Some(out) = show(ui, &mut s, 10.0).into_iter().next() {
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
                host_fingerprint: None,
                pinned_fingerprint: None,
            });
        }
        let emitted = Rc::new(RefCell::new(None));
        let state_ref = Rc::clone(&state);
        let emitted_ref = Rc::clone(&emitted);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            if let Some(out) = show(ui, &mut state_ref.borrow_mut(), 101.0).into_iter().next() {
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
            live_session: None,
            now_secs: 101.2,
            result: Ok(boxcraft_remote::GuestPreview::from_rgba(id, 2, 2, &[255; 16]).unwrap()),
        });
        fixture.settle();
        assert!(fixture.by_label("Still image; read-only. Choose Guest preview to refresh.").is_some());
        assert!(state.borrow().preview.as_ref().unwrap().texture.is_some());
    }

    #[test]
    fn live_console_ui_arms_input_explicitly_and_sends_quick_keys_and_release() {
        let machine = sample_machine("Live VM", "Debian", true);
        let id = machine.id;
        let disk = machine.disk.clone();
        let state = Rc::new(RefCell::new(AppState::new("https://vm-host.example.com".into())));
        {
            let mut s = state.borrow_mut();
            let mut report = sample_report(true, false);
            report.operations.preview = true;
            report.operations.live_preview = true;
            report.operations.input = true;
            report.operations.interactive_console = true;
            s.connected = Some(ConnectedHost {
                server: ServerUrl::parse("https://vm-host.example.com").unwrap(),
                report,
                machines: vec![machine],
                selected: Some(id),
                checked: Some(CheckedStatus {
                    status: MachineStatus { id, state: Some("running".into()), disk },
                    checked_at_secs: 100.0,
                }),
                host_fingerprint: None,
                pinned_fingerprint: None,
            });
        }
        let emitted: Rc<RefCell<Vec<Outgoing>>> = Rc::new(RefCell::new(Vec::new()));
        let state_ref = Rc::clone(&state);
        let emitted_ref = Rc::clone(&emitted);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            emitted_ref.borrow_mut().extend(show(ui, &mut state_ref.borrow_mut(), 101.0));
        });
        fixture.window(egui::vec2(960., 760.));
        fixture.settle();
        let live_btn = fixture.by_label("Live console").expect("Live console button");
        fixture.click(&live_btn);
        fixture.settle();
        let initial = emitted.borrow_mut().drain(..).collect::<Vec<_>>();
        let Some(Outgoing::Preview { generation, live_session: Some(session), .. }) = initial.into_iter().next() else {
            panic!("expected live preview start");
        };
        state.borrow_mut().apply(crate::state::Incoming::Preview {
            generation,
            id,
            live_session: Some(session),
            now_secs: 101.0,
            result: Ok(boxcraft_remote::GuestPreview::from_rgba_if_changed(id, 4, 4, &[128; 64], Some(0)).unwrap()),
        });
        fixture.settle();
        assert!(fixture.by_label("Release keys").is_none(), "input controls stay hidden while disarmed");

        let arm = fixture.by_label("Allow guest keyboard and pointer input").expect("arm checkbox");
        fixture.click(&arm);
        fixture.settle();
        assert!(state.borrow().live.as_ref().unwrap().input_armed);

        let f2 = fixture.by_label("F2").expect("F2 quick key");
        fixture.click(&f2);
        fixture.settle();
        let sent = emitted.borrow_mut().drain(..).collect::<Vec<_>>();
        assert!(sent.iter().any(|out| matches!(
            out,
            Outgoing::Input { input: RemoteInput::Key { key, confirm: false }, .. } if key == "f2"
        )));

        let live_session = state.borrow().live.as_ref().unwrap().session;
        state.borrow_mut().apply(crate::state::Incoming::Input { generation, id, live_session, result: Ok(()) });
        let stop = fixture.by_label("Stop live console").expect("Stop live console button");
        fixture.click(&stop);
        fixture.settle();
        let stopped = emitted.borrow_mut().drain(..).collect::<Vec<_>>();
        assert!(stopped.iter().any(|out| matches!(out, Outgoing::Input { input: RemoteInput::ReleaseKeys, .. })));
        assert!(state.borrow().live.is_none());
    }

    #[test]
    fn live_console_reconnecting_banner_disables_input_and_supports_manual_retry() {
        let machine = sample_machine("Reconnect VM", "Debian", true);
        let id = machine.id;
        let disk = machine.disk.clone();
        let state = Rc::new(RefCell::new(AppState::new("https://vm-host.example.com".into())));
        {
            let mut s = state.borrow_mut();
            let mut report = sample_report(true, false);
            report.operations.preview = true;
            report.operations.live_preview = true;
            report.operations.input = true;
            report.operations.interactive_console = true;
            s.connected = Some(ConnectedHost {
                server: ServerUrl::parse("https://vm-host.example.com").unwrap(),
                report,
                machines: vec![machine],
                selected: Some(id),
                checked: Some(CheckedStatus {
                    status: MachineStatus { id, state: Some("running".into()), disk },
                    checked_at_secs: 100.0,
                }),
                host_fingerprint: None,
                pinned_fingerprint: None,
            });
            let Some(Outgoing::Preview { generation, live_session: Some(session), .. }) = s.start_live(id, 100.0)
            else {
                panic!("expected live start");
            };
            s.apply(crate::state::Incoming::Preview {
                generation,
                id,
                live_session: Some(session),
                now_secs: 100.2,
                result: Err(crate::state::RpcError::Transport("server restarting".into())),
            });
        }
        let emitted: Rc<RefCell<Vec<Outgoing>>> = Rc::new(RefCell::new(Vec::new()));
        let state_ref = Rc::clone(&state);
        let emitted_ref = Rc::clone(&emitted);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            emitted_ref.borrow_mut().extend(show(ui, &mut state_ref.borrow_mut(), 100.3));
        });
        fixture.window(egui::vec2(960., 760.));
        fixture.settle();

        let retry = fixture.by_label("Retry now").expect("Retry now button");
        fixture.click(&retry);
        fixture.settle();
        let sent = emitted.borrow_mut().drain(..).collect::<Vec<_>>();
        assert!(sent.iter().any(|out| matches!(out, Outgoing::Preview { live_session: Some(_), .. })));
        assert_eq!(
            finish_pointer_drag((10, 20), (80, 90)),
            RemoteInput::Drag { from_x: 10, from_y: 20, to_x: 80, to_y: 90 }
        );
        assert_eq!(
            finish_pointer_drag((10, 20), (10, 20)),
            RemoteInput::Click { x: 10, y: 20, button: RemotePointerButton::Left, count: 1 }
        );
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
                host_fingerprint: Some(format!("sha256:{}", "ef".repeat(32))),
                pinned_fingerprint: Some(format!("sha256:{}", "ef".repeat(32))),
            });
        }
        let emitted: Rc<RefCell<Option<Outgoing>>> = Rc::new(RefCell::new(None));
        let state_ref = Rc::clone(&state);
        let emitted_ref = Rc::clone(&emitted);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            let mut s = state_ref.borrow_mut();
            if let Some(out) = show(ui, &mut s, 20.0).into_iter().next() {
                *emitted_ref.borrow_mut() = Some(out);
            }
        });
        fixture.window(egui::vec2(960., 760.));
        fixture.settle();
        assert!(fixture.by_label("Fingerprint verified").is_some());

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
                host_fingerprint: Some(format!("sha256:{}", "12".repeat(32))),
                pinned_fingerprint: None,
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
            if let Some(out) = show(ui, &mut s, t).into_iter().next() {
                *emitted_ref.borrow_mut() = Some(out);
            }
        });
        fixture.window(egui::vec2(960., 760.));
        fixture.settle();
        assert!(fixture.by_label("Fingerprint unpinned").is_some());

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

    #[test]
    fn connect_view_switches_to_pairing_mode_and_emits_pair_request() {
        let fp = format!("sha256:{}", "ab".repeat(32));
        let state = Rc::new(RefCell::new(AppState::new("http://127.0.0.1:8698".into())));
        let emitted: Rc<RefCell<Option<Outgoing>>> = Rc::new(RefCell::new(None));
        let state_ref = Rc::clone(&state);
        let emitted_ref = Rc::clone(&emitted);
        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            let mut s = state_ref.borrow_mut();
            if let Some(out) = show(ui, &mut s, 10.0).into_iter().next() {
                *emitted_ref.borrow_mut() = Some(out);
            }
        });
        fixture.window(egui::vec2(960., 760.));
        fixture.settle();

        let toggle = fixture.by_label("Pair with one-time code").expect("Pair toggle");
        fixture.click(&toggle);
        fixture.settle();
        assert!(state.borrow().pair_mode);

        {
            let mut s = state.borrow_mut();
            s.fingerprint_input = fp.clone();
            s.pair_code_input = Zeroizing::new("2345-6789-ABCD-EFGH-JKLM-NPQR".into());
        }
        fixture.settle();
        let pair_btn = fixture.by_label("Pair and connect").expect("Pair and connect button");
        fixture.click(&pair_btn);
        fixture.settle();
        assert!(matches!(
            *emitted.borrow(),
            Some(Outgoing::Pair { ref expected_fingerprint, .. }) if *expected_fingerprint == fp
        ));
    }
}
