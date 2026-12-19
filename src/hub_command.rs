//! Chat `/drain`, `/undrain`, `/hosts` and `/hub cycles|reassign|reset`
//! when the chat bot and the hub run in different processes (the split hub +
//! worker layout).
//!
//! The bot's process checks the owner allow-list as before, then POSTs the
//! command to `<[hub_report] hub_url>/hub/command` with the key from
//! `[hub_report] command_token_file`. The hub checks that key against its
//! own `[hub] command_token_file` and applies the command exactly as its own
//! `/drain` does. The key is never logged or shown.

use crate::app::Shared;
use crate::util::ResultLogExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;

/// The hub route the bot's process POSTs to.
pub const ROUTE: &str = "/hub/command";
/// Largest request body the hub reads.
pub const MAX_BODY: usize = 4 * 1024;
/// HTTP budget for one command (a `--cancel` may stop local runs).
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Command {
    Drain,
    Undrain,
    /// The `/hosts` card (Telegram HTML), as the hub sees it.
    Hosts,
    /// `/hub cycles`.
    Cycles,
    /// `/hub reassign <repo> <issue>` (confirmed on the bot's side).
    Reassign,
    /// `/hub reset <repo> <issue>` (confirmed on the bot's side).
    Reset,
}

impl Command {
    /// Only reads: a failure changes nothing, and the bot may show its own
    /// view instead.
    pub fn read_only(self) -> bool {
        matches!(self, Command::Hosts | Command::Cycles)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub command: Command,
    #[serde(default)]
    pub worker: String,
    #[serde(default)]
    pub cancel: bool,
    /// `owner/repo` for reassign and reset.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub issue: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl Request {
    /// A command with no arguments (`/hosts`, `/hub cycles`).
    pub fn bare(command: Command) -> Self {
        Request {
            command,
            worker: String::new(),
            cancel: false,
            repo: String::new(),
            issue: 0,
        }
    }
}

/// The key in a key file, trimmed. `None` when unreadable or empty.
pub fn read_key(path: &Path) -> Option<String> {
    let t = std::fs::read_to_string(path).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// This process runs the hub (and so applies a chat command itself).
pub fn hub_here(shared: &Shared) -> bool {
    shared.role().runs_hub() && crate::util::read_or_recover(&shared.config).hub.enabled
}

/// The hub to forward a chat command to: this process does not run the hub
/// and reports to one (`[hub_report] hub_url`).
pub fn forward_target(shared: &Shared) -> Option<String> {
    if hub_here(shared) {
        return None;
    }
    let url = crate::util::read_or_recover(&shared.config)
        .hub_report
        .hub_url
        .clone();
    (!url.is_empty()).then_some(url)
}

/// Bot side: send `req` to the hub at `hub_url` and return the text for the
/// chat. Every failure says so, and whether anything changed.
pub fn forward(cfg: &crate::config::Config, hub_url: &str, req: &Request) -> String {
    send(cfg, hub_url, req).unwrap_or_else(|e| e)
}

/// Bot side: send `req` to the hub at `hub_url`. `Ok` is the hub's answer;
/// `Err` is the line for the chat that says what went wrong and whether
/// anything changed.
pub fn send(
    cfg: &crate::config::Config,
    hub_url: &str,
    req: &Request,
) -> std::result::Result<String, String> {
    let Some(path) = cfg.hub_report.command_token_file.as_deref() else {
        return Err(format!(
            "{} run on the hub, in another service. To send them from this chat, set [hub_report] command_token_file here and [hub] command_token_file on the hub to files with the same key.{}",
            what(req),
            unchanged(req)
        ));
    };
    let Some(key) = read_key(path) else {
        return Err(format!(
            "cannot read the key in [hub_report] command_token_file (missing or empty file).{}",
            unchanged(req)
        ));
    };
    if !safe_url(hub_url) {
        return Err(format!(
            "the key is only sent over https or to a hub on this host (http://127.0.0.1, localhost or [::1]); change [hub_report] hub_url.{}",
            unchanged(req)
        ));
    }
    let url = format!("{hub_url}{ROUTE}");
    let resp = ureq::AgentBuilder::new()
        .timeout(TIMEOUT)
        .redirects(0)
        .build()
        .post(&url)
        .set("Authorization", &format!("Bearer {key}"))
        .send_json(req);
    let unchanged = unchanged(req);
    let check = check_hint(req);
    match resp {
        Ok(r) if r.status() == 200 => {
            let body: Value = crate::util::read_json(r).unwrap_or(Value::Null);
            let ok = body.get("ok").and_then(Value::as_bool).unwrap_or(true);
            match body.get("text").and_then(Value::as_str) {
                Some(t) if ok => Ok(t.to_string()),
                Some(t) => Err(t.to_string()),
                None if req.command.read_only() => {
                    Err("the hub answered without a result".into())
                }
                None => Err(format!("the hub answered without a result; check {check}")),
            }
        }
        Ok(r) if req.command.read_only() => Err(format!("the hub answered HTTP {}", r.status())),
        Ok(r) => Err(format!(
            "the hub answered HTTP {}; check {check} before trying again",
            r.status()
        )),
        Err(ureq::Error::Status(code, r)) => {
            let body: Value = crate::util::read_json(r).unwrap_or(Value::Null);
            let why = body.get("error").and_then(Value::as_str).unwrap_or("");
            Err(match code {
                // A hub from before this command: serde names the variant.
                400 if why.contains("unknown variant") => format!(
                    "the hub at {hub_url} is an older atr that does not take {} from chat. Upgrade the hub.{unchanged}",
                    what(req)
                ),
                // Refused before anything was applied.
                400 => format!("the hub refused it ({why}).{unchanged}"),
                401 => format!("the hub refused the key: [hub_report] command_token_file here must hold the same key as [hub] command_token_file on the hub.{unchanged}"),
                404 => format!(
                    "the hub at {hub_url} has no {ROUTE} (an older atr). {}{unchanged}",
                    older_hint(req)
                ),
                503 => format!("the hub does not take chat commands: {why}.{unchanged}"),
                409 => format!("{hub_url} is not a hub: {why}.{unchanged}"),
                _ if req.command.read_only() => format!("the hub answered HTTP {code} {why}"),
                // A 500 may come after the config was written.
                _ => format!("the hub answered HTTP {code} {why}; it may or may not have applied it, check {check}"),
            })
        }
        Err(ureq::Error::Transport(t)) => Err(match t.kind() {
            ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => {
                format!("hub not reachable at {hub_url} ({t}).{unchanged}")
            }
            _ if req.command.read_only() => {
                format!("no answer from the hub at {hub_url} ({t})")
            }
            _ => format!(
                "no answer from the hub at {hub_url} ({t}); it may or may not have applied it, check {check}"
            ),
        }),
    }
}

/// " Nothing changed." for a command that changes something; reads say
/// nothing.
fn unchanged(req: &Request) -> &'static str {
    if req.command.read_only() {
        ""
    } else {
        " Nothing changed."
    }
}

/// Where to look when the outcome of a change is not known.
fn check_hint(req: &Request) -> &'static str {
    match req.command {
        Command::Reassign | Command::Reset => "/hub cycles",
        _ => "/hosts",
    }
}

fn older_hint(req: &Request) -> &'static str {
    match req.command {
        Command::Drain | Command::Undrain => {
            "Upgrade the hub, or run `atr worker drain` / `atr worker undrain` on it."
        }
        Command::Cycles => "Upgrade the hub, or run `atr hub cycles` on it.",
        _ => "Upgrade the hub.",
    }
}

/// The hub as this host knows it, for replies that would otherwise say
/// "this host is not a hub" on a host that reports to one.
pub fn not_hub_here(cfg: &crate::config::Config) -> String {
    let url = cfg.hub_report.hub_url.trim();
    if url.is_empty() {
        "this host is not a hub".into()
    } else {
        format!("this process does not run the hub; it reports to the hub at {url}")
    }
}

/// https anywhere, plain http only to loopback: the key must not cross a
/// network in clear text.
pub fn safe_url(hub_url: &str) -> bool {
    // A plain host and port: no `user@` (`http://127.0.0.1:1@other-host` is
    // not loopback), and no `?`, `#` or `\` before the path that would end
    // the host early. The path and anything after it are dropped before a
    // POST (the base URL is scheme, host and port).
    let authority = hub_url
        .split_once("://")
        .map_or("", |(_, r)| r.split('/').next().unwrap_or(""));
    if authority.is_empty() || authority.contains(['@', '?', '#', '\\']) {
        return false;
    }
    if hub_url.starts_with("https://") {
        return true;
    }
    let Some(rest) = hub_url.strip_prefix("http://") else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if let Some(r) = host_port.strip_prefix('[') {
        r.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn what(req: &Request) -> &'static str {
    match req.command {
        Command::Drain | Command::Undrain => "drain and undrain",
        Command::Hosts => "/hosts",
        Command::Cycles => "/hub cycles",
        Command::Reassign | Command::Reset => "/hub reassign and /hub reset",
    }
}

/// Hub side reply: HTTP code and JSON body.
#[derive(Debug)]
pub struct Reply {
    pub code: u16,
    pub body: Value,
}

fn err(code: u16, e: &str) -> Reply {
    Reply {
        code,
        body: json!({"ok": false, "error": e}),
    }
}

/// Hub side: check the key in `authorization` (the raw header), then apply.
/// Blocking.
pub fn receive(shared: &Shared, authorization: Option<&str>, body: &[u8]) -> Reply {
    if !hub_here(shared) {
        return err(409, "this atr does not run the hub");
    }
    let path = crate::util::read_or_recover(&shared.config)
        .hub
        .command_token_file
        .clone();
    let Some(path) = path else {
        return err(503, "[hub] command_token_file is not set on the hub");
    };
    let Some(want) = read_key(&path) else {
        return err(503, "the hub cannot read its [hub] command_token_file");
    };
    let Some(got) = authorization.and_then(crate::mcp::bearer_token) else {
        return err(401, "missing key");
    };
    if !crate::mcp::tokens_equal(&got, &want) {
        tracing::warn!("hub command: refused a request with a wrong key");
        return err(401, "invalid key");
    }
    let req: Request = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return err(400, &format!("bad request: {e}")),
    };
    let result = match req.command {
        Command::Hosts => Ok(crate::tgagent::hosts_html(shared)),
        Command::Cycles => Ok(cycles_text(shared)),
        Command::Reassign | Command::Reset => {
            let Some(repo) = repo_slug(&req.repo) else {
                return err(400, "bad repo (owner/repo)");
            };
            if req.issue <= 0 {
                return err(400, "bad issue number");
            }
            let reassign = req.command == Command::Reassign;
            tracing::info!(
                repo,
                issue = req.issue,
                reassign,
                "hub command from a chat bot"
            );
            if reassign {
                reassign_result(shared, repo, req.issue)
            } else {
                reset_result(shared, repo, req.issue, "chat /hub reset")
            }
        }
        Command::Drain | Command::Undrain => {
            let name = req.worker.trim();
            if !crate::config::valid_repo_name(name) {
                return err(400, "bad worker name");
            }
            let drain = req.command == Command::Drain;
            tracing::info!(
                worker = name,
                drain,
                cancel = req.cancel,
                "hub command from a chat bot"
            );
            apply_drain_result(shared, name, drain, drain && req.cancel)
        }
    };
    let (ok, text) = match result {
        Ok(t) => (true, t),
        Err(e) => (false, e),
    };
    Reply {
        code: 200,
        body: json!({"ok": ok, "text": text}),
    }
}

/// `owner/repo` with both parts plain GitHub names.
fn repo_slug(s: &str) -> Option<&str> {
    let s = s.trim();
    let (owner, name) = s.split_once('/')?;
    let part = |p: &str| {
        !p.is_empty()
            && p.len() <= 100
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (part(owner) && part(name)).then_some(s)
}

/// `/hub cycles`: lanes the hub is following (not finished) and any PR watch
/// records, with state and tries.
pub fn cycles_text(shared: &Shared) -> String {
    let lanes = match shared.db.hub_all_lanes() {
        Err(e) => return format!("failed: {e:#}"),
        Ok(l) => l,
    };
    let watch = crate::hub::pr_watch::load_records(&shared.db);
    if lanes.is_empty() && watch.is_empty() {
        return "no hub cycles recorded".into();
    }
    let mut out = String::new();
    if !lanes.is_empty() {
        out.push_str("hub cycles (repo#issue lane → worker: state)\n");
        for l in lanes.iter().rev().take(25) {
            out.push_str(&format!(
                "{}#{} {} → {}: {}{}{}\n",
                l.repo,
                l.issue,
                if l.lane.is_empty() { "whole" } else { &l.lane },
                l.worker,
                l.state,
                if l.tries > 0 { " (moved/retried)" } else { "" },
                if l.detail.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", l.detail)
                },
            ));
        }
    }
    if !watch.is_empty() {
        let max_tries = crate::util::read_or_recover(&shared.config)
            .hub
            .pr_watch_max_tries;
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("pr watch (repo#number: state, tries, next)\n");
        for r in watch.iter().take(25) {
            let res = if r.last_result.is_empty() {
                "watched"
            } else {
                r.last_result.as_str()
            };
            let next = if r.next_action.is_empty() {
                "none"
            } else {
                r.next_action.as_str()
            };
            out.push_str(&format!(
                "{}#{} ({}): {} tries={}/{max_tries} next={}\n",
                r.repo, r.number, r.item_kind, res, r.tries_used, next
            ));
        }
    }
    out
}

/// `/hub reassign`: mark the issue's assigned lanes to move on the next poll.
pub fn reassign_result(
    shared: &Shared,
    repo: &str,
    issue: i64,
) -> std::result::Result<String, String> {
    match shared.db.hub_request_reassign(repo, issue) {
        Ok(0) => Ok(format!("{repo}#{issue}: no assigned lane to move")),
        Ok(n) => Ok(format!(
            "{repo}#{issue}: {n} lane(s) will move on the next hub poll"
        )),
        Err(e) => Err(format!("failed: {e:#}")),
    }
}

pub fn reassign_text(shared: &Shared, repo: &str, issue: i64) -> String {
    match reassign_result(shared, repo, issue) {
        Ok(s) | Err(s) => s,
    }
}

/// `/hub reset`: drop the hub's rows for the issue (labels stay) and any
/// stored per-PR watch record. A PR-watch fix task still in flight keeps
/// its lock, so no second fix starts on the branch while it runs.
pub fn reset_result(
    shared: &Shared,
    repo: &str,
    issue: i64,
    source: &str,
) -> std::result::Result<String, String> {
    use crate::hub::pr_watch::WatchReset;
    match shared.db.hub_reset_issue(repo, issue) {
        Ok(n) => {
            let watch = match crate::hub::pr_watch::reset_record(&shared.db, repo, issue) {
                Ok(w) => w,
                Err(e) => {
                    if n > 0 {
                        shared
                            .db
                            .hub_record_event(repo, issue, "", "cycle_reset", source)
                            .or_log("db.hub_record_event");
                    }
                    return Err(format!(
                        "{repo}#{issue}: dropped {n} hub row(s); PR-watch record not cleared: {e:#}"
                    ));
                }
            };
            let had_watch = watch != WatchReset::None;
            if n > 0 || had_watch {
                shared
                    .db
                    .hub_record_event(repo, issue, "", "cycle_reset", source)
                    .or_log("db.hub_record_event");
            }
            let cleared = match &watch {
                WatchReset::KeptLock(key) => format!(
                    "cleared PR-watch record; kept the lock on fix {key} until the worker says it finished"
                ),
                _ => "cleared PR-watch record".to_string(),
            };
            Ok(if n == 0 && had_watch {
                format!("{repo}#{issue}: {cleared}")
            } else if had_watch {
                format!("{repo}#{issue}: dropped {n} hub row(s) and {cleared}")
            } else {
                format!("{repo}#{issue}: dropped {n} hub row(s)")
            })
        }
        Err(e) => Err(format!("failed: {e:#}")),
    }
}

pub fn reset_text(shared: &Shared, repo: &str, issue: i64, source: &str) -> String {
    match reset_result(shared, repo, issue, source) {
        Ok(s) | Err(s) => s,
    }
}

/// Drain or undrain `name` on this hub, as `atr worker drain/undrain` does,
/// reload the config, and name the in-flight lanes. `cancel` (drain only)
/// marks those lanes to move and asks the worker to stop their runs.
pub fn apply_drain_result(
    shared: &Shared,
    name: &str,
    drain: bool,
    cancel: bool,
) -> std::result::Result<String, String> {
    let msg = match crate::worker_cmd::set_drain(&shared.config_path, name, drain) {
        Ok(m) if cancel => m.replace(
            "in-flight lanes finish",
            "in-flight lanes are cancelled and moved",
        ),
        Ok(m) => m,
        Err(e) => return Err(format!("failed: {e:#}")),
    };
    let mut failed = false;
    let msg = match shared.reload() {
        Ok(_) => msg,
        Err(e) => {
            failed = true;
            format!("{msg}(reload: {e:#})")
        }
    };
    let wname = {
        let cfg = crate::util::read_or_recover(&shared.config);
        match crate::hub_config::find_worker(&cfg.workers, name) {
            Ok(w) => w.name.clone(),
            Err(_) => return if failed { Err(msg) } else { Ok(msg) },
        }
    };
    let mine: Vec<crate::db::HubLane> = shared
        .db
        .hub_active_lanes()
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.worker == wname && l.state == "assigned")
        .collect();
    let mut out = msg;
    if mine.is_empty() {
        out.push_str("in flight: none\n");
    } else {
        out.push_str("in flight:\n");
        for l in &mine {
            let lane = if l.lane.is_empty() {
                "whole"
            } else {
                l.lane.as_str()
            };
            let task = if l.task_key.is_empty() {
                "not started"
            } else {
                l.task_key.as_str()
            };
            out.push_str(&format!("- {}#{} {lane} {task}\n", l.repo, l.issue));
        }
    }
    if !drain {
        // Back in service: lanes a `--cancel` left waiting for a free worker
        // stay here and follow the usual retry.
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        out.push_str(&crate::worker_cmd::undrain_cleanup(
            &cfg, &shared.db, &wname,
        ));
        return if failed { Err(out) } else { Ok(out) };
    }
    if !cancel {
        out.push_str("those finish unless you pass --cancel\n");
        return if failed { Err(out) } else { Ok(out) };
    }
    let keys: Vec<String> = mine
        .iter()
        .filter(|l| !l.task_key.is_empty())
        .map(|l| l.task_key.clone())
        .collect();
    let local = crate::util::read_or_recover(&shared.config)
        .workers
        .iter()
        .find(|w| w.name == wname)
        .is_some_and(|w| w.local);
    // Mark first: the next outcome pass then moves each lane, started or
    // not, whatever its retry budget, when the cancelled run shows up.
    if let Err(e) = shared.db.hub_mark_reassign_worker(&wname) {
        failed = true;
        out.push_str(&format!("reassign: {e:#}\n"));
    }
    let mut cancel_failed = false;
    if local {
        for k in &keys {
            if !crate::hub_report::cancel_for_hub(shared, k) {
                failed = true;
                cancel_failed = true;
                out.push_str(&format!("cancel {k}: failed (see the log)\n"));
            }
        }
    } else if !keys.is_empty() {
        for k in crate::hub_report::queue_worker_cancels(&shared.db, &wname, &keys) {
            failed = true;
            cancel_failed = true;
            out.push_str(&format!("cancel {k}: failed (see the log)\n"));
        }
    }
    shared.hub_link.push();
    if !cancel_failed {
        out.push_str(
            "cancel requested. The hub moves a lane when another worker may take that repo.\n",
        );
    }
    if failed {
        Err(out)
    } else {
        Ok(out)
    }
}

pub fn apply_drain(shared: &Shared, name: &str, drain: bool, cancel: bool) -> String {
    match apply_drain_result(shared, name, drain, cancel) {
        Ok(s) | Err(s) => s,
    }
}
