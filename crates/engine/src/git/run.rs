//! Running a `git` that can hang.
//!
//! A remote that accepts a connection and then says nothing keeps `git` waiting forever.
//! Git's own low-speed abort covers `http` alone. Each command that uses the network
//! therefore runs under a bound of this module's, whatever the transport:
//!
//! - [`within`] gives a short query a fixed time.
//! - [`watched`] gives a transfer as long as it needs, while it reports progress.

use crate::error::EngineError;
use crate::event::{Step, Stream};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions};
use std::collections::VecDeque;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

/// The rate under which git aborts an `http` transfer, in bytes per second.
const HTTP_STALL_BYTES_PER_SEC: &str = "1000";

/// The seconds an `http` transfer can stay under [`HTTP_STALL_BYTES_PER_SEC`].
const HTTP_STALL_SECS: &str = "60";

/// A [`command()`](super::command()) that reaches a remote.
///
/// It has git's `http` low-speed abort, which names the cause better than a kill does,
/// and it never prompts: a prompt waits for an operator who does not see it. The abort
/// is set as `-c` config for git's own transport and as `GIT_HTTP_LOW_SPEED_*` for the
/// `git-remote-https` helper. The caller adds the subcommand, and runs the result
/// through [`within`] or [`watched`].
pub(crate) fn network_command(repo: Option<&Path>) -> Command {
    let mut cmd = super::command(repo);
    cmd.args([
        "-c",
        &format!("http.lowSpeedLimit={HTTP_STALL_BYTES_PER_SEC}"),
    ])
    .args(["-c", &format!("http.lowSpeedTime={HTTP_STALL_SECS}")])
    .env("GIT_HTTP_LOW_SPEED_LIMIT", HTTP_STALL_BYTES_PER_SEC)
    .env("GIT_HTTP_LOW_SPEED_TIME", HTTP_STALL_SECS)
    .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

/// The error of a `git` that did not start, or whose end could not be read.
pub(super) fn spawn_error(context: &str, source: std::io::Error) -> EngineError {
    EngineError::CommandSpawn {
        command: "git".into(),
        context: context.to_string(),
        source,
    }
}

/// The error of a `git` that ran and failed, or that a bound stopped (`status` `None`).
pub(super) fn failure(context: &str, status: Option<i32>, stderr: String) -> EngineError {
    EngineError::CommandFailed {
        command: "git".into(),
        context: context.to_string(),
        status,
        stderr,
    }
}

/// `out` when the command succeeded, and its failure otherwise.
pub(super) fn success(out: Output, context: &str) -> Result<Output, EngineError> {
    if out.status.success() {
        return Ok(out);
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(failure(context, out.status.code(), stderr))
}

/// Start `command` with piped output in a process group of its own.
///
/// Git fetches through a helper such as `git-remote-https`, which inherits the pipes.
/// Stopping git alone would leave the helper with the write end open, and the threads
/// that drain the pipes would never see their end. The group is what a bound stops.
fn spawn_group(command: &mut Command, context: &str) -> Result<(Child, Pid), EngineError> {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| spawn_error(context, e))?;
    let group = Pid::from_child(&child);
    Ok((child, group))
}

/// `SIGKILL` a process group. Best-effort: one that has already ended is no error.
///
/// The leader must not have been waited for, so that its pid is still its own. A [`Pid`]
/// cannot be zero, so this cannot signal boot2deb's own group.
fn kill_group(group: Pid) {
    let _ = rustix::process::kill_process_group(group, Signal::KILL);
}

/// Everything `reader` gives until its end or an error.
fn drain(mut reader: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    bytes
}

/// Wait until `leader` has ended, without collecting its status.
fn wait_for_end(leader: Pid) {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    let interrupted = Some(rustix::io::Errno::INTR);
    while rustix::process::waitid(WaitId::Pid(leader), options).err() == interrupted {}
}

/// Run `command` and return its output, stopping it once `limit` has passed.
///
/// # Errors
///
/// [`EngineError::CommandFailed`] for a non-zero exit, and for a command that was
/// stopped, whose `status` is `None`. [`EngineError::CommandSpawn`] when git does not
/// start.
pub(crate) fn within(
    mut command: Command,
    context: &str,
    limit: Duration,
) -> Result<Output, EngineError> {
    let (mut child, group) = spawn_group(&mut command, context)?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let (ended, end) = mpsc::channel();
    std::thread::scope(|scope| {
        let stdout = scope.spawn(|| drain(stdout));
        let stderr = scope.spawn(|| drain(stderr));
        scope.spawn(move || {
            wait_for_end(group);
            let _ = ended.send(());
        });
        let stopped = end.recv_timeout(limit).is_err();
        if stopped {
            kill_group(group);
        }
        let status = child.wait().map_err(|e| spawn_error(context, e))?;
        let out = Output {
            status,
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        };
        if stopped {
            let why = format!("no answer within {}s", limit.as_secs());
            return Err(failure(context, None, why));
        }
        success(out, context)
    })
}

/// Run a transfer, stopping it once it has reported nothing for `silence`.
///
/// `command` must ask git for its progress (`--progress`), which git writes on every
/// transport, for the remote's work and for its own. A slow transfer that still delivers
/// is left to finish. The progress itself is not logged. Every other line is relayed to
/// `step`, and the last of them are the error's text.
///
/// # Errors
///
/// As [`within`].
pub(super) fn watched(
    mut command: Command,
    context: &str,
    silence: Duration,
    step: &Step,
) -> Result<(), EngineError> {
    let (mut child, group) = spawn_group(&mut command, context)?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let (tx, chunks) = mpsc::channel::<Vec<u8>>();
    let mut lines = Lines::default();
    let (status, stopped) =
        std::thread::scope(|scope| -> Result<(ExitStatus, bool), EngineError> {
            scope.spawn(|| drain(stdout));
            scope.spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) if tx.send(buf[..n].to_vec()).is_ok() => {}
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        _ => break,
                    }
                }
            });
            let stopped = loop {
                match chunks.recv_timeout(silence) {
                    Ok(chunk) => lines.push(&chunk, step),
                    Err(RecvTimeoutError::Disconnected) => break false,
                    Err(RecvTimeoutError::Timeout) => {
                        kill_group(group);
                        break true;
                    }
                }
            };
            let status = child.wait().map_err(|e| spawn_error(context, e))?;
            Ok((status, stopped))
        })?;
    lines.end(step);
    if stopped {
        let why = format!("the remote sent nothing for {}s", silence.as_secs());
        return Err(failure(context, None, why));
    }
    if status.success() {
        return Ok(());
    }
    let tail: Vec<String> = lines.tail.into();
    Err(failure(context, status.code(), tail.join("\n")))
}

/// Splits the stderr of a transfer into its lines, leaving the progress meters out.
#[derive(Default)]
struct Lines {
    partial: Vec<u8>,
    tail: VecDeque<String>,
}

impl Lines {
    /// Take the next bytes. A meter rewrites its line with a carriage return and ends it
    /// with `done.`, so neither form is a message.
    fn push(&mut self, bytes: &[u8], step: &Step) {
        for &b in bytes {
            match b {
                b'\r' => self.partial.clear(),
                b'\n' => self.end(step),
                _ => self.partial.push(b),
            }
        }
    }

    /// Relay the line so far, if it is a message.
    fn end(&mut self, step: &Step) {
        let line = String::from_utf8_lossy(&std::mem::take(&mut self.partial))
            .trim_end()
            .to_string();
        if line.is_empty() || line.ends_with(", done.") {
            return;
        }
        if self.tail.len() == crate::build::STDERR_TAIL {
            self.tail.pop_front();
        }
        self.tail.push_back(line.clone());
        step.relay(Stream::Stderr, line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use std::cell::RefCell;
    use std::time::Instant;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn a_query_returns_its_output_and_is_stopped_at_its_limit() {
        let out = within(sh("echo hi; echo err >&2"), "t", Duration::from_secs(5)).unwrap();
        assert_eq!(out.stdout, b"hi\n");
        assert_eq!(out.stderr, b"err\n");

        match within(sh("echo no >&2; exit 3"), "t", Duration::from_secs(5)) {
            Err(EngineError::CommandFailed { status, stderr, .. }) => {
                assert_eq!((status, stderr.as_str()), (Some(3), "no"));
            }
            other => panic!("expected a failure, got {other:?}"),
        }

        // The helper has the pipes open too, as `git-remote-https` does: stopping the
        // shell alone would leave the reads waiting for it.
        let start = Instant::now();
        match within(sh("sleep 30 & sleep 30"), "t", Duration::from_millis(200)) {
            Err(EngineError::CommandFailed { status: None, .. }) => {}
            other => panic!("expected a stop, got {other:?}"),
        }
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_transfer_runs_past_the_limit_while_it_reports_and_is_stopped_when_it_does_not() {
        let log = RefCell::new(Vec::new());
        let sink = |e: Event| {
            if let Event::Log { line, .. } = e {
                log.borrow_mut().push(line);
            }
        };
        let step = Step::start(&sink, "t");
        let limit = Duration::from_millis(500);
        let reporting = "for i in 1 2 3 4 5 6 7 8; do printf 'Receiving: %s\\r' $i >&2; \
                         sleep 0.1; done; \
                         printf 'Receiving: 8, done.\\nwarning: a message\\n' >&2";
        watched(sh(reporting), "t", limit, &step).unwrap();
        assert_eq!(
            *log.borrow(),
            ["warning: a message"],
            "meters are not logged"
        );

        let start = Instant::now();
        match watched(sh("echo begun >&2; sleep 30 & sleep 30"), "t", limit, &step) {
            Err(EngineError::CommandFailed {
                status: None,
                stderr,
                ..
            }) => assert!(stderr.contains("sent nothing"), "{stderr}"),
            other => panic!("expected a stop, got {other:?}"),
        }
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_failed_transfer_reports_its_messages_and_not_its_meters() {
        let sink = |_: Event| {};
        let step = Step::start(&sink, "t");
        let script = "printf 'remote: Counting: 1\\rremote: Counting: 5, done.\\n' >&2; \
                      echo 'fatal: it broke' >&2; exit 128";
        match watched(sh(script), "t", Duration::from_secs(5), &step) {
            Err(EngineError::CommandFailed { status, stderr, .. }) => {
                assert_eq!((status, stderr.as_str()), (Some(128), "fatal: it broke"));
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }
}
