//! The assistant from a chat bot in the hub service (#447 part 3).
//!
//! The hub service runs no tasks, so by default an assistant turn does not
//! run there (#549 below is the exception). Chat with the assistant (plain
//! text, `@provider …`) and its commands ([`super::assistant_word`]:
//! `/new`, `/model`, `/assistant`, the agent's, items', automations',
//! skills' and suggestions' commands) go to ONE worker
//! over the part 2 route (`POST /worker/chat`, kind `chat`, the same key):
//! `[hub] assistant_worker` names it (`hub-host` = the worker on the hub's
//! own host), or the hub picks one and keeps it, so the conversation, the
//! agent's memory, items and reminders stay in one place. That worker runs
//! the turn with its own config: its `[telegram.assistant]`, its memory
//! folder and its `<worktree_root>/_src/assistant` workspace. The answer
//! rides on that worker's reports to the hub (`hub_report::leave_chat_to_hub`)
//! and says which worker ran it. `/watch` goes to every worker: each one
//! watches its own tasks.
//!
//! #549: `[hub] assistant_worker = "local"` (or `"hub"`) runs the assistant
//! in the hub service itself instead ([`runs_here`]): the hub's bot answers
//! chat and the assistant's commands with its own `[telegram.assistant]`,
//! providers, memory and sessions, and the hub's scheduler runs those turns
//! (and only those). Task commands, listings and `/watch` still go to the
//! workers.

use super::*;
use crate::app::{ConfigHandle, ServeState};
use crate::util::ResultLogExt;

/// `meta` key: the worker the hub last picked for the assistant.
pub(super) const META_PICK: &str = "hub_assistant_worker";
/// `[hub] assistant_worker` value for the worker on the hub's own host.
pub const HUB_HOST: &str = "hub-host";
/// #549: `[hub] assistant_worker` values that run the assistant in the hub
/// service itself (`local`, and `hub` as another name for it).
pub const IN_HUB: [&str; 2] = ["local", "hub"];

/// #549: `[hub] assistant_worker` asks the hub service to run the assistant
/// itself. A `[[worker]]` with that name (or alias) keeps the older meaning:
/// the setting names that worker.
pub fn local_mode(cfg: &crate::config::Config) -> bool {
    let want = cfg.hub.assistant_worker.trim();
    IN_HUB.iter().any(|v| want.eq_ignore_ascii_case(v))
        && !cfg.workers.iter().any(|w| {
            w.name.eq_ignore_ascii_case(want)
                || w.aliases.iter().any(|a| a.eq_ignore_ascii_case(want))
        })
}

/// #549: this process is the hub service and runs the assistant's turns
/// itself ([`local_mode`]).
pub fn runs_here(config: &ConfigHandle, serve: &ServeState) -> bool {
    routes_here(config, serve) && local_mode(&config.read())
}

/// #549: this process runs assistant turns: a task runner, or a hub service
/// in [`local_mode`].
pub fn turns_here(config: &ConfigHandle, serve: &ServeState) -> bool {
    serve.role().runs_tasks() || runs_here(config, serve)
}

/// #549: the hub service answers this assistant line (chat or one of the
/// assistant's commands) itself. `/watch` is about the workers' tasks and
/// still goes to every worker.
pub fn answers_here(config: &ConfigHandle, serve: &ServeState, text: &str) -> bool {
    let text = text.trim();
    let word = if text.starts_with('/') {
        crate::telegram::strip_bot_mention(text)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    };
    word != "/watch" && runs_here(config, serve)
}

/// A `status_url` on this host (loopback).
pub fn on_hub_host(status_url: &str) -> bool {
    let rest = status_url
        .trim()
        .split_once("://")
        .map_or(status_url.trim(), |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(r) = authority.strip_prefix('[') {
        r.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// The worker [`choose`] found, and how.
pub enum Choice {
    /// `[hub] assistant_worker` names it.
    Set(WorkerEntry),
    /// The hub's earlier pick, still up.
    Kept(WorkerEntry),
    /// Picked now; `last`: the worker it had before, if any.
    New {
        worker: WorkerEntry,
        last: Option<String>,
    },
    /// #525: placed by `[hub] assistant_hosts` for this turn.
    Placed(super::placement::Placed),
}

impl Choice {
    pub fn worker(&self) -> &WorkerEntry {
        match self {
            Choice::Set(w) | Choice::Kept(w) | Choice::New { worker: w, .. } => w,
            Choice::Placed(p) => &p.worker,
        }
    }
}

/// The worker that runs the assistant for this hub's bot, without saving a
/// new pick (#500: `/providers` reads it too). `skip`: workers that did not
/// take the connection just now. The error says why there is none.
pub fn choose(shared: &Shared, skip: &[String]) -> std::result::Result<Choice, String> {
    choose_for(shared, None, skip)
}

/// [`choose`] for a turn of `chat`: `[hub] assistant_hosts` keeps the worker
/// that chat (and topic) last ran on, not another chat's.
fn choose_for(
    shared: &Shared,
    chat: Option<i64>,
    skip: &[String],
) -> std::result::Result<Choice, String> {
    let cfg = shared.config.snapshot();
    let remote: Vec<&WorkerEntry> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled && !w.local)
        .collect();
    if remote.is_empty() {
        return Err("the hub has no [[worker]] to run the assistant on".into());
    }
    let last = || {
        shared
            .db
            .meta_get(META_PICK)
            .ok()
            .flatten()
            .filter(|n| !n.is_empty())
    };
    // #525: `[hub] assistant_hosts` places every turn by load.
    if !cfg.hub.assistant_hosts.is_empty() {
        let views = views(shared);
        let last = match chat {
            Some(c) => super::placement::last_for(
                &shared.db,
                c,
                super::placement::telegram_topic().flatten(),
            ),
            None => last(),
        };
        return super::placement::place(
            &views,
            &cfg.hub.assistant_hosts,
            last.as_deref(),
            skip,
            cfg.hub.placement_max_load,
        )
        .map(Choice::Placed)
        .ok_or_else(|| no_worker(&views, skip));
    }
    let want = cfg.hub.assistant_worker.trim();
    if !want.is_empty() {
        let found = if want.eq_ignore_ascii_case(HUB_HOST) {
            remote
                .iter()
                .find(|w| on_hub_host(&w.status_url))
                .map(|w| (*w).clone())
        } else {
            crate::hub_config::find_worker(&cfg.workers, want)
                .ok()
                .filter(|w| w.enabled && !w.local)
                .cloned()
        };
        return found.map(Choice::Set).ok_or_else(|| {
            if want.eq_ignore_ascii_case(HUB_HOST) {
                "[hub] assistant_worker = \"hub-host\", but no enabled [[worker]] has a status_url on this host (127.0.0.1 or localhost)".to_string()
            } else {
                format!("[hub] assistant_worker = \"{want}\" is not an enabled [[worker]] on the hub")
            }
        });
    }
    let views = views(shared);
    let last = last();
    let free = |v: &&View| v.up() && !skip.contains(&v.worker.name);
    if let Some(v) = last
        .as_deref()
        .and_then(|n| views.iter().find(|v| v.worker.name == n))
        .filter(free)
    {
        return Ok(Choice::Kept(v.worker.clone()));
    }
    // A worker that takes new work, on this host first; a drained or held
    // one only when no other is up.
    let mut cands: Vec<&View> = views
        .iter()
        .filter(free)
        .filter(|v| !v.worker.held())
        .collect();
    if cands.is_empty() {
        cands = views.iter().filter(free).collect();
    }
    cands.sort_by_key(|v| !on_hub_host(&v.worker.status_url));
    let Some(v) = cands.first() else {
        return Err(no_worker(&views, skip));
    };
    Ok(Choice::New {
        worker: v.worker.clone(),
        last,
    })
}

/// Why no worker can run the assistant now, worker by worker.
fn no_worker(views: &[View], skip: &[String]) -> String {
    let why: Vec<String> = views
        .iter()
        .map(|v| {
            let e = if skip.contains(&v.worker.name) {
                "did not answer just now"
            } else if v.error.is_empty() {
                "not read yet"
            } else {
                v.error.as_str()
            };
            format!("{}: {}", v.worker.name, clip(e, 120))
        })
        .collect();
    format!(
        "no worker that can run the assistant is reachable ({})",
        why.join("; ")
    )
}

/// The worker that runs the assistant for this hub's bot, and a line for the
/// chat when the hub picked it now (the first time, or after the one it had
/// went away). `skip`: workers that did not take the connection just now.
#[cfg(test)]
pub fn pick(
    shared: &Shared,
    skip: &[String],
) -> std::result::Result<(WorkerEntry, Option<String>), String> {
    pick_turn(shared, None, skip).map(|(w, note, _)| (w, note))
}

/// [`pick`], with the placement when `[hub] assistant_hosts` made it (#525).
/// `chat`: a follow-up in a chat whose turn the hub tends goes to that turn's
/// worker ([`super::placement::holder`]).
fn pick_turn(
    shared: &Shared,
    chat: Option<i64>,
    skip: &[String],
) -> std::result::Result<
    (
        WorkerEntry,
        Option<String>,
        Option<super::placement::Placed>,
    ),
    String,
> {
    let placing = !shared.config.read().hub.assistant_hosts.is_empty();
    if let Some(w) = chat
        .filter(|_| placing)
        .and_then(|c| super::placement::holder(&shared.config, &shared.db, c, skip))
    {
        let p = super::placement::Placed {
            worker: w.clone(),
            busy: None,
            left: None,
        };
        return Ok((w, None, Some(p)));
    }
    let (worker, last) = match choose_for(shared, chat, skip) {
        Err(why) => return Err(format!("{why}, so your message was not sent.")),
        Ok(Choice::Set(w) | Choice::Kept(w)) => return Ok((w, None, None)),
        // The chat's last worker follows the turn: `least_loaded` keeps it
        // while it is not busy. The "thinking" message says where it runs.
        Ok(Choice::Placed(p)) => {
            if let Some(c) = chat {
                let topic = super::placement::telegram_topic().flatten();
                super::placement::keep_for(&shared.db, c, topic, &p.worker.name);
            }
            return Ok((p.worker.clone(), None, Some(p)));
        }
        Ok(Choice::New { worker, last }) => (worker, last),
    };
    let name = worker.name.clone();
    shared.db.meta_set(META_PICK, &name).or_log("db.meta_set");
    let note = match last {
        Some(l) if l == name => None,
        Some(l) => {
            let known = shared.config.read()
                .workers
                .iter()
                .any(|w| w.enabled && !w.local && w.name == l);
            let why = if known {
                "not reachable"
            } else {
                "no longer an enabled [[worker]]"
            };
            Some(format!(
                "The assistant moved from worker {l} ({why}) to worker {name}. {name} has its own conversation, memory, items and reminders, not those on {l}. [hub] assistant_worker keeps it on one worker."
            ))
        }
        None => Some(format!(
            "The assistant runs on worker {name}: its conversation, memory, items and reminders are kept there. [hub] assistant_worker picks another."
        )),
    };
    Ok((worker, note, None))
}

/// Hub side: chat or an assistant command (`text`) from this hub's bot, run
/// on the worker that runs the assistant. `/watch` goes to every worker.
pub fn route(shared: &Shared, chat: i64, text: &str) -> Vec<Outgoing> {
    let text = text.trim();
    let line = if text.starts_with('/') {
        crate::telegram::strip_bot_mention(text)
    } else {
        text.to_string()
    };
    if line.split_whitespace().next() == Some("/watch") {
        return watch_everywhere(&shared.config, chat, &line);
    }
    let auto = {
        let cfg = shared.config.read();
        cfg.hub.assistant_worker.trim().is_empty() || !cfg.hub.assistant_hosts.is_empty()
    };
    // #525: a Telegram turn the hub places is routed under its chat's lock,
    // so it never overlaps the tending (or a move) of that chat's turn.
    let placing = !shared.config.read().hub.assistant_hosts.is_empty();
    let lock = super::placement::telegram_topic()
        .filter(|_| placing)
        .map(|topic| super::placement::chat_lock(chat, topic));
    let _held = lock.as_ref().map(|l| crate::util::lock_or_recover(l));
    if let Some(topic) = super::placement::telegram_topic().filter(|_| placing) {
        // Kept with a turn whose drop is not settled: it goes with that
        // turn, and the "thinking" message stays as it is.
        if super::placement::settle_before_routing(shared, chat, topic, &line) {
            return Vec::new();
        }
    }
    let mut skip: Vec<String> = Vec::new();
    loop {
        // #540: placement (it may read the workers' /status) and the POST
        // to the worker, timed.
        let placing_at = std::time::Instant::now();
        let (w, note, placed) = match pick_turn(shared, Some(chat), &skip) {
            Ok(p) => p,
            Err(why) => return vec![plain(chat, why)],
        };
        let placement_ms = placing_at.elapsed().as_millis() as u64;
        let req = request(Kind::Chat, chat, &line);
        let sending_at = std::time::Instant::now();
        let sent = send(&shared.config, &w, &req);
        tracing::info!(
            worker = %w.name,
            placement_ms,
            send_ms = sending_at.elapsed().as_millis() as u64,
            ok = sent.is_ok(),
            "hub: assistant turn handed to the worker"
        );
        match sent {
            Ok(outs) => {
                let mut outs = answer(&shared.config, &shared.db, &w, &req, outs);
                if let Some(p) = placed {
                    super::placement::took(
                        &shared.config,
                        &shared.db,
                        &w,
                        &req,
                        &mut outs,
                        p.busy.as_deref(),
                        p.left,
                    );
                }
                say_where(&mut outs, chat, &w.name, note);
                return outs;
            }
            // Nothing reached that worker: the hub picks another one (it
            // keeps no conversation of its own to lose).
            Err(why) if auto && why.contains(UNREACHABLE) => {
                tracing::info!(worker = %w.name, "hub: the assistant's worker is not reachable; picking another");
                skip.push(w.name.clone());
            }
            Err(why) if auto => return failed(&req, why),
            Err(why) => {
                return failed(
                    &req,
                    format!(
                        "the assistant runs on worker {} ([hub] assistant_worker): {why}",
                        w.name
                    ),
                )
            }
        }
    }
}

/// Say which worker runs the assistant: on the first message that is not
/// the "thinking" message (an answer to `/new`, `/items`, `/memory`, …),
/// and a line of its own when the hub picked the worker now.
fn say_where(outs: &mut Vec<Outgoing>, chat: i64, worker: &str, note: Option<String>) {
    let thinking = |o: &Outgoing| o.text.starts_with(crate::telegram::INTERIM_PREFIX);
    if let Some(o) = outs
        .iter_mut()
        .find(|o| !thinking(o) && o.edit_message_id.is_none() && o.callback_toast.is_none())
    {
        let mark = crate::telegram::HTML_MARK;
        if o.text.starts_with(mark) {
            o.text
                .push_str(&format!("\n<i>assistant on worker {}</i>", html(worker)));
        } else {
            o.text
                .push_str(&format!("\n(assistant on worker {worker})"));
        }
    }
    if let Some(n) = note {
        outs.insert(0, plain(chat, n));
    }
}

/// `/watch [on|off|status]` on every enabled worker: each watches its own
/// tasks and posts to this chat through the hub. One message: what each
/// worker said, or why it was not sent there.
fn watch_everywhere(config: &ConfigHandle, chat: i64, line: &str) -> Vec<Outgoing> {
    let workers: Vec<WorkerEntry> = config
        .read()
        .workers
        .iter()
        .filter(|w| w.enabled && !w.local)
        .cloned()
        .collect();
    if workers.is_empty() {
        return vec![plain(
            chat,
            "the hub has no [[worker]] whose tasks to watch, so nothing changed.".into(),
        )];
    }
    let req = request(Kind::Chat, chat, line);
    let answers: Vec<(String, std::result::Result<Vec<Out>, String>)> = std::thread::scope(|s| {
        let handles: Vec<_> = workers
            .iter()
            .map(|w| {
                let req = &req;
                (w.name.clone(), s.spawn(move || send(config, w, req)))
            })
            .collect();
        handles
            .into_iter()
            .map(|(n, h)| (n, h.join().unwrap_or_else(|_| Err("failed".into()))))
            .collect()
    });
    let mut text = String::from("Watch runs on each worker, for that worker's tasks:");
    for (name, a) in answers {
        let said = match a {
            Ok(outs) => outs
                .iter()
                .map(|o| {
                    o.text
                        .strip_prefix(crate::telegram::HTML_MARK)
                        .unwrap_or(&o.text)
                        .trim()
                        .to_string()
                })
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
            Err(why) => why,
        };
        text.push_str(&format!("\n\n• worker {name}:\n{said}"));
    }
    vec![plain(chat, text)]
}
