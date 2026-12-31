//! Detect GitHub login / token / SSH without ever printing secrets.
//! Used by `atr init` (guide) and `atr doctor` (checks).

use crate::telegram_setup;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const TOKEN_KEYS: &[&str] = &[
    "ATR_GH_TOKEN",
    "ATR_SHADOW_GH_TOKEN",
    "GH_TOKEN",
    "GITHUB_TOKEN",
];

/// Fine-grained PAT permissions atr needs for a write-capable agent.
pub const FINE_GRAINED_WRITE: &[(&str, &str)] = &[
    ("contents", "write"),
    ("issues", "write"),
    ("pull_requests", "write"),
    ("metadata", "read"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Unset,
    Env,
    ShadowEnv,
    Both,
}

impl Presence {
    pub fn is_set(self) -> bool {
        !matches!(self, Self::Unset)
    }

    pub fn detail(self, key: &str) -> String {
        match self {
            Self::Unset => format!("{key} unset"),
            Self::Env => format!("{key} set"),
            Self::ShadowEnv => format!("{key} in shadow.env"),
            Self::Both => format!("{key} set"),
        }
    }
}

/// What a login check found. `Unknown`: the command gave no answer within the
/// limit, which says nothing about the login itself (#692).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Login {
    Ok,
    Failed,
    Unknown,
}

impl Login {
    fn from_ok(ok: bool) -> Self {
        if ok {
            Self::Ok
        } else {
            Self::Failed
        }
    }
}

/// Longest the whole GitHub probe (`gh` and `ssh`) may take (#692).
pub const PROBE_LIMIT: Duration = Duration::from_secs(15);

/// Test seam: a shorter [`PROBE_LIMIT`] for this process, in ms (0: none).
static TEST_PROBE_LIMIT_MS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn set_probe_limit(limit: Duration) {
    let ms = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX);
    TEST_PROBE_LIMIT_MS.store(ms, Ordering::Relaxed);
}

pub fn probe_limit() -> Duration {
    match TEST_PROBE_LIMIT_MS.load(Ordering::Relaxed) {
        0 => PROBE_LIMIT,
        ms => Duration::from_millis(ms),
    }
}

/// The text of a check that got no answer in time.
fn no_answer(what: &str, limit: Duration) -> String {
    format!("unknown: {what} gave no answer within {limit:?}")
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub gh: Login,
    pub gh_detail: String,
    pub gh_hint: Option<String>,
    pub token_key: String,
    pub token: Presence,
    pub scopes: Option<String>,
    pub scopes_kind: Option<String>,
    pub missing_perms: Vec<String>,
    /// The scope lookup ran out of time, so `scopes` is not "none".
    pub scopes_unknown: bool,
    pub ssh: Login,
    pub ssh_detail: String,
    pub shadow: Presence,
    pub shadow_key: String,
    pub shadow_env_mode: Option<u32>,
}

pub struct ProbeOpts<'a> {
    pub config_path: &'a Path,
    pub gh_cli: &'a str,
    pub shadow_token_env: &'a str,
    pub probe_ssh: bool,
    pub probe_scopes: bool,
    /// Time limit for the whole probe; children still running then are killed.
    pub limit: Duration,
}

/// File/env presence only — no `gh` or `ssh`. Used when GitHub is off.
pub fn probe_local(opts: ProbeOpts<'_>) -> Snapshot {
    let token_key = first_present_token_key(opts.config_path).unwrap_or("GH_TOKEN");
    let token = presence(opts.config_path, token_key);
    let (token_key, token) = if token.is_set() {
        (token_key.to_string(), token)
    } else {
        let alt = presence(opts.config_path, "GITHUB_TOKEN");
        if alt.is_set() {
            ("GITHUB_TOKEN".into(), alt)
        } else {
            ("GH_TOKEN".into(), Presence::Unset)
        }
    };
    let shadow_key = if opts.shadow_token_env.trim().is_empty() {
        "ATR_SHADOW_GH_TOKEN"
    } else {
        opts.shadow_token_env
    };
    Snapshot {
        gh: Login::Failed,
        gh_detail: "skipped".into(),
        gh_hint: None,
        token_key,
        token,
        scopes: None,
        scopes_kind: None,
        missing_perms: Vec::new(),
        scopes_unknown: false,
        ssh: Login::Failed,
        ssh_detail: "skipped".into(),
        shadow: presence(opts.config_path, shadow_key),
        shadow_key: shadow_key.to_string(),
        shadow_env_mode: env_file_mode(&telegram_setup::shadow_env_path(opts.config_path)),
    }
}

/// The full check with `gh` and `ssh`, back within `opts.limit`. ssh runs
/// beside `gh`, so one that hangs does not use up the time of the other.
/// Blocks: call it off the async threads.
pub fn probe(opts: ProbeOpts<'_>) -> Snapshot {
    std::thread::scope(|s| {
        let ssh = opts
            .probe_ssh
            .then(|| s.spawn(|| ssh_github("ssh", opts.limit)));
        probe_gh(&opts, || match ssh {
            Some(h) => h
                .join()
                .unwrap_or_else(|_| (Login::Unknown, "unknown: ssh check failed".into())),
            None => (Login::Failed, "skipped".into()),
        })
    })
}

fn probe_gh(opts: &ProbeOpts<'_>, ssh: impl FnOnce() -> (Login, String)) -> Snapshot {
    let deadline = Instant::now() + opts.limit;
    let cli = if opts.gh_cli.trim().is_empty() {
        "gh"
    } else {
        opts.gh_cli
    };
    let (gh, gh_raw) = gh_auth_status(cli, opts.config_path, opts.limit);
    let gh_ok = gh == Login::Ok;
    let gh_detail = match gh {
        Login::Unknown => gh_raw.clone(),
        _ => summarize_gh_status(&gh_raw, gh_ok),
    };

    let token_key = first_present_token_key(opts.config_path).unwrap_or("GH_TOKEN");
    let token = presence(opts.config_path, token_key);
    // If GH_TOKEN is unset, still report GITHUB_TOKEN when that one is set.
    let (token_key, token) = if token.is_set() {
        (token_key.to_string(), token)
    } else {
        let alt = presence(opts.config_path, "GITHUB_TOKEN");
        if alt.is_set() {
            ("GITHUB_TOKEN".into(), alt)
        } else {
            ("GH_TOKEN".into(), Presence::Unset)
        }
    };

    let mut scopes = parse_token_scopes(&gh_raw);
    let mut scopes_kind = if scopes.is_some() {
        Some("classic".into())
    } else {
        parse_fine_grained_perms(&gh_raw).map(|s| {
            scopes = Some(s);
            "fine-grained".into()
        })
    };
    let mut scopes_unknown = false;
    if opts.probe_scopes && (scopes.is_none() || gh_ok || token.is_set()) {
        let left = deadline.saturating_duration_since(Instant::now());
        match fetch_scopes(cli, opts.config_path, left) {
            Ok(Some((kind, text))) if scopes.is_none() => {
                scopes = Some(text);
                scopes_kind = Some(kind);
            }
            Ok(_) => {}
            Err(TimedOut) => scopes_unknown = scopes.is_none(),
        }
    }
    let missing_perms = match scopes_kind.as_deref() {
        Some("fine-grained") => missing_fine_grained(scopes.as_deref().unwrap_or("")),
        Some("classic") => missing_classic(scopes.as_deref().unwrap_or("")),
        _ => Vec::new(),
    };

    let (ssh, ssh_detail) = ssh();

    let shadow_key = if opts.shadow_token_env.trim().is_empty() {
        "ATR_SHADOW_GH_TOKEN"
    } else {
        opts.shadow_token_env
    };
    let shadow = presence(opts.config_path, shadow_key);
    let shadow_env_mode = env_file_mode(&telegram_setup::shadow_env_path(opts.config_path));

    Snapshot {
        gh,
        gh_detail: redact_secrets(&gh_detail),
        gh_hint: match gh {
            Login::Ok => None,
            Login::Failed => Some(
                "gh auth login  (headless/LaunchAgent: GH_TOKEN in ~/.config/atr/shadow.env)"
                    .into(),
            ),
            Login::Unknown => Some(
                "not a failed login: check the network, then run `gh auth status` by hand".into(),
            ),
        },
        token_key,
        token,
        scopes: scopes.map(|s| redact_secrets(&s)),
        scopes_kind,
        missing_perms,
        scopes_unknown,
        ssh,
        ssh_detail: redact_secrets(&ssh_detail),
        shadow,
        shadow_key: shadow_key.to_string(),
        shadow_env_mode,
    }
}

pub fn format_init_guide(snap: &Snapshot) -> String {
    let mut out = String::from("GitHub authentication:\n");
    out.push_str(&format!(
        "  gh auth login : {}\n",
        match snap.gh {
            Login::Ok | Login::Unknown => snap.gh_detail.as_str(),
            Login::Failed => "not logged in",
        }
    ));
    out.push_str(&format!(
        "  {}      : {}\n",
        snap.token_key,
        snap.token.detail(&snap.token_key)
    ));
    if let Some(s) = &snap.scopes {
        out.push_str(&format!(
            "  token scopes  : {} ({})\n",
            s,
            snap.scopes_kind.as_deref().unwrap_or("unknown")
        ));
    }
    out.push_str(&format!(
        "  SSH           : {}\n",
        if snap.ssh == Login::Ok {
            snap.ssh_detail.as_str()
        } else if snap.ssh_detail == "skipped" {
            "not checked"
        } else {
            snap.ssh_detail.as_str()
        }
    ));
    out.push_str(
        "  atr needs GitHub to read issues/comments, push branches, open PRs, and post comments.\n",
    );
    if snap.gh == Login::Ok || snap.token.is_set() {
        if !snap.missing_perms.is_empty() {
            out.push_str(&format!(
                "  missing permissions: {}. Fine-grained needs Contents RW, Issues RW, Pull requests RW, Metadata R.\n",
                snap.missing_perms.join(", ")
            ));
        }
        if snap.ssh != Login::Ok {
            out.push_str(
                "  SSH is optional unless remotes are git@github.com. Test with: ssh -T git@github.com\n",
            );
        }
        if snap.token == Presence::ShadowEnv {
            out.push_str(
                "  Token is in shadow.env — restart atr serve so atr-serve.sh sources it.\n",
            );
        }
    } else if snap.gh == Login::Unknown {
        out.push_str(
            "  The gh login could not be checked. Check the network, then run: gh auth status\n",
        );
    } else {
        out.push_str(
            "  Not set up yet. Desktop: gh auth login. Headless / LaunchAgent: put GH_TOKEN in ~/.config/atr/shadow.env (mode 0600).\n",
        );
        out.push_str(
            "  Fine-grained PAT: Contents RW, Issues RW, Pull requests RW, Metadata R. Never put a token in config.toml.\n",
        );
        out.push_str("  SSH remotes: ssh-keygen, add the key on GitHub, ssh -T git@github.com (still need gh/token for API).\n");
    }
    out.push_str("  Full steps: README § GitHub authentication. Secrets are never printed.\n");
    redact_secrets(&out)
}

pub fn token_in_process_env() -> bool {
    TOKEN_KEYS.iter().any(|k| {
        std::env::var(k)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    })
}

fn first_present_token_key(config_path: &Path) -> Option<&'static str> {
    TOKEN_KEYS
        .iter()
        .copied()
        .find(|k| presence(config_path, k).is_set())
}

pub fn presence(config_path: &Path, key: &str) -> Presence {
    let env = std::env::var(key)
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    let file =
        telegram_setup::read_shadow_env_var(&telegram_setup::shadow_env_path(config_path), key)
            .is_some();
    match (env, file) {
        (true, true) => Presence::Both,
        (true, false) => Presence::Env,
        (false, true) => Presence::ShadowEnv,
        (false, false) => Presence::Unset,
    }
}

fn env_file_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path).ok()?;
        Some(meta.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// A probe command that was killed at its limit.
struct TimedOut;

/// Run a probe command. `Ok(Err(_))`: it could not run at all.
///
/// stdin is closed: the command runs in its own process group, where reading
/// the terminal would stop it.
fn run_probe(
    cmd: &mut Command,
    limit: Duration,
) -> Result<std::io::Result<std::process::Output>, TimedOut> {
    if limit.is_zero() {
        return Err(TimedOut);
    }
    match crate::util::output_within(cmd.stdin(Stdio::null()), limit) {
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Err(TimedOut),
        other => Ok(other),
    }
}

fn gh_auth_status(cli: &str, config_path: &Path, limit: Duration) -> (Login, String) {
    let mut cmd = Command::new(cli);
    cmd.args(["auth", "status"]);
    if let Some((_, value)) = load_token_value(config_path) {
        cmd.env("GH_TOKEN", &value);
        cmd.env("GITHUB_TOKEN", &value);
    }
    match run_probe(&mut cmd, limit) {
        Ok(Ok(out)) => {
            let text = combined_output(&out);
            (Login::from_ok(out.status.success()), text)
        }
        Ok(Err(e)) => (Login::Failed, format!("cannot run {cli}: {e}")),
        Err(TimedOut) => (Login::Unknown, no_answer("gh auth status", limit)),
    }
}

fn combined_output(out: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn summarize_gh_status(raw: &str, ok: bool) -> String {
    let redacted = redact_secrets(raw);
    if !ok {
        if redacted.contains("cannot run") {
            return redacted
                .lines()
                .next()
                .unwrap_or("gh missing")
                .trim()
                .into();
        }
        return "gh auth status failed".into();
    }
    for line in redacted.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if low.contains("logged in") {
            return strip_account_noise(t);
        }
    }
    "logged in".into()
}

fn strip_account_noise(line: &str) -> String {
    // Keep "Logged in to github.com account NAME (keyring)" but drop token-ish tails.
    let t = line.trim().trim_start_matches(['✓', '✔', '-', '*']).trim();
    t.to_string()
}

fn fetch_scopes(
    cli: &str,
    config_path: &Path,
    limit: Duration,
) -> Result<Option<(String, String)>, TimedOut> {
    let tok = load_token_value(config_path);
    let mut cmd = Command::new(cli);
    cmd.args(["api", "-i", "/user"]);
    if let Some((_, ref value)) = tok {
        cmd.env("GH_TOKEN", value);
        cmd.env("GITHUB_TOKEN", value);
    }
    let Ok(out) = run_probe(&mut cmd, limit)? else {
        return Ok(None);
    };
    let text = combined_output(&out);
    let headers = header_block(&text);
    if let Some(s) = parse_fine_grained_perms(headers) {
        return Ok(Some(("fine-grained".into(), s)));
    }
    if let Some(s) = parse_oauth_scopes(headers) {
        return Ok(Some(("classic".into(), s)));
    }
    Ok(None)
}

/// Read a token only to pass it to `gh`. Caller must not print the value.
fn load_token_value(config_path: &Path) -> Option<(String, String)> {
    for key in TOKEN_KEYS {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return Some(((*key).into(), v));
            }
        }
        if let Some(v) =
            telegram_setup::read_shadow_env_var(&telegram_setup::shadow_env_path(config_path), key)
        {
            return Some(((*key).into(), v));
        }
    }
    None
}

fn header_block(text: &str) -> &str {
    text.split("\r\n\r\n")
        .next()
        .and_then(|s| s.split("\n\n").next())
        .unwrap_or(text)
}

pub fn parse_oauth_scopes(text: &str) -> Option<String> {
    for line in text.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if let Some(rest) = low
            .strip_prefix("x-oauth-scopes:")
            .or_else(|| low.strip_prefix("token scopes:"))
        {
            let raw = t.split_once(':').map(|(_, r)| r).unwrap_or(rest);
            let scopes = normalize_scope_list(raw);
            if !scopes.is_empty() {
                return Some(scopes);
            }
        }
    }
    parse_token_scopes(text)
}

pub fn parse_token_scopes(text: &str) -> Option<String> {
    for line in text.lines() {
        let t = line.trim();
        let low = t.to_ascii_lowercase();
        if low.contains("token scopes") {
            if let Some((_, rest)) = t.split_once(':') {
                let scopes = normalize_scope_list(rest);
                if !scopes.is_empty() {
                    return Some(scopes);
                }
            }
        }
    }
    None
}

pub fn parse_fine_grained_perms(text: &str) -> Option<String> {
    for line in text.lines() {
        let t = line.trim();
        if t.to_ascii_lowercase()
            .starts_with("x-accepted-github-permissions:")
        {
            let raw = t.split_once(':').map(|(_, r)| r).unwrap_or("");
            let perms = normalize_perm_list(raw);
            if !perms.is_empty() {
                return Some(perms);
            }
        }
    }
    None
}

fn normalize_scope_list(raw: &str) -> String {
    let mut out: Vec<String> = raw
        .split([',', ';', ' '])
        .map(|s| s.trim().trim_matches('\'').trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out.join(",")
}

fn normalize_perm_list(raw: &str) -> String {
    let mut out: Vec<String> = raw
        .split(';')
        .map(|s| {
            s.split_whitespace()
                .collect::<Vec<_>>()
                .join("")
                .to_ascii_lowercase()
        })
        .filter(|s| s.contains('='))
        .collect();
    out.sort();
    out.dedup();
    out.join(";")
}

pub fn missing_classic(scopes: &str) -> Vec<String> {
    let set: Vec<String> = scopes
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if set.iter().any(|s| s == "repo") {
        Vec::new()
    } else {
        vec!["repo".into()]
    }
}

pub fn missing_fine_grained(perms: &str) -> Vec<String> {
    let map: std::collections::BTreeMap<String, String> = perms
        .split(';')
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            Some((k.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase()))
        })
        .collect();
    let mut missing = Vec::new();
    for (name, need) in FINE_GRAINED_WRITE {
        match map.get(*name).map(String::as_str) {
            Some("write") => {}
            Some("read") if *need == "read" => {}
            Some("read") => missing.push(format!("{name}=write (have read)")),
            Some(other) => missing.push(format!("{name}={need} (have {other})")),
            None => missing.push(format!("{name}={need}")),
        }
    }
    missing
}

fn ssh_github(cli: &str, limit: Duration) -> (Login, String) {
    let mut cmd = Command::new(cli);
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=5",
        // ConnectTimeout covers opening the connection only; these end one
        // that goes dead later, for example across a sleep (#692).
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=2",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "git@github.com",
    ]);
    match run_probe(&mut cmd, limit) {
        Ok(Ok(out)) => {
            let text = redact_secrets(&combined_output(&out));
            let low = text.to_ascii_lowercase();
            if low.contains("successfully authenticated")
                || (low.contains("hi ") && low.contains("github"))
            {
                (Login::Ok, "authenticated".into())
            } else if low.contains("permission denied") {
                (Login::Failed, "not authenticated (publickey)".into())
            } else if low.contains("not responding") {
                // ServerAlive gave up on a connection that was open.
                (Login::Unknown, no_answer("github.com over ssh", limit))
            } else if low.contains("timed out") || low.contains("connection refused") {
                (Login::Failed, "unreachable".into())
            } else {
                let line = text
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("ssh -T failed");
                (Login::Failed, line.to_string())
            }
        }
        Ok(Err(e)) => (Login::Failed, format!("cannot run ssh: {e}")),
        Err(TimedOut) => (Login::Unknown, no_answer("ssh -T git@github.com", limit)),
    }
}

/// Replace token-shaped strings so doctor/init never print secrets.
pub fn redact_secrets(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copy_from = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let maybe = matches!(
            b,
            b'g' | b'G' | b's' | b'S' | b'b' | b'B' | b'x' | b'X' | b'0'..=b'9'
        ) || (i > 0 && bytes[i - 1] == b'=');
        if maybe {
            if let Some(len) = token_len_at(text, i) {
                out.push_str(&text[copy_from..i]);
                out.push_str("***");
                i += len;
                copy_from = i;
                continue;
            }
        }
        i += if b < 0x80 {
            1
        } else {
            text[i..].chars().next().map_or(1, char::len_utf8)
        };
    }
    out.push_str(&text[copy_from..]);
    out
}

fn token_len_at(text: &str, i: usize) -> Option<usize> {
    if !text.is_char_boundary(i) {
        return None;
    }
    let bytes = text.as_bytes();
    let rest = bytes.get(i..)?;
    let b = *rest.first()?;
    let matched = match b {
        b'g' | b'G' => github_token_len(rest),
        b's' | b'S' => sk_key_len(text, i, rest),
        b'x' | b'X' => slack_token_len(text, i, rest),
        b'0'..=b'9' => telegram_bot_token_len(rest),
        b'b' | b'B' => bearer_len(text, i, rest),
        _ => None,
    };
    matched.or_else(|| {
        if i > 0 && bytes[i - 1] == b'=' {
            env_assignment_value_len(text, i)
        } else {
            None
        }
    })
}

fn github_token_len(rest: &[u8]) -> Option<usize> {
    const PREFIXES: &[&str] = &[
        "github_pat_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "ghp_",
        "ghy_",
    ];
    for p in PREFIXES {
        let pb = p.as_bytes();
        if rest
            .get(..pb.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(pb))
        {
            let mut n = pb.len();
            while n < rest.len() && (rest[n].is_ascii_alphanumeric() || rest[n] == b'_') {
                n += 1;
            }
            if n > pb.len() + 8 {
                return Some(n);
            }
        }
    }
    None
}

fn sk_key_len(text: &str, i: usize, rest: &[u8]) -> Option<usize> {
    if i > 0 {
        let prev = text[..i].chars().next_back()?;
        if prev.is_ascii_alphanumeric() {
            return None;
        }
    }
    if !rest
        .get(..3)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"sk-"))
    {
        return None;
    }
    let mut n = 3;
    while n < rest.len() && (rest[n].is_ascii_alphanumeric() || rest[n] == b'_' || rest[n] == b'-')
    {
        n += 1;
    }
    (n >= 23).then_some(n)
}

fn slack_token_len(text: &str, i: usize, rest: &[u8]) -> Option<usize> {
    if i > 0 {
        let prev = text[..i].chars().next_back()?;
        if prev.is_ascii_alphanumeric() {
            return None;
        }
    }
    const PREFIXES: &[&[u8]] = &[
        b"xoxb-", b"xapp-", b"xoxp-", b"xoxa-", b"xoxr-", b"xoxs-", b"xoxe-", b"xoxe.",
    ];
    for p in PREFIXES {
        if rest
            .get(..p.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(p))
        {
            let mut n = p.len();
            while n < rest.len()
                && (rest[n].is_ascii_alphanumeric()
                    || rest[n] == b'-'
                    || rest[n] == b'_'
                    || rest[n] == b'.')
            {
                n += 1;
            }
            // Strip trailing sentence punctuation like `.`.
            while n > p.len() && rest[n - 1] == b'.' {
                n -= 1;
            }
            if n >= p.len() + 10 {
                return Some(n);
            }
        }
    }
    None
}

fn telegram_bot_token_len(rest: &[u8]) -> Option<usize> {
    if rest.first().is_none_or(|b| !b.is_ascii_digit()) {
        return None;
    }
    let mut n = 0;
    while n < rest.len() && rest[n].is_ascii_digit() {
        n += 1;
    }
    if rest.get(n) != Some(&b':') {
        return None;
    }
    let mut m = n + 1;
    while m < rest.len() && (rest[m].is_ascii_alphanumeric() || rest[m] == b'_' || rest[m] == b'-')
    {
        m += 1;
    }
    (m - (n + 1) >= 35).then_some(m)
}

fn bearer_len(text: &str, i: usize, rest: &[u8]) -> Option<usize> {
    if i > 0 {
        let prev = text[..i].chars().next_back()?;
        if prev.is_ascii_alphanumeric() {
            return None;
        }
    }
    const HEAD: &[u8] = b"bearer";
    if rest.len() < HEAD.len() + 1 || !rest[..HEAD.len()].eq_ignore_ascii_case(HEAD) {
        return None;
    }
    if !rest[HEAD.len()].is_ascii_whitespace() {
        return None;
    }
    let mut n = HEAD.len() + 1;
    while n < rest.len() && rest[n].is_ascii_whitespace() {
        n += 1;
    }
    let start = n;
    while n < rest.len() && is_bearer_char(rest[n]) {
        n += 1;
    }
    (n - start >= 16).then_some(n)
}

fn is_bearer_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+' | b'/' | b'=')
}

fn env_assignment_value_len(text: &str, i: usize) -> Option<usize> {
    if i == 0 {
        return None;
    }
    let before = &text[..i];
    if !before.ends_with('=') {
        return None;
    }
    let ident_end = before.len() - 1;
    let ident_start = before[..ident_end]
        .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .map(|p| p + 1)
        .unwrap_or(0);
    let ident = &before[ident_start..ident_end];
    if ident.is_empty() {
        return None;
    }
    let up = ident.to_ascii_uppercase();
    let keyish = matches!(
        up.as_str(),
        "KEY" | "TOKEN" | "SECRET" | "PASSWORD" | "API_KEY"
    ) || up.ends_with("_TOKEN")
        || up.ends_with("_SECRET")
        || up.ends_with("_PASSWORD")
        || up.ends_with("_API_KEY");
    if !keyish {
        return None;
    }
    let rest = text.as_bytes().get(i..)?;
    let (skip, quote) = match rest.first() {
        Some(q @ (b'"' | b'\'')) => (1usize, *q),
        _ => (0, 0),
    };
    let mut n = skip;
    if quote != 0 {
        while n < rest.len() && rest[n] != quote && rest[n] != b'\n' && rest[n] != b'\r' {
            n += 1;
        }
        if n < skip + 8 {
            return None;
        }
        if n < rest.len() && rest[n] == quote {
            n += 1;
        }
        return Some(n);
    }
    while n < rest.len() && !rest[n].is_ascii_whitespace() && rest[n] != b';' && rest[n] != b',' {
        n += 1;
    }
    (n >= 8).then_some(n)
}

pub fn looks_like_secret(text: &str) -> bool {
    redact_secrets(text) != text
}

pub fn probe_opts_from_config<'a>(
    cfg: &'a crate::config::Config,
    config_path: &'a Path,
) -> ProbeOpts<'a> {
    ProbeOpts {
        config_path,
        gh_cli: if cfg.github.cli.trim().is_empty() {
            "gh"
        } else {
            cfg.github.cli.as_str()
        },
        shadow_token_env: cfg.shadow.gh_token_env.as_str(),
        probe_ssh: cfg.intake_allows(crate::task::SourceKind::Github),
        probe_scopes: cfg.intake_allows(crate::task::SourceKind::Github) || cfg.shadow.enabled,
        limit: probe_limit(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_strips_pats_and_classic() {
        let s = redact_secrets(
            "token ghp_abcdefghijklmnopqrstuvwxyz0123456789 and github_pat_11AAAA_bbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        assert!(!s.contains("ghp_"), "{s}");
        assert!(!s.contains("github_pat_11"), "{s}");
        assert!(!s.contains("abcdefghijklmnopqrstuvwxyz"), "{s}");
        assert!(s.contains("***"), "{s}");
        assert!(!looks_like_secret(
            "Logged in to github.com account rimusz (keyring)"
        ));
        assert!(looks_like_secret("ghs_abcdefghijklmnopqrstuvwxyz012345"));
        let utf = redact_secrets(
            "README § GitHub — ✓ Logged in ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        );
        assert!(
            utf.contains('§') && utf.contains('—') && utf.contains('✓'),
            "{utf}"
        );
        assert!(utf.contains("***"), "{utf}");
        assert!(!utf.contains("ghp_"), "{utf}");
    }

    #[test]
    fn redact_secrets_covers_common_token_shapes() {
        let s = redact_secrets(
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789 \
             github_pat_11AAAA_bbbbbbbbbbbbbbbbbbbbbbbbbbbb \
             sk-abcdefghijklmnopqrstuvwxyz012345 \
             123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawA \
             TOKEN=supersecretvalue KEY=abcdefghijkl \
             SECRET=abcdefghijkl PASSWORD=abcdefghijkl \
             Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
        );
        assert!(!s.contains("ghp_"), "{s}");
        assert!(!s.contains("github_pat_11"), "{s}");
        assert!(!s.contains("sk-abcdefgh"), "{s}");
        assert!(!s.contains("AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawA"), "{s}");
        assert!(!s.contains("supersecretvalue"), "{s}");
        assert!(!s.contains("abcdefghijkl"), "{s}");
        assert!(!s.contains("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"), "{s}");
        assert!(s.contains("***"), "{s}");
        assert_eq!(
            redact_secrets("listen=127.0.0.1:9 and task_key=acme-1 ask-them later"),
            "listen=127.0.0.1:9 and task_key=acme-1 ask-them later"
        );
        assert!(!looks_like_secret("what is 2+2?"));
        assert!(!looks_like_secret("sk-short"));
        assert_eq!(
            redact_secrets("queued task-derive-a-title-from-this"),
            "queued task-derive-a-title-from-this"
        );
    }

    #[test]
    fn parse_classic_scopes_from_status_and_headers() {
        let status = "github.com\n  ✓ Logged in to github.com account rimusz (keyring)\n  - Token scopes: 'gist', 'read:org', 'repo', 'workflow'\n";
        assert_eq!(
            parse_token_scopes(status).as_deref(),
            Some("gist,read:org,repo,workflow")
        );
        let headers = "HTTP/2.0 200 OK\nX-OAuth-Scopes: repo, workflow\n\n{\"login\":\"x\"}\n";
        assert_eq!(
            parse_oauth_scopes(headers).as_deref(),
            Some("repo,workflow")
        );
        assert!(missing_classic("repo,workflow").is_empty());
        assert_eq!(missing_classic("gist"), vec!["repo".to_string()]);
    }

    #[test]
    fn parse_fine_grained_permissions() {
        let headers = "HTTP/2.0 200 OK\nX-Accepted-GitHub-Permissions: contents=write; issues=write; metadata=read; pull_requests=write\n\n{}\n";
        let perms = parse_fine_grained_perms(headers).expect("perms");
        assert!(perms.contains("contents=write"), "{perms}");
        assert!(perms.contains("pull_requests=write"), "{perms}");
        assert!(missing_fine_grained(&perms).is_empty(), "{perms}");
        let read_only = "contents=read;issues=read;metadata=read;pull_requests=read";
        let miss = missing_fine_grained(read_only);
        assert!(
            miss.iter().any(|m| m.contains("contents=write")),
            "{miss:?}"
        );
    }

    #[test]
    fn format_init_guide_never_contains_secret() {
        let snap = Snapshot {
            gh: Login::Failed,
            gh_detail: "gh auth status failed".into(),
            gh_hint: None,
            token_key: "GH_TOKEN".into(),
            token: Presence::Unset,
            scopes: None,
            scopes_kind: None,
            missing_perms: Vec::new(),
            scopes_unknown: false,
            ssh: Login::Failed,
            ssh_detail: "not authenticated (publickey)".into(),
            shadow: Presence::Unset,
            shadow_key: "ATR_SHADOW_GH_TOKEN".into(),
            shadow_env_mode: None,
        };
        let text = format_init_guide(&snap);
        assert!(text.contains("GitHub authentication"), "{text}");
        assert!(text.contains("read issues"), "{text}");
        assert!(text.contains("gh auth login"), "{text}");
        assert!(text.contains("shadow.env"), "{text}");
        assert!(text.contains("Contents RW"), "{text}");
        assert!(!looks_like_secret(&text), "{text}");
    }

    #[test]
    fn presence_reads_shadow_env_without_exposing_value() {
        // Not GH_TOKEN: the ambient env must not change the answer.
        const KEY: &str = "ATR_PRESENCE_TEST_UNSET_TOKEN";
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, "listen = \"127.0.0.1:1\"\n").unwrap();
        let secret = "ghp_TESTSECRETVALUE_must_not_appear_zzzzzzzz";
        std::fs::write(dir.path().join("shadow.env"), format!("{KEY}={secret}\n")).unwrap();
        let p = presence(&cfg, KEY);
        assert_eq!(p, Presence::ShadowEnv);
        assert_eq!(p.detail(KEY), format!("{KEY} in shadow.env"));
        let snap = Snapshot {
            gh: Login::Failed,
            gh_detail: "gh auth status failed".into(),
            gh_hint: None,
            token_key: KEY.into(),
            token: p,
            scopes: None,
            scopes_kind: None,
            missing_perms: Vec::new(),
            scopes_unknown: false,
            ssh: Login::Failed,
            ssh_detail: "not authenticated (publickey)".into(),
            shadow: Presence::Unset,
            shadow_key: "ATR_SHADOW_GH_TOKEN".into(),
            shadow_env_mode: Some(0o600),
        };
        let guide = format_init_guide(&snap);
        assert!(!guide.contains(secret), "{guide}");
        assert!(!guide.contains("TESTSECRET"), "{guide}");
        assert!(guide.contains("shadow.env"), "{guide}");
        assert!(!looks_like_secret(&guide), "{guide}");
    }

    /// A script that never exits. It writes its own pid and that of a child
    /// in its process group beside itself.
    fn hanging(dir: &Path, name: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        crate::test_exec::write_exec(
            &p,
            "#!/bin/sh\nsleep 600 &\necho $$ $! > \"$0.pid.tmp\"\nmv \"$0.pid.tmp\" \"$0.pid\"\nwait\n",
        );
        p
    }

    /// #692: a `gh` that never answers is killed and reaped at the limit, and
    /// the login is unknown, not failed.
    #[test]
    fn a_hung_gh_is_killed_and_the_login_is_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let gh = hanging(dir.path(), "gh");
        // On a loaded host the script may not have started inside a short
        // limit: such a run is repeated with a longer one.
        let mut limit = Duration::from_millis(500);
        loop {
            let started = Instant::now();
            let snap = probe(ProbeOpts {
                config_path: &dir.path().join("config.toml"),
                gh_cli: gh.to_str().unwrap(),
                shadow_token_env: "",
                probe_ssh: false,
                probe_scopes: true,
                limit,
            });
            // Slack for a loaded host, far below a limit that is ignored.
            assert!(started.elapsed() < limit + Duration::from_secs(30));
            assert_eq!(snap.gh, Login::Unknown);
            assert!(snap.gh_detail.starts_with("unknown: "), "{snap:?}");
            assert!(snap.scopes_unknown, "{snap:?}");
            let guide = format_init_guide(&snap);
            assert!(!guide.contains("not logged in"), "{guide}");
            if let Ok(pids) = std::fs::read_to_string(dir.path().join("gh.pid")) {
                let pids: Vec<i64> = pids
                    .split_whitespace()
                    .map(|p| p.parse().unwrap())
                    .collect();
                assert!(!crate::db::pid_alive(pids[0]), "gh was not reaped");
                // The child is reaped by init, a moment later.
                let end = Instant::now() + Duration::from_secs(30);
                while crate::owner::process_exited(pids[1]) != Some(true) {
                    assert!(Instant::now() < end, "the child of gh was left running");
                    std::thread::sleep(Duration::from_millis(20));
                }
                return;
            }
            limit *= 2;
            assert!(limit < Duration::from_secs(120), "gh never started");
        }
    }

    #[test]
    fn a_hung_ssh_is_unknown_and_a_refused_one_failed() {
        let dir = tempfile::tempdir().unwrap();
        let ssh = hanging(dir.path(), "ssh");
        let (login, detail) = ssh_github(ssh.to_str().unwrap(), Duration::from_millis(300));
        assert_eq!(login, Login::Unknown);
        assert!(detail.starts_with("unknown: "), "{detail}");

        let args = dir.path().join("args");
        let refused = dir.path().join("ssh-refused");
        crate::test_exec::write_exec(
            &refused,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\necho 'Permission denied (publickey).' >&2\nexit 255\n",
                args.display()
            ),
        );
        let (login, _) = ssh_github(refused.to_str().unwrap(), Duration::from_secs(120));
        assert_eq!(login, Login::Failed);
        let dead = dir.path().join("ssh-dead");
        crate::test_exec::write_exec(
            &dead,
            "#!/bin/sh\necho 'Timeout, server github.com not responding.' >&2\nexit 255\n",
        );
        let (login, detail) = ssh_github(dead.to_str().unwrap(), Duration::from_secs(120));
        assert_eq!(login, Login::Unknown, "{detail}");
        let args = std::fs::read_to_string(args).unwrap();
        assert!(
            args.contains("-o ServerAliveInterval=5 -o ServerAliveCountMax=2"),
            "{args}"
        );
    }
}
