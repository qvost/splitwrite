use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn run(temp: &Path, args: &[&str], exit: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_splitwrite"))
        .arg("--json")
        .args(args)
        .env("TMPDIR", temp)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    assert!(output.stderr.is_empty());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn only_failed_cases_are_saved_and_existing_directories_are_preserved() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dest = root.join("example with spaces");
    let path = dest.to_str().unwrap();
    let passed = run(root, &["demo", "--save-failure", path, "--fixed"], 0);
    assert!(passed["saved_case"].is_null());
    assert!(!dest.exists());
    let args = ["demo", "--save-failure", path];
    let result = run(root, &args, 1);
    assert_eq!(result["saved_case"], "1");
    assert_eq!(dest.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert!(dest.join("input/state.sqlite-wal").is_file());
    let original = fs::read(dest.join("manifest.json")).unwrap();
    let collision = run(root, &args, 2);
    assert!(
        collision["error"]
            .as_str()
            .unwrap()
            .contains("new directory")
    );
    assert_eq!(original, fs::read(dest.join("manifest.json")).unwrap());
    let replay = run(root, &["replay", "--from", path], 1);
    assert_eq!(replay["cases"][0], result["cases"][0]);
    assert_eq!(replay["replayed_from_disk"], true);
    assert_eq!(root.read_dir().unwrap().count(), 1);
}

#[test]
fn saved_recovery_can_run_the_fix_without_changing_the_captured_input() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dest = root.join("receipt");
    let path = dest.to_str().unwrap();
    let result = run(
        root,
        &[
            "replay",
            "1.2",
            "--query",
            "SELECT number, document FROM invoices",
            "--seed",
            "77",
            "--save-failure",
            path,
            "--",
            "examples/receipt.py",
            "--broken",
        ],
        1,
    );
    assert_eq!(result["saved_case"], "1.2");
    assert_eq!(
        fs::read_to_string(dest.join("recovered/files/receipt.txt")).unwrap(),
        "Receipt 77\nPaid\nPaid\n"
    );
    assert!(
        !fs::read_to_string(dest.join("manifest.json"))
            .unwrap()
            .contains("receipt.py")
    );
    let missing = run(root, &["replay", "--from", path], 2);
    assert!(
        missing["error"]
            .as_str()
            .unwrap()
            .contains("require a worker")
    );
    let replay = run(
        root,
        &[
            "replay",
            "--from",
            path,
            "--",
            "examples/receipt.py",
            "--broken",
        ],
        1,
    );
    assert_eq!(replay["cases"], result["cases"]);
    let fixed = run(
        root,
        &["replay", "--from", path, "--", "examples/receipt.py"],
        0,
    );
    assert_eq!(fixed["cases"][0]["recovered"], result["control"]);
    let input = dest.join("input/files/receipt.txt");
    assert_eq!(fs::read_to_string(&input).unwrap(), "Receipt 77\nPaid\n");
    fs::write(input, "Receipt 78\nPaid\n").unwrap();
    let changed = run(
        root,
        &["replay", "--from", path, "--", "examples/receipt.py"],
        2,
    );
    assert!(
        changed["error"]
            .as_str()
            .unwrap()
            .contains("input has changed")
    );
    assert_eq!(root.read_dir().unwrap().count(), 1);
}
