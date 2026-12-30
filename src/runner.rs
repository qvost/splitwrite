use std::path::Path;

use crate::fixture;
use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::{
    check::{Issue, Snapshot, snapshot},
    process::Worker,
};

#[derive(Serialize)]
pub struct Report {
    version: u8,
    seed: u64,
    control: Snapshot,
    checkpoints: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Serialize)]
struct Case {
    index: usize,
    checkpoint: String,
    after_crash: Snapshot,
    attempts: Vec<Attempt>,
    recovered: Snapshot,
    issues: Vec<Issue>,
    passed: bool,
}

#[derive(Serialize)]
struct Attempt {
    exit: i32,
    stderr: String,
    checkpoints: Vec<String>,
}

fn interrupt(
    worker: &Worker,
    root: &Path,
    sql: &str,
    prefix: &[String],
    control: &Snapshot,
    retries: u8,
) -> Result<Case> {
    worker.start(root, "work", Some(prefix))?;
    let after_crash = snapshot(root, sql).context("inspecting interrupted state")?;
    let mut attempts = vec![];
    for _ in 0..retries {
        let run = worker.start(root, "recover", None)?;
        let exit = run.code.unwrap();
        attempts.push(Attempt {
            exit,
            stderr: run.stderr,
            checkpoints: run.points,
        });
        if exit != 75 {
            break;
        }
    }
    let recovered = snapshot(root, sql).context("inspecting recovered state")?;
    let issues = recovered.issues(Some(control));
    let passed = issues.is_empty() && attempts.last().is_some_and(|attempt| attempt.exit == 0);
    Ok(Case {
        index: prefix.len(),
        checkpoint: prefix.last().unwrap().clone(),
        after_crash,
        attempts,
        recovered,
        issues,
        passed,
    })
}

pub fn run(worker: &Worker, sql: &str, retries: u8, only: Option<usize>) -> Result<Report> {
    let seed = fixture::directory()?;
    worker.start(seed.path(), "init", None)?;
    let tmp = fixture::copy(seed.path())?;
    let checkpoints = worker.start(tmp.path(), "work", None)?.points;
    ensure!(!checkpoints.is_empty(), "control emitted no checkpoints");
    let control = snapshot(tmp.path(), sql).context("inspecting control")?;
    tmp.close()?;
    let issues = control.issues(None);
    ensure!(
        issues.is_empty(),
        "invalid uninterrupted control: {issues:?}"
    );
    let range = 1..=checkpoints.len();
    if let Some(index) = only {
        ensure!(
            range.contains(&index),
            "choose an interruption between 1 and {}",
            checkpoints.len()
        );
    }
    let mut cases = vec![];
    for index in range.filter(|&i| only.is_none_or(|n| n == i)) {
        let tmp = fixture::copy(seed.path())?;
        cases.push(
            interrupt(
                worker,
                tmp.path(),
                sql,
                &checkpoints[..index],
                &control,
                retries,
            )
            .with_context(|| format!("interruption {index}"))?,
        );
        tmp.close()?;
    }
    seed.close()?;
    Ok(Report {
        seed: worker.seed,
        version: 1,
        control,
        checkpoints,
        cases,
    })
}

impl Report {
    pub fn failed(&self) -> usize {
        self.cases.iter().filter(|case| !case.passed).count()
    }

    pub fn print(&self) {
        println!(
            "Control passed  |  records {}  |  files {}",
            self.control.records.len(),
            self.control.files.len()
        );
        for case in &self.cases {
            let result = if case.passed { "PASS" } else { "FAIL" };
            println!(
                "{result}  #{} after {}  |  SQLite integrity {}  |  recovery attempts {}",
                case.index,
                case.checkpoint,
                case.after_crash.sqlite_integrity,
                case.attempts.len()
            );
            if !case.passed {
                for (i, attempt) in case.attempts.iter().enumerate() {
                    if attempt.exit != 0 {
                        println!(
                            "      attempt {} exited {}  {:?}",
                            i + 1,
                            attempt.exit,
                            attempt.stderr
                        );
                    }
                }
                for issue in &case.issues {
                    println!("      {issue}");
                }
            }
        }
        println!(
            "Interruptions tested {}  |  failed {}",
            self.cases.len(),
            self.failed()
        );
    }
}
