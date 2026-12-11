//! Telegram commands for hub operations: `/workers`, `/worker add|drain|undrain|remove`,
//! `/hub cycles|reassign|reset`. Chats are already owner-gated by `update_allowed`;
//! every change goes through a Confirm card first.

use super::confirm::{apply_edit, usage};
use super::*;
use crate::hub_config::WorkerEntry;

#[derive(Debug, Clone)]
pub(crate) enum HubAction {
    Add { name: String, status_url: String },
    Drain(String),
    Undrain(String),
    Remove(String),
    Reassign { repo: String, issue: i64 },
    Reset { repo: String, issue: i64 },
}

pub(super) const WORKERS_USAGE: &str =
    "/worker add <name> <status_url> | drain <name> | undrain <name> | remove <name>";
pub(super) const HUB_USAGE: &str =
    "/hub  (hosts) | /hub cycles | /hub reassign <owner/repo> <issue> | /hub reset <owner/repo> <issue>";

fn text(chat: i64, t: String) -> Outgoing {
    Outgoing {
        chat_id: chat,
        text: sanitize(&t, &[]),
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

/// `/workers`: the `atr worker list` view, with a live `/status` check.
pub(super) fn workers(shared: &Shared, chat: i64) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    if cfg.workers.is_empty() && !cfg.hub.enabled {
        return text(
            chat,
            "this host is not a hub (no [hub] enabled, no [[worker]])".into(),
        );
    }
    let local = shared.status_json();
    let rows = crate::worker_cmd::list_with_heartbeats(
        &cfg,
        Some(&shared.db),
        &|w: &WorkerEntry| {
            if w.local {
                return Ok(local.clone());
            }
            crate::hub::http_status(&w.status_url, Duration::from_secs(4))
        },
        true,
    );
    text(chat, crate::worker_cmd::list_text(&cfg, &rows))
}

/// `/hub cycles`: lanes the hub is following (not finished) with state and age.
pub(super) fn cycles(shared: &Shared, chat: i64) -> Outgoing {
    match shared.db.hub_all_lanes() {
        Err(e) => fail(chat, e),
        Ok(lanes) if lanes.is_empty() => text(chat, "no hub cycles recorded".into()),
        Ok(lanes) => {
            let mut out = String::from("hub cycles (repo#issue lane → worker: state)\n");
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
            text(chat, out)
        }
    }
}

fn known_worker(shared: &Shared, name: &str) -> Option<String> {
    let cfg = shared.config.read().unwrap();
    crate::hub_config::find_worker(&cfg.workers, name)
        .ok()
        .map(|w| w.name.clone())
}

pub(super) fn handle_worker<'a>(
    shared: &Shared,
    chat: i64,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Outgoing {
    let sub = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("").to_string();
    if name.is_empty() {
        return usage(chat, WORKERS_USAGE);
    }
    if !crate::config::valid_repo_name(&name) {
        return text(chat, format!("bad worker name {name:?}"));
    }
    let (action, prompt) = match sub {
        "add" => {
            let url = parts.next().unwrap_or("").to_string();
            if url.is_empty() {
                return usage(chat, WORKERS_USAGE);
            }
            if !url.starts_with("https://") {
                return text(
                    chat,
                    "status_url must be https://… (tailnet /status)".into(),
                );
            }
            (
                HubAction::Add {
                    name: name.clone(),
                    status_url: url.clone(),
                },
                format!(
                    "Add worker {name} ({url})? atr checks /status first and refuses if it fails."
                ),
            )
        }
        "drain" | "undrain" | "remove" => {
            let Some(name) = known_worker(shared, &name) else {
                return text(chat, format!("unknown worker {name}"));
            };
            match sub {
                "drain" => (
                    HubAction::Drain(name.clone()),
                    format!("Drain {name}? It takes no new lanes; in-flight lanes finish."),
                ),
                "undrain" => (
                    HubAction::Undrain(name.clone()),
                    format!("Let {name} take lanes again?"),
                ),
                _ => (
                    HubAction::Remove(name.clone()),
                    format!(
                        "Remove worker {name} from the hub? Its host and tasks are untouched; issues already labelled for it keep that label."
                    ),
                ),
            }
        }
        _ => return usage(chat, WORKERS_USAGE),
    };
    confirm(chat, Action::Hub(action), &prompt)
}

fn repo_issue<'a>(parts: &mut impl Iterator<Item = &'a str>) -> Option<(String, i64)> {
    let first = parts.next()?;
    if let Some((repo, num)) = first.split_once('#') {
        let issue = num.trim().parse().ok()?;
        return (repo.contains('/') && issue > 0).then_some((repo.to_string(), issue));
    }
    let issue = parts.next()?.trim_start_matches('#').parse().ok()?;
    (first.contains('/') && issue > 0).then_some((first.to_string(), issue))
}

/// `/hub <sub> ...` (bare `/hub` is `/hosts`, handled by the caller).
pub(super) fn handle_hub<'a>(
    shared: &Shared,
    chat: i64,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Outgoing {
    match parts.next().unwrap_or("") {
        "cycles" | "lanes" => cycles(shared, chat),
        sub @ ("reassign" | "reset") => {
            let Some((repo, issue)) = repo_issue(parts) else {
                return usage(chat, HUB_USAGE);
            };
            let (action, prompt) = if sub == "reassign" {
                (
                    HubAction::Reassign {
                        repo: repo.clone(),
                        issue,
                    },
                    format!("Reassign {repo}#{issue} lanes to other workers? The old worker's task keeps running until you cancel it there."),
                )
            } else {
                (
                    HubAction::Reset {
                        repo: repo.clone(),
                        issue,
                    },
                    format!("Reset the hub cycle for {repo}#{issue}? Hub rows are dropped; GitHub labels stay. Re-apply an intake label to start again."),
                )
            };
            confirm(chat, Action::Hub(action), &prompt)
        }
        _ => usage(chat, HUB_USAGE),
    }
}

fn require_hub(shared: &Shared, chat: i64) -> Option<Outgoing> {
    if !shared.role().runs_hub() {
        return Some(text(chat, "drain and undrain run on the hub".into()));
    }
    if !shared.config.read().unwrap().hub.enabled {
        return Some(text(
            chat,
            "this host is not a hub ([hub] enabled is off)".into(),
        ));
    }
    None
}

/// `/drain <worker> [--cancel]` and `/undrain <worker]`. No Confirm card:
/// the reply is the result. Owner chats only (the caller already checked).
pub(super) fn drain_word<'a>(
    shared: &Shared,
    chat: i64,
    drain: bool,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Outgoing {
    if let Some(out) = require_hub(shared, chat) {
        return out;
    }
    let name = parts.next().unwrap_or("").trim().to_string();
    if name.is_empty() {
        return text(
            chat,
            if drain {
                "usage: /drain <worker> [--cancel]".into()
            } else {
                "usage: /undrain <worker>".into()
            },
        );
    }
    let mut cancel = false;
    for p in parts.by_ref() {
        if drain && p == "--cancel" {
            cancel = true;
        } else {
            return text(chat, format!("unexpected {p:?}"));
        }
    }
    text(chat, apply_drain(shared, &name, drain, cancel))
}

fn apply_drain(shared: &Shared, name: &str, drain: bool, cancel: bool) -> String {
    let msg = match crate::worker_cmd::set_drain(&shared.config_path, name, drain) {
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
        match shared.db.hub_clear_reassign_worker(&wname) {
            Ok(0) => {}
            Ok(n) => out.push_str(&format!("{n} lane(s) no longer waiting to move\n")),
            Err(e) => out.push_str(&format!("clear reassign: {e:#}\n")),
        }
        let dropped = crate::hub_report::clear_worker_cancels(&shared.db, &wname);
        if dropped > 0 {
            out.push_str(&format!(
                "{dropped} queued cancel(s) dropped; a run the worker already stopped stays stopped\n"
            ));
        }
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

/// Run a confirmed action. Returns the reply text.
pub(super) fn apply(shared: &Shared, action: HubAction) -> String {
    let path = &shared.config_path;
    match action {
        HubAction::Add { name, status_url } => apply_edit(shared, || {
            crate::worker_cmd::add(
                path,
                crate::worker_cmd::AddOpts {
                    name: &name,
                    label: None,
                    status_url: Some(&status_url),
                    local: false,
                    daytime_only: false,
                    window: None,
                    capabilities: &[],
                    disabled: false,
                    runner_lock: false,
                },
                &|u| crate::hub::http_status(u, Duration::from_secs(10)),
            )
        }),
        HubAction::Drain(n) => apply_edit(shared, || crate::worker_cmd::set_drain(path, &n, true)),
        HubAction::Undrain(n) => {
            apply_edit(shared, || crate::worker_cmd::set_drain(path, &n, false))
        }
        HubAction::Remove(n) => apply_edit(shared, || crate::worker_cmd::remove(path, &n)),
        HubAction::Reassign { repo, issue } => match shared.db.hub_request_reassign(&repo, issue) {
            Ok(0) => format!("{repo}#{issue}: no assigned lane to move"),
            Ok(n) => format!("{repo}#{issue}: {n} lane(s) will move on the next hub poll"),
            Err(e) => format!("failed: {e:#}"),
        },
        HubAction::Reset { repo, issue } => match shared.db.hub_reset_issue(&repo, issue) {
            Ok(n) => {
                if n > 0 {
                    let _ = shared.db.hub_record_event(
                        &repo,
                        issue,
                        "",
                        "cycle_reset",
                        "telegram /hub reset",
                    );
                }
                format!("{repo}#{issue}: dropped {n} hub row(s)")
            }
            Err(e) => format!("failed: {e:#}"),
        },
    }
}
