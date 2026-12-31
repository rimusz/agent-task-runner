//! Read-only host facts for `/status`: the runner lock and the iOS/Android
//! capability probe. No secrets; nothing here writes anything.

use serde_json::{json, Value};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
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
    /// Held by a live pid whose `owner` is not a live or queued task.
    /// The hub alerts once for this; the worker does not.
    pub foreign: bool,
}

impl RunnerLock {
    pub fn to_json(&self) -> Value {
        json!({
            "configured": self.configured,
            "held": self.held,
            "stale": self.stale,
            "since": self.since,
            "owner": self.owner,
            "foreign": self.foreign,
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
            .map(|s| {
                s.trim()
                    .chars()
                    .take(crate::intake::MAX_TASK_KEY)
                    .collect::<String>()
            })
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
const CAPS_RETRY: Duration = Duration::from_secs(60);
static CAPS: Mutex<Option<(Instant, Capabilities)>> = Mutex::new(None);

/// Cached for ten minutes: the probe spawns `xcrun`.
pub fn capabilities() -> Capabilities {
    let mut g = crate::util::lock_or_recover(&CAPS);
    if let Some((at, c)) = *g {
        if at.elapsed() < CAPS_TTL {
            return c;
        }
    }
    let ios = ios_usable();
    let c = Capabilities {
        // No answer in time (#692): what was known before, and a new look
        // after `CAPS_RETRY`.
        ios: ios.unwrap_or_else(|| g.is_some_and(|(_, c)| c.ios)),
        android: android_probe().adb.is_some(),
    };
    let now = Instant::now();
    let at = match ios {
        Some(_) => now,
        None => now.checked_sub(CAPS_TTL - CAPS_RETRY).unwrap_or(now),
    };
    *g = Some((at, c));
    c
}

/// Generous: the first `xcrun` after an Xcode update can take many seconds.
const XCRUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// `xcrun simctl help` exits 0 when the Xcode command-line tools can run
/// simctl. macOS only. `None`: it gave no answer in time.
fn ios_usable() -> Option<bool> {
    if !cfg!(target_os = "macos") {
        return Some(false);
    }
    let out = crate::util::output_within(
        std::process::Command::new("xcrun")
            .args(["simctl", "help"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()),
        XCRUN_TIMEOUT,
    );
    match out {
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => None,
        other => Some(other.is_ok_and(|o| o.status.success())),
    }
}

/// The variables that name an Android SDK, in the order they are read.
pub const SDK_VARS: [&str; 2] = ["ANDROID_HOME", "ANDROID_SDK_ROOT"];

/// Where Android Studio puts the SDK when nothing names another place:
/// `~/Library/Android/sdk` on macOS, `~/Android/Sdk` on Linux.
pub fn default_sdk_dir(home: &Path, macos: bool) -> PathBuf {
    if macos {
        home.join("Library/Android/sdk")
    } else {
        home.join("Android/Sdk")
    }
}

/// One SDK folder the Android probe looked into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkRoot {
    pub dir: PathBuf,
    /// The variable that named it; `None` for the default location.
    pub var: Option<&'static str>,
}

/// What the Android probe looked at and what it found (#307).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AndroidProbe {
    /// The `adb` it found: the first on `PATH`, else the first under an SDK
    /// root's `platform-tools`.
    pub adb: Option<PathBuf>,
    /// The SDK roots it looked into, in order.
    pub roots: Vec<SdkRoot>,
}

/// The Android probe of this process: its `PATH`, its `ANDROID_HOME` /
/// `ANDROID_SDK_ROOT` and its home folder.
pub fn android_probe() -> AndroidProbe {
    let var = |k: &str| std::env::var_os(k);
    android_probe_in(
        &var("PATH").unwrap_or_default(),
        [var(SDK_VARS[0]), var(SDK_VARS[1])],
        &crate::service::home_dir(),
        cfg!(target_os = "macos"),
    )
}

/// [`android_probe`] with everything it reads passed in. `sdk_vars` are the
/// values of [`SDK_VARS`], in that order.
///
/// `adb` counts when it is on `PATH` or under `platform-tools` of an SDK
/// root. The roots are the folders the variables name. With neither variable
/// set (or both empty) the root is the default location under `home`: a
/// service started by launchd or systemd has no `ANDROID_HOME` unless its
/// service file sets one, while the SDK Android Studio installed is right
/// there (#307). A variable that is set is taken at its word: the default
/// location is then not looked at.
pub fn android_probe_in(
    path_var: &OsStr,
    sdk_vars: [Option<OsString>; 2],
    home: &Path,
    macos: bool,
) -> AndroidProbe {
    let mut roots: Vec<SdkRoot> = Vec::new();
    for (var, value) in SDK_VARS.into_iter().zip(sdk_vars) {
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            continue;
        };
        let dir = PathBuf::from(value);
        if !roots.iter().any(|r| r.dir == dir) {
            roots.push(SdkRoot {
                dir,
                var: Some(var),
            });
        }
    }
    if roots.is_empty() {
        roots.push(SdkRoot {
            dir: default_sdk_dir(home, macos),
            var: None,
        });
    }
    let dirs: Vec<PathBuf> = roots.iter().map(|r| r.dir.clone()).collect();
    AndroidProbe {
        adb: find_adb(path_var, &dirs),
        roots,
    }
}

impl AndroidProbe {
    /// `adb at /…/platform-tools/adb (ANDROID_HOME)`, or
    /// `no adb on PATH or in /…/sdk/platform-tools (the default SDK
    /// location; ANDROID_HOME and ANDROID_SDK_ROOT are not set)`.
    pub fn describe(&self) -> String {
        let source = |r: &SdkRoot| match r.var {
            Some(var) => var.to_string(),
            None => format!(
                "the default SDK location; {} and {} are not set",
                SDK_VARS[0], SDK_VARS[1]
            ),
        };
        match &self.adb {
            Some(adb) => {
                let from = self
                    .roots
                    .iter()
                    .find(|r| adb.starts_with(&r.dir))
                    .map(source)
                    .unwrap_or_else(|| "on PATH".into());
                format!("adb at {} ({from})", adb.display())
            }
            None => {
                let looked: Vec<String> = self
                    .roots
                    .iter()
                    .map(|r| format!("{} ({})", r.dir.join("platform-tools").display(), source(r)))
                    .collect();
                format!("no adb on PATH or in {}", looked.join(", "))
            }
        }
    }
}

/// The first `adb` on `PATH`, else the first under an SDK `platform-tools`
/// dir.
pub fn find_adb(path_var: &OsStr, sdk_roots: &[PathBuf]) -> Option<PathBuf> {
    std::env::split_paths(path_var)
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.join("adb"))
        .chain(
            sdk_roots
                .iter()
                .map(|r| r.join("platform-tools").join("adb")),
        )
        .find(|p| p.is_file())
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
        assert_eq!(find_adb(bin.as_os_str(), &[]), None);
        std::fs::write(bin.join("adb"), "").unwrap();
        assert_eq!(find_adb(bin.as_os_str(), &[]), Some(bin.join("adb")));
        let sdk = d.path().join("sdk");
        std::fs::create_dir_all(sdk.join("platform-tools")).unwrap();
        std::fs::write(sdk.join("platform-tools/adb"), "").unwrap();
        assert_eq!(
            find_adb(OsStr::new(""), std::slice::from_ref(&sdk)),
            Some(sdk.join("platform-tools/adb"))
        );
        // PATH comes first, and an empty PATH entry is not the current folder.
        assert_eq!(
            find_adb(bin.as_os_str(), std::slice::from_ref(&sdk)),
            Some(bin.join("adb"))
        );
        // A folder named adb is not adb.
        let odd = d.path().join("odd");
        std::fs::create_dir_all(odd.join("platform-tools/adb")).unwrap();
        assert_eq!(find_adb(OsStr::new(""), &[odd]), None);
    }

    /// A home folder with an SDK at `rel`, `adb` included.
    fn home_with_sdk(rel: &str) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let tools = home.path().join(rel).join("platform-tools");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(tools.join("adb"), "").unwrap();
        home
    }

    /// The launchd `PATH` of the hub host in #307: no entry holds `adb`.
    const SERVICE_PATH: &str = "/nonexistent/.local/bin:/nonexistent/homebrew/bin";

    /// #307: the service has no `ANDROID_HOME`, and the SDK is where Android
    /// Studio put it.
    #[test]
    fn the_default_sdk_is_probed_when_no_variable_names_one() {
        for (macos, rel) in [(true, "Library/Android/sdk"), (false, "Android/Sdk")] {
            let home = home_with_sdk(rel);
            let adb = home.path().join(rel).join("platform-tools/adb");
            let p = android_probe_in(OsStr::new(SERVICE_PATH), [None, None], home.path(), macos);
            assert_eq!(p.adb.as_deref(), Some(adb.as_path()), "macos = {macos}");
            assert_eq!(
                p.roots,
                vec![SdkRoot {
                    dir: home.path().join(rel),
                    var: None
                }]
            );
            assert_eq!(
                p.describe(),
                format!(
                    "adb at {} (the default SDK location; ANDROID_HOME and ANDROID_SDK_ROOT are not set)",
                    adb.display()
                )
            );
            // An empty variable is an unset one.
            let empty = android_probe_in(
                OsStr::new(SERVICE_PATH),
                [Some(OsString::new()), Some(OsString::new())],
                home.path(),
                macos,
            );
            assert_eq!(empty, p);
            // The other platform's place is not this platform's default.
            let other =
                android_probe_in(OsStr::new(SERVICE_PATH), [None, None], home.path(), !macos);
            assert_eq!(other.adb, None, "macos = {macos}");
        }
    }

    #[test]
    fn a_home_without_an_sdk_says_where_it_looked() {
        let home = tempfile::tempdir().unwrap();
        let p = android_probe_in(OsStr::new(SERVICE_PATH), [None, None], home.path(), true);
        assert_eq!(p.adb, None);
        assert_eq!(
            p.describe(),
            format!(
                "no adb on PATH or in {} (the default SDK location; ANDROID_HOME and ANDROID_SDK_ROOT are not set)",
                home.path().join("Library/Android/sdk/platform-tools").display()
            )
        );
        // An SDK folder without platform-tools has no adb either.
        std::fs::create_dir_all(home.path().join("Library/Android/sdk/build-tools")).unwrap();
        assert_eq!(
            android_probe_in(OsStr::new(SERVICE_PATH), [None, None], home.path(), true).adb,
            None
        );
    }

    #[test]
    fn a_variable_that_is_set_is_taken_at_its_word() {
        let home = home_with_sdk("Library/Android/sdk");
        let own = home_with_sdk("sdk");
        let own_dir = own.path().join("sdk");
        let var = |p: &Path| Some(p.as_os_str().to_os_string());
        // ANDROID_HOME names another SDK: that one is used.
        let p = android_probe_in(
            OsStr::new(SERVICE_PATH),
            [var(&own_dir), None],
            home.path(),
            true,
        );
        assert_eq!(p.adb, Some(own_dir.join("platform-tools/adb")));
        assert!(p.describe().ends_with("(ANDROID_HOME)"), "{}", p.describe());
        // ANDROID_SDK_ROOT alone works the same.
        let p = android_probe_in(
            OsStr::new(SERVICE_PATH),
            [None, var(&own_dir)],
            home.path(),
            true,
        );
        assert!(
            p.describe().ends_with("(ANDROID_SDK_ROOT)"),
            "{}",
            p.describe()
        );
        // A variable that names a folder without adb: the default location
        // is not looked at, and the line names the variable.
        let empty = tempfile::tempdir().unwrap();
        let p = android_probe_in(
            OsStr::new(SERVICE_PATH),
            [var(empty.path()), var(empty.path())],
            home.path(),
            true,
        );
        assert_eq!(p.adb, None);
        assert_eq!(p.roots.len(), 1, "the same folder is listed once");
        assert_eq!(
            p.describe(),
            format!(
                "no adb on PATH or in {} (ANDROID_HOME)",
                empty.path().join("platform-tools").display()
            )
        );
        // adb on PATH wins and is named as such.
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("adb"), "").unwrap();
        let p = android_probe_in(bin.as_os_str(), [None, None], home.path(), true);
        assert_eq!(
            p.describe(),
            format!("adb at {} (on PATH)", bin.join("adb").display())
        );
    }
}
