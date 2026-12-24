// One name for the hosts where QEMU runs guests headless and keeps QCOW2 disks, as in boxcraft-host.
// Also bakes the contributor credits into the binary as static tables, so nothing is read at run time:
// contributors/contributors.json holds the commit statistics per GitHub username and marks whose
// contributors/people.toml entry is verified, and people.toml holds the names people chose for
// themselves. A missing or malformed file gives empty tables, or no names, and a build warning.
use std::fmt::Write as _;
use std::path::Path;

use serde_json::Value;

fn main() {
    build_version();
    credits();
    println!("cargo::rustc-check-cfg=cfg(qemu_host)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if matches!((os.as_str(), arch.as_str()), ("linux", "x86_64") | ("macos", "aarch64") | ("windows", "x86_64")) {
        println!("cargo::rustc-cfg=qemu_host");
    }
}

// The Linux packager passes the same prepared identity to the desktop and both headless programs.
// Emit one compile-time value for headless clients and any engine-generated metadata.
fn build_version() {
    for name in ["BOXCRAFT_BUILD_CHANNEL", "BOXCRAFT_VERSION", "BOXCRAFT_OVERRIDE_VERSION", "BOXCRAFT_BUILD_LABEL"] {
        println!("cargo::rerun-if-env-changed={name}");
    }
    let nightly = std::env::var("BOXCRAFT_BUILD_CHANNEL").as_deref() == Ok("nightly-v1");
    let version = if nightly {
        let prepared = std::env::var("BOXCRAFT_VERSION").ok();
        let overridden = std::env::var("BOXCRAFT_OVERRIDE_VERSION").ok();
        if let (Some(prepared), Some(overridden)) = (&prepared, &overridden)
            && prepared != overridden
        {
            eprintln!("BOXCRAFT_VERSION and BOXCRAFT_OVERRIDE_VERSION disagree");
            std::process::exit(1);
        }
        let Some(version) = overridden.or(prepared).filter(|version| is_nightly_version(version)) else {
            eprintln!("nightly-v1 requires BOXCRAFT_VERSION to be X.Y.Z-nightly.YYYYMMDD.<run>.<attempt>.g<sha12>");
            std::process::exit(1);
        };
        version
    } else {
        env!("CARGO_PKG_VERSION").to_owned()
    };
    println!("cargo::rustc-env=BOXCRAFT_ENGINE_BUILD_VERSION={version}");

    // Like the desktop, mark local builds in --version without changing the nightly identity.
    let display = if nightly {
        version
    } else {
        match std::env::var("BOXCRAFT_BUILD_LABEL") {
            Ok(label) if label.is_empty() => version,
            Ok(label)
                if !label.starts_with('.')
                    && !label.ends_with('.')
                    && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.') =>
            {
                format!("{version} ({label})")
            }
            Err(std::env::VarError::NotPresent) => version,
            _ => {
                eprintln!("BOXCRAFT_BUILD_LABEL may hold only ASCII letters, digits and inner dots");
                std::process::exit(1);
            }
        }
    };
    println!("cargo::rustc-env=BOXCRAFT_ENGINE_DISPLAY_VERSION={display}");
}

fn is_nightly_version(version: &str) -> bool {
    let Some((base, suffix)) = version.split_once("-nightly.") else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut parts = suffix.split('.');
    base.split('.').count() == 3
        && base.split('.').all(digits)
        && parts.next().is_some_and(|s| s.len() == 8 && digits(s))
        && parts.next().is_some_and(digits)
        && parts.next().is_some_and(digits)
        && parts
            .next()
            .and_then(|s| s.strip_prefix('g'))
            .is_some_and(|sha| sha.len() == 12 && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        && parts.next().is_none()
}

fn credits() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contributors");
    let json = read(&dir.join("contributors.json"), "About shows no contributors", |text| {
        serde_json::from_str::<Value>(text).map_err(|e| e.to_string())
    })
    .unwrap_or(Value::Null);
    let people = read(&dir.join("people.toml"), "contributors are shown by username only", |text| {
        text.parse::<toml::Table>().map_err(|e| e.to_string())
    })
    .unwrap_or_default();
    let out = Path::new(&std::env::var_os("OUT_DIR").unwrap_or_default()).join("credits.rs");
    if let Err(error) = std::fs::write(&out, generate(&json, &people)) {
        println!("cargo::warning=writing {}: {error}", out.display());
    }
}

fn read<T>(path: &Path, fallback: &str, parse: impl Fn(&str) -> Result<T, String>) -> Option<T> {
    println!("cargo::rerun-if-changed={}", path.display());
    let parsed = std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|text| parse(&text));
    if let Err(error) = &parsed {
        println!("cargo::warning={}: {error}; {fallback}", path.display());
    }
    parsed.ok()
}

/// A non-empty name as a Rust `Option<&str>` literal.
fn name(value: Option<&str>) -> String {
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => format!("Some({name:?})"),
        None => "None".into(),
    }
}

fn text(value: &Value, key: &str) -> String {
    format!("{:?}", value.get(key).and_then(Value::as_str).unwrap_or(""))
}

fn count(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn rows(json: &Value, key: &str) -> Vec<Value> {
    json.get(key).and_then(Value::as_array).cloned().unwrap_or_default()
}

fn generate(json: &Value, people: &toml::Table) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "pub static TOTAL_COMMITS: u64 = {};", count(json, "commits"));
    let _ = writeln!(out, "pub static CONTRIBUTORS: &[Contributor] = &[");
    for row in rows(json, "contributors") {
        let login = row.get("login").and_then(Value::as_str).unwrap_or("");
        if login.is_empty() {
            continue;
        }
        // Names come only from an entry the snapshot marks as verified and self-chosen.
        let verified = row.get("people_entry").and_then(Value::as_bool) == Some(true);
        let entry = people.get("people").and_then(|all| all.get(login)).filter(|_| verified);
        let field = |key: &str| entry.and_then(|e| e.get(key)).and_then(toml::Value::as_str);
        let synced = entry.and_then(|e| e.get("sync_github_name")).and_then(toml::Value::as_bool) == Some(true);
        let display = field("display_name")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| row.get("github_name").and_then(Value::as_str).filter(|_| synced));
        let _ = writeln!(
            out,
            "    Contributor {{ login: {login:?}, display_name: {}, real_name: {}, prs: {}, commits: {}, \
             lines_added: {}, lines_deleted: {}, binary_added: {}, binary_deleted: {}, first_commit: {}, \
             last_commit: {} }},",
            name(display),
            name(field("real_name")),
            count(&row, "prs"),
            count(&row, "commits"),
            count(&row, "lines_added"),
            count(&row, "lines_deleted"),
            count(&row, "binary_added"),
            count(&row, "binary_deleted"),
            text(&row, "first_commit"),
            text(&row, "last_commit"),
        );
    }
    let _ = writeln!(out, "];");
    let _ = writeln!(out, "pub static MODELS: &[Model] = &[");
    for row in rows(json, "models") {
        let _ = writeln!(
            out,
            "    Model {{ company: {}, model: {}, version: {}, commits: {}, lines_added: {}, lines_deleted: {} }},",
            text(&row, "company"),
            text(&row, "model"),
            text(&row, "version"),
            count(&row, "commits"),
            count(&row, "lines_added"),
            count(&row, "lines_deleted"),
        );
    }
    let _ = writeln!(out, "];");
    out
}
