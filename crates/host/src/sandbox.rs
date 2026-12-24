//! Unprivileged Linux QEMU seccomp process confinement (`-sandbox`), probed from the emulator.
//!
//! Never assumes seccomp support from the OS or `--help` text alone (QEMU prints `-sandbox` in
//! `--help` even when built without libseccomp): each QEMU executable is probed once with a
//! zero-guest `-machine none -sandbox ... -qmp stdio` check keyed by canonical path, file size,
//! and modification time. Non-Linux hosts, QEMU builds without libseccomp, and bridged guests that
//! must execute setuid `qemu-bridge-helper` omit `-sandbox` instead of failing to launch.

use std::ffi::OsStr;
use std::path::Path;

/// Seccomp `-sandbox` option string for a Linux QEMU invocation.
///
/// QEMU applies `-sandbox` before `os_daemonize()` forks and calls `setsid()`, so daemonized
/// persistent sessions keep `elevateprivileges`/`spawn` at default while still activating
/// `PR_SET_NO_NEW_PRIVS`, seccomp mode 2 filtering, `obsolete=deny`, and (unless VFIO GPU
/// passthrough requires memory locking) `resourcecontrol=deny`. Non-daemonized live and
/// emulated sessions also deny privilege elevation and child process spawning.
#[cfg(any(test, target_os = "linux"))]
pub const fn policy(daemonized: bool, allow_resource_control: bool) -> &'static str {
    match (daemonized, allow_resource_control) {
        (false, false) => "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny",
        (false, true) => "on,obsolete=deny,elevateprivileges=deny,spawn=deny",
        (true, false) => "on,obsolete=deny,resourcecontrol=deny",
        (true, true) => "on,obsolete=deny",
    }
}

/// Probe whether `qemu` and this kernel can actually load QEMU's seccomp filter, caching the
/// result by canonical path, file size, and modification time. Transient spawn failures are not
/// cached.
#[cfg(target_os = "linux")]
pub fn probe(qemu: &Path) -> bool {
    use std::collections::HashMap;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant, SystemTime};

    type CacheKey = (PathBuf, u64, SystemTime);
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, bool>>> = OnceLock::new();

    let Ok(canonical) = qemu.canonicalize() else { return false };
    let Ok(meta) = std::fs::metadata(&canonical) else { return false };
    let Ok(modified) = meta.modified() else { return false };
    let key: CacheKey = (canonical.clone(), meta.len(), modified);

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&supported) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return supported;
    }

    let Ok(mut child) = Command::new(&canonical)
        .args([
            "-no-user-config",
            "-nodefaults",
            "-machine",
            "none",
            "-display",
            "none",
            "-sandbox",
            policy(false, false),
            "-qmp",
            "stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"{\"execute\":\"qmp_capabilities\"}\n{\"execute\":\"quit\"}\n");
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let supported = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status.success()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let Some(supported) = supported else { return false };
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, supported);
    supported
}

#[cfg(not(target_os = "linux"))]
pub fn probe(_qemu: &Path) -> bool {
    false
}

/// Return `["-sandbox", <policy>]` when running on Linux with a QEMU binary that supports it.
#[cfg(target_os = "linux")]
pub fn args(qemu: &OsStr, daemonized: bool, allow_resource_control: bool) -> Option<[&'static str; 2]> {
    probe(Path::new(qemu)).then(|| ["-sandbox", policy(daemonized, allow_resource_control)])
}

#[cfg(not(target_os = "linux"))]
pub fn args(_qemu: &OsStr, _daemonized: bool, _allow_resource_control: bool) -> Option<[&'static str; 2]> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_match_daemonized_and_vfio_constraints() {
        assert_eq!(policy(false, false), "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny");
        assert_eq!(policy(false, true), "on,obsolete=deny,elevateprivileges=deny,spawn=deny");
        assert_eq!(policy(true, false), "on,obsolete=deny,resourcecontrol=deny");
        assert_eq!(policy(true, true), "on,obsolete=deny");
    }

    #[test]
    fn missing_binary_probes_false_and_emits_no_args() {
        let missing = Path::new("/nonexistent/boxcraft-no-such-qemu");
        assert!(!probe(missing));
        assert!(args(missing.as_os_str(), true, false).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probes_synthetic_qemu_binaries_and_invalidates_cache_on_replacement() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let qemu = dir.path().join("fake-qemu");
        std::fs::write(&qemu, "#!/bin/sh\ncat >/dev/null\nexit 0\n").unwrap();
        std::fs::set_permissions(&qemu, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(probe(&qemu));
        assert_eq!(
            args(qemu.as_os_str(), false, false),
            Some(["-sandbox", "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny"])
        );
        assert_eq!(args(qemu.as_os_str(), true, false), Some(["-sandbox", "on,obsolete=deny,resourcecontrol=deny"]));

        // Replacing the binary in place with a different size invalidates the cached probe.
        std::fs::write(&qemu, "#!/bin/sh\necho 'seccomp support is not enabled' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&qemu, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!probe(&qemu));
        assert!(args(qemu.as_os_str(), false, false).is_none());
    }
}
