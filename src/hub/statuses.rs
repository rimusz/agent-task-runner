//! Commit statuses of hub lanes on a pull request's head (#356).
//!
//! With `[hub] review_labels` set, the hub writes one status per lane on the
//! commit the lane runs on, with its own token: `nixer/review-cli`,
//! `nixer/review-agy` for the review lanes and `atr/ios`, `atr/android` for
//! the proof lanes. `pending` when the lane is handed out, then `success` or
//! `failure` from what the worker's task found (`tasks[].verdict` on its
//! `/status`), and `error` when the lane failed for a reason that is not a
//! finding (the worker went away, the agent crashed). They are information
//! only and are never made a required check. Each state is written once:
//! `hub_notes` kind `commit_status` remembers what was sent.

use super::*;

pub const REVIEW_CLI_CONTEXT: &str = "nixer/review-cli";
pub const REVIEW_AGY_CONTEXT: &str = "nixer/review-agy";
pub const IOS_CONTEXT: &str = "atr/ios";
pub const ANDROID_CONTEXT: &str = "atr/android";
/// `hub_notes` kind of a status the hub has written.
pub(super) const NOTE_STATUS: &str = "commit_status";

/// The status context of a lane, `None` for a whole-issue lane.
pub fn context_of(lane: &str) -> Option<&'static str> {
    match lane {
        "review-cli" => Some(REVIEW_CLI_CONTEXT),
        "review-agy" => Some(REVIEW_AGY_CONTEXT),
        "ios" => Some(IOS_CONTEXT),
        "android" => Some(ANDROID_CONTEXT),
        _ => None,
    }
}

fn count(v: &Value) -> String {
    match (
        v.get("passes").and_then(Value::as_u64),
        v.get("of").and_then(Value::as_u64),
    ) {
        (Some(n), Some(m)) => format!(" {n}/{m}"),
        _ => String::new(),
    }
}

/// State and description for a lane that passed (its task answered), from
/// the worker's verdict. Pure.
///
/// Review: PASS is `success`, CHANGES is `failure`. Proof: PASS is
/// `success`, FAIL is `failure`, FLAKY is `failure` with `flaky n/m`. No
/// verdict (an older worker, or an answer that named none) is `error`: the
/// lane ran and the hub cannot say what it found.
pub fn passed_status(lane: &str, verdict: Option<&Value>) -> (&'static str, String) {
    let word = verdict
        .and_then(|v| v.get("verdict"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let n = verdict.map(count).unwrap_or_default();
    if crate::hub_config::is_review_lane(lane) {
        return match word.as_str() {
            "PASS" => ("success", "PASS".into()),
            "CHANGES" => ("failure", "CHANGES".into()),
            _ => ("error", "the worker reported no review verdict".into()),
        };
    }
    match word.as_str() {
        "PASS" => ("success", format!("PASS{n}")),
        "FLAKY" => ("failure", format!("flaky{n}")),
        "FAIL" => ("failure", format!("FAIL{n}")),
        _ => ("error", "the worker reported no PASS, FLAKY or FAIL".into()),
    }
}

/// State and description for a lane that finally failed. Pure. A proof
/// lane that stopped on a hard flow failure found something: `failure`.
/// Everything else (worker unreachable, no ack, the agent crashed or timed
/// out) is `error`, never `failure`.
pub fn failed_status(lane: &str, detail: &str) -> (&'static str, String) {
    let finding = !crate::hub_config::is_review_lane(lane)
        && detail.contains(crate::config::PROOF_HARD_FAIL_OUTCOME);
    let state = if finding { "failure" } else { "error" };
    let detail = detail.trim();
    let detail = if detail.is_empty() { "failed" } else { detail };
    (state, detail.to_string())
}

/// A task's row on a worker's `/status`, by key.
fn task_row<'a>(st: &'a Value, key: &str) -> Option<&'a Value> {
    st.get("tasks")?
        .as_array()?
        .iter()
        .find(|t| t.get("key").and_then(Value::as_str) == Some(key))
}

impl Hub<'_> {
    /// Statuses are written only on a hub with `[hub] review_labels` set.
    pub(super) fn statuses_on(&self) -> bool {
        self.review_on()
    }

    /// Write one status for `lane` on `sha`, unless the same one was written
    /// before. A failure is logged and not recorded, so a later call (the
    /// next claim, a rerun) may write it.
    pub(super) fn put_status(&self, lane: &HubLane, sha: &str, state: &str, description: &str) {
        let Some(context) = context_of(&lane.lane) else {
            return;
        };
        let sha = sha.trim();
        if !self.statuses_on() || sha.is_empty() {
            return;
        }
        let description: String = description.chars().take(140).collect();
        let sig = format!("{sha} {context} {state} {description}");
        if self
            .db
            .hub_noted(&lane.repo, lane.issue, NOTE_STATUS, &sig)
            .unwrap_or(false)
        {
            return;
        }
        match self
            .env
            .gh
            .set_status(&lane.repo, sha, context, state, &description)
        {
            Ok(()) => {
                let _ = self.db.hub_note(&lane.repo, lane.issue, NOTE_STATUS, &sig);
                tracing::info!(repo = %lane.repo, issue = lane.issue, %context, %state, sha = %short_sha(sha), "hub: commit status");
            }
            Err(e) => {
                tracing::warn!(repo = %lane.repo, issue = lane.issue, %context, "hub: commit status failed: {e:#}")
            }
        }
    }

    /// `pending` on the head of every lane a claim just handed out.
    pub(super) fn status_pending(&self, lanes: &[HubLane]) {
        for l in lanes {
            let what = if crate::hub_config::is_review_lane(&l.lane) {
                "review"
            } else {
                "proof lane"
            };
            self.put_status(
                l,
                &l.head_sha,
                "pending",
                &format!("{what} on {}", l.worker),
            );
        }
    }

    /// The status of a lane that just passed, from its task's verdict on
    /// the worker's `/status`. It goes on the commit the task ran on; when
    /// that is not the lane's head, the head's `pending` becomes `error`.
    pub(super) fn status_passed(&self, lane: &HubLane, st: &Value) {
        if !self.statuses_on() || context_of(&lane.lane).is_none() {
            return;
        }
        let verdict = task_row(st, &lane.task_key).and_then(|t| t.get("verdict"));
        let (state, desc) = passed_status(&lane.lane, verdict);
        let ran_on = verdict
            .and_then(|v| v.get("sha"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match ran_on {
            Some(sha) if !lane.head_sha.is_empty() && !sha.eq_ignore_ascii_case(&lane.head_sha) => {
                self.put_status(lane, sha, state, &desc);
                self.put_status(
                    lane,
                    &lane.head_sha,
                    "error",
                    &format!("ran on {}, not this commit", short_sha(sha)),
                );
            }
            _ => self.put_status(lane, &lane.head_sha, state, &desc),
        }
    }

    /// After failure handling: a lane that is now finally failed gets its
    /// `error` (or a proof's `failure`). A lane that was retried or moved is
    /// `pending` again, naming the worker it is on now.
    pub(super) fn status_after_failure(&self, repo: &str, issue: i64, lane: &str) {
        if !self.statuses_on() || context_of(lane).is_none() {
            return;
        }
        let Ok(rows) = self.db.hub_lanes_for(repo, issue) else {
            return;
        };
        let Some(l) = rows.iter().find(|l| l.lane == lane) else {
            return;
        };
        match l.state.as_str() {
            "failed" => {
                let (state, desc) = failed_status(&l.lane, &l.detail);
                self.put_status(l, &l.head_sha, state, &desc);
            }
            "assigned" => self.status_pending(std::slice::from_ref(l)),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn review_and_proof_verdicts_map_to_states() {
        let v = |w: &str| json!({"verdict": w, "sha": "abc"});
        assert_eq!(passed_status("review-cli", Some(&v("PASS"))).0, "success");
        assert_eq!(
            passed_status("review-agy", Some(&v("CHANGES"))).0,
            "failure"
        );
        assert_eq!(passed_status("review-agy", None).0, "error");
        assert_eq!(
            passed_status("ios", Some(&json!({"verdict":"PASS","passes":5,"of":5}))),
            ("success", "PASS 5/5".into())
        );
        assert_eq!(
            passed_status(
                "android",
                Some(&json!({"verdict":"FLAKY","passes":3,"of":5}))
            ),
            ("failure", "flaky 3/5".into())
        );
        assert_eq!(passed_status("ios", Some(&v("FAIL"))).0, "failure");
        assert_eq!(passed_status("ios", None).0, "error");
    }

    #[test]
    fn infrastructure_is_error_and_a_hard_flow_failure_is_failure() {
        assert_eq!(
            failed_status("review-cli", "worker m1 unreachable").0,
            "error"
        );
        assert_eq!(
            failed_status("ios", "failed after retry/move: stalled").0,
            "error"
        );
        assert_eq!(failed_status("android", "proof_hard_fail").0, "failure");
        assert_eq!(context_of("review-cli"), Some("nixer/review-cli"));
        assert_eq!(context_of("android"), Some("atr/android"));
        assert_eq!(context_of(""), None);
    }
}
