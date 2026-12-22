//! Opt-in worker checks for macOS prompts waiting on a human and daily CLI
//! login health (#510).
//!
//! Both checks live under `[prompt_alert]` in the worker's `config.toml` and
//! default to off (`enabled = false`, `login_check = false`). The worker runs
//! the checks locally and includes their state on its existing `[hub_report]`
//! reports to the hub. Only the hub sends notifications (text only, through
//! its Telegram and Slack bot).
//!
//! No screen capture code, no screenshot setting, and no Screen Recording or
//! Accessibility permission request exists anywhere in this module.

pub mod detect;
pub mod hub;
pub mod login;

#[cfg(test)]
mod tests;

use crate::app::Shared;
use anyhow::{bail, Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use hub::{flush_hub_alerts, take_report};

// ----------------------------------------------------------------- settings

pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(5 * 60);
const MIN_INTERVAL: Duration = Duration::from_secs(60);
const MAX_INTERVAL: Duration = Duration::from_secs(60 * 60);

pub const DEFAULT_LOGIN_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const MIN_LOGIN_INTERVAL: Duration = Duration::from_secs(60);
const MAX_LOGIN_INTERVAL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub const DEFAULT_LOGIN_WARN_BEFORE: Duration = Duration::from_secs(72 * 60 * 60);
const MIN_LOGIN_WARN_BEFORE: Duration = Duration::from_secs(60 * 60);
const MAX_LOGIN_WARN_BEFORE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// `[prompt_alert]` as written in the worker's `config.toml`. Both checks are
/// opt-in and off by default.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawPromptAlert {
    /// Per-worker opt-in for macOS human-prompt detection; off by default.
    #[serde(default)]
    pub enabled: bool,
    /// How often the worker checks its Mac for open prompts. Default `5m`
    /// (`1m` to `1h`).
    #[serde(default)]
    pub interval: String,
    /// Per-worker opt-in for the daily CLI login health check; off by default.
    #[serde(default)]
    pub login_check: bool,
    /// How often the worker checks saved CLI logins. Default `24h` (`1m` to `7d`).
    #[serde(default)]
    pub login_interval: String,
    /// Report a login that expires within this duration. Default `72h` (`1h` to `30d`).
    #[serde(default)]
    pub login_warn_before: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub interval: Duration,
    pub login_check: bool,
    pub login_interval: Duration,
    pub login_warn_before: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval: DEFAULT_INTERVAL,
            login_check: false,
            login_interval: DEFAULT_LOGIN_INTERVAL,
            login_warn_before: DEFAULT_LOGIN_WARN_BEFORE,
        }
    }
}

pub fn parse_settings(raw: RawPromptAlert) -> Result<Settings> {
    let interval = if raw.interval.trim().is_empty() {
        DEFAULT_INTERVAL
    } else {
        let d =
            crate::duration::parse_duration(&raw.interval).context("[prompt_alert] interval")?;
        if d < MIN_INTERVAL || d > MAX_INTERVAL {
            bail!("[prompt_alert] interval must be between 1m and 1h");
        }
        d
    };
    let login_interval = if raw.login_interval.trim().is_empty() {
        DEFAULT_LOGIN_INTERVAL
    } else {
        let d = crate::duration::parse_duration(&raw.login_interval)
            .context("[prompt_alert] login_interval")?;
        if d < MIN_LOGIN_INTERVAL || d > MAX_LOGIN_INTERVAL {
            bail!("[prompt_alert] login_interval must be between 1m and 7d");
        }
        d
    };
    let login_warn_before = if raw.login_warn_before.trim().is_empty() {
        DEFAULT_LOGIN_WARN_BEFORE
    } else {
        let d = crate::duration::parse_duration(&raw.login_warn_before)
            .context("[prompt_alert] login_warn_before")?;
        if d < MIN_LOGIN_WARN_BEFORE || d > MAX_LOGIN_WARN_BEFORE {
            bail!("[prompt_alert] login_warn_before must be between 1h and 30d");
        }
        d
    };
    Ok(Settings {
        enabled: raw.enabled,
        interval,
        login_check: raw.login_check,
        login_interval,
        login_warn_before,
    })
}

// ----------------------------------------------------------------- wire

/// Kinds of macOS prompts that wait on a human.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptKind {
    AuthPrompt,
    KeychainPrompt,
    PermissionPrompt,
    UpdatePrompt,
    Loginwindow,
}

impl PromptKind {
    pub const ALL: &[PromptKind] = &[
        PromptKind::AuthPrompt,
        PromptKind::KeychainPrompt,
        PromptKind::PermissionPrompt,
        PromptKind::UpdatePrompt,
        PromptKind::Loginwindow,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            PromptKind::AuthPrompt => "auth_prompt",
            PromptKind::KeychainPrompt => "keychain_prompt",
            PromptKind::PermissionPrompt => "permission_prompt",
            PromptKind::UpdatePrompt => "update_prompt",
            PromptKind::Loginwindow => "loginwindow",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "auth_prompt" => Some(PromptKind::AuthPrompt),
            "keychain_prompt" => Some(PromptKind::KeychainPrompt),
            "permission_prompt" => Some(PromptKind::PermissionPrompt),
            "update_prompt" => Some(PromptKind::UpdatePrompt),
            "loginwindow" => Some(PromptKind::Loginwindow),
            _ => None,
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            PromptKind::AuthPrompt => "password / authorization dialog",
            PromptKind::KeychainPrompt => "keychain access / unlock dialog",
            PromptKind::PermissionPrompt => "permission dialog",
            PromptKind::UpdatePrompt => "software-update / restart popup",
            PromptKind::Loginwindow => "login window",
        }
    }
}

/// One active prompt reported by a worker, with the UTC time the worker first
/// observed it (RFC 3339).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptState {
    pub kind: String,
    pub first_seen: String,
}

/// Login health status for one agent CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    Ok,
    Expiring,
    Expired,
    LoggedOut,
    Unknown,
}

impl LoginState {
    pub fn as_str(self) -> &'static str {
        match self {
            LoginState::Ok => "ok",
            LoginState::Expiring => "expiring",
            LoginState::Expired => "expired",
            LoginState::LoggedOut => "logged_out",
            LoginState::Unknown => "unknown",
        }
    }
}

/// Checked login status for one CLI on a worker. Never contains token,
/// refresh-token, or API-key values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginStatus {
    pub cli: String,
    pub state: LoginState,
    /// Expiry time in RFC 3339 UTC, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

// ------------------------------------------------------------ worker state

/// Tracks `first_seen` timestamps across prompt polls on a worker.
#[derive(Debug, Default)]
pub struct PromptTracker {
    active: BTreeMap<PromptKind, String>,
}

impl PromptTracker {
    /// Update active prompts from a fresh detection pass. Keeps the original
    /// `first_seen` timestamp for prompts that remain open and drops cleared
    /// ones.
    pub fn update(&mut self, detected: &[PromptKind], now: Timestamp) -> Vec<PromptState> {
        let now_str = crate::rfc3339::secs(now);
        let mut next = BTreeMap::new();
        for &kind in detected {
            let first_seen = self
                .active
                .get(&kind)
                .cloned()
                .unwrap_or_else(|| now_str.clone());
            next.insert(kind, first_seen);
        }
        self.active = next;
        self.active
            .iter()
            .map(|(k, ts)| PromptState {
                kind: k.as_str().to_string(),
                first_seen: ts.clone(),
            })
            .collect()
    }

    pub fn clear(&mut self) {
        self.active.clear();
    }
}

#[derive(Debug, Default)]
struct CachedSnapshot {
    prompt_state: Option<Vec<PromptState>>,
    login_health: Option<Vec<LoginStatus>>,
    rev: u64,
}

/// Runtime cache on [`Shared`] bridging the worker check loop and
/// `hub_report::Reporter`.
#[derive(Default)]
pub struct WorkerCache {
    inner: Mutex<CachedSnapshot>,
}

impl WorkerCache {
    /// Snapshot `(prompt_state, login_health, revision)` for a hub report.
    pub fn snapshot(&self) -> (Option<Vec<PromptState>>, Option<Vec<LoginStatus>>, u64) {
        let g = crate::util::lock_or_recover(&self.inner);
        (g.prompt_state.clone(), g.login_health.clone(), g.rev)
    }

    /// Current revision counter (bumped whenever prompt or login state changes).
    pub fn revision(&self) -> u64 {
        crate::util::lock_or_recover(&self.inner).rev
    }

    pub fn set_prompt_state(&self, state: Option<Vec<PromptState>>) {
        let mut g = crate::util::lock_or_recover(&self.inner);
        if g.prompt_state != state {
            g.prompt_state = state;
            g.rev = g.rev.wrapping_add(1);
        }
    }

    pub fn set_login_health(&self, state: Option<Vec<LoginStatus>>) {
        let mut g = crate::util::lock_or_recover(&self.inner);
        if g.login_health != state {
            g.login_health = state;
            g.rev = g.rev.wrapping_add(1);
        }
    }
}

/// Pure worker-side controller for prompt and login checks, usable both by
/// [`worker_loop`] and directly in tests with fake sources.
pub struct WorkerController {
    tracker: PromptTracker,
    is_macos: bool,
    logged_non_macos: bool,
    logged_windows_unavailable: bool,
    last_prompt_check: Option<Instant>,
    last_login_check: Option<Instant>,
}

impl WorkerController {
    pub fn new(is_macos: bool) -> Self {
        Self {
            tracker: PromptTracker::default(),
            is_macos,
            logged_non_macos: false,
            logged_windows_unavailable: false,
            last_prompt_check: None,
            last_login_check: None,
        }
    }

    /// Run one prompt-check tick if enabled and due. Never sends notifications
    /// itself; only updates `cache`.
    pub fn tick_prompts(
        &mut self,
        settings: &Settings,
        source: &dyn detect::DesktopSource,
        cache: &WorkerCache,
        now: Timestamp,
        monotonic: Instant,
    ) {
        if !settings.enabled {
            self.tracker.clear();
            self.last_prompt_check = None;
            self.logged_non_macos = false;
            self.logged_windows_unavailable = false;
            cache.set_prompt_state(None);
            return;
        }
        if !self.is_macos {
            if !self.logged_non_macos {
                tracing::info!(
                    "[prompt_alert] enabled is set on a non-macOS host; macOS prompt detection is ignored"
                );
                self.logged_non_macos = true;
            }
            cache.set_prompt_state(None);
            return;
        }
        let due = self
            .last_prompt_check
            .is_none_or(|t| monotonic.saturating_duration_since(t) >= settings.interval);
        if !due {
            return;
        }
        self.last_prompt_check = Some(monotonic);
        let res = detect::detect_prompts(source);
        if res.windows_unavailable {
            if !self.logged_windows_unavailable {
                tracing::info!(
                    "[prompt_alert] window list unavailable (outside GUI session?); falling back to process/console checks (auth_prompt, loginwindow)"
                );
                self.logged_windows_unavailable = true;
            }
        } else {
            self.logged_windows_unavailable = false;
        }
        let states = self.tracker.update(&res.active, now);
        cache.set_prompt_state(Some(states));
    }

    /// Run one login-health tick if enabled and due. Runs on both macOS and
    /// Linux. Never sends notifications itself; only updates `cache`.
    pub fn tick_logins(
        &mut self,
        settings: &Settings,
        providers: &[crate::config::Provider],
        source: &dyn login::LoginStatusSource,
        cache: &WorkerCache,
        now: Timestamp,
        monotonic: Instant,
    ) {
        if !settings.login_check {
            self.last_login_check = None;
            cache.set_login_health(None);
            return;
        }
        let due = self
            .last_login_check
            .is_none_or(|t| monotonic.saturating_duration_since(t) >= settings.login_interval);
        if !due {
            return;
        }
        self.last_login_check = Some(monotonic);
        let statuses = login::check_logins(providers, source, now, settings.login_warn_before);
        cache.set_login_health(Some(statuses));
    }
}

/// Worker background loop for `[prompt_alert]` (macOS prompt detection and
/// daily CLI login health). Idle unless `enabled` or `login_check` is on.
/// Never sends chat messages directly; only updates [`Shared::prompt_alert`]
/// so `hub_report` carries the state to the hub.
pub async fn worker_loop(shared: Arc<Shared>) {
    let mut ctrl = WorkerController::new(cfg!(target_os = "macos"));
    let desktop_src = Arc::new(detect::MacosDesktopSource);
    let login_src = Arc::new(login::RealLoginStatusSource::system());
    loop {
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        let settings = cfg.prompt_alert.clone();
        let providers = cfg.providers.clone();
        let s = shared.clone();
        let dsrc = desktop_src.clone();
        let lsrc = login_src.clone();
        let res = tokio::task::spawn_blocking(move || {
            let now = Timestamp::now();
            let mono = Instant::now();
            ctrl.tick_prompts(&settings, dsrc.as_ref(), &s.caches.prompt_alert, now, mono);
            ctrl.tick_logins(
                &settings,
                &providers,
                lsrc.as_ref(),
                &s.caches.prompt_alert,
                now,
                mono,
            );
            ctrl
        })
        .await;
        ctrl = match res {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("prompt_alert tick panicked: {e}");
                WorkerController::new(cfg!(target_os = "macos"))
            }
        };
        // Wake periodically (at most every 30s) so config reloads take effect
        // promptly while checks still honour their configured intervals.
        let sleep_for = Duration::from_secs(30);
        tokio::time::sleep(sleep_for).await;
    }
}
