use crate::config::Config;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Git child that never inherits the TTY (TUI composer stays clean).
pub fn git_command() -> Command {
    let mut c = Command::new("git");
    c.stdin(Stdio::null());
    c.stdout(Stdio::null());
    c.stderr(Stdio::null());
    c.env("GIT_TERMINAL_PROMPT", "0");
    c.env("GIT_PAGER", "");
    c
}

/// Git child with captured stdio (never inherit).
pub fn git_capture() -> Command {
    let mut c = Command::new("git");
    c.stdin(Stdio::null());
    c.stdout(Stdio::piped());
    c.stderr(Stdio::piped());
    c.env("GIT_TERMINAL_PROMPT", "0");
    c.env("GIT_PAGER", "");
    c
}

/// Longest a git subprocess may run before it is killed (process group).
/// Local operations finish in well under a second; this leaves room for a
/// fetch or push over a slow link and still bounds a hung one (#556).
pub const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// [`GIT_TIMEOUT`], or in a test the limit set by [`with_git_timeout`] on
/// this thread.
pub fn git_timeout() -> Duration {
    #[cfg(test)]
    if let Some(d) = TEST_GIT_TIMEOUT.with(|c| c.get()) {
        return d;
    }
    GIT_TIMEOUT
}

#[cfg(test)]
thread_local! {
    static TEST_GIT_TIMEOUT: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with every `git_output` on this thread limited to `timeout`, so a
/// test can time git out without waiting for [`GIT_TIMEOUT`].
#[cfg(test)]
pub(crate) fn with_git_timeout<T>(timeout: Duration, f: impl FnOnce() -> T) -> T {
    // Restores the limit on every exit, a panic included.
    struct Restore(Option<Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_GIT_TIMEOUT.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(TEST_GIT_TIMEOUT.with(|c| c.replace(Some(timeout))));
    f()
}

/// Longest a small local command (`ps`, `hostname`, `pmset`, `loginctl`) may
/// run on the serve path. They answer in milliseconds; the limit is for one
/// that hangs (#692).
pub const LOCAL_CMD_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest one `gh` call that reads or posts something may run (#692).
pub const GH_TIMEOUT: Duration = Duration::from_secs(120);

/// `Command::output` with a time limit, for call sites that handle an
/// `io::Result`: [`output_with_timeout`], a timeout as
/// `io::ErrorKind::TimedOut`. Code `atr serve` runs must use this (or another
/// bounded call), never a bare `output()` / `status()`: a child that hangs
/// would hold its thread for good (#692).
pub fn output_within(
    cmd: &mut Command,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    output_with_timeout(cmd, timeout).map_err(|e| match e.downcast::<std::io::Error>() {
        Ok(io) => io,
        Err(e) => match e.downcast_ref::<TimedOut>() {
            Some(t) => std::io::Error::new(std::io::ErrorKind::TimedOut, t.to_string()),
            None => std::io::Error::other(format!("{e:#}")),
        },
    })
}

/// [`output_within`], feeding `input` to the command's stdin.
pub fn output_within_stdin(
    cmd: &mut Command,
    input: Vec<u8>,
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    with_stdin(cmd, input, |cmd| output_within(cmd, timeout))
}

/// Run `f` with `input` on the command's stdin, written from a thread, so a
/// large input cannot block this one.
fn with_stdin<T>(
    cmd: &mut Command,
    input: Vec<u8>,
    f: impl FnOnce(&mut Command) -> std::io::Result<T>,
) -> std::io::Result<T> {
    use std::io::Write;
    let (reader, mut writer) = std::io::pipe()?;
    cmd.stdin(reader);
    // Not joined: whoever still holds the read end after the command is gone
    // must not hold this call. The write ends with EPIPE once nobody does.
    std::thread::spawn(move || {
        let _ = writer.write_all(&input);
    });
    let out = f(cmd);
    cmd.stdin(Stdio::null());
    out
}

/// `output` and `status` for git commands with a time limit: past it the
/// command's process group is killed (by its own pid) and the call fails with
/// an `io::ErrorKind::TimedOut` error, so existing `io::Result` handling at
/// the call sites keeps working.
pub trait GitRun {
    fn git_output_within(&mut self, timeout: Duration) -> std::io::Result<std::process::Output>;

    fn git_output(&mut self) -> std::io::Result<std::process::Output> {
        self.git_output_within(git_timeout())
    }

    fn git_status(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.git_output().map(|o| o.status)
    }

    /// Like [`GitRun::git_output`], feeding `input` to the command's stdin
    /// from a thread, so a large input cannot block this one.
    fn git_output_stdin(&mut self, input: Vec<u8>) -> std::io::Result<std::process::Output>;
}

impl GitRun for Command {
    fn git_output_stdin(&mut self, input: Vec<u8>) -> std::io::Result<std::process::Output> {
        with_stdin(self, input, |cmd| cmd.git_output())
    }

    fn git_output_within(&mut self, timeout: Duration) -> std::io::Result<std::process::Output> {
        // A read-only git (status, diff, rev-list) must not take the index
        // lock to refresh it: when the time is up the command is killed, and
        // a killed holder leaves `index.lock` behind. Writers (reset,
        // checkout, commit) take their locks whatever this says.
        self.env("GIT_OPTIONAL_LOCKS", "0");
        output_within(self, timeout)
    }
}

/// Run blocking work (git, disk) from async code without stalling the
/// runtime's other tasks: `block_in_place` on a multi-thread runtime, inline
/// anywhere else (a current-thread test runtime cannot hand its worker off).
pub fn blocking_here<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// [`tokio::task::spawn_blocking`] that keeps the caller's tracing span (and
/// its subscriber), so a line logged on the blocking thread has the same
/// context as the caller's (a task run's `task`, `provider` and `lane`, #557).
pub fn spawn_blocking_in_span<F, R>(f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatch, || span.in_scope(f))
    })
}

/// Bounded HTTP client for outbound calls (Telegram, webhooks, notify).
/// ureq has no default timeout; without one a hung peer blocks the thread forever.
/// One client per timeout for the whole process, so calls to the same host
/// reuse its connection instead of a new TCP and TLS handshake each (#541).
pub fn ureq_agent(timeout: Duration) -> ureq::Agent {
    static AGENTS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<Duration, ureq::Agent>>,
    > = std::sync::LazyLock::new(Default::default);
    lock_or_recover(&AGENTS)
        .entry(timeout)
        .or_insert_with(|| {
            ureq::AgentBuilder::new()
                .timeout(timeout)
                .user_agent("atr")
                .build()
        })
        .clone()
}

/// Largest JSON response atr reads from another atr or a service (#555).
/// ureq's `into_json` reads without a limit; a peer could send without end.
pub const MAX_JSON_RESPONSE: u64 = 16 * 1024 * 1024;

/// The JSON body of `resp`, read up to [`MAX_JSON_RESPONSE`] bytes; a longer
/// body is an error. Use instead of `ureq::Response::into_json`.
pub fn read_json<T: serde::de::DeserializeOwned>(resp: ureq::Response) -> std::io::Result<T> {
    read_json_capped(resp.into_reader(), MAX_JSON_RESPONSE)
}

/// Longest error body read from another atr or service ([`read_text`]).
pub const MAX_ERROR_BODY: u64 = 64 * 1024;

/// A response body as text, cut at [`MAX_ERROR_BODY`] bytes (#555): for
/// error bodies that are only shown or searched for an `error` field. Empty
/// when it cannot be read.
pub fn read_text(resp: ureq::Response) -> String {
    use std::io::Read;
    let mut body = Vec::new();
    let _ = resp
        .into_reader()
        .take(MAX_ERROR_BODY)
        .read_to_end(&mut body);
    String::from_utf8_lossy(&body).into_owned()
}

/// The body of `resp` as UTF-8 text, up to [`MAX_JSON_RESPONSE`] bytes; a
/// longer body is an error. Use instead of `ureq::Response::into_string` when
/// reading a structured response body (#594).
pub fn read_string(resp: ureq::Response) -> std::io::Result<String> {
    let body = read_bytes_capped(resp.into_reader(), MAX_JSON_RESPONSE)?;
    String::from_utf8(body).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn read_bytes_capped(reader: impl std::io::Read, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut body = Vec::new();
    reader.take(max.saturating_add(1)).read_to_end(&mut body)?;
    if body.len() as u64 > max {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("response body over {max} bytes"),
        ));
    }
    Ok(body)
}

/// [`read_json`] over any reader with its own cap.
pub fn read_json_capped<T: serde::de::DeserializeOwned>(
    reader: impl std::io::Read,
    max: u64,
) -> std::io::Result<T> {
    let body = read_bytes_capped(reader, max)?;
    serde_json::from_slice(&body).map_err(std::io::Error::from)
}

/// Spawning a script right after it was written can fail with ETXTBSY
/// ("Text file busy"): a child forked by another thread at that moment still
/// holds the write fd until it execs. The fd closes within milliseconds, so
/// retry the spawn while (and only while) the error is ExecutableFileBusy.
const EXEC_BUSY_TRIES: u32 = 50;

fn exec_busy_backoff(attempt: u32) -> Duration {
    Duration::from_millis(5u64 << attempt.min(4))
}

pub fn retry_exec_busy<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut attempt = 0;
    loop {
        match f() {
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && attempt + 1 < EXEC_BUSY_TRIES =>
            {
                std::thread::sleep(exec_busy_backoff(attempt));
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// A command that still ran when its time was up; it was killed and its
/// output dropped. [`output_with_timeout`] and
/// [`output_retry_busy_timeout`] fail with it, so a caller can tell a
/// timeout from a command that could not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimedOut(pub Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "command timed out after {:?}", self.0)
    }
}

impl std::error::Error for TimedOut {}

/// Async version of [`output_with_timeout`] for `tokio::process::Command`,
/// with [`retry_exec_busy`] on spawn and stdin null: returns no later than
/// `timeout` (plus one tick), whoever still holds the output pipes (#285,
/// the hazard of #279). The same rules:
///
/// - the command exits and both pipes close: its output;
/// - the command exits, nothing of its process group is left and a pipe is
///   still open: what was written, at once;
/// - the command exits, its group still runs and a pipe is still open at the
///   timeout: what was written so far, with a WARN;
/// - the command still runs at the timeout: its process group is killed and
///   the call fails with [`TimedOut`].
///
/// The pipes are read on the runtime (no reader task is left behind on a
/// pipe that never closes), and the command runs in its own process group.
pub async fn output_retry_busy_timeout(
    cmd: &mut tokio::process::Command,
    timeout: Duration,
) -> Result<std::process::Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let name = command_name(cmd.as_std());
    let mut child = retry_exec_busy(|| cmd.spawn())?;
    let group = child.id().unwrap_or(0);
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (mut out_buf, mut err_buf) = ([0u8; 16 * 1024], [0u8; 16 * 1024]);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut exited: Option<std::process::ExitStatus> = None;
    loop {
        // One event: the deadline, some output, the command's exit, or a
        // quiet tick once it has exited. The checks below run after every
        // one of them, so a command (or a holder of its pipe) that keeps
        // writing cannot keep the call from ending (#285 review).
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => {}
            n = read_some(&mut stdout, &mut out_buf) => {
                take_read(n, &mut stdout, &out_buf, &mut out);
            }
            n = read_some(&mut stderr, &mut err_buf) => {
                take_read(n, &mut stderr, &err_buf, &mut err);
            }
            status = child.wait(), if exited.is_none() => {
                exited = Some(status?);
            }
            _ = tokio::time::sleep(OUTPUT_TICK), if exited.is_some() => {}
        }
        // A pipe that never runs dry (a holder that writes without a pause)
        // keeps the `wait` arm above from being polled: look at the command
        // after every event, as `output_with_timeout` does.
        if exited.is_none() {
            exited = child.try_wait()?;
        }
        let timed_out = tokio::time::Instant::now() >= deadline;
        let Some(status) = exited else {
            if !timed_out {
                continue;
            }
            if group > 0 {
                unsafe {
                    libc::kill(-(group as libc::pid_t), libc::SIGKILL);
                }
            }
            // Reap it, so a timed-out command leaves no zombie behind.
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            tracing::warn!(
                command = %name,
                timeout_secs = timeout.as_secs_f32(),
                "command timed out; killed, its output is dropped"
            );
            return Err(TimedOut(timeout).into());
        };
        let output = |out, err| std::process::Output {
            status,
            stdout: out,
            stderr: err,
        };
        if stdout.is_none() && stderr.is_none() {
            return Ok(output(out, err));
        }
        if group == 0 || !group_alive(group) {
            // Every writer of the command is gone, so all it wrote is in the
            // pipes now: take what is there (one tick at most, whoever
            // writes after), then leave a pipe that is still open to whoever
            // holds it.
            let drain_until = (tokio::time::Instant::now() + OUTPUT_TICK).min(deadline);
            while stdout.is_some() || stderr.is_some() {
                let read = tokio::time::timeout_at(drain_until, async {
                    tokio::select! {
                        n = read_some(&mut stdout, &mut out_buf) => {
                            take_read(n, &mut stdout, &out_buf, &mut out);
                        }
                        n = read_some(&mut stderr, &mut err_buf) => {
                            take_read(n, &mut stderr, &err_buf, &mut err);
                        }
                    }
                })
                .await;
                if read.is_err() {
                    break;
                }
            }
            if stdout.is_some() || stderr.is_some() {
                tracing::debug!(
                    command = %name,
                    "command exited and a process outside it holds its output pipe; not waiting for end-of-file"
                );
            }
            return Ok(output(out, err));
        }
        if timed_out {
            tracing::warn!(
                command = %name,
                timeout_secs = timeout.as_secs_f32(),
                "command exited but a process it left running holds its output pipe; returning what was written so far"
            );
            return Ok(output(out, err));
        }
    }
}

/// One read from a pipe that is still open; never ready for a closed one.
async fn read_some<R: tokio::io::AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    use tokio::io::AsyncReadExt;
    match pipe.as_mut() {
        Some(p) => p.read(buf).await,
        None => std::future::pending().await,
    }
}

/// Keep what [`read_some`] read. End-of-file or an error closes our end.
fn take_read<R>(n: std::io::Result<usize>, pipe: &mut Option<R>, buf: &[u8], into: &mut Vec<u8>) {
    match n {
        Ok(0) => *pipe = None,
        Ok(n) => into.extend_from_slice(&buf[..n]),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
        Err(_) => *pipe = None,
    }
}

/// How often [`output_with_timeout`] looks at the child and at the clock.
const OUTPUT_TICK: Duration = Duration::from_millis(25);

/// Run `cmd` capturing stdout and stderr, and return no later than `timeout`
/// (plus one tick), whoever still holds the output pipes (#279).
///
/// End-of-file on a pipe needs every holder of its write end to close it, and
/// a holder need not be the command: a child it detached (a dev server), or
/// another process that inherited the pipe when a different thread spawned it
/// at the same moment (macOS has no `pipe2`, so a new pipe is not
/// close-on-exec from the start). So end-of-file is never waited for without
/// a limit:
///
/// - the command exits and both pipes close: its output;
/// - the command exits, nothing of its process group is left and a pipe is
///   still open: what was written, at once, with a DEBUG line. Whoever holds
///   the pipe is outside the command;
/// - the command exits, its group still runs and a pipe is still open at the
///   timeout: what was written so far, with a WARN naming the command. The
///   group is left alone, as it was before;
/// - the command still runs at the timeout: its process group is killed, the
///   pipes are closed unread and the call fails with `timed out`, with a
///   WARN naming the command.
///
/// Unix only, like the runner: the pipes are read with `poll(2)`.
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<std::process::Output> {
    output_with_timeout_on(cmd, timeout, |_| {})
}

/// [`output_with_timeout`], telling `spawned` the pid of the command (also
/// its process group) as soon as it runs, so a caller can publish it for a
/// cancel to kill.
pub fn output_with_timeout_on(
    cmd: &mut Command,
    timeout: Duration,
    spawned: impl FnOnce(u32),
) -> Result<std::process::Output> {
    use std::os::unix::process::CommandExt;
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let name = command_name(cmd);
    let mut child = retry_exec_busy(|| cmd.spawn())?;
    let group = child.id();
    spawned(group);
    let mut pipes = Capture::new(child.stdout.take(), child.stderr.take());
    let started = std::time::Instant::now();
    let mut exited = None;
    loop {
        pipes.pump(OUTPUT_TICK);
        if exited.is_none() {
            match child.try_wait() {
                Ok(status) => exited = status,
                Err(e) => {
                    kill_and_reap(&mut child);
                    return Err(e.into());
                }
            }
        }
        let timed_out = started.elapsed() >= timeout;
        let Some(status) = exited else {
            if timed_out {
                kill_and_reap(&mut child);
                tracing::warn!(
                    command = %name,
                    timeout_secs = timeout.as_secs_f32(),
                    "command timed out; killed, its output is dropped"
                );
                return Err(TimedOut(timeout).into());
            }
            continue;
        };
        if pipes.closed() {
            return Ok(pipes.output(status));
        }
        if !group_alive(group) {
            // Every writer of the command is gone, so all it wrote is in the
            // pipes now: take that and leave a pipe that is still open to
            // whoever holds it.
            while started.elapsed() < timeout && pipes.pump(Duration::ZERO) {}
            if !pipes.closed() {
                tracing::debug!(
                    command = %name,
                    "command exited and a process outside it holds its output pipe; not waiting for end-of-file"
                );
            }
            return Ok(pipes.output(status));
        }
        if timed_out {
            tracing::warn!(
                command = %name,
                timeout_secs = timeout.as_secs_f32(),
                "command exited but a process it left running holds its output pipe; returning what was written so far"
            );
            return Ok(pipes.output(status));
        }
    }
}

/// The program and its first argument (`git fetch`, `ps -o`), for a log
/// line. Later arguments stay out: they can be a URL or text from a user.
fn command_name(cmd: &Command) -> String {
    let program = Path::new(cmd.get_program())
        .file_name()
        .unwrap_or(cmd.get_program())
        .to_string_lossy()
        .into_owned();
    let mut args = cmd.get_args();
    let Some(first) = args.next() else {
        return program;
    };
    let mut first = first.to_string_lossy().into_owned();
    truncate_utf8_in_place(&mut first, 40);
    match args.count() {
        0 => format!("{program} {first}"),
        more => format!("{program} {first} (+{more} args)"),
    }
}

/// True while a process of group `pgid` exists. Only "no such process" means
/// the group is gone; a group we may not signal is still a group.
fn group_alive(pgid: u32) -> bool {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return true;
    };
    if pgid <= 0 {
        return true;
    }
    let gone = unsafe { libc::kill(-pgid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    !gone
}

/// The two output pipes of a child, read from the calling thread with
/// `poll(2)`: a read never blocks, and reading stops when the caller stops
/// asking (no reader thread is left behind on a pipe that never closes).
struct Capture {
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    out: Vec<u8>,
    err: Vec<u8>,
}

impl Capture {
    fn new(
        stdout: Option<std::process::ChildStdout>,
        stderr: Option<std::process::ChildStderr>,
    ) -> Self {
        Self {
            stdout,
            stderr,
            out: Vec::new(),
            err: Vec::new(),
        }
    }

    /// Both pipes reached end-of-file.
    fn closed(&self) -> bool {
        self.stdout.is_none() && self.stderr.is_none()
    }

    fn output(self, status: std::process::ExitStatus) -> std::process::Output {
        std::process::Output {
            status,
            stdout: self.out,
            stderr: self.err,
        }
    }

    /// Wait up to `wait` for either pipe to have something, then read what
    /// is there. True when bytes arrived or a pipe closed, false when
    /// nothing happened in `wait`.
    fn pump(&mut self, wait: Duration) -> bool {
        use std::os::fd::AsRawFd;
        if self.closed() {
            // Nothing to poll: the caller waits for the child only.
            std::thread::sleep(wait);
            return false;
        }
        // poll skips a negative fd and reports nothing for it.
        let mut fds = [libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        }; 2];
        if let Some(p) = &self.stdout {
            fds[0].fd = p.as_raw_fd();
        }
        if let Some(p) = &self.stderr {
            fds[1].fd = p.as_raw_fd();
        }
        let ms = libc::c_int::try_from(wait.as_millis()).unwrap_or(libc::c_int::MAX);
        let ready = loop {
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) };
            if n == -1 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {
                continue;
            }
            break n;
        };
        if ready <= 0 {
            return false;
        }
        // Any event (data, hang-up, error) means one read returns at once.
        if fds[0].revents != 0 {
            read_ready(&mut self.stdout, &mut self.out);
        }
        if fds[1].revents != 0 {
            read_ready(&mut self.stderr, &mut self.err);
        }
        true
    }
}

/// One read from a pipe that `poll` reported ready. End-of-file or an error
/// closes our end; an interrupted read is left for the next round.
fn read_ready<R: std::io::Read>(pipe: &mut Option<R>, into: &mut Vec<u8>) {
    let Some(p) = pipe.as_mut() else {
        return;
    };
    let mut buf = [0u8; 16 * 1024];
    match p.read(&mut buf) {
        Ok(0) => *pipe = None,
        Ok(n) => into.extend_from_slice(&buf[..n]),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
        Err(_) => *pipe = None,
    }
}

fn kill_and_reap(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub fn current_bin() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .unwrap_or_else(|| PathBuf::from("atr"))
}

pub fn pid_path(cfg: &Config) -> PathBuf {
    cfg.state_db
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("atr.pid")
}

/// The pid file of the daemon that owns the config at `config_path`. A hub
/// config (`hub.toml`) has its own file, `atr-hub.pid`, so a host that runs a
/// hub and a worker never signals the wrong one, whatever their `state_db`s
/// are (#425).
pub fn pid_path_for(cfg: &Config, config_path: &Path) -> PathBuf {
    if crate::service::is_hub_config_path(config_path) {
        pid_path(cfg).with_file_name("atr-hub.pid")
    } else {
        pid_path(cfg)
    }
}

pub fn write_pid(cfg: &Config) -> Result<()> {
    write_pid_to(cfg, &pid_path(cfg))
}

/// `write_pid` for the daemon running on `config_path`.
pub fn write_pid_for(cfg: &Config, config_path: &Path) -> Result<()> {
    write_pid_to(cfg, &pid_path_for(cfg, config_path))
}

fn write_pid_to(_cfg: &Config, path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).ok();
    }
    let owner = crate::owner::current();
    debug_assert!(
        !owner.started.chars().any(char::is_whitespace),
        "owner start token must be whitespace-free: {:?}",
        owner.started
    );
    fs::write(path, format!("{} {}\n", owner.pid, owner.started))
        .with_context(|| format!("write {}", path.display()))
}

pub fn read_pid(cfg: &Config) -> Option<i32> {
    let text = fs::read_to_string(pid_path(cfg)).ok()?;
    parse_pidfile(&text)
        .filter(|(pid, _)| *pid > 0)
        .and_then(|(pid, _)| i32::try_from(pid).ok())
}

/// `(pid, Some(start_token))`, or `(pid, None)` for a legacy bare-pid file.
/// The token is the whole remainder after the first whitespace so a
/// multi-word `ps` lstart is not truncated.
pub fn parse_pidfile(text: &str) -> Option<(i64, Option<&str>)> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    match text.split_once(char::is_whitespace) {
        Some((pid_s, rest)) => {
            let pid: i64 = pid_s.parse().ok()?;
            let started = rest.trim();
            if started.is_empty() {
                Some((pid, None))
            } else {
                Some((pid, Some(started)))
            }
        }
        None => Some((text.parse().ok()?, None)),
    }
}

/// True when the serve pidfile names a still-live process (pid + start token).
pub fn pidfile_owner_alive(cfg: &Config) -> bool {
    pid_file_owner_alive(&pid_path(cfg))
}

fn pid_file_owner_alive(path: &Path) -> bool {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return false,
    };
    match parse_pidfile(&text) {
        Some((pid, Some(started))) if pid > 0 => crate::owner::owner_alive(pid, started),
        Some((pid, None)) if pid > 0 => crate::db::pid_alive(pid),
        _ => false,
    }
}

pub fn sighup_daemon(cfg: &Config) -> Result<()> {
    sighup_pid_file(&pid_path(cfg))
}

/// SIGHUP the daemon that owns the config at `config_path`: the hub for
/// `hub.toml`, the worker otherwise (#425).
pub fn sighup_daemon_for(cfg: &Config, config_path: &Path) -> Result<()> {
    sighup_pid_file(&pid_path_for(cfg, config_path))
}

fn sighup_pid_file(path: &Path) -> Result<()> {
    let pid = fs::read_to_string(path)
        .ok()
        .and_then(|t| parse_pidfile(&t).filter(|(p, _)| *p > 0).map(|(p, _)| p))
        .and_then(|p| i32::try_from(p).ok());
    let Some(pid) = pid else {
        bail!("daemon pid file not found; is atr serve running?");
    };
    if !pid_file_owner_alive(path) {
        bail!("daemon pid {pid} is not alive or start token mismatched");
    }
    send_sighup(pid)
}

#[cfg(not(test))]
fn send_sighup(pid: i32) -> Result<()> {
    let rc = unsafe { libc::kill(pid, libc::SIGHUP) };
    if rc != 0 {
        bail!("SIGHUP {pid} failed");
    }
    Ok(())
}

/// Unit tests never send the signal (#229). A config-edit test that left
/// `state_db` unset used to resolve the default `~/.local/share/atr/atr.pid`,
/// which on a host with a live service is that service's pid file, and
/// `cargo test` sent it a SIGHUP per edit. The pid is recorded instead.
#[cfg(test)]
fn send_sighup(pid: i32) -> Result<()> {
    SIGHUPS_NOT_SENT.with(|s| s.borrow_mut().push(pid));
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Pids a unit test would have sent SIGHUP to, per test thread: tests
    /// run in parallel, and one that clears the list must not empty another
    /// test's record (#486).
    static SIGHUPS_NOT_SENT: std::cell::RefCell<Vec<i32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Take the pids this thread would have sent SIGHUP to.
#[cfg(test)]
pub(crate) fn take_sighups_not_sent() -> Vec<i32> {
    SIGHUPS_NOT_SENT.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

/// Run `f` on this thread and return what it logged at WARN and up, for a
/// unit test that checks an error is not dropped without a log line.
#[cfg(test)]
pub(crate) fn warn_logs_of<T>(f: impl FnOnce() -> T) -> (T, String) {
    logs_of(tracing::Level::WARN, f)
}

/// An HTTP/1.1 server on loopback that keeps connections open and answers
/// every request `{"ok":true}`; the count of connections it accepted (#541:
/// a shared client reuses one).
#[cfg(test)]
pub(crate) fn keepalive_server_for_test() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>)
{
    use std::io::{BufRead, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let accepted = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = accepted.clone();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(s) = s else { return };
            n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::spawn(move || {
                let mut w = s.try_clone().unwrap();
                let mut r = std::io::BufReader::new(s);
                loop {
                    let mut len = 0usize;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if r.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let l = line.trim_end();
                        if l.is_empty() {
                            break;
                        }
                        if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0u8; len];
                    if r.read_exact(&mut body).is_err() {
                        return;
                    }
                    let reply = r#"{"ok":true}"#;
                    let _ = write!(
                        w,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply}",
                        reply.len()
                    );
                }
            });
        }
    });
    (base, accepted)
}

/// Run `f` on this thread and return what it logged at `level` and up.
#[cfg(test)]
pub(crate) fn logs_of<T>(level: tracing::Level, f: impl FnOnce() -> T) -> (T, String) {
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    let buf = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Buf(buf.clone()))
        .with_max_level(level)
        .with_target(false)
        .with_ansi(false)
        .without_time()
        .finish();
    let out = crate::test_trace::with_default(subscriber, f);
    let bytes = buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    (out, String::from_utf8_lossy(&bytes).into_owned())
}

pub fn backup_dir() -> PathBuf {
    crate::config::expand_path("~/.local/share/atr/backup")
}

pub fn copy_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::copy(from, to).with_context(|| format!("copy {} -> {}", from.display(), to.display()))?;
    Ok(())
}

/// Release asset platform name for this host (`atr-<ver>-<asset>.tar.gz`):
/// macos-arm64, linux-x86_64, linux-arm64 or linux-x86_64-musl.
pub fn host_asset() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        return "macos-arm64";
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "musl"))]
    {
        return "linux-x86_64-musl";
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        return "linux-x86_64";
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        return "linux-arm64";
    }
    #[allow(unreachable_code)]
    "unknown"
}

pub(crate) fn sha256_digest_hex(d: &ring::digest::Digest) -> String {
    use std::fmt::Write;
    let bytes = d.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    sha256_digest_hex(&ring::digest::digest(&ring::digest::SHA256, data))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut f = fs::File::open(path).with_context(|| format!("read {}", path.display()))?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .with_context(|| format!("read {}", path.display()))?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(sha256_digest_hex(&ctx.finish()))
}

pub fn parse_sha256_line(text: &str) -> Option<String> {
    let first = text.split_whitespace().next()?;
    let hex = first.trim().to_ascii_lowercase();
    if hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(hex)
    } else {
        None
    }
}

/// Read at most `max_bytes + 1` bytes from `path` so oversized files cannot OOM callers.
pub(crate) fn read_capped_bytes(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let f = fs::File::open(path)?;
    let mut buf = Vec::new();
    f.take(max_bytes as u64 + 1).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Slice `s` to at most `max_bytes` bytes on a valid UTF-8 char boundary.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Truncate `s` in place to at most `max_bytes` bytes on a valid UTF-8 char boundary.
pub fn truncate_utf8_in_place(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

/// Lock a mutex, recovering the inner value if a previous holder panicked.
pub fn lock_or_recover<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| {
        tracing::warn!("recovering poisoned mutex lock");
        e.into_inner()
    })
}

/// Acquire a read guard on an `RwLock`, recovering if a previous writer panicked.
pub fn read_or_recover<T>(rw: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(|e| {
        tracing::warn!("recovering poisoned rwlock read");
        e.into_inner()
    })
}

/// Acquire a write guard on an `RwLock`, recovering if a previous writer panicked.
pub fn write_or_recover<T>(rw: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(|e| {
        tracing::warn!("recovering poisoned rwlock write");
        e.into_inner()
    })
}

/// Log the error of a best-effort `Result` instead of silently discarding it
/// with `let _ =`.
pub trait ResultLogExt<T> {
    /// Discard the `Ok` value, logging any `Err` at `warn` level with `context`.
    fn or_log(self, context: &str);
    /// Discard the `Ok` value, logging any `Err` at `debug` level with `context`.
    fn or_log_debug(self, context: &str);
}

impl<T, E: std::fmt::Display> ResultLogExt<T> for Result<T, E> {
    #[track_caller]
    fn or_log(self, context: &str) {
        if let Err(err) = self {
            let loc = std::panic::Location::caller();
            tracing::warn!(
                file = loc.file(),
                line = loc.line(),
                error = %err,
                "{context}"
            );
        }
    }

    #[track_caller]
    fn or_log_debug(self, context: &str) {
        if let Err(err) = self {
            let loc = std::panic::Location::caller();
            tracing::debug!(
                file = loc.file(),
                line = loc.line(),
                error = %err,
                "{context}"
            );
        }
    }
}

/// Error when any existing component of `path` below `base` is a symlink
/// (#400: atr never writes through a link an agent could have planted).
pub fn refuse_symlinks_below(base: &std::path::Path, path: &std::path::Path) -> anyhow::Result<()> {
    // `base` itself too: a directory an agent replaced with a link (#400 review).
    if std::fs::symlink_metadata(base).is_ok_and(|m| m.file_type().is_symlink()) {
        anyhow::bail!("refusing to use a symlinked directory: {}", base.display());
    }
    let rel = path.strip_prefix(base).unwrap_or(path);
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if std::fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
            anyhow::bail!("refusing to write through a symlink: {}", cur.display());
        }
    }
    Ok(())
}

/// A directory atr owns is usable only when no component of it from below
/// `root` down is a symlink (an agent could have swapped any of them,
/// #400 review). A directory outside `root` (user-configured) is checked
/// itself and its parent.
pub fn trusted_dir(root: &std::path::Path, dir: &std::path::Path) -> anyhow::Result<()> {
    match dir.strip_prefix(root) {
        Ok(rel) => {
            let mut cur = root.to_path_buf();
            for comp in rel.components() {
                cur.push(comp);
                if is_symlink(&cur) {
                    anyhow::bail!("refusing a symlinked directory: {}", cur.display());
                }
            }
            Ok(())
        }
        Err(_) => refuse_symlinks_near(dir, 1),
    }
}

/// True when `path` itself is a symlink (not followed).
pub fn is_symlink(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Remove `user[:password]@` from every `scheme://…@host` URL in `text`.
pub fn strip_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || c == '\'' || c == '"' || c == '/')
            .unwrap_or(tail.len());
        match tail[..end].rfind('@') {
            Some(at) => rest = &tail[at + 1..],
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// Error when `path` or one of its `parents` nearest directories is a symlink.
pub fn refuse_symlinks_near(path: &std::path::Path, parents: usize) -> anyhow::Result<()> {
    for p in path.ancestors().take(parents + 1) {
        if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            anyhow::bail!("refusing to write through a symlink: {}", p.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// #555: an error body from a peer is read up to a cap, not whole.
    #[test]
    fn an_error_body_is_read_up_to_the_cap() {
        let big = "x".repeat(super::MAX_ERROR_BODY as usize + 10);
        let resp: ureq::Response = format!("HTTP/1.1 500 X\r\n\r\n{big}").parse().unwrap();
        assert_eq!(super::read_text(resp).len() as u64, super::MAX_ERROR_BODY);
        let resp: ureq::Response = "HTTP/1.1 400 X\r\n\r\n{\"error\":\"no\"}".parse().unwrap();
        assert_eq!(super::read_text(resp), r#"{"error":"no"}"#);
        let resp: ureq::Response = "HTTP/1.1 200 OK\r\n\r\n{\"ok\":true}".parse().unwrap();
        assert_eq!(super::read_string(resp).unwrap(), r#"{"ok":true}"#);
        let err = super::read_bytes_capped(b"12345".as_slice(), 4).unwrap_err();
        assert!(err.to_string().contains("over 4 bytes"), "{err}");
    }

    /// #541: calls with the same timeout share one client, so a second call
    /// to the same host reuses the connection (no new TCP or TLS handshake).
    #[test]
    fn calls_reuse_one_connection() {
        let (base, accepted) = super::keepalive_server_for_test();
        let t = std::time::Duration::from_secs(7);
        for _ in 0..3 {
            // A connection goes back to the pool once its body is read, as
            // every caller does.
            let r = super::ureq_agent(t)
                .post(&format!("{base}/x"))
                .send_string("{}")
                .unwrap();
            assert_eq!(r.into_string().unwrap(), r#"{"ok":true}"#);
        }
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn retry_exec_busy_retries_only_busy() {
        let mut n = 0;
        let r = super::retry_exec_busy(|| {
            n += 1;
            if n < 3 {
                Err(std::io::Error::from(std::io::ErrorKind::ExecutableFileBusy))
            } else {
                Ok(n)
            }
        });
        assert_eq!(r.unwrap(), 3);
        let mut m = 0;
        let e = super::retry_exec_busy::<()>(|| {
            m += 1;
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        });
        assert!(e.is_err());
        assert_eq!(m, 1, "other errors are not retried");
    }

    use super::*;

    #[test]
    fn host_asset_is_a_friendly_release_name() {
        let a = host_asset();
        assert!(
            [
                "macos-arm64",
                "linux-x86_64",
                "linux-arm64",
                "linux-x86_64-musl",
                "unknown"
            ]
            .contains(&a),
            "{a}"
        );
        assert!(!a.contains("unknown-linux") && !a.contains("apple-darwin"));
    }

    #[test]
    fn parse_sha256_line_takes_first_token() {
        let h = "a".repeat(64);
        assert_eq!(
            parse_sha256_line(&format!("{h}  atr-0.1.1.tar.gz")),
            Some(h)
        );
    }

    /// #229: a unit test must not be able to signal a process. The pid file
    /// here names this test process itself: a real SIGHUP would end the whole
    /// test binary.
    #[test]
    fn sighup_daemon_in_a_unit_test_records_the_pid_and_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::parse_config_toml(&format!(
            "repo_path = \"{root}\"\nstate_db = \"{root}/state.db\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
            root = dir.path().display()
        ))
        .unwrap();
        let me = std::process::id() as i32;
        fs::write(pid_path(&cfg), format!("{me}\n")).unwrap();
        assert!(pidfile_owner_alive(&cfg));
        sighup_daemon(&cfg).unwrap();
        assert!(
            take_sighups_not_sent().contains(&me),
            "the stub must have taken the signal"
        );
    }

    /// #425: a host that runs a hub and a worker: an edit of hub.toml signals
    /// the hub's pid file, never the worker's, even with one shared state dir.
    #[test]
    fn sighup_for_hub_toml_goes_to_the_hub_pid_not_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::parse_config_toml(&format!(
            "repo_path = \"{root}\"\nstate_db = \"{root}/state.db\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
            root = dir.path().display()
        ))
        .unwrap();
        let hub_toml = dir.path().join("hub.toml");
        let worker_toml = dir.path().join("config.toml");
        assert_ne!(
            pid_path_for(&cfg, &hub_toml),
            pid_path_for(&cfg, &worker_toml)
        );
        // The worker's pid file exists and is live; the hub's does not.
        write_pid_for(&cfg, &worker_toml).unwrap();
        assert!(sighup_daemon_for(&cfg, &hub_toml).is_err());
        write_pid_for(&cfg, &hub_toml).unwrap();
        let me = std::process::id() as i32;
        take_sighups_not_sent();
        sighup_daemon_for(&cfg, &hub_toml).unwrap();
        assert!(take_sighups_not_sent().contains(&me));
        assert!(dir.path().join("atr-hub.pid").exists());
        assert!(dir.path().join("atr.pid").exists());
    }

    /// #229: with the real `HOME`, a test that leaves `state_db` (or any
    /// other `~` path) unset works on the user's live atr install.
    #[test]
    fn unit_tests_do_not_run_in_the_real_home() {
        assert!(
            !crate::service::home_is_real(),
            "HOME is this user's real home ({}). Run the tests with `cargo test` from the checkout (the runner in .cargo/config.toml gives each test binary an empty HOME), or set HOME to an empty temp dir",
            crate::service::home_dir().display()
        );
    }

    #[test]
    fn parse_pidfile_keeps_multi_word_start_token() {
        // macOS `ps -o lstart=` used to be stored raw. Linux CI must catch a
        // split_whitespace parser that only keeps "Thu".
        assert_eq!(
            parse_pidfile("42 Thu Oct 29 10:17:41 2026\n"),
            Some((42, Some("Thu Oct 29 10:17:41 2026")))
        );
        assert_eq!(
            parse_pidfile("  99\tThu Oct  9 01:02:03 2026  "),
            Some((99, Some("Thu Oct  9 01:02:03 2026")))
        );
        assert_eq!(
            parse_pidfile("7 1761733061\n"),
            Some((7, Some("1761733061")))
        );
        assert_eq!(parse_pidfile("12345\n"), Some((12345, None)));
        assert_eq!(parse_pidfile(""), None);
        assert_eq!(parse_pidfile("not-a-pid leftover"), None);
    }

    #[test]
    fn write_pid_round_trips_current_owner() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cli = if std::path::Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        write_pid(&cfg).unwrap();
        let body = std::fs::read_to_string(pid_path(&cfg)).unwrap();
        let owner = crate::owner::current();
        assert_eq!(
            parse_pidfile(&body),
            Some((owner.pid, Some(owner.started.as_str())))
        );
        assert!(
            !owner.started.chars().any(char::is_whitespace),
            "{}",
            owner.started
        );
        assert!(pidfile_owner_alive(&cfg));
        // Legacy bare-pid files still count as live.
        std::fs::write(pid_path(&cfg), format!("{}\n", owner.pid)).unwrap();
        assert!(pidfile_owner_alive(&cfg));
        for bad in ["0\n", "-1\n", "-99 12345\n"] {
            std::fs::write(pid_path(&cfg), bad).unwrap();
            assert_eq!(read_pid(&cfg), None, "must reject non-positive pid {bad:?}");
            assert!(!pidfile_owner_alive(&cfg));
            assert!(sighup_daemon(&cfg).is_err());
        }
    }

    #[test]
    fn truncate_utf8_handles_multibyte_boundaries() {
        let s = "abc🦀def";
        // '🦀' occupies bytes 3..7
        assert_eq!(truncate_utf8(s, 3), "abc");
        assert_eq!(truncate_utf8(s, 4), "abc");
        assert_eq!(truncate_utf8(s, 5), "abc");
        assert_eq!(truncate_utf8(s, 6), "abc");
        assert_eq!(truncate_utf8(s, 7), "abc🦀");
        assert_eq!(truncate_utf8(s, 100), s);

        let mut owned = s.to_string();
        truncate_utf8_in_place(&mut owned, 5);
        assert_eq!(owned, "abc");
    }

    #[test]
    fn output_with_timeout_runs_fast_and_kills_hung_child() {
        let mut ok_cmd = Command::new("sh");
        ok_cmd.args(["-c", "printf hello"]).stdin(Stdio::null());
        let out = output_with_timeout(&mut ok_cmd, Duration::from_secs(5)).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"hello");

        let mut slow_cmd = Command::new("sh");
        slow_cmd.args(["-c", "sleep 30"]).stdin(Stdio::null());
        let started = std::time::Instant::now();
        let err = output_with_timeout(&mut slow_cmd, Duration::from_millis(120)).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// Run `f` and return what it logged, DEBUG and up.
    fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Buf(buf.clone()))
            .with_max_level(tracing::Level::DEBUG)
            .with_target(false)
            .with_ansi(false)
            .without_time()
            .finish();
        let out = crate::test_trace::with_default(subscriber, f);
        let bytes = buf.lock().unwrap().clone();
        (out, String::from_utf8(bytes).unwrap())
    }

    /// Wait for a file another process leaves. The limit is only there so a
    /// broken test ends; nothing is judged by how long it took.
    fn wait_for_file(path: &Path) {
        let started = std::time::Instant::now();
        while !path.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "{} never appeared",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Prints `hello`, then forks a child that leaves the process group
    /// (`setsid`) and keeps stdout and stderr open until `<dir>/release`
    /// appears or `<dir>` is gone. The child leaves `<dir>/held` once it is
    /// detached and `<dir>/released` when it lets go. Mode `exit`: the
    /// command itself exits at once. Mode `stay`: it runs until killed.
    const DETACHING_CHILD: &str = r#"
import os, sys, time
d, mode = sys.argv[1], sys.argv[2]
sys.stdout.write("hello")
sys.stdout.flush()
if os.fork() == 0:
    os.setsid()
    open(os.path.join(d, "held"), "w").close()
    while os.path.isdir(d) and not os.path.exists(os.path.join(d, "release")):
        time.sleep(0.05)
    if os.path.isdir(d):
        open(os.path.join(d, "released"), "w").close()
    os._exit(0)
while mode == "stay" and os.path.isdir(d):
    time.sleep(0.05)
"#;

    fn detaching_child(dir: &Path, mode: &str) -> Command {
        let mut cmd = Command::new("python3");
        cmd.arg("-c")
            .arg(DETACHING_CHILD)
            .arg(dir)
            .arg(mode)
            .stdin(Stdio::null());
        cmd
    }

    /// The detached child is still there and still holds the pipe: it lets
    /// go only when asked to, and says so.
    fn assert_still_held_then_release(dir: &Path) {
        wait_for_file(&dir.join("held"));
        assert!(
            !dir.join("released").exists(),
            "the detached child let go of the pipe before the call returned"
        );
        fs::write(dir.join("release"), "").unwrap();
        wait_for_file(&dir.join("released"));
    }

    /// #279: the command has exited and a child it detached keeps the pipe
    /// open. Nothing of the command is left, so its output comes back at
    /// once; the 600s here is never waited for.
    #[test]
    fn output_with_timeout_does_not_wait_for_a_detached_child_holding_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = detaching_child(dir.path(), "exit");
        let (out, log) = logged(|| output_with_timeout(&mut cmd, Duration::from_secs(600)));
        let out = out.unwrap();
        assert!(out.status.success(), "{:?}", out.status);
        assert_eq!(out.stdout, b"hello");
        assert_still_held_then_release(dir.path());
        assert!(
            log.contains("DEBUG")
                && log.contains("a process outside it holds its output pipe")
                && log.contains("python3 -c (+3 args)"),
            "{log}"
        );
        assert!(!log.contains("WARN"), "{log}");
    }

    /// #279: the command still runs at the timeout and a child it detached
    /// keeps the pipe open. The kill reaches the command, not the detached
    /// child, and the call must come back all the same.
    ///
    /// Only a run in which the child got as far as detaching is judged (it
    /// leaves `held`); on a loaded host python may not have started inside a
    /// short timeout, and such a run is repeated with a longer one (#230).
    #[test]
    fn output_with_timeout_returns_at_the_timeout_when_a_detached_child_holds_the_pipe() {
        let mut timeout = Duration::from_millis(300);
        loop {
            let dir = tempfile::tempdir().unwrap();
            let mut cmd = detaching_child(dir.path(), "stay");
            let (res, log) = logged(|| output_with_timeout(&mut cmd, timeout));
            let err = res.unwrap_err();
            assert!(err.to_string().contains("timed out"), "{err:#}");
            assert!(
                log.contains("WARN")
                    && log.contains("command timed out")
                    && log.contains("python3 -c (+3 args)"),
                "{log}"
            );
            if dir.path().join("held").exists() {
                assert_still_held_then_release(dir.path());
                return;
            }
            timeout *= 2;
            assert!(
                timeout < Duration::from_secs(120),
                "the child never got as far as detaching"
            );
        }
    }

    /// #279: the command has exited, and a process it left running in its
    /// own process group keeps the pipe open. That one may still write, so
    /// the call waits, but only until the timeout: then it returns what was
    /// written, says so at WARN and leaves the process alone.
    #[test]
    fn output_with_timeout_returns_at_the_timeout_when_its_group_holds_the_pipe() {
        // `sh` exits after the `printf`; the `&` job stays in its group with
        // stdout and stderr open until it is released.
        let script = r#"
printf hello
(
  while [ -d "$1" ] && [ ! -e "$1/release" ]; do sleep 0.1; done
  [ -d "$1" ] && : > "$1/released"
) &
: > "$1/held"
"#;
        let mut timeout = Duration::from_millis(300);
        loop {
            let dir = tempfile::tempdir().unwrap();
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script, "sh"])
                .arg(dir.path())
                .stdin(Stdio::null());
            let started = std::time::Instant::now();
            let (res, log) = logged(|| output_with_timeout(&mut cmd, timeout));
            match res {
                Ok(out) => {
                    assert!(out.status.success(), "{:?}", out.status);
                    assert_eq!(out.stdout, b"hello");
                    assert!(started.elapsed() >= timeout, "{:?}", started.elapsed());
                    assert_still_held_then_release(dir.path());
                    assert!(
                        log.contains("WARN")
                            && log.contains("a process it left running holds its output pipe")
                            && log.contains("sh -c (+3 args)"),
                        "{log}"
                    );
                    return;
                }
                // `sh` itself had not finished inside the timeout (a loaded
                // host): that is the plain timeout, not the case under test.
                Err(e) => assert!(e.to_string().contains("timed out"), "{e:#}"),
            }
            timeout *= 2;
            assert!(
                timeout < Duration::from_secs(120),
                "sh never finished inside the timeout"
            );
        }
    }

    /// Both pipes are read while the command runs: output larger than a pipe
    /// buffer on each of them comes back whole, with nothing logged.
    #[test]
    fn output_with_timeout_reads_both_pipes_to_the_end() {
        let script = r#"
head -c 300000 /dev/zero | tr '\0' a
head -c 200000 /dev/zero | tr '\0' b >&2
exit 3
"#;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]).stdin(Stdio::null());
        let (out, log) = logged(|| output_with_timeout(&mut cmd, Duration::from_secs(600)));
        let out = out.unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout.len(), 300_000);
        assert!(out.stdout.iter().all(|b| *b == b'a'));
        assert_eq!(out.stderr.len(), 200_000);
        assert!(out.stderr.iter().all(|b| *b == b'b'));
        assert_eq!(log, "", "a plain run logs nothing");
    }

    /// [`output_retry_busy_timeout`] on a runtime of this thread, so
    /// [`logged`] sees what it logs.
    fn async_output(cmd: Command, timeout: Duration) -> Result<std::process::Output> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut cmd = tokio::process::Command::from(cmd);
        rt.block_on(output_retry_busy_timeout(&mut cmd, timeout))
    }

    /// #285: the async helper has the limits of #279 too. A plain run, both
    /// pipes larger than a pipe buffer, and a command that is still running
    /// at the timeout ([`TimedOut`]).
    #[test]
    fn async_output_reads_both_pipes_and_kills_a_hung_command() {
        let script = r#"
head -c 300000 /dev/zero | tr '\0' a
head -c 200000 /dev/zero | tr '\0' b >&2
exit 3
"#;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        let (out, log) = logged(|| async_output(cmd, Duration::from_secs(600)));
        let out = out.unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout.len(), 300_000);
        assert!(out.stdout.iter().all(|b| *b == b'a'));
        assert_eq!(out.stderr.len(), 200_000);
        assert!(out.stderr.iter().all(|b| *b == b'b'));
        assert_eq!(log, "", "a plain run logs nothing");

        let mut slow = Command::new("sh");
        slow.args(["-c", "sleep 600"]);
        let (res, log) = logged(|| async_output(slow, Duration::from_millis(120)));
        let err = res.unwrap_err();
        assert_eq!(
            err.downcast_ref::<TimedOut>(),
            Some(&TimedOut(Duration::from_millis(120))),
            "{err:#}"
        );
        assert!(
            log.contains("WARN") && log.contains("command timed out"),
            "{log}"
        );
    }

    /// #285 review: a command that keeps writing (`yes`, a CLI spinner)
    /// still times out: the deadline is looked at after every read. The
    /// killed command is reaped, so no zombie is left. The outer limit only
    /// ends a broken run (the old loop never returned here).
    #[test]
    fn async_output_times_out_a_command_that_keeps_writing_and_reaps_it() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut cmd = Command::new("sh");
        // Three writers, so the pipe always has more than one read takes.
        cmd.args(["-c", "echo $$ > \"$1\"; yes & yes >&2 & exec yes", "sh"])
            .arg(&pid_file);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut cmd = tokio::process::Command::from(cmd);
        let started = std::time::Instant::now();
        let res = rt.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(30),
                output_retry_busy_timeout(&mut cmd, Duration::from_millis(300)),
            )
            .await
        });
        let err = res.expect("the call never returned").unwrap_err();
        assert!(err.downcast_ref::<TimedOut>().is_some(), "{err:#}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        // `yes` wrote its pid before it started: it is gone, not a zombie
        // (a zombie still answers signal 0).
        let pid: libc::pid_t = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        assert!(gone, "pid {pid} is still there after the timeout");
    }

    /// Prints `hello` and exits; a child it forked (`setsid` or in the
    /// command's own group) writes `chunk` bytes to stdout every `pause`
    /// seconds (0: without a pause, so the pipe never runs dry) until
    /// `<dir>/release` appears or `<dir>` is gone. It leaves `<dir>/held`
    /// once the command has exited (it is no longer its parent) and it
    /// writes, and `<dir>/released` when it lets go. When the reader
    /// is gone it stops writing but keeps holding until it is released, so a
    /// test never sees `released` before it asked for it.
    const WRITING_CHILD: &str = r#"
import os, sys, time
d, mode, pause, chunk = sys.argv[1], sys.argv[2], float(sys.argv[3]), int(sys.argv[4])
sys.stdout.write("hello")
sys.stdout.flush()
parent = os.getpid()
if os.fork() == 0:
    if mode == "setsid":
        os.setsid()
    data = b"." * chunk
    while os.getppid() == parent:
        try:
            os.write(1, data)
        except OSError:
            break
        time.sleep(pause)
    open(os.path.join(d, "held"), "w").close()
    writing = True
    while os.path.isdir(d) and not os.path.exists(os.path.join(d, "release")):
        if writing:
            try:
                os.write(1, data)
            except OSError:
                writing = False
        if pause or not writing:
            time.sleep(pause or 0.01)
    if os.path.isdir(d):
        open(os.path.join(d, "released"), "w").close()
    os._exit(0)
"#;

    /// [`output_retry_busy_timeout`] on [`WRITING_CHILD`], with an outer
    /// limit that only ends a broken run. The result, how long it took, and
    /// what it logged.
    fn writing_child_output(
        dir: &Path,
        mode: &str,
        pause: &str,
        chunk: usize,
        timeout: Duration,
    ) -> (Result<std::process::Output>, Duration, String) {
        let mut cmd = Command::new("python3");
        cmd.arg("-c")
            .arg(WRITING_CHILD)
            .arg(dir)
            .arg(mode)
            .arg(pause)
            .arg(chunk.to_string());
        let started = std::time::Instant::now();
        let (res, log) = logged(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut cmd = tokio::process::Command::from(cmd);
            rt.block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(120),
                    output_retry_busy_timeout(&mut cmd, timeout),
                )
                .await
            })
        });
        let res = res.expect("the call never returned");
        (res, started.elapsed(), log)
    }

    /// #285 review: the command has exited and a process outside its group
    /// keeps writing to its pipe every millisecond. The call still returns
    /// the command's output at once, not at the 600s timeout: the loop
    /// before this fix went back to reading after every byte and never
    /// looked at the group again (22s in one run, minutes in others). The
    /// 10s bound is far above what the call needs and far below that.
    #[test]
    fn async_output_returns_while_a_detached_child_keeps_writing_to_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let (res, took, _) =
            writing_child_output(dir.path(), "setsid", "0.001", 1, Duration::from_secs(600));
        let out = res.unwrap();
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert!(out.status.success(), "{:?}", out.status);
        assert!(out.stdout.starts_with(b"hello"), "{:?}", out.stdout);
        assert_still_held_then_release(dir.path());
    }

    /// #285 review (grok): a holder outside the group writes without a
    /// pause, so the pipe never runs dry and the `wait` arm of the select is
    /// never polled. The command's exit is still seen (`try_wait` after every
    /// event), and its output comes back at once instead of a `TimedOut`
    /// with the group killed at the 600s deadline.
    #[test]
    fn async_output_returns_while_a_detached_child_floods_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let (res, took, _) = writing_child_output(
            dir.path(),
            "setsid",
            "0",
            16 * 1024,
            Duration::from_secs(600),
        );
        let out = res.unwrap();
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert!(out.status.success(), "{:?}", out.status);
        assert!(out.stdout.starts_with(b"hello"), "{:?}", &out.stdout[..5]);
        assert_still_held_then_release(dir.path());
    }

    /// #285 review (grok): the command has exited and a process of its own
    /// group writes without a pause. That one may still write, so the call
    /// waits for the timeout, and then returns what was written (not
    /// `TimedOut`) and leaves the group alone: the holder lets go only when
    /// the test asks. Only a run in which the holder started is judged
    /// (#230).
    #[test]
    fn async_output_returns_at_the_timeout_when_its_group_floods_the_pipe() {
        let mut timeout = Duration::from_millis(300);
        loop {
            let dir = tempfile::tempdir().unwrap();
            let (res, took, log) =
                writing_child_output(dir.path(), "group", "0", 16 * 1024, timeout);
            match res {
                Ok(out) => {
                    assert!(out.status.success(), "{:?}", out.status);
                    assert!(out.stdout.starts_with(b"hello"), "{:?}", &out.stdout[..5]);
                    assert!(took >= timeout, "{took:?}");
                    assert!(
                        log.contains("a process it left running holds its output pipe"),
                        "{log}"
                    );
                    assert_still_held_then_release(dir.path());
                    return;
                }
                // python had not even exited inside the timeout (a loaded
                // host): the plain timeout, not the case under test.
                Err(e) => {
                    assert!(e.downcast_ref::<TimedOut>().is_some(), "{e:#}");
                    assert!(
                        !dir.path().join("held").exists(),
                        "the command had exited and was still reported as timed out: {e:#}"
                    );
                }
            }
            timeout *= 2;
            assert!(
                timeout < Duration::from_secs(120),
                "python never finished inside the timeout"
            );
        }
    }

    /// #285: the command has exited and a child it detached keeps the pipe
    /// open. Its output comes back at once; the 600s is never waited for.
    #[test]
    fn async_output_does_not_wait_for_a_detached_child_holding_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = detaching_child(dir.path(), "exit");
        let (out, log) = logged(|| async_output(cmd, Duration::from_secs(600)));
        let out = out.unwrap();
        assert!(out.status.success(), "{:?}", out.status);
        assert_eq!(out.stdout, b"hello");
        assert_still_held_then_release(dir.path());
        assert!(
            log.contains("DEBUG")
                && log.contains("a process outside it holds its output pipe")
                && log.contains("python3 -c (+3 args)"),
            "{log}"
        );
        assert!(!log.contains("WARN"), "{log}");
    }

    /// #285: the command still runs at the timeout and a child it detached
    /// keeps the pipe open: the call comes back all the same, with
    /// [`TimedOut`]. Only a run in which the child detached is judged (#230).
    #[test]
    fn async_output_returns_at_the_timeout_when_a_detached_child_holds_the_pipe() {
        let mut timeout = Duration::from_millis(300);
        loop {
            let dir = tempfile::tempdir().unwrap();
            let cmd = detaching_child(dir.path(), "stay");
            let err = async_output(cmd, timeout).unwrap_err();
            assert!(err.downcast_ref::<TimedOut>().is_some(), "{err:#}");
            if dir.path().join("held").exists() {
                assert_still_held_then_release(dir.path());
                return;
            }
            timeout *= 2;
            assert!(
                timeout < Duration::from_secs(120),
                "the child never got as far as detaching"
            );
        }
    }

    /// #285: the command has exited and a process it left in its own group
    /// keeps the pipe open: the call returns what was written at the
    /// timeout, says so at WARN and leaves the process alone.
    #[test]
    fn async_output_returns_at_the_timeout_when_its_group_holds_the_pipe() {
        let script = r#"
printf hello
(
  while [ -d "$1" ] && [ ! -e "$1/release" ]; do sleep 0.1; done
  [ -d "$1" ] && : > "$1/released"
) &
: > "$1/held"
"#;
        let mut timeout = Duration::from_millis(300);
        loop {
            let dir = tempfile::tempdir().unwrap();
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script, "sh"]).arg(dir.path());
            let started = std::time::Instant::now();
            let (res, log) = logged(|| async_output(cmd, timeout));
            match res {
                Ok(out) => {
                    assert!(out.status.success(), "{:?}", out.status);
                    assert_eq!(out.stdout, b"hello");
                    assert!(started.elapsed() >= timeout, "{:?}", started.elapsed());
                    assert_still_held_then_release(dir.path());
                    assert!(
                        log.contains("WARN")
                            && log.contains("a process it left running holds its output pipe")
                            && log.contains("sh -c (+3 args)"),
                        "{log}"
                    );
                    return;
                }
                Err(e) => assert!(e.downcast_ref::<TimedOut>().is_some(), "{e:#}"),
            }
            timeout *= 2;
            assert!(
                timeout < Duration::from_secs(120),
                "sh never finished inside the timeout"
            );
        }
    }

    #[test]
    fn git_run_kills_a_command_that_outlives_its_timeout() {
        // `sleep` stands in for a hung git: same path, no network needed.
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let started = std::time::Instant::now();
        let err = cmd
            .git_output_within(Duration::from_millis(200))
            .expect_err("a 30s command must not finish in 200ms");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));

        let mut quick = git_capture();
        quick.arg("--version");
        let out = quick.git_output().expect("git --version");
        assert!(out.status.success());
        assert!(quick.git_status().unwrap().success());
    }

    #[test]
    fn with_git_timeout_restores_the_limit_after_a_panic() {
        let before = git_timeout();
        let caught = std::panic::catch_unwind(|| {
            with_git_timeout(Duration::from_millis(7), || {
                assert_eq!(git_timeout(), Duration::from_millis(7));
                panic!("boom");
            })
        });
        assert!(caught.is_err());
        assert_eq!(git_timeout(), before);
    }

    #[test]
    fn git_output_stdin_feeds_the_command_and_is_bounded() {
        let mut cat = Command::new("cat");
        let out = cat.git_output_stdin(b"hello\n".to_vec()).unwrap();
        assert_eq!(out.stdout, b"hello\n");
        let mut sleeper = Command::new("sleep");
        sleeper.arg("30");
        let err = sleeper
            .git_output_within(Duration::from_millis(100))
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn git_run_keeps_a_read_only_git_from_taking_the_index_lock() {
        let mut env = Command::new("sh");
        env.args(["-c", "printf %s \"$GIT_OPTIONAL_LOCKS\""]);
        let out = env.git_output().unwrap();
        assert_eq!(out.stdout, b"0");
    }

    #[test]
    fn command_name_is_the_program_and_its_first_argument_only() {
        assert_eq!(command_name(&Command::new("/usr/bin/ps")), "ps");
        let mut one = Command::new("cli");
        one.arg("--version");
        assert_eq!(command_name(&one), "cli --version");
        let mut git = Command::new("git");
        git.args([
            "clone",
            "--",
            "https://user:secret@example.com/r.git",
            "/tmp/r",
        ]);
        let name = command_name(&git);
        assert_eq!(name, "git clone (+3 args)");
        assert!(!name.contains("secret"));
        let mut long = Command::new("gh");
        long.arg("x".repeat(200));
        assert_eq!(command_name(&long), format!("gh {}", "x".repeat(40)));
    }

    #[test]
    fn or_log_logs_err_with_context_and_is_silent_on_ok() {
        let ((), ok_log) = logged(|| {
            let ok: Result<i32, &str> = Ok(42);
            ok.or_log("should not log");
        });
        assert!(ok_log.is_empty(), "unexpected log on Ok: {ok_log}");

        let ((), err_log) = logged(|| {
            let err: Result<(), &str> = Err("disk full");
            err.or_log("db meta_set");
        });
        assert!(
            err_log.contains("WARN")
                && err_log.contains("db meta_set")
                && err_log.contains("disk full")
                && err_log.contains("util.rs"),
            "missing warn fields: {err_log}"
        );
    }

    #[test]
    fn or_log_debug_is_silent_on_ok_and_accepts_err() {
        let ((), ok_log) = logged(|| {
            let ok: Result<(), &str> = Ok(());
            ok.or_log_debug("debug ctx");
        });
        assert!(ok_log.is_empty(), "{ok_log}");

        // `logged` captures WARN+, so `or_log_debug` must not emit at WARN.
        let ((), err_log) = logged(|| {
            let err: Result<(), &str> = Err("minor");
            err.or_log_debug("debug ctx");
        });
        assert!(!err_log.contains("WARN"), "{err_log}");
    }
}

#[cfg(test)]
mod read_json_tests {
    /// #555: a JSON body is read up to the cap; a longer one is an error.
    #[test]
    fn a_json_body_over_the_cap_is_refused() {
        let v: serde_json::Value = super::read_json_capped(&br#"{"ok":true}"#[..], 64).unwrap();
        assert_eq!(v["ok"], true);
        let big = format!(r#"{{"x":"{}"}}"#, "a".repeat(100));
        let err = super::read_json_capped::<serde_json::Value>(big.as_bytes(), 64).unwrap_err();
        assert!(err.to_string().contains("over 64 bytes"), "{err}");
        assert!(super::read_json_capped::<serde_json::Value>(&b"not json"[..], 64).is_err());
    }
}
