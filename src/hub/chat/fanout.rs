//! #494: the listings and provider switches from a chat bot in the hub
//! service.
//!
//! The hub service runs no tasks and has no providers in use, so its own
//! answer to `/tasks`, `/usage`, `/shadow`, `/repos`, `/providers`,
//! `/enable`, `/disable`, `/doctor`, `/tokens` or `/diag` says little. A
//! bot in the hub service asks the workers instead, over the part 2 route
//! (`POST /worker/chat`, kind `message`, the same key):
//!
//! - the read-only listings go to every enabled worker at once, and each
//!   worker's answer comes back as its own message under its name, with its
//!   buttons kept for it (so `/tasks` Next and the `/usage` range tabs page
//!   on that worker). `/repos`, `/doctor`, `/tokens` and `/diag` start with
//!   the hub service's own answer (its `hub.toml`, its GitHub token, its
//!   health), since the hub watches repos and calls GitHub too; a `/diag`
//!   of a hub command (`hub cycles`, `worker list`) or one the hub refuses
//!   is answered by the hub alone.
//! - `/enable`, `/disable` and `/providers <add|enable|disable|move|model>`
//!   change one worker: `<worker>/<provider>` names it, else the only
//!   worker; with more than one the reply asks which. The worker answers
//!   with its own Confirm card.
//!
//! A worker older than this answers 400 `not a task command`: that worker's
//! part of the reply says so ("older atr"), the others answer as usual.

use super::*;
use crate::app::ConfigHandle;
use crate::db::Db;

/// How a bot in the hub service answers one of these commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Asked of every enabled worker; `hub`: the hub service's own answer
    /// comes first.
    Everyone { hub: bool },
    /// Sent to one worker (`<worker>/<provider>`, or the only worker).
    One,
}

/// The reach of a command word (with its slash) and the rest of its line,
/// or `None` when it is not one of these.
pub fn reach_of(word: &str, rest: &str) -> Option<Reach> {
    match word {
        "/tasks" | "/usage" | "/shadow" => Some(Reach::Everyone { hub: false }),
        "/providers" if rest.trim().is_empty() => Some(Reach::Everyone { hub: false }),
        "/repos" | "/doctor" | "/tokens" | "/diag" => Some(Reach::Everyone { hub: true }),
        "/providers" | "/enable" | "/disable" => Some(Reach::One),
        _ => None,
    }
}

/// Worker side: a command word the hub hands over for these.
pub fn takes(word: &str) -> bool {
    reach_of(word, "").is_some() || word == "/providers"
}

/// The label a worker's (or the hub's) part of the reply starts with.
fn labelled(mut o: Outgoing, who: &str) -> Vec<Outgoing> {
    let mark = crate::telegram::HTML_MARK;
    let head_html = format!("<b>{}</b>", html(who));
    let text = match o.text.strip_prefix(mark) {
        Some(body) => format!("{mark}{head_html}\n{body}"),
        None => format!("[{who}]\n{}", o.text),
    };
    // Telegram takes 4096 characters: a long answer keeps its own text and
    // the label goes in a line of its own before it.
    if text.chars().count() > 4096 {
        return vec![plain(o.chat_id, format!("[{who}]")), o];
    }
    o.text = text;
    vec![o]
}

/// The label of worker `name`'s part.
pub fn worker_label(name: &str) -> String {
    format!("worker {name}")
}

/// The label of the hub service's own part.
pub const HUB_LABEL: &str = "hub service";

fn remote_workers(config: &ConfigHandle) -> Vec<WorkerEntry> {
    config
        .read()
        .workers
        .iter()
        .filter(|w| w.enabled && !w.local)
        .cloned()
        .collect()
}

/// Hub side: `cmd` (`word` and `rest`) from this hub's bot. `here`: the hub
/// service's own answer, run on this thread (it keeps the chat's
/// transport) only when the reach asks for it.
pub fn route(
    shared: &Shared,
    chat: i64,
    word: &str,
    rest: &str,
    cmd: &str,
    here: impl FnOnce() -> Outgoing,
) -> Option<Vec<Outgoing>> {
    match reach_of(word, rest)? {
        Reach::One => Some(to_one(&shared.config, &shared.db, chat, word, rest)),
        Reach::Everyone { hub } => {
            // A `/diag` the hub refuses (or no command), or one of a hub
            // command: the hub's own answer only.
            if word == "/diag" && crate::telegram::diag::parse(rest).map_or(true, |c| c.hub) {
                return Some(vec![here()]);
            }
            // #549: the hub runs the assistant itself: its own providers
            // are the ones a chat turn uses, so its answer comes first.
            let hub = hub
                || (word == "/providers"
                    && super::assistant::runs_here(&shared.config, &shared.serve));
            Some(everyone(shared, chat, word, cmd, hub.then_some(here)))
        }
    }
}

/// Ask every enabled worker at once; one message per worker, under its name.
fn everyone(
    shared: &Shared,
    chat: i64,
    word: &str,
    cmd: &str,
    here: Option<impl FnOnce() -> Outgoing>,
) -> Vec<Outgoing> {
    let workers = remote_workers(&shared.config);
    let req = request(Kind::Message, chat, cmd);
    let (mine, answers) = std::thread::scope(|s| {
        let handles: Vec<_> = workers
            .iter()
            .map(|w| {
                let req = &req;
                (w, s.spawn(move || send(&shared.config, w, req)))
            })
            .collect();
        // The hub's own part on this thread, while the workers answer.
        let mine = here.map(|f| f());
        let answers: Vec<(&WorkerEntry, std::result::Result<Vec<Out>, String>)> = handles
            .into_iter()
            .map(|(w, h)| (w, h.join().unwrap_or_else(|_| Err("failed".into()))))
            .collect();
        (mine, answers)
    });
    let mut outs = Vec::new();
    if let Some(o) = mine {
        outs.extend(labelled(o, HUB_LABEL));
    }
    let answers: Vec<_> = answers
        .into_iter()
        .map(|(w, a)| {
            (
                w,
                a.map(|got| answer(&shared.config, &shared.db, w, &req, got)),
            )
        })
        .collect();
    if word == "/providers" {
        outs.insert(0, plain(chat, chat_line(shared, &answers)));
    }
    if workers.is_empty() {
        // #549: a hub that runs the assistant itself answered `/providers`.
        if !(word == "/providers" && super::assistant::runs_here(&shared.config, &shared.serve)) {
            outs.push(plain(
                chat,
                format!(
                    "the hub has no [[worker]] to ask for {word}; the hub service runs no tasks."
                ),
            ));
        }
        return outs;
    }
    let mut missing = Vec::new();
    for (w, a) in answers {
        match a {
            Ok(got) => outs.extend(worker_part(&shared.db, &w.name, got)),
            // The reason names the worker already ("worker m2 is not
            // reachable …"); a key problem on the hub may not.
            Err(why) if why.contains(&worker_label(&w.name)) => missing.push(format!("• {why}")),
            Err(why) => missing.push(format!("• worker {}: {why}", w.name)),
        }
    }
    if !missing.is_empty() {
        outs.push(plain(
            chat,
            format!("No answer to {word} from:\n{}", missing.join("\n")),
        ));
    }
    outs
}

/// #500: the chat assistant's provider order, the first line of a hub
/// bot's `/providers`. The worker that runs the assistant
/// ([`super::assistant::choose`]: `[hub] assistant_worker`, else the hub's
/// pick) uses its own `[telegram.assistant]`, so the line is the last
/// `Chat:` line of that worker's answer. #549: a hub that runs the
/// assistant itself says its own order.
fn chat_line(
    shared: &Shared,
    answers: &[(&WorkerEntry, std::result::Result<Vec<Outgoing>, String>)],
) -> String {
    use super::assistant::Choice;
    let prefix = crate::telegram::CHAT_PROVIDERS_PREFIX;
    if super::assistant::runs_here(&shared.config, &shared.serve) {
        let cfg = shared.config.read();
        return format!("Chat ({HUB_LABEL}): {}", cfg.telegram.assistant.display());
    }
    let choice = match super::assistant::choose(shared, &[]) {
        Ok(c) => c,
        Err(why) => return format!("{prefix}{why}."),
    };
    let how = match choice {
        Choice::Set(_) => "[hub] assistant_worker",
        Choice::Kept(_) | Choice::New { .. } => "the hub's pick",
        Choice::Placed(_) => "[hub] assistant_hosts",
    };
    let name = &choice.worker().name;
    let got = answers
        .iter()
        .find(|(a, _)| &a.name == name)
        .map(|(_, got)| got);
    let line = match got {
        Some(Ok(outs)) => outs
            .iter()
            .flat_map(|o| o.text.lines())
            .filter_map(|l| l.trim().strip_prefix(prefix))
            .next_back()
            .map(str::to_string),
        _ => None,
    };
    match (line, got) {
        (Some(order), _) => format!("Chat (worker {name}): {order}"),
        (None, Some(Ok(_))) => format!(
            "{prefix}runs on worker {name} ({how}), which did not say its order (older atr)."
        ),
        (None, _) => format!("{prefix}runs on worker {name} ({how}), which did not answer."),
    }
}

/// `/enable`, `/disable` or `/providers <sub> …` for one worker.
fn to_one(config: &ConfigHandle, db: &Db, chat: i64, word: &str, rest: &str) -> Vec<Outgoing> {
    let mut toks: Vec<String> = rest.split_whitespace().map(str::to_string).collect();
    // The provider name: `/enable <name>`, `/providers <sub> <name> …`.
    let at = usize::from(word == "/providers");
    let cfg = config.snapshot();
    let remote = remote_workers(config);
    let named = toks.get(at).and_then(|t| {
        let (w, p) = t.split_once('/')?;
        crate::hub_config::find_worker(&cfg.workers, w)
            .ok()
            .filter(|w| w.enabled && !w.local)
            .map(|w| (w.clone(), p.to_string()))
    });
    // `<x>/<provider>` where `<x>` is no enabled worker: never sent on as a
    // provider name, even with one worker.
    let unknown = toks
        .get(at)
        .and_then(|t| t.split_once('/'))
        .map(|(w, _)| w.to_string())
        .filter(|_| named.is_none());
    let w = match named {
        Some((w, p)) => {
            toks[at] = p;
            w
        }
        None if remote.len() == 1 && unknown.is_none() => remote[0].clone(),
        None if remote.is_empty() => {
            return vec![plain(
                chat,
                format!("the hub has no [[worker]] to send {word} to; the hub service runs no tasks, so nothing changed."),
            )]
        }
        None => {
            let sub = if word == "/providers" {
                format!(" {}", toks.first().map_or("<sub>", String::as_str))
            } else {
                String::new()
            };
            let names: Vec<&str> = remote.iter().map(|w| w.name.as_str()).collect();
            let not = unknown.map_or(String::new(), |u| {
                format!(" {u} is not an enabled [[worker]] on the hub.")
            });
            return vec![plain(
                chat,
                format!(
                    "which worker?{not} Send it as {word}{sub} <worker>/<provider> (workers: {}). The hub service runs no tasks, so nothing changed.",
                    names.join(", ")
                ),
            )];
        }
    };
    let text = if toks.is_empty() {
        word.to_string()
    } else {
        format!("{word} {}", toks.join(" "))
    };
    let req = request(Kind::Message, chat, &text);
    worker_part(db, &w.name, forward(config, db, &w, req))
}

/// Worker `name`'s part: its first message labelled, and every button on it
/// marked, so the answer to a tap (a page, a task card, the Confirm card's
/// result) keeps the label ([`label_tap`]).
fn worker_part(db: &Db, name: &str, outs: Vec<Outgoing>) -> Vec<Outgoing> {
    for m in outs.iter().filter_map(|o| o.markup.as_ref()) {
        mark_labelled(db, m);
    }
    let mut outs = outs.into_iter();
    let mut out = Vec::new();
    if let Some(first) = outs.next() {
        out.extend(labelled(first, &worker_label(name)));
    }
    out.extend(outs);
    out
}

/// Hub side: the answer to a tap on a button of a labelled part
/// ([`kept_labelled`]) keeps the worker's label: a `/tasks` page or task
/// card, a `/usage` range, a provider switch's Confirm result. Buttons of
/// the task commands' own cards are not marked and stay as they were.
pub fn label_tap(db: &Db, outs: &mut Vec<Outgoing>, worker: &str) {
    let Some(i) = outs.iter().position(|o| !o.text.trim().is_empty()) else {
        return;
    };
    let got = labelled(outs[i].clone(), &worker_label(worker));
    for m in got.iter().filter_map(|o| o.markup.as_ref()) {
        mark_labelled(db, m);
    }
    outs.splice(i..=i, got);
}
