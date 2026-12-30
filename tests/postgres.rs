use serde_json::{Value, json};
use std::{env, process::Command};

#[test]
#[ignore = "requires SPLITWRITE_PG_BIN with initdb and postgres"]
fn single_user_export_survives_interrupted_recovery() {
    let bin = env::var_os("SPLITWRITE_PG_BIN")
        .expect("set SPLITWRITE_PG_BIN to the directory containing initdb and postgres");
    let root = tempfile::tempdir().unwrap();
    let run = |broken: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_splitwrite"));
        cmd.env("TMPDIR", root.path())
            .args([
                "run",
                "--json",
                "--timeout-ms",
                "30000",
                "--worker-check",
                "--crash-recovery",
                "--",
                "examples/postgres.py",
                "--pg-bin",
            ])
            .arg(&bin);
        if broken {
            cmd.arg("--broken");
        }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(i32::from(broken)), "{output:?}");
        assert_eq!(root.path().read_dir().unwrap().count(), 0);
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let broken = run(true);
    assert_eq!(broken["failed"], 1);
    assert_eq!(
        broken["cases"][0]["issues"][0],
        json!({
            "kind":"missing_file", "id":"report-94", "path":"ready/quarterly.csv"
        })
    );
    assert_eq!(broken["cases"][0]["issues"][2]["kind"], "orphan_file");
    let fixed = run(false);
    assert_eq!(
        fixed["control"]["records"]["report-94"],
        "published/quarterly.csv"
    );
    assert!(fixed["control"]["sqlite_integrity"].is_null());
    let cases = fixed["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 6);
    assert!(
        cases
            .iter()
            .all(|case| case["recovered"] == fixed["control"])
    );
}
