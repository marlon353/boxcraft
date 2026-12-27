//! QEMU CPU model discovery (`query-cpu-definitions`), migratable `host-model` selection,
//! and host-supported x86 CPU security flaw mitigation flags. Every probe here is read-only
//! and runs QEMU stopped (`-S`, `-display none`) with no guest disks or network.
use boxcraft_model::{Architecture, CpuModel, Definition};
use serde::Serialize;
use serde_json::{Map, Value};
use std::borrow::Borrow;
use std::sync::Mutex;

/// Curated x86 CPU security flaw mitigation flags checked against QEMU's full `host` expansion.
/// Only flags reported `true` on this host are added when `processor.mitigations` is enabled.
pub const MITIGATION_FLAGS: &[&str] = &[
    "spec-ctrl",
    "ibpb",
    "ibrs",
    "stibp",
    "ssbd",
    "md-clear",
    "flush-l1d",
    "arch-capabilities",
    "amd-ssbd",
    "amd-stibp",
    "virt-ssbd",
    "pschange-mc-no",
    "sbdr-ssdp-no",
    "fbsdp-no",
    "psdp-no",
    "gds-no",
    "taa-no",
    "tsx-ctrl",
    "fb-clear",
    "rfds-no",
    "bhi-no",
];

/// One named CPU model reported by QEMU's `query-cpu-definitions`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CpuDefinition {
    pub name: String,
    pub runnable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_features: Vec<String>,
    pub migration_safe: bool,
    pub deprecated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_of: Option<String>,
}

/// Host CPU model and mitigation capabilities probed from QEMU's QMP monitor.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct HostCpuReport {
    /// True when QEMU answered `query-cpu-definitions` on this host.
    pub supported: bool,
    /// Accelerator used for the probe (e.g. `kvm`, `whpx`, or `tcg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accel: Option<String>,
    /// Best runnable, migration-safe named x86-64 QEMU CPU model matching this host (`host-model`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_model: Option<String>,
    /// x86 CPU security flaw mitigation flags supported by this host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_mitigations: Vec<String>,
    /// True when host CPU expansion succeeded and `host_mitigations` was verified against this host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mitigations_probed: bool,
    /// Named CPU models reported by QEMU, runnable ones first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<CpuDefinition>,
    /// Reason when probing failed or is unavailable on this host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

struct CachedProbe {
    report: HostCpuReport,
    complete: bool,
}

static CACHE: Mutex<Option<CachedProbe>> = Mutex::new(None);

/// Return the last complete cached CPU probe without spawning QEMU.
pub fn cached_probe() -> Option<HostCpuReport> {
    CACHE.lock().ok().and_then(|guard| guard.as_ref().filter(|entry| entry.complete).map(|entry| entry.report.clone()))
}

/// Cached per-process CPU model probe. Complete probes are cached; failed, timed-out, or
/// incomplete native host-expansion probes can be retried on a later call.
pub fn probe() -> HostCpuReport {
    if let Some(report) = cached_probe() {
        return report;
    }
    let (report, complete) = probe_uncached();
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some(CachedProbe { report: report.clone(), complete });
    }
    report
}

/// Probe a specific QEMU binary under software emulation (`tcg`), caching successful reports per path.
#[cfg(qemu_host)]
pub(crate) fn probe_tcg(qemu: &std::path::Path) -> HostCpuReport {
    use std::collections::HashMap;
    static TCG_CACHE: Mutex<Option<HashMap<std::path::PathBuf, HostCpuReport>>> = Mutex::new(None);
    if let Ok(guard) = TCG_CACHE.lock()
        && let Some(report) = guard.as_ref().and_then(|map| map.get(qemu))
    {
        return report.clone();
    }
    let report = probe_qemu_with_timeout(qemu, "tcg", false, std::time::Duration::from_secs(5));
    if report.supported
        && let Ok(mut guard) = TCG_CACHE.lock()
    {
        guard.get_or_insert_with(HashMap::new).insert(qemu.to_path_buf(), report.clone());
    }
    report
}

#[cfg(not(qemu_host))]
pub(crate) fn probe_tcg(_qemu: &std::path::Path) -> HostCpuReport {
    probe_uncached().0
}

#[cfg(not(qemu_host))]
fn probe_uncached() -> (HostCpuReport, bool) {
    (
        HostCpuReport {
            supported: false,
            note: Some("QEMU x86-64 CPU model discovery is only available on QEMU-capable hosts.".into()),
            ..Default::default()
        },
        false,
    )
}

#[cfg(qemu_host)]
fn probe_uncached() -> (HostCpuReport, bool) {
    let (qemu, accel, native_x86_64) = match probe_target() {
        Ok(target) => target,
        Err(note) => {
            return (HostCpuReport { supported: false, note: Some(note), ..Default::default() }, false);
        }
    };
    let report = probe_qemu_with_timeout(&qemu, accel, native_x86_64, std::time::Duration::from_secs(5));
    let complete = report.supported && (!native_x86_64 || report.mitigations_probed);
    (report, complete)
}

#[cfg(qemu_host)]
fn probe_target() -> Result<(std::path::PathBuf, &'static str, bool), String> {
    #[cfg(target_os = "windows")]
    {
        let found = crate::windows::qemu()?;
        Ok((found.path, "whpx:tcg", true))
    }
    #[cfg(target_os = "macos")]
    {
        let qemu = boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuX86_64)
            .map(|found| found.path)
            .ok_or_else(|| "qemu-system-x86_64 is not installed on this computer.".to_owned())?;
        Ok((qemu, "tcg", cfg!(target_arch = "x86_64")))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let qemu = boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuX86_64)
            .map(|found| found.path)
            .ok_or_else(|| "qemu-system-x86_64 is not installed on this computer.".to_owned())?;
        let kvm = matches!(crate::platform::probe().1, crate::Status::Available { .. });
        let accel = if kvm { "kvm" } else { "tcg" };
        Ok((qemu, accel, kvm && cfg!(target_arch = "x86_64")))
    }
}

/// Parse QEMU's `query-cpu-definitions` return array into structured definitions.
pub(crate) fn parse_cpu_definitions(reply: &Value) -> Vec<CpuDefinition> {
    let Some(items) = reply.get("return").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut defs = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else { continue };
        if !CpuModel::is_valid_name(name) {
            continue;
        }
        let unavailable_features: Vec<String> = item
            .get("unavailable-features")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let runnable = unavailable_features.is_empty();
        let migration_safe = item.get("migration-safe").and_then(Value::as_bool).unwrap_or(false);
        let deprecated = item.get("deprecated").and_then(Value::as_bool).unwrap_or(false);
        let alias_of = item.get("alias-of").and_then(Value::as_str).map(str::to_owned);
        defs.push(CpuDefinition {
            name: name.to_owned(),
            runnable,
            unavailable_features,
            migration_safe,
            deprecated,
            alias_of,
        });
    }
    defs.sort_by(|a, b| b.runnable.cmp(&a.runnable).then_with(|| a.name.cmp(&b.name)));
    defs
}

/// Extract host-supported security flaw mitigation flags from `query-cpu-model-expansion` props.
pub(crate) fn parse_host_mitigations(props: &Map<String, Value>) -> Vec<String> {
    MITIGATION_FLAGS
        .iter()
        .filter(|&&flag| props.get(flag).and_then(Value::as_bool) == Some(true))
        .map(|&flag| flag.to_owned())
        .collect()
}

/// Select the best runnable, migration-safe, non-deprecated, non-alias 64-bit named CPU model
/// matching this host's vendor and maximum overlapping feature flags.
pub(crate) fn select_host_model(
    defs: &[CpuDefinition],
    host_props: &Map<String, Value>,
    expansions: &[(String, Map<String, Value>)],
) -> Option<String> {
    let host_vendor = host_props.get("vendor").and_then(Value::as_str);
    let mut best: Option<((u8, usize, &str), &str)> = None;
    for (name, props) in expansions {
        if !defs.iter().any(|d| d.name == *name && is_host_model_candidate(d)) {
            continue;
        }
        // Only 64-bit models (`lm = true`) qualify for x86-64 host-model.
        if props.get("lm").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let vendor_match =
            u8::from(host_vendor.is_some_and(|v| props.get("vendor").and_then(Value::as_str) == Some(v)));
        let score = props
            .iter()
            .filter(|(k, v)| v.as_bool() == Some(true) && host_props.get(*k).and_then(Value::as_bool) == Some(true))
            .count();
        let rank = (vendor_match, score, name.as_str());
        if best.is_none_or(|(prev, _)| rank > prev) {
            best = Some((rank, name.as_str()));
        }
    }
    best.map(|(_, name)| name.to_owned())
}

fn is_host_model_candidate(def: &CpuDefinition) -> bool {
    def.runnable
        && def.migration_safe
        && !def.deprecated
        && def.alias_of.is_none()
        && !matches!(def.name.as_str(), "base" | "host" | "max")
}

/// Resolve the base QEMU `-cpu` model name for `cfg` against `report`, refusing models this host
/// cannot run with QEMU's exact unavailable-features reason.
pub fn resolve_cpu_model(cfg: &Definition, report: &HostCpuReport, emulated_x86_64: bool) -> Result<String, String> {
    match &cfg.processor.model {
        CpuModel::Host => Ok(if emulated_x86_64 { "max".into() } else { "host".into() }),
        CpuModel::Baseline => Ok(if emulated_x86_64 { "Nehalem-v1,+nx".into() } else { "Nehalem".into() }),
        CpuModel::HostModel => {
            if emulated_x86_64 {
                return Err(
                    "Copy host CPU configuration (host-model) needs native x86-64 virtualization. Under x86-64 software emulation, choose Emulator maximum, Baseline, or a named CPU model."
                        .into(),
                );
            }
            if let Some(model) = &report.host_model {
                Ok(model.clone())
            } else if report.supported {
                Err("QEMU on this host did not report a runnable migratable host CPU model.".into())
            } else {
                Err(report
                    .note
                    .clone()
                    .unwrap_or_else(|| "Could not probe QEMU CPU models on this host for host-model.".into()))
            }
        }
        CpuModel::Named(name) => {
            if !report.supported {
                return Err(report.note.clone().unwrap_or_else(|| {
                    format!("Could not probe QEMU CPU models on this host to verify CPU model {name}.")
                }));
            }
            if let Some(def) = report.models.iter().find(|d| d.name == *name) {
                if def.runnable {
                    Ok(def.name.clone())
                } else {
                    Err(format!(
                        "This host cannot run CPU model {name}: QEMU reports missing host features {}",
                        def.unavailable_features.join(", ")
                    ))
                }
            } else {
                Err(format!(
                    "QEMU on this host does not offer CPU model {name}. Run `boxcraft-cli cpu-models` to see available models."
                ))
            }
        }
    }
}

/// Host mitigation flags to append to `-cpu` when `cfg.processor.mitigations` is enabled.
pub fn resolve_mitigations(cfg: &Definition, report: &HostCpuReport, emulated_x86_64: bool) -> Vec<String> {
    if !cfg.processor.mitigations || emulated_x86_64 || cfg.architecture.resolved() == Architecture::Aarch64 {
        return Vec::new();
    }
    report.host_mitigations.clone()
}

/// Check whether `cfg.processor.model` and (when required) `cfg.processor.mitigations` can be honored
/// on this host, returning `Ok(())` when allowed or QEMU's exact refusal reason.
pub fn check_cpu_model(cfg: &Definition, emulated_x86_64: bool, require_probe: bool) -> Result<(), String> {
    check_cpu_model_with_report(cfg, emulated_x86_64, require_probe, probe)
}

/// Pure testable variant of [`check_cpu_model`] that takes a lazy report provider so callers never
/// spawn QEMU when `Host` / `Baseline` without mitigations is selected.
pub fn check_cpu_model_with_report<R: Borrow<HostCpuReport>>(
    cfg: &Definition,
    emulated_x86_64: bool,
    require_probe: bool,
    get_report: impl FnOnce() -> R,
) -> Result<(), String> {
    if cfg.architecture.resolved() == Architecture::Aarch64 {
        return Ok(());
    }
    let needs_model = matches!(cfg.processor.model, CpuModel::HostModel | CpuModel::Named(_));
    let needs_mitigations = cfg.processor.mitigations && !emulated_x86_64 && require_probe;
    if !needs_model && !needs_mitigations {
        return Ok(());
    }
    if matches!(cfg.processor.model, CpuModel::HostModel) && emulated_x86_64 {
        return Err(
            "Copy host CPU configuration (host-model) needs native x86-64 virtualization. Under x86-64 software emulation, choose Emulator maximum, Baseline, or a named CPU model."
                .into(),
        );
    }
    let report = get_report();
    let report = report.borrow();
    if !report.supported && !require_probe {
        return Ok(());
    }
    if needs_model {
        resolve_cpu_model(cfg, report, emulated_x86_64)?;
    }
    if needs_mitigations && (!report.supported || !report.mitigations_probed) {
        return Err(report.note.clone().unwrap_or_else(|| {
            "Could not verify host CPU security flaw mitigation flags from QEMU; turn off CPU mitigations or check the QEMU installation."
                .into()
        }));
    }
    Ok(())
}

#[cfg(qemu_host)]
fn probe_qemu_with_timeout(
    qemu: &std::path::Path,
    accel: &str,
    native_x86_64: bool,
    timeout: std::time::Duration,
) -> HostCpuReport {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    let mut child = match Command::new(qemu)
        .args([
            "-no-user-config",
            "-nodefaults",
            "-S",
            "-display",
            "none",
            "-machine",
            &format!("q35,accel={accel}"),
            "-qmp",
            "stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            return HostCpuReport {
                supported: false,
                note: Some(format!("Failed to launch QEMU CPU probe: {err}")),
                ..Default::default()
            };
        }
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return HostCpuReport {
            supported: false,
            note: Some("QEMU CPU probe had no stdin pipe.".into()),
            ..Default::default()
        };
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return HostCpuReport {
            supported: false,
            note: Some("QEMU CPU probe had no stdout pipe.".into()),
            ..Default::default()
        };
    };

    let accel_owned = accel.to_owned();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let read_reply = |reader: &mut BufReader<_>| -> Option<Value> {
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).ok()?;
                if n == 0 {
                    return None;
                }
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                if msg.get("QMP").is_some() || msg.get("return").is_some() || msg.get("error").is_some() {
                    return Some(msg);
                }
            }
        };
        let send = |stdin: &mut std::process::ChildStdin, cmd: &Value| -> bool {
            writeln!(stdin, "{cmd}").is_ok() && stdin.flush().is_ok()
        };

        // QMP greeting + capabilities handshake.
        let Some(greeting) = read_reply(&mut reader) else {
            let _ = tx.send(HostCpuReport {
                supported: false,
                note: Some("QEMU CPU probe exited before QMP greeting.".into()),
                ..Default::default()
            });
            return;
        };
        if greeting.get("QMP").is_none()
            || !send(&mut stdin, &serde_json::json!({"execute": "qmp_capabilities"}))
            || read_reply(&mut reader).is_none()
        {
            let _ = tx.send(HostCpuReport {
                supported: false,
                note: Some("QEMU CPU probe failed QMP handshake.".into()),
                ..Default::default()
            });
            return;
        }

        if !send(&mut stdin, &serde_json::json!({"execute": "query-cpu-definitions"})) {
            let _ = tx.send(HostCpuReport {
                supported: false,
                note: Some("Failed to query QEMU CPU definitions.".into()),
                ..Default::default()
            });
            return;
        }
        let Some(defs_reply) = read_reply(&mut reader) else {
            let _ = tx.send(HostCpuReport {
                supported: false,
                note: Some("QEMU returned no reply to query-cpu-definitions.".into()),
                ..Default::default()
            });
            return;
        };
        let models = parse_cpu_definitions(&defs_reply);
        if models.is_empty() {
            let _ = send(&mut stdin, &serde_json::json!({"execute": "quit"}));
            let _ = tx.send(HostCpuReport {
                supported: false,
                accel: Some(accel_owned),
                note: Some("QEMU returned no CPU definitions.".into()),
                ..Default::default()
            });
            return;
        }

        let mut host_mitigations = Vec::new();
        let mut mitigations_probed = false;
        let mut host_model = None;
        if native_x86_64
            && send(
                &mut stdin,
                &serde_json::json!({"execute": "query-cpu-model-expansion", "arguments": {"type": "full", "model": {"name": "host"}}}),
            )
            && let Some(host_reply) = read_reply(&mut reader)
            && let Some(host_props) = host_reply
                .get("return")
                .and_then(|r| r.get("model"))
                .and_then(|m| m.get("props"))
                .and_then(Value::as_object)
        {
            host_mitigations = parse_host_mitigations(host_props);
            mitigations_probed = true;
            let mut expansions = Vec::new();
            for def in models.iter().filter(|d| is_host_model_candidate(d)) {
                let req = serde_json::json!({
                    "execute": "query-cpu-model-expansion",
                    "arguments": {"type": "full", "model": {"name": def.name}}
                });
                if !send(&mut stdin, &req) {
                    break;
                }
                if let Some(reply) = read_reply(&mut reader)
                    && let Some(props) = reply
                        .get("return")
                        .and_then(|r| r.get("model"))
                        .and_then(|m| m.get("props"))
                        .and_then(Value::as_object)
                {
                    expansions.push((def.name.clone(), props.clone()));
                }
            }
            host_model = select_host_model(&models, host_props, &expansions);
        }

        let _ = send(&mut stdin, &serde_json::json!({"execute": "quit"}));
        let _ = tx.send(HostCpuReport {
            supported: true,
            accel: Some(accel_owned),
            host_model,
            host_mitigations,
            mitigations_probed,
            models,
            note: None,
        });
    });

    let deadline = std::time::Instant::now() + timeout;
    match rx.recv_timeout(timeout) {
        Ok(report) => {
            while child.try_wait().ok().flatten().is_none() {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            report
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            HostCpuReport {
                supported: false,
                note: Some("QEMU CPU model probe timed out.".into()),
                ..Default::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_model::Processor;
    use serde_json::json;

    #[test]
    fn cpu_definitions_host_model_mitigations_and_refusals_parse_and_resolve() {
        let reply = json!({
            "return": [
                {
                    "name": "phenom",
                    "migration-safe": true,
                    "deprecated": false,
                    "unavailable-features": ["mmxext", "3dnow"]
                },
                {
                    "name": "Nehalem-v2",
                    "migration-safe": true,
                    "deprecated": false,
                    "unavailable-features": []
                },
                {
                    "name": "Skylake-Client-v4",
                    "migration-safe": true,
                    "deprecated": false,
                    "unavailable-features": []
                },
                {
                    "name": "Skylake-Client",
                    "alias-of": "Skylake-Client-v1",
                    "migration-safe": true,
                    "deprecated": false,
                    "unavailable-features": []
                },
                {
                    "name": "bad,inject",
                    "migration-safe": true,
                    "deprecated": false,
                    "unavailable-features": []
                }
            ]
        });
        let defs = parse_cpu_definitions(&reply);
        assert_eq!(defs.len(), 4);
        assert!(defs[0].runnable && defs[1].runnable && defs[2].runnable);
        assert!(!defs[3].runnable && defs[3].name == "phenom");
        assert_eq!(defs[3].unavailable_features, ["mmxext", "3dnow"]);

        let host_props = json!({
            "vendor": "GenuineIntel",
            "lm": true,
            "avx2": true,
            "spec-ctrl": true,
            "ssbd": true,
            "md-clear": true,
            "virt-ssbd": false
        })
        .as_object()
        .unwrap()
        .clone();
        let mitigations = parse_host_mitigations(&host_props);
        assert_eq!(mitigations, ["spec-ctrl", "ssbd", "md-clear"]);

        let expansions = vec![
            (
                "Nehalem-v2".into(),
                json!({"vendor": "GenuineIntel", "lm": true, "spec-ctrl": true}).as_object().unwrap().clone(),
            ),
            (
                "Skylake-Client-v4".into(),
                json!({"vendor": "GenuineIntel", "lm": true, "avx2": true, "spec-ctrl": true})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        ];
        let best = select_host_model(&defs, &host_props, &expansions);
        assert_eq!(best.as_deref(), Some("Skylake-Client-v4"));

        let report = HostCpuReport {
            supported: true,
            accel: Some("kvm".into()),
            host_model: best,
            host_mitigations: mitigations,
            mitigations_probed: true,
            models: defs,
            note: None,
        };

        let cfg = |model: CpuModel, mitigations: bool| Definition {
            architecture: Architecture::X86_64,
            processor: Processor { model, mitigations, ..Default::default() },
            ..Default::default()
        };

        assert_eq!(resolve_cpu_model(&cfg(CpuModel::Host, false), &report, false).unwrap(), "host");
        assert_eq!(resolve_cpu_model(&cfg(CpuModel::Host, false), &report, true).unwrap(), "max");
        assert_eq!(resolve_cpu_model(&cfg(CpuModel::HostModel, false), &report, false).unwrap(), "Skylake-Client-v4");
        assert!(resolve_cpu_model(&cfg(CpuModel::HostModel, false), &report, true).is_err());
        assert_eq!(resolve_cpu_model(&cfg(CpuModel::Baseline, false), &report, false).unwrap(), "Nehalem");
        assert_eq!(resolve_cpu_model(&cfg(CpuModel::Baseline, false), &report, true).unwrap(), "Nehalem-v1,+nx");
        assert_eq!(
            resolve_cpu_model(&cfg(CpuModel::Named("Nehalem-v2".into()), false), &report, false).unwrap(),
            "Nehalem-v2"
        );
        let unrunnable = resolve_cpu_model(&cfg(CpuModel::Named("phenom".into()), false), &report, false).unwrap_err();
        assert!(unrunnable.contains("phenom") && unrunnable.contains("mmxext, 3dnow"), "{unrunnable}");
        let unknown = resolve_cpu_model(&cfg(CpuModel::Named("NoSuchCpu".into()), false), &report, false).unwrap_err();
        assert!(unknown.contains("NoSuchCpu") && unknown.contains("cpu-models"), "{unknown}");

        // Required probe refuses failed discovery for both Named models and enabled mitigations.
        let unavailable =
            HostCpuReport { supported: false, note: Some("QEMU probe failed".into()), ..Default::default() };
        assert!(
            check_cpu_model_with_report(&cfg(CpuModel::Named("Nehalem-v2".into()), false), false, false, || {
                &unavailable
            })
            .is_ok()
        );
        let req_named =
            check_cpu_model_with_report(&cfg(CpuModel::Named("Nehalem-v2".into()), false), false, true, || {
                &unavailable
            })
            .unwrap_err();
        assert!(req_named.contains("QEMU probe failed"), "{req_named}");

        let unprobed_mit = HostCpuReport { mitigations_probed: false, ..report.clone() };
        assert!(check_cpu_model_with_report(&cfg(CpuModel::Host, true), false, true, || &report).is_ok());
        assert!(check_cpu_model_with_report(&cfg(CpuModel::Host, true), false, true, || &unprobed_mit).is_err());
        assert!(check_cpu_model_with_report(&cfg(CpuModel::Host, true), true, true, || &unprobed_mit).is_ok());
        assert!(
            check_cpu_model_with_report(
                &Definition { architecture: Architecture::Aarch64, ..cfg(CpuModel::HostModel, true) },
                false,
                true,
                || &unavailable
            )
            .is_ok()
        );

        assert_eq!(
            resolve_mitigations(&cfg(CpuModel::Baseline, true), &report, false),
            ["spec-ctrl", "ssbd", "md-clear"]
        );
        assert!(resolve_mitigations(&cfg(CpuModel::Baseline, false), &report, false).is_empty());
        assert!(resolve_mitigations(&cfg(CpuModel::Baseline, true), &report, true).is_empty());
    }

    #[cfg(all(unix, qemu_host))]
    #[test]
    fn qmp_cpu_probe_handles_full_discovery_non_native_empty_handshake_timeout_and_missing_binary() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        let run = |path: &std::path::Path, accel: &str, native: bool, timeout: Duration| {
            for _ in 0..20 {
                let res = probe_qemu_with_timeout(path, accel, native, timeout);
                if !res.note.as_deref().is_some_and(|n| n.contains("Text file busy")) {
                    return res;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            probe_qemu_with_timeout(path, accel, native, timeout)
        };

        // Full native x86-64 QMP session with definitions and host + candidate expansions.
        let ok_bin = make(
            "fake-qemu-ok",
            r#"
printf '{"QMP":{"version":{}}}\n'
while IFS= read -r line; do
  case "$line" in
    *qmp_capabilities*)
      printf '{"return":{}}\n'
      ;;
    *query-cpu-definitions*)
      printf '{"return":[{"name":"phenom","migration-safe":true,"deprecated":false,"unavailable-features":["3dnow"]},{"name":"Nehalem-v2","migration-safe":true,"deprecated":false,"unavailable-features":[]},{"name":"Skylake-Client-v4","migration-safe":true,"deprecated":false,"unavailable-features":[]}]}\n'
      ;;
    *'"name":"host"'*)
      printf '{"return":{"model":{"name":"host","props":{"vendor":"GenuineIntel","lm":true,"avx2":true,"spec-ctrl":true,"ssbd":true}}}}\n'
      ;;
    *'"name":"Nehalem-v2"'*)
      printf '{"return":{"model":{"name":"Nehalem-v2","props":{"vendor":"GenuineIntel","lm":true,"spec-ctrl":true}}}}\n'
      ;;
    *'"name":"Skylake-Client-v4"'*)
      printf '{"return":{"model":{"name":"Skylake-Client-v4","props":{"vendor":"GenuineIntel","lm":true,"avx2":true,"spec-ctrl":true}}}}\n'
      ;;
    *'"quit"'*)
      printf '{"return":{}}\n'
      exit 0
      ;;
  esac
done
"#,
        );
        let full = run(&ok_bin, "kvm", true, Duration::from_secs(3));
        assert!(full.supported, "{full:?}");
        assert_eq!(full.accel.as_deref(), Some("kvm"));
        assert_eq!(full.host_model.as_deref(), Some("Skylake-Client-v4"));
        assert_eq!(full.host_mitigations, ["spec-ctrl", "ssbd"]);
        assert!(full.mitigations_probed);
        assert_eq!(full.models.len(), 3);

        // Non-native probe skips host expansion and leaves mitigations_probed false.
        let tcg = run(&ok_bin, "tcg", false, Duration::from_secs(3));
        assert!(tcg.supported && !tcg.mitigations_probed && tcg.host_model.is_none());

        // Empty definitions report unsupported with a note.
        let empty_bin = make(
            "fake-qemu-empty",
            r#"
printf '{"QMP":{"version":{}}}\n'
read -r _
printf '{"return":{}}\n'
read -r _
printf '{"return":[]}\n'
"#,
        );
        let empty = run(&empty_bin, "kvm", true, Duration::from_secs(3));
        assert!(!empty.supported && empty.note.as_deref().unwrap().contains("no CPU definitions"));

        // Premature exit before QMP greeting.
        let broken_bin = make("fake-qemu-broken", "exit 0");
        let broken = run(&broken_bin, "kvm", true, Duration::from_secs(3));
        assert!(!broken.supported && broken.note.as_deref().unwrap().contains("before QMP greeting"));

        // Non-QMP first message fails handshake.
        let bad_greeting = make("fake-qemu-bad-greeting", "printf '{\"return\":{}}\n'");
        let bad = run(&bad_greeting, "kvm", true, Duration::from_secs(3));
        assert!(!bad.supported && bad.note.as_deref().unwrap().contains("handshake"));

        // Timeout kills the child and reports timeout.
        let slow_bin = make("fake-qemu-slow", "exec sleep 5");
        let timed_out = run(&slow_bin, "kvm", true, Duration::from_millis(80));
        assert!(!timed_out.supported && timed_out.note.as_deref().unwrap().contains("timed out"));

        // Missing binary reports launch failure.
        let missing = probe_qemu_with_timeout(&dir.path().join("no-such-qemu"), "kvm", true, Duration::from_secs(1));
        assert!(!missing.supported && missing.note.as_deref().unwrap().contains("Failed to launch"));
    }
}
