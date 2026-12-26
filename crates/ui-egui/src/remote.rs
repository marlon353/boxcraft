//! Separately administered SSH host; never mix its machines with the local library.
//! Either a BoxCraft provider or, when none answers, a node read through its own `pvesh`.
use super::{action, caption, heading, problem, section};
use boxcraft_engine::{Machine, MachineId};
use boxcraft_provider::pve::{NOT_OFFERED, Node, NodeMachine, State, VmId};
use boxcraft_provider::{
    BackendStatus, Destination, Failure, HostReport, MachineStatus, Remote, RemoteControl, detect, failure,
    machine_status,
};
use craft_theme::{TypeRole, Variant};
use craft_ui::buttons::Button;
use craft_ui::choice::Checkbox;
use craft_ui::contract::{Bind, Props as _, Show as _, Sizing};
use craft_ui::display::Text;
use craft_ui::runtime::focus::FocusRequest;
use craft_ui::text::TextField;
use egui::{Context, ScrollArea, Ui};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

const STATUS_MAX_AGE: Duration = Duration::from_secs(15);
const SETUP: &str = "https://github.com/storytold/boxcraft/blob/main/docs/REMOTE.md#set-up-the-host";

#[derive(Default)]
pub(super) struct Page {
    visible: bool,
    focus_alias: bool,
    generation: u64,
    alias: String,
    connected: Option<Connected>,
    node: Option<NodeHost>,
    pending: Option<Pending>,
    error: Option<String>,
    /// The error is a host without a provider: offer the setup guide.
    offer_setup: bool,
    notice: Option<String>,
}

struct Pending {
    generation: u64,
    reply: Receiver<Result<Reply, String>>,
}

struct Connected {
    destination: Destination,
    report: HostReport,
    machines: Vec<Machine>,
    checked: Option<Checked>,
}

struct Checked {
    status: MachineStatus,
    at: Instant,
}

/// A host without BoxCraft that answered `pvesh`. Power stays off until the user allows it here.
struct NodeHost {
    node: Node,
    machines: Vec<NodeMachine>,
    checked: Option<(NodeMachine, Instant)>,
    allow_power: bool,
}

enum Intent {
    Check(MachineId),
    Control(MachineId, RemoteControl),
    NodeCheck(VmId),
    NodeControl(VmId, RemoteControl),
}

enum Reply {
    Connected(Connected),
    Checked(Checked),
    Node(NodeHost),
    NodeChecked(NodeMachine, Instant),
    Controlled(String),
    /// Connecting found a host BoxCraft cannot use. `setup` when it only lacks the provider.
    Unusable {
        message: String,
        setup: bool,
    },
}

fn control_label(control: RemoteControl) -> &'static str {
    match control {
        RemoteControl::Start => "Start from disk",
        RemoteControl::Pause => "Pause",
        RemoteControl::Resume => "Resume",
        RemoteControl::Shutdown => "Shut down",
    }
}

impl Page {
    pub(super) fn open(&mut self) {
        self.visible = true;
        self.focus_alias = true;
    }

    pub(super) fn is_open(&self) -> bool {
        self.visible
    }

    fn close(&mut self) {
        self.visible = false;
        self.alias.clear();
        self.connected = None;
        self.node = None;
        self.error = None;
        self.offer_setup = false;
        self.notice = None;
        self.generation = self.generation.wrapping_add(1);
        // The bounded request can finish in the background but cannot update a reopened page.
    }

    fn start(&mut self, ctx: &Context, work: impl FnOnce() -> Result<Reply, String> + Send + 'static) {
        if self.pending.is_some() {
            return;
        }
        self.error = None;
        self.offer_setup = false;
        self.notice = None;
        let ctx = ctx.clone();
        let (send, reply) = mpsc::channel();
        match std::thread::Builder::new().name("boxcraft-remote".into()).spawn(move || {
            let _ = send.send(work());
            ctx.request_repaint();
        }) {
            Ok(_) => self.pending = Some(Pending { generation: self.generation, reply }),
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    pub(super) fn poll(&mut self) {
        let Some(pending) = &self.pending else { return };
        let result = match pending.reply.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The remote request stopped unexpectedly.".into()),
        };
        let current = self.visible && pending.generation == self.generation;
        self.pending = None;
        if !current {
            return;
        }
        match result {
            Ok(Reply::Connected(host)) => self.connected = Some(host),
            Ok(Reply::Checked(checked)) => {
                if let Some(host) = &mut self.connected {
                    host.checked = Some(checked);
                }
            }
            Ok(Reply::Node(host)) => self.node = Some(host),
            Ok(Reply::NodeChecked(machine, at)) => {
                if let Some(host) = &mut self.node {
                    host.checked = Some((machine, at));
                }
            }
            Ok(Reply::Controlled(message)) => self.notice = Some(message),
            Ok(Reply::Unusable { message, setup }) => {
                self.error = Some(message);
                self.offer_setup = setup;
            }
            Err(error) => self.error = Some(format!("Remote request failed: {error}")),
        }
    }

    fn connect(&mut self, ctx: &Context) {
        self.connected = None;
        self.node = None;
        let destination: Destination = match self.alias.trim().parse() {
            Ok(destination) => destination,
            Err(error) => {
                self.error = Some(error.into());
                return;
            }
        };
        self.start(ctx, move || {
            Ok(match detect(&destination, None) {
                Ok(Remote::Provider(report, machines)) => {
                    Reply::Connected(Connected { destination, report, machines, checked: None })
                }
                Ok(Remote::Node(node, machines)) => {
                    Reply::Node(NodeHost { node, machines, checked: None, allow_power: false })
                }
                Err(error) => {
                    Reply::Unusable { setup: failure(&*error) == Some(Failure::NoProvider), message: error.to_string() }
                }
            })
        });
    }

    fn dispatch(&mut self, ctx: &Context, intent: Intent) {
        if self.pending.is_some() {
            return;
        }
        let intent = match intent {
            Intent::NodeCheck(id) => return self.check_node(ctx, id),
            Intent::NodeControl(id, control) => return self.control_node(ctx, id, control),
            other => other,
        };
        let Some(host) = &mut self.connected else { return };
        let destination = host.destination.clone();
        match intent {
            Intent::NodeCheck(_) | Intent::NodeControl(..) => {}
            Intent::Check(id) => {
                host.checked = None;
                self.start(ctx, move || {
                    machine_status(&destination, id)
                        .map(|status| Reply::Checked(Checked { status, at: Instant::now() }))
                        .map_err(|error| error.to_string())
                });
            }
            Intent::Control(id, control) => {
                let Some((destination, target)) = host.control_target(id, control, Instant::now()) else {
                    self.error = Some("Check current machine status before sending a command.".into());
                    return;
                };
                let label = control_label(control);
                // Invalidate even if we lose the reply. Neither repaint nor leaving/reopening
                // the page can replay a mutation, and an old status cannot enable another one.
                host.checked = None;
                self.start(ctx, move || {
                    boxcraft_provider::send_control(control, &destination, id)
                        .map(|()| {
                            Reply::Controlled(format!("{label} requested for {target}. Check status to confirm."))
                        })
                        .map_err(|error| {
                            format!(
                                "{label} was not confirmed for {target}: {error}. Check status before trying again."
                            )
                        })
                });
            }
        }
    }

    fn check_node(&mut self, ctx: &Context, id: VmId) {
        let Some(host) = &mut self.node else { return };
        host.checked = None;
        let node = host.node.clone();
        self.start(ctx, move || {
            node.status(id)
                .map(|machine| Reply::NodeChecked(machine, Instant::now()))
                .map_err(|error| error.to_string())
        });
    }

    fn control_node(&mut self, ctx: &Context, id: VmId, control: RemoteControl) {
        let Some(host) = &mut self.node else { return };
        let Some(target) = host.control_target(id, control, Instant::now()) else {
            self.error = Some("Check current machine status before sending a command.".into());
            return;
        };
        let label = node_control_label(control);
        let (node, allow) = (host.node.clone(), host.allow_power);
        // As for a provider: an old status cannot enable a second command.
        host.checked = None;
        self.start(ctx, move || {
            node.power(id, control.into(), allow, false)
                .map(|()| Reply::Controlled(format!("{label} requested for {target}. Check status to confirm.")))
                .map_err(|error| {
                    format!("{label} was not confirmed for {target}: {error}. Check status before trying again.")
                })
        });
    }

    pub(super) fn show(&mut self, ui: &mut Ui) {
        ScrollArea::vertical().show(ui, |ui| {
            egui::Frame::NONE.inner_margin(18).show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(760.));
                if action(ui, "Back to this computer", "arrow_left_fixed", Variant::GHOST) {
                    self.close();
                    return;
                }
                ui.add_space(12.);
                heading(ui, "Remote host");
                caption(ui, "View another computer’s machines over SSH: a BoxCraft library, or a node that answers pvesh. Local machines are unchanged.");
                ui.add_space(10.);
                let busy = self.pending.is_some();
                let draining = self.pending.as_ref().is_some_and(|pending| pending.generation != self.generation);
                let before = self.alias.clone();
                // The field asks the framework for the keyboard once. A fill-sized field takes all the room it is given.
                let focus = self.focus_alias && (!busy || draining);
                self.focus_alias &= !focus;
                let field = ui
                    .allocate_ui(egui::vec2(ui.available_width(), 30.), |ui| {
                        let field = TextField::new("SSH host or alias", Bind::bound(&mut self.alias))
                            .placeholder("user@host or SSH alias")
                            .sizing(Sizing::Fill)
                            .enabled(!busy || draining)
                            .submits();
                        if focus { field.request_focus(FocusRequest::Take) } else { field }.show(ui)
                    })
                    .inner;
                if before != self.alias {
                    self.connected = None;
                    self.node = None;
                    self.error = None;
                    self.offer_setup = false;
                    self.notice = None;
                }
                caption(ui, "Configure SSH and verify the host key before connecting.");
                ui.add_space(super::gaps(ui).inline);
                let enter = field.submitted;
                let ready = !busy && !self.alias.trim().is_empty();
                if Button::new(if self.connected.is_some() || self.node.is_some() { "Refresh" } else { "Connect" })
                    .variant(Variant::PRIMARY)
                    .enabled(ready)
                    .show(ui)
                    .clicked()
                    || (enter && ready)
                {
                    self.connect(ui.ctx());
                }
                ui.add_space(super::gaps(ui).inline);
                if draining {
                    caption(ui, "The previous connection is closing. You can enter a different host now.");
                } else if busy {
                    caption(ui, "Waiting for the SSH host… Returning to this computer does not cancel a request.");
                }
                if let Some(error) = &self.error {
                    problem(ui, error);
                    if self.offer_setup
                        && Button::new("Open the setup guide").variant(Variant::SECONDARY).show(ui).clicked()
                    {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(SETUP));
                    }
                    if let Some(command) = diagnostics_command(&self.alias) {
                        caption(ui, &format!("To see what SSH reported, run: {command}"));
                    }
                }
                if let Some(notice) = &self.notice {
                    Text::new(notice.clone()).show(ui);
                }
                if let Some(host) = &self.connected {
                    ui.add_space(15.);
                    if let Some(intent) = host.show(ui, busy) {
                        self.dispatch(ui.ctx(), intent);
                    }
                }
                if let Some(host) = &mut self.node {
                    ui.add_space(15.);
                    if let Some(intent) = host.show(ui, busy) {
                        self.dispatch(ui.ctx(), intent);
                    }
                }
            });
        });
    }
}

/// The CLI command that repeats the connection and prints what SSH and the remote shell reported.
fn diagnostics_command(alias: &str) -> Option<String> {
    let destination: Destination = alias.trim().parse().ok()?;
    Some(format!("boxcraft-cli remote {} --diagnostics host", destination.as_str()))
}

fn node_control_label(control: RemoteControl) -> &'static str {
    match control {
        // A node starts a VM as it is configured, not from a BoxCraft disk.
        RemoteControl::Start => "Start",
        other => control_label(other),
    }
}

fn node_state(state: Option<State>) -> &'static str {
    match state {
        Some(State::Running) => "running",
        Some(State::Paused) => "paused",
        Some(State::Off) => "powered off",
        None => "not reported",
    }
}

impl NodeHost {
    fn controls(&self, id: VmId, now: Instant) -> &[RemoteControl] {
        use RemoteControl::{Pause, Resume, Shutdown, Start};
        if !self.allow_power {
            return &[];
        }
        let Some((machine, at)) = &self.checked else { return &[] };
        if machine.id != id || now.saturating_duration_since(*at) >= STATUS_MAX_AGE {
            return &[];
        }
        // A template cannot run, and a lock means the node is working on the VM.
        if machine.template || machine.lock.is_some() {
            return &[];
        }
        match machine.state {
            Some(State::Off) => &[Start],
            Some(State::Running) => &[Pause, Shutdown],
            Some(State::Paused) => &[Resume],
            None => &[],
        }
    }

    fn control_target(&self, id: VmId, control: RemoteControl, now: Instant) -> Option<String> {
        if !self.controls(id, now).contains(&control) {
            return None;
        }
        Some(format!("VM {id} on {}", self.node.destination().as_str()))
    }

    fn show(&mut self, ui: &mut Ui, busy: bool) -> Option<Intent> {
        section(ui, "Remote node");
        let version = &self.node.version.version;
        Text::new(format!("{}   ·   pvesh   ·   version {version}", self.node.name.as_str()))
            .role(TypeRole::Title)
            .show(ui);
        caption(
            ui,
            "No BoxCraft provider answered on this host. It answered pvesh, the command line of Proxmox VE, so BoxCraft reads its virtual machines through that command.",
        );
        caption(ui, "This was written from the published documentation and has not been run against a real node yet.");
        caption(ui, &format!("Not offered here: {}. Stop and reset are in the CLI only.", NOT_OFFERED.join(", ")));
        Checkbox::new(Bind::bound(&mut self.allow_power)).label("Allow power controls for this host").show(ui);
        caption(
            ui,
            "Off until you turn it on, and off again after Refresh or leaving this page. The node’s own permissions for the SSH account still apply.",
        );
        ui.add_space(12.);
        section(ui, "Remote machines");
        if self.machines.is_empty() {
            caption(ui, "No remote machines.");
        }
        let mut intent = None;
        let now = Instant::now();
        for machine in &self.machines {
            ui.push_id(machine.id, |ui| {
                egui::Frame::NONE.inner_margin(8).show(ui, |ui| {
                    let number = format!("VM {}", machine.id);
                    Text::new(machine.name.clone().unwrap_or_else(|| number.clone())).role(TypeRole::Title).show(ui);
                    // Only what the node reported: a missing member leaves its part out.
                    let mut facts: Vec<String> = machine.name.is_some().then_some(number).into_iter().collect();
                    facts.extend(machine.cpus.map(|cpus| format!("{cpus} {}", if cpus == 1 { "CPU" } else { "CPUs" })));
                    facts.extend(machine.memory_mib.map(|mib| format!("{mib} MiB")));
                    facts.push(format!("Listed as {}", node_state(machine.state)));
                    facts.extend(machine.template.then(|| "Template".to_owned()));
                    facts.extend(machine.lock.as_ref().map(|lock| format!("Locked: {lock}")));
                    caption(ui, &facts.join("   ·   "));
                    if Button::new("Check status").variant(Variant::SECONDARY).enabled(!busy).show(ui).clicked() {
                        intent = Some(Intent::NodeCheck(machine.id));
                    }
                    if let Some((checked, at)) = &self.checked
                        && checked.id == machine.id
                    {
                        let age = now.saturating_duration_since(*at);
                        let state = node_state(checked.state);
                        if age < STATUS_MAX_AGE {
                            ui.ctx().request_repaint_after(STATUS_MAX_AGE - age);
                            caption(ui, &format!("Last checked: {state}"));
                        } else {
                            caption(ui, &format!("Previously {state}. Check status again."));
                        }
                    }
                    let controls = self.controls(machine.id, now);
                    if !controls.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            for &control in controls {
                                if Button::new(node_control_label(control))
                                    .variant(Variant::SECONDARY)
                                    .enabled(!busy)
                                    .show(ui)
                                    .clicked()
                                {
                                    intent = Some(Intent::NodeControl(machine.id, control));
                                }
                            }
                        });
                    }
                });
            });
        }
        intent
    }
}

impl Connected {
    fn supports_controls(&self) -> bool {
        let grants = &self.report.operations;
        grants.managed_state && (grants.start_from_disk || grants.power)
    }

    fn controls(&self, id: MachineId, now: Instant) -> &[RemoteControl] {
        use RemoteControl::{Pause, Resume, Shutdown, Start};
        let grants = &self.report.operations;
        if !grants.managed_state {
            return &[];
        }
        let Some(checked) = &self.checked else { return &[] };
        if checked.status.id != id || now.saturating_duration_since(checked.at) >= STATUS_MAX_AGE {
            return &[];
        }
        match checked.status.state.as_deref() {
            // Starting a suspended guest resumes it; an interrupted guest is stopped and can start again.
            Some("off" | "interrupted" | "suspended") if checked.status.disk.is_some() && grants.start_from_disk => {
                &[Start]
            }
            Some("running") if grants.power => &[Pause, Shutdown],
            Some("paused") if grants.power => &[Resume],
            _ => &[],
        }
    }

    fn control_target(&self, id: MachineId, control: RemoteControl, now: Instant) -> Option<(Destination, String)> {
        if !self.controls(id, now).contains(&control) {
            return None;
        }
        let machine = self.machines.iter().find(|machine| machine.id == id)?;
        Some((self.destination.clone(), format!("{} on {}", machine.config.name, self.destination.as_str())))
    }

    fn show(&self, ui: &mut Ui, busy: bool) -> Option<Intent> {
        section(ui, "Remote provider");
        let info = &self.report.host;
        Text::new(format!("{}   ·   {}   ·   {}", info.os, info.arch, info.backend)).role(TypeRole::Title).show(ui);
        caption(
            ui,
            match &info.status {
                BackendStatus::Available | BackendStatus::NativeReady => "Virtualization available",
                BackendStatus::Unavailable { reason } => reason,
                BackendStatus::Planned => "Virtualization support is planned.",
                BackendStatus::Unsupported => "Virtualization is not supported.",
            },
        );
        caption(
            ui,
            if self.supports_controls() {
                "Check a machine’s status to see which remote controls are available."
            } else {
                "This provider is read-only in the desktop."
            },
        );
        if !self.report.operations.managed_state {
            caption(ui, "This provider reports definitions but not live VM state.");
        }
        ui.add_space(12.);
        section(ui, "Remote machines");
        if self.machines.is_empty() {
            caption(ui, "No remote machines.");
        }
        let mut intent = None;
        let now = Instant::now();
        for machine in &self.machines {
            ui.push_id(machine.id, |ui| {
                egui::Frame::NONE.inner_margin(8).show(ui, |ui| {
                    Text::new(machine.config.name.clone()).role(TypeRole::Title).show(ui);
                    caption(ui, &machine.config.guest);
                    if self.report.operations.managed_state
                        && Button::new("Check status").variant(Variant::SECONDARY).enabled(!busy).show(ui).clicked()
                    {
                        intent = Some(Intent::Check(machine.id));
                    }
                    if let Some(checked) = &self.checked
                        && checked.status.id == machine.id
                    {
                        let age = now.saturating_duration_since(checked.at);
                        let state = checked.status.state.as_deref().unwrap_or("Not reported");
                        if age < STATUS_MAX_AGE {
                            ui.ctx().request_repaint_after(STATUS_MAX_AGE - age);
                            caption(ui, &format!("Last checked: {state}"));
                        } else {
                            caption(ui, &format!("Previously {state}. Check status again."));
                        }
                    }
                    let controls = self.controls(machine.id, now);
                    if !controls.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            for &control in controls {
                                if Button::new(control_label(control))
                                    .variant(Variant::SECONDARY)
                                    .enabled(!busy)
                                    .show(ui)
                                    .clicked()
                                {
                                    intent = Some(Intent::Control(machine.id, control));
                                }
                            }
                        });
                    }
                });
            });
        }
        intent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_during_a_request_is_immediate_and_discards_its_reply_after_reopen() {
        let mut page = Page::default();
        page.open();
        let (send, reply) = mpsc::channel();
        page.pending = Some(Pending { generation: page.generation, reply });
        page.alias = "first-host".into();
        page.poll();
        assert!(page.pending.is_some());
        page.close();
        assert!(!page.is_open());
        assert!(page.alias.is_empty());
        page.open();
        page.alias = "second-host".into();
        send.send(Err("first host failed".into())).unwrap();
        page.poll();
        assert_eq!(page.alias, "second-host");
        assert!(page.error.is_none());
        assert!(page.connected.is_none());
        assert!(page.pending.is_none());
    }

    #[test]
    fn initial_ui_focuses_alias_and_invalid_alias_does_not_start_ssh() {
        let ctx = Context::default();
        let mut page = Page::default();
        page.open();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800., 700.))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| page.show(ui));
        assert!(!output.shapes.is_empty());
        output.textures_delta.clear();
        assert!(ctx.memory(|memory| memory.focused().is_some()));
        assert!(!page.focus_alias);
        assert!(page.pending.is_none());
        page.alias = "-option".into();
        page.connect(&ctx);
        assert!(page.error.is_some());
        assert!(page.pending.is_none());
    }

    #[test]
    fn status_updates_only_the_connected_remote_machine() {
        let mut page = Page::default();
        page.open();
        let id = MachineId::new_v4();
        let second = MachineId::new_v4();
        page.connected = Some(connection(id, second));
        let (send, reply) = mpsc::channel();
        page.pending = Some(Pending { generation: page.generation, reply });
        send.send(Ok(Reply::Checked(Checked {
            status: MachineStatus { id, state: Some("running".into()), disk: None },
            at: Instant::now(),
        })))
        .unwrap();
        page.poll();
        let connection = page.connected.unwrap();
        let checked = connection.checked.unwrap();
        assert_eq!(checked.status.id, id);
        assert_eq!(checked.status.state.as_deref(), Some("running"));
        assert_eq!(connection.machines[1].id, second);
    }
    fn connection(id: MachineId, second: MachineId) -> Connected {
        let def = |id| Machine {
            id,
            config: Default::default(),
            disk: None,
            forwards: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            created: None,
        };
        Connected {
            destination: "example-host".parse().unwrap(),
            report: HostReport {
                host: boxcraft_provider::ServerHost {
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    backend: "KVM".into(),
                    status: BackendStatus::Available,
                },
                operations: boxcraft_provider::Capabilities {
                    managed_state: true,
                    ..boxcraft_provider::Capabilities::default()
                },
            },
            machines: vec![def(id), def(second)],
            checked: None,
        }
    }

    #[test]
    fn node_controls_need_the_allowance_a_recent_status_and_an_unlocked_vm() {
        use RemoteControl::{Pause, Resume, Shutdown, Start};
        let machines = boxcraft_provider::pve::parse_list(
            br#"[{"vmid":100,"status":"running","qmpstatus":"running"},{"vmid":101,"status":"stopped"}]"#,
        )
        .unwrap();
        let (id, other) = (machines[0].id, machines[1].id);
        let now = Instant::now();
        let mut page = Page::default();
        page.open();
        let (send, reply) = mpsc::channel();
        page.pending = Some(Pending { generation: page.generation, reply });
        send.send(Ok(Reply::NodeChecked(machines[0].clone(), now))).unwrap();
        page.poll();
        assert!(page.node.is_none(), "a status reply cannot create a host");
        let mut host = NodeHost {
            node: boxcraft_provider::pve::Node::for_test("example-host".parse().unwrap(), "lab1".parse().unwrap()),
            checked: Some((machines[0].clone(), now)),
            machines,
            allow_power: false,
        };
        assert!(host.controls(id, now).is_empty(), "power was not allowed");
        host.allow_power = true;
        assert_eq!(host.controls(id, now), [Pause, Shutdown]);
        assert!(host.controls(other, now).is_empty(), "wrong machine");
        assert!(host.controls(id, now + STATUS_MAX_AGE).is_empty(), "stale status");
        assert!(host.control_target(id, Start, now).is_none(), "not offered for a running VM");
        assert!(host.control_target(id, Shutdown, now).unwrap().contains("example-host"));
        let checked = &mut host.checked.as_mut().unwrap().0;
        checked.state = Some(State::Paused);
        assert_eq!(host.controls(id, now), [Resume]);
        let checked = &mut host.checked.as_mut().unwrap().0;
        checked.state = Some(State::Off);
        assert_eq!(host.controls(id, now), [Start]);
        let checked = &mut host.checked.as_mut().unwrap().0;
        checked.lock = Some("backup".into());
        assert!(host.controls(id, now).is_empty(), "locked");
        let checked = &mut host.checked.as_mut().unwrap().0;
        (checked.lock, checked.template) = (None, true);
        assert!(host.controls(id, now).is_empty(), "template");
        let checked = &mut host.checked.as_mut().unwrap().0;
        (checked.template, checked.state) = (false, None);
        assert!(host.controls(id, now).is_empty(), "unknown state");
    }

    #[test]
    fn controls_require_explicit_provider_grants_matching_recent_status_and_disk() {
        use RemoteControl::{Pause, Resume, Shutdown, Start};
        let id = MachineId::new_v4();
        let other = MachineId::new_v4();
        let mut host = connection(id, other);
        let now = Instant::now();
        host.checked =
            Some(Checked { status: MachineStatus { id, state: Some("running".into()), disk: None }, at: now });
        assert!(!host.supports_controls());
        assert!(host.controls(id, now).is_empty(), "read-only provider");
        host.report.operations.power = true;
        assert!(host.supports_controls());
        assert_eq!(host.controls(id, now), [Pause, Shutdown]);
        assert!(host.controls(other, now).is_empty(), "wrong machine");
        assert!(host.controls(id, now + STATUS_MAX_AGE).is_empty(), "stale status");
        let (target, _) = host.control_target(id, Shutdown, now).unwrap();
        host.destination = "other-host".parse().unwrap();
        assert_eq!(target.as_str(), "example-host");
        host.report.operations.managed_state = false;
        assert!(!host.supports_controls());
        assert!(host.controls(id, now).is_empty(), "provider without managed state");
        host.report.operations.managed_state = true;
        // Opted-in Apple silicon provider gets the same capability-gated controls.
        host.report.host.os = "macos".into();
        host.report.host.arch = "aarch64".into();
        host.report.host.backend = "Virtualization.framework".into();
        assert!(host.supports_controls());
        assert_eq!(host.controls(id, now), [Pause, Shutdown]);
        host.checked.as_mut().unwrap().status.state = Some("paused".into());
        assert_eq!(host.controls(id, now), [Resume]);
        let status = &mut host.checked.as_mut().unwrap().status;
        status.state = Some("off".into());
        host.report.operations.start_from_disk = true;
        assert!(host.controls(id, now).is_empty(), "no disk");
        host.checked.as_mut().unwrap().status.disk = Some(boxcraft_engine::Disk {
            id: MachineId::new_v4(),
            gib: 8,
            architecture: boxcraft_engine::Architecture::Aarch64,
            firmware: boxcraft_engine::Firmware::Uefi,
        });
        assert_eq!(host.controls(id, now), [Start]);
        host.checked.as_mut().unwrap().status.state = Some("interrupted".into());
        assert_eq!(host.controls(id, now), [Start], "interrupted machine with disk should offer Start");
        host.report.operations.start_from_disk = false;
        assert!(host.controls(id, now).is_empty(), "interrupted machine without start_from_disk grant");
        host.report.operations.start_from_disk = true;
        host.checked.as_mut().unwrap().status.disk = None;
        assert!(host.controls(id, now).is_empty(), "interrupted machine without disk");
        host.checked.as_mut().unwrap().status.state = None;
        assert!(host.controls(id, now).is_empty(), "unknown state");
    }

    #[test]
    fn apple_silicon_provider_shows_controls_when_granted_and_read_only_otherwise() {
        let id = MachineId::new_v4();
        let other = MachineId::new_v4();
        let mut granted = connection(id, other);
        granted.report.host.os = "macos".into();
        granted.report.host.arch = "aarch64".into();
        granted.report.host.backend = "Virtualization.framework".into();
        granted.report.operations.power = true;
        granted.report.operations.start_from_disk = true;
        granted.checked = Some(Checked {
            status: MachineStatus {
                id,
                state: Some("off".into()),
                disk: Some(boxcraft_engine::Disk {
                    id: MachineId::new_v4(),
                    gib: 8,
                    architecture: boxcraft_engine::Architecture::Aarch64,
                    firmware: boxcraft_engine::Firmware::Uefi,
                }),
            },
            at: Instant::now(),
        });

        let mut fixture = craft_ui::testing::Fixture::new(move |ui| {
            let _ = granted.show(ui, false);
        });
        fixture.window(egui::vec2(720., 600.));
        fixture.settle();
        let texts: Vec<String> = fixture.texts().iter().map(|run| run.text.clone()).collect();
        assert!(
            texts.iter().any(|t| t.contains("Check a machine’s status to see which remote controls are available.")),
            "{texts:?}"
        );
        assert!(!texts.iter().any(|t| t.contains("read-only in the desktop")), "{texts:?}");
        assert!(fixture.by_label("Start from disk").is_some(), "Start from disk button should be shown");

        // Control: without power/start_from_disk grants, the Apple silicon provider stays read-only.
        let mut read_only = connection(id, other);
        read_only.report.host.os = "macos".into();
        read_only.report.host.arch = "aarch64".into();
        read_only.report.host.backend = "Virtualization.framework".into();
        read_only.checked = Some(Checked {
            status: MachineStatus {
                id,
                state: Some("off".into()),
                disk: Some(boxcraft_engine::Disk {
                    id: MachineId::new_v4(),
                    gib: 8,
                    architecture: boxcraft_engine::Architecture::Aarch64,
                    firmware: boxcraft_engine::Firmware::Uefi,
                }),
            },
            at: Instant::now(),
        });
        let mut ro_fixture = craft_ui::testing::Fixture::new(move |ui| {
            let _ = read_only.show(ui, false);
        });
        ro_fixture.window(egui::vec2(720., 600.));
        ro_fixture.settle();
        let ro_texts: Vec<String> = ro_fixture.texts().iter().map(|run| run.text.clone()).collect();
        assert!(ro_texts.iter().any(|t| t.contains("This provider is read-only in the desktop.")), "{ro_texts:?}");
        assert!(ro_fixture.by_label("Start from disk").is_none(), "read-only provider must not offer Start from disk");
    }
}
