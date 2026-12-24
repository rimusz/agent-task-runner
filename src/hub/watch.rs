//! `[telegram.watch]` on the hub, for the workers' tasks (#513).
//!
//! On a hub-only service the tasks live on the workers, so the local watch
//! (`telegram::watch`, #402), which reads this process's own task rows, never
//! sees one. With watch on in `hub.toml` the hub builds the same incidents
//! from what the workers already send it, and needs nothing on the workers:
//!
//! - a `fail` report of a `failed` or `needs_attention` task (its last run's
//!   outcome and the end of its error ride on the report), and a worker's
//!   alert card for `failed`, `needs_attention` or a limit fallback: the
//!   incident takes the card's place (no double message);
//! - a task that stays `running` / `queued` past `stuck_after`, measured from
//!   the worker's `/status` task rows (the latest run's start), else from the
//!   time of its `start` / `queue` report;
//! - a pull request of a worker task (`pr_url` in `/status`) whose checks and
//!   review status are green: one "ready to merge" line per head.
//!
//! Incidents are keyed `<worker>/<task>`, told once (the hourly per-task slot
//! of the local watch), and wait while quiet hours last. The hub stays the
//! only notifier: a worker that runs watch itself says so in its heartbeat
//! (`watch`) and the hub leaves that worker's incidents to it (its cards
//! already ride to the hub, #447 part 3); a worker card for an incident the
//! hub already told (`incident` on the card) is not sent again. The one
//! automatic action, `retry_flake`, is `/retry <task>` on the worker that ran
//! it, over `POST /worker/chat` with the hub's command key (the path of chat
//! `/retry`), then a tap on that answer's Confirm, once per task, and only
//! on a failure from a report that came with that key (a report needs no
//! token, so a forged one can put a card in the chat, never run a task
//! again). The card's Retry / Switch provider / Cancel / Show log buttons
//! are kept for that worker too. With watch off on the hub nothing here
//! runs.

use crate::app::{ConfigHandle, ServeState, Shared};
use crate::config::Config;
use crate::db::Db;
use crate::hub_config::WorkerEntry;
use crate::hub_report::{Beat, ChatAlert, TaskEvent};
use crate::telegram::watch::{self, Cause, Kind, Outcome, Target};
use crate::util::ResultLogExt;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// `meta` prefix: an incident waiting for the next pass (or for the end of
/// quiet hours), `<worker>/<task>|<kind>` = [`Pending`].
const PENDING: &str = "hub_watch.pending.";
/// `meta` prefix: when a worker task started or was queued, as its report
/// said, `<worker>/<task>` = [`Since`].
const SINCE: &str = "hub_watch.since.";
/// `meta` prefix: the hourly per-task slot, `<worker>/<task>` = time.
const LAST: &str = "hub_watch.last.";
/// `meta` prefix: an incident told, `<worker>/<task>|<kind>` = `hub <time>`
/// or `worker <time>` (who told it).
const TOLD: &str = "hub_watch.told.";
/// `meta` prefix: a stuck stretch already raised, `<worker>/<task>.<since>`.
const STUCK: &str = "hub_watch.stuck.";
/// `meta` prefix: the one automatic retry of a worker task was used.
const AUTORETRY: &str = "hub_watch.autoretry.";
/// `meta` prefix: the pull request head last announced as ready, per URL.
const READY: &str = "hub_watch.ready.";
/// `meta` prefix: `1` while a worker's heartbeat says it runs watch itself.
const WORKER_WATCH: &str = "hub_watch.worker_watch.";
/// `meta` key: when the hub last asked GitHub about the workers' PRs.
const PR_CHECK_AT: &str = "hub_watch.pr_check_at";
/// Markers older than this are dropped.
const KEEP_SECS: i64 = 7 * 86_400;
/// The once-per-task retry mark is kept longer than the other markers.
const AUTORETRY_KEEP_SECS: i64 = 30 * 86_400;
/// An incident that waited longer than this (a hub that was stopped through
/// quiet hours and a day) is old news.
const PENDING_MAX_SECS: i64 = 86_400;
/// How long an automatic retry waits for the worker's run to let go of the
/// task (the worker answers `task <key> is running`) before the card says
/// it was not done.
const RETRY_WAIT_SECS: i64 = 15 * 60;
/// Characters of a task's text on a card.
const CARD_TAIL: usize = 400;

/// One incident waiting to be told.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Pending {
    worker: String,
    task: String,
    kind: Kind,
    #[serde(default)]
    repo: String,
    #[serde(default)]
    issue: Option<i64>,
    /// What the task said (its error, or the worker's card text).
    #[serde(default)]
    text: String,
    /// Its last run's outcome (`unavailable`, `limit`, …).
    #[serde(default)]
    outcome: String,
    /// The worker's own alert card this incident took the place of: sent as
    /// it is when watch is off by the time the incident would be told.
    #[serde(default)]
    card: Option<ChatAlert>,
    /// When the hub got it.
    got: String,
    /// It came in a report with the hub's command key (`keyed`): only such
    /// a failure may set off the automatic retry. `POST /hub/report` takes
    /// no token, and a forged report must not be able to run a task again.
    #[serde(default)]
    keyed: bool,
}

impl Pending {
    fn id(&self) -> String {
        format!("{}/{}", self.worker, self.task)
    }
    fn meta_key(&self) -> String {
        format!("{PENDING}{}|{}", self.id(), self.kind.tag())
    }
}

/// When a worker task started (`running`) or was queued, from its report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Since {
    worker: String,
    task: String,
    status: String,
    at: String,
}

fn meta(db: &Db, key: &str) -> Option<String> {
    db.meta_get(key).ok().flatten().filter(|s| !s.is_empty())
}

fn now_s() -> String {
    crate::db::now_rfc3339()
}

/// Text another host sent: at most 200 bytes, no control characters.
fn clean(s: &str) -> String {
    crate::util::truncate_utf8(s.trim(), 200)
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Seconds since `at` (RFC 3339, an optional `hub ` / `worker ` word first).
fn age(at: &str) -> Option<i64> {
    let t = at.rsplit(' ').next().unwrap_or(at);
    crate::rfc3339::parse(t).map(|t| Timestamp::now().as_second() - t.as_second())
}

/// The hub's watch is on: this process runs the hub with a chat bot (it
/// sends the workers' cards), `[telegram.watch] enabled` and not paused with
/// `/watch off`, and there is a chat to tell.
pub fn active(db: &Db, serve: &ServeState, cfg: &Config) -> bool {
    crate::hub_report::hub_takes_alerts(serve, cfg)
        && watch::enabled(db, cfg)
        && watch::target(db, cfg).is_some()
}

/// The worker's last heartbeat said it runs watch itself.
fn worker_watches(db: &Db, worker: &str) -> bool {
    meta(db, &format!("{WORKER_WATCH}{worker}")).is_some()
}

/// Task keys watch never supervises (chat sessions; workers do not report
/// them, but a report is another host's word).
fn watched_key(key: &str) -> bool {
    !key.is_empty() && !crate::telegram::is_assistant_key(key) && !crate::tui::is_tui_key(key)
}

/// A worker's time, kept only when it is not ahead of the hub's clock.
fn worker_time(at: &str) -> String {
    match crate::rfc3339::parse(at) {
        Some(t) if t.as_second() <= Timestamp::now().as_second() + 60 => crate::rfc3339::secs(t),
        _ => now_s(),
    }
}

/// Keep one incident for the next pass. The same incident from a report and
/// from the worker's card is one: the newer fills in what the older lacks.
fn pend(db: &Db, mut p: Pending) {
    let key = p.meta_key();
    if let Some(mut old) = meta(db, &key).and_then(|s| serde_json::from_str::<Pending>(&s).ok()) {
        // `keyed` lets the automatic retry run, and the cause comes from the
        // text and outcome: a report without the hub's key never changes
        // those of one that came with it, and never lends them to it.
        if old.keyed && !p.keyed {
            if old.card.is_none() {
                old.card = p.card;
            }
            if let Ok(json) = serde_json::to_string(&old) {
                db.meta_set(&key, &json).or_log("db.meta_set");
            }
            return;
        }
        if p.keyed && !old.keyed {
            old.text.clear();
            old.outcome.clear();
        }
        // The report's error is the run's own text; the card is a summary
        // of it (#513 review): the error wins whichever came first.
        let old_is_report = old.card.is_none() && !old.text.trim().is_empty();
        if p.text.trim().is_empty() || (p.card.is_some() && old_is_report) {
            p.text = old.text;
        }
        if p.outcome.is_empty() {
            p.outcome = old.outcome;
        }
        if p.card.is_none() {
            p.card = old.card;
        }
        if p.repo.is_empty() {
            p.repo = old.repo;
        }
        p.issue = p.issue.or(old.issue);
        p.keyed = p.keyed || old.keyed;
    }
    if let Ok(json) = serde_json::to_string(&p) {
        db.meta_set(&key, &json).or_log("db.meta_set");
    }
}

/// A worker's report, as the hub receives it: whether the worker runs watch
/// itself, the task times for the stuck check, and the failures. Cheap
/// writes only (the incidents are told on the hub loop's next pass).
/// `keyed`: the report came with the hub's command key.
pub fn note_report(
    db: &Db,
    serve: &ServeState,
    cfg: &Config,
    worker: &WorkerEntry,
    beat: &Beat,
    events: &[&TaskEvent],
    keyed: bool,
) {
    if worker.local || !active(db, serve, cfg) {
        return;
    }
    // Only a report with the hub's key says whether the worker runs watch
    // itself: an unkeyed one could otherwise silence the hub's watch.
    if keyed {
        db.meta_set(
            &format!("{WORKER_WATCH}{}", worker.name),
            if beat.watch { "1" } else { "" },
        )
        .or_log("db.meta_set");
    }
    if worker_watches(db, &worker.name) {
        return;
    }
    for e in events {
        if e.tincan_only {
            continue;
        }
        let task = clean(&e.task);
        if !watched_key(&task) {
            continue;
        }
        let since_key = format!("{SINCE}{}/{task}", worker.name);
        match e.kind.as_str() {
            // The stuck clock moves only on a report with the hub's key: a
            // forged one could otherwise raise a false stuck card or hold a
            // real one back. Without the key the `/status` read is the clock.
            "queue" | "start" if keyed => {
                let s = Since {
                    worker: worker.name.clone(),
                    task: task.clone(),
                    status: if e.kind == "start" {
                        "running"
                    } else {
                        "queued"
                    }
                    .into(),
                    at: worker_time(&e.at),
                };
                if let Ok(json) = serde_json::to_string(&s) {
                    db.meta_set(&since_key, &json).or_log("db.meta_set");
                }
            }
            "finish" if keyed => {
                db.meta_delete(&since_key).or_log("db.meta_delete");
            }
            "fail" => {
                if keyed {
                    db.meta_delete(&since_key).or_log("db.meta_delete");
                }
                let kind = match e.status.as_str() {
                    "failed" => Kind::Failed,
                    "needs_attention" => Kind::NeedsAttention,
                    _ => continue,
                };
                let text = if e.error.trim().is_empty() {
                    &e.note
                } else {
                    &e.error
                };
                pend(
                    db,
                    Pending {
                        worker: worker.name.clone(),
                        task,
                        kind,
                        repo: clean(&e.repo),
                        issue: e.issue,
                        text: crate::util::truncate_utf8(text.trim(), 1000).to_string(),
                        outcome: clean(&e.outcome),
                        card: None,
                        got: now_s(),
                        keyed,
                    },
                );
            }
            _ => {}
        }
    }
}

/// The incident a worker's alert card stands for, when watch speaks for it.
fn card_kind(a: &ChatAlert) -> Option<Kind> {
    match a.event.as_str() {
        "failed" => Some(Kind::Failed),
        "needs_attention" => Some(Kind::NeedsAttention),
        "fallback" if fallback_is_limit(&a.text) => Some(Kind::Limit),
        _ => None,
    }
}

/// A fallback card is a usage limit when its `Why:` line (the run's
/// outcome: `limit`, `limit; models exhausted`) says so. Not anywhere in the
/// card: its header carries the task key and title, and a key such as
/// `rate-limit-fix` must not make an `unavailable` failover a limit.
fn fallback_is_limit(text: &str) -> bool {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("Why:"))
        .any(|why| why.trim().to_ascii_lowercase().starts_with("limit"))
}

/// The cards of a report, before the hub's outbox takes them. Returns the
/// ids the hub answers as stored without sending them (watch speaks for
/// them, or the incident was told already) and the cards left for the
/// outbox.
///
/// With the hub's watch off every card goes on as it came. With it on:
///
/// - A worker watch card (`incident` set, in a report with the hub's key)
///   for an incident the hub told within the hour is dropped; any other is
///   sent, and keeps the hub's watch quiet for that incident. Without the
///   key `incident` is ignored (it could silence the hub's watch).
/// - From a worker that does not run watch itself, a
///   `failed`, `needs_attention` or limit fallback card: the card becomes
///   an incident (kept with it, so it still goes out if watch is turned off
///   before the incident is told).
pub fn take_cards(
    db: &Db,
    serve: &ServeState,
    cfg: &Config,
    worker: &WorkerEntry,
    alerts: &[ChatAlert],
    keyed: bool,
) -> (Vec<String>, Vec<ChatAlert>) {
    let mut taken = Vec::new();
    let mut rest = Vec::new();
    if worker.local || !active(db, serve, cfg) {
        return (taken, alerts.to_vec());
    }
    // [`note_report`] ran first: the marker is this report's word if keyed.
    let on = !worker_watches(db, &worker.name);
    for a in alerts {
        let task = clean(&a.task);
        if keyed && !a.incident.is_empty() {
            let told = format!("{TOLD}{}/{}", worker.name, clean(&a.incident));
            let hub_told = meta(db, &told).is_some_and(|v| {
                v.starts_with("hub ") && age(&v).is_some_and(|s| s < watch::PER_TASK_GAP_SECS)
            });
            if hub_told {
                tracing::info!(worker = %worker.name, incident = %clean(&a.incident), "hub watch: the hub already told this incident; the worker's card is not sent again");
                taken.push(a.id.clone());
                continue;
            }
            db.meta_set(&told, &format!("worker {}", now_s()))
                .or_log("db.meta_set");
            rest.push(a.clone());
            continue;
        }
        let kind = (on && a.reply_to.is_empty() && watched_key(&task))
            .then(|| card_kind(a))
            .flatten();
        let Some(kind) = kind else {
            rest.push(a.clone());
            continue;
        };
        pend(
            db,
            Pending {
                worker: worker.name.clone(),
                task,
                kind,
                repo: String::new(),
                issue: None,
                text: a.text.clone(),
                outcome: String::new(),
                card: Some(a.clone()),
                got: now_s(),
                keyed,
            },
        );
        taken.push(a.id.clone());
    }
    (taken, rest)
}

/// The worker's `/status` task row for `task`, with when it was read.
fn task_row<'a>(
    snaps: &'a HashMap<String, crate::hub::dash::Snap>,
    worker: &str,
    task: &str,
) -> Option<(&'a Value, Option<Timestamp>)> {
    let snap = snaps.get(worker)?;
    let row = snap
        .status
        .as_ref()?
        .get("tasks")?
        .as_array()?
        .iter()
        .find(|t| t.get("key").and_then(Value::as_str) == Some(task))?;
    Some((row, snap.ok_at))
}

fn s<'a>(row: &'a Value, k: &str) -> &'a str {
    row.get(k).and_then(Value::as_str).unwrap_or("")
}

/// A `/status` row watch supervises: a top-level work task, no shadow run.
fn watched_row(row: &Value) -> bool {
    let role = s(row, "role");
    watched_key(s(row, "key"))
        && row.get("shadow").and_then(Value::as_bool) != Some(true)
        && s(row, "parent").is_empty()
        && (role.is_empty() || role == "worker")
}

/// One pass of the hub loop: tell the incidents that wait, then the stuck
/// check and (every `pr_check_interval`) the ready-to-merge check.
pub fn tick(shared: &Shared, cfg: &Config) {
    prune(&shared.db);
    let pending: Vec<(String, Pending)> = shared
        .db
        .meta_with_prefix(PENDING)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| {
            let key = format!("{PENDING}{k}");
            match serde_json::from_str::<Pending>(&v) {
                Ok(p) => Some((key, p)),
                Err(_) => {
                    shared.db.meta_delete(&key).or_log("db.meta_delete");
                    None
                }
            }
        })
        .collect();
    let on = active(&shared.db, &shared.serve, cfg);
    if !on {
        // Watch went off with incidents waiting: a worker card it took goes
        // out as it is, the rest is dropped (the hub never told those).
        for (key, p) in pending {
            shared.db.meta_delete(&key).or_log("db.meta_delete");
            if let Some(card) = p.card {
                crate::hub_report::requeue_worker_card(
                    &shared.db,
                    &shared.serve,
                    cfg,
                    &p.worker,
                    &card,
                );
            }
        }
        return;
    }
    let Some(target) = watch::target(&shared.db, cfg) else {
        return;
    };
    if watch::quiet_now(cfg) {
        return;
    }
    let snaps = shared.fleet.hub_view.snapshot();
    for (key, p) in pending {
        shared.db.meta_delete(&key).or_log("db.meta_delete");
        if age(&p.got).is_none_or(|a| a > PENDING_MAX_SECS) {
            continue;
        }
        if worker_watches(&shared.db, &p.worker) {
            if let Some(card) = p.card {
                crate::hub_report::requeue_worker_card(
                    &shared.db,
                    &shared.serve,
                    cfg,
                    &p.worker,
                    &card,
                );
            }
            continue;
        }
        let got = crate::rfc3339::parse(&p.got);
        let row = task_row(&snaps, &p.worker, &p.task);
        if let Some((row, read)) = row {
            if row.get("shadow").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            // Only a read made after the report says the task moved on.
            let fresh = matches!((read, got), (Some(r), Some(g)) if r > g);
            let status = s(row, "status");
            let still = match &p.kind {
                Kind::Failed => status == "failed",
                Kind::NeedsAttention => status == "needs_attention",
                Kind::Limit => matches!(
                    status,
                    "failed" | "queued" | "running" | "held" | "needs_attention"
                ),
                _ => true,
            };
            if fresh && !still {
                continue;
            }
        }
        raise(shared, cfg, &target, &p, row.map(|r| r.0));
    }
    stuck_check(shared, cfg, &target, &snaps);
    ready_check(shared, cfg, &target, &snaps);
}

/// Drop markers older than [`KEEP_SECS`].
fn prune(db: &Db) {
    for prefix in [LAST, TOLD, STUCK, AUTORETRY] {
        // The one retry per task is kept for a month, the rest for a week.
        let keep = if prefix == AUTORETRY {
            AUTORETRY_KEEP_SECS
        } else {
            KEEP_SECS
        };
        for (k, v) in db.meta_with_prefix(prefix).unwrap_or_default() {
            if age(&v).is_none_or(|a| a > keep) {
                db.meta_delete(&format!("{prefix}{k}"))
                    .or_log("db.meta_delete");
            }
        }
    }
    for (k, v) in db.meta_with_prefix(SINCE).unwrap_or_default() {
        let old = serde_json::from_str::<Since>(&v)
            .ok()
            .and_then(|s| age(&s.at))
            .is_none_or(|a| a > KEEP_SECS);
        if old {
            db.meta_delete(&format!("{SINCE}{k}"))
                .or_log("db.meta_delete");
        }
    }
}

fn told_recently(db: &Db, key: &str) -> bool {
    meta(db, key)
        .and_then(|v| age(&v))
        .is_some_and(|a| a < watch::PER_TASK_GAP_SECS)
}

/// One incident on a worker task: the hourly slot, then the automatic
/// retry or the card.
fn raise(
    shared: &Shared,
    cfg: &Config,
    target: &Target,
    p: &Pending,
    row: Option<&Value>,
) -> Outcome {
    let id = p.id();
    let told = format!("{TOLD}{id}|{}", p.kind.tag());
    if let Kind::ReadyToMerge { url, sha, summary } = &p.kind {
        watch::post(
            shared,
            cfg,
            target,
            format!("✅ {id} is ready to merge: {url}\n{summary}"),
            None,
            "",
        );
        shared
            .db
            .meta_set(&format!("{READY}{url}"), sha)
            .or_log("db.meta_set");
        return Outcome::Posted;
    }
    if told_recently(&shared.db, &format!("{LAST}{id}")) || told_recently(&shared.db, &told) {
        return Outcome::Quiet("told about this task within the hour");
    }
    let outcome = (!p.outcome.is_empty()).then_some(p.outcome.as_str());
    let cause = watch::likely_cause(&format!("{}\n{}", p.text, p.outcome), outcome);
    let mut not_retried = None;
    let flake = p.kind == Kind::Failed
        && cause == Cause::Infra
        && cfg
            .telegram
            .watch
            .auto_actions
            .iter()
            .any(|a| a == "retry_flake");
    if flake && !p.keyed {
        not_retried = Some(
            "the worker's report came without the hub's key ([hub_report] command_token_file)"
                .to_string(),
        );
    }
    if flake
        && p.keyed
        && meta(&shared.db, &format!("{AUTORETRY}{id}")).is_none()
        && !worker_paused(&shared.db, &p.worker)
        && auto_retry_allowed(p, row)
    {
        match retry_on_worker(&shared.config, cfg, target, &p.worker, &p.task) {
            Ok(()) => {
                shared
                    .db
                    .meta_set(&format!("{AUTORETRY}{id}"), &now_s())
                    .or_log("db.meta_set");
                // Not the hourly slot: how the retry ends is news.
                watch::post(
                    shared,
                    cfg,
                    target,
                    format!(
                        "🔁 {id} failed on what looks like an infrastructure flake; retried it once automatically on worker {}.\n{}",
                        p.worker,
                        watch::tail(&p.text, 300)
                    ),
                    markup(&shared.db, &p.worker, &p.task, false),
                    "",
                );
                tracing::info!(worker = %p.worker, task = %p.task, "hub watch: retried an infrastructure flake on the worker");
                return Outcome::AutoRetried;
            }
            // The failure is reported from inside its run, which can still
            // hold the task's in-flight slot (the worker refuses a retry
            // then): the incident waits for a later pass, as the local
            // watch's `RetryPending` does, for at most `RETRY_WAIT_SECS`.
            Err(NotRetried::Busy(why)) if age(&p.got).is_some_and(|a| a < RETRY_WAIT_SECS) => {
                tracing::info!(worker = %p.worker, task = %p.task, "hub watch: automatic retry waits for the run to let go: {why}");
                pend(&shared.db, p.clone());
                return Outcome::RetryPending;
            }
            Err(NotRetried::Busy(why) | NotRetried::No(why)) => {
                tracing::warn!(worker = %p.worker, task = %p.task, "hub watch: automatic retry not done: {why}");
                not_retried = Some(why);
            }
        }
    }
    // A limit is told before failover settles: it does not use the hourly
    // slot, so a failure that follows is still its own incident.
    if p.kind != Kind::Limit {
        shared
            .db
            .meta_set(&format!("{LAST}{id}"), &now_s())
            .or_log("db.meta_set");
    }
    shared
        .db
        .meta_set(&told, &format!("hub {}", now_s()))
        .or_log("db.meta_set");
    let mut text = format!(
        "⚠️ {id} {} (worker {}{}).\nLikely: {}.",
        p.kind.words(),
        p.worker,
        if p.repo.is_empty() {
            String::new()
        } else {
            format!(", repo {}", p.repo)
        },
        cause.words(),
    );
    if let Some(why) = not_retried {
        text.push_str(&format!("\nAutomatic retry not done: {why}"));
    }
    let tail = watch::tail(&p.text, CARD_TAIL);
    if !tail.is_empty() {
        text.push('\n');
        text.push_str(&tail);
    }
    watch::post(
        shared,
        cfg,
        target,
        text,
        markup(&shared.db, &p.worker, &p.task, true),
        "",
    );
    tracing::info!(worker = %p.worker, task = %p.task, kind = p.kind.tag(), "hub watch: incident told");
    Outcome::Posted
}

/// The worker's last heartbeat said its intake is paused.
fn worker_paused(db: &Db, worker: &str) -> bool {
    db.hub_heartbeats()
        .unwrap_or_default()
        .iter()
        .find(|h| h.worker == worker)
        .and_then(|h| serde_json::from_str::<Beat>(&h.detail).ok())
        .is_some_and(|b| b.intake_paused)
}

/// The local watch's rule on a worker task: never an issue-driven task (its
/// issue thread is the record and the hub's lanes retry it), a GitHub one,
/// or a proof/test lane (it may hold a device or runner lock). Only a task
/// the worker's `/status` lists, so its source is known.
fn auto_retry_allowed(p: &Pending, row: Option<&Value>) -> bool {
    let Some(row) = row else {
        return false;
    };
    let issue = p.issue.or_else(|| row.get("issue").and_then(Value::as_i64));
    // `watched_row`: no compare arm or helper (`role`, `parent`), no shadow.
    issue.is_none()
        && watched_row(row)
        && !s(row, "source").starts_with("github")
        && !crate::hub::is_proof_key(&p.task)
        // The worker's word (`proof` on `/status`): a proof lane by its
        // label whose key has no lane suffix.
        && row.get("proof").and_then(Value::as_bool) != Some(true)
}

/// Why [`retry_on_worker`] did not retry: `Busy` while the worker says the
/// task is still running (its run holds the in-flight slot), else `No`.
enum NotRetried {
    Busy(String),
    No(String),
}

impl From<String> for NotRetried {
    fn from(why: String) -> Self {
        NotRetried::No(why)
    }
}

/// `/retry <task>` on the worker that ran it, through `POST /worker/chat`
/// with the hub's command key, as from the watch chat.
fn retry_on_worker(
    config: &ConfigHandle,
    cfg: &Config,
    target: &Target,
    worker: &str,
    task: &str,
) -> std::result::Result<(), NotRetried> {
    let w = crate::hub_config::find_worker(&cfg.workers, worker)
        .ok()
        .filter(|w| w.enabled && !w.local)
        .cloned()
        .ok_or_else(|| format!("worker {worker} is not in the hub's [[worker]] list"))?;
    use crate::hub_chat::Kind as K;
    // `/retry` on the worker asks Confirm, as typed in chat: the hub taps
    // that card's Confirm, and the retry is done only when the worker says
    // `retried <task>`.
    let asked =
        crate::hub_chat::command(config, &w, target, K::Message, &format!("/retry {task}"))?;
    let yes = asked
        .iter()
        .filter_map(|o| o.markup.as_ref())
        .filter_map(|m| m.get("inline_keyboard")?.as_array())
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|b| b.get("callback_data")?.as_str())
        .find(|d| d.starts_with("y:"))
        .map(str::to_string);
    let said = |outs: &[crate::hub_chat::Out]| {
        watch::tail(
            &outs
                .iter()
                .map(|o| o.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            200,
        )
    };
    let Some(yes) = yes else {
        return Err(format!("worker {worker} answered: {}", said(&asked)).into());
    };
    let done = crate::hub_chat::command(config, &w, target, K::Callback, &yes)?;
    if done
        .iter()
        .any(|o| o.text.contains(&format!("retried {task}")))
    {
        return Ok(());
    }
    let why = format!("worker {worker} answered: {}", said(&done));
    // `Shared::retry` refuses a task whose run still holds its slot.
    if done
        .iter()
        .any(|o| o.text.contains(&format!("task {task} is running")))
    {
        Err(NotRetried::Busy(why))
    } else {
        Err(NotRetried::No(why))
    }
}

/// Retry · Switch provider · Cancel · Show log, kept on the hub for
/// `worker` so a tap is sent to it (the worker's own task card actions).
fn markup(db: &Db, worker: &str, task: &str, with_retry: bool) -> Option<Value> {
    // No 64-byte limit here: [`crate::hub_chat::keep_markup`] puts a short
    // `hw:<id>` on the message and keeps the full data on the hub, so a long
    // key still gets its buttons.
    let b = |text: &str, prefix: &str| {
        let d = format!("{prefix}:{task}");
        (!task.starts_with('#')).then(|| json!({"text": text, "callback_data": d}))
    };
    let mut row = Vec::new();
    if with_retry {
        row.extend(b("🔁 Retry", "rt"));
        row.extend(b("🔀 Switch provider", "sp"));
    }
    row.extend(b("🛑 Cancel", "cn"));
    row.extend(b("📋 Show log", "dl"));
    if row.is_empty() {
        return None;
    }
    Some(crate::hub_chat::keep_markup(
        db,
        worker,
        &json!({"inline_keyboard": [row]}),
    ))
}

/// The remote workers whose incidents the hub tells.
fn watched_workers<'a>(db: &Db, cfg: &'a Config) -> Vec<&'a WorkerEntry> {
    cfg.workers
        .iter()
        .filter(|w| w.enabled && !w.local && !worker_watches(db, &w.name))
        .collect()
}

/// Worker tasks `running` or `queued` past `stuck_after`: from the worker's
/// `/status` rows (a running task from its latest run's start, a queued one
/// from its report, else its last change), and from the `start` / `queue`
/// reports of a task no read lists.
fn stuck_check(
    shared: &Shared,
    cfg: &Config,
    target: &Target,
    snaps: &HashMap<String, crate::hub::dash::Snap>,
) {
    let stuck_after = cfg.telegram.watch.stuck_after.as_secs() as i64;
    let since_of: HashMap<String, Since> = shared
        .db
        .meta_with_prefix(SINCE)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| Some((k, serde_json::from_str::<Since>(&v).ok()?)))
        .collect();
    let mut seen: HashSet<String> = HashSet::new();
    let check =
        |w: &str, task: &str, status: &str, since: Option<Timestamp>, row: Option<&Value>| {
            let Some(since) = since else { return };
            let age = Timestamp::now().as_second() - since.as_second();
            let once = format!("{STUCK}{w}/{task}.{}", since.as_second());
            if age <= stuck_after || meta(&shared.db, &once).is_some() {
                return;
            }
            let p = Pending {
                worker: w.to_string(),
                task: task.to_string(),
                kind: Kind::Stuck(age as u64),
                repo: row.map(|r| s(r, "repo").to_string()).unwrap_or_default(),
                issue: row.and_then(|r| r.get("issue")).and_then(Value::as_i64),
                text: format!("status {status} on worker {w}"),
                outcome: String::new(),
                card: None,
                got: now_s(),
                keyed: false,
            };
            // Recorded once raised; one inside the hourly slot is checked again.
            if !matches!(raise(shared, cfg, target, &p, row), Outcome::Quiet(_)) {
                shared.db.meta_set(&once, &now_s()).or_log("db.meta_set");
            }
        };
    for w in watched_workers(&shared.db, cfg) {
        let rows = snaps
            .get(&w.name)
            .and_then(|s| s.status.as_ref())
            .and_then(|st| st.get("tasks"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for row in rows.iter() {
            let key = s(row, "key");
            seen.insert(format!("{}/{key}", w.name));
            let status = s(row, "status");
            let since_key = format!("{}/{key}", w.name);
            if !matches!(status, "running" | "queued") {
                // The read says it moved on: its report time is done with.
                if since_of.contains_key(&since_key) {
                    shared
                        .db
                        .meta_delete(&format!("{SINCE}{since_key}"))
                        .or_log("db.meta_delete");
                }
                continue;
            }
            if !watched_row(row) {
                continue;
            }
            let reported = since_of
                .get(&since_key)
                .filter(|s| s.status == status)
                .and_then(|s| crate::rfc3339::parse(&s.at));
            // `run_started_at` is the latest run's start, also after that
            // run ended: a task claimed again is `running` before its new run
            // opens, and its newer `start` report is the better time then.
            // A run the row says has ended (`run_ended_at`) never counts, as
            // in the local watch: the claim is timed from its report or the
            // row's last change.
            let open_run = if s(row, "run_ended_at").is_empty() {
                crate::rfc3339::parse(s(row, "run_started_at"))
            } else {
                None
            };
            let since = if status == "running" {
                match (open_run, reported) {
                    (Some(run), Some(rep)) => Some(run.max(rep)),
                    (run, rep) => run.or(rep),
                }
            } else {
                reported
            }
            .or_else(|| crate::rfc3339::parse(s(row, "updated")));
            check(&w.name, key, status, since, Some(row));
        }
    }
    let watched: HashSet<&str> = watched_workers(&shared.db, cfg)
        .iter()
        .map(|w| w.name.as_str())
        .collect();
    for (k, since) in &since_of {
        if seen.contains(k) || !watched.contains(since.worker.as_str()) {
            continue;
        }
        check(
            &since.worker,
            &since.task,
            &since.status,
            crate::rfc3339::parse(&since.at),
            None,
        );
    }
}

/// The workers' pull requests that became ready to merge (checks and the
/// review status green): one line per head. At most every
/// `pr_check_interval`.
fn ready_check(
    shared: &Shared,
    cfg: &Config,
    target: &Target,
    snaps: &HashMap<String, crate::hub::dash::Snap>,
) {
    let every = cfg.telegram.watch.pr_check_interval.as_secs() as i64;
    if meta(&shared.db, PR_CHECK_AT)
        .and_then(|v| age(&v))
        .is_some_and(|a| a < every)
    {
        return;
    }
    shared
        .db
        .meta_set(PR_CHECK_AT, &now_s())
        .or_log("db.meta_set");
    let mut asked: HashSet<String> = HashSet::new();
    for w in watched_workers(&shared.db, cfg) {
        let rows = snaps
            .get(&w.name)
            .and_then(|s| s.status.as_ref())
            .and_then(|st| st.get("tasks"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for row in &rows {
            let url = s(row, "pr_url").trim();
            if url.is_empty()
                || !watched_row(row)
                || matches!(s(row, "status"), "cancelled" | "done")
                || !asked.insert(url.to_string())
            {
                continue;
            }
            let Some(ready) = watch::pr_ready(cfg, &shared.config.path, url) else {
                continue;
            };
            if meta(&shared.db, &format!("{READY}{url}")).as_deref() == Some(ready.sha.as_str()) {
                continue;
            }
            let p = Pending {
                worker: w.name.clone(),
                task: s(row, "key").to_string(),
                kind: Kind::ReadyToMerge {
                    url: url.to_string(),
                    sha: ready.sha.clone(),
                    summary: ready.summary(),
                },
                repo: s(row, "repo").to_string(),
                issue: None,
                text: String::new(),
                outcome: String::new(),
                card: None,
                got: now_s(),
                keyed: false,
            };
            raise(shared, cfg, target, &p, Some(row));
        }
    }
}

#[cfg(test)]
mod tests;
