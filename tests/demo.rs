use serde_json::{Value, json};
use std::process::Command;

fn report(args: &[&str], exit: i32) -> Value {
    let tmp = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_splitwrite"))
        .env("TMPDIR", tmp.path())
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    assert!(output.stderr.is_empty());
    assert_eq!(tmp.path().read_dir().unwrap().count(), 0);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn sqlite_is_healthy_while_the_photo_is_unreachable() {
    for mode in ["wal", "delete"] {
        let result = report(&["demo", "--journal", mode], 1);
        assert_eq!(
            result["checkpoints"],
            json!(["renamed", "row-updated", "committed"])
        );
        let cases = result["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 3);
        for case in &cases[..2] {
            assert_eq!(case["after_crash"]["sqlite_integrity"], "ok");
            assert_eq!(case["after_crash"]["records"]["42"], "inbox/dawn.ppm");
            assert_eq!(case["after_crash"]["files"], result["control"]["files"]);
            assert_eq!(case["passed"], false);
            assert_eq!(case["attempts"].as_array().unwrap().len(), 2);
            assert_eq!(case["attempts"][1]["exit"], 75);
            assert_eq!(
                case["issues"][0],
                json!({"kind":"missing_file", "id":"42", "path":"inbox/dawn.ppm"})
            );
            assert_eq!(case["issues"][1]["kind"], "wrong_path");
            assert_eq!(
                case["issues"][2],
                json!({"kind":"orphan_file", "path":"library/42.ppm"})
            );
        }
        assert_eq!(cases[2]["passed"], true);
    }
}

#[test]
fn recorded_intent_recovers_the_control_at_every_checkpoint() {
    for mode in ["wal", "delete"] {
        let result = report(&["demo", "--fixed", "--journal", mode], 0);
        let cases = result["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 4);
        for case in cases {
            assert_eq!(case["passed"], true);
            assert_eq!(case["recovered"], result["control"]);
        }
    }
}

#[test]
fn replay_is_repeatable_and_rejects_missing_targets() {
    let args = ["replay", "2", "--attempts", "1"];
    let result = report(&args, 1);
    assert_eq!(result, report(&args, 1));
    assert_eq!(result["cases"].as_array().unwrap().len(), 1);
    assert_eq!(result["cases"][0]["checkpoint"], "row-updated");
    assert_eq!(result["cases"][0]["attempts"].as_array().unwrap().len(), 1);
    for index in ["0", "4"] {
        let error = report(&["replay", index], 2);
        assert!(error["error"].as_str().unwrap().contains("between 1 and 3"));
    }
}

#[test]
fn interrupting_recovery_preserves_the_completed_photo_import() {
    for mode in ["wal", "delete"] {
        let result = report(
            &["demo", "--fixed", "--crash-recovery", "--journal", mode],
            0,
        );
        let cases = result["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 11);
        assert_eq!(result["failed"], 0);
        assert!(
            cases
                .iter()
                .all(|case| case["recovered"] == result["control"])
        );
        let replay = report(&["replay", "1.2", "--fixed", "--journal", mode], 0);
        assert_eq!(replay["cases"].as_array().unwrap().len(), 1);
        let case = &replay["cases"][0];
        assert_eq!(case, &cases[2]);
        assert_eq!(case["checkpoint"], "intent-recorded");
        assert_eq!(case["recovery_crash"]["checkpoint"], "row-updated");
        assert_eq!(
            case["recovery_crash"]["after_crash"]["records"]["42"],
            "inbox/dawn.ppm"
        );
    }
    for target in ["1.0", "1.4", "4.1", "1.2.3"] {
        assert!(report(&["replay", target, "--fixed"], 2)["error"].is_string());
    }
}

#[test]
fn json_errors_cover_bad_options_but_ignore_worker_arguments() {
    for args in [
        &["run", "--attempts", "0"][..],
        &["demo", "--timeout-ms", "60001"],
        &["demo", "--unknown"],
        &["run"],
    ] {
        let error = report(args, 2);
        assert_eq!(error["version"], 1);
        assert!(error["error"].as_str().unwrap().contains("error:"));
    }
    for json_before_separator in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_splitwrite"));
        cmd.args(["run", "--attempts", "0"]);
        if json_before_separator {
            cmd.arg("--json");
        }
        let output = cmd.args(["--", "./worker", "--json"]).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        if json_before_separator {
            assert!(output.stderr.is_empty());
            let error: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(error["error"].as_str().unwrap().contains("--attempts"));
        } else {
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains("--attempts"));
        }
    }
}
