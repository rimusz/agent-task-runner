//! Cross-process owner identity for TUI / serve coexistence.
//!
//! A live owner is a `(pid, start-token)` pair: the pid is still alive and
//! the OS still reports the same start token. That survives PID reuse.
//! `atr serve` registers as [`KIND_SERVE`]; `atr tui` / `atr ask` register as
//! [`KIND_TUI`]. Runs and claimed tasks stamp the current process so a new
//! serve can tell a live TUI turn from a leftover CLI.

use crate::db::pid_alive;
use jiff::tz::{AmbiguousOffset, TimeZone};
use std::sync::OnceLock;

/// `owners.kind` for `atr serve` / the user service.
pub const KIND_SERVE: &str = "serve";
/// `owners.kind` for `atr tui` / `atr ask`.
pub const KIND_TUI: &str = "tui";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerId {
    pub pid: i64,
    /// OS start token (Linux `/proc` starttime, elsewhere `ps` lstart as
    /// epoch seconds). Always whitespace-free so a pidfile can be
    /// `{pid} {started}` without losing the token.
    pub started: String,
}

impl OwnerId {
    /// False when this process could not read its own start token. A claim
    /// stamped with an empty one protects nothing, so the caller leaves the
    /// task for the next pass, which reads again (#692).
    pub fn can_own(&self) -> bool {
        let ok = !self.started.is_empty();
        if !ok {
            tracing::warn!("own start time not readable; not claiming a task now");
        }
        ok
    }

    /// [`owner_holds`]: for deciding what to leave alone, not whom to signal.
    pub fn is_alive(&self) -> bool {
        owner_holds(self.pid, &self.started)
    }
}

/// This process. Cached so a later `/proc` hiccup does not change our stamp.
pub fn current() -> OwnerId {
    static CURRENT: OnceLock<OwnerId> = OnceLock::new();
    current_in(&CURRENT, process_start_token)
}

/// A failed read is not cached: a row stamped with an empty token never
/// counts as live, so the next call reads again (#692).
fn current_in(cache: &OnceLock<OwnerId>, read: impl FnOnce(i64) -> Option<String>) -> OwnerId {
    if let Some(me) = cache.get() {
        return me.clone();
    }
    let pid = i64::from(std::process::id());
    match read(pid) {
        Some(started) => cache.get_or_init(|| OwnerId { pid, started }).clone(),
        None => OwnerId {
            pid,
            started: String::new(),
        },
    }
}

/// True when `pid` is alive and still has `started`. Empty/zero is never live
/// (legacy rows and test fixtures for a dead previous serve).
///
/// Also false when the start token cannot be read (`ps` failed or ran out of
/// time), so it is the check to make before a signal. Before taking a task,
/// tree or lock away from its owner, ask [`owner_holds`].
pub fn owner_alive(pid: i64, started: &str) -> bool {
    if pid <= 0 || started.is_empty() {
        return false;
    }
    pid_alive(pid) && process_start_token(pid).as_deref() == Some(started)
}

/// [`owner_alive`], or a process exists at `pid` and its identity cannot be
/// read: that proves nothing, so the owner keeps what it holds. Never signal
/// on this answer.
pub fn owner_holds(pid: i64, started: &str) -> bool {
    pid > 0
        && !started.is_empty()
        && pid_alive(pid)
        && holds(started, process_start_token(pid).as_deref(), || {
            process_exited(pid)
        })
}

/// No token: a zombie (`exited`), or the read itself failed.
fn holds(started: &str, token: Option<&str>, exited: impl FnOnce() -> Option<bool>) -> bool {
    match token {
        Some(t) => t == started,
        None => exited() != Some(true),
    }
}

pub fn process_start_token(pid: i64) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_linux_starttime(&text).map(|n| n.to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(target_os = "macos")]
        if let Some(t) = kernel_start_token(pid, false) {
            return Some(t);
        }
        ps_lstart_token(pid)
    }
}

/// [`process_start_token`] that also answers for a process that has exited
/// and was not waited for yet (a zombie): its pid is still taken, so the
/// token still says whose pid it is. The same text as
/// [`process_start_token`] gives while the process runs.
pub fn start_token_any_state(pid: i64) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        // Not `process_start_token`: that one answers nothing for a zombie.
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_linux_starttime_any_state(&text).map(|n| n.to_string())
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(target_os = "macos")]
        if let Some(t) = kernel_start_token(pid, true) {
            return Some(t);
        }
        let out = crate::util::output_within(
            std::process::Command::new("ps")
                .args(["-o", "lstart=", "-p", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .env("LC_ALL", "C")
                .env("LANG", "C"),
            crate::util::LOCAL_CMD_TIMEOUT,
        )
        .ok()?;
        if !out.status.success() {
            return None;
        }
        epoch_from_lstart(String::from_utf8_lossy(&out.stdout).trim())
    }
}

/// `Some(true)` when `pid` is gone or a zombie, `Some(false)` when it is
/// running, `None` when that could not be read.
pub fn process_exited(pid: i64) -> Option<bool> {
    if !pid_alive(pid) {
        return Some(true);
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return (!pid_alive(pid)).then_some(true);
        };
        let state = text.rsplit_once(')')?.1.split_whitespace().next()?;
        Some(state.starts_with('Z') || state.starts_with('X'))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = crate::util::output_within(
            std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .stdin(std::process::Stdio::null()),
            crate::util::LOCAL_CMD_TIMEOUT,
        )
        .ok()?;
        if !out.status.success() {
            return (!pid_alive(pid)).then_some(true);
        }
        let stat = String::from_utf8_lossy(&out.stdout);
        let stat = stat.trim();
        if stat.is_empty() {
            return None;
        }
        Some(stat.starts_with('Z'))
    }
}

/// Field 22 of `/proc/<pid>/stat` (starttime). `comm` may contain spaces and
/// parentheses, so we take the 20th whitespace field after the last `)`.
/// Returns `None` for a zombie (`Z`) or dead (`X`) process: it has already
/// exited and is only waiting to be reaped by its parent.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_linux_starttime(stat: &str) -> Option<i64> {
    let rest = stat.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    if state.starts_with('Z') || state.starts_with('X') {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

/// [`parse_linux_starttime`] for any state: a zombie's `stat` line still
/// carries the start time of the process that had the pid.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_linux_starttime_any_state(stat: &str) -> Option<i64> {
    let rest = stat.rsplit_once(')')?.1;
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// Parse `ps -o stat=,lstart=` (`S+   Thu Oct 29 10:17:41 2026`). Returns
/// `None` for a zombie (`Z...`) process, which has already exited.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn parse_ps_stat_lstart(line: &str) -> Option<String> {
    let line = line.trim();
    let (stat, rest) = line.split_once(char::is_whitespace)?;
    if stat.starts_with('Z') {
        return None;
    }
    epoch_from_lstart(rest.trim())
}

/// Turn BSD/`macOS` `ps -o lstart=` (`Thu Oct 29 10:17:41 2026`, possibly
/// with a space-padded day) into a whitespace-free unix-epoch token.
/// `LC_ALL=C` is required at the `ps` call so the month/weekday stay English.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn epoch_from_lstart(lstart: &str) -> Option<String> {
    let mut parts = lstart.split_whitespace();
    let wday = parts.next()?;
    let mon = parts.next()?;
    let day_raw = parts.next()?;
    let time = parts.next()?;
    let year = parts.next()?;
    let day = if day_raw.len() == 1 {
        format!("0{day_raw}")
    } else {
        day_raw.to_string()
    };
    let s = format!("{wday} {mon} {day} {time} {year}");
    let dt = jiff::civil::DateTime::strptime("%a %b %d %H:%M:%S %Y", &s).ok()?;
    civil_epoch(dt, &TimeZone::system())
}

/// Epoch seconds of a local time. In the hour a clock change repeats this is
/// always the first of the two.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn civil_epoch(dt: jiff::civil::DateTime, tz: &TimeZone) -> Option<String> {
    match tz.to_ambiguous_timestamp(dt).offset() {
        AmbiguousOffset::Unambiguous { offset } | AmbiguousOffset::Fold { before: offset, .. } => {
            offset.to_timestamp(dt).ok()
        }
        AmbiguousOffset::Gap { .. } => None,
    }
    .map(|t| t.as_second().to_string())
}

/// The token [`ps_lstart_token`] gives for a start at `secs`. `ps` prints local
/// time, so in the repeated hour of a clock change its token is not `secs`.
/// Tokens on record (older versions, other owners) must keep matching.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn as_ps_token(secs: i64, tz: &TimeZone) -> Option<String> {
    let at = jiff::Timestamp::from_second(secs).ok()?;
    civil_epoch(tz.to_datetime(at), tz)
}

/// The start time `ps` prints as `lstart`, asked from the kernel: no child
/// process that could hang (#692). `None` for another user's process, which
/// only `ps` may read. A zombie answers only with `zombie`.
#[cfg(target_os = "macos")]
fn kernel_start_token(pid: i64, zombie: bool) -> Option<String> {
    let pid = libc::c_int::try_from(pid).ok().filter(|p| *p > 0)?;
    let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    // SAFETY: the kernel writes at most `size` bytes into `info`, which is
    // plain data and valid when zeroed.
    let info = unsafe {
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            u64::from(zombie),
            info.as_mut_ptr().cast(),
            size,
        );
        if n != size {
            return None;
        }
        info.assume_init()
    };
    if !zombie && info.pbi_status == libc::SZOMB {
        return None;
    }
    let secs = i64::try_from(info.pbi_start_tvsec)
        .ok()
        .filter(|s| *s > 0)?;
    as_ps_token(secs, &TimeZone::system())
}

#[cfg(not(target_os = "linux"))]
fn ps_lstart_token(pid: i64) -> Option<String> {
    #[cfg(test)]
    if crate::runner::PS_SILENT.get() {
        return None;
    }
    let out = crate::util::output_within(
        std::process::Command::new("ps")
            .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .env("LC_ALL", "C")
            .env("LANG", "C"),
        crate::util::LOCAL_CMD_TIMEOUT,
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    parse_ps_stat_lstart(&s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-01 in New York: 01:30 happens at 05:30Z and again at 06:30Z.
    /// `ps` prints both alike, so both get the token of the first.
    #[test]
    fn a_start_in_a_repeated_hour_keeps_the_token_ps_gives() {
        let tz = TimeZone::get("America/New_York").unwrap();
        let first = "2026-11-01T05:30:00Z".parse::<jiff::Timestamp>().unwrap();
        let second = "2026-11-01T06:30:00Z".parse::<jiff::Timestamp>().unwrap();
        let want = Some(first.as_second().to_string());
        assert_eq!(as_ps_token(first.as_second(), &tz), want);
        assert_eq!(as_ps_token(second.as_second(), &tz), want);
        let later = second.as_second() + 3600;
        assert_eq!(as_ps_token(later, &tz), Some(later.to_string()));
    }

    /// Tokens on record come from `ps`, so both sources must agree.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_kernel_and_ps_give_the_same_start_token() {
        let me = i64::from(std::process::id());
        let token = kernel_start_token(me, false);
        assert!(token.is_some());
        assert_eq!(token, ps_lstart_token(me));
        assert_eq!(token, kernel_start_token(me, true));
        assert_eq!(kernel_start_token(1_999_999_999, true), None);
    }

    #[test]
    fn a_failed_read_of_our_own_identity_is_not_cached() {
        let cache = OnceLock::new();
        let unread = current_in(&cache, |_| None);
        assert_eq!(unread.started, "");
        assert!(!unread.can_own(), "no claim without an identity");
        assert!(current().can_own());
        assert_eq!(current_in(&cache, |_| Some("7".into())).started, "7");
        assert_eq!(current_in(&cache, |_| panic!("cached")).started, "7");
    }

    /// #692: `ps` running out of time must not read as a dead owner.
    #[test]
    fn an_owner_whose_identity_cannot_be_read_keeps_what_it_holds() {
        assert!(holds("1", Some("1"), || panic!("not asked")));
        assert!(!holds("1", Some("2"), || panic!("not asked")));
        assert!(holds("1", None, || None));
        assert!(holds("1", None, || Some(false)));
        assert!(!holds("1", None, || Some(true)), "a zombie holds nothing");
        assert!(!owner_holds(0, "1"));
        assert!(!owner_holds(current().pid, ""));
        assert!(!owner_holds(1_999_999_999, "1"));
    }

    /// #659 review: the token of a process that has exited and is not
    /// waited for yet is the one it had while it ran. The live-only reader
    /// answers nothing for it, which is right for "is it running" and wrong
    /// for "whose pid is this".
    #[test]
    fn start_token_any_state_is_the_same_before_and_after_exit_until_waited() {
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .stdin(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = i64::from(child.id());
        let before = start_token_any_state(pid).expect("token of a running process");
        assert_eq!(process_start_token(pid).as_deref(), Some(before.as_str()));
        child.kill().expect("kill");
        // Killed, not waited: the pid is still taken by what is left of it.
        let start = std::time::Instant::now();
        while process_exited(pid) != Some(true) {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(60),
                "the child never exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(pid_alive(pid), "an unwaited child keeps its pid");
        assert_eq!(start_token_any_state(pid).as_deref(), Some(before.as_str()));
        assert_eq!(process_start_token(pid), None, "not running any more");
        let _ = child.wait();
        assert_eq!(start_token_any_state(pid), None, "waited: the pid is free");
    }

    #[test]
    fn current_process_is_alive_and_stable() {
        let a = current();
        let b = current();
        assert_eq!(a, b);
        assert!(a.pid > 0);
        assert!(!a.started.is_empty(), "start token must be readable");
        assert!(
            !a.started.chars().any(char::is_whitespace),
            "start token must be pidfile-safe: {:?}",
            a.started
        );
        assert!(a.is_alive());
        assert!(!owner_alive(0, &a.started));
        assert!(!owner_alive(a.pid, ""));
        assert!(!owner_alive(a.pid, "not-the-start-token"));
        assert!(!owner_alive(1_999_999_999, "1"));
    }

    #[test]
    fn linux_stat_starttime_is_field_22() {
        // pid (comm) + 20 fields after ')'; starttime is the 20th (index 19).
        let stat = "1 (some name) S 0 1 1 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 12345 0";
        assert_eq!(parse_linux_starttime(stat), Some(12345));
        let zombie = "1 (some name) Z 0 1 1 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 12345 0";
        assert_eq!(parse_linux_starttime(zombie), None);
        let dead = "1 (some name) X 0 1 1 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 12345 0";
        assert_eq!(parse_linux_starttime(dead), None);
        assert_eq!(parse_linux_starttime("broken"), None);
        // The any-state reader gives the same number, also for a process
        // that has exited and is not waited for yet.
        assert_eq!(parse_linux_starttime_any_state(stat), Some(12345));
        assert_eq!(parse_linux_starttime_any_state(zombie), Some(12345));
        assert_eq!(parse_linux_starttime_any_state(dead), Some(12345));
        assert_eq!(parse_linux_starttime_any_state("broken"), None);
    }

    #[test]
    fn macos_lstart_becomes_whitespace_free_epoch() {
        // Same string `ps -o lstart=` prints on macOS (C locale). A space-padded
        // day (`Oct  9`) must not change the token vs `Oct 9`.
        let a = epoch_from_lstart("Thu Oct 29 10:17:41 2026").expect("parse");
        let b = epoch_from_lstart("Thu Oct  29 10:17:41 2026").expect("padded day");
        assert_eq!(a, b);
        assert!(!a.chars().any(char::is_whitespace), "{a}");
        assert!(a.chars().all(|c| c == '-' || c.is_ascii_digit()), "{a}");
        assert!(epoch_from_lstart("not a date").is_none());
        assert_eq!(
            parse_ps_stat_lstart("S+   Thu Oct 29 10:17:41 2026   ").as_deref(),
            Some(a.as_str())
        );
        assert_eq!(
            parse_ps_stat_lstart("Z+   Thu Oct 29 10:17:41 2026   "),
            None
        );
        assert_eq!(parse_ps_stat_lstart("Z Thu Oct 29 10:17:41 2026"), None);
    }

    #[test]
    fn zombie_process_has_no_start_token_and_is_not_alive() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = i64::from(child.id());
        let token = process_start_token(pid).expect("live child has start token");
        assert!(owner_alive(pid, &token));
        child.kill().unwrap();
        // Wait for the killed child to enter zombie state without reaping it.
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while process_start_token(pid).is_some() {
            assert!(
                std::time::Instant::now() < end,
                "killed child never became zombie"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(pid_alive(pid), "expected uncollected zombie");
        assert!(!owner_alive(pid, &token));
        let _ = child.wait();
    }
}
