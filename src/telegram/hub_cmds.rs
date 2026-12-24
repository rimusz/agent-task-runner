//! Telegram commands for hub operations: `/worker add|drain|undrain|remove`,
//! `/hub cycles|reassign|reset`. Chats are already owner-gated by `update_allowed`;
//! every change goes through a Confirm card first.

use super::confirm::{apply_edit, usage};
use super::*;
use crate::app::{ConfigHandle, ServeState};

#[derive(Debug, Clone)]
pub(crate) enum HubAction {
    Add {
        name: String,
        status_url: String,
    },
    Drain(String),
    Undrain(String),
    /// #549: `/drain` / `/undrain` as the assistant proposed it, confirmed:
    /// applied on the hub, or sent to it from a worker ([`drain_now`]).
    DrainNow {
        name: String,
        drain: bool,
        cancel: bool,
    },
    Remove(String),
    Reassign {
        repo: String,
        issue: i64,
    },
    Reset {
        repo: String,
        issue: i64,
    },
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

/// `/hub cycles`: lanes the hub is following (not finished) with state and age.
/// A bot whose hub runs in another process asks that hub; when it cannot,
/// it shows this process's own record under a one-line note.
pub(super) fn cycles(shared: &Shared, chat: i64) -> Outgoing {
    use crate::hub_command::{cycles_text, send, Command, Request};
    if let Some(url) = crate::hub_command::forward_target(&shared.config, &shared.serve) {
        let cfg = shared.config.snapshot();
        return text(
            chat,
            match send(&cfg, &url, &Request::bare(Command::Cycles)) {
                Ok(t) => t,
                Err(why) => format!(
                    "hub view not available ({why}); this process's own record:\n{}",
                    cycles_text(&shared.config, &shared.db)
                ),
            },
        );
    }
    text(chat, cycles_text(&shared.config, &shared.db))
}

/// The `/hosts` card (Telegram HTML body). A bot whose hub runs in another
/// process shows the hub's card; when it cannot reach it (no key, hub down,
/// an older hub), this process's own card with a one-line note.
pub(super) fn hosts_html(shared: &Shared) -> String {
    use crate::hub_command::{send, Command, Request};
    let Some(url) = crate::hub_command::forward_target(&shared.config, &shared.serve) else {
        return crate::tgagent::hosts_html(shared);
    };
    let cfg = shared.config.snapshot();
    let esc = super::markdown::html_escape;
    match send(&cfg, &url, &Request::bare(Command::Hosts)) {
        Ok(card) => after_title(&card, &format!("<i>from the hub at {}</i>", esc(&url))),
        Err(why) => after_title(
            &crate::tgagent::hosts_html(shared),
            &format!(
                "<i>hub view not available ({}); this process's own view:</i>",
                esc(&why)
            ),
        ),
    }
}

/// `card` with `line` after its first line (the title).
fn after_title(card: &str, line: &str) -> String {
    match card.split_once('\n') {
        Some((title, rest)) => format!("{title}\n{line}\n{rest}"),
        None => format!("{card}\n{line}\n"),
    }
}

fn known_worker(config: &ConfigHandle, name: &str) -> Option<String> {
    let cfg = config.read();
    crate::hub_config::find_worker(&cfg.workers, name)
        .ok()
        .map(|w| w.name.clone())
}

pub(super) fn handle_worker<'a>(
    config: &ConfigHandle,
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
            let Some(name) = known_worker(config, &name) else {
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
            let on_hub = crate::hub_command::forward_target(&shared.config, &shared.serve)
                .map(|u| format!(" (sent to the hub at {u})"))
                .unwrap_or_default();
            let (action, prompt) = if sub == "reassign" {
                (
                    HubAction::Reassign {
                        repo: repo.clone(),
                        issue,
                    },
                    format!("Reassign {repo}#{issue} lanes to other workers{on_hub}? The old worker's task keeps running until you cancel it there."),
                )
            } else {
                (
                    HubAction::Reset {
                        repo: repo.clone(),
                        issue,
                    },
                    format!("Reset the hub cycle for {repo}#{issue}{on_hub}? Hub rows are dropped; GitHub labels stay. Re-apply an intake label to start again."),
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
    text(chat, drain_now(shared, &name, drain, cancel))
}

/// `/drain` or `/undrain` (`drain`) of worker `name`: on the hub, or sent to
/// the hub this worker reports to.
pub(super) fn drain_now_result(
    shared: &Shared,
    name: &str,
    drain: bool,
    cancel: bool,
) -> std::result::Result<String, String> {
    if crate::hub_command::hub_here(&shared.config, &shared.serve) {
        return crate::hub_command::apply_drain_result(shared, name, drain, cancel);
    }
    let Some(url) = crate::hub_command::forward_target(&shared.config, &shared.serve) else {
        let msg = if shared.role().runs_hub() {
            "drain and undrain run on the hub; this process does not run one ([hub] enabled is off) and reports to none ([hub_report] hub_url)"
        } else {
            "drain and undrain run on the hub; this worker reports to none ([hub_report] hub_url)"
        };
        return Err(msg.into());
    };
    if !crate::config::valid_repo_name(name) {
        return Err(format!("bad worker name {name:?}"));
    }
    let name = name.to_string();
    let cfg = shared.config.snapshot();
    let req = crate::hub_command::Request {
        command: if drain {
            crate::hub_command::Command::Drain
        } else {
            crate::hub_command::Command::Undrain
        },
        worker: name,
        cancel,
        ..crate::hub_command::Request::bare(crate::hub_command::Command::Drain)
    };
    crate::hub_command::send(&cfg, &url, &req)
}

pub(super) fn drain_now(shared: &Shared, name: &str, drain: bool, cancel: bool) -> String {
    match drain_now_result(shared, name, drain, cancel) {
        Ok(s) | Err(s) => s,
    }
}

/// #549: the Confirm card for a `/drain <worker> [--cancel]` or `/undrain
/// <worker>` the assistant proposed. Words after the name other than
/// `--cancel` ("till tomorrow") are left out: a drain has no end time, and
/// the card says so. `None`: `cmd` is neither (or has no worker name; the
/// command's own usage line answers that).
pub(super) fn propose_drain(chat: i64, cmd: &str) -> Option<Outgoing> {
    let mut parts = cmd.split_whitespace();
    let drain = match parts.next()? {
        "/drain" => true,
        "/undrain" => false,
        _ => return None,
    };
    let name = parts.next()?.to_string();
    let cancel = drain && parts.any(|p| p == "--cancel");
    let prompt = if !drain {
        format!("Let {name} take lanes again?")
    } else if cancel {
        format!("Drain {name}? It takes no new lanes; in-flight lanes are cancelled and moved. No end time: /undrain {name} lets it take lanes again.")
    } else {
        format!("Drain {name}? It takes no new lanes; in-flight lanes finish. No end time: /undrain {name} lets it take lanes again.")
    };
    Some(super::confirm::confirm(
        chat,
        super::Action::Hub(HubAction::DrainNow {
            name,
            drain,
            cancel,
        }),
        &prompt,
    ))
}

/// Run a confirmed action. Returns `Ok(reply)` on success or `Err(reply)` on failure.
pub(super) fn apply(shared: &Shared, action: HubAction) -> std::result::Result<String, String> {
    let path = &shared.config.path;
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
        HubAction::Undrain(n) => apply_undrain_with(shared, &n, Shared::reload),
        HubAction::Remove(n) => apply_edit(shared, || crate::worker_cmd::remove(path, &n)),
        HubAction::DrainNow {
            name,
            drain,
            cancel,
        } => drain_now_result(shared, &name, drain, cancel),
        HubAction::Reassign { repo, issue } => hub_change(
            &shared.config,
            &shared.serve,
            crate::hub_command::Command::Reassign,
            &repo,
            issue,
        )
        .unwrap_or_else(|| crate::hub_command::reassign_result(&shared.db, &repo, issue)),
        HubAction::Reset { repo, issue } => hub_change(
            &shared.config,
            &shared.serve,
            crate::hub_command::Command::Reset,
            &repo,
            issue,
        )
        .unwrap_or_else(|| {
            crate::hub_command::reset_result(&shared.db, &repo, issue, "telegram /hub reset")
        }),
    }
}

/// Apply `/worker undrain <name>`: write the config edit, reload, and run
/// `undrain_cleanup` whenever the write succeeded (even if the reload failed),
/// matching `hub_command::apply_drain_result`.
pub(super) fn apply_undrain_with(
    shared: &Shared,
    name: &str,
    reload: impl FnOnce(&Shared) -> Result<Config>,
) -> std::result::Result<String, String> {
    let msg = match crate::worker_cmd::set_drain(&shared.config.path, name, false) {
        Ok(m) => m,
        Err(e) => return Err(format!("failed: {e:#}")),
    };
    let (failed, mut out) = match reload(shared) {
        Ok(_) => (false, msg),
        Err(e) => (true, format!("{msg} (reload: {e:#})")),
    };
    let cfg = shared.config.snapshot();
    let cleanup = crate::worker_cmd::undrain_cleanup(&cfg, &shared.db, name);
    if !cleanup.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&cleanup);
    }
    if failed {
        Err(out)
    } else {
        Ok(out)
    }
}

/// A confirmed `/hub reassign` or `/hub reset` on a bot whose hub runs in
/// another process: sent to that hub (`None` = apply here).
fn hub_change(
    config: &ConfigHandle,
    serve: &ServeState,
    command: crate::hub_command::Command,
    repo: &str,
    issue: i64,
) -> Option<std::result::Result<String, String>> {
    let url = crate::hub_command::forward_target(config, serve)?;
    let cfg = config.snapshot();
    let req = crate::hub_command::Request {
        repo: repo.to_string(),
        issue,
        ..crate::hub_command::Request::bare(command)
    };
    Some(crate::hub_command::send(&cfg, &url, &req))
}
