//! A killed process test of the restore journal, using small files instead of starting a VM.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

const CHILD: &str = "storage::tx::crash::snapshot_crash_child";
const CHILD_MODE: &str = "BOXCRAFT_SNAPSHOT_CRASH_CHILD";
const FIXTURE: &str = ".boxcraft-snapshot-crash-fixture";
const CALLS: &[&str] = &["fsync", "fdatasync", "rename", "renameat", "renameat2", "unlink", "unlinkat"];

fn put(dir: &Path, name: &str, value: &[u8]) {
    os::create_new(&dir.join(name)).unwrap().write_all(value).unwrap();
}

fn data() -> String {
    data_rel_name(MachineId::nil())
}

fn fixture() -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    os::create_dir(&dir.join(SNAPSHOT_META)).unwrap();
    put(dir, FIXTURE, b"disposable snapshot journal test");
    put(dir, "disk.qcow2", b"system-old");
    put(dir, &data(), b"data-old");
    put(dir, "vars.fd", b"vars-old");
    put(dir, &saved_meta_rel("Base"), b"meta-old");
    put(dir, &saved_meta_rel("Pruned"), b"pruned");
    put(dir, tree::FILE, br#"{"version":1,"current":{"snapshot":"Pruned"},"snapshots":{"Base":{},"Pruned":{}}}"#);
    temp
}

fn commit_fixture(dir: &Path) {
    put(dir, TX_SYSTEM, b"system-new");
    put(dir, &tx_data_name(MachineId::nil()), b"data-new");
    put(dir, TX_VARS, b"vars-new");
    put(dir, TX_SAVE_META, b"meta-new");
    let before = vec!["Base".into(), "Pruned".into()];
    let pruned = ["Pruned".into()];
    let change = Change { restore: Some("Base"), delete: &pruned, ..Default::default() };
    let journal = Journal::from_change(
        before.clone(),
        vec!["Base".into()],
        &change,
        tree::before(dir, &before, &change),
        vec![
            (tx_data_name(MachineId::nil()), data()),
            (TX_VARS.into(), "vars.fd".into()),
            (TX_SAVE_META.into(), saved_meta_rel("Base")),
        ],
        vec![saved_meta_rel("Pruned")],
        Some(RestoredMeta {
            snapshot: "Base".into(),
            hardware: SnapshotHardware::from_definition(&Definition::default()),
        }),
    );
    commit(dir, &dir.join("disk.qcow2"), &journal).unwrap();
}

#[test]
fn snapshot_crash_child() {
    let Some(mode) = std::env::var_os(CHILD_MODE) else { return };
    let dir = std::env::current_dir().unwrap();
    assert_eq!(fs::read(dir.join(FIXTURE)).unwrap(), b"disposable snapshot journal test");
    match mode.to_str().unwrap() {
        "restore" => commit_fixture(&dir),
        "recover" => recover(&dir).unwrap(),
        _ => panic!("unexpected snapshot subprocess mode"),
    }
}

fn child(command: Option<Command>, dir: &Path, mode: &str) -> Output {
    // Pass no paths to the child process. It acts in the private fixture directory only.
    let exe = std::env::current_exe().unwrap();
    let mut command = if let Some(mut tracer) = command {
        tracer.arg(&exe);
        tracer
    } else {
        Command::new(exe)
    };
    command
        .args(["--exact", CHILD, "--test-threads=1"])
        .env(CHILD_MODE, mode)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn success(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn traced(dir: &Path, mode: &str, kill: Option<(&str, usize)>) -> (Output, String) {
    let trace = tempfile::NamedTempFile::new().unwrap();
    let mut tracer = Command::new("strace");
    tracer.args(["-f", "-q", "-e"]).arg(format!("trace={}", CALLS.join(","))).arg("-o").arg(trace.path());
    if let Some((name, occurrence)) = kill {
        tracer.arg("-e").arg(format!("inject={name}:signal=SIGKILL:when={occurrence}"));
    }
    let output = child(Some(tracer), dir, mode);
    (output, fs::read_to_string(trace.path()).unwrap())
}

fn points(dir: &Path, mode: &str) -> Vec<(&'static str, usize)> {
    let (output, trace) = traced(dir, mode, None);
    success(&output);
    let mut counts = BTreeMap::new();
    trace.lines().filter_map(|line| line.split_whitespace().nth(1)).for_each(|call| {
        if let Some(name) =
            CALLS.iter().find(|&&name| call.starts_with(name) && call.as_bytes().get(name.len()) == Some(&b'('))
        {
            *counts.entry(*name).or_insert(0) += 1;
        }
    });
    counts.into_iter().flat_map(|(name, count)| (1..=count).map(move |at| (name, at))).collect()
}

fn interrupt(dir: &Path, mode: &str, point: (&str, usize)) {
    let (output, trace) = traced(dir, mode, Some(point));
    assert_eq!(
        output.status.signal(),
        Some(9),
        "{mode} {point:?}: {trace}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(trace.contains("SIGKILL"), "{mode} {point:?} did not reach the stop point: {trace}");
}

#[derive(Debug, Eq, PartialEq)]
struct Published {
    files: [Vec<u8>; 4],
    pruned: Option<Vec<u8>>,
    restored: Option<RestoredMeta>,
    tree: Vec<u8>,
}

fn published(dir: &Path, committed: bool, known_transaction: bool) -> Published {
    let bytes = ["disk.qcow2".into(), data(), "vars.fd".into(), saved_meta_rel("Base")]
        .map(|name| fs::read(dir.join(name)).unwrap());
    let expected = if committed {
        [b"system-new".as_slice(), b"data-new", b"vars-new", b"meta-new"]
    } else {
        [b"system-old".as_slice(), b"data-old", b"vars-old", b"meta-old"]
    };
    assert_eq!(bytes, expected, "files from different restores are visible together");
    let pruned = lstat_exists(&dir.join(saved_meta_rel("Pruned")))
        .unwrap()
        .then(|| fs::read(dir.join(saved_meta_rel("Pruned"))).unwrap());
    assert_eq!(pruned.as_deref(), (!committed).then_some(b"pruned".as_slice()));
    let restored = read_restored_meta(dir).unwrap();
    assert_eq!(
        restored,
        committed.then(|| RestoredMeta {
            snapshot: "Base".into(),
            hardware: SnapshotHardware::from_definition(&Definition::default()),
        })
    );
    for entry in fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(name != SNAPSHOT_TX && !name.to_string_lossy().starts_with("tx-"), "staging left behind: {name:?}");
    }
    let tree = fs::read(dir.join(tree::FILE)).unwrap();
    let tree_value: serde_json::Value = serde_json::from_slice(&tree).unwrap();
    let names = tree_value["snapshots"].as_object().unwrap().keys().map(String::as_str).collect::<BTreeSet<_>>();
    let expected_names = if committed { BTreeSet::from(["Base"]) } else { BTreeSet::from(["Base", "Pruned"]) };
    assert_eq!(names, expected_names);
    let expected_origin = if committed { "Base" } else { "Pruned" };
    assert_eq!(tree_value["current"]["snapshot"], expected_origin);
    if known_transaction {
        assert!(tree_value["restoring"].is_null(), "recovery left the known snapshot origin marked unknown");
    }
    Published { files: bytes, pruned, restored, tree }
}

fn committed(dir: &Path) -> bool {
    let image = fs::read(dir.join("disk.qcow2")).unwrap();
    assert!(image == b"system-new" || image == b"system-old", "unexpected system disk");
    image == b"system-new"
}

#[test]
fn killed_restore_and_recovery_never_publish_mixed_snapshot_files() {
    match Command::new("strace").arg("-V").output() {
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound && std::env::var_os("BOXCRAFT_STRACE_REQUIRED").is_none() =>
        {
            eprintln!("skipped snapshot journal process-death test: strace is not installed");
            return;
        }
        version => assert!(version.unwrap().status.success(), "strace is required for this test"),
    }
    let baseline = fixture();
    let restore_points = points(baseline.path(), "restore");
    assert!(!restore_points.is_empty(), "no restore syscalls traced");
    published(baseline.path(), true, true);
    let mut seen = BTreeSet::new();
    let mut recovery_kills = 0;
    for restore in &restore_points {
        let baseline = fixture();
        interrupt(baseline.path(), "restore", *restore);
        let forward = committed(baseline.path());
        let known_transaction = forward || baseline.path().join(SNAPSHOT_TX).exists();
        seen.insert(forward);
        let recovery_points = points(baseline.path(), "recover");
        let recovered = published(baseline.path(), forward, known_transaction);
        success(&child(None, baseline.path(), "recover"));
        assert_eq!(
            published(baseline.path(), forward, known_transaction),
            recovered,
            "second recovery after {restore:?}"
        );
        for point in recovery_points {
            let attempt = fixture();
            interrupt(attempt.path(), "restore", *restore);
            interrupt(attempt.path(), "recover", point);
            success(&child(None, attempt.path(), "recover"));
            let after = published(attempt.path(), forward, known_transaction);
            success(&child(None, attempt.path(), "recover"));
            assert_eq!(
                published(attempt.path(), forward, known_transaction),
                after,
                "restore {restore:?}, recovery {point:?}"
            );
            recovery_kills += 1;
        }
    }
    assert_eq!(seen, BTreeSet::from([false, true]), "did not test both sides of the commit point");
    assert!(recovery_kills > 0, "no recovery syscalls traced");
    eprintln!("killed restore at {} syscalls and recovery at {recovery_kills} more", restore_points.len());
}
