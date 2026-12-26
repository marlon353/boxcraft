//! Unprivileged Linux QEMU process confinement:
//! - Seccomp system-call filtering (`-sandbox`), probed from the emulator binary.
//! - Kernel Landlock filesystem confinement applied via an unprivileged self-re-exec trampoline
//!   before `execve(qemu)`, keeping QEMU confined to system libraries, its own VM folder,
//!   explicitly attached read-only media/firmware, saved shares, and required device nodes
//!   without any `unsafe` code in BoxCraft.
//!
//! Never assumes seccomp or Landlock support from the OS alone: each QEMU binary is probed for
//! `-sandbox` support once (keyed by canonical path, size, and mtime) and the kernel is probed for
//! Landlock support via a `HardRequirement` V1 `landlock_create_ruleset` check. Non-Linux hosts
//! and configurations that need setuid helpers, runtime floppy hot-swapping, passthrough, audio
//! sockets, or 3D driver access omit incompatible confinement layers honestly instead of breaking
//! valid guests.

use std::ffi::OsStr;
#[cfg(any(test, target_os = "linux"))]
use std::path::{Path, PathBuf};
#[cfg(any(test, target_os = "linux"))]
use std::process::Command;

#[cfg(any(test, target_os = "linux"))]
use boxcraft_model::Share;
#[cfg(any(test, target_os = "linux"))]
use serde::{Deserialize, Serialize};

/// Internal argument + environment sentinel for the unprivileged Landlock exec trampoline.
#[cfg(any(test, target_os = "linux"))]
const TRAMPOLINE_ARG: &str = "__boxcraft-landlock-exec";
#[cfg(any(test, target_os = "linux"))]
const TRAMPOLINE_ENV: &str = "BOXCRAFT_LANDLOCK_POLICY";
#[cfg(any(test, target_os = "linux"))]
const MAX_POLICY_BYTES: usize = 64 * 1024;

#[cfg(target_os = "linux")]
static TRAMPOLINE_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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

/// Whether a Linux managed disk guest can run under Landlock filesystem confinement without
/// breaking setuid bridge helpers, arbitrary runtime floppy swaps, device passthrough,
/// host audio daemons, or 3D GPU drivers.
#[cfg(any(test, target_os = "linux"))]
pub const fn managed_fs_eligible(
    uses_bridge_helper: bool,
    floppy: bool,
    passthrough: bool,
    sound: bool,
    gl_3d: bool,
) -> bool {
    !uses_bridge_helper && !floppy && !passthrough && !sound && !gl_3d
}

/// Filesystem allow-list enforced by Linux Landlock before `execve(qemu)`.
#[cfg(not(any(test, target_os = "linux")))]
pub struct FsPolicy;

/// Filesystem allow-list enforced by Linux Landlock before `execve(qemu)`.
#[cfg(any(test, target_os = "linux"))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsPolicy {
    /// System libraries, executables, and the QEMU binary itself (read + execute, optional on host).
    pub read_exec: Vec<PathBuf>,
    /// System read-only trees (`/etc`, `/proc`, `/sys`, resolver targets) — optional on host.
    pub system_read_only: Vec<PathBuf>,
    /// Guest-specific read-only paths (ISOs, firmware code, setup seeds/kernels, read-only shares) — required.
    pub read_only: Vec<PathBuf>,
    /// Guest-specific read-write directories/files (VM directory, disks, writable shares, private tmpdir) — required.
    pub read_write: Vec<PathBuf>,
    /// Device nodes needing read + write + ioctl (`/dev/kvm`, `/dev/null`, `/dev/net/tun`, ...) — optional on host.
    pub devices: Vec<PathBuf>,
}

#[cfg(any(test, target_os = "linux"))]
impl FsPolicy {
    /// Base Linux paths required by QEMU and glibc/musl, deliberately excluding `$HOME`,
    /// `/tmp`, `/var/tmp`, `/dev/shm`, and sibling VM folders.
    pub fn system_defaults(qemu: &Path) -> Self {
        let mut read_exec = vec![
            PathBuf::from("/usr"),
            PathBuf::from("/lib"),
            PathBuf::from("/lib64"),
            PathBuf::from("/lib32"),
            PathBuf::from("/bin"),
            PathBuf::from("/sbin"),
        ];
        let mut system_read_only = vec![
            PathBuf::from("/etc"),
            PathBuf::from("/proc"),
            PathBuf::from("/sys"),
            PathBuf::from("/run/systemd/resolve"),
        ];
        let resolved = qemu.canonicalize().unwrap_or_else(|_| qemu.to_path_buf());
        if resolved.is_absolute() {
            push_unique(&mut read_exec, resolved.clone());
            if let Some(prefix) = package_prefix(&resolved) {
                push_unique(&mut read_exec, prefix);
            }
            // Bundled QEMU (AppImage, tarball, Flatpak) installs `<root>/bin/qemu-*` with
            // `$ORIGIN/../lib` and `<root>/share/qemu`; allow only those sibling runtime dirs,
            // never the containing home or temporary directory.
            if let Some((lib, share)) = bundled_runtime_dirs(&resolved) {
                push_unique(&mut read_exec, lib);
                push_unique(&mut system_read_only, share);
            }
        }
        // On systemd-resolved / NetworkManager hosts `/etc/resolv.conf` often symlinks into `/run`.
        if let Ok(target) = std::fs::canonicalize("/etc/resolv.conf") {
            push_unique(&mut system_read_only, target);
        }
        let devices = vec![
            PathBuf::from("/dev/kvm"),
            PathBuf::from("/dev/null"),
            PathBuf::from("/dev/zero"),
            PathBuf::from("/dev/full"),
            PathBuf::from("/dev/urandom"),
            PathBuf::from("/dev/random"),
        ];
        Self { read_exec, system_read_only, read_only: Vec::new(), read_write: Vec::new(), devices }
    }

    /// Build a confinement policy for a managed persistent disk guest or guided installation.
    #[allow(clippy::too_many_arguments)]
    pub fn for_managed(
        qemu: &Path,
        dir: &Path,
        image: &Path,
        data: &[&Path],
        efi: Option<(&Path, &Path)>,
        optical: Option<&Path>,
        shares: &[Share],
        setup_files: &[&Path],
        tap_bridged: bool,
    ) -> Self {
        let mut policy = Self::system_defaults(qemu);
        let dir = resolve_policy_path(dir);
        push_unique(&mut policy.read_write, dir.clone());
        let image = resolve_policy_path(image);
        if !image.starts_with(&dir) {
            push_unique(&mut policy.read_write, image);
        }
        for disk in data {
            let disk = resolve_policy_path(disk);
            if !disk.starts_with(&dir) {
                push_unique(&mut policy.read_write, disk);
            }
        }
        if let Some((code, vars)) = efi {
            push_unique(&mut policy.read_only, resolve_policy_path(code));
            let vars = resolve_policy_path(vars);
            if !vars.starts_with(&dir) {
                push_unique(&mut policy.read_write, vars);
            }
        }
        if let Some(iso) = optical {
            push_unique(&mut policy.read_only, resolve_policy_path(iso));
        }
        for file in setup_files {
            push_unique(&mut policy.read_only, resolve_policy_path(file));
        }
        for share in shares {
            let target = resolve_policy_path(Path::new(&share.path));
            if share.read_only {
                push_unique(&mut policy.read_only, target);
            } else {
                push_unique(&mut policy.read_write, target);
            }
        }
        if tap_bridged {
            push_unique(&mut policy.devices, PathBuf::from("/dev/net/tun"));
        }
        policy
    }

    /// Build a confinement policy for a live ISO or emulated ISO session.
    pub fn for_live(qemu: &Path, session_dir: Option<&Path>, iso: &Path, efi: Option<(&Path, &Path)>) -> Self {
        let mut policy = Self::system_defaults(qemu);
        if let Some(dir) = session_dir {
            push_unique(&mut policy.read_write, resolve_policy_path(dir));
        }
        push_unique(&mut policy.read_only, resolve_policy_path(iso));
        if let Some((code, vars)) = efi {
            push_unique(&mut policy.read_only, resolve_policy_path(code));
            push_unique(&mut policy.read_only, resolve_policy_path(vars));
        }
        policy
    }

    /// Build a tight confinement policy for the per-machine `swtpm` emulator daemon, allowing only
    /// system libraries, read-only system metadata, random/null device nodes, and the machine's
    /// own directory (for its private TPM state directory and UnixIO control socket). Never grants
    /// `/dev/kvm`, `/dev/net/tun`, `$HOME`, `/tmp`, `/dev/shm`, or sibling VM folders.
    pub fn for_swtpm(swtpm: &Path, dir: &Path) -> Self {
        let mut read_exec = vec![
            PathBuf::from("/usr"),
            PathBuf::from("/lib"),
            PathBuf::from("/lib64"),
            PathBuf::from("/lib32"),
            PathBuf::from("/bin"),
            PathBuf::from("/sbin"),
        ];
        let system_read_only = vec![PathBuf::from("/etc"), PathBuf::from("/proc"), PathBuf::from("/sys")];
        let resolved = swtpm.canonicalize().unwrap_or_else(|_| swtpm.to_path_buf());
        if resolved.is_absolute() {
            push_unique(&mut read_exec, resolved.clone());
            if let Some(prefix) = package_prefix(&resolved) {
                push_unique(&mut read_exec, prefix);
            }
            if let Some((lib, _)) = bundled_runtime_dirs(&resolved) {
                push_unique(&mut read_exec, lib);
            }
        }
        let devices = vec![
            PathBuf::from("/dev/null"),
            PathBuf::from("/dev/zero"),
            PathBuf::from("/dev/full"),
            PathBuf::from("/dev/urandom"),
            PathBuf::from("/dev/random"),
        ];
        Self { read_exec, system_read_only, read_only: Vec::new(), read_write: vec![resolve_policy_path(dir)], devices }
    }

    /// Add a required read-write directory (for example, an embedded live console's private socket dir).
    pub fn allow_read_write(&mut self, path: PathBuf) {
        push_unique(&mut self.read_write, resolve_policy_path(&path));
    }
}

/// Resolve caller-supplied paths before QEMU changes working directory to the machine folder.
/// Canonicalizes existing targets (including symlinks) and resolves non-existent relative paths
/// against the current working directory.
#[cfg(any(test, target_os = "linux"))]
fn resolve_policy_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    if !path.has_root()
        && let Ok(cwd) = std::env::current_dir()
    {
        return cwd.join(path);
    }
    path.to_path_buf()
}

#[cfg(any(test, target_os = "linux"))]
fn push_unique(list: &mut Vec<PathBuf>, path: PathBuf) {
    if !list.iter().any(|existing| existing == &path) {
        list.push(path);
    }
}

/// Recognize non-FHS Linux package roots where a user's QEMU and its shared libraries may live
/// (NixOS, Snap, Linuxbrew, `/opt`), without ever opening `/home/<user>` or `/tmp`.
#[cfg(any(test, target_os = "linux"))]
fn package_prefix(path: &Path) -> Option<PathBuf> {
    for root in ["/nix/store", "/run/current-system", "/snap", "/opt", "/home/linuxbrew"] {
        let root = Path::new(root);
        if path.starts_with(root) {
            return Some(root.to_path_buf());
        }
    }
    None
}

/// Return `(<root>/lib, <root>/share/qemu)` when `qemu` is located in a `bin/` directory outside
/// `/usr/bin` and `/bin`, matching BoxCraft's bundled QEMU layout (`$ORIGIN/../lib` + `share/qemu`).
#[cfg(any(test, target_os = "linux"))]
fn bundled_runtime_dirs(qemu: &Path) -> Option<(PathBuf, PathBuf)> {
    let bin_dir = qemu.parent()?;
    if bin_dir.file_name() != Some(OsStr::new("bin")) {
        return None;
    }
    let root = bin_dir.parent()?;
    if root == Path::new("/") || root == Path::new("/usr") {
        return None;
    }
    Some((root.join("lib"), root.join("share").join("qemu")))
}

/// Probe whether this Linux kernel actually enables Landlock LSM ruleset creation.
/// Uses `CompatLevel::HardRequirement` so kernels without Landlock return `false` instead of
/// accepting a best-effort dummy ruleset. Cached once per process.
#[cfg(target_os = "linux")]
pub fn landlock_available() -> bool {
    use landlock::{ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr};
    use std::sync::OnceLock;

    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V1))
            .and_then(|ruleset| ruleset.create())
            .is_ok()
    })
}

#[cfg(all(test, not(target_os = "linux")))]
pub fn landlock_available() -> bool {
    false
}

/// Build the kernel Landlock ruleset for `policy` using best-effort compatibility across ABI v5..v1,
/// without restricting the calling process yet.
#[cfg(target_os = "linux")]
fn build_ruleset(policy: &FsPolicy) -> Result<landlock::RulesetCreated, String> {
    use landlock::{
        ABI, Access, AccessFs, BitFlags, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr,
    };

    const TARGET_ABI: ABI = ABI::V5;

    let mut ruleset = Ruleset::default()
        .handle_access(AccessFs::from_all(TARGET_ABI))
        .map_err(|e| format!("Landlock handle_access failed: {e}"))?
        .create()
        .map_err(|e| format!("Landlock ruleset creation failed: {e}"))?;

    let add_entry = |ruleset: &mut RulesetCreated,
                     path: &Path,
                     dir_access: BitFlags<AccessFs>,
                     file_access: BitFlags<AccessFs>,
                     required: bool|
     -> Result<(), String> {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(_) if !required => return Ok(()),
            Err(e) => return Err(format!("Landlock cannot inspect required path {}: {e}", path.display())),
        };
        let fd = match PathFd::new(path) {
            Ok(fd) => fd,
            Err(_) if !required => return Ok(()),
            Err(e) => return Err(format!("Landlock cannot open required path {}: {e}", path.display())),
        };
        let access = if meta.is_dir() { dir_access } else { file_access & AccessFs::from_file(TARGET_ABI) };
        ruleset
            .add_rule(PathBeneath::new(fd, access))
            .map_err(|e| format!("Landlock rule failed for {}: {e}", path.display()))?;
        Ok(())
    };

    let rx_dir = AccessFs::from_read(TARGET_ABI);
    let rx_file = AccessFs::ReadFile | AccessFs::Execute;
    for path in &policy.read_exec {
        add_entry(&mut ruleset, path, rx_dir, rx_file, false)?;
    }

    let ro_dir = AccessFs::ReadFile | AccessFs::ReadDir;
    let ro_file = BitFlags::from(AccessFs::ReadFile);
    for path in &policy.system_read_only {
        add_entry(&mut ruleset, path, ro_dir, ro_file, false)?;
    }
    for path in &policy.read_only {
        add_entry(&mut ruleset, path, ro_dir, ro_file, true)?;
    }

    let rw_dir = AccessFs::from_all(TARGET_ABI) & !AccessFs::Execute & !AccessFs::IoctlDev;
    let rw_file = AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate;
    for path in &policy.read_write {
        add_entry(&mut ruleset, path, rw_dir, rw_file, true)?;
    }

    let dev_dir = AccessFs::ReadFile | AccessFs::ReadDir | AccessFs::WriteFile | AccessFs::IoctlDev;
    let dev_file = AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev;
    for path in &policy.devices {
        add_entry(&mut ruleset, path, dev_dir, dev_file, false)?;
    }

    Ok(ruleset)
}

/// Apply a Landlock filesystem policy to the current process before `execve(qemu)`.
#[cfg(target_os = "linux")]
fn apply_landlock(policy: &FsPolicy) -> Result<(), String> {
    let ruleset = build_ruleset(policy)?;
    let status = ruleset.restrict_self().map_err(|e| format!("Landlock restrict_self failed: {e}"))?;
    if matches!(status.ruleset, landlock::RulesetStatus::NotEnforced) {
        return Err("Landlock ruleset was not enforced by the kernel".into());
    }
    Ok(())
}

/// Build the trampoline command that re-execs `launcher`, applies `policy`, and `exec`s `cmd`.
///
/// The trampoline always inherits the parent process environment and replays explicit `env` /
/// `env_remove` entries from `cmd`; callers must not rely on `Command::env_clear()`.
#[cfg(any(test, target_os = "linux"))]
fn build_trampoline_command(
    launcher: &Path,
    cmd: &Command,
    policy: &FsPolicy,
    tmpdir: Option<&Path>,
) -> Result<Command, String> {
    let encoded = serde_json::to_string(policy).map_err(|e| format!("Cannot encode Landlock policy ({e})"))?;
    if encoded.len() > MAX_POLICY_BYTES {
        return Err("Landlock policy exceeds size limit".into());
    }
    let mut wrapped = Command::new(launcher);
    if let Some(dir) = cmd.get_current_dir() {
        wrapped.current_dir(dir);
    }
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => {
                wrapped.env(key, value);
            }
            None => {
                wrapped.env_remove(key);
            }
        }
    }
    if let Some(tmp) = tmpdir {
        wrapped.env("TMPDIR", tmp);
    }
    wrapped.env(TRAMPOLINE_ENV, encoded);
    wrapped.arg(TRAMPOLINE_ARG).arg("--").arg(cmd.get_program()).args(cmd.get_args());
    Ok(wrapped)
}

/// Call at the very start of `main()` in BoxCraft binaries (`boxcraft`, `boxcraft-cli`,
/// `boxcraft-server`). When re-execed as the unprivileged Landlock trampoline, enforces the
/// serialized filesystem policy and replaces the process image with QEMU via safe `CommandExt::exec`.
#[cfg(target_os = "linux")]
pub fn init_trampoline() {
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::Ordering;

    let mut args = std::env::args_os();
    let _argv0 = args.next();
    let is_trampoline = args.next().as_deref() == Some(OsStr::new(TRAMPOLINE_ARG));
    let Some(raw_policy) = std::env::var_os(TRAMPOLINE_ENV) else {
        TRAMPOLINE_READY.store(true, Ordering::Relaxed);
        return;
    };
    if !is_trampoline {
        TRAMPOLINE_READY.store(true, Ordering::Relaxed);
        return;
    }

    let fail = |code: i32, msg: &str| -> ! {
        eprintln!("boxcraft-landlock: {msg}");
        std::process::exit(code);
    };

    if args.next().as_deref() != Some(OsStr::new("--")) {
        fail(126, "missing '--' separator before confined command");
    }
    let Some(program) = args.next() else {
        fail(126, "missing executable path after '--'");
    };
    let policy_str = raw_policy.to_str().unwrap_or_else(|| fail(126, "non-UTF-8 Landlock policy"));
    if policy_str.len() > MAX_POLICY_BYTES {
        fail(126, "Landlock policy exceeds size limit");
    }
    let policy: FsPolicy =
        serde_json::from_str(policy_str).unwrap_or_else(|e| fail(126, &format!("invalid Landlock policy: {e}")));
    if let Err(err) = apply_landlock(&policy) {
        fail(126, &err);
    }

    let mut target = Command::new(program);
    target.args(args).env_remove(TRAMPOLINE_ENV);
    let err = target.exec();
    fail(127, &format!("exec failed: {err}"));
}

#[cfg(not(target_os = "linux"))]
pub fn init_trampoline() {}

/// Wrap `cmd` in the unprivileged Landlock trampoline when running inside an initialized BoxCraft
/// binary on a Linux kernel that supports Landlock. Returns `Err` if confinement is active but
/// the policy cannot be encoded (for example, non-UTF-8 paths or oversized policy) rather than
/// silently launching unconfined.
#[cfg(target_os = "linux")]
pub fn wrap_command(cmd: Command, policy: &FsPolicy, tmpdir: Option<&Path>) -> Result<Command, String> {
    use std::sync::atomic::Ordering;

    if !TRAMPOLINE_READY.load(Ordering::Relaxed) || !landlock_available() {
        return Ok(cmd);
    }
    let launcher =
        std::env::current_exe().map_err(|e| format!("Cannot locate BoxCraft binary for Landlock confinement ({e})"))?;
    build_trampoline_command(&launcher, &cmd, policy, tmpdir)
}

/// Probe whether `qemu` and this kernel can actually load QEMU's seccomp filter, caching the
/// result by canonical path, file size, and modification time. Transient spawn failures are not
/// cached.
#[cfg(target_os = "linux")]
pub fn probe(qemu: &Path) -> bool {
    use std::collections::HashMap;
    use std::io::Write;
    use std::process::Stdio;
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

#[cfg(all(test, not(target_os = "linux")))]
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
    fn managed_fs_eligibility_opts_out_incompatible_features_only() {
        assert!(managed_fs_eligible(false, false, false, false, false));
        assert!(!managed_fs_eligible(true, false, false, false, false));
        assert!(!managed_fs_eligible(false, true, false, false, false));
        assert!(!managed_fs_eligible(false, false, true, false, false));
        assert!(!managed_fs_eligible(false, false, false, true, false));
        assert!(!managed_fs_eligible(false, false, false, false, true));
    }

    #[test]
    fn managed_and_live_fs_policies_scope_paths_without_broad_home_or_tmp_access() {
        let vm_dir = Path::new("/var/lib/boxcraft/vm-1");
        let sys = vm_dir.join("disk.qcow2");
        let extra = Path::new("/srv/extra/data.qcow2");
        let code = Path::new("/usr/share/OVMF/OVMF_CODE.fd");
        let vars = vm_dir.join("vars.fd");
        let outside_vars = Path::new("/srv/vars/vars.fd");
        let iso = Path::new("/media/install.iso");
        let seed = Path::new("/dev/shm/seed.iso");
        let shares = vec![
            Share { tag: "docs".into(), path: "/shared/ro".into(), read_only: true },
            Share { tag: "work".into(), path: "/shared/rw".into(), read_only: false },
        ];
        let managed = FsPolicy::for_managed(
            Path::new("/home/user/appimage/qemu/bin/qemu-system-x86_64"),
            vm_dir,
            &sys,
            &[extra],
            Some((code, &vars)),
            Some(iso),
            &shares,
            &[seed],
            true,
        );
        assert!(managed.read_write.contains(&vm_dir.to_path_buf()));
        assert!(managed.read_write.contains(&extra.to_path_buf()));
        assert!(!managed.read_write.contains(&sys));
        assert!(!managed.read_write.contains(&vars));
        assert!(managed.read_only.contains(&code.to_path_buf()));
        assert!(managed.read_only.contains(&iso.to_path_buf()));
        assert!(managed.read_only.contains(&seed.to_path_buf()));
        assert!(managed.read_only.contains(&PathBuf::from("/shared/ro")));
        assert!(managed.read_write.contains(&PathBuf::from("/shared/rw")));
        assert!(managed.devices.contains(&PathBuf::from("/dev/net/tun")));

        let outside = FsPolicy::for_managed(
            Path::new("/opt/qemu/bin/qemu-system-x86_64"),
            vm_dir,
            Path::new("/srv/sys/disk.qcow2"),
            &[],
            Some((code, outside_vars)),
            None,
            &[],
            &[],
            false,
        );
        assert!(outside.read_write.contains(&PathBuf::from("/srv/sys/disk.qcow2")));
        assert!(outside.read_write.contains(&outside_vars.to_path_buf()));
        #[cfg(unix)]
        {
            assert!(managed.read_exec.contains(&PathBuf::from("/home/user/appimage/qemu/lib")));
            assert!(managed.system_read_only.contains(&PathBuf::from("/home/user/appimage/qemu/share/qemu")));
            assert!(!managed.read_exec.contains(&PathBuf::from("/home/user")));
            assert!(outside.read_exec.contains(&PathBuf::from("/opt")));
        }
        // Never grant blanket /tmp, /dev/shm, or /home access.
        for list in [&managed.read_exec, &managed.system_read_only, &managed.read_only, &managed.read_write] {
            assert!(!list.contains(&PathBuf::from("/tmp")));
            assert!(!list.contains(&PathBuf::from("/dev/shm")));
            assert!(!list.contains(&PathBuf::from("/home")));
        }

        let mut live = FsPolicy::for_live(
            Path::new("/usr/bin/qemu-system-x86_64"),
            None,
            iso,
            Some((code, Path::new("/usr/share/OVMF/OVMF_VARS.fd"))),
        );
        live.allow_read_write(PathBuf::from("/tmp/boxcraft-live-1"));
        assert!(live.read_write.contains(&PathBuf::from("/tmp/boxcraft-live-1")));
        assert!(live.read_only.contains(&iso.to_path_buf()));
        assert!(live.read_only.contains(&PathBuf::from("/usr/share/OVMF/OVMF_VARS.fd")));
        assert_eq!(package_prefix(Path::new("/home/dylan/bin/qemu")), None);
        assert_eq!(package_prefix(Path::new("/nix/store/abc-qemu/bin/qemu")), Some(PathBuf::from("/nix/store")));
        assert_eq!(bundled_runtime_dirs(Path::new("/usr/bin/qemu-system-x86_64")), None);
        assert_eq!(bundled_runtime_dirs(Path::new("/bin/qemu-system-x86_64")), None);
        assert_eq!(bundled_runtime_dirs(Path::new("/tmp/fake-qemu")), None);
        assert_eq!(
            bundled_runtime_dirs(Path::new("/home/u/boxcraft/qemu/bin/qemu-system-x86_64")),
            Some((PathBuf::from("/home/u/boxcraft/qemu/lib"), PathBuf::from("/home/u/boxcraft/qemu/share/qemu")))
        );
    }

    #[test]
    fn trampoline_command_preserves_program_args_cwd_envs_and_rejects_oversized_policy() {
        let mut inner = Command::new("/usr/bin/qemu-system-x86_64");
        inner
            .current_dir("/var/lib/boxcraft/vm-1")
            .env("KEEP_VAR", "yes")
            .env_remove("DROP_VAR")
            .args(["-machine", "q35", "-m", "512M"]);
        let policy = FsPolicy::for_live(
            Path::new("/usr/bin/qemu-system-x86_64"),
            Some(Path::new("/var/lib/boxcraft/vm-1")),
            Path::new("/media/live.iso"),
            None,
        );
        let wrapped = build_trampoline_command(
            Path::new("/usr/bin/boxcraft-cli"),
            &inner,
            &policy,
            Some(Path::new("/var/lib/boxcraft/vm-1")),
        )
        .unwrap();
        assert_eq!(wrapped.get_program(), OsStr::new("/usr/bin/boxcraft-cli"));
        assert_eq!(wrapped.get_current_dir(), Some(Path::new("/var/lib/boxcraft/vm-1")));
        let args: Vec<_> = wrapped.get_args().collect();
        assert_eq!(
            args,
            [
                OsStr::new(TRAMPOLINE_ARG),
                OsStr::new("--"),
                OsStr::new("/usr/bin/qemu-system-x86_64"),
                OsStr::new("-machine"),
                OsStr::new("q35"),
                OsStr::new("-m"),
                OsStr::new("512M"),
            ]
        );
        let envs: Vec<_> = wrapped.get_envs().collect();
        assert!(envs.contains(&(OsStr::new("KEEP_VAR"), Some(OsStr::new("yes")))));
        assert!(envs.contains(&(OsStr::new("DROP_VAR"), None)));
        assert!(envs.contains(&(OsStr::new("TMPDIR"), Some(OsStr::new("/var/lib/boxcraft/vm-1")))));
        let encoded = envs
            .iter()
            .find_map(|(k, v)| (*k == OsStr::new(TRAMPOLINE_ENV)).then_some(v.unwrap()))
            .unwrap()
            .to_str()
            .unwrap();
        let decoded: FsPolicy = serde_json::from_str(encoded).unwrap();
        assert_eq!(decoded, policy);

        let mut huge = FsPolicy::default();
        for i in 0..1500 {
            huge.read_only.push(PathBuf::from(format!("/very/long/path/entry/number/{i:08}/disk.iso")));
        }
        assert!(
            build_trampoline_command(Path::new("/usr/bin/boxcraft-cli"), &inner, &huge, None)
                .unwrap_err()
                .contains("size limit")
        );
    }

    #[test]
    fn missing_binary_probes_false_and_emits_no_args() {
        let missing = Path::new("/nonexistent/boxcraft-no-such-qemu");
        assert!(!probe(missing));
        assert!(args(missing.as_os_str(), true, false).is_none());
        #[cfg(not(target_os = "linux"))]
        assert!(!landlock_available());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn builds_kernel_landlock_ruleset_for_valid_paths_and_rejects_missing_required_paths() {
        let dir = tempfile::tempdir().unwrap();
        let vm_dir = dir.path().join("vm");
        let ro_dir = dir.path().join("ro-share");
        let iso = dir.path().join("boot.iso");
        let rw_file = dir.path().join("extra.qcow2");
        std::fs::create_dir(&vm_dir).unwrap();
        std::fs::create_dir(&ro_dir).unwrap();
        std::fs::write(&iso, b"iso").unwrap();
        std::fs::write(&rw_file, b"disk").unwrap();

        let policy = FsPolicy {
            read_exec: vec![PathBuf::from("/usr"), PathBuf::from("/nonexistent/optional-rx")],
            system_read_only: vec![PathBuf::from("/etc"), PathBuf::from("/nonexistent/optional-ro")],
            read_only: vec![iso, ro_dir],
            read_write: vec![vm_dir.clone(), rw_file],
            devices: vec![PathBuf::from("/dev/null"), PathBuf::from("/nonexistent/optional-dev")],
        };
        if landlock_available() {
            assert!(build_ruleset(&policy).is_ok());
            let bad = FsPolicy { read_only: vec![dir.path().join("missing.iso")], ..policy.clone() };
            assert!(build_ruleset(&bad).unwrap_err().contains("required path"));
        }
        // Without init_trampoline() having run in the unit-test binary, wrap_command leaves cmd untouched.
        let inner = Command::new("/usr/bin/qemu-system-x86_64");
        let untouched = wrap_command(inner, &policy, Some(&vm_dir)).unwrap();
        assert_eq!(untouched.get_program(), OsStr::new("/usr/bin/qemu-system-x86_64"));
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

    #[test]
    fn policy_resolves_relative_and_existing_media_paths_before_chdir() {
        let cwd = std::env::current_dir().unwrap();
        let rel_existing = Path::new("Cargo.toml");
        let rel_missing = Path::new("nonexistent-relative-media.iso");
        let policy = FsPolicy::for_managed(
            Path::new("/usr/bin/qemu-system-x86_64"),
            Path::new("/var/lib/boxcraft/vm"),
            Path::new("/var/lib/boxcraft/vm/disk.qcow2"),
            &[],
            None,
            Some(rel_existing),
            &[],
            &[rel_missing],
            false,
        );
        let expected_existing = std::fs::canonicalize(rel_existing).unwrap();
        assert!(policy.read_only.contains(&expected_existing), "{:?}", policy.read_only);
        assert!(policy.read_only.contains(&cwd.join(rel_missing)), "{:?}", policy.read_only);
        assert!(policy.read_only.iter().all(|p| p.is_absolute()));
    }

    #[test]
    fn swtpm_fs_policy_scopes_strictly_to_machine_dir_without_kvm_or_broad_paths() {
        let dir = tempfile::tempdir().unwrap();
        let vm_dir = dir.path().join("vm-tpm");
        std::fs::create_dir(&vm_dir).unwrap();
        let policy = FsPolicy::for_swtpm(Path::new("/home/u/boxcraft/tools/bin/swtpm"), &vm_dir);

        let canonical_vm = std::fs::canonicalize(&vm_dir).unwrap();
        assert_eq!(policy.read_write, vec![canonical_vm]);
        assert!(policy.read_only.is_empty());
        assert!(!policy.devices.contains(&PathBuf::from("/dev/kvm")));
        assert!(!policy.devices.contains(&PathBuf::from("/dev/net/tun")));
        assert!(policy.devices.contains(&PathBuf::from("/dev/urandom")));
        #[cfg(unix)]
        {
            assert!(policy.read_exec.contains(&PathBuf::from("/home/u/boxcraft/tools/lib")));
            assert!(!policy.read_exec.contains(&PathBuf::from("/home/u")));
        }
        for list in [&policy.read_exec, &policy.system_read_only, &policy.read_only, &policy.read_write] {
            assert!(!list.contains(&PathBuf::from("/tmp")));
            assert!(!list.contains(&PathBuf::from("/dev/shm")));
            assert!(!list.contains(&PathBuf::from("/home")));
        }

        #[cfg(unix)]
        {
            let nix_policy = FsPolicy::for_swtpm(Path::new("/nix/store/abc-swtpm/bin/swtpm"), &vm_dir);
            assert!(nix_policy.read_exec.contains(&PathBuf::from("/nix/store")));
        }

        #[cfg(target_os = "linux")]
        if landlock_available() {
            assert!(build_ruleset(&policy).is_ok());
        }
    }
}
