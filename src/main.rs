#![forbid(unsafe_code)]

#[cfg(not(target_os = "linux"))]
compile_error!("splitwrite requires Linux");

mod check;
mod demo;
mod fixture;
mod process;
mod runner;

use std::sync::{Arc, atomic::AtomicBool};
use std::time::Duration;
use std::{ffi::OsString, path::PathBuf, process::ExitCode};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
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
    /// Run the control and reproduce one interruption by its one-based index
    Replay {
        /// Work checkpoint W or work and recovery checkpoints W.R
        case: String,
        #[command(flatten)]
        demo: DemoOptions,
        /// Repeat the original fixture command, or omit it for the demo
        #[arg(last = true, num_args = 1..)]
        worker: Vec<OsString>,
        #[command(flatten)]
        options: Options,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Journal {
    Wal,
    Delete,
}

#[derive(Args)]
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
    /// Reproducible input for fixtures that use SPLITWRITE_SEED
    #[arg(long, default_value = "0")]
    seed: u64,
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
    let (case, options, demo, worker) = match action {
        Action::Demo { demo, options } => (None, options, Some(demo), vec![]),
        Action::Replay {
            case,
            demo,
            worker,
            options,
        } => (Some(case), options, Some(demo), worker),
        Action::Run { options, worker } => (None, options, None, worker),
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
        let path = PathBuf::from(program)
            .canonicalize()
            .with_context(|| format!("resolve local worker {program:?}"))?;
        ensure!(path.is_file(), "expected an executable file");
        (path, args.to_vec())
    } else {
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
        args,
        seed: options.seed,
        timeout: Duration::from_millis(options.timeout_ms),
        cancelled,
    };
    runner::run(&worker, &options, target)
}

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some("__import".as_ref()) {
        return demo::worker().unwrap_or_else(|error| {
            eprintln!("{error:#}");
            ExitCode::from(2)
        });
    }
    let cli = Cli::parse();
    match execute(cli.command) {
        Ok(report) => {
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                report.print();
            }
            ExitCode::from(u8::from(report.failed() != 0))
        }
        Err(error) => {
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({"version": 1, "error": format!("{error:#}")})
                );
            } else {
                eprintln!("splitwrite: {error:#}");
            }
            ExitCode::from(2)
        }
    }
}
