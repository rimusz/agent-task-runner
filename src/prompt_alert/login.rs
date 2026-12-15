//! Daily CLI login health check for a worker's enabled agent CLIs (#510).
//!
//! Checks the saved logins of enabled `claude`, `grok`, `codex`, `cursor`,
//! `agy` (Antigravity), and `opencode` providers. Reuses credential/expiry
//! parsers from [`crate::auth_probe`] where they fit and adds `agy` and
//! `opencode`.
//!
//! No token, refresh-token, or API-key value is ever printed, logged, stored,
//! or returned in [`LoginStatus`]. An unreadable login status (for example a
//! locked login keychain or an unreadable credential file) is reported as
//! [`LoginState::Unknown`], never as logged out.

use super::{LoginState, LoginStatus};
use crate::auth_probe;
use crate::config::Provider;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Agent CLIs covered by the daily login health check, in stable order.
pub const SUPPORTED_CLIS: &[&str] = &["claude", "grok", "codex", "cursor", "agy", "opencode"];

/// Source of saved CLI login status. Production reads local credential files
/// and macOS keychain metadata; tests inject a fake implementation.
pub trait LoginStatusSource: Send + Sync {
    fn check(
        &self,
        cli: &str,
        providers: &[Provider],
        now: Timestamp,
        warn_before: Duration,
    ) -> LoginStatus;
}

/// Enabled agent CLIs to check for a worker, deduplicated and in stable order.
/// Local server providers (such as `spark` or `ollama`) have no cloud CLI
/// login and are skipped.
pub fn enabled_clis(providers: &[Provider]) -> Vec<&'static str> {
    let mut out = Vec::new();
    for &cli in SUPPORTED_CLIS {
        let has = providers.iter().any(|p| {
            p.enabled
                && p.kind == cli
                && !crate::dashboard::spark_usage_hidden(&p.name, &p.preset, &p.model)
                && !crate::config::is_ollama_model(&p.preset, &p.model)
        });
        if has {
            out.push(cli);
        }
    }
    out
}

/// Check every enabled supported CLI using `source`.
pub fn check_logins(
    providers: &[Provider],
    source: &dyn LoginStatusSource,
    now: Timestamp,
    warn_before: Duration,
) -> Vec<LoginStatus> {
    enabled_clis(providers)
        .into_iter()
        .map(|cli| source.check(cli, providers, now, warn_before))
        .collect()
}

// ------------------------------------------------------ real status source

/// Production CLI login reader.
///
/// `allow_keychain` is `false` when `$HOME` is not the user's real passwd home
/// (e.g. isolated tests), so tests never read the host's real login keychain.
pub struct RealLoginStatusSource {
    home: PathBuf,
    allow_keychain: bool,
    env_override: Option<std::collections::HashMap<String, String>>,
    allow_cli_exec: bool,
}

impl RealLoginStatusSource {
    pub fn system() -> Self {
        Self {
            home: auth_probe::probe_home(),
            allow_keychain: crate::service::home_is_real(),
            env_override: None,
            allow_cli_exec: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        home: PathBuf,
        env_override: std::collections::HashMap<String, String>,
    ) -> Self {
        Self {
            home,
            allow_keychain: false,
            env_override: Some(env_override),
            allow_cli_exec: false,
        }
    }

    fn env_val(&self, name: &str) -> Option<String> {
        if let Some(map) = &self.env_override {
            return map.get(name).cloned().filter(|v| !v.trim().is_empty());
        }
        std::env::var(name).ok().filter(|v| !v.trim().is_empty())
    }

    fn env_set(&self, name: &str) -> bool {
        self.env_val(name).is_some()
    }
}

impl LoginStatusSource for RealLoginStatusSource {
    fn check(
        &self,
        cli: &str,
        providers: &[Provider],
        now: Timestamp,
        warn_before: Duration,
    ) -> LoginStatus {
        let warn = SignedDuration::from_secs(warn_before.as_secs() as i64);
        let (state, expires_at) = match cli {
            "claude" => self.check_claude(now, warn),
            "grok" => self.check_grok(now, warn),
            "codex" => self.check_codex(now, warn),
            "cursor" => self.check_cursor(now, warn),
            "agy" => self.check_agy(now, warn),
            "opencode" => self.check_opencode(providers, now, warn),
            _ => (LoginState::Unknown, None),
        };
        LoginStatus {
            cli: cli.to_string(),
            state,
            expires_at,
        }
    }
}

impl RealLoginStatusSource {
    fn check_claude(&self, now: Timestamp, warn: SignedDuration) -> (LoginState, Option<String>) {
        let env_set = self.env_set("CLAUDE_CODE_OAUTH_TOKEN");
        let path = self.home.join(".claude/.credentials.json");
        let v = match read_json_optional(&path) {
            JsonFile::Missing => {
                return if env_set {
                    (LoginState::Ok, None)
                } else {
                    (LoginState::LoggedOut, None)
                };
            }
            JsonFile::Unreadable => {
                return if env_set {
                    (LoginState::Ok, None)
                } else {
                    (LoginState::Unknown, None)
                };
            }
            JsonFile::Ok(v) => v,
        };
        let oauth = v.get("claudeAiOauth");
        let has_access = oauth
            .and_then(|o| o.get("accessToken"))
            .and_then(Value::as_str)
            .is_some_and(|t| !t.trim().is_empty());
        if !has_access && !env_set {
            return (LoginState::LoggedOut, None);
        }
        if env_set && !has_access {
            return (LoginState::Ok, None);
        }
        let exp = oauth
            .and_then(auth_probe::claude_expiry)
            .filter(|t| t.as_second() > 0);
        classify_expiry(exp, now, warn)
    }

    fn check_grok(&self, now: Timestamp, warn: SignedDuration) -> (LoginState, Option<String>) {
        let path = [".grok/auth.json", ".config/grok/credentials.json"]
            .into_iter()
            .map(|rel| self.home.join(rel))
            .find(|p| p.exists());
        let Some(path) = path else {
            return (LoginState::LoggedOut, None);
        };
        let v = match read_json_optional(&path) {
            JsonFile::Missing => return (LoginState::LoggedOut, None),
            JsonFile::Unreadable => return (LoginState::Unknown, None),
            JsonFile::Ok(v) => v,
        };
        let v = auth_probe::grok_token_object(&v);
        let refresh = v
            .get("refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.trim().is_empty());
        let exp = auth_probe::grok_expiry(v);
        if !refresh && exp.is_none() && !auth_probe::has_access(v) {
            return (LoginState::LoggedOut, None);
        }
        if refresh {
            return (LoginState::Ok, exp.map(crate::rfc3339::secs));
        }
        classify_expiry(exp, now, warn)
    }

    fn check_codex(&self, now: Timestamp, warn: SignedDuration) -> (LoginState, Option<String>) {
        let path = self.home.join(".codex/auth.json");
        let v = match read_json_optional(&path) {
            JsonFile::Missing => return (LoginState::LoggedOut, None),
            JsonFile::Unreadable => return (LoginState::Unknown, None),
            JsonFile::Ok(v) => v,
        };
        let api_key = v
            .get("OPENAI_API_KEY")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.trim().is_empty());
        let access = v
            .pointer("/tokens/access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty());
        if access.is_none() && api_key {
            return (LoginState::Ok, None);
        }
        let Some(access) = access else {
            return (LoginState::LoggedOut, None);
        };
        let refresh = v
            .pointer("/tokens/refresh_token")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty());
        if refresh {
            return (LoginState::Ok, None);
        }
        let exp =
            crate::plan_usage::jwt_exp_unix(access).and_then(|s| Timestamp::from_second(s).ok());
        classify_expiry(exp, now, warn)
    }

    fn check_cursor(&self, now: Timestamp, warn: SignedDuration) -> (LoginState, Option<String>) {
        #[cfg(target_os = "macos")]
        {
            if !self.allow_keychain {
                return (LoginState::Unknown, None);
            }
            match auth_probe::cursor_keychain(now) {
                auth_probe::CursorKey::Usable { expires } => classify_expiry(expires, now, warn),
                auth_probe::CursorKey::Refreshable => (LoginState::Ok, None),
                auth_probe::CursorKey::Locked => (LoginState::Unknown, None),
                auth_probe::CursorKey::Missing => (LoginState::LoggedOut, None),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (now, warn);
            // Cursor stores credentials in OS-specific keychains on Linux;
            // without reading that keyring we cannot safely claim logged_out.
            (LoginState::Unknown, None)
        }
    }

    fn check_agy(&self, now: Timestamp, warn: SignedDuration) -> (LoginState, Option<String>) {
        let settings = self.home.join(".gemini/antigravity-cli/settings.json");
        if let JsonFile::Ok(v) = read_json_optional(&settings) {
            if v.get("modelProvider").and_then(Value::as_str) == Some("gemini") {
                return if self.env_set("GEMINI_API_KEY") {
                    (LoginState::Ok, None)
                } else {
                    (LoginState::LoggedOut, None)
                };
            }
        }
        if let Some(adc) = self.env_val("AGY_ADC_AUTH") {
            if matches!(
                adc.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            ) {
                return (LoginState::Ok, None);
            }
        }
        #[cfg(target_os = "macos")]
        if self.allow_keychain {
            match macos_agy_keychain_presence() {
                KeychainPresence::Present => return (LoginState::Ok, None),
                KeychainPresence::Locked | KeychainPresence::Error => {
                    return (LoginState::Unknown, None);
                }
                KeychainPresence::Missing => {}
            }
        }
        let oauth_path = self.home.join(".gemini/oauth_creds.json");
        match read_json_optional(&oauth_path) {
            JsonFile::Ok(v) => {
                let has_access = v
                    .get("access_token")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.trim().is_empty());
                let has_refresh = v
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.trim().is_empty());
                if !has_access && !has_refresh {
                    return (LoginState::LoggedOut, None);
                }
                if has_refresh {
                    return (LoginState::Ok, None);
                }
                let exp = parse_timestamp_field(&v, &["expiry_date", "expires_at", "expiresAt"]);
                classify_expiry(exp, now, warn)
            }
            JsonFile::Unreadable => (LoginState::Unknown, None),
            JsonFile::Missing => {
                if cfg!(target_os = "macos") && self.allow_keychain {
                    // Keychain was checked and item was not found, and no
                    // oauth_creds file exists.
                    (LoginState::LoggedOut, None)
                } else {
                    // Keyring could not be inspected; report unknown rather
                    // than falsely paging logged_out.
                    (LoginState::Unknown, None)
                }
            }
        }
    }

    fn check_opencode(
        &self,
        providers: &[Provider],
        now: Timestamp,
        warn: SignedDuration,
    ) -> (LoginState, Option<String>) {
        let oc_providers: Vec<&Provider> = providers
            .iter()
            .filter(|p| {
                p.enabled
                    && p.kind == "opencode"
                    && !crate::dashboard::spark_usage_hidden(&p.name, &p.preset, &p.model)
                    && !crate::config::is_ollama_model(&p.preset, &p.model)
            })
            .collect();
        if !oc_providers.is_empty()
            && oc_providers.iter().all(|p| {
                crate::presets::builtin(&p.preset).is_some_and(|bp| match bp.env_key {
                    None => true,
                    Some(k) => self.env_set(k),
                })
            })
        {
            return (LoginState::Ok, None);
        }

        let auth_path = self
            .env_val("XDG_DATA_HOME")
            .map(|d| PathBuf::from(d).join("opencode/auth.json"))
            .filter(|p| p.exists())
            .unwrap_or_else(|| self.home.join(".local/share/opencode/auth.json"));

        match read_json_optional(&auth_path) {
            JsonFile::Ok(v) => {
                let wanted: Vec<&str> = oc_providers
                    .iter()
                    .filter_map(|p| crate::presets::builtin(&p.preset).map(|bp| bp.oc_provider))
                    .collect();
                parse_opencode_auth_json(&v, &wanted, now, warn)
            }
            JsonFile::Unreadable => (LoginState::Unknown, None),
            JsonFile::Missing => {
                if !self.allow_cli_exec {
                    return (LoginState::LoggedOut, None);
                }
                let cli = oc_providers
                    .first()
                    .map(|p| p.cli.as_path())
                    .unwrap_or_else(|| Path::new("opencode"));
                check_opencode_cli(cli)
            }
        }
    }
}

enum JsonFile {
    Missing,
    Unreadable,
    Ok(Value),
}

fn read_json_optional(path: &Path) -> JsonFile {
    if !path.exists() {
        return JsonFile::Missing;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return JsonFile::Unreadable;
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(v) => JsonFile::Ok(v),
        Err(_) => JsonFile::Unreadable,
    }
}

fn classify_expiry(
    exp: Option<Timestamp>,
    now: Timestamp,
    warn: SignedDuration,
) -> (LoginState, Option<String>) {
    match exp {
        Some(t) if t <= now => (LoginState::Expired, Some(crate::rfc3339::secs(t))),
        Some(t) if t <= now + warn => (LoginState::Expiring, Some(crate::rfc3339::secs(t))),
        Some(t) => (LoginState::Ok, Some(crate::rfc3339::secs(t))),
        None => (LoginState::Ok, None),
    }
}

fn parse_timestamp_field(v: &Value, keys: &[&str]) -> Option<Timestamp> {
    for k in keys {
        let Some(raw) = v.get(*k) else {
            continue;
        };
        if let Some(n) = auth_probe::num_i64(raw) {
            if n <= 0 {
                continue;
            }
            let secs = if n > 10_000_000_000 { n / 1000 } else { n };
            if let Ok(t) = Timestamp::from_second(secs) {
                return Some(t);
            }
        }
        if let Some(s) = raw.as_str() {
            if let Some(t) = crate::rfc3339::parse(s) {
                return Some(t);
            }
        }
    }
    None
}

/// Inspect OpenCode's `auth.json` object (`{ "<provider>": { ... } }`).
/// Never logs or returns any key/token values.
fn parse_opencode_auth_json(
    v: &Value,
    wanted_providers: &[&str],
    now: Timestamp,
    warn: SignedDuration,
) -> (LoginState, Option<String>) {
    let Some(map) = v.as_object() else {
        return (LoginState::Unknown, None);
    };
    if map.is_empty() {
        return (LoginState::LoggedOut, None);
    }
    let entries: Vec<&Value> = if !wanted_providers.is_empty() {
        let matched: Vec<&Value> = wanted_providers
            .iter()
            .filter_map(|name| map.get(*name))
            .collect();
        if matched.is_empty() {
            return (LoginState::LoggedOut, None);
        }
        matched
    } else {
        map.values().collect()
    };

    let mut worst = (LoginState::Ok, None);
    for entry in entries {
        let cur = inspect_opencode_entry(entry, now, warn);
        if state_severity(cur.0) > state_severity(worst.0) {
            worst = cur;
        }
    }
    worst
}

fn inspect_opencode_entry(
    entry: &Value,
    now: Timestamp,
    warn: SignedDuration,
) -> (LoginState, Option<String>) {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    let nonempty_str = |k: &str| {
        entry
            .get(k)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    if kind == "api" {
        return if nonempty_str("key") {
            (LoginState::Ok, None)
        } else {
            (LoginState::LoggedOut, None)
        };
    }
    let has_refresh = nonempty_str("refresh") || nonempty_str("refresh_token");
    let has_access = nonempty_str("access")
        || nonempty_str("access_token")
        || nonempty_str("key")
        || nonempty_str("token")
        || nonempty_str("apiKey");
    if !has_access && !has_refresh {
        return (LoginState::LoggedOut, None);
    }
    if has_refresh {
        return (LoginState::Ok, None);
    }
    let exp = parse_timestamp_field(entry, &["expires", "expires_at", "expiresAt"]);
    classify_expiry(exp, now, warn)
}

fn state_severity(s: LoginState) -> u8 {
    match s {
        LoginState::Ok => 0,
        LoginState::Unknown => 1,
        LoginState::Expiring => 2,
        LoginState::LoggedOut => 3,
        LoginState::Expired => 4,
    }
}

fn check_opencode_cli(cli: &Path) -> (LoginState, Option<String>) {
    let mut cmd = std::process::Command::new(cli);
    cmd.args(["auth", "list"])
        .stdin(std::process::Stdio::null());
    let Ok(out) = crate::util::output_with_timeout(&mut cmd, Duration::from_secs(5)) else {
        return (LoginState::Unknown, None);
    };
    if !out.status.success() {
        return (LoginState::Unknown, None);
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let low = text.to_ascii_lowercase();
    if text.trim().is_empty() || low.contains("no provider") || low.contains("not logged") {
        (LoginState::LoggedOut, None)
    } else {
        (LoginState::Ok, None)
    }
}

#[cfg(target_os = "macos")]
enum KeychainPresence {
    Present,
    Missing,
    Locked,
    Error,
}

/// Presence check only for `agy`'s login-keychain item (`-s gemini -a antigravity`).
/// Never passes `-w` or `-g`, so the secret is never read or printed.
#[cfg(target_os = "macos")]
fn macos_agy_keychain_presence() -> KeychainPresence {
    let mut cmd = std::process::Command::new("/usr/bin/security");
    cmd.args(["find-generic-password", "-s", "gemini", "-a", "antigravity"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let Ok(out) = crate::util::output_with_timeout(&mut cmd, Duration::from_secs(5)) else {
        return KeychainPresence::Error;
    };
    if out.status.success() {
        return KeychainPresence::Present;
    }
    match out.status.code() {
        Some(36) => KeychainPresence::Locked,
        Some(44) => KeychainPresence::Missing,
        _ => KeychainPresence::Error,
    }
}
