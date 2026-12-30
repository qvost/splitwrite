use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::{
    Options,
    check::{Issue, Observation, Snapshot, observe, snapshot},
    fixture,
    process::Worker,
};

const MAX_CASES: usize = 256;
const MAX_REPORT: usize = 64 << 20;

#[derive(Clone, Copy)]
pub struct Target {
    work: usize,
    recovery: Option<usize>,
}

impl Target {
    pub fn parse(value: &str) -> Result<Self> {
        let (work, recovery) = match value.split_once('.') {
            Some((w, r)) => (
                w,
                Some(r.parse().context("expected W.R with recovery index R")?),
            ),
            None => (value, None),
        };
        Ok(Self {
            work: work
                .parse()
                .context("expected a work index W or a pair W.R")?,
            recovery,
        })
    }
}

#[derive(Serialize)]
pub struct Report {
    version: u8,
    seed: u64,
    control: Snapshot,
    checkpoints: Vec<String>,
    cases: Vec<Case>,
    failed: usize,
}

#[derive(Serialize)]
struct Case {
    id: String,
    index: usize,
    checkpoint: String,
    after_crash: Observation,
    recovery_crash: Option<RecoveryCrash>,
    attempts: Vec<Attempt>,
    recovered: Observation,
    issues: Vec<Issue>,
    passed: bool,
}

#[derive(Serialize)]
struct RecoveryCrash {
    index: usize,
    attempt: usize,
    checkpoint: String,
    after_crash: Observation,
}

#[derive(Serialize)]
struct Attempt {
    exit: i32,
    stderr: String,
    checkpoints: Vec<String>,
}

struct Campaign<'a> {
    worker: &'a Worker,
    options: &'a Options,
    report: Report,
    remaining_bytes: usize,
}

impl Campaign<'_> {
    fn restart(&self, root: &Path) -> Result<Vec<Attempt>> {
        let mut attempts = vec![];
        for _ in 0..self.options.attempts {
            let run = self.worker.start(root, "recover", None)?;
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
        Ok(attempts)
    }

    fn record(
        &mut self,
        root: &Path,
        index: usize,
        after_crash: &Observation,
        recovery_crash: Option<RecoveryCrash>,
        attempts: Vec<Attempt>,
    ) -> Result<()> {
        ensure!(
            self.report.cases.len() < MAX_CASES,
            "over {MAX_CASES} cases, select a single case with replay W.R"
        );
        let recovered = observe(root, &self.options.query).context("inspecting recovered state")?;
        let issues = recovered.compare(&self.report.control);
        let passed = issues.is_empty() && attempts.last().is_some_and(|a| a.exit == 0);
        let id = match &recovery_crash {
            Some(r) => format!("{index}.{}", r.index),
            None => index.to_string(),
        };
        let case = Case {
            id,
            index,
            checkpoint: self.report.checkpoints[index - 1].clone(),
            after_crash: after_crash.clone(),
            recovery_crash,
            attempts,
            recovered,
            issues,
            passed,
        };
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(serde_json::to_vec(&case)?.len())
            .context("case reports exceed 64 MiB, use a smaller fixture")?;
        self.report.failed += usize::from(!passed);
        self.report.cases.push(case);
        Ok(())
    }

    fn interrupt(&mut self, seed: &Path, index: usize, recovery: Option<usize>) -> Result<()> {
        let crashed = fixture::copy(seed)?;
        self.worker.start(
            crashed.path(),
            "work",
            Some(&self.report.checkpoints[..index]),
        )?;
        let after_crash =
            observe(crashed.path(), &self.options.query).context("inspecting interrupted state")?;
        // Discover the recovery trace on a separate copy. Every nested case
        // starts from the same interrupted bytes, including SQLite sidecars.
        let base = fixture::copy(crashed.path())?;
        let trace = self.restart(base.path())?;
        if self.options.crash_recovery || recovery.is_some() {
            let mut position = 0;
            for (attempt, step) in trace.iter().enumerate() {
                for (offset, name) in step.checkpoints.iter().enumerate() {
                    position += 1;
                    if recovery.is_some_and(|r| r != position) {
                        continue;
                    }
                    let tmp = fixture::copy(crashed.path())?;
                    let root = tmp.path();
                    for previous in &trace[..attempt] {
                        let run = self.worker.start(root, "recover", None)?;
                        ensure!(
                            run.code == Some(previous.exit) && run.points == previous.checkpoints,
                            "recovery trace changed before checkpoint {position}"
                        );
                    }
                    self.worker
                        .start(root, "recover", Some(&step.checkpoints[..=offset]))
                        .with_context(|| format!("recovery checkpoint {position}"))?;
                    let second = RecoveryCrash {
                        index: position,
                        attempt: attempt + 1,
                        checkpoint: name.clone(),
                        after_crash: observe(root, &self.options.query)
                            .context("inspecting interrupted recovery")?,
                    };
                    let restarted = self.restart(root)?;
                    self.record(root, index, &after_crash, Some(second), restarted)?;
                    tmp.close()?;
                }
            }
            if let Some(r) = recovery {
                ensure!(
                    (1..=position).contains(&r),
                    "recovery has {position} checkpoints, cannot select {r}"
                );
            }
        }
        if recovery.is_none() {
            self.record(base.path(), index, &after_crash, None, trace)?;
        }
        base.close()?;
        crashed.close()?;
        Ok(())
    }
}

pub fn run(worker: &Worker, options: &Options, only: Option<Target>) -> Result<Report> {
    let seed = fixture::directory()?;
    worker.start(seed.path(), "init", None)?;
    let tmp = fixture::copy(seed.path())?;
    let checkpoints = worker.start(tmp.path(), "work", None)?.points;
    ensure!(!checkpoints.is_empty(), "control emitted no checkpoints");
    let control = snapshot(tmp.path(), &options.query).context("inspecting control")?;
    tmp.close()?;
    let issues = control.issues(None);
    ensure!(
        issues.is_empty(),
        "invalid uninterrupted control: {issues:?}"
    );
    let range = 1..=checkpoints.len();
    if let Some(target) = only {
        ensure!(
            range.contains(&target.work),
            "choose an interruption between 1 and {}",
            checkpoints.len()
        );
    }
    let mut campaign = Campaign {
        worker,
        options,
        report: Report {
            seed: worker.seed,
            version: 1,
            control,
            checkpoints,
            cases: vec![],
            failed: 0,
        },
        remaining_bytes: MAX_REPORT,
    };
    for index in range.filter(|&i| only.is_none_or(|t| t.work == i)) {
        campaign
            .interrupt(seed.path(), index, only.and_then(|t| t.recovery))
            .with_context(|| format!("interruption {index}"))?;
    }
    seed.close()?;
    campaign
        .report
        .cases
        .sort_by_key(|c| (c.index, c.recovery_crash.as_ref().map(|r| r.index)));
    Ok(campaign.report)
}

impl Report {
    pub fn failed(&self) -> usize {
        self.failed
    }

    pub fn print(&self) {
        println!(
            "Control passed  |  records {}  |  files {}",
            self.control.records.len(),
            self.control.files.len()
        );
        for case in &self.cases {
            let result = if case.passed { "PASS" } else { "FAIL" };
            let recovery = case
                .recovery_crash
                .as_ref()
                .map(|r| format!(", then {} during recovery", r.checkpoint))
                .unwrap_or_default();
            println!(
                "{result}  #{} after {}{}  |  SQLite integrity {}  |  recovery attempts {}",
                case.id,
                case.checkpoint,
                recovery,
                case.after_crash.integrity(),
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
            "Cases tested {}  |  failed {}",
            self.cases.len(),
            self.failed()
        );
    }
}
