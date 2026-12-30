#![forbid(unsafe_code)]

#[cfg(not(target_os = "linux"))]
compile_error!("splitwrite requires Linux");

mod check;
mod demo;
mod fixture;
mod process;
mod runner;

use std::io::{self, Write};
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Duration;
use std::{ffi::OsString, path::PathBuf, process::ExitCode};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use signal_hook::consts::{SIGINT, SIGTERM};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Action,
    /// Write one machine-readable report to stdout
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Action {
    /// Interrupt a SQLite photo importer in fresh temporary directories
    Demo {
        #[command(flatten)]
        demo: DemoOptions,
        #[command(flatten)]
        options: Options,
    },
    /// Run a trusted fixture that only uses disposable test data
    Run {
        #[command(flatten)]
        options: Options,
        /// Local executable path followed by optional arguments
        #[arg(last = true, required = true, num_args = 1..)]
        worker: Vec<OsString>,
    },
    /// Reproduce an interruption by index or restart recovery from a saved case
    Replay {
        /// Work checkpoint W or work and recovery checkpoints W.R
        #[arg(required_unless_present = "from")]
        case: Option<String>,
        /// Restart recovery from a trusted saved failure directory
        #[arg(long, value_name = "DIR", conflicts_with_all = ["case", "fixed", "journal", "query", "seed", "attempts", "crash_recovery", "save_failure", "worker_check"])]
        from: Option<PathBuf>,
        #[command(flatten)]
        demo: DemoOptions,
        /// Repeat the original fixture command, or omit it for the demo
        #[arg(last = true, num_args = 1..)]
        worker: Vec<OsString>,
        #[command(flatten)]
        options: Options,
    },
}

#[derive(Clone, Copy, ValueEnum, Serialize, Deserialize)]
enum Journal {
    Wal,
    Delete,
}

#[derive(Args, Clone, Copy, Serialize, Deserialize)]
struct DemoOptions {
    /// Persist intent before moving the photo and resume it on restart
    #[arg(long)]
    fixed: bool,
    /// SQLite journal mode for the demo
    #[arg(long, value_enum, default_value = "wal")]
    journal: Journal,
}

#[derive(Args)]
struct Options {
    /// SQL SELECT returning two columns, record ID and path relative to files/
    #[arg(long, default_value = check::DEFAULT_QUERY)]
    query: String,
    /// Obtain records from a check phase instead of querying SQLite
    #[arg(long, conflicts_with = "query")]
    worker_check: bool,
    /// Reproducible input for fixtures that use SPLITWRITE_SEED
    #[arg(long, default_value = "0")]
    seed: u64,
    /// Save the first failed case to a new directory
    #[arg(long, value_name = "DIR")]
    save_failure: Option<PathBuf>,
    /// Also interrupt recovery at each checkpoint it reaches
    #[arg(long)]
    crash_recovery: bool,
    /// Maximum recovery starts after a crash, including retries on exit 75
    #[arg(long, default_value = "2", value_parser = clap::value_parser!(u8).range(1..=8))]
    attempts: u8,
    /// Wall-clock limit for each worker invocation
    #[arg(long, default_value = "5000", value_parser = clap::value_parser!(u64).range(1..=60000))]
    timeout_ms: u64,
}

fn execute(action: Action) -> Result<runner::Report> {
    let (case, mut options, mut demo, worker, from) = match action {
        Action::Demo { demo, options } => (None, options, Some(demo), vec![], None),
        Action::Replay {
            case,
            from,
            demo,
            worker,
            options,
        } => (case, options, Some(demo), worker, from),
        Action::Run { options, worker } => (None, options, None, worker, None),
    };
    let saved = if let Some(path) = from {
        let (saved, original) = runner::Saved::open(&path, &mut options, !worker.is_empty())?;
        demo = original;
        Some(saved)
    } else {
        None
    };
    let target = case.as_deref().map(runner::Target::parse).transpose()?;
    ensure!(
        target.is_none() || !options.crash_recovery,
        "use replay W.R to select one crash during recovery"
    );
    let (program, args) = if let Some((program, args)) = worker.split_first() {
        ensure!(
            !demo.is_some_and(|d| d.fixed || matches!(d.journal, Journal::Delete)),
            "--fixed and --journal are demo options"
        );
        demo = None;
        let path = PathBuf::from(program)
            .canonicalize()
            .with_context(|| format!("resolve local worker {program:?}"))?;
        ensure!(path.is_file(), "expected an executable file");
        (path, args.to_vec())
    } else {
        ensure!(
            !options.worker_check,
            "--worker-check requires an external worker"
        );
        let demo = demo.context("missing worker path after --")?;
        (
            std::env::current_exe()?,
            demo::arguments(demo.fixed, demo.journal),
        )
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register(signal, cancelled.clone())?;
    }
    let worker = process::Worker {
        program,
        demo,
        args,
        seed: options.seed,
        timeout: Duration::from_millis(options.timeout_ms),
        cancelled,
    };
    match saved {
        Some(case) => case.replay(&worker, &options),
        None => runner::run(&worker, &options, target),
    }
}

fn print_error(json: bool, message: &str) -> ExitCode {
    if json {
        let error = serde_json::json!({"version": 1, "error": message});
        let _ = writeln!(io::stdout().lock(), "{error}");
    } else {
        let _ = writeln!(io::stderr().lock(), "splitwrite: {message}");
    }
    ExitCode::from(2)
}

fn print_report(report: &runner::Report, json: bool) -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    if json {
        serde_json::to_writer_pretty(&mut out, report)?;
        writeln!(out)?;
    } else {
        report.print(&mut out)?;
    }
    out.flush()
}

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some("__import".as_ref()) {
        return demo::worker().unwrap_or_else(|error| {
            eprintln!("{error:#}");
            ExitCode::from(2)
        });
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            // Parsing failed, so only check for our own flag before the worker command.
            let json = std::env::args_os()
                .skip(1)
                .take_while(|arg| arg != "--")
                .any(|arg| arg == "--json");
            if json && error.use_stderr() {
                return print_error(true, error.to_string().trim());
            }
            error.exit();
        }
    };
    let report = match execute(cli.command) {
        Ok(report) => report,
        Err(error) => return print_error(cli.json, &format!("{error:#}")),
    };
    if let Err(error) = print_report(&report, cli.json)
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return print_error(false, &format!("writing report: {error}"));
    }
    ExitCode::from(u8::from(report.failed() != 0))
}
