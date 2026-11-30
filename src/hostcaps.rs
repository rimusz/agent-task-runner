//! Read-only host facts for `/status`: the runner lock and the iOS/Android
//! capability probe. No secrets; nothing here writes anything.

use serde_json::{json, Value};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunnerLock {
    pub configured: bool,
    pub held: bool,
    /// The lock dir exists but its pid is dead (counts as free).
    pub stale: bool,
    pub since: Option<String>,
    pub owner: Option<String>,
}

impl RunnerLock {
    pub fn to_json(&self) -> Value {
        json!({
            "configured": self.configured,
            "held": self.held,
            "stale": self.stale,
            "since": self.since,
            "owner": self.owner,
        })
    }
}

/// Read a mkdir-style lock: `<path>/{owner,pid,started}`.
///
/// Held = the dir exists and its pid is alive. A dead pid is a stale lock
/// (free). A dir with no readable pid is treated as held: it is either being
/// created right now or something other than the usual runner wrote it, and
/// guessing "free" could start a second heavy job.
pub fn runner_lock(path: &Path) -> RunnerLock {
    runner_lock_with(path, &pid_alive)
}

pub fn runner_lock_with(path: &Path, alive: &dyn Fn(i32) -> bool) -> RunnerLock {
    if path.as_os_str().is_empty() {
        return RunnerLock::default();
    }
    let mut out = RunnerLock {
        configured: true,
        ..RunnerLock::default()
    };
    if !path.is_dir() {
        return out;
    }
    let read = |name: &str| -> Option<String> {
        std::fs::read_to_string(path.join(name))
            .ok()
            .map(|s| s.trim().chars().take(120).collect::<String>())
            .filter(|s| !s.is_empty())
    };
    out.owner = read("owner");
    out.since = read("started").or_else(|| {
        let m = std::fs::metadata(path).ok()?.modified().ok()?;
        let secs = m.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
        jiff::Timestamp::from_second(secs as i64)
            .ok()
            .map(crate::rfc3339::secs)
    });
    match read("pid").and_then(|p| p.parse::<i32>().ok()) {
        Some(pid) if pid > 0 => {
            if alive(pid) {
                out.held = true;
            } else {
                out.stale = true;
            }
        }
        _ => out.held = true,
    }
    out
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 only probes for existence.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    pub ios: bool,
    pub android: bool,
}

impl Capabilities {
    pub fn to_json(self) -> Value {
        json!({"ios": self.ios, "android": self.android})
    }
}

const CAPS_TTL: Duration = Duration::from_secs(600);
static CAPS: Mutex<Option<(Instant, Capabilities)>> = Mutex::new(None);

/// Cached for ten minutes: the probe spawns `xcrun`.
pub fn capabilities() -> Capabilities {
    let mut g = CAPS.lock().unwrap();
    if let Some((at, c)) = *g {
        if at.elapsed() < CAPS_TTL {
            return c;
        }
    }
    let c = probe_capabilities();
    *g = Some((Instant::now(), c));
    c
}

fn probe_capabilities() -> Capabilities {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let android_home = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .filter_map(std::env::var_os)
        .map(std::path::PathBuf::from)
        .collect::<Vec<_>>();
    Capabilities {
        ios: ios_usable(),
        android: adb_present(&path, &android_home),
    }
}

/// `xcrun simctl help` exits 0 when the Xcode command-line tools can run
/// simctl. macOS only.
fn ios_usable() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    std::process::Command::new("xcrun")
        .args(["simctl", "help"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// `adb` on `PATH`, or under an SDK `platform-tools` dir.
pub fn adb_present(path_var: &std::ffi::OsStr, sdk_roots: &[std::path::PathBuf]) -> bool {
    let is_file = |p: std::path::PathBuf| p.is_file();
    std::env::split_paths(path_var).any(|d| is_file(d.join("adb")))
        || sdk_roots
            .iter()
            .any(|r| is_file(r.join("platform-tools").join("adb")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock_dir(pid: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let l = d.path().join("m1-runner.lock");
        std::fs::create_dir(&l).unwrap();
        std::fs::write(l.join("owner"), "m1-heavy android\n").unwrap();
        std::fs::write(l.join("pid"), pid).unwrap();
        std::fs::write(l.join("started"), "2026-11-29T16:00:00Z\n").unwrap();
        d
    }

    #[test]
    fn unconfigured_and_absent_locks_are_free() {
        let r = runner_lock(Path::new(""));
        assert!(!r.configured && !r.held);
        let d = tempfile::tempdir().unwrap();
        let r = runner_lock(&d.path().join("nope.lock"));
        assert!(r.configured && !r.held && !r.stale);
    }

    #[test]
    fn live_pid_is_held_dead_pid_is_stale() {
        let d = lock_dir("4242\n");
        let p = d.path().join("m1-runner.lock");
        let held = runner_lock_with(&p, &|pid| pid == 4242);
        assert!(held.held && !held.stale);
        assert_eq!(held.owner.as_deref(), Some("m1-heavy android"));
        assert_eq!(held.since.as_deref(), Some("2026-11-29T16:00:00Z"));
        let stale = runner_lock_with(&p, &|_| false);
        assert!(!stale.held && stale.stale);
        assert_eq!(stale.to_json()["held"], false);
        assert_eq!(stale.to_json()["stale"], true);
    }

    #[test]
    fn lock_dir_without_a_readable_pid_is_held() {
        let d = lock_dir("not-a-pid");
        let r = runner_lock_with(&d.path().join("m1-runner.lock"), &|_| false);
        assert!(r.held);
    }

    #[test]
    fn real_pid_probe_sees_this_process() {
        let d = lock_dir(&std::process::id().to_string());
        assert!(runner_lock(&d.path().join("m1-runner.lock")).held);
    }

    #[test]
    fn adb_is_found_on_path_or_in_an_sdk() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        assert!(!adb_present(bin.as_os_str(), &[]));
        std::fs::write(bin.join("adb"), "").unwrap();
        assert!(adb_present(bin.as_os_str(), &[]));
        let sdk = d.path().join("sdk");
        std::fs::create_dir_all(sdk.join("platform-tools")).unwrap();
        std::fs::write(sdk.join("platform-tools/adb"), "").unwrap();
        assert!(adb_present(std::ffi::OsStr::new(""), &[sdk]));
    }
}
