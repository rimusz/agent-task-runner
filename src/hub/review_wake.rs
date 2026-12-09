//! The end-wake of a review cycle (#356).
//!
//! A review cycle wakes the agent of the pull request's author
//! (`[hub] author_agents`, else the repo's notify agent) once, when both
//! review lanes are done: PASS when both reviews said PASS, FAIL otherwise.
//! Nothing is sent when a lane is handed out or retried, and nothing on a
//! merged or closed pull request (`maybe_wake` drops those first).

use super::statuses::{
    context_of, ANDROID_CONTEXT, IOS_CONTEXT, REVIEW_AGY_CONTEXT, REVIEW_CLI_CONTEXT,
};
use super::*;

/// `hub_notes` kind of the GitHub login that opened a reviewed pull request.
pub(super) const NOTE_AUTHOR: &str = "pr_author";
/// `hub_notes` kind: the review lane labels of this cycle were removed.
const NOTE_REVIEW_RELEASE: &str = "review_release";

/// Every status context, in the order a review wake lists them.
const CONTEXTS: [&str; 4] = [
    REVIEW_CLI_CONTEXT,
    REVIEW_AGY_CONTEXT,
    IOS_CONTEXT,
    ANDROID_CONTEXT,
];

/// The outcome of a review lane (#356), from the plain outcome of its task.
///
/// A worker reviews a new head as a follow-up on the same task, and may
/// start it before the hub hands the lane out again on that head. So a
/// review lane is not matched by time: it passes when its task rests with a
/// verdict on the lane's head, and an answer about another commit is still
/// pending. A failure counts only when it is not older than the lane; an
/// older one is not an ack either, so a lane nobody reruns times out
/// (`ack_timeout`) as before. A worker that reports no verdict is judged by
/// time, as before. Returns the outcome and whether the task is an ack.
pub(super) fn review_lane_outcome(
    st: &Value,
    key: &str,
    lane: &HubLane,
    o: LaneOutcome,
) -> (LaneOutcome, bool) {
    let row = super::statuses::task_row(st, key);
    let fresh = match (
        row.and_then(policy::task_time),
        crate::rfc3339::parse(&lane.created),
    ) {
        (Some(at), Some(created)) => at >= created,
        _ => true,
    };
    let head = lane.head_sha.trim();
    let sha = row
        .and_then(|t| t.pointer("/lane_result/sha"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match o {
        LaneOutcome::Passed(d) => match sha {
            // An answer on another head: the worker reviews this one next.
            Some(s) if !head.is_empty() => {
                if s.eq_ignore_ascii_case(head) {
                    (LaneOutcome::Passed(d), true)
                } else {
                    (LaneOutcome::Pending, true)
                }
            }
            _ if fresh => (LaneOutcome::Passed(d), true),
            _ => (LaneOutcome::Pending, false),
        },
        // A review lane has no proof verdict (#362), so these do not come
        // here; read them as a failure if they ever do.
        LaneOutcome::Failed(why) | LaneOutcome::NotProven(why) | LaneOutcome::ProofFailed(why)
            if fresh =>
        {
            (LaneOutcome::Failed(why), true)
        }
        LaneOutcome::Failed(_) | LaneOutcome::NotProven(_) | LaneOutcome::ProofFailed(_) => {
            (LaneOutcome::Pending, false)
        }
        LaneOutcome::Pending => (LaneOutcome::Pending, true),
    }
}

impl Hub<'_> {
    /// After a claim: `pending` statuses, and for a review the pull
    /// request's author, so the end-wake knows whose agent to wake.
    pub(super) fn on_claimed(&self, repo: &str, issue: &HubIssue, lanes: &[HubLane]) {
        self.status_pending(lanes);
        let login = issue.author.trim().to_ascii_lowercase();
        if is_review_cycle(lanes) && !login.is_empty() {
            let _ = self.db.hub_note(repo, issue.number, NOTE_AUTHOR, &login);
        }
    }

    /// At the end of a review cycle, take the workers' review lane labels
    /// off the pull request, once per cycle. A worker reruns a review lane
    /// on a new head only while its label is on the pull request, so a push
    /// after the review is done starts no review nobody asked for.
    pub(super) fn release_review_lanes(
        &self,
        repo: &str,
        issue: i64,
        lanes: &[HubLane],
    ) -> Result<()> {
        if !is_review_cycle(lanes) || verdict(lanes).is_none() {
            return Ok(());
        }
        let Some(cycle) = self.db.hub_cycle_id(repo, issue)? else {
            return Ok(());
        };
        if self
            .db
            .hub_noted(repo, issue, NOTE_REVIEW_RELEASE, &cycle)?
        {
            return Ok(());
        }
        let mut remove: Vec<String> = lanes
            .iter()
            .filter(|l| crate::hub_config::is_review_lane(&l.lane) && !l.label.is_empty())
            .map(|l| l.label.clone())
            .collect();
        remove.sort();
        remove.dedup();
        self.edit_labels_if_any(repo, issue, &[], &remove)?;
        self.db.hub_note(repo, issue, NOTE_REVIEW_RELEASE, &cycle)?;
        tracing::info!(repo, issue, labels = %remove.join(","), "hub: removed review lane labels at end of cycle");
        Ok(())
    }

    /// The agent that gets a review cycle's end-wake: the author's agent from
    /// `[hub] author_agents`, else the repo's notify agent.
    pub(super) fn review_wake_agent(&self, repo: &str, issue: i64) -> String {
        let author = self
            .db
            .hub_notes_of(repo, issue, NOTE_AUTHOR)
            .ok()
            .and_then(|v| v.into_iter().next());
        author
            .and_then(|a| self.cfg.hub.author_agents.get(&a).cloned())
            .unwrap_or_else(|| self.cfg.hub_notify_agent(repo))
    }

    /// The text of a review end-wake and whether it is a PASS. PASS only
    /// when both review statuses on the head are `success`.
    pub(super) fn review_wake_message(
        &self,
        repo: &str,
        issue: i64,
        lanes: &[HubLane],
    ) -> (String, bool) {
        let sha = lanes
            .iter()
            .map(|l| l.head_sha.trim())
            .find(|s| !s.is_empty())
            .unwrap_or("");
        let states: Vec<(&str, Option<(String, String)>)> = CONTEXTS
            .iter()
            .map(|c| (*c, self.last_status(repo, issue, sha, c)))
            .collect();
        let pass = lanes
            .iter()
            .filter(|l| crate::hub_config::is_review_lane(&l.lane))
            .all(|l| {
                let c = context_of(&l.lane).unwrap_or("");
                states
                    .iter()
                    .any(|(ctx, st)| *ctx == c && st.as_ref().is_some_and(|(s, _)| s == "success"))
            })
            && lanes.iter().all(|l| l.state == "passed");
        let mut out = format!(
            "atr review: {repo}#{issue} {}\npr: https://github.com/{repo}/pull/{issue}\nhead: {sha}",
            if pass { "PASS" } else { "FAIL" }
        );
        for (ctx, st) in &states {
            let line = match st {
                Some((s, d)) if d.is_empty() => s.clone(),
                Some((s, d)) => format!("{s} {d}"),
                None => "none".to_string(),
            };
            out.push_str(&format!("\n{ctx}: {line}"));
        }
        (out, pass)
    }
}
