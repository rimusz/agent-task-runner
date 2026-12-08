//! A hub assignment for a task the worker already has (#363).
//!
//! The worker label of an issue can stay on it from one hub cycle to the
//! next, so the GitHub poll alone cannot tell a new assignment from the old
//! one. The hub lists the worker's open lanes, with the time it assigned
//! each, in its answer to every report (`hub_report::AssignedLane`). When the
//! poll finds the task of such a lane at rest since before that time, the
//! assignment must not be swallowed:
//!
//! - `failed`, `cancelled`, `done`: queued again as a fresh attempt, the same
//!   as `atr retry` (the provider is picked again). The reporter then sends
//!   `queue` and `start`, which acks the lane on the hub.
//! - `waiting`, `needs_attention`: not run again (a passed task waits for a
//!   follow-up comment; a task that needs attention needs a person). The
//!   worker says so to the hub at once (a `skip` report and
//!   `tasks[].hub_skip` in `/status`), so the hub ends the lane with the
//!   task's recorded outcome instead of waiting out `[hub] ack_timeout`.
//!
//! Each assignment is handled once: `meta` `hub_claim:<task key>` keeps the
//! last one and what was done.

use crate::app::Shared;
use crate::db::Task;
use crate::hub_report::AssignedLane;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

/// `meta` key prefix: `hub_claim:<task key>`.
const META_PREFIX: &str = "hub_claim:";

pub fn meta_key(task: &str) -> String {
    format!("{META_PREFIX}{task}")
}

/// What the worker did for one hub assignment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// The hub's `claimed_at` of the lane.
    pub claimed_at: String,
    /// `requeued` or `skipped`.
    pub action: String,
    #[serde(default)]
    pub reason: String,
    /// When the worker decided (RFC 3339).
    #[serde(default)]
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Queue the task again as a fresh attempt.
    Requeue,
    /// Do not run it again, for this reason.
    Skip(String),
}

/// The claim time of the hub's open lane for this issue lane, if the hub
/// assigned one to this worker. `repo` is the GitHub `owner/name`.
pub fn claim_for<'a>(
    lanes: &'a [AssignedLane],
    repo: &str,
    issue: i64,
    lane: Option<&str>,
) -> Option<&'a str> {
    lanes
        .iter()
        .filter(|l| l.repo.eq_ignore_ascii_case(repo) && l.issue == issue)
        .filter(|l| l.lane == lane.unwrap_or(""))
        .map(|l| l.claimed_at.as_str())
        .max_by_key(|at| crate::rfc3339::parse(at))
}

/// What to do with the existing task `t` for a hub assignment made at
/// `claimed_at`. `None`: nothing, because the task is not at rest (it is
/// queued, held or running, which acks the lane) or it came to rest after
/// the assignment (that run is the answer).
pub fn decide(t: &Task, claimed_at: &str) -> Option<Answer> {
    let finished = crate::rfc3339::parse(t.finished_time()?)?;
    let claim = crate::rfc3339::parse(claimed_at)?;
    if finished >= claim {
        return None;
    }
    match t.status.as_str() {
        "failed" | "cancelled" | "done" => Some(Answer::Requeue),
        "waiting" => Some(Answer::Skip(format!(
            "its last run passed and it waits for a follow-up; comment on the issue, \
             or run `atr retry {}` on this worker, to run it again",
            t.key
        ))),
        "needs_attention" => {
            let first = t.result_text.lines().next().unwrap_or("").trim();
            let what = if first.is_empty() {
                String::new()
            } else {
                format!(" ({})", crate::util::truncate_utf8(first, 160))
            };
            Some(Answer::Skip(format!(
                "it needs attention{what}; look at it, then run `atr retry {}` on this worker",
                t.key
            )))
        }
        _ => None,
    }
}

/// Called by the GitHub poll for an issue lane whose task `key` exists
/// already. Does nothing unless the hub assigned this lane to this worker
/// after the task came to rest, and only once per assignment.
pub fn on_poll(
    shared: &Shared,
    cfg: &crate::config::Config,
    repo: &str,
    issue: i64,
    lane: Option<&str>,
    key: &str,
) -> Result<()> {
    let Some(link) = crate::hub_report::delivery(cfg, &shared.db) else {
        return Ok(());
    };
    let Some(claimed_at) = claim_for(&link.lanes, repo, issue, lane) else {
        return Ok(());
    };
    if note_of(&shared.db, key).is_some_and(|n| n.claimed_at == claimed_at) {
        return Ok(());
    }
    let Some(t) = shared.db.get_task(key)? else {
        return Ok(());
    };
    let Some(answer) = decide(&t, claimed_at) else {
        return Ok(());
    };
    let (action, reason) = match answer {
        Answer::Requeue => match shared.retry(key) {
            Ok(()) => {
                tracing::info!(
                    task = %key,
                    was = %t.status,
                    claimed_at,
                    "github poll: hub assigned this task again; queued it as a fresh attempt"
                );
                ("requeued", String::new())
            }
            Err(e) => ("skipped", format!("queueing it again failed: {e:#}")),
        },
        Answer::Skip(reason) => ("skipped", reason),
    };
    if action == "skipped" {
        tracing::info!(
            task = %key,
            status = %t.status,
            claimed_at,
            %reason,
            "github poll: hub assigned this task again; not running it, telling the hub"
        );
        shared.hub_link.note_event(crate::hub_report::TaskEvent {
            kind: "skip".into(),
            task: crate::hub_report::clip(key),
            status: t.status.clone(),
            repo: crate::hub_report::clip(repo),
            issue: t.issue,
            at: crate::db::now_rfc3339(),
            reason: reason.clone(),
        });
    }
    let note = Note {
        claimed_at: claimed_at.to_string(),
        action: action.into(),
        reason,
        at: crate::db::now_rfc3339(),
    };
    shared
        .db
        .meta_set(&meta_key(key), &serde_json::to_string(&note)?)?;
    Ok(())
}

fn note_of(db: &crate::db::Db, key: &str) -> Option<Note> {
    let text = db.meta_get(&meta_key(key)).ok().flatten()?;
    serde_json::from_str(&text).ok()
}

/// `tasks[].hub_skip` for `/status`, by task key: the last assignment each
/// task was not run again for, and why.
pub fn skips(db: &crate::db::Db) -> HashMap<String, Value> {
    db.meta_with_prefix(META_PREFIX)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(key, text)| {
            let n: Note = serde_json::from_str(&text).ok()?;
            (n.action == "skipped").then(|| {
                (
                    key,
                    json!({"claimed_at": n.claimed_at, "reason": n.reason, "at": n.at}),
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
