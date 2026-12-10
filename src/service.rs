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

/// The line of the plist template `ANDROID_HOME` goes in front of.
const PLIST_PATH_KEY: &str = "        <key>PATH</key>\n";

/// `text` (a rendered plist, or a unit when `macos` is false) with
/// `ANDROID_HOME` set to `sdk` in the service's environment (#307). The
/// templates do not carry the key: a host without an Android SDK gets none.
pub fn with_android_home(text: &str, macos: bool, sdk: &Path) -> String {
    let sdk = sdk.display().to_string();
    if macos {
        let entry = format!(
            "        <key>ANDROID_HOME</key>\n        <string>{}</string>\n{PLIST_PATH_KEY}",
            escape_xml(&sdk)
        );
        text.replacen(PLIST_PATH_KEY, &entry, 1)
    } else {
        let entry = format!("{}\nExecStart=", systemd_env("ANDROID_HOME", &sdk));
        text.replacen("ExecStart=", &entry, 1)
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
        let android_home = self.android_home(self.installed(kind).as_ref());
        self.render_on(kind, role, bin, self.config(kind), android_home.as_deref())
    }

    /// The `ANDROID_HOME` a service file of this pair is written with: the
    /// one the installed file `was` already names (an operator whose SDK is
    /// somewhere else set it by hand, and a rewrite must not lose it), else
    /// [`Pair::default_sdk`].
    fn android_home(&self, was: Option<&Installed>) -> Option<PathBuf> {
        was.and_then(|i| i.sdk_vars[0].clone())
            .or_else(|| self.default_sdk())
    }

    /// [`Pair::render`] for a service that runs on `config` with
    /// `android_home` as its `ANDROID_HOME`: what the installed file names,
    /// which `atr service upgrade` keeps.
    fn render_on(
        &self,
        kind: Kind,
        role: &str,
        bin: &Path,
        config: &Path,
        android_home: Option<&Path>,
    ) -> String {
        let text = if self.macos {
            render_plist_role(&self.home, bin, &self.name(kind), config, kind, role)
        } else {
            render_unit(config, kind, role)
        };
        match android_home {
            Some(sdk) => with_android_home(&text, self.macos, sdk),
            None => text,
        }
    }

    /// The Android SDK at the default location of this home
    /// ([`crate::hostcaps::default_sdk_dir`]), when that folder is there.
    /// A service file gets it as `ANDROID_HOME` (#307): launchd and systemd
    /// start a service without the variables of a login shell, so an agent
    /// CLI that atr starts (and the build tools under it) would not find the
    /// SDK that every terminal on the host finds.
    pub fn default_sdk(&self) -> Option<PathBuf> {
        Some(crate::hostcaps::default_sdk_dir(&self.home, self.macos)).filter(|d| d.is_dir())
    }

    /// True when the installed LaunchAgent of `kind` loads only in the
    /// desktop (Aqua) session: after a reboot it starts when the user logs
    /// in at the desktop, and not before (#289). False for a systemd unit
    /// and without a file.
    pub fn aqua_only(&self, kind: Kind) -> bool {
        fs::read_to_string(self.file(kind)).is_ok_and(|text| {
            let types = limit_load_session_types(&text);
            !types.is_empty() && types.iter().all(|t| t == "Aqua")
        })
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
    /// `PATH` of the service's environment, as written in the file (a unit
    /// may spell the home folder `%h`).
    pub path: Option<String>,
    /// `ANDROID_HOME` and `ANDROID_SDK_ROOT` of the service's environment
    /// ([`crate::hostcaps::SDK_VARS`], in that order).
    pub sdk_vars: [Option<PathBuf>; 2],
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
        path: get("PATH"),
        sdk_vars: crate::hostcaps::SDK_VARS.map(|var| get(var).map(|s| expand_path(&s))),
    }
}

/// The session types a LaunchAgent plist is limited to
/// (`LimitLoadToSessionType`: one string, or an array of strings). Empty when
/// the key is not there: launchd then loads the agent in every session type.
pub fn limit_load_session_types(text: &str) -> Vec<String> {
    let key = "<key>LimitLoadToSessionType</key>";
    let Some(at) = text.find(key) else {
        return Vec::new();
    };
    let rest = text[at + key.len()..].trim_start();
    let strings = |mut s: &str| -> Vec<String> {
        let mut out = Vec::new();
        while let Some(open) = s.find("<string>") {
            let from = open + "<string>".len();
            let Some(len) = s[from..].find("</string>") else {
                break;
            };
            out.push(unescape_xml(s[from..from + len].trim()));
            s = &s[from + len..];
        }
        out
    };
    if let Some(body) = rest.strip_prefix("<array>") {
        return strings(&body[..body.find("</array>").unwrap_or(body.len())]);
    }
    if rest.starts_with("<string>") {
        return strings(rest).into_iter().take(1).collect();
    }
    Vec::new()
}

/// macOS automatic login: the user the login window logs in by itself after
/// a boot (`autoLoginUser`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoLogin {
    /// On, for this user.
    User(String),
    /// Not set: after a boot nobody is logged in until someone does it.
    Off,
    /// Could not be read, and why.
    Unknown(String),
}

/// The command that shows whether automatic login is on. It prints the user
/// name, or an error and exit 1 when the key is not set.
pub const AUTO_LOGIN_CHECK: &str =
    "defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser";

/// Read the answer of [`AUTO_LOGIN_CHECK`]. A missing key is "off"; macOS
/// words that error as `… does not exist` or `Could not find key …`.
pub fn auto_login_from(ok: bool, stdout: &str, stderr: &str) -> AutoLogin {
    if ok {
        let name = stdout.trim();
        return if name.is_empty() {
            AutoLogin::Off
        } else {
            AutoLogin::User(name.to_string())
        };
    }
    let err = stderr.trim();
    if err.contains("does not exist") || err.contains("Could not find") {
        return AutoLogin::Off;
    }
    AutoLogin::Unknown(match err.lines().next() {
        Some(line) if !line.trim().is_empty() => line.trim().to_string(),
        _ => "`defaults read` failed".to_string(),
    })
}

/// Run [`AUTO_LOGIN_CHECK`]. Reads a preference file; asks launchd nothing.
/// `defaults` is run by name, as `launchctl` is, and by its path when PATH
/// does not have it.
pub fn auto_login() -> AutoLogin {
    match read_auto_login(Path::new("defaults")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            auto_login_with(Path::new("/usr/bin/defaults"))
        }
        other => auto_login_answer(other),
    }
}

/// [`auto_login`] with `defaults` as the program to run. The tests pass a
/// stand-in that answers as a Mac with automatic login on, off, or for
/// another user would, so each answer goes through the real spawn and the
/// real reading of the output.
pub fn auto_login_with(defaults: &Path) -> AutoLogin {
    auto_login_answer(read_auto_login(defaults))
}

fn read_auto_login(defaults: &Path) -> std::io::Result<AutoLogin> {
    let out = crate::util::retry_exec_busy(|| {
        Command::new(defaults)
            .args([
                "read",
                "/Library/Preferences/com.apple.loginwindow",
                "autoLoginUser",
            ])
            .stdin(Stdio::null())
            .output()
    })?;
    Ok(auto_login_from(
        out.status.success(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    ))
}

fn auto_login_answer(read: std::io::Result<AutoLogin>) -> AutoLogin {
    read.unwrap_or_else(|e| AutoLogin::Unknown(format!("cannot run `defaults`: {e}")))
}

/// This user's login name: the system's record, else `$USER`.
pub fn user_name() -> Option<String> {
    passwd()
        .map(|(name, _)| name)
        .or_else(|| std::env::var("USER").ok())
        .filter(|n| !n.trim().is_empty())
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
    let new = render_serve_sh(bin);
    // A launcher someone edited by hand (host-local lines such as
    // `. serve-env.sh`) is kept as `<file>.bak` before it is replaced; the
    // template sources `~/.config/atr/serve-env.sh` for such lines.
    if let Ok(old) = fs::read_to_string(path) {
        if old != new {
            let bak = path.with_extension("sh.bak");
            fs::write(&bak, &old)?;
            tracing::warn!(
                launcher = %path.display(),
                backup = %bak.display(),
                "replacing the service launcher; the old one is kept (put host-local lines in ~/.config/atr/serve-env.sh)"
            );
        }
    }
    fs::write(path, new)?;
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
    passwd().map(|(_, home)| home)
}

/// The login name and the home directory the system has on record for this
/// user.
fn passwd() -> Option<(String, PathBuf)> {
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
    let name = if pwd.pw_name.is_null() {
        String::new()
    } else {
        unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
            .to_string_lossy()
            .into_owned()
    };
    (!dir.is_empty()).then(|| (name, PathBuf::from(dir)))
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
            // a live host (2026-12-04) and worked a few seconds later.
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
    write_service_text(pair, kind, &pair.render(kind, role, bin))
}

/// The copy [`write_service`] keeps of a service file it replaced:
/// `<file>.bak`, in the same folder. launchd and systemd do not load it.
pub fn bak_path(file: &Path) -> PathBuf {
    let mut bak = file.as_os_str().to_os_string();
    bak.push(".bak");
    PathBuf::from(bak)
}

/// [`write_service`] with the text already rendered.
fn write_service_text(pair: &Pair, kind: Kind, text: &str) -> Result<PathBuf> {
    let dest = pair.file(kind);
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir)?;
    }
    if pair.is_macos() {
        fs::create_dir_all(pair.home.join("Library/Logs/atr")).ok();
    }
    if let Ok(old) = fs::read_to_string(&dest) {
        if old != text {
            fs::write(bak_path(&dest), old)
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
        return Err(NotIdle(format!(
            "worker is not idle: {}. Not {what}: a restart would interrupt it. Wait until `atr status` shows nothing running or queued, {escape}.",
            busy.text()
        ))
        .into());
    }
    Ok(())
}

/// The error of [`worker_gate`] when the worker has work in flight, so a
/// caller can tell "busy, try later" from a real failure without reading
/// the text (#418).
#[derive(Debug)]
pub struct NotIdle(pub String);

impl std::fmt::Display for NotIdle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotIdle {}

/// True when `e` (or an error it wraps) is [`NotIdle`].
pub fn is_not_idle(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<NotIdle>().is_some())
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

/// Stop and remove the worker and the hub service (or only one of them),
/// and the `<file>.bak` copy an install or an upgrade left beside each
/// (#289): a leftover `dev.atr.serve.plist.bak` in `~/Library/LaunchAgents`
/// reads as if atr were still installed. Every removed copy is named.
pub fn uninstall_with_ops(pair: &Pair, only: Option<Kind>, ops: &dyn Ops) -> Result<String> {
    let mut out = Vec::new();
    let remove_bak = |file: &Path, out: &mut Vec<String>| -> Result<()> {
        let bak = bak_path(file);
        if bak.exists() {
            fs::remove_file(&bak).with_context(|| format!("remove {}", bak.display()))?;
            out.push(format!("removed {}", bak.display()));
        }
        Ok(())
    };
    // Hub first: it follows the worker, never the other way round.
    for kind in [Kind::Hub, Kind::Worker] {
        if only.is_some_and(|k| k != kind) {
            continue;
        }
        let file = pair.file(kind);
        if kind == Kind::Hub && !file.exists() {
            // No hub service; a copy an earlier install left is still ours.
            remove_bak(&file, &mut out)?;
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
        remove_bak(&file, &mut out)?;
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

/// `atr service upgrade` options.
#[derive(Debug, Clone, Copy, Default)]
pub struct UpgradeOpts {
    /// Reload the worker even when it has work in flight.
    pub force: bool,
    /// Print what would change; change nothing.
    pub dry_run: bool,
}

/// Where `atr service upgrade` saves the state dbs before it reloads a
/// service. Its own folder, never `~/.local/share/atr/backup`: that one is
/// `atr upgrade`'s, and `atr rollback` must go on finding the previous binary
/// there together with the state dbs of the schema that binary reads.
pub fn service_upgrade_backup_dir() -> PathBuf {
    expand_path("~/.local/share/atr/service-upgrade-backup")
}

/// `atr service upgrade` (#289): write the installed service files again as
/// this atr writes them and reload the ones that changed.
pub fn upgrade_cmd(config_path: &Path, opts: UpgradeOpts) -> Result<String> {
    let out = upgrade_with_ops(
        &Pair::for_config(config_path),
        opts,
        &current_bin(),
        &service_upgrade_backup_dir(),
        &SystemOps,
    )?;
    let reloaded = out
        .lines()
        .any(|l| l.starts_with("wrote ") || l.starts_with("reloaded "));
    if skip_load() && reloaded {
        // The files were written; every load was a no-op.
        return Ok(format!(
            "{out}\nnothing was loaded (ATR_INIT_SKIP_LOAD): the files were written only"
        ));
    }
    Ok(out)
}

/// One installed service file and what this atr would write in its place.
struct Refresh {
    kind: Kind,
    role: String,
    /// The config the installed file names; kept.
    config: PathBuf,
    file: PathBuf,
    text: String,
    /// The file on disk is not `text`.
    changed: bool,
}

/// The installed service files in reload order (the worker first, the hub
/// last), each with the text this atr writes for the same role and config.
fn refresh_plan(pair: &Pair, bin: &Path) -> Result<Vec<Refresh>> {
    let mut plan = Vec::new();
    for kind in [Kind::Worker, Kind::Hub] {
        let file = pair.file(kind);
        let Ok(old) = fs::read_to_string(&file) else {
            continue;
        };
        let was = parse_installed(&old);
        let android_home = pair.android_home(Some(&was));
        // No ATR_ROLE: `atr serve` reads that as `both`. Keep what it runs as.
        let role = was.role.unwrap_or_else(|| "both".to_string());
        if !["hub", "worker", "both"].contains(&role.as_str()) {
            bail!(
                "{} has ATR_ROLE={role}, which is not hub, worker or both; `atr service install --role …` writes it again",
                file.display()
            );
        }
        let config = was
            .config
            .unwrap_or_else(|| pair.config(kind).to_path_buf());
        let text = pair.render_on(kind, &role, bin, &config, android_home.as_deref());
        plan.push(Refresh {
            kind,
            changed: old != text,
            role,
            config,
            file,
            text,
        });
    }
    Ok(plan)
}

/// How long a reloaded service gets to answer before the next one is reloaded.
const UPGRADE_UP_WAIT: Duration = Duration::from_secs(30);

/// [`upgrade_cmd`] with the binary, the backup folder and the platform calls
/// injected.
///
/// A file that already is what this atr writes is left alone and its service
/// keeps running. A file that differs is written (the old one stays as
/// `<file>.bak`) and its service is loaded again, because launchd reads a
/// plist only when it loads it. The worker is reloaded only when it is idle,
/// and before the hub. The state dbs of both services are saved first: the
/// reload starts the installed binary, and a newer binary migrates the db it
/// opens.
pub fn upgrade_with_ops(
    pair: &Pair,
    opts: UpgradeOpts,
    bin: &Path,
    backup: &Path,
    ops: &dyn Ops,
) -> Result<String> {
    let plan = refresh_plan(pair, bin)?;
    if plan.is_empty() {
        return Ok(format!(
            "no atr service is installed for {}; nothing to upgrade (`atr service install` sets one up)",
            pair.worker_cfg.display()
        ));
    }
    // The launcher names the binary. A service started by an older launcher
    // is reloaded too, or it would go on running the old path.
    let launcher_stale =
        fs::read_to_string(pair.launcher()).map_or(true, |t| t != render_serve_sh(bin));
    let reloads = |r: &Refresh| r.changed || launcher_stale;
    let what = if pair.is_macos() {
        "LaunchAgent plist"
    } else {
        "systemd user unit"
    };
    let label = |r: &Refresh| {
        format!(
            "{} (ATR_ROLE={}, config {})",
            pair.name(r.kind),
            r.role,
            r.config.display()
        )
    };
    if !plan.iter().any(reloads) {
        let mut out = vec![format!(
            "the service files are what atr {} writes; nothing changed, nothing reloaded:",
            env!("ATR_VERSION")
        )];
        out.extend(
            plan.iter()
                .map(|r| format!("  {} {}", r.file.display(), label(r))),
        );
        return Ok(out.join("\n"));
    }
    let reload_worker = plan.iter().any(|r| r.kind == Kind::Worker && reloads(r));
    if opts.dry_run {
        let mut out = vec![format!(
            "dry run: nothing was changed. `atr service upgrade` would save the state dbs to {} and then:",
            backup.display()
        )];
        for r in &plan {
            out.push(if r.changed {
                format!(
                    "  write {} again and reload {} (the old file is kept as {})",
                    r.file.display(),
                    label(r),
                    bak_path(&r.file).display()
                )
            } else if launcher_stale {
                format!(
                    "  reload {}: its file is up to date, the launcher {} is not",
                    label(r),
                    pair.launcher().display()
                )
            } else {
                format!(
                    "  leave {} running: {} is up to date",
                    label(r),
                    r.file.display()
                )
            });
        }
        if reload_worker {
            out.push("the worker is reloaded only when it is idle, and before the hub".into());
        }
        return Ok(out.join("\n"));
    }

    let gate = || -> Result<()> {
        if !reload_worker {
            // Only the hub is reloaded: it runs no task.
            return Ok(());
        }
        worker_gate(
            pair,
            ops,
            opts.force,
            "reloading the worker service",
            FORCE_HINT,
        )
    };
    // Checked before anything is touched.
    gate()?;
    let saved = crate::upgrade::backup_state_dbs(pair, backup)?;
    // The copy of a big state db takes a while. Ask again right before the
    // first reload: a task that arrived meanwhile is not interrupted, and a
    // backup of an upgrade that never happened is not kept.
    if let Err(e) = gate() {
        crate::upgrade::drop_state_db_backup(backup);
        return Err(e);
    }

    write_launcher_for(pair, bin)?;
    let mut out = saved.service_upgrade_lines(backup, |db, copy| {
        restore_commands(pair, db, copy, users_uid())
    });
    for r in &plan {
        if !reloads(r) {
            out.push(format!(
                "{} is up to date: {} left running",
                r.file.display(),
                pair.name(r.kind)
            ));
            continue;
        }
        let name = pair.name(r.kind);
        if r.changed {
            write_service_text(pair, r.kind, &r.text)?;
        }
        ops.load(&name, &r.file).with_context(|| {
            if r.changed {
                format!(
                    "{what} {} was written, but {name} did not load; the file from before is {}",
                    r.file.display(),
                    bak_path(&r.file).display()
                )
            } else {
                format!("{name} did not load")
            }
        })?;
        out.push(if r.changed {
            format!(
                "wrote {} and reloaded {} ({}); the file from before is {}",
                r.file.display(),
                label(r),
                r.kind.as_str(),
                bak_path(&r.file).display()
            )
        } else {
            format!(
                "reloaded {} ({}): new launcher {}",
                label(r),
                r.kind.as_str(),
                pair.launcher().display()
            )
        });
        // The hub is loaded only after the worker answers (or had its time).
        let listen = crate::config::load_config(&r.config)
            .map(|c| c.listen)
            .unwrap_or_default();
        if !listen.is_empty() && !ops.wait_up(&listen, UPGRADE_UP_WAIT) {
            out.push(format!(
                "warning: {name} did not answer on {listen} within {}s (`atr logs`{})",
                UPGRADE_UP_WAIT.as_secs(),
                if pair.is_macos() {
                    ", ~/Library/Logs/atr.boot.err or atr.hub.boot.err"
                } else {
                    ", `journalctl --user -u atr -u atr-hub`"
                }
            ));
        }
    }
    Ok(out.join("\n"))
}

/// A path as one word of a shell command.
fn sh_word(p: &Path) -> String {
    let s = p.display().to_string();
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:@%".contains(c));
    if plain {
        s
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// How long the restore block waits for a booted-out job to be gone before
/// it gives up without a copy. `launchctl bootout` returns while the job is
/// still exiting; launchd kills it at `ExitTimeOut` (60 s at the most), so a
/// job that is still there after this long is not going to leave by itself.
pub(crate) const RESTORE_GONE_WAIT_SECS: u32 = 90;

/// The commands that put `copy` back as the state db `db` (#289): stop every
/// installed service of the pair that runs on that db, copy the file with
/// the db's `-wal` and `-shm` removed, start the services again. These are
/// the hand steps of docs/USAGE.md with the names and paths of this host;
/// `atr service upgrade` prints them and never runs them.
///
/// On launchd the lines are one block to paste as a whole. `bootout` returns
/// before atr has exited, so the block polls `launchctl print` until the job
/// is no longer found and copies only then: a copy over a db the old process
/// still has open is the thing to avoid. A job that is still loaded after
/// [`RESTORE_GONE_WAIT_SECS`] gets a message and no copy. A `bootstrap`
/// right after a `bootout` can fail once (rc 5), so it is tried a second
/// time. `systemctl stop` returns when the unit has stopped, so the systemd
/// lines need neither.
pub(crate) fn restore_commands(pair: &Pair, db: &Path, copy: &Path, uid: u32) -> Vec<String> {
    let kinds: Vec<Kind> = [Kind::Worker, Kind::Hub]
        .into_iter()
        .filter(|kind| {
            pair.file(*kind).exists()
                && crate::config::load_config(&pair.live_config(*kind))
                    .is_ok_and(|c| paths_eq(&c.state_db, db))
        })
        .collect();
    let side = |suffix: &str| {
        let mut p = db.as_os_str().to_os_string();
        p.push(suffix);
        sh_word(Path::new(&p))
    };
    let cp = format!("cp {} {}", sh_word(copy), sh_word(db));
    let rm = format!("rm -f {} {}", side("-wal"), side("-shm"));
    if kinds.is_empty() {
        return vec![
            "# no installed service runs on this state db: stop the atr that has it open first"
                .into(),
            cp,
            rm,
        ];
    }
    let mut out = Vec::new();
    if !pair.is_macos() {
        for kind in &kinds {
            out.push(format!("systemctl --user stop {}", pair.name(*kind)));
        }
        out.push(cp);
        out.push(rm);
        for kind in &kinds {
            out.push(format!("systemctl --user start {}", pair.name(*kind)));
        }
        return out;
    }
    let names: Vec<String> = kinds.iter().map(|kind| pair.name(*kind)).collect();
    for name in &names {
        out.push(format!("launchctl bootout gui/{uid}/{name}"));
    }
    let found: Vec<String> = names
        .iter()
        .map(|name| format!("launchctl print gui/{uid}/{name} >/dev/null 2>&1"))
        .collect();
    let loaded = found.join(" || ");
    let waited = if found.len() == 1 {
        loaded.clone()
    } else {
        format!("{{ {loaded}; }}")
    };
    let wait = RESTORE_GONE_WAIT_SECS;
    out.push(format!(
        "n=0; while {waited} && [ \"$n\" -lt {wait} ]; do sleep 1; n=$((n+1)); done"
    ));
    out.push(format!("if {loaded}; then"));
    out.push(format!(
        "  echo \"{} is still loaded {wait} s after the bootout: nothing was copied and nothing was started. Run these lines again when it is gone.\" >&2; false",
        names.join(" or ")
    ));
    out.push("else".into());
    out.push(format!("  {cp} && {rm}"));
    for kind in &kinds {
        let load = format!(
            "launchctl bootstrap gui/{uid} {}",
            sh_word(&pair.file(*kind))
        );
        out.push(format!("  {load} || {{ sleep 3; {load}; }}"));
    }
    out.push("fi".into());
    out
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
    fn launcher_keeps_a_host_env_hook_and_backs_up_hand_edits() {
        // A regenerated launcher used to drop a hand-added `. serve-env.sh`
        // line (host-local JAVA_HOME, ADB_LIBUSB, extra PATH, ...).
        let rendered = render_serve_sh(Path::new("/opt/atr/bin/atr"));
        let shadow_end = rendered
            .find(". \"$env_file\"\n  set +a")
            .expect("shadow.env block");
        let hook = rendered
            .find("set -a\n  # shellcheck disable=SC1090\n  . \"$host_env\"\n  set +a")
            .expect("serve-env.sh is sourced inside its own set -a block");
        assert!(shadow_end < hook, "after shadow.env");
        assert!(
            hook < rendered.find("exec \"$ATR_BIN\"").unwrap(),
            "sourced before exec"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("atr-serve.sh");
        let edited = format!("{rendered}\n. \"$HOME/.config/atr/serve-env.sh\" # host\n");
        fs::write(&path, &edited).unwrap();
        write_launcher_at(&path, Path::new("/opt/atr/bin/atr")).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), rendered);
        assert_eq!(
            fs::read_to_string(dir.path().join("atr-serve.sh.bak")).unwrap(),
            edited,
            "the hand-edited launcher is kept"
        );
        // Unchanged: no backup churn.
        fs::remove_file(dir.path().join("atr-serve.sh.bak")).unwrap();
        write_launcher_at(&path, Path::new("/opt/atr/bin/atr")).unwrap();
        assert!(!dir.path().join("atr-serve.sh.bak").exists());
    }

    #[cfg(unix)]
    #[test]
    fn launcher_exports_plain_serve_env_lines_to_atr() {
        // `JAVA_HOME=...` without `export` in serve-env.sh must reach atr serve.
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let cfg_dir = home.path().join(".config/atr");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(
            cfg_dir.join("serve-env.sh"),
            "ATR_TEST_HOST_VAR=from-host\n",
        )
        .unwrap();
        let out = home.path().join("env.txt");
        let fake = home.path().join("fake-atr");
        fs::write(&fake, format!("#!/bin/sh\nenv > \"{}\"\n", out.display())).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let launcher = home.path().join("atr-serve.sh");
        fs::write(&launcher, render_serve_sh(&fake)).unwrap();
        let st = std::process::Command::new("/bin/sh")
            .arg(&launcher)
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .status()
            .unwrap();
        assert!(st.success());
        let env = fs::read_to_string(&out).unwrap();
        assert!(
            env.lines().any(|l| l == "ATR_TEST_HOST_VAR=from-host"),
            "{env}"
        );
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

    /// The default SDK folder under `home` for `pair`, made here.
    fn make_default_sdk(pair: &Pair) -> PathBuf {
        let sdk = crate::hostcaps::default_sdk_dir(&pair.home, pair.is_macos());
        fs::create_dir_all(sdk.join("platform-tools")).unwrap();
        fs::write(sdk.join("platform-tools/adb"), "").unwrap();
        sdk
    }

    /// #307: launchd and systemd start a service without `ANDROID_HOME`. A
    /// service file gets the key when the SDK is at its default place under
    /// the home folder, and no key on a host without one.
    #[test]
    fn a_service_file_gets_android_home_only_when_the_default_sdk_is_there() {
        for macos in [true, false] {
            // `&` in the path: the value is escaped for the plist and read back.
            let top = tempfile::tempdir().unwrap();
            let home = top.path().join("a&b");
            fs::create_dir_all(&home).unwrap();
            let cfg = home.join(".config/atr/config.toml");
            let pair = Pair::at(&home, &cfg, &cfg).on_macos(macos);
            let roles = [
                (Kind::Worker, "worker"),
                (Kind::Worker, "both"),
                (Kind::Hub, "hub"),
            ];
            assert_eq!(pair.default_sdk(), None);
            for (kind, role) in roles {
                let text = pair.render(kind, role, Path::new("/opt/bin/atr"));
                assert!(!text.contains("ANDROID_HOME</key>"), "{text}");
                assert!(!text.contains("ANDROID_HOME="), "{text}");
                let got = parse_installed(&text);
                assert_eq!(got.sdk_vars, [None, None]);
                assert!(got.path.is_some_and(|p| p.contains("/usr/bin")), "{text}");
            }

            let sdk = make_default_sdk(&pair);
            assert_eq!(pair.default_sdk().as_deref(), Some(sdk.as_path()));
            for (kind, role) in roles {
                let text = pair.render(kind, role, Path::new("/opt/bin/atr"));
                let got = parse_installed(&text);
                assert_eq!(got.sdk_vars, [Some(sdk.clone()), None], "{text}");
                // Nothing else of the file changed.
                assert_eq!(got.role.as_deref(), Some(role));
                assert_eq!(got.config.as_deref(), Some(pair.config(kind)));
                assert_eq!(got.launchd, macos);
                if macos {
                    assert_eq!(text.matches("<key>ANDROID_HOME</key>").count(), 1);
                    assert!(
                        text.contains("a&amp;b/Library/Android/sdk</string>"),
                        "{text}"
                    );
                    assert!(got.missing_launchd_keys().is_empty());
                } else {
                    assert_eq!(text.matches("ANDROID_HOME=").count(), 1, "{text}");
                    assert!(text.contains("\nExecStart="), "{text}");
                }
                #[cfg(target_os = "macos")]
                if macos {
                    let file = top.path().join("x.plist");
                    fs::write(&file, &text).unwrap();
                    assert_eq!(
                        plutil_raw(&file, "EnvironmentVariables.ANDROID_HOME"),
                        sdk.display().to_string()
                    );
                    assert!(plutil_raw(&file, "EnvironmentVariables.PATH").contains("/usr/bin"));
                }
            }
        }
    }

    /// #307: `atr service upgrade` brings `ANDROID_HOME` to a host whose
    /// service files were written before, keeps one an operator set by hand,
    /// and leaves a host without an SDK alone.
    #[test]
    fn service_upgrade_adds_android_home_and_keeps_one_set_by_hand() {
        for macos in [true, false] {
            let home = tempfile::tempdir().unwrap();
            let pair = upgrade_host(home.path(), "127.0.0.1:47460", "127.0.0.1:47461", macos);
            let backup = home.path().join("service-upgrade-backup");
            let kinds = [(Kind::Worker, "worker"), (Kind::Hub, "hub")];
            // Installed by this atr on a host without an SDK: nothing to do.
            write_launcher_for(&pair, Path::new(UP_BIN)).unwrap();
            for (kind, role) in kinds {
                let f = pair.file(kind);
                fs::create_dir_all(f.parent().unwrap()).unwrap();
                fs::write(&f, pair.render(kind, role, Path::new(UP_BIN))).unwrap();
            }
            let ops = RecOps::default();
            ops.set_up("127.0.0.1:47460");
            let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
            assert!(ops.calls().is_empty(), "{out}");
            assert_eq!(pair.installed(Kind::Worker).unwrap().sdk_vars, [None, None]);

            // Android Studio installs the SDK: the next upgrade writes the
            // key into both files and loads them again.
            let sdk = make_default_sdk(&pair);
            let ops = RecOps::default();
            ops.set_up("127.0.0.1:47460");
            let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
            assert_eq!(ops.calls().len(), 2, "{out}");
            for (kind, role) in kinds {
                let got = pair.installed(kind).unwrap();
                assert_eq!(got.sdk_vars, [Some(sdk.clone()), None]);
                assert_eq!(got.role.as_deref(), Some(role));
            }

            // An operator points the worker at an SDK somewhere else. An
            // upgrade keeps it: the file is as this atr writes it for that
            // ANDROID_HOME, so nothing is written or loaded.
            let own = home.path().join("own-sdk");
            let f = pair.file(Kind::Worker);
            let by_hand = fs::read_to_string(&f)
                .unwrap()
                .replace(&sdk.display().to_string(), &own.display().to_string());
            fs::write(&f, &by_hand).unwrap();
            let ops = RecOps::default();
            ops.set_up("127.0.0.1:47460");
            let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
            assert!(ops.calls().is_empty(), "{out}");
            assert_eq!(fs::read_to_string(&f).unwrap(), by_hand);
            // So does a rewrite of an older file with the key set by hand.
            fs::write(&f, older(&by_hand)).unwrap();
            let ops = RecOps::default();
            ops.set_up("127.0.0.1:47460");
            su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
            assert_eq!(fs::read_to_string(&f).unwrap(), by_hand);
            assert_eq!(
                pair.installed(Kind::Worker).unwrap().sdk_vars,
                [Some(own.clone()), None]
            );
            // And a plain install of that service.
            assert_eq!(
                pair.render(Kind::Worker, "worker", Path::new(UP_BIN)),
                by_hand
            );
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
        let real = Path::new("/Users/me");
        let temp = Path::new("/tmp/atr-stage");
        for name in ["dev.atr.serve", "dev.atr.hub", "atr", "atr-hub"] {
            let why = foreign_home_refusal(name, temp, Some(real)).expect(name);
            assert!(why.contains("refusing to touch"), "{why}");
            assert!(
                why.contains("/Users/me") && why.contains("/tmp/atr-stage"),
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
            "https://mhost.example.ts.net",
            "https://mhost.example.ts.net:8443/x",
            "http://10.0.0.5:7421",
            "http://127.example.com.evil.net@mhost.ts.net",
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
            add_task(&pair, "app-repo-12", status);
            let ops = RecOps::default();
            ops.set_up("127.0.0.1:47422");
            let e = restart_with_ops(&pair, RestartOpts::default(), &ops).unwrap_err();
            // #418: typed, so the follow-hub upgrade reads it without the text.
            assert!(is_not_idle(&e), "{e:#}");
            let err = e.to_string();
            assert!(err.contains("not idle"), "{err}");
            assert!(err.contains(status), "{err}");
            assert!(err.contains("app-repo-12"), "{err}");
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
            "[hub]\nenabled = true\n[[worker]]\nname = \"mhost\"\nlocal = true\n",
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
            "[hub_report]\nhub_url = \"https://mhost.example.ts.net:8443\"\nworker = \"m1\"\n",
        );
        let (role, why) = default_role(&pair);
        assert_eq!(role, InstallRole::Worker);
        assert!(why.unwrap().contains("mhost.example.ts.net"));

        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(
            home.path(),
            "127.0.0.1:47430",
            "[hub_report]\nhub_url = \"http://127.0.0.1:7421\"\nworker = \"mhost\"\n",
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

    /// #289: uninstall left `dev.atr.serve.plist.bak` (the copy an install
    /// keeps of a file it replaced) in `~/Library/LaunchAgents`.
    #[test]
    fn uninstall_removes_the_bak_copies_and_names_them() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47434", "").on_macos(true);
        touch_services(&pair, &[Kind::Hub, Kind::Worker]);
        let (wbak, hbak) = (
            bak_path(&pair.file(Kind::Worker)),
            bak_path(&pair.file(Kind::Hub)),
        );
        assert!(wbak.ends_with("Library/LaunchAgents/dev.atr.serve.plist.bak"));
        assert!(hbak.ends_with("Library/LaunchAgents/dev.atr.hub.plist.bak"));
        fs::write(&wbak, "old worker plist\n").unwrap();
        fs::write(&hbak, "old hub plist\n").unwrap();
        // Something of the user's in the same folder is not ours.
        let other = pair
            .file(Kind::Worker)
            .with_file_name("com.example.other.plist.bak");
        fs::write(&other, "x").unwrap();

        // Only the hub: only the hub's copy goes.
        let ops = RecOps::default();
        let out = uninstall_with_ops(&pair, Some(Kind::Hub), &ops).unwrap();
        assert!(!pair.file(Kind::Hub).exists() && !hbak.exists());
        assert!(pair.file(Kind::Worker).exists() && wbak.exists());
        assert!(
            out.contains(&format!("removed {}", hbak.display())),
            "{out}"
        );
        assert!(!out.contains("dev.atr.serve"), "{out}");

        // A hub copy with no hub service left (an install that was undone by
        // hand) is removed too, without a stop of a service that is not there.
        fs::write(&hbak, "old hub plist\n").unwrap();
        let ops = RecOps::default();
        let out = uninstall_with_ops(&pair, None, &ops).unwrap();
        assert!(!pair.file(Kind::Worker).exists());
        assert!(!wbak.exists() && !hbak.exists(), "{out}");
        assert_eq!(
            ops.calls(),
            vec![format!("stop {}", pair.name(Kind::Worker))]
        );
        assert_eq!(
            out.lines().collect::<Vec<_>>(),
            vec![
                format!("removed {}", hbak.display()),
                "removed dev.atr.serve".to_string(),
                format!("removed {}", wbak.display()),
            ]
        );
        assert!(other.exists(), "a file that is not atr's was removed");
        let left: Vec<_> = fs::read_dir(other.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec!["com.example.other.plist.bak"]);

        // systemd: the same for `atr.service.bak`.
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47435", "").on_macos(false);
        touch_services(&pair, &[Kind::Worker]);
        let bak = bak_path(&pair.file(Kind::Worker));
        assert!(bak.ends_with(".config/systemd/user/atr.service.bak"));
        fs::write(&bak, "old unit\n").unwrap();
        let out = uninstall_with_ops(&pair, None, &RecOps::default()).unwrap();
        assert!(!bak.exists() && !pair.file(Kind::Worker).exists());
        assert!(out.contains("atr.service.bak"), "{out}");
    }

    const UP_BIN: &str = "/opt/atr/bin/atr";

    /// A service file as an older atr wrote it: today's text less one line.
    fn older(text: &str) -> String {
        let old = text
            .replace("    <key>RunAtLoad</key>\n    <true/>\n", "")
            .replace("Restart=on-failure\n", "");
        assert_ne!(old, text, "nothing was cut out of:\n{text}");
        old
    }

    /// A host with both configs and both state dbs under `home`. No service
    /// file yet.
    fn upgrade_host(home: &Path, listen: &str, hub_listen: &str, macos: bool) -> Pair {
        let pair = pair_in(home, listen, "").on_macos(macos);
        let hub = fs::read_to_string(&pair.worker_cfg)
            .unwrap()
            .replace(listen, hub_listen)
            .replace("data/state.db", "hub/hub-state.db");
        fs::write(&pair.hub_cfg, hub).unwrap();
        for cfg in [&pair.worker_cfg, &pair.hub_cfg] {
            let cfg = crate::config::load_config(cfg).unwrap();
            drop(crate::db::Db::open(&cfg.state_db).unwrap());
        }
        pair
    }

    /// Install `kinds` as an older atr left them, with the launcher of today.
    fn install_older(pair: &Pair, kinds: &[(Kind, &str)]) {
        write_launcher_for(pair, Path::new(UP_BIN)).unwrap();
        for (kind, role) in kinds {
            let f = pair.file(*kind);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(&f, older(&pair.render(*kind, role, Path::new(UP_BIN)))).unwrap();
        }
    }

    fn su(pair: &Pair, opts: UpgradeOpts, backup: &Path, ops: &dyn Ops) -> Result<String> {
        upgrade_with_ops(pair, opts, Path::new(UP_BIN), backup, ops)
    }

    /// #289: `atr service upgrade` writes the installed service files again
    /// as this atr writes them and reloads them, the worker first and the
    /// hub last, after it saved both state dbs (#283).
    #[test]
    fn service_upgrade_rewrites_older_files_worker_first_hub_last_and_saves_both_state_dbs() {
        use crate::db::schema::schema_version_of;
        use crate::db::CURRENT_SCHEMA_VERSION;
        let home = tempfile::tempdir().unwrap();
        let pair = upgrade_host(home.path(), "127.0.0.1:47440", "127.0.0.1:47441", true);
        install_older(&pair, &[(Kind::Hub, "hub"), (Kind::Worker, "worker")]);
        add_task(&pair, "done-1", "done");
        let before: Vec<String> = [Kind::Worker, Kind::Hub]
            .iter()
            .map(|k| fs::read_to_string(pair.file(*k)).unwrap())
            .collect();
        let backup = home.path().join("service-upgrade-backup");
        // The folder of `atr upgrade` and `atr rollback` is another one and
        // is not touched.
        let rollback_dir = home.path().join("backup");
        fs::create_dir_all(rollback_dir.join("hub")).unwrap();
        fs::write(rollback_dir.join("atr"), "previous binary").unwrap();
        fs::write(rollback_dir.join("backup.json"), "{}").unwrap();

        let ops = RecOps::default();
        ops.set_up("127.0.0.1:47440");
        let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
        assert_eq!(
            ops.calls(),
            vec![
                "load dev.atr.serve".to_string(),
                "load dev.atr.hub".to_string()
            ],
            "{out}"
        );
        for (i, (kind, role)) in [(Kind::Worker, "worker"), (Kind::Hub, "hub")]
            .into_iter()
            .enumerate()
        {
            // The file is what this atr writes, for the same role and config.
            assert_eq!(
                fs::read_to_string(pair.file(kind)).unwrap(),
                pair.render(kind, role, Path::new(UP_BIN))
            );
            let got = pair.installed(kind).unwrap();
            assert_eq!(got.role.as_deref(), Some(role));
            assert_eq!(got.config.as_deref(), Some(pair.config(kind)));
            // The file from before is kept beside it.
            assert_eq!(
                fs::read_to_string(bak_path(&pair.file(kind))).unwrap(),
                before[i]
            );
        }

        // Both state dbs were saved, whole, with a manifest that names them.
        let worker_db = backup.join("worker/state.db");
        let hub_db = backup.join("hub/hub-state.db");
        for db in [&worker_db, &hub_db] {
            assert_eq!(
                schema_version_of(db).unwrap(),
                Some(CURRENT_SCHEMA_VERSION),
                "{}",
                db.display()
            );
        }
        let saved = crate::db::Db::open(&worker_db).unwrap();
        assert_eq!(saved.get_task("done-1").unwrap().unwrap().status, "done");
        assert!(backup.join("worker/config.toml").exists());
        assert!(backup.join("hub/hub.toml").exists());
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(backup.join("backup.json")).unwrap()).unwrap();
        let files: Vec<&str> = manifest["dbs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["file"].as_str().unwrap())
            .collect();
        assert_eq!(files, vec!["worker/state.db", "hub/hub-state.db"]);
        assert_eq!(
            manifest["dbs"][0]["schema"].as_i64(),
            Some(CURRENT_SCHEMA_VERSION)
        );
        assert_eq!(
            fs::read_to_string(rollback_dir.join("atr")).unwrap(),
            "previous binary"
        );
        assert_eq!(
            fs::read_to_string(rollback_dir.join("backup.json")).unwrap(),
            "{}"
        );
        assert!(rollback_dir.join("hub").is_dir());

        // The output: the saved dbs first, then the worker, then the hub.
        let at = |needle: &str| {
            out.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {out}"))
        };
        assert!(at("state dbs saved before the reload") < at("reloaded dev.atr.serve"));
        assert!(
            at("reloaded dev.atr.serve") < at("reloaded dev.atr.hub"),
            "{out}"
        );
        assert!(out.contains(&worker_db.display().to_string()), "{out}");
        assert!(out.contains(&hub_db.display().to_string()), "{out}");
        assert!(out.contains("dev.atr.serve.plist.bak"), "{out}");
        // The commands that put each state db back, with the names and
        // paths of this host: stop the service, copy, drop the -wal and
        // -shm, start the service. Printed, never run.
        let uid = users_uid();
        let la = home.path().join("Library/LaunchAgents");
        let live = |cfg: &Path| crate::config::load_config(cfg).unwrap().state_db;
        let (live_worker, live_hub) = (live(&pair.worker_cfg), live(&pair.hub_cfg));
        let block = |name: &str, copy: &str, db: &Path| {
            let job = format!("launchctl print gui/{uid}/{name} >/dev/null 2>&1");
            let load = format!(
                "launchctl bootstrap gui/{uid} {}/{name}.plist",
                la.display()
            );
            [
                format!("  {}:", db.display()),
                format!("    launchctl bootout gui/{uid}/{name}"),
                format!(
                    "    n=0; while {job} && [ \"$n\" -lt 90 ]; do sleep 1; n=$((n+1)); done"
                ),
                format!("    if {job}; then"),
                format!("      echo \"{name} is still loaded 90 s after the bootout: nothing was copied and nothing was started. Run these lines again when it is gone.\" >&2; false"),
                "    else".to_string(),
                format!(
                    "      cp {}/{copy} {db} && rm -f {db}-wal {db}-shm",
                    backup.display(),
                    db = db.display()
                ),
                format!("      {load} || {{ sleep 3; {load}; }}"),
                "    fi\n".to_string(),
            ]
            .join("\n")
        };
        let want = format!(
            "`atr rollback` does not read this folder. To put a state db back, paste the lines under it as one block (tasks since the copy are lost):\n{}{}",
            block("dev.atr.serve", "worker/state.db", &live_worker),
            block("dev.atr.hub", "hub/hub-state.db", &live_hub),
        );
        assert!(out.contains(&want), "{out}\n--- wanted ---\n{want}");
        assert!(at("To put a state db back") < at("reloaded dev.atr.serve"));
        assert!(!out.contains("docs/USAGE.md"), "{out}");

        // Again: everything is up to date, nothing is reloaded or saved.
        fs::remove_dir_all(&backup).unwrap();
        let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
        assert!(out.contains("nothing changed, nothing reloaded"), "{out}");
        assert_eq!(ops.calls().len(), 2, "{out}");
        assert!(!backup.exists(), "a backup of an upgrade that did nothing");
    }

    /// #289: the restore commands `atr service upgrade` prints are the ones
    /// of this host: the service that runs on the db, by its real name and
    /// file, on launchd and on systemd.
    #[test]
    fn restore_commands_name_the_services_and_files_of_this_host() {
        // A side install with a space in the path, split in two services.
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("my home");
        fs::create_dir_all(&home).unwrap();
        let pair = upgrade_host(&home, "127.0.0.1:47460", "127.0.0.1:47461", true);
        install_older(&pair, &[(Kind::Hub, "hub"), (Kind::Worker, "worker")]);
        let db = |cfg: &Path| crate::config::load_config(cfg).unwrap().state_db;
        let (worker_db, hub_db) = (db(&pair.worker_cfg), db(&pair.hub_cfg));
        let copy = home.join("bk/worker/state.db");
        let q = |p: &Path| format!("'{}'", p.display());
        let side = |p: &Path, suf: &str| format!("'{}{suf}'", p.display());
        let cmds = restore_commands(&pair, &worker_db, &copy, 501);
        let job = "launchctl print gui/501/dev.atr.serve >/dev/null 2>&1";
        let load = format!(
            "launchctl bootstrap gui/501 {}",
            q(&pair.file(Kind::Worker))
        );
        assert_eq!(
            cmds,
            vec![
                "launchctl bootout gui/501/dev.atr.serve".to_string(),
                format!("n=0; while {job} && [ \"$n\" -lt 90 ]; do sleep 1; n=$((n+1)); done"),
                format!("if {job}; then"),
                "  echo \"dev.atr.serve is still loaded 90 s after the bootout: nothing was copied and nothing was started. Run these lines again when it is gone.\" >&2; false".to_string(),
                "else".to_string(),
                format!(
                    "  cp {} {} && rm -f {} {}",
                    q(&copy),
                    q(&worker_db),
                    side(&worker_db, "-wal"),
                    side(&worker_db, "-shm")
                ),
                format!("  {load} || {{ sleep 3; {load}; }}"),
                "fi".to_string(),
            ]
        );
        // The hub's db belongs to the hub service only.
        let cmds = restore_commands(&pair, &hub_db, &copy, 501);
        assert_eq!(cmds[0], "launchctl bootout gui/501/dev.atr.hub");
        assert_eq!(cmds.len(), 8);
        assert!(cmds[6].ends_with("dev.atr.hub.plist'; }"), "{cmds:?}");
        assert!(
            cmds.iter().all(|c| !c.contains("dev.atr.serve")),
            "{cmds:?}"
        );

        // systemd: the units by name.
        let linux = pair.clone().on_macos(false);
        install_older(&linux, &[(Kind::Hub, "hub"), (Kind::Worker, "worker")]);
        let cmds = restore_commands(&linux, &worker_db, &copy, 1000);
        assert_eq!(cmds[0], "systemctl --user stop atr");
        assert_eq!(cmds[3], "systemctl --user start atr");
        let cmds = restore_commands(&linux, &hub_db, &copy, 1000);
        assert_eq!(cmds[0], "systemctl --user stop atr-hub");
        assert_eq!(cmds[3], "systemctl --user start atr-hub");

        // One process for both roles: one service, one db, and no line for
        // a hub service that is not installed.
        let one = tempfile::tempdir().unwrap();
        let single = pair_in(one.path(), "127.0.0.1:47462", "").on_macos(true);
        install_older(&single, &[(Kind::Worker, "both")]);
        let single_db = db(&single.worker_cfg);
        let cmds = restore_commands(&single, &single_db, Path::new("/bk/state.db"), 501);
        assert_eq!(cmds.len(), 8, "{cmds:?}");
        assert_eq!(cmds[0], "launchctl bootout gui/501/dev.atr.serve");
        assert_eq!(
            cmds[5],
            format!(
                "  cp /bk/state.db {0} && rm -f {0}-wal {0}-shm",
                single_db.display()
            )
        );
        let load = format!(
            "launchctl bootstrap gui/501 {}",
            single.file(Kind::Worker).display()
        );
        assert_eq!(cmds[6], format!("  {load} || {{ sleep 3; {load}; }}"));

        // A db no installed service runs on: the copy lines and a note, no
        // service is named.
        let cmds = restore_commands(&single, Path::new("/elsewhere/s.db"), &copy, 501);
        assert_eq!(cmds.len(), 3, "{cmds:?}");
        assert!(cmds[0].starts_with("# no installed service"), "{cmds:?}");
        assert!(cmds.iter().all(|c| !c.contains("launchctl")), "{cmds:?}");
    }

    /// What a run of a restore block did, with `launchctl`, `sleep` and `cp`
    /// replaced by the shell functions of tests/fixtures/restore-block-harness.sh.
    struct BlockRun {
        status: i32,
        stderr: String,
        calls: Vec<String>,
        violations: String,
    }

    impl BlockRun {
        fn count(&self, start: &str) -> usize {
            self.calls.iter().filter(|c| c.starts_with(start)).count()
        }
    }

    /// Runs `block` in `shell` the way a paste does: the lines as printed,
    /// one after the other, in one shell. Real launchd is out of reach three
    /// times over: `launchctl` is a shell function, the first `launchctl` in
    /// PATH is a file that only notes that it was reached, and the callers
    /// use a uid no user of the host has.
    fn run_restore_block(shell: &str, block: &str, late: u32, rc5: u32) -> BlockRun {
        use std::os::unix::fs::PermissionsExt;
        let w = tempfile::tempdir().unwrap();
        let bin = w.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let guard = bin.join("launchctl");
        fs::write(
            &guard,
            "#!/bin/sh\necho \"the real launchctl was reached: $*\" >> \"$W/violations\"\nexit 99\n",
        )
        .unwrap();
        fs::set_permissions(&guard, fs::Permissions::from_mode(0o755)).unwrap();
        let script = format!(
            "{}\n{block}\n",
            include_str!("../tests/fixtures/restore-block-harness.sh")
        );
        let out = std::process::Command::new(shell)
            .arg("-c")
            .arg(&script)
            .env_clear()
            .env("PATH", format!("{}:/bin:/usr/bin", bin.display()))
            .env("W", w.path())
            .env("LATE", late.to_string())
            .env("RC5", rc5.to_string())
            .output()
            .unwrap();
        let read = |name: &str| fs::read_to_string(w.path().join(name)).unwrap_or_default();
        BlockRun {
            status: out.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            calls: read("calls").lines().map(str::to_string).collect(),
            violations: read("violations"),
        }
    }

    /// The shells an operator pastes into: `sh` everywhere, and dash (the
    /// `sh` of Debian and Ubuntu), zsh and bash where the host has them.
    fn paste_shells() -> Vec<&'static str> {
        ["/bin/sh", "/bin/dash", "/bin/zsh", "/bin/bash"]
            .into_iter()
            .filter(|s| Path::new(s).exists())
            .collect()
    }

    /// #289: `launchctl bootout` returns before atr has exited, and a
    /// `bootstrap` right after it can fail with rc 5. The printed block is
    /// run here as a paste into a shell, against a `launchctl` that does
    /// both: the copy happens only once `launchctl print` no longer finds
    /// the job, a job that never leaves gets a message and no copy, and the
    /// bootstrap is tried a second time, once.
    #[test]
    fn the_restore_block_copies_only_when_the_job_is_gone_and_tries_the_bootstrap_twice() {
        const UID: u32 = 4_242_001;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("my home");
        fs::create_dir_all(&home).unwrap();
        let pair = upgrade_host(&home, "127.0.0.1:47463", "127.0.0.1:47464", true);
        install_older(&pair, &[(Kind::Hub, "hub"), (Kind::Worker, "worker")]);
        let db = crate::config::load_config(&pair.worker_cfg)
            .unwrap()
            .state_db;
        let side = |suffix: &str| PathBuf::from(format!("{}{suffix}", db.display()));
        let copy = home.join("bk/worker/state.db");
        fs::create_dir_all(copy.parent().unwrap()).unwrap();
        fs::write(&copy, "the copy").unwrap();
        let live = || {
            fs::write(&db, "live").unwrap();
            fs::write(side("-wal"), "wal").unwrap();
            fs::write(side("-shm"), "shm").unwrap();
        };
        let restored = || {
            fs::read_to_string(&db).unwrap() == "the copy"
                && !side("-wal").exists()
                && !side("-shm").exists()
        };
        let untouched = || {
            fs::read_to_string(&db).unwrap() == "live"
                && side("-wal").exists()
                && side("-shm").exists()
        };
        // As `atr service upgrade` prints them: four spaces in.
        let printed = |cmds: &[String]| {
            cmds.iter()
                .map(|c| format!("    {c}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let cmds = restore_commands(&pair, &db, &copy, UID);
        let block = printed(&cmds);
        let job = format!("gui/{UID}/dev.atr.serve");
        let plist = pair.file(Kind::Worker).display().to_string();
        let shells = paste_shells();
        assert!(shells.contains(&"/bin/sh"), "{shells:?}");

        for shell in shells {
            // The job is still there for three looks after the bootout, and
            // the first bootstrap fails with rc 5.
            live();
            let run = run_restore_block(shell, &block, 3, 1);
            let at = format!("{shell}: {:?}\n{}", run.calls, run.stderr);
            assert_eq!(run.violations, "", "{at}");
            assert_eq!(run.status, 0, "{at}");
            assert!(restored(), "{at}");
            let want = [
                format!("launchctl bootout {job}"),
                format!("launchctl print {job}"),
                "sleep 1".into(),
                format!("launchctl print {job}"),
                "sleep 1".into(),
                format!("launchctl print {job}"),
                "sleep 1".into(),
                // Gone: the look that ends the wait, and the one that decides.
                format!("launchctl print {job}"),
                format!("launchctl print {job}"),
                "cp".into(),
                format!("launchctl bootstrap gui/{UID} {plist}"),
                "sleep 3".into(),
                format!("launchctl bootstrap gui/{UID} {plist}"),
            ];
            assert_eq!(run.calls, want, "{at}");
            assert_eq!(run.stderr.matches("Bootstrap failed: 5").count(), 1, "{at}");

            // The job never leaves: a message, no copy, no start, and the
            // block ends with a failure. It looked once a second for 90 s.
            live();
            let run = run_restore_block(shell, &block, u32::MAX, 0);
            let at = format!("{shell}: {} calls\n{}", run.calls.len(), run.stderr);
            assert_eq!(run.violations, "", "{at}");
            assert_ne!(run.status, 0, "{at}");
            assert!(untouched(), "{at}");
            assert!(
                run.stderr.contains(
                    "dev.atr.serve is still loaded 90 s after the bootout: nothing was copied and nothing was started."
                ),
                "{at}"
            );
            assert_eq!(
                run.count("sleep 1"),
                RESTORE_GONE_WAIT_SECS as usize,
                "{at}"
            );
            assert_eq!(run.count("cp"), 0, "{at}");
            assert_eq!(run.count("launchctl bootstrap"), 0, "{at}");

            // The bootstrap fails twice: it is tried twice and no more, and
            // the block ends with its rc 5. The db was put back before.
            live();
            let run = run_restore_block(shell, &block, 1, 2);
            let at = format!("{shell}: {:?}\n{}", run.calls, run.stderr);
            assert_eq!(run.violations, "", "{at}");
            assert_eq!(run.status, 5, "{at}");
            assert!(restored(), "{at}");
            assert_eq!(run.count("launchctl bootstrap"), 2, "{at}");

            // The service was not loaded: the bootout says so, nothing is
            // waited for, the copy and one bootstrap follow.
            live();
            let run = run_restore_block(shell, &block, 0, 0);
            let at = format!("{shell}: {:?}\n{}", run.calls, run.stderr);
            assert_eq!(run.violations, "", "{at}");
            assert_eq!(run.status, 0, "{at}");
            assert!(restored(), "{at}");
            assert_eq!(run.count("sleep"), 0, "{at}");
            assert_eq!(run.count("launchctl bootstrap"), 1, "{at}");
            assert!(run.stderr.contains("Boot-out failed: 3"), "{at}");

            // The stand-in catches what this is about: the block without
            // the wait and without the second try copies over a db that is
            // still open and ends with rc 5.
            live();
            let bare = printed(&[
                cmds[0].clone(),
                format!("cp {} {}", sh_word(&copy), sh_word(&db)),
                format!(
                    "launchctl bootstrap gui/{UID} {}",
                    sh_word(&pair.file(Kind::Worker))
                ),
            ]);
            let run = run_restore_block(shell, &bare, 3, 1);
            assert_eq!(
                run.violations,
                "cp while the job was still loaded\nbootstrap while the job was still loaded\n",
                "{shell}: {:?}",
                run.calls
            );
            assert_eq!(run.status, 5, "{shell}");
        }

        // A worker and a hub on one db: both are booted out, and the copy
        // waits until neither is found.
        let two = tempfile::tempdir().unwrap();
        let both = upgrade_host(two.path(), "127.0.0.1:47465", "127.0.0.1:47466", true);
        let shared = fs::read_to_string(&both.worker_cfg)
            .unwrap()
            .replace("127.0.0.1:47465", "127.0.0.1:47466");
        fs::write(&both.hub_cfg, shared).unwrap();
        install_older(&both, &[(Kind::Hub, "hub"), (Kind::Worker, "worker")]);
        let db2 = crate::config::load_config(&both.worker_cfg)
            .unwrap()
            .state_db;
        let cmds = restore_commands(&both, &db2, &copy, UID);
        assert_eq!(cmds.len(), 10, "{cmds:?}");
        for shell in paste_shells() {
            fs::write(&db2, "live").unwrap();
            let run = run_restore_block(shell, &printed(&cmds), 2, 1);
            let at = format!("{shell}: {:?}\n{}", run.calls, run.stderr);
            assert_eq!(run.violations, "", "{at}");
            assert_eq!(run.status, 0, "{at}");
            assert_eq!(fs::read_to_string(&db2).unwrap(), "the copy", "{at}");
            assert_eq!(run.count("launchctl bootout"), 2, "{at}");
            assert_eq!(run.count("sleep 1"), 2, "{at}");
            // Two services, and the first bootstrap of the first failed once.
            assert_eq!(run.count("launchctl bootstrap"), 3, "{at}");
            assert!(
                run.calls
                    .iter()
                    .any(|c| c == &format!("launchctl print gui/{UID}/dev.atr.hub")),
                "{at}"
            );
        }

        // systemd: `stop` returns when the unit has stopped, so the lines
        // are the plain four, and the copy comes after the stop.
        let linux = pair.clone().on_macos(false);
        install_older(&linux, &[(Kind::Worker, "worker")]);
        let cmds = restore_commands(&linux, &db, &copy, UID);
        live();
        let run = run_restore_block("/bin/sh", &printed(&cmds), 1, 0);
        assert_eq!(run.violations, "", "{:?}", run.calls);
        assert_eq!(
            run.calls,
            vec![
                "systemctl --user stop atr",
                "cp",
                "systemctl --user start atr"
            ]
        );
        assert!(restored());
    }

    /// #289: the worker is reloaded only when it is idle, and a refusal
    /// changes nothing. The hub alone never waits for the worker.
    #[test]
    fn service_upgrade_refuses_while_the_worker_has_work_and_changes_nothing() {
        for status in ["running", "queued"] {
            let home = tempfile::tempdir().unwrap();
            let pair = upgrade_host(home.path(), "127.0.0.1:47442", "127.0.0.1:47443", true);
            install_older(&pair, &[(Kind::Hub, "hub"), (Kind::Worker, "worker")]);
            add_task(&pair, "app-repo-12", status);
            let old_worker = fs::read_to_string(pair.file(Kind::Worker)).unwrap();
            let old_hub = fs::read_to_string(pair.file(Kind::Hub)).unwrap();
            let backup = home.path().join("service-upgrade-backup");
            let ops = RecOps::default();
            ops.set_up("127.0.0.1:47442");

            let err = su(&pair, UpgradeOpts::default(), &backup, &ops)
                .unwrap_err()
                .to_string();
            assert!(err.contains("not idle"), "{err}");
            assert!(err.contains(status) && err.contains("app-repo-12"), "{err}");
            assert!(err.contains("--force"), "{err}");
            assert!(ops.calls().is_empty(), "{status}: {:?}", ops.calls());
            assert_eq!(
                fs::read_to_string(pair.file(Kind::Worker)).unwrap(),
                old_worker
            );
            assert_eq!(fs::read_to_string(pair.file(Kind::Hub)).unwrap(), old_hub);
            assert!(!bak_path(&pair.file(Kind::Worker)).exists());
            assert!(!bak_path(&pair.file(Kind::Hub)).exists());
            assert!(
                !backup.exists(),
                "a backup of an upgrade that never happened"
            );

            // A dry run says what it would do, also while the worker is busy.
            let dry = UpgradeOpts {
                dry_run: true,
                force: false,
            };
            let out = su(&pair, dry, &backup, &ops).unwrap();
            assert!(out.starts_with("dry run: nothing was changed"), "{out}");
            assert!(out.contains("dev.atr.serve.plist again"), "{out}");
            assert!(out.contains("dev.atr.hub.plist again"), "{out}");
            assert!(out.contains("only when it is idle"), "{out}");
            assert!(ops.calls().is_empty() && !backup.exists());
            assert_eq!(
                fs::read_to_string(pair.file(Kind::Worker)).unwrap(),
                old_worker
            );

            // Only the hub's file is old: the hub is reloaded, the busy
            // worker is left running and is not asked.
            fs::write(
                pair.file(Kind::Worker),
                pair.render(Kind::Worker, "worker", Path::new(UP_BIN)),
            )
            .unwrap();
            let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
            assert_eq!(ops.calls(), vec!["load dev.atr.hub".to_string()], "{out}");
            assert!(out.contains("dev.atr.serve left running"), "{out}");
            assert!(backup.join("hub/hub-state.db").exists());
            assert!(backup.join("worker/state.db").exists());

            // --force is the operator's explicit choice.
            fs::write(pair.file(Kind::Worker), &old_worker).unwrap();
            let forced = UpgradeOpts {
                dry_run: false,
                force: true,
            };
            let out = su(&pair, forced, &backup, &ops).unwrap();
            assert_eq!(
                ops.calls(),
                vec![
                    "load dev.atr.hub".to_string(),
                    "load dev.atr.serve".to_string()
                ],
                "{out}"
            );
            assert!(out.contains("dev.atr.hub left running"), "{out}");
        }
    }

    /// The copy of the state dbs takes time. Work that arrives meanwhile
    /// still holds the reload, and the backup of an upgrade that never
    /// happened is not kept.
    #[test]
    fn service_upgrade_looks_at_the_worker_again_after_the_backup() {
        struct BusyOnSecondLook {
            inner: RecOps,
            looks: std::sync::atomic::AtomicUsize,
            db: PathBuf,
        }
        impl Ops for BusyOnSecondLook {
            fn load(&self, name: &str, file: &Path) -> Result<()> {
                self.inner.load(name, file)
            }
            fn stop(&self, name: &str) {
                self.inner.stop(name)
            }
            fn kick(&self, name: &str) -> Result<()> {
                self.inner.kick(name)
            }
            fn up(&self, _listen: &str) -> bool {
                if self.looks.fetch_add(1, Ordering::SeqCst) == 1 {
                    let db = crate::db::Db::open(&self.db).unwrap();
                    db.upsert_task("late-1", "/repo", None).unwrap();
                    db.set_status("late-1", "queued").unwrap();
                }
                true
            }
            fn wait_up(&self, _: &str, _: Duration) -> bool {
                true
            }
        }
        let home = tempfile::tempdir().unwrap();
        let pair = upgrade_host(home.path(), "127.0.0.1:47444", "127.0.0.1:47445", true);
        install_older(&pair, &[(Kind::Hub, "hub"), (Kind::Worker, "worker")]);
        let old_worker = fs::read_to_string(pair.file(Kind::Worker)).unwrap();
        let backup = home.path().join("service-upgrade-backup");
        // Something else in that folder is not this command's to remove.
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("note.txt"), "mine").unwrap();
        let ops = BusyOnSecondLook {
            inner: RecOps::default(),
            looks: Default::default(),
            db: crate::config::load_config(&pair.worker_cfg)
                .unwrap()
                .state_db,
        };
        let err = su(&pair, UpgradeOpts::default(), &backup, &ops)
            .unwrap_err()
            .to_string();
        assert!(err.contains("late-1"), "{err}");
        assert_eq!(ops.looks.load(Ordering::SeqCst), 2);
        assert!(ops.inner.calls().is_empty());
        assert_eq!(
            fs::read_to_string(pair.file(Kind::Worker)).unwrap(),
            old_worker
        );
        assert!(!backup.join("worker").exists() && !backup.join("hub").exists());
        assert!(!backup.join("backup.json").exists());
        assert_eq!(fs::read_to_string(backup.join("note.txt")).unwrap(), "mine");
    }

    /// The role and the config of an installed service are kept: an upgrade
    /// of a single process does not split it, and a service that runs on
    /// another config stays on it.
    #[test]
    fn service_upgrade_keeps_the_role_and_the_config_of_each_service() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47446", "").on_macos(true);
        let other = write_cfg(&home.path().join("other"), "127.0.0.1:47447", "");
        drop(crate::db::Db::open(&home.path().join("other/data/state.db")).unwrap());
        write_launcher_for(&pair, Path::new(UP_BIN)).unwrap();
        let f = pair.file(Kind::Worker);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        // One process (`both`) on the other config, as an older atr wrote it.
        fs::write(
            &f,
            older(&render_plist_role(
                home.path(),
                Path::new(UP_BIN),
                "dev.atr.serve",
                &other,
                Kind::Worker,
                "both",
            )),
        )
        .unwrap();
        let backup = home.path().join("service-upgrade-backup");
        let ops = RecOps::default();
        let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
        assert_eq!(ops.calls(), vec!["load dev.atr.serve".to_string()], "{out}");
        let got = pair.installed(Kind::Worker).unwrap();
        assert_eq!(got.role.as_deref(), Some("both"));
        assert_eq!(got.config.as_deref(), Some(other.as_path()));
        assert!(!pair.file(Kind::Hub).exists(), "an upgrade added a hub");
        assert!(!pair.hub_cfg.exists(), "an upgrade wrote a hub config");
        assert!(out.contains("ATR_ROLE=both"), "{out}");
        // The state db of the config the service runs on is the one saved.
        assert!(backup.join("worker/state.db").exists(), "{out}");
        assert!(out.contains("other/data/state.db"), "{out}");

        // A file with no ATR_ROLE runs as `both`, and stays that.
        let no_role = fs::read_to_string(&f)
            .unwrap()
            .replace("<string>both</string>", "<string></string>");
        fs::write(&f, &no_role).unwrap();
        assert_eq!(parse_installed(&no_role).role, None);
        su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
        assert_eq!(
            pair.installed(Kind::Worker).unwrap().role.as_deref(),
            Some("both")
        );

        // A role atr does not know is not rewritten into something else.
        let odd = fs::read_to_string(&f)
            .unwrap()
            .replace("<string>both</string>", "<string>primary</string>");
        fs::write(&f, &odd).unwrap();
        let err = su(&pair, UpgradeOpts::default(), &backup, &ops)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ATR_ROLE=primary"), "{err}");
        assert_eq!(fs::read_to_string(&f).unwrap(), odd);
    }

    #[test]
    fn service_upgrade_without_a_service_and_with_an_old_launcher() {
        let home = tempfile::tempdir().unwrap();
        let pair = upgrade_host(home.path(), "127.0.0.1:47448", "127.0.0.1:47449", true);
        let backup = home.path().join("service-upgrade-backup");
        let ops = RecOps::default();
        let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
        assert!(out.contains("no atr service is installed"), "{out}");
        assert!(out.contains("atr service install"), "{out}");
        assert!(ops.calls().is_empty() && !backup.exists());
        assert!(!pair.launcher().exists(), "wrote a launcher for no service");

        // Both files are up to date, but the launcher names another binary:
        // both services are reloaded so they start the installed one.
        touch_services(&pair, &[Kind::Hub, Kind::Worker]);
        for kind in [Kind::Worker, Kind::Hub] {
            fs::write(
                pair.file(kind),
                pair.render(kind, kind.as_str(), Path::new(UP_BIN)),
            )
            .unwrap();
        }
        write_launcher_for(&pair, Path::new("/old/place/atr")).unwrap();
        let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
        assert_eq!(
            ops.calls(),
            vec![
                "load dev.atr.serve".to_string(),
                "load dev.atr.hub".to_string()
            ],
            "{out}"
        );
        assert!(out.contains("new launcher"), "{out}");
        assert!(fs::read_to_string(pair.launcher())
            .unwrap()
            .contains(UP_BIN));
        assert!(
            !bak_path(&pair.file(Kind::Worker)).exists(),
            "the file did not change"
        );
    }

    /// systemd: the same command rewrites the unit files and restarts the
    /// units, `atr` before `atr-hub`.
    #[test]
    fn service_upgrade_on_systemd_rewrites_the_units() {
        let home = tempfile::tempdir().unwrap();
        let pair = upgrade_host(home.path(), "127.0.0.1:47450", "127.0.0.1:47451", false);
        install_older(&pair, &[(Kind::Hub, "hub"), (Kind::Worker, "worker")]);
        let backup = home.path().join("service-upgrade-backup");
        let ops = RecOps::default();
        let out = su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap();
        assert_eq!(
            ops.calls(),
            vec!["load atr".to_string(), "load atr-hub".to_string()],
            "{out}"
        );
        let unit = fs::read_to_string(pair.file(Kind::Worker)).unwrap();
        assert!(unit.contains("Restart=on-failure"), "{unit}");
        assert!(bak_path(&pair.file(Kind::Hub)).ends_with("atr-hub.service.bak"));
        assert!(bak_path(&pair.file(Kind::Hub)).exists());
        assert!(backup.join("hub/hub-state.db").exists());
    }

    /// A worker that does not load stops the upgrade before the hub, and the
    /// error says where the file from before is.
    #[test]
    fn service_upgrade_stops_before_the_hub_when_the_worker_does_not_load() {
        let home = tempfile::tempdir().unwrap();
        let pair = upgrade_host(home.path(), "127.0.0.1:47452", "127.0.0.1:47453", true);
        install_older(&pair, &[(Kind::Hub, "hub"), (Kind::Worker, "worker")]);
        let old_hub = fs::read_to_string(pair.file(Kind::Hub)).unwrap();
        let backup = home.path().join("service-upgrade-backup");
        let ops = RecOps::default();
        *ops.fail.lock().unwrap() = Some("dev.atr.serve".into());
        let err = format!(
            "{:#}",
            su(&pair, UpgradeOpts::default(), &backup, &ops).unwrap_err()
        );
        assert!(err.contains("did not load"), "{err}");
        assert!(err.contains("dev.atr.serve.plist.bak"), "{err}");
        assert!(ops.calls().is_empty(), "{:?}", ops.calls());
        assert_eq!(fs::read_to_string(pair.file(Kind::Hub)).unwrap(), old_hub);
        // The state dbs saved before the first reload are still there.
        assert!(backup.join("worker/state.db").exists());
    }

    /// #289: which session types an installed plist is limited to.
    #[test]
    fn session_types_of_a_plist() {
        let home = Path::new("/Users/me");
        let pair = mac_pair(home);
        let text = pair.render(Kind::Worker, "worker", Path::new("/opt/bin/atr"));
        assert_eq!(limit_load_session_types(&text), vec!["Aqua"]);
        let hub = pair.render(Kind::Hub, "hub", Path::new("/opt/bin/atr"));
        assert_eq!(limit_load_session_types(&hub), vec!["Aqua"]);
        // A single string is the other form launchd accepts.
        let one = "<key>LimitLoadToSessionType</key>\n<string>Aqua</string>\n<key>Label</key><string>x</string>";
        assert_eq!(limit_load_session_types(one), vec!["Aqua"]);
        let two = "<key>LimitLoadToSessionType</key><array><string>Aqua</string><string> Background </string></array><key>Label</key><string>x</string>";
        assert_eq!(limit_load_session_types(two), vec!["Aqua", "Background"]);
        assert!(limit_load_session_types("<key>Label</key><string>Aqua</string>").is_empty());
        assert!(
            limit_load_session_types(&render_unit(&pair.worker_cfg, Kind::Worker, "worker"))
                .is_empty()
        );
    }

    /// #289: the answer of `defaults read … autoLoginUser`.
    #[test]
    fn auto_login_reads_the_answer_of_defaults() {
        assert_eq!(
            auto_login_from(true, "alice\n", ""),
            AutoLogin::User("alice".into())
        );
        assert_eq!(auto_login_from(true, "\n", ""), AutoLogin::Off);
        // The key is not set: macOS 27 and older releases word it differently.
        assert_eq!(
            auto_login_from(
                false,
                "",
                "Error: Could not find key 'autoLoginUser' in domain 'com.apple.loginwindow'.\n"
            ),
            AutoLogin::Off
        );
        assert_eq!(
            auto_login_from(
                false,
                "",
                "2026-12-04 20:00:00.000 defaults[1:2] \nThe domain/default pair of (/Library/Preferences/com.apple.loginwindow, autoLoginUser) does not exist\n"
            ),
            AutoLogin::Off
        );
        assert_eq!(
            auto_login_from(false, "", "permission denied\nmore"),
            AutoLogin::Unknown("permission denied".into())
        );
        assert!(matches!(
            auto_login_from(false, "", ""),
            AutoLogin::Unknown(_)
        ));
        assert!(AUTO_LOGIN_CHECK.ends_with("com.apple.loginwindow autoLoginUser"));
        // The name of the user running the tests can be read.
        assert!(user_name().is_some_and(|n| !n.is_empty()));
    }
}
