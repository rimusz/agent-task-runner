//! The user services atr runs as: launchd LaunchAgents on macOS, systemd user
//! units on Linux.
//!
//! One host runs a **pair** by default (#231): a worker (`dev.atr.serve` /
//! `atr.service`, `ATR_ROLE=worker`) on `config.toml`, and a hub
//! (`dev.atr.hub` / `atr-hub.service`, `ATR_ROLE=hub`) on the `hub.toml`
//! beside it. `atr service install --role both` keeps the old single process.
//! Install, restart, upgrade and uninstall manage both, workers first and the
//! hub last, and never restart a worker that has work in flight
//! ([`crate::idle`]). Moving an existing single process to the pair is
//! [`crate::split`].

use crate::config::{default_atr_dir, expand_path, paths_eq, Config};
use crate::util::current_bin;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const LAUNCHD_LABEL: &str = "dev.atr.serve";
pub const HUB_LAUNCHD_LABEL: &str = "dev.atr.hub";
pub const SYSTEMD_UNIT: &str = "atr";
pub const HUB_SYSTEMD_UNIT: &str = "atr-hub";
/// The hub's config is always this file beside the worker's config.
pub const HUB_CONFIG_NAME: &str = "hub.toml";
const WORKER_CONFIG_NAME: &str = "config.toml";
const PLIST_TEMPLATE: &str = include_str!("../contrib/dev.atr.serve.plist");
const UNIT_TEMPLATE: &str = include_str!("../contrib/atr.service");
const SERVE_SH_TEMPLATE: &str = include_str!("../contrib/atr-serve.sh");

/// `ExitTimeOut` of both LaunchAgents (#288): the seconds launchd waits after
/// the SIGTERM of a stop before it sends SIGKILL. A plist without the key
/// gets launchd's own time (5 seconds on macOS 27.2.1), which can end
/// `atr serve` while it still stops its agent CLIs and releases the runner
/// lock. The value is [`LAUNCHD_EXIT_TIMEOUT_CAP_SECS`]: more is not applied.
pub const EXIT_TIMEOUT_SECS: u32 = LAUNCHD_EXIT_TIMEOUT_CAP_SECS;
/// The longest `ExitTimeOut` launchd applies. Measured on macOS 27.2.1 on
/// 2026-12-04 (the staging of #290): plists with 90 and with 120 both showed
/// `exit timeout = 60` in `launchctl print` and got SIGKILL 60 seconds after
/// the SIGTERM; 30 was applied as 30.
pub const LAUNCHD_EXIT_TIMEOUT_CAP_SECS: u32 = 60;
/// `ThrottleInterval` of both LaunchAgents (#288): the least seconds between
/// two starts of a service that keeps exiting.
pub const THROTTLE_INTERVAL_SECS: u32 = 10;

/// Where the runbook explains a headless Mac (no desktop session).
pub const HEADLESS_DOC: &str = "docs/runbooks/HUB-MIGRATION.md#headless-mac-over-ssh";

pub fn home_dir() -> PathBuf {
    expand_path("~")
}

pub fn plist_path() -> PathBuf {
    home_dir().join("Library/LaunchAgents/dev.atr.serve.plist")
}

pub fn unit_path() -> PathBuf {
    home_dir().join(".config/systemd/user/atr.service")
}

pub fn serve_sh_path() -> PathBuf {
    default_atr_dir().join("atr-serve.sh")
}

fn escape_sh_dq(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '"' | '$' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

pub fn render_serve_sh(bin: &Path) -> String {
    SERVE_SH_TEMPLATE.replace("__ATR_BIN__", &escape_sh_dq(&bin.display().to_string()))
}

pub fn render_plist(home: &Path, bin: &Path) -> String {
    render_plist_with(home, bin, LAUNCHD_LABEL, &default_config_file())
}

/// A single-process (`ATR_ROLE=both`) plist.
pub fn render_plist_with(home: &Path, bin: &Path, label: &str, config_path: &Path) -> String {
    render_plist_role(home, bin, label, config_path, Kind::Worker, "both")
}

/// The LaunchAgent for one service. `role` is what `atr serve` reads from
/// `ATR_ROLE` (`hub`, `worker` or `both`). The hub gets its own boot error
/// file so a hub that cannot start is not mixed with the worker.
pub fn render_plist_role(
    home: &Path,
    bin: &Path,
    label: &str,
    config_path: &Path,
    kind: Kind,
    role: &str,
) -> String {
    let bin_dir = bin.parent().unwrap_or(home);
    let text = PLIST_TEMPLATE
        .replace("__HOME__", &escape_xml(&home.display().to_string()))
        .replace(
            "__ATR_BIN_DIR__",
            &escape_xml(&bin_dir.display().to_string()),
        )
        .replace("__LABEL__", &escape_xml(label))
        .replace(
            "__ATR_CONFIG__",
            &escape_xml(&config_path.display().to_string()),
        )
        .replace("__ATR_ROLE__", &escape_xml(role));
    match kind {
        Kind::Worker => text,
        Kind::Hub => text.replace("Library/Logs/atr.boot.err", "Library/Logs/atr.hub.boot.err"),
    }
}

/// `Environment=` value: quoted, with systemd's `%` specifier escaped.
fn systemd_env(key: &str, value: &str) -> String {
    let v = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("Environment=\"{key}={v}\"")
}

/// The systemd user unit for one service.
pub fn render_unit(config_path: &Path, kind: Kind, role: &str) -> String {
    let env = format!(
        "{}\n{}\nExecStart=",
        systemd_env("ATR_CONFIG", &config_path.display().to_string()),
        systemd_env("ATR_ROLE", role),
    );
    let text = UNIT_TEMPLATE.replacen("ExecStart=", &env, 1);
    match kind {
        Kind::Worker => text,
        Kind::Hub => text.replacen(
            "Description=atr agent task runner",
            "Description=atr agent task runner (hub)",
            1,
        ),
    }
}

fn default_config_file() -> PathBuf {
    default_atr_dir().join(WORKER_CONFIG_NAME)
}

/// True when this config is `~/.config/atr/config.toml` and ATR_CONFIG is unset.
pub fn config_is_default_path(config_path: &Path) -> bool {
    if std::env::var("ATR_CONFIG")
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
    {
        let env = expand_path(&std::env::var("ATR_CONFIG").unwrap_or_default());
        if !paths_eq(&env, &default_config_file()) {
            return false;
        }
    }
    paths_eq(config_path, &default_config_file())
}

fn path_suffix(config_path: &Path) -> String {
    let canon = config_path
        .canonicalize()
        .unwrap_or_else(|_| config_path.to_path_buf());
    let hex = crate::util::sha256_hex(canon.to_string_lossy().as_bytes());
    format!(".{}", &hex[..8])
}

/// Derive a LaunchAgent label from a non-default config path so init cannot
/// clobber the user's `dev.atr.serve` job.
pub fn launchd_label_for(config_path: &Path) -> String {
    if config_is_default_path(config_path) {
        return LAUNCHD_LABEL.to_string();
    }
    format!("{LAUNCHD_LABEL}{}", path_suffix(config_path))
}

/// One of the two services of a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, clap::ValueEnum)]
pub enum Kind {
    /// Runs tasks: `dev.atr.serve` / `atr.service`.
    Worker,
    /// Assigns work, runs none: `dev.atr.hub` / `atr-hub.service`.
    Hub,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Worker => "worker",
            Kind::Hub => "hub",
        }
    }
}

/// What `atr service install` sets up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum InstallRole {
    /// Hub service plus worker service (the default).
    Split,
    /// One process that is hub and worker (the layout before the split).
    Both,
    /// Only the hub service, on the `hub.toml` beside the config.
    Hub,
    /// Only the worker service (a host whose hub is on another machine).
    Worker,
}

/// The two configs one host's services run on, and where their files live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub home: PathBuf,
    pub worker_cfg: PathBuf,
    pub hub_cfg: PathBuf,
    /// Label suffix shared by both services: empty for the default config.
    suffix: String,
    macos: bool,
}

/// True when `path` is named like a hub config (`hub.toml`).
pub fn is_hub_config_path(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()) == Some(HUB_CONFIG_NAME)
}

impl Pair {
    /// The pair `config_path` belongs to. Either file of the pair may be
    /// passed: `ATR_CONFIG=~/.config/atr/hub.toml atr service restart` manages
    /// the same two services as the default config does.
    pub fn for_config(config_path: &Path) -> Self {
        Self::at(&home_dir(), config_path, &default_config_file())
    }

    /// Test seam: explicit home and default config path, current platform.
    pub fn at(home: &Path, config_path: &Path, default_cfg: &Path) -> Self {
        let (worker_cfg, hub_cfg) = if is_hub_config_path(config_path) {
            (
                config_path.with_file_name(WORKER_CONFIG_NAME),
                config_path.to_path_buf(),
            )
        } else {
            (
                config_path.to_path_buf(),
                config_path.with_file_name(HUB_CONFIG_NAME),
            )
        };
        let suffix = if paths_eq(&worker_cfg, default_cfg) {
            String::new()
        } else {
            path_suffix(&worker_cfg)
        };
        Pair {
            home: home.to_path_buf(),
            worker_cfg,
            hub_cfg,
            suffix,
            macos: cfg!(target_os = "macos"),
        }
    }

    /// Test seam: render and name things as on the other platform.
    #[doc(hidden)]
    pub fn on_macos(mut self, macos: bool) -> Self {
        self.macos = macos;
        self
    }

    pub fn is_macos(&self) -> bool {
        self.macos
    }

    pub fn config(&self, kind: Kind) -> &Path {
        match kind {
            Kind::Worker => &self.worker_cfg,
            Kind::Hub => &self.hub_cfg,
        }
    }

    /// The launchd label, or the systemd unit name.
    pub fn name(&self, kind: Kind) -> String {
        match (self.macos, kind) {
            (true, Kind::Worker) => format!("{LAUNCHD_LABEL}{}", self.suffix),
            (true, Kind::Hub) => format!("{HUB_LAUNCHD_LABEL}{}", self.suffix),
            (false, Kind::Worker) => SYSTEMD_UNIT.to_string(),
            (false, Kind::Hub) => HUB_SYSTEMD_UNIT.to_string(),
        }
    }

    /// The plist or unit file.
    pub fn file(&self, kind: Kind) -> PathBuf {
        if self.macos {
            self.home
                .join("Library/LaunchAgents")
                .join(format!("{}.plist", self.name(kind)))
        } else {
            self.home
                .join(".config/systemd/user")
                .join(format!("{}.service", self.name(kind)))
        }
    }

    pub fn launcher(&self) -> PathBuf {
        self.home.join(".config/atr/atr-serve.sh")
    }

    fn render(&self, kind: Kind, role: &str, bin: &Path) -> String {
        if self.macos {
            render_plist_role(
                &self.home,
                bin,
                &self.name(kind),
                self.config(kind),
                kind,
                role,
            )
        } else {
            render_unit(self.config(kind), kind, role)
        }
    }

    /// What the installed service file says, if there is one.
    pub fn installed(&self, kind: Kind) -> Option<Installed> {
        let text = fs::read_to_string(self.file(kind)).ok()?;
        Some(parse_installed(&text))
    }

    /// The config the installed worker service really runs on (its
    /// `ATR_CONFIG`), else the pair's own.
    pub fn live_config(&self, kind: Kind) -> PathBuf {
        self.installed(kind)
            .and_then(|i| i.config)
            .unwrap_or_else(|| self.config(kind).to_path_buf())
    }
}

/// The text [`write_service`] would write.
pub(crate) fn render_for(pair: &Pair, kind: Kind, role: &str, bin: &Path) -> String {
    pair.render(kind, role, bin)
}

/// Write the shared launcher script of the pair.
pub(crate) fn write_launcher_for(pair: &Pair, bin: &Path) -> Result<PathBuf> {
    write_launcher_at(&pair.launcher(), bin)
}

/// `ATR_CONFIG` and `ATR_ROLE` of an installed service file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Installed {
    pub config: Option<PathBuf>,
    /// `hub`, `worker` or `both`. `None`: not set, which `atr serve` reads as `both`.
    pub role: Option<String>,
    /// A LaunchAgent's `StandardErrorPath`: the file launchd appends the
    /// service's stderr to. `None` for a systemd unit (the journal).
    pub stderr: Option<PathBuf>,
    /// True when the file is a LaunchAgent plist (it has a `Label` key), false
    /// for a systemd unit.
    pub launchd: bool,
    /// A LaunchAgent's `ExitTimeOut` in seconds. `None`: the key is not in
    /// the file (a plist written before #288) or is not a whole number.
    pub exit_timeout: Option<u32>,
    /// A LaunchAgent's `ThrottleInterval` in seconds. `None` as above.
    pub throttle_interval: Option<u32>,
}

impl Installed {
    /// The #288 keys this LaunchAgent plist does not have. Empty for a plist
    /// that has both and for a systemd unit. A key with another value than
    /// atr writes is the operator's own setting and is not listed.
    pub fn missing_launchd_keys(&self) -> Vec<&'static str> {
        if !self.launchd {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.exit_timeout.is_none() {
            out.push("ExitTimeOut");
        }
        if self.throttle_interval.is_none() {
            out.push("ThrottleInterval");
        }
        out
    }
}

/// Read `ATR_CONFIG` / `ATR_ROLE` out of a plist or a unit file.
pub fn parse_installed(text: &str) -> Installed {
    let plist = |key: &str| -> Option<String> {
        let at = text.find(&format!("<key>{key}</key>"))?;
        let rest = &text[at..];
        let open = rest.find("<string>")? + "<string>".len();
        let close = rest[open..].find("</string>")? + open;
        Some(unescape_xml(rest[open..close].trim()))
    };
    let unit = |key: &str| -> Option<String> {
        text.lines().find_map(|line| {
            let v = line.trim().strip_prefix("Environment=")?;
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .map(|s| {
                    s.replace("\\\"", "\"")
                        .replace("\\\\", "\\")
                        .replace("%%", "%")
                })
                .unwrap_or_else(|| v.to_string());
            v.strip_prefix(&format!("{key}=")).map(str::to_string)
        })
    };
    // A plist `<integer>` that is the value of `key`: the next element after
    // the key, so a key whose value is of another type reads as unset.
    let plist_int = |key: &str| -> Option<u32> {
        let tag = format!("<key>{key}</key>");
        let rest = text[text.find(&tag)? + tag.len()..].trim_start();
        let rest = rest.strip_prefix("<integer>")?;
        rest[..rest.find("</integer>")?].trim().parse().ok()
    };
    let get = |key: &str| plist(key).or_else(|| unit(key)).filter(|s| !s.is_empty());
    Installed {
        config: get("ATR_CONFIG").map(|s| expand_path(&s)),
        role: get("ATR_ROLE").map(|s| s.to_ascii_lowercase()),
        stderr: plist("StandardErrorPath")
            .filter(|s| !s.is_empty() && s != "/dev/null")
            .map(|s| expand_path(&s)),
        launchd: text.contains("<key>Label</key>"),
        exit_timeout: plist_int("ExitTimeOut"),
        throttle_interval: plist_int("ThrottleInterval"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallDecision {
    Install,
    Skip(String),
}

/// Init must not silently replace a loaded `dev.atr.serve` job, and must not
/// install a service for a non-default config/HOME unless `--force-service`.
pub fn decide_service_install(
    force: bool,
    config_is_default: bool,
    existing_loaded: bool,
    loaded_label: &str,
) -> Result<InstallDecision> {
    if existing_loaded && !force {
        bail!(
            "{loaded_label} is already loaded; pass --force-service to replace it, or --no-service to skip"
        );
    }
    if !config_is_default && !force {
        return Ok(InstallDecision::Skip(format!(
            "skipped user service (config is not {}); pass --force-service to install",
            default_config_file().display()
        )));
    }
    Ok(InstallDecision::Install)
}

/// Test seam: integration tests run on hosts where the real `dev.atr.serve`
/// may be loaded, and must not see it.
static IGNORE_HOST_SERVICE: AtomicBool = AtomicBool::new(false);

/// Make `service_loaded` answer false in this process. For tests.
#[doc(hidden)]
pub fn ignore_host_service() {
    IGNORE_HOST_SERVICE.store(true, Ordering::Relaxed);
}

pub fn service_loaded(label: &str) -> bool {
    if skip_load() || IGNORE_HOST_SERVICE.load(Ordering::Relaxed) {
        return false;
    }
    if cfg!(target_os = "macos") {
        let uid = users_uid();
        Command::new("launchctl")
            .args(["print", &format!("gui/{uid}/{label}")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        let unit = if label.is_empty() || label == LAUNCHD_LABEL {
            "atr"
        } else {
            label
        };
        Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", unit])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

pub fn write_launcher(bin: &Path) -> Result<PathBuf> {
    write_launcher_at(&serve_sh_path(), bin)
}

fn write_launcher_at(path: &Path, bin: &Path) -> Result<PathBuf> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, render_serve_sh(bin))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(path.to_path_buf())
}

fn skip_load() -> bool {
    matches!(
        std::env::var("ATR_INIT_SKIP_LOAD").as_deref(),
        Ok("1") | Ok("true")
    )
}

/// How services are loaded, stopped and probed. Production is [`SystemOps`]
/// (launchctl / systemctl); tests record the calls instead.
pub trait Ops {
    /// (Re)load `file` as `name` and start it.
    fn load(&self, name: &str, file: &Path) -> Result<()>;
    /// Stop and unload `name`. Never an error: it may not be loaded.
    fn stop(&self, name: &str);
    /// Restart a loaded service.
    fn kick(&self, name: &str) -> Result<()>;
    /// Is something listening on this `listen` address?
    fn up(&self, listen: &str) -> bool;
    /// Wait until `listen` answers, at most `max`. False when it never did.
    fn wait_up(&self, listen: &str, max: Duration) -> bool {
        let end = Instant::now() + max;
        loop {
            if self.up(listen) {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// launchctl on macOS, `systemctl --user` on Linux. `ATR_INIT_SKIP_LOAD=1`
/// turns every call into a no-op (files are still written by the caller).
pub struct SystemOps;

/// True when `$HOME` is the home the system has on record for this user.
/// A test process must never run like that (#229): everything atr keeps
/// under `~` would then be the user's live install. `tests/run-isolated.sh`
/// gives each test binary its own `HOME`, and the test suite checks this.
pub fn home_is_real() -> bool {
    passwd_home().is_some_and(|real| paths_eq(&home_dir(), &real))
}

/// The home directory the system has on record for this user, whatever
/// `$HOME` says.
fn passwd_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 16 * 1024];
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut out,
        )
    };
    if rc != 0 || out.is_null() || pwd.pw_dir.is_null() {
        return None;
    }
    let dir = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
    let dir = std::ffi::OsStr::from_bytes(dir.to_bytes());
    (!dir.is_empty()).then(|| PathBuf::from(dir))
}

/// launchd and systemd know services by name and by user, not by `$HOME`.
/// With `$HOME` pointed somewhere else (a test, a staging folder) the names
/// `dev.atr.serve`, `dev.atr.hub`, `atr` and `atr-hub` are still the user's
/// real, live services, and loading, stopping or restarting "ours" would hit
/// them. Refuse; a side install uses a non-default config, whose LaunchAgent
/// labels are its own.
pub(crate) fn foreign_home_refusal(
    name: &str,
    home: &Path,
    real_home: Option<&Path>,
) -> Option<String> {
    let real = real_home?;
    if paths_eq(home, real) {
        return None;
    }
    let live_name = [
        LAUNCHD_LABEL,
        HUB_LAUNCHD_LABEL,
        SYSTEMD_UNIT,
        HUB_SYSTEMD_UNIT,
    ]
    .contains(&name);
    live_name.then(|| {
        format!(
            "refusing to touch {name}: HOME is {} but this user's home is {}, so {name} is the live service of the real home. Set ATR_INIT_SKIP_LOAD=1 to write files only{}",
            home.display(),
            real.display(),
            if cfg!(target_os = "macos") {
                ", or pass a non-default --config: its services get their own labels"
            } else {
                ""
            }
        )
    })
}

fn foreign_home_guard(name: &str) -> Result<()> {
    match foreign_home_refusal(name, &home_dir(), passwd_home().as_deref()) {
        Some(why) => bail!(why),
        None => Ok(()),
    }
}

fn launchctl(args: &[&str]) -> Option<std::process::ExitStatus> {
    Command::new("launchctl")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()
}

fn systemctl(args: &[&str]) -> bool {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

impl Ops for SystemOps {
    fn load(&self, name: &str, file: &Path) -> Result<()> {
        if skip_load() {
            return Ok(());
        }
        foreign_home_guard(name)?;
        if cfg!(target_os = "macos") {
            let uid = users_uid();
            let target = format!("gui/{uid}/{name}");
            let _ = launchctl(&["bootout", &target]);
            // bootout returns before the job is gone; a bootstrap that races
            // it fails with "5: Input/output error".
            let end = Instant::now() + Duration::from_secs(10);
            while Instant::now() < end
                && launchctl(&["print", &target]).is_some_and(|s| s.success())
            {
                std::thread::sleep(Duration::from_millis(200));
            }
            // launchd can still be removing the job when `print` already
            // fails: a bootstrap straight after a bootout returned rc 5 on a
            // live Mini (2026-12-04) and worked a few seconds later.
            let domain = format!("gui/{uid}");
            let plist = file.display().to_string();
            let mut last = String::new();
            let mut loaded = false;
            for attempt in 0..3 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_secs(3));
                }
                // Captured: a first try that fails and a second that works
                // must not leave "Bootstrap failed" on the operator's screen.
                let out = Command::new("launchctl")
                    .args(["bootstrap", &domain, &plist])
                    .output()
                    .with_context(|| "launchctl bootstrap")?;
                if out.status.success() {
                    loaded = true;
                    break;
                }
                last = format!(
                    "{}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            if !loaded {
                bail!(
                    "launchctl bootstrap {domain} {plist} failed three times ({last}). The user must be logged in to the desktop for {domain} to exist; over SSH see {HEADLESS_DOC}"
                );
            }
            let _ = launchctl(&["enable", &target]);
            // RunAtLoad starts it; this only starts a job that is not running.
            let _ = launchctl(&["kickstart", &target]);
        } else {
            let _ = systemctl(&["daemon-reload"]);
            if !systemctl(&["enable", name]) {
                bail!("systemctl --user enable {name} failed");
            }
            if !systemctl(&["restart", name]) {
                bail!("systemctl --user restart {name} failed");
            }
        }
        Ok(())
    }

    fn stop(&self, name: &str) {
        if skip_load() {
            return;
        }
        if let Err(e) = foreign_home_guard(name) {
            eprintln!("{e:#}");
            return;
        }
        if cfg!(target_os = "macos") {
            let uid = users_uid();
            let _ = launchctl(&["bootout", &format!("gui/{uid}/{name}")]);
        } else {
            let _ = Command::new("systemctl")
                .args(["--user", "disable", "--now", name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }

    fn kick(&self, name: &str) -> Result<()> {
        if skip_load() {
            return Ok(());
        }
        foreign_home_guard(name)?;
        if cfg!(target_os = "macos") {
            let uid = users_uid();
            let st = Command::new("launchctl")
                .args(["kickstart", "-k", &format!("gui/{uid}/{name}")])
                .status()
                .with_context(|| "launchctl kickstart")?;
            if !st.success() {
                bail!("launchctl kickstart gui/{uid}/{name} failed ({st}); if it is not loaded, run `atr service install`");
            }
        } else if !systemctl(&["restart", name]) {
            bail!("systemctl --user restart {name} failed");
        }
        Ok(())
    }

    fn up(&self, listen: &str) -> bool {
        crate::idle::listening(listen)
    }

    fn wait_up(&self, listen: &str, max: Duration) -> bool {
        if skip_load() {
            return true;
        }
        let end = Instant::now() + max;
        loop {
            if self.up(listen) {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

/// `atr service install` options.
#[derive(Debug, Clone, Default)]
pub struct InstallOpts {
    /// `None`: the default for this host ([`default_role`]).
    pub role: Option<InstallRole>,
    pub legacy_label: Option<String>,
    /// Reload the worker even when it has work in flight.
    pub force: bool,
    /// Print what would change; change nothing.
    pub dry_run: bool,
}

/// What a bare `atr service install` sets up on this host, and why when it is
/// not the split.
pub fn default_role(pair: &Pair) -> (InstallRole, Option<String>) {
    let cfg = match crate::config::load_config(&pair.worker_cfg) {
        Ok(c) => c,
        Err(e) => {
            return (
                InstallRole::Both,
                Some(format!(
                    "{} does not load ({e:#}): installed one service (role both). Run `atr init`, then `atr service install` for the hub and worker pair.",
                    pair.worker_cfg.display()
                )),
            )
        }
    };
    let url = cfg.hub_report.hub_url.trim();
    if !pair.hub_cfg.exists() && !url.is_empty() && !url_is_local(url) {
        return (
            InstallRole::Worker,
            Some(format!(
                "this host reports to the hub at {url} ([hub_report]): installed the worker service only. `atr service install --role split` adds a hub on this host too."
            )),
        );
    }
    (InstallRole::Split, None)
}

/// True when `url` points at this machine (loopback).
pub fn url_is_local(url: &str) -> bool {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(authority),
    };
    let host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "::1" | "0.0.0.0"
    ) || host.starts_with("127.")
}

/// Old entry point: a bare install for the default config.
pub fn install(cfg: Option<&Config>, load: bool, legacy_label: Option<&str>) -> Result<String> {
    let _ = load;
    let opts = InstallOpts {
        legacy_label: legacy_label.map(str::to_string),
        ..Default::default()
    };
    install_cmd(cfg, &default_config_file(), &opts)
}

pub fn install_for_init(cfg: Option<&Config>, config_path: &Path, force: bool) -> Result<String> {
    let default = config_is_default_path(config_path);
    let label = launchd_label_for(config_path);
    let loaded_default = service_loaded(LAUNCHD_LABEL);
    let loaded_this = label != LAUNCHD_LABEL && service_loaded(&label);
    match decide_service_install(force, default, loaded_default || loaded_this, LAUNCHD_LABEL)? {
        InstallDecision::Skip(msg) => return Ok(msg),
        InstallDecision::Install => {}
    }
    install_cmd(cfg, config_path, &InstallOpts::default())
}

/// `atr service install`.
pub fn install_cmd(cfg: Option<&Config>, config_path: &Path, opts: &InstallOpts) -> Result<String> {
    let pair = Pair::for_config(config_path);
    let mut notes = Vec::new();
    if !opts.dry_run {
        if let Some(note) = stop_legacy_launchd(opts.legacy_label.as_deref())? {
            notes.push(note);
        }
    }
    notes.push(install_with_ops(&pair, opts, &current_bin(), &SystemOps)?);
    if !opts.dry_run {
        if pair.is_macos() {
            notes.push(format!(
                "Keychain: the services run in the desktop (Aqua) session. Run `atr serve` by hand over SSH and Cursor cannot read the login keychain; over SSH see {HEADLESS_DOC}"
            ));
        } else {
            notes.push("On a headless Linux host, run `sudo loginctl enable-linger \"$USER\"` so the services survive logout.".into());
        }
        if cfg.is_some_and(|c| c.log.path.as_os_str().is_empty()) {
            notes.push("set [log] path so `atr logs` works".into());
        }
    }
    Ok(notes.join("\n"))
}

/// Write one service file. The file it replaces is kept as `<file>.bak` when
/// it differs, so a hand-edited plist is never lost.
pub(crate) fn write_service(pair: &Pair, kind: Kind, role: &str, bin: &Path) -> Result<PathBuf> {
    let dest = pair.file(kind);
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir)?;
    }
    if pair.is_macos() {
        fs::create_dir_all(pair.home.join("Library/Logs/atr")).ok();
    }
    let text = pair.render(kind, role, bin);
    if let Ok(old) = fs::read_to_string(&dest) {
        if old != text {
            let mut bak = dest.clone().into_os_string();
            bak.push(".bak");
            fs::write(PathBuf::from(bak), old)
                .with_context(|| format!("keep a copy of {}", dest.display()))?;
        }
    }
    fs::write(&dest, text).with_context(|| format!("write {}", dest.display()))?;
    Ok(dest)
}

fn installed_line(pair: &Pair, kind: Kind, role: &str) -> String {
    format!(
        "installed {} {} ({}, ATR_ROLE={role}, config {})",
        if pair.is_macos() {
            "LaunchAgent"
        } else {
            "systemd user unit"
        },
        pair.file(kind).display(),
        pair.name(kind),
        pair.config(kind).display()
    )
}

/// How to go ahead anyway, for the commands that have `--force`.
pub(crate) const FORCE_HINT: &str = "or pass --force (interrupts it)";

/// Refuse when the worker has work in flight (running, queued or an open
/// session), unless `force`. `what` finishes "not <what>"; `escape` says how
/// to go ahead anyway.
pub(crate) fn worker_gate(
    pair: &Pair,
    ops: &dyn Ops,
    force: bool,
    what: &str,
    escape: &str,
) -> Result<()> {
    if force {
        return Ok(());
    }
    let cfg_path = pair.live_config(Kind::Worker);
    if !cfg_path.exists() {
        return Ok(());
    }
    let busy = crate::idle::check_with(&cfg_path, |listen| ops.up(listen)).with_context(|| {
        format!(
            "cannot tell whether the worker on {} is idle; not {what} ({escape})",
            cfg_path.display()
        )
    })?;
    if !busy.is_idle() {
        bail!(
            "worker is not idle: {}. Not {what}: a restart would interrupt it. Wait until `atr status` shows nothing running or queued, {escape}.",
            busy.text()
        );
    }
    Ok(())
}

/// The check `atr upgrade` and `atr rollback` run before they change the
/// binary: both end in a restart of the installed worker.
pub fn restart_gate(config_path: &Path, what: &str, escape: &str) -> Result<()> {
    if skip_load() {
        return Ok(());
    }
    let pair = Pair::for_config(config_path);
    if !pair.file(Kind::Worker).exists() {
        // No worker service to restart: nothing of ours can be interrupted.
        return Ok(());
    }
    worker_gate(&pair, &SystemOps, false, what, escape)
}

/// [`install_cmd`] with the platform calls injected.
pub fn install_with_ops(
    pair: &Pair,
    opts: &InstallOpts,
    bin: &Path,
    ops: &dyn Ops,
) -> Result<String> {
    let mut notes = Vec::new();
    let role = match opts.role {
        Some(r) => r,
        None => {
            let (role, why) = default_role(pair);
            notes.extend(why);
            role
        }
    };
    if role == InstallRole::Split {
        notes.push(crate::split::install(pair, opts, bin, ops)?);
        return Ok(notes.join("\n"));
    }
    let (kind, role_s) = match role {
        InstallRole::Both => (Kind::Worker, "both"),
        InstallRole::Worker => (Kind::Worker, "worker"),
        InstallRole::Hub => (Kind::Hub, "hub"),
        InstallRole::Split => unreachable!("handled above"),
    };
    if kind == Kind::Hub && !pair.hub_cfg.exists() {
        bail!(
            "no hub config at {}. `atr service install` (no --role) writes it from {} and installs both services.",
            pair.hub_cfg.display(),
            pair.worker_cfg.display()
        );
    }
    if opts.dry_run {
        notes.push(format!(
            "dry run: would write {} ({}, ATR_ROLE={role_s}, config {}) and load it",
            pair.file(kind).display(),
            pair.name(kind),
            pair.config(kind).display()
        ));
        return Ok(notes.join("\n"));
    }
    if kind == Kind::Worker {
        worker_gate(
            pair,
            ops,
            opts.force,
            "reloading the worker service",
            FORCE_HINT,
        )?;
    }
    write_launcher_for(pair, bin)?;
    let file = write_service(pair, kind, role_s, bin)?;
    ops.load(&pair.name(kind), &file)?;
    notes.push(installed_line(pair, kind, role_s));
    if role == InstallRole::Worker
        && !pair.file(Kind::Hub).exists()
        && crate::config::load_config(&pair.worker_cfg).is_ok_and(|c| c.hub.enabled)
    {
        notes.push(format!(
            "note: {} has [hub] enabled = true, but a worker service runs no hub and no hub service is installed on this host: nothing here claims intake labels. `atr service install` (no --role) sets up the hub service.",
            pair.worker_cfg.display()
        ));
    }
    if role == InstallRole::Both && pair.file(Kind::Hub).exists() {
        notes.push(format!(
            "{} is still installed; `atr service uninstall --only hub` removes it",
            pair.name(Kind::Hub)
        ));
    }
    Ok(notes.join("\n"))
}

pub fn uninstall() -> Result<String> {
    uninstall_for(&crate::config::default_config_path())
}

pub fn uninstall_for(config_path: &Path) -> Result<String> {
    uninstall_with_ops(&Pair::for_config(config_path), None, &SystemOps)
}

/// Stop and remove the worker and the hub service (or only one of them).
pub fn uninstall_with_ops(pair: &Pair, only: Option<Kind>, ops: &dyn Ops) -> Result<String> {
    let mut out = Vec::new();
    // Hub first: it follows the worker, never the other way round.
    for kind in [Kind::Hub, Kind::Worker] {
        if only.is_some_and(|k| k != kind) {
            continue;
        }
        let file = pair.file(kind);
        if kind == Kind::Hub && !file.exists() {
            continue;
        }
        ops.stop(&pair.name(kind));
        if file.exists() {
            fs::remove_file(&file)?;
        }
        out.push(if pair.is_macos() {
            format!("removed {}", pair.name(kind))
        } else {
            format!("removed {}.service", pair.name(kind))
        });
    }
    Ok(out.join("\n"))
}

pub const RESTART_SKIPPED_NOTE: &str = "atr service not installed; skipping restart (run the new binary manually or `atr service install`)";

/// Path of the worker's service definition for this platform.
pub fn service_file_path() -> PathBuf {
    service_file_path_for(&crate::config::default_config_path())
}

pub fn service_file_path_for(config_path: &Path) -> PathBuf {
    Pair::for_config(config_path).file(Kind::Worker)
}

/// Restart only when the service definition exists at `service_file`;
/// otherwise return a friendly note instead of a launchctl/systemctl error.
pub fn restart_with<F>(service_file: &Path, run: F) -> Result<String>
where
    F: FnOnce() -> Result<String>,
{
    if !service_file.exists() {
        return Ok(RESTART_SKIPPED_NOTE.to_string());
    }
    run()
}

/// `atr service restart` options.
#[derive(Debug, Clone, Copy, Default)]
pub struct RestartOpts {
    /// Restart only this service.
    pub only: Option<Kind>,
    /// Restart the worker even when it has work in flight.
    pub force: bool,
}

pub fn restart() -> Result<String> {
    restart_for(&crate::config::default_config_path())
}

pub fn restart_for(config_path: &Path) -> Result<String> {
    restart_cmd(config_path, RestartOpts::default())
}

/// The restart that ends `atr rollback` (#283): no idle check. The check ran
/// before anything was restored ([`restart_gate`]), and running it again
/// would open the state dbs that were just put back with this binary, the
/// newer one, which migrates them once more: the older atr would then start
/// on a db of a schema it does not know. And services whose db was replaced
/// under them must not be left running.
pub fn restart_after_rollback(config_path: &Path) -> Result<String> {
    restart_cmd(config_path, ROLLBACK_RESTART)
}

pub(crate) const ROLLBACK_RESTART: RestartOpts = RestartOpts {
    only: None,
    force: true,
};

/// `atr service restart`: the worker first, the hub last, and the worker only
/// when it is idle.
pub fn restart_cmd(config_path: &Path, opts: RestartOpts) -> Result<String> {
    if skip_load() {
        return Ok("service load skipped (ATR_INIT_SKIP_LOAD)".into());
    }
    restart_with_ops(&Pair::for_config(config_path), opts, &SystemOps)
}

/// The installed services a restart covers, in restart order: workers first,
/// the hub last.
pub fn restart_order(pair: &Pair, only: Option<Kind>) -> Vec<Kind> {
    [Kind::Worker, Kind::Hub]
        .into_iter()
        .filter(|k| only.is_none_or(|o| o == *k))
        .filter(|k| pair.file(*k).exists())
        .collect()
}

/// How long a restarted worker gets to answer before the hub is restarted.
const WORKER_UP_WAIT: Duration = Duration::from_secs(20);

/// [`restart_cmd`] with the platform calls injected.
pub fn restart_with_ops(pair: &Pair, opts: RestartOpts, ops: &dyn Ops) -> Result<String> {
    let order = restart_order(pair, opts.only);
    if order.is_empty() {
        return Ok(match opts.only {
            Some(k) if pair.file(Kind::Worker).exists() || pair.file(Kind::Hub).exists() => {
                format!(
                    "{} is not installed; nothing restarted (`atr service install`)",
                    pair.name(k)
                )
            }
            _ => RESTART_SKIPPED_NOTE.to_string(),
        });
    }
    if order.contains(&Kind::Worker) {
        // Checked before anything is touched: a busy worker holds the hub
        // restart back too, so the order (workers first) is never broken.
        worker_gate(pair, ops, opts.force, "restarting", FORCE_HINT)?;
    }
    let mut out = Vec::new();
    for kind in &order {
        let name = pair.name(*kind);
        ops.kick(&name)?;
        out.push(format!("restarted {name} ({})", kind.as_str()));
        if *kind == Kind::Worker && order.contains(&Kind::Hub) {
            let listen = crate::config::load_config(&pair.live_config(Kind::Worker))
                .map(|c| c.listen)
                .unwrap_or_default();
            if !listen.is_empty() && !ops.wait_up(&listen, WORKER_UP_WAIT) {
                out.push(format!(
                    "worker did not answer on {listen} within {}s; restarting the hub anyway (check `atr logs`)",
                    WORKER_UP_WAIT.as_secs()
                ));
            }
        }
    }
    Ok(out.join("\n"))
}

fn users_uid() -> u32 {
    unsafe { libc::getuid() }
}

/// Reverse-DNS LaunchAgent identifiers only. Rejects paths and the current labels.
pub fn valid_legacy_label(label: &str) -> bool {
    let label = label.trim();
    !label.is_empty()
        && label.len() <= 128
        && label != LAUNCHD_LABEL
        && label != HUB_LAUNCHD_LABEL
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Boot out `--legacy-label` if the caller passed one. Any old label works;
/// nothing in-tree hardcodes a previous product name.
pub fn stop_legacy_launchd(legacy_label: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = legacy_label else {
        return Ok(None);
    };
    let label = raw.trim();
    if label.is_empty() {
        return Ok(None);
    }
    if !valid_legacy_label(label) {
        bail!("invalid --legacy-label {label:?}: use the launchd identifier of an older product name, not a path and not {LAUNCHD_LABEL} or {HUB_LAUNCHD_LABEL}");
    }
    if !cfg!(target_os = "macos") {
        return Ok(Some(format!(
            "ignored --legacy-label {label} (LaunchAgents are macOS only)"
        )));
    }
    let uid = users_uid();
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("gui/{uid}/{label}")])
        .status();
    let old_plist = home_dir()
        .join("Library/LaunchAgents")
        .join(format!("{label}.plist"));
    if old_plist.exists() {
        fs::remove_file(&old_plist)
            .with_context(|| format!("remove leftover {}", old_plist.display()))?;
    }
    Ok(Some(format!("stopped leftover LaunchAgent {label}")))
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::Mutex;

    /// Records what an install or a restart asked the platform to do.
    #[derive(Default)]
    pub struct RecOps {
        pub calls: Mutex<Vec<String>>,
        /// `listen` addresses that answer.
        pub up: Mutex<Vec<String>>,
        /// A `load`/`kick` of a name containing this fails.
        pub fail: Mutex<Option<String>>,
    }

    impl RecOps {
        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        pub fn set_up(&self, listen: &str) {
            self.up.lock().unwrap().push(listen.to_string());
        }
        fn failing(&self, name: &str) -> bool {
            self.fail
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|f| name.contains(f))
        }
    }

    impl Ops for RecOps {
        fn load(&self, name: &str, _file: &Path) -> Result<()> {
            if self.failing(name) {
                bail!("load {name} failed (test)");
            }
            self.calls.lock().unwrap().push(format!("load {name}"));
            Ok(())
        }
        fn stop(&self, name: &str) {
            self.calls.lock().unwrap().push(format!("stop {name}"));
        }
        fn kick(&self, name: &str) -> Result<()> {
            if self.failing(name) {
                bail!("kick {name} failed (test)");
            }
            self.calls.lock().unwrap().push(format!("kick {name}"));
            Ok(())
        }
        fn up(&self, listen: &str) -> bool {
            self.up.lock().unwrap().iter().any(|l| l == listen)
        }
        fn wait_up(&self, _listen: &str, _max: Duration) -> bool {
            true
        }
    }

    /// A loadable config in `dir` (`config.toml`), listening on `listen`.
    pub fn write_cfg(dir: &Path, listen: &str, extra: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("p.md"), "p\n").unwrap();
        let cfg = dir.join("config.toml");
        fs::write(
            &cfg,
            format!(
                "listen = \"{listen}\"\nstate_db = \"{d}/data/state.db\"\nworktree_root = \"{d}/wt\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/p.md\"\n{extra}\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
                d = dir.display()
            ),
        )
        .unwrap();
        cfg
    }

    /// A pair under a temp home, with `config.toml` in `<home>/.config/atr`.
    pub fn pair_in(home: &Path, listen: &str, extra: &str) -> Pair {
        let dir = home.join(".config/atr");
        let cfg = write_cfg(&dir, listen, extra);
        Pair::at(home, &cfg, &cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn restart_skips_when_service_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("atr.service");
        let mut called = false;
        let msg = super::restart_with(&missing, || {
            called = true;
            Ok("restarted".into())
        })
        .unwrap();
        assert!(!called, "must not invoke systemctl/launchctl");
        assert_eq!(msg, super::RESTART_SKIPPED_NOTE);
    }

    #[test]
    fn restart_runs_when_service_file_present() {
        let dir = tempfile::tempdir().unwrap();
        let unit = dir.path().join("dev.atr.serve.plist");
        std::fs::write(&unit, "x").unwrap();
        let msg = super::restart_with(&unit, || Ok("restarted fake".into())).unwrap();
        assert_eq!(msg, "restarted fake");
    }

    #[test]
    fn restart_propagates_runner_error_when_installed() {
        let dir = tempfile::tempdir().unwrap();
        let unit = dir.path().join("atr.service");
        std::fs::write(&unit, "x").unwrap();
        let err = super::restart_with(&unit, || anyhow::bail!("boom")).unwrap_err();
        assert!(format!("{err:#}").contains("boom"));
    }

    #[test]
    fn plist_label_is_neutral() {
        assert!(PLIST_TEMPLATE.contains("<string>__LABEL__</string>"));
        assert!(PLIST_TEMPLATE.contains("__HOME__/.config/atr/atr-serve.sh"));
        assert!(PLIST_TEMPLATE.contains("/dev/null"));
    }

    #[test]
    fn legacy_label_accepts_any_reverse_dns() {
        assert!(valid_legacy_label("com.example.old-atr"));
        assert!(valid_legacy_label("dev.old.serve"));
        assert!(!valid_legacy_label(LAUNCHD_LABEL));
        assert!(!valid_legacy_label("../evil"));
        assert!(!valid_legacy_label("gui/501/x"));
        assert!(!valid_legacy_label(""));
        assert!(stop_legacy_launchd(None).unwrap().is_none());
        assert!(stop_legacy_launchd(Some("")).unwrap().is_none());
        assert!(stop_legacy_launchd(Some(LAUNCHD_LABEL)).is_err());
        assert!(stop_legacy_launchd(Some("../evil")).is_err());
        if !cfg!(target_os = "macos") {
            let note = stop_legacy_launchd(Some("com.example.old-atr"))
                .unwrap()
                .expect("linux notes that the flag is macOS-only");
            assert!(note.contains("com.example.old-atr"), "{note}");
            assert!(note.contains("macOS"), "{note}");
        }
    }

    /// `--legacy-label` deletes the plist it names, so it must never be
    /// pointed at either current service.
    #[test]
    fn legacy_label_refuses_both_current_labels() {
        assert!(!valid_legacy_label(HUB_LAUNCHD_LABEL));
        let err = stop_legacy_launchd(Some(HUB_LAUNCHD_LABEL))
            .unwrap_err()
            .to_string();
        assert!(err.contains("dev.atr.hub"), "{err}");
    }

    #[test]
    fn serve_sh_falls_back_to_atr() {
        assert!(SERVE_SH_TEMPLATE.contains("exec atr serve"));
        let rendered = render_serve_sh(Path::new("/opt/atr/bin/atr"));
        assert!(rendered.contains("/opt/atr/bin/atr"));
    }

    #[test]
    fn decide_service_install_refuses_loaded_job() {
        let err = decide_service_install(false, true, true, LAUNCHD_LABEL)
            .unwrap_err()
            .to_string();
        assert!(err.contains("already loaded"), "{err}");
        assert!(err.contains("--force-service"), "{err}");
        assert!(matches!(
            decide_service_install(true, true, true, LAUNCHD_LABEL).unwrap(),
            InstallDecision::Install
        ));
        match decide_service_install(false, false, false, LAUNCHD_LABEL).unwrap() {
            InstallDecision::Skip(msg) => {
                assert!(msg.contains("--force-service"), "{msg}");
                assert!(msg.contains("skipped"), "{msg}");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            decide_service_install(true, false, false, LAUNCHD_LABEL).unwrap(),
            InstallDecision::Install
        ));
    }

    #[test]
    fn non_default_config_gets_distinct_label() {
        let other = PathBuf::from("/tmp/atr-alt/config.toml");
        let label = launchd_label_for(&other);
        assert!(label.starts_with(LAUNCHD_LABEL), "{label}");
        assert_ne!(label, LAUNCHD_LABEL);
        assert_eq!(label, launchd_label_for(&other));
        let rendered = render_plist_with(
            Path::new("/Users/me"),
            Path::new("/opt/atr"),
            &label,
            &other,
        );
        assert!(
            rendered.contains(&format!("<string>{label}</string>")),
            "{rendered}"
        );
        assert!(rendered.contains("/tmp/atr-alt/config.toml"), "{rendered}");
    }

    fn mac_pair(home: &Path) -> Pair {
        let cfg = home.join(".config/atr/config.toml");
        Pair::at(home, &cfg, &cfg).on_macos(true)
    }

    /// #263: each LaunchAgent names its stderr file twice, as launchd's
    /// `StandardErrorPath` and as `ATR_BOOT_LOG` for the launcher that caps
    /// it. The two must be the same file, per service.
    #[test]
    fn plist_tells_the_launcher_which_file_its_stderr_goes_to() {
        let home = Path::new("/Users/me");
        let pair = mac_pair(home);
        for (kind, role, file) in [
            (Kind::Worker, "worker", "atr.boot.err"),
            (Kind::Hub, "hub", "atr.hub.boot.err"),
        ] {
            let text = pair.render(kind, role, Path::new("/opt/bin/atr"));
            let want = home.join("Library/Logs").join(file);
            assert_eq!(parse_installed(&text).stderr.as_deref(), Some(&*want));
            let env = format!(
                "<key>{}</key>\n        <string>{}</string>",
                crate::bootlog::ENV_PATH,
                want.display()
            );
            assert!(text.contains(&env), "{text}");
            assert_eq!(text.matches(&*want.to_string_lossy()).count(), 2, "{text}");
        }
        // A plist written before this key still names its stderr file.
        let old =
            "<key>StandardErrorPath</key>\n<string>/Users/me/Library/Logs/atr.boot.err</string>";
        assert_eq!(
            parse_installed(old).stderr.as_deref(),
            Some(Path::new("/Users/me/Library/Logs/atr.boot.err"))
        );
        // systemd sends stderr to the journal: no file, and no key.
        let unit = render_unit(&pair.worker_cfg, Kind::Worker, "worker");
        assert_eq!(parse_installed(&unit).stderr, None);
        assert!(!unit.contains(crate::bootlog::ENV_PATH), "{unit}");
        let null = "<key>StandardErrorPath</key><string>/dev/null</string>";
        assert_eq!(parse_installed(null).stderr, None);
    }

    /// The value of a top-level plist key as launchd's own tools read it.
    #[cfg(target_os = "macos")]
    fn plutil_raw(file: &Path, key: &str) -> String {
        let out = Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-"])
            .arg(file)
            .output()
            .unwrap();
        assert!(out.status.success(), "plutil {key}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// #288: both LaunchAgents say how long a stop may take and how fast a
    /// service that keeps exiting is started again.
    #[test]
    fn generated_plists_set_exit_timeout_60_and_throttle_interval_10() {
        assert_eq!((EXIT_TIMEOUT_SECS, THROTTLE_INTERVAL_SECS), (60, 10));
        let home = Path::new("/Users/me");
        let pair = mac_pair(home);
        for (kind, role) in [
            (Kind::Worker, "worker"),
            (Kind::Worker, "both"),
            (Kind::Hub, "hub"),
        ] {
            let text = pair.render(kind, role, Path::new("/opt/bin/atr"));
            assert!(
                text.contains("<key>ExitTimeOut</key>\n    <integer>60</integer>"),
                "{text}"
            );
            assert!(
                text.contains("<key>ThrottleInterval</key>\n    <integer>10</integer>"),
                "{text}"
            );
            assert_eq!(text.matches("<key>ExitTimeOut</key>").count(), 1, "{text}");
            assert_eq!(
                text.matches("<key>ThrottleInterval</key>").count(),
                1,
                "{text}"
            );
            let got = parse_installed(&text);
            assert!(got.launchd);
            assert_eq!(got.exit_timeout, Some(EXIT_TIMEOUT_SECS));
            // Never more than launchd applies: the number in the plist is
            // the time a stopping service really gets.
            assert!(got.exit_timeout <= Some(LAUNCHD_EXIT_TIMEOUT_CAP_SECS));
            assert_eq!(got.throttle_interval, Some(THROTTLE_INTERVAL_SECS));
            assert!(got.missing_launchd_keys().is_empty());
            // What was there before is still there.
            assert!(text.contains("<key>KeepAlive</key>\n    <true/>"), "{text}");
            assert!(text.contains("<key>RunAtLoad</key>\n    <true/>"), "{text}");
            assert!(text.contains("<string>Interactive</string>"), "{text}");
            assert_eq!(got.role.as_deref(), Some(role));

            // The file is a plist launchd's tools accept, and the two values
            // are top-level integers there. `plutil` reads a file; it does
            // not talk to launchd.
            #[cfg(target_os = "macos")]
            {
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("x.plist");
                fs::write(&file, &text).unwrap();
                let lint = Command::new("/usr/bin/plutil")
                    .arg("-lint")
                    .arg(&file)
                    .output()
                    .unwrap();
                assert!(lint.status.success(), "{lint:?}\n{text}");
                assert_eq!(plutil_raw(&file, "ExitTimeOut"), "60");
                assert_eq!(plutil_raw(&file, "ThrottleInterval"), "10");
                let kind_of = Command::new("/usr/bin/plutil")
                    .args(["-type", "ExitTimeOut"])
                    .arg(&file)
                    .output()
                    .unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&kind_of.stdout).trim(),
                    "integer",
                    "{kind_of:?}"
                );
            }
        }
    }

    /// #288: a plist written by an older atr has neither key, and the reader
    /// says which are missing. A unit file has no such keys to miss.
    #[test]
    fn a_plist_from_before_288_reads_as_missing_both_keys() {
        let pair = mac_pair(Path::new("/Users/me"));
        let new = pair.render(Kind::Worker, "worker", Path::new("/opt/bin/atr"));
        let cut = |text: &str, key: &str| -> String {
            let at = text.find(&format!("<key>{key}</key>")).unwrap();
            let end = at + text[at..].find("</integer>").unwrap() + "</integer>".len();
            format!("{}{}", &text[..at], &text[end..])
        };
        let no_throttle = cut(&new, "ThrottleInterval");
        let got = parse_installed(&no_throttle);
        assert_eq!(got.exit_timeout, Some(60));
        assert_eq!(got.throttle_interval, None);
        assert_eq!(got.missing_launchd_keys(), vec!["ThrottleInterval"]);

        let old = cut(&no_throttle, "ExitTimeOut");
        let got = parse_installed(&old);
        assert!(got.launchd);
        assert_eq!((got.exit_timeout, got.throttle_interval), (None, None));
        assert_eq!(
            got.missing_launchd_keys(),
            vec!["ExitTimeOut", "ThrottleInterval"]
        );
        // The rest of an old plist reads as before.
        assert_eq!(got.role.as_deref(), Some("worker"));
        assert_eq!(got.config.as_deref(), Some(pair.worker_cfg.as_path()));

        // A value the operator set by hand is read, not judged.
        let own = new.replace("<integer>60</integer>", "<integer> 120 </integer>");
        let got = parse_installed(&own);
        assert_eq!(got.exit_timeout, Some(120));
        assert!(got.missing_launchd_keys().is_empty());
        // A value of another type is not a number of seconds.
        let odd = new.replace("<integer>60</integer>", "<string>60</string>");
        assert_eq!(parse_installed(&odd).exit_timeout, None);
        // The key named only in a comment is not the key.
        let commented = old.replace(
            "<key>ProcessType</key>",
            "<!-- ExitTimeOut goes here -->\n    <key>ProcessType</key>",
        );
        assert_eq!(parse_installed(&commented).exit_timeout, None);

        let unit = render_unit(&pair.worker_cfg, Kind::Worker, "worker");
        let got = parse_installed(&unit);
        assert!(!got.launchd);
        assert!(got.missing_launchd_keys().is_empty());
    }

    /// Issue #231: `--role hub` writes label `dev.atr.hub` with `ATR_ROLE=hub`.
    #[test]
    fn hub_plist_has_the_hub_label_role_config_and_own_boot_file() {
        let home = Path::new("/Users/me");
        let pair = mac_pair(home);
        assert_eq!(pair.name(Kind::Hub), "dev.atr.hub");
        assert_eq!(pair.name(Kind::Worker), "dev.atr.serve");
        assert_eq!(
            pair.file(Kind::Hub),
            home.join("Library/LaunchAgents/dev.atr.hub.plist")
        );
        assert_eq!(pair.hub_cfg, home.join(".config/atr/hub.toml"));

        let hub = pair.render(Kind::Hub, "hub", Path::new("/opt/bin/atr"));
        let got = parse_installed(&hub);
        assert_eq!(got.role.as_deref(), Some("hub"));
        assert_eq!(got.config.as_deref(), Some(pair.hub_cfg.as_path()));
        assert!(hub.contains("<string>dev.atr.hub</string>"), "{hub}");
        assert!(hub.contains("Library/Logs/atr.hub.boot.err"), "{hub}");
        assert!(hub.contains("<string>Aqua</string>"), "{hub}");
        assert!(!hub.contains("__"), "placeholder left: {hub}");

        let worker = pair.render(Kind::Worker, "worker", Path::new("/opt/bin/atr"));
        let got = parse_installed(&worker);
        assert_eq!(got.role.as_deref(), Some("worker"));
        assert_eq!(got.config.as_deref(), Some(pair.worker_cfg.as_path()));
        assert!(
            worker.contains("<string>dev.atr.serve</string>"),
            "{worker}"
        );
        assert!(worker.contains("Library/Logs/atr.boot.err"), "{worker}");
        assert!(!worker.contains("atr.hub.boot.err"), "{worker}");
    }

    #[test]
    fn systemd_units_carry_role_and_config() {
        let home = Path::new("/home/me");
        let cfg = home.join(".config/atr/config.toml");
        let pair = Pair::at(home, &cfg, &cfg).on_macos(false);
        assert_eq!(pair.name(Kind::Hub), "atr-hub");
        assert_eq!(
            pair.file(Kind::Hub),
            home.join(".config/systemd/user/atr-hub.service")
        );
        assert_eq!(
            pair.file(Kind::Worker),
            home.join(".config/systemd/user/atr.service")
        );
        let hub = pair.render(Kind::Hub, "hub", Path::new("/usr/bin/atr"));
        assert!(hub.contains("Environment=\"ATR_ROLE=hub\""), "{hub}");
        assert!(hub.contains("(hub)"), "{hub}");
        assert!(
            hub.contains("ExecStart=%h/.config/atr/atr-serve.sh"),
            "{hub}"
        );
        let got = parse_installed(&hub);
        assert_eq!(got.role.as_deref(), Some("hub"));
        assert_eq!(got.config.as_deref(), Some(pair.hub_cfg.as_path()));

        // A path with a space, a quote and a percent sign survives the unit.
        let odd = Path::new("/home/me/my \"atr\" 100%/config.toml");
        let unit = render_unit(odd, Kind::Worker, "worker");
        assert_eq!(parse_installed(&unit).config.as_deref(), Some(odd));
        assert_eq!(parse_installed(&unit).role.as_deref(), Some("worker"));
    }

    #[test]
    fn a_plist_without_a_role_reads_as_unset() {
        let old = "<dict><key>EnvironmentVariables</key><dict><key>ATR_CONFIG</key>\n<string>/a/b &amp; c/config.toml</string></dict></dict>";
        let got = parse_installed(old);
        assert_eq!(got.role, None);
        assert_eq!(
            got.config.as_deref(),
            Some(Path::new("/a/b & c/config.toml"))
        );
        assert_eq!(
            parse_installed("[Service]\nExecStart=x\n"),
            Installed::default()
        );
    }

    /// Either file of the pair names the same two services, so
    /// `ATR_CONFIG=hub.toml atr upgrade` restarts both.
    #[test]
    fn pair_is_the_same_from_either_config() {
        let home = Path::new("/Users/me");
        let default = home.join(".config/atr/config.toml");
        let a = Pair::at(home, &default, &default).on_macos(true);
        let b = Pair::at(home, &home.join(".config/atr/hub.toml"), &default).on_macos(true);
        assert_eq!(a, b);

        // A side config gets its own pair of labels, never the default ones.
        let side = Pair::at(home, Path::new("/tmp/atr-side/config.toml"), &default).on_macos(true);
        let w = side.name(Kind::Worker);
        let h = side.name(Kind::Hub);
        assert!(
            w.starts_with("dev.atr.serve.") && w.len() == "dev.atr.serve.".len() + 8,
            "{w}"
        );
        assert_eq!(h, w.replace("dev.atr.serve", "dev.atr.hub"));
        assert_eq!(side.hub_cfg, Path::new("/tmp/atr-side/hub.toml"));
    }

    /// A temp `$HOME` (tests, staging) must never reach the live services:
    /// launchd and systemd know them by name, not by home.
    #[test]
    fn a_foreign_home_cannot_touch_the_live_service_names() {
        let real = Path::new("/Users/tom");
        let temp = Path::new("/tmp/atr-stage");
        for name in ["dev.atr.serve", "dev.atr.hub", "atr", "atr-hub"] {
            let why = foreign_home_refusal(name, temp, Some(real)).expect(name);
            assert!(why.contains("refusing to touch"), "{why}");
            assert!(
                why.contains("/Users/tom") && why.contains("/tmp/atr-stage"),
                "{why}"
            );
            assert!(
                foreign_home_refusal(name, real, Some(real)).is_none(),
                "{name}"
            );
            // No passwd entry to compare with: do not block.
            assert!(foreign_home_refusal(name, temp, None).is_none(), "{name}");
        }
        // A side install has its own labels and stays possible.
        for name in ["dev.atr.serve.1a2b3c4d", "dev.atr.hub.1a2b3c4d"] {
            assert!(
                foreign_home_refusal(name, temp, Some(real)).is_none(),
                "{name}"
            );
        }
        // The lookup itself works for the user running the tests, and the
        // guard is live in whichever home this test run has (the suite is
        // meant to run with HOME on a temp folder; CI uses the real one).
        let real = passwd_home().expect("passwd home");
        assert!(real.is_absolute());
        let foreign = !paths_eq(&home_dir(), &real);
        assert_eq!(foreign_home_guard(LAUNCHD_LABEL).is_err(), foreign);
        assert_eq!(foreign_home_guard(HUB_LAUNCHD_LABEL).is_err(), foreign);
        assert!(foreign_home_guard("dev.atr.hub.1a2b3c4d").is_ok());
    }

    #[test]
    fn url_is_local_reads_the_host() {
        for u in [
            "http://127.0.0.1:7421",
            "http://localhost:7421/",
            "http://[::1]:7421",
            "127.0.0.1:7421",
        ] {
            assert!(url_is_local(u), "{u}");
        }
        for u in [
            "https://mini.example.ts.net",
            "https://mini.example.ts.net:8443/x",
            "http://10.0.0.5:7421",
            "http://127.example.com.evil.net@mini.ts.net",
        ] {
            assert!(!url_is_local(u), "{u}");
        }
    }

    fn touch_services(pair: &Pair, kinds: &[Kind]) {
        for k in kinds {
            let f = pair.file(*k);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(&f, pair.render(*k, k.as_str(), Path::new("/opt/atr"))).unwrap();
        }
    }

    fn add_task(pair: &Pair, key: &str, status: &str) {
        let cfg = crate::config::load_config(&pair.worker_cfg).unwrap();
        let db = crate::db::Db::open(&cfg.state_db).unwrap();
        db.upsert_task(key, "/repo", None).unwrap();
        db.set_status(key, status).unwrap();
    }

    /// Issue #231: restart the worker first and the hub last.
    #[test]
    fn restart_is_worker_first_hub_last() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47420", "");
        touch_services(&pair, &[Kind::Hub, Kind::Worker]);
        let ops = RecOps::default();
        let out = restart_with_ops(&pair, RestartOpts::default(), &ops).unwrap();
        assert_eq!(
            ops.calls(),
            vec![
                format!("kick {}", pair.name(Kind::Worker)),
                format!("kick {}", pair.name(Kind::Hub))
            ]
        );
        let (w, h) = (out.find("(worker)").unwrap(), out.find("(hub)").unwrap());
        assert!(w < h, "{out}");
    }

    #[test]
    fn restart_covers_only_what_is_installed() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47421", "");
        let ops = RecOps::default();
        assert_eq!(
            restart_with_ops(&pair, RestartOpts::default(), &ops).unwrap(),
            RESTART_SKIPPED_NOTE
        );
        touch_services(&pair, &[Kind::Worker]);
        restart_with_ops(&pair, RestartOpts::default(), &ops).unwrap();
        assert_eq!(
            ops.calls(),
            vec![format!("kick {}", pair.name(Kind::Worker))]
        );
        let out = restart_with_ops(
            &pair,
            RestartOpts {
                only: Some(Kind::Hub),
                force: false,
            },
            &ops,
        )
        .unwrap();
        assert!(out.contains("not installed"), "{out}");
        assert_eq!(ops.calls().len(), 1, "no hub to restart");
    }

    /// The v0.1.75 rollout restarted a worker with a queued task, which then
    /// started. Running, queued and open-session work all hold a restart, and
    /// they hold the hub's too so the order is kept.
    #[test]
    fn restart_refuses_while_the_worker_has_work_and_touches_nothing() {
        for status in ["running", "queued"] {
            let home = tempfile::tempdir().unwrap();
            let pair = pair_in(home.path(), "127.0.0.1:47422", "");
            touch_services(&pair, &[Kind::Hub, Kind::Worker]);
            add_task(&pair, "nixer-app-12", status);
            let ops = RecOps::default();
            ops.set_up("127.0.0.1:47422");
            let err = restart_with_ops(&pair, RestartOpts::default(), &ops)
                .unwrap_err()
                .to_string();
            assert!(err.contains("not idle"), "{err}");
            assert!(err.contains(status), "{err}");
            assert!(err.contains("nixer-app-12"), "{err}");
            assert!(ops.calls().is_empty(), "{status}: {:?}", ops.calls());

            // The hub alone is always safe to restart: it runs no tasks.
            let out = restart_with_ops(
                &pair,
                RestartOpts {
                    only: Some(Kind::Hub),
                    force: false,
                },
                &ops,
            )
            .unwrap();
            assert!(out.contains("(hub)"), "{out}");
            assert_eq!(ops.calls(), vec![format!("kick {}", pair.name(Kind::Hub))]);

            // --force is the operator's explicit choice.
            restart_with_ops(
                &pair,
                RestartOpts {
                    only: None,
                    force: true,
                },
                &ops,
            )
            .unwrap();
            assert_eq!(ops.calls().len(), 3);
        }
    }

    /// #283: `atr rollback` puts back a state db of an older schema and
    /// then restarts. The idle check opens the db with the running binary,
    /// which migrated it again, so the older atr started on a newer db. The
    /// restart after a rollback opens nothing.
    #[test]
    fn restart_after_rollback_does_not_open_the_restored_state_db() {
        use crate::db::schema::{migration_backup_path, schema_version_of};
        use crate::db::{Db, Newer, CURRENT_SCHEMA_VERSION};
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47426", "");
        touch_services(&pair, &[Kind::Hub, Kind::Worker]);
        let db = crate::config::load_config(&pair.worker_cfg)
            .unwrap()
            .state_db;
        let older = CURRENT_SCHEMA_VERSION - 1;
        drop(Db::open_as_schema(&db, older, Newer::Refuse).unwrap());

        let ops = RecOps::default();
        restart_with_ops(&pair, ROLLBACK_RESTART, &ops).unwrap();
        assert_eq!(
            ops.calls(),
            vec![
                format!("kick {}", pair.name(Kind::Worker)),
                format!("kick {}", pair.name(Kind::Hub))
            ]
        );
        assert_eq!(schema_version_of(&db).unwrap(), Some(older));
        assert!(!migration_backup_path(&db, older).exists());

        // What a plain restart does to the same db: its idle check opens it.
        restart_with_ops(&pair, RestartOpts::default(), &ops).unwrap();
        assert_eq!(
            schema_version_of(&db).unwrap(),
            Some(CURRENT_SCHEMA_VERSION)
        );
    }

    #[test]
    fn restart_gate_reads_the_config_the_installed_worker_runs_on() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47423", "");
        // The installed worker points at another config, which is busy.
        let other = write_cfg(&home.path().join("other"), "127.0.0.1:47424", "");
        let f = pair.file(Kind::Worker);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(
            &f,
            render_plist_role(
                home.path(),
                Path::new("/opt/atr"),
                "dev.atr.serve",
                &other,
                Kind::Worker,
                "worker",
            ),
        )
        .unwrap();
        assert_eq!(pair.live_config(Kind::Worker), other);
        let db = crate::db::Db::open(&home.path().join("other/data/state.db")).unwrap();
        db.upsert_task("busy-1", "/repo", None).unwrap();
        db.set_status("busy-1", "running").unwrap();
        let ops = RecOps::default();
        ops.set_up("127.0.0.1:47424");
        let err = restart_with_ops(&pair, RestartOpts::default(), &ops)
            .unwrap_err()
            .to_string();
        assert!(err.contains("busy-1"), "{err}");
    }

    #[test]
    fn install_role_hub_and_worker_write_one_service_each() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47425", "");
        let ops = RecOps::default();
        let bin = Path::new("/opt/atr/bin/atr");

        // No hub.toml yet: --role hub says how to get one.
        let err = install_with_ops(
            &pair,
            &InstallOpts {
                role: Some(InstallRole::Hub),
                ..Default::default()
            },
            bin,
            &ops,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no hub config"), "{err}");

        fs::copy(&pair.worker_cfg, &pair.hub_cfg).unwrap();
        let out = install_with_ops(
            &pair,
            &InstallOpts {
                role: Some(InstallRole::Hub),
                ..Default::default()
            },
            bin,
            &ops,
        )
        .unwrap();
        assert!(out.contains("ATR_ROLE=hub"), "{out}");
        let hub = pair.installed(Kind::Hub).unwrap();
        assert_eq!(hub.role.as_deref(), Some("hub"));
        assert_eq!(hub.config.as_deref(), Some(pair.hub_cfg.as_path()));
        assert!(
            !pair.file(Kind::Worker).exists(),
            "--role hub wrote a worker"
        );

        install_with_ops(
            &pair,
            &InstallOpts {
                role: Some(InstallRole::Worker),
                ..Default::default()
            },
            bin,
            &ops,
        )
        .unwrap();
        assert_eq!(
            pair.installed(Kind::Worker).unwrap().role.as_deref(),
            Some("worker")
        );
        assert_eq!(
            ops.calls(),
            vec![
                format!("load {}", pair.name(Kind::Hub)),
                format!("load {}", pair.name(Kind::Worker))
            ]
        );
        assert!(fs::read_to_string(pair.launcher())
            .unwrap()
            .contains("/opt/atr/bin/atr"));
    }

    /// A single process is still there, but only when asked for.
    #[test]
    fn role_both_is_explicit_and_keeps_a_changed_file() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47426", "");
        let f = pair.file(Kind::Worker);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, "hand made, with an extra env var\n").unwrap();
        let ops = RecOps::default();
        let out = install_with_ops(
            &pair,
            &InstallOpts {
                role: Some(InstallRole::Both),
                ..Default::default()
            },
            Path::new("/opt/atr"),
            &ops,
        )
        .unwrap();
        assert!(out.contains("ATR_ROLE=both"), "{out}");
        assert_eq!(
            pair.installed(Kind::Worker).unwrap().role.as_deref(),
            Some("both")
        );
        assert!(!pair.file(Kind::Hub).exists());
        let mut bak = f.clone().into_os_string();
        bak.push(".bak");
        assert_eq!(
            fs::read_to_string(PathBuf::from(bak)).unwrap(),
            "hand made, with an extra env var\n"
        );
    }

    /// `--role worker` on a config that is a hub would leave nothing claiming
    /// intake labels. It is the operator's call; it must not be silent.
    #[test]
    fn role_worker_on_a_hub_config_says_no_hub_will_run() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(
            home.path(),
            "127.0.0.1:47432",
            "[hub]\nenabled = true\n[[worker]]\nname = \"mini\"\nlocal = true\n",
        );
        let opts = InstallOpts {
            role: Some(InstallRole::Worker),
            ..Default::default()
        };
        let out =
            install_with_ops(&pair, &opts, Path::new("/opt/atr"), &RecOps::default()).unwrap();
        assert!(out.contains("nothing here claims intake labels"), "{out}");

        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47433", "");
        let out =
            install_with_ops(&pair, &opts, Path::new("/opt/atr"), &RecOps::default()).unwrap();
        assert!(!out.contains("claims intake"), "{out}");
    }

    #[test]
    fn install_refuses_to_reload_a_busy_worker() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47427", "");
        add_task(&pair, "queued-1", "queued");
        let ops = RecOps::default();
        ops.set_up("127.0.0.1:47427");
        let opts = InstallOpts {
            role: Some(InstallRole::Worker),
            ..Default::default()
        };
        let err = install_with_ops(&pair, &opts, Path::new("/opt/atr"), &ops)
            .unwrap_err()
            .to_string();
        assert!(err.contains("queued-1") && err.contains("--force"), "{err}");
        assert!(!pair.file(Kind::Worker).exists(), "wrote a file while busy");
        assert!(ops.calls().is_empty());
    }

    /// A worker of a hub on another machine does not grow a hub of its own.
    #[test]
    fn default_role_is_split_except_for_a_remote_hubs_worker() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47428", "");
        assert_eq!(default_role(&pair), (InstallRole::Split, None));

        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(
            home.path(),
            "127.0.0.1:47429",
            "[hub_report]\nhub_url = \"https://mini.example.ts.net:8443\"\nworker = \"m1\"\n",
        );
        let (role, why) = default_role(&pair);
        assert_eq!(role, InstallRole::Worker);
        assert!(why.unwrap().contains("mini.example.ts.net"));

        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(
            home.path(),
            "127.0.0.1:47430",
            "[hub_report]\nhub_url = \"http://127.0.0.1:7421\"\nworker = \"mini\"\n",
        );
        assert_eq!(default_role(&pair).0, InstallRole::Split);

        // No config at all: one service, and the note says what to do next.
        let home = tempfile::tempdir().unwrap();
        let missing = home.path().join(".config/atr/config.toml");
        let pair = Pair::at(home.path(), &missing, &missing);
        let (role, why) = default_role(&pair);
        assert_eq!(role, InstallRole::Both);
        assert!(why.unwrap().contains("atr init"));
    }

    #[test]
    fn uninstall_removes_both_services_hub_first() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47431", "");
        touch_services(&pair, &[Kind::Hub, Kind::Worker]);
        let ops = RecOps::default();
        let out = uninstall_with_ops(&pair, None, &ops).unwrap();
        assert!(!pair.file(Kind::Hub).exists() && !pair.file(Kind::Worker).exists());
        assert_eq!(
            ops.calls(),
            vec![
                format!("stop {}", pair.name(Kind::Hub)),
                format!("stop {}", pair.name(Kind::Worker))
            ]
        );
        assert_eq!(out.lines().count(), 2, "{out}");

        touch_services(&pair, &[Kind::Hub, Kind::Worker]);
        uninstall_with_ops(&pair, Some(Kind::Hub), &ops).unwrap();
        assert!(!pair.file(Kind::Hub).exists() && pair.file(Kind::Worker).exists());
    }
}
