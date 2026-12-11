//! Telegram commands for hub operations: `/workers`, `/worker add|drain|undrain|remove`,
//! `/hub cycles|reassign|reset`. Chats are already owner-gated by `update_allowed`;
//! every change goes through a Confirm card first.

use super::confirm::{apply_edit, usage};
use super::*;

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

/// `/workers`: the `atr worker list` view, with a live `/status` check. A
/// bot whose hub runs in another process asks that hub.
pub(super) fn workers(shared: &Shared, chat: i64) -> Outgoing {
    if let Some(url) = crate::hub_command::forward_target(shared) {
        let cfg = shared.config.read().unwrap().clone();
        let req = crate::hub_command::Request {
            command: crate::hub_command::Command::Workers,
            worker: String::new(),
            cancel: false,
        };
        return text(chat, crate::hub_command::forward(&cfg, &url, &req));
    }
    text(chat, crate::hub_command::workers_text(shared))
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

/// `/drain <worker> [--cancel]` and `/undrain <worker>`. No Confirm card:
/// the reply is the result. Owner chats only (the caller already checked).
/// Applied here when this process runs the hub, else sent to the hub this
/// process reports to (`[hub_report] hub_url`).
pub(super) fn drain_word<'a>(
    shared: &Shared,
    chat: i64,
    drain: bool,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Outgoing {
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
    if crate::hub_command::hub_here(shared) {
        return text(
            chat,
            crate::hub_command::apply_drain(shared, &name, drain, cancel),
        );
    }
    let Some(url) = crate::hub_command::forward_target(shared) else {
        let msg = if shared.role().runs_hub() {
            "drain and undrain run on the hub; this host is not a hub ([hub] enabled is off) and reports to none ([hub_report] hub_url)"
        } else {
            "drain and undrain run on the hub; this worker reports to none ([hub_report] hub_url)"
        };
        return text(chat, msg.into());
    };
    if !crate::config::valid_repo_name(&name) {
        return text(chat, format!("bad worker name {name:?}"));
    }
    let cfg = shared.config.read().unwrap().clone();
    let req = crate::hub_command::Request {
        command: if drain {
            crate::hub_command::Command::Drain
        } else {
            crate::hub_command::Command::Undrain
        },
        worker: name,
        cancel,
    };
    text(chat, crate::hub_command::forward(&cfg, &url, &req))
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
            let msg = apply_edit(shared, || crate::worker_cmd::set_drain(path, &n, false));
            let cfg = shared.config.read().unwrap().clone();
            msg + &crate::worker_cmd::undrain_cleanup(&cfg, &shared.db, &n)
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
