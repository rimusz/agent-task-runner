//! Hub mode: one atr assigns labelled GitHub issues to atr workers. No LLM.
//!
//! The decision logic is pure (`decide`, `view_for`, `lane_outcome`) and the
//! I/O sits behind three small traits (`GhApi`, `StatusApi`, `Actions`), so the
//! tests run with no network. See `docs/HUB.md`.

mod io;
mod policy;

#[cfg(test)]
mod tests;

pub use io::{http_status, RealActions, RealGh, RealStatus};
pub(crate) use policy::is_proof_key;
pub use policy::{
    decide, lane_outcome, lane_outcome_since, parse_proof_lane_key, pick_other,
    proof_lane_sha_token, verdict, view_for, wake_message, Avail, Decision, LaneOutcome, Pick,
    ProofLaneKey, WorkerView,
};
use policy::{
    issue_should_seed, lane_name, observed_terminal_fail, repo_names_match, updated_is_fresh,
    ObservedTask,
};

use crate::config::Config;
use crate::db::{Db, HubLane};
use crate::hub_config::{IntakeKind, WorkerEntry};
use crate::slots::SlotNeed;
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
pub(super) const OBSERVED_LIVE: [&str; 4] = ["needs_attention", "running", "queued", "held"];
/// How long a worker-reported `updated` still counts as a finish or fail
/// the hub might have missed while the task was in flight.
pub(super) const OBSERVED_FRESH_HOURS: i64 = 24;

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
            || (!hub.research_class_label.is_empty()
                && hub.research_class_label.eq_ignore_ascii_case(label))
            || self.cfg.is_class_list_label(label)
    }

    fn class_for_kind(&self, kind: &str) -> &str {
        match kind {
            "coding" => self.cfg.hub.coding_class_label.as_str(),
            "research" => self.cfg.hub.research_class_label.as_str(),
            _ => self.cfg.hub.proof_class_label.as_str(),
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

    /// An operator put a worker/lane label on an issue whose cycle is open
    /// (e.g. `atr:mini:ios` after the lanes went to `m1`). Follow the labels:
    /// keep the lane rows whose label is still on the issue, add rows for the
    /// new ones, drop the rest. No label edit: the operator already made it.
    /// Returns true when the rows changed.
    fn retarget_open_cycle(&self, repo: &str, issue: &HubIssue) -> Result<bool> {
        let current = self.db.hub_lanes_for(repo, issue.number)?;
        let Some(first) = current.first() else {
            return Ok(false);
        };
        let mut next: Vec<HubLane> = Vec::new();
        let mut changed = false;
        for w in self.workers() {
            for label in w.all_labels() {
                if !issue.has(&label) {
                    continue;
                }
                let lane = crate::hub_config::lane_of_label(&label).unwrap_or("");
                if let Some(old) = current
                    .iter()
                    .find(|l| l.label.eq_ignore_ascii_case(&label) && l.worker == w.name)
                {
                    next.push(old.clone());
                    continue;
                }
                changed = true;
                next.push(HubLane {
                    repo: repo.into(),
                    issue: issue.number,
                    lane: lane.into(),
                    intake: first.intake.clone(),
                    kind: first.kind.clone(),
                    worker: w.name.clone(),
                    label,
                    state: "assigned".into(),
                    ..HubLane::default()
                });
            }
        }
        if !changed || next.is_empty() {
            return Ok(false);
        }
        self.db.hub_replace_issue(repo, issue.number, &next)?;
        tracing::info!(
            repo,
            issue = issue.number,
            lanes = %next.iter().map(lane_name).collect::<Vec<_>>().join(","),
            "hub: retargeted open cycle to the labels on the issue"
        );
        Ok(true)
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
            if self.retarget_open_cycle(repo, issue)? {
                return Ok(false);
            }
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
        let kind_s = match kind {
            IntakeKind::Coding => "coding",
            IntakeKind::Research => "research",
            IntakeKind::Proof => "proof",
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
            IntakeKind::Research => hub.research_class_label.as_str(),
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
    /// `updated` is within [`OBSERVED_FRESH_HOURS`] can start a record.
    /// A fresh proof issue with only one parked (non-failed) lane is not
    /// seeded: that row would stay open until the other lane exists and
    /// block a new claim. A fresh failure, a live lane, or both proof
    /// lanes still seed. The newest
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
            .map(|o| (o.repo.clone(), o.issue))
            .filter(|key| issue_should_seed(&chosen, &key.0, key.1))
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
        let need = match lane.kind.as_str() {
            "proof" => SlotNeed::Testing,
            "research" => SlotNeed::Research,
            _ => SlotNeed::Coding,
        };
        Ok(pick_other(&views, l, exclude, need).map(|i| {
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
        let agent = self.cfg.hub_notify_agent(repo);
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
