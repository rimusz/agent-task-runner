//! Daily login check for enabled providers, run inside `atr serve`.
//!
//! Cursor is read from this process's login keychain. An SSH session often
//! cannot unlock that keychain, so a lock there is not reported as logged
//! out and does not page Telegram. Values (tokens, refresh tokens) are never
//! logged or included in the alert text.

use crate::config::Provider;
use crate::telegram;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

const WARN_BEFORE: SignedDuration = SignedDuration::from_hours(24);
/// Default when `model_providers.spark.base_url` is not set.
const SPARK_ADDR_DEFAULT: &str = "127.0.0.1:8091";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub provider: String,
    pub status: Status,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

/// Real home in a release build. Tests stay off the login keychain unless
/// `ATR_AUTH_PROBE_HOME` is set.
pub fn enabled() -> bool {
    #[cfg(test)]
    {
        std::env::var_os("ATR_AUTH_PROBE_HOME").is_some()
    }
    #[cfg(not(test))]
    {
        true
    }
}

pub fn probe_home() -> PathBuf {
    if let Some(h) = std::env::var_os("ATR_AUTH_PROBE_HOME") {
        return PathBuf::from(h);
    }
    #[cfg(test)]
    {
        PathBuf::from("/tmp/atr-auth-probe-empty")
    }
    #[cfg(not(test))]
    crate::config::expand_path("~")
}

pub fn ssh_session() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some()
}

/// Whether `auth_probe::daily_loop` should send its own worker-side chat alert.
/// When `[prompt_alert] login_check` is enabled, the worker reports login
/// health to the hub and only the hub notifies (#510), so the older
/// worker-sent daily alert does not also fire.
pub fn should_send_worker_alert(cfg: &crate::config::Config) -> bool {
    !cfg.prompt_alert.login_check
}

pub async fn daily_loop(shared: std::sync::Arc<crate::app::Shared>) {
    loop {
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        if should_send_worker_alert(&cfg) {
            let providers = cfg.providers.clone();
            let notes = tokio::task::spawn_blocking(move || probe_providers(&providers))
                .await
                .unwrap_or_default();
            if let Some(text) = alert_text(&notes) {
                tracing::warn!("{text}");
                crate::slack::send_unfiltered_alert(&cfg, &text);
                let tg = cfg.telegram.clone();
                let _ = tokio::task::spawn_blocking(move || telegram::send_alert(&tg, &text, true))
                    .await;
            } else if !notes.is_empty() {
                tracing::info!(n = notes.len(), "auth probe ok");
            }
        } else {
            tracing::debug!(
                "auth probe worker alert suppressed: [prompt_alert] login_check is enabled"
            );
        }
        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
    }
}

pub fn probe_providers(providers: &[Provider]) -> Vec<Note> {
    let home = probe_home();
    let now = Timestamp::now();
    let ssh = ssh_session();
    providers
        .iter()
        .filter(|p| p.enabled)
        .filter_map(|p| probe_one(&home, p, now, ssh))
        .collect()
}

pub fn alert_text(notes: &[Note]) -> Option<String> {
    let bad: Vec<_> = notes.iter().filter(|n| n.status != Status::Ok).collect();
    if bad.is_empty() {
        return None;
    }
    let mut out = String::from("auth probe:");
    for n in bad {
        out.push_str(&format!("\n- {}: {}", n.provider, n.detail));
    }
    Some(out)
}

fn probe_one(home: &Path, p: &Provider, now: Timestamp, ssh: bool) -> Option<Note> {
    let kind = if crate::dashboard::spark_usage_hidden(&p.name, &p.preset, &p.model) {
        "spark"
    } else {
        p.kind.as_str()
    };
    let detail = match kind {
        "claude" => claude(home, now),
        "grok" => grok(home, now),
        "cursor" => cursor(now, ssh),
        "codex" => codex(home, now),
        "spark" => spark(p),
        _ => return None,
    };
    let (status, detail) = detail;
    Some(Note {
        provider: p.name.clone(),
        status,
        detail,
    })
}

fn claude(home: &Path, now: Timestamp) -> (Status, String) {
    let env_set = std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_some_and(|v| !v.is_empty());
    claude_with(home, now, env_set)
}

/// `env_set` is whether `CLAUDE_CODE_OAUTH_TOKEN` is non-empty (injected so
/// tests do not depend on the process environment).
fn claude_with(home: &Path, now: Timestamp, env_set: bool) -> (Status, String) {
    let path = home.join(".claude/.credentials.json");
    let text = std::fs::read_to_string(&path).ok();
    let v = text
        .as_deref()
        .and_then(|t| serde_json::from_str::<Value>(t).ok());
    let oauth = v.as_ref().and_then(|v| v.get("claudeAiOauth"));
    let has_access = oauth
        .and_then(|o| o.get("accessToken"))
        .and_then(|t| t.as_str())
        .is_some_and(|t| !t.trim().is_empty());
    if !has_access && !env_set {
        return (
            Status::Warn,
            "logged out (no Claude credentials and CLAUDE_CODE_OAUTH_TOKEN is unset)".into(),
        );
    }
    // A wiped credentials file (empty tokens, expiresAt 0) next to a live
    // CLAUDE_CODE_OAUTH_TOKEN is not an expiry: the env token is the login.
    if env_set && !has_access {
        return (
            Status::Ok,
            "logged in via CLAUDE_CODE_OAUTH_TOKEN; expiry is not in a credentials file".into(),
        );
    }
    // expiresAt 0 (or negative) is "unset", never "expired in 1970".
    let exp = oauth.and_then(claude_expiry).filter(|t| t.as_second() > 0);
    match exp {
        Some(t) if t <= now => (
            Status::Fail,
            format!("Claude access expired at {}", crate::rfc3339::millis(t)),
        ),
        Some(t) if t <= now + WARN_BEFORE => (
            Status::Warn,
            format!("Claude access expires at {}", crate::rfc3339::millis(t)),
        ),
        Some(t) => (
            Status::Ok,
            format!("logged in; expires {}", crate::rfc3339::millis(t)),
        ),
        None if env_set && !has_access => (
            Status::Ok,
            "logged in via CLAUDE_CODE_OAUTH_TOKEN; expiry is not in a credentials file".into(),
        ),
        None => (
            Status::Ok,
            "logged in; credentials have no expiry metadata".into(),
        ),
    }
}

pub(crate) fn claude_expiry(oauth: &Value) -> Option<Timestamp> {
    for key in ["expiresAt", "expiresAtMs"] {
        if let Some(n) = oauth.get(key).and_then(num_i64) {
            let secs = if n > 10_000_000_000 { n / 1000 } else { n };
            return Timestamp::from_second(secs).ok();
        }
    }
    let token = oauth.get("accessToken").and_then(|t| t.as_str())?;
    crate::plan_usage::jwt_exp_unix(token).and_then(|s| Timestamp::from_second(s).ok())
}

fn grok(home: &Path, now: Timestamp) -> (Status, String) {
    let path = ["/.grok/auth.json", "/.config/grok/credentials.json"]
        .into_iter()
        .map(|rel| home.join(rel.trim_start_matches('/')))
        .find(|p| p.is_file());
    let Some(path) = path else {
        return (Status::Warn, "logged out (no grok auth file)".into());
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (
            Status::Fail,
            "logged out (grok auth file unreadable)".into(),
        );
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return (Status::Fail, "grok auth file is not json".into());
    };
    // Newer grok writes `{ "<account-id>": { refresh_token, expires_at, .. } }`.
    // Look at the top level first, then one level down. Values never leave here.
    let v = grok_token_object(&v);
    let refresh = v
        .get("refresh_token")
        .and_then(|t| t.as_str())
        .is_some_and(|t| !t.trim().is_empty());
    let exp = grok_expiry(v);
    if !refresh && exp.is_none() && !has_access(v) {
        return (Status::Warn, "logged out (grok auth has no token)".into());
    }
    match exp {
        Some(t) if t <= now && !refresh => (
            Status::Fail,
            format!(
                "grok access expired at {} and there is no refresh token",
                crate::rfc3339::millis(t)
            ),
        ),
        Some(t) if t <= now + WARN_BEFORE && !refresh => (
            Status::Warn,
            format!(
                "grok access expires at {} and there is no refresh token",
                crate::rfc3339::millis(t)
            ),
        ),
        Some(t) if refresh => (
            Status::Ok,
            format!(
                "session still refreshable; expires_at {}",
                crate::rfc3339::millis(t)
            ),
        ),
        Some(t) => (
            Status::Ok,
            format!("logged in; expires {}", crate::rfc3339::millis(t)),
        ),
        None if refresh => (
            Status::Ok,
            "session still refreshable; no expires_at".into(),
        ),
        None => (Status::Ok, "logged in; no expires_at".into()),
    }
}

/// The object that holds grok's token fields: the file itself, or its only
/// nested object (keyed by account id) that has one of them.
pub(crate) fn grok_token_object(v: &Value) -> &Value {
    const FIELDS: [&str; 3] = ["refresh_token", "access_token", "expires_at"];
    if FIELDS.iter().any(|f| v.get(f).is_some()) {
        return v;
    }
    if let Some(map) = v.as_object() {
        for child in map.values() {
            if child.is_object() && FIELDS.iter().any(|f| child.get(f).is_some()) {
                return child;
            }
        }
    }
    v
}

pub(crate) fn has_access(v: &Value) -> bool {
    v.get("access_token")
        .or_else(|| v.pointer("/tokens/access_token"))
        .and_then(|t| t.as_str())
        .is_some_and(|t| !t.trim().is_empty())
}

pub(crate) fn grok_expiry(v: &Value) -> Option<Timestamp> {
    let raw = v.get("expires_at")?;
    if let Some(n) = num_i64(raw) {
        let secs = if n > 10_000_000_000 { n / 1000 } else { n };
        return Timestamp::from_second(secs).ok();
    }
    raw.as_str().and_then(crate::rfc3339::parse)
}

fn cursor(now: Timestamp, ssh: bool) -> (Status, String) {
    match cursor_keychain(now) {
        CursorKey::Usable { expires } => match expires {
            Some(t) if t <= now + WARN_BEFORE => (
                Status::Warn,
                format!("cursor access expires at {}", crate::rfc3339::millis(t)),
            ),
            Some(t) => (
                Status::Ok,
                format!("logged in; access expires {}", crate::rfc3339::millis(t)),
            ),
            None => (Status::Ok, "logged in; access token has no exp".into()),
        },
        CursorKey::Refreshable => (
            Status::Ok,
            "access token expired or missing; refresh token is in the login keychain".into(),
        ),
        CursorKey::Locked if ssh => (
            Status::Warn,
            "keychain locked in this SSH session; the serve GUI session is the auth check".into(),
        ),
        CursorKey::Locked => (
            Status::Fail,
            "cursor login keychain is not readable in this session".into(),
        ),
        CursorKey::Missing => (
            Status::Warn,
            "logged out (no cursor-access-token or cursor-refresh-token in the login keychain)"
                .into(),
        ),
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
enum CursorKey {
    Usable { expires: Option<Timestamp> },
    Refreshable,
    Locked,
    Missing,
}

fn cursor_keychain(now: Timestamp) -> CursorKey {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = now;
        CursorKey::Missing
    }
    #[cfg(target_os = "macos")]
    {
        match security_item("cursor-access-token") {
            Sec::Value(token) => {
                if !crate::plan_usage::jwt_expired(&token, now.as_second()) {
                    let exp = crate::plan_usage::jwt_exp_unix(&token)
                        .and_then(|s| Timestamp::from_second(s).ok());
                    return CursorKey::Usable { expires: exp };
                }
            }
            Sec::Locked => return CursorKey::Locked,
            Sec::Missing => {}
        }
        match security_item("cursor-refresh-token") {
            Sec::Value(_) => CursorKey::Refreshable,
            Sec::Locked => CursorKey::Locked,
            Sec::Missing => CursorKey::Missing,
        }
    }
}

#[cfg(target_os = "macos")]
enum Sec {
    Value(String),
    Locked,
    Missing,
}

#[cfg(target_os = "macos")]
fn security_item(service: &str) -> Sec {
    let mut cmd = std::process::Command::new("/usr/bin/security");
    cmd.args([
        "find-generic-password",
        "-s",
        service,
        "-a",
        "cursor-user",
        "-w",
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null());
    let Ok(out) = crate::util::output_with_timeout(&mut cmd, Duration::from_secs(5)) else {
        return Sec::Locked;
    };
    if !out.status.success() {
        return match out.status.code() {
            Some(36) => Sec::Locked,
            _ => Sec::Missing,
        };
    }
    match String::from_utf8(out.stdout) {
        Ok(s) if !s.trim().is_empty() => Sec::Value(s.trim().to_string()),
        _ => Sec::Missing,
    }
}

fn codex(home: &Path, now: Timestamp) -> (Status, String) {
    let path = home.join(".codex/auth.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (Status::Warn, "logged out (no ~/.codex/auth.json)".into());
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return (Status::Fail, "codex auth.json is not json".into());
    };
    let api_key = v
        .get("OPENAI_API_KEY")
        .and_then(|t| t.as_str())
        .is_some_and(|t| !t.trim().is_empty());
    let access = v
        .pointer("/tokens/access_token")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty());
    if access.is_none() && api_key {
        return (Status::Ok, "API key; no expiry".into());
    }
    let Some(access) = access else {
        return (Status::Warn, "logged out (codex auth has no token)".into());
    };
    let refresh = v
        .pointer("/tokens/refresh_token")
        .and_then(|t| t.as_str())
        .is_some_and(|t| !t.is_empty());
    match crate::plan_usage::jwt_exp_unix(access).and_then(|s| Timestamp::from_second(s).ok()) {
        Some(t) if t <= now && !refresh => (
            Status::Fail,
            format!("codex access expired at {}", crate::rfc3339::millis(t)),
        ),
        Some(t) if t <= now + WARN_BEFORE && !refresh => (
            Status::Warn,
            format!("codex access expires at {}", crate::rfc3339::millis(t)),
        ),
        _ => (Status::Ok, "auth present".into()),
    }
}

fn spark(p: &Provider) -> (Status, String) {
    let addr = spark_socket_addr(p);
    let sock = match addr.parse() {
        Ok(s) => s,
        Err(_) => {
            return (
                Status::Warn,
                format!("spark base URL {addr} is not a host:port"),
            );
        }
    };
    match std::net::TcpStream::connect_timeout(&sock, Duration::from_secs(2)) {
        Ok(_) => (Status::Ok, format!("{addr} reachable")),
        Err(_) => (Status::Warn, format!("{addr} unreachable")),
    }
}

/// Host and port from `model_providers.spark.base_url` in Codex
/// `config_overrides`. A `/v1` path is ignored. Unset stays the local default.
pub(crate) fn spark_socket_addr(p: &Provider) -> String {
    for ov in &p.config_overrides {
        if let Some(addr) = spark_addr_from_override(ov) {
            return addr;
        }
    }
    SPARK_ADDR_DEFAULT.to_string()
}

fn spark_addr_from_override(ov: &str) -> Option<String> {
    let key = "model_providers.spark.base_url";
    let (_, rest) = ov.split_once(key)?;
    let rest = rest.trim().trim_start_matches('=').trim();
    let rest = rest.trim_matches(|c| c == '"' || c == '\'');
    host_port(rest)
}

/// `http://100.64.0.20:8000/v1` → `100.64.0.20:8000`.
fn host_port(raw: &str) -> Option<String> {
    let s = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    if s.is_empty() {
        return None;
    }
    let no_scheme = s.split_once("://").map(|(_, r)| r).unwrap_or(s);
    let hostport = no_scheme.split(['/', '?', '#']).next()?.trim();
    if hostport.is_empty() || hostport.contains(' ') {
        return None;
    }
    if hostport.contains(':') {
        Some(hostport.to_string())
    } else {
        Some(format!("{hostport}:8091"))
    }
}

pub(crate) fn num_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_f64().map(|f| f as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(name: &str, kind: &str) -> Provider {
        let mut p = Provider::test_stub(name);
        p.kind = kind.into();
        p.enabled = true;
        p
    }

    #[test]
    fn claude_warns_before_expiry_and_grok_refresh_is_ok() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        let soon = (Timestamp::now() + SignedDuration::from_hours(2)).as_second() * 1000;
        std::fs::write(
            home.path().join(".claude/.credentials.json"),
            format!(r#"{{"claudeAiOauth":{{"accessToken":"t","expiresAt":{soon}}}}}"#),
        )
        .unwrap();
        let (st, detail) = claude(home.path(), Timestamp::now());
        assert_eq!(st, Status::Warn, "{detail}");
        assert!(!detail.contains("accessToken"));

        std::fs::create_dir_all(home.path().join(".grok")).unwrap();
        std::fs::write(
            home.path().join(".grok/auth.json"),
            r#"{"access_token":"a","refresh_token":"r","expires_at":"2020-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        let (st, detail) = grok(home.path(), Timestamp::now());
        assert_eq!(st, Status::Ok, "{detail}");
        assert!(detail.contains("refreshable"), "{detail}");
        assert!(!detail.contains("\"r\"") && !detail.contains("refresh_token"));

        let (st, _) = codex(home.path(), Timestamp::now());
        assert_eq!(st, Status::Warn);
        std::fs::create_dir_all(home.path().join(".codex")).unwrap();
        std::fs::write(
            home.path().join(".codex/auth.json"),
            r#"{"OPENAI_API_KEY":"sk-test"}"#,
        )
        .unwrap();
        let (st, detail) = codex(home.path(), Timestamp::now());
        assert_eq!(st, Status::Ok);
        assert_eq!(detail, "API key; no expiry");
        assert!(!detail.contains("sk-test"));
    }

    fn write_claude_creds(home: &Path, body: &str) {
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(home.join(".claude/.credentials.json"), body).unwrap();
    }

    #[test]
    fn claude_wiped_credentials_with_env_token_is_logged_in() {
        let home = tempfile::tempdir().unwrap();
        write_claude_creds(
            home.path(),
            r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":0}}"#,
        );
        let (st, detail) = claude_with(home.path(), Timestamp::now(), true);
        assert_eq!(st, Status::Ok, "{detail}");
        assert!(detail.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{detail}");
        assert!(!detail.contains("1970"), "{detail}");
        // Missing expiresAt behaves the same.
        write_claude_creds(
            home.path(),
            r#"{"claudeAiOauth":{"accessToken":"","refreshToken":""}}"#,
        );
        let (st, _) = claude_with(home.path(), Timestamp::now(), true);
        assert_eq!(st, Status::Ok);
        // Without the env token the wiped file is logged out, not an epoch expiry.
        let (st, detail) = claude_with(home.path(), Timestamp::now(), false);
        assert_eq!(st, Status::Warn, "{detail}");
        assert!(detail.contains("logged out"), "{detail}");
    }

    #[test]
    fn claude_real_past_expiry_without_env_token_still_fails() {
        let home = tempfile::tempdir().unwrap();
        let past = (Timestamp::now() - SignedDuration::from_hours(5)).as_second() * 1000;
        write_claude_creds(
            home.path(),
            &format!(r#"{{"claudeAiOauth":{{"accessToken":"t","expiresAt":{past}}}}}"#),
        );
        let (st, detail) = claude_with(home.path(), Timestamp::now(), false);
        assert_eq!(st, Status::Fail, "{detail}");
        assert!(detail.contains("expired"), "{detail}");
        // expiresAt 0 with a real access token is "unknown expiry", not 1970.
        write_claude_creds(
            home.path(),
            r#"{"claudeAiOauth":{"accessToken":"t","expiresAt":0}}"#,
        );
        let (st, detail) = claude_with(home.path(), Timestamp::now(), false);
        assert_eq!(st, Status::Ok, "{detail}");
        assert!(!detail.contains("1970"), "{detail}");
    }

    #[test]
    fn grok_reads_tokens_nested_under_an_account_id() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".grok")).unwrap();
        let future = (Timestamp::now() + SignedDuration::from_hours(6)).to_string();
        std::fs::write(
            home.path().join(".grok/auth.json"),
            format!(
                r#"{{"acct-1234":{{"refresh_token":"SECRET-REFRESH","expires_at":"{future}","create_time":"2026-11-28T07:21:22Z"}}}}"#
            ),
        )
        .unwrap();
        let (st, detail) = grok(home.path(), Timestamp::now());
        assert_eq!(st, Status::Ok, "{detail}");
        assert!(detail.contains("refreshable"), "{detail}");
        assert!(!detail.contains("SECRET-REFRESH"), "{detail}");
        assert!(!detail.contains("acct-1234"), "{detail}");
        // A nested object with no token fields is still logged out.
        std::fs::write(
            home.path().join(".grok/auth.json"),
            r#"{"acct-1234":{"create_time":"2026-11-28T07:21:22Z"}}"#,
        )
        .unwrap();
        let (st, detail) = grok(home.path(), Timestamp::now());
        assert_eq!(st, Status::Warn, "{detail}");
    }

    #[test]
    fn alert_lists_only_bad_rows() {
        let notes = vec![
            Note {
                provider: "claude".into(),
                status: Status::Ok,
                detail: "logged in".into(),
            },
            Note {
                provider: "spark".into(),
                status: Status::Warn,
                detail: "127.0.0.1:8091 unreachable".into(),
            },
        ];
        let text = alert_text(&notes).unwrap();
        assert!(text.contains("spark"));
        assert!(!text.contains("claude"));
        assert!(alert_text(&notes[..1]).is_none());
    }

    #[test]
    fn ssh_cursor_lock_is_a_warn_not_a_logout_page_when_classified() {
        let note = Note {
            provider: "cursor".into(),
            status: Status::Warn,
            detail: "keychain locked in this SSH session; the serve GUI session is the auth check"
                .into(),
        };
        let text = alert_text(&[note]).unwrap();
        assert!(text.contains("SSH"));
        assert!(!text.contains("logged out"));
    }

    #[test]
    fn spark_provider_is_a_port_check() {
        let mut p = provider("spark", "opencode");
        p.preset = "spark".into();
        let home = tempfile::tempdir().unwrap();
        let note = probe_one(home.path(), &p, Timestamp::now(), false).unwrap();
        assert!(note.detail.contains("8091"), "{:?}", note.detail);
        assert!(note.detail.contains("127.0.0.1"), "{:?}", note.detail);
    }

    #[test]
    fn spark_uses_configured_base_url_not_loopback() {
        assert_eq!(
            spark_addr_from_override(
                r#"model_providers.spark.base_url="http://100.64.0.20:8000/v1""#
            )
            .as_deref(),
            Some("100.64.0.20:8000")
        );
        assert_eq!(
            host_port("http://100.64.0.20:8000/v1").as_deref(),
            Some("100.64.0.20:8000")
        );

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut p = provider("spark", "codex");
        p.preset = "spark".into();
        p.config_overrides = vec![format!(
            r#"model_providers.spark.base_url="http://127.0.0.1:{port}/v1""#
        )];
        assert_eq!(spark_socket_addr(&p), format!("127.0.0.1:{port}"));
        let home = tempfile::tempdir().unwrap();
        let note = probe_one(home.path(), &p, Timestamp::now(), false).unwrap();
        assert_eq!(note.status, Status::Ok, "{:?}", note.detail);
        assert!(note.detail.contains(&port.to_string()), "{:?}", note.detail);
        assert!(
            !note.detail.contains("8091"),
            "must not probe the hardcoded gateway: {:?}",
            note.detail
        );
        drop(listener);
    }
}
