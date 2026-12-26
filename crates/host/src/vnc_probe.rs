//! The VNC option is missing from the system emulator's help when it was built without VNC.

use std::{
    ffi::OsStr,
    process::{Command, Stdio},
};

/// Read CLI help without starting a guest. Failed or unrecognisable output is inconclusive.
pub(super) fn support(program: &OsStr) -> Option<bool> {
    let out = Command::new(program).arg("-help").stdin(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let help = String::from_utf8_lossy(&out.stdout);
    let lists = |flag| help.lines().any(|line| line.split_whitespace().next() == Some(flag));
    (lists("-machine") && lists("-display")).then(|| lists("-vnc"))
}

pub(super) fn require(program: &OsStr) -> Result<(), String> {
    if support(program) == Some(false) {
        return Err(
            "This QEMU was built without VNC support. Install a QEMU system emulator with VNC support and try again."
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn only_a_known_lack_of_vnc_blocks_launch() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let qemu = temp.path().join("qemu");
    for (help, blocked) in [
        ("printf '%s\\n' '-display type' '-machine type' '-vnc display'", false),
        ("printf '%s\\n' '-display type' '-machine type'", true),
        ("printf '%s\\n' 'No usable help here'", false),
        ("exit 1", false),
    ] {
        std::fs::write(&qemu, format!("#!/bin/sh\n{help}\n")).unwrap();
        std::fs::set_permissions(&qemu, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = require(qemu.as_os_str());
        if blocked {
            assert!(result.unwrap_err().contains("Install a QEMU system emulator with VNC support"));
        } else {
            assert!(result.is_ok(), "{help}: {result:?}");
        }
    }
}
