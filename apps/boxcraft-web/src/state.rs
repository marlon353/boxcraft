//! Remote-server-only browser state machine for `boxcraft-web`.
//!
//! Browsers cannot access local hypervisors or disk images; this client only talks to an explicit,
//! authenticated `boxcraft-server web` endpoint over HTTP(S).
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
use boxcraft_model::{Machine, MachineId};
use boxcraft_remote::{
    BackendStatus, GuestPreview, HostReport, MachineStatus, Operation, PROTOCOL_VERSION, RemoteControl, Reply, Request,
    ServerUrl, available_controls,
};
use serde_json::Value;
use zeroize::Zeroizing;

/// Status older than 15 seconds cannot authorize a remote power or start command.
pub const STATUS_MAX_AGE_SECS: f64 = 15.0;

pub struct CheckedStatus {
    pub status: MachineStatus,
    pub checked_at_secs: f64,
}

pub struct ConnectedHost {
    pub server: ServerUrl,
    pub report: HostReport,
    pub machines: Vec<Machine>,
    pub selected: Option<MachineId>,
    pub checked: Option<CheckedStatus>,
}

impl ConnectedHost {
    pub fn fresh_remaining_secs(&self, id: MachineId, now_secs: f64) -> Option<f64> {
        let checked = self.checked.as_ref()?;
        if checked.status.id != id {
            return None;
        }
        let age = now_secs - checked.checked_at_secs;
        if (0.0..STATUS_MAX_AGE_SECS).contains(&age) { Some(STATUS_MAX_AGE_SECS - age) } else { None }
    }

    pub fn fresh_status(&self, id: MachineId, now_secs: f64) -> Option<&MachineStatus> {
        self.fresh_remaining_secs(id, now_secs)?;
        self.checked.as_ref().map(|checked| &checked.status)
    }

    pub fn controls_for(&self, id: MachineId, now_secs: f64) -> &'static [RemoteControl] {
        let Some(status) = self.fresh_status(id, now_secs) else {
            return &[];
        };
        available_controls(&self.report.operations, status.state.as_deref(), status.disk.is_some())
    }
}

pub struct PreviewFrame {
    pub id: MachineId,
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
    pub texture: Option<egui::TextureHandle>,
}

pub enum Outgoing {
    Connect {
        generation: u64,
        server: ServerUrl,
        token: Zeroizing<String>,
    },
    CheckStatus {
        generation: u64,
        server: ServerUrl,
        token: Zeroizing<String>,
        id: MachineId,
    },
    Preview {
        generation: u64,
        server: ServerUrl,
        token: Zeroizing<String>,
        id: MachineId,
    },
    Control {
        generation: u64,
        server: ServerUrl,
        token: Zeroizing<String>,
        id: MachineId,
        target_name: String,
        control: RemoteControl,
    },
}

pub enum Incoming {
    Connected { generation: u64, server: ServerUrl, result: Result<(HostReport, Vec<Machine>), String> },
    Status { generation: u64, id: MachineId, now_secs: f64, result: Result<MachineStatus, String> },
    Preview { generation: u64, id: MachineId, result: Result<GuestPreview, String> },
    Controlled { generation: u64, label: &'static str, target_name: String, result: Result<(), String> },
}

pub struct AppState {
    pub server_input: String,
    pub token_input: Zeroizing<String>,
    pub connected: Option<ConnectedHost>,
    pub preview: Option<PreviewFrame>,
    pub busy: bool,
    pub generation: u64,
    pub error: Option<String>,
    pub notice: Option<String>,
}

impl AppState {
    pub fn new(initial_server: String) -> Self {
        Self {
            server_input: initial_server,
            token_input: Zeroizing::new(String::new()),
            connected: None,
            preview: None,
            busy: false,
            generation: 0,
            error: None,
            notice: None,
        }
    }

    pub fn disconnect(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.connected = None;
        self.preview = None;
        self.token_input = Zeroizing::new(String::new());
        self.busy = false;
        self.error = None;
        self.notice = None;
    }

    pub fn cancel_connect(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.busy = false;
        self.notice = Some("Connection attempt cancelled.".into());
    }

    pub fn request_connect(&mut self) -> Option<Outgoing> {
        if self.busy {
            return None;
        }
        self.error = None;
        self.notice = None;
        let server = match ServerUrl::parse(&self.server_input) {
            Ok(server) => server,
            Err(error) => {
                self.error = Some(error);
                return None;
            }
        };
        if !server.is_tls() && !server.is_loopback() {
            self.error = Some(
                "Use an https:// server URL for a remote host. Plain http:// is allowed only for loopback.".into(),
            );
            return None;
        }
        let token = self.token_input.trim();
        if token.is_empty() {
            self.error = Some("Enter the bearer token from the remote server's --token-file.".into());
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.preview = None;
        self.busy = true;
        Some(Outgoing::Connect { generation: self.generation, server, token: Zeroizing::new(token.to_owned()) })
    }

    pub fn request_status(&mut self, id: MachineId) -> Option<Outgoing> {
        if self.busy {
            return None;
        }
        let host = self.connected.as_mut()?;
        host.checked = None;
        self.preview = None;
        self.error = None;
        self.notice = None;
        self.busy = true;
        Some(Outgoing::CheckStatus {
            generation: self.generation,
            server: host.server.clone(),
            token: Zeroizing::new(self.token_input.trim().to_owned()),
            id,
        })
    }

    pub fn request_preview(&mut self, id: MachineId, now_secs: f64) -> Option<Outgoing> {
        if self.busy {
            return None;
        }
        let host = self.connected.as_ref()?;
        if !host.report.operations.preview
            || !host
                .fresh_status(id, now_secs)
                .is_some_and(|status| matches!(status.state.as_deref(), Some("running" | "paused")))
        {
            self.error = Some("Check current machine status and enable remote previews on the server first.".into());
            return None;
        }
        self.error = None;
        self.notice = None;
        self.preview = None;
        self.busy = true;
        Some(Outgoing::Preview {
            generation: self.generation,
            server: host.server.clone(),
            token: Zeroizing::new(self.token_input.trim().to_owned()),
            id,
        })
    }

    pub fn request_control(&mut self, id: MachineId, control: RemoteControl, now_secs: f64) -> Option<Outgoing> {
        if self.busy {
            return None;
        }
        let host = self.connected.as_mut()?;
        if !host.controls_for(id, now_secs).contains(&control) {
            self.error = Some("Check current machine status before sending a command.".into());
            return None;
        }
        let target_name =
            host.machines.iter().find(|m| m.id == id).map_or_else(|| id.to_string(), |m| m.config.name.clone());
        // Invalidate cached status immediately so a lost reply can never enable a duplicate mutation.
        host.checked = None;
        self.preview = None;
        self.error = None;
        self.notice = None;
        self.busy = true;
        Some(Outgoing::Control {
            generation: self.generation,
            server: host.server.clone(),
            token: Zeroizing::new(self.token_input.trim().to_owned()),
            id,
            target_name,
            control,
        })
    }

    pub fn apply(&mut self, event: Incoming) {
        let event_gen = match &event {
            Incoming::Connected { generation, .. }
            | Incoming::Status { generation, .. }
            | Incoming::Preview { generation, .. }
            | Incoming::Controlled { generation, .. } => *generation,
        };
        if event_gen != self.generation {
            return;
        }
        self.busy = false;
        match event {
            Incoming::Connected { server, result, .. } => match result {
                Ok((report, machines)) => {
                    let selected = machines.first().map(|m| m.id);
                    self.connected = Some(ConnectedHost { server, report, machines, selected, checked: None });
                    self.error = None;
                    self.notice = None;
                }
                Err(error) => {
                    self.connected = None;
                    self.error = Some(error);
                }
            },
            Incoming::Status { id, now_secs, result, .. } => match result {
                Ok(status) => {
                    if status.id != id {
                        self.error = Some("Server returned status for a different machine.".into());
                    } else if let Some(host) = &mut self.connected {
                        host.checked = Some(CheckedStatus { status, checked_at_secs: now_secs });
                    }
                }
                Err(error) => self.error = Some(format!("Status check failed: {error}")),
            },
            Incoming::Preview { id, result, .. } => match result.and_then(|frame| {
                if frame.id != id {
                    return Err("Server returned a preview for a different machine.".into());
                }
                let rgb = frame.rgb()?;
                Ok(PreviewFrame { id, width: frame.width, height: frame.height, rgb, texture: None })
            }) {
                Ok(frame)
                    if self
                        .connected
                        .as_ref()
                        .is_some_and(|host| host.selected == Some(id) && host.report.operations.preview) =>
                {
                    self.preview = Some(frame);
                    self.notice = Some("Guest preview received.".into());
                }
                Ok(_) => self.preview = None,
                Err(error) => {
                    self.preview = None;
                    self.error = Some(format!("Guest preview failed: {error}"));
                }
            },
            Incoming::Controlled { label, target_name, result, .. } => match result {
                Ok(()) => {
                    self.notice = Some(format!("{label} requested for {target_name}. Check status to confirm."));
                }
                Err(error) => {
                    self.error = Some(format!(
                        "{label} was not confirmed for {target_name}: {error}. Check status before trying again."
                    ));
                }
            },
        }
    }

    /// JSON summary exposed to `window.boxcraft` (`craft-web-api`) without ever revealing the token.
    pub fn public_status_json(&self) -> Value {
        match &self.connected {
            Some(host) => serde_json::json!({
                "mode": "remote-web",
                "connected": true,
                "server": host.server.base_url(),
                "host": {
                    "os": host.report.host.os,
                    "arch": host.report.host.arch,
                    "backend": host.report.host.backend,
                },
                "machine_count": host.machines.len(),
                "busy": self.busy,
            }),
            None => serde_json::json!({
                "mode": "remote-web",
                "connected": false,
                "busy": self.busy,
            }),
        }
    }
}

pub fn decode_reply(bytes: &[u8]) -> Result<Value, String> {
    if bytes.len() >= boxcraft_remote::MAX_REPLY {
        return Err("Server reply exceeds the protocol size limit.".into());
    }
    let reply: Reply = serde_json::from_slice(bytes).map_err(|error| format!("Invalid server JSON reply: {error}"))?;
    if reply.version != PROTOCOL_VERSION {
        return Err(format!("Unsupported server protocol version {}", reply.version));
    }
    reply.result
}

pub fn encode_request(operation: Operation) -> Result<String, String> {
    serde_json::to_string(&Request::new(operation)).map_err(|error| format!("Failed to encode request: {error}"))
}

pub fn describe_backend(status: &BackendStatus) -> String {
    match status {
        BackendStatus::Available => "Available".into(),
        BackendStatus::NativeReady => "Native ready".into(),
        BackendStatus::Unavailable { reason } => format!("Unavailable ({reason})"),
        BackendStatus::Planned => "Planned".into(),
        BackendStatus::Unsupported => "Unsupported".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_model::{Definition, Disk};
    use boxcraft_remote::{Capabilities, ServerHost};

    fn sample_host(power: bool) -> (HostReport, Vec<Machine>, MachineId) {
        let id = MachineId::new_v4();
        let report = HostReport {
            host: ServerHost {
                os: "linux".into(),
                arch: "x86_64".into(),
                backend: "KVM".into(),
                status: BackendStatus::Available,
            },
            operations: Capabilities { managed_state: true, start_from_disk: power, power, preview: false },
        };
        let machine = Machine {
            id,
            config: Definition { name: "Lab VM".into(), ..Default::default() },
            disk: Some(Disk {
                id: MachineId::new_v4(),
                gib: 20,
                architecture: boxcraft_model::Architecture::X86_64,
                firmware: boxcraft_model::Firmware::Bios,
            }),
            forwards: Vec::new(),
            shares: Vec::new(),
            data_disks: Vec::new(),
            created: Some(0),
        };
        (report, vec![machine], id)
    }

    #[test]
    fn connect_validates_url_and_token_and_never_leaks_token_in_public_status() {
        let mut state = AppState::new("not-a-url".into());
        assert!(state.request_connect().is_none());
        assert!(state.error.is_some());

        state.server_input = "http://127.0.0.1:8698".into();
        assert!(state.request_connect().is_none());
        assert!(state.error.as_deref().unwrap().contains("bearer token"));

        state.token_input = Zeroizing::new("secret-token-value-1234567890123456".into());
        let outgoing = state.request_connect().unwrap();
        let Outgoing::Connect { generation, server, .. } = outgoing else {
            panic!("expected connect");
        };
        let (report, machines, _) = sample_host(true);
        state.apply(Incoming::Connected { generation, server, result: Ok((report, machines)) });
        let public = state.public_status_json().to_string();
        assert!(public.contains("remote-web"));
        assert!(!public.contains("secret-token-value"));
    }

    #[test]
    fn status_expires_after_15_seconds_and_controls_invalidate_cached_status() {
        let mut state = AppState::new("http://127.0.0.1:8698".into());
        state.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
        let (report, machines, id) = sample_host(true);
        let disk = machines[0].disk.clone();
        state.connected = Some(ConnectedHost {
            server: ServerUrl::parse("http://127.0.0.1:8698").unwrap(),
            report,
            machines,
            selected: Some(id),
            checked: Some(CheckedStatus {
                status: MachineStatus { id, state: Some("running".into()), disk },
                checked_at_secs: 100.0,
            }),
        });
        assert!(state.connected.as_ref().unwrap().controls_for(id, 110.0).contains(&RemoteControl::Shutdown));
        assert!(state.connected.as_ref().unwrap().controls_for(id, 116.0).is_empty());

        let outgoing = state.request_control(id, RemoteControl::Shutdown, 105.0);
        assert!(outgoing.is_some());
        assert!(state.connected.as_ref().unwrap().checked.is_none());
    }

    #[test]
    fn browser_uses_server_capabilities_regardless_of_its_host_platform() {
        for (os, arch, backend) in [
            ("linux", "x86_64", BackendStatus::Available),
            ("macos", "aarch64", BackendStatus::NativeReady),
            ("windows", "x86_64", BackendStatus::NativeReady),
        ] {
            let (mut report, machines, id) = sample_host(true);
            report.host.os = os.into();
            report.host.arch = arch.into();
            report.host.status = backend;
            let disk = machines[0].disk.clone();
            let mut host = ConnectedHost {
                server: ServerUrl::parse("https://vm-host.example.com").unwrap(),
                report,
                machines,
                selected: Some(id),
                checked: Some(CheckedStatus {
                    status: MachineStatus { id, state: Some("off".into()), disk },
                    checked_at_secs: 100.0,
                }),
            };
            assert_eq!(host.controls_for(id, 101.0), &[RemoteControl::Start]);
            host.checked.as_mut().unwrap().status.state = Some("running".into());
            assert!(host.controls_for(id, 101.0).contains(&RemoteControl::Shutdown));
            host.report.operations.power = false;
            assert!(host.controls_for(id, 101.0).is_empty());
        }
    }

    #[test]
    fn preview_is_grant_scoped_and_cleared_on_disconnect_or_wrong_machine() {
        let mut state = AppState::new("https://vm-host.example.com".into());
        let (mut report, machines, id) = sample_host(false);
        let disk = machines[0].disk.clone();
        state.connected = Some(ConnectedHost {
            server: ServerUrl::parse("https://vm-host.example.com").unwrap(),
            report: report.clone(),
            machines,
            selected: Some(id),
            checked: Some(CheckedStatus {
                status: MachineStatus { id, state: Some("running".into()), disk },
                checked_at_secs: 100.0,
            }),
        });
        assert!(state.request_preview(id, 101.0).is_none());
        report.operations.preview = true;
        state.connected.as_mut().unwrap().report = report;
        assert!(state.request_preview(id, 116.0).is_none());
        let Some(Outgoing::Preview { generation, .. }) = state.request_preview(id, 101.0) else {
            panic!("expected preview");
        };
        let wrong = GuestPreview::from_rgba(MachineId::new_v4(), 1, 1, &[1, 2, 3, 255]).unwrap();
        state.apply(Incoming::Preview { generation, id, result: Ok(wrong) });
        assert!(state.preview.is_none());
        let Some(Outgoing::Preview { generation, .. }) = state.request_preview(id, 102.0) else {
            panic!("expected preview");
        };
        let frame = GuestPreview::from_rgba(id, 1, 1, &[1, 2, 3, 255]).unwrap();
        state.apply(Incoming::Preview { generation, id, result: Ok(frame.clone()) });
        assert_eq!(state.preview.as_ref().unwrap().rgb, [1, 2, 3]);
        assert!(!state.public_status_json().to_string().contains(&frame.rgb_base64));
        state.disconnect();
        assert!(state.preview.is_none());
        state.apply(Incoming::Preview { generation, id, result: Ok(frame) });
        assert!(state.preview.is_none());
    }

    #[test]
    fn refuses_cleartext_http_for_non_loopback_hosts_and_clears_token_on_disconnect() {
        let mut state = AppState::new("http://vm-host.example.com:8698".into());
        state.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
        assert!(state.request_connect().is_none());
        assert!(state.error.as_deref().unwrap().contains("https://"));

        // HTTPS remote host is accepted, and cancel_connect releases busy without dropping user inputs.
        state.server_input = "https://vm-host.example.com".into();
        let Some(Outgoing::Connect { generation, server, .. }) = state.request_connect() else {
            panic!("expected connect for https remote host");
        };
        assert!(state.busy);
        state.cancel_connect();
        assert!(!state.busy);
        assert_ne!(state.generation, generation);
        assert!(!state.token_input.is_empty());

        // Stale connect reply after cancel is ignored.
        let (report, machines, _) = sample_host(false);
        state.apply(Incoming::Connected { generation, server, result: Ok((report, machines)) });
        assert!(state.connected.is_none());

        // Disconnect clears the token from memory so changing hosts cannot submit it to another server.
        state.disconnect();
        assert!(state.token_input.is_empty());
    }

    #[test]
    fn covers_state_transitions_generation_guard_and_codecs() {
        let mut state = AppState::new("http://127.0.0.1:8698".into());
        assert_eq!(state.public_status_json()["connected"], false);

        state.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
        let Some(Outgoing::Connect { generation, server, .. }) = state.request_connect() else {
            panic!("expected connect");
        };
        // Busy guards reject concurrent requests.
        assert!(state.request_connect().is_none());
        assert!(state.request_status(MachineId::new_v4()).is_none());
        assert!(state.request_control(MachineId::new_v4(), RemoteControl::Pause, 1.0).is_none());

        // Connection failure clears connected host and records error.
        state.apply(Incoming::Connected { generation, server: server.clone(), result: Err("refused".into()) });
        assert!(state.connected.is_none());
        assert_eq!(state.error.as_deref(), Some("refused"));

        // Connect cleanly, then exercise status request, mismatch, error, control success/error, and disconnect.
        let (report, machines, id) = sample_host(true);
        let disk = machines[0].disk.clone();
        let Some(Outgoing::Connect { generation, .. }) = state.request_connect() else {
            panic!("expected connect");
        };
        state.apply(Incoming::Connected { generation, server, result: Ok((report, machines)) });

        // Reject control before fresh status exists.
        assert!(state.request_control(id, RemoteControl::Pause, 50.0).is_none());
        assert!(state.error.as_deref().unwrap().contains("Check current machine status"));

        let Some(Outgoing::CheckStatus { generation: status_gen, .. }) = state.request_status(id) else {
            panic!("expected status request");
        };
        state.apply(Incoming::Status {
            generation: status_gen,
            id,
            now_secs: 50.0,
            result: Ok(MachineStatus { id: MachineId::new_v4(), state: Some("running".into()), disk: disk.clone() }),
        });
        assert!(state.error.as_deref().unwrap().contains("different machine"));

        let Some(Outgoing::CheckStatus { generation: status_gen, .. }) = state.request_status(id) else {
            panic!("expected status request");
        };
        state.apply(Incoming::Status { generation: status_gen, id, now_secs: 50.0, result: Err("timeout".into()) });
        assert!(state.error.as_deref().unwrap().contains("timeout"));

        let Some(Outgoing::CheckStatus { generation: status_gen, .. }) = state.request_status(id) else {
            panic!("expected status request");
        };
        state.apply(Incoming::Status {
            generation: status_gen,
            id,
            now_secs: 50.0,
            result: Ok(MachineStatus { id, state: Some("running".into()), disk }),
        });
        assert!(state.connected.as_ref().unwrap().fresh_status(MachineId::new_v4(), 55.0).is_none());
        assert!(state.connected.as_ref().unwrap().fresh_status(id, 55.0).is_some());

        let Some(Outgoing::Control { generation: ctrl_gen, target_name, .. }) =
            state.request_control(id, RemoteControl::Pause, 55.0)
        else {
            panic!("expected control");
        };
        assert_eq!(target_name, "Lab VM");
        state.apply(Incoming::Controlled { generation: ctrl_gen, label: "Pause", target_name, result: Ok(()) });
        assert!(state.notice.as_deref().unwrap().contains("Pause requested"));

        state.apply(Incoming::Controlled {
            generation: ctrl_gen,
            label: "Shut down",
            target_name: "Lab VM".into(),
            result: Err("io".into()),
        });
        assert!(state.error.as_deref().unwrap().contains("not confirmed"));

        // Stale event after disconnect is ignored.
        state.disconnect();
        assert!(state.connected.is_none());
        assert!(!state.busy);
        state.apply(Incoming::Controlled {
            generation: ctrl_gen,
            label: "Pause",
            target_name: "Lab VM".into(),
            result: Ok(()),
        });
        assert!(state.notice.is_none());

        // Wire helpers & backend descriptions.
        let encoded = encode_request(Operation::Host {}).unwrap();
        assert!(encoded.contains("\"host\""));
        assert_eq!(decode_reply(br#"{"version":1,"result":{"Ok":{"ok":true}}}"#).unwrap()["ok"], true);
        assert!(decode_reply(br#"{"version":2,"result":{"Ok":null}}"#).unwrap_err().contains("version 2"));
        assert!(decode_reply(b"not json").is_err());

        assert_eq!(describe_backend(&BackendStatus::Available), "Available");
        assert_eq!(describe_backend(&BackendStatus::NativeReady), "Native ready");
        assert_eq!(describe_backend(&BackendStatus::Unavailable { reason: "no kvm".into() }), "Unavailable (no kvm)");
        assert_eq!(describe_backend(&BackendStatus::Planned), "Planned");
        assert_eq!(describe_backend(&BackendStatus::Unsupported), "Unsupported");
    }
}
