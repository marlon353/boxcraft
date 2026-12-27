//! Transport-independent BoxCraft remote provider wire types and bounded URL validation.
//!
//! Used by native OpenSSH/HTTP providers (`boxcraft-provider`, `boxcraft-server`) and the
//! browser-only WebAssembly client (`boxcraft-web`). Performs no network, process, or filesystem
//! I/O so it compiles cleanly for `wasm32-unknown-unknown`.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use boxcraft_model::{Disk, MachineId};
use craft_http_url::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_REQUEST: usize = 4096;
pub const MAX_REPLY: usize = 1024 * 1024;
pub const RPC_PATH: &str = "/api/v1/rpc";
pub const PAIR_PATH: &str = "/api/v1/pair";
pub const HOST_FINGERPRINT_HEADER: &str = "X-BoxCraft-Host-Fingerprint";
/// Unambiguous 32-symbol alphabet (omits 0, 1, I, O) so 24 symbols carry exactly 120 bits of entropy.
pub const PAIRING_CODE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub const PAIRING_CODE_LEN: usize = 24;
pub const MAX_REMOTE_KEY_LEN: usize = 64;
pub const MAX_REMOTE_TEXT_LEN: usize = 256;
pub const MAX_REMOTE_CLICK_COUNT: u8 = 3;
pub const MAX_REMOTE_SCROLL_NOTCHES: i8 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum RemotePointerButton {
    Left,
    Middle,
    Right,
}

/// Validate a remote key specification before handing it to the host engine.
pub fn validate_remote_key(key: &str) -> Result<(), &'static str> {
    if key.is_empty() || key.len() > MAX_REMOTE_KEY_LEN || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("Remote key must be 1 to 64 printable ASCII characters with no whitespace.");
    }
    Ok(())
}

/// Validate bounded ASCII text typed into a remote guest in one RPC request.
/// Matches the host keyboard converters: `\r\n` is accepted as Enter, while standalone `\r` is refused.
pub fn validate_remote_text(text: &str) -> Result<(), &'static str> {
    let normalized = text.replace("\r\n", "\n");
    if normalized.is_empty() || normalized.chars().count() > MAX_REMOTE_TEXT_LEN {
        return Err("Remote text must be between 1 and 256 characters.");
    }
    if !normalized.chars().all(|c| (' '..='~').contains(&c) || matches!(c, '\n' | '\t')) {
        return Err("Remote text must contain only US-keyboard ASCII characters, tabs, or line breaks.");
    }
    Ok(())
}

/// Validate a remote pointer click repeat count.
pub const fn validate_remote_click(count: u8) -> Result<(), &'static str> {
    if count >= 1 && count <= MAX_REMOTE_CLICK_COUNT {
        Ok(())
    } else {
        Err("Remote click count must be between 1 and 3.")
    }
}

/// Validate a remote pointer scroll notch delta.
pub const fn validate_remote_scroll(notches: i8) -> Result<(), &'static str> {
    if notches != 0 && notches >= -MAX_REMOTE_SCROLL_NOTCHES && notches <= MAX_REMOTE_SCROLL_NOTCHES {
        Ok(())
    } else {
        Err("Remote scroll notches must be between -10 and 10 and non-zero.")
    }
}

/// Validate a remote pointer drag between two distinct source framebuffer pixels.
pub const fn validate_remote_drag(from_x: u16, from_y: u16, to_x: u16, to_y: u16) -> Result<(), &'static str> {
    if from_x == to_x && from_y == to_y { Err("Remote drag start and end points must differ.") } else { Ok(()) }
}

/// Validate and normalize a BoxCraft remote host identity fingerprint (`sha256:<64 hex digits>`).
pub fn normalize_host_fingerprint(input: &str) -> Result<String, &'static str> {
    let trimmed = input.trim();
    let Some((prefix, hex)) = trimmed.split_once(':') else {
        return Err("Host fingerprint must be sha256:<64 hex characters>.");
    };
    if !prefix.eq_ignore_ascii_case("sha256") || hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Host fingerprint must be sha256:<64 hex characters>.");
    }
    Ok(format!("sha256:{}", hex.to_ascii_lowercase()))
}

/// Validate and normalize a one-time pairing code (24 unambiguous base32 characters, ignoring
/// ASCII whitespace and `-` group separators).
pub fn normalize_pairing_code(input: &str) -> Result<String, &'static str> {
    let mut normalized = String::with_capacity(PAIRING_CODE_LEN);
    for ch in input.chars() {
        if ch == '-' || ch.is_ascii_whitespace() {
            continue;
        }
        if !ch.is_ascii() {
            return Err("Pairing code must be 24 characters from 2-9 and A-Z (excluding I and O).");
        }
        let upper = ch.to_ascii_uppercase() as u8;
        if !PAIRING_CODE_ALPHABET.contains(&upper) {
            return Err("Pairing code must be 24 characters from 2-9 and A-Z (excluding I and O).");
        }
        if normalized.len() >= PAIRING_CODE_LEN {
            return Err("Pairing code must be exactly 24 characters.");
        }
        normalized.push(upper as char);
    }
    if normalized.len() != PAIRING_CODE_LEN {
        return Err("Pairing code must be exactly 24 characters.");
    }
    Ok(normalized)
}

/// Format a normalized 24-character pairing code as six hyphen-separated 4-character groups.
pub fn format_pairing_code(normalized: &str) -> String {
    let mut out = String::with_capacity(PAIRING_CODE_LEN + 5);
    for (idx, ch) in normalized.chars().enumerate() {
        if idx > 0 && idx % 4 == 0 {
            out.push('-');
        }
        out.push(ch);
    }
    out
}

/// Request sent to `POST /api/v1/pair` to exchange a one-time pairing code for a scoped bearer grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairRequest {
    pub version: u16,
    pub code: String,
    pub expected_fingerprint: String,
}

impl PairRequest {
    pub fn new(code: String, expected_fingerprint: String) -> Self {
        Self { version: PROTOCOL_VERSION, code, expected_fingerprint }
    }
}

/// Reply returned once from `POST /api/v1/pair` containing the freshly issued scoped bearer grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairReply {
    pub version: u16,
    pub grant_id: String,
    pub label: String,
    pub token: String,
    pub host_fingerprint: String,
    #[serde(default)]
    pub machines: Vec<MachineId>,
    #[serde(default)]
    pub power: bool,
    #[serde(default)]
    pub preview: bool,
    #[serde(default)]
    pub input: bool,
    pub expires_at: u64,
}

/// Verify an optional observed `X-BoxCraft-Host-Fingerprint` header value against an optional
/// expected fingerprint. Returns the normalized observed fingerprint when valid.
pub fn verify_host_fingerprint(expected: Option<&str>, observed: Option<&str>) -> Result<Option<String>, String> {
    let observed_norm = observed
        .map(normalize_host_fingerprint)
        .transpose()
        .map_err(|_| "Server returned a malformed X-BoxCraft-Host-Fingerprint header.".to_owned())?;
    let Some(expected_raw) = expected else {
        return Ok(observed_norm);
    };
    let expected_norm = normalize_host_fingerprint(expected_raw).map_err(str::to_owned)?;
    let Some(actual) = observed_norm else {
        return Err(
            "Server did not report X-BoxCraft-Host-Fingerprint. Refusing pinned connection; verify server version and CORS headers."
                .into(),
        );
    };
    let mut diff = 0u8;
    for (a, b) in expected_norm.as_bytes().iter().zip(actual.as_bytes().iter()) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err(format!("Host fingerprint mismatch: expected {expected_norm}, server reported {actual}."));
    }
    Ok(Some(actual))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum Power {
    Pause,
    Resume,
    Shutdown,
    Reset,
    Off,
}

impl Power {
    /// Whether this power action can lose unsaved guest state and requires explicit confirmation.
    pub const fn requires_confirm(self) -> bool {
        matches!(self, Self::Off | Self::Reset)
    }

    /// Validate that destructive actions carry explicit confirmation.
    pub const fn validate(self, confirm: bool) -> Result<(), &'static str> {
        if self.requires_confirm() && !confirm {
            Err("Unsaved changes may be lost. Add --confirm to continue.")
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::Subcommand))]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    /// Inspect the server OS, backend and supported remote operations.
    Host {},
    /// List definitions stored on the server.
    List {},
    /// Read persistent state for a saved machine.
    Status { id: MachineId },
    /// Read a bounded screen frame from a running guest. Requires a separate server grant.
    Preview {
        id: MachineId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "clap", arg(long))]
        if_none_match: Option<u64>,
    },
    /// Press a named key or modifier combination on a running guest. Requires --allow-input.
    Key {
        id: MachineId,
        key: String,
        #[serde(default)]
        #[cfg_attr(feature = "clap", arg(long))]
        confirm: bool,
    },
    /// Type bounded US-keyboard ASCII text into a running guest. Requires --allow-input.
    TypeText { id: MachineId, text: String },
    /// Click at source guest framebuffer pixel coordinates. Requires --allow-input.
    Click { id: MachineId, x: u16, y: u16, button: RemotePointerButton, count: u8 },
    /// Drag the primary pointer button between two source guest framebuffer pixels. Requires --allow-input.
    Drag { id: MachineId, from_x: u16, from_y: u16, to_x: u16, to_y: u16 },
    /// Scroll the pointer wheel at source guest framebuffer coordinates. Requires --allow-input.
    Scroll {
        id: MachineId,
        x: u16,
        y: u16,
        #[cfg_attr(feature = "clap", arg(allow_hyphen_values = true))]
        notches: i8,
    },
    /// Release all modifier keys and pointer buttons on a running guest. Requires --allow-input.
    ReleaseKeys { id: MachineId },
    /// Start from an existing server-side disk. Requires server approval.
    Start { id: MachineId },
    /// Send power control. Off and reset require confirmation.
    Power {
        id: MachineId,
        action: Power,
        #[cfg_attr(feature = "clap", arg(long))]
        confirm: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u16,
    pub command: Operation,
}

impl Request {
    pub fn new(command: Operation) -> Self {
        Self { version: PROTOCOL_VERSION, command }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub version: u16,
    pub result: Result<Value, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineStatus {
    pub id: MachineId,
    pub state: Option<String>,
    pub disk: Option<Disk>,
}

/// A bounded screen frame fits within one existing bounded RPC reply,
/// even for an incompressible framebuffer. Callers may pass `if_none_match`
/// with the previous `frame_hash` to skip resending unchanged pixel data.
pub const PREVIEW_WIDTH: usize = 640;
pub const PREVIEW_HEIGHT: usize = 360;

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestPreview {
    pub id: MachineId,
    pub width: usize,
    pub height: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_width: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_height: Option<usize>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub frame_hash: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unchanged: bool,
    pub rgb_base64: String,
}

fn fnv1a_frame_hash(source_width: usize, source_height: usize, width: usize, height: usize, rgb: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |hash: &mut u64, bytes: &[u8]| {
        for &byte in bytes {
            *hash ^= u64::from(byte);
            *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for dim in [source_width, source_height, width, height] {
        mix(&mut hash, &(dim as u64).to_le_bytes());
    }
    mix(&mut hash, rgb);
    // Reserve 0 as the sentinel meaning "no previous frame hash / legacy reply".
    hash.max(1)
}

/// Map normalized `[0.0, 1.0]` coordinates on a displayed guest preview into source guest display
/// pixel coordinates `(x, y)`.
pub fn map_display_point(norm_x: f32, norm_y: f32, width: usize, height: usize) -> Option<(u16, u16)> {
    if !norm_x.is_finite() || !norm_y.is_finite() || width == 0 || height == 0 || width > 16384 || height > 16384 {
        return None;
    }
    let max_x = width - 1;
    let max_y = height - 1;
    let x = ((norm_x.clamp(0.0, 1.0) * max_x as f32).round() as usize).min(max_x);
    let y = ((norm_y.clamp(0.0, 1.0) * max_y as f32).round() as usize).min(max_y);
    Some((u16::try_from(x).ok()?, u16::try_from(y).ok()?))
}

impl GuestPreview {
    pub fn from_rgba(id: MachineId, width: usize, height: usize, rgba: &[u8]) -> Result<Self, String> {
        Self::from_rgba_if_changed(id, width, height, rgba, None)
    }

    /// Encode a bounded guest frame. When `if_none_match` is `None`, emits only the legacy 4-field
    /// wire representation (`id`, `width`, `height`, `rgb_base64`) so older `deny_unknown_fields`
    /// clients continue to decode replies cleanly. Pass `Some(0)` on the first live frame and
    /// `Some(previous_frame_hash)` on subsequent polls to opt into `source_width`/`source_height`,
    /// `frame_hash`, and `unchanged` deduplication.
    pub fn from_rgba_if_changed(
        id: MachineId,
        width: usize,
        height: usize,
        rgba: &[u8],
        if_none_match: Option<u64>,
    ) -> Result<Self, String> {
        if width == 0
            || height == 0
            || width > 16384
            || height > 16384
            || width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(rgba.len())
        {
            return Err("Invalid guest framebuffer dimensions or sample length.".into());
        }
        let (w, h) = if width <= PREVIEW_WIDTH && height <= PREVIEW_HEIGHT {
            (width, height)
        } else if width * PREVIEW_HEIGHT >= height * PREVIEW_WIDTH {
            (PREVIEW_WIDTH, (height * PREVIEW_WIDTH / width).max(1))
        } else {
            ((width * PREVIEW_HEIGHT / height).max(1), PREVIEW_HEIGHT)
        };
        let mut rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let start = ((y * height / h) * width + x * width / w) * 4;
                rgb.extend_from_slice(&rgba[start..start + 3]);
            }
        }
        let Some(expected) = if_none_match else {
            return Ok(Self {
                id,
                width: w,
                height: h,
                source_width: None,
                source_height: None,
                frame_hash: 0,
                unchanged: false,
                rgb_base64: STANDARD.encode(rgb),
            });
        };
        let frame_hash = fnv1a_frame_hash(width, height, w, h, &rgb);
        let unchanged = expected != 0 && expected == frame_hash;
        let rgb_base64 = if unchanged { String::new() } else { STANDARD.encode(rgb) };
        Ok(Self {
            id,
            width: w,
            height: h,
            source_width: Some(width),
            source_height: Some(height),
            frame_hash,
            unchanged,
            rgb_base64,
        })
    }

    pub fn rgb(&self) -> Result<Vec<u8>, String> {
        if !(1..=PREVIEW_WIDTH).contains(&self.width) || !(1..=PREVIEW_HEIGHT).contains(&self.height) {
            return Err("Guest preview dimensions exceed the bound.".into());
        }
        if self.source_width.is_some_and(|w| !(1..=16384).contains(&w))
            || self.source_height.is_some_and(|h| !(1..=16384).contains(&h))
        {
            return Err("Guest source framebuffer dimensions exceed the bound.".into());
        }
        if self.unchanged {
            return Err("Guest preview carried no pixels because the frame was unchanged.".into());
        }
        let len = self.width * self.height * 3;
        if self.rgb_base64.len() != len.div_ceil(3) * 4 {
            return Err("Invalid guest preview encoded length.".into());
        }
        let rgb = STANDARD.decode(&self.rgb_base64).map_err(|_| "Invalid guest preview encoding.".to_owned())?;
        if rgb.len() != len {
            return Err("Invalid guest preview sample length.".into());
        }
        Ok(rgb)
    }

    /// Map normalized widget coordinates `[0.0, 1.0]` into the guest's source display pixel space.
    pub fn map_point(&self, norm_x: f32, norm_y: f32) -> Option<(u16, u16)> {
        map_display_point(
            norm_x,
            norm_y,
            self.source_width.unwrap_or(self.width),
            self.source_height.unwrap_or(self.height),
        )
    }
}

/// Bounded control surface for interactive clients. Force-off and reset remain CLI-only unless
/// explicitly confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteControl {
    Start,
    Pause,
    Resume,
    Shutdown,
}

impl RemoteControl {
    pub fn operation(self, id: MachineId) -> Operation {
        let action = match self {
            Self::Start => return Operation::Start { id },
            Self::Pause => Power::Pause,
            Self::Resume => Power::Resume,
            Self::Shutdown => Power::Shutdown,
        };
        Operation::Power { id, action, confirm: false }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Start => "Start from disk",
            Self::Pause => "Pause",
            Self::Resume => "Resume",
            Self::Shutdown => "Shut down",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostReport {
    pub host: ServerHost,
    pub operations: Capabilities,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerHost {
    pub os: String,
    pub arch: String,
    pub backend: String,
    pub status: BackendStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum BackendStatus {
    Available,
    NativeReady,
    Unavailable { reason: String },
    Planned,
    Unsupported,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub managed_state: bool,
    pub start_from_disk: bool,
    pub power: bool,
    #[serde(default)]
    pub preview: bool,
    #[serde(default)]
    pub live_preview: bool,
    #[serde(default)]
    pub input: bool,
    #[serde(default)]
    pub interactive_console: bool,
}

/// Validated `http://` or `https://` base URL for a `boxcraft-server web` endpoint or browser origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerUrl {
    tls: bool,
    host: String,
    port: u16,
    /// Optional base path prefix without a trailing slash (empty when served at `/`).
    prefix: String,
}

impl ServerUrl {
    /// Parse an HTTP/HTTPS base URL for a remote BoxCraft web server.
    ///
    /// Rejects userinfo, query strings, fragments, non-HTTP(S) schemes, and oversized input.
    pub fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("Enter a BoxCraft server URL (for example http://127.0.0.1:8698).".into());
        }
        if trimmed.contains('#') {
            return Err("Server URL must not include a #fragment.".into());
        }
        if trimmed.contains('?') {
            return Err("Server URL must not include a query string.".into());
        }
        let parsed = Url::parse(trimmed).map_err(|error| format!("Invalid server URL: {error}"))?;
        // Trim again after removing the RPC path, so `//api/v1/rpc` leaves no trailing slash either.
        let path = parsed.path.trim_end_matches('/');
        let prefix = path.strip_suffix(RPC_PATH).unwrap_or(path).trim_end_matches('/').to_owned();
        let raw_host = parsed.host.trim_matches(|c| c == '[' || c == ']');
        let host =
            raw_host.parse::<std::net::IpAddr>().map_or_else(|_| parsed.host.to_ascii_lowercase(), |ip| ip.to_string());
        Ok(Self { tls: parsed.tls, host, port: parsed.port, prefix })
    }

    /// Parse a strict browser `Origin` (`scheme://host[:port]` with no path, query, or fragment).
    pub fn parse_origin(input: &str) -> Result<String, String> {
        let url = Self::parse(input)?;
        // Check the path as written: parsing removes the RPC path and extra slashes, which would let
        // a value such as `https://a//api/v1/rpc` pass as an origin.
        let written = Url::parse(input.trim()).map_err(|error| format!("Invalid server URL: {error}"))?;
        if !url.prefix.is_empty() || !written.path.trim_matches('/').is_empty() {
            return Err("Origin must contain only scheme, host and optional port (no path).".into());
        }
        Ok(url.origin())
    }

    /// Canonical `scheme://host[:port]` origin (omits default port 80/443).
    pub fn origin(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        let default_port = if self.tls { 443 } else { 80 };
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default_port {
            format!("{scheme}://{host}")
        } else {
            format!("{scheme}://{host}:{}", self.port)
        }
    }

    /// Canonical base URL without trailing slash.
    pub fn base_url(&self) -> String {
        format!("{}{}", self.origin(), self.prefix)
    }

    /// Canonical RPC endpoint URL (`<base>/api/v1/rpc`).
    pub fn rpc_url(&self) -> String {
        format!("{}{RPC_PATH}", self.base_url())
    }

    /// Canonical one-time pairing endpoint URL (`<base>/api/v1/pair`).
    pub fn pair_url(&self) -> String {
        format!("{}{PAIR_PATH}", self.base_url())
    }

    /// Whether the URL uses TLS (`https://`).
    pub const fn is_tls(&self) -> bool {
        self.tls
    }

    /// Whether the host refers to local loopback (`127.0.0.0/8`, `::1`, or `localhost`).
    pub fn is_loopback(&self) -> bool {
        let host = self.host.trim_matches(|c| c == '[' || c == ']');
        host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }
}

impl FromStr for ServerUrl {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.base_url())
    }
}

/// Allowed controls for a machine given server capabilities and its last reported managed state.
pub fn available_controls(
    capabilities: &Capabilities,
    state: Option<&str>,
    has_disk: bool,
) -> &'static [RemoteControl] {
    use RemoteControl::{Pause, Resume, Shutdown, Start};
    if !capabilities.power {
        return &[];
    }
    match state {
        Some("off") | Some("interrupted") | Some("suspended") if capabilities.start_from_disk && has_disk => &[Start],
        Some("running") => &[Pause, Shutdown],
        Some("paused") => &[Resume],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_encodes_exact_small_pixels_and_bounds_large_or_malformed_frames() {
        let id = MachineId::new_v4();
        let good = GuestPreview::from_rgba(id, 2, 1, &[1, 2, 3, 255, 7, 8, 9, 255]).unwrap();
        assert_eq!(good.rgb().unwrap(), [1, 2, 3, 7, 8, 9]);
        let legacy_json = serde_json::to_value(&good).unwrap();
        let legacy_keys: std::collections::BTreeSet<_> = legacy_json.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            legacy_keys,
            ["id", "width", "height", "rgb_base64"].into_iter().map(str::to_owned).collect(),
            "legacy preview reply must contain only the original 4 fields"
        );
        let larger = GuestPreview::from_rgba_if_changed(id, 1920, 1080, &vec![9; 1920 * 1080 * 4], Some(0)).unwrap();
        assert_eq!((larger.width, larger.height), (640, 360));
        assert_eq!((larger.source_width, larger.source_height), (Some(1920), Some(1080)));
        assert_ne!(larger.frame_hash, 0);
        assert!(!larger.unchanged);
        let unchanged =
            GuestPreview::from_rgba_if_changed(id, 1920, 1080, &vec![9; 1920 * 1080 * 4], Some(larger.frame_hash))
                .unwrap();
        assert!(unchanged.unchanged);
        assert!(unchanged.rgb_base64.is_empty());
        assert_eq!(unchanged.frame_hash, larger.frame_hash);
        assert!(unchanged.rgb().is_err());
        assert_eq!(larger.map_point(0.0, 0.0), Some((0, 0)));
        assert_eq!(larger.map_point(1.0, 1.0), Some((1919, 1079)));
        assert_eq!(larger.map_point(f32::NAN, 0.5), None);
        let reply = Reply { version: PROTOCOL_VERSION, result: Ok(serde_json::to_value(&larger).unwrap()) };
        assert!(serde_json::to_vec(&reply).unwrap().len() < MAX_REPLY);
        assert!(GuestPreview::from_rgba(id, usize::MAX, 2, &[0; 4]).is_err());
        let mut bad = good;
        bad.width = PREVIEW_WIDTH + 1;
        assert!(bad.rgb().is_err());
        bad.width = 2;
        bad.rgb_base64.push('A');
        assert!(bad.rgb().is_err());
    }

    #[test]
    fn remote_input_operations_round_trip_and_enforce_bounds() {
        let id = MachineId::new_v4();
        // Legacy preview JSON without `if_none_match` continues to parse cleanly.
        let legacy: Request =
            serde_json::from_str(&format!(r#"{{"version":1,"command":{{"operation":"preview","id":"{id}"}}}}"#))
                .unwrap();
        assert_eq!(legacy, Request::new(Operation::Preview { id, if_none_match: None }));

        for op in [
            Operation::Preview { id, if_none_match: Some(42) },
            Operation::Key { id, key: "ctrl+alt+backspace".into(), confirm: false },
            Operation::TypeText { id, text: "hello\n".into() },
            Operation::Click { id, x: 100, y: 200, button: RemotePointerButton::Left, count: 2 },
            Operation::Drag { id, from_x: 10, from_y: 20, to_x: 110, to_y: 120 },
            Operation::Scroll { id, x: 100, y: 200, notches: -3 },
            Operation::ReleaseKeys { id },
        ] {
            let req = Request::new(op);
            let encoded = serde_json::to_vec(&req).unwrap();
            assert!(encoded.len() < MAX_REQUEST);
            let decoded: Request = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, req);
        }

        assert!(validate_remote_key("f2").is_ok());
        assert!(validate_remote_key("").is_err());
        assert!(validate_remote_key("a b").is_err());
        assert!(validate_remote_key(&"a".repeat(MAX_REMOTE_KEY_LEN + 1)).is_err());

        assert!(validate_remote_text("ls -la\n").is_ok());
        assert!(validate_remote_text("a\r\nb").is_ok());
        assert!(validate_remote_text("a\rb").is_err());
        assert!(validate_remote_text("").is_err());
        assert!(validate_remote_text("caf\u{e9}").is_err());
        assert!(validate_remote_text(&"x".repeat(MAX_REMOTE_TEXT_LEN + 1)).is_err());

        assert!(validate_remote_click(1).is_ok());
        assert!(validate_remote_click(3).is_ok());
        assert!(validate_remote_click(0).is_err());
        assert!(validate_remote_click(4).is_err());

        assert!(validate_remote_scroll(-10).is_ok());
        assert!(validate_remote_scroll(10).is_ok());
        assert!(validate_remote_scroll(0).is_err());
        assert!(validate_remote_scroll(11).is_err());
        assert!(validate_remote_scroll(-11).is_err());

        assert!(validate_remote_drag(10, 20, 30, 20).is_ok());
        assert!(validate_remote_drag(10, 20, 10, 40).is_ok());
        assert!(validate_remote_drag(10, 20, 10, 20).is_err());
    }

    #[test]
    fn request_and_reply_round_trip() {
        let id = MachineId::new_v4();
        let req = Request::new(Operation::Power { id, action: Power::Shutdown, confirm: false });
        let bytes = serde_json::to_vec(&req).unwrap();
        let parsed: Request = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed, req);
        assert_eq!(parsed.version, PROTOCOL_VERSION);
    }

    #[test]
    fn destructive_power_requires_confirmation() {
        assert!(Power::Pause.validate(false).is_ok());
        assert!(Power::Resume.validate(false).is_ok());
        assert!(Power::Shutdown.validate(false).is_ok());
        assert!(Power::Reset.validate(false).is_err());
        assert!(Power::Off.validate(false).is_err());
        assert!(Power::Reset.validate(true).is_ok());
        assert!(Power::Off.validate(true).is_ok());
    }

    #[test]
    fn server_url_normalizes_origins_and_rpc_paths() {
        let local = ServerUrl::parse("http://127.0.0.1:8698/").unwrap();
        assert_eq!(local.origin(), "http://127.0.0.1:8698");
        assert_eq!(local.rpc_url(), "http://127.0.0.1:8698/api/v1/rpc");
        assert_eq!(local.pair_url(), "http://127.0.0.1:8698/api/v1/pair");
        assert_eq!(local.to_string(), "http://127.0.0.1:8698");
        assert!(local.is_loopback());
        assert!(!local.is_tls());

        let root_rpc: ServerUrl = "http://[::1]:8698/api/v1/rpc".parse().unwrap();
        assert_eq!(root_rpc.base_url(), "http://[::1]:8698");
        assert!(root_rpc.is_loopback());

        let expanded_v6 = ServerUrl::parse("http://[0:0:0:0:0:0:0:1]:8698").unwrap();
        assert_eq!(expanded_v6.origin(), "http://[::1]:8698");
        assert!(expanded_v6.is_loopback());
        assert_eq!(ServerUrl::parse_origin("http://[0:0:0:0:0:0:0:1]:8698").unwrap(), "http://[::1]:8698");

        let default_http = ServerUrl::parse("http://localhost:80").unwrap();
        assert_eq!(default_http.origin(), "http://localhost");
        assert!(default_http.is_loopback());
        assert!(ServerUrl::parse("http://127.0.0.2:8698").unwrap().is_loopback());
        assert!(!ServerUrl::parse("http://127.0.0.2.example.com:8698").unwrap().is_loopback());

        let proxied = ServerUrl::parse("https://vm.example.com:443/boxcraft/api/v1/rpc").unwrap();
        assert_eq!(proxied.origin(), "https://vm.example.com");
        assert_eq!(proxied.base_url(), "https://vm.example.com/boxcraft");
        assert_eq!(proxied.rpc_url(), "https://vm.example.com/boxcraft/api/v1/rpc");
        assert_eq!(proxied.pair_url(), "https://vm.example.com/boxcraft/api/v1/pair");
        assert!(proxied.is_tls());
        assert!(!proxied.is_loopback());

        let normalized = normalize_pairing_code("  2345-6789-abcd-efgh-jklm-npqr  ").unwrap();
        assert_eq!(normalized, "23456789ABCDEFGHJKLMNPQR");
        assert_eq!(format_pairing_code(&normalized), "2345-6789-ABCD-EFGH-JKLM-NPQR");
        for bad in [
            "",
            "2345",
            "0345-6789-ABCD-EFGH-JKLM-NPQR",
            "I345-6789-ABCD-EFGH-JKLM-NPQR",
            "O345-6789-ABCD-EFGH-JKLM-NPQR",
            "2345-6789-ABCD-EFGH-JKLM-NPQR-2222",
        ] {
            assert!(normalize_pairing_code(bad).is_err(), "{bad}");
        }
        let fp = format!("sha256:{}", "ab".repeat(32));
        let req = PairRequest::new(format_pairing_code(&normalized), fp.clone());
        let decoded_req: PairRequest = serde_json::from_slice(&serde_json::to_vec(&req).unwrap()).unwrap();
        assert_eq!(decoded_req, req);
        let reply = PairReply {
            version: PROTOCOL_VERSION,
            grant_id: "gr_1234".into(),
            label: "Laptop".into(),
            token: "bcg_token".into(),
            host_fingerprint: fp,
            machines: vec![MachineId::new_v4()],
            power: false,
            preview: true,
            input: true,
            expires_at: 2_000,
        };
        let decoded_reply: PairReply = serde_json::from_slice(&serde_json::to_vec(&reply).unwrap()).unwrap();
        assert_eq!(decoded_reply, reply);

        assert_eq!(ServerUrl::parse_origin("https://app.example.com:443/").unwrap(), "https://app.example.com");
        assert!(ServerUrl::parse_origin("https://app.example.com/subpath").is_err());
        // A path that parsing would remove is still a path.
        assert!(ServerUrl::parse_origin("https://app.example.com/api/v1/rpc").is_err());
        assert!(ServerUrl::parse_origin("https://app.example.com//api/v1/rpc").is_err());
        assert_eq!(ServerUrl::parse_origin("https://app.example.com//").unwrap(), "https://app.example.com");
    }

    #[test]
    fn server_url_with_a_doubled_slash_before_the_rpc_path_has_no_trailing_slash() {
        let doubled = ServerUrl::parse("http://a//api/v1/rpc").unwrap();
        assert_eq!(doubled.base_url(), "http://a");
        assert_eq!(doubled, ServerUrl::parse("http://a/").unwrap());
        assert_eq!(ServerUrl::parse(&doubled.base_url()).unwrap(), doubled);
        let proxied = ServerUrl::parse("https://vm.example.com/boxcraft///api/v1/rpc/").unwrap();
        assert_eq!(proxied.base_url(), "https://vm.example.com/boxcraft");
    }

    #[test]
    fn server_url_rejects_invalid_or_ambiguous_inputs() {
        for bad in [
            "",
            "ssh://boxcraft-lab",
            "javascript:alert(1)",
            "http://127.0.0.1:8698/?token=abc",
            "http://127.0.0.1:8698/#frag",
            "http://user:pass@127.0.0.1:8698",
        ] {
            assert!(ServerUrl::parse(bad).is_err(), "expected failure for {bad:?}");
        }
    }

    #[test]
    fn controls_respect_capabilities_and_state() {
        let ro = Capabilities { managed_state: true, ..Capabilities::default() };
        assert!(available_controls(&ro, Some("running"), true).is_empty());

        let rw = Capabilities { managed_state: true, start_from_disk: true, power: true, ..Capabilities::default() };
        assert_eq!(available_controls(&rw, Some("off"), true), &[RemoteControl::Start]);
        assert_eq!(available_controls(&rw, Some("interrupted"), true), &[RemoteControl::Start]);
        assert_eq!(available_controls(&rw, Some("suspended"), true), &[RemoteControl::Start]);
        assert!(available_controls(&rw, Some("off"), false).is_empty());
        assert!(available_controls(&rw, Some("interrupted"), false).is_empty());
        assert!(available_controls(&ro, Some("interrupted"), true).is_empty());
        assert_eq!(available_controls(&rw, Some("running"), true), &[RemoteControl::Pause, RemoteControl::Shutdown]);
        assert_eq!(available_controls(&rw, Some("paused"), true), &[RemoteControl::Resume]);
        assert!(available_controls(&rw, None, true).is_empty());

        assert_eq!(RemoteControl::Start.label(), "Start from disk");
        assert_eq!(RemoteControl::Pause.label(), "Pause");
        assert_eq!(RemoteControl::Resume.label(), "Resume");
        assert_eq!(RemoteControl::Shutdown.label(), "Shut down");
    }

    #[test]
    fn host_fingerprint_normalization_and_verification_enforce_exact_identity() {
        let lower = format!("sha256:{}", "a1".repeat(32));
        let upper = format!("  SHA256:{} \n", "A1".repeat(32));
        let other = format!("sha256:{}", "b2".repeat(32));

        assert_eq!(normalize_host_fingerprint(&upper).unwrap(), lower);
        for bad in [
            "",
            "md5:1234",
            "sha256:short",
            &format!("sha256:{}", "zz".repeat(32)),
            &format!("sha256:{}a", "a1".repeat(32)),
        ] {
            assert!(normalize_host_fingerprint(bad).is_err(), "{bad:?}");
        }

        // Unpinned accepts absent or valid observed fingerprint, rejects malformed header.
        assert_eq!(verify_host_fingerprint(None, None).unwrap(), None);
        assert_eq!(verify_host_fingerprint(None, Some(&upper)).unwrap().as_deref(), Some(lower.as_str()));
        assert!(verify_host_fingerprint(None, Some("not-a-fingerprint")).unwrap_err().contains("malformed"));

        // Pinned requires matching observed header and rejects missing or mismatched hosts.
        assert_eq!(verify_host_fingerprint(Some(&upper), Some(&lower)).unwrap().as_deref(), Some(lower.as_str()));
        assert!(verify_host_fingerprint(Some(&lower), None).unwrap_err().contains("did not report"));
        assert!(verify_host_fingerprint(Some(&lower), Some(&other)).unwrap_err().contains("mismatch"));
    }
}
