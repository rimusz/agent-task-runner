//! Host preflight for a proof lane (#504).
//!
//! A proof lane that starts on a host without a booted simulator or
//! emulator, without the env file the app needs, or without the Dev Client
//! installed burns its slot for nothing: the agent finds out minutes later
//! and the lane ends as a failure about the host, not about the pull
//! request. With `[proof.repo.<name>] preflight = true` atr checks those
//! things before the lane starts and, when one is missing, does not start
//! it: the task goes to `needs_attention` with one reason that names the
//! check and the host.
//!
//! The same probe gives the Dev Client build identity that credit
//! carry-over (`crate::proof_credit`) compares between runs.

use crate::config::ProofRepo;
use std::path::{Path, PathBuf};

/// What a host can be asked. The real one is [`HostProbe`]; tests use a
/// fake.
pub trait Probe {
    /// UDIDs of the booted simulators. `Err` when simctl cannot be used.
    fn booted_simulators(&self) -> Result<Vec<String>, String>;
    /// Serials of the Android devices that are up. `Err` without adb.
    fn online_android(&self) -> Result<Vec<String>, String>;
    /// The build identity of `bundle` on simulator `udid`, `None` when it is
    /// not installed there.
    fn ios_build(&self, udid: &str, bundle: &str) -> Option<String>;
    /// The build identity of `pkg` on device `serial`, `None` when it is not
    /// installed there.
    fn android_build(&self, serial: &str, pkg: &str) -> Option<String>;
    /// Set `font_scale` to `1.0` on device `serial` and read it back
    /// (#697). `Ok` is the value read back, `Err` when adb cannot do either.
    fn reset_font_scale(&self, serial: &str) -> Result<String, String>;
    fn file_exists(&self, path: &Path) -> bool;
}

/// One failed check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// `simulator`, `emulator`, `font scale`, `env file`, `dev client` or
    /// `e2e deps`.
    pub check: &'static str,
    pub detail: String,
}

impl Failure {
    /// The task's result: which check, on which host.
    pub fn reason(&self, key: &str, host: &str) -> String {
        format!(
            "PREFLIGHT FAILED {key} on {host}: {}: {}. The lane was not started.",
            self.check, self.detail
        )
    }
}

/// What a preflight checks for one lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// `ios` or `android`.
    pub lane: &'static str,
    /// The env file, already resolved against the checkout; `None` = no check.
    pub env_file: Option<PathBuf>,
    /// The Dev Client bundle id or package; `None` = no check.
    pub dev_client: Option<String>,
}

/// The lane a preflight checks for: `android` for an Android lane, else
/// `ios` (a proof lane atr cannot place counts as iOS, the same rule as the
/// simulator idle shutdown).
pub fn lane_for(task: &crate::db::Task) -> &'static str {
    match crate::devidle::lane_of(task) {
        Some("android") => "android",
        _ => "ios",
    }
}

/// `env_file` as a path: absolute as it is, else under `checkout`.
pub fn env_path(env_file: &str, checkout: &Path) -> Option<PathBuf> {
    let raw = env_file.trim();
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    Some(if p.is_absolute() { p } else { checkout.join(p) })
}

/// The plan for `settings` on `lane`, checked out at `checkout`.
pub fn plan(settings: &ProofRepo, lane: &'static str, checkout: &Path) -> Plan {
    Plan {
        lane,
        env_file: env_path(&settings.env_file, checkout),
        dev_client: settings.dev_client_for(lane).map(str::to_string),
    }
}

/// Run the checks in order (device, Android font scale, env file, Dev
/// Client) and stop at the first that fails. `Ok` carries the Dev Client
/// build identity when the plan names a Dev Client.
pub fn run(probe: &impl Probe, plan: &Plan) -> Result<Option<String>, Failure> {
    let devices = devices(probe, plan.lane)?;
    if plan.lane == "android" {
        for serial in &devices {
            reset_font_scale(probe, serial)?;
        }
    }
    if let Some(path) = &plan.env_file {
        if !probe.file_exists(path) {
            return Err(Failure {
                check: "env file",
                detail: format!("{} is missing", path.display()),
            });
        }
    }
    let Some(id) = plan.dev_client.as_deref() else {
        return Ok(None);
    };
    match first_build(probe, plan.lane, &devices, id) {
        Some(build) => Ok(Some(build)),
        None => Err(Failure {
            check: "dev client",
            detail: format!(
                "{id} is not installed on the booted {}",
                device_word(plan.lane)
            ),
        }),
    }
}

/// The Dev Client build identity on this host for `lane`, `None` when
/// there is no device, or the app is not installed. Used by credit
/// carry-over whether or not preflight is on.
pub fn build(probe: &impl Probe, lane: &'static str, id: &str) -> Option<String> {
    let devices = devices(probe, lane).ok()?;
    first_build(probe, lane, &devices, id)
}

/// A `font_scale` left at 1.3 by an earlier task pushes dialogs and menu
/// items under the navigation bar and fails flows that have nothing to do
/// with the pull request (#697): put it back to 1.0 on every Android device
/// that is up, and fail the preflight when it does not read back as 1.0.
fn reset_font_scale(probe: &impl Probe, serial: &str) -> Result<(), Failure> {
    let fail = |detail: String| Failure {
        check: "font scale",
        detail,
    };
    let read = probe.reset_font_scale(serial).map_err(|why| {
        fail(format!(
            "could not reset font_scale to 1.0 on {serial}: {why}"
        ))
    })?;
    if is_default_font_scale(&read) {
        Ok(())
    } else {
        Err(fail(format!(
            "font_scale on {serial} reads {:?} after setting it to 1.0",
            read.trim()
        )))
    }
}

/// `settings get system font_scale` output that means 1.0 (`1.0`, `1`).
pub fn is_default_font_scale(read: &str) -> bool {
    read.trim()
        .parse::<f64>()
        .is_ok_and(|v| (v - 1.0).abs() < 1e-6)
}

fn device_word(lane: &str) -> &'static str {
    if lane == "android" {
        "emulator or device"
    } else {
        "simulator"
    }
}

fn devices(probe: &impl Probe, lane: &'static str) -> Result<Vec<String>, Failure> {
    let (check, listed) = if lane == "android" {
        ("emulator", probe.online_android())
    } else {
        ("simulator", probe.booted_simulators())
    };
    match listed {
        Err(why) => Err(Failure { check, detail: why }),
        Ok(list) if list.is_empty() => Err(Failure {
            check,
            detail: if lane == "android" {
                "no Android emulator or device is up".into()
            } else {
                "no iOS simulator is booted".into()
            },
        }),
        Ok(list) => Ok(list),
    }
}

fn first_build(probe: &impl Probe, lane: &str, devices: &[String], id: &str) -> Option<String> {
    devices.iter().find_map(|d| {
        if lane == "android" {
            probe.android_build(d, id)
        } else {
            probe.ios_build(d, id)
        }
    })
}

/// `dumpsys package <pkg>` output -> `versionCode=…;lastUpdateTime=…` of
/// the installed package, `None` when the output names neither (the
/// package is not installed).
pub fn parse_dumpsys_build(text: &str) -> Option<String> {
    let mut code = None;
    let mut updated = None;
    for line in text.lines() {
        for word in line.split_whitespace() {
            if code.is_none() {
                if let Some(v) = word.strip_prefix("versionCode=") {
                    code = Some(v.to_string());
                }
            }
        }
        let t = line.trim();
        if updated.is_none() {
            if let Some(v) = t.strip_prefix("lastUpdateTime=") {
                updated = Some(v.trim().to_string());
            }
        }
    }
    if code.is_none() && updated.is_none() {
        return None;
    }
    Some(format!(
        "versionCode={};lastUpdateTime={}",
        code.unwrap_or_default(),
        updated.unwrap_or_default()
    ))
}

/// A short, neutral identity of `parts` (no paths or serials in the stored
/// value or the prompt).
pub fn short_id(prefix: &str, parts: &[&str]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for p in parts {
        ctx.update(p.as_bytes());
        ctx.update(b"\n");
    }
    let hex: String = ctx
        .finish()
        .as_ref()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{prefix}-{hex}")
}

/// This host: `xcrun simctl` and `adb`, found the way the idle shutdowns
/// find them (`ATR_SIMCTL=off` / `ATR_ADB=off` turn them off).
pub struct HostProbe;

/// A fake host for scheduler tests: [`HostProbe`] answers from it while it
/// is set, so no test reaches a real simulator or emulator.
#[cfg(test)]
pub(crate) mod test_host {
    use std::sync::Mutex;

    #[derive(Debug, Clone, Default)]
    pub struct Host {
        pub sims: Option<Vec<String>>,
        pub androids: Option<Vec<String>>,
        /// `(device, app id, build)`.
        pub builds: Vec<(String, String, String)>,
        /// `(device, font_scale read back)`; a device not listed reads 1.0.
        pub font_scales: Vec<(String, String)>,
        /// `Some(why)`: the E2E dependency install fails; else it makes
        /// `node_modules` and counts the install.
        pub install_error: Option<String>,
        pub installs: usize,
        /// A real command to run instead of the package manager, through
        /// the real spawn (pid published for a cancel).
        pub install_argv: Option<Vec<String>>,
    }

    pub static HOST: Mutex<Option<Host>> = Mutex::new(None);

    pub fn get() -> Option<Host> {
        HOST.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(h: Option<Host>) {
        *HOST.lock().unwrap_or_else(|e| e.into_inner()) = h;
    }

    /// What [`super::HostInstaller`] does while a host is set.
    pub fn install(dir: &std::path::Path) -> Option<Result<(), String>> {
        let mut guard = HOST.lock().unwrap_or_else(|e| e.into_inner());
        let h = guard.as_mut()?;
        if let Some(why) = &h.install_error {
            return Some(Err(why.clone()));
        }
        h.installs += 1;
        Some(std::fs::create_dir_all(dir.join("node_modules")).map_err(|e| e.to_string()))
    }

    pub fn install_argv() -> Option<Vec<String>> {
        get().and_then(|h| h.install_argv)
    }

    pub fn installs() -> usize {
        get().map_or(0, |h| h.installs)
    }

    pub fn build(h: &Host, device: &str, id: &str) -> Option<String> {
        h.builds
            .iter()
            .find(|(d, i, _)| d == device && i == id)
            .map(|(_, _, b)| b.clone())
    }
}

impl Probe for HostProbe {
    fn booted_simulators(&self) -> Result<Vec<String>, String> {
        #[cfg(test)]
        if let Some(h) = test_host::get() {
            return h
                .sims
                .ok_or_else(|| "xcrun simctl is not available on this host".into());
        }
        let simctl = crate::simidle::Simctl::detect()
            .ok_or_else(|| "xcrun simctl is not available on this host".to_string())?;
        simctl
            .booted()
            .map(|d| d.into_iter().map(|d| d.id).collect())
            .map_err(|e| format!("{e:#}"))
    }

    fn online_android(&self) -> Result<Vec<String>, String> {
        #[cfg(test)]
        if let Some(h) = test_host::get() {
            return h
                .androids
                .ok_or_else(|| "adb is not available on this host".into());
        }
        let adb = crate::emuidle::Adb::detect()
            .ok_or_else(|| "adb is not available on this host".to_string())?;
        adb.online().map_err(|e| format!("{e:#}"))
    }

    fn ios_build(&self, udid: &str, bundle: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(h) = test_host::get() {
            return test_host::build(&h, udid, bundle);
        }
        let simctl = crate::simidle::Simctl::detect()?;
        let app = simctl.app_container(udid, bundle).ok()??;
        // A new install gets a new bundle path; the plist's time catches a
        // reinstall into the same one.
        let modified = std::fs::metadata(app.join("Info.plist"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs().to_string())
            .unwrap_or_default();
        Some(short_id(
            "ios",
            &[udid, &app.display().to_string(), &modified],
        ))
    }

    fn android_build(&self, serial: &str, pkg: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(h) = test_host::get() {
            return test_host::build(&h, serial, pkg);
        }
        let adb = crate::emuidle::Adb::detect()?;
        let text = adb.dumpsys_package(serial, pkg).ok()??;
        let build = parse_dumpsys_build(&text)?;
        Some(short_id("android", &[serial, &build]))
    }

    fn reset_font_scale(&self, serial: &str) -> Result<String, String> {
        #[cfg(test)]
        if let Some(h) = test_host::get() {
            return Ok(h
                .font_scales
                .iter()
                .find(|(d, _)| d == serial)
                .map_or_else(|| "1.0".to_string(), |(_, v)| v.clone()));
        }
        let adb = crate::emuidle::Adb::detect()
            .ok_or_else(|| "adb is not available on this host".to_string())?;
        adb.set_font_scale(serial, "1.0")
            .map_err(|e| format!("{e:#}"))
    }

    fn file_exists(&self, path: &Path) -> bool {
        path.is_file()
    }
}

/// E2E dependencies (#697): a lane whose `[proof.repo.<name>] e2e_dir` has
/// no `node_modules`, or one installed from another lockfile, fails at its
/// first `import` with an error about the host, not the pull request. After
/// the worktree exists atr installs them from the lockfile and notes the
/// lockfile's hash in `node_modules`, so the next lane on that tree skips
/// the install while the lockfile is the same.
pub trait Installer {
    /// Run `argv` in `dir`. `Err` carries why it failed (exit code and the
    /// tail of its output).
    fn install(&self, dir: &Path, argv: &[&str]) -> Result<(), String>;
}

/// The lockfiles atr knows, in the order it looks for them, with the
/// install that keeps to each one. `npm-shrinkwrap.json` comes before
/// `package-lock.json`: npm uses it when both are there.
const LOCKFILES: &[(&str, &[&str])] = &[
    ("npm-shrinkwrap.json", &["npm", "ci"]),
    ("package-lock.json", &["npm", "ci"]),
    ("pnpm-lock.yaml", &["pnpm", "install", "--frozen-lockfile"]),
    ("yarn.lock", &["yarn", "install", "--frozen-lockfile"]),
    ("bun.lock", &["bun", "install", "--frozen-lockfile"]),
    ("bun.lockb", &["bun", "install", "--frozen-lockfile"]),
];

/// Yarn 2+ refuses `--frozen-lockfile`; its lockfile starts with a
/// `__metadata:` block.
const YARN_BERRY: &[&str] = &["yarn", "install", "--immutable"];

/// The largest lockfile or `package.json` atr reads.
const MAX_LOCKFILE_BYTES: u64 = 64 << 20;

/// The file in `node_modules` that holds the fingerprint of the lockfiles
/// and `package.json` it was installed from.
pub const DEPS_STAMP: &str = ".atr-lockfile-sha256";

/// `e2e_dir` of `settings` under the worktree `wt`; `None` when unset. It
/// must stay inside the worktree: an absolute path would be one folder that
/// lanes running side by side install into at the same time.
pub fn e2e_dir(settings: &ProofRepo, wt: &Path) -> Option<Result<PathBuf, Failure>> {
    let raw = settings.e2e_dir.trim();
    if raw.is_empty() {
        return None;
    }
    Some(match e2e_dir_problem(raw) {
        Some(why) => Err(Failure {
            check: "e2e deps",
            detail: why,
        }),
        None => Ok(wt.join(raw)),
    })
}

/// Why `e2e_dir` cannot be used, `None` when it is a path inside the
/// worktree.
pub fn e2e_dir_problem(raw: &str) -> Option<String> {
    let p = Path::new(raw.trim());
    let outside = raw.trim().starts_with('~')
        || p.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        });
    outside.then(|| format!("e2e_dir {raw:?} must be a path inside the worktree (relative, no ..)"))
}

/// Install the dependencies of the E2E package at `dir` when `node_modules`
/// is missing or was installed from other lockfiles. `Ok(Some(command))`
/// when it ran an install, `Ok(None)` when they were up to date.
///
/// `accept` runs after an install that worked and before the note is
/// written: `Err(why)` fails the check and leaves no note, so the next lane
/// installs (and asks) again.
pub fn ensure_e2e_deps(
    inst: &impl Installer,
    wt: &Path,
    dir: &Path,
    accept: impl FnOnce(&str) -> Result<(), String>,
) -> Result<Option<String>, Failure> {
    let fail = |detail: String| Failure {
        check: "e2e deps",
        detail,
    };
    if !dir.is_dir() {
        return Err(fail(format!(
            "{} is missing in the worktree",
            dir.display()
        )));
    }
    // A symlink in the checkout must not take the install out of the
    // worktree (into a folder other lanes share, or the main checkout).
    let inside = match (dir.canonicalize(), wt.canonicalize()) {
        (Ok(d), Ok(w)) if d.starts_with(&w) => d,
        (Ok(d), Ok(_)) => {
            return Err(fail(format!(
                "{} resolves to {}, outside the worktree",
                dir.display(),
                d.display()
            )))
        }
        (Err(e), _) | (_, Err(e)) => {
            return Err(fail(format!("cannot resolve {}: {e}", dir.display())))
        }
    };
    let dir = inside.as_path();
    // Every known lockfile that is there, and `package.json`, go into the
    // fingerprint: a change to any of them is a new install.
    let mut present = Vec::new();
    for name in LOCKFILES
        .iter()
        .map(|(n, _)| *n)
        .chain(std::iter::once("package.json"))
    {
        let path = dir.join(name);
        // A regular file of a sane size only: a symlink to a device or a
        // huge file would hang the read outside the install's timeout.
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_LOCKFILE_BYTES {
            return Err(fail(format!(
                "{} is not a regular file of at most {} MB",
                path.display(),
                MAX_LOCKFILE_BYTES >> 20
            )));
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| fail(format!("cannot read {}: {e}", path.display())))?;
        present.push((name, bytes));
    }
    let Some((lock, argv)) = LOCKFILES
        .iter()
        .find_map(|(name, argv)| present.iter().find(|(n, _)| n == name).map(|p| (p, *argv)))
    else {
        let names: Vec<&str> = LOCKFILES.iter().map(|(n, _)| *n).collect();
        return Err(fail(format!(
            "no lockfile in {} (looked for {})",
            dir.display(),
            names.join(", ")
        )));
    };
    let argv = if lock.0 == "yarn.lock" && is_yarn_berry(&lock.1) {
        YARN_BERRY
    } else {
        argv
    };
    let hash = fingerprint(&present);
    let modules = dir.join("node_modules");
    // `node_modules` comes from the checkout too: a symlink there could
    // take the note (and the install) out of the worktree.
    let real_dir = |p: &Path| std::fs::symlink_metadata(p).ok().map(|m| m.is_dir());
    if real_dir(&modules) == Some(false) {
        return Err(fail(format!(
            "{} is not a real folder (a symlink or a file)",
            modules.display()
        )));
    }
    let stamp = modules.join(DEPS_STAMP);
    // Only a note atr wrote itself: one the checkout carries (in HEAD or
    // the index) could vouch for packages the lockfile never named.
    if read_note(&stamp).is_some_and(|n| n == hash) && !git_carries(wt, &stamp) {
        return Ok(None);
    }
    // A failed install can leave changed packages behind: no note until one
    // works, so a later lane never trusts a half-changed tree. A symlink is
    // unlinked, never followed.
    match std::fs::symlink_metadata(&stamp) {
        Ok(m) if m.is_dir() => {
            return Err(fail(format!("{} is a folder", stamp.display())));
        }
        Ok(_) => std::fs::remove_file(&stamp)
            .map_err(|e| fail(format!("cannot remove {}: {e}", stamp.display())))?,
        Err(_) => {}
    }
    let command = argv.join(" ");
    let ran = inst.install(dir, argv);
    // A lifecycle script can write a note itself (the hash is of files the
    // pull request controls): whatever is at that path now is not atr's,
    // so it goes before anything is decided. Only atr writes the note, and
    // only after every check below passed.
    drop_note(&stamp);
    // Whatever the install did, failed or killed included: the tree check
    // (and its put-back) runs before anything else is decided.
    let guarded = accept(&command);
    match (ran, guarded) {
        (Err(why), Err(g)) => {
            return Err(fail(format!(
                "`{command}` in {} failed: {why}. {g}",
                dir.display()
            )))
        }
        (Err(why), Ok(())) => {
            return Err(fail(format!(
                "`{command}` in {} failed: {why}",
                dir.display()
            )))
        }
        (Ok(()), Err(g)) => return Err(fail(g)),
        (Ok(()), Ok(())) => {}
    }
    if real_dir(&modules) != Some(true) {
        return Err(fail(format!(
            "`{command}` in {} left no node_modules folder",
            dir.display()
        )));
    }
    // `create_new`: never through a link or over a file the install left.
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stamp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{hash}\n").as_bytes()));
    if let Err(e) = written {
        // The install worked; the next lane installs again.
        tracing::warn!(path = %stamp.display(), "e2e deps: cannot note the lockfile hash: {e}");
    }
    Ok(Some(command))
}

/// Remove whatever is at the note's path, a symlink unlinked and never
/// followed. A folder there stays: the note can then not be written or
/// read, and the next lane installs again.
fn drop_note(stamp: &Path) {
    if std::fs::symlink_metadata(stamp).is_ok_and(|m| !m.is_dir()) {
        if let Err(e) = std::fs::remove_file(stamp) {
            tracing::warn!(path = %stamp.display(), "e2e deps: cannot remove the note: {e}");
        }
    }
}

/// The note at `stamp` when it is a regular file of a few bytes (a hash);
/// `None` for anything else, a symlink included (never followed).
fn read_note(stamp: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(stamp).ok()?;
    if !meta.is_file() || meta.len() > 1024 {
        return None;
    }
    std::fs::read_to_string(stamp)
        .ok()
        .map(|s| s.trim().to_string())
}

fn is_yarn_berry(lock: &[u8]) -> bool {
    String::from_utf8_lossy(lock)
        .lines()
        .any(|l| l.starts_with("__metadata:"))
}

/// sha256 over each file's name and content, in `LOCKFILES` order.
fn fingerprint(files: &[(&str, Vec<u8>)]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for (name, bytes) in files {
        ctx.update(name.as_bytes());
        ctx.update(b"\0");
        ctx.update(&(bytes.len() as u64).to_le_bytes());
        ctx.update(bytes);
    }
    ctx.finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Installs with the package manager on this host's `PATH`.
#[derive(Default)]
pub struct HostInstaller {
    /// The task's in-flight kill cell: holds the install's pid while it
    /// runs, so a force-cancel or a stop of `atr serve` kills its tree.
    pub kill: Option<std::sync::Arc<std::sync::Mutex<Option<u32>>>>,
    /// True once the install must not go on (`atr serve` is stopping);
    /// checked when the install starts, after its pid is published.
    pub stopped: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl HostInstaller {
    /// Whether a force-cancel already went through this install's cell.
    pub fn cancelled(&self) -> bool {
        self.kill
            .as_ref()
            .is_some_and(|c| *crate::util::lock_or_recover(c) == crate::app::KILL_CANCELLED)
    }
}

/// The package manager files copied into an install's own `HOME`: registry
/// settings a frozen install may need, nothing else of the operator's home.
const HOME_RC_FILES: &[&str] = &[".npmrc", ".yarnrc", ".yarnrc.yml"];

/// A fresh, private `HOME` (and `TMPDIR` inside it) for one install, so a
/// lifecycle script does not find the operator's `~/.config` (gh login,
/// atr's env files) under `$HOME`. Removed when dropped. Not a sandbox: the
/// script runs as the same user.
pub struct PrivateHome(PathBuf);

impl PrivateHome {
    pub fn new(real_home: Option<&Path>) -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("atr-e2e-home-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .and_then(|()| std::fs::create_dir(path.join("tmp")))
            .map_err(|e| format!("cannot make a home for the install: {e}"))?;
        let home = Self(path);
        for name in HOME_RC_FILES {
            let Some(from) = real_home.map(|h| h.join(name)) else {
                continue;
            };
            if std::fs::symlink_metadata(&from).is_ok_and(|m| m.is_file()) {
                std::fs::copy(&from, home.0.join(name))
                    .map_err(|e| format!("cannot copy ~/{name} for the install: {e}"))?;
            }
        }
        Ok(home)
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// `HOME`, `TMPDIR` and, when none is set, the npm cache in the real
    /// home (packages only, no credentials) so installs stay warm.
    pub fn env(&self, real_home: Option<&Path>) -> Vec<(String, std::ffi::OsString)> {
        let mut env = vec![
            ("HOME".to_string(), self.0.clone().into_os_string()),
            ("TMPDIR".to_string(), self.0.join("tmp").into_os_string()),
        ];
        let cache_set = std::env::var_os("npm_config_cache").is_some()
            || std::env::var_os("NPM_CONFIG_CACHE").is_some();
        if let (false, Some(h)) = (cache_set, real_home) {
            env.push((
                "npm_config_cache".to_string(),
                h.join(".npm").into_os_string(),
            ));
        }
        env
    }
}

impl Drop for PrivateHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Variables that make a package manager leave devDependencies out; the
/// E2E tooling is usually one of them (#697 review).
fn omits_dev(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "node_env",
        "npm_config_production",
        "npm_config_omit",
        "npm_config_only",
        "npm_config_include",
        "yarn_production",
    ];
    NAMES.contains(&name.to_ascii_lowercase().as_str())
}

/// The install's environment from `vars` (the `atr serve` process's): the
/// kept variables without the ones that drop devDependencies, then
/// `CI=1` and settings that keep devDependencies in with npm, pnpm, yarn
/// and bun whatever atr itself runs with.
fn install_env(
    vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut env: Vec<_> = vars
        .filter(|(k, _)| {
            k.to_str()
                .is_some_and(|k| install_env_kept(k) && !omits_dev(k))
        })
        .collect();
    for (k, v) in [
        ("CI", "1"),
        ("NODE_ENV", "development"),
        ("npm_config_include", "dev"),
        ("YARN_PRODUCTION", "false"),
    ] {
        env.push((k.into(), v.into()));
    }
    env
}

/// The environment variables an install keeps. Everything else of the
/// `atr serve` process (GitHub and bot tokens among it) is left out:
/// lifecycle scripts come from the pull request.
fn install_env_kept(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "TMP",
        "TEMP",
        "LANG",
        "TERM",
        "NPM_TOKEN",
        "NODE_AUTH_TOKEN",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ];
    const PREFIXES: &[&str] = &[
        "LC_",
        "NPM_CONFIG_",
        "npm_config_",
        "NODE_",
        "NVM_",
        "COREPACK_",
        "PNPM_",
        "YARN_",
        "BUN_",
        "VOLTA_",
        "FNM_",
        "ASDF_",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
    ];
    NAMES.contains(&name) || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Long enough for a cold `npm ci` of a large E2E package.
const INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15 * 60);

impl Installer for HostInstaller {
    fn install(&self, dir: &Path, argv: &[&str]) -> Result<(), String> {
        #[cfg(test)]
        let over = test_host::install_argv();
        #[cfg(test)]
        let argv: Vec<&str> = match &over {
            Some(v) => v.iter().map(String::as_str).collect(),
            None => {
                if let Some(done) = test_host::install(dir) {
                    return done;
                }
                argv.to_vec()
            }
        };
        let (program, args) = argv.split_first().ok_or("empty install command")?;
        let real_home = std::env::var_os("HOME").map(PathBuf::from);
        let home = PrivateHome::new(real_home.as_deref())?;
        let mut cmd = std::process::Command::new(program);
        cmd.args(args)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .env_clear()
            .envs(install_env(std::env::vars_os()))
            .envs(home.env(real_home.as_deref()));
        let out = crate::util::output_with_timeout_on(&mut cmd, INSTALL_TIMEOUT, |pid| {
            let Some(cell) = &self.kill else { return };
            // Read before the lock (it asks the state db); the cancel mark
            // is checked and the pid published under it, atomically with a
            // cancel that takes the same lock.
            let stop = self.stopped.as_ref().is_some_and(|f| f());
            let kill_now = {
                let mut cell = crate::util::lock_or_recover(cell);
                // A cancel that came before the pid was published left its
                // mark: kill the install now instead of letting it run.
                if stop || *cell == crate::app::KILL_CANCELLED {
                    true
                } else {
                    *cell = Some(pid);
                    false
                }
            };
            if kill_now {
                crate::runner::terminate_tree_now(pid);
            }
        });
        if let Some(cell) = &self.kill {
            let mut cell = crate::util::lock_or_recover(cell);
            if cell.is_some_and(|p| p > 0) {
                *cell = None;
            }
        }
        let out = out.map_err(|e| format!("{e:#}"))?;
        if out.status.success() {
            return Ok(());
        }
        let (err, std) = (
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout),
        );
        let shown = match (tail(&err, 400), tail(&std, 400)) {
            ("", s) | (s, "") => s.to_string(),
            (e, s) => format!("{e} | stdout: {s}"),
        };
        // Install output can name a registry URL with a token in it: it is
        // kept on the task and sent in the notice.
        Err(format!(
            "exited {}: {}",
            out.status,
            crate::public_text::scrub(&crate::github_auth::redact_secrets(&redact_npm_auth(
                &redact_url_credentials(&shown)
            )))
        ))
    }
}

/// The worktree's uncommitted paths the check-only guard counts, each with
/// a hash of its content (`None`: gone or not a file).
pub type TreeState = Vec<(String, Option<String>)>;

pub fn tree_state(wt: &Path) -> Result<TreeState, String> {
    let paths = crate::output::check_only_uncommitted_paths_ignoring(wt, &[])
        .map_err(|e| format!("{e:#}"))?;
    Ok(paths
        .into_iter()
        .map(|p| {
            let full = wt.join(&p);
            // Content, mode and symlink target all count, the way git sees a
            // change.
            let hash = std::fs::symlink_metadata(&full).ok().and_then(|m| {
                use std::os::unix::fs::PermissionsExt;
                if m.file_type().is_symlink() {
                    let target = std::fs::read_link(&full).ok()?;
                    Some(sha256_hex(format!("link:{}", target.display()).as_bytes()))
                } else if m.is_file() {
                    let bytes = std::fs::read(&full).ok()?;
                    Some(format!(
                        "{:o}:{}",
                        m.permissions().mode() & 0o111,
                        sha256_hex(&bytes)
                    ))
                } else {
                    None
                }
            });
            (p, hash)
        })
        .collect())
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What changed between two [`TreeState`]s: a path that is new, gone, or
/// holds other content (an already-dirty file edited again counts).
pub fn new_changes(before: &TreeState, after: &TreeState) -> Vec<String> {
    let mut changed: Vec<String> = after
        .iter()
        .filter(|a| !before.contains(a))
        .map(|(p, _)| p.clone())
        .collect();
    for (p, _) in before {
        if !after.iter().any(|(q, _)| q == p) && !changed.contains(p) {
            changed.push(p.clone());
        }
    }
    changed
}

/// Put back `paths` an install changed: a path git has at HEAD is checked
/// out from HEAD, any other is removed. What could not be put back is
/// returned.
pub fn restore_paths(wt: &Path, paths: &[String]) -> Vec<String> {
    let git = |args: &[&str]| git_ok(wt, args);
    paths
        .iter()
        .filter(|p| {
            let at_head = git(&["cat-file", "-e", &format!("HEAD:{p}")]);
            let put_back = if at_head {
                git(&["checkout", "HEAD", "--", p])
            } else {
                // Out of the index too (an install that staged a new file),
                // then off the disk.
                let unstaged = git(&["rm", "-q", "--cached", "--ignore-unmatch", "--", p]);
                let full = wt.join(p);
                unstaged && (std::fs::remove_file(&full).is_ok() || !full.exists())
            };
            !put_back
        })
        .cloned()
        .collect()
}

/// `git -C wt <args>` succeeded, within a short timeout.
fn git_ok(wt: &Path, args: &[&str]) -> bool {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(wt)
        .args(args)
        .stdin(std::process::Stdio::null());
    crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(30))
        .is_ok_and(|o| o.status.success())
}

/// `git -C wt <args>` output when it succeeded, within a short timeout.
fn git_text(wt: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C")
        .arg(wt)
        .args(args)
        .stdin(std::process::Stdio::null());
    crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(30))
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Whether the git tree at `wt` carries `path` (at HEAD or in the index).
/// `false` outside a git tree; `true` when git cannot answer (the note is
/// then not trusted and the install runs).
fn git_carries(wt: &Path, path: &Path) -> bool {
    if !crate::worktree::is_git_repo(wt) {
        return false;
    }
    let (Ok(w), Some(parent), Some(name)) = (wt.canonicalize(), path.parent(), path.file_name())
    else {
        return true;
    };
    let Ok(rel) = parent.canonicalize().map(|p| p.join(name)).and_then(|p| {
        p.strip_prefix(&w)
            .map(Path::to_path_buf)
            .map_err(std::io::Error::other)
    }) else {
        return true;
    };
    let rel = rel.to_string_lossy();
    let indexed = git_text(wt, &["ls-files", "--", &rel]);
    let at_head = git_text(wt, &["ls-tree", "--name-only", "HEAD", "--", &rel]);
    match (indexed, at_head) {
        (Some(i), Some(h)) => !i.trim().is_empty() || !h.trim().is_empty(),
        _ => true,
    }
}

/// Where a list of paths an install changed and atr could not put back is
/// kept (inside the git dir, out of the tree): the next attempt fails
/// while any of them is still dirty.
fn unrestored_file(wt: &Path) -> Option<PathBuf> {
    let p = git_text(wt, &["rev-parse", "--git-path", "atr-e2e-unrestored"])?;
    let p = PathBuf::from(p.trim());
    Some(if p.is_absolute() { p } else { wt.join(p) })
}

/// Note `paths` an install left changed (none: clear the note).
pub fn note_unrestored(wt: &Path, paths: &[String]) {
    let Some(file) = unrestored_file(wt) else {
        return;
    };
    let done = if paths.is_empty() {
        std::fs::remove_file(&file).or_else(|e| {
            (e.kind() == std::io::ErrorKind::NotFound)
                .then_some(())
                .ok_or(e)
        })
    } else {
        std::fs::write(&file, paths.join("\n") + "\n")
    };
    if let Err(e) = done {
        tracing::warn!(path = %file.display(), "e2e deps: cannot note unrestored paths: {e}");
    }
}

/// Paths an earlier install changed, could not put back, and that are
/// still dirty in `state`.
pub fn still_unrestored(wt: &Path, state: &TreeState) -> Vec<String> {
    let Some(text) = unrestored_file(wt).and_then(|f| std::fs::read_to_string(f).ok()) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|p| !p.is_empty() && state.iter().any(|(q, _)| q == p))
        .map(str::to_string)
        .collect()
}

/// npm registry credentials (`_authToken=`, `_auth=`, `_password=`, as in
/// an `.npmrc` line an error repeats) with their values cut out.
fn redact_npm_auth(text: &str) -> String {
    let mut out = text.to_string();
    for key in ["_authToken=", "_auth=", "_password="] {
        let mut from = 0;
        while let Some(i) = out[from..].find(key) {
            let mut start = from + i + key.len();
            if out[start..].starts_with(['"', '\'']) {
                start += 1;
            }
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .map_or(out.len(), |n| start + n);
            out.replace_range(start..end, "<redacted>");
            from = start + "<redacted>".len();
        }
    }
    out
}

/// `scheme://user:secret@host` with the credentials cut out.
fn redact_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c.is_whitespace() || c == '/' || c == '"' || c == '\'')
            .unwrap_or(tail.len());
        match tail[..end].rfind('@') {
            Some(at) => {
                out.push_str("<redacted>@");
                rest = &tail[at + 1..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// The last `max` bytes of `text` (on a char boundary), trimmed.
fn tail(text: &str, max: usize) -> &str {
    let t = text.trim();
    let mut start = t.len().saturating_sub(max);
    while !t.is_char_boundary(start) {
        start += 1;
    }
    t[start..].trim()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Fake {
        sims: Option<Vec<String>>,
        androids: Option<Vec<String>>,
        apps: HashMap<(String, String), String>,
        files: Vec<PathBuf>,
        /// Read back after a reset; a device not listed reads `1.0`.
        font_scales: HashMap<String, Result<String, String>>,
        resets: std::cell::RefCell<Vec<String>>,
    }

    impl Probe for Fake {
        fn booted_simulators(&self) -> Result<Vec<String>, String> {
            self.sims
                .clone()
                .ok_or_else(|| "xcrun simctl is not available on this host".into())
        }
        fn online_android(&self) -> Result<Vec<String>, String> {
            self.androids
                .clone()
                .ok_or_else(|| "adb is not available on this host".into())
        }
        fn ios_build(&self, udid: &str, bundle: &str) -> Option<String> {
            self.apps.get(&(udid.into(), bundle.into())).cloned()
        }
        fn android_build(&self, serial: &str, pkg: &str) -> Option<String> {
            self.apps.get(&(serial.into(), pkg.into())).cloned()
        }
        fn reset_font_scale(&self, serial: &str) -> Result<String, String> {
            self.resets.borrow_mut().push(serial.to_string());
            self.font_scales
                .get(serial)
                .cloned()
                .unwrap_or_else(|| Ok("1.0".into()))
        }
        fn file_exists(&self, path: &Path) -> bool {
            self.files.iter().any(|f| f == path)
        }
    }

    fn ios_plan() -> Plan {
        Plan {
            lane: "ios",
            env_file: Some(PathBuf::from("/home/user/app-repo/mobile/.env")),
            dev_client: Some("com.example.app".into()),
        }
    }

    #[test]
    fn every_check_passes_and_gives_the_build() {
        let mut f = Fake {
            sims: Some(vec!["SIM-A".into(), "SIM-B".into()]),
            files: vec![PathBuf::from("/home/user/app-repo/mobile/.env")],
            ..Fake::default()
        };
        f.apps
            .insert(("SIM-B".into(), "com.example.app".into()), "ios-1".into());
        assert_eq!(run(&f, &ios_plan()), Ok(Some("ios-1".into())));
        assert_eq!(build(&f, "ios", "com.example.app"), Some("ios-1".into()));
    }

    #[test]
    fn each_reason_names_its_check() {
        // No simctl at all.
        let f = Fake::default();
        let e = run(&f, &ios_plan()).unwrap_err();
        assert_eq!(e.check, "simulator");
        assert!(e.detail.contains("not available"), "{}", e.detail);
        // Nothing booted.
        let f = Fake {
            sims: Some(vec![]),
            ..Fake::default()
        };
        let e = run(&f, &ios_plan()).unwrap_err();
        assert_eq!(e.check, "simulator");
        assert_eq!(e.detail, "no iOS simulator is booted");
        // Booted, but no env file.
        let f = Fake {
            sims: Some(vec!["SIM-A".into()]),
            ..Fake::default()
        };
        let e = run(&f, &ios_plan()).unwrap_err();
        assert_eq!(e.check, "env file");
        assert!(e.detail.ends_with("mobile/.env is missing"), "{}", e.detail);
        // Env file there, Dev Client missing.
        let f = Fake {
            sims: Some(vec!["SIM-A".into()]),
            files: vec![PathBuf::from("/home/user/app-repo/mobile/.env")],
            ..Fake::default()
        };
        let e = run(&f, &ios_plan()).unwrap_err();
        assert_eq!(e.check, "dev client");
        assert_eq!(
            e.detail,
            "com.example.app is not installed on the booted simulator"
        );
        assert_eq!(
            e.reason("app-repo-12-ios", "host-a"),
            "PREFLIGHT FAILED app-repo-12-ios on host-a: dev client: com.example.app is not installed on the booted simulator. The lane was not started."
        );
    }

    #[test]
    fn android_checks_the_emulators_and_the_package() {
        let plan = Plan {
            lane: "android",
            env_file: None,
            dev_client: Some("com.example.app".into()),
        };
        let f = Fake {
            sims: Some(vec!["SIM-A".into()]),
            androids: Some(vec![]),
            ..Fake::default()
        };
        let e = run(&f, &plan).unwrap_err();
        assert_eq!(e.check, "emulator");
        assert_eq!(e.detail, "no Android emulator or device is up");
        let mut f = Fake {
            androids: Some(vec!["emulator-5554".into()]),
            ..Fake::default()
        };
        assert_eq!(run(&f, &plan).unwrap_err().check, "dev client");
        f.apps.insert(
            ("emulator-5554".into(), "com.example.app".into()),
            "android-1".into(),
        );
        assert_eq!(run(&f, &plan), Ok(Some("android-1".into())));
    }

    fn android_plan() -> Plan {
        Plan {
            lane: "android",
            env_file: None,
            dev_client: None,
        }
    }

    #[test]
    fn android_font_scale_is_reset_on_every_device() {
        let f = Fake {
            androids: Some(vec!["emulator-5554".into(), "emulator-5556".into()]),
            ..Fake::default()
        };
        assert_eq!(run(&f, &android_plan()), Ok(None));
        assert_eq!(*f.resets.borrow(), ["emulator-5554", "emulator-5556"]);
        // An iOS lane never touches adb.
        let f = Fake {
            sims: Some(vec!["SIM-A".into()]),
            androids: Some(vec!["emulator-5554".into()]),
            ..Fake::default()
        };
        assert_eq!(run(&f, &ios_plan_without_checks()), Ok(None));
        assert!(f.resets.borrow().is_empty());
    }

    fn ios_plan_without_checks() -> Plan {
        Plan {
            lane: "ios",
            env_file: None,
            dev_client: None,
        }
    }

    #[test]
    fn a_font_scale_that_does_not_reset_fails_the_preflight() {
        let mut f = Fake {
            androids: Some(vec!["emulator-5554".into()]),
            ..Fake::default()
        };
        f.font_scales
            .insert("emulator-5554".into(), Ok("1.3".into()));
        let e = run(&f, &android_plan()).unwrap_err();
        assert_eq!(e.check, "font scale");
        assert_eq!(
            e.detail,
            "font_scale on emulator-5554 reads \"1.3\" after setting it to 1.0"
        );
        f.font_scales.insert(
            "emulator-5554".into(),
            Err("settings put exited 255: error: closed".into()),
        );
        let e = run(&f, &android_plan()).unwrap_err();
        assert_eq!(e.check, "font scale");
        assert_eq!(
            e.detail,
            "could not reset font_scale to 1.0 on emulator-5554: settings put exited 255: error: closed"
        );
        assert!(e
            .reason("app-repo-12-android", "host-a")
            .starts_with("PREFLIGHT FAILED app-repo-12-android on host-a: font scale: "));
        // The font scale comes before the Dev Client check.
        let plan = Plan {
            dev_client: Some("com.example.app".into()),
            ..android_plan()
        };
        assert_eq!(run(&f, &plan).unwrap_err().check, "font scale");
    }

    #[test]
    fn font_scale_read_back() {
        for ok in ["1.0", "1", " 1.0\n", "1.00"] {
            assert!(is_default_font_scale(ok), "{ok:?}");
        }
        for bad in ["1.3", "0.85", "", "null"] {
            assert!(!is_default_font_scale(bad), "{bad:?}");
        }
    }

    fn accept_all(_: &str) -> Result<(), String> {
        Ok(())
    }

    /// Runs nothing; records each call and, unless told to fail, makes
    /// `node_modules` the way a real install would.
    #[derive(Default)]
    struct FakeInstaller {
        calls: std::cell::RefCell<Vec<(PathBuf, String)>>,
        fail: Option<String>,
        no_modules: bool,
    }

    impl Installer for FakeInstaller {
        fn install(&self, dir: &Path, argv: &[&str]) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push((dir.to_path_buf(), argv.join(" ")));
            if let Some(why) = &self.fail {
                return Err(why.clone());
            }
            if !self.no_modules {
                std::fs::create_dir_all(dir.join("node_modules")).unwrap();
            }
            Ok(())
        }
    }

    #[test]
    fn e2e_deps_install_when_missing_and_again_when_the_lockfile_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("qa/e2e");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("package-lock.json"), "{\"v\":1}").unwrap();
        let inst = FakeInstaller::default();
        // No node_modules: installs and notes the lockfile.
        assert_eq!(
            ensure_e2e_deps(&inst, &dir, &dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        assert_eq!(inst.calls.borrow().len(), 1);
        assert_eq!(inst.calls.borrow()[0].0, dir.canonicalize().unwrap());
        assert!(dir.join("node_modules").join(DEPS_STAMP).is_file());
        // Same lockfile: nothing to do.
        assert_eq!(ensure_e2e_deps(&inst, &dir, &dir, accept_all), Ok(None));
        assert_eq!(inst.calls.borrow().len(), 1);
        // A new lockfile is out of sync: installs again.
        std::fs::write(dir.join("package-lock.json"), "{\"v\":2}").unwrap();
        assert_eq!(
            ensure_e2e_deps(&inst, &dir, &dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        assert_eq!(inst.calls.borrow().len(), 2);
        assert_eq!(ensure_e2e_deps(&inst, &dir, &dir, accept_all), Ok(None));
        // A changed package.json alone is a new install too.
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        assert_eq!(
            ensure_e2e_deps(&inst, &dir, &dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        assert_eq!(ensure_e2e_deps(&inst, &dir, &dir, accept_all), Ok(None));
        // A shrinkwrap wins over package-lock.json, and its change counts.
        std::fs::write(dir.join("npm-shrinkwrap.json"), "{\"s\":1}").unwrap();
        assert_eq!(
            ensure_e2e_deps(&inst, &dir, &dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        std::fs::write(dir.join("npm-shrinkwrap.json"), "{\"s\":2}").unwrap();
        assert_eq!(
            ensure_e2e_deps(&inst, &dir, &dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        assert_eq!(inst.calls.borrow().len(), 5);
        // node_modules from elsewhere (no note): installs once.
        std::fs::remove_file(dir.join("node_modules").join(DEPS_STAMP)).unwrap();
        assert_eq!(
            ensure_e2e_deps(&inst, &dir, &dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        assert_eq!(inst.calls.borrow().len(), 6);
    }

    #[test]
    fn a_failed_install_drops_the_old_note() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("pnpm-lock.yaml"), "a").unwrap();
        let ok = FakeInstaller::default();
        assert!(ensure_e2e_deps(&ok, dir, dir, accept_all)
            .unwrap()
            .is_some());
        // Lockfile B fails half way, then lockfile A comes back.
        std::fs::write(dir.join("pnpm-lock.yaml"), "b").unwrap();
        let bad = FakeInstaller {
            fail: Some("exited 1".into()),
            ..FakeInstaller::default()
        };
        assert!(ensure_e2e_deps(&bad, dir, dir, accept_all).is_err());
        assert!(!dir.join("node_modules").join(DEPS_STAMP).exists());
        std::fs::write(dir.join("pnpm-lock.yaml"), "a").unwrap();
        assert_eq!(
            ensure_e2e_deps(&ok, dir, dir, accept_all),
            Ok(Some("pnpm install --frozen-lockfile".into())),
            "lockfile A again must not skip the install"
        );
    }

    #[test]
    fn yarn_berry_installs_immutable() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("yarn.lock"),
            "# This file is generated\n\n__metadata:\n  version: 8\n",
        )
        .unwrap();
        assert_eq!(
            ensure_e2e_deps(
                &FakeInstaller::default(),
                tmp.path(),
                tmp.path(),
                accept_all
            ),
            Ok(Some("yarn install --immutable".into()))
        );
    }

    #[test]
    fn e2e_deps_follow_the_lockfile_kind() {
        for (lock, command) in [
            ("pnpm-lock.yaml", "pnpm install --frozen-lockfile"),
            ("yarn.lock", "yarn install --frozen-lockfile"),
            ("bun.lock", "bun install --frozen-lockfile"),
            ("bun.lockb", "bun install --frozen-lockfile"),
            ("npm-shrinkwrap.json", "npm ci"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join(lock), "x").unwrap();
            let inst = FakeInstaller::default();
            assert_eq!(
                ensure_e2e_deps(&inst, tmp.path(), tmp.path(), accept_all),
                Ok(Some(command.to_string())),
                "{lock}"
            );
        }
    }

    #[test]
    fn e2e_deps_failures_name_their_check() {
        let tmp = tempfile::tempdir().unwrap();
        let inst = FakeInstaller::default();
        // No such directory.
        let e = ensure_e2e_deps(
            &inst,
            &tmp.path().join("e2e"),
            &tmp.path().join("e2e"),
            accept_all,
        )
        .unwrap_err();
        assert_eq!(e.check, "e2e deps");
        assert!(
            e.detail.ends_with("e2e is missing in the worktree"),
            "{}",
            e.detail
        );
        // No lockfile.
        let e = ensure_e2e_deps(&inst, tmp.path(), tmp.path(), accept_all).unwrap_err();
        assert!(e.detail.contains("no lockfile in"), "{}", e.detail);
        assert!(inst.calls.borrow().is_empty());
        // The install fails.
        std::fs::write(tmp.path().join("package-lock.json"), "{}").unwrap();
        let inst = FakeInstaller {
            fail: Some("exited 1: npm ERR! missing package".into()),
            ..FakeInstaller::default()
        };
        let e = ensure_e2e_deps(&inst, tmp.path(), tmp.path(), accept_all).unwrap_err();
        assert!(
            e.detail
                .ends_with("failed: exited 1: npm ERR! missing package"),
            "{}",
            e.detail
        );
        assert!(e.detail.starts_with("`npm ci` in "), "{}", e.detail);
        // The install leaves no node_modules.
        let inst = FakeInstaller {
            no_modules: true,
            ..FakeInstaller::default()
        };
        let e = ensure_e2e_deps(&inst, tmp.path(), tmp.path(), accept_all).unwrap_err();
        assert!(
            e.detail.ends_with("left no node_modules folder"),
            "{}",
            e.detail
        );
    }

    #[test]
    fn e2e_dir_is_under_the_worktree_and_off_when_unset() {
        let wt = Path::new("/home/user/worktrees/app-repo-12");
        let mut settings = ProofRepo::default();
        assert_eq!(e2e_dir(&settings, wt), None);
        settings.e2e_dir = "qa/e2e".into();
        assert_eq!(
            e2e_dir(&settings, wt),
            Some(Ok(PathBuf::from("/home/user/worktrees/app-repo-12/qa/e2e")))
        );
        for bad in ["/srv/e2e", "~/e2e", "../e2e", "qa/../../e2e"] {
            settings.e2e_dir = bad.into();
            let e = e2e_dir(&settings, wt).unwrap().unwrap_err();
            assert_eq!(e.check, "e2e deps");
            assert!(e.detail.contains("inside the worktree"), "{}", e.detail);
        }
        assert_eq!(e2e_dir_problem("./qa/e2e"), None);
    }

    #[test]
    fn a_symlink_out_of_the_worktree_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        let outside = tmp.path().join("shared");
        std::fs::create_dir_all(wt.join("qa")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("package-lock.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("qa/e2e")).unwrap();
        let inst = FakeInstaller::default();
        let e = ensure_e2e_deps(&inst, &wt, &wt.join("qa/e2e"), accept_all).unwrap_err();
        assert_eq!(e.check, "e2e deps");
        assert!(e.detail.contains("outside the worktree"), "{}", e.detail);
        assert!(inst.calls.borrow().is_empty());
        assert!(!outside.join("node_modules").exists());
        // A symlinked parent is caught the same way.
        std::fs::remove_file(wt.join("qa/e2e")).unwrap();
        std::fs::remove_dir(wt.join("qa")).unwrap();
        std::os::unix::fs::symlink(tmp.path(), wt.join("qa")).unwrap();
        let e = ensure_e2e_deps(&inst, &wt, &wt.join("qa/shared"), accept_all).unwrap_err();
        assert!(e.detail.contains("outside the worktree"), "{}", e.detail);
    }

    #[test]
    fn the_install_gets_its_own_home_with_only_package_manager_rc_files() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real-home");
        std::fs::create_dir_all(real.join(".config/gh")).unwrap();
        std::fs::write(real.join(".config/gh/hosts.yml"), "oauth_token: x\n").unwrap();
        std::fs::write(real.join(".npmrc"), "registry=https://registry.example\n").unwrap();
        let home = PrivateHome::new(Some(&real)).unwrap();
        let p = home.path().to_path_buf();
        assert_ne!(p, real);
        let mut names: Vec<String> = std::fs::read_dir(&p)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, [".npmrc", "tmp"]);
        let env = home.env(Some(&real));
        assert_eq!(env[0], ("HOME".into(), p.clone().into_os_string()));
        assert_eq!(env[1], ("TMPDIR".into(), p.join("tmp").into_os_string()));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(home);
        assert!(!p.exists(), "removed when dropped");
    }

    #[test]
    fn the_install_keeps_dev_dependencies_and_no_tokens() {
        let parent = [
            ("PATH", "/usr/bin"),
            ("NODE_ENV", "production"),
            ("npm_config_production", "true"),
            ("NPM_CONFIG_OMIT", "dev"),
            ("YARN_PRODUCTION", "true"),
            ("npm_config_cache", "/home/user/.npm"),
            ("GH_TOKEN", "x"),
            ("ATR_GH_TOKEN", "x"),
        ];
        let env = install_env(parent.iter().map(|(k, v)| ((*k).into(), (*v).into())));
        let get = |name: &str| {
            let all: Vec<_> = env
                .iter()
                .filter(|(k, _)| k == name)
                .map(|(_, v)| v.to_string_lossy().into_owned())
                .collect();
            assert!(all.len() <= 1, "{name} twice: {all:?}");
            all.into_iter().next()
        };
        assert_eq!(get("NODE_ENV").as_deref(), Some("development"));
        assert_eq!(get("npm_config_include").as_deref(), Some("dev"));
        assert_eq!(get("YARN_PRODUCTION").as_deref(), Some("false"));
        assert_eq!(get("CI").as_deref(), Some("1"));
        assert_eq!(get("npm_config_production"), None);
        assert_eq!(get("NPM_CONFIG_OMIT"), None);
        assert_eq!(get("PATH").as_deref(), Some("/usr/bin"));
        assert_eq!(get("npm_config_cache").as_deref(), Some("/home/user/.npm"));
        assert_eq!(get("GH_TOKEN"), None);
        assert_eq!(get("ATR_GH_TOKEN"), None);
    }

    #[test]
    fn install_output_loses_npm_credentials() {
        assert_eq!(
            redact_npm_auth("//registry.example/:_authToken=abc123 failed; _auth=\"dXNlcg==\""),
            "//registry.example/:_authToken=<redacted> failed; _auth=\"<redacted>\""
        );
        assert_eq!(redact_npm_auth("plain"), "plain");
    }

    #[test]
    fn install_output_loses_url_credentials() {
        assert_eq!(
            redact_url_credentials(
                "GET https://user:s3cr3t@registry.example/pkg 401 and http://plain.example/x"
            ),
            "GET https://<redacted>@registry.example/pkg 401 and http://plain.example/x"
        );
        assert_eq!(redact_url_credentials("no urls"), "no urls");
    }

    #[test]
    fn the_install_keeps_no_tokens() {
        for kept in [
            "PATH",
            "HOME",
            "LC_ALL",
            "npm_config_cache",
            "NPM_TOKEN",
            "HTTPS_PROXY",
        ] {
            assert!(install_env_kept(kept), "{kept}");
        }
        for dropped in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "ATR_GH_TOKEN",
            "TELEGRAM_BOT_TOKEN",
            "ANTHROPIC_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(!install_env_kept(dropped), "{dropped}");
        }
    }

    #[test]
    fn an_install_that_changes_the_tree_is_found_and_put_back() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("repo");
        crate::worktree::init_sample_repo(&wt).unwrap();
        std::fs::write(wt.join("notes.txt"), "mine\n").unwrap();
        let before = tree_state(&wt).unwrap();
        assert_eq!(before.len(), 1, "{before:?}");
        // Nothing changed.
        assert!(new_changes(&before, &tree_state(&wt).unwrap()).is_empty());
        // A tracked edit, a new file, and an already-dirty file edited again.
        std::fs::write(wt.join("README.md"), "changed\n").unwrap();
        std::fs::write(wt.join("made.txt"), "x\n").unwrap();
        std::fs::write(wt.join("notes.txt"), "mine, edited\n").unwrap();
        let mut changed = new_changes(&before, &tree_state(&wt).unwrap());
        changed.sort();
        assert_eq!(changed, ["README.md", "made.txt", "notes.txt"]);
        // A mode-only change counts too.
        let before_mode = tree_state(&wt).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(wt.join("made.txt"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert_eq!(
            new_changes(&before_mode, &tree_state(&wt).unwrap()),
            ["made.txt"]
        );
        // A new file the install also staged leaves the index too.
        assert!(git_ok(&wt, &["add", "made.txt"]));
        assert!(restore_paths(&wt, &changed).is_empty());
        assert_eq!(git_text(&wt, &["ls-files", "--", "made.txt"]).unwrap(), "");
        assert_eq!(
            std::fs::read_to_string(wt.join("README.md")).unwrap(),
            "test repo\n"
        );
        assert!(!wt.join("made.txt").exists());
        // An untracked file with no HEAD copy is removed, not kept half-edited.
        assert!(!wt.join("notes.txt").exists());
        assert!(tree_state(&wt).unwrap().is_empty());
    }

    #[test]
    fn a_failed_install_is_checked_and_put_back_too() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("package-lock.json"), "{}").unwrap();
        let inst = FakeInstaller {
            fail: Some("exited 1".into()),
            ..FakeInstaller::default()
        };
        let asked = std::cell::Cell::new(false);
        let e = ensure_e2e_deps(&inst, dir, dir, |_| {
            asked.set(true);
            Err("`npm ci` changed files in the worktree (README.md). They were put back.".into())
        })
        .unwrap_err();
        assert!(asked.get(), "the tree check runs after a failed install");
        assert!(
            e.detail
                .contains("failed: exited 1. `npm ci` changed files"),
            "{}",
            e.detail
        );
    }

    #[test]
    fn paths_left_changed_are_remembered_while_dirty() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("repo");
        crate::worktree::init_sample_repo(&wt).unwrap();
        std::fs::write(wt.join("README.md"), "changed\n").unwrap();
        note_unrestored(&wt, &["README.md".to_string()]);
        assert_eq!(
            still_unrestored(&wt, &tree_state(&wt).unwrap()),
            ["README.md"]
        );
        assert!(
            !wt.join("atr-e2e-unrestored").exists(),
            "kept in the git dir"
        );
        assert!(restore_paths(&wt, &["README.md".to_string()]).is_empty());
        assert!(still_unrestored(&wt, &tree_state(&wt).unwrap()).is_empty());
        note_unrestored(&wt, &[]);
        assert!(!unrestored_file(&wt).unwrap().exists());
    }

    /// Writes the note with the right hash itself, the way a lifecycle
    /// script could, then makes `node_modules`.
    struct NoteWriter(String);

    impl Installer for NoteWriter {
        fn install(&self, dir: &Path, _argv: &[&str]) -> Result<(), String> {
            std::fs::create_dir_all(dir.join("node_modules")).unwrap();
            std::fs::write(dir.join("node_modules").join(DEPS_STAMP), &self.0).unwrap();
            Ok(())
        }
    }

    #[test]
    fn a_note_the_install_wrote_itself_is_dropped_when_it_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("package-lock.json"), "{}").unwrap();
        // Learn the hash atr notes for this lockfile.
        assert!(
            ensure_e2e_deps(&FakeInstaller::default(), dir, dir, accept_all)
                .unwrap()
                .is_some()
        );
        let hash = read_note(&dir.join("node_modules").join(DEPS_STAMP)).unwrap();
        std::fs::remove_dir_all(dir.join("node_modules")).unwrap();
        // The install writes that note and the tree check refuses it.
        let writer = NoteWriter(format!("{hash}\n"));
        let e =
            ensure_e2e_deps(&writer, dir, dir, |_| Err("changed README.md".into())).unwrap_err();
        assert_eq!(e.detail, "changed README.md");
        assert!(!dir.join("node_modules").join(DEPS_STAMP).exists());
        // The next attempt installs (and checks) again.
        let inst = FakeInstaller::default();
        assert_eq!(
            ensure_e2e_deps(&inst, dir, dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        assert_eq!(inst.calls.borrow().len(), 1);
    }

    #[test]
    fn a_refused_install_leaves_no_note() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("package-lock.json"), "{}").unwrap();
        let inst = FakeInstaller::default();
        let e =
            ensure_e2e_deps(&inst, dir, dir, |cmd| Err(format!("`{cmd}` changed x"))).unwrap_err();
        assert_eq!(
            (e.check, e.detail.as_str()),
            ("e2e deps", "`npm ci` changed x")
        );
        assert!(!dir.join("node_modules").join(DEPS_STAMP).exists());
        // The next lane installs and asks again.
        assert_eq!(
            ensure_e2e_deps(&inst, dir, dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        assert_eq!(inst.calls.borrow().len(), 2);
    }

    #[test]
    fn the_note_and_node_modules_are_never_followed_out() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("e2e");
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("package-lock.json"), "{}").unwrap();
        // A note that is a link to a device: not read, unlinked, reinstalled.
        std::os::unix::fs::symlink("/dev/zero", dir.join("node_modules").join(DEPS_STAMP)).unwrap();
        let inst = FakeInstaller::default();
        assert_eq!(
            ensure_e2e_deps(&inst, &dir, &dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        let note = dir.join("node_modules").join(DEPS_STAMP);
        assert!(std::fs::symlink_metadata(&note).unwrap().is_file());
        assert_eq!(ensure_e2e_deps(&inst, &dir, &dir, accept_all), Ok(None));
        // node_modules as a link out of the tree: refused, nothing written there.
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join(DEPS_STAMP), "keep\n").unwrap();
        std::fs::remove_dir_all(dir.join("node_modules")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("node_modules")).unwrap();
        let e = ensure_e2e_deps(&inst, &dir, &dir, accept_all).unwrap_err();
        assert!(e.detail.contains("is not a real folder"), "{}", e.detail);
        assert_eq!(
            std::fs::read_to_string(outside.join(DEPS_STAMP)).unwrap(),
            "keep\n"
        );
    }

    #[test]
    fn a_note_the_checkout_carries_never_skips_the_install() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("repo");
        crate::worktree::init_sample_repo(&wt).unwrap();
        let dir = wt.join("e2e");
        std::fs::create_dir_all(dir.join("node_modules")).unwrap();
        std::fs::write(dir.join("package-lock.json"), "{}").unwrap();
        // The right hash, committed by the pull request with its own tree.
        let inst = FakeInstaller::default();
        assert!(ensure_e2e_deps(&inst, &wt, &dir, accept_all)
            .unwrap()
            .is_some());
        let git = |args: &[&str]| assert!(git_ok(&wt, args), "git {args:?}");
        git(&["add", "-f", "e2e"]);
        git(&["commit", "-qm", "vendored node_modules with a note"]);
        assert_eq!(
            ensure_e2e_deps(&inst, &wt, &dir, accept_all),
            Ok(Some("npm ci".into())),
            "a committed note must not skip the install"
        );
        // Staged only (not in HEAD) is not trusted either.
        git(&["rm", "-rq", "--cached", "e2e"]);
        git(&["commit", "-qm", "drop it"]);
        git(&["add", "-f", "e2e/node_modules"]);
        assert_eq!(
            ensure_e2e_deps(&inst, &wt, &dir, accept_all),
            Ok(Some("npm ci".into()))
        );
        // A note atr wrote, untracked: trusted.
        git(&["rm", "-rq", "--cached", "e2e/node_modules"]);
        assert_eq!(ensure_e2e_deps(&inst, &wt, &dir, accept_all), Ok(None));
    }

    #[test]
    fn a_lockfile_must_be_a_regular_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/dev/zero", tmp.path().join("package-lock.json")).unwrap();
        let e = ensure_e2e_deps(
            &FakeInstaller::default(),
            tmp.path(),
            tmp.path(),
            accept_all,
        )
        .unwrap_err();
        assert!(e.detail.contains("is not a regular file"), "{}", e.detail);
    }

    #[test]
    fn tail_keeps_the_end_on_a_char_boundary() {
        assert_eq!(tail("  short  ", 400), "short");
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("aé", 1), "");
        assert_eq!(tail("aéb", 2), "b");
    }

    #[test]
    fn unset_checks_are_skipped() {
        let plan = Plan {
            lane: "ios",
            env_file: None,
            dev_client: None,
        };
        let f = Fake {
            sims: Some(vec!["SIM-A".into()]),
            ..Fake::default()
        };
        assert_eq!(run(&f, &plan), Ok(None));
    }

    #[test]
    fn env_file_is_absolute_or_under_the_checkout() {
        let co = Path::new("/home/user/app-repo");
        assert_eq!(env_path("", co), None);
        assert_eq!(
            env_path("mobile/.env", co),
            Some(PathBuf::from("/home/user/app-repo/mobile/.env"))
        );
        assert_eq!(
            env_path("/etc/app.env", co),
            Some(PathBuf::from("/etc/app.env"))
        );
        let settings = ProofRepo {
            name: "app-repo".into(),
            preflight: true,
            env_file: "mobile/.env".into(),
            ios_bundle_id: "com.example.ios".into(),
            android_package: "com.example.android".into(),
            ..ProofRepo::default()
        };
        let p = plan(&settings, "android", co);
        assert_eq!(p.dev_client.as_deref(), Some("com.example.android"));
        assert_eq!(
            plan(&settings, "ios", co).dev_client.as_deref(),
            Some("com.example.ios")
        );
    }

    #[test]
    fn dumpsys_gives_version_and_install_time() {
        let text = "Packages:\n  Package [com.example.app] (abc):\n    versionCode=42 minSdk=24 targetSdk=34\n    versionName=1.0\n    lastUpdateTime=2026-12-01 10:00:00\n";
        assert_eq!(
            parse_dumpsys_build(text).as_deref(),
            Some("versionCode=42;lastUpdateTime=2026-12-01 10:00:00")
        );
        assert_eq!(parse_dumpsys_build("Unable to find package: x\n"), None);
        assert_eq!(parse_dumpsys_build(""), None);
    }

    #[test]
    fn short_id_is_stable_and_hides_its_parts() {
        let a = short_id("ios", &["SIM-A", "/home/user/x.app", "1"]);
        assert_eq!(a, short_id("ios", &["SIM-A", "/home/user/x.app", "1"]));
        assert_ne!(a, short_id("ios", &["SIM-A", "/home/user/x.app", "2"]));
        assert!(a.starts_with("ios-") && a.len() == 4 + 12, "{a}");
        assert!(!a.contains("home"));
    }

    #[test]
    fn a_lane_without_a_platform_counts_as_ios() {
        let t = |key: &str| crate::db::Task {
            key: key.into(),
            ..crate::db::Task::default()
        };
        assert_eq!(lane_for(&t("app-repo-12-android")), "android");
        assert_eq!(lane_for(&t("app-repo-12-ios")), "ios");
        assert_eq!(lane_for(&t("prove-it")), "ios");
    }
}
