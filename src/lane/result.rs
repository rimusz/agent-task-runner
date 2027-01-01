//! What a hub lane's task found, for the hub's commit statuses (#356).
//!
//! A worker records one small verdict per review lane and proof lane task
//! when its turn ends: the lane, the commit it ran on, and `PASS` /
//! `CHANGES` (review) or `PASS` / `FLAKY` / `FAIL` with the loop count
//! (proof). `/status` shows it as `tasks[].lane_result`, read from the state db
//! (no git, no prompt text), and the hub turns it into `atr/review-cli`,
//! `atr/review-agy`, `atr/ios` and `atr/android` on that commit.

use crate::app::ConfigHandle;
use crate::db::{Db, Task};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

/// `meta` key prefix of a task's verdict.
const META: &str = "lane_verdict:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneVerdict {
    /// `review-cli`, `review-agy`, `ios` or `android`.
    pub lane: String,
    /// The commit the lane ran on.
    pub sha: String,
    /// `PASS` / `CHANGES` for a review, `PASS` / `FLAKY` / `FAIL` for a proof.
    pub verdict: String,
    /// Proof loops that passed, when the answer said `n/m`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passes: Option<u32>,
    /// Proof loops run, when the answer said `n/m`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<u32>,
}

/// Store `v` as `key`'s verdict (replacing an earlier run's).
pub fn record(db: &Db, key: &str, v: &LaneVerdict) {
    let Ok(json) = serde_json::to_string(v) else {
        return;
    };
    if let Err(e) = db.meta_set(&format!("{META}{key}"), &json) {
        tracing::warn!(task = %key, "lane verdict: {e:#}");
    }
}

/// Drop `key`'s verdict: its latest run has none of its own (#686).
pub fn forget(db: &Db, key: &str) {
    if let Err(e) = db.meta_delete(&format!("{META}{key}")) {
        tracing::warn!(task = %key, "lane verdict: {e:#}");
    }
}

/// Every recorded verdict by task key, as `/status` shows it
/// (`tasks[].lane_result`; `tasks[].verdict` is a proof lane's own
/// `VERDICT:` word, #362).
pub fn all(db: &crate::db::Db) -> HashMap<String, Value> {
    db.meta_with_prefix(META)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| Some((k, serde_json::from_str::<Value>(&v).ok()?)))
        .collect()
}

/// The proof verdict of an answer. Pure.
///
/// The last line that names `PASS`, `FLAKY` or `FAIL` (upper case, as a
/// word) decides. A loop count `n/m` on that line decides by the proof rule
/// instead of the word: `m/m` is PASS, `0/m` is FAIL, anything between is
/// FLAKY. `None` when no line names a verdict.
///
/// The lane's own `VERDICT:` line (#362, [`crate::lane_verdict::parse`])
/// comes first: `NOT PROVEN` there is `NOT PROVEN`, never a `PASS` an
/// earlier line mentioned. With `FLOW:` lines (#703) the verdict atr
/// enforces is a floor: a loop count never makes the result less strict.
pub fn parse_proof(text: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    if let Some((v, _)) = crate::lane_verdict::parse(text) {
        if v == crate::lane_verdict::Verdict::NotProven {
            return Some((v.as_str().to_string(), None, None));
        }
        let enforced = (v.as_str().to_string(), None, None);
        // The agent's own line: an override line is atr's explanation, and
        // its flow names are not a loop count to read.
        let Some((_, line)) = crate::lane_verdict::parse_written(text) else {
            return Some(enforced);
        };
        let Some(found) = proof_line(&line) else {
            return Some(enforced);
        };
        // With `FLOW:` lines the enforced verdict is a floor (#703): a loop
        // count as strict or stricter (`0/3`) still decides, a looser one
        // (`5/5` over a flaky flow) does not.
        let rank = |w: &str| ["PASS", "FLAKY", "FAIL"].iter().position(|x| *x == w);
        if !crate::lane_verdict::flows(text).is_empty() && rank(&found.0) < rank(v.as_str()) {
            return Some(enforced);
        }
        return Some(found);
    }
    text.lines().rev().find_map(proof_line)
}

/// One line's proof verdict, by its word or its loop count.
fn proof_line(line: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    let words: Vec<&str> = line
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '/')
        .filter(|w| !w.is_empty())
        .collect();
    let word = ["FLAKY", "FAIL", "PASS"]
        .into_iter()
        .find(|v| words.iter().any(|w| w == v))?;
    let count = words.iter().find_map(|w| {
        let (n, m) = w.split_once('/')?;
        let (n, m) = (n.parse::<u32>().ok()?, m.parse::<u32>().ok()?);
        (m > 0 && n <= m).then_some((n, m))
    });
    Some(match count {
        Some((n, m)) => {
            let v = if n == m {
                "PASS"
            } else if n == 0 {
                "FAIL"
            } else {
                "FLAKY"
            };
            (v.to_string(), Some(n), Some(m))
        }
        None => (word.to_string(), None, None),
    })
}

/// Record the verdict of a finished proof lane task that ran on a known
/// commit (a pull request head). Other tasks, and an answer that names no
/// verdict, record nothing.
pub fn note_proof(config: &ConfigHandle, db: &Db, task: &Task, text: &str) {
    let cfg = config.snapshot();
    if !crate::slots::is_proof_lane(&cfg, task) {
        return;
    }
    let Some(lane) = proof_lane_of(&task.key) else {
        return;
    };
    // A run refused as not rerun (#686), or one that edited source (#701),
    // has no verdict. Its report names the task key, which may hold a
    // verdict word, and the model text may still say PASS. A kill-switch
    // stop replaces that outcome and quotes the same text, so it has no
    // verdict either.
    if matches!(
        db.last_run_outcome(&task.key).ok().flatten().as_deref(),
        Some(
            crate::config::PROOF_NOT_RERUN_OUTCOME
                | "source_modified"
                | crate::kill_switch::BUDGET_OUTCOME
                | crate::kill_switch::LOOP_OUTCOME
        )
    ) {
        return;
    }
    let Some(wt) = task.worktree.as_deref().filter(|w| !w.is_empty()) else {
        return;
    };
    let wt = Path::new(wt);
    let sha = crate::hub::proof_lane_sha_token(&task.key)
        .and_then(|t| crate::worktree::resolve_commit(wt, t))
        .or_else(|| crate::worktree::proof_start(wt, &task.key));
    let Some(sha) = sha else {
        return;
    };
    let Some((verdict, passes, of)) = parse_proof(text) else {
        return;
    };
    record(
        db,
        &task.key,
        &LaneVerdict {
            lane: lane.to_string(),
            sha,
            verdict,
            passes,
            of,
        },
    );
}

fn proof_lane_of(key: &str) -> Option<&'static str> {
    crate::hub::parse_proof_lane_key(key)
        .map(|k| k.lane)
        .or_else(|| {
            crate::hub_config::LANES
                .iter()
                .copied()
                .find(|l| key.ends_with(&format!("-{l}")))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_verdict_line_and_its_loop_count_decide() {
        assert_eq!(
            parse_proof("full: ok\nloops 5/5\nVerdict: PASS (5/5)"),
            Some(("PASS".into(), Some(5), Some(5)))
        );
        assert_eq!(
            parse_proof("Result: FLAKY 3/5 (loop2, loop4 failed)"),
            Some(("FLAKY".into(), Some(3), Some(5)))
        );
        // The count wins over the word.
        assert_eq!(
            parse_proof("PASS 4/5"),
            Some(("FLAKY".into(), Some(4), Some(5)))
        );
        assert_eq!(
            parse_proof("FAIL: 0/5 loops passed"),
            Some(("FAIL".into(), Some(0), Some(5)))
        );
        assert_eq!(
            parse_proof("FAIL on login"),
            Some(("FAIL".into(), None, None))
        );
        // Earlier lines do not override the last one.
        assert_eq!(
            parse_proof("first try FAIL 0/5\nafter fix: PASS 5/5").map(|v| v.0),
            Some("PASS".into())
        );
    }

    #[test]
    fn prose_without_a_verdict_word_is_no_verdict() {
        assert_eq!(parse_proof("all tests passed, nothing failed"), None);
        assert_eq!(parse_proof(""), None);
        assert_eq!(parse_proof("PASSWORD reset works"), None);
        // #362: the lane's own verdict line decides.
        assert_eq!(
            parse_proof("smoke PASS 5/5 earlier\n**VERDICT: NOT PROVEN** fixtures").map(|v| v.0),
            Some("NOT PROVEN".into())
        );
        assert_eq!(
            parse_proof("loop 1 FAIL\nVERDICT: FLAKY 3/5"),
            Some(("FLAKY".into(), Some(3), Some(5)))
        );
        assert_eq!(
            parse_proof("VERDICT: PASSED").map(|v| v.0),
            Some("PASS".into())
        );
    }

    #[test]
    fn a_verdict_reads_back_as_status_json() {
        let v = LaneVerdict {
            lane: "ios".into(),
            sha: "abc".into(),
            verdict: "FLAKY".into(),
            passes: Some(3),
            of: Some(5),
        };
        let j = serde_json::to_value(&v).unwrap();
        assert_eq!(j["verdict"], "FLAKY");
        assert_eq!(j["passes"], 3);
        let r = LaneVerdict {
            lane: "review-cli".into(),
            sha: "abc".into(),
            verdict: "PASS".into(),
            passes: None,
            of: None,
        };
        let j = serde_json::to_value(&r).unwrap();
        assert!(j.get("passes").is_none(), "{j}");
    }
}
