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

/// Bounded HTTP client for outbound calls (Telegram, webhooks, notify).
/// ureq has no default timeout; without one a hung peer blocks the thread forever.
pub fn ureq_agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(timeout)
        .user_agent("atr")
        .build()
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

/// `tokio::process::Command::output` with [`retry_exec_busy`] on spawn.
/// Captures stdout/stderr; stdin is null (same defaults as `output()`).
pub async fn output_retry_busy(
    cmd: &mut tokio::process::Command,
) -> std::io::Result<std::process::Output> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    retry_exec_busy(|| cmd.spawn())?.wait_with_output().await
}

/// Async version of [`output_with_timeout`] for `tokio::process::Command`.
/// Kills the child process when `timeout` expires.
pub async fn output_retry_busy_timeout(
    cmd: &mut tokio::process::Command,
    timeout: Duration,
) -> Result<std::process::Output> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = retry_exec_busy(|| cmd.spawn())?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(res) => Ok(res?),
        Err(_) => bail!("command timed out after {}s", timeout.as_secs()),
    }
}

/// Run `cmd` capturing stdout and stderr concurrently, killing (its process
/// group on Unix) and reaping it if `timeout` elapses.
pub fn output_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<std::process::Output> {
    use std::io::Read;
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = retry_exec_busy(|| cmd.spawn())?;
    let out_reader = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = p.read_to_end(&mut buf);
            buf
        })
    });
    let err_reader = child.stderr.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = p.read_to_end(&mut buf);
            buf
        })
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= timeout => {
                kill_and_reap(&mut child);
                if let Some(h) = out_reader {
                    let _ = h.join();
                }
                if let Some(h) = err_reader {
                    let _ = h.join();
                }
                bail!("command timed out after {}s", timeout.as_secs());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => {
                kill_and_reap(&mut child);
                if let Some(h) = out_reader {
                    let _ = h.join();
                }
                if let Some(h) = err_reader {
                    let _ = h.join();
                }
                return Err(e.into());
            }
        }
    };
    let stdout = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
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

pub fn write_pid(cfg: &Config) -> Result<()> {
    let path = pid_path(cfg);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).ok();
    }
    let owner = crate::owner::current();
    debug_assert!(
        !owner.started.chars().any(char::is_whitespace),
        "owner start token must be whitespace-free: {:?}",
        owner.started
    );
    fs::write(&path, format!("{} {}\n", owner.pid, owner.started))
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
    let text = match fs::read_to_string(pid_path(cfg)) {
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
    let Some(pid) = read_pid(cfg) else {
        bail!("daemon pid file not found; is atr serve running?");
    };
    if !pidfile_owner_alive(cfg) {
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
    SIGHUPS_NOT_SENT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(pid);
    Ok(())
}

/// Pids a unit test would have sent SIGHUP to.
#[cfg(test)]
pub(crate) static SIGHUPS_NOT_SENT: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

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
pub(crate) fn lock_or_recover<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| {
        tracing::warn!("recovering poisoned mutex lock");
        e.into_inner()
    })
}

/// Acquire a read guard on an `RwLock`, recovering if a previous writer panicked.
pub(crate) fn read_or_recover<T>(rw: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(|e| {
        tracing::warn!("recovering poisoned rwlock read");
        e.into_inner()
    })
}

/// Acquire a write guard on an `RwLock`, recovering if a previous writer panicked.
pub(crate) fn write_or_recover<T>(rw: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(|e| {
        tracing::warn!("recovering poisoned rwlock write");
        e.into_inner()
    })
}

#[cfg(test)]
mod tests {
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
            SIGHUPS_NOT_SENT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&me),
            "the stub must have taken the signal"
        );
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
}
