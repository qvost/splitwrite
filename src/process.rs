use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    process::{Pid, PidfdFlags, Signal, kill_process_group, pidfd_open},
};

pub const MAX_POINTS: usize = 128;

pub struct Worker {
    pub program: PathBuf,
    pub demo: Option<crate::DemoOptions>,
    pub args: Vec<OsString>,
    pub timeout: Duration,
    pub seed: u64,
    pub cancelled: Arc<AtomicBool>,
}

pub struct Run {
    pub points: Vec<String>,
    pub code: Option<i32>,
    pub stderr: String,
}

// Keep the leader unreaped until its process group has been signalled. The
// kernel cannot recycle the group ID while our direct child is a zombie.
struct Guard(Option<Child>);

impl Guard {
    fn finish(&mut self) -> Result<ExitStatus> {
        let mut child = self.0.take().unwrap();
        let killed = kill_process_group(Pid::from_child(&child), Signal::KILL);
        if killed.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        if let Err(error) = killed
            && error != rustix::io::Errno::SRCH
        {
            return Err(error.into());
        }
        Ok(status)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.0.is_some() {
            let _ = self.finish();
        }
    }
}

impl Worker {
    /// A worker blocks after flushing each checkpoint until we grant it one
    /// more operation. For a crash we withhold the grant and wait for SIGKILL.
    pub fn start(&self, root: &Path, phase: &str, stop: Option<&[String]>) -> Result<Run> {
        self.run(root, phase, stop)
            .with_context(|| format!("{phase} worker"))
    }

    fn run(&self, root: &Path, phase: &str, stop: Option<&[String]>) -> Result<Run> {
        let deadline = Instant::now() + self.timeout;
        ensure!(!self.cancelled.load(Ordering::Relaxed), "cancelled");
        let child = Command::new(&self.program)
            .args(&self.args)
            .arg(phase)
            .current_dir(root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("SPLITWRITE_ROOT", root)
            .env("SPLITWRITE_SEED", self.seed.to_string())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("cannot start {}", self.program.display()))?;
        let mut guard = Guard(Some(child));
        let child = guard.0.as_mut().unwrap();
        let pid = pidfd_open(Pid::from_child(child), PidfdFlags::empty())
            .context("pidfd_open requires Linux 5.3+ and permission to use pidfds")?;
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let mut points = Vec::new();
        let mut out_open = true;
        let mut err_open = true;
        let mut status = None;
        loop {
            ensure!(!self.cancelled.load(Ordering::Relaxed), "cancelled");
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "timed out after {} ms",
                self.timeout.as_millis()
            );
            let interval = Timespec::try_from(remaining.min(Duration::from_millis(50)))?;
            let mut fds = Vec::with_capacity(3);
            if out_open {
                fds.push(PollFd::new(&stdout, PollFlags::IN));
            }
            if err_open {
                fds.push(PollFd::new(&stderr, PollFlags::IN));
            }
            if status.is_none() {
                fds.push(PollFd::new(&pid, PollFlags::IN));
            }
            if fds.is_empty() {
                break;
            }
            match poll(&mut fds, Some(&interval)) {
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
                Ok(0) => continue,
                Ok(_) => {}
            }
            let mut events = fds.into_iter().map(|fd| !fd.revents().is_empty());
            let read_out = out_open && events.next().unwrap();
            let read_err = err_open && events.next().unwrap();
            let exited = status.is_none() && events.next().unwrap();
            let mut buf = [0; 4096];
            if read_err {
                let n = stderr.read(&mut buf)?;
                err_open = n > 0;
                errors.extend_from_slice(&buf[..n]);
                ensure!(errors.len() <= 65536, "stderr exceeded 64 KiB");
            }
            if read_out {
                let n = stdout.read(&mut buf)?;
                out_open = n > 0;
                output.extend_from_slice(&buf[..n]);
                ensure!(
                    output.len() <= 100,
                    "checkpoint line too long or worker did not wait"
                );
                if output.contains(&b'\n') {
                    let line = std::str::from_utf8(&output)?;
                    let name = line
                        .strip_prefix("checkpoint ")
                        .and_then(|v| v.strip_suffix('\n'))
                        .context("expected 'checkpoint NAME' on stdout")?;
                    ensure!(
                        matches!(phase, "work" | "recover"),
                        "{phase} cannot emit checkpoints"
                    );
                    ensure!(
                        !name.is_empty()
                            && name.len() <= 80
                            && name
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c)),
                        "invalid checkpoint name"
                    );
                    ensure!(points.len() < MAX_POINTS, "over {MAX_POINTS} checkpoints");
                    ensure!(
                        status.is_none() && !exited,
                        "worker exited without waiting for acknowledgement"
                    );
                    if let Some(expected) = stop {
                        ensure!(
                            expected.get(points.len()).is_some_and(|s| s == name),
                            "checkpoint {} changed: expected {:?}, saw {name}",
                            points.len() + 1,
                            expected.get(points.len())
                        );
                    }
                    points.push(name.to_owned());
                    output.clear();
                    if stop.is_some_and(|target| target.len() == points.len()) {
                        let status = guard.finish()?;
                        ensure!(status.signal() == Some(9), "expected SIGKILL, got {status}");
                        return Ok(Run {
                            points,
                            code: None,
                            stderr: String::from_utf8_lossy(&errors).into(),
                        });
                    }
                    stdin
                        .write_all(b"continue\n")
                        .context("worker did not wait for acknowledgement")?;
                }
            }
            if exited {
                status = Some(guard.finish()?);
            }
        }
        let status = status.unwrap();
        let stderr = String::from_utf8_lossy(&errors).trim().to_owned();
        ensure!(output.is_empty(), "unterminated checkpoint on stdout");
        ensure!(
            stop.is_none(),
            "target checkpoint not reached ({status}) {stderr}"
        );
        if !status.success() && phase != "recover" {
            bail!("{status} {stderr}");
        }
        ensure!(
            status.code().is_some(),
            "worker died unexpectedly ({status}) {stderr}"
        );
        Ok(Run {
            points,
            code: status.code(),
            stderr,
        })
    }
}
