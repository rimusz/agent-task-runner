use super::*;
use serde_json::json;
use std::sync::Mutex;

mod ack_prior;
mod closed;
mod delivery;
mod pr_watch;
mod proof_opt_out;
mod reasons;
mod review;
mod verdict;
mod wait_log;

// ---- pure decisions -------------------------------------------------

fn v(avail: Avail, load: usize) -> WorkerView {
    WorkerView {
        avail,
        load,
        ..WorkerView::default()
    }
}

fn with_room(
    mut view: WorkerView,
    testing: u32,
    coding: u32,
    research: u32,
    total: u32,
) -> WorkerView {
    view.slots = crate::slots::SlotRoom {
        testing,
        coding,
        research,
        total,
    };
    view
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
fn dispatch_waits_when_the_task_type_slot_is_full() {
    let full_testing = with_room(v(Avail::Free, 0), 0, 3, 3, 2);
    let open = with_room(v(Avail::Free, 1), 2, 3, 3, 2);
    let d = decide(&IntakeKind::Proof, &[full_testing, open]);
    assert_eq!(lanes_of(&d), vec![(Some("ios"), 1), (Some("android"), 1)]);
    // One testing slot cannot hold both proof lanes.
    let one = with_room(v(Avail::Free, 0), 1, 3, 3, 1);
    assert_eq!(decide(&IntakeKind::Proof, &[one]), Decision::Wait);
    // Two hosts with one testing slot each still split.
    let a = with_room(v(Avail::Free, 0), 1, 3, 3, 1);
    let b = with_room(v(Avail::CodingBusy, 1), 1, 0, 3, 1);
    let d = decide(&IntakeKind::Proof, &[a, b]);
    assert_eq!(lanes_of(&d), vec![(Some("ios"), 0), (Some("android"), 1)]);

    let no_code = with_room(v(Avail::Free, 0), 1, 0, 3, 0);
    assert_eq!(decide(&IntakeKind::Coding, &[no_code]), Decision::Wait);
    let code_ok = with_room(v(Avail::Free, 2), 0, 1, 0, 1);
    let d = decide(&IntakeKind::Coding, &[code_ok]);
    assert_eq!(lanes_of(&d), vec![(None, 0)]);

    let research_full = with_room(v(Avail::Free, 0), 1, 1, 0, 1);
    let research_on_proof = with_room(v(Avail::ProofBusy, 2), 0, 0, 2, 0);
    assert_eq!(
        decide(&IntakeKind::Research, std::slice::from_ref(&research_full),),
        Decision::Wait
    );
    let d = decide(&IntakeKind::Research, &[research_full, research_on_proof]);
    assert_eq!(lanes_of(&d), vec![(None, 1)]);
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

/// A worker task row. A resting one says `VERDICT: PASS`, as a proof lane on
/// a current worker does (#362); tests of the verdict rule set their own.
fn task(key: &str, issue: i64, st: &str, outcome: &str) -> Value {
    let mut t = json!({"key": key, "issue": issue, "repo": "app-repo", "role": "worker",
           "parent": null, "status": st, "last_outcome": outcome, "why": ""});
    pass_verdict(&mut t);
    t
}

fn pass_verdict(t: &mut Value) {
    if matches!(t["status"].as_str(), Some("done" | "waiting")) {
        t["verdict"] = json!("PASS");
        t["verdict_line"] = json!("VERDICT: PASS");
    }
}

/// A dispatcher key: null issue, repo as the worker reports it, no `updated`
/// unless the caller sets it. This is the shape atr 0.1.69 puts on `/status`.
fn cli_task(key: &str, repo: &str, st: &str, outcome: &str) -> Value {
    let mut t = json!({"key": key, "issue": null, "repo": repo, "role": "worker",
           "parent": null, "status": st, "last_outcome": outcome, "why": "",
           "retry_next_at": ""});
    pass_verdict(&mut t);
    t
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
    let plain = worker("mhost", "");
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
        view_for(&w, Some(&status(&["app-repo-9-ios"], vec![])), &[], noon).avail,
        Avail::ProofBusy
    );
    assert_eq!(
        view_for(&w, Some(&status(&["app-repo-9"], vec![])), &[], noon).avail,
        Avail::CodingBusy
    );
    // A chat assistant turn alone does not make the worker busy (#400).
    let mut chat = status(
        &["tg42", "sl_C1_t1-2"],
        vec![task("tg42", 0, "running", "")],
    );
    chat["providers"] = json!([{"name": "claude", "inflight": 0}]);
    assert_eq!(view_for(&w, Some(&chat), &[], noon).avail, Avail::Free);
    // Daytime-only outside its window.
    let day = worker("rhost", "daytime_only = true");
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
fn view_for_reserves_unstarted_lanes_against_reported_slots() {
    let w = worker("m1", "");
    let mut st = status(&[], vec![]);
    st["host"] = json!({"slots": {
        "testing": {"inflight": 0, "max": 1},
        "coding": {"inflight": 0, "max": 3},
        "research": {"inflight": 0, "max": 3},
        "total": {"inflight": 0, "max": 3},
    }});
    let open = view_for(&w, Some(&st), &[], (12, 0));
    assert!(open.slots.fits(crate::slots::SlotNeed::Testing, 1));
    let pending = HubLane {
        worker: "m1".into(),
        kind: "proof".into(),
        state: "assigned".into(),
        ..HubLane::default()
    };
    let held = view_for(&w, Some(&st), &[pending], (12, 0));
    assert!(!held.slots.fits(crate::slots::SlotNeed::Testing, 1));
    // A lane whose task is already running is in host.slots; do not reserve twice.
    let started = HubLane {
        worker: "m1".into(),
        kind: "coding".into(),
        state: "assigned".into(),
        task_key: "repo-1".into(),
        ..HubLane::default()
    };
    st["running"] = json!(["repo-1"]);
    st["host"]["slots"]["coding"]["inflight"] = json!(1);
    st["host"]["slots"]["total"]["inflight"] = json!(1);
    let once = view_for(&w, Some(&st), &[started], (12, 0));
    assert_eq!(once.slots.coding, 2);
    assert_eq!(once.slots.total, 2);
}

#[test]
fn lane_outcome_reads_the_lane_task() {
    let st = status(
        &[],
        vec![
            task("app-repo-9-ios", 9, "waiting", "success"),
            task("app-repo-9-android", 9, "failed", "failed"),
            task("app-repo-9", 9, "running", ""),
            json!({"key": "other-9", "issue": 9, "repo": "other", "role": "worker",
                   "parent": null, "status": "done", "last_outcome": "success"}),
        ],
    );
    let (k, o) = lane_outcome(&st, "app-repo", 9, Some("ios"));
    assert_eq!(k.as_deref(), Some("app-repo-9-ios"));
    assert!(matches!(o, LaneOutcome::Passed(_)));
    assert!(matches!(
        lane_outcome(&st, "app-repo", 9, Some("android")).1,
        LaneOutcome::Failed(_)
    ));
    // The whole-issue lane ignores lane-suffixed tasks.
    assert_eq!(
        lane_outcome(&st, "app-repo", 9, None),
        (Some("app-repo-9".into()), LaneOutcome::Pending)
    );
    // Other issue or repo: nothing found yet.
    assert_eq!(
        lane_outcome(&st, "app-repo", 10, Some("ios")),
        (None, LaneOutcome::Pending)
    );
    assert_eq!(lane_outcome(&st, "nope", 9, Some("ios")).0, None);
    // A stalled outcome on a parked task is a failure; queued/held are pending;
    // an automatic transient retry in flight is still pending.
    let st = status(
        &[],
        vec![
            task("app-repo-1-ios", 1, "waiting", "stalled"),
            task("app-repo-2-ios", 2, "queued", ""),
            task("app-repo-3-ios", 3, "held", ""),
            json!({"key": "app-repo-4-ios", "issue": 4, "repo": "app-repo", "role": "worker",
                   "parent": null, "status": "failed", "last_outcome": "failed",
                   "retry_next_at": "2026-11-29T10:00:00Z"}),
            json!({"key": "app-repo-5-ios", "issue": 5, "repo": "app-repo", "role": "plan",
                   "parent": null, "status": "failed"}),
        ],
    );
    assert!(matches!(
        lane_outcome(&st, "app-repo", 1, Some("ios")).1,
        LaneOutcome::Failed(_)
    ));
    for n in [2, 3, 4, 5] {
        assert_eq!(
            lane_outcome(&st, "app-repo", n, Some("ios")).1,
            LaneOutcome::Pending,
            "{n}"
        );
    }
}

#[test]
fn parse_proof_lane_key_skips_a_numeric_sha_and_reads_round_suffixes() {
    assert_eq!(
        parse_proof_lane_key("mhost-347-3ea14be3-ios-r3"),
        Some(ProofLaneKey {
            issue: 347,
            lane: "ios",
            round: 3
        })
    );
    assert_eq!(
        parse_proof_lane_key("m1-347-3ea14be3-android-r2"),
        Some(ProofLaneKey {
            issue: 347,
            lane: "android",
            round: 2
        })
    );
    assert_eq!(
        parse_proof_lane_key("app-repo-11-ios"),
        Some(ProofLaneKey {
            issue: 11,
            lane: "ios",
            round: 1
        })
    );
    // 47835836 is an 8-digit sha, not the issue.
    assert_eq!(
        parse_proof_lane_key("mhost-345-47835836-ios"),
        Some(ProofLaneKey {
            issue: 345,
            lane: "ios",
            round: 1
        })
    );
    assert_eq!(
        parse_proof_lane_key("mhost-325-13046861-ios"),
        Some(ProofLaneKey {
            issue: 325,
            lane: "ios",
            round: 1
        })
    );
    assert_eq!(
        proof_lane_sha_token("m1-347-3ea14be3-android-r3"),
        Some("3ea14be3")
    );
    assert_eq!(
        proof_lane_sha_token("mhost-347-3ea14be3-ios-r3"),
        Some("3ea14be3")
    );
    assert_eq!(proof_lane_sha_token("app-repo-11-ios"), None);
    assert_eq!(parse_proof_lane_key("mhost-13a3e6e5-ios"), None);
    assert_eq!(parse_proof_lane_key("app-repo-9"), None);
    assert_eq!(parse_proof_lane_key("mhost-343-ios-request-fix"), None);
    let w = worker("m1", "");
    assert_eq!(
        view_for(
            &w,
            Some(&status(&["mhost-347-3ea14be3-ios-r3"], vec![])),
            &[],
            (12, 0)
        )
        .avail,
        Avail::ProofBusy
    );
}

#[test]
fn lane_outcome_reads_round_keys_null_issue_and_path_repos() {
    let path = "/Users/me/atr-repos/app-repo-atr";
    let st = status(
        &[],
        vec![
            cli_task("mhost-347-3ea14be3-ios-r3", path, "waiting", "success"),
            cli_task("mhost-347-3ea14be3-ios", path, "failed", "failed"),
            cli_task(
                "m1-347-3ea14be3-android-r2",
                "app-repo",
                "needs_attention",
                "",
            ),
            cli_task("m1-347-3ea14be3-android", "app-repo", "failed", "failed"),
            // Newer head is round 1 and is listed first. An older sha's
            // higher round later in the list must not hide it.
            cli_task(
                "m1-343-da465396-android",
                "ExampleOrg/app-repo",
                "needs_attention",
                "",
            ),
            cli_task(
                "m1-343-41e16a89-android-r5",
                "app-repo",
                "waiting",
                "success",
            ),
        ],
    );
    let (k, o) = lane_outcome(&st, "app-repo", 347, Some("ios"));
    assert_eq!(k.as_deref(), Some("mhost-347-3ea14be3-ios-r3"));
    assert!(matches!(o, LaneOutcome::Passed(_)));
    let (k, o) = lane_outcome(&st, "app-repo", 347, Some("android"));
    assert_eq!(k.as_deref(), Some("m1-347-3ea14be3-android-r2"));
    assert!(matches!(o, LaneOutcome::Failed(_)));
    let (k, o) = lane_outcome(&st, "app-repo", 343, Some("android"));
    assert_eq!(k.as_deref(), Some("m1-343-da465396-android"));
    assert!(matches!(o, LaneOutcome::Failed(_)), "{o:?}");
    // Empty repo is accepted when the key parses to this lane.
    let bare = status(
        &[],
        vec![
            json!({"key": "mhost-347-3ea14be3-ios-r3", "issue": null, "repo": "",
                    "role": "worker", "parent": null, "status": "waiting",
                    "last_outcome": "success"}),
        ],
    );
    assert_eq!(
        lane_outcome(&bare, "app-repo", 347, Some("ios"))
            .0
            .as_deref(),
        Some("mhost-347-3ea14be3-ios-r3")
    );
    // A different repo's task is not this lane.
    let other = status(
        &[],
        vec![cli_task(
            "mhost-347-3ea14be3-ios-r3",
            "other-app",
            "waiting",
            "success",
        )],
    );
    assert_eq!(lane_outcome(&other, "app-repo", 347, Some("ios")).0, None);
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
    statuses: Mutex<Vec<Status>>,
    fail_edit: Mutex<bool>,
    /// Issues GitHub has merged or closed. Anything else is open.
    not_open: Mutex<HashMap<i64, GhState>>,
    /// Every `state` lookup, by issue number.
    state_calls: Mutex<Vec<i64>>,
    /// GitHub does not answer `state`.
    fail_state: Mutex<bool>,
    /// The labels defined in the repo (`gh label list`). `None`: the list
    /// cannot be read. When set, adding a label not in it fails like `gh`.
    repo_labels: Mutex<Option<Vec<String>>>,
}

impl MockGh {
    fn issue(&self, repo: &str, n: i64, labels: &[&str]) {
        self.issues.lock().unwrap().push((
            repo.into(),
            HubIssue {
                number: n,
                title: format!("issue {n}"),
                labels: labels.iter().map(|s| s.to_string()).collect(),
                head_sha: String::new(),
                author: String::new(),
            },
        ));
    }

    fn pr(&self, repo: &str, n: i64, labels: &[&str], head_sha: &str) {
        self.issues.lock().unwrap().push((
            repo.into(),
            HubIssue {
                number: n,
                title: format!("pr {n}"),
                labels: labels.iter().map(|s| s.to_string()).collect(),
                head_sha: head_sha.into(),
                author: "codex-bot".into(),
            },
        ));
    }

    fn set_head_sha(&self, n: i64, sha: &str) {
        for (_, i) in self.issues.lock().unwrap().iter_mut() {
            if i.number == n {
                i.head_sha = sha.into();
            }
        }
    }

    fn set_labels(&self, n: i64, labels: &[&str]) {
        for (_, i) in self.issues.lock().unwrap().iter_mut() {
            if i.number == n {
                i.labels = labels.iter().map(|s| s.to_string()).collect();
            }
        }
    }

    /// Merge or close an issue. Like GitHub, its labels stay where they are.
    fn close(&self, n: i64, state: GhState) {
        self.not_open.lock().unwrap().insert(n, state);
    }

    fn reopen(&self, n: i64) {
        self.not_open.lock().unwrap().remove(&n);
    }

    fn is_open(&self, n: i64) -> bool {
        !self.not_open.lock().unwrap().contains_key(&n)
    }

    fn state_calls(&self, n: i64) -> usize {
        self.state_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|x| **x == n)
            .count()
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
            // `gh ... list --state open`
            .filter(|(r, i)| r == repo && i.has(label) && self.is_open(i.number))
            .map(|(_, i)| i.clone())
            .collect())
    }

    fn inspect(&self, repo: &str, issue: i64) -> Result<Option<HubIssue>> {
        Ok(self
            .issues
            .lock()
            .unwrap()
            .iter()
            .find(|(r, i)| r == repo && i.number == issue && self.is_open(issue))
            .map(|(_, i)| i.clone()))
    }

    fn state(&self, _: &str, issue: i64) -> Result<GhState> {
        self.state_calls.lock().unwrap().push(issue);
        if *self.fail_state.lock().unwrap() {
            anyhow::bail!("github down");
        }
        Ok(self
            .not_open
            .lock()
            .unwrap()
            .get(&issue)
            .copied()
            .unwrap_or(GhState::Open))
    }

    fn edit(&self, repo: &str, n: i64, add: &[String], remove: &[String]) -> Result<()> {
        if *self.fail_edit.lock().unwrap() {
            anyhow::bail!("boom");
        }
        if let Some(have) = self.repo_labels.lock().unwrap().as_ref() {
            if let Some(a) = add
                .iter()
                .find(|a| !have.iter().any(|h| h.eq_ignore_ascii_case(a)))
            {
                anyhow::bail!("failed to update issue {n}: '{a}' not found");
            }
        }
        self.edits
            .lock()
            .unwrap()
            .push((n, add.to_vec(), remove.to_vec()));
        for (r, i) in self.issues.lock().unwrap().iter_mut() {
            if r == repo && i.number == n {
                i.labels
                    .retain(|l| !remove.iter().any(|rem| rem.eq_ignore_ascii_case(l)));
                for a in add {
                    if !i.labels.iter().any(|l| l.eq_ignore_ascii_case(a)) {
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

    fn labels(&self, _: &str) -> Result<Vec<String>> {
        match self.repo_labels.lock().unwrap().as_ref() {
            Some(l) => Ok(l.clone()),
            None => anyhow::bail!("gh label list failed"),
        }
    }

    fn set_status(
        &self,
        _: &str,
        sha: &str,
        context: &str,
        state: &str,
        description: &str,
    ) -> Result<()> {
        if *self.fail_edit.lock().unwrap() {
            anyhow::bail!("boom");
        }
        self.statuses.lock().unwrap().push(Status {
            sha: sha.into(),
            context: context.into(),
            state: state.into(),
            description: description.into(),
        });
        Ok(())
    }
}

/// One commit status the hub set (#356).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Status {
    sha: String,
    context: String,
    state: String,
    description: String,
}

impl MockGh {
    /// The last state of each context on `sha`, like GitHub's combined view.
    fn status_of(&self, sha: &str, context: &str) -> Option<(String, String)> {
        self.statuses
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|s| s.sha == sha && s.context == context)
            .map(|s| (s.state.clone(), s.description.clone()))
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
    cancels: Mutex<Vec<String>>,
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

    fn cancel_local(&self, key: &str) -> bool {
        self.cancels.lock().unwrap().push(key.into());
        true
    }

    /// Thursday noon UTC: a weekday, like `now_hm`.
    fn now(&self) -> jiff::Timestamp {
        "2026-12-10T12:00:00Z".parse().unwrap()
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    cfg: Config,
    db: Db,
    gh: MockGh,
    st: MockStatus,
    act: MockAct,
    memo: placement::Memo,
    router_memo: router::Memo,
}

const REPO: &str = "acme/app-repo";

/// A hub that has run before: both workers are already known, so what they
/// show is adopted. [`new_rig`] is the first start on an empty state db.
fn rig(hub_extra: &str) -> Rig {
    let r = new_rig(hub_extra);
    super::import_history(&r.db, &r.cfg).unwrap();
    r
}

fn new_rig(hub_extra: &str) -> Rig {
    rig_with_hub(&format!(
        "intake_labels = [\"atr:go\", \"atr:code\"]\ncoding_labels = [\"atr:code\"]\n{hub_extra}"
    ))
}

/// The two workers of [`rig`]: `mhost` in the hub's process, `m1` remote.
const RIG_WORKERS: &str = r#"[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
runner_lock = true
"#;

/// [`new_rig`] with the whole `[hub]` body (after `enabled = true`) given.
fn rig_with_hub(hub_body: &str) -> Rig {
    rig_with_workers(hub_body, RIG_WORKERS)
}

/// [`rig_with_hub`] with the `[[worker]]` tables given. Each worker starts
/// idle.
fn rig_with_workers(hub_body: &str, workers: &str) -> Rig {
    // The hub's end-wake agent (no built-in default).
    let hub_body = if hub_body.contains("notify_agent =") {
        hub_body.to_string()
    } else {
        format!("notify_agent = \"app-team\"\n{hub_body}")
    };
    let dir = tempfile::tempdir().unwrap();
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "{p}"
github = "{REPO}"
label = "atr:mhost,atr:mhost:ios,atr:mhost:android"
[hub]
enabled = true
{hub_body}
{workers}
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
        memo: placement::Memo::new(),
        router_memo: router::Memo::new(),
    };
    for w in &r.cfg.workers {
        r.st.set(&w.name, Some(status(&[], vec![])));
    }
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
            memo: &self.memo,
            router_memo: &self.router_memo,
            gh_seen: GhSeen::default(),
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
        vec!["atr:mhost:ios".to_string(), "atr:m1:android".to_string()]
    );
    assert_eq!(edits[0].2, vec!["atr:go".to_string()]);
    assert_eq!(
        r.gh.labels(7),
        vec!["atr:m1:android", "atr:mhost:ios", "bug"]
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
    // mhost is busy now, so the second decision differs: both lanes to m1... make
    // mhost blocked so the stale labels stay valid, then check removal rules.
    r.st.set("mhost", None);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert_eq!(r.gh.labels(8), vec!["atr:m1:android", "atr:m1:ios"]);
    // Now flip: a stale label of another worker is removed in the same edit.
    r.gh.issue(REPO, 9, &["atr:go", "atr:mhost"]);
    r.st.set("mhost", Some(status(&[], vec![])));
    r.st.set("m1", None);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let labels = r.gh.labels(9);
    assert!(!labels.contains(&"atr:mhost".to_string()), "{labels:?}");
    assert!(!labels.contains(&"atr:go".to_string()));
    assert!(labels.contains(&"atr:mhost:ios".to_string()));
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
            "atr:mhost:ios".to_string(),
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
    r.st.set("m1", Some(status(&["app-repo-1-android"], vec![])));
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let labels = r.gh.labels(3);
    assert!(labels.contains(&"atr:code-class".to_string()), "{labels:?}");
    assert!(!labels.contains(&"atr:test".to_string()), "{labels:?}");
    assert!(labels.contains(&"atr:mhost".to_string()), "{labels:?}");
}

#[test]
fn coding_label_goes_whole_to_one_worker_with_a_plain_label() {
    let r = rig("");
    r.gh.issue(REPO, 3, &["atr:code"]);
    // m1 is running a proof: coding must go to mhost.
    r.st.set("m1", Some(status(&["app-repo-1-android"], vec![])));
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert_eq!(r.gh.labels(3), vec!["atr:mhost"]);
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
    r.st.set("mhost", None);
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
    // ios on mhost (local), android on m1 (remote).
    let l = r.lanes(11);
    assert_eq!(
        (l[0].lane.as_str(), l[0].worker.as_str()),
        ("android", "m1")
    );
    assert_eq!((l[1].lane.as_str(), l[1].worker.as_str()), ("ios", "mhost"));
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-11-ios", 11, "failed", "failed")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &["app-repo-11-android"],
            vec![task("app-repo-11-android", 11, "running", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(*r.act.retries.lock().unwrap(), vec!["app-repo-11-ios"]);
    let ios = &r.lanes(11)[1];
    assert_eq!((ios.state.as_str(), ios.tries), ("assigned", 1));
    assert!(r.act.wakes.lock().unwrap().is_empty(), "no wake mid-retry");
    // Fails again: final.
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.retries.lock().unwrap().len(), 1, "retried only once");
    assert_eq!(r.lanes(11)[1].state, "failed");
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].0, "app-team");
    assert!(wakes[0].2, "failure wake is urgent");
    assert!(
        wakes[0].1.contains("acme/app-repo#11 failed"),
        "{}",
        wakes[0].1
    );
    assert!(wakes[0]
        .1
        .contains("https://github.com/acme/app-repo/issues/11"));
    assert!(wakes[0].1.contains("ios: mhost failed"), "{}", wakes[0].1);
    // The other lane finishing later does not ping again.
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-11-android", 11, "waiting", "success")],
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
    // android is on m1. It fails; mhost is free, so the lane moves.
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-12-android", 12, "needs_attention", "failed")],
        )),
    );
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-12-ios"],
            vec![task("app-repo-12-ios", 12, "running", "")],
        )),
    );
    // mhost is running its own lane (proof busy), so no healthy worker to move
    // to: final fail, no retry elsewhere.
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.lanes(12)[0].state, "failed");
    assert!(
        r.act.retries.lock().unwrap().is_empty(),
        "never retry a remote in-process"
    );

    // Fresh issue where mhost is idle: the lane moves.
    let r = rig("");
    two_lane_issue(&r, 13);
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-13-android", 13, "failed", "failed")],
        )),
    );
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-13-ios", 13, "waiting", "success")],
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
        ("mhost", "atr:mhost:android", 1, "assigned")
    );
    assert!(r.gh.labels(13).contains(&"atr:mhost:android".to_string()));
    assert!(!r.gh.labels(13).contains(&"atr:m1:android".to_string()));
    assert!(
        r.act.wakes.lock().unwrap().is_empty(),
        "no wake after a move"
    );
    // The moved lane fails too: final, one wake.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                task("app-repo-13-ios", 13, "waiting", "success"),
                task("app-repo-13-android", 13, "failed", "failed"),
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
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-14-ios", 14, "waiting", "success")],
        )),
    );
    // android still pending: no wake yet.
    r.hub().outcome_tick().unwrap();
    assert!(r.act.wakes.lock().unwrap().is_empty());
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-14-android", 14, "done", "success")],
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
    // path repo on the mhost and short name on the remote worker.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                cli_task(
                    "mhost-347-3ea14be3-ios-r3",
                    "/tmp/app-repo-atr",
                    "waiting",
                    "success",
                ),
                cli_task(
                    "mhost-347-3ea14be3-ios",
                    "/tmp/app-repo-atr",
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
                    "m1-347-3ea14be3-android-r2",
                    "app-repo",
                    "needs_attention",
                    "",
                ),
                cli_task("m1-347-3ea14be3-android", "app-repo", "failed", "failed"),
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
    assert_eq!(wakes[0].0, "app-team");
    assert!(wakes[0].2, "needs_attention wake is urgent");
    assert!(
        wakes[0].1.contains("acme/app-repo#347 failed"),
        "{}",
        wakes[0].1
    );
    assert!(
        wakes[0].1.contains("m1-347-3ea14be3-android-r2"),
        "{}",
        wakes[0].1
    );
    assert!(
        wakes[0].1.contains("mhost-347-3ea14be3-ios-r3"),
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
    assert_eq!(ios.worker, "mhost");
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
        "mhost",
        Some(status(
            &[],
            vec![cli_task(
                "mhost-345-47835836-ios",
                "app-repo",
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
        "mhost",
        Some(status(
            &[],
            vec![cli_task("mhost-20-aabbccd-ios", "app-repo", "running", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert!(r.act.wakes.lock().unwrap().is_empty());
    assert_eq!(r.lanes(20)[0].state, "assigned");
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![cli_task(
                "mhost-20-aabbccd-ios",
                "app-repo",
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
            vec![cli_task("m1-20-aabbccd-android", "app-repo", "running", "")],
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
                "m1-20-aabbccd-android",
                "app-repo",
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
    let mut old = cli_task("mhost-333-2f906b8e-ios", "app-repo", "waiting", "success");
    old["updated"] = json!("2020-01-01T00:00:00Z");
    let mut old_and = cli_task(
        "m1-333-2f906b8e-android-r2",
        "app-repo",
        "waiting",
        "success",
    );
    old_and["updated"] = json!("2020-01-01T00:00:00Z");
    r.st.set("mhost", Some(status(&[], vec![old])));
    r.st.set("m1", Some(status(&[], vec![old_and])));
    r.hub().outcome_tick().unwrap();
    assert!(r.lanes(333).is_empty(), "history must not wake");
    assert!(r.act.wakes.lock().unwrap().is_empty());

    let mut fresh = cli_task("mhost-21-aabbccd-ios", "app-repo", "failed", "failed");
    fresh["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
    let mut fresh_and = cli_task("m1-21-aabbccd-android", "app-repo", "running", "");
    fresh_and["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
    r.st.set("mhost", Some(status(&[], vec![fresh])));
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
fn a_fresh_single_parked_lane_does_not_block_claim_but_a_fail_wakes() {
    let r = rig("");
    r.gh.issue(REPO, 347, &["atr:go"]);
    let mut parked = cli_task(
        "mhost-347-3ea14be3-ios-r3",
        "app-repo",
        "waiting",
        "success",
    );
    parked["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
    r.st.set("mhost", Some(status(&[], vec![parked])));
    r.st.set("m1", None);
    r.hub().outcome_tick().unwrap();
    assert!(
        r.lanes(347).is_empty(),
        "one parked proof lane must not open a cycle"
    );
    assert!(r.act.wakes.lock().unwrap().is_empty());
    assert_eq!(r.hub().intake_tick().unwrap(), 1, "claim must proceed");
    assert_eq!(r.lanes(347).len(), 2);
    assert!(r.gh.edits.lock().unwrap().iter().any(|(n, _, _)| *n == 347));

    let r = rig("");
    let mut failed = cli_task("mhost-22-aabbccd-ios", "app-repo", "waiting", "failed");
    failed["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
    r.st.set("mhost", Some(status(&[], vec![failed])));
    r.st.set("m1", None);
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    assert!(r.act.wakes.lock().unwrap()[0].2);
    assert_eq!(r.lanes(22)[0].state, "failed");
}

#[test]
fn labelled_list_unions_issues_and_pull_requests() {
    let issues = vec![HubIssue {
        number: 10,
        title: "issue".into(),
        labels: vec!["atr:test".into()],
        ..HubIssue::default()
    }];
    let prs = vec![
        HubIssue {
            number: 347,
            title: "pr".into(),
            labels: vec!["atr:test".into(), "owner:app-team".into()],
            head_sha: "abc1234def5678".into(),
            ..HubIssue::default()
        },
        HubIssue {
            number: 10,
            title: "same".into(),
            labels: vec!["extra".into()],
            ..HubIssue::default()
        },
    ];
    let merged = super::io::merge_hub_issues(issues, prs);
    assert_eq!(
        merged.iter().map(|i| i.number).collect::<Vec<_>>(),
        vec![10, 347]
    );
    assert!(merged[0].labels.iter().any(|l| l == "extra"));
    assert_eq!(merged[0].title, "issue");
    let issue_args = super::io::gh_labelled_list_args("issue", "o/r", "atr:test");
    let pr_args = super::io::gh_labelled_list_args("pr", "o/r", "atr:test");
    assert!(issue_args.starts_with(&["issue".into(), "list".into()]));
    assert!(pr_args.starts_with(&["pr".into(), "list".into()]));
    assert!(pr_args.iter().any(|a| a == "--label"));
    assert!(pr_args.iter().any(|a| a == "atr:test"));
}

#[test]
fn real_gh_list_reads_prs_when_issue_list_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let gh = dir.path().join("gh");
    let log_s = log.display().to_string().replace('\'', "");
    std::fs::write(
        &gh,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$1 $2" in
  "issue list") printf '%s\n' '[]' ;;
  "pr list") printf '%s\n' '[{{"number":347,"title":"lane","labels":[{{"name":"atr:test"}}]}}]' ;;
  *) exit 1 ;;
esac
"#,
            log = log_s,
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = std::fs::metadata(&gh).unwrap().permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&gh, p).unwrap();
    }
    let cfg = crate::config::parse_config_toml(
        r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
    )
    .unwrap();
    let api = RealGh {
        cfg: &cfg,
        config_path: &dir.path().join("config.toml"),
        gh: gh.display().to_string(),
    };
    let found = api.list("ExampleOrg/app-repo", "atr:test").unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].number, 347);
    assert!(found[0].has("atr:test"));
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(logged.contains("issue list"), "{logged}");
    assert!(logged.contains("pr list"), "{logged}");
    assert!(logged.contains("--label atr:test"), "{logged}");
}

#[test]
fn per_repo_notify_agent_overrides_the_hub_agent() {
    let mut r = rig("");
    r.cfg.repos[0].notify_agent = "operator".into();
    two_lane_issue(&r, 16);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-16-ios", 16, "waiting", "success")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-16-android", 16, "done", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].0, "operator");
}

#[test]
fn repo_without_notify_agent_falls_back_to_the_hub_agent() {
    let r = rig("");
    assert_eq!(r.cfg.hub_notify_agent(REPO), "app-team");
    assert_eq!(r.cfg.hub_notify_agent("other/unknown"), "app-team");
}

#[test]
fn repo_notify_agent_is_parsed_and_validated() {
    let ok = crate::config::parse_config_toml(
        "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n[[repo]]\nname=\"atr\"\npath=\"/tmp\"\ngithub=\"o/atr\"\nnotify_agent=\" operator \"\n",
    )
    .unwrap();
    assert_eq!(ok.hub_notify_agent("o/atr"), "operator");
    let bad = crate::config::parse_config_toml(
        "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n[[repo]]\nname=\"atr\"\npath=\"/tmp\"\ngithub=\"o/atr\"\nnotify_agent=\"a b\"\n",
    );
    assert!(bad.is_err());
}

#[test]
fn no_notify_agent_sends_no_wake_and_never_records_it_as_sent() {
    let r = rig("notify_agent = \"\"");
    assert_eq!(r.cfg.hub_notify_agent(REPO), "");
    r.gh.issue(REPO, 16, &["atr:code"]);
    r.hub().intake_tick().unwrap();
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-16", 16, "waiting", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert!(r.act.wakes.lock().unwrap().is_empty());
    let first = r.db.hub_wake(REPO, 16).unwrap();
    assert!(
        matches!(&first, Some((s, _)) if s == "pending"),
        "{first:?}"
    );
    for _ in 0..5 {
        r.hub().outcome_tick().unwrap();
    }
    assert_eq!(
        r.db.hub_wake(REPO, 16).unwrap(),
        Some(("gave_up".to_string(), WAKE_ATTEMPTS))
    );
    assert!(r.act.wakes.lock().unwrap().is_empty());
}

#[test]
fn a_failed_wake_is_retried_a_bounded_number_of_times() {
    let r = rig("");
    r.gh.issue(REPO, 15, &["atr:code"]);
    r.hub().intake_tick().unwrap();
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-15", 15, "waiting", "success")],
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
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-16-ios", 16, "running", "")],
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
    // Third miss: m1 is unreachable and mhost is busy running ios: final fail.
    r.hub().outcome_tick().unwrap();
    assert_eq!(a(&r).state, "failed");
    assert!(a(&r).detail.contains("unreachable"));
}

#[test]
fn a_pushed_pass_records_outcomes_but_never_counts_a_miss() {
    let r = rig("");
    two_lane_issue(&r, 18);
    r.st.set("m1", None);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-18-ios", 18, "done", "success")],
        )),
    );
    let lane = |r: &Rig, name: &str| r.lanes(18).into_iter().find(|l| l.lane == name).unwrap();
    // More early passes (a worker's pushed reports) than the miss limit: the
    // unreachable worker's lane is left alone, the reachable one is recorded.
    for _ in 0..(MISS_LIMIT + 2) {
        r.hub().outcome_tick_pushed().unwrap();
    }
    assert_eq!(
        (
            lane(&r, "android").state.as_str(),
            lane(&r, "android").misses
        ),
        ("assigned", 0)
    );
    assert_eq!(lane(&r, "ios").state, "passed");
    assert_eq!(lane(&r, "ios").task_key, "app-repo-18-ios");
    assert!(r.act.wakes.lock().unwrap().is_empty());
    // The scheduled poll still counts.
    r.hub().outcome_tick().unwrap();
    assert_eq!(lane(&r, "android").misses, 1);
}

/// A hub restart: a new `Hub` (fresh memos, nothing in memory) over the same
/// state db file (in `dir`, the first rig's directory), opened again.
fn restarted(dir: &std::path::Path, r: &Rig) -> Rig {
    let n = Rig {
        _dir: tempfile::tempdir().unwrap(),
        cfg: r.cfg.clone(),
        db: Db::open(&dir.join("s.db")).unwrap(),
        gh: MockGh {
            issues: Mutex::new(r.gh.issues.lock().unwrap().clone()),
            ..MockGh::default()
        },
        st: MockStatus::default(),
        act: MockAct::default(),
        memo: placement::Memo::new(),
        router_memo: router::Memo::new(),
    };
    n.st.set("mhost", Some(status(&[], vec![])));
    n.st.set("m1", Some(status(&[], vec![])));
    n
}

#[test]
fn hub_restart_resumes_in_flight_lanes_and_wakes_exactly_once() {
    let r = rig("");
    let dir = r._dir.path().to_path_buf();
    two_lane_issue(&r, 30);
    let running = |key: &str| Some(status(&[], vec![task(key, 30, "running", "")]));
    r.st.set("mhost", running("app-repo-30-ios"));
    r.st.set("m1", running("app-repo-30-android"));
    r.hub().outcome_tick().unwrap();
    assert!(r
        .lanes(30)
        .iter()
        .all(|l| l.state == "assigned" && !l.task_key.is_empty()));
    let labels = r.gh.labels(30);

    // Restart while both lanes run. The first pass after the start picks
    // them up from the db: still assigned, same workers, same task keys.
    let r2 = restarted(&dir, &r);
    r2.st.set("mhost", running("app-repo-30-ios"));
    r2.st.set("m1", running("app-repo-30-android"));
    r2.hub().outcome_tick().unwrap();
    assert_eq!(r2.lanes(30).len(), 2);
    assert_eq!(r2.lanes(30), r.lanes(30));
    // Not claimed a second time, no label edit, no wake.
    assert_eq!(r2.hub().intake_tick().unwrap(), 0);
    assert!(r2.gh.edits.lock().unwrap().is_empty());
    assert_eq!(r2.gh.labels(30), labels);
    assert!(r2.act.wakes.lock().unwrap().is_empty());

    // The hub is down while both lanes finish. After the next start the
    // outcomes are read from /status and the one end-wake goes out.
    let r3 = restarted(&dir, &r2);
    let done = |key: &str| Some(status(&[], vec![task(key, 30, "done", "success")]));
    r3.st.set("mhost", done("app-repo-30-ios"));
    r3.st.set("m1", done("app-repo-30-android"));
    r3.hub().outcome_tick().unwrap();
    assert_eq!(r3.lanes(30).len(), 2);
    assert!(r3.lanes(30).iter().all(|l| l.state == "passed"));
    let wakes = r3.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(wakes[0].1.contains("passed"), "{}", wakes[0].1);

    // Another restart never repeats the wake or reopens the cycle.
    let r4 = restarted(&dir, &r3);
    r4.st.set("mhost", done("app-repo-30-ios"));
    r4.st.set("m1", done("app-repo-30-android"));
    r4.hub().outcome_tick().unwrap();
    r4.hub().outcome_tick_pushed().unwrap();
    assert_eq!(r4.hub().intake_tick().unwrap(), 0);
    assert!(r4.act.wakes.lock().unwrap().is_empty());
    assert!(r4.lanes(30).iter().all(|l| l.state == "passed"));
}

#[test]
fn hub_restart_keeps_the_miss_count_and_the_ack_clock() {
    let r = rig("ack_timeout = \"3m\"");
    let dir = r._dir.path().to_path_buf();
    two_lane_issue(&r, 31);
    r.st.set("m1", None);
    r.hub().outcome_tick().unwrap();
    let android = |r: &Rig| {
        r.lanes(31)
            .into_iter()
            .find(|l| l.lane == "android")
            .unwrap()
    };
    assert_eq!(android(&r).misses, 1);
    let claimed = android(&r).created.clone();

    // Misses and the claim time are in the db, so a restart neither forgives
    // an unreachable worker nor restarts the ack deadline.
    let r2 = restarted(&dir, &r);
    r2.st.set("m1", None);
    r2.hub().outcome_tick().unwrap();
    assert_eq!(android(&r2).misses, 2);
    assert_eq!(android(&r2).created, claimed);
    assert_eq!(android(&r2).state, "assigned");
}

#[test]
fn retry_once_false_fails_immediately() {
    let r = rig("retry_once = false");
    two_lane_issue(&r, 17);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-17-ios", 17, "failed", "failed")],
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
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-18", 18, "done", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    // The app team labels it again: new cycle, new wake allowed.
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
        "mhost",
        Some(status(
            &[],
            vec![task(&format!("app-repo-{n}-ios"), n, "waiting", "success")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task(&format!("app-repo-{n}-android"), n, "done", "success")],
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
    assert!(r.gh.labels(23).contains(&"atr:mhost".to_string()));
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-23", 23, "done", "success")],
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
            "key": "app-repo-19-ios",
            "repo": "app-repo",
            "issue": 19,
            "role": "worker",
            "status": "done",
            "last_outcome": "success",
            "verdict": "PASS",
            "updated": "2026-11-30T10:00:00Z"
        }]
    });
    let (_, old_res) = lane_outcome_since(
        &st,
        "app-repo",
        19,
        Some("ios"),
        Some("2026-11-30T12:00:00Z"),
    );
    assert_eq!(old_res, LaneOutcome::Pending);
    let (_, new_res) = lane_outcome_since(
        &st,
        "app-repo",
        19,
        Some("ios"),
        Some("2026-11-30T09:00:00Z"),
    );
    assert!(matches!(new_res, LaneOutcome::Passed(_)));
}

// #246: a worker's `updated` moves on writes that are not a finish (its
// label poll rewrote it every few seconds), so a run from the cycle before
// read as this cycle's result. `finished_at` is what the hub compares.
#[test]
fn lane_outcome_since_reads_the_finish_time_not_the_last_write() {
    let task = |finished_at: Value, updated: &str| {
        serde_json::json!({
            "tasks": [{
                "key": "app-repo-19-ios",
                "repo": "app-repo",
                "issue": 19,
                "role": "worker",
                "status": "done",
                "last_outcome": "success",
                "verdict": "PASS",
                "updated": updated,
                "finished_at": finished_at,
            }]
        })
    };
    let since = Some("2026-11-30T12:00:00Z");
    let outcome = |st: &Value| lane_outcome_since(st, "app-repo", 19, Some("ios"), since).1;
    // Finished before the cycle began, row written after it.
    let stale = task(json!("2026-11-30T10:00:00Z"), "2026-11-30T12:30:00Z");
    assert_eq!(outcome(&stale), LaneOutcome::Pending);
    // Finished in this cycle.
    let fresh = task(json!("2026-11-30T12:10:00Z"), "2026-11-30T12:30:00Z");
    assert!(matches!(outcome(&fresh), LaneOutcome::Passed(_)));
    // A worker from before #246 reports no finish time: `updated`, as before.
    let old_worker = task(Value::Null, "2026-11-30T12:30:00Z");
    assert!(matches!(outcome(&old_worker), LaneOutcome::Passed(_)));
    let mut no_field = task(Value::Null, "2026-11-30T10:00:00Z");
    no_field["tasks"][0]
        .as_object_mut()
        .unwrap()
        .remove("finished_at");
    assert_eq!(outcome(&no_field), LaneOutcome::Pending);
}

#[test]
fn a_task_that_finished_long_ago_is_not_adopted_because_its_row_was_written_today() {
    let r = rig("");
    let now = crate::rfc3339::millis(jiff::Timestamp::now());
    // Failed in 2020; the worker's label poll rewrote `updated` just now.
    let mut old = cli_task("mhost-333-2f906b8e-ios", "app-repo", "failed", "failed");
    old["updated"] = json!(now);
    old["finished_at"] = json!("2020-01-01T00:00:00Z");
    r.st.set("mhost", Some(status(&[], vec![old])));
    r.st.set("m1", Some(status(&[], vec![])));
    r.hub().outcome_tick().unwrap();
    assert!(r.lanes(333).is_empty(), "history must not wake");
    assert!(r.act.wakes.lock().unwrap().is_empty());

    // The same failure, finished now, is caught.
    let mut fresh = cli_task("mhost-334-2f906b8e-ios", "app-repo", "failed", "failed");
    fresh["updated"] = json!(now);
    fresh["finished_at"] = json!(now);
    r.st.set("mhost", Some(status(&[], vec![fresh])));
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
}

fn backdate(r: &Rig, n: i64, lane: &str, secs: i64) {
    let mut l = r
        .lanes(n)
        .into_iter()
        .find(|l| l.lane == lane)
        .expect("lane");
    let t = jiff::Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_secs(secs))
        .unwrap();
    l.created = crate::rfc3339::millis(t);
    r.db.hub_update_lane(&l).unwrap();
}

#[test]
fn unacked_remote_lane_is_reassigned_after_the_ack_timeout() {
    let r = rig("");
    two_lane_issue(&r, 21);
    // m1 never shows a task for android; mhost is free and shows its ios pass.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-21-ios", 21, "waiting", "success")],
        )),
    );
    // Inside the window: still pending, no edit beyond the claim.
    let edits = r.gh.edits.lock().unwrap().len();
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.gh.edits.lock().unwrap().len(), edits);
    // Past the 3 minute default: moved to mhost.
    backdate(&r, 21, "android", 400);
    r.hub().outcome_tick().unwrap();
    let a = r
        .lanes(21)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!(
        (a.worker.as_str(), a.tries, a.state.as_str()),
        ("mhost", 1, "assigned")
    );
    assert!(a.detail.contains("no ack"), "{}", a.detail);
    assert!(r.gh.labels(21).contains(&"atr:mhost:android".to_string()));
    assert!(!r.gh.labels(21).contains(&"atr:m1:android".to_string()));
    // The new assignment gets a fresh deadline.
    r.hub().outcome_tick().unwrap();
    let a = r
        .lanes(21)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!((a.worker.as_str(), a.tries), ("mhost", 1));
}

/// #369: a worker whose label does not exist in the GitHub repo is never
/// given a lane there (GitHub would refuse the edit), and an ack-timeout move
/// goes to the next worker instead of failing on it.
#[test]
fn a_worker_whose_label_is_missing_in_the_repo_is_skipped_for_placement_and_moves() {
    // rhost comes first and has no load, so it would be picked first.
    let r = rig(r#"
[[worker]]
name = "rhost"
status_url = "https://rhost.example.ts.net/status"
"#);
    r.st.set("rhost", Some(status(&[], vec![])));
    *r.gh.repo_labels.lock().unwrap() = Some(
        [
            "atr:go",
            "atr:code",
            "atr:mhost",
            "atr:mhost:ios",
            "atr:mhost:android",
            "atr:m1",
            "atr:m1:ios",
            "atr:m1:android",
        ]
        .map(String::from)
        .to_vec(),
    );
    two_lane_issue(&r, 369);
    let lanes = r.lanes(369);
    assert!(
        lanes.iter().all(|l| l.worker != "rhost"),
        "rhost has no label in the repo: {lanes:?}"
    );
    let android = lanes.iter().find(|l| l.lane == "android").unwrap();
    assert_eq!(android.worker, "m1");
    // mhost finishes ios; m1 never acks android.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-369-ios", 369, "waiting", "success")],
        )),
    );
    backdate(&r, 369, "android", 400);
    r.hub().outcome_tick().unwrap();
    let a = r
        .lanes(369)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!(
        (a.worker.as_str(), a.tries, a.state.as_str()),
        ("mhost", 1, "assigned"),
        "{a:?}"
    );
    assert!(r.gh.labels(369).contains(&"atr:mhost:android".to_string()));
    assert!(r
        .gh
        .edits
        .lock()
        .unwrap()
        .iter()
        .all(|(_, add, _)| add.iter().all(|l| !l.starts_with("atr:rhost"))));

    // When the label list cannot be read, the hub works as before (the
    // worker is not skipped on a guess).
    *r.gh.repo_labels.lock().unwrap() = None;
    let gap = r.hub().missing_label_gap(REPO, "rhost", "atr:rhost");
    assert_eq!(gap, None);
}

#[test]
fn missing_label_gap_names_the_label_and_reads_the_list_once_a_tick() {
    let r = rig("");
    *r.gh.repo_labels.lock().unwrap() = Some(vec!["ATR:MHost".into()]);
    let hub = r.hub();
    assert_eq!(hub.missing_label_gap(REPO, "mhost", "atr:mhost"), None);
    assert_eq!(
        hub.missing_label_gap(REPO, "rhost", "atr:rhost").as_deref(),
        Some(format!("label atr:rhost does not exist on {REPO}").as_str())
    );
    // Same tick: the cached list answers even after GitHub changed.
    *r.gh.repo_labels.lock().unwrap() = Some(vec!["atr:rhost".into()]);
    assert!(hub.missing_label_gap(REPO, "rhost", "atr:rhost").is_some());
    // Next tick reads it again.
    assert_eq!(r.hub().missing_label_gap(REPO, "rhost", "atr:rhost"), None);
}

#[test]
fn a_task_on_the_worker_is_the_ack_and_ack_timeout_zero_disables_it() {
    let r = rig("");
    two_lane_issue(&r, 22);
    r.st.set(
        "m1",
        Some(status(
            &["app-repo-22-android"],
            vec![task("app-repo-22-android", 22, "running", "")],
        )),
    );
    backdate(&r, 22, "android", 400);
    r.hub().outcome_tick().unwrap();
    let a = r
        .lanes(22)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!((a.worker.as_str(), a.tries), ("m1", 0), "acked lane stays");

    let r = rig("ack_timeout = \"0\"");
    two_lane_issue(&r, 23);
    backdate(&r, 23, "android", 4000);
    r.hub().outcome_tick().unwrap();
    let a = r
        .lanes(23)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!((a.worker.as_str(), a.tries), ("m1", 0));
}

#[test]
fn unacked_lane_with_nowhere_to_go_fails_finally() {
    let r = rig("");
    two_lane_issue(&r, 24);
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-24-ios"],
            vec![task("app-repo-24-ios", 24, "running", "")],
        )),
    );
    backdate(&r, 24, "android", 400);
    r.hub().outcome_tick().unwrap();
    let a = r
        .lanes(24)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!(a.state, "failed");
    assert!(a.detail.contains("no ack"), "{}", a.detail);
}

#[test]
fn hub_restart_keeps_lanes_and_resumes_with_live_worker_runs() {
    let r = rig("");
    two_lane_issue(&r, 25);
    r.st.set(
        "m1",
        Some(status(
            &["app-repo-25-android"],
            vec![task("app-repo-25-android", 25, "running", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    // "Restart": a fresh Db handle on the same file, a fresh Hub.
    let path = r._dir.path().join("s.db");
    let db2 = Db::open(&path).unwrap();
    let before = db2.hub_lanes_for(REPO, 25).unwrap();
    assert_eq!(before.len(), 2, "lanes survive the restart");
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-25-android", 25, "waiting", "success")],
        )),
    );
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-25-ios", 25, "waiting", "success")],
        )),
    );
    let hub = Hub {
        cfg: &r.cfg,
        db: &db2,
        env: Env {
            gh: &r.gh,
            status: &r.st,
            act: &r.act,
        },
        memo: &r.memo,
        router_memo: &r.router_memo,
        gh_seen: GhSeen::default(),
    };
    hub.outcome_tick().unwrap();
    assert!(db2
        .hub_lanes_for(REPO, 25)
        .unwrap()
        .iter()
        .all(|l| l.state == "passed"));
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1, "one wake, no replay");
}

#[test]
fn hold_blocks_inside_the_window_and_the_weekend_uses_utc() {
    let held = worker(
        "laptop",
        "hold = true\ndaytime_only = true\nwindow = \"11:00-19:00\"\ntimezone = \"Europe/Vilnius\"\nweekends = false",
    );
    let tz = crate::tz::DisplayTz::parse("UTC").unwrap();
    let sat: jiff::Timestamp = "2026-12-12T10:00:00Z".parse().unwrap();
    let hm = held.zone_hm(sat, &tz);
    assert!(
        matches!(view_for_at(&held, Some(&status(&[], vec![])), &[], hm, Some(sat)).avail, Avail::Blocked(ref s) if s == "draining"),
        "a hold stays even inside the window"
    );
    let mut open = held.clone();
    open.hold = false;
    open.drain = false;
    assert!(
        matches!(view_for_at(&open, Some(&status(&[], vec![])), &[], hm, Some(sat)).avail, Avail::Blocked(ref s) if s == "weekend off")
    );
    let early: jiff::Timestamp = "2026-12-10T08:00:00Z".parse().unwrap();
    let hm = open.zone_hm(early, &tz);
    assert_eq!(hm, (10, 0), "10:00 in Europe/Vilnius (UTC+2 in December)");
    assert!(
        matches!(view_for_at(&open, Some(&status(&[], vec![])), &[], hm, Some(early)).avail, Avail::Blocked(ref s) if s == "outside its daytime window")
    );
    let noon: jiff::Timestamp = "2026-12-10T10:00:00Z".parse().unwrap();
    let hm = open.zone_hm(noon, &tz);
    assert_eq!(
        view_for_at(&open, Some(&status(&[], vec![])), &[], hm, Some(noon)).avail,
        Avail::Free
    );
}

#[test]
fn drained_worker_gets_no_new_lane_but_in_flight_lanes_are_still_followed() {
    let w = worker(
        "m1",
        "status_url=\"https://m1.example.ts.net/status\"\ndrain=true",
    );
    assert!(w.drain);
    let v = view_for(&w, Some(&status(&[], vec![])), &[], (12, 0));
    assert!(
        matches!(v.avail, Avail::Blocked(ref s) if s == "draining"),
        "{:?}",
        v.avail
    );

    // Hub-level: lane already on m1, m1 later drained in config; the lane is
    // still advanced from its /status and passes, it is not failed as "unreachable".
    let r = rig("");
    two_lane_issue(&r, 26);
    let mut cfg = r.cfg.clone();
    cfg.workers
        .iter_mut()
        .find(|w| w.name == "m1")
        .unwrap()
        .drain = true;
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-26-android", 26, "waiting", "success")],
        )),
    );
    let hub = Hub {
        cfg: &cfg,
        db: &r.db,
        env: Env {
            gh: &r.gh,
            status: &r.st,
            act: &r.act,
        },
        memo: &r.memo,
        router_memo: &r.router_memo,
        gh_seen: GhSeen::default(),
    };
    hub.outcome_tick().unwrap();
    let a = r
        .lanes(26)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!(a.state, "passed");
}

#[test]
fn owner_reassign_moves_a_running_remote_lane_and_reset_forgets_the_cycle() {
    let r = rig("");
    two_lane_issue(&r, 27);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-27-ios", 27, "waiting", "success")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &["app-repo-27-android"],
            vec![task("app-repo-27-android", 27, "running", "")],
        )),
    );
    assert_eq!(r.db.hub_request_reassign(REPO, 27).unwrap(), 2);
    r.hub().outcome_tick().unwrap();
    let a = r
        .lanes(27)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!((a.worker.as_str(), a.tries), ("mhost", 1));
    assert!(r.gh.labels(27).contains(&"atr:mhost:android".to_string()));

    assert!(r.db.hub_reset_issue(REPO, 27).unwrap() >= 2);
    assert!(r.lanes(27).is_empty());
}

#[test]
fn lane_outcome_treats_proof_hard_fail_as_failed() {
    let mut t1 = task(
        "app-repo-356-android",
        356,
        "failed",
        crate::config::PROOF_HARD_FAIL_OUTCOME,
    );
    t1["why"] = json!("proof hard flow failure: android stopped on customer.smoke smoke FAIL rc=1");
    let st1 = status(&[], vec![t1]);
    let (k1, o1) = lane_outcome(&st1, "app-repo", 356, Some("android"));
    assert_eq!(k1.as_deref(), Some("app-repo-356-android"));
    assert!(
        matches!(o1, LaneOutcome::Failed(ref msg) if msg.contains("stopped on customer.smoke")),
        "{o1:?}"
    );

    let t2 = task(
        "app-repo-356-android",
        356,
        "waiting",
        crate::config::PROOF_HARD_FAIL_OUTCOME,
    );
    let st2 = status(&[], vec![t2]);
    let (_, o2) = lane_outcome(&st2, "app-repo", 356, Some("android"));
    assert_eq!(
        o2,
        LaneOutcome::Failed(crate::config::PROOF_HARD_FAIL_OUTCOME.into())
    );
}

#[test]
fn ack_timeout_reassign_records_event_notifies_repo_agent_and_keeps_sig_stable() {
    let mut r = rig("");
    r.cfg.repos[0].notify_agent = "operator".into();
    two_lane_issue(&r, 350);
    // mhost finishes ios; m1 never claims android.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-350-ios", 350, "waiting", "success")],
        )),
    );
    backdate(&r, 350, "android", 400);
    r.hub().outcome_tick().unwrap();

    let a = r
        .lanes(350)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!(
        (a.worker.as_str(), a.tries, a.state.as_str()),
        ("mhost", 1, "assigned")
    );
    assert!(
        a.labels_sig.contains("atr:mhost:android"),
        "{}",
        a.labels_sig
    );
    assert!(!a.labels_sig.contains("atr:m1:android"), "{}", a.labels_sig);

    let events = r.db.hub_events_for(REPO, 350).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "ack_timeout_reassigned" && e.detail.contains("m1 -> mhost")),
        "{events:?}"
    );
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].0, "operator");
    assert!(!wakes[0].2, "reassign notice is non-urgent");
    assert!(
        wakes[0].1.contains("ack timeout; reassigned m1 -> mhost"),
        "{}",
        wakes[0].1
    );

    // Next intake_tick must NOT treat the updated label as a manual relabel.
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert_eq!(
        r.lanes(350)
            .into_iter()
            .find(|l| l.lane == "android")
            .unwrap()
            .worker,
        "mhost"
    );

    // Final completion still delivers the end-wake.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                task("app-repo-350-ios", 350, "waiting", "success"),
                task("app-repo-350-android", 350, "done", "success"),
            ],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), 2);
}

#[test]
fn ack_timeout_releases_unclaimed_lane_when_nowhere_to_move_and_notifies_agent() {
    let mut r = rig("");
    with_live_classes(&mut r);
    r.cfg.repos[0].notify_agent = "operator".into();
    r.gh.issue(REPO, 351, &["atr:test"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    // mhost is busy running ios; m1 never acks android.
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-351-ios"],
            vec![task("app-repo-351-ios", 351, "running", "")],
        )),
    );
    backdate(&r, 351, "android", 400);
    r.hub().outcome_tick().unwrap();

    let a = r
        .lanes(351)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!(a.state, "failed");
    assert!(a.detail.contains("released:"), "{}", a.detail);
    assert!(!r.gh.labels(351).contains(&"atr:m1:android".to_string()));
    assert!(!r.gh.labels(351).contains(&"atr:test".to_string()));

    let events = r.db.hub_events_for(REPO, 351).unwrap();
    assert!(
        events.iter().any(|e| e.kind == "ack_timeout_released"),
        "{events:?}"
    );
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].0, "operator");
    assert!(wakes[0].2, "release end-wake is urgent");
    assert!(wakes[0].1.contains("released:"), "{}", wakes[0].1);
}

#[test]
fn local_unacked_lane_also_times_out_and_moves_to_remote() {
    let r = rig("");
    two_lane_issue(&r, 352);
    // m1 finished android; mhost never started ios.
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-352-android", 352, "waiting", "success")],
        )),
    );
    backdate(&r, 352, "ios", 400);
    r.hub().outcome_tick().unwrap();
    let ios = r.lanes(352).into_iter().find(|l| l.lane == "ios").unwrap();
    assert_eq!(
        (ios.worker.as_str(), ios.tries, ios.state.as_str()),
        ("m1", 1, "assigned")
    );
    assert!(r.gh.labels(352).contains(&"atr:m1:ios".to_string()));
}

#[test]
fn open_cycle_past_max_age_expires_releases_labels_and_wakes() {
    let mut r = rig("cycle_max_age = \"1h\"");
    with_live_classes(&mut r);
    r.cfg.repos[0].notify_agent = "operator".into();
    r.gh.issue(REPO, 353, &["atr:test"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    // Both workers acked and running, so ack_timeout does not fire, but cycle_max_age does.
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-353-ios"],
            vec![task("app-repo-353-ios", 353, "running", "")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &["app-repo-353-android"],
            vec![task("app-repo-353-android", 353, "running", "")],
        )),
    );
    backdate(&r, 353, "ios", 3700);
    backdate(&r, 353, "android", 3700);

    r.hub().outcome_tick().unwrap();

    let lanes = r.lanes(353);
    assert!(lanes.iter().all(|l| l.state == "expired"), "{lanes:?}");
    assert_eq!(verdict(&lanes), Some("expired"));
    assert!(r.gh.labels(353).is_empty(), "{:?}", r.gh.labels(353));

    let events = r.db.hub_events_for(REPO, 353).unwrap();
    assert!(
        events.iter().any(|e| e.kind == "cycle_expired"),
        "{events:?}"
    );
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].0, "operator");
    assert!(wakes[0].2, "expired wake is urgent");
    assert!(wakes[0].1.contains("#353 expired"), "{}", wakes[0].1);

    // cycle_max_age = "0" disables expiry.
    let r2 = rig("cycle_max_age = \"0\"");
    two_lane_issue(&r2, 354);
    r2.st.set(
        "mhost",
        Some(status(
            &["app-repo-354-ios"],
            vec![task("app-repo-354-ios", 354, "running", "")],
        )),
    );
    r2.st.set(
        "m1",
        Some(status(
            &["app-repo-354-android"],
            vec![task("app-repo-354-android", 354, "running", "")],
        )),
    );
    backdate(&r2, 354, "ios", 99_999);
    backdate(&r2, 354, "android", 99_999);
    r2.hub().outcome_tick().unwrap();
    assert!(r2.lanes(354).iter().all(|l| l.state == "assigned"));

    // intake_tick also closes an untouched stale cycle instead of spinning forever.
    let r3 = rig("cycle_max_age = \"1h\"");
    two_lane_issue(&r3, 355);
    r3.gh
        .set_labels(355, &["atr:go", "atr:mhost:ios", "atr:m1:android"]);
    // Give it atr:test-like kept intake by re-seeding with intake label matching sig:
    let mut r4 = rig("cycle_max_age = \"1h\"");
    with_live_classes(&mut r4);
    r4.gh.issue(REPO, 356, &["atr:test"]);
    assert_eq!(r4.hub().intake_tick().unwrap(), 1);
    backdate(&r4, 356, "ios", 3700);
    backdate(&r4, 356, "android", 3700);
    assert_eq!(r4.hub().intake_tick().unwrap(), 0);
    assert!(r4.lanes(356).iter().all(|l| l.state == "expired"));
    let _ = r3;
}

#[test]
fn label_change_closes_open_cycle_and_starts_fresh_including_relabels() {
    let mut r = rig("");
    with_live_classes(&mut r);
    r.gh.pr(REPO, 350, &["atr:test"], "1111111aaaaaaaa");
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert_eq!(r.lanes(350).len(), 2);

    // Non-hub label ("bug") does NOT supersede the open cycle.
    r.gh.set_labels(350, &["atr:test", "atr:mhost:ios", "atr:m1:android", "bug"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.db.hub_events_for(REPO, 350).unwrap().is_empty());

    // Exact #350 case 1: operator removes worker labels and leaves atr:test.
    r.gh.set_labels(350, &["atr:test"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let events = r.db.hub_events_for(REPO, 350).unwrap();
    assert!(
        events.iter().any(|e| e.kind == "cycle_superseded"),
        "{events:?}"
    );
    assert_eq!(r.lanes(350).len(), 2);
    assert!(r.gh.labels(350).contains(&"atr:m1:android".to_string()));

    // Exact #350 / #174 case 2: operator adds atr:mhost:ios & atr:mhost:android while open.
    r.gh.set_labels(
        350,
        &[
            "atr:test",
            "atr:mhost:ios",
            "atr:mhost:android",
            "atr:m1:android",
        ],
    );
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(350);
    assert_eq!(lanes.len(), 2);
    assert!(
        lanes
            .iter()
            .all(|l| l.worker == "mhost" && l.state == "assigned"),
        "{lanes:?}"
    );
    assert!(!r.gh.labels(350).contains(&"atr:m1:android".to_string()));
    // Subsequent tick sees stable labels_sig and does not supersede again.
    assert_eq!(r.hub().intake_tick().unwrap(), 0);

    // Case 3: consumed intake label (atr:go), operator relabels with atr:m1:ios + atr:m1:android.
    let r2 = rig("");
    r2.gh.pr(REPO, 357, &["atr:go"], "2222222bbbbbbbb");
    assert_eq!(r2.hub().intake_tick().unwrap(), 1);
    assert!(!r2.gh.labels(357).contains(&"atr:go".to_string()));
    r2.gh
        .set_labels(357, &["atr:m1:ios", "atr:m1:android", "atr:mhost:ios"]);
    assert_eq!(r2.hub().intake_tick().unwrap(), 1);
    let lanes2 = r2.lanes(357);
    assert_eq!(lanes2.len(), 2);
    assert!(
        lanes2
            .iter()
            .all(|l| l.worker == "m1" && l.intake == "atr:go"),
        "{lanes2:?}"
    );
    assert!(!r2.gh.labels(357).contains(&"atr:mhost:ios".to_string()));

    // Case 4: stripping all hub labels closes the open cycle cleanly without re-claiming.
    r2.gh.set_labels(357, &["bug"]);
    assert_eq!(r2.hub().intake_tick().unwrap(), 0);
    assert!(r2.lanes(357).is_empty());
    assert!(r2
        .db
        .hub_events_for(REPO, 357)
        .unwrap()
        .iter()
        .any(|e| e.kind == "cycle_superseded"));
}

#[test]
fn new_head_sha_closes_open_cycle_and_starts_fresh_cycle() {
    // With kept class label (atr:test)
    let mut r = rig("");
    with_live_classes(&mut r);
    r.gh.pr(REPO, 360, &["atr:test"], "1111111aaaaaaaa");
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert_eq!(r.lanes(360)[0].head_sha, "1111111aaaaaaaa");

    // Push a new commit: old cycle closes with cycle_superseded and fresh cycle starts.
    r.gh.set_head_sha(360, "2222222bbbbbbbb");
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(360);
    assert_eq!(lanes.len(), 2);
    assert!(lanes
        .iter()
        .all(|l| l.head_sha == "2222222bbbbbbbb" && l.state == "assigned"));
    let events = r.db.hub_events_for(REPO, 360).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == "cycle_superseded" && e.detail.contains("new head sha")),
        "{events:?}"
    );

    // With consumed intake label (atr:go removed on claim): inspect detects new head SHA.
    let r2 = rig("");
    r2.gh.pr(REPO, 361, &["atr:go"], "aaaaaaa11111111");
    assert_eq!(r2.hub().intake_tick().unwrap(), 1);
    assert!(!r2.gh.labels(361).contains(&"atr:go".to_string()));
    r2.gh.set_head_sha(361, "bbbbbbb22222222");
    assert_eq!(r2.hub().intake_tick().unwrap(), 1);
    assert!(r2
        .lanes(361)
        .iter()
        .all(|l| l.head_sha == "bbbbbbb22222222" && l.intake == "atr:go"));
}

#[test]
fn new_head_sha_does_not_supersede_open_coding_cycle() {
    let mut r = rig("");
    with_live_classes(&mut r);
    r.gh.pr(REPO, 362, &["atr:code"], "1111111aaaaaaaa");
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert_eq!(r.lanes(362).len(), 1);
    assert_eq!(r.lanes(362)[0].kind, "coding");
    assert_eq!(r.lanes(362)[0].head_sha, "1111111aaaaaaaa");

    // The coding worker pushes its commit to the PR's head branch: head_sha
    // moves, and the hub must keep the open coding cycle instead of resetting
    // and re-claiming it (#512).
    r.gh.set_head_sha(362, "2222222bbbbbbbb");
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    let lanes = r.lanes(362);
    assert_eq!(lanes.len(), 1);
    assert_eq!(lanes[0].state, "assigned");
    assert_eq!(lanes[0].head_sha, "1111111aaaaaaaa");
    let events = r.db.hub_events_for(REPO, 362).unwrap();
    assert!(
        !events.iter().any(|e| e.kind == "cycle_superseded"),
        "{events:?}"
    );
}

#[test]
fn real_gh_parses_head_sha_and_inspects_pr_or_issue_and_closed_state() {
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
case "$1 $2 $3" in
  "issue list "*) printf '%s\n' '[]' ;;
  "pr list "*) printf '%s\n' '[{"number":350,"title":"pr","labels":[{"name":"atr:test"}],"headRefOid":"deadbeef1234"}]' ;;
  "pr view 350") printf '%s\n' '{"number":350,"title":"pr","labels":[{"name":"atr:test"}],"headRefOid":"cafe00001111","state":"OPEN"}' ;;
  "pr view 351") printf '%s\n' '{"number":351,"title":"merged","labels":[],"headRefOid":"cafe00001111","state":"MERGED"}' ;;
  "pr view 12") exit 1 ;;
  "issue view 12") printf '%s\n' '{"number":12,"title":"issue","labels":[{"name":"atr:go"}],"state":"OPEN"}' ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = std::fs::metadata(&gh).unwrap().permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&gh, p).unwrap();
    }
    let cfg = crate::config::parse_config_toml(
        "[[provider]]\nname=\"claude\"\nkind=\"claude\"\ncli=\"/bin/true\"\n",
    )
    .unwrap();
    let api = RealGh {
        cfg: &cfg,
        config_path: &dir.path().join("config.toml"),
        gh: gh.display().to_string(),
    };
    let listed = api.list("ExampleOrg/app-repo", "atr:test").unwrap();
    assert_eq!(listed[0].head_sha, "deadbeef1234");
    let pr = api.inspect("ExampleOrg/app-repo", 350).unwrap().unwrap();
    assert_eq!(pr.head_sha, "cafe00001111");
    assert!(api.inspect("ExampleOrg/app-repo", 351).unwrap().is_none());
    let issue = api.inspect("ExampleOrg/app-repo", 12).unwrap().unwrap();
    assert_eq!(issue.number, 12);
    assert_eq!(issue.head_sha, "");
}

// ---- compute-aware placement (#185) ----------------------------------

/// A worker `/status` that reports live compute and its own limits.
fn status_compute(load: f64, cores: u32, avail_mb: u64) -> Value {
    let mut st = status(&[], vec![]);
    st["host"] = json!({
        "waiting": null,
        "load": load,
        "cores": cores,
        "compute": {
            "cores": cores,
            "load1": load,
            "available_memory_mb": avail_mb,
            "total_memory_mb": 32768,
        },
        "limits": {"enabled": true, "max_load": 0.85, "min_memory_mb": 2048,
                   "min_memory_free_pct": 0, "max_heavy": 0},
        "heavy": {"atr": 0, "external": 0},
    });
    st
}

fn hub_cfg(extra: &str) -> crate::hub_config::HubConfig {
    crate::config::parse_config_toml(&format!(
        "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n[hub]\nenabled = true\n{extra}\n[[worker]]\nname=\"a\"\nlocal=true\n"
    ))
    .unwrap()
    .hub
}

fn placed_views(statuses: &[Value]) -> Vec<WorkerView> {
    let w = worker("a", "");
    statuses
        .iter()
        .map(|st| view_for(&w, Some(st), &[], (12, 0)))
        .collect()
}

#[test]
fn placement_picks_the_worker_with_the_most_headroom() {
    let hub = hub_cfg("");
    // 14-core hosts: busy (6.0), idle (1.0), medium (3.5). Coding adds 4 cores.
    let mut views = placed_views(&[
        status_compute(6.0, 14, 20_000),
        status_compute(1.0, 14, 20_000),
        status_compute(3.5, 14, 20_000),
    ]);
    let names = ["busy", "idle", "medium"];
    placement::constrain(&mut views, &names, REPO, &IntakeKind::Coding, &hub);
    assert!(views.iter().all(|v| v.avail == Avail::Free), "{views:?}");
    assert!(views[1].headroom > views[2].headroom && views[2].headroom > views[0].headroom);
    let d = decide(&IntakeKind::Coding, &views);
    assert_eq!(lanes_of(&d), vec![(None, 1)]);
    // Memory headroom counts too: the idle host is short on RAM.
    let mut views = placed_views(&[
        status_compute(3.0, 14, 30_000),
        status_compute(1.0, 14, 7_000),
    ]);
    placement::constrain(
        &mut views,
        &["roomy", "tight"],
        REPO,
        &IntakeKind::Coding,
        &hub,
    );
    assert_eq!(
        lanes_of(&decide(&IntakeKind::Coding, &views)),
        vec![(None, 0)]
    );
}

#[test]
fn placement_holds_when_every_worker_would_go_over_its_limits() {
    let hub = hub_cfg("");
    // A live host on 2026-12-02: load 31 on 14 cores. The other host is short on RAM.
    let mut views = placed_views(&[
        status_compute(31.0, 14, 20_000),
        status_compute(1.0, 10, 5_000),
    ]);
    let names = ["mhost", "m1"];
    placement::constrain(&mut views, &names, REPO, &IntakeKind::Coding, &hub);
    assert_eq!(decide(&IntakeKind::Coding, &views), Decision::Wait);
    let why = placement::wait_reason(&views, &names, &IntakeKind::Coding);
    assert!(why.starts_with("no worker under limits ("), "{why}");
    assert!(
        why.contains("mhost: projected load 2.50/core > 0.85"),
        "{why}"
    );
    assert!(
        why.contains("m1: projected memory 904 MiB < 2048 MiB"),
        "{why}"
    );
    // Light research (0.5 core / 512 MiB) still fits the second host.
    let mut views = placed_views(&[
        status_compute(31.0, 14, 20_000),
        status_compute(1.0, 10, 5_000),
    ]);
    placement::constrain(&mut views, &names, REPO, &IntakeKind::Research, &hub);
    assert_eq!(
        lanes_of(&decide(&IntakeKind::Research, &views)),
        vec![(None, 1)]
    );
}

#[test]
fn placement_counts_unstarted_hub_lanes_and_heavy_caps() {
    let hub = hub_cfg("");
    let w = worker("a", "");
    // 0.5/core now; two handed-over coding lanes (+8 cores) push it over.
    let lane = |n: i64| HubLane {
        repo: REPO.into(),
        issue: n,
        kind: "coding".into(),
        worker: "a".into(),
        state: "assigned".into(),
        ..HubLane::default()
    };
    let st = status_compute(7.0, 14, 30_000);
    let mut v = vec![view_for(&w, Some(&st), &[lane(1), lane(2)], (12, 0))];
    assert_eq!(v[0].pending.coding, 2);
    // CodingBusy because of its own lanes; projection blocks it outright.
    placement::constrain(&mut v, &["a"], REPO, &IntakeKind::Coding, &hub);
    assert!(
        matches!(&v[0].avail, Avail::Blocked(r) if r.contains("projected load")),
        "{v:?}"
    );
    // Heavy cap: external markers fill max_heavy on an idle host.
    let mut st = status_compute(0.5, 14, 30_000);
    st["host"]["limits"]["max_heavy"] = json!(2);
    st["host"]["heavy"] = json!({"atr": 0, "external": 2});
    let mut v = vec![view_for(&w, Some(&st), &[], (12, 0))];
    placement::constrain(&mut v, &["a"], REPO, &IntakeKind::Coding, &hub);
    assert!(
        matches!(&v[0].avail, Avail::Blocked(r) if r.contains("heavy runs full (2/2)")),
        "{v:?}"
    );
    // #508: a proof lane boots a simulator or emulator, so it is heavy too:
    // a worker at the cap gets no proof, and not a second lane.
    placement::constrain(&mut v, &["a"], REPO, &IntakeKind::Proof, &hub);
    assert!(
        matches!(&v[0].avail, Avail::Blocked(r) if r.contains("heavy runs full (2/2)")),
        "{v:?}"
    );
    st["host"]["heavy"] = json!({"atr": 0, "external": 1});
    let mut v = vec![view_for(&w, Some(&st), &[], (12, 0))];
    placement::constrain(&mut v, &["a"], REPO, &IntakeKind::Proof, &hub);
    assert!(!matches!(&v[0].avail, Avail::Blocked(_)), "{v:?}");
    assert!(!v[0].fits_two, "one heavy slot left: {v:?}");
    // An unstarted proof lane handed to it counts against the cap.
    let proof = HubLane {
        kind: "proof".into(),
        lane: "ios".into(),
        ..lane(3)
    };
    let mut v = vec![view_for(&w, Some(&st), &[proof], (12, 0))];
    assert_eq!(v[0].pending.proof, 1);
    placement::constrain(&mut v, &["a"], REPO, &IntakeKind::Coding, &hub);
    assert!(
        matches!(&v[0].avail, Avail::Blocked(r) if r.contains("heavy runs full (2/2)")),
        "{v:?}"
    );
}

#[test]
fn unstarted_review_lanes_count_as_research_not_coding() {
    let hub = hub_cfg("");
    let w = worker("a", "");
    let lane = |l: &str| HubLane {
        repo: REPO.into(),
        issue: 9,
        kind: "review".into(),
        lane: l.into(),
        worker: "a".into(),
        state: "assigned".into(),
        ..HubLane::default()
    };
    // 6 of 14 cores busy, heavy cap 2: two lanes counted as coding (+8
    // cores, 2 heavy) would block a coding claim; as research (+1) it fits.
    let mut st = status_compute(6.0, 14, 30_000);
    st["host"]["limits"]["max_heavy"] = json!(2);
    let lanes = [lane("review-cli"), lane("review-agy")];
    let mut v = vec![view_for(&w, Some(&st), &lanes, (12, 0))];
    assert_eq!(v[0].pending.research, 2);
    assert_eq!(v[0].pending.coding, 0);
    placement::constrain(&mut v, &["a"], REPO, &IntakeKind::Coding, &hub);
    assert!(
        !matches!(&v[0].avail, Avail::Blocked(r) if r.contains("projected load") || r.contains("heavy")),
        "{v:?}"
    );
    // A review fits two lanes on this host.
    let mut v = vec![view_for(&w, Some(&st), &[], (12, 0))];
    placement::constrain(&mut v, &["a"], REPO, &IntakeKind::Review, &hub);
    assert!(v[0].fits_two, "{v:?}");
}

#[test]
fn placement_respects_allowed_workers_and_time_windows() {
    let hub = hub_cfg(
        "[hub.allowed_workers]\n\"acme/app-repo\" = [\"mhost\", \"laptop\"]\ncoding = [\"laptop\", \"m1\"]\n",
    );
    assert_eq!(
        hub.allowed_for(REPO, "coding"),
        Some(vec!["laptop".to_string()])
    );
    assert_eq!(
        hub.allowed_for("acme/other", "proof"),
        None,
        "absent keys allow every worker"
    );
    let laptop = worker("laptop", "daytime_only = true\nwindow = \"09:00-17:00\"");
    let st = status_compute(0.5, 10, 20_000);
    let names = ["mhost", "laptop", "m1"];
    let views_at = |hm: (u32, u32)| {
        vec![
            view_for(&worker("mhost", ""), Some(&st), &[], hm),
            view_for(&laptop, Some(&st), &[], hm),
            view_for(&worker("m1", ""), Some(&st), &[], hm),
        ]
    };
    // Daytime: only the laptop is allowed for this repo's coding work.
    let mut v = views_at((12, 0));
    placement::constrain(&mut v, &names, REPO, &IntakeKind::Coding, &hub);
    assert_eq!(lanes_of(&decide(&IntakeKind::Coding, &v)), vec![(None, 1)]);
    // Night: the laptop is outside its window and nobody else is allowed.
    let mut v = views_at((22, 0));
    placement::constrain(&mut v, &names, REPO, &IntakeKind::Coding, &hub);
    assert_eq!(decide(&IntakeKind::Coding, &v), Decision::Wait);
    // The laptop, which may take it, is named with its reason; the two the
    // allow lists keep off this repo's coding work close the line together.
    assert_eq!(
        placement::wait_reason(&v, &names, &IntakeKind::Coding),
        "no worker under limits (laptop: outside its daytime window; \
         not allowed for acme/app-repo coding: mhost, m1)"
    );
}

/// #253, the rehearsal: `alpha` may run on m1 only and `beta` on mhost only.
/// A worker the repo may never use must not be named with its passing state
/// (draining, GitHub intake off) as if that were why the issue waits.
#[test]
fn wait_reason_names_the_allowed_workers_not_a_passing_state_of_the_others() {
    let hub =
        hub_cfg("[hub.allowed_workers]\n\"acme/alpha\" = [\"m1\"]\n\"acme/beta\" = [\"mhost\"]\n");
    let names = ["mhost", "m1"];
    let busy = status(&["other-1"], vec![]);
    let mut off = status(&[], vec![]);
    off["github_auth"] = json!({"level": "off", "configured": false});
    let reason = |repo: &str, mhost: &WorkerEntry, mini_st: &Value, m1_st: &Value| {
        let mut v = vec![
            view_for(mhost, Some(mini_st), &[], (12, 0)),
            view_for(&worker("m1", ""), Some(m1_st), &[], (12, 0)),
        ];
        placement::constrain(&mut v, &names, repo, &IntakeKind::Coding, &hub);
        assert_eq!(decide(&IntakeKind::Coding, &v), Decision::Wait);
        placement::wait_reason(&v, &names, &IntakeKind::Coding)
    };
    let draining = worker("mhost", "drain = true");
    let idle = status(&[], vec![]);
    // alpha waits for m1, which is busy. mhost is draining, and never its.
    assert_eq!(
        reason("acme/alpha", &draining, &idle, &busy),
        "no worker under limits (m1: busy (coding); not allowed for acme/alpha coding: mhost)"
    );
    // The same line once mhost is no longer draining.
    assert_eq!(
        reason("acme/alpha", &worker("mhost", ""), &idle, &busy),
        "no worker under limits (m1: busy (coding); not allowed for acme/alpha coding: mhost)"
    );
    // beta waits for mhost, which is draining. m1 has GitHub intake off, and
    // is never beta's.
    assert_eq!(
        reason("acme/beta", &draining, &idle, &off),
        "no worker under limits (mhost: draining; not allowed for acme/beta coding: m1)"
    );
    // The allowed worker's own state is still what is named when it is the
    // one with GitHub intake off.
    assert_eq!(
        reason("acme/alpha", &draining, &idle, &off),
        "no worker under limits (m1: GitHub intake off; not allowed for acme/alpha coding: mhost)"
    );
    // A list that names no worker of this hub: nobody is allowed, and it says so.
    let nobody = hub_cfg("[hub.allowed_workers]\n\"acme/alpha\" = [\"gone\"]\n");
    let mut v = vec![
        view_for(&draining, Some(&idle), &[], (12, 0)),
        view_for(&worker("m1", ""), Some(&busy), &[], (12, 0)),
    ];
    placement::constrain(&mut v, &names, "acme/alpha", &IntakeKind::Coding, &nobody);
    assert!(
        v.iter().all(|x| placement::is_not_allowed(&x.avail)),
        "{v:?}"
    );
    assert_eq!(
        placement::wait_reason(&v, &names, &IntakeKind::Coding),
        "no worker under limits (not allowed for acme/alpha coding: mhost, m1)"
    );
}

#[test]
fn placement_keeps_both_proof_lanes_off_a_host_without_room_for_two() {
    let hub = hub_cfg("");
    // One iOS+Android host: 3 cores per lane on 10 cores at load 2.0 → one
    // lane is 0.5/core, both would be 0.8/core (fits); at load 3.0 both = 0.9.
    let mut v = placed_views(&[status_compute(3.0, 10, 30_000)]);
    placement::constrain(&mut v, &["solo"], REPO, &IntakeKind::Proof, &hub);
    assert!(!v[0].fits_two);
    assert_eq!(decide(&IntakeKind::Proof, &v), Decision::Wait);
    let mut v = placed_views(&[status_compute(2.0, 10, 30_000)]);
    placement::constrain(&mut v, &["solo"], REPO, &IntakeKind::Proof, &hub);
    assert!(v[0].fits_two);
    assert_eq!(
        lanes_of(&decide(&IntakeKind::Proof, &v)),
        vec![(Some("ios"), 0), (Some("android"), 0)]
    );
}

#[test]
fn placement_off_or_old_workers_keep_todays_choice() {
    // No compute on /status (older worker): nothing is projected.
    let hub = hub_cfg("");
    let mut v = vec![v(Avail::Free, 2), v(Avail::Free, 0)];
    placement::constrain(&mut v, &["a", "b"], REPO, &IntakeKind::Coding, &hub);
    assert_eq!(lanes_of(&decide(&IntakeKind::Coding, &v)), vec![(None, 1)]);
    // placement = false: an overloaded worker is not blocked by projection.
    let off = hub_cfg("placement = false");
    let mut v = placed_views(&[status_compute(31.0, 14, 20_000)]);
    placement::constrain(&mut v, &["mhost"], REPO, &IntakeKind::Coding, &off);
    assert_eq!(v[0].avail, Avail::Free);
}

#[test]
fn hub_cost_config_overrides_defaults_and_rejects_bad_keys() {
    let hub = hub_cfg("[hub.cost.coding]\ncores = 1.5\nmemory_mb = 2048\n");
    assert_eq!(hub.costs.coding.cores, 1.5);
    assert_eq!(hub.costs.coding.memory_mb, 2048);
    assert_eq!(
        hub.costs.proof.memory_mb, 6144,
        "unset classes keep defaults"
    );
    let bad = crate::config::parse_config_toml(
        "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n[hub]\nenabled = true\n[hub.cost.gpu]\ncores = 1\n",
    );
    assert!(bad.is_err());
}

#[test]
fn intake_assigns_to_the_roomier_worker_and_records_the_wait_reason() {
    let r = rig("");
    // mhost is the local worker and listed first; m1 has far more headroom.
    r.st.set("mhost", Some(status_compute(10.0, 14, 20_000)));
    r.st.set("m1", Some(status_compute(1.0, 10, 20_000)));
    r.gh.issue(REPO, 41, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(41);
    assert_eq!(lanes.len(), 1);
    assert_eq!(lanes[0].worker, "m1");
    // Both overloaded now: the next issue stays unclaimed with a reason.
    r.st.set("mhost", Some(status_compute(31.0, 14, 20_000)));
    r.st.set("m1", Some(status_compute(9.0, 10, 20_000)));
    r.gh.issue(REPO, 42, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(42).is_empty());
    // Another hub's intake pass on the same repo must not wipe this hub's wait memo.
    let other = rig("");
    assert_eq!(other.hub().intake_tick().unwrap(), 0);
    let st = r.memo.status_json();
    let waits = st["waiting"].as_array().unwrap();
    let mine = waits
        .iter()
        .find(|w| w["issue"] == format!("{REPO}#42"))
        .expect("wait recorded");
    let why = mine["reason"].as_str().unwrap();
    assert!(why.contains("no worker under limits"), "{why}");
    assert!(why.contains("mhost: projected load"), "{why}");
    let lines = placement::status_lines(&st);
    assert!(
        lines.iter().any(|l| l.starts_with("hub waiting: ")),
        "{lines:?}"
    );
    // #484: each worker's memory says the installed RAM too.
    let workers = lines
        .iter()
        .find(|l| l.starts_with("hub workers: "))
        .expect("hub workers line");
    assert!(workers.contains(", 19.5 of 32 GB available ("), "{workers}");
}

/// #484: a worker that does not report its installed RAM keeps the short
/// form on the `atr status` line.
#[test]
fn status_lines_say_free_of_total_and_the_short_form_for_an_older_worker() {
    let st = json!({"workers": [
        {"name": "host-a", "state": "free",
         "compute": {"load_per_core": 0.2, "max_load": 0.85,
                     "available_memory_mb": 13414, "total_memory_mb": 49152}},
        {"name": "host-b", "state": "free",
         "compute": {"load_per_core": 0.1, "max_load": 0.85,
                     "available_memory_mb": 10240, "total_memory_mb": null}},
    ]});
    let lines = placement::status_lines(&st);
    assert_eq!(
        lines,
        vec![
            "hub workers: host-a free load 0.20/0.85 per core, 13.1 of 48 GB available (27%) · \
             host-b free load 0.10/0.85 per core, 10.0 GB available"
                .to_string()
        ]
    );
    // The hub reads the worker's own top-level field as well (additive).
    let mut old = status_compute(1.0, 4, 10_240);
    old["host"]["compute"]
        .as_object_mut()
        .unwrap()
        .remove("total_memory_mb");
    let c = placement::compute_from_status(&old).unwrap();
    assert_eq!(c.memory_text().as_deref(), Some("10.0 GB available"));
    old["host"]["total_memory_mb"] = json!(16384);
    let c = placement::compute_from_status(&old).unwrap();
    assert_eq!(
        c.memory_text().as_deref(),
        Some("10.0 of 16 GB available (62%)")
    );
}

// ------------------------------------------- repo -> worker routing (#216)

/// The fleet of #216: the hub host (`mhost`) and `m1` work on app-repo,
/// `rhost` works on the atr repo, which it calls `agent-task-runner` while the
/// hub calls it `atr`. The hub host's own `[[repo]] atr` still lists the
/// intake label, as a live host did.
const ATR_REPO: &str = "acme/agent-task-runner";

fn fleet_rig(hub_extra: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "{p}"
github = "{REPO}"
label = "atr:mhost,atr:mhost:ios,atr:mhost:android"
[[repo]]
name = "atr"
path = "{p}"
github = "{ATR_REPO}"
label = "atr:code"
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
{hub_extra}
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
[[worker]]
name = "rhost"
status_url = "https://rhost.example.ts.net/status"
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
        memo: placement::Memo::new(),
        router_memo: router::Memo::new(),
    };
    r.st.set("mhost", Some(fleet_status("mhost", vec![])));
    r.st.set("m1", Some(fleet_status("m1", vec![])));
    r.st.set("rhost", Some(fleet_status("rhost", vec![])));
    r
}

/// `/status` of one fleet host, with the `repos` rows it really reports.
fn fleet_status(worker: &str, tasks: Vec<Value>) -> Value {
    let mut st = status(&[], tasks);
    let lanes = |w: &str| format!("atr:{w},atr:{w}:ios,atr:{w}:android");
    st["repos"] = match worker {
        "mhost" => json!([
            {"name": "app-repo", "enabled": true, "mode": "direct", "github": REPO, "label": lanes("mhost")},
            {"name": "atr", "enabled": true, "mode": "direct", "github": ATR_REPO, "label": "atr:code"},
        ]),
        "m1" => json!([
            {"name": "app-repo", "enabled": true, "mode": "direct", "github": REPO, "label": lanes("m1")},
        ]),
        _ => json!([
            {"name": "agent-task-runner", "enabled": true, "mode": "direct", "github": ATR_REPO, "label": "atr:rhost"},
        ]),
    };
    st
}

fn backdate_in(r: &Rig, repo: &str, n: i64, lane: &str, secs: i64) {
    let mut l =
        r.db.hub_lanes_for(repo, n)
            .unwrap()
            .into_iter()
            .find(|l| l.lane == lane)
            .expect("lane");
    let t = jiff::Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_secs(secs))
        .unwrap();
    l.created = crate::rfc3339::millis(t);
    r.db.hub_update_lane(&l).unwrap();
}

const FLEET_ALLOWED: &str =
    "[hub.allowed_workers]\natr = [\"rhost\"]\napp-repo = [\"mhost\", \"m1\"]\n";

#[test]
fn view_blocks_a_worker_whose_github_intake_is_off() {
    let w = worker("rhost", "");
    let mut st = status(&[], vec![]);
    st["github_auth"] = json!({"level": "off", "configured": false});
    // Hand-over is a label its poller picks up: with GitHub intake off it
    // would never start, so it must not look free.
    assert_eq!(
        view_for(&w, Some(&st), &[], (12, 0)).avail,
        Avail::Blocked("GitHub intake off".into())
    );
    st["github_auth"] = json!({"level": "unknown", "configured": true});
    assert_eq!(view_for(&w, Some(&st), &[], (12, 0)).avail, Avail::Free);
}

/// #254: a wait that waiting will not end starts differently, so `atr status`
/// and the dashboard can tell it from machines that are only busy.
#[test]
fn a_wait_nobody_can_end_by_waiting_says_no_worker_can_take_it() {
    let names = ["mhost", "m1"];
    let idle = status(&[], vec![]);
    let busy = status(&["other-1"], vec![]);
    let mut off = idle.clone();
    off["github_auth"] = json!({"level": "off", "configured": false});
    let mut auth = idle.clone();
    auth["github_auth"] = json!({"level": "fail"});
    let mut paused = idle.clone();
    paused["intake_paused"] = json!(true);
    let mut gated = idle.clone();
    gated["host"]["waiting"] = json!("load 30.1 > 12");
    let mut locked = idle.clone();
    locked["runner_lock"]["held"] = json!(true);
    let view = |w: &WorkerEntry, st: Option<&Value>, hm| view_for(w, st, &[], hm);
    let m1 = worker("m1", "runner_lock = true");
    let noon = (12, 0);

    // Every reason `view_for` gives that needs a person, each beside a
    // draining worker: nobody can take the task.
    for (st, why) in [
        (Some(&off), "GitHub intake off"),
        (Some(&auth), "GitHub auth failing"),
        (Some(&paused), "intake paused"),
        (None, "unreachable"),
    ] {
        let v = vec![
            view(&worker("mhost", "drain = true"), Some(&idle), noon),
            view(&m1, st, noon),
        ];
        assert!(
            placement::nobody_can_take(&v, &IntakeKind::Coding),
            "{why}: {v:?}"
        );
        assert_eq!(
            placement::wait_line(&v, &names, &IntakeKind::Coding),
            format!("no worker can take it (mhost: draining; m1: {why})")
        );
    }
    let v = vec![view(&worker("mhost", "enabled = false"), Some(&idle), noon)];
    assert_eq!(
        placement::wait_line(&v, &["mhost"], &IntakeKind::Coding),
        "no worker can take it (mhost: disabled)"
    );

    // One worker that is only busy, over a limit, behind a runner lock or
    // outside its hours: the wait ends by itself and keeps the old words.
    let laptop = worker("m1", "daytime_only = true\nwindow = \"09:00-17:00\"");
    for (w, st, hm) in [
        (&m1, &busy, noon),
        (&m1, &gated, noon),
        (&m1, &locked, noon),
        (&laptop, &idle, (22, 0)),
    ] {
        let v = vec![
            view(&worker("mhost", "drain = true"), Some(&idle), noon),
            view(w, Some(st), hm),
        ];
        assert!(
            !placement::nobody_can_take(&v, &IntakeKind::Coding),
            "{v:?}"
        );
        let line = placement::wait_line(&v, &names, &IntakeKind::Coding);
        assert!(
            line.starts_with("no worker under limits (mhost: draining; m1: "),
            "{line}"
        );
    }

    // What `[hub.allowed_workers]` and a worker's own repo list rule out
    // needs a person too.
    let hub = hub_cfg("[hub.allowed_workers]\n\"acme/alpha\" = [\"m1\"]\n");
    let mut v = vec![
        view(&worker("mhost", ""), Some(&idle), noon),
        view(&m1, Some(&off), noon),
    ];
    placement::constrain(&mut v, &names, "acme/alpha", &IntakeKind::Coding, &hub);
    assert!(placement::nobody_can_take(&v, &IntakeKind::Coding), "{v:?}");
    let rhost = fleet_status("rhost", vec![]);
    for label in ["atr:rhost", "atr:rhost:ios"] {
        let repo = if label.ends_with("ios") {
            ATR_REPO
        } else {
            REPO
        };
        let gap = watch_gap(&rhost, repo, label).unwrap();
        let v = vec![WorkerView {
            avail: Avail::Blocked(gap.clone()),
            ..WorkerView::default()
        }];
        assert!(placement::nobody_can_take(&v, &IntakeKind::Coding), "{gap}");
    }
    let mut disabled_repo = rhost.clone();
    disabled_repo["repos"][0]["enabled"] = json!(false);
    let gap = watch_gap(&disabled_repo, ATR_REPO, "atr:rhost").unwrap();
    assert!(placement::nobody_can_take(
        &[WorkerView {
            avail: Avail::Blocked(gap),
            ..WorkerView::default()
        }],
        &IntakeKind::Coding
    ));
}

/// #254 through a whole intake pass: what the hub records for the dashboard.
#[test]
fn intake_records_a_wait_nobody_can_end_apart_from_a_busy_one() {
    let r = fleet_rig(FLEET_ALLOWED);
    let mut off = fleet_status("rhost", vec![]);
    off["github_auth"] = json!({"level": "off", "configured": false});
    r.st.set("rhost", Some(off));
    r.st.set(
        "mhost",
        Some(fleet_status(
            "mhost",
            vec![cli_task("x-1", "scratch", "running", "")],
        )),
    );
    r.st.set(
        "m1",
        Some(fleet_status(
            "m1",
            vec![cli_task("y-1", "scratch", "running", "")],
        )),
    );
    // The atr repo may only run on rhost, whose GitHub intake is off.
    r.gh.issue(ATR_REPO, 61, &["atr:code"]);
    // app-repo waits for mhost and m1, which are busy.
    r.gh.issue(REPO, 62, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    let st = r.memo.status_json();
    let reason = |issue: &str| {
        st["waiting"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["issue"] == issue)
            .unwrap_or_else(|| panic!("no wait for {issue} in {st}"))["reason"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let stuck = reason("acme/agent-task-runner#61");
    assert!(
        stuck.starts_with("no worker can take it (") && stuck.contains("rhost: GitHub intake off"),
        "{stuck}"
    );
    let busy = reason("acme/app-repo#62");
    assert!(
        busy.starts_with("no worker under limits (") && busy.contains("mhost: busy (coding)"),
        "{busy}"
    );
    // `atr status` prints the reason as recorded.
    let lines = placement::status_lines(&st);
    assert!(
        lines
            .iter()
            .any(|l| l
                .starts_with("hub waiting: acme/agent-task-runner#61 — no worker can take it (")),
        "{lines:?}"
    );
}

#[test]
fn watch_gap_reads_the_workers_own_repo_rows() {
    let st = fleet_status("rhost", vec![]);
    assert_eq!(watch_gap(&st, ATR_REPO, "atr:rhost"), None);
    // Slug and label compare without case.
    assert_eq!(watch_gap(&st, "ACME/Agent-Task-Runner", "ATR:RHOST"), None);
    assert_eq!(
        watch_gap(&st, REPO, "atr:rhost:android").as_deref(),
        Some("has no [[repo]] for acme/app-repo")
    );
    assert_eq!(
        watch_gap(&st, ATR_REPO, "atr:rhost:ios").as_deref(),
        Some("does not watch atr:rhost:ios on acme/agent-task-runner")
    );
    let mut off = st.clone();
    off["repos"][0]["enabled"] = json!(false);
    assert_eq!(
        watch_gap(&off, ATR_REPO, "atr:rhost").as_deref(),
        Some("its [[repo]] for acme/agent-task-runner is disabled")
    );
    // A shadow row is not the poller's.
    let mut shadow = st.clone();
    shadow["repos"][0]["mode"] = json!("shadow");
    assert!(watch_gap(&shadow, ATR_REPO, "atr:rhost").is_some());
    // An older worker reports no `repos`: trusted as configured.
    assert_eq!(watch_gap(&status(&[], vec![]), REPO, "atr:m1"), None);
}

#[test]
fn atr_code_lands_on_rhost_and_its_task_is_found_under_the_workers_repo_name() {
    let r = fleet_rig(FLEET_ALLOWED);
    r.gh.issue(ATR_REPO, 9, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.db.hub_lanes_for(ATR_REPO, 9).unwrap();
    assert_eq!(lanes.len(), 1);
    assert_eq!(
        (lanes[0].worker.as_str(), lanes[0].label.as_str()),
        ("rhost", "atr:rhost")
    );
    assert_eq!(r.gh.labels(9), vec!["atr:rhost"]);

    // rhost calls the repo `agent-task-runner`, the hub `atr`. The task is
    // still the lane's: it acks (no ack timeout) and then passes.
    let on_rhost = |st: &str| {
        json!({"key": "agent-task-runner-9", "issue": 9, "repo": "agent-task-runner",
               "role": "worker", "parent": null, "status": st, "last_outcome": "", "why": ""})
    };
    r.st.set(
        "rhost",
        Some(fleet_status("rhost", vec![on_rhost("running")])),
    );
    // Past the 3m ack timeout: without the name match this lane is released.
    backdate_in(&r, ATR_REPO, 9, "", 600);
    r.hub().outcome_tick().unwrap();
    let lane = &r.db.hub_lanes_for(ATR_REPO, 9).unwrap()[0];
    assert_eq!(
        (lane.state.as_str(), lane.task_key.as_str()),
        ("assigned", "agent-task-runner-9")
    );
    r.st.set("rhost", Some(fleet_status("rhost", vec![on_rhost("done")])));
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.db.hub_lanes_for(ATR_REPO, 9).unwrap()[0].state, "passed");
    assert!(r.db.hub_events_for(ATR_REPO, 9).unwrap().is_empty());
}

#[test]
fn app_proof_lanes_never_land_on_rhost() {
    let r = fleet_rig(FLEET_ALLOWED);
    r.gh.issue(REPO, 21, &["atr:go"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let mut on: Vec<String> = r.lanes(21).iter().map(|l| l.worker.clone()).collect();
    on.sort();
    assert_eq!(on, vec!["m1", "mhost"]);

    // mhost and m1 both down: the issue waits. rhost is idle and stays unused.
    r.gh.issue(REPO, 22, &["atr:go"]);
    r.st.set("mhost", None);
    r.st.set("m1", None);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(22).is_empty());
    assert_eq!(r.gh.labels(22), vec!["atr:go"]);
    let memo = r.memo.status_json();
    assert_eq!(
        wait_parts(&memo, "acme/app-repo#22"),
        "mhost: unreachable; m1: unreachable; not allowed for acme/app-repo proof: rhost"
    );

    // An unacked lane is not moved there either: it is released.
    r.st.set("mhost", Some(fleet_status("mhost", vec![])));
    r.st.set("m1", Some(fleet_status("m1", vec![])));
    for lane in ["ios", "android"] {
        backdate_in(&r, REPO, 21, lane, 600);
    }
    r.hub().outcome_tick().unwrap();
    assert!(
        r.lanes(21).iter().all(|l| l.worker != "rhost"),
        "{:?}",
        r.lanes(21)
    );
    assert!(r.gh.labels(21).iter().all(|l| !l.starts_with("atr:rhost")));
    let events = r.db.hub_events_for(REPO, 21).unwrap();
    assert!(
        events.iter().any(|e| e.kind == "ack_timeout_released"),
        "{events:?}"
    );
}

#[test]
fn a_worker_that_does_not_watch_the_repo_is_skipped_without_any_allow_list() {
    // No [hub.allowed_workers] at all. What each worker really polls decides.
    let r = fleet_rig("");
    r.gh.issue(REPO, 31, &["atr:code"]);
    r.gh.issue(ATR_REPO, 32, &["atr:code"]);
    // The first coding issue takes mhost or m1; rhost has no app-repo repo.
    // The atr one can only go to rhost: mhost watches `atr:code` there, not
    // `atr:mhost`, and m1 has no atr repo.
    assert_eq!(r.hub().intake_tick().unwrap(), 2);
    assert_ne!(r.lanes(31)[0].worker, "rhost");
    assert_eq!(r.db.hub_lanes_for(ATR_REPO, 32).unwrap()[0].worker, "rhost");

    // rhost busy: the next atr issue waits and says why per worker.
    r.gh.issue(ATR_REPO, 33, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    let memo = r.memo.status_json().to_string();
    assert!(
        memo.contains("does not watch atr:mhost on acme/agent-task-runner")
            && memo.contains("m1: has no [[repo]] for acme/agent-task-runner"),
        "{memo}"
    );
}

#[test]
fn a_worker_with_github_intake_off_is_not_handed_a_lane() {
    let r = fleet_rig(FLEET_ALLOWED);
    let mut st = fleet_status("rhost", vec![]);
    st["github_auth"] = json!({"level": "off", "configured": false});
    r.st.set("rhost", Some(st));
    r.gh.issue(ATR_REPO, 41, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.gh.edits.lock().unwrap().is_empty());
    assert_eq!(r.gh.labels(41), vec!["atr:code"]);
    let memo = r.memo.status_json();
    assert_eq!(
        wait_parts(&memo, "acme/agent-task-runner#41"),
        "rhost: GitHub intake off; not allowed for acme/agent-task-runner coding: mhost, m1"
    );
}

/// What a recorded wait says per worker: the text inside the brackets of
/// `hub_placement.waiting[].reason` for `issue` (`owner/repo#N`).
fn wait_parts(memo: &Value, issue: &str) -> String {
    let reason = memo["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["issue"] == issue)
        .and_then(|w| w["reason"].as_str())
        .unwrap_or_else(|| panic!("no wait for {issue} in {memo}"));
    reason
        .split_once(" (")
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("no bracketed part in {reason:?}"))
        .to_string()
}

/// #253 through a whole intake pass: the reason the hub records (and `atr
/// status`, `/status` and the dashboard show) while a worker is draining or
/// has GitHub intake off.
#[test]
fn a_draining_or_intake_off_worker_is_not_the_reason_for_a_repo_it_never_takes() {
    let r = fleet_rig(FLEET_ALLOWED);
    let reason = |r: &Rig, issue: &str| wait_parts(&r.memo.status_json(), issue);
    // mhost is draining and m1 is busy: app-repo waits for those two. rhost
    // has GitHub intake off, which is not why: it never takes app-repo.
    let mut cfg = r.cfg.clone();
    cfg.workers[0].drain = true;
    let r = Rig { cfg, ..r };
    r.st.set(
        "m1",
        Some(fleet_status(
            "m1",
            vec![cli_task("x-1", "scratch", "running", "")],
        )),
    );
    let mut off = fleet_status("rhost", vec![]);
    off["github_auth"] = json!({"level": "off", "configured": false});
    r.st.set("rhost", Some(off));
    r.gh.issue(REPO, 51, &["atr:code"]);
    r.gh.issue(ATR_REPO, 52, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert_eq!(
        reason(&r, "acme/app-repo#51"),
        "mhost: draining; m1: busy (coding); not allowed for acme/app-repo coding: rhost"
    );
    // The atr repo waits for rhost alone. mhost draining is not its reason.
    assert_eq!(
        reason(&r, "acme/agent-task-runner#52"),
        "rhost: GitHub intake off; not allowed for acme/agent-task-runner coding: mhost, m1"
    );

    // No allow list: what each worker watches decides, and a draining worker
    // without the repo says that too, not "draining" alone.
    let r = fleet_rig("");
    let mut cfg = r.cfg.clone();
    cfg.workers[1].drain = true; // m1: has no atr repo at all
    let r = Rig { cfg, ..r };
    r.st.set(
        "rhost",
        Some(fleet_status(
            "rhost",
            vec![cli_task("y-1", "scratch", "running", "")],
        )),
    );
    r.gh.issue(ATR_REPO, 53, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    // #306: `draining` stays in front, because that is what the worker list
    // and the dashboard show for m1; the part in brackets says that ending
    // the drain would not make it take this repo.
    assert_eq!(
        reason(&r, "acme/agent-task-runner#53"),
        "mhost: does not watch atr:mhost on acme/agent-task-runner; \
         m1: draining (has no [[repo]] for acme/agent-task-runner); rhost: busy (coding)"
    );
    // The same worker draining for a repo it does watch still reads draining.
    r.gh.issue(REPO, 54, &["atr:code"]);
    r.st.set(
        "mhost",
        Some(fleet_status(
            "mhost",
            vec![cli_task("z-1", "scratch", "running", "")],
        )),
    );
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert_eq!(
        reason(&r, "acme/app-repo#54"),
        "mhost: busy (coding); m1: draining; rhost: has no [[repo]] for acme/app-repo"
    );
}

#[test]
fn a_proof_worker_that_watches_one_lane_label_only_gets_that_lane() {
    let r = fleet_rig("");
    // Config order alone would put iOS on mhost and Android on m1.
    let mut mhost = fleet_status("mhost", vec![]);
    mhost["repos"][0]["label"] = json!("atr:mhost,atr:mhost:android");
    r.st.set("mhost", Some(mhost));
    let mut m1 = fleet_status("m1", vec![]);
    m1["repos"][0]["label"] = json!("atr:m1,atr:m1:ios");
    r.st.set("m1", Some(m1));
    r.gh.issue(REPO, 51, &["atr:go"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let mut got: Vec<(String, String)> = r
        .lanes(51)
        .iter()
        .map(|l| (l.lane.clone(), l.worker.clone()))
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("android".to_string(), "mhost".to_string()),
            ("ios".to_string(), "m1".to_string())
        ]
    );
}

#[test]
fn a_hand_applied_label_of_a_disallowed_worker_is_removed_and_the_cycle_kept() {
    let r = fleet_rig(FLEET_ALLOWED);
    r.gh.issue(REPO, 61, &["atr:go"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let before = r.lanes(61);
    let mut labels: Vec<String> = r.gh.labels(61);
    labels.push("atr:rhost:android".into());
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    r.gh.set_labels(61, &refs);

    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(
        !r.gh.labels(61).contains(&"atr:rhost:android".to_string()),
        "{:?}",
        r.gh.labels(61)
    );
    let after = r.lanes(61);
    assert_eq!(after.len(), 2);
    for (a, b) in before.iter().zip(&after) {
        assert_eq!(
            (&a.worker, &a.label, &a.state),
            (&b.worker, &b.label, &b.state)
        );
    }
    let events = r.db.hub_events_for(REPO, 61).unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].kind, "worker_not_allowed");
    assert!(events[0].detail.contains("atr:rhost:android"), "{events:?}");
    // Nothing left to remove on the next poll.
    let edits = r.gh.edits.lock().unwrap().len();
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert_eq!(r.gh.edits.lock().unwrap().len(), edits);

    // An allowed worker's label is still adopted as before.
    let mut labels: Vec<String> = r.gh.labels(61);
    labels.retain(|l| l != "atr:m1:android" && l != "atr:m1:ios");
    for l in ["atr:mhost:ios", "atr:mhost:android"] {
        if !labels.iter().any(|x| x == l) {
            labels.push(l.into());
        }
    }
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    r.gh.set_labels(61, &refs);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert!(r.lanes(61).iter().all(|l| l.worker == "mhost"));
}

fn router_rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[provider]]
name = "agy"
kind = "agy"
cli = "/bin/true"
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
[[provider]]
name = "spark"
kind = "opencode"
preset = "spark"
cli = "/bin/true"

[labels."atr:code"]
providers = ["claude", "agy", "grok", "spark"]
strict = true

[labels."atr:test"]
providers = ["claude", "grok", "agy", "spark"]
strict = true

[[repo]]
name = "app-repo"
path = "{p}"
github = "{REPO}"
label = "atr:mhost,atr:mhost:ios,atr:mhost:android"

[hub]
enabled = true
intake_labels = ["atr:go", "atr:code", "atr:research"]
coding_labels = ["atr:code"]
research_labels = ["atr:research"]
coding_class_label = "atr:code"

[[worker]]
name = "mhost"
local = true

[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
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
        memo: placement::Memo::new(),
        router_memo: router::Memo::new(),
    };
    r.st.set("mhost", Some(status_compute(1.0, 10, 20_000)));
    r.st.set("m1", Some(status_compute(1.0, 10, 20_000)));
    r
}

#[test]
fn smart_router_avoids_overloaded_worker_and_waits_when_all_over_limit() {
    let r = router_rig();
    // mhost is over its #185 load limit; m1 is well under limits.
    r.st.set("mhost", Some(status_compute(30.0, 14, 20_000)));
    r.st.set("m1", Some(status_compute(1.0, 10, 20_000)));
    r.gh.issue(REPO, 101, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(101);
    assert_eq!(lanes.len(), 1);
    assert_eq!(lanes[0].worker, "m1", "overloaded mhost must not be chosen");
    assert!(
        lanes[0].route_reason.contains("tier=hard")
            && lanes[0].route_reason.contains("claude")
            && lanes[0].route_reason.contains("m1"),
        "{}",
        lanes[0].route_reason
    );

    // Now BOTH workers are over their #185 load/memory limits: issue stays
    // queued (unclaimed) with a visible reason in both memos.
    // Give m1 plenty of cores so load passes and the memory limit is what trips.
    r.st.set("mhost", Some(status_compute(30.0, 14, 20_000)));
    r.st.set("m1", Some(status_compute(1.0, 20, 1000))); // under 4096 MiB coding cost + min_memory
    r.gh.issue(REPO, 102, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(102).is_empty(), "must remain queued/unclaimed");
    assert!(
        r.gh.labels(102).contains(&"atr:code".to_string()),
        "intake label must remain"
    );
    let wait_st = r.memo.status_json();
    let w = wait_st["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["issue"] == format!("{REPO}#102"))
        .expect("placement wait reason");
    let why = w["reason"].as_str().unwrap();
    assert!(why.contains("mhost: projected load"), "{why}");
    assert!(why.contains("m1: projected memory"), "{why}");

    let r_st = r.router_memo.status_json();
    let rd = r_st["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["issue"] == format!("{REPO}#102"))
        .expect("router wait decision");
    assert!(rd["worker"].is_null());
    assert!(
        rd["reason"]
            .as_str()
            .unwrap()
            .contains("no worker under limits"),
        "{rd}"
    );
}

#[test]
fn smart_router_easy_picks_spark_quota_skips_windows_and_retry_escalates() {
    let r = router_rig();

    // 1) Easy task picks spark first within the class list.
    r.gh.issue(REPO, 110, &["atr:code", "difficulty:easy"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(110);
    assert_eq!(lanes.len(), 1);
    assert!(
        lanes[0].route_reason.contains("tier=easy -> spark"),
        "{}",
        lanes[0].route_reason
    );

    // 2) Hard task when claude 5h is over threshold skips claude and picks agy (Gemini id).
    let mut st_quota = status_compute(1.0, 10, 20_000);
    st_quota["plan_usage"] = json!([
        {"provider": "claude", "metric": "five_hour", "pct": 95.0, "status": "ok", "resets_at": "2099-01-01T00:00:00Z"},
        {"provider": "claude", "metric": "seven_day", "pct": 20.0, "status": "ok", "resets_at": "2099-01-01T00:00:00Z"},
        {"provider": "agy", "metric": "gemini_5h", "pct": 10.0, "status": "ok", "resets_at": "2099-01-01T00:00:00Z"},
        {"provider": "agy", "metric": "gemini_7d", "pct": 12.0, "status": "ok", "resets_at": "2099-01-01T00:00:00Z"}
    ]);
    r.st.set("mhost", Some(st_quota.clone()));
    r.st.set("m1", Some(st_quota));
    r.gh.issue(REPO, 111, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes111 = r.lanes(111);
    assert_eq!(lanes111.len(), 1);
    assert!(
        lanes111[0]
            .route_reason
            .contains("agy/gemini-pro-orchestrator-neon")
            && lanes111[0].route_reason.contains("claude: 5h 95%>=90%"),
        "{}",
        lanes111[0].route_reason
    );

    // 3) Remote failure moves the lane and escalates difficulty one tier (easy -> normal).
    let r2 = router_rig();
    r2.st.set("mhost", Some(status_compute(12.0, 14, 20_000))); // busy/less headroom -> picks m1 first
    r2.st.set("m1", Some(status_compute(1.0, 10, 20_000)));
    r2.gh.issue(REPO, 112, &["atr:research", "difficulty:easy"]);
    assert_eq!(r2.hub().intake_tick().unwrap(), 1);
    let initial = r2.lanes(112);
    assert_eq!(initial[0].worker, "m1");
    assert!(
        initial[0].route_reason.contains("tier=easy -> spark"),
        "{}",
        initial[0].route_reason
    );
    // Now m1 fails the task and mhost is free -> move escalates tier to normal (off spark -> claude).
    let mut m1_fail = status_compute(1.0, 10, 20_000);
    m1_fail["tasks"] = json!([task("app-repo-112", 112, "failed", "error")]);
    r2.st.set("m1", Some(m1_fail));
    r2.st.set("mhost", Some(status_compute(1.0, 14, 20_000)));
    r2.hub().outcome_tick().unwrap();
    let moved = r2.lanes(112);
    assert_eq!(moved[0].worker, "mhost");
    assert_eq!(moved[0].tries, 1);
    assert!(
        moved[0]
            .route_reason
            .contains("tier=normal (escalated from easy, retry 1) -> claude"),
        "{}",
        moved[0].route_reason
    );
}

#[test]
fn smart_router_strict_provider_model_pin_bypasses_router() {
    let r = router_rig();
    let mut st = status_compute(1.0, 10, 20_000);
    // Even with claude 5h at 99% and difficulty:easy, strict pin wins!
    st["plan_usage"] = json!([
        {"provider": "claude", "metric": "five_hour", "pct": 99.0, "status": "ok", "resets_at": "2099-01-01T00:00:00Z"}
    ]);
    r.st.set("mhost", Some(st.clone()));
    r.st.set("m1", Some(st));
    r.gh.issue(
        REPO,
        120,
        &[
            "atr:code",
            "difficulty:easy",
            "provider:claude",
            "model:claude-opus-5-5",
        ],
    );
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(120);
    assert_eq!(lanes.len(), 1);
    assert!(
        lanes[0]
            .route_reason
            .contains("strict pin: provider=claude model=claude-opus-5-5 (router bypassed"),
        "{}",
        lanes[0].route_reason
    );
    let r_st = r.router_memo.status_json();
    let d = r_st["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["issue"] == format!("{REPO}#120"))
        .expect("router decision");
    assert_eq!(d["bypassed"], true);
    assert_eq!(d["provider"], "claude");
    assert_eq!(d["model"], "claude-opus-5-5");
}

// ------------------------------------------------- first start (#234)

fn fresh_task(key: &str, st: &str, outcome: &str) -> Value {
    let mut t = cli_task(key, "app-repo", st, outcome);
    t["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
    t
}

/// What the workers held when the hub host hub first started on v0.1.75: a
/// passed pair, failed lanes, lanes parked on `needs_attention`, idle ones.
/// All updated inside the 24 hour window, so nothing but the baseline
/// keeps them from being adopted.
fn leftover_tasks(r: &Rig) {
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                fresh_task("mhost-343-1111111-ios", "waiting", "success"),
                fresh_task("mhost-344-2222222-ios", "failed", "failed"),
                fresh_task("mhost-356-3333333-ios", "needs_attention", ""),
                fresh_task("mhost-345-4444444-ios", "waiting", ""),
            ],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![
                fresh_task("m1-343-1111111-android", "done", "success"),
                fresh_task("m1-347-5555555-android", "waiting", "failed"),
                fresh_task("m1-363-6666666-android", "needs_attention", ""),
                fresh_task("m1-354-7777777-android", "waiting", ""),
            ],
        )),
    );
}

fn nothing_happened(r: &Rig) {
    assert!(
        r.act.wakes.lock().unwrap().is_empty(),
        "no end-wake: {:?}",
        r.act.wakes.lock().unwrap()
    );
    assert!(r.db.hub_all_lanes().unwrap().is_empty(), "no cycle");
    assert!(r.act.retries.lock().unwrap().is_empty());
    assert!(r.gh.edits.lock().unwrap().is_empty());
    assert!(r.gh.comments.lock().unwrap().is_empty());
}

#[test]
fn leftover_tasks_would_wake_a_hub_that_adopts_them() {
    // The control for the tests below: without the baseline these tasks
    // open cycles and wake (the v0.1.75 replay).
    let r = rig("");
    leftover_tasks(&r);
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    for n in [343, 344, 347, 356, 363] {
        assert!(
            wakes.iter().any(|w| w.1.contains(&format!("#{n} "))),
            "#{n} in {wakes:?}"
        );
    }
}

#[test]
fn a_new_state_db_does_not_adopt_or_wake_for_tasks_the_workers_already_show() {
    let r = new_rig("");
    leftover_tasks(&r);
    r.hub().outcome_tick().unwrap();
    nothing_happened(&r);
    // Later polls, a pushed report, an intake pass and a restart (a new Hub
    // over the same db) change nothing.
    r.hub().outcome_tick_pushed().unwrap();
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    for _ in 0..3 {
        r.hub().outcome_tick().unwrap();
    }
    nothing_happened(&r);
    // Even when the end-wake channel is down nothing is queued for later.
    assert!(r.db.hub_unwoken_issues().unwrap().is_empty());
    assert!(r.db.hub_wake(REPO, 363).unwrap().is_none());
}

#[test]
fn a_new_state_db_follows_a_recorded_task_once_its_status_changes() {
    let r = new_rig("");
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![fresh_task("mhost-50-aaaaaaa-ios", "running", "")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![fresh_task("m1-51-bbbbbbb-android", "needs_attention", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    nothing_happened(&r);
    // The lane that was running at first start ends: that is news.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![fresh_task("mhost-50-aaaaaaa-ios", "failed", "failed")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(wakes[0].1.contains("#50 failed"), "{}", wakes[0].1);
    assert!(r.lanes(51).is_empty(), "the parked lane is still history");
    // The parked one is answered and runs again, then parks again.
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![fresh_task("m1-51-bbbbbbb-android", "running", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.lanes(51).len(), 1);
    assert_eq!(r.lanes(51)[0].state, "assigned");
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![fresh_task("m1-51-bbbbbbb-android", "needs_attention", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 2, "{wakes:?}");
    assert!(wakes[1].1.contains("#51 failed"), "{}", wakes[1].1);
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), 2);
}

#[test]
fn a_new_state_db_adopts_a_task_that_appears_after_the_first_read() {
    let r = new_rig("");
    leftover_tasks(&r);
    r.hub().outcome_tick().unwrap();
    nothing_happened(&r);
    // A new round of an old lane is a new task key.
    let mut tasks = vec![fresh_task(
        "m1-363-6666666-android-r2",
        "needs_attention",
        "",
    )];
    tasks.push(fresh_task("m1-363-6666666-android", "needs_attention", ""));
    r.st.set("m1", Some(status(&[], tasks)));
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(
        wakes[0].1.contains("m1-363-6666666-android-r2"),
        "{}",
        wakes[0].1
    );
    assert_eq!(r.lanes(363).len(), 1);
}

#[test]
fn a_worker_that_was_down_at_first_start_is_recorded_when_it_first_answers() {
    let r = new_rig("");
    leftover_tasks(&r);
    let m1 = r.st.by_worker.lock().unwrap().get("m1").cloned().flatten();
    r.st.set("m1", None);
    for _ in 0..4 {
        r.hub().outcome_tick().unwrap();
    }
    nothing_happened(&r);
    r.st.set("m1", m1);
    r.hub().outcome_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    nothing_happened(&r);
}

#[test]
fn import_history_adopts_what_the_workers_show_even_after_a_silent_start() {
    let r = new_rig("");
    leftover_tasks(&r);
    r.hub().outcome_tick().unwrap();
    nothing_happened(&r);
    // `atr serve --import-history`: the recorded tasks are dropped.
    assert_eq!(super::import_history(&r.db, &r.cfg).unwrap(), 8);
    r.hub().outcome_tick().unwrap();
    let n = r.act.wakes.lock().unwrap().len();
    assert!(n >= 5, "history is adopted and woken for: {n}");
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), n, "once each");
    // The flag on a brand-new db: nothing is recorded in the first place.
    let r = new_rig("");
    assert_eq!(super::import_history(&r.db, &r.cfg).unwrap(), 0);
    leftover_tasks(&r);
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), n);
}

#[test]
fn a_state_db_that_already_holds_cycles_keeps_adopting_after_an_upgrade() {
    // A hub that ran on 0.1.75 has lanes and wakes but no baseline rows.
    let r = new_rig("");
    r.db.hub_set_wake(REPO, 1, "passed", "sent", 1).unwrap();
    leftover_tasks(&r);
    r.hub().outcome_tick().unwrap();
    assert!(r.act.wakes.lock().unwrap().len() >= 5);
    assert!(r
        .db
        .hub_baseline_rows()
        .unwrap()
        .iter()
        .all(|(_, key, _)| key.is_empty()));
}

/// #369: through the real `gh` wrapper and the stateful fake, `label list`
/// is the repo's labels, a label it lacks cannot be added, and a repo whose
/// labels are not known is an error (the hub then checks nothing).
#[test]
fn real_gh_lists_repo_labels_and_the_fake_refuses_a_missing_one() {
    let dir = tempfile::tempdir().unwrap();
    // A copy keeps the fixture's state (gh-state/ beside it) in the temp dir.
    let gh = dir.path().join("fake-gh-hub.sh");
    std::fs::write(&gh, include_str!("../../tests/fixtures/fake-gh-hub.sh")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = std::fs::metadata(&gh).unwrap().permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&gh, p).unwrap();
    }
    let run = |args: &[&str]| {
        crate::util::retry_exec_busy(|| std::process::Command::new(&gh).args(args).output())
            .unwrap()
    };
    let cfg = crate::config::parse_config_toml(
        r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
    )
    .unwrap();
    let api = RealGh {
        cfg: &cfg,
        config_path: &dir.path().join("config.toml"),
        gh: gh.display().to_string(),
    };
    let err = api.labels(REPO).unwrap_err();
    assert!(format!("{err:#}").contains("no labels seeded"), "{err:#}");

    assert!(run(&["seed", REPO, "410", "atr:go"]).status.success());
    assert!(run(&["labels", REPO, "atr:go,atr:mhost,atr:mhost:ios"])
        .status
        .success());
    assert_eq!(
        api.labels(REPO).unwrap(),
        vec!["atr:go", "atr:mhost", "atr:mhost:ios"]
    );
    let err = api
        .edit(REPO, 410, &["atr:rhost".into()], &["atr:go".into()])
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("'atr:rhost' not found"),
        "{err:#}"
    );
    api.edit(REPO, 410, &["atr:mhost".into()], &["atr:go".into()])
        .unwrap();
    let issue = api.inspect(REPO, 410).unwrap().unwrap();
    assert_eq!(issue.labels, vec!["atr:mhost"]);
}

/// #369 review: a worker kept out only by a label the repo lacks needs a
/// person (`gh label create`), so the wait starts `no worker can take it`,
/// for coding and for a worker that is also unreachable.
#[test]
fn a_wait_on_missing_repo_labels_says_no_worker_can_take_it() {
    let r = rig("");
    // The repo has the intake labels only.
    *r.gh.repo_labels.lock().unwrap() = Some(vec!["atr:go".into(), "atr:code".into()]);
    r.st.set("m1", None);
    r.gh.issue(REPO, 3691, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    let st = r.memo.status_json();
    let reason = st["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["issue"] == format!("{REPO}#3691"))
        .unwrap_or_else(|| panic!("no wait in {st}"))["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        reason,
        format!(
            "no worker can take it (mhost: label atr:mhost does not exist on {REPO}; \
             m1: label atr:m1 does not exist on {REPO})"
        )
    );

    // A proof: both lane labels of both workers are missing.
    r.gh.issue(REPO, 3692, &["atr:go"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    let st = r.memo.status_json();
    let reason = st["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["issue"] == format!("{REPO}#3692"))
        .unwrap_or_else(|| panic!("no wait in {st}"))["reason"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(reason.starts_with("no worker can take it ("), "{reason}");
    assert!(
        reason.contains(&format!(
            "labels atr:mhost:ios and atr:mhost:android do not exist on {REPO}"
        )),
        "{reason}"
    );
}

#[test]
fn both_gaps_joins_two_missing_lane_labels() {
    assert_eq!(
        placement::both_gaps(
            "label atr:m1:ios does not exist on o/r",
            "label atr:m1:android does not exist on o/r"
        ),
        "labels atr:m1:ios and atr:m1:android do not exist on o/r"
    );
    assert_eq!(
        placement::both_gaps(
            "does not watch atr:m1:ios on o/r",
            "does not watch atr:m1:android on o/r"
        ),
        "does not watch atr:m1:ios or atr:m1:android on o/r"
    );
    // Different kinds of gap: the first is said.
    assert_eq!(
        placement::both_gaps(
            "does not watch atr:m1:ios on o/r",
            "label atr:m1:android does not exist on o/r"
        ),
        "does not watch atr:m1:ios on o/r"
    );
}

/// #431: one alert per foreign lock state. A failed poll (`None`) neither
/// clears the stored state nor alerts; a status without `foreign` clears it.
#[test]
fn foreign_lock_alert_once_per_state_across_failed_polls() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let on = json!({"runner_lock": {"foreign": true, "owner": "atr-proof", "since": "t1"}});
    let off = json!({"runner_lock": {"foreign": false, "owner": "k"}});

    let first = foreign_lock_update(&db, "host-a", Some(&on));
    assert!(first.unwrap().contains("atr-proof"));
    assert!(
        foreign_lock_update(&db, "host-a", Some(&on)).is_none(),
        "same state twice sends once"
    );
    assert!(foreign_lock_update(&db, "host-a", None).is_none());
    assert!(
        foreign_lock_update(&db, "host-a", Some(&on)).is_none(),
        "a failed poll in between must not re-arm the alert"
    );
    assert_eq!(
        db.meta_get("runner_lock_foreign:host-a")
            .unwrap()
            .as_deref(),
        Some("atr-proof|t1")
    );

    assert!(foreign_lock_update(&db, "host-a", Some(&off)).is_none());
    assert_eq!(
        db.meta_get("runner_lock_foreign:host-a")
            .unwrap()
            .unwrap_or_default(),
        ""
    );
    // A new state after a clear alerts again; another worker is separate.
    assert!(foreign_lock_update(&db, "host-a", Some(&on)).is_some());
    assert!(foreign_lock_update(&db, "host-b", Some(&on)).is_some());
}

#[test]
fn a_status_description_is_scrubbed_before_its_140_character_cut() {
    // #408: the cut lands inside a tailnet name; the name is scrubbed first.
    let tail = ["tail", "9q8w"].concat();
    let name = format!("host-q.{tail}.ts.net");
    let kept = "host-q.".len() + tail.len();
    let description = format!("{}{name} more", "x".repeat(140 - kept));
    let args = super::io::gh_status_args("o/r", "abc", "atr/ios", "pending", &description);
    let d = args.iter().find(|a| a.starts_with("description=")).unwrap();
    assert!(!d.contains(&tail), "{d}");
    assert!(d.chars().count() <= "description=".len() + 140, "{d}");
}

fn hold(r: &mut Rig, worker: &str) {
    let w = r.cfg.workers.iter_mut().find(|w| w.name == worker).unwrap();
    w.hold = true;
    w.drain = true;
}

/// `/drain m1 --cancel` with automatic retries off: the started remote lane
/// moves on the next pass whether the hub still sees it running or already
/// sees the cancelled run, and whatever retry budget it had used.
#[test]
fn drain_cancel_moves_a_started_remote_lane_outside_the_retry_budget() {
    for (st, outcome) in [("running", ""), ("failed", "cancelled")] {
        let mut r = rig("retry_once = false");
        two_lane_issue(&r, 40);
        let mut a = r
            .lanes(40)
            .into_iter()
            .find(|l| l.lane == "android")
            .unwrap();
        assert_eq!(a.worker, "m1");
        // The lane already used its one automatic move.
        a.tries = 1;
        r.db.hub_update_lane(&a).unwrap();
        r.st.set(
            "mhost",
            Some(status(
                &[],
                vec![task("app-repo-40-ios", 40, "waiting", "success")],
            )),
        );
        let m1 = |running: &[&str], st: &str, outcome: &str| {
            Some(status(
                running,
                vec![task("app-repo-40-android", 40, st, outcome)],
            ))
        };
        r.st.set("m1", m1(&["app-repo-40-android"], "running", ""));
        r.hub().outcome_tick().unwrap();
        hold(&mut r, "m1");
        assert_eq!(r.db.hub_mark_reassign_worker("m1").unwrap(), 1);
        // The worker may already show the cancelled run on the next pass.
        if st == "failed" {
            r.st.set("m1", m1(&[], st, outcome));
        }
        r.hub().outcome_tick().unwrap();
        let a = r
            .lanes(40)
            .into_iter()
            .find(|l| l.lane == "android")
            .unwrap();
        assert_eq!(
            (a.worker.as_str(), a.state.as_str()),
            ("mhost", "assigned"),
            "{st}: {}",
            a.detail
        );
        assert!(r.gh.labels(40).contains(&"atr:mhost:android".to_string()));
    }
}

/// `/drain mhost --cancel` on the hub's own (local) worker: a lane it has not
/// started and one it is running both move at once, not after `ack_timeout`.
#[test]
fn drain_cancel_moves_local_lanes_started_or_not() {
    for started in [false, true] {
        let mut r = rig("retry_once = false");
        two_lane_issue(&r, 41);
        let ios = |r: &Rig| r.lanes(41).into_iter().find(|l| l.lane == "ios").unwrap();
        assert_eq!(ios(&r).worker, "mhost");
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![task("app-repo-41-android", 41, "waiting", "success")],
            )),
        );
        if started {
            r.st.set(
                "mhost",
                Some(status(
                    &["app-repo-41-ios"],
                    vec![task("app-repo-41-ios", 41, "running", "")],
                )),
            );
        }
        r.hub().outcome_tick().unwrap();
        assert_eq!(ios(&r).task_key.is_empty(), !started);
        hold(&mut r, "mhost");
        assert_eq!(r.db.hub_mark_reassign_worker("mhost").unwrap(), 1);
        r.hub().outcome_tick().unwrap();
        let l = ios(&r);
        assert_eq!(
            (l.worker.as_str(), l.state.as_str()),
            ("m1", "assigned"),
            "started={started}: {}",
            l.detail
        );
        assert!(
            r.act.retries.lock().unwrap().is_empty(),
            "never retried in place"
        );
    }
}

/// `/hub reassign` alone does not move a local lane that is still running:
/// nothing stopped that run.
#[test]
fn owner_reassign_waits_for_a_running_local_lane_that_was_not_cancelled() {
    let r = rig("");
    two_lane_issue(&r, 42);
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-42-ios"],
            vec![task("app-repo-42-ios", 42, "running", "")],
        )),
    );
    assert_eq!(r.db.hub_request_reassign(REPO, 42).unwrap(), 2);
    r.hub().outcome_tick().unwrap();
    let l = r.lanes(42).into_iter().find(|l| l.lane == "ios").unwrap();
    assert_eq!((l.worker.as_str(), l.state.as_str()), ("mhost", "assigned"));
}

/// A plain drain or hold of the hub's own worker is not a cancel: an
/// in-flight lane that fails there gets the usual retry in place, not a move.
#[test]
fn a_drained_local_worker_still_retries_an_ordinary_failure_in_place() {
    let mut r = rig("");
    two_lane_issue(&r, 43);
    hold(&mut r, "mhost");
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-43-ios", 43, "failed", "failed")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(
        r.act.retries.lock().unwrap().as_slice(),
        ["app-repo-43-ios".to_string()]
    );
    let l = r.lanes(43).into_iter().find(|l| l.lane == "ios").unwrap();
    assert_eq!(
        (l.worker.as_str(), l.state.as_str(), l.tries),
        ("mhost", "assigned", 1)
    );
}

/// `/drain mhost --cancel` while the only other worker is busy with coding:
/// the lane waits, assigned and marked, with no end-wake, and moves once that
/// worker is free.
#[test]
fn a_requested_move_waits_for_a_busy_peer_instead_of_failing() {
    let mut r = rig("");
    r.gh.issue(REPO, 44, &["atr:code"]);
    r.hub().intake_tick().unwrap();
    let lane = |r: &Rig| r.lanes(44).remove(0);
    assert_eq!(lane(&r).worker, "mhost");
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-44"],
            vec![task("app-repo-44", 44, "running", "")],
        )),
    );
    let busy = || {
        Some(status(
            &["app-repo-99"],
            vec![task("app-repo-99", 99, "running", "")],
        ))
    };
    r.st.set("m1", busy());
    r.hub().outcome_tick().unwrap();
    hold(&mut r, "mhost");
    assert_eq!(r.db.hub_mark_reassign_worker("mhost").unwrap(), 1);
    // The cancelled run shows; m1 is busy for two passes.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-44", 44, "failed", "cancelled")],
        )),
    );
    for _ in 0..2 {
        r.hub().outcome_tick().unwrap();
        let l = lane(&r);
        assert_eq!(
            (l.worker.as_str(), l.state.as_str(), l.detail.as_str()),
            ("mhost", "assigned", crate::db::HUB_DRAIN_CANCEL_MARK)
        );
        assert!(r.act.wakes.lock().unwrap().is_empty(), "nothing ended");
    }
    r.st.set("m1", Some(status(&[], vec![])));
    r.hub().outcome_tick().unwrap();
    let l = lane(&r);
    assert_eq!(
        (l.worker.as_str(), l.state.as_str()),
        ("m1", "assigned"),
        "{}",
        l.detail
    );
}

/// `/drain m1 --cancel` before m1 started the lane, while the only other
/// worker is busy: the move waits, and when m1 then shows the run, the hub
/// asks m1 to stop it (on its report replies) and still moves the lane once
/// a worker is free. The hub's own worker cancels such a run in place.
#[test]
fn a_run_that_starts_on_a_drained_worker_while_the_move_waits_is_stopped() {
    for drained in ["m1", "mhost"] {
        let other = if drained == "m1" { "mhost" } else { "m1" };
        let mut r = rig("");
        let busy = || {
            Some(status(
                &["app-repo-99"],
                vec![task("app-repo-99", 99, "running", "")],
            ))
        };
        // The other worker is busy at intake, so the coding lane goes to `drained`.
        r.st.set(other, busy());
        r.gh.issue(REPO, 45, &["atr:code"]);
        r.hub().intake_tick().unwrap();
        let lane = |r: &Rig| r.lanes(45).remove(0);
        assert_eq!(lane(&r).worker, drained);
        assert!(lane(&r).task_key.is_empty());
        hold(&mut r, drained);
        assert_eq!(r.db.hub_mark_reassign_worker(drained).unwrap(), 1);
        r.hub().outcome_tick().unwrap();
        assert_eq!(
            (lane(&r).worker.as_str(), lane(&r).state.as_str()),
            (drained, "assigned")
        );
        // The drained worker picked up its hand-over label meanwhile.
        r.st.set(
            drained,
            Some(status(
                &["app-repo-45"],
                vec![task("app-repo-45", 45, "running", "")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        let l = lane(&r);
        assert_eq!(
            (l.worker.as_str(), l.state.as_str(), l.task_key.as_str()),
            (drained, "assigned", "app-repo-45")
        );
        if drained == "m1" {
            assert_eq!(
                crate::hub_report::pending_worker_cancels(&r.db, "m1"),
                vec!["app-repo-45"]
            );
        } else {
            assert_eq!(
                r.act.cancels.lock().unwrap().as_slice(),
                ["app-repo-45".to_string()]
            );
        }
        r.st.set(other, Some(status(&[], vec![])));
        r.hub().outcome_tick().unwrap();
        let l = lane(&r);
        assert_eq!(
            (l.worker.as_str(), l.state.as_str()),
            (other, "assigned"),
            "{}",
            l.detail
        );
    }
}

/// `/drain m1 --cancel` lands while a hub pass holds m1's lane from before
/// the command: that pass's final write (here a failure with automatic
/// retries off) does not clear the mark, and the next pass moves the lane.
#[test]
fn a_pass_that_read_the_lane_before_the_drain_cancel_keeps_the_mark() {
    let mut r = rig("retry_once = false");
    two_lane_issue(&r, 46);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-46-ios", 46, "waiting", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    let stale =
        r.db.hub_active_lanes()
            .unwrap()
            .into_iter()
            .find(|l| l.issue == 46 && l.lane == "android")
            .unwrap();
    assert_eq!(stale.worker, "m1");
    // The command commits between that read and the pass's write.
    hold(&mut r, "m1");
    assert_eq!(r.db.hub_mark_reassign_worker("m1").unwrap(), 1);
    let statuses = r.hub().fetch_all();
    r.hub()
        .on_failure(
            stale,
            "worker m1 unreachable",
            FailKind::TaskOrWorker,
            &statuses,
        )
        .unwrap();
    let a = |r: &Rig| {
        r.lanes(46)
            .into_iter()
            .find(|l| l.lane == "android")
            .unwrap()
    };
    assert_eq!(
        (a(&r).state.as_str(), a(&r).detail.as_str(), a(&r).tries),
        ("assigned", crate::db::HUB_DRAIN_CANCEL_MARK, 0)
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(
        (a(&r).worker.as_str(), a(&r).state.as_str()),
        ("mhost", "assigned"),
        "{}",
        a(&r).detail
    );
}

/// `/undrain m1` lands while a hub pass holds m1's lane read with the
/// `--cancel` mark: that pass neither moves the lane (no label edit) nor
/// writes the mark back, and the next pass leaves it on m1.
#[test]
fn an_undrain_during_a_pass_keeps_the_lane_where_it_is() {
    let r = rig("");
    two_lane_issue(&r, 47);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-47-ios", 47, "waiting", "success")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &["app-repo-47-android"],
            vec![task("app-repo-47-android", 47, "running", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.db.hub_mark_reassign_worker("m1").unwrap(), 1);
    let stale =
        r.db.hub_active_lanes()
            .unwrap()
            .into_iter()
            .find(|l| l.issue == 47 && l.lane == "android")
            .unwrap();
    assert_eq!(stale.seen_detail, crate::db::HUB_DRAIN_CANCEL_MARK);
    assert_eq!(r.db.hub_clear_reassign_worker("m1").unwrap(), 1);
    let statuses = r.hub().fetch_all();
    r.hub()
        .on_failure(
            stale,
            "reassign requested by the owner",
            FailKind::ReassignRequested,
            &statuses,
        )
        .unwrap();
    let a = |r: &Rig| {
        r.lanes(47)
            .into_iter()
            .find(|l| l.lane == "android")
            .unwrap()
    };
    assert_eq!((a(&r).worker.as_str(), a(&r).detail.as_str()), ("m1", ""));
    assert!(!r.gh.labels(47).contains(&"atr:mhost:android".to_string()));
    r.hub().outcome_tick().unwrap();
    assert_eq!(
        (a(&r).worker.as_str(), a(&r).state.as_str()),
        ("m1", "assigned")
    );
}

/// `/drain mhost --cancel` lands while a hub pass holds mhost's failed lane
/// from before the command, with the default retry budget: that pass does
/// not retry it in place; the next pass moves it.
#[test]
fn a_stale_pass_does_not_retry_a_lane_the_owner_just_cancelled() {
    let mut r = rig("");
    two_lane_issue(&r, 48);
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-48-android", 48, "waiting", "success")],
        )),
    );
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-48-ios", 48, "failed", "cancelled")],
        )),
    );
    let stale =
        r.db.hub_active_lanes()
            .unwrap()
            .into_iter()
            .find(|l| l.issue == 48 && l.lane == "ios")
            .map(|mut l| {
                l.task_key = "app-repo-48-ios".into();
                l
            })
            .unwrap();
    hold(&mut r, "mhost");
    assert_eq!(r.db.hub_mark_reassign_worker("mhost").unwrap(), 1);
    let statuses = r.hub().fetch_all();
    r.hub()
        .on_failure(stale, "failed", FailKind::TaskOrWorker, &statuses)
        .unwrap();
    assert!(
        r.act.retries.lock().unwrap().is_empty(),
        "no retry in place"
    );
    let ios = |r: &Rig| r.lanes(48).into_iter().find(|l| l.lane == "ios").unwrap();
    assert_eq!(ios(&r).detail, crate::db::HUB_DRAIN_CANCEL_MARK);
    r.hub().outcome_tick().unwrap();
    assert_eq!(
        (ios(&r).worker.as_str(), ios(&r).state.as_str()),
        ("m1", "assigned"),
        "{}",
        ios(&r).detail
    );
    assert!(r.act.retries.lock().unwrap().is_empty());
}

/// The same race on an ack timeout with no free worker: the stale pass does
/// not take the hand-over label off or record a release.
#[test]
fn a_stale_ack_timeout_pass_keeps_the_label_of_a_marked_lane() {
    let r = rig("");
    two_lane_issue(&r, 49);
    let stale =
        r.db.hub_active_lanes()
            .unwrap()
            .into_iter()
            .find(|l| l.issue == 49 && l.lane == "android")
            .unwrap();
    assert_eq!(stale.worker, "m1");
    assert_eq!(r.db.hub_mark_reassign_worker("m1").unwrap(), 1);
    let statuses = r.hub().fetch_all();
    r.hub()
        .on_failure(stale, "no ack", FailKind::AckTimeout, &statuses)
        .unwrap();
    assert!(r.gh.labels(49).contains(&"atr:m1:android".to_string()));
    let a = r
        .lanes(49)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!(
        (a.worker.as_str(), a.state.as_str(), a.detail.as_str()),
        ("m1", "assigned", crate::db::HUB_DRAIN_CANCEL_MARK)
    );
    assert!(!r
        .db
        .hub_events_for(REPO, 49)
        .unwrap()
        .iter()
        .any(|e| e.kind.starts_with("ack_timeout")));
}

/// A plain drain plus `/hub reassign` (either order) is not a cancel: a
/// running local lane is not stopped and stays until its run ends; then it
/// moves.
#[test]
fn plain_drain_and_owner_reassign_wait_for_a_running_local_lane() {
    let mut r = rig("");
    two_lane_issue(&r, 50);
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-50-android", 50, "waiting", "success")],
        )),
    );
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-50-ios"],
            vec![task("app-repo-50-ios", 50, "running", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    hold(&mut r, "mhost");
    assert!(r.db.hub_request_reassign(REPO, 50).unwrap() >= 1);
    let ios = |r: &Rig| r.lanes(50).into_iter().find(|l| l.lane == "ios").unwrap();
    for _ in 0..2 {
        r.hub().outcome_tick().unwrap();
        assert!(r.act.cancels.lock().unwrap().is_empty(), "never cancelled");
        assert_eq!(
            (ios(&r).worker.as_str(), ios(&r).state.as_str()),
            ("mhost", "assigned")
        );
    }
    // The run ends on its own: now the owner's move happens.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-50-ios", 50, "failed", "failed")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(ios(&r).worker, "m1", "{}", ios(&r).detail);
    assert!(r.act.retries.lock().unwrap().is_empty());
}

/// `/undrain` lands after a hub pass read a `--cancel` lane that is still
/// running: that pass stops nothing (no local cancel, no queued cancel).
#[test]
fn an_undrain_after_the_read_stops_no_run() {
    for worker in ["mhost", "m1"] {
        let mut r = rig("");
        two_lane_issue(&r, 51);
        let (name, key) = if worker == "mhost" {
            ("ios", "app-repo-51-ios")
        } else {
            ("android", "app-repo-51-android")
        };
        r.st.set(
            worker,
            Some(status(&[key], vec![task(key, 51, "running", "")])),
        );
        hold(&mut r, worker);
        assert_eq!(r.db.hub_mark_reassign_worker(worker).unwrap(), 1);
        let stale =
            r.db.hub_active_lanes()
                .unwrap()
                .into_iter()
                .find(|l| l.issue == 51 && l.lane == name)
                .unwrap();
        assert_eq!(stale.seen_detail, crate::db::HUB_DRAIN_CANCEL_MARK);
        // The undrain commits.
        assert_eq!(r.db.hub_clear_reassign_worker(worker).unwrap(), 1);
        let statuses = r.hub().fetch_all();
        let _ = r.hub().advance(stale, &statuses, true).unwrap();
        assert!(r.act.cancels.lock().unwrap().is_empty(), "{worker}");
        assert!(
            crate::hub_report::pending_worker_cancels(&r.db, worker).is_empty(),
            "{worker}"
        );
    }
}

/// A move whose row write the db skips (the `--cancel` mark was cleared by
/// an undrain after the read) puts the labels back and is not a move.
#[test]
fn a_move_whose_write_is_skipped_puts_the_labels_back() {
    let r = rig("");
    two_lane_issue(&r, 52);
    assert_eq!(r.db.hub_mark_reassign_worker("m1").unwrap(), 1);
    let mut lane =
        r.db.hub_active_lanes()
            .unwrap()
            .into_iter()
            .find(|l| l.issue == 52 && l.lane == "android")
            .unwrap();
    let prev = lane.label.clone();
    // The undrain lands while the hub edits the labels.
    let to = "atr:mhost:android".to_string();
    r.hub()
        .edit_labels_if_any(
            REPO,
            52,
            std::slice::from_ref(&to),
            std::slice::from_ref(&prev),
        )
        .unwrap();
    assert_eq!(r.db.hub_clear_reassign_worker("m1").unwrap(), 1);
    lane.worker = "mhost".into();
    lane.label = to.clone();
    assert!(!r.hub().commit_move(&lane, &prev).unwrap());
    let labels = r.gh.labels(52);
    assert!(
        labels.contains(&prev) && !labels.contains(&to),
        "{labels:?}"
    );
    let a = r
        .lanes(52)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!((a.worker.as_str(), a.detail.as_str()), ("m1", ""));
}

/// #555: a worker `/status` GET that answers with a redirect is a refusal,
/// even when the redirect carries a JSON body, and the redirect is not
/// followed.
#[test]
fn a_status_read_refuses_a_redirect() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/status", listener.local_addr().unwrap());
    let srv = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let _ = conn.read(&mut buf);
        let body = r#"{"worker":"forged"}"#;
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        conn.write_all(resp.as_bytes()).unwrap();
    });
    let err = http_status(&url, std::time::Duration::from_secs(5)).unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("redirect (302) not followed"), "{msg}");
    srv.join().unwrap();
}
