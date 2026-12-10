//! Commit statuses of hub lanes on a pull request's head (#356).
//!
//! With `[hub] review_labels` set, the hub writes one status per lane on the
//! commit the lane runs on, with its own token: `<prefix>/review-cli`,
//! `<prefix>/review-agy` for the review lanes (`[hub] review_status_prefix`,
//! default `atr`) and `atr/ios`, `atr/android` for
//! the proof lanes. `pending` when the lane is handed out, then `success` or
//! `failure` from what the worker's task found (`tasks[].lane_result` on its
//! `/status`), and `error` when the lane failed for a reason that is not a
//! finding (the worker went away, the agent crashed). They are information
//! only and are never made a required check. Each state is written once:
//! `hub_notes` kind `commit_status` remembers what was sent.

use super::*;

pub const IOS_CONTEXT: &str = "atr/ios";
pub const ANDROID_CONTEXT: &str = "atr/android";
/// `hub_notes` kind of a status the hub has written.
pub(super) const NOTE_STATUS: &str = "commit_status";

/// The status context of a lane, `None` for a whole-issue lane. `prefix` is
/// `[hub] review_status_prefix`.
pub fn context_of(prefix: &str, lane: &str) -> Option<String> {
    match lane {
        "review-cli" | "review-agy" => Some(format!("{prefix}/{lane}")),
        "ios" => Some(IOS_CONTEXT.into()),
        "android" => Some(ANDROID_CONTEXT.into()),
        _ => None,
    }
}

/// Every status context, in the order a review wake lists them.
pub fn all_contexts(prefix: &str) -> [String; 4] {
    [
        format!("{prefix}/review-cli"),
        format!("{prefix}/review-agy"),
        IOS_CONTEXT.into(),
        ANDROID_CONTEXT.into(),
    ]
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
        // The lane's own `VERDICT: NOT PROVEN` (#362): it ran, proved nothing.
        "NOT PROVEN" => ("failure", "not proven".into()),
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

/// What `atr doctor` found out about the hub token and commit statuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusWrite {
    /// The token may write statuses on the repo.
    Yes,
    /// GitHub refused: the token cannot write statuses there.
    No(String),
    /// No answer that says either way (offline, gh missing).
    Unknown(String),
}

/// A commit that cannot exist: a status posted on it is refused with 422
/// by a token allowed to write statuses, 403/404 by one that is not, and
/// nothing is ever written.
const PROBE_SHA: &str = "0000000000000000000000000000000000000000";

/// `gh` arguments of the doctor's status-write probe on `repo`.
pub fn status_probe_args(repo: &str) -> Vec<String> {
    super::io::gh_status_args(repo, PROBE_SHA, "atr/doctor", "pending", "atr doctor probe")
}

/// Read the probe's answer. Pure.
pub fn read_status_probe(ok: bool, stderr: &str) -> StatusWrite {
    let err = crate::github_auth::redact_secrets(stderr.trim());
    let first = err.lines().next().unwrap_or("").to_string();
    if ok || err.contains("HTTP 422") {
        StatusWrite::Yes
    } else if err.contains("HTTP 403") || err.contains("HTTP 404") || err.contains("HTTP 401") {
        StatusWrite::No(first)
    } else {
        StatusWrite::Unknown(first)
    }
}

/// Ask GitHub whether the hub's token for `repo` may write commit statuses,
/// with the same `gh` and token the hub uses. Writes nothing.
pub fn probe_status_write(cfg: &Config, config_path: &std::path::Path, repo: &str) -> StatusWrite {
    let gh = crate::shadow::resolve_github_cli(&cfg.github.cli)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| cfg.github.cli.clone());
    let mut cmd = std::process::Command::new(&gh);
    crate::gh_token::apply_std(&mut cmd, cfg, Some(config_path), Some(repo));
    cmd.args(status_probe_args(repo))
        .stdin(std::process::Stdio::null());
    match crate::util::output_with_timeout(&mut cmd, Duration::from_secs(20)) {
        Ok(out) => read_status_probe(out.status.success(), &String::from_utf8_lossy(&out.stderr)),
        Err(e) => StatusWrite::Unknown(format!("{e:#}")),
    }
}

/// A task's row on a worker's `/status`, by key.
pub(super) fn task_row<'a>(st: &'a Value, key: &str) -> Option<&'a Value> {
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
        let Some(context) = context_of(&self.cfg.hub.review_status_prefix, &lane.lane) else {
            return;
        };
        let sha = sha.trim();
        if !self.statuses_on() || sha.is_empty() {
            return;
        }
        // Worker names are often host names, and statuses are public (#408).
        let workers: Vec<String> = self.cfg.workers.iter().map(|w| w.name.clone()).collect();
        let description = crate::public_text::scrub(&crate::public_text::scrub_names_as(
            description,
            &workers,
            "<worker>",
        ));
        let description: String = description.chars().take(140).collect();
        let sig = format!("{sha} {context} {state} {description}");
        // Only a repeat of the last status of this context on this commit is
        // skipped: `pending` after an `error` (a new claim) is written again.
        let last = self.last_status(&lane.repo, lane.issue, sha, &context);
        if last.is_some_and(|(s, d)| s == state && d == description) {
            return;
        }
        match self
            .env
            .gh
            .set_status(&lane.repo, sha, &context, state, &description)
        {
            Ok(()) => {
                let _ = self
                    .db
                    .hub_note_latest(&lane.repo, lane.issue, NOTE_STATUS, &sig);
                tracing::info!(repo = %lane.repo, issue = lane.issue, %context, %state, sha = %short_sha(sha), "hub: commit status");
            }
            Err(e) => {
                tracing::warn!(repo = %lane.repo, issue = lane.issue, %context, "hub: commit status failed: {e:#}")
            }
        }
    }

    /// The last status this hub wrote for `context` on `sha`, as
    /// `(state, description)`.
    pub(super) fn last_status(
        &self,
        repo: &str,
        issue: i64,
        sha: &str,
        context: &str,
    ) -> Option<(String, String)> {
        let prefix = format!("{} {context} ", sha.trim());
        self.db
            .hub_notes_of(repo, issue, NOTE_STATUS)
            .ok()?
            .into_iter()
            .find_map(|sig| {
                let rest = sig.strip_prefix(&prefix)?;
                let (state, desc) = rest.split_once(' ').unwrap_or((rest, ""));
                Some((state.to_string(), desc.to_string()))
            })
    }

    /// A new head SHA replaced the cycle of `old` lanes: every status still
    /// `pending` on the old head becomes `error: superseded`, so the old
    /// commit does not show a review or proof that will never finish.
    pub(super) fn status_superseded(&self, old: &[HubLane], new_sha: &str) {
        if !self.statuses_on() {
            return;
        }
        for l in old {
            let Some(context) = context_of(&self.cfg.hub.review_status_prefix, &l.lane) else {
                continue;
            };
            let sha = l.head_sha.trim();
            if sha.is_empty() || sha.eq_ignore_ascii_case(new_sha.trim()) {
                continue;
            }
            if self
                .last_status(&l.repo, l.issue, sha, &context)
                .is_some_and(|(s, _)| s == "pending")
            {
                self.put_status(l, sha, "error", "superseded");
            }
        }
    }

    /// `pending` on the head of every lane a claim just handed out. The
    /// worker is not named: commit statuses are public (#408).
    pub(super) fn status_pending(&self, lanes: &[HubLane]) {
        for l in lanes {
            let what = if crate::hub_config::is_review_lane(&l.lane) {
                "review"
            } else {
                "proof lane"
            };
            self.put_status(l, &l.head_sha, "pending", &format!("{what} on a worker"));
        }
    }

    /// The status of a lane that just passed, from its task's verdict on
    /// the worker's `/status`. It goes on the commit the task ran on; when
    /// that is not the lane's head, the head's `pending` becomes `error`.
    pub(super) fn status_passed(&self, lane: &HubLane, st: &Value) {
        if !self.statuses_on()
            || context_of(&self.cfg.hub.review_status_prefix, &lane.lane).is_none()
        {
            return;
        }
        let verdict = task_row(st, &lane.task_key).and_then(|t| t.get("lane_result"));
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
    /// `pending` again (written anew only after an `error`).
    pub(super) fn status_after_failure(&self, repo: &str, issue: i64, lane: &str) {
        if !self.statuses_on() || context_of(&self.cfg.hub.review_status_prefix, lane).is_none() {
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
        assert_eq!(
            passed_status("ios", Some(&v("NOT PROVEN"))),
            ("failure", "not proven".into())
        );
        assert_eq!(passed_status("ios", None).0, "error");
    }

    #[test]
    fn the_status_probe_reads_422_as_allowed_and_403_as_refused() {
        assert_eq!(
            read_status_probe(false, "gh: No commit found for SHA: 0000 (HTTP 422)"),
            StatusWrite::Yes
        );
        assert!(matches!(
            read_status_probe(
                false,
                "gh: Resource not accessible by personal access token (HTTP 403)"
            ),
            StatusWrite::No(_)
        ));
        assert!(matches!(
            read_status_probe(false, "gh: Not Found (HTTP 404)"),
            StatusWrite::No(_)
        ));
        assert!(matches!(
            read_status_probe(false, "error connecting to api.github.com"),
            StatusWrite::Unknown(_)
        ));
        let args = status_probe_args("o/r");
        assert_eq!(args[3], format!("repos/o/r/statuses/{PROBE_SHA}"));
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
        assert_eq!(
            context_of("atr", "review-cli").as_deref(),
            Some("atr/review-cli")
        );
        assert_eq!(
            context_of("team", "review-agy").as_deref(),
            Some("team/review-agy")
        );
        assert_eq!(
            context_of("team", "android").as_deref(),
            Some("atr/android")
        );
        assert_eq!(context_of("atr", ""), None);
    }
}
