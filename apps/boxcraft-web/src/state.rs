//! Remote-server-only browser state machine for `boxcraft-web`.
//!
//! Browsers cannot access local hypervisors or disk images; this client only talks to an explicit,
//! authenticated `boxcraft-server web` endpoint over HTTP(S).
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
use boxcraft_model::{Machine, MachineId};
use boxcraft_remote::{
    BackendStatus, GuestPreview, HostReport, MachineStatus, Operation, PROTOCOL_VERSION, PairReply, PairRequest,
    RemoteControl, RemotePointerButton, Reply, Request, ServerUrl, available_controls, map_display_point,
    normalize_host_fingerprint, normalize_pairing_code, validate_remote_click, validate_remote_drag,
    validate_remote_key, validate_remote_scroll, validate_remote_text, verify_host_fingerprint,
};
use serde_json::Value;
use std::collections::VecDeque;
use zeroize::Zeroizing;

/// Status older than 15 seconds cannot authorize a remote power or start command.
pub const STATUS_MAX_AGE_SECS: f64 = 15.0;
/// Bounded polling interval for live guest screen updates when no frame request is in flight.
pub const LIVE_POLL_INTERVAL_SECS: f64 = 0.25;
/// Maximum queued input operations waiting for the server while a live console is armed.
pub const MAX_INPUT_QUEUE: usize = 16;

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
    pub host_fingerprint: Option<String>,
    pub pinned_fingerprint: Option<String>,
}

impl ConnectedHost {
    /// Expected fingerprint for every follow-up RPC on this connection: the explicitly pinned
    /// fingerprint when given, or the host fingerprint observed when connecting.
    pub fn expected_fingerprint(&self) -> Option<String> {
        self.pinned_fingerprint.clone().or_else(|| self.host_fingerprint.clone())
    }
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
    pub source_width: usize,
    pub source_height: usize,
    pub frame_hash: u64,
    pub rgb: Vec<u8>,
    pub texture: Option<egui::TextureHandle>,
}

impl PreviewFrame {
    pub fn map_point(&self, norm_x: f32, norm_y: f32) -> Option<(u16, u16)> {
        map_display_point(norm_x, norm_y, self.source_width, self.source_height)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteInput {
    Key { key: String, confirm: bool },
    TypeText { text: String },
    Click { x: u16, y: u16, button: RemotePointerButton, count: u8 },
    Drag { from_x: u16, from_y: u16, to_x: u16, to_y: u16 },
    Scroll { x: u16, y: u16, notches: i8 },
    ReleaseKeys,
}

impl RemoteInput {
    pub fn into_operation(self, id: MachineId) -> Operation {
        match self {
            Self::Key { key, confirm } => Operation::Key { id, key, confirm },
            Self::TypeText { text } => Operation::TypeText { id, text },
            Self::Click { x, y, button, count } => Operation::Click { id, x, y, button, count },
            Self::Drag { from_x, from_y, to_x, to_y } => Operation::Drag { id, from_x, from_y, to_x, to_y },
            Self::Scroll { x, y, notches } => Operation::Scroll { id, x, y, notches },
            Self::ReleaseKeys => Operation::ReleaseKeys { id },
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Key { key, .. } => validate_remote_key(key),
            Self::TypeText { text } => validate_remote_text(text),
            Self::Click { count, .. } => validate_remote_click(*count),
            Self::Drag { from_x, from_y, to_x, to_y } => validate_remote_drag(*from_x, *from_y, *to_x, *to_y),
            Self::Scroll { notches, .. } => validate_remote_scroll(*notches),
            Self::ReleaseKeys => Ok(()),
        }
    }
}

/// Maximum consecutive transient transport retries before stopping the live console.
pub const MAX_RECONNECT_ATTEMPTS: u8 = 6;
/// Initial delay before retrying a transiently interrupted live frame poll.
pub const RECONNECT_BASE_DELAY_SECS: f64 = 0.5;
/// Upper bound on the exponential backoff interval between live reconnect attempts.
pub const RECONNECT_MAX_DELAY_SECS: f64 = 8.0;

/// Compute the bounded exponential backoff delay in seconds for reconnect attempt `attempt` (1-based).
pub fn reconnect_backoff_secs(attempt: u8) -> f64 {
    let shift = i32::from(attempt.saturating_sub(1).min(8));
    (RECONNECT_BASE_DELAY_SECS * 2f64.powi(shift)).min(RECONNECT_MAX_DELAY_SECS)
}

/// Classify a non-200 HTTP response into a retryable transient transport error (`502`/`503`/`504`)
/// or a non-retryable RPC/auth error (`401`/`403`/`400`/`404`/`500`, etc.).
pub fn classify_http_status_error(status: u16, detail: String) -> RpcError {
    if matches!(status, 502..=504) { RpcError::Transport(detail) } else { RpcError::Other(detail) }
}

/// Maximum consecutive boot-wait retries while a freshly started guest has not drawn its first frame yet.
pub const MAX_BOOT_FRAME_RETRIES: u8 = 20;

pub struct LiveConsole {
    pub id: MachineId,
    pub session: u64,
    pub next_poll_at_secs: f64,
    pub in_flight: bool,
    pub boot_frame_retries: u8,
    pub reconnect_attempts: u8,
    pub reconnecting_reason: Option<String>,
    pub needs_release_on_reconnect: bool,
    pub can_accept_input: bool,
    pub input_armed: bool,
    pub input_in_flight: bool,
    pub pending_inputs: VecDeque<RemoteInput>,
    pub drag_origin: Option<(u16, u16)>,
    pub scroll_accum: f32,
    pub type_buffer: String,
    pub last_input_error: Option<String>,
}

pub enum Outgoing {
    Pair {
        generation: u64,
        server: ServerUrl,
        code: Zeroizing<String>,
        expected_fingerprint: String,
    },
    Connect {
        generation: u64,
        server: ServerUrl,
        token: Zeroizing<String>,
        pinned_fingerprint: Option<String>,
        expected_fingerprint: Option<String>,
    },
    CheckStatus {
        generation: u64,
        server: ServerUrl,
        token: Zeroizing<String>,
        expected_fingerprint: Option<String>,
        id: MachineId,
    },
    Preview {
        generation: u64,
        server: ServerUrl,
        token: Zeroizing<String>,
        expected_fingerprint: Option<String>,
        id: MachineId,
        if_none_match: Option<u64>,
        live_session: Option<u64>,
    },
    Input {
        generation: u64,
        server: ServerUrl,
        token: Zeroizing<String>,
        expected_fingerprint: Option<String>,
        id: MachineId,
        live_session: u64,
        input: RemoteInput,
    },
    Control {
        generation: u64,
        server: ServerUrl,
        token: Zeroizing<String>,
        expected_fingerprint: Option<String>,
        id: MachineId,
        target_name: String,
        control: RemoteControl,
    },
}

/// Distinguishes host identity verification failures and transient transport interruptions from
/// ordinary RPC or authorization errors.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RpcError {
    Identity(String),
    Transport(String),
    Other(String),
}

impl RpcError {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Identity(msg) | Self::Transport(msg) | Self::Other(msg) => msg,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<String> for RpcError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for RpcError {
    fn from(message: &str) -> Self {
        Self::Other(message.to_owned())
    }
}

pub enum Incoming {
    Paired {
        generation: u64,
        server: ServerUrl,
        expected_fingerprint: String,
        result: Result<PairReply, RpcError>,
    },
    Connected {
        generation: u64,
        server: ServerUrl,
        pinned_fingerprint: Option<String>,
        result: Result<(HostReport, Vec<Machine>, Option<String>), RpcError>,
    },
    Status {
        generation: u64,
        id: MachineId,
        now_secs: f64,
        result: Result<MachineStatus, RpcError>,
    },
    Preview {
        generation: u64,
        id: MachineId,
        live_session: Option<u64>,
        now_secs: f64,
        result: Result<GuestPreview, RpcError>,
    },
    Input {
        generation: u64,
        id: MachineId,
        live_session: u64,
        result: Result<(), RpcError>,
    },
    Controlled {
        generation: u64,
        label: &'static str,
        target_name: String,
        result: Result<(), RpcError>,
    },
}

pub struct AppState {
    pub server_input: String,
    pub token_input: Zeroizing<String>,
    pub fingerprint_input: String,
    pub pair_mode: bool,
    pub pair_code_input: Zeroizing<String>,
    pub connected: Option<ConnectedHost>,
    pub preview: Option<PreviewFrame>,
    pub live: Option<LiveConsole>,
    pub live_seq: u64,
    pub was_focused: bool,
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
            fingerprint_input: String::new(),
            pair_mode: false,
            pair_code_input: Zeroizing::new(String::new()),
            connected: None,
            preview: None,
            live: None,
            live_seq: 0,
            was_focused: true,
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
        self.live = None;
        self.token_input = Zeroizing::new(String::new());
        self.pair_code_input = Zeroizing::new(String::new());
        self.busy = false;
        self.error = None;
        self.notice = None;
    }

    /// Exchange a short-lived one-time pairing code + explicitly verified host fingerprint for a
    /// scoped, expiring bearer grant held in memory only.
    pub fn request_pair(&mut self) -> Option<Outgoing> {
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
        let expected_fingerprint = match normalize_host_fingerprint(&self.fingerprint_input) {
            Ok(fp) => fp,
            Err(_) => {
                self.error = Some(
                    "Enter the host fingerprint (sha256:...) printed by `boxcraft-server pair create` to verify host identity before pairing."
                        .into(),
                );
                return None;
            }
        };
        let normalized_code = match normalize_pairing_code(&self.pair_code_input) {
            Ok(code) => code,
            Err(error) => {
                self.error = Some(error.into());
                return None;
            }
        };
        self.generation = self.generation.wrapping_add(1);
        self.preview = None;
        self.live = None;
        self.busy = true;
        Some(Outgoing::Pair {
            generation: self.generation,
            server,
            code: Zeroizing::new(normalized_code),
            expected_fingerprint,
        })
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
        let pinned_fingerprint = if self.fingerprint_input.trim().is_empty() {
            None
        } else {
            match normalize_host_fingerprint(&self.fingerprint_input) {
                Ok(fp) => Some(fp),
                Err(error) => {
                    self.error = Some(error.into());
                    return None;
                }
            }
        };
        // Preserve the existing session's observed fingerprint during Refresh at the same URL
        // without promoting an unpinned session to explicitly verified.
        let expected_fingerprint = pinned_fingerprint.clone().or_else(|| {
            self.connected.as_ref().filter(|host| host.server == server).and_then(|host| host.host_fingerprint.clone())
        });
        self.generation = self.generation.wrapping_add(1);
        self.preview = None;
        self.live = None;
        self.busy = true;
        Some(Outgoing::Connect {
            generation: self.generation,
            server,
            token: Zeroizing::new(token.to_owned()),
            pinned_fingerprint,
            expected_fingerprint,
        })
    }

    pub fn request_status(&mut self, id: MachineId) -> Option<Outgoing> {
        if self.busy {
            return None;
        }
        let host = self.connected.as_mut()?;
        host.checked = None;
        let expected_fingerprint = host.expected_fingerprint();
        self.preview = None;
        self.live = None;
        self.error = None;
        self.notice = None;
        self.busy = true;
        Some(Outgoing::CheckStatus {
            generation: self.generation,
            server: host.server.clone(),
            token: Zeroizing::new(self.token_input.trim().to_owned()),
            expected_fingerprint,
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
        let expected_fingerprint = host.expected_fingerprint();
        self.error = None;
        self.notice = None;
        self.preview = None;
        self.live = None;
        self.busy = true;
        Some(Outgoing::Preview {
            generation: self.generation,
            server: host.server.clone(),
            token: Zeroizing::new(self.token_input.trim().to_owned()),
            expected_fingerprint,
            id,
            if_none_match: None,
            live_session: None,
        })
    }

    /// Start bounded live frame streaming for a running or paused machine. Guest input remains off
    /// until explicitly armed by the user.
    pub fn start_live(&mut self, id: MachineId, now_secs: f64) -> Option<Outgoing> {
        if self.busy {
            return None;
        }
        let host = self.connected.as_mut()?;
        let state = host.fresh_status(id, now_secs).and_then(|status| status.state.as_deref());
        if !host.report.operations.preview || !matches!(state, Some("running" | "paused")) {
            self.error = Some("Check current machine status and enable remote previews on the server first.".into());
            return None;
        }
        let can_accept_input = state == Some("running");
        let supports_conditional = host.report.operations.live_preview;
        host.selected = Some(id);
        let server = host.server.clone();
        let expected_fingerprint = host.expected_fingerprint();
        self.error = None;
        self.notice = None;
        self.preview = None;
        self.live_seq = self.live_seq.wrapping_add(1);
        let session = self.live_seq;
        self.live = Some(LiveConsole {
            id,
            session,
            next_poll_at_secs: now_secs,
            in_flight: true,
            boot_frame_retries: 0,
            reconnect_attempts: 0,
            reconnecting_reason: None,
            needs_release_on_reconnect: false,
            can_accept_input,
            input_armed: false,
            input_in_flight: false,
            pending_inputs: VecDeque::new(),
            drag_origin: None,
            scroll_accum: 0.0,
            type_buffer: String::new(),
            last_input_error: None,
        });
        Some(Outgoing::Preview {
            generation: self.generation,
            server,
            token: Zeroizing::new(self.token_input.trim().to_owned()),
            expected_fingerprint,
            id,
            if_none_match: supports_conditional.then_some(0),
            live_session: Some(session),
        })
    }

    /// Stop live frame streaming and emit a modifier/button release if guest input had been armed.
    pub fn stop_live(&mut self) -> Option<Outgoing> {
        let live = self.live.take()?;
        let host = self.connected.as_ref()?;
        if (live.input_armed || live.input_in_flight) && host.report.operations.input {
            Some(Outgoing::Input {
                generation: self.generation,
                server: host.server.clone(),
                token: Zeroizing::new(self.token_input.trim().to_owned()),
                expected_fingerprint: host.expected_fingerprint(),
                id: live.id,
                live_session: live.session,
                input: RemoteInput::ReleaseKeys,
            })
        } else {
            None
        }
    }

    /// Explicitly arm or disarm guest input for the active live console. Disarming clears any queued
    /// input and schedules a key/button release on the guest.
    pub fn set_input_armed(&mut self, armed: bool) -> Option<Outgoing> {
        let host = self.connected.as_ref()?;
        if !host.report.operations.interactive_console {
            return None;
        }
        let server = host.server.clone();
        let expected_fingerprint = host.expected_fingerprint();
        let live = self.live.as_mut()?;
        if armed {
            if !live.can_accept_input {
                live.last_input_error =
                    Some("Guest input requires a running machine. Resume and check status first.".into());
                return None;
            }
            if live.reconnecting_reason.is_some() {
                live.last_input_error = Some("Wait for the live console to reconnect before enabling input.".into());
                return None;
            }
            live.input_armed = true;
            live.last_input_error = None;
            // Keys an interrupted request left held are released before any new input.
            let release = std::mem::take(&mut live.needs_release_on_reconnect);
            return if release { self.queue_input(RemoteInput::ReleaseKeys) } else { None };
        }
        if !live.input_armed {
            return None;
        }
        live.input_armed = false;
        live.drag_origin = None;
        live.pending_inputs.clear();
        if live.input_in_flight {
            live.pending_inputs.push_back(RemoteInput::ReleaseKeys);
            None
        } else {
            live.input_in_flight = true;
            Some(Outgoing::Input {
                generation: self.generation,
                server,
                token: Zeroizing::new(self.token_input.trim().to_owned()),
                expected_fingerprint,
                id: live.id,
                live_session: live.session,
                input: RemoteInput::ReleaseKeys,
            })
        }
    }

    /// Disarm guest input and release held modifiers whenever the browser window loses focus.
    pub fn on_window_focus_lost(&mut self) -> Option<Outgoing> {
        if !self.live.as_ref().is_some_and(|live| live.input_armed) {
            return None;
        }
        self.notice = Some("Guest input paused because the browser window lost focus.".into());
        self.set_input_armed(false)
    }

    /// Queue one bounded input event for the active live console.
    pub fn queue_input(&mut self, input: RemoteInput) -> Option<Outgoing> {
        let host = self.connected.as_ref()?;
        if !host.report.operations.input {
            return None;
        }
        let server = host.server.clone();
        let expected_fingerprint = host.expected_fingerprint();
        let live = self.live.as_mut()?;
        let is_release = matches!(input, RemoteInput::ReleaseKeys);
        if !is_release && !live.input_armed {
            return None;
        }
        if let Err(error) = input.validate() {
            live.last_input_error = Some(error.into());
            return None;
        }
        if live.input_in_flight {
            // A release is always admitted, or a full queue would leave keys held in the guest. One at the end is enough.
            if is_release && live.pending_inputs.back() == Some(&RemoteInput::ReleaseKeys) {
                return None;
            }
            if !is_release && live.pending_inputs.len() >= MAX_INPUT_QUEUE {
                live.last_input_error = Some("Input queue is full; waiting for the server.".into());
                return None;
            }
            live.pending_inputs.push_back(input);
            return None;
        }
        live.input_in_flight = true;
        live.last_input_error = None;
        Some(Outgoing::Input {
            generation: self.generation,
            server,
            token: Zeroizing::new(self.token_input.trim().to_owned()),
            expected_fingerprint,
            id: live.id,
            live_session: live.session,
            input,
        })
    }

    /// Queue the live console's `type_buffer`, clearing it only when validated and admitted.
    pub fn submit_type_buffer(&mut self) -> Option<Outgoing> {
        let text = self.live.as_ref()?.type_buffer.clone();
        if text.is_empty() {
            return None;
        }
        let prev_len = self.live.as_ref().map_or(0, |l| l.pending_inputs.len());
        let was_in_flight = self.live.as_ref().is_some_and(|l| l.input_in_flight);
        let out = self.queue_input(RemoteInput::TypeText { text });
        let admitted =
            out.is_some() || (was_in_flight && self.live.as_ref().is_some_and(|l| l.pending_inputs.len() > prev_len));
        if admitted && let Some(live) = self.live.as_mut() {
            live.type_buffer.clear();
        }
        out
    }

    /// Immediately trigger a reconnect frame poll while waiting on exponential backoff.
    pub fn retry_live_now(&mut self, now_secs: f64) -> Option<Outgoing> {
        {
            let live = self.live.as_mut()?;
            if live.in_flight || live.reconnecting_reason.is_none() {
                return None;
            }
            live.next_poll_at_secs = now_secs;
        }
        self.tick_live(now_secs)
    }

    /// Poll the next live screen frame when the interval has elapsed and no frame request is in flight.
    pub fn tick_live(&mut self, now_secs: f64) -> Option<Outgoing> {
        if self.busy {
            return None;
        }
        let host = self.connected.as_ref()?;
        if !host.report.operations.preview {
            return None;
        }
        let supports_conditional = host.report.operations.live_preview;
        let live = self.live.as_mut()?;
        if live.in_flight || now_secs < live.next_poll_at_secs {
            return None;
        }
        live.in_flight = true;
        let if_none_match = if supports_conditional {
            Some(self.preview.as_ref().filter(|frame| frame.id == live.id).map_or(0, |frame| frame.frame_hash))
        } else {
            None
        };
        let expected_fingerprint = host.expected_fingerprint();
        Some(Outgoing::Preview {
            generation: self.generation,
            server: host.server.clone(),
            token: Zeroizing::new(self.token_input.trim().to_owned()),
            expected_fingerprint,
            id: live.id,
            if_none_match,
            live_session: Some(live.session),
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
        let expected_fingerprint = host.expected_fingerprint();
        // Invalidate cached status immediately so a lost reply can never enable a duplicate mutation.
        host.checked = None;
        self.preview = None;
        self.live = None;
        self.error = None;
        self.notice = None;
        self.busy = true;
        Some(Outgoing::Control {
            generation: self.generation,
            server: host.server.clone(),
            token: Zeroizing::new(self.token_input.trim().to_owned()),
            expected_fingerprint,
            id,
            target_name,
            control,
        })
    }

    fn invalidate_for_identity_failure(&mut self, error: String) {
        self.generation = self.generation.wrapping_add(1);
        self.connected = None;
        self.preview = None;
        self.live = None;
        self.busy = false;
        self.notice = None;
        self.error = Some(error);
    }

    fn finish_live_frame(&mut self, now_secs: f64) -> Option<Outgoing> {
        let mut reconnected = false;
        let mut should_release = false;
        if let Some(live) = self.live.as_mut() {
            live.in_flight = false;
            live.boot_frame_retries = 0;
            live.next_poll_at_secs = now_secs + LIVE_POLL_INTERVAL_SECS;
            if live.reconnect_attempts > 0 || live.reconnecting_reason.is_some() {
                live.reconnect_attempts = 0;
                live.reconnecting_reason = None;
                reconnected = true;
            }
            // Also without a reconnect: an input request can fail while the frames keep arriving.
            should_release = std::mem::take(&mut live.needs_release_on_reconnect);
        }
        if reconnected {
            self.notice =
                Some("Live console reconnected. Re-enable guest input to send keyboard or pointer events.".into());
        } else if should_release {
            self.notice = Some(
                "Guest input was interrupted, so held keys are being released. Re-enable guest input to continue."
                    .into(),
            );
        }
        if should_release { self.queue_input(RemoteInput::ReleaseKeys) } else { None }
    }

    pub fn apply(&mut self, event: Incoming) -> Option<Outgoing> {
        let event_gen = match &event {
            Incoming::Paired { generation, .. }
            | Incoming::Connected { generation, .. }
            | Incoming::Status { generation, .. }
            | Incoming::Preview { generation, .. }
            | Incoming::Input { generation, .. }
            | Incoming::Controlled { generation, .. } => *generation,
        };
        if event_gen != self.generation {
            return None;
        }
        match event {
            Incoming::Paired { server, expected_fingerprint, result, .. } => {
                self.busy = false;
                match result {
                    Ok(reply) => {
                        if reply.version != PROTOCOL_VERSION {
                            self.error = Some(format!("Unsupported server protocol version {}", reply.version));
                            return None;
                        }
                        if verify_host_fingerprint(Some(&expected_fingerprint), Some(&reply.host_fingerprint)).is_err()
                        {
                            self.invalidate_for_identity_failure(
                                "Host fingerprint in pairing reply did not match the expected fingerprint.".into(),
                            );
                            return None;
                        }
                        self.server_input = server.base_url();
                        self.fingerprint_input = reply.host_fingerprint;
                        self.token_input = Zeroizing::new(reply.token);
                        self.pair_code_input = Zeroizing::new(String::new());
                        self.pair_mode = false;
                        let mut scopes = Vec::new();
                        if reply.preview {
                            scopes.push("preview");
                        }
                        if reply.input {
                            scopes.push("input");
                        }
                        if reply.power {
                            scopes.push("power");
                        }
                        let scope_desc = if scopes.is_empty() { "read-only".to_owned() } else { scopes.join(", ") };
                        let out = self.request_connect();
                        self.notice = Some(format!("Paired as '{}' ({scope_desc}). Connecting…", reply.label));
                        return out;
                    }
                    Err(RpcError::Identity(error)) => self.invalidate_for_identity_failure(error),
                    Err(RpcError::Transport(error) | RpcError::Other(error)) => {
                        self.error = Some(format!("Pairing failed: {error}"));
                    }
                }
                None
            }
            Incoming::Connected { server, pinned_fingerprint, result, .. } => {
                self.busy = false;
                match result {
                    Ok((report, machines, host_fingerprint)) => {
                        let selected = machines.first().map(|m| m.id);
                        self.connected = Some(ConnectedHost {
                            server,
                            report,
                            machines,
                            selected,
                            checked: None,
                            host_fingerprint,
                            pinned_fingerprint,
                        });
                        self.error = None;
                        self.notice = None;
                    }
                    Err(RpcError::Identity(error)) => self.invalidate_for_identity_failure(error),
                    Err(RpcError::Transport(error) | RpcError::Other(error)) => {
                        self.connected = None;
                        self.error = Some(error);
                    }
                }
                None
            }
            Incoming::Status { id, now_secs, result, .. } => {
                self.busy = false;
                match result {
                    Ok(status) => {
                        if status.id != id {
                            self.error = Some("Server returned status for a different machine.".into());
                        } else if let Some(host) = &mut self.connected {
                            host.checked = Some(CheckedStatus { status, checked_at_secs: now_secs });
                        }
                    }
                    Err(RpcError::Identity(error)) => self.invalidate_for_identity_failure(error),
                    Err(RpcError::Transport(error) | RpcError::Other(error)) => {
                        self.error = Some(format!("Status check failed: {error}"))
                    }
                }
                None
            }
            Incoming::Preview { id, live_session: Some(session), now_secs, result, .. } => {
                let valid = self.live.as_ref().is_some_and(|live| live.id == id && live.session == session)
                    && self
                        .connected
                        .as_ref()
                        .is_some_and(|host| host.selected == Some(id) && host.report.operations.preview);
                if !valid {
                    return None;
                }
                match result {
                    Ok(frame) if frame.id != id => {
                        let release = self.stop_live();
                        self.preview = None;
                        self.error =
                            Some("Live console stopped: server returned a frame for a different machine.".into());
                        return release;
                    }
                    Ok(frame) if frame.unchanged => {
                        return self.finish_live_frame(now_secs);
                    }
                    Ok(frame) => match frame.rgb() {
                        Ok(rgb) => {
                            self.preview = Some(PreviewFrame {
                                id,
                                width: frame.width,
                                height: frame.height,
                                source_width: frame.source_width.unwrap_or(frame.width),
                                source_height: frame.source_height.unwrap_or(frame.height),
                                frame_hash: frame.frame_hash,
                                rgb,
                                texture: None,
                            });
                            return self.finish_live_frame(now_secs);
                        }
                        Err(error) => {
                            let release = self.stop_live();
                            self.preview = None;
                            self.error = Some(format!("Live console stopped: {error}"));
                            return release;
                        }
                    },
                    Err(RpcError::Identity(error)) => {
                        self.invalidate_for_identity_failure(error);
                        return None;
                    }
                    Err(RpcError::Transport(error)) => {
                        let exhausted =
                            self.live.as_ref().is_none_or(|live| live.reconnect_attempts >= MAX_RECONNECT_ATTEMPTS);
                        if exhausted {
                            self.live = None;
                            self.error = Some(format!(
                                "Live console disconnected after {MAX_RECONNECT_ATTEMPTS} reconnect attempts: {error}"
                            ));
                            return None;
                        }
                        if let Some(live) = self.live.as_mut() {
                            live.needs_release_on_reconnect |= live.input_armed || live.input_in_flight;
                            live.input_armed = false;
                            live.drag_origin = None;
                            live.pending_inputs.clear();
                            live.in_flight = false;
                            live.reconnect_attempts = live.reconnect_attempts.saturating_add(1);
                            live.next_poll_at_secs = now_secs + reconnect_backoff_secs(live.reconnect_attempts);
                            live.reconnecting_reason = Some(error);
                        }
                    }
                    Err(RpcError::Other(error))
                        if self.preview.is_none()
                            && error.contains("not drawn a picture yet")
                            && self
                                .live
                                .as_ref()
                                .is_some_and(|live| live.boot_frame_retries < MAX_BOOT_FRAME_RETRIES) =>
                    {
                        if let Some(live) = self.live.as_mut() {
                            live.in_flight = false;
                            live.boot_frame_retries = live.boot_frame_retries.saturating_add(1);
                            live.next_poll_at_secs = now_secs + LIVE_POLL_INTERVAL_SECS;
                        }
                    }
                    Err(RpcError::Other(error)) => {
                        let release = self.stop_live();
                        self.error = Some(format!("Live console stopped: {error}"));
                        return release;
                    }
                }
                None
            }
            Incoming::Preview { id, live_session: None, result, .. } => {
                self.busy = false;
                if let Err(RpcError::Identity(error)) = result {
                    self.invalidate_for_identity_failure(error);
                    return None;
                }
                match result.map_err(|err| err.as_str().to_owned()).and_then(|frame| {
                    if frame.id != id {
                        return Err("Server returned a preview for a different machine.".into());
                    }
                    let rgb = frame.rgb()?;
                    Ok(PreviewFrame {
                        id,
                        width: frame.width,
                        height: frame.height,
                        source_width: frame.source_width.unwrap_or(frame.width),
                        source_height: frame.source_height.unwrap_or(frame.height),
                        frame_hash: frame.frame_hash,
                        rgb,
                        texture: None,
                    })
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
                }
                None
            }
            Incoming::Input { id, live_session, result, .. } => {
                if let Err(RpcError::Identity(error)) = result {
                    self.invalidate_for_identity_failure(error);
                    return None;
                }
                let (server, expected_fingerprint) =
                    self.connected.as_ref().map(|host| (host.server.clone(), host.expected_fingerprint()))?;
                // The same machine's console can be stopped and opened again before an answer arrives.
                let live = self.live.as_mut().filter(|live| live.id == id && live.session == live_session)?;
                live.input_in_flight = false;
                match result {
                    Ok(()) => live.last_input_error = None,
                    Err(RpcError::Transport(error)) => {
                        live.input_armed = false;
                        live.drag_origin = None;
                        live.pending_inputs.clear();
                        live.needs_release_on_reconnect = true;
                        live.last_input_error = Some(format!(
                            "Connection interrupted while sending input: {error}. Re-enable input once reconnected."
                        ));
                    }
                    Err(RpcError::Other(error)) => live.last_input_error = Some(format!("Guest input failed: {error}")),
                    Err(RpcError::Identity(_)) => unreachable!(),
                }
                if let Some(next) = live.pending_inputs.pop_front() {
                    live.input_in_flight = true;
                    Some(Outgoing::Input {
                        generation: self.generation,
                        server,
                        token: Zeroizing::new(self.token_input.trim().to_owned()),
                        expected_fingerprint,
                        id,
                        live_session,
                        input: next,
                    })
                } else {
                    None
                }
            }
            Incoming::Controlled { label, target_name, result, .. } => {
                self.busy = false;
                match result {
                    Ok(()) => {
                        self.notice = Some(format!("{label} requested for {target_name}. Check status to confirm."));
                    }
                    Err(RpcError::Identity(error)) => self.invalidate_for_identity_failure(error),
                    Err(RpcError::Transport(error) | RpcError::Other(error)) => {
                        self.error = Some(format!(
                            "{label} was not confirmed for {target_name}: {error}. Check status before trying again."
                        ));
                    }
                }
                None
            }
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
                "host_fingerprint": host.host_fingerprint,
                "fingerprint_verified": host.pinned_fingerprint.is_some(),
                "machine_count": host.machines.len(),
                "live_console": self.live.is_some(),
                "reconnecting": self.live.as_ref().is_some_and(|live| live.reconnecting_reason.is_some()),
                "input_armed": self.live.as_ref().is_some_and(|live| live.input_armed),
                "busy": self.busy,
            }),
            None => serde_json::json!({
                "mode": "remote-web",
                "connected": false,
                "live_console": false,
                "reconnecting": false,
                "input_armed": false,
                "busy": self.busy,
            }),
        }
    }
}

/// Verify `X-BoxCraft-Host-Fingerprint` on an HTTP RPC response before inspecting status codes.
///
/// - Any response (200 or non-200) carrying a fingerprint header is verified strictly.
/// - HTTP 200 responses must satisfy any expected fingerprint even when the header is absent.
/// - Non-200 error responses without a header (such as unauthenticated 401 replies from
///   `boxcraft-server`) pass through to normal HTTP error reporting without weakening checks
///   when a header is present.
pub fn verify_http_response_fingerprint(
    status: u16,
    expected_fingerprint: Option<&str>,
    observed_header: Option<&str>,
) -> Result<Option<String>, RpcError> {
    if status == 200 || observed_header.is_some() {
        verify_host_fingerprint(expected_fingerprint, observed_header).map_err(RpcError::Identity)
    } else {
        Ok(None)
    }
}

/// Map an `egui::Key` and modifiers to the BoxCraft guest key grammar.
///
/// Plain printable characters without `Ctrl` or `Alt` return `None` because `egui::Event::Text`
/// carries them through `TypeText` without duplicating keystrokes. `Ctrl+Alt+Delete` also returns
/// `None` so browser keyboard capture never triggers an unconfirmed guest reset.
pub fn egui_key_to_guest_key(key: egui::Key, modifiers: egui::Modifiers) -> Option<String> {
    use egui::Key;
    if modifiers.mac_cmd {
        return None;
    }
    if modifiers.ctrl && modifiers.alt && key == Key::Delete {
        return None;
    }
    let special = match key {
        Key::Enter => Some("enter"),
        Key::Escape => Some("esc"),
        Key::Tab => Some("tab"),
        Key::Backspace => Some("backspace"),
        Key::Delete => Some("delete"),
        Key::Insert => Some("insert"),
        Key::Home => Some("home"),
        Key::End => Some("end"),
        Key::PageUp => Some("page-up"),
        Key::PageDown => Some("page-down"),
        Key::ArrowUp => Some("up"),
        Key::ArrowDown => Some("down"),
        Key::ArrowLeft => Some("left"),
        Key::ArrowRight => Some("right"),
        Key::F1 => Some("f1"),
        Key::F2 => Some("f2"),
        Key::F3 => Some("f3"),
        Key::F4 => Some("f4"),
        Key::F5 => Some("f5"),
        Key::F6 => Some("f6"),
        Key::F7 => Some("f7"),
        Key::F8 => Some("f8"),
        Key::F9 => Some("f9"),
        Key::F10 => Some("f10"),
        Key::F11 => Some("f11"),
        Key::F12 => Some("f12"),
        _ => None,
    };
    let chord_char = if modifiers.ctrl || modifiers.alt {
        match key {
            Key::Space => Some("space"),
            Key::A => Some("a"),
            Key::B => Some("b"),
            Key::C => Some("c"),
            Key::D => Some("d"),
            Key::E => Some("e"),
            Key::F => Some("f"),
            Key::G => Some("g"),
            Key::H => Some("h"),
            Key::I => Some("i"),
            Key::J => Some("j"),
            Key::K => Some("k"),
            Key::L => Some("l"),
            Key::M => Some("m"),
            Key::N => Some("n"),
            Key::O => Some("o"),
            Key::P => Some("p"),
            Key::Q => Some("q"),
            Key::R => Some("r"),
            Key::S => Some("s"),
            Key::T => Some("t"),
            Key::U => Some("u"),
            Key::V => Some("v"),
            Key::W => Some("w"),
            Key::X => Some("x"),
            Key::Y => Some("y"),
            Key::Z => Some("z"),
            Key::Num0 => Some("0"),
            Key::Num1 => Some("1"),
            Key::Num2 => Some("2"),
            Key::Num3 => Some("3"),
            Key::Num4 => Some("4"),
            Key::Num5 => Some("5"),
            Key::Num6 => Some("6"),
            Key::Num7 => Some("7"),
            Key::Num8 => Some("8"),
            Key::Num9 => Some("9"),
            Key::Minus => Some("-"),
            Key::Equals => Some("="),
            Key::OpenBracket => Some("["),
            Key::CloseBracket => Some("]"),
            Key::Backslash => Some("\\"),
            Key::Semicolon => Some(";"),
            Key::Quote => Some("'"),
            Key::Comma => Some(","),
            Key::Period => Some("."),
            Key::Slash => Some("/"),
            Key::Backtick => Some("`"),
            _ => None,
        }
    } else {
        None
    };
    let name = special.or(chord_char)?;
    let mut parts = Vec::with_capacity(4);
    if modifiers.ctrl {
        parts.push("ctrl");
    }
    if modifiers.alt {
        parts.push("alt");
    }
    if modifiers.shift {
        parts.push("shift");
    }
    parts.push(name);
    Some(parts.join("+"))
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

pub fn encode_pair_request(code: String, expected_fingerprint: String) -> Result<String, String> {
    serde_json::to_string(&PairRequest::new(code, expected_fingerprint))
        .map_err(|error| format!("Failed to encode pairing request: {error}"))
}

pub fn decode_pair_reply(bytes: &[u8]) -> Result<PairReply, String> {
    if bytes.len() >= boxcraft_remote::MAX_REPLY {
        return Err("Server pairing reply exceeds the protocol size limit.".into());
    }
    let reply: PairReply =
        serde_json::from_slice(bytes).map_err(|error| format!("Invalid server pairing reply: {error}"))?;
    if reply.version != PROTOCOL_VERSION {
        return Err(format!("Unsupported server protocol version {}", reply.version));
    }
    Ok(reply)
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
            operations: Capabilities { managed_state: true, start_from_disk: power, power, ..Capabilities::default() },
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
        // Malformed optional fingerprint is rejected before sending any network request.
        state.fingerprint_input = "not-a-valid-fingerprint".into();
        assert!(state.request_connect().is_none());
        assert!(state.error.as_deref().unwrap().contains("sha256:"));

        let fp = format!("sha256:{}", "ab".repeat(32));
        state.fingerprint_input = format!("  SHA256:{} ", "AB".repeat(32));
        let outgoing = state.request_connect().unwrap();
        let Outgoing::Connect { generation, server, expected_fingerprint, .. } = outgoing else {
            panic!("expected connect");
        };
        assert_eq!(expected_fingerprint.as_deref(), Some(fp.as_str()));
        let (report, machines, id) = sample_host(true);
        state.apply(Incoming::Connected {
            generation,
            server,
            pinned_fingerprint: expected_fingerprint,
            result: Ok((report, machines, Some(fp.clone()))),
        });
        let public = state.public_status_json();
        assert_eq!(public["host_fingerprint"], fp);
        assert_eq!(public["fingerprint_verified"], true);
        let public_str = public.to_string();
        assert!(public_str.contains("remote-web"));
        assert!(!public_str.contains("secret-token-value"));

        // Follow-up RPCs continue enforcing the verified host fingerprint.
        let Some(Outgoing::CheckStatus { expected_fingerprint: status_fp, .. }) = state.request_status(id) else {
            panic!("expected status");
        };
        assert_eq!(status_fp.as_deref(), Some(fp.as_str()));

        // An identity mismatch on any follow-up RPC invalidates the session, clears verified status,
        // and preserves the user's configured fingerprint input so they must explicitly reconnect.
        state.apply(Incoming::Status {
            generation,
            id,
            now_secs: 10.0,
            result: Err(RpcError::Identity("Remote host fingerprint mismatch".into())),
        });
        assert!(state.connected.is_none());
        assert_eq!(state.public_status_json()["connected"], false);
        assert!(state.error.as_deref().unwrap().contains("mismatch"));
        assert!(!state.fingerprint_input.is_empty());
    }

    #[test]
    fn refresh_preserves_observed_fingerprint_without_marking_verified_and_identity_mismatch_stops_input_queue() {
        let mut state = AppState::new("https://vm-host.example.com".into());
        state.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
        let observed_fp = format!("sha256:{}", "ef".repeat(32));

        // Initial unpinned connect observes a fingerprint; Refresh at the same URL must check
        // against that observed fingerprint while keeping pinned_fingerprint None.
        let Some(Outgoing::Connect { generation, server, pinned_fingerprint, expected_fingerprint, .. }) =
            state.request_connect()
        else {
            panic!("expected connect");
        };
        assert_eq!(pinned_fingerprint, None);
        assert_eq!(expected_fingerprint, None);
        let (mut report, machines, id) = sample_host(true);
        report.operations.preview = true;
        report.operations.live_preview = true;
        report.operations.input = true;
        report.operations.interactive_console = true;
        let disk = machines[0].disk.clone();
        state.apply(Incoming::Connected {
            generation,
            server: server.clone(),
            pinned_fingerprint,
            result: Ok((report.clone(), machines.clone(), Some(observed_fp.clone()))),
        });
        assert_eq!(state.public_status_json()["fingerprint_verified"], false);

        let Some(Outgoing::Connect {
            generation: refresh_gen,
            pinned_fingerprint: refresh_pin,
            expected_fingerprint: refresh_expected,
            ..
        }) = state.request_connect()
        else {
            panic!("expected refresh connect");
        };
        assert_eq!(refresh_pin, None, "refresh must not promote an unpinned session to verified");
        assert_eq!(
            refresh_expected.as_deref(),
            Some(observed_fp.as_str()),
            "refresh must enforce the session's observed fingerprint"
        );
        state.apply(Incoming::Connected {
            generation: refresh_gen,
            server,
            pinned_fingerprint: refresh_pin,
            result: Ok((report, machines, Some(observed_fp))),
        });
        assert_eq!(state.public_status_json()["fingerprint_verified"], false);

        // Start live console, arm input, and queue two inputs.
        state.connected.as_mut().unwrap().checked = Some(CheckedStatus {
            status: MachineStatus { id, state: Some("running".into()), disk },
            checked_at_secs: 100.0,
        });
        let Some(Outgoing::Preview { generation: live_gen, .. }) = state.start_live(id, 101.0) else {
            panic!("expected live preview");
        };
        assert!(state.set_input_armed(true).is_none());
        assert!(state.queue_input(RemoteInput::Key { key: "a".into(), confirm: false }).is_some());
        assert!(state.queue_input(RemoteInput::Key { key: "b".into(), confirm: false }).is_none());
        assert!(state.queue_input(RemoteInput::Key { key: "c".into(), confirm: false }).is_none());

        // Ordinary non-identity input failure still drains the next queued input.
        let next = state.apply(Incoming::Input {
            generation: live_gen,
            id,
            live_session: state.live.as_ref().unwrap().session,
            result: Err(RpcError::Other("transient timeout".into())),
        });
        assert!(matches!(next, Some(Outgoing::Input { input: RemoteInput::Key { key, .. }, .. }) if key == "b"));

        // Identity mismatch on input must halt draining, disarm input, and invalidate the connection.
        let halted = state.apply(Incoming::Input {
            generation: live_gen,
            id,
            live_session: state.live.as_ref().unwrap().session,
            result: Err(RpcError::Identity("Remote host fingerprint mismatch".into())),
        });
        assert!(halted.is_none(), "must never send remaining queued inputs after identity mismatch");
        assert!(state.connected.is_none());
        assert!(state.live.is_none());
        assert_eq!(state.public_status_json()["connected"], false);
        assert!(state.error.as_deref().unwrap().contains("mismatch"));

        // Verify HTTP response fingerprint helper across 200 and non-200 responses.
        let fp_a = format!("sha256:{}", "11".repeat(32));
        let fp_b = format!("sha256:{}", "22".repeat(32));
        assert_eq!(verify_http_response_fingerprint(200, Some(&fp_a), Some(&fp_a)).unwrap(), Some(fp_a.clone()));
        assert!(matches!(verify_http_response_fingerprint(200, Some(&fp_a), None), Err(RpcError::Identity(_))));
        assert!(matches!(verify_http_response_fingerprint(401, Some(&fp_a), Some(&fp_b)), Err(RpcError::Identity(_))));
        assert!(matches!(verify_http_response_fingerprint(500, None, Some("bad")), Err(RpcError::Identity(_))));
        assert_eq!(verify_http_response_fingerprint(401, Some(&fp_a), None).unwrap(), None);
        assert_eq!(verify_http_response_fingerprint(401, Some(&fp_a), Some(&fp_a)).unwrap(), Some(fp_a));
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
            host_fingerprint: None,
            pinned_fingerprint: None,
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
                host_fingerprint: None,
                pinned_fingerprint: None,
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
            host_fingerprint: None,
            pinned_fingerprint: None,
        });
        assert!(state.request_preview(id, 101.0).is_none());
        report.operations.preview = true;
        state.connected.as_mut().unwrap().report = report;
        assert!(state.request_preview(id, 116.0).is_none());
        let Some(Outgoing::Preview { generation, .. }) = state.request_preview(id, 101.0) else {
            panic!("expected preview");
        };
        let wrong = GuestPreview::from_rgba(MachineId::new_v4(), 1, 1, &[1, 2, 3, 255]).unwrap();
        state.apply(Incoming::Preview { generation, id, live_session: None, now_secs: 101.5, result: Ok(wrong) });
        assert!(state.preview.is_none());
        let Some(Outgoing::Preview { generation, .. }) = state.request_preview(id, 102.0) else {
            panic!("expected preview");
        };
        let frame = GuestPreview::from_rgba(id, 1, 1, &[1, 2, 3, 255]).unwrap();
        state.apply(Incoming::Preview {
            generation,
            id,
            live_session: None,
            now_secs: 102.5,
            result: Ok(frame.clone()),
        });
        assert_eq!(state.preview.as_ref().unwrap().rgb, [1, 2, 3]);
        assert!(!state.public_status_json().to_string().contains(&frame.rgb_base64));
        state.disconnect();
        assert!(state.preview.is_none());
        state.apply(Incoming::Preview { generation, id, live_session: None, now_secs: 103.0, result: Ok(frame) });
        assert!(state.preview.is_none());
    }

    #[test]
    fn live_console_polls_deduplicated_frames_gates_input_and_releases_keys_on_blur() {
        let mut state = AppState::new("https://vm-host.example.com".into());
        state.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
        let (mut report, machines, id) = sample_host(false);
        report.operations.preview = true;
        report.operations.live_preview = true;
        report.operations.input = true;
        report.operations.interactive_console = true;
        let disk = machines[0].disk.clone();
        state.connected = Some(ConnectedHost {
            server: ServerUrl::parse("https://vm-host.example.com").unwrap(),
            report,
            machines,
            selected: Some(id),
            checked: Some(CheckedStatus {
                status: MachineStatus { id, state: Some("running".into()), disk },
                checked_at_secs: 100.0,
            }),
            host_fingerprint: Some(format!("sha256:{}", "cd".repeat(32))),
            pinned_fingerprint: None,
        });

        let Some(Outgoing::Preview { generation, if_none_match, live_session: Some(session), .. }) =
            state.start_live(id, 101.0)
        else {
            panic!("expected initial live frame");
        };
        assert_eq!(if_none_match, Some(0));
        assert!(!state.live.as_ref().unwrap().input_armed, "input must start disarmed");
        assert!(state.queue_input(RemoteInput::Key { key: "enter".into(), confirm: false }).is_none());

        // A freshly started Apple VM may not have rendered its first frame yet; stay in live mode and retry.
        state.apply(Incoming::Preview {
            generation,
            id,
            live_session: Some(session),
            now_secs: 101.05,
            result: Err("The guest has not drawn a picture yet.".into()),
        });
        assert!(state.live.is_some() && state.error.is_none());
        assert_eq!(state.live.as_ref().unwrap().boot_frame_retries, 1);

        // Stale reply from a different live_session never stops the active live console.
        state.apply(Incoming::Preview {
            generation,
            id,
            live_session: Some(session.wrapping_sub(1)),
            now_secs: 101.06,
            result: Err("stale".into()),
        });
        assert!(state.live.is_some() && state.error.is_none());

        // Deliver first frame, then verify next poll passes frame_hash and handles unchanged replies.
        let frame = GuestPreview::from_rgba_if_changed(id, 1024, 768, &vec![42; 1024 * 768 * 4], Some(0)).unwrap();
        let hash = frame.frame_hash;
        state.apply(Incoming::Preview {
            generation,
            id,
            live_session: Some(session),
            now_secs: 101.1,
            result: Ok(frame),
        });
        assert_eq!(state.preview.as_ref().unwrap().source_width, 1024);
        assert!(state.tick_live(101.2).is_none());
        let Some(Outgoing::Preview { if_none_match, .. }) = state.tick_live(101.4) else {
            panic!("expected deduplicated poll");
        };
        assert_eq!(if_none_match, Some(hash));
        let unchanged =
            GuestPreview::from_rgba_if_changed(id, 1024, 768, &vec![42; 1024 * 768 * 4], Some(hash)).unwrap();
        assert!(unchanged.unchanged);
        state.apply(Incoming::Preview {
            generation,
            id,
            live_session: Some(session),
            now_secs: 101.5,
            result: Ok(unchanged),
        });
        assert!(state.preview.is_some());

        // Arm input, verify invalid type_buffer is preserved, send two inputs, verify blur key-up recovery.
        assert!(state.set_input_armed(true).is_none());
        assert!(state.live.as_ref().unwrap().input_armed);
        state.live.as_mut().unwrap().type_buffer = "a".repeat(300);
        assert!(state.submit_type_buffer().is_none());
        assert_eq!(state.live.as_ref().unwrap().type_buffer.len(), 300, "invalid text must not be cleared");
        state.live.as_mut().unwrap().type_buffer = "ok".into();
        assert!(matches!(
            state.submit_type_buffer(),
            Some(Outgoing::Input { input: RemoteInput::TypeText { .. }, .. })
        ));
        assert!(state.live.as_ref().unwrap().type_buffer.is_empty());
        assert!(state.queue_input(RemoteInput::Key { key: "f2".into(), confirm: false }).is_none());
        assert_eq!(state.live.as_ref().unwrap().pending_inputs.len(), 1);
        let next = state.apply(Incoming::Input {
            generation,
            id,
            live_session: state.live.as_ref().unwrap().session,
            result: Ok(()),
        });
        assert!(matches!(next, Some(Outgoing::Input { input: RemoteInput::Key { .. }, .. })));
        assert!(
            state
                .apply(Incoming::Input {
                    generation,
                    id,
                    live_session: state.live.as_ref().unwrap().session,
                    result: Ok(())
                })
                .is_none()
        );

        // Window blur disarms input and emits ReleaseKeys.
        let release = state.on_window_focus_lost();
        assert!(matches!(release, Some(Outgoing::Input { input: RemoteInput::ReleaseKeys, .. })));
        assert!(!state.live.as_ref().unwrap().input_armed);
        assert!(state.notice.as_deref().unwrap().contains("lost focus"));

        // Older servers without `live_preview` never receive `if_none_match`.
        state.connected.as_mut().unwrap().report.operations.live_preview = false;
        let Some(Outgoing::Preview { if_none_match, .. }) = state.start_live(id, 102.0) else {
            panic!("expected legacy-compatible live poll");
        };
        assert_eq!(if_none_match, None);

        // Key mapper covers named keys, ctrl/alt chords, skips plain text, and never auto-sends Ctrl+Alt+Del.
        assert_eq!(egui_key_to_guest_key(egui::Key::F2, egui::Modifiers::NONE).as_deref(), Some("f2"));
        assert_eq!(egui_key_to_guest_key(egui::Key::C, egui::Modifiers::CTRL).as_deref(), Some("ctrl+c"));
        assert_eq!(
            egui_key_to_guest_key(egui::Key::Backspace, egui::Modifiers::CTRL | egui::Modifiers::ALT).as_deref(),
            Some("ctrl+alt+backspace")
        );
        assert_eq!(egui_key_to_guest_key(egui::Key::A, egui::Modifiers::NONE), None);
        assert_eq!(egui_key_to_guest_key(egui::Key::Delete, egui::Modifiers::CTRL | egui::Modifiers::ALT), None);
    }

    #[test]
    fn releasing_keys_is_queued_even_when_the_input_queue_is_full() {
        let mut state = AppState::new("https://vm-host.example.com".into());
        state.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
        let (mut report, machines, id) = sample_host(false);
        report.operations.preview = true;
        report.operations.input = true;
        report.operations.interactive_console = true;
        let status = MachineStatus { id, state: Some("running".into()), disk: machines[0].disk.clone() };
        state.connected = Some(ConnectedHost {
            server: ServerUrl::parse("https://vm-host.example.com").unwrap(),
            report,
            machines,
            selected: Some(id),
            checked: Some(CheckedStatus { status, checked_at_secs: 10.0 }),
            host_fingerprint: None,
            pinned_fingerprint: None,
        });
        assert!(state.start_live(id, 10.0).is_some());
        state.set_input_armed(true);
        let key = || RemoteInput::Key { key: "a".into(), confirm: false };
        assert!(state.queue_input(key()).is_some());
        for _ in 0..=MAX_INPUT_QUEUE {
            state.queue_input(key());
        }
        let queued = |state: &AppState| state.live.as_ref().unwrap().pending_inputs.clone();
        assert_eq!(queued(&state).len(), MAX_INPUT_QUEUE);
        state.queue_input(RemoteInput::ReleaseKeys);
        assert_eq!(queued(&state).back(), Some(&RemoteInput::ReleaseKeys));
        // Asking again while one already waits at the end adds nothing.
        let waiting = queued(&state).len();
        state.queue_input(RemoteInput::ReleaseKeys);
        assert_eq!(queued(&state).len(), waiting);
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
        state.apply(Incoming::Connected {
            generation,
            server,
            pinned_fingerprint: None,
            result: Ok((report, machines, None)),
        });
        assert!(state.connected.is_none());

        // Disconnect clears the token from memory so changing hosts cannot submit it to another server.
        state.disconnect();
        assert!(state.token_input.is_empty());
    }

    #[test]
    fn a_late_input_reply_from_a_stopped_console_does_not_touch_the_next_one() {
        let mut state = AppState::new("https://vm-host.example.com".into());
        state.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
        let (mut report, machines, id) = sample_host(false);
        report.operations.preview = true;
        report.operations.input = true;
        report.operations.interactive_console = true;
        let status = MachineStatus { id, state: Some("running".into()), disk: machines[0].disk.clone() };
        state.connected = Some(ConnectedHost {
            server: ServerUrl::parse("https://vm-host.example.com").unwrap(),
            report,
            machines,
            selected: Some(id),
            checked: Some(CheckedStatus { status, checked_at_secs: 10.0 }),
            host_fingerprint: None,
            pinned_fingerprint: None,
        });
        assert!(state.start_live(id, 10.0).is_some());
        state.set_input_armed(true);
        let Some(Outgoing::Input { generation, live_session: stopped, .. }) = state.stop_live() else {
            panic!("expected the keys to be released");
        };
        // The same machine's console is opened again before that answer arrives.
        assert!(state.start_live(id, 10.5).is_some());
        state.set_input_armed(true);
        let key = |key: &str| RemoteInput::Key { key: key.into(), confirm: false };
        let Some(Outgoing::Input { live_session: current, .. }) = state.queue_input(key("a")) else {
            panic!("expected the first key");
        };
        let late = RpcError::Transport("connection reset".into());
        assert!(state.apply(Incoming::Input { generation, id, live_session: stopped, result: Err(late) }).is_none());
        assert!(state.live.as_ref().unwrap().input_armed, "the new console keeps its input");
        assert!(state.queue_input(key("b")).is_none(), "the second key waits for the first");
        let next = state.apply(Incoming::Input { generation, id, live_session: current, result: Ok(()) });
        assert!(matches!(next, Some(Outgoing::Input { input: RemoteInput::Key { key, .. }, .. }) if key == "b"));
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
        state.apply(Incoming::Connected {
            generation,
            server: server.clone(),
            pinned_fingerprint: None,
            result: Err("refused".into()),
        });
        assert!(state.connected.is_none());
        assert_eq!(state.error.as_deref(), Some("refused"));

        // Connect cleanly, then exercise status request, mismatch, error, control success/error, and disconnect.
        let (report, machines, id) = sample_host(true);
        let disk = machines[0].disk.clone();
        let Some(Outgoing::Connect { generation, .. }) = state.request_connect() else {
            panic!("expected connect");
        };
        state.apply(Incoming::Connected {
            generation,
            server,
            pinned_fingerprint: None,
            result: Ok((report, machines, None)),
        });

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

    #[test]
    fn live_console_drag_validation_and_bounded_reconnect_with_key_recovery() {
        assert_eq!(reconnect_backoff_secs(1), 0.5);
        assert_eq!(reconnect_backoff_secs(2), 1.0);
        assert_eq!(reconnect_backoff_secs(3), 2.0);
        assert_eq!(reconnect_backoff_secs(4), 4.0);
        assert_eq!(reconnect_backoff_secs(5), 8.0);
        assert_eq!(reconnect_backoff_secs(6), 8.0);
        assert!(matches!(classify_http_status_error(503, "down".into()), RpcError::Transport(_)));
        assert!(matches!(classify_http_status_error(502, "gw".into()), RpcError::Transport(_)));
        assert!(matches!(classify_http_status_error(504, "to".into()), RpcError::Transport(_)));
        assert!(matches!(classify_http_status_error(401, "auth".into()), RpcError::Other(_)));
        assert!(matches!(classify_http_status_error(403, "forbid".into()), RpcError::Other(_)));
        assert!(matches!(classify_http_status_error(500, "err".into()), RpcError::Other(_)));

        let mut state = AppState::new("http://127.0.0.1:8698".into());
        state.token_input = Zeroizing::new("0123456789abcdef0123456789abcdef".into());
        let (mut report, machines, id) = sample_host(true);
        report.operations.preview = true;
        report.operations.live_preview = true;
        report.operations.input = true;
        report.operations.interactive_console = true;
        let disk = machines[0].disk.clone();
        let Some(Outgoing::Connect { generation, server, .. }) = state.request_connect() else {
            panic!("expected connect");
        };
        state.apply(Incoming::Connected {
            generation,
            server,
            pinned_fingerprint: None,
            result: Ok((report, machines, None)),
        });
        let Some(Outgoing::CheckStatus { .. }) = state.request_status(id) else {
            panic!("expected status");
        };
        state.apply(Incoming::Status {
            generation,
            id,
            now_secs: 10.0,
            result: Ok(MachineStatus { id, state: Some("running".into()), disk }),
        });
        let Some(Outgoing::Preview { live_session: Some(session), .. }) = state.start_live(id, 10.0) else {
            panic!("expected live start");
        };
        let frame = GuestPreview::from_rgba_if_changed(id, 4, 4, &[128; 64], Some(0)).unwrap();
        let hash = frame.frame_hash;
        state.apply(Incoming::Preview {
            generation,
            id,
            live_session: Some(session),
            now_secs: 10.2,
            result: Ok(frame),
        });

        // Arm input and verify drag validation & queuing.
        assert!(state.set_input_armed(true).is_none());
        assert!(state.queue_input(RemoteInput::Drag { from_x: 5, from_y: 5, to_x: 5, to_y: 5 }).is_none());
        assert!(state.live.as_ref().unwrap().last_input_error.as_deref().unwrap().contains("must differ"));
        assert!(matches!(
            state.queue_input(RemoteInput::Drag { from_x: 1, from_y: 2, to_x: 3, to_y: 4 }),
            Some(Outgoing::Input { input: RemoteInput::Drag { from_x: 1, from_y: 2, to_x: 3, to_y: 4 }, .. })
        ));
        assert!(
            state
                .apply(Incoming::Input {
                    generation,
                    id,
                    live_session: state.live.as_ref().unwrap().session,
                    result: Ok(())
                })
                .is_none()
        );

        // Transient transport failure during live poll disarms input, clears queued inputs, and backs off.
        assert!(state.tick_live(10.5).is_some());
        state.live.as_mut().unwrap().drag_origin = Some((1, 2));
        state.apply(Incoming::Preview {
            generation,
            id,
            live_session: Some(session),
            now_secs: 11.0,
            result: Err(RpcError::Transport("server restarting".into())),
        });
        let live = state.live.as_ref().unwrap();
        assert!(!live.input_armed, "input must disarm on transport interruption");
        assert!(live.drag_origin.is_none());
        assert_eq!(live.reconnect_attempts, 1);
        assert_eq!(live.next_poll_at_secs, 11.5);
        assert!(live.needs_release_on_reconnect);
        assert_eq!(state.public_status_json()["reconnecting"], true);

        // Cannot re-arm input while reconnecting.
        assert!(state.set_input_armed(true).is_none());
        assert!(!state.live.as_ref().unwrap().input_armed);

        // Manual retry triggers an immediate poll before backoff expires.
        assert!(state.tick_live(11.1).is_none());
        assert!(
            matches!(state.retry_live_now(11.1), Some(Outgoing::Preview { live_session: Some(s), .. }) if s == session)
        );

        // Successful unchanged frame clears reconnecting state and emits ReleaseKeys for key-up recovery.
        let unchanged = GuestPreview {
            id,
            width: 4,
            height: 4,
            source_width: Some(4),
            source_height: Some(4),
            frame_hash: hash,
            unchanged: true,
            rgb_base64: String::new(),
        };
        let release = state.apply(Incoming::Preview {
            generation,
            id,
            live_session: Some(session),
            now_secs: 11.2,
            result: Ok(unchanged),
        });
        assert!(matches!(release, Some(Outgoing::Input { input: RemoteInput::ReleaseKeys, .. })));
        let live = state.live.as_ref().unwrap();
        assert_eq!(live.reconnect_attempts, 0);
        assert!(live.reconnecting_reason.is_none());
        assert!(!live.input_armed, "user must explicitly re-arm input after reconnect");
        assert!(state.notice.as_deref().unwrap().contains("reconnected"));
        assert!(
            state
                .apply(Incoming::Input {
                    generation,
                    id,
                    live_session: state.live.as_ref().unwrap().session,
                    result: Ok(())
                })
                .is_none()
        );

        // Transport error during an input send immediately disarms input and drops pending keystrokes.
        assert!(state.set_input_armed(true).is_none());
        assert!(state.queue_input(RemoteInput::Key { key: "a".into(), confirm: false }).is_some());
        assert!(state.queue_input(RemoteInput::Key { key: "b".into(), confirm: false }).is_none());
        assert!(
            state
                .apply(Incoming::Input {
                    generation,
                    id,
                    live_session: state.live.as_ref().unwrap().session,
                    result: Err(RpcError::Transport("network dropped".into()))
                })
                .is_none()
        );
        let live = state.live.as_ref().unwrap();
        assert!(!live.input_armed);
        assert!(live.pending_inputs.is_empty());
        assert!(live.needs_release_on_reconnect);

        // The screen kept arriving, so there is nothing to reconnect: the next frame releases the keys.
        assert!(state.tick_live(12.0).is_some());
        let release = state.apply(Incoming::Preview {
            generation,
            id,
            live_session: Some(session),
            now_secs: 12.1,
            result: Ok(GuestPreview::from_rgba_if_changed(id, 4, 4, &[128; 64], Some(hash)).unwrap()),
        });
        assert!(matches!(release, Some(Outgoing::Input { input: RemoteInput::ReleaseKeys, .. })));
        assert!(!state.live.as_ref().unwrap().input_armed && state.notice.as_deref().unwrap().contains("Re-enable"));

        // Input enabled again before that frame releases the keys first, and only once.
        assert!(state.apply(Incoming::Input { generation, id, live_session: session, result: Ok(()) }).is_none());
        assert!(state.set_input_armed(true).is_none());
        assert!(state.queue_input(RemoteInput::Key { key: "a".into(), confirm: false }).is_some());
        let dropped = Err(RpcError::Transport("network dropped".into()));
        assert!(state.apply(Incoming::Input { generation, id, live_session: session, result: dropped }).is_none());
        let release = state.set_input_armed(true);
        assert!(matches!(release, Some(Outgoing::Input { input: RemoteInput::ReleaseKeys, .. })));
        assert!(state.queue_input(RemoteInput::Key { key: "b".into(), confirm: false }).is_none());
        let next = state.apply(Incoming::Input { generation, id, live_session: session, result: Ok(()) });
        assert!(matches!(next, Some(Outgoing::Input { input: RemoteInput::Key { key, .. }, .. }) if key == "b"));
        assert!(!state.live.as_ref().unwrap().needs_release_on_reconnect);
        assert!(state.apply(Incoming::Input { generation, id, live_session: session, result: Ok(()) }).is_none());

        // Exhausting MAX_RECONNECT_ATTEMPTS stops the live console cleanly.
        let mut t = 20.0;
        for attempt in 1..=MAX_RECONNECT_ATTEMPTS {
            assert!(state.tick_live(t).is_some(), "attempt {attempt}");
            state.apply(Incoming::Preview {
                generation,
                id,
                live_session: Some(session),
                now_secs: t,
                result: Err(RpcError::Transport("offline".into())),
            });
            assert!(state.live.is_some());
            assert_eq!(state.live.as_ref().unwrap().reconnect_attempts, attempt);
            t += 10.0;
        }
        assert!(state.tick_live(t).is_some());
        state.apply(Incoming::Preview {
            generation,
            id,
            live_session: Some(session),
            now_secs: t,
            result: Err(RpcError::Transport("offline".into())),
        });
        assert!(state.live.is_none());
        assert!(state.error.as_deref().unwrap().contains("disconnected after"));
    }

    #[test]
    fn one_time_pairing_requires_fingerprint_wipes_code_and_auto_connects() {
        let mut state = AppState::new("http://example.com:8698".into());
        state.pair_mode = true;
        // Remote plain HTTP is refused before pairing.
        assert!(state.request_pair().is_none());
        assert!(state.error.as_deref().unwrap().contains("https://"));

        // Invalid URL is refused.
        state.server_input = "not-a-url".into();
        assert!(state.request_pair().is_none());

        // Missing or malformed fingerprint is refused (pairing always requires explicit fingerprint verification).
        state.server_input = "http://127.0.0.1:8698".into();
        state.pair_code_input = Zeroizing::new("2345-6789-ABCD-EFGH-JKLM-NPQR".into());
        assert!(state.request_pair().is_none());
        assert!(state.error.as_deref().unwrap().contains("fingerprint"));

        let fp = format!("sha256:{}", "cd".repeat(32));
        state.fingerprint_input = format!("SHA256:{}", "CD".repeat(32));
        state.pair_code_input = Zeroizing::new("too-short".into());
        assert!(state.request_pair().is_none());
        assert!(state.error.as_deref().unwrap().contains("24 characters"));

        state.pair_code_input = Zeroizing::new("2345-6789-abcd-efgh-jklm-npqr".into());
        let out = state.request_pair().unwrap();
        let Outgoing::Pair { generation, server, code, expected_fingerprint } = out else {
            panic!("expected Pair");
        };
        assert_eq!(*code, "23456789ABCDEFGHJKLMNPQR");
        assert_eq!(expected_fingerprint, fp);
        assert!(state.busy);

        // Encode/decode helpers round-trip and reject oversized or wrong-version replies.
        let req_json = encode_pair_request((*code).clone(), fp.clone()).unwrap();
        let parsed_req: PairRequest = serde_json::from_str(&req_json).unwrap();
        assert_eq!(parsed_req.expected_fingerprint, fp);
        let reply = PairReply {
            version: PROTOCOL_VERSION,
            grant_id: "gr_abc".into(),
            label: "Mac Browser".into(),
            token: "bcg_paired_secret_token".into(),
            host_fingerprint: fp.clone(),
            machines: Vec::new(),
            power: false,
            preview: true,
            input: true,
            expires_at: 5_000,
        };
        assert_eq!(decode_pair_reply(&serde_json::to_vec(&reply).unwrap()).unwrap(), reply);
        let bad_ver = PairReply { version: 99, ..reply.clone() };
        assert!(decode_pair_reply(&serde_json::to_vec(&bad_ver).unwrap()).is_err());

        // Fingerprint mismatch in reply is rejected and does not store the token.
        let wrong_reply = PairReply { host_fingerprint: format!("sha256:{}", "00".repeat(32)), ..reply.clone() };
        assert!(
            state
                .apply(Incoming::Paired {
                    generation,
                    server: server.clone(),
                    expected_fingerprint: fp.clone(),
                    result: Ok(wrong_reply),
                })
                .is_none()
        );
        assert!(state.token_input.is_empty());
        assert!(state.error.as_deref().unwrap().contains("fingerprint"));

        // Non-identity error reports clearly without connecting.
        state.pair_code_input = Zeroizing::new("2345-6789-ABCD-EFGH-JKLM-NPQR".into());
        let Outgoing::Pair { generation, .. } = state.request_pair().unwrap() else { panic!("expected Pair") };
        assert!(
            state
                .apply(Incoming::Paired {
                    generation,
                    server: server.clone(),
                    expected_fingerprint: fp.clone(),
                    result: Err(RpcError::Other("HTTP 401: expired".into())),
                })
                .is_none()
        );
        assert!(state.error.as_deref().unwrap().contains("Pairing failed"));

        // Successful pairing wipes the one-time code, installs the scoped token, pins the
        // fingerprint, exits pairing mode, and immediately initiates an authenticated connect.
        let Outgoing::Pair { generation, .. } = state.request_pair().unwrap() else { panic!("expected Pair") };
        let next =
            state.apply(Incoming::Paired { generation, server, expected_fingerprint: fp.clone(), result: Ok(reply) });
        assert!(state.pair_code_input.is_empty());
        assert!(!state.pair_mode);
        assert_eq!(*state.token_input, "bcg_paired_secret_token");
        assert_eq!(state.fingerprint_input, fp);
        assert!(state.notice.as_deref().unwrap().contains("preview, input"));
        assert!(matches!(
            next,
            Some(Outgoing::Connect { pinned_fingerprint: Some(ref pinned), .. }) if *pinned == fp
        ));
    }
}
