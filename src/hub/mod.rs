//! Hub mode: one atr assigns labelled GitHub issues to atr workers. No LLM.
//!
//! The decision logic is pure (`decide`, `view_for`, `lane_outcome`) and the
//! I/O sits behind three small traits (`GhApi`, `StatusApi`, `Actions`), so the
//! tests run with no network. See `docs/HUB.md`.
//!
//! The crate root re-exports `chat`, `cmd`, `command`, `config`, `report`,
//! `task` and `watch` under their old names (`hub_chat`, `hub_cmd`, ...), so
//! existing paths still work (#557 family grouping).

use crate::util::ResultLogExt;
mod baseline;
pub(crate) mod chat;
pub mod cmd;
pub(crate) mod command;
pub(crate) mod config;
pub mod dash;
pub mod history;
mod io;
pub mod placement;
mod policy;
pub mod pr_watch;
pub(crate) mod quota_trend;
pub mod report;
mod review_wake;
pub mod router;
pub(crate) mod statuses;
pub(crate) mod task;
pub(crate) mod watch;

#[cfg(test)]
mod tests;

pub use baseline::import_history;
pub use io::{fetch_worker, http_status, RealActions, RealGh, RealStatus};
pub(crate) use policy::is_proof_key;
pub use policy::{
    cycle_age, decide, is_fail_outcome, lane_outcome, lane_outcome_any, lane_outcome_kind,
    lane_outcome_since, parse_proof_lane_key, pick_other, proof_lane_sha_token, verdict, view_for,
    view_for_at, wake_message, watch_gap, Avail, Decision, LaneGap, LaneOutcome, Pick,
    ProofLaneKey, WorkerView, NOTHING_DELIVERED,
};
use policy::{
    issue_should_seed, lane_name, observed_terminal_fail, repo_names_match, status_repo_names,
    updated_is_fresh, ObservedTask,
};

use crate::config::Config;
use crate::db::{Db, HubLane};
use crate::hub_config::{IntakeKind, WorkerEntry};
use crate::slots::SlotNeed;
use anyhow::{Context, Result};
use placement::WaitSay;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Consecutive unreachable status polls before a lane counts as failed.
pub const MISS_LIMIT: i64 = 3;
/// End-wake send attempts before the hub gives up (and records it).
pub const WAKE_ATTEMPTS: i64 = 3;
/// Shortest gap between two outcome passes started by a worker's pushed
/// report (`POST /hub/report`), however many reports arrive.
const PUSH_MIN_GAP: Duration = Duration::from_secs(2);
/// Statuses that still owe a wake when `/status` has no `updated` field.
/// `failed` and parked `waiting`/`done` tasks stay in `/status` forever, so
/// they are not backfilled unless `updated` is recent. See `adopt_observed`.
pub(super) const OBSERVED_LIVE: [&str; 4] = ["needs_attention", "running", "queued", "held"];
/// How long a worker-reported `updated` still counts as a finish or fail
/// the hub might have missed while the task was in flight.
pub(super) const OBSERVED_FRESH_HOURS: i64 = 24;
/// How long a "GitHub has this issue merged or closed" answer keeps a
/// leftover worker task from being looked up again. A reopened issue is
/// noticed after this at the latest.
pub(super) const CLOSED_RECHECK_MINS: i64 = 10;
/// `hub_notes` kind of that answer.
const NOTE_GH_CLOSED: &str = "gh_closed";
/// `hub_notes` kind: what GitHub last said (`open`, `merged`, `closed`)
/// about the pull request, else the issue, of a worker task that ended
/// needs_attention in the last day. The dashboard does not count a merged
/// or closed one as stuck. Asked at most once per [`CLOSED_RECHECK_MINS`].
pub(crate) const NOTE_ATTENTION_GH: &str = "attention_gh";

/// What GitHub says about one issue or pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhState {
    Open,
    Closed,
    Merged,
}

impl GhState {
    /// The one word used in events and logs.
    pub fn word(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HubIssue {
    pub number: i64,
    pub title: String,
    pub labels: Vec<String>,
    /// Head commit SHA for pull requests; empty for plain issues.
    pub head_sha: String,
    /// GitHub login of a pull request's author; empty for plain issues
    /// (#356: the review end-wake goes to that author's agent).
    pub author: String,
}

impl HubIssue {
    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l.eq_ignore_ascii_case(label))
    }
}

pub trait GhApi {
    /// Open issues of `repo` (`owner/name`) that carry `label`.
    fn list(&self, repo: &str, label: &str) -> Result<Vec<HubIssue>>;
    /// Current labels and (for PRs) head commit SHA for one open issue/PR.
    /// Returns `Ok(None)` if closed/merged or unavailable.
    fn inspect(&self, _repo: &str, _issue: i64) -> Result<Option<HubIssue>> {
        Ok(None)
    }
    /// Whether one issue/PR is open, closed or merged. `Err` when GitHub did
    /// not answer: the caller must not read that as closed.
    fn state(&self, repo: &str, issue: i64) -> Result<GhState>;
    /// One edit: add and remove labels together.
    fn edit(&self, repo: &str, issue: i64, add: &[String], remove: &[String]) -> Result<()>;
    fn comment(&self, repo: &str, issue: i64, body: &str) -> Result<()>;
    /// Every label defined in `repo` (`gh label list`). `Err` when it could
    /// not be read: the hub then tries its edits as before (#369).
    fn labels(&self, _repo: &str) -> Result<Vec<String>> {
        anyhow::bail!("label list not available")
    }
    /// One commit status on `sha` (#356): `state` is `pending`, `success`,
    /// `failure` or `error`. Information only; never a required check.
    fn set_status(
        &self,
        repo: &str,
        sha: &str,
        context: &str,
        state: &str,
        description: &str,
    ) -> Result<()>;
    /// Open pull requests of `repo` for per-PR watch (#511).
    fn list_open_prs(&self, _repo: &str) -> Result<Vec<pr_watch::PrListItem>> {
        Ok(Vec::new())
    }
    /// Full per-PR watch snapshot in one GraphQL call (#511).
    fn view_pr_watch(&self, _repo: &str, _number: i64) -> Result<Option<pr_watch::PrSnapshot>> {
        Ok(None)
    }
    /// Open issues of `repo` for quiet-ping tracking (#511).
    fn list_open_issues_for_quiet(&self, _repo: &str) -> Result<Vec<pr_watch::OpenIssueSnapshot>> {
        Ok(Vec::new())
    }
}

/// GitHub answers one [`Hub`] value has already read. A `Hub` is built for
/// one tick, so however many steps ask (adopt, the open-cycle sweep, retry
/// or move, expiry, the end-wake), an issue costs one `gh` call per tick.
/// `None` is "GitHub did not answer", kept too so a failing `gh` is not run
/// again and again inside the tick. A repo's label list is read at most once
/// a tick too (`None`: it could not be read), and a missing worker label is
/// logged once a tick.
#[derive(Debug, Default)]
pub struct GhSeen {
    states: std::cell::RefCell<HashMap<(String, i64), Option<GhState>>>,
    labels: std::cell::RefCell<HashMap<String, Option<Vec<String>>>>,
    missing_logged: std::cell::RefCell<std::collections::HashSet<(String, String)>>,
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
    /// The time now, for a worker's own `timezone` and `weekends = false`.
    fn now(&self) -> jiff::Timestamp {
        jiff::Timestamp::now()
    }
    /// Stop a task on this (the hub's own) worker for `/drain --cancel`.
    /// True when nothing is left to do.
    fn cancel_local(&self, key: &str) -> bool;
    /// Queue a same-branch coding fix task on `worker` (#511). Returns the task key.
    fn queue_branch_fix(
        &self,
        _worker: &WorkerEntry,
        _req: &crate::hub_task::WorkerTaskRequest,
    ) -> Result<String> {
        anyhow::bail!("queue_branch_fix not configured")
    }
    /// Send a PR-watch sent-back or quiet ping to the repo owner via the `#424` route (#511).
    fn notify_owner(&self, _id: &str, owner: &str, message: &str, urgent: bool) -> Result<()> {
        self.wake(owner, message, urgent)
    }
}

pub struct Env<'a> {
    pub gh: &'a dyn GhApi,
    pub status: &'a dyn StatusApi,
    pub act: &'a dyn Actions,
}

// ------------------------------------------------------------------ hub

pub struct Hub<'a> {
    pub cfg: &'a Config,
    pub db: &'a Db,
    pub env: Env<'a>,
    pub memo: &'a placement::Memo,
    pub router_memo: &'a router::Memo,
    /// Start every tick with `GhSeen::default()`.
    pub gh_seen: GhSeen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailKind {
    TaskOrWorker,
    AckTimeout,
    ReassignRequested,
}

/// The reason the wait memo keeps for an issue whose cycle is still open.
const CYCLE_OPEN: &str = "cycle still open";

/// How long a wait has held, in whole minutes, for a reminder line.
fn waited(d: Duration) -> String {
    crate::duration::format_duration(Duration::from_secs(d.as_secs() / 60 * 60))
}

/// `hub_notes` kind: the side (`review` or `other`) of a superseded cycle
/// whose restart had to wait; the next claim takes that side first (#356).
const NOTE_RESTART_SIDE: &str = "restart_side";

/// `hub_notes` kind: a review lane's run that was still going when its cycle
/// was superseded. Review task keys carry no SHA, so that run would close the
/// new cycle with a review of the old head (#356). Sig `label|worker` until the
/// run ends, then `label|worker|<finished_at>`: only a later run counts.
const NOTE_REVIEW_STALE: &str = "review_stale";

fn stale_review_id(label: &str, worker: &str) -> String {
    format!("{label}|{worker}")
}

/// Every name a worker's `/status` may use for this lane's repo: the hub's
/// `[[repo]] name`, the GitHub slug, and the worker's own name for that slug.
fn lane_repo_names(st: &serde_json::Value, lane: &HubLane, repo_name: String) -> Vec<String> {
    let mut names: Vec<String> = vec![repo_name, lane.repo.clone()];
    names.extend(status_repo_names(st, &lane.repo));
    names
}

/// The lanes are a review cycle (#356).
fn is_review_cycle(lanes: &[HubLane]) -> bool {
    lanes.iter().any(|l| l.kind == "review")
}

fn short_sha(sha: &str) -> &str {
    let s = sha.trim();
    &s[..s.len().min(7)]
}

type WakeRecord = (String, String, i64);
type Statuses = HashMap<String, Option<Value>>;

/// Track one worker's foreign runner lock state in hub meta and return the
/// alert text when that state is new. `status` is `None` when the poll
/// failed: nothing changes then (#431).
fn foreign_lock_update(db: &Db, worker: &str, status: Option<&Value>) -> Option<String> {
    let status = status?;
    let key = format!("runner_lock_foreign:{worker}");
    let prev = db.meta_get(&key).ok().flatten().filter(|s| !s.is_empty());
    match crate::runnerlock::foreign_sig(status) {
        Some(sig) if prev.as_deref() != Some(sig.as_str()) => {
            db.meta_set(&key, &sig).or_log("db.meta_set");
            Some(crate::runnerlock::foreign_alert(worker, &sig))
        }
        None if prev.is_some() => {
            db.meta_set(&key, "").or_log("db.meta_set");
            None
        }
        _ => None,
    }
}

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
        let now = self.env.act.now();
        let display_hm = self.env.act.now_hm();
        let tz = &self.cfg.display_timezone;
        let ws = self.workers();
        let views = ws
            .iter()
            .map(|w| {
                view_for_at(
                    w,
                    statuses.get(&w.name).and_then(|s| s.as_ref()),
                    &active,
                    if w.timezone.is_empty() {
                        display_hm
                    } else {
                        w.zone_hm(now, tz)
                    },
                    Some(now),
                )
            })
            .collect();
        Ok((ws, views))
    }

    fn hub_repos(&self) -> Vec<crate::config::RepoEntry> {
        self.cfg
            .enabled_watch_repos()
            .into_iter()
            .filter(|r| self.cfg.hub_watches(r))
            .collect()
    }

    /// Take a worker out of the running for a task of `kind` from `repo` when
    /// its own `/status` shows it would never start it: it does not watch its
    /// hand-over label on that repo. A proof worker that watches only one lane
    /// label keeps that lane. `ws[i]` is the worker behind `views[i]`.
    ///
    /// A worker that is out for now (draining, GitHub intake off, over its
    /// limits) is checked as well: one that could never take this repo says
    /// so, instead of naming a state that will pass (#253). Only a worker
    /// `[hub.allowed_workers]` already keeps off the repo is left alone.
    ///
    /// A worker whose hand-over label does not exist in the GitHub repo is out
    /// the same way (#369): `gh issue edit --add-label` would fail, so the
    /// hub could neither give it the lane nor move a lane to it. That is
    /// checked even when the worker's `/status` is not known.
    fn block_unwatched(
        &self,
        ws: &[&WorkerEntry],
        views: &mut [WorkerView],
        statuses: &Statuses,
        repo: &str,
        kind: &IntakeKind,
    ) {
        for (w, v) in ws.iter().zip(views.iter_mut()) {
            if placement::is_not_allowed(&v.avail) {
                continue;
            }
            let st = statuses.get(&w.name).and_then(|s| s.as_ref());
            let gap = |label: &str| {
                st.and_then(|st| watch_gap(st, repo, label))
                    .or_else(|| self.missing_label_gap(repo, &w.name, label))
            };
            if matches!(kind, IntakeKind::Review) {
                // Both review lanes may land on this worker: it must watch
                // both lane labels (#356).
                let why = crate::hub_config::REVIEW_LANES
                    .iter()
                    .find_map(|l| gap(&w.lane_label(l)));
                if let Some(why) = why {
                    v.avail = Avail::Blocked(placement::with_gap(&v.avail, why));
                }
                continue;
            }
            if !matches!(kind, IntakeKind::Proof) {
                if let Some(why) = gap(&w.label) {
                    v.avail = Avail::Blocked(placement::with_gap(&v.avail, why));
                }
                continue;
            }
            if !w.proof {
                // A coding-only worker (#466) has no lane labels to watch or
                // create; its view already says `proof = false`.
                continue;
            }
            let gaps = [gap(&w.lane_label("ios")), gap(&w.lane_label("android"))];
            if matches!(v.avail, Avail::Blocked(_)) {
                // Already out: only "watches neither lane" is said as well
                // (after `draining`) or instead (of a state that passes).
                if let [Some(ios), Some(android)] = &gaps {
                    let why = placement::both_gaps(ios, android);
                    v.avail = Avail::Blocked(placement::with_gap(&v.avail, why));
                }
                continue;
            }
            if let [Some(ios), Some(android)] = &gaps {
                // Watches neither label: out for this repo's proofs, whatever
                // platforms it has.
                v.ios = false;
                v.android = false;
                v.avail = Avail::Blocked(placement::both_gaps(ios, android));
                continue;
            }
            for (i, gap) in gaps.into_iter().enumerate() {
                if let Some(why) = gap {
                    v.close_lane(i, LaneGap::Unwatched(why));
                }
            }
        }
    }

    /// Why `label` cannot be put on an issue of `repo`: GitHub has no such
    /// label there (#369). `None` when it exists, or when the repo's label
    /// list could not be read (the edit is then tried as before). Logged once
    /// a tick per repo and label, with the command that creates it; the hub
    /// never creates a label itself.
    fn missing_label_gap(&self, repo: &str, worker: &str, label: &str) -> Option<String> {
        let key = repo.trim().to_ascii_lowercase();
        let cached = self.gh_seen.labels.borrow().get(&key).cloned();
        let have = match cached {
            Some(h) => h,
            None => {
                let h = match self.env.gh.labels(repo) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        tracing::debug!(%repo, "hub: repo labels unknown: {e:#}");
                        None
                    }
                };
                self.gh_seen
                    .labels
                    .borrow_mut()
                    .insert(key.clone(), h.clone());
                h
            }
        }?;
        if have
            .iter()
            .any(|l| l.trim().eq_ignore_ascii_case(label.trim()))
        {
            return None;
        }
        if self
            .gh_seen
            .missing_logged
            .borrow_mut()
            .insert((key, label.to_ascii_lowercase()))
        {
            tracing::warn!(
                %repo,
                %worker,
                %label,
                create = %crate::doctor::gh_label_create_cmd(repo, label),
                "hub: skipping worker: its label does not exist in the GitHub repo"
            );
        }
        Some(format!("label {label} does not exist on {repo}"))
    }

    /// Every label the hub owns on an issue: intake and all worker labels.
    /// With `[hub] review_labels` set, also each worker's review lane labels.
    fn managed_labels(&self) -> Vec<String> {
        let mut v = self.cfg.hub.intake_labels.clone();
        for w in &self.cfg.workers {
            v.extend(w.all_labels());
            if self.review_on() {
                v.extend(
                    crate::hub_config::REVIEW_LANES
                        .iter()
                        .map(|l| w.lane_label(l)),
                );
            }
        }
        v
    }

    /// The labels a claim of this side may remove: a review claim touches
    /// only review labels, any other claim leaves them alone (#356).
    fn managed_labels_of_side(&self, review: bool) -> Vec<String> {
        self.managed_labels()
            .into_iter()
            .filter(|l| self.is_review_side(l) == review)
            .collect()
    }

    /// The side of a superseded cycle whose restart had to wait
    /// (`Some(true)` = review), while an intake label of that side is still
    /// on the issue. Someone took that label off: the note is dropped.
    fn restart_side(&self, repo: &str, issue: &HubIssue) -> Option<bool> {
        let noted = self
            .db
            .hub_notes_of(repo, issue.number, NOTE_RESTART_SIDE)
            .ok()?
            .into_iter()
            .next()?;
        let review = noted == "review";
        let present = self
            .cfg
            .hub
            .intake_labels
            .iter()
            .any(|l| issue.has(l) && self.is_review_side(l) == review);
        if !present {
            self.db
                .hub_notes_clear(repo, issue.number, NOTE_RESTART_SIDE)
                .or_log("db.hub_notes_clear");
            return None;
        }
        Some(review)
    }

    /// `[hub] review_labels` is set (#356).
    fn review_on(&self) -> bool {
        !self.cfg.hub.review_labels.is_empty()
    }

    /// A label of a review cycle (#356): a review intake label, the review
    /// class label, or a worker's `atr:<name>:review-cli|review-agy`. A review
    /// and a proof or coding cycle look at separate labels: a review label
    /// neither supersedes nor counts as a class of the other side, and the
    /// other way round. Always false with `review_labels` empty, so nothing
    /// changes for a hub without reviews.
    fn is_review_side(&self, label: &str) -> bool {
        if !self.review_on() {
            return false;
        }
        let hub = &self.cfg.hub;
        let l = label.trim();
        hub.review_labels.iter().any(|r| r.eq_ignore_ascii_case(l))
            || (!hub.review_class_label.is_empty()
                && hub.review_class_label.eq_ignore_ascii_case(l))
            || crate::hub_config::lane_of_label(l).is_some_and(crate::hub_config::is_review_lane)
    }

    /// One intake pass over every hub repo. Returns how many issues it claimed.
    pub fn intake_tick(&self) -> Result<usize> {
        let mut claimed = 0;
        let repos = self.hub_repos();
        if repos.is_empty() || self.workers().is_empty() {
            return Ok(0);
        }
        let statuses = self.fetch_all();
        if let Ok((ws, views)) = self.views(&statuses) {
            self.memo.note_workers(
                ws.iter()
                    .zip(&views)
                    .map(|(w, v)| placement::worker_json(w, v, &self.cfg.hub))
                    .collect(),
            );
        }
        let watched_slugs: HashSet<String> = repos.iter().map(|r| r.github.clone()).collect();
        let mut seen: HashSet<(String, i64)> = HashSet::new();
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
                seen.insert((repo.github.clone(), issue.number));
                if self.cfg.hub_pr_watches(&repo)
                    && pr_watch::has_active_fix(self.db, &repo.github, issue.number)
                {
                    tracing::debug!(
                        repo = %repo.github,
                        issue = issue.number,
                        "hub: skipping intake claim while pr_watch fix task is active"
                    );
                    continue;
                }
                match self.claim(&repo.github, &issue, &statuses) {
                    Ok(true) => claimed += 1,
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(repo = %repo.github, issue = issue.number, "hub claim failed: {e:#}")
                    }
                }
            }
        }
        // Pass 2: inspect open hub-claimed cycles not returned by intake_labels
        // (e.g., intake label removed on claim, per-host worker labels added,
        // or new head SHA pushed to a PR).
        let mut open_cycles: Vec<(String, i64)> = Vec::new();
        for l in self.db.hub_active_lanes()? {
            if watched_slugs.contains(&l.repo)
                && !seen.contains(&(l.repo.clone(), l.issue))
                && !open_cycles.iter().any(|x| x.0 == l.repo && x.1 == l.issue)
            {
                open_cycles.push((l.repo, l.issue));
            }
        }
        for (repo, issue_num) in open_cycles {
            if self
                .cfg
                .enabled_watch_repos()
                .iter()
                .find(|r| r.github.eq_ignore_ascii_case(&repo))
                .is_some_and(|r| self.cfg.hub_pr_watches(r))
                && pr_watch::has_active_fix(self.db, &repo, issue_num)
            {
                tracing::debug!(
                    %repo,
                    issue = issue_num,
                    "hub: skipping open-cycle re-claim while pr_watch fix task is active"
                );
                continue;
            }
            let lanes = self.db.hub_lanes_for(&repo, issue_num)?;
            if lanes.is_empty()
                || verdict(&lanes).is_some()
                || lanes.iter().all(|l| l.intake.is_empty())
            {
                continue;
            }
            let issue = match self.env.gh.inspect(&repo, issue_num) {
                Ok(Some(i)) => i,
                Ok(None) => {
                    // Not open any more: nothing is claimed again, and the
                    // cycle goes once GitHub confirms merged or closed.
                    if let Err(e) = self.drop_if_closed(&repo, issue_num) {
                        tracing::warn!(%repo, issue = issue_num, "hub closed-issue check failed: {e:#}");
                    }
                    continue;
                }
                Err(e) => {
                    tracing::debug!(%repo, issue = issue_num, "hub inspect failed: {e:#}");
                    continue;
                }
            };
            let issue = self.drop_disallowed_labels(&repo, &issue, &lanes);
            let Some(reason) = self.detect_cycle_change(&lanes, &issue) else {
                continue;
            };
            let old_intake = lanes[0].intake.clone();
            let old_kind = lanes[0].kind.clone();
            if reason.starts_with("new head sha")
                || !self.new_explicit_worker_labels(&lanes, &issue).is_empty()
            {
                match self.claim_with_intake(
                    &repo,
                    &issue,
                    &statuses,
                    Some((&old_intake, &old_kind)),
                ) {
                    Ok(true) => claimed += 1,
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(%repo, issue = issue_num, "hub re-claim failed: {e:#}");
                    }
                }
            } else if self.cfg.hub.intake_labels.iter().any(|l| issue.has(l)) {
                match self.claim(&repo, &issue, &statuses) {
                    Ok(true) => claimed += 1,
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(%repo, issue = issue_num, "hub re-claim failed: {e:#}");
                    }
                }
            } else {
                // Hub labels were stripped and nothing asks for work: close the old cycle.
                self.db
                    .hub_record_event(&repo, issue_num, "", "cycle_superseded", &reason)
                    .or_log("db.hub_record_event");
                tracing::info!(%repo, issue = issue_num, %reason, "hub: labels removed; closing open cycle");
                let stale_labels: Vec<String> = lanes
                    .iter()
                    .map(|l| l.label.clone())
                    .filter(|l| !l.is_empty() && issue.has(l))
                    .collect();
                self.db
                    .hub_reset_issue(&repo, issue_num)
                    .or_log("db.hub_reset_issue");
                if let Err(e) = self.edit_labels_if_any(&repo, issue_num, &[], &stale_labels) {
                    tracing::warn!(%repo, issue = issue_num, "hub: remove stale labels failed: {e:#}");
                }
            }
        }
        self.memo.retain_waits(&watched_slugs, &seen);
        Ok(claimed)
    }

    /// Class/intake labels on this issue. A class label is an intake label,
    /// either `[hub]` class-label key, or a `[labels.<name>]` with a provider
    /// list. Sorted, case-insensitive, one entry per label.
    fn class_labels_on(&self, issue: &HubIssue) -> Vec<String> {
        let mut names: Vec<String> = issue
            .labels
            .iter()
            .filter(|l| self.is_hub_class_label(l) && !self.is_review_side(l))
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
            || (!hub.research_class_label.is_empty()
                && hub.research_class_label.eq_ignore_ascii_case(label))
            || (!hub.review_class_label.is_empty()
                && hub.review_class_label.eq_ignore_ascii_case(label))
            || self.cfg.is_class_list_label(label)
    }

    fn class_for_kind(&self, kind: &str) -> &str {
        match kind {
            "coding" => self.cfg.hub.coding_class_label.as_str(),
            "research" => self.cfg.hub.research_class_label.as_str(),
            "review" => self.cfg.hub.review_class_label.as_str(),
            _ => self.cfg.hub.proof_class_label.as_str(),
        }
    }

    fn class_list_for(&self, labels: &[String], kind: &IntakeKind) -> Vec<String> {
        // A review lane's agent comes from its own label on the worker
        // (`[labels."atr:review-cli"]`), never from the pull request's class
        // or `provider:` labels, which the worker leaves off the task (#356).
        if matches!(kind, IntakeKind::Review) {
            let mut list: Vec<String> = Vec::new();
            for lane in crate::hub_config::REVIEW_LANES {
                let own = crate::hub_config::review_lane_task_label(lane);
                for p in self.cfg.label_policy(&own).providers.unwrap_or_default() {
                    if !list.contains(&p) {
                        list.push(p);
                    }
                }
            }
            if !list.is_empty() {
                return list;
            }
            return self.cfg.providers.iter().map(|p| p.name.clone()).collect();
        }
        let mut combined: Vec<&str> = labels.iter().map(String::as_str).collect();
        let kind_s = placement::kind_str(kind);
        let cls = self.class_for_kind(kind_s);
        if !cls.is_empty() && !combined.iter().any(|l| l.eq_ignore_ascii_case(cls)) {
            combined.push(cls);
        }
        if let Some(list) = self
            .cfg
            .label_policy(&combined.join(","))
            .providers
            .filter(|v| !v.is_empty())
        {
            return list;
        }
        self.cfg.providers.iter().map(|p| p.name.clone()).collect()
    }

    fn strict_pin_for(labels: &[String], kind: &IntakeKind) -> Option<router::StrictPin> {
        if matches!(kind, IntakeKind::Review) {
            return None;
        }
        let (p, m) = crate::task::overrides_from_labels(labels);
        p.map(|provider| router::StrictPin { provider, model: m })
    }

    fn route_for_worker(
        &self,
        worker_name: &str,
        view: &WorkerView,
        status: Option<&Value>,
        tier: router::TierResult,
        class_list: &[String],
        pin: Option<&router::StrictPin>,
    ) -> router::RouteDecision {
        let host = router::HostSummary::from_compute(
            Some(worker_name),
            view.compute,
            self.cfg.hub.placement_max_load,
        );
        let states = match status {
            Some(st) => router::states_from_status(self.cfg, st, &[]),
            None => Vec::new(),
        };
        router::route(
            tier,
            class_list,
            &states,
            &self.cfg.hub.router,
            pin,
            &host,
            jiff::Timestamp::now(),
        )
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
        self.edit_labels_if_any(repo, issue, &[], &[shown])?;
        self.db.hub_note(repo, issue, "class_release", &cycle)?;
        tracing::info!(
            repo,
            issue,
            class,
            "hub: removed class label at end of cycle"
        );
        Ok(())
    }

    fn edit_labels_if_any(
        &self,
        repo: &str,
        issue: i64,
        add: &[String],
        remove: &[String],
    ) -> Result<()> {
        if add.is_empty() && remove.is_empty() {
            return Ok(());
        }
        self.env.gh.edit(repo, issue, add, remove)
    }

    fn is_sig_label(&self, label: &str) -> bool {
        label.trim().to_ascii_lowercase().starts_with("atr:") || self.is_hub_class_label(label)
    }

    /// The labels of one side (`review` or not, #356) that make a cycle's
    /// signature: a change among them supersedes an open cycle of that side.
    fn hub_label_sig(&self, labels: &[String], review: bool) -> String {
        let mut out: Vec<String> = labels
            .iter()
            .filter(|l| self.is_sig_label(l) && self.is_review_side(l) == review)
            .map(|l| l.trim().to_ascii_lowercase())
            .filter(|l| !l.is_empty())
            .collect();
        out.sort();
        out.dedup();
        out.join(",")
    }

    fn expected_labels_sig(&self, lanes: &[HubLane]) -> String {
        if let Some(sig) = lanes.iter().find_map(|l| {
            let s = l.labels_sig.trim();
            (!s.is_empty()).then(|| s.to_string())
        }) {
            return sig;
        }
        if lanes.iter().all(|l| l.intake.is_empty()) {
            return String::new();
        }
        let mut labels: Vec<String> = lanes
            .iter()
            .map(|l| l.label.clone())
            .filter(|l| !l.is_empty())
            .collect();
        if let Some(first) = lanes.first() {
            let class = self.class_for_kind(&first.kind);
            if !class.is_empty() {
                labels.push(class.to_string());
            }
        }
        self.hub_label_sig(&labels, is_review_cycle(lanes))
    }

    fn post_edit_labels(current: &[String], add: &[String], remove: &[String]) -> Vec<String> {
        let mut labels: Vec<String> = current
            .iter()
            .filter(|l| !remove.iter().any(|r| r.eq_ignore_ascii_case(l)))
            .cloned()
            .collect();
        for a in add {
            if !labels.iter().any(|l| l.eq_ignore_ascii_case(a)) {
                labels.push(a.clone());
            }
        }
        labels
    }

    fn update_sig_after_move(
        &self,
        repo: &str,
        issue: i64,
        old_label: &str,
        new_label: &str,
    ) -> Result<()> {
        let lanes = self.db.hub_lanes_for(repo, issue)?;
        let expected = self.expected_labels_sig(&lanes);
        if expected.is_empty() {
            return Ok(());
        }
        let mut labels: Vec<String> = expected
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.eq_ignore_ascii_case(old_label) {
                    new_label.to_string()
                } else {
                    s.to_string()
                }
            })
            .collect();
        if new_label.is_empty() {
            labels.retain(|s| !s.eq_ignore_ascii_case(old_label));
        } else if !labels.iter().any(|s| s.eq_ignore_ascii_case(new_label)) {
            labels.push(new_label.to_string());
        }
        let sig = self.hub_label_sig(&labels, is_review_cycle(&lanes));
        self.db.hub_set_labels_sig(repo, issue, &sig)
    }

    fn detect_cycle_change(&self, lanes: &[HubLane], issue: &HubIssue) -> Option<String> {
        let old_sha = lanes
            .iter()
            .find_map(|l| (!l.head_sha.is_empty()).then_some(l.head_sha.as_str()))
            .unwrap_or("");
        // A coding cycle on a pull request pushes to the PR's head branch
        // (#512); its own push moves `head_sha` and must not supersede the
        // open cycle. The hub cannot tell that push from an outside one, so
        // no new head supersedes an all-coding cycle: the worker rebases
        // onto an outside push once at push time instead (#528). Proof and
        // review cycles still supersede on a new head.
        if !lanes.iter().all(|l| l.kind == "coding")
            && !old_sha.is_empty()
            && !issue.head_sha.is_empty()
            && !old_sha.eq_ignore_ascii_case(&issue.head_sha)
        {
            return Some(format!(
                "new head sha {} -> {}",
                short_sha(old_sha),
                short_sha(&issue.head_sha)
            ));
        }
        let expected = self.expected_labels_sig(lanes);
        let current = self.hub_label_sig(&issue.labels, is_review_cycle(lanes));
        if !expected.is_empty() && current != expected {
            return Some(format!("label change ({expected} -> {current})"));
        }
        None
    }

    fn explicit_worker_labels(
        &self,
        issue: &HubIssue,
    ) -> Vec<(String, Option<&'static str>, String)> {
        let mut out = Vec::new();
        for w in self.workers() {
            if issue.has(&w.label) {
                let shown = issue
                    .labels
                    .iter()
                    .find(|l| l.eq_ignore_ascii_case(&w.label))
                    .cloned()
                    .unwrap_or_else(|| w.label.clone());
                out.push((w.name.clone(), None, shown));
            }
            for lane in crate::hub_config::LANES {
                let lbl = w.lane_label(lane);
                if issue.has(&lbl) {
                    let shown = issue
                        .labels
                        .iter()
                        .find(|l| l.eq_ignore_ascii_case(&lbl))
                        .cloned()
                        .unwrap_or(lbl);
                    out.push((w.name.clone(), Some(lane), shown));
                }
            }
        }
        out
    }

    fn new_explicit_worker_labels(
        &self,
        old_lanes: &[HubLane],
        issue: &HubIssue,
    ) -> Vec<(String, Option<&'static str>, String)> {
        self.explicit_worker_labels(issue)
            .into_iter()
            .filter(|(_, _, lbl)| !old_lanes.iter().any(|o| o.label.eq_ignore_ascii_case(lbl)))
            .collect()
    }

    /// Worker labels put on an issue by hand, during an open cycle, that name
    /// a worker `[hub.allowed_workers]` keeps off this repo. The hub takes them
    /// off again (one edit, one `worker_not_allowed` event) and carries on as
    /// if they had never been there: the cycle is neither adopted onto that
    /// worker nor closed. Labels of lanes already in flight are left alone.
    /// Returns the issue as it looks without those labels.
    fn drop_disallowed_labels(
        &self,
        repo: &str,
        issue: &HubIssue,
        open_lanes: &[HubLane],
    ) -> HubIssue {
        let hub = &self.cfg.hub;
        if hub.allowed_workers.is_empty() || open_lanes.is_empty() || verdict(open_lanes).is_some()
        {
            return issue.clone();
        }
        let intake_kind = hub
            .intake_labels
            .iter()
            .find(|l| issue.has(l))
            .map(|l| hub.kind_of(l));
        let cycle_kind = open_lanes
            .first()
            .map(|l| placement::kind_from_lane(&l.kind));
        let bad: Vec<(String, String)> = self
            .new_explicit_worker_labels(open_lanes, issue)
            .into_iter()
            .filter(|(worker, lane, _)| {
                // A lane label is a proof lane; a plain label is the whole
                // issue (coding unless the issue says research).
                let kind = match lane {
                    Some(_) => IntakeKind::Proof,
                    None => intake_kind
                        .clone()
                        .or_else(|| cycle_kind.clone())
                        .filter(|k| *k != IntakeKind::Proof)
                        .unwrap_or(IntakeKind::Coding),
                };
                hub.allowed_for(repo, placement::kind_str(&kind))
                    .is_some_and(|a| !a.iter().any(|w| w == worker))
            })
            .map(|(worker, _, label)| (worker, label))
            .collect();
        if bad.is_empty() {
            return issue.clone();
        }
        let labels: Vec<String> = bad.iter().map(|(_, l)| l.clone()).collect();
        let detail = format!(
            "removed {}: {} not allowed for {repo}",
            labels.join(","),
            bad.iter()
                .map(|(w, _)| w.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        match self.edit_labels_if_any(repo, issue.number, &[], &labels) {
            Ok(()) => {
                self.db
                    .hub_record_event(repo, issue.number, "", "worker_not_allowed", &detail)
                    .or_log("db.hub_record_event");
                tracing::info!(repo, issue = issue.number, %detail, "hub: explicit worker label refused");
            }
            Err(e) => {
                tracing::warn!(
                    repo,
                    issue = issue.number,
                    "hub: remove disallowed label failed: {e:#}"
                )
            }
        }
        let mut out = issue.clone();
        out.labels
            .retain(|l| !labels.iter().any(|b| b.eq_ignore_ascii_case(l)));
        out
    }

    fn adopt_explicit_worker_labels(
        &self,
        repo: &str,
        issue: &HubIssue,
        old_lanes: &[HubLane],
        fallback_intake: Option<(&str, &str)>,
    ) -> Result<bool> {
        let new_wlabels = self.new_explicit_worker_labels(old_lanes, issue);
        if new_wlabels.is_empty() {
            return Ok(false);
        }
        let hub = &self.cfg.hub;
        let issue_intake = hub.intake_labels.iter().find(|l| issue.has(l)).cloned();
        let (intake, kind_s) = if let Some(ref lbl) = issue_intake {
            let k = placement::kind_str(&hub.kind_of(lbl));
            (lbl.clone(), k.to_string())
        } else if let Some((i, k)) = fallback_intake {
            (i.to_string(), k.to_string())
        } else if let Some(first) = old_lanes.first() {
            (first.intake.clone(), first.kind.clone())
        } else {
            (String::new(), "proof".to_string())
        };

        let mut chosen: Vec<(String, &'static str, String)> = Vec::new();
        let mut kind_final = kind_s;
        if let Some((worker, None, lbl)) = new_wlabels.iter().find(|(_, l, _)| l.is_none()) {
            chosen.push((worker.clone(), "", lbl.clone()));
            if kind_final == "proof" && issue_intake.is_none() {
                kind_final = "coding".into();
            }
        } else {
            kind_final = "proof".into();
            for lane_name in crate::hub_config::LANES {
                if let Some((worker, Some(_), lbl)) =
                    new_wlabels.iter().find(|(_, l, _)| *l == Some(lane_name))
                {
                    chosen.push((worker.clone(), lane_name, lbl.clone()));
                } else if let Some(old) = old_lanes.iter().find(|o| {
                    o.lane == lane_name
                        && issue.has(&o.label)
                        && self.workers().iter().any(|w| w.name == o.worker)
                }) {
                    chosen.push((old.worker.clone(), lane_name, old.label.clone()));
                }
            }
        }
        if chosen.is_empty() {
            return Ok(false);
        }

        let class = self.class_for_kind(&kind_final);
        let mut add: Vec<String> = Vec::new();
        if !class.is_empty() && !issue.has(class) {
            add.push(class.to_string());
        }
        let chosen_labels: Vec<String> = chosen.iter().map(|(_, _, l)| l.clone()).collect();
        let remove: Vec<String> = self
            .managed_labels_of_side(false)
            .into_iter()
            .filter(|l| {
                issue.has(l)
                    && !chosen_labels.iter().any(|c| c.eq_ignore_ascii_case(l))
                    && (class.is_empty() || !l.eq_ignore_ascii_case(class))
            })
            .collect();
        let labels_sig =
            self.hub_label_sig(&Self::post_edit_labels(&issue.labels, &add, &remove), false);
        let lanes: Vec<HubLane> = chosen
            .iter()
            .map(|(worker, lane, lbl)| HubLane {
                repo: repo.into(),
                issue: issue.number,
                lane: (*lane).into(),
                intake: intake.clone(),
                kind: kind_final.clone(),
                worker: worker.clone(),
                label: lbl.clone(),
                state: "assigned".into(),
                head_sha: issue.head_sha.clone(),
                labels_sig: labels_sig.clone(),
                ..HubLane::default()
            })
            .collect();

        let previous_wake = self.db.hub_wake_record(repo, issue.number)?;
        self.db.hub_replace_issue(repo, issue.number, &lanes)?;
        if let Err(e) = self.edit_labels_if_any(repo, issue.number, &add, &remove) {
            self.restore_replaced(repo, issue.number, old_lanes, previous_wake.as_ref())
                .or_log("hub.restore_replaced");
            return Err(e.context("gh issue edit"));
        }
        tracing::info!(
            repo,
            issue = issue.number,
            labels = %chosen_labels.join(","),
            "hub: adopted explicit worker labels"
        );
        self.on_claimed(repo, issue, &lanes);
        Ok(true)
    }

    /// Log that no worker can take this issue now. The hub gets here on every
    /// intake poll, so it is INFO only when the wait starts, when its reason
    /// changes and once per [`placement::WAIT_REMIND`]; DEBUG otherwise (#255).
    fn log_wait(&self, repo: &str, issue: i64, why: &str) {
        match self.memo.say_wait(repo, issue, why) {
            WaitSay::Started | WaitSay::Changed => {
                tracing::info!(repo, issue, reason = %why, "hub: waiting")
            }
            WaitSay::Reminder(d) => {
                tracing::info!(repo, issue, reason = %why, waited = %waited(d), "hub: waiting")
            }
            WaitSay::Quiet => tracing::debug!(repo, issue, reason = %why, "hub: waiting"),
        }
    }

    /// Log that an issue still carries an intake label while its cycle runs.
    /// Same rule as [`Hub::log_wait`].
    fn log_cycle_open(&self, repo: &str, issue: i64) {
        match self.memo.say_wait(repo, issue, CYCLE_OPEN) {
            WaitSay::Started | WaitSay::Changed => {
                tracing::info!(repo, issue, "hub: cycle still open; not claiming again")
            }
            WaitSay::Reminder(d) => tracing::info!(
                repo,
                issue,
                waited = %waited(d),
                "hub: cycle still open; not claiming again"
            ),
            WaitSay::Quiet => {
                tracing::debug!(repo, issue, "hub: cycle still open; not claiming again")
            }
        }
    }

    /// Decide and claim one issue. `Ok(false)` = waiting, or not claimed.
    fn claim(&self, repo: &str, issue: &HubIssue, statuses: &Statuses) -> Result<bool> {
        self.claim_with_intake(repo, issue, statuses, None)
    }

    fn claim_with_intake(
        &self,
        repo: &str,
        issue: &HubIssue,
        statuses: &Statuses,
        fallback_intake: Option<(&str, &str)>,
    ) -> Result<bool> {
        let open_lanes = self.db.hub_lanes_for(repo, issue.number)?;
        let issue = &self.drop_disallowed_labels(repo, issue, &open_lanes);
        let classes = self.class_labels_on(issue);
        if classes.len() > 1 {
            self.note_multi_class(repo, issue, &classes)?;
            return Ok(false);
        }
        let mut superseded_from: Option<(Vec<HubLane>, Option<WakeRecord>)> = None;
        if self.cycle_open(repo, issue.number)? {
            let old_lanes = self.db.hub_lanes_for(repo, issue.number)?;
            if let Some(reason) = self.detect_cycle_change(&old_lanes, issue) {
                self.db
                    .hub_record_event(repo, issue.number, "", "cycle_superseded", &reason)
                    .or_log("db.hub_record_event");
                tracing::info!(
                    repo,
                    issue = issue.number,
                    %reason,
                    "hub: cycle superseded; starting fresh"
                );
                if !reason.starts_with("new head sha")
                    && !self
                        .new_explicit_worker_labels(&old_lanes, issue)
                        .is_empty()
                {
                    return self.adopt_explicit_worker_labels(
                        repo,
                        issue,
                        &old_lanes,
                        fallback_intake,
                    );
                }
                self.note_stale_review_runs(repo, issue.number, &old_lanes, statuses);
                if reason.starts_with("new head sha") {
                    self.status_superseded(&old_lanes, &issue.head_sha);
                }
                let old_wake = self.db.hub_wake_record(repo, issue.number)?;
                self.db.hub_reset_issue(repo, issue.number)?;
                superseded_from = Some((old_lanes, old_wake));
            } else {
                if self.expire_cycle_if_stale(repo, issue.number, jiff::Timestamp::now())? {
                    let _ = self.maybe_wake(repo, issue.number);
                    return Ok(false);
                }
                self.log_cycle_open(repo, issue.number);
                return Ok(false);
            }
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
        // A superseded cycle (new head SHA, label change) starts again on its
        // own side (#356). An intake label of the other side waiting on the
        // issue is left for the claim after this cycle ends. With no intake
        // label of that side left, the old cycle's intake is claimed again.
        // A restart that had to wait is remembered (`NOTE_RESTART_SIDE`), so
        // the next claim takes that side first, not the waiting one.
        let restart = superseded_from
            .as_ref()
            .and_then(|(old, _)| old.iter().find(|l| !l.intake.is_empty()))
            .map(|l| {
                (
                    l.intake.clone(),
                    l.kind.clone(),
                    is_review_cycle(std::slice::from_ref(l)),
                )
            });
        let side: Option<bool> = match &restart {
            Some((_, _, review)) => Some(*review),
            None => self.restart_side(repo, issue),
        };
        // A review is of a pull request's head: on a plain issue a review
        // intake label is skipped, and any other intake label is claimed.
        let is_pr = !issue.head_sha.trim().is_empty();
        let found = hub.intake_labels.iter().find(|l| {
            issue.has(l)
                && side.is_none_or(|review| self.is_review_side(l) == review)
                && (is_pr || !matches!(hub.kind_of(l), IntakeKind::Review))
        });
        let (intake, kind) = if let Some(found) = found {
            (found.clone(), hub.kind_of(found))
        } else if let Some((i, k, _)) = &restart {
            let kind = match k.as_str() {
                "coding" | "research" | "review" => placement::kind_from_lane(k),
                _ => IntakeKind::Proof,
            };
            (i.clone(), kind)
        } else if let Some((i, k)) = fallback_intake {
            let kind = match k {
                "coding" | "research" | "review" => placement::kind_from_lane(k),
                _ => IntakeKind::Proof,
            };
            (i.to_string(), kind)
        } else {
            return Ok(false);
        };
        if matches!(kind, IntakeKind::Review) && !is_pr {
            if self
                .db
                .hub_note(repo, issue.number, "review_not_pr", &intake)
                .is_ok()
            {
                tracing::debug!(
                    repo,
                    issue = issue.number,
                    "hub: review label on an issue, not a pull request; skipped"
                );
            }
            return Ok(false);
        }
        let (ws, mut views) = self.views(statuses)?;
        let names: Vec<&str> = ws.iter().map(|w| w.name.as_str()).collect();
        placement::constrain(&mut views, &names, repo, &kind, hub);
        self.block_unwatched(&ws, &mut views, statuses, repo, &kind);
        let mut worker_decisions: Vec<Option<router::RouteDecision>> = vec![None; ws.len()];
        let tier = if hub.router_active() {
            let class_list = self.class_list_for(&issue.labels, &kind);
            let pin = Self::strict_pin_for(&issue.labels, &kind);
            let tier = router::classify_tier(&issue.labels, Some(&kind), &hub.router, 0);
            for (i, w) in ws.iter().enumerate() {
                if matches!(views[i].avail, Avail::Blocked(_)) {
                    continue;
                }
                let st = statuses.get(&w.name).and_then(|s| s.as_ref());
                let d =
                    self.route_for_worker(&w.name, &views[i], st, tier, &class_list, pin.as_ref());
                if d.provider.is_none() {
                    views[i].avail = Avail::Blocked(d.reason.clone());
                }
                worker_decisions[i] = Some(d);
            }
            Some(tier)
        } else {
            None
        };
        let picks = match decide(&kind, &views) {
            Decision::Wait => {
                let why = placement::wait_line(&views, &names, &kind);
                self.memo.note_wait(repo, issue.number, &why);
                if let Some(t) = tier {
                    self.router_memo.note_wait(
                        repo,
                        issue.number,
                        t,
                        &format!("wait: {}; {why}", t.label()),
                    );
                }
                // A superseded cycle that cannot be placed again goes back to
                // where it was before its claim: lane labels off, its intake
                // label back on (unless one of its side is still there), and
                // its side noted so the next claim restarts it first.
                if let Some((old_lanes, _)) = &superseded_from {
                    let remove: Vec<String> = old_lanes
                        .iter()
                        .map(|l| l.label.clone())
                        .filter(|l| !l.is_empty() && issue.has(l))
                        .collect();
                    let review = matches!(kind, IntakeKind::Review);
                    let mut add: Vec<String> = Vec::new();
                    if !intake.is_empty()
                        && !hub
                            .intake_labels
                            .iter()
                            .any(|l| issue.has(l) && self.is_review_side(l) == review)
                    {
                        add.push(intake.clone());
                    }
                    match self.edit_labels_if_any(repo, issue.number, &add, &remove) {
                        Ok(()) => {
                            self.db
                                .hub_notes_clear(repo, issue.number, NOTE_RESTART_SIDE)
                                .or_log("db.hub_notes_clear");
                            self.db
                                .hub_note(
                                    repo,
                                    issue.number,
                                    NOTE_RESTART_SIDE,
                                    if review { "review" } else { "other" },
                                )
                                .or_log("db.hub_note");
                        }
                        Err(e) => tracing::warn!(
                            repo,
                            issue = issue.number,
                            "hub supersede wait edit failed: {e:#}"
                        ),
                    }
                }
                self.log_wait(repo, issue.number, &why);
                return Ok(false);
            }
            Decision::Assign(p) => {
                self.memo.clear_wait(repo, issue.number);
                p
            }
        };
        let kind_s = placement::kind_str(&kind);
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
            let route_reason =
                if let Some(d) = worker_decisions.get(p.worker).and_then(|d| d.as_ref()) {
                    self.router_memo
                        .note_decision(repo, issue.number, Some(&w.name), d);
                    d.reason.clone()
                } else {
                    String::new()
                };
            lanes.push(HubLane {
                repo: repo.into(),
                issue: issue.number,
                lane: p.lane.unwrap_or("").into(),
                intake: intake.clone(),
                kind: kind_s.into(),
                worker: w.name.clone(),
                label,
                state: "assigned".into(),
                head_sha: issue.head_sha.clone(),
                route_reason,
                ..HubLane::default()
            });
        }
        let class = match kind {
            IntakeKind::Proof => hub.proof_class_label.as_str(),
            IntakeKind::Coding => hub.coding_class_label.as_str(),
            IntakeKind::Research => hub.research_class_label.as_str(),
            IntakeKind::Review => hub.review_class_label.as_str(),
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
        let review = matches!(kind, IntakeKind::Review);
        let remove: Vec<String> = self
            .managed_labels_of_side(review)
            .into_iter()
            .filter(|l| {
                issue.has(l)
                    && !add.iter().any(|a| a.eq_ignore_ascii_case(l))
                    && (class.is_empty() || !l.eq_ignore_ascii_case(class))
            })
            .collect();
        let labels_sig = self.hub_label_sig(
            &Self::post_edit_labels(&issue.labels, &add, &remove),
            review,
        );
        for l in &mut lanes {
            l.labels_sig = labels_sig.clone();
        }
        // Rows first: a crash after the edit must still be tracked. If the
        // edit fails, put back whatever this claim replaced (an observed
        // cycle and its wake) instead of forgetting a wake already sent.
        let (previous, previous_wake) = match superseded_from {
            Some((old_lanes, old_wake)) => (old_lanes, old_wake),
            None => (
                self.db.hub_lanes_for(repo, issue.number)?,
                self.db.hub_wake_record(repo, issue.number)?,
            ),
        };
        self.db.hub_replace_issue(repo, issue.number, &lanes)?;
        if let Err(e) = self.edit_labels_if_any(repo, issue.number, &add, &remove) {
            self.restore_replaced(repo, issue.number, &previous, previous_wake.as_ref())
                .or_log("hub.restore_replaced");
            return Err(e.context("gh issue edit"));
        }
        tracing::info!(repo, issue = issue.number, labels = %add.join(","), "hub: assigned");
        self.db
            .hub_notes_clear(repo, issue.number, NOTE_RESTART_SIDE)
            .or_log("db.hub_notes_clear");
        self.on_claimed(repo, issue, &lanes);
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

    fn expire_cycle_if_stale(&self, repo: &str, issue: i64, now: jiff::Timestamp) -> Result<bool> {
        let limit = self.cfg.hub.cycle_max_age;
        if limit.is_zero() {
            return Ok(false);
        }
        let lanes = self.db.hub_lanes_for(repo, issue)?;
        if lanes.is_empty() || verdict(&lanes).is_some() {
            return Ok(false);
        }
        let Some(age) = cycle_age(&lanes, now) else {
            return Ok(false);
        };
        if age < limit {
            return Ok(false);
        }
        if self.drop_if_closed(repo, issue)? {
            return Ok(false);
        }
        let reason = format!("cycle expired: open longer than {}s", limit.as_secs());
        let remove: Vec<String> = lanes
            .iter()
            .filter(|l| l.state == "assigned" && !l.intake.is_empty() && !l.label.is_empty())
            .map(|l| l.label.clone())
            .collect();
        if let Err(e) = self.edit_labels_if_any(repo, issue, &[], &remove) {
            tracing::warn!(repo, issue, "hub expiry label removal failed: {e:#}");
        }
        for mut l in lanes {
            if l.state == "assigned" {
                l.state = "expired".into();
                l.detail = reason.clone();
                self.db.hub_update_lane(&l)?;
            }
        }
        self.db
            .hub_record_event(repo, issue, "", "cycle_expired", &reason)
            .or_log("db.hub_record_event");
        tracing::warn!(repo, issue, %reason, "hub: closed stale cycle");
        Ok(true)
    }

    fn expire_stale_cycles(&self) -> Result<()> {
        if self.cfg.hub.cycle_max_age.is_zero() {
            return Ok(());
        }
        let now = jiff::Timestamp::now();
        let mut issues: Vec<(String, i64)> = Vec::new();
        for l in self.db.hub_active_lanes()? {
            if !issues.iter().any(|x| x.0 == l.repo && x.1 == l.issue) {
                issues.push((l.repo, l.issue));
            }
        }
        for (repo, issue) in issues {
            if let Err(e) = self.expire_cycle_if_stale(&repo, issue, now) {
                tracing::warn!(%repo, issue, "hub cycle expiry failed: {e:#}");
            }
        }
        Ok(())
    }

    /// What GitHub says about this issue/PR now. `None` when it did not
    /// answer; nothing is decided on that.
    fn gh_state(&self, repo: &str, issue: i64) -> Option<GhState> {
        let key = (repo.to_string(), issue);
        if let Some(seen) = self.gh_seen.states.borrow().get(&key) {
            return *seen;
        }
        let state = match self.env.gh.state(repo, issue) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::debug!(%repo, issue, "hub: GitHub state unknown: {e:#}");
                None
            }
        };
        self.gh_seen.states.borrow_mut().insert(key, state);
        state
    }

    /// Forget the cycle of an issue/PR that GitHub has merged or closed: lane
    /// rows and the wake record go, one `issue_closed` event stays. Nobody is
    /// woken and GitHub is not edited. Also remembers the answer, so a task
    /// left on a worker is not adopted (or looked up) again for
    /// [`CLOSED_RECHECK_MINS`].
    fn drop_closed(&self, repo: &str, issue: i64, state: GhState) -> Result<()> {
        self.db.hub_note_touch(repo, issue, NOTE_GH_CLOSED, "")?;
        self.memo.clear_wait(repo, issue);
        let n = self.db.hub_reset_issue(repo, issue)?;
        if n > 0 {
            self.db
                .hub_record_event(repo, issue, "", "issue_closed", state.word())
                .or_log("db.hub_record_event");
            tracing::info!(
                %repo,
                issue,
                state = state.word(),
                lanes = n,
                "hub: issue no longer open on GitHub; cycle dropped, no wake"
            );
        }
        Ok(())
    }

    /// Ask GitHub and drop the cycle when the issue/PR is merged or closed.
    /// `Ok(true)` = dropped: the caller must not retry, move, expire or wake.
    /// An open issue, and one GitHub could not be asked about, carry on.
    fn drop_if_closed(&self, repo: &str, issue: i64) -> Result<bool> {
        match self.gh_state(repo, issue) {
            Some(state @ (GhState::Closed | GhState::Merged)) => {
                self.drop_closed(repo, issue, state)?;
                Ok(true)
            }
            Some(GhState::Open) | None => Ok(false),
        }
    }

    /// Drop every open cycle whose issue/PR was merged or closed since the
    /// last scheduled poll.
    fn drop_closed_cycles(&self) -> Result<()> {
        // Every issue with lane rows and no finished wake, whatever state its
        // lanes are in (#295): a cycle with only a passed observed lane waits
        // for a second lane and would stay open forever. A cycle whose wake
        // already went out is history and stays.
        for (repo, issue) in self.db.hub_unwoken_issues()? {
            if let Err(e) = self.drop_if_closed(&repo, issue) {
                tracing::warn!(%repo, issue, "hub closed-issue check failed: {e:#}");
            }
        }
        Ok(())
    }

    /// May a task found on a worker start a hub record for this issue? Only
    /// when GitHub says the issue/PR is open. A merged or closed one drops
    /// whatever rows the issue still has and is remembered for
    /// [`CLOSED_RECHECK_MINS`]; when GitHub does not answer, nothing is
    /// adopted on this pass and the next one asks again.
    fn adoptable(&self, repo: &str, issue: i64) -> Result<bool> {
        if let Some(at) = self
            .db
            .hub_note_at(repo, issue, NOTE_GH_CLOSED, "")?
            .as_deref()
            .and_then(crate::rfc3339::parse)
        {
            let age = jiff::Timestamp::now().duration_since(at);
            if age < jiff::SignedDuration::from_mins(CLOSED_RECHECK_MINS) {
                return Ok(false);
            }
        }
        match self.gh_state(repo, issue) {
            Some(GhState::Open) => Ok(true),
            Some(state) => {
                self.drop_closed(repo, issue, state)?;
                Ok(false)
            }
            None => Ok(false),
        }
    }

    /// One outcome pass: adopt unclaimed proof lanes, expire stale cycles, read
    /// worker `/status`, update lanes, retry or move failures the hub itself
    /// assigned, send due end-wakes.
    pub fn outcome_tick(&self) -> Result<()> {
        self.outcome_pass(true)
    }

    /// The same pass, started early by a worker's pushed report instead of
    /// the `status_poll_interval` timer. A worker that does not answer is not
    /// counted as a miss here: `MISS_LIMIT` means that many scheduled polls
    /// (minutes apart), and a burst of reports from another worker must not
    /// fail a lane whose worker is only restarting.
    pub fn outcome_tick_pushed(&self) -> Result<()> {
        self.outcome_pass(false)
    }

    fn outcome_pass(&self, count_misses: bool) -> Result<()> {
        let statuses = self.fetch_all();
        if let Err(e) = self.adopt_observed(&statuses) {
            tracing::warn!("hub observe failed: {e:#}");
        }
        // One GitHub read per open cycle, on the scheduled poll only: a burst
        // of pushed reports must not turn into a burst of `gh` calls. Retry,
        // move, expiry and the end-wake ask for themselves (`gh_seen` makes
        // that one read per issue and tick).
        if count_misses {
            if let Err(e) = self.drop_closed_cycles() {
                tracing::warn!("hub closed-issue pass failed: {e:#}");
            }
            if let Err(e) = self.note_attention_items(&statuses) {
                tracing::warn!("hub needs_attention GitHub check failed: {e:#}");
            }
        }
        if let Err(e) = self.expire_stale_cycles() {
            tracing::warn!("hub expiry pass failed: {e:#}");
        }
        let active = self.db.hub_active_lanes()?;
        if !active.is_empty() {
            // Pass 1 records progress and passes, so pass 2 (retry/move) sees
            // the freed workers. Order of lanes must not decide a move.
            let mut failed: Vec<(HubLane, String, FailKind)> = Vec::new();
            for lane in active {
                match self.advance(lane.clone(), &statuses, count_misses) {
                    Ok(Some(f)) => failed.push(f),
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(repo = %lane.repo, issue = lane.issue, "hub lane update failed: {e:#}")
                    }
                }
            }
            for (lane, why, fail_kind) in failed {
                if let Err(e) = self.on_failure(lane.clone(), &why, fail_kind, &statuses) {
                    tracing::warn!(repo = %lane.repo, issue = lane.issue, "hub lane failure handling failed: {e:#}");
                }
                self.status_after_failure(&lane.repo, lane.issue, &lane.lane);
            }
        }
        for (repo, issue) in self.db.hub_unwoken_issues()? {
            if let Err(e) = self.maybe_wake(&repo, issue) {
                tracing::warn!(%repo, issue, "hub wake failed: {e:#}");
            }
        }
        self.note_foreign_locks(&statuses);
        Ok(())
    }

    /// Ask GitHub about the pull request (else the issue) of each worker
    /// task that ended needs_attention in the last day, and keep the answer
    /// in [`NOTE_ATTENTION_GH`]: one that was merged or closed since is
    /// handled and no longer raises the dashboard's headline. Only items of
    /// a repo this hub has a `[[repo]]` for are asked about, each at most
    /// once per [`CLOSED_RECHECK_MINS`]. Nothing is edited or woken.
    fn note_attention_items(&self, statuses: &Statuses) -> Result<()> {
        let now = jiff::Timestamp::now();
        let day = jiff::SignedDuration::from_hours(dash::RECENT_HOURS);
        let recheck = jiff::SignedDuration::from_mins(CLOSED_RECHECK_MINS);
        // Kept as long as the Failed tab reaches back, so an older row still
        // reads as merged or closed there.
        let keep = jiff::SignedDuration::from_hours(24 * dash::FAILED_KEEP_DAYS);
        self.db
            .hub_notes_prune(NOTE_ATTENTION_GH, &crate::rfc3339::millis(now - keep))?;
        let asked: HashMap<(String, i64), jiff::Timestamp> = self
            .db
            .hub_notes_kind(NOTE_ATTENTION_GH)?
            .into_iter()
            .filter_map(|(repo, n, _, at)| Some(((repo, n), crate::rfc3339::parse(&at)?)))
            .collect();
        let repos = self.cfg.effective_repos();
        let mut done: HashSet<(String, i64)> = HashSet::new();
        for t in statuses
            .values()
            .flatten()
            .filter_map(|st| st.get("tasks").and_then(Value::as_array))
            .flatten()
        {
            if t.get("status").and_then(Value::as_str) != Some("needs_attention") {
                continue;
            }
            if !policy::task_time(t).is_some_and(|at| now.duration_since(at) <= day) {
                continue;
            }
            let Some((slug, n, _)) = dash::attention_item(t) else {
                continue;
            };
            let Some(repo) = repos
                .iter()
                .map(|r| r.github.trim())
                .find(|g| !g.is_empty() && g.eq_ignore_ascii_case(&slug))
            else {
                continue;
            };
            let key = (repo.to_string(), n);
            if !done.insert(key.clone()) {
                continue;
            }
            if asked
                .get(&key)
                .is_some_and(|at| now.duration_since(*at) < recheck)
            {
                continue;
            }
            if let Some(state) = self.gh_state(repo, n) {
                self.db.hub_notes_clear(repo, n, NOTE_ATTENTION_GH)?;
                self.db.hub_note(repo, n, NOTE_ATTENTION_GH, state.word())?;
            }
        }
        Ok(())
    }

    /// One Telegram line per worker lock state (`owner|since`). Cleared when
    /// `/status` answers and no longer says `runner_lock.foreign`; a failed
    /// poll keeps the stored state, so the next good poll of the same lock
    /// does not alert again. Goes to `[notify.tincan] default_agent` when
    /// that is set, never to a task's `notify_agent`. The worker does not
    /// send this.
    fn note_foreign_locks(&self, statuses: &Statuses) {
        for (name, st) in statuses {
            let Some(msg) = foreign_lock_update(self.db, name, st.as_ref()) else {
                continue;
            };
            tracing::warn!(worker = %name, "{msg}");
            crate::notify::notify(&self.cfg.telegram, &msg);
            let agent = self.cfg.notify.tincan.default_agent.trim();
            if self.cfg.notify.tincan.enabled && !agent.is_empty() {
                if let Err(e) = crate::tincan::send_message(self.cfg, agent, &msg, false) {
                    tracing::warn!("runner lock alert: {e:#}");
                }
            }
        }
    }

    /// Record proof lanes that are on a worker but were not claimed here.
    ///
    /// `/status` keeps every old task, so only a live status
    /// (`needs_attention`, `running`, `queued`, `held`) or a task whose
    /// `updated` is within [`OBSERVED_FRESH_HOURS`] can start a record.
    /// A fresh proof issue with only one parked (non-failed) lane is not
    /// seeded: that row would stay open until the other lane exists and
    /// block a new claim. A fresh failure, a live lane, or both proof
    /// lanes still seed. The newest
    /// task for a lane wins (workers list `/status` by `updated` descending).
    /// Nothing is retried, moved, or labelled: `intake` stays empty so
    /// [`Self::on_failure`] treats the lane as already owned by the dispatcher.
    /// A task whose issue/PR GitHub has merged or closed starts no record
    /// (see [`Self::adoptable`]).
    ///
    /// Tasks a worker already showed the first time this hub read it are
    /// history and are skipped until their status changes (`baseline`).
    fn adopt_observed(&self, statuses: &Statuses) -> Result<()> {
        let mut chosen: Vec<ObservedTask> = Vec::new();
        let mut seen: HashSet<(String, i64, String)> = HashSet::new();
        let mut base = self.baseline()?;
        for w in self.workers() {
            let Some(st) = statuses.get(&w.name).and_then(|s| s.as_ref()) else {
                continue;
            };
            let tasks = st
                .get("tasks")
                .and_then(|v| v.as_array())
                .map(Vec::as_slice)
                .unwrap_or_default();
            if !base.knows(&w.name) {
                self.meet_worker(w, tasks, &mut base)?;
            }
            for t in tasks {
                // Before the newest-per-lane pick, so history never hides a
                // later task of the same lane.
                if self.is_history(w, t, &mut base) {
                    continue;
                }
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
            .map(|o| (o.repo.clone(), o.issue))
            .filter(|key| issue_should_seed(&chosen, &key.0, key.1))
            .collect();
        for o in &chosen {
            if !seeded.contains(&(o.repo.clone(), o.issue)) {
                continue;
            }
            // GitHub is asked only when a row would be new (and then once
            // per issue: `gh_seen`, or the closed answer just noted).
            let known = self.db.hub_lanes_for(&o.repo, o.issue)?;
            if known.iter().any(|l| l.lane == o.lane) {
                continue;
            }
            if !self.adoptable(&o.repo, o.issue)? {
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
                ..HubLane::default()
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
        let updated = policy::task_time(t);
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
            terminal_fail: observed_terminal_fail(&status, t),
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

    /// Remember the review lanes whose run is still going (queued, running,
    /// retrying) as their cycle is superseded: [`NOTE_REVIEW_STALE`].
    fn note_stale_review_runs(
        &self,
        repo: &str,
        issue: i64,
        old_lanes: &[HubLane],
        statuses: &Statuses,
    ) {
        self.db
            .hub_notes_clear(repo, issue, NOTE_REVIEW_STALE)
            .or_log("db.hub_notes_clear");
        for lane in old_lanes.iter().filter(|l| l.kind == "review") {
            let Some(st) = statuses.get(&lane.worker).and_then(|s| s.as_ref()) else {
                continue;
            };
            let names = lane_repo_names(st, lane, self.repo_name_of(&lane.repo));
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let l = (!lane.lane.is_empty()).then_some(lane.lane.as_str());
            if let (Some(_), LaneOutcome::Pending) =
                lane_outcome_kind(st, &names, issue, l, None, &lane.kind)
            {
                self.db
                    .hub_note(
                        repo,
                        issue,
                        NOTE_REVIEW_STALE,
                        &stale_review_id(&lane.lane, &lane.worker),
                    )
                    .or_log("db.hub_note");
            }
        }
    }

    /// Keep a review lane pending while its task's latest result is the run
    /// that was still going when the cycle was superseded
    /// ([`NOTE_REVIEW_STALE`]): that run reviewed the old head. The lane waits
    /// for a later run (a follow-up, or the next head).
    fn skip_stale_review_run(
        &self,
        lane: &HubLane,
        st: &serde_json::Value,
        names: &[&str],
        o: LaneOutcome,
    ) -> LaneOutcome {
        if lane.kind != "review" {
            return o;
        }
        let Ok(notes) = self
            .db
            .hub_notes_of(&lane.repo, lane.issue, NOTE_REVIEW_STALE)
        else {
            return o;
        };
        let id = stale_review_id(&lane.lane, &lane.worker);
        let l = (!lane.lane.is_empty()).then_some(lane.lane.as_str());
        let (key, latest) = lane_outcome_kind(st, names, lane.issue, l, None, &lane.kind);
        let at = match (&key, &latest) {
            (Some(k), LaneOutcome::Passed(_) | LaneOutcome::Failed(_)) => {
                policy::task_time_of(st, k)
            }
            _ => None,
        };
        for n in &notes {
            if *n == id {
                if !matches!(latest, LaneOutcome::Passed(_) | LaneOutcome::Failed(_)) {
                    return o;
                }
                // A result with no time cannot be told from the old run.
                let Some(at) = at else {
                    return LaneOutcome::Pending;
                };
                self.db
                    .hub_note_forget(&lane.repo, lane.issue, NOTE_REVIEW_STALE, n)
                    .or_log("db.hub_note_forget");
                let created = crate::rfc3339::parse(&lane.created);
                if created.is_some_and(|c| at < c) {
                    // It ended before this lane was claimed (a restart that
                    // waited): `since` already leaves it out.
                    return o;
                }
                self.db
                    .hub_note(
                        &lane.repo,
                        lane.issue,
                        NOTE_REVIEW_STALE,
                        &format!("{id}|{at}"),
                    )
                    .or_log("db.hub_note");
                return LaneOutcome::Pending;
            }
            let ended = n
                .strip_prefix(&id)
                .and_then(|r| r.strip_prefix('|'))
                .and_then(crate::rfc3339::parse);
            if let (Some(ended), Some(at)) = (ended, at) {
                if at <= ended {
                    return LaneOutcome::Pending;
                }
            }
        }
        o
    }

    fn repo_name_of(&self, github: &str) -> String {
        self.cfg
            .enabled_watch_repos()
            .into_iter()
            .find(|r| r.github == github)
            .map(|r| r.name)
            .unwrap_or_default()
    }

    /// Record what the worker shows for one lane. A failure is returned (not
    /// handled) so every lane is updated before any is retried or moved.
    fn advance(
        &self,
        mut lane: HubLane,
        statuses: &Statuses,
        count_misses: bool,
    ) -> Result<Option<(HubLane, String, FailKind)>> {
        let repo_name = self.repo_name_of(&lane.repo);
        let l = (!lane.lane.is_empty()).then_some(lane.lane.as_str());
        let status = statuses.get(&lane.worker).and_then(|s| s.as_ref());
        let (outcome, fail_kind) = match status {
            None if !count_misses => return Ok(None),
            None => {
                lane.misses += 1;
                if lane.misses >= MISS_LIMIT {
                    (
                        LaneOutcome::Failed(format!("worker {} unreachable", lane.worker)),
                        FailKind::TaskOrWorker,
                    )
                } else {
                    self.db.hub_update_lane(&lane)?;
                    return Ok(None);
                }
            }
            Some(st) => {
                lane.misses = 0;
                // Observed lanes (`intake` empty) are adopted after the fact, so
                // their DB `created` timestamp is newer than the task's `updated`.
                // A review lane is matched by the commit its answer is about,
                // not by time (`review_wake::review_lane_outcome`).
                let review = crate::hub_config::is_review_lane(&lane.lane);
                let since = (!review && !lane.intake.is_empty() && !lane.created.is_empty())
                    .then_some(lane.created.as_str());
                // The worker may know this GitHub repo under another
                // `[[repo]] name` than the hub does; its `/status` says which.
                let names = lane_repo_names(st, &lane, repo_name);
                let names: Vec<&str> = names.iter().map(String::as_str).collect();
                let (key, o) = lane_outcome_kind(st, &names, lane.issue, l, since, &lane.kind);
                let o = self.skip_stale_review_run(&lane, st, &names, o);
                let (key, o) = match (key, review) {
                    (Some(k), true) => {
                        let (o, acked) = review_wake::review_lane_outcome(st, &k, &lane, o);
                        (acked.then_some(k), o)
                    }
                    (k, _) => (k, o),
                };
                if let Some(k) = key {
                    lane.task_key = k;
                }
                self.stop_drained_run(&lane, &o);
                match self.ack_deadline(&lane, &o) {
                    Some((FailKind::AckTimeout, why)) => {
                        // Before a move: the worker may already hold this
                        // lane's task from before the assignment (#363).
                        let (prior_key, prior) =
                            lane_outcome_kind(st, &names, lane.issue, l, None, &lane.kind);
                        match prior_key {
                            Some(k) => {
                                return self.on_prior_task(lane, k, prior).map(|()| None);
                            }
                            None => (LaneOutcome::Failed(why), FailKind::AckTimeout),
                        }
                    }
                    Some((kind, why)) => (LaneOutcome::Failed(why), kind),
                    None => (o, FailKind::TaskOrWorker),
                }
            }
        };
        let mut passed = false;
        match outcome {
            LaneOutcome::Pending => {}
            LaneOutcome::Passed(d) => {
                lane.state = "passed".into();
                lane.detail = d;
                passed = true;
            }
            // The lane's own verdict (#362): final, no retry and no move.
            LaneOutcome::NotProven(d) => self.end_on_verdict(&mut lane, policy::NOT_PROVEN, d),
            LaneOutcome::ProofFailed(d) => self.end_on_verdict(&mut lane, "failed", d),
            LaneOutcome::Failed(why) => {
                self.db.hub_update_lane(&lane)?;
                return Ok(Some((lane, why, fail_kind)));
            }
        }
        self.db.hub_update_lane(&lane)?;
        if let (true, Some(st)) = (passed, status) {
            self.status_passed(&lane, st);
        }
        Ok(None)
    }

    /// A proof lane ends on its own verdict (#362): `not_proven` or `failed`,
    /// final, with no retry and no move (the lane ran; another run proves
    /// nothing new). The cycle's verdict and end-wake follow from the state.
    fn end_on_verdict(&self, lane: &mut HubLane, state: &str, detail: String) {
        tracing::info!(
            repo = %lane.repo,
            issue = lane.issue,
            lane = %lane_name(lane),
            worker = %lane.worker,
            task = %lane.task_key,
            state,
            "hub: proof lane did not pass: {detail}"
        );
        lane.state = state.into();
        lane.detail = detail;
    }

    /// The ack timed out, but the worker holds this lane's task from a run
    /// that started before the assignment (#363). The cutoff hides such a run
    /// (`policy::cycle_time`), and a re-label does not run a task again (only
    /// a comment or `atr retry` does), so a move would re-run it elsewhere
    /// against the same cause. The lane is never moved or released here:
    /// - the task is still live (queued, running, held, a retry pending): the
    ///   lane waits on that worker. A run that starts now is this cycle's and
    ///   ends the lane as usual; the old run's own end comes back here;
    /// - the task rests (whatever its result): the lane ends `failed`, not run
    ///   in this cycle, with no retry and no move. Never `passed`: an earlier
    ///   run is not this cycle's result (a new head commit supersedes a cycle
    ///   and the worker does not run its finished task again for it).
    fn on_prior_task(&self, mut lane: HubLane, key: String, prior: LaneOutcome) -> Result<()> {
        let worker = lane.worker.clone();
        let waited = crate::rfc3339::parse(&lane.created)
            .map(|at| jiff::Timestamp::now().duration_since(at).as_secs().max(0))
            .unwrap_or(0);
        let earlier = match prior {
            LaneOutcome::Pending => {
                let detail = format!(
                    "waiting: {worker} already had {key} before this assignment and it has not ended; only a run that starts after the assignment counts"
                );
                if lane.detail != detail {
                    tracing::info!(
                        repo = %lane.repo,
                        issue = lane.issue,
                        lane = %lane_name(&lane),
                        worker = %worker,
                        task = %key,
                        waited_secs = waited,
                        "hub: unacked lane not reassigned: the worker still has the task from before the assignment"
                    );
                    lane.detail = detail;
                }
                // `task_key` stays empty, so the next pass looks again.
                return self.db.hub_update_lane(&lane);
            }
            LaneOutcome::Passed(d) => format!("it passed: {d}"),
            LaneOutcome::Failed(why)
            | LaneOutcome::NotProven(why)
            | LaneOutcome::ProofFailed(why) => format!("it ended without a pass: {why}"),
        };
        lane.task_key = key.clone();
        lane.state = "failed".into();
        lane.detail = format!(
            "not run in this cycle: {worker} ran {key} before this assignment and has not run it since ({earlier}); comment on the issue or `atr retry {key}` on {worker} to run it again"
        );
        self.db.hub_update_lane(&lane)?;
        tracing::info!(
            repo = %lane.repo,
            issue = lane.issue,
            lane = %lane_name(&lane),
            worker = %worker,
            task = %key,
            waited_secs = waited,
            "hub: unacked lane not reassigned: ended failed, not run in this cycle"
        );
        self.db
            .hub_record_event(
                &lane.repo,
                lane.issue,
                &lane.lane,
                "ack_prior_outcome",
                &lane.detail,
            )
            .or_log("db.hub_record_event");
        Ok(())
    }

    /// Store a lane moved to `lane.worker` after its labels were edited. A
    /// write the db skips (an owner's mark changed since the read) puts the
    /// labels back, and the caller records no move.
    fn commit_move(&self, lane: &HubLane, prev_label: &str) -> Result<bool> {
        if self.db.hub_update_lane_checked(lane)? {
            return Ok(true);
        }
        tracing::info!(
            repo = %lane.repo,
            issue = lane.issue,
            lane = %lane_name(lane),
            "hub: move not stored (its reassign mark changed meanwhile); labels put back"
        );
        if let Err(e) = self.edit_labels_if_any(
            &lane.repo,
            lane.issue,
            &[prev_label.to_string()],
            std::slice::from_ref(&lane.label),
        ) {
            tracing::warn!(repo = %lane.repo, issue = lane.issue, "hub: labels not put back: {e:#}");
        }
        Ok(false)
    }

    /// The owner reassign mark the stored row of this lane carries now.
    fn stored_mark(&self, lane: &HubLane) -> Result<Option<&'static str>> {
        Ok(self
            .db
            .hub_lanes_for(&lane.repo, lane.issue)?
            .iter()
            .find(|l| l.lane == lane.lane)
            .and_then(|l| crate::db::reassign_mark(&l.detail)))
    }

    /// `/drain <worker> --cancel` marked this lane for a move. A run of it on
    /// that held worker, also one that started after the command (the move
    /// may wait for a free worker), is stopped: the hub's own worker cancels
    /// it now, a remote one gets it on its report replies until it acks.
    /// Only that mark stops a run (not `/hub reassign`, not a plain drain),
    /// and only while a fresh read still shows it (an `/undrain` clears it).
    fn stop_drained_run(&self, lane: &HubLane, o: &LaneOutcome) {
        if lane.detail != crate::db::HUB_DRAIN_CANCEL_MARK
            || lane.task_key.is_empty()
            || !matches!(o, LaneOutcome::Pending)
        {
            return;
        }
        match self.stored_mark(lane) {
            Ok(Some(m)) if m == crate::db::HUB_DRAIN_CANCEL_MARK => {}
            _ => return,
        }
        let Some(w) = self
            .cfg
            .workers
            .iter()
            .find(|w| w.name == lane.worker && w.held())
        else {
            return;
        };
        if w.local {
            if !self.env.act.cancel_local(&lane.task_key) {
                tracing::warn!(task = %lane.task_key, "hub: drained run not stopped; it may keep running there");
            }
        } else {
            let _ = crate::hub_report::queue_worker_cancels(
                self.db,
                &w.name,
                std::slice::from_ref(&lane.task_key),
            );
        }
    }

    /// A hub-claimed lane must show a task (the ack) within `[hub] ack_timeout`;
    /// otherwise it times out so it is reassigned or released. `created` is the
    /// claim time (reset on a move).
    fn ack_deadline(&self, lane: &HubLane, o: &LaneOutcome) -> Option<(FailKind, String)> {
        if !matches!(o, LaneOutcome::Pending) || lane.intake.is_empty() {
            return None;
        }
        // A local worker's run is only left behind by a move when the owner
        // also stopped it: `/drain <worker> --cancel` cancels its runs.
        // `/hub reassign` alone (or with a plain drain) waits for the fail.
        let mark = crate::db::reassign_mark(&lane.detail);
        let movable = mark == Some(crate::db::HUB_DRAIN_CANCEL_MARK)
            || self
                .cfg
                .workers
                .iter()
                .find(|w| w.name == lane.worker)
                .is_some_and(|w| !w.local);
        if mark.is_some() && movable {
            return Some((
                FailKind::ReassignRequested,
                "reassign requested by the owner".into(),
            ));
        }
        let limit = self.cfg.hub.ack_timeout;
        if limit.is_zero() || !lane.task_key.is_empty() {
            return None;
        }
        let at = crate::rfc3339::parse(&lane.created)?;
        let age = jiff::Timestamp::now().duration_since(at);
        if age.as_secs_f64() >= limit.as_secs_f64() {
            Some((
                FailKind::AckTimeout,
                format!(
                    "no ack: {} showed no start, finish or fail for this lane within {}s (waited {}s)",
                    lane.worker,
                    limit.as_secs(),
                    age.as_secs().max(0)
                ),
            ))
        } else {
            None
        }
    }

    /// Retry once on the local worker, move once off a remote one, else final.
    /// Ack timeouts reassign to another worker or release the label, recording
    /// a hub event and notifying the repo's `notify_agent`.
    /// An observed lane (`intake` empty) was dispatched outside the hub. Do
    /// not retry it and do not edit GitHub; the terminal state wakes as-is.
    /// Nothing of this happens for an issue/PR GitHub has merged or closed.
    fn on_failure(
        &self,
        mut lane: HubLane,
        why: &str,
        fail_kind: FailKind,
        statuses: &Statuses,
    ) -> Result<()> {
        if self.drop_if_closed(&lane.repo, lane.issue)? {
            return Ok(());
        }
        // An owner's reassign mark came (`/drain --cancel`, `/hub reassign`)
        // or went (`/undrain`) after this pass read the lane: leave it to the
        // next pass, before any retry, label edit or event.
        if crate::db::reassign_mark(&lane.seen_detail) != self.stored_mark(&lane)? {
            tracing::info!(
                repo = %lane.repo,
                issue = lane.issue,
                lane = %lane_name(&lane),
                "hub: reassign mark changed during this pass; left for the next one"
            );
            return Ok(());
        }
        let observed = lane.intake.is_empty();
        if fail_kind == FailKind::AckTimeout {
            let prev_worker = lane.worker.clone();
            let prev_label = lane.label.clone();
            if !observed && self.cfg.hub.retry_once && lane.tries == 0 {
                if let Some((to, to_label, route_reason)) = self.move_target(&lane, statuses)? {
                    let add = vec![to_label.clone()];
                    let remove = vec![prev_label.clone()];
                    match self.edit_labels_if_any(&lane.repo, lane.issue, &add, &remove) {
                        Ok(()) => {
                            let detail = format!("moved from {prev_worker}: {why}");
                            tracing::info!(
                                repo = %lane.repo,
                                issue = lane.issue,
                                from = %prev_worker,
                                to = %to,
                                reason = %why,
                                "hub: reassigned unacked lane"
                            );
                            lane.detail = detail;
                            lane.worker = to;
                            lane.label = to_label;
                            lane.tries = 1;
                            lane.misses = 0;
                            lane.task_key.clear();
                            lane.created = crate::db::now_rfc3339();
                            if !route_reason.is_empty() {
                                lane.route_reason = route_reason;
                            }
                            if !self.commit_move(&lane, &prev_label)? {
                                return Ok(());
                            }
                            self.update_sig_after_move(
                                &lane.repo,
                                lane.issue,
                                &prev_label,
                                &lane.label,
                            )?;
                            let ev_detail = format!("{prev_worker} -> {}: {why}", lane.worker);
                            self.db
                                .hub_record_event(
                                    &lane.repo,
                                    lane.issue,
                                    &lane.lane,
                                    "ack_timeout_reassigned",
                                    &ev_detail,
                                )
                                .or_log("db.hub_record_event");
                            let agent = self.cfg.hub_notify_agent(&lane.repo);
                            let msg = format!(
                                "atr-hub: {}#{} {} ack timeout; reassigned {prev_worker} -> {} ({why})\nissue: https://github.com/{}/issues/{}",
                                lane.repo,
                                lane.issue,
                                lane_name(&lane),
                                lane.worker,
                                lane.repo,
                                lane.issue,
                            );
                            if agent.trim().is_empty() {
                                tracing::warn!(
                                    repo = %lane.repo,
                                    issue = lane.issue,
                                    "hub ack-timeout notice not sent: no notify agent set"
                                );
                            } else if let Err(e) = self.env.act.wake(&agent, &msg, false) {
                                tracing::warn!(
                                    repo = %lane.repo,
                                    issue = lane.issue,
                                    "hub ack-timeout notify failed: {e:#}"
                                );
                            }
                            return Ok(());
                        }
                        Err(e) => tracing::warn!("hub ack-timeout move failed: {e:#}"),
                    }
                }
            }
            lane.state = "failed".into();
            lane.detail = if lane.tries > 0 {
                format!("released after move: {why}")
            } else {
                format!("released: {why}")
            };
            // The row first: a write skipped because an owner's mark changed
            // meanwhile leaves the label where it is.
            if !self.db.hub_update_lane_checked(&lane)? {
                return Ok(());
            }
            if !observed && !prev_label.is_empty() {
                if let Err(e) = self.edit_labels_if_any(
                    &lane.repo,
                    lane.issue,
                    &[],
                    std::slice::from_ref(&prev_label),
                ) {
                    tracing::warn!(
                        repo = %lane.repo,
                        issue = lane.issue,
                        "hub ack-timeout label release failed: {e:#}"
                    );
                }
                let _ = self.update_sig_after_move(&lane.repo, lane.issue, &prev_label, "");
            }
            self.db
                .hub_record_event(
                    &lane.repo,
                    lane.issue,
                    &lane.lane,
                    "ack_timeout_released",
                    &lane.detail,
                )
                .or_log("db.hub_record_event");
            return Ok(());
        }

        let local = self
            .cfg
            .workers
            .iter()
            .find(|w| w.name == lane.worker)
            .is_some_and(|w| w.local);
        // The owner asked to move this lane (`/hub reassign`, `/drain --cancel`):
        // move it whatever the automatic-retry budget says, never retry it here.
        // A plain drain or hold is not such a request: in-flight lanes finish
        // there, with the usual retry (#429).
        let requested = !observed
            && (fail_kind == FailKind::ReassignRequested
                || crate::db::reassign_mark(&lane.detail).is_some());
        let budget = self.cfg.hub.retry_once && lane.tries == 0;
        if !observed && (budget || requested) {
            if local && !requested && !lane.task_key.is_empty() {
                match self.env.act.retry_local(&lane.task_key) {
                    Ok(()) => {
                        lane.tries = 1;
                        lane.detail = format!("retried on {}: {why}", lane.worker);
                        tracing::info!(task = %lane.task_key, "hub: retried failed lane");
                        return self.db.hub_update_lane(&lane);
                    }
                    Err(e) => tracing::warn!(task = %lane.task_key, "hub retry failed: {e:#}"),
                }
            } else if !local || requested {
                if let Some((to, to_label, route_reason)) = self.move_target(&lane, statuses)? {
                    let prev_worker = lane.worker.clone();
                    let prev_label = lane.label.clone();
                    let add = vec![to_label.clone()];
                    let remove = vec![prev_label.clone()];
                    match self.edit_labels_if_any(&lane.repo, lane.issue, &add, &remove) {
                        Ok(()) => {
                            tracing::info!(repo = %lane.repo, issue = lane.issue, from = %prev_worker, to = %to, "hub: moved failed lane");
                            lane.detail = format!("moved from {prev_worker}: {why}");
                            lane.worker = to;
                            lane.label = to_label;
                            lane.tries = 1;
                            lane.misses = 0;
                            lane.task_key.clear();
                            lane.created = crate::db::now_rfc3339();
                            if !route_reason.is_empty() {
                                lane.route_reason = route_reason;
                            }
                            if !self.commit_move(&lane, &prev_label)? {
                                return Ok(());
                            }
                            self.update_sig_after_move(
                                &lane.repo,
                                lane.issue,
                                &prev_label,
                                &lane.label,
                            )?;
                            let kind = if requested {
                                "lane_reassigned"
                            } else {
                                "lane_moved"
                            };
                            self.db
                                .hub_record_event(
                                    &lane.repo,
                                    lane.issue,
                                    &lane.lane,
                                    kind,
                                    &format!("{prev_worker} -> {}: {why}", lane.worker),
                                )
                                .or_log("db.hub_record_event");
                            return Ok(());
                        }
                        Err(e) => tracing::warn!("hub move failed: {e:#}"),
                    }
                }
            }
        }
        if requested {
            // No worker may take it now (busy, off hours, not allowed). The
            // owner's move stands: keep the lane assigned with its mark and
            // try again on the next pass. No end-wake: nothing has ended.
            tracing::info!(
                repo = %lane.repo,
                issue = lane.issue,
                lane = %lane_name(&lane),
                worker = %lane.worker,
                "hub: reassign requested, no other worker can take the lane yet; trying again next pass"
            );
            lane.state = "assigned".into();
            if crate::db::reassign_mark(&lane.detail).is_none() {
                lane.detail = crate::db::HUB_REASSIGN_MARK.into();
            }
            return self.db.hub_update_lane(&lane);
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

    /// Another healthy worker for this lane, the label to put on the issue,
    /// and the escalated routing reason (when smart routing is active).
    fn move_target(
        &self,
        lane: &HubLane,
        statuses: &Statuses,
    ) -> Result<Option<(String, String, String)>> {
        let (ws, mut views) = self.views(statuses)?;
        let names: Vec<&str> = ws.iter().map(|w| w.name.as_str()).collect();
        let kind = placement::kind_from_lane(&lane.kind);
        placement::constrain(&mut views, &names, &lane.repo, &kind, &self.cfg.hub);
        self.block_unwatched(&ws, &mut views, statuses, &lane.repo, &kind);
        let mut worker_decisions: Vec<Option<router::RouteDecision>> = vec![None; ws.len()];
        if self.cfg.hub.router_active() {
            let sig_labels: Vec<String> = lane
                .labels_sig
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let class_list = self.class_list_for(&sig_labels, &kind);
            let pin = Self::strict_pin_for(&sig_labels, &kind);
            let retries = (lane.tries.max(0) + 1) as u32;
            let tier =
                router::classify_tier(&sig_labels, Some(&kind), &self.cfg.hub.router, retries);
            for (i, w) in ws.iter().enumerate() {
                if matches!(views[i].avail, Avail::Blocked(_)) {
                    continue;
                }
                let st = statuses.get(&w.name).and_then(|s| s.as_ref());
                let d =
                    self.route_for_worker(&w.name, &views[i], st, tier, &class_list, pin.as_ref());
                if d.provider.is_none() {
                    views[i].avail = Avail::Blocked(d.reason.clone());
                }
                worker_decisions[i] = Some(d);
            }
        }
        let l = (!lane.lane.is_empty()).then(|| {
            crate::hub_config::LANES
                .iter()
                .chain(crate::hub_config::REVIEW_LANES.iter())
                .copied()
                .find(|x| *x == lane.lane)
        });
        let l = l.flatten();
        let exclude = ws
            .iter()
            .position(|w| w.name == lane.worker)
            .unwrap_or(usize::MAX);
        let need = match lane.kind.as_str() {
            "proof" => SlotNeed::Testing,
            "research" | "review" => SlotNeed::Research,
            _ => SlotNeed::Coding,
        };
        Ok(pick_other(&views, l, exclude, need).map(|i| {
            let w = ws[i];
            let label = match l {
                Some(x) => w.lane_label(x),
                None => w.label.clone(),
            };
            let route_reason = if let Some(d) = worker_decisions.get(i).and_then(|d| d.as_ref()) {
                self.router_memo
                    .note_decision(&lane.repo, lane.issue, Some(&w.name), d);
                d.reason.clone()
            } else {
                String::new()
            };
            (w.name.clone(), label, route_reason)
        }))
    }

    /// Exactly one wake per issue: when every lane passed, or once a lane has
    /// finally failed. Recorded so a restart never repeats it. No wake at all
    /// when GitHub has the issue/PR merged or closed: the cycle is dropped.
    fn maybe_wake(&self, repo: &str, issue: i64) -> Result<()> {
        let lanes = self.db.hub_lanes_for(repo, issue)?;
        let Some(v) = verdict(&lanes) else {
            return Ok(());
        };
        let wake = self.db.hub_wake(repo, issue)?;
        let settled = matches!(&wake, Some((s, _)) if s == "sent" || s == "gave_up");
        // Nobody is woken about work GitHub has already merged or closed.
        if !settled && self.drop_if_closed(repo, issue)? {
            return Ok(());
        }
        if let Err(e) = self.release_kept_class(repo, issue) {
            tracing::warn!(%repo, issue, "hub class-label release failed: {e:#}");
        }
        if let Err(e) = self.release_review_lanes(repo, issue, &lanes) {
            tracing::warn!(%repo, issue, "hub review-label release failed: {e:#}");
        }
        if settled {
            return Ok(());
        }
        let attempts = wake.map_or(0, |(_, n)| n);
        let (msg, agent, urgent) = if is_review_cycle(&lanes) {
            let (msg, pass) = self.review_wake_message(repo, issue, &lanes);
            (msg, self.review_wake_agent(repo, issue), !pass)
        } else {
            (
                wake_message(repo, issue, v, &lanes),
                self.cfg.hub_notify_agent(repo),
                v != "passed",
            )
        };
        // No `[hub] notify_agent` and none for the repo: nothing is sent, so
        // the wake is not recorded as `sent`. It stays pending (a key set
        // later still gets it) until the attempts run out.
        let sent = if agent.trim().is_empty() {
            Err(anyhow::anyhow!(
                "no notify agent set ([hub] notify_agent or the repo's notify_agent)"
            ))
        } else {
            self.env.act.wake(&agent, &msg, urgent)
        };
        match sent {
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

/// The hub's background loop. Idle (one config read a minute) unless
/// `[hub] enabled = true`, so with the hub off nothing else changes.
///
/// The first pass after a start runs at once and reads every open lane back
/// from the state db, so a hub restart goes on following in-flight lanes.
/// Between `status_poll_interval` polls, a worker's pushed report
/// (`crate::hub_report`) starts an extra outcome pass straight away.
///
/// Next to it runs [`chat_reply_loop`]: a chat reply a worker reported goes
/// to the chat at once, not after that pass's GitHub and worker reads (#540).
/// Both stop together when this future is dropped.
pub async fn run_loop(shared: Arc<crate::app::Shared>) {
    warn_plain_http_workers(&shared.config.snapshot());
    tokio::join!(pass_loop(shared.clone()), chat_reply_loop(shared));
}

/// #555: one warning at hub start per remote worker read over plain http.
fn warn_plain_http_workers(cfg: &crate::config::Config) {
    if !cfg.hub.enabled {
        return;
    }
    for w in cfg
        .workers
        .iter()
        .filter(|w| w.enabled && w.plain_http_status())
    {
        tracing::warn!(
            worker = %w.name,
            "hub: [[worker]] status_url {} is plain http to another host: anyone on the path can change what it reports. Use https (for example Tailscale Serve)",
            w.status_url
        );
    }
}

/// Hand a worker's chat reply (an assistant answer) to this hub's bot as
/// soon as its report is stored. `flush_chat_alerts` takes a lock, so this
/// and the pass loop never send one card twice.
pub(crate) async fn chat_reply_loop(shared: Arc<crate::app::Shared>) {
    let mut retry = false;
    loop {
        if retry {
            // A reply was kept after a failed send: try again soon even
            // when no new report comes.
            tokio::select! {
                _ = shared.fleet.hub_link.chat_pushed() => {}
                _ = tokio::time::sleep(CHAT_RETRY) => {}
            }
        } else {
            shared.fleet.hub_link.chat_pushed().await;
        }
        let cfg = shared.config.snapshot();
        if !cfg.hub.enabled {
            retry = false;
            continue;
        }
        let s = shared.clone();
        let res =
            tokio::task::spawn_blocking(move || crate::hub_report::flush_chat_alerts(&s, &cfg))
                .await;
        retry = match res {
            Ok(kept) => kept,
            Err(e) => {
                tracing::warn!("hub chat reply pass panicked: {e}");
                false
            }
        };
    }
}

/// How soon the chat-reply loop tries a kept reply again.
const CHAT_RETRY: Duration = Duration::from_secs(5);

async fn pass_loop(shared: Arc<crate::app::Shared>) {
    let mut last_intake: Option<Instant> = None;
    let mut last_outcome: Option<Instant> = None;
    let mut last_pushed: Option<Instant> = None;
    let mut last_pr_watch: Option<Instant> = None;
    let mut announced = false;
    loop {
        let cfg = shared.config.snapshot();
        if !cfg.hub.enabled {
            last_intake = None;
            last_outcome = None;
            last_pr_watch = None;
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }
        if !announced {
            announced = true;
            log_resume(&shared.db);
        }
        let due =
            |last: Option<Instant>, every: Duration| last.is_none_or(|t| t.elapsed() >= every);
        let intake_paused = shared
            .intake
            .paused
            .load(std::sync::atomic::Ordering::Relaxed);
        let intake = due(last_intake, cfg.hub.poll_interval) && !intake_paused;
        let outcome = due(last_outcome, cfg.hub.status_poll_interval);
        let pr_watch = cfg.hub_pr_watch_any() && due(last_pr_watch, cfg.hub.pr_watch_interval);
        if intake {
            last_intake = Some(Instant::now());
        }
        if outcome {
            last_outcome = Some(Instant::now());
        }
        if pr_watch {
            last_pr_watch = Some(Instant::now());
        }
        // A worker reported a task event. Leave the flag set until the gap
        // has passed, so a report is never dropped, only folded into one pass.
        let pushed = !outcome
            && last_pushed.is_none_or(|t| t.elapsed() >= PUSH_MIN_GAP)
            && shared.fleet.hub_link.take_pushed();
        if outcome {
            // The scheduled pass reads every worker anyway.
            shared.fleet.hub_link.take_pushed();
        }
        if pushed {
            last_pushed = Some(Instant::now());
        }
        if intake || outcome || pushed || pr_watch {
            let s = shared.clone();
            let c = cfg.clone();
            let res = tokio::task::spawn_blocking(move || {
                let gh = crate::shadow::resolve_github_cli(&c.github.cli)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| c.github.cli.clone());
                let real_gh = RealGh {
                    cfg: &c,
                    config_path: &s.config.path,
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
                    memo: placement::global(),
                    router_memo: router::global(),
                    gh_seen: GhSeen::default(),
                };
                let ticked = (|| {
                    if outcome {
                        hub.outcome_tick()?;
                    } else if pushed {
                        hub.outcome_tick_pushed()?;
                    }
                    if intake {
                        hub.intake_tick()?;
                    }
                    if pr_watch {
                        if let Err(e) = hub.pr_watch_tick(None, intake_paused) {
                            tracing::warn!("hub pr_watch tick failed: {e:#}");
                        }
                    }
                    // Usage history: 5 min cache per worker, so a call is cheap.
                    history::refresh(&s.db, &s.fleet.hub_view.history, &c);
                    // #424: needs_attention a worker left to the hub (and pr_watch owner notices).
                    crate::hub_report::flush_sent_back(&c, &s.db);
                    anyhow::Ok(())
                })();
                // #447: worker task alerts for this hub's chat bot, also
                // after a failed tick: the worker already dropped its copy.
                crate::hub_report::flush_chat_alerts(&s, &c);
                // #513: [telegram.watch] on the workers' tasks.
                crate::hub_watch::tick(&s, &c);
                // #510: hub-only alerts for worker human prompts and CLI login health.
                crate::prompt_alert::flush_hub_alerts(&s.db, &s.serve, &c);
                ticked
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("hub tick failed: {e:#}"),
                Err(e) => tracing::warn!("hub tick panicked: {e}"),
            }
        }
        // A report that arrived inside the gap is still pending: come back
        // when the gap is over rather than after the full idle wait.
        let idle = if shared.fleet.hub_link.is_pending() {
            PUSH_MIN_GAP
        } else {
            Duration::from_secs(5)
        };
        tokio::select! {
            _ = tokio::time::sleep(idle) => {}
            _ = shared.fleet.hub_link.pushed() => {}
        }
    }
}

/// Say what a starting hub picks up from its state db. Lane rows, wakes and
/// notes are all in SQLite, so nothing else is needed to resume.
fn log_resume(db: &Db) {
    let lanes = db.hub_active_lanes().unwrap_or_default();
    let issues: HashSet<(&str, i64)> = lanes.iter().map(|l| (l.repo.as_str(), l.issue)).collect();
    if lanes.is_empty() {
        tracing::info!("hub: started; no in-flight lanes in the state db");
        return;
    }
    let list = lanes
        .iter()
        .map(|l| format!("{}#{} {} on {}", l.repo, l.issue, lane_name(l), l.worker))
        .collect::<Vec<_>>()
        .join(", ");
    tracing::info!(
        lanes = lanes.len(),
        issues = issues.len(),
        "hub: started; resuming in-flight lanes from the state db: {list}"
    );
}
