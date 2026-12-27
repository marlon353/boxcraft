//! Scoped, expiring, revocable access grants and host identity fingerprint for `boxcraft-server`.
//!
//! Raw bearer tokens are generated with OS entropy, returned once on creation, and never written to
//! disk; only their SHA-256 digests are stored in the private grants file. Every authenticated
//! request checks the store fresh so newly created or revoked grants take effect immediately
//! without restarting `boxcraft-server web`.
use boxcraft_engine::MachineId;
use boxcraft_provider::Permissions;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub use boxcraft_remote::HOST_FINGERPRINT_HEADER;
pub const DEFAULT_TTL_SECONDS: u64 = 3600;
pub const MIN_TTL_SECONDS: u64 = 60;
pub const MAX_TTL_SECONDS: u64 = 30 * 24 * 3600;
pub const DEFAULT_PAIR_TTL_SECONDS: u64 = 300;
pub const MIN_PAIR_TTL_SECONDS: u64 = 30;
pub const MAX_PAIR_TTL_SECONDS: u64 = 900;

const STORE_VERSION: u32 = 1;
const MAX_STORE_BYTES: u64 = 256 * 1024;
const MAX_GRANTS: usize = 256;
const MAX_PENDING_PAIRS: usize = 32;
const MAX_LABEL_LEN: usize = 80;

pub type Failure = Box<dyn std::error::Error>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantStore {
    version: u32,
    host_fingerprint: String,
    #[serde(default)]
    grants: Vec<GrantRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_pairs: Vec<PendingPairRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingPairRecord {
    id: String,
    label: String,
    code_sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    machines: Vec<MachineId>,
    #[serde(default)]
    power: bool,
    #[serde(default)]
    preview: bool,
    #[serde(default)]
    input: bool,
    grant_ttl_seconds: u64,
    created_at: u64,
    expires_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantRecord {
    id: String,
    label: String,
    token_sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    machines: Vec<MachineId>,
    #[serde(default)]
    power: bool,
    #[serde(default)]
    preview: bool,
    #[serde(default)]
    input: bool,
    created_at: u64,
    expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revoked_at: Option<u64>,
}

pub struct CreateSpec {
    pub label: String,
    pub machines: Vec<MachineId>,
    pub power: bool,
    pub preview: bool,
    pub input: bool,
    pub ttl_seconds: u64,
}

/// Returned once when a grant is issued. The raw `token` is never stored or listed again.
#[derive(Debug, Serialize)]
pub struct IssuedGrant {
    pub id: String,
    pub label: String,
    pub token: String,
    pub host_fingerprint: String,
    pub machines: Vec<MachineId>,
    pub power: bool,
    pub preview: bool,
    pub input: bool,
    pub created_at: u64,
    pub expires_at: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct GrantSummary {
    pub id: String,
    pub label: String,
    pub machines: Vec<MachineId>,
    pub power: bool,
    pub preview: bool,
    pub input: bool,
    pub created_at: u64,
    pub expires_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<u64>,
    pub expired: bool,
    pub active: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct GrantListing {
    pub host_fingerprint: String,
    pub grants: Vec<GrantSummary>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RevokeOutcome {
    pub host_fingerprint: String,
    pub revoked_ids: Vec<String>,
}

pub struct CreatePairSpec {
    pub label: String,
    pub machines: Vec<MachineId>,
    pub power: bool,
    pub preview: bool,
    pub input: bool,
    pub grant_ttl_seconds: u64,
    pub code_ttl_seconds: u64,
}

/// Returned once when a one-time pairing code is created. Only its SHA-256 digest is stored.
#[derive(Debug, Serialize)]
pub struct IssuedPairCode {
    pub id: String,
    pub label: String,
    pub code: String,
    pub host_fingerprint: String,
    pub machines: Vec<MachineId>,
    pub power: bool,
    pub preview: bool,
    pub input: bool,
    pub grant_ttl_seconds: u64,
    pub created_at: u64,
    pub expires_at: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PairSummary {
    pub id: String,
    pub label: String,
    pub machines: Vec<MachineId>,
    pub power: bool,
    pub preview: bool,
    pub input: bool,
    pub grant_ttl_seconds: u64,
    pub created_at: u64,
    pub expires_at: u64,
    pub expired: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct PairListing {
    pub host_fingerprint: String,
    pub pending_pairs: Vec<PairSummary>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PairRedeemError {
    FingerprintMismatch { actual: String },
    InvalidOrExpired,
    LimitReached(String),
    Store(String),
}

pub struct AuthorizedGrant {
    pub permissions: Permissions,
    pub host_fingerprint: String,
}

pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn random_hex(bytes_len: usize) -> Result<Zeroizing<String>, Failure> {
    let mut raw = Zeroizing::new(vec![0u8; bytes_len]);
    getrandom::fill(&mut raw).map_err(|error| format!("No random source for credentials: {error}"))?;
    Ok(Zeroizing::new(hex_encode(&raw)))
}

fn sha256_hex(input: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input);
    hex_encode(&hasher.finalize())
}

fn is_lower_hex_64(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_fingerprint(text: &str) -> bool {
    text.strip_prefix("sha256:").is_some_and(is_lower_hex_64)
}

fn validate_label(raw: &str) -> Result<String, Failure> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_LABEL_LEN || !trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err("Grant label must be 1 to 80 printable ASCII characters.".into());
    }
    Ok(trimmed.to_owned())
}

fn validate_store(store: &GrantStore) -> Result<(), Failure> {
    if store.version != STORE_VERSION {
        return Err(format!("Unsupported grants store version {}", store.version).into());
    }
    if !valid_fingerprint(&store.host_fingerprint) {
        return Err("Grants store has an invalid host_fingerprint.".into());
    }
    if store.grants.len() > MAX_GRANTS {
        return Err(format!("Grants store exceeds maximum of {MAX_GRANTS} entries.").into());
    }
    if store.pending_pairs.len() > MAX_PENDING_PAIRS {
        return Err(format!("Grants store exceeds maximum of {MAX_PENDING_PAIRS} pending pairing codes.").into());
    }
    let mut seen = BTreeSet::new();
    for grant in &store.grants {
        if grant.id.is_empty() || !seen.insert(&grant.id) {
            return Err("Grants store contains an empty or duplicate grant ID.".into());
        }
        if !is_lower_hex_64(&grant.token_sha256) {
            return Err("Grants store contains an invalid token digest.".into());
        }
    }
    let mut seen_pairs = BTreeSet::new();
    for pair in &store.pending_pairs {
        if pair.id.is_empty() || !seen_pairs.insert(&pair.id) {
            return Err("Grants store contains an empty or duplicate pairing code ID.".into());
        }
        if !is_lower_hex_64(&pair.code_sha256) {
            return Err("Grants store contains an invalid pairing code digest.".into());
        }
        if !(MIN_TTL_SECONDS..=MAX_TTL_SECONDS).contains(&pair.grant_ttl_seconds) {
            return Err("Grants store contains an out-of-range pairing grant TTL.".into());
        }
    }
    Ok(())
}

fn check_private_regular_file(path: &Path) -> Result<(), Failure> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("The grants file must be a regular file, not a symlink or directory.".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err("The grants file must be readable only by you (chmod 600).".into());
        }
    }
    Ok(())
}

fn load_store(path: &Path) -> Result<GrantStore, Failure> {
    check_private_regular_file(path)?;
    let file = File::open(path)?;
    let mut buf = Vec::new();
    file.take(MAX_STORE_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_STORE_BYTES {
        return Err("The grants file exceeds the 256 KiB size limit.".into());
    }
    let store: GrantStore = serde_json::from_slice(&buf)?;
    validate_store(&store)?;
    Ok(store)
}

fn serialize_store(store: &GrantStore) -> Result<Vec<u8>, Failure> {
    validate_store(store)?;
    let mut bytes = serde_json::to_vec_pretty(store)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn save_store(path: &Path, store: &GrantStore) -> Result<(), Failure> {
    let bytes = serialize_store(store)?;
    if bytes.len() as u64 > MAX_STORE_BYTES {
        return Err("The grants file would exceed the 256 KiB size limit; leaving the existing store unchanged.".into());
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("Refusing to write grants store over a symlink or non-file.".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err("The grants file must be readable only by you (chmod 600).".into());
            }
        }
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let suffix = random_hex(8)?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("grants");
    let temp = parent.join(format!(".{file_name}.{}.tmp", *suffix));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);

    let mut file = options.open(&temp)?;
    let write_res = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

fn new_store() -> Result<GrantStore, Failure> {
    let secret = random_hex(32)?;
    let host_fingerprint = format!("sha256:{}", sha256_hex(secret.as_bytes()));
    Ok(GrantStore { version: STORE_VERSION, host_fingerprint, grants: Vec::new(), pending_pairs: Vec::new() })
}

fn random_pairing_code() -> Result<Zeroizing<String>, Failure> {
    let mut raw = Zeroizing::new([0u8; boxcraft_remote::PAIRING_CODE_LEN]);
    getrandom::fill(&mut *raw).map_err(|error| format!("No random source for pairing code: {error}"))?;
    let mut normalized = Zeroizing::new(String::with_capacity(boxcraft_remote::PAIRING_CODE_LEN));
    for &byte in raw.iter() {
        // 32-symbol alphabet divides 256 evenly: `byte & 31` is uniform with zero modulo bias.
        normalized.push(boxcraft_remote::PAIRING_CODE_ALPHABET[(byte & 31) as usize] as char);
    }
    Ok(normalized)
}

fn load_or_new_store(path: &Path) -> Result<GrantStore, Failure> {
    match fs::symlink_metadata(path) {
        Ok(_) => load_store(path),
        Err(error) if error.kind() == ErrorKind::NotFound => new_store(),
        Err(error) => Err(error.into()),
    }
}

fn validate_grant_ttl(ttl_seconds: u64) -> Result<(), Failure> {
    if !(MIN_TTL_SECONDS..=MAX_TTL_SECONDS).contains(&ttl_seconds) {
        return Err(format!(
            "Grant TTL must be between {MIN_TTL_SECONDS} seconds and {MAX_TTL_SECONDS} seconds (30 days)."
        )
        .into());
    }
    Ok(())
}

fn prune_inactive_grants(store: &mut GrantStore, now: u64) {
    store.grants.retain(|grant| grant.revoked_at.is_none() && now < grant.expires_at);
}

fn push_new_grant(store: &mut GrantStore, spec: CreateSpec, now: u64) -> Result<IssuedGrant, Failure> {
    let id = format!("gr_{}", *random_hex(12)?);
    let token = Zeroizing::new(format!("bcg_{}", *random_hex(32)?));
    let token_sha256 = sha256_hex(token.as_bytes());
    let machines: Vec<MachineId> = spec.machines.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
    let expires_at = now.saturating_add(spec.ttl_seconds);
    store.grants.push(GrantRecord {
        id: id.clone(),
        label: spec.label.clone(),
        token_sha256,
        machines: machines.clone(),
        power: spec.power,
        preview: spec.preview,
        input: spec.input,
        created_at: now,
        expires_at,
        revoked_at: None,
    });
    Ok(IssuedGrant {
        id,
        label: spec.label,
        token: (*token).clone(),
        host_fingerprint: store.host_fingerprint.clone(),
        machines,
        power: spec.power,
        preview: spec.preview,
        input: spec.input,
        created_at: now,
        expires_at,
    })
}

/// Issue a short-lived, single-use pairing code and store only its SHA-256 digest.
pub fn create_pair_code(path: &Path, spec: CreatePairSpec) -> Result<IssuedPairCode, Failure> {
    create_pair_code_at(path, spec, now_unix())
}

fn create_pair_code_at(path: &Path, spec: CreatePairSpec, now: u64) -> Result<IssuedPairCode, Failure> {
    let label = validate_label(&spec.label)?;
    validate_grant_ttl(spec.grant_ttl_seconds)?;
    if !(MIN_PAIR_TTL_SECONDS..=MAX_PAIR_TTL_SECONDS).contains(&spec.code_ttl_seconds) {
        return Err(format!(
            "Pairing code TTL must be between {MIN_PAIR_TTL_SECONDS} seconds and {MAX_PAIR_TTL_SECONDS} seconds (15 minutes)."
        )
        .into());
    }
    let mut store = load_or_new_store(path)?;
    store.pending_pairs.retain(|pair| now < pair.expires_at);
    if store.pending_pairs.len() >= MAX_PENDING_PAIRS {
        return Err(format!("Grants store has reached its {MAX_PENDING_PAIRS} pending pairing code limit.").into());
    }
    let id = format!("pr_{}", *random_hex(12)?);
    let normalized = random_pairing_code()?;
    let code_sha256 = sha256_hex(normalized.as_bytes());
    let machines: Vec<MachineId> = spec.machines.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
    let expires_at = now.saturating_add(spec.code_ttl_seconds);
    store.pending_pairs.push(PendingPairRecord {
        id: id.clone(),
        label: label.clone(),
        code_sha256,
        machines: machines.clone(),
        power: spec.power,
        preview: spec.preview,
        input: spec.input,
        grant_ttl_seconds: spec.grant_ttl_seconds,
        created_at: now,
        expires_at,
    });
    save_store(path, &store)?;
    Ok(IssuedPairCode {
        id,
        label,
        code: boxcraft_remote::format_pairing_code(&normalized),
        host_fingerprint: store.host_fingerprint,
        machines,
        power: spec.power,
        preview: spec.preview,
        input: spec.input,
        grant_ttl_seconds: spec.grant_ttl_seconds,
        created_at: now,
        expires_at,
    })
}

/// List pending pairing codes without exposing raw codes or hashes.
pub fn list_pair_codes(path: &Path) -> Result<PairListing, Failure> {
    list_pair_codes_at(path, now_unix())
}

fn list_pair_codes_at(path: &Path, now: u64) -> Result<PairListing, Failure> {
    let store = load_store(path)?;
    let pending_pairs = store
        .pending_pairs
        .into_iter()
        .map(|pair| PairSummary {
            id: pair.id,
            label: pair.label,
            machines: pair.machines,
            power: pair.power,
            preview: pair.preview,
            input: pair.input,
            grant_ttl_seconds: pair.grant_ttl_seconds,
            created_at: pair.created_at,
            expires_at: pair.expires_at,
            expired: now >= pair.expires_at,
        })
        .collect();
    Ok(PairListing { host_fingerprint: store.host_fingerprint, pending_pairs })
}

/// Cancel one pending pairing code by ID or all pending codes immediately.
pub fn revoke_pair_code(path: &Path, id: Option<&str>, all: bool) -> Result<RevokeOutcome, Failure> {
    let mut store = load_store(path)?;
    let mut revoked_ids = Vec::new();
    if all {
        revoked_ids.extend(store.pending_pairs.drain(..).map(|p| p.id));
    } else if let Some(target) = id {
        let Some(pos) = store.pending_pairs.iter().position(|p| p.id == target) else {
            return Err(format!("No pending pairing code with ID {target:?} found.").into());
        };
        revoked_ids.push(store.pending_pairs.remove(pos).id);
    } else {
        return Err("Pass --id PAIR_ID or --all to revoke pairing codes.".into());
    }
    save_store(path, &store)?;
    Ok(RevokeOutcome { host_fingerprint: store.host_fingerprint, revoked_ids })
}

/// Atomically consume a valid one-time pairing code (after verifying `expected_fingerprint` in
/// constant time) and issue a fresh scoped, expiring, revocable bearer grant.
pub fn redeem_pair_code(
    path: &Path,
    raw_code: &str,
    expected_fingerprint: &str,
    now: u64,
) -> Result<IssuedGrant, PairRedeemError> {
    let mut store = load_store(path).map_err(|error| PairRedeemError::Store(error.to_string()))?;
    let expected = boxcraft_remote::normalize_host_fingerprint(expected_fingerprint)
        .map_err(|_| PairRedeemError::FingerprintMismatch { actual: store.host_fingerprint.clone() })?;
    if !bool::from(expected.as_bytes().ct_eq(store.host_fingerprint.as_bytes())) {
        return Err(PairRedeemError::FingerprintMismatch { actual: store.host_fingerprint });
    }
    let normalized = Zeroizing::new(
        boxcraft_remote::normalize_pairing_code(raw_code).map_err(|_| PairRedeemError::InvalidOrExpired)?,
    );
    let presented = sha256_hex(normalized.as_bytes());
    let mut matched_idx: Option<usize> = None;
    for (idx, record) in store.pending_pairs.iter().enumerate() {
        if bool::from(presented.as_bytes().ct_eq(record.code_sha256.as_bytes())) {
            matched_idx = Some(idx);
        }
    }
    let Some(idx) = matched_idx else {
        return Err(PairRedeemError::InvalidOrExpired);
    };
    if now >= store.pending_pairs[idx].expires_at {
        store.pending_pairs.retain(|pair| now < pair.expires_at);
        let _ = save_store(path, &store);
        return Err(PairRedeemError::InvalidOrExpired);
    }
    if store.grants.len() >= MAX_GRANTS {
        prune_inactive_grants(&mut store, now);
    }
    if store.grants.len() >= MAX_GRANTS {
        return Err(PairRedeemError::LimitReached(format!("Grants store has reached its {MAX_GRANTS}-grant limit.")));
    }
    let pair = store.pending_pairs.remove(idx);
    store.pending_pairs.retain(|pending| now < pending.expires_at);

    let issued = push_new_grant(
        &mut store,
        CreateSpec {
            label: pair.label,
            machines: pair.machines,
            power: pair.power,
            preview: pair.preview,
            input: pair.input,
            ttl_seconds: pair.grant_ttl_seconds,
        },
        now,
    )
    .map_err(|error| PairRedeemError::Store(error.to_string()))?;
    let mut bytes_len =
        serialize_store(&store).map_err(|error| PairRedeemError::Store(error.to_string()))?.len() as u64;
    if bytes_len > MAX_STORE_BYTES {
        prune_inactive_grants(&mut store, now);
        bytes_len = serialize_store(&store).map_err(|error| PairRedeemError::Store(error.to_string()))?.len() as u64;
    }
    if bytes_len > MAX_STORE_BYTES {
        return Err(PairRedeemError::LimitReached(
            "The grants file would exceed the 256 KiB size limit; leaving the existing store unchanged.".into(),
        ));
    }
    save_store(path, &store).map_err(|error| PairRedeemError::Store(error.to_string()))?;
    Ok(issued)
}

/// Ensure a grants file exists (creating an empty store with a fresh host fingerprint if absent)
/// and return the stable `sha256:...` host fingerprint.
pub fn ensure_initialized(path: &Path) -> Result<String, Failure> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(load_store(path)?.host_fingerprint),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let store = new_store()?;
            save_store(path, &store)?;
            Ok(store.host_fingerprint)
        }
        Err(error) => Err(error.into()),
    }
}

/// Read the stable host fingerprint from an existing grants store without modifying it.
pub fn read_fingerprint(path: &Path) -> Result<String, Failure> {
    Ok(load_store(path)?.host_fingerprint)
}

/// Issue a new scoped, expiring bearer grant and persist only its SHA-256 digest.
pub fn create_grant(path: &Path, spec: CreateSpec) -> Result<IssuedGrant, Failure> {
    create_grant_at(path, spec, now_unix())
}

fn create_grant_at(path: &Path, spec: CreateSpec, now: u64) -> Result<IssuedGrant, Failure> {
    let label = validate_label(&spec.label)?;
    validate_grant_ttl(spec.ttl_seconds)?;
    let mut store = load_or_new_store(path)?;
    if store.grants.len() >= MAX_GRANTS {
        prune_inactive_grants(&mut store, now);
    }
    if store.grants.len() >= MAX_GRANTS {
        return Err(format!("Grants store has reached its {MAX_GRANTS}-grant limit.").into());
    }
    let issued = push_new_grant(&mut store, CreateSpec { label, ..spec }, now)?;
    if serialize_store(&store)?.len() as u64 > MAX_STORE_BYTES {
        store.pending_pairs.retain(|pair| now < pair.expires_at);
    }
    if serialize_store(&store)?.len() as u64 > MAX_STORE_BYTES {
        prune_inactive_grants(&mut store, now);
    }
    save_store(path, &store)?;
    Ok(issued)
}

/// List grant metadata without ever exposing tokens or token hashes.
pub fn list_grants(path: &Path) -> Result<GrantListing, Failure> {
    list_grants_at(path, now_unix())
}

fn list_grants_at(path: &Path, now: u64) -> Result<GrantListing, Failure> {
    let store = load_store(path)?;
    let grants = store
        .grants
        .into_iter()
        .map(|record| {
            let expired = now >= record.expires_at;
            let active = record.revoked_at.is_none() && !expired;
            GrantSummary {
                id: record.id,
                label: record.label,
                machines: record.machines,
                power: record.power,
                preview: record.preview,
                input: record.input,
                created_at: record.created_at,
                expires_at: record.expires_at,
                revoked_at: record.revoked_at,
                expired,
                active,
            }
        })
        .collect();
    Ok(GrantListing { host_fingerprint: store.host_fingerprint, grants })
}

/// Revoke one grant by ID or all active grants immediately.
pub fn revoke_grant(path: &Path, id: Option<&str>, all: bool) -> Result<RevokeOutcome, Failure> {
    revoke_grant_at(path, id, all, now_unix())
}

fn revoke_grant_at(path: &Path, id: Option<&str>, all: bool, now: u64) -> Result<RevokeOutcome, Failure> {
    let mut store = load_store(path)?;
    let mut revoked_ids = Vec::new();
    if all {
        for record in &mut store.grants {
            if record.revoked_at.is_none() {
                record.revoked_at = Some(now);
                revoked_ids.push(record.id.clone());
            }
        }
    } else if let Some(target) = id {
        let Some(record) = store.grants.iter_mut().find(|g| g.id == target) else {
            return Err(format!("No grant with ID {target:?} found.").into());
        };
        if record.revoked_at.is_none() {
            record.revoked_at = Some(now);
        }
        revoked_ids.push(record.id.clone());
    } else {
        return Err("Pass --id GRANT_ID or --all to revoke grants.".into());
    }
    // Marking `revoked_at` adds bytes to each revoked record. If a near-full store would cross
    // `MAX_STORE_BYTES`, drop already-expired pairing codes and inactive (revoked/expired) grant
    // records so revocation always succeeds and leaves the store readable.
    if serialize_store(&store)?.len() as u64 > MAX_STORE_BYTES {
        store.pending_pairs.retain(|pair| now < pair.expires_at);
    }
    if serialize_store(&store)?.len() as u64 > MAX_STORE_BYTES {
        prune_inactive_grants(&mut store, now);
    }
    save_store(path, &store)?;
    Ok(RevokeOutcome { host_fingerprint: store.host_fingerprint, revoked_ids })
}

/// Authenticate a bearer token against the live grants store using constant-time digest comparison.
/// Effective permissions are intersected with the server's ceiling flags so no grant can escalate
/// beyond what the server operator enabled.
pub fn authenticate(
    path: &Path,
    bearer: &[u8],
    ceiling: &Permissions,
    now: u64,
) -> Result<Option<AuthorizedGrant>, Failure> {
    let store = load_store(path)?;
    let presented = sha256_hex(bearer);
    let mut matched: Option<&GrantRecord> = None;
    for record in &store.grants {
        if bool::from(presented.as_bytes().ct_eq(record.token_sha256.as_bytes())) {
            matched = Some(record);
        }
    }
    let Some(record) = matched else {
        return Ok(None);
    };
    if record.revoked_at.is_some() || now >= record.expires_at {
        return Ok(None);
    }
    let machines = if record.machines.is_empty() { None } else { Some(record.machines.iter().copied().collect()) };
    Ok(Some(AuthorizedGrant {
        permissions: Permissions {
            power: ceiling.power && record.power,
            preview: ceiling.preview && record.preview,
            input: ceiling.input && record.input,
            machines,
        },
        host_fingerprint: store.host_fingerprint,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_lifecycle_enforces_hashing_scoping_ceiling_expiry_and_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let vm_a = MachineId::new_v4();
        let vm_b = MachineId::new_v4();

        let fp = ensure_initialized(&path).unwrap();
        assert!(valid_fingerprint(&fp));
        assert_eq!(read_fingerprint(&path).unwrap(), fp);

        let issued = create_grant_at(
            &path,
            CreateSpec {
                label: "Browser console".into(),
                machines: vec![vm_a, vm_a],
                power: true,
                preview: true,
                input: true,
                ttl_seconds: 600,
            },
            1_000,
        )
        .unwrap();
        assert_eq!(issued.host_fingerprint, fp);
        assert_eq!(issued.machines, vec![vm_a]);
        assert!(issued.token.starts_with("bcg_"));

        // Raw bearer token must never appear on disk.
        let raw_on_disk = fs::read_to_string(&path).unwrap();
        assert!(!raw_on_disk.contains(&issued.token));

        // Server ceiling intersects grant permissions (input=false on server blocks input even if granted).
        let ceiling = Permissions { power: true, preview: true, input: false, machines: None };
        let auth = authenticate(&path, issued.token.as_bytes(), &ceiling, 1_599).unwrap().unwrap();
        assert_eq!(auth.host_fingerprint, fp);
        assert!(auth.permissions.power);
        assert!(auth.permissions.preview);
        assert!(!auth.permissions.input);
        assert!(auth.permissions.allows_machine(vm_a));
        assert!(!auth.permissions.allows_machine(vm_b));

        // Expiration rejects at and after expires_at.
        assert!(authenticate(&path, issued.token.as_bytes(), &ceiling, 1_600).unwrap().is_none());

        // Listing never exposes token or hash and reports active/expired accurately.
        let active_list = list_grants_at(&path, 1_100).unwrap();
        assert_eq!(active_list.grants.len(), 1);
        assert!(active_list.grants[0].active);
        assert!(!active_list.grants[0].expired);
        assert!(!serde_json::to_string(&active_list).unwrap().contains(&issued.token));

        // Immediate revocation rejects even before expires_at.
        let revoked = revoke_grant_at(&path, Some(&issued.id), false, 1_200).unwrap();
        assert_eq!(revoked.revoked_ids, vec![issued.id.clone()]);
        assert!(authenticate(&path, issued.token.as_bytes(), &ceiling, 1_201).unwrap().is_none());
        assert!(!list_grants_at(&path, 1_201).unwrap().grants[0].active);

        // TTL bounds and bad labels are refused.
        assert!(
            create_grant_at(
                &path,
                CreateSpec {
                    label: "Short".into(),
                    machines: Vec::new(),
                    power: false,
                    preview: false,
                    input: false,
                    ttl_seconds: 10,
                },
                1_200
            )
            .is_err()
        );
        assert!(
            create_grant_at(
                &path,
                CreateSpec {
                    label: "bad\nlabel".into(),
                    machines: Vec::new(),
                    power: false,
                    preview: false,
                    input: false,
                    ttl_seconds: 600,
                },
                1_200
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_and_group_or_world_readable_grants_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        ensure_initialized(&real).unwrap();

        let link = dir.path().join("link.json");
        symlink(&real, &link).unwrap();
        assert!(read_fingerprint(&link).is_err());

        fs::set_permissions(&real, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_fingerprint(&real).is_err());
    }

    #[test]
    fn pairing_codes_enforce_fingerprint_single_use_expiry_and_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let vm = MachineId::new_v4();

        let issued = create_pair_code_at(
            &path,
            CreatePairSpec {
                label: "Remote Mac Browser".into(),
                machines: vec![vm],
                power: false,
                preview: true,
                input: true,
                grant_ttl_seconds: 1800,
                code_ttl_seconds: 300,
            },
            1_000,
        )
        .unwrap();
        assert!(issued.id.starts_with("pr_"));
        assert_eq!(issued.code.len(), 29); // 24 chars + 5 hyphens
        assert!(valid_fingerprint(&issued.host_fingerprint));

        // Raw pairing code must never appear on disk or in listings.
        let disk = fs::read_to_string(&path).unwrap();
        let raw_flat = boxcraft_remote::normalize_pairing_code(&issued.code).unwrap();
        assert!(!disk.contains(&issued.code) && !disk.contains(&raw_flat));
        let listed = list_pair_codes_at(&path, 1_010).unwrap();
        assert_eq!(listed.pending_pairs.len(), 1);
        assert!(!listed.pending_pairs[0].expired);
        assert!(!serde_json::to_string(&listed).unwrap().contains(&raw_flat));

        // Wrong fingerprint is rejected without consuming the one-time code.
        let wrong_fp = format!("sha256:{}", "00".repeat(32));
        assert_eq!(
            redeem_pair_code(&path, &issued.code, &wrong_fp, 1_050).unwrap_err(),
            PairRedeemError::FingerprintMismatch { actual: issued.host_fingerprint.clone() }
        );

        // Valid redemption (case/whitespace/hyphen-insensitive) issues a scoped grant and consumes the code.
        let redeemed =
            redeem_pair_code(&path, &issued.code.to_lowercase().replace('-', " "), &issued.host_fingerprint, 1_060)
                .unwrap();
        assert!(redeemed.id.starts_with("gr_"));
        assert!(redeemed.token.starts_with("bcg_"));
        assert_eq!(redeemed.machines, vec![vm]);
        assert!(!redeemed.power && redeemed.preview && redeemed.input);
        assert_eq!(redeemed.expires_at, 2_860);

        // Replaying the same code fails immediately.
        assert_eq!(
            redeem_pair_code(&path, &issued.code, &issued.host_fingerprint, 1_061).unwrap_err(),
            PairRedeemError::InvalidOrExpired
        );

        // The paired grant authenticates against the live store.
        let ceiling = Permissions { power: true, preview: true, input: true, machines: None };
        let auth = authenticate(&path, redeemed.token.as_bytes(), &ceiling, 1_100).unwrap().unwrap();
        assert!(!auth.permissions.power && auth.permissions.preview && auth.permissions.input);
        assert!(auth.permissions.allows_machine(vm));

        // Expired codes are rejected and pruned.
        let expiring = create_pair_code_at(
            &path,
            CreatePairSpec {
                label: "Expiring".into(),
                machines: Vec::new(),
                power: false,
                preview: false,
                input: false,
                grant_ttl_seconds: 600,
                code_ttl_seconds: 60,
            },
            2_000,
        )
        .unwrap();
        assert_eq!(
            redeem_pair_code(&path, &expiring.code, &expiring.host_fingerprint, 2_060).unwrap_err(),
            PairRedeemError::InvalidOrExpired
        );

        // Explicit revocation cancels a pending code before redemption.
        let to_cancel = create_pair_code_at(
            &path,
            CreatePairSpec {
                label: "Cancelled".into(),
                machines: Vec::new(),
                power: false,
                preview: false,
                input: false,
                grant_ttl_seconds: 600,
                code_ttl_seconds: 300,
            },
            2_100,
        )
        .unwrap();
        let revoked = revoke_pair_code(&path, Some(&to_cancel.id), false).unwrap();
        assert_eq!(revoked.revoked_ids, vec![to_cancel.id]);
        assert_eq!(
            redeem_pair_code(&path, &to_cancel.code, &to_cancel.host_fingerprint, 2_110).unwrap_err(),
            PairRedeemError::InvalidOrExpired
        );
    }

    #[test]
    fn grants_store_refuses_writes_over_256_kib_and_revoke_all_stays_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let fp = ensure_initialized(&path).unwrap();
        let machines: Vec<MachineId> = (0..24).map(|_| MachineId::new_v4()).collect();
        let mut issued = Vec::new();
        let mut refused = None;

        for idx in 0..MAX_GRANTS {
            let res = create_grant_at(
                &path,
                CreateSpec {
                    label: format!("Scoped grant {idx}"),
                    machines: machines.clone(),
                    power: true,
                    preview: true,
                    input: false,
                    ttl_seconds: 3600,
                },
                1_000,
            );
            match res {
                Ok(grant) => issued.push(grant),
                Err(err) => {
                    refused = Some(err.to_string());
                    break;
                }
            }
        }
        let err = refused.expect("multi-machine grants should hit the 256 KiB cap before 256 grants");
        assert!(err.contains("256 KiB"), "{err}");
        assert!(!issued.is_empty());

        // Existing store stays readable, <= 256 KiB, with the same fingerprint and working tokens.
        let size_before_revoke = fs::metadata(&path).unwrap().len();
        assert!(size_before_revoke <= MAX_STORE_BYTES, "{size_before_revoke}");
        assert_eq!(read_fingerprint(&path).unwrap(), fp);
        let listed = list_grants_at(&path, 1_050).unwrap();
        assert_eq!(listed.grants.len(), issued.len());
        let ceiling = Permissions { power: true, preview: true, input: false, machines: None };
        assert!(authenticate(&path, issued[0].token.as_bytes(), &ceiling, 1_050).unwrap().is_some());

        // Revoking every grant in a near-full store succeeds without crossing 256 KiB and invalidates all tokens.
        let revoked = revoke_grant_at(&path, None, true, 1_100).unwrap();
        assert_eq!(revoked.revoked_ids.len(), issued.len());
        assert_eq!(revoked.host_fingerprint, fp);
        assert!(fs::metadata(&path).unwrap().len() <= MAX_STORE_BYTES);
        assert_eq!(read_fingerprint(&path).unwrap(), fp);
        assert!(list_grants_at(&path, 1_101).is_ok());
        assert!(authenticate(&path, issued[0].token.as_bytes(), &ceiling, 1_101).unwrap().is_none());

        // Control: a hand-crafted file larger than 256 KiB is still refused on load.
        let oversized = dir.path().join("oversized.json");
        ensure_initialized(&oversized).unwrap();
        let padding = " ".repeat((MAX_STORE_BYTES as usize) + 64);
        fs::write(&oversized, format!("{{\"version\":1,\"host_fingerprint\":\"{fp}\",\"grants\":[]}}{padding}"))
            .unwrap();
        assert!(list_grants_at(&oversized, 1_100).unwrap_err().to_string().contains("256 KiB"));
    }

    #[test]
    fn expired_and_revoked_grants_are_pruned_before_enforcing_max_grants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grants.json");
        let fp = ensure_initialized(&path).unwrap();
        let ceiling = Permissions { power: true, preview: true, input: true, machines: None };

        // Fill the store with 256 active grants.
        let mut first_batch = Vec::with_capacity(MAX_GRANTS);
        for idx in 0..MAX_GRANTS {
            let grant = create_grant_at(
                &path,
                CreateSpec {
                    label: format!("job-{idx}"),
                    machines: Vec::new(),
                    power: false,
                    preview: true,
                    input: false,
                    ttl_seconds: 60,
                },
                1_000,
            )
            .unwrap();
            first_batch.push(grant);
        }

        // Control: while all 256 are active, both grant create and pairing redemption refuse.
        let pair = create_pair_code_at(
            &path,
            CreatePairSpec {
                label: "paired".into(),
                machines: Vec::new(),
                power: false,
                preview: true,
                input: false,
                grant_ttl_seconds: 600,
                code_ttl_seconds: 300,
            },
            1_010,
        )
        .unwrap();
        assert!(
            create_grant_at(
                &path,
                CreateSpec {
                    label: "overflow".into(),
                    machines: Vec::new(),
                    power: false,
                    preview: false,
                    input: false,
                    ttl_seconds: 600,
                },
                1_020,
            )
            .is_err()
        );
        assert!(matches!(redeem_pair_code(&path, &pair.code, &fp, 1_020), Err(PairRedeemError::LimitReached(_))));

        // Once the 256 grants expire, issuing a new grant prunes them and preserves host fingerprint.
        let after_expiry = create_grant_at(
            &path,
            CreateSpec {
                label: "after-expiry".into(),
                machines: Vec::new(),
                power: false,
                preview: true,
                input: false,
                ttl_seconds: 600,
            },
            1_061,
        )
        .unwrap();
        assert_eq!(after_expiry.host_fingerprint, fp);
        assert_eq!(read_fingerprint(&path).unwrap(), fp);
        assert_eq!(list_grants_at(&path, 1_061).unwrap().grants.len(), 1);
        assert!(authenticate(&path, first_batch[0].token.as_bytes(), &ceiling, 1_061).unwrap().is_none());
        assert!(authenticate(&path, after_expiry.token.as_bytes(), &ceiling, 1_061).unwrap().is_some());

        // Refill to 256 active grants, revoke them all, and verify pairing redemption prunes them too.
        for idx in 1..MAX_GRANTS {
            create_grant_at(
                &path,
                CreateSpec {
                    label: format!("rev-{idx}"),
                    machines: Vec::new(),
                    power: false,
                    preview: false,
                    input: false,
                    ttl_seconds: 600,
                },
                1_062,
            )
            .unwrap();
        }
        revoke_grant_at(&path, None, true, 1_063).unwrap();
        let redeemed = redeem_pair_code(&path, &pair.code, &fp, 1_064).unwrap();
        assert_eq!(redeemed.host_fingerprint, fp);
        assert_eq!(read_fingerprint(&path).unwrap(), fp);
        assert_eq!(list_grants_at(&path, 1_064).unwrap().grants.len(), 1);
        assert!(authenticate(&path, after_expiry.token.as_bytes(), &ceiling, 1_064).unwrap().is_none());
        assert!(authenticate(&path, redeemed.token.as_bytes(), &ceiling, 1_064).unwrap().is_some());
    }
}
