//! Hub mode: one atr assigns labelled GitHub issues to atr workers. No LLM.
//!
//! The decision logic is pure (`decide`, `view_for`, `lane_outcome`) and the
//! I/O sits behind three small traits (`GhApi`, `StatusApi`, `Actions`), so the
//! tests run with no network. See `docs/HUB.md`.

use crate::config::Config;
use crate::db::{Db, HubLane};
use crate::hub_config::{IntakeKind, WorkerEntry};
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Consecutive unreachable status polls before a lane counts as failed.
pub const MISS_LIMIT: i64 = 3;
/// End-wake send attempts before the hub gives up (and records it).
pub const WAKE_ATTEMPTS: i64 = 3;
/// Statuses that still owe a wake when `/status` has no `updated` field.
/// `failed` and parked `waiting`/`done` tasks stay in `/status` forever, so
/// they are not backfilled unless `updated` is recent. See `adopt_observed`.
const OBSERVED_LIVE: [&str; 4] = ["needs_attention", "running", "queued", "held"];
/// How long a worker-reported `updated` still counts as a finish or fail
/// the hub might have missed while the task was in flight.
const OBSERVED_FRESH_HOURS: i64 = 24;

// ---------------------------------------------------------------- GitHub

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct LabelName {
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct RawIssue {
    number: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    labels: Vec<LabelName>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubIssue {
    pub number: i64,
    pub title: String,
    pub labels: Vec<String>,
}

impl HubIssue {
    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l.eq_ignore_ascii_case(label))
    }
}

pub trait GhApi {
    /// Open issues of `repo` (`owner/name`) that carry `label`.
    fn list(&self, repo: &str, label: &str) -> Result<Vec<HubIssue>>;
    /// One edit: add and remove labels together.
    fn edit(&self, repo: &str, issue: i64, add: &[String], remove: &[String]) -> Result<()>;
    fn comment(&self, repo: &str, issue: i64, body: &str) -> Result<()>;
}

pub trait StatusApi {
    /// The worker's `/status` JSON (local worker: this process).
    fn fetch(&self, w: &WorkerEntry) -> Result<Value>;
}

pub trait Actions {
    /// Re-queue a task on this (the hub's own) worker, like `atr retry`.
    fn retry_local(&self, key: &str) -> Result<()>;
    /// One end-wake to the notify agent.
    fn wake(&self, agent: &str, message: &str, urgent: bool) -> Result<()>;
    /// (hour, minute) now in the display timezone.
    fn now_hm(&self) -> (u32, u32);
}

pub struct Env<'a> {
    pub gh: &'a dyn GhApi,
    pub status: &'a dyn StatusApi,
    pub act: &'a dyn Actions,
}

// ------------------------------------------------------------- pure logic

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Avail {
    Free,
    /// Running or holding a coding (non-proof) task: usable for a proof lane
    /// only when no worker is free.
    CodingBusy,
    /// Running or holding a proof lane: takes nothing new.
    ProofBusy,
    /// Down, unreachable, locked, outside its window, host gated, auth failing.
    Blocked(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerView {
    pub avail: Avail,
    /// Running tasks plus hub lanes not yet finished. Lower is preferred.
    pub load: usize,
    pub ios: bool,
    pub android: bool,
}

impl WorkerView {
    fn can(&self, lane: Option<&str>) -> bool {
        match lane {
            Some("ios") => self.ios,
            Some("android") => self.android,
            _ => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// `None` = the whole issue (coding).
    pub lane: Option<&'static str>,
    /// Index into the worker views.
    pub worker: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Nothing can take it right now; the intake label stays.
    Wait,
    Assign(Vec<Pick>),
}

/// One proof-lane task key: issue, `ios`/`android`, and retry round (1 = no `-rN`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofLaneKey {
    pub issue: i64,
    pub lane: &'static str,
    pub round: u32,
}

/// `mini-347-3ea14be3-ios-r3` → issue 347, lane ios, round 3.
/// `nixer-app-11-ios` → issue 11, lane ios, round 1.
///
/// A trailing `-rN` is the round. The token before the lane is a git sha when
/// it is 7 or more hex characters, and that token is not the issue number even
/// when it is all digits (`mini-345-47835836-ios` is issue 345, not 47835836).
/// The issue is the rightmost all-digit segment of at most 6 digits before that.
pub fn parse_proof_lane_key(key: &str) -> Option<ProofLaneKey> {
    let (stem, round) = match key.rsplit_once("-r") {
        Some((head, tail))
            if !head.is_empty()
                && !tail.is_empty()
                && tail.chars().all(|c| c.is_ascii_digit())
                && (head.ends_with("-ios") || head.ends_with("-android")) =>
        {
            (head, tail.parse::<u32>().ok()?)
        }
        _ => (key, 1),
    };
    let (lane, issue_stem) = if let Some(s) = stem.strip_suffix("-ios") {
        ("ios", s)
    } else {
        let s = stem.strip_suffix("-android")?;
        ("android", s)
    };
    if issue_stem.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = issue_stem.split('-').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 && is_sha_token(parts[parts.len() - 1]) {
        parts.pop();
    }
    let issue = parts.iter().rev().find_map(|seg| {
        if (1..=6).contains(&seg.len()) && seg.chars().all(|c| c.is_ascii_digit()) {
            seg.parse::<i64>().ok()
        } else {
            None
        }
    })?;
    Some(ProofLaneKey { issue, lane, round })
}

fn is_sha_token(seg: &str) -> bool {
    seg.len() >= 7 && seg.chars().all(|c| c.is_ascii_hexdigit())
}

fn is_proof_key(key: &str) -> bool {
    parse_proof_lane_key(key).is_some() || key.ends_with("-ios") || key.ends_with("-android")
}

/// `status_repo` is the name workers put on `/status`: a `[[repo]]` name,
/// an `owner/name` slug, or a checkout path. `{name}-atr` is the same repo.
fn repo_names_match(status_repo: &str, repo_name: &str) -> bool {
    let status_repo = status_repo.trim();
    let repo_name = repo_name.trim();
    if status_repo.is_empty() || repo_name.is_empty() {
        return false;
    }
    if status_repo.eq_ignore_ascii_case(repo_name) {
        return true;
    }
    let base = status_repo
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(status_repo);
    if base.eq_ignore_ascii_case(repo_name) {
        return true;
    }
    base.strip_suffix("-atr")
        .is_some_and(|s| s.eq_ignore_ascii_case(repo_name))
}

/// Order candidates: free before coding-busy, then lighter load, then config order.
fn ranked(views: &[WorkerView], ok: impl Fn(&WorkerView) -> bool) -> Vec<usize> {
    let tier = |v: &WorkerView| match v.avail {
        Avail::Free => 0,
        Avail::CodingBusy => 1,
        _ => 9,
    };
    let mut idx: Vec<usize> = (0..views.len())
        .filter(|i| tier(&views[*i]) < 9 && ok(&views[*i]))
        .collect();
    idx.sort_by_key(|i| (tier(&views[*i]), views[*i].load, *i));
    idx
}

fn free_only(views: &[WorkerView], lane: Option<&str>) -> Vec<usize> {
    ranked(views, |v| v.avail == Avail::Free && v.can(lane))
}

/// Who gets what. Pure.
///
/// * Coding: one worker, only a free one. Never a worker running a proof.
/// * Proof, two free workers: iOS and Android split across them.
/// * Proof, one usable worker: both lanes to it.
/// * Nobody: wait (the intake label stays).
pub fn decide(kind: &IntakeKind, views: &[WorkerView]) -> Decision {
    match kind {
        IntakeKind::Coding => match free_only(views, None).first() {
            Some(w) => Decision::Assign(vec![Pick {
                lane: None,
                worker: *w,
            }]),
            None => Decision::Wait,
        },
        IntakeKind::Proof => {
            let ios_free = free_only(views, Some("ios"));
            let and_free = free_only(views, Some("android"));
            for a in &ios_free {
                if let Some(b) = and_free.iter().find(|b| *b != a) {
                    return Decision::Assign(vec![
                        Pick {
                            lane: Some("ios"),
                            worker: *a,
                        },
                        Pick {
                            lane: Some("android"),
                            worker: *b,
                        },
                    ]);
                }
            }
            // Not two free workers: one worker takes both lanes if it can.
            let both = ranked(views, |v| v.ios && v.android);
            if let Some(w) = both.first() {
                return Decision::Assign(vec![
                    Pick {
                        lane: Some("ios"),
                        worker: *w,
                    },
                    Pick {
                        lane: Some("android"),
                        worker: *w,
                    },
                ]);
            }
            // No single worker covers both (capabilities differ): per lane.
            let ios = ranked(views, |v| v.ios);
            let and = ranked(views, |v| v.android);
            match (ios.first(), and.first()) {
                (Some(a), Some(b)) => Decision::Assign(vec![
                    Pick {
                        lane: Some("ios"),
                        worker: *a,
                    },
                    Pick {
                        lane: Some("android"),
                        worker: *b,
                    },
                ]),
                _ => Decision::Wait,
            }
        }
    }
}

/// A healthy worker for one lane that is not `exclude` (used to move a lane).
/// Free workers only: moving onto a busy host just relocates the problem.
pub fn pick_other(views: &[WorkerView], lane: Option<&str>, exclude: usize) -> Option<usize> {
    free_only(views, lane).into_iter().find(|i| *i != exclude)
}

/// Availability of one worker from its `/status` (None = unreachable), the
/// hub's own unfinished lanes on it, and the clock. Pure.
pub fn view_for(
    w: &WorkerEntry,
    status: Option<&Value>,
    hub_lanes: &[HubLane],
    hm: (u32, u32),
) -> WorkerView {
    let blocked = |why: &str| WorkerView {
        avail: Avail::Blocked(why.into()),
        load: 0,
        ios: false,
        android: false,
    };
    if !w.enabled {
        return blocked("disabled");
    }
    if !w.in_window(hm) {
        return blocked("outside its daytime window");
    }
    let Some(st) = status else {
        return blocked("unreachable");
    };
    if st.pointer("/github_auth/level").and_then(|v| v.as_str()) == Some("fail") {
        return blocked("GitHub auth failing");
    }
    if st.get("intake_paused").and_then(|v| v.as_bool()) == Some(true) {
        return blocked("intake paused");
    }
    if w.runner_lock && st.pointer("/runner_lock/held").and_then(|v| v.as_bool()) == Some(true) {
        return blocked("runner lock held");
    }
    if st
        .pointer("/host/waiting")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
    {
        return blocked("host gate (load or memory)");
    }
    // Live capabilities veto the config; an older worker without the field
    // is trusted as configured.
    let cap = |lane: &str| {
        w.can(lane)
            && st
                .pointer(&format!("/capabilities/{lane}"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
    };
    let mut running: Vec<String> = st
        .get("running")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|k| k.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if let Some(tasks) = st.get("tasks").and_then(|v| v.as_array()) {
        for t in tasks {
            if t.get("status").and_then(|s| s.as_str()) == Some("running") {
                if let Some(k) = t.get("key").and_then(|k| k.as_str()) {
                    if !running.iter().any(|r| r == k) {
                        running.push(k.to_string());
                    }
                }
            }
        }
    }
    let inflight: i64 = st
        .get("providers")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|p| p.get("inflight").and_then(|n| n.as_i64()))
                .sum()
        })
        .unwrap_or(0);
    let mine: Vec<&HubLane> = hub_lanes
        .iter()
        .filter(|l| l.worker == w.name && l.state == "assigned")
        .collect();
    let proof = running.iter().any(|k| is_proof_key(k)) || mine.iter().any(|l| l.kind == "proof");
    let coding = mine.iter().any(|l| l.kind == "coding")
        || running.iter().any(|k| !is_proof_key(k))
        || inflight > 0;
    let avail = if proof {
        Avail::ProofBusy
    } else if coding {
        Avail::CodingBusy
    } else {
        Avail::Free
    };
    WorkerView {
        avail,
        load: running.len().max(inflight.max(0) as usize) + mine.len(),
        ios: cap("ios"),
        android: cap("android"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneOutcome {
    /// Not started, queued, running, or an automatic retry is pending.
    Pending,
    Passed(String),
    Failed(String),
}

const FAIL_OUTCOMES: [&str; 8] = [
    "failed",
    "stalled",
    "error",
    "task_timeout",
    "unavailable",
    "interrupted",
    "reaped",
    "cancelled",
];

/// The lane's task on a worker, read from its `/status`: `(task key, outcome)`.
///
/// `/status` lists tasks newest first. The first match is the current head,
/// so an older round later in the list does not win.
///
/// A proof lane matches when the key parses to this issue and lane
/// (`mini-347-<sha>-ios-r3`, `nixer-app-11-ios`) or, as before, when `issue`
/// is that number and the key ends with `-{lane}`. The repo may be the watch
/// name, `owner/name`, or a checkout path ending in the name or `{name}-atr`.
/// An empty repo is accepted only when the key itself parses to this lane.
/// The whole-issue lane ignores proof keys. Plan/reflect tasks never match.
pub fn lane_outcome(
    status: &Value,
    repo_name: &str,
    issue: i64,
    lane: Option<&str>,
) -> (Option<String>, LaneOutcome) {
    lane_outcome_since(status, repo_name, issue, lane, None)
}

/// Like [`lane_outcome`], ignoring tasks whose `updated` timestamp is strictly
/// older than `since` (prevents stale prior-cycle runs from closing a fresh cycle).
pub fn lane_outcome_since(
    status: &Value,
    repo_name: &str,
    issue: i64,
    lane: Option<&str>,
    since: Option<&str>,
) -> (Option<String>, LaneOutcome) {
    let Some(tasks) = status.get("tasks").and_then(|v| v.as_array()) else {
        return (None, LaneOutcome::Pending);
    };
    let since_ts = since.and_then(crate::rfc3339::parse);
    let found = tasks.iter().find(|t| {
        if !task_matches_lane(t, repo_name, issue, lane) {
            return false;
        }
        if let Some(cutoff) = since_ts {
            if let Some(updated) = t
                .get("updated")
                .and_then(|u| u.as_str())
                .and_then(crate::rfc3339::parse)
            {
                if updated < cutoff {
                    return false;
                }
            }
        }
        true
    });
    let Some(t) = found else {
        return (None, LaneOutcome::Pending);
    };
    let s = |k: &str| t.get(k).and_then(|v| v.as_str()).unwrap_or("").trim();
    let key = s("key").to_string();
    let status_s = s("status");
    let outcome = s("last_outcome");
    let why = s("why");
    let retrying = !s("retry_next_at").is_empty();
    let line = |fallback: &str| {
        let t = if !why.is_empty() {
            why
        } else if !outcome.is_empty() {
            outcome
        } else {
            fallback
        };
        t.chars().take(200).collect::<String>()
    };
    let res = match status_s {
        _ if retrying => LaneOutcome::Pending,
        "failed" | "needs_attention" | "cancelled" => LaneOutcome::Failed(line(status_s)),
        "done" | "waiting" => {
            if FAIL_OUTCOMES.contains(&outcome) {
                LaneOutcome::Failed(line(outcome))
            } else {
                LaneOutcome::Passed(line(status_s))
            }
        }
        _ => LaneOutcome::Pending,
    };
    (Some(key), res)
}

fn task_matches_lane(t: &Value, repo_name: &str, issue: i64, lane: Option<&str>) -> bool {
    let key = t.get("key").and_then(|k| k.as_str()).unwrap_or("");
    let role = t.get("role").and_then(|r| r.as_str()).unwrap_or("worker");
    if !(role == "worker" || role.is_empty()) || t.get("parent").is_some_and(|p| !p.is_null()) {
        return false;
    }
    let parsed = parse_proof_lane_key(key);
    let status_repo = t.get("repo").and_then(|r| r.as_str()).unwrap_or("");
    let repo_ok = repo_names_match(status_repo, repo_name)
        || (status_repo.is_empty()
            && parsed
                .as_ref()
                .is_some_and(|p| p.issue == issue && lane == Some(p.lane)));
    if !repo_ok {
        return false;
    }
    match lane {
        Some(l) => {
            let by_key = parsed
                .as_ref()
                .is_some_and(|p| p.issue == issue && p.lane == l);
            let by_field = t.get("issue").and_then(|i| i.as_i64()) == Some(issue)
                && key.ends_with(&format!("-{l}"));
            by_key || by_field
        }
        None => !is_proof_key(key) && t.get("issue").and_then(|i| i.as_i64()) == Some(issue),
    }
}

fn lane_name(l: &HubLane) -> &str {
    if l.lane.is_empty() {
        "task"
    } else {
        &l.lane
    }
}

/// The single end-wake text. Pure.
pub fn wake_message(repo: &str, issue: i64, verdict: &str, lanes: &[HubLane]) -> String {
    let mut out = format!(
        "atr-hub: {repo}#{issue} {verdict}\nissue: https://github.com/{repo}/issues/{issue}"
    );
    for l in lanes {
        let key = if l.task_key.is_empty() {
            String::new()
        } else {
            format!(" ({})", l.task_key)
        };
        let detail = if l.detail.is_empty() {
            String::new()
        } else {
            format!(": {}", l.detail.chars().take(200).collect::<String>())
        };
        out.push_str(&format!(
            "\n{}: {} {}{key}{detail}",
            lane_name(l),
            l.worker,
            l.state
        ));
    }
    out
}

/// `failed` when any lane has finally failed. `passed` when every lane passed.
/// A proof issue (any non-empty lane, or `kind = proof`) passes only once both
/// `ios` and `android` rows exist, so one observed success cannot wake before
/// the other lane has been seen. A fail does not wait for the sibling.
pub fn verdict(lanes: &[HubLane]) -> Option<&'static str> {
    if lanes.is_empty() {
        return None;
    }
    if lanes.iter().any(|l| l.state == "failed") {
        return Some("failed");
    }
    let proof = lanes
        .iter()
        .any(|l| l.kind == "proof" || !l.lane.is_empty());
    if proof {
        let has_ios = lanes.iter().any(|l| l.lane == "ios");
        let has_android = lanes.iter().any(|l| l.lane == "android");
        if !has_ios || !has_android {
            return None;
        }
    }
    if lanes.iter().all(|l| l.state == "passed") {
        return Some("passed");
    }
    None
}

struct ObservedTask {
    repo: String,
    issue: i64,
    lane: String,
    round: u32,
    key: String,
    worker: String,
    label: String,
    /// `needs_attention` / in flight: owed a wake even with no `updated`.
    live: bool,
    /// `updated` within [`OBSERVED_FRESH_HOURS`], so a missed finish or fail
    /// is still caught.
    fresh: bool,
}

fn updated_is_fresh(updated: Option<jiff::Timestamp>) -> bool {
    let Some(updated) = updated else {
        return false;
    };
    let age = jiff::Timestamp::now().duration_since(updated);
    age <= jiff::SignedDuration::from_hours(OBSERVED_FRESH_HOURS)
}

// ------------------------------------------------------------------ hub

pub struct Hub<'a> {
    pub cfg: &'a Config,
    pub db: &'a Db,
    pub env: Env<'a>,
}

type Statuses = HashMap<String, Option<Value>>;

impl Hub<'_> {
    fn workers(&self) -> Vec<&WorkerEntry> {
        self.cfg.workers.iter().filter(|w| w.enabled).collect()
    }

    fn fetch_all(&self) -> Statuses {
        let mut m = Statuses::new();
        for w in self.workers() {
            let st = match self.env.status.fetch(w) {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::debug!(worker = %w.name, "hub: status unreachable: {e:#}");
                    None
                }
            };
            m.insert(w.name.clone(), st);
        }
        // telegram agent: remember this poll. No extra HTTP. No-op when the hub is off.
        crate::tgagent::note_worker_poll(self.cfg, &m);
        m
    }

    fn views(&self, statuses: &Statuses) -> Result<(Vec<&WorkerEntry>, Vec<WorkerView>)> {
        let active = self.db.hub_active_lanes()?;
        let hm = self.env.act.now_hm();
        let ws = self.workers();
        let views = ws
            .iter()
            .map(|w| {
                view_for(
                    w,
                    statuses.get(&w.name).and_then(|s| s.as_ref()),
                    &active,
                    hm,
                )
            })
            .collect();
        Ok((ws, views))
    }

    fn hub_repos(&self) -> Vec<crate::config::RepoEntry> {
        self.cfg
            .enabled_watch_repos()
            .into_iter()
            .filter(|r| !r.github.is_empty())
            .filter(|r| self.cfg.hub.repos.is_empty() || self.cfg.hub.repos.contains(&r.name))
            .collect()
    }

    /// Every label the hub owns on an issue: intake and all worker labels.
    fn managed_labels(&self) -> Vec<String> {
        let mut v = self.cfg.hub.intake_labels.clone();
        for w in &self.cfg.workers {
            v.extend(w.all_labels());
        }
        v
    }

    /// One intake pass over every hub repo. Returns how many issues it claimed.
    pub fn intake_tick(&self) -> Result<usize> {
        let mut claimed = 0;
        let repos = self.hub_repos();
        if repos.is_empty() || self.workers().is_empty() {
            return Ok(0);
        }
        let statuses = self.fetch_all();
        for repo in repos {
            let mut issues: Vec<HubIssue> = Vec::new();
            for label in &self.cfg.hub.intake_labels {
                match self.env.gh.list(&repo.github, label) {
                    Ok(found) => {
                        for i in found {
                            if !issues.iter().any(|x| x.number == i.number) {
                                issues.push(i);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(repo = %repo.github, label = %label, "hub intake list failed: {e:#}");
                    }
                }
            }
            issues.sort_by_key(|i| i.number);
            for issue in issues {
                match self.claim(&repo.github, &issue, &statuses) {
                    Ok(true) => claimed += 1,
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(repo = %repo.github, issue = issue.number, "hub claim failed: {e:#}")
                    }
                }
            }
        }
        Ok(claimed)
    }

    /// Class/intake labels on this issue. A class label is an intake label,
    /// either `[hub]` class-label key, or a `[labels.<name>]` with a provider
    /// list. Sorted, case-insensitive, one entry per label.
    fn class_labels_on(&self, issue: &HubIssue) -> Vec<String> {
        let mut names: Vec<String> = issue
            .labels
            .iter()
            .filter(|l| self.is_hub_class_label(l))
            .cloned()
            .collect();
        let mut seen: Vec<String> = Vec::new();
        names.retain(|n| {
            if seen.iter().any(|s| s.eq_ignore_ascii_case(n)) {
                false
            } else {
                seen.push(n.clone());
                true
            }
        });
        names.sort_by_key(|a| a.to_ascii_lowercase());
        names
    }

    fn is_hub_class_label(&self, label: &str) -> bool {
        let hub = &self.cfg.hub;
        hub.intake_labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case(label))
            || (!hub.proof_class_label.is_empty()
                && hub.proof_class_label.eq_ignore_ascii_case(label))
            || (!hub.coding_class_label.is_empty()
                && hub.coding_class_label.eq_ignore_ascii_case(label))
            || self.cfg.is_class_list_label(label)
    }

    fn class_for_kind(&self, kind: &str) -> &str {
        if kind == "coding" {
            self.cfg.hub.coding_class_label.as_str()
        } else {
            self.cfg.hub.proof_class_label.as_str()
        }
    }

    fn class_is_intake(&self, class: &str) -> bool {
        !class.is_empty()
            && self
                .cfg
                .hub
                .intake_labels
                .iter()
                .any(|l| l.eq_ignore_ascii_case(class))
    }

    /// Lane rows exist and the cycle has not reached a verdict.
    fn cycle_open(&self, repo: &str, issue: i64) -> Result<bool> {
        let lanes = self.db.hub_lanes_for(repo, issue)?;
        Ok(!lanes.is_empty() && verdict(&lanes).is_none())
    }

    /// Finished cycle whose class label is still an intake label on the issue,
    /// and this cycle has not yet removed it.
    fn release_due(&self, repo: &str, issue: &HubIssue) -> Result<bool> {
        let lanes = self.db.hub_lanes_for(repo, issue.number)?;
        if lanes.is_empty() || verdict(&lanes).is_none() {
            return Ok(false);
        }
        let class = self.class_for_kind(&lanes[0].kind);
        if !self.class_is_intake(class) || !issue.has(class) {
            return Ok(false);
        }
        let Some(cycle) = self.db.hub_cycle_id(repo, issue.number)? else {
            return Ok(false);
        };
        Ok(!self
            .db
            .hub_noted(repo, issue.number, "class_release", &cycle)?)
    }

    /// One comment per issue + label set. No label edit, no Tincan wake.
    fn note_multi_class(&self, repo: &str, issue: &HubIssue, names: &[String]) -> Result<()> {
        let sig = names.join(", ");
        if self.db.hub_noted(repo, issue.number, "multi_class", &sig)? {
            return Ok(());
        }
        let body = format!("atr hub: more than one class label ({sig}); keep exactly one");
        self.env.gh.comment(repo, issue.number, &body)?;
        self.db.hub_note(repo, issue.number, "multi_class", &sig)?;
        tracing::info!(repo, issue = issue.number, labels = %sig, "hub: refused, more than one class label");
        Ok(())
    }

    /// At the end of a cycle, remove the class label when it is also an intake
    /// label (kept or added on claim). One edit per cycle. A class label that
    /// is not an intake label stays, as it cannot start another claim.
    fn release_kept_class(&self, repo: &str, issue: i64) -> Result<()> {
        let lanes = self.db.hub_lanes_for(repo, issue)?;
        if verdict(&lanes).is_none() {
            return Ok(());
        }
        let Some(cycle) = self.db.hub_cycle_id(repo, issue)? else {
            return Ok(());
        };
        if self.db.hub_noted(repo, issue, "class_release", &cycle)? {
            return Ok(());
        }
        let class = self.class_for_kind(lanes.first().map(|l| l.kind.as_str()).unwrap_or(""));
        if !self.class_is_intake(class) {
            return Ok(());
        }
        let listed = self.env.gh.list(repo, class)?;
        let Some(found) = listed.into_iter().find(|i| i.number == issue) else {
            self.db.hub_note(repo, issue, "class_release", &cycle)?;
            return Ok(());
        };
        let shown = found
            .labels
            .iter()
            .find(|l| l.eq_ignore_ascii_case(class))
            .cloned()
            .unwrap_or_else(|| class.to_string());
        self.env.gh.edit(repo, issue, &[], &[shown])?;
        self.db.hub_note(repo, issue, "class_release", &cycle)?;
        tracing::info!(
            repo,
            issue,
            class,
            "hub: removed class label at end of cycle"
        );
        Ok(())
    }

    /// Decide and claim one issue. `Ok(false)` = waiting, or not claimed.
    fn claim(&self, repo: &str, issue: &HubIssue, statuses: &Statuses) -> Result<bool> {
        let classes = self.class_labels_on(issue);
        if classes.len() > 1 {
            self.note_multi_class(repo, issue, &classes)?;
            return Ok(false);
        }
        if self.cycle_open(repo, issue.number)? {
            tracing::info!(
                repo,
                issue = issue.number,
                "hub: cycle still open; not claiming again"
            );
            return Ok(false);
        }
        if self.release_due(repo, issue)? {
            if let Err(e) = self.release_kept_class(repo, issue.number) {
                tracing::warn!(
                    repo,
                    issue = issue.number,
                    "hub class-label release failed: {e:#}"
                );
            }
            return Ok(false);
        }
        let hub = &self.cfg.hub;
        let Some(intake) = hub.intake_labels.iter().find(|l| issue.has(l)).cloned() else {
            return Ok(false);
        };
        let kind = hub.kind_of(&intake);
        let (ws, views) = self.views(statuses)?;
        let picks = match decide(&kind, &views) {
            Decision::Wait => {
                tracing::info!(repo, issue = issue.number, "hub: no free worker; waiting");
                return Ok(false);
            }
            Decision::Assign(p) => p,
        };
        let kind_s = if kind == IntakeKind::Coding {
            "coding"
        } else {
            "proof"
        };
        let mut add: Vec<String> = Vec::new();
        let mut lanes: Vec<HubLane> = Vec::new();
        for p in &picks {
            let w = ws[p.worker];
            let label = match p.lane {
                Some(l) => w.lane_label(l),
                None => w.label.clone(),
            };
            if !add.contains(&label) {
                add.push(label.clone());
            }
            lanes.push(HubLane {
                repo: repo.into(),
                issue: issue.number,
                lane: p.lane.unwrap_or("").into(),
                intake: intake.clone(),
                kind: kind_s.into(),
                worker: w.name.clone(),
                label,
                state: "assigned".into(),
                ..HubLane::default()
            });
        }
        let class = match kind {
            IntakeKind::Proof => hub.proof_class_label.as_str(),
            IntakeKind::Coding => hub.coding_class_label.as_str(),
        };
        if !class.is_empty()
            && !issue.has(class)
            && !add.iter().any(|a| a.eq_ignore_ascii_case(class))
        {
            add.push(class.to_string());
        }
        // Remove every intake label and any stale worker/lane label of an
        // earlier (half-applied or finished) cycle that is not in the new set.
        // The class label stays even when it is the triggering intake label
        // (or was already on the issue): the end of the cycle removes it.
        let remove: Vec<String> = self
            .managed_labels()
            .into_iter()
            .filter(|l| {
                issue.has(l)
                    && !add.iter().any(|a| a.eq_ignore_ascii_case(l))
                    && (class.is_empty() || !l.eq_ignore_ascii_case(class))
            })
            .collect();
        // Rows first: a crash after the edit must still be tracked. If the
        // edit fails, put back whatever this claim replaced (an observed
        // cycle and its wake) instead of forgetting a wake already sent.
        let previous = self.db.hub_lanes_for(repo, issue.number)?;
        let previous_wake = self.db.hub_wake_record(repo, issue.number)?;
        self.db.hub_replace_issue(repo, issue.number, &lanes)?;
        if let Err(e) = self.env.gh.edit(repo, issue.number, &add, &remove) {
            let _ = self.restore_replaced(repo, issue.number, &previous, previous_wake.as_ref());
            return Err(e.context("gh issue edit"));
        }
        tracing::info!(repo, issue = issue.number, labels = %add.join(","), "hub: assigned");
        if hub.audit_comment {
            let what = lanes
                .iter()
                .map(|l| format!("{} -> {}", lane_name(l), l.worker))
                .collect::<Vec<_>>()
                .join(", ");
            if let Err(e) =
                self.env
                    .gh
                    .comment(repo, issue.number, &format!("atr-hub: assigned {what}"))
            {
                tracing::debug!("hub audit comment: {e:#}");
            }
        }
        Ok(true)
    }

    /// One outcome pass: adopt unclaimed proof lanes, read worker `/status`,
    /// update lanes, retry or move failures the hub itself assigned, send
    /// due end-wakes.
    pub fn outcome_tick(&self) -> Result<()> {
        let statuses = self.fetch_all();
        if let Err(e) = self.adopt_observed(&statuses) {
            tracing::warn!("hub observe failed: {e:#}");
        }
        let active = self.db.hub_active_lanes()?;
        if !active.is_empty() {
            // Pass 1 records progress and passes, so pass 2 (retry/move) sees
            // the freed workers. Order of lanes must not decide a move.
            let mut failed: Vec<(HubLane, String)> = Vec::new();
            for lane in active {
                match self.advance(lane.clone(), &statuses) {
                    Ok(Some(f)) => failed.push(f),
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(repo = %lane.repo, issue = lane.issue, "hub lane update failed: {e:#}")
                    }
                }
            }
            for (lane, why) in failed {
                if let Err(e) = self.on_failure(lane.clone(), &why, &statuses) {
                    tracing::warn!(repo = %lane.repo, issue = lane.issue, "hub lane failure handling failed: {e:#}");
                }
            }
        }
        for (repo, issue) in self.db.hub_unwoken_issues()? {
            if let Err(e) = self.maybe_wake(&repo, issue) {
                tracing::warn!(%repo, issue, "hub wake failed: {e:#}");
            }
        }
        Ok(())
    }

    /// Record proof lanes that are on a worker but were not claimed here.
    ///
    /// `/status` keeps every old task, so only a live status
    /// (`needs_attention`, `running`, `queued`, `held`) or a task whose
    /// `updated` is within [`OBSERVED_FRESH_HOURS`] starts a record. The
    /// other lane of that issue is recorded in the same pass. The newest
    /// task for a lane wins (workers list `/status` by `updated` descending).
    /// Nothing is retried, moved, or labelled: `intake` stays empty so
    /// [`Self::on_failure`] treats the lane as already owned by the dispatcher.
    fn adopt_observed(&self, statuses: &Statuses) -> Result<()> {
        let mut chosen: Vec<ObservedTask> = Vec::new();
        let mut seen: HashSet<(String, i64, String)> = HashSet::new();
        for w in self.workers() {
            let Some(st) = statuses.get(&w.name).and_then(|s| s.as_ref()) else {
                continue;
            };
            let Some(tasks) = st.get("tasks").and_then(|v| v.as_array()) else {
                continue;
            };
            for t in tasks {
                let Some(obs) = self.observed_task(w, t) else {
                    continue;
                };
                if !seen.insert((obs.repo.clone(), obs.issue, obs.lane.clone())) {
                    continue;
                }
                chosen.push(obs);
            }
        }
        let seeded: HashSet<(String, i64)> = chosen
            .iter()
            .filter(|o| o.live || o.fresh)
            .map(|o| (o.repo.clone(), o.issue))
            .collect();
        for o in &chosen {
            if !seeded.contains(&(o.repo.clone(), o.issue)) {
                continue;
            }
            let lane = HubLane {
                repo: o.repo.clone(),
                issue: o.issue,
                lane: o.lane.clone(),
                intake: String::new(),
                kind: "proof".into(),
                worker: o.worker.clone(),
                label: o.label.clone(),
                state: "assigned".into(),
                tries: i64::from(o.round >= 2),
                misses: 0,
                task_key: o.key.clone(),
                detail: format!("observed {}", o.key),
                created: String::new(),
            };
            if self.db.hub_insert_lane_if_absent(&lane)? {
                tracing::info!(
                    repo = %lane.repo,
                    issue = lane.issue,
                    lane = %lane.lane,
                    task = %lane.task_key,
                    "hub: observed lane"
                );
            }
        }
        Ok(())
    }

    fn observed_task(&self, w: &WorkerEntry, t: &Value) -> Option<ObservedTask> {
        let key = t.get("key").and_then(|k| k.as_str()).unwrap_or("");
        let parsed = parse_proof_lane_key(key)?;
        let role = t.get("role").and_then(|r| r.as_str()).unwrap_or("worker");
        if !(role == "worker" || role.is_empty()) || t.get("parent").is_some_and(|p| !p.is_null()) {
            return None;
        }
        let status_repo = t.get("repo").and_then(|r| r.as_str()).unwrap_or("");
        let repo = self.watch_repo_for(status_repo)?;
        if repo.github.trim().is_empty() {
            return None;
        }
        let status = t
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let updated = t
            .get("updated")
            .and_then(|v| v.as_str())
            .and_then(crate::rfc3339::parse);
        Some(ObservedTask {
            repo: repo.github,
            issue: parsed.issue,
            lane: parsed.lane.to_string(),
            round: parsed.round,
            key: key.to_string(),
            worker: w.name.clone(),
            label: w.lane_label(parsed.lane),
            live: OBSERVED_LIVE.contains(&status.as_str()),
            fresh: updated_is_fresh(updated),
        })
    }

    fn watch_repo_for(&self, status_repo: &str) -> Option<crate::config::RepoEntry> {
        let mut hits = self
            .cfg
            .enabled_watch_repos()
            .into_iter()
            .filter(|r| repo_names_match(status_repo, &r.name));
        let first = hits.next()?;
        if hits.next().is_some() {
            return None;
        }
        Some(first)
    }

    /// Put back lanes and the wake a failed claim edit wiped.
    fn restore_replaced(
        &self,
        repo: &str,
        issue: i64,
        lanes: &[HubLane],
        wake: Option<&(String, String, i64)>,
    ) -> Result<()> {
        self.db.hub_replace_issue(repo, issue, lanes)?;
        if let Some((verdict, state, attempts)) = wake {
            self.db
                .hub_set_wake(repo, issue, verdict, state, *attempts)?;
        }
        Ok(())
    }

    /// Record what the worker shows for one lane. A failure is returned (not
    /// handled) so every lane is updated before any is retried or moved.
    fn advance(&self, mut lane: HubLane, statuses: &Statuses) -> Result<Option<(HubLane, String)>> {
        let repo_name = self
            .cfg
            .enabled_watch_repos()
            .into_iter()
            .find(|r| r.github == lane.repo)
            .map(|r| r.name)
            .unwrap_or_default();
        let l = (!lane.lane.is_empty()).then_some(lane.lane.as_str());
        let status = statuses.get(&lane.worker).and_then(|s| s.as_ref());
        let outcome = match status {
            None => {
                lane.misses += 1;
                if lane.misses >= MISS_LIMIT {
                    LaneOutcome::Failed(format!("worker {} unreachable", lane.worker))
                } else {
                    self.db.hub_update_lane(&lane)?;
                    return Ok(None);
                }
            }
            Some(st) => {
                lane.misses = 0;
                // Observed lanes (`intake` empty) are adopted after the fact, so
                // their DB `created` timestamp is newer than the task's `updated`.
                let since = (!lane.intake.is_empty() && !lane.created.is_empty())
                    .then_some(lane.created.as_str());
                let (key, o) = lane_outcome_since(st, &repo_name, lane.issue, l, since);
                if let Some(k) = key {
                    lane.task_key = k;
                }
                o
            }
        };
        match outcome {
            LaneOutcome::Pending => {}
            LaneOutcome::Passed(d) => {
                lane.state = "passed".into();
                lane.detail = d;
            }
            LaneOutcome::Failed(why) => {
                self.db.hub_update_lane(&lane)?;
                return Ok(Some((lane, why)));
            }
        }
        self.db.hub_update_lane(&lane)?;
        Ok(None)
    }

    /// Retry once on the local worker, move once off a remote one, else final.
    /// An observed lane (`intake` empty) was dispatched outside the hub. Do
    /// not retry it and do not edit GitHub; the terminal state wakes as-is.
    fn on_failure(&self, mut lane: HubLane, why: &str, statuses: &Statuses) -> Result<()> {
        let observed = lane.intake.is_empty();
        let local = self
            .cfg
            .workers
            .iter()
            .find(|w| w.name == lane.worker)
            .is_some_and(|w| w.local);
        if !observed && self.cfg.hub.retry_once && lane.tries == 0 {
            if local && !lane.task_key.is_empty() {
                match self.env.act.retry_local(&lane.task_key) {
                    Ok(()) => {
                        lane.tries = 1;
                        lane.detail = format!("retried on {}: {why}", lane.worker);
                        tracing::info!(task = %lane.task_key, "hub: retried failed lane");
                        return self.db.hub_update_lane(&lane);
                    }
                    Err(e) => tracing::warn!(task = %lane.task_key, "hub retry failed: {e:#}"),
                }
            } else if !local {
                if let Some((to, to_label)) = self.move_target(&lane, statuses)? {
                    let add = vec![to_label.clone()];
                    let remove = vec![lane.label.clone()];
                    match self.env.gh.edit(&lane.repo, lane.issue, &add, &remove) {
                        Ok(()) => {
                            tracing::info!(repo = %lane.repo, issue = lane.issue, from = %lane.worker, to = %to, "hub: moved failed lane");
                            lane.detail = format!("moved from {}: {why}", lane.worker);
                            lane.worker = to;
                            lane.label = to_label;
                            lane.tries = 1;
                            lane.misses = 0;
                            lane.task_key.clear();
                            return self.db.hub_update_lane(&lane);
                        }
                        Err(e) => tracing::warn!("hub move failed: {e:#}"),
                    }
                }
            }
        }
        lane.state = "failed".into();
        lane.detail = if observed {
            format!("observed: {why}")
        } else if lane.tries > 0 {
            format!("failed after retry/move: {why}")
        } else {
            why.to_string()
        };
        self.db.hub_update_lane(&lane)
    }

    /// Another healthy worker for this lane, and the label to put on the issue.
    fn move_target(&self, lane: &HubLane, statuses: &Statuses) -> Result<Option<(String, String)>> {
        let (ws, views) = self.views(statuses)?;
        let l = (!lane.lane.is_empty()).then(|| {
            crate::hub_config::LANES
                .iter()
                .copied()
                .find(|x| *x == lane.lane)
        });
        let l = l.flatten();
        let exclude = ws
            .iter()
            .position(|w| w.name == lane.worker)
            .unwrap_or(usize::MAX);
        Ok(pick_other(&views, l, exclude).map(|i| {
            let w = ws[i];
            let label = match l {
                Some(x) => w.lane_label(x),
                None => w.label.clone(),
            };
            (w.name.clone(), label)
        }))
    }

    /// Exactly one wake per issue: when every lane passed, or once a lane has
    /// finally failed. Recorded so a restart never repeats it.
    fn maybe_wake(&self, repo: &str, issue: i64) -> Result<()> {
        let lanes = self.db.hub_lanes_for(repo, issue)?;
        let Some(v) = verdict(&lanes) else {
            return Ok(());
        };
        if let Err(e) = self.release_kept_class(repo, issue) {
            tracing::warn!(%repo, issue, "hub class-label release failed: {e:#}");
        }
        let attempts = match self.db.hub_wake(repo, issue)? {
            Some((s, _)) if s == "sent" || s == "gave_up" => return Ok(()),
            Some((_, n)) => n,
            None => 0,
        };
        let msg = wake_message(repo, issue, v, &lanes);
        let agent = self.cfg.hub.notify_agent.clone();
        match self.env.act.wake(&agent, &msg, v == "failed") {
            Ok(()) => {
                self.db.hub_set_wake(repo, issue, v, "sent", attempts + 1)?;
                tracing::info!(%repo, issue, verdict = v, "hub: end-wake sent");
            }
            Err(e) => {
                let n = attempts + 1;
                let state = if n >= WAKE_ATTEMPTS {
                    "gave_up"
                } else {
                    "pending"
                };
                self.db.hub_set_wake(repo, issue, v, state, n)?;
                tracing::warn!(%repo, issue, attempt = n, "hub end-wake failed: {e:#}");
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------ real world

pub struct RealGh<'a> {
    pub cfg: &'a Config,
    pub config_path: &'a std::path::Path,
    pub gh: String,
}

impl RealGh<'_> {
    fn run(&self, repo: &str, args: &[String]) -> Result<Vec<u8>> {
        let mut cmd = std::process::Command::new(&self.gh);
        crate::gh_token::apply_std(&mut cmd, self.cfg, Some(self.config_path), Some(repo));
        cmd.args(args).stdin(std::process::Stdio::null());
        let out = crate::util::output_with_timeout(&mut cmd, Duration::from_secs(60))
            .context("run gh")?;
        crate::gh_token::observe_gh(
            self.cfg,
            Some(self.config_path),
            Some(repo),
            out.status.success(),
            &String::from_utf8_lossy(&out.stderr),
            &format!("hub gh {repo}"),
        );
        if !out.status.success() {
            anyhow::bail!(
                "gh failed: {}",
                crate::github_auth::redact_secrets(String::from_utf8_lossy(&out.stderr).trim())
            );
        }
        Ok(out.stdout)
    }
}

impl GhApi for RealGh<'_> {
    fn list(&self, repo: &str, label: &str) -> Result<Vec<HubIssue>> {
        let args: Vec<String> = [
            "issue",
            "list",
            "--repo",
            repo,
            "--label",
            label,
            "--state",
            "open",
            "--limit",
            "50",
            "--json",
            "number,title,labels",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let raw: Vec<RawIssue> = serde_json::from_slice(&self.run(repo, &args)?)?;
        Ok(raw
            .into_iter()
            .map(|r| HubIssue {
                number: r.number,
                title: r.title,
                labels: r.labels.into_iter().map(|l| l.name).collect(),
            })
            .collect())
    }

    fn edit(&self, repo: &str, issue: i64, add: &[String], remove: &[String]) -> Result<()> {
        let mut args: Vec<String> = vec![
            "issue".into(),
            "edit".into(),
            issue.to_string(),
            "--repo".into(),
            repo.into(),
        ];
        if !add.is_empty() {
            args.push("--add-label".into());
            args.push(add.join(","));
        }
        if !remove.is_empty() {
            args.push("--remove-label".into());
            args.push(remove.join(","));
        }
        self.run(repo, &args).map(|_| ())
    }

    fn comment(&self, repo: &str, issue: i64, body: &str) -> Result<()> {
        let args: Vec<String> = [
            "issue",
            "comment",
            &issue.to_string(),
            "--repo",
            repo,
            "--body",
            body,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        self.run(repo, &args).map(|_| ())
    }
}

pub struct RealStatus {
    pub shared: Arc<crate::app::Shared>,
}

/// GET a worker's `/status` (no token; tailnet only). Blocking.
pub fn http_status(url: &str, timeout: Duration) -> Result<Value> {
    let resp = ureq::AgentBuilder::new()
        .timeout(timeout)
        .build()
        .get(url)
        .call()
        .map_err(|e| anyhow::anyhow!("GET {url}: {e}"))?;
    Ok(resp.into_json()?)
}

impl StatusApi for RealStatus {
    fn fetch(&self, w: &WorkerEntry) -> Result<Value> {
        if w.local {
            return Ok(self.shared.status_json());
        }
        http_status(&w.status_url, Duration::from_secs(10))
    }
}

pub struct RealActions {
    pub shared: Arc<crate::app::Shared>,
    pub cfg: Config,
}

impl Actions for RealActions {
    fn retry_local(&self, key: &str) -> Result<()> {
        self.shared.retry(key)
    }

    fn wake(&self, agent: &str, message: &str, urgent: bool) -> Result<()> {
        crate::tincan::send_message(&self.cfg, agent, message, urgent)
    }

    fn now_hm(&self) -> (u32, u32) {
        self.cfg.display_timezone.now_local_hm()
    }
}

/// The hub's background loop. Idle (one config read a minute) unless
/// `[hub] enabled = true`, so with the hub off nothing else changes.
pub async fn run_loop(shared: Arc<crate::app::Shared>) {
    let mut last_intake: Option<Instant> = None;
    let mut last_outcome: Option<Instant> = None;
    loop {
        let cfg = shared.config.read().unwrap().clone();
        if !cfg.hub.enabled {
            last_intake = None;
            last_outcome = None;
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }
        let due =
            |last: Option<Instant>, every: Duration| last.is_none_or(|t| t.elapsed() >= every);
        let intake = due(last_intake, cfg.hub.poll_interval)
            && !shared
                .intake_paused
                .load(std::sync::atomic::Ordering::Relaxed);
        let outcome = due(last_outcome, cfg.hub.status_poll_interval);
        if intake {
            last_intake = Some(Instant::now());
        }
        if outcome {
            last_outcome = Some(Instant::now());
        }
        if intake || outcome {
            let s = shared.clone();
            let c = cfg.clone();
            let res = tokio::task::spawn_blocking(move || {
                let gh = crate::shadow::resolve_github_cli(&c.github.cli)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| c.github.cli.clone());
                let real_gh = RealGh {
                    cfg: &c,
                    config_path: &s.config_path,
                    gh,
                };
                let status = RealStatus { shared: s.clone() };
                let act = RealActions {
                    shared: s.clone(),
                    cfg: c.clone(),
                };
                let hub = Hub {
                    cfg: &c,
                    db: &s.db,
                    env: Env {
                        gh: &real_gh,
                        status: &status,
                        act: &act,
                    },
                };
                if outcome {
                    hub.outcome_tick()?;
                }
                if intake {
                    hub.intake_tick()?;
                }
                anyhow::Ok(())
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("hub tick failed: {e:#}"),
                Err(e) => tracing::warn!("hub tick panicked: {e}"),
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    // ---- pure decisions -------------------------------------------------

    fn v(avail: Avail, load: usize) -> WorkerView {
        WorkerView {
            avail,
            load,
            ios: true,
            android: true,
        }
    }

    fn lanes_of(d: &Decision) -> Vec<(Option<&'static str>, usize)> {
        match d {
            Decision::Assign(p) => p.iter().map(|p| (p.lane, p.worker)).collect(),
            Decision::Wait => vec![],
        }
    }

    #[test]
    fn proof_with_two_free_workers_splits_lanes_across_them() {
        let d = decide(&IntakeKind::Proof, &[v(Avail::Free, 0), v(Avail::Free, 0)]);
        assert_eq!(lanes_of(&d), vec![(Some("ios"), 0), (Some("android"), 1)]);
        // No fixed iOS-on-first: the lighter worker takes the first lane.
        let d = decide(&IntakeKind::Proof, &[v(Avail::Free, 3), v(Avail::Free, 0)]);
        assert_eq!(lanes_of(&d), vec![(Some("ios"), 1), (Some("android"), 0)]);
    }

    #[test]
    fn proof_with_one_usable_worker_gives_it_both_lanes() {
        for other in [
            Avail::Blocked("unreachable".into()),
            Avail::Blocked("runner lock held".into()),
            Avail::Blocked("outside its daytime window".into()),
            Avail::ProofBusy,
            Avail::CodingBusy,
        ] {
            let d = decide(
                &IntakeKind::Proof,
                &[v(other.clone(), 1), v(Avail::Free, 0)],
            );
            assert_eq!(
                lanes_of(&d),
                vec![(Some("ios"), 1), (Some("android"), 1)],
                "other = {other:?}"
            );
        }
    }

    #[test]
    fn proof_prefers_free_over_coding_busy_and_waits_when_none() {
        let d = decide(
            &IntakeKind::Proof,
            &[v(Avail::CodingBusy, 1), v(Avail::Free, 0)],
        );
        assert_eq!(lanes_of(&d)[0].1, 1);
        // Only a coding-busy worker left: proofs beat coding, so it still goes.
        let d = decide(
            &IntakeKind::Proof,
            &[v(Avail::CodingBusy, 1), v(Avail::Blocked("x".into()), 0)],
        );
        assert_eq!(lanes_of(&d), vec![(Some("ios"), 0), (Some("android"), 0)]);
        // Nobody: wait.
        let d = decide(
            &IntakeKind::Proof,
            &[v(Avail::ProofBusy, 2), v(Avail::Blocked("x".into()), 0)],
        );
        assert_eq!(d, Decision::Wait);
        assert_eq!(decide(&IntakeKind::Proof, &[]), Decision::Wait);
    }

    #[test]
    fn coding_goes_to_one_free_worker_never_to_a_proof_or_busy_one() {
        let d = decide(
            &IntakeKind::Coding,
            &[v(Avail::ProofBusy, 0), v(Avail::Free, 2)],
        );
        assert_eq!(lanes_of(&d), vec![(None, 1)]);
        let d = decide(
            &IntakeKind::Coding,
            &[v(Avail::ProofBusy, 0), v(Avail::CodingBusy, 0)],
        );
        assert_eq!(d, Decision::Wait);
        let d = decide(&IntakeKind::Coding, &[v(Avail::Free, 2), v(Avail::Free, 1)]);
        assert_eq!(lanes_of(&d), vec![(None, 1)], "lighter load first");
    }

    #[test]
    fn capabilities_steer_lanes_and_block_when_uncovered() {
        let android_only = WorkerView {
            ios: false,
            ..v(Avail::Free, 0)
        };
        let ios_only = WorkerView {
            android: false,
            ..v(Avail::Free, 0)
        };
        let d = decide(&IntakeKind::Proof, &[android_only.clone(), ios_only]);
        assert_eq!(lanes_of(&d), vec![(Some("ios"), 1), (Some("android"), 0)]);
        // No iOS-capable worker at all: wait rather than claim half.
        let d = decide(&IntakeKind::Proof, &[android_only]);
        assert_eq!(d, Decision::Wait);
    }

    fn worker(name: &str, extra: &str) -> WorkerEntry {
        let c = crate::config::parse_config_toml(&format!(
            "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n[[worker]]\nname=\"{name}\"\n{extra}\n"
        ))
        .unwrap();
        c.workers[0].clone()
    }

    fn status(running: &[&str], tasks: Vec<Value>) -> Value {
        json!({
            "github_auth": {"level": "ok"},
            "intake_paused": false,
            "running": running,
            "providers": [{"name": "claude", "inflight": running.len()}],
            "host": {"waiting": null},
            "runner_lock": {"held": false},
            "capabilities": {"ios": true, "android": true},
            "tasks": tasks,
        })
    }

    fn task(key: &str, issue: i64, st: &str, outcome: &str) -> Value {
        json!({"key": key, "issue": issue, "repo": "nixer-app", "role": "worker",
               "parent": null, "status": st, "last_outcome": outcome, "why": ""})
    }

    /// A dispatcher key: null issue, repo as the worker reports it, no `updated`
    /// unless the caller sets it. This is the shape atr 0.1.69 puts on `/status`.
    fn cli_task(key: &str, repo: &str, st: &str, outcome: &str) -> Value {
        json!({"key": key, "issue": null, "repo": repo, "role": "worker",
               "parent": null, "status": st, "last_outcome": outcome, "why": "",
               "retry_next_at": ""})
    }

    #[test]
    fn view_reads_status_lock_window_and_running_proofs() {
        let w = worker("m1", "runner_lock = true");
        let noon = (12, 0);
        let free = view_for(&w, Some(&status(&[], vec![])), &[], noon);
        assert_eq!(free.avail, Avail::Free);
        assert!(free.ios && free.android);
        assert!(matches!(
            view_for(&w, None, &[], noon).avail,
            Avail::Blocked(_)
        ));
        // Lock held blocks only a worker with runner_lock = true.
        let mut locked = status(&[], vec![]);
        locked["runner_lock"] = json!({"held": true, "stale": false});
        assert!(matches!(
            view_for(&w, Some(&locked), &[], noon).avail,
            Avail::Blocked(ref r) if r.contains("lock")
        ));
        let plain = worker("mini", "");
        assert_eq!(
            view_for(&plain, Some(&locked), &[], noon).avail,
            Avail::Free
        );
        // A stale lock is free.
        let mut stale = status(&[], vec![]);
        stale["runner_lock"] = json!({"held": false, "stale": true});
        assert_eq!(view_for(&w, Some(&stale), &[], noon).avail, Avail::Free);
        // Running proof lane vs coding task.
        assert_eq!(
            view_for(&w, Some(&status(&["nixer-app-9-ios"], vec![])), &[], noon).avail,
            Avail::ProofBusy
        );
        assert_eq!(
            view_for(&w, Some(&status(&["nixer-app-9"], vec![])), &[], noon).avail,
            Avail::CodingBusy
        );
        // Daytime-only outside its window.
        let day = worker("rsmbp", "daytime_only = true");
        assert_eq!(
            view_for(&day, Some(&status(&[], vec![])), &[], (12, 0)).avail,
            Avail::Free
        );
        assert!(matches!(
            view_for(&day, Some(&status(&[], vec![])), &[], (23, 0)).avail,
            Avail::Blocked(_)
        ));
        // Live capabilities veto the config.
        let mut nocap = status(&[], vec![]);
        nocap["capabilities"] = json!({"ios": false, "android": true});
        let vw = view_for(&w, Some(&nocap), &[], noon);
        assert!(!vw.ios && vw.android);
        // Auth failing blocks.
        let mut bad = status(&[], vec![]);
        bad["github_auth"] = json!({"level": "fail"});
        assert!(matches!(
            view_for(&w, Some(&bad), &[], noon).avail,
            Avail::Blocked(_)
        ));
    }

    #[test]
    fn hub_lanes_not_yet_visible_in_status_count_as_busy() {
        let w = worker("m1", "");
        let pending = HubLane {
            worker: "m1".into(),
            kind: "proof".into(),
            state: "assigned".into(),
            ..HubLane::default()
        };
        let vw = view_for(&w, Some(&status(&[], vec![])), &[pending], (12, 0));
        assert_eq!(vw.avail, Avail::ProofBusy);
        assert_eq!(vw.load, 1);
    }

    #[test]
    fn lane_outcome_reads_the_lane_task() {
        let st = status(
            &[],
            vec![
                task("nixer-app-9-ios", 9, "waiting", "success"),
                task("nixer-app-9-android", 9, "failed", "failed"),
                task("nixer-app-9", 9, "running", ""),
                json!({"key": "other-9", "issue": 9, "repo": "other", "role": "worker",
                       "parent": null, "status": "done", "last_outcome": "success"}),
            ],
        );
        let (k, o) = lane_outcome(&st, "nixer-app", 9, Some("ios"));
        assert_eq!(k.as_deref(), Some("nixer-app-9-ios"));
        assert!(matches!(o, LaneOutcome::Passed(_)));
        assert!(matches!(
            lane_outcome(&st, "nixer-app", 9, Some("android")).1,
            LaneOutcome::Failed(_)
        ));
        // The whole-issue lane ignores lane-suffixed tasks.
        assert_eq!(
            lane_outcome(&st, "nixer-app", 9, None),
            (Some("nixer-app-9".into()), LaneOutcome::Pending)
        );
        // Other issue or repo: nothing found yet.
        assert_eq!(
            lane_outcome(&st, "nixer-app", 10, Some("ios")),
            (None, LaneOutcome::Pending)
        );
        assert_eq!(lane_outcome(&st, "nope", 9, Some("ios")).0, None);
        // A stalled outcome on a parked task is a failure; queued/held are pending;
        // an automatic transient retry in flight is still pending.
        let st = status(
            &[],
            vec![
                task("nixer-app-1-ios", 1, "waiting", "stalled"),
                task("nixer-app-2-ios", 2, "queued", ""),
                task("nixer-app-3-ios", 3, "held", ""),
                json!({"key": "nixer-app-4-ios", "issue": 4, "repo": "nixer-app", "role": "worker",
                       "parent": null, "status": "failed", "last_outcome": "failed",
                       "retry_next_at": "2026-11-29T10:00:00Z"}),
                json!({"key": "nixer-app-5-ios", "issue": 5, "repo": "nixer-app", "role": "plan",
                       "parent": null, "status": "failed"}),
            ],
        );
        assert!(matches!(
            lane_outcome(&st, "nixer-app", 1, Some("ios")).1,
            LaneOutcome::Failed(_)
        ));
        for n in [2, 3, 4, 5] {
            assert_eq!(
                lane_outcome(&st, "nixer-app", n, Some("ios")).1,
                LaneOutcome::Pending,
                "{n}"
            );
        }
    }

    #[test]
    fn parse_proof_lane_key_skips_a_numeric_sha_and_reads_round_suffixes() {
        assert_eq!(
            parse_proof_lane_key("mini-347-3ea14be3-ios-r3"),
            Some(ProofLaneKey {
                issue: 347,
                lane: "ios",
                round: 3
            })
        );
        assert_eq!(
            parse_proof_lane_key("m1pro-347-3ea14be3-android-r2"),
            Some(ProofLaneKey {
                issue: 347,
                lane: "android",
                round: 2
            })
        );
        assert_eq!(
            parse_proof_lane_key("nixer-app-11-ios"),
            Some(ProofLaneKey {
                issue: 11,
                lane: "ios",
                round: 1
            })
        );
        // 47835836 is an 8-digit sha, not the issue.
        assert_eq!(
            parse_proof_lane_key("mini-345-47835836-ios"),
            Some(ProofLaneKey {
                issue: 345,
                lane: "ios",
                round: 1
            })
        );
        assert_eq!(
            parse_proof_lane_key("mini-325-13046861-ios"),
            Some(ProofLaneKey {
                issue: 325,
                lane: "ios",
                round: 1
            })
        );
        assert_eq!(parse_proof_lane_key("mini-13a3e6e5-ios"), None);
        assert_eq!(parse_proof_lane_key("nixer-app-9"), None);
        assert_eq!(parse_proof_lane_key("mini-343-ios-postjob-fix"), None);
        let w = worker("m1", "");
        assert_eq!(
            view_for(
                &w,
                Some(&status(&["mini-347-3ea14be3-ios-r3"], vec![])),
                &[],
                (12, 0)
            )
            .avail,
            Avail::ProofBusy
        );
    }

    #[test]
    fn lane_outcome_reads_round_keys_null_issue_and_path_repos() {
        let path = "/Users/tom/atr-repos/nixer-app-atr";
        let st = status(
            &[],
            vec![
                cli_task("mini-347-3ea14be3-ios-r3", path, "waiting", "success"),
                cli_task("mini-347-3ea14be3-ios", path, "failed", "failed"),
                cli_task(
                    "m1pro-347-3ea14be3-android-r2",
                    "nixer-app",
                    "needs_attention",
                    "",
                ),
                cli_task(
                    "m1pro-347-3ea14be3-android",
                    "nixer-app",
                    "failed",
                    "failed",
                ),
                // Newer head is round 1 and is listed first. An older sha's
                // higher round later in the list must not hide it.
                cli_task(
                    "m1pro-343-da465396-android",
                    "NixerTechnologies/nixer-app",
                    "needs_attention",
                    "",
                ),
                cli_task(
                    "m1pro-343-41e16a89-android-r5",
                    "nixer-app",
                    "waiting",
                    "success",
                ),
            ],
        );
        let (k, o) = lane_outcome(&st, "nixer-app", 347, Some("ios"));
        assert_eq!(k.as_deref(), Some("mini-347-3ea14be3-ios-r3"));
        assert!(matches!(o, LaneOutcome::Passed(_)));
        let (k, o) = lane_outcome(&st, "nixer-app", 347, Some("android"));
        assert_eq!(k.as_deref(), Some("m1pro-347-3ea14be3-android-r2"));
        assert!(matches!(o, LaneOutcome::Failed(_)));
        let (k, o) = lane_outcome(&st, "nixer-app", 343, Some("android"));
        assert_eq!(k.as_deref(), Some("m1pro-343-da465396-android"));
        assert!(matches!(o, LaneOutcome::Failed(_)), "{o:?}");
        // Empty repo is accepted when the key parses to this lane.
        let bare = status(
            &[],
            vec![
                json!({"key": "mini-347-3ea14be3-ios-r3", "issue": null, "repo": "",
                        "role": "worker", "parent": null, "status": "waiting",
                        "last_outcome": "success"}),
            ],
        );
        assert_eq!(
            lane_outcome(&bare, "nixer-app", 347, Some("ios"))
                .0
                .as_deref(),
            Some("mini-347-3ea14be3-ios-r3")
        );
        // A different repo's task is not this lane.
        let other = status(
            &[],
            vec![cli_task(
                "mini-347-3ea14be3-ios-r3",
                "other-app",
                "waiting",
                "success",
            )],
        );
        assert_eq!(lane_outcome(&other, "nixer-app", 347, Some("ios")).0, None);
    }

    #[test]
    fn proof_pass_waits_for_both_lanes_and_a_fail_does_not() {
        let ios = HubLane {
            lane: "ios".into(),
            kind: "proof".into(),
            state: "passed".into(),
            ..HubLane::default()
        };
        assert_eq!(verdict(std::slice::from_ref(&ios)), None);
        let android_fail = HubLane {
            lane: "android".into(),
            kind: "proof".into(),
            state: "failed".into(),
            ..HubLane::default()
        };
        assert_eq!(verdict(&[ios.clone(), android_fail]), Some("failed"));
        let android_ok = HubLane {
            lane: "android".into(),
            kind: "proof".into(),
            state: "passed".into(),
            ..HubLane::default()
        };
        assert_eq!(verdict(&[ios, android_ok]), Some("passed"));
        let coding = HubLane {
            lane: String::new(),
            kind: "coding".into(),
            state: "passed".into(),
            ..HubLane::default()
        };
        assert_eq!(verdict(&[coding]), Some("passed"));
    }

    // ---- hub with mocked GitHub, workers, and wake ---------------------

    type Edit = (i64, Vec<String>, Vec<String>);

    #[derive(Default)]
    struct MockGh {
        issues: Mutex<Vec<(String, HubIssue)>>,
        edits: Mutex<Vec<Edit>>,
        comments: Mutex<Vec<String>>,
        fail_edit: Mutex<bool>,
    }

    impl MockGh {
        fn issue(&self, repo: &str, n: i64, labels: &[&str]) {
            self.issues.lock().unwrap().push((
                repo.into(),
                HubIssue {
                    number: n,
                    title: format!("issue {n}"),
                    labels: labels.iter().map(|s| s.to_string()).collect(),
                },
            ));
        }

        fn labels(&self, n: i64) -> Vec<String> {
            let mut l = self
                .issues
                .lock()
                .unwrap()
                .iter()
                .find(|(_, i)| i.number == n)
                .unwrap()
                .1
                .labels
                .clone();
            l.sort();
            l
        }
    }

    impl GhApi for MockGh {
        fn list(&self, repo: &str, label: &str) -> Result<Vec<HubIssue>> {
            Ok(self
                .issues
                .lock()
                .unwrap()
                .iter()
                .filter(|(r, i)| r == repo && i.has(label))
                .map(|(_, i)| i.clone())
                .collect())
        }

        fn edit(&self, repo: &str, n: i64, add: &[String], remove: &[String]) -> Result<()> {
            if *self.fail_edit.lock().unwrap() {
                anyhow::bail!("boom");
            }
            self.edits
                .lock()
                .unwrap()
                .push((n, add.to_vec(), remove.to_vec()));
            for (r, i) in self.issues.lock().unwrap().iter_mut() {
                if r == repo && i.number == n {
                    i.labels.retain(|l| !remove.contains(l));
                    for a in add {
                        if !i.labels.contains(a) {
                            i.labels.push(a.clone());
                        }
                    }
                }
            }
            Ok(())
        }

        fn comment(&self, _: &str, _: i64, body: &str) -> Result<()> {
            self.comments.lock().unwrap().push(body.into());
            Ok(())
        }
    }

    #[derive(Default)]
    struct MockStatus {
        by_worker: Mutex<HashMap<String, Option<Value>>>,
    }

    impl MockStatus {
        fn set(&self, w: &str, v: Option<Value>) {
            self.by_worker.lock().unwrap().insert(w.into(), v);
        }
    }

    impl StatusApi for MockStatus {
        fn fetch(&self, w: &WorkerEntry) -> Result<Value> {
            match self.by_worker.lock().unwrap().get(&w.name) {
                Some(Some(v)) => Ok(v.clone()),
                _ => anyhow::bail!("down"),
            }
        }
    }

    #[derive(Default)]
    struct MockAct {
        retries: Mutex<Vec<String>>,
        wakes: Mutex<Vec<(String, String, bool)>>,
        fail_wake: Mutex<bool>,
    }

    impl Actions for MockAct {
        fn retry_local(&self, key: &str) -> Result<()> {
            self.retries.lock().unwrap().push(key.into());
            Ok(())
        }

        fn wake(&self, agent: &str, message: &str, urgent: bool) -> Result<()> {
            if *self.fail_wake.lock().unwrap() {
                anyhow::bail!("tincan down");
            }
            self.wakes
                .lock()
                .unwrap()
                .push((agent.into(), message.into(), urgent));
            Ok(())
        }

        fn now_hm(&self) -> (u32, u32) {
            (12, 0)
        }
    }

    struct Rig {
        _dir: tempfile::TempDir,
        cfg: Config,
        db: Db,
        gh: MockGh,
        st: MockStatus,
        act: MockAct,
    }

    const REPO: &str = "acme/nixer-app";

    fn rig(hub_extra: &str) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::parse_config_toml(&format!(
            r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "nixer-app"
path = "{p}"
github = "{REPO}"
label = "atr:mini,atr:mini:ios,atr:mini:android"
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
{hub_extra}
[[worker]]
name = "mini"
local = true
[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
runner_lock = true
"#,
            p = dir.path().display()
        ))
        .unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let r = Rig {
            _dir: dir,
            cfg,
            db,
            gh: MockGh::default(),
            st: MockStatus::default(),
            act: MockAct::default(),
        };
        r.st.set("mini", Some(status(&[], vec![])));
        r.st.set("m1", Some(status(&[], vec![])));
        r
    }

    impl Rig {
        fn hub(&self) -> Hub<'_> {
            Hub {
                cfg: &self.cfg,
                db: &self.db,
                env: Env {
                    gh: &self.gh,
                    status: &self.st,
                    act: &self.act,
                },
            }
        }

        fn lanes(&self, n: i64) -> Vec<HubLane> {
            self.db.hub_lanes_for(REPO, n).unwrap()
        }
    }

    #[test]
    fn claim_splits_a_proof_issue_in_one_edit_and_is_idempotent() {
        let r = rig("audit_comment = true");
        r.gh.issue(REPO, 7, &["atr:go", "bug"]);
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        // One edit: both lane labels added, the intake label removed.
        let edits = r.gh.edits.lock().unwrap().clone();
        assert_eq!(edits.len(), 1);
        assert_eq!(
            edits[0].1,
            vec!["atr:mini:ios".to_string(), "atr:m1:android".to_string()]
        );
        assert_eq!(edits[0].2, vec!["atr:go".to_string()]);
        assert_eq!(
            r.gh.labels(7),
            vec!["atr:m1:android", "atr:mini:ios", "bug"]
        );
        let lanes = r.lanes(7);
        assert_eq!(lanes.len(), 2);
        assert!(lanes
            .iter()
            .all(|l| l.state == "assigned" && l.intake == "atr:go"));
        assert_eq!(r.gh.comments.lock().unwrap().len(), 1);
        assert!(r.gh.comments.lock().unwrap()[0].starts_with("atr-hub: assigned"));
        // Re-poll: intake is gone, nothing happens (no second edit, no rows changed).
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert_eq!(r.gh.edits.lock().unwrap().len(), 1);
        assert_eq!(r.lanes(7), lanes);
    }

    #[test]
    fn half_applied_claim_is_assigned_again_without_two_worker_labels() {
        let r = rig("");
        // The earlier edit added m1's lane but the intake label is still there.
        r.gh.issue(REPO, 8, &["atr:go", "atr:m1:ios", "atr:m1:android"]);
        // Mini is busy now, so the second decision differs: both lanes to m1... make
        // mini blocked so the stale labels stay valid, then check removal rules.
        r.st.set("mini", None);
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        assert_eq!(r.gh.labels(8), vec!["atr:m1:android", "atr:m1:ios"]);
        // Now flip: a stale label of another worker is removed in the same edit.
        r.gh.issue(REPO, 9, &["atr:go", "atr:mini"]);
        r.st.set("mini", Some(status(&[], vec![])));
        r.st.set("m1", None);
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        let labels = r.gh.labels(9);
        assert!(!labels.contains(&"atr:mini".to_string()), "{labels:?}");
        assert!(!labels.contains(&"atr:go".to_string()));
        assert!(labels.contains(&"atr:mini:ios".to_string()));
    }

    #[test]
    fn claim_adds_the_class_label_in_the_same_edit_and_stays_idempotent() {
        let r = rig("proof_class_label = \"atr:test\"\ncoding_class_label = \"atr:code-class\"\n");
        r.gh.issue(REPO, 7, &["atr:go", "bug"]);
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        let edits = r.gh.edits.lock().unwrap().clone();
        assert_eq!(edits.len(), 1, "still one edit per claim");
        assert_eq!(
            edits[0].1,
            vec![
                "atr:mini:ios".to_string(),
                "atr:m1:android".to_string(),
                "atr:test".to_string()
            ]
        );
        assert_eq!(edits[0].2, vec!["atr:go".to_string()]);
        assert!(r.gh.labels(7).contains(&"atr:test".to_string()));
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert_eq!(r.gh.edits.lock().unwrap().len(), 1);
        // Free the workers the first claim just took. atr:test is not an
        // intake label here, so the finished issue is not listed again.
        r.db.hub_replace_issue(REPO, 7, &[]).unwrap();

        // The intake label plus a different class label is two class labels:
        // not claimed, one comment, labels unchanged.
        r.gh.issue(REPO, 8, &["atr:go", "atr:test"]);
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert_eq!(r.gh.edits.lock().unwrap().len(), 1);
        assert_eq!(
            r.gh.comments.lock().unwrap().as_slice(),
            ["atr hub: more than one class label (atr:go, atr:test); keep exactly one"]
        );
        assert_eq!(r.gh.labels(8), vec!["atr:go", "atr:test"]);

        // Coding intake adds the coding class label, not the proof one.
        r.gh.issue(REPO, 3, &["atr:code"]);
        r.st.set("m1", Some(status(&["nixer-app-1-android"], vec![])));
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        let labels = r.gh.labels(3);
        assert!(labels.contains(&"atr:code-class".to_string()), "{labels:?}");
        assert!(!labels.contains(&"atr:test".to_string()), "{labels:?}");
        assert!(labels.contains(&"atr:mini".to_string()), "{labels:?}");
    }

    #[test]
    fn coding_label_goes_whole_to_one_worker_with_a_plain_label() {
        let r = rig("");
        r.gh.issue(REPO, 3, &["atr:code"]);
        // m1 is running a proof: coding must go to mini.
        r.st.set("m1", Some(status(&["nixer-app-1-android"], vec![])));
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        assert_eq!(r.gh.labels(3), vec!["atr:mini"]);
        let lanes = r.lanes(3);
        assert_eq!(lanes.len(), 1);
        assert_eq!(
            (lanes[0].lane.as_str(), lanes[0].kind.as_str()),
            ("", "coding")
        );
    }

    #[test]
    fn nothing_free_leaves_the_intake_label_for_the_next_poll() {
        let r = rig("");
        r.gh.issue(REPO, 4, &["atr:go"]);
        r.st.set("mini", None);
        r.st.set("m1", None);
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert_eq!(r.gh.labels(4), vec!["atr:go"]);
        assert!(r.lanes(4).is_empty());
        assert!(r.gh.edits.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_edit_drops_the_rows_and_keeps_the_intake_label() {
        let r = rig("");
        r.gh.issue(REPO, 5, &["atr:go"]);
        *r.gh.fail_edit.lock().unwrap() = true;
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert!(r.lanes(5).is_empty());
        assert_eq!(r.gh.labels(5), vec!["atr:go"]);
        *r.gh.fail_edit.lock().unwrap() = false;
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
    }

    #[test]
    fn a_proof_in_flight_makes_that_worker_busy_for_the_next_issue() {
        let r = rig("");
        r.gh.issue(REPO, 1, &["atr:go"]);
        r.gh.issue(REPO, 2, &["atr:code"]);
        // Issue 1 takes both workers (split); the coding issue waits, even
        // though /status still shows both workers idle.
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        assert_eq!(r.lanes(1).len(), 2);
        assert!(r.lanes(2).is_empty());
        assert_eq!(r.gh.labels(2), vec!["atr:code"]);
    }

    fn two_lane_issue(r: &Rig, n: i64) {
        r.gh.issue(REPO, n, &["atr:go"]);
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
    }

    #[test]
    fn local_failure_is_retried_once_then_finally_failed_with_one_wake() {
        let r = rig("");
        two_lane_issue(&r, 11);
        // ios on mini (local), android on m1 (remote).
        let l = r.lanes(11);
        assert_eq!(
            (l[0].lane.as_str(), l[0].worker.as_str()),
            ("android", "m1")
        );
        assert_eq!((l[1].lane.as_str(), l[1].worker.as_str()), ("ios", "mini"));
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![task("nixer-app-11-ios", 11, "failed", "failed")],
            )),
        );
        r.st.set(
            "m1",
            Some(status(
                &["nixer-app-11-android"],
                vec![task("nixer-app-11-android", 11, "running", "")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert_eq!(*r.act.retries.lock().unwrap(), vec!["nixer-app-11-ios"]);
        let ios = &r.lanes(11)[1];
        assert_eq!((ios.state.as_str(), ios.tries), ("assigned", 1));
        assert!(r.act.wakes.lock().unwrap().is_empty(), "no wake mid-retry");
        // Fails again: final.
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.act.retries.lock().unwrap().len(), 1, "retried only once");
        assert_eq!(r.lanes(11)[1].state, "failed");
        let wakes = r.act.wakes.lock().unwrap().clone();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].0, "nixer");
        assert!(wakes[0].2, "failure wake is urgent");
        assert!(
            wakes[0].1.contains("acme/nixer-app#11 failed"),
            "{}",
            wakes[0].1
        );
        assert!(wakes[0]
            .1
            .contains("https://github.com/acme/nixer-app/issues/11"));
        assert!(wakes[0].1.contains("ios: mini failed"), "{}", wakes[0].1);
        // The other lane finishing later does not ping again.
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![task("nixer-app-11-android", 11, "waiting", "success")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    }

    #[test]
    fn remote_failure_moves_the_lane_once_then_finally_fails() {
        let r = rig("");
        two_lane_issue(&r, 12);
        // android is on m1. It fails; mini is free, so the lane moves.
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![task(
                    "nixer-app-12-android",
                    12,
                    "needs_attention",
                    "failed",
                )],
            )),
        );
        r.st.set(
            "mini",
            Some(status(
                &["nixer-app-12-ios"],
                vec![task("nixer-app-12-ios", 12, "running", "")],
            )),
        );
        // Mini is running its own lane (proof busy), so no healthy worker to move
        // to: final fail, no retry elsewhere.
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.lanes(12)[0].state, "failed");
        assert!(
            r.act.retries.lock().unwrap().is_empty(),
            "never retry a remote in-process"
        );

        // Fresh issue where mini is idle: the lane moves.
        let r = rig("");
        two_lane_issue(&r, 13);
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![task("nixer-app-13-android", 13, "failed", "failed")],
            )),
        );
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![task("nixer-app-13-ios", 13, "waiting", "success")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        let android = r
            .lanes(13)
            .into_iter()
            .find(|l| l.lane == "android")
            .unwrap();
        assert_eq!(
            (
                android.worker.as_str(),
                android.label.as_str(),
                android.tries,
                android.state.as_str()
            ),
            ("mini", "atr:mini:android", 1, "assigned")
        );
        assert!(r.gh.labels(13).contains(&"atr:mini:android".to_string()));
        assert!(!r.gh.labels(13).contains(&"atr:m1:android".to_string()));
        assert!(
            r.act.wakes.lock().unwrap().is_empty(),
            "no wake after a move"
        );
        // The moved lane fails too: final, one wake.
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![
                    task("nixer-app-13-ios", 13, "waiting", "success"),
                    task("nixer-app-13-android", 13, "failed", "failed"),
                ],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert_eq!(
            r.lanes(13)
                .into_iter()
                .find(|l| l.lane == "android")
                .unwrap()
                .state,
            "failed"
        );
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
        assert!(r.act.wakes.lock().unwrap()[0]
            .1
            .contains("failed after retry/move"));
    }

    #[test]
    fn all_lanes_passed_wakes_once_and_a_restart_never_repeats_it() {
        let r = rig("");
        two_lane_issue(&r, 14);
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![task("nixer-app-14-ios", 14, "waiting", "success")],
            )),
        );
        // android still pending: no wake yet.
        r.hub().outcome_tick().unwrap();
        assert!(r.act.wakes.lock().unwrap().is_empty());
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![task("nixer-app-14-android", 14, "done", "success")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        let wakes = r.act.wakes.lock().unwrap().clone();
        assert_eq!(wakes.len(), 1);
        assert!(wakes[0].1.contains("#14 passed"), "{}", wakes[0].1);
        assert!(!wakes[0].2, "a pass is not urgent");
        // "Restart": a brand-new Hub over the same DB.
        r.hub().outcome_tick().unwrap();
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
        assert_eq!(r.db.hub_wake(REPO, 14).unwrap().unwrap().0, "sent");
    }

    #[test]
    fn observed_needs_attention_wakes_once_without_retry_or_github_edit() {
        let r = rig("");
        // No claim. Same shapes as the #347 lanes: null issue, round suffix,
        // path repo on the mini and short name on the remote worker.
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![
                    cli_task(
                        "mini-347-3ea14be3-ios-r3",
                        "/tmp/nixer-app-atr",
                        "waiting",
                        "success",
                    ),
                    cli_task(
                        "mini-347-3ea14be3-ios",
                        "/tmp/nixer-app-atr",
                        "failed",
                        "failed",
                    ),
                ],
            )),
        );
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![
                    cli_task(
                        "m1pro-347-3ea14be3-android-r2",
                        "nixer-app",
                        "needs_attention",
                        "",
                    ),
                    cli_task(
                        "m1pro-347-3ea14be3-android",
                        "nixer-app",
                        "failed",
                        "failed",
                    ),
                ],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert!(
            r.gh.edits.lock().unwrap().is_empty(),
            "adopting a lane must not edit GitHub"
        );
        assert!(
            r.act.retries.lock().unwrap().is_empty(),
            "an observed lane is not retried"
        );
        let wakes = r.act.wakes.lock().unwrap().clone();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].0, "nixer");
        assert!(wakes[0].2, "needs_attention wake is urgent");
        assert!(
            wakes[0].1.contains("acme/nixer-app#347 failed"),
            "{}",
            wakes[0].1
        );
        assert!(
            wakes[0].1.contains("m1pro-347-3ea14be3-android-r2"),
            "{}",
            wakes[0].1
        );
        assert!(
            wakes[0].1.contains("mini-347-3ea14be3-ios-r3"),
            "{}",
            wakes[0].1
        );
        let lanes = r.lanes(347);
        assert_eq!(lanes.len(), 2);
        let android = lanes.iter().find(|l| l.lane == "android").unwrap();
        let ios = lanes.iter().find(|l| l.lane == "ios").unwrap();
        assert_eq!(android.state, "failed");
        assert_eq!(android.tries, 1, "round 2 is already a retry");
        assert!(
            android.detail.starts_with("observed:"),
            "{}",
            android.detail
        );
        assert_eq!(ios.state, "passed");
        assert_eq!(ios.worker, "mini");
        assert_eq!(android.worker, "m1");
        // Restart does not ping again.
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);

        // A later claim whose GitHub edit fails must not forget that wake.
        r.gh.issue(REPO, 347, &["atr:go"]);
        *r.gh.fail_edit.lock().unwrap() = true;
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert!(r.gh.edits.lock().unwrap().is_empty());
        assert_eq!(r.db.hub_wake(REPO, 347).unwrap().unwrap().0, "sent");
        assert_eq!(r.lanes(347).len(), 2);
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    }

    #[test]
    fn observed_round_one_needs_attention_does_not_retry_locally() {
        let r = rig("");
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![cli_task(
                    "mini-345-47835836-ios",
                    "nixer-app",
                    "needs_attention",
                    "",
                )],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert!(r.act.retries.lock().unwrap().is_empty());
        assert!(r.gh.edits.lock().unwrap().is_empty());
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
        assert!(r.lanes(47835836).is_empty(), "numeric sha is not the issue");
        assert_eq!(r.lanes(345).len(), 1);
        assert_eq!(r.lanes(345)[0].state, "failed");
        assert_eq!(r.lanes(345)[0].tries, 0);
    }

    #[test]
    fn a_single_observed_success_does_not_wake_until_both_lanes_pass() {
        let r = rig("");
        // In flight first, so the lane is adopted without an `updated` field.
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![cli_task("mini-20-aabbccd-ios", "nixer-app", "running", "")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert!(r.act.wakes.lock().unwrap().is_empty());
        assert_eq!(r.lanes(20)[0].state, "assigned");
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![cli_task(
                    "mini-20-aabbccd-ios",
                    "nixer-app",
                    "waiting",
                    "success",
                )],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert!(
            r.act.wakes.lock().unwrap().is_empty(),
            "one passed proof lane does not wake"
        );
        assert_eq!(r.lanes(20)[0].state, "passed");
        // Android still running: still no wake.
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![cli_task(
                    "m1pro-20-aabbccd-android",
                    "nixer-app",
                    "running",
                    "",
                )],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert!(r.act.wakes.lock().unwrap().is_empty());
        assert_eq!(r.lanes(20).len(), 2);
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![cli_task(
                    "m1pro-20-aabbccd-android",
                    "nixer-app",
                    "done",
                    "success",
                )],
            )),
        );
        r.hub().outcome_tick().unwrap();
        let wakes = r.act.wakes.lock().unwrap().clone();
        assert_eq!(wakes.len(), 1);
        assert!(!wakes[0].2, "a pass is not urgent");
        assert!(wakes[0].1.contains("#20 passed"), "{}", wakes[0].1);
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    }

    #[test]
    fn old_parked_tasks_are_not_adopted_but_a_fresh_fail_is() {
        let r = rig("");
        let mut old = cli_task("mini-333-2f906b8e-ios", "nixer-app", "waiting", "success");
        old["updated"] = json!("2020-01-01T00:00:00Z");
        let mut old_and = cli_task(
            "m1pro-333-2f906b8e-android-r2",
            "nixer-app",
            "waiting",
            "success",
        );
        old_and["updated"] = json!("2020-01-01T00:00:00Z");
        r.st.set("mini", Some(status(&[], vec![old])));
        r.st.set("m1", Some(status(&[], vec![old_and])));
        r.hub().outcome_tick().unwrap();
        assert!(r.lanes(333).is_empty(), "history must not wake");
        assert!(r.act.wakes.lock().unwrap().is_empty());

        let mut fresh = cli_task("mini-21-aabbccd-ios", "nixer-app", "failed", "failed");
        fresh["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
        let mut fresh_and = cli_task("m1pro-21-aabbccd-android", "nixer-app", "running", "");
        fresh_and["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
        r.st.set("mini", Some(status(&[], vec![fresh])));
        r.st.set("m1", Some(status(&[], vec![fresh_and])));
        r.hub().outcome_tick().unwrap();
        assert_eq!(
            r.act.wakes.lock().unwrap().len(),
            1,
            "a fresh fail wakes at once"
        );
        assert!(r.act.wakes.lock().unwrap()[0].2);
        assert_eq!(
            r.lanes(21).iter().find(|l| l.lane == "ios").unwrap().state,
            "failed"
        );
        assert!(r.gh.edits.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_wake_is_retried_a_bounded_number_of_times() {
        let r = rig("");
        r.gh.issue(REPO, 15, &["atr:code"]);
        r.hub().intake_tick().unwrap();
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![task("nixer-app-15", 15, "waiting", "success")],
            )),
        );
        *r.act.fail_wake.lock().unwrap() = true;
        for _ in 0..5 {
            r.hub().outcome_tick().unwrap();
        }
        assert_eq!(
            r.db.hub_wake(REPO, 15).unwrap(),
            Some(("gave_up".to_string(), WAKE_ATTEMPTS))
        );
        // Recovered tincan does not resurrect a given-up wake.
        *r.act.fail_wake.lock().unwrap() = false;
        r.hub().outcome_tick().unwrap();
        assert!(r.act.wakes.lock().unwrap().is_empty());
    }

    #[test]
    fn unreachable_worker_fails_a_lane_after_the_miss_limit() {
        let r = rig("");
        two_lane_issue(&r, 16);
        r.st.set("m1", None);
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![task("nixer-app-16-ios", 16, "running", "")],
            )),
        );
        for _ in 0..(MISS_LIMIT - 1) {
            r.hub().outcome_tick().unwrap();
        }
        let a = |r: &Rig| {
            r.lanes(16)
                .into_iter()
                .find(|l| l.lane == "android")
                .unwrap()
        };
        assert_eq!(
            (a(&r).state.as_str(), a(&r).misses),
            ("assigned", MISS_LIMIT - 1)
        );
        // Third miss: m1 is unreachable and mini is busy running ios: final fail.
        r.hub().outcome_tick().unwrap();
        assert_eq!(a(&r).state, "failed");
        assert!(a(&r).detail.contains("unreachable"));
    }

    #[test]
    fn retry_once_false_fails_immediately() {
        let r = rig("retry_once = false");
        two_lane_issue(&r, 17);
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![task("nixer-app-17-ios", 17, "failed", "failed")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert!(r.act.retries.lock().unwrap().is_empty());
        assert_eq!(r.lanes(17)[1].state, "failed");
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_new_claim_after_a_finished_cycle_starts_clean() {
        let r = rig("");
        r.gh.issue(REPO, 18, &["atr:code"]);
        r.hub().intake_tick().unwrap();
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![task("nixer-app-18", 18, "done", "success")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
        // Nixer labels it again: new cycle, new wake allowed.
        r.gh.issues
            .lock()
            .unwrap()
            .iter_mut()
            .for_each(|(_, i)| i.labels.push("atr:code".into()));
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        assert_eq!(r.lanes(18)[0].state, "assigned");
        assert!(r.db.hub_wake(REPO, 18).unwrap().is_none());
    }

    fn with_live_classes(r: &mut Rig) {
        r.cfg.hub.intake_labels = vec!["atr:go".into(), "atr:test".into(), "atr:code".into()];
        r.cfg.hub.proof_labels = vec!["atr:go".into(), "atr:test".into()];
        r.cfg.hub.coding_labels = vec!["atr:code".into()];
        r.cfg.hub.proof_class_label = "atr:test".into();
        r.cfg.hub.coding_class_label = "atr:code".into();
    }

    fn pass_proof(r: &Rig, n: i64) {
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![task(&format!("nixer-app-{n}-ios"), n, "waiting", "success")],
            )),
        );
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![task(
                    &format!("nixer-app-{n}-android"),
                    n,
                    "done",
                    "success",
                )],
            )),
        );
        r.hub().outcome_tick().unwrap();
    }

    #[test]
    fn class_label_survives_claim_and_is_removed_when_the_cycle_ends() {
        let mut r = rig("");
        with_live_classes(&mut r);

        // Intake atr:go (proof): drop atr:go, add atr:test, one edit.
        r.gh.issue(REPO, 21, &["atr:go"]);
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        let edits = r.gh.edits.lock().unwrap().clone();
        assert_eq!(edits.len(), 1);
        assert!(
            edits[0].1.iter().any(|l| l == "atr:test"),
            "{:?}",
            edits[0].1
        );
        assert_eq!(edits[0].2, vec!["atr:go".to_string()]);
        assert!(r.gh.labels(21).contains(&"atr:test".to_string()));
        assert!(!r.gh.labels(21).contains(&"atr:go".to_string()));
        // Next tick still sees atr:test, but the cycle is open: no second claim.
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert_eq!(r.gh.edits.lock().unwrap().len(), 1);
        assert_eq!(r.lanes(21).len(), 2);
        assert!(r.act.wakes.lock().unwrap().is_empty());

        pass_proof(&r, 21);
        let edits = r.gh.edits.lock().unwrap().clone();
        assert_eq!(edits.len(), 2, "end of cycle is one more edit");
        assert!(edits[1].1.is_empty(), "{:?}", edits[1]);
        assert_eq!(edits[1].2, vec!["atr:test".to_string()]);
        assert!(!r.gh.labels(21).contains(&"atr:test".to_string()));
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
        // A second outcome does not edit or wake again.
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.gh.edits.lock().unwrap().len(), 2);
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1);

        // Re-label after the end starts a new cycle.
        r.gh.issues
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|(_, i)| i.number == 21)
            .for_each(|(_, i)| i.labels.push("atr:test".into()));
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        assert_eq!(r.lanes(21)[0].state, "assigned");
        assert!(r.db.hub_wake(REPO, 21).unwrap().is_none());
        // This issue is done. Drop its intake label and lanes so the next
        // issue is the one that gets claimed (the label would start another
        // cycle the moment the rows are gone).
        r.gh.issues.lock().unwrap().iter_mut().for_each(|(_, i)| {
            if i.number == 21 {
                i.labels.clear();
            }
        });
        r.db.hub_replace_issue(REPO, 21, &[]).unwrap();

        // Intake that already is the class label stays on the claim edit.
        r.gh.issue(REPO, 22, &["atr:test", "bug"]);
        let before = r.gh.edits.lock().unwrap().len();
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        let edits = r.gh.edits.lock().unwrap().clone();
        assert_eq!(edits.len(), before + 1);
        assert_eq!(edits[before].0, 22);
        assert!(
            !edits[before].2.iter().any(|l| l == "atr:test"),
            "class label kept: {:?}",
            edits[before]
        );
        assert!(r.gh.labels(22).contains(&"atr:test".to_string()));
        assert!(r.gh.labels(22).contains(&"bug".to_string()));
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert_eq!(r.gh.edits.lock().unwrap().len(), before + 1);
        r.gh.issues.lock().unwrap().iter_mut().for_each(|(_, i)| {
            if i.number == 22 {
                i.labels.clear();
            }
        });
        r.db.hub_replace_issue(REPO, 22, &[]).unwrap();

        // Coding intake atr:code is kept the same way.
        r.gh.issue(REPO, 23, &["atr:code"]);
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        assert!(r.gh.labels(23).contains(&"atr:code".to_string()));
        assert!(r.gh.labels(23).contains(&"atr:mini".to_string()));
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        r.st.set(
            "mini",
            Some(status(
                &[],
                vec![task("nixer-app-23", 23, "done", "success")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        assert!(!r.gh.labels(23).contains(&"atr:code".to_string()));
        r.gh.issues
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|(_, i)| i.number == 23)
            .for_each(|(_, i)| i.labels.push("atr:code".into()));
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        assert_eq!(r.lanes(23)[0].state, "assigned");
    }

    #[test]
    fn more_than_one_class_label_is_not_claimed_and_commented_once() {
        let mut r = rig("");
        with_live_classes(&mut r);
        r.gh.issue(REPO, 30, &["atr:code", "atr:test", "bug"]);
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert!(r.gh.edits.lock().unwrap().is_empty());
        assert!(r.lanes(30).is_empty());
        assert!(r.act.wakes.lock().unwrap().is_empty());
        let comments = r.gh.comments.lock().unwrap().clone();
        assert_eq!(
            comments,
            vec!["atr hub: more than one class label (atr:code, atr:test); keep exactly one"]
        );
        assert_eq!(r.gh.labels(30), vec!["atr:code", "atr:test", "bug"]);
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert_eq!(r.gh.comments.lock().unwrap().len(), 1);

        // A provider list on a non-intake label counts too.
        r.cfg.labels.insert(
            "extra".into(),
            crate::config::LabelPolicy {
                providers: Some(vec!["claude".into()]),
                ..crate::config::LabelPolicy::default()
            },
        );
        r.gh.issue(REPO, 31, &["atr:go", "extra"]);
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert!(r
            .gh
            .comments
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("atr:go, extra")));
        assert_eq!(r.gh.labels(31), vec!["atr:go", "extra"]);
        assert!(r.act.wakes.lock().unwrap().is_empty());
    }

    #[test]
    fn hub_off_or_no_workers_does_nothing() {
        let mut r = rig("");
        r.gh.issue(REPO, 19, &["atr:go"]);
        r.cfg.workers.clear();
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
        assert!(r.gh.edits.lock().unwrap().is_empty());
    }

    #[test]
    fn lane_outcome_since_ignores_stale_prior_cycle_task() {
        let st = serde_json::json!({
            "tasks": [{
                "key": "nixer-app-19-ios",
                "repo": "nixer-app",
                "issue": 19,
                "role": "worker",
                "status": "done",
                "last_outcome": "success",
                "updated": "2026-11-30T10:00:00Z"
            }]
        });
        let (_, old_res) = lane_outcome_since(
            &st,
            "nixer-app",
            19,
            Some("ios"),
            Some("2026-11-30T12:00:00Z"),
        );
        assert_eq!(old_res, LaneOutcome::Pending);
        let (_, new_res) = lane_outcome_since(
            &st,
            "nixer-app",
            19,
            Some("ios"),
            Some("2026-11-30T09:00:00Z"),
        );
        assert!(matches!(new_res, LaneOutcome::Passed(_)));
    }
}
