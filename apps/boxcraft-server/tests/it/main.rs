use std::process::{Command, Stdio};

#[test]
fn a_closed_output_pipe_does_not_panic_the_grant_commands() {
    let dir = tempfile::tempdir().unwrap();
    let grants = dir.path().join("grants.json");
    let server = |args: &[&str], out: Stdio| {
        Command::new(env!("CARGO_BIN_EXE_boxcraft-server"))
            .args(args)
            .arg("--grants-file")
            .arg(&grants)
            .stdout(out)
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    };
    assert!(server(&["grant", "create", "--label", "Laptop"], Stdio::null()).status.success());
    for command in [&["grant", "list"][..], &["grant", "fingerprint"], &["pair", "list"], &["grant", "revoke", "--all"]]
    {
        // The reader is gone before the server starts, so its first write to stdout fails.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let result = server(command, writer.into());
        assert!(result.status.success(), "{command:?}: {}", String::from_utf8_lossy(&result.stderr));
        assert!(result.stderr.is_empty(), "{command:?}: {}", String::from_utf8_lossy(&result.stderr));
    }
    // A new token is shown only once, so losing it is reported.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let lost = server(&["grant", "create", "--label", "Lost"], writer.into());
    let message = String::from_utf8_lossy(&lost.stderr);
    assert!(!lost.status.success() && message.contains("Revoke") && !message.contains("panicked"), "{message}");
}
