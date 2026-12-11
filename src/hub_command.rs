//! Chat `/drain`, `/undrain` and `/workers` when the chat bot and the hub
//! run in different processes (the split hub + worker layout).
//!
//! The bot's process checks the owner allow-list as before, then POSTs the
//! command to `<[hub_report] hub_url>/hub/command` with the key from
//! `[hub_report] command_token_file`. The hub checks that key against its
//! own `[hub] command_token_file` and applies the command exactly as its own
//! `/drain` does. The key is never logged or shown.

use crate::app::Shared;
use crate::hub_config::WorkerEntry;
use anyhow::Result;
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
    Workers,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub command: Command,
    #[serde(default)]
    pub worker: String,
    #[serde(default)]
    pub cancel: bool,
}

/// The key in a key file, trimmed. `None` when unreadable or empty.
pub fn read_key(path: &Path) -> Option<String> {
    let t = std::fs::read_to_string(path).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// This process runs the hub (and so applies a chat command itself).
pub fn hub_here(shared: &Shared) -> bool {
    shared.role().runs_hub() && shared.config.read().unwrap().hub.enabled
}

/// The hub to forward a chat command to: this process does not run the hub
/// and reports to one (`[hub_report] hub_url`).
pub fn forward_target(shared: &Shared) -> Option<String> {
    if hub_here(shared) {
        return None;
    }
    let url = shared.config.read().unwrap().hub_report.hub_url.clone();
    (!url.is_empty()).then_some(url)
}

/// Bot side: send `req` to the hub at `hub_url` and return the text for the
/// chat. Every failure says so, and whether anything changed.
pub fn forward(cfg: &crate::config::Config, hub_url: &str, req: &Request) -> String {
    let Some(path) = cfg.hub_report.command_token_file.as_deref() else {
        return format!(
            "{} run on the hub, in another service. To send them from this chat, set [hub_report] command_token_file here and [hub] command_token_file on the hub to files with the same key. Nothing changed.",
            what(req)
        );
    };
    let Some(key) = read_key(path) else {
        return "cannot read the key in [hub_report] command_token_file (missing or empty file). Nothing changed.".into();
    };
    if !safe_url(hub_url) {
        return "the key is only sent over https or to a hub on this host (http://127.0.0.1, localhost or [::1]); change [hub_report] hub_url. Nothing changed.".into();
    }
    let url = format!("{hub_url}{ROUTE}");
    let resp = ureq::AgentBuilder::new()
        .timeout(TIMEOUT)
        .redirects(0)
        .build()
        .post(&url)
        .set("Authorization", &format!("Bearer {key}"))
        .send_json(req);
    let unchanged = if req.command == Command::Workers {
        ""
    } else {
        " Nothing changed."
    };
    match resp {
        Ok(r) if r.status() == 200 => {
            let body: Value = r.into_json().unwrap_or(Value::Null);
            match body.get("text").and_then(Value::as_str) {
                Some(t) => t.to_string(),
                None => "the hub answered without a result; check /workers".into(),
            }
        }
        Ok(r) => format!(
            "the hub answered HTTP {}; check /workers before trying again",
            r.status()
        ),
        Err(ureq::Error::Status(code, r)) => {
            let body: Value = r.into_json().unwrap_or(Value::Null);
            let why = body.get("error").and_then(Value::as_str).unwrap_or("");
            match code {
                // Refused before anything was applied.
                400 => format!("the hub refused it ({why}).{unchanged}"),
                401 => format!("the hub refused the key: [hub_report] command_token_file here must hold the same key as [hub] command_token_file on the hub.{unchanged}"),
                404 => format!("the hub at {hub_url} has no {ROUTE} (an older atr). Upgrade the hub, or run `atr worker drain` / `atr worker undrain` on it.{unchanged}"),
                503 => format!("the hub does not take chat commands: {why}.{unchanged}"),
                409 => format!("{hub_url} is not a hub: {why}.{unchanged}"),
                // A 500 may come after the config was written.
                _ => format!("the hub answered HTTP {code} {why}; it may or may not have applied it, check /workers"),
            }
        }
        Err(ureq::Error::Transport(t)) => match t.kind() {
            ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => {
                format!("hub not reachable at {hub_url} ({t}).{unchanged}")
            }
            _ if req.command == Command::Workers => {
                format!("no answer from the hub at {hub_url} ({t})")
            }
            _ => format!(
                "no answer from the hub at {hub_url} ({t}); it may or may not have applied it, check /workers"
            ),
        },
    }
}

/// https anywhere, plain http only to loopback: the key must not cross a
/// network in clear text.
pub fn safe_url(hub_url: &str) -> bool {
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
        Command::Workers => "/workers",
        _ => "drain and undrain",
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
    let path = shared.config.read().unwrap().hub.command_token_file.clone();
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
    let text = match req.command {
        Command::Workers => workers_text(shared),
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
            apply_drain(shared, name, drain, drain && req.cancel)
        }
    };
    Reply {
        code: 200,
        body: json!({"ok": true, "text": text}),
    }
}

/// The `atr worker list` view with a live `/status` check, for `/workers`.
pub fn workers_text(shared: &Shared) -> String {
    let cfg = shared.config.read().unwrap().clone();
    if cfg.workers.is_empty() && !cfg.hub.enabled {
        return "this host is not a hub (no [hub] enabled, no [[worker]])".into();
    }
    let local = shared.status_json();
    let rows = crate::worker_cmd::list_with_heartbeats(
        &cfg,
        Some(&shared.db),
        &|w: &WorkerEntry| -> Result<Value> {
            if w.local {
                return Ok(local.clone());
            }
            crate::hub::http_status(&w.status_url, Duration::from_secs(4))
        },
        true,
    );
    crate::worker_cmd::list_text(&cfg, &rows)
}

/// Drain or undrain `name` on this hub, as `atr worker drain/undrain` does,
/// reload the config, and name the in-flight lanes. `cancel` (drain only)
/// marks those lanes to move and asks the worker to stop their runs.
pub fn apply_drain(shared: &Shared, name: &str, drain: bool, cancel: bool) -> String {
    let msg = match crate::worker_cmd::set_drain(&shared.config_path, name, drain) {
        Ok(m) if cancel => m.replace(
            "in-flight lanes finish",
            "in-flight lanes are cancelled and moved",
        ),
        Ok(m) => m,
        Err(e) => return format!("failed: {e:#}"),
    };
    let msg = match shared.reload() {
        Ok(_) => msg,
        Err(e) => format!("{msg}(reload: {e:#})"),
    };
    let wname = {
        let cfg = shared.config.read().unwrap();
        match crate::hub_config::find_worker(&cfg.workers, name) {
            Ok(w) => w.name.clone(),
            Err(_) => return msg,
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
        let cfg = shared.config.read().unwrap().clone();
        out.push_str(&crate::worker_cmd::undrain_cleanup(
            &cfg, &shared.db, &wname,
        ));
        return out;
    }
    if !cancel {
        out.push_str("those finish unless you pass --cancel\n");
        return out;
    }
    let keys: Vec<String> = mine
        .iter()
        .filter(|l| !l.task_key.is_empty())
        .map(|l| l.task_key.clone())
        .collect();
    let local = shared
        .config
        .read()
        .unwrap()
        .workers
        .iter()
        .find(|w| w.name == wname)
        .is_some_and(|w| w.local);
    // Mark first: the next outcome pass then moves each lane, started or
    // not, whatever its retry budget, when the cancelled run shows up.
    if let Err(e) = shared.db.hub_mark_reassign_worker(&wname) {
        out.push_str(&format!("reassign: {e:#}\n"));
    }
    if local {
        for k in &keys {
            if !crate::hub_report::cancel_for_hub(shared, k) {
                out.push_str(&format!("cancel {k}: failed (see the log)\n"));
            }
        }
    } else if !keys.is_empty() {
        crate::hub_report::queue_worker_cancels(&shared.db, &wname, &keys);
    }
    shared.hub_link.push();
    out.push_str(
        "cancel requested. The hub moves a lane when another worker may take that repo.\n",
    );
    out
}
