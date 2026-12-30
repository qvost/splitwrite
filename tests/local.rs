use std::process::Command;

use serde_json::{Value, json};

fn run(options: &[&str], worker: &[&str], exit: i32) -> Value {
    let tmp = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_splitwrite"))
        .env("TMPDIR", tmp.path())
        .env("SPLITWRITE_TEST_PARENT", "parent")
        .arg("--json")
        .args(options)
        .arg("--")
        .args(worker)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(tmp.path().read_dir().unwrap().count(), 0);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn external_fixture_detects_duplicate_writes_even_with_a_valid_path() {
    let options = [
        "replay",
        "2",
        "--seed",
        "23",
        "--query",
        "SELECT number, document FROM invoices",
    ];
    let result = run(&options, &["examples/receipt.py", "--broken"], 1);
    let case = &result["cases"][0];
    assert_eq!(case["issues"][0]["kind"], "wrong_content");
    assert_eq!(case["issues"][0]["id"], "23");
    assert_eq!(case["issues"][0]["path"], "receipt.txt");
    assert_eq!(case["attempts"][0]["exit"], 0);
    assert_eq!(case["recovered"]["records"], result["control"]["records"]);
    assert_eq!(result["seed"], 23);
    assert_eq!(
        run(&options, &["examples/receipt.py"], 0)["cases"][0]["passed"],
        true
    );
}

const FIXTURE: &str = r#"
import os, sqlite3, sys
from pathlib import Path
assert os.environ['HOME'] == os.environ['TMPDIR'] == os.getcwd() == os.environ['SPLITWRITE_ROOT']
assert 'SPLITWRITE_TEST_PARENT' not in os.environ
mode, phase = sys.argv[1:]
db = sqlite3.connect('state.sqlite')
if phase == 'init':
    Path('files').mkdir()
    Path('files/data').write_text('hello')
    db.executescript('''
        PRAGMA journal_mode=WAL;
        CREATE TABLE records(id INT PRIMARY KEY, path TEXT);
        CREATE TABLE labels(id INT REFERENCES records(id));
        INSERT INTO records VALUES(1, 'data');
        INSERT INTO labels VALUES(1);
    ''')
    if mode == 'link': Path('files/link').symlink_to('data')
    if mode == 'hardlink': os.link('files/data', 'duplicate')
    if mode == 'fifo': os.mkfifo('files/fifo')
    if mode == 'large':
        with open('padding', 'w') as f: f.truncate(64 << 20)
    if mode == 'orphan': Path('files/orphan').touch()
elif phase == 'work':
    if mode in ('lost', 'repair'):
        db.close()
        Path('state.sqlite').rename('backup')
        print('checkpoint missing', flush=True)
        assert input() == 'continue'
        Path('backup').rename('state.sqlite')
        raise SystemExit(0)
    db.execute('UPDATE records SET path = ?', ('data',))
    for _ in range(2):
        print('checkpoint written', flush=True)
        assert input() == 'continue'
    db.commit()
elif phase == 'recover':
    if mode in ('lost', 'repair'):
        db.close()
        if mode == 'repair': Path('backup').replace('state.sqlite')
        raise SystemExit(0)
    assert Path('state.sqlite-wal').exists(), 'the checker touched the original WAL'
    if mode == 'second':
        Path('files/data').write_text('damaged' if Path('partial').exists() else 'hello')
        Path('partial').touch()
        print('checkpoint repairing', flush=True)
        assert input() == 'continue'
        Path('partial').unlink()
    if mode == 'late':
        print('checkpoint restarted', flush=True)
        assert input() == 'continue'
    if mode in ('retry', 'late') and not Path('once').exists():
        Path('once').touch()
        raise SystemExit(75)
    if mode == 'fatal': raise SystemExit(42)
    if mode == 'ids':
        db.executescript('PRAGMA foreign_keys=OFF; UPDATE records SET id=2;')
"#;

fn fixture(mode: &str, options: &[&str], exit: i32) -> Value {
    run(options, &["/usr/bin/python3", "-c", FIXTURE, mode], exit)
}

#[test]
fn replays_by_position_and_retries_only_temporary_failures() {
    let result = fixture("retry", &["replay", "2"], 0);
    assert_eq!(result["checkpoints"], json!(["written", "written"]));
    assert_eq!(result["cases"][0]["index"], 2);
    assert_eq!(result["cases"][0]["attempts"][0]["exit"], 75);
    assert_eq!(result["cases"][0]["attempts"][1]["exit"], 0);
    let fatal = fixture("fatal", &["replay", "1"], 1);
    assert_eq!(fatal["cases"][0]["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(fatal["cases"][0]["attempts"][0]["exit"], 42);
}

#[test]
fn detects_changed_ids_and_dangling_foreign_keys() {
    let result = fixture("ids", &["replay", "1"], 1);
    assert_eq!(
        result["cases"][0]["issues"],
        json!([
            {"kind":"foreign_keys", "count":1},
            {"kind":"unexpected_record", "id":"2"},
            {"kind":"missing_record", "id":"1"}
        ])
    );
}

#[test]
fn rejects_unsupported_files_and_invalid_controls() {
    for (mode, message) in [
        ("link", "without links"),
        ("hardlink", "without links"),
        ("fifo", "without links"),
        ("large", "64 MiB"),
        ("orphan", "OrphanFile"),
    ] {
        let result = fixture(mode, &["run"], 2);
        assert!(
            result["error"].as_str().unwrap().contains(message),
            "{result}"
        );
    }
}

#[test]
fn rejects_invalid_record_queries() {
    for (query, message) in [
        ("SELECT 1, '../secret'", "invalid relative path"),
        ("SELECT 1, '/file'", "invalid relative path"),
        (
            "SELECT 1, 'data' UNION ALL SELECT '1', 'data'",
            "duplicate record",
        ),
        ("DELETE FROM records RETURNING id, path", "not authorized"),
        ("SELECT 1, 'data'; SELECT 2, 'data'", "one SELECT"),
        ("SELECT 1", "two"),
    ] {
        let result = fixture("query", &["run", "--query", query], 2);
        assert!(
            result["error"].as_str().unwrap().contains(message),
            "{result}"
        );
    }
}

#[test]
fn bounds_hung_and_malformed_workers() {
    for (script, message) in [
        ("read line", "timed out"),
        ("printf 'checkpoint bad'", "unterminated checkpoint"),
        ("printf 'debug line\\n'", "expected 'checkpoint"),
        ("printf 'checkpoint init\\n'", "init cannot"),
        ("head -c 70000 /dev/zero >&2", "stderr exceeded"),
        ("if [ \"$1\" = work ]; then exit 0; fi", "no checkpoints"),
    ] {
        let result = run(
            &["run", "--timeout-ms", "300"],
            &["/bin/sh", "-c", script, "worker"],
            2,
        );
        assert!(
            result["error"].as_str().unwrap().contains(message),
            "{result}"
        );
    }
}

#[test]
fn a_second_crash_can_break_an_otherwise_successful_recovery() {
    let report = fixture("second", &["run", "--crash-recovery"], 1);
    let cases = report["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 4);
    assert_eq!(report["failed"], 2);
    assert_eq!(cases[0]["passed"], true);
    assert_eq!(cases[1]["id"], "1.1");
    assert_eq!(cases[1]["issues"][0]["kind"], "wrong_content");
    assert_eq!(
        cases[1],
        fixture("second", &["replay", "1.1"], 1)["cases"][0]
    );
}

#[test]
fn recovery_indices_include_checkpoints_seen_after_a_retry() {
    let report = fixture("late", &["replay", "2.2"], 0);
    let case = &report["cases"][0];
    assert_eq!(case["recovery_crash"]["attempt"], 2);
    assert_eq!(case["recovery_crash"]["checkpoint"], "restarted");
    assert_eq!(case["attempts"].as_array().unwrap().len(), 1);
}

#[test]
fn lets_recovery_rebuild_a_missing_database_and_reports_a_failed_rebuild() {
    let repaired = fixture("repair", &["run"], 0);
    assert!(repaired["cases"][0]["after_crash"]["inspection_error"].is_string());
    assert_eq!(repaired["cases"][0]["recovered"], repaired["control"]);
    let missing = fixture("lost", &["run"], 1);
    assert_eq!(missing["cases"][0]["issues"][0]["kind"], "unreadable");
}

#[test]
fn worker_checks_run_on_copies_and_require_a_fresh_valid_mapping() {
    let args = ["run", "--worker-check"];
    let script = r#"
import json, sys
from pathlib import Path
mode, phase = sys.argv[1:]
output = Path('splitwrite-records.json')
data = Path('files/source')
if phase == 'init':
    data.parent.mkdir()
    data.write_text('original')
    if mode == 'stale': output.write_text('[]')
elif phase == 'work':
    print('checkpoint flushed', flush=True)
    assert input() == 'continue'
elif phase == 'recover':
    assert not output.exists() and data.read_text() == 'original'
elif phase == 'check':
    rows = [['id', 'source']]
    if mode == 'duplicate': rows += rows
    if mode == 'missing': raise SystemExit(0)
    data.unlink()
    output.write_text(json.dumps(rows))
"#;
    for (mode, exit) in [("valid", 0), ("stale", 2), ("missing", 2), ("duplicate", 2)] {
        let report = run(&args, &["/usr/bin/python3", "-c", script, mode], exit);
        if exit == 0 {
            assert_eq!(report["control"]["records"], json!({"id":"source"}));
            assert_eq!(report["cases"][0]["recovered"], report["control"]);
        } else {
            assert!(
                report["error"]
                    .as_str()
                    .unwrap()
                    .contains("inspecting control")
            );
        }
    }
}
