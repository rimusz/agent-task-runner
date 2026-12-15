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
//! [`LoginState::Unknown`], never as logged out. Keychain checks on macOS are
//! presence-only (never `-w` / `-g`) with a bounded timeout so they never
//! block or trigger a macOS keychain dialog.

use super::{LoginState, LoginStatus};
use crate::auth_probe;
use crate::config::Provider;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Agent CLIs covered by the daily login health check, in stable order.
pub const SUPPORTED_CLIS: &[&str] = &["claude", "grok", "codex", "cursor", "agy", "opencode"];

/// Bounded timeout for any external CLI or macOS `security` invocation.
const PROBE_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Source of saved CLI login status. Production reads local credential files
/// and bounded presence-only keychain checks; tests inject a fake source.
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

    #[cfg(test)]
    pub(crate) fn with_cli_exec(mut self, allow: bool) -> Self {
        self.allow_cli_exec = allow;
        self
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
            "cursor" => self.check_cursor(providers),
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

    fn check_cursor(&self, providers: &[Provider]) -> (LoginState, Option<String>) {
        if self.env_set("CURSOR_API_KEY") {
            return (LoginState::Ok, None);
        }
        #[cfg(target_os = "macos")]
        {
            let _ = providers;
            if !self.allow_keychain {
                return (LoginState::Unknown, None);
            }
            // Presence-only keychain checks (no `-w` / `-g`, bounded timeout)
            // so this never reads secret bytes and never raises a keychain
            // access dialog.
            let access = macos_keychain_presence("cursor-access-token", "cursor-user");
            if access == KeychainPresence::Present {
                return (LoginState::Ok, None);
            }
            let refresh = macos_keychain_presence("cursor-refresh-token", "cursor-user");
            (classify_cursor_keychain(access, refresh), None)
        }
        #[cfg(not(target_os = "macos"))]
        {
            if !self.allow_cli_exec {
                return (LoginState::Unknown, None);
            }
            let cli = providers
                .iter()
                .find(|p| p.enabled && p.kind == "cursor")
                .map(|p| p.cli.as_path())
                .unwrap_or_else(|| Path::new("cursor-agent"));
            (check_cursor_cli_status(cli), None)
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
            match macos_keychain_presence("gemini", "antigravity") {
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

        // Only providers that are NOT already satisfied by their preset env_key
        // (or local-only presets with env_key == None) need saved auth.json /
        // `opencode auth list` credentials.
        let need_saved_auth: Vec<&Provider> = oc_providers
            .iter()
            .copied()
            .filter(|p| {
                !crate::presets::builtin(&p.preset).is_some_and(|bp| match bp.env_key {
                    None => true,
                    Some(k) => self.env_set(k),
                })
            })
            .collect();
        if !oc_providers.is_empty() && need_saved_auth.is_empty() {
            return (LoginState::Ok, None);
        }

        let mut wanted: Vec<&str> = Vec::new();
        for p in &need_saved_auth {
            if let Some(bp) = crate::presets::builtin(&p.preset) {
                if !wanted.contains(&bp.oc_provider) {
                    wanted.push(bp.oc_provider);
                }
            }
        }

        let auth_path = self
            .env_val("XDG_DATA_HOME")
            .map(|d| PathBuf::from(d).join("opencode/auth.json"))
            .filter(|p| p.exists())
            .unwrap_or_else(|| self.home.join(".local/share/opencode/auth.json"));

        match read_json_optional(&auth_path) {
            JsonFile::Ok(v) => parse_opencode_auth_json(&v, &wanted, now, warn),
            JsonFile::Unreadable => (LoginState::Unknown, None),
            JsonFile::Missing => {
                if !self.allow_cli_exec {
                    return (LoginState::LoggedOut, None);
                }
                let cli = need_saved_auth
                    .first()
                    .or_else(|| oc_providers.first())
                    .map(|p| p.cli.as_path())
                    .unwrap_or_else(|| Path::new("opencode"));
                (check_opencode_cli(cli, &wanted), None)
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
/// Every provider in `wanted_providers` must have valid credentials: a missing
/// wanted provider yields `LoggedOut` and is never masked by a healthy preset.
/// Never logs or returns any key/token values.
pub(crate) fn parse_opencode_auth_json(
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

    let mut worst = (LoginState::Ok, None);
    if !wanted_providers.is_empty() {
        for name in wanted_providers {
            let cur = match map.get(*name) {
                Some(entry) => inspect_opencode_entry(entry, now, warn),
                None => (LoginState::LoggedOut, None),
            };
            if state_severity(cur.0) > state_severity(worst.0) {
                worst = cur;
            }
        }
    } else {
        for entry in map.values() {
            let cur = inspect_opencode_entry(entry, now, warn);
            if state_severity(cur.0) > state_severity(worst.0) {
                worst = cur;
            }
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

/// Classify `opencode auth list` stdout/stderr.
///
/// Only structured provider rows (`✓ <id>`, single-token `<id>`, `<id> oauth|api`,
/// or `Logged in to <id>`) count as parsed providers. If at least one provider
/// is parsed, any missing wanted preset reports [`LoginState::LoggedOut`]. If no
/// provider is parsed, explicit logout phrases or empty output report
/// [`LoginState::LoggedOut`] and unrecognized output reports
/// [`LoginState::Unknown`] so unexpected banners never page a false logout.
pub(crate) fn parse_opencode_auth_list_output(text: &str, wanted_providers: &[&str]) -> LoginState {
    let clean = crate::detect::strip_ansi(text);
    let found = extract_opencode_auth_providers(&clean);
    if !found.is_empty() {
        if wanted_providers.is_empty() {
            return LoginState::Ok;
        }
        let all_present = wanted_providers
            .iter()
            .all(|w| found.iter().any(|f| f.eq_ignore_ascii_case(w)));
        return if all_present {
            LoginState::Ok
        } else {
            LoginState::LoggedOut
        };
    }
    let low = clean.to_ascii_lowercase();
    if clean.trim().is_empty()
        || low.contains("no provider")
        || low.contains("0 provider")
        || low.contains("not logged")
    {
        LoginState::LoggedOut
    } else {
        LoginState::Unknown
    }
}

fn extract_opencode_auth_providers(clean: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.contains('`') {
            continue;
        }
        let low = trimmed.to_ascii_lowercase();
        if low.contains("unknown command")
            || low.contains("unrecognized")
            || low.contains("log in again")
            || low.contains("usage:")
            || low.contains("no provider")
            || low.contains("not logged")
        {
            continue;
        }
        let bulleted = trimmed.starts_with(['✓', '✔', '•', '-', '*']);
        let body = trimmed.trim_start_matches(['✓', '✔', '•', '-', '*']).trim();
        let body_low = body.to_ascii_lowercase();

        let candidate = if let Some(rest) = body_low
            .strip_prefix("logged in to ")
            .or_else(|| body_low.strip_prefix("signed in to "))
        {
            rest.split_whitespace().next()
        } else {
            let mut parts = body.split_whitespace();
            let first = parts.next();
            let second = parts.next();
            let third = parts.next();
            match (bulleted, first, second, third) {
                // `✓ moonshotai` or `✓ moonshotai (oauth)` or `moonshotai`
                (true, Some(id), _, _) => Some(id),
                (false, Some(id), None, None) => Some(id),
                // `moonshotai oauth` / `moonshotai api` / `moonshotai (oauth)`
                (false, Some(id), Some(kind), None)
                    if matches!(
                        kind.trim_matches(['(', ')']).to_ascii_lowercase().as_str(),
                        "oauth" | "api" | "token" | "key" | "env" | "wellknown"
                    ) =>
                {
                    Some(id)
                }
                _ => None,
            }
        };

        if let Some(id) = candidate {
            // Confirm via detect::parse_auth_providers on the isolated token so
            // stopwords and invalid ids stay filtered out consistently.
            for p in crate::detect::parse_auth_providers(id) {
                if !out
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(&p))
                {
                    out.push(p);
                }
            }
        }
    }
    out
}

fn check_opencode_cli(cli: &Path, wanted_providers: &[&str]) -> LoginState {
    let mut cmd = std::process::Command::new(cli);
    cmd.args(["auth", "list"])
        .stdin(std::process::Stdio::null());
    let Ok(out) = crate::util::output_with_timeout(&mut cmd, PROBE_CMD_TIMEOUT) else {
        return LoginState::Unknown;
    };
    if !out.status.success() {
        return LoginState::Unknown;
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_opencode_auth_list_output(&text, wanted_providers)
}

/// Classify `cursor-agent status` output (used on Linux where there is no
/// macOS login keychain).
///
/// Only explicit logged-out phrases map to [`LoginState::LoggedOut`]; any
/// unrecognized non-zero error, timeout, or keychain lock maps to
/// [`LoginState::Unknown`] so transient failures never page a false logout.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn classify_cursor_status_output(text: &str, success: bool) -> LoginState {
    let clean = crate::detect::strip_ansi(text);
    let low = clean.to_ascii_lowercase();
    if crate::providers::looks_like_keychain_lock(&clean) {
        return LoginState::Unknown;
    }
    if (low.contains("unknown") || low.contains("unrecognized") || low.contains("invalid"))
        && (low.contains("command") || low.contains("argument") || low.contains("usage"))
        || low.contains("unexpected argument")
    {
        return LoginState::Unknown;
    }
    if low.contains("not logged")
        || low.contains("not authenticated")
        || low.contains("not signed")
        || low.contains("please log in")
        || low.contains("please login")
        || (low.contains("run `") && low.contains("login"))
    {
        return LoginState::LoggedOut;
    }
    if success
        && (low.contains("logged in")
            || low.contains("signed in")
            || low.contains("authenticated")
            || low.contains("active account"))
    {
        return LoginState::Ok;
    }
    LoginState::Unknown
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn check_cursor_cli_status(cli: &Path) -> LoginState {
    let mut cmd = std::process::Command::new(cli);
    cmd.arg("status").stdin(std::process::Stdio::null());
    let Ok(out) = crate::util::output_with_timeout(&mut cmd, PROBE_CMD_TIMEOUT) else {
        return LoginState::Unknown;
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    classify_cursor_status_output(&text, out.status.success())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum KeychainPresence {
    Present,
    Missing,
    Locked,
    Error,
}

/// Map `/usr/bin/security find-generic-password` exit codes (presence-only,
/// without `-w` / `-g`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_security_exit(code: Option<i32>) -> KeychainPresence {
    match code {
        Some(0) => KeychainPresence::Present,
        Some(36) => KeychainPresence::Locked,
        Some(44) => KeychainPresence::Missing,
        _ => KeychainPresence::Error,
    }
}

/// Classify cursor login state from presence-only checks of
/// `cursor-access-token` and `cursor-refresh-token`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn classify_cursor_keychain(
    access: KeychainPresence,
    refresh: KeychainPresence,
) -> LoginState {
    match (access, refresh) {
        (KeychainPresence::Present, _) | (_, KeychainPresence::Present) => LoginState::Ok,
        (KeychainPresence::Locked, _)
        | (_, KeychainPresence::Locked)
        | (KeychainPresence::Error, _)
        | (_, KeychainPresence::Error) => LoginState::Unknown,
        (KeychainPresence::Missing, KeychainPresence::Missing) => LoginState::LoggedOut,
    }
}

/// Presence-only check for a login-keychain generic password item.
/// Never passes `-w` or `-g`, so the secret is never read or printed and
/// macOS never raises a keychain access dialog. Bounded by [`PROBE_CMD_TIMEOUT`].
#[cfg(target_os = "macos")]
fn macos_keychain_presence(service: &str, account: &str) -> KeychainPresence {
    let mut cmd = std::process::Command::new("/usr/bin/security");
    cmd.args(["find-generic-password", "-s", service, "-a", account])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let Ok(out) = crate::util::output_with_timeout(&mut cmd, PROBE_CMD_TIMEOUT) else {
        return KeychainPresence::Error;
    };
    parse_security_exit(out.status.code())
}
