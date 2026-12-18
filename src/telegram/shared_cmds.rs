//! Telegram `/config shared | pull | class ... | repo ...`: show and edit the
//! hub-owned shared config (class lists and repo list). Chats are already
//! owner-gated by `update_allowed`; every edit goes through a Confirm card.
//! On a host that follows a hub the lists are read-only.

use super::confirm::{apply_edit, usage};
use super::*;

#[derive(Debug, Clone)]
pub(crate) enum SharedAction {
    ClassSet {
        name: String,
        providers: Vec<String>,
        strict: Option<bool>,
    },
    ClassRemove(String),
    RepoAdd {
        github: String,
        path: String,
        name: Option<String>,
    },
    RepoRemove(String),
    RepoNotify {
        name: String,
        agent: String,
    },
}

pub(super) const USAGE: &str = "/config shared | pull | class set <label> <providers> [strict|loose] | class remove <label> | repo add <owner/repo> <path> [name] | repo remove <name> | repo notify <name> <agent|none> | get <key> | set <key> <value>";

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

/// `/config shared`: the lists, their version, and (on the hub) every
/// worker's state from a live `/status` read.
pub(super) fn show(shared: &Shared, chat: i64) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    let drifts = if cfg.shared_config.serve {
        crate::worker_cmd::shared_drifts(
            &cfg,
            &|w| crate::hub::http_status(&w.status_url, Duration::from_secs(4)),
            true,
        )
    } else {
        Vec::new()
    };
    text(
        chat,
        crate::shared_config::text(&cfg, Some(&shared.db), &drifts),
    )
}

/// `/config pull` (worker): ask the hub now and apply a new version.
fn pull(shared: &Shared, chat: i64) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    let result = crate::shared_config::pull(&cfg);
    shared.shared_cfg.record_pull(&result);
    let msg = match result {
        Err(e) => format!("pull failed: {e:#}"),
        Ok(crate::shared_config::Pulled::Unchanged(v)) => {
            format!("shared config {v}: already applied")
        }
        Ok(crate::shared_config::Pulled::Updated { from, to }) => match shared.reload() {
            Ok(_) => format!(
                "shared config {to} applied (was {})",
                from.as_deref().unwrap_or("nothing")
            ),
            Err(e) => format!("pulled {to}, but the reload failed: {e:#}"),
        },
    };
    text(chat, msg)
}

/// `/config <sub> ...` for the shared lists. `None` = not one of ours.
pub(super) fn handle<'a>(
    shared: &Shared,
    chat: i64,
    sub: &str,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Option<Outgoing> {
    let path = &shared.config_path;
    let out = match sub {
        "shared" | "lists" => show(shared, chat),
        "pull" => pull(shared, chat),
        "class" => match parts.next().unwrap_or("") {
            "set" => {
                let name = parts.next().unwrap_or("").to_string();
                let mut words: Vec<&str> = parts.collect();
                let strict = match words.last().copied() {
                    Some("strict") => Some(true),
                    Some("loose") => Some(false),
                    _ => None,
                };
                if strict.is_some() {
                    words.pop();
                }
                let providers = crate::shared_config::parse_provider_list(&words);
                if name.is_empty() || providers.is_empty() {
                    return Some(usage(chat, USAGE));
                }
                match crate::shared_config::preview_class(path, &name, &providers, strict) {
                    Ok(c) => confirm(
                        chat,
                        Action::Shared(SharedAction::ClassSet {
                            name,
                            providers,
                            strict,
                        }),
                        &format!(
                            "Set {}?\n{} → {}\nWorkers that follow this hub pull the new version.",
                            c.key, c.old, c.new
                        ),
                    ),
                    Err(e) => fail(chat, e),
                }
            }
            "remove" | "rm" => {
                let name = parts.next().unwrap_or("").to_string();
                if name.is_empty() {
                    return Some(usage(chat, USAGE));
                }
                match crate::shared_config::preview_class(path, &name, &[], None) {
                    Ok(c) => confirm(
                        chat,
                        Action::Shared(SharedAction::ClassRemove(name)),
                        &format!(
                            "Remove {}?\n{} → {}\nTasks with that label then use the global provider order.",
                            c.key, c.old, c.new
                        ),
                    ),
                    Err(e) => fail(chat, e),
                }
            }
            _ => usage(chat, USAGE),
        },
        "repo" => {
            if let Err(e) = crate::shared_config::ensure_editable(path) {
                return Some(fail(chat, e));
            }
            let verb = parts.next().unwrap_or("");
            let first = parts.next().unwrap_or("").to_string();
            if first.is_empty() {
                return Some(usage(chat, USAGE));
            }
            match verb {
                "add" => {
                    let dir = parts.next().unwrap_or("").to_string();
                    let name = parts.next().map(str::to_string);
                    let slug = match crate::config::parse_github_slug(&first) {
                        Ok(s) => s,
                        Err(e) => return Some(fail(chat, e)),
                    };
                    if dir.is_empty() {
                        return Some(usage(chat, USAGE));
                    }
                    confirm(
                        chat,
                        Action::Shared(SharedAction::RepoAdd {
                            github: slug.clone(),
                            path: dir.clone(),
                            name,
                        }),
                        &format!(
                            "Add repo {slug} (checkout {dir} on this host) to the repo list? The checkout must already exist."
                        ),
                    )
                }
                "remove" | "rm" => {
                    let known = shared
                        .config
                        .read()
                        .unwrap()
                        .repos
                        .iter()
                        .any(|r| r.name == first);
                    if !known {
                        return Some(text(chat, format!("unknown repo {first}")));
                    }
                    confirm(
                        chat,
                        Action::Shared(SharedAction::RepoRemove(first.clone())),
                        &format!(
                            "Remove repo {first} from the repo list? Checkouts and tasks are untouched."
                        ),
                    )
                }
                "notify" => {
                    let raw = parts.next().unwrap_or("");
                    if raw.is_empty() {
                        return Some(usage(chat, USAGE));
                    }
                    let agent = if matches!(raw, "none" | "-") { "" } else { raw }.to_string();
                    let key = format!("repo.{first}.notify_agent");
                    match crate::config_edit::preview_set(path, &key, &format!("\"{agent}\"")) {
                        Ok(c) => confirm(
                            chat,
                            Action::Shared(SharedAction::RepoNotify { name: first, agent }),
                            &format!("Set {}?\n{} → {}", c.key, c.old, c.new),
                        ),
                        Err(e) => fail(chat, e),
                    }
                }
                _ => usage(chat, USAGE),
            }
        }
        _ => return None,
    };
    Some(out)
}

/// Run a confirmed edit. Returns `Ok(reply)` on success or `Err(reply)` on failure.
pub(super) fn apply(shared: &Shared, action: SharedAction) -> std::result::Result<String, String> {
    let path = &shared.config_path;
    let published = |msg: String| -> String {
        let cfg = shared.config.read().unwrap();
        if cfg.shared_config.serve {
            let v = crate::shared_config::Published::from_config(&cfg).version;
            format!("{msg}\nshared config is now {v}; workers pull it on their next poll")
        } else {
            format!("{msg}\n(not published: [shared_config] serve is off on this host)")
        }
    };
    match action {
        SharedAction::ClassSet {
            name,
            providers,
            strict,
        } => apply_edit(shared, || {
            crate::shared_config::set_class(path, &name, &providers, strict)
                .map(|c| format!("set {} {} → {}", c.key, c.old, c.new))
        })
        .map(published),
        SharedAction::ClassRemove(name) => apply_edit(shared, || {
            crate::shared_config::set_class(path, &name, &[], None)
                .map(|c| format!("removed {} ({})", c.key, c.old))
        })
        .map(published),
        SharedAction::RepoAdd {
            github,
            path: dir,
            name,
        } => {
            // The hub host's own worker labels, never an intake label.
            let label = shared
                .config
                .read()
                .unwrap()
                .workers
                .iter()
                .find(|w| w.local)
                .map(|w| w.all_labels().join(","));
            let msg = apply_edit(shared, || {
                crate::repos::add(
                    path,
                    &github,
                    crate::repos::AddOpts {
                        path: std::path::Path::new(&dir),
                        label: label.as_deref(),
                        name: name.as_deref(),
                        clone_if_missing: false,
                    },
                )
                .map(|m| m.trim_end().to_string())
            })?;
            let cfg = shared.config.read().unwrap();
            let listed = cfg
                .repos
                .iter()
                .find(|r| r.github == github)
                .is_none_or(|r| cfg.hub.repos.is_empty() || cfg.hub.repos.contains(&r.name));
            drop(cfg);
            if listed {
                Ok(published(msg))
            } else {
                Ok(format!(
                    "{msg}\nnot shared yet: add its name to [hub] repos (`/config set hub.repos [...]`)"
                ))
            }
        }
        SharedAction::RepoRemove(name) => apply_edit(shared, || {
            crate::repos::remove(path, &name).map(|m| m.trim_end().to_string())
        })
        .map(published),
        SharedAction::RepoNotify { name, agent } => apply_edit(shared, || {
            crate::config_edit::apply_set(
                path,
                &format!("repo.{name}.notify_agent"),
                &format!("\"{agent}\""),
            )
            .map(|c| format!("set {} {} → {}", c.key, c.old, c.new))
        })
        .map(published),
    }
}
