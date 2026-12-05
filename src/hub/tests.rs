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
        slots: crate::slots::SlotRoom::unlimited(),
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
    assert_eq!(
        proof_lane_sha_token("m1pro-347-3ea14be3-android-r3"),
        Some("3ea14be3")
    );
    assert_eq!(
        proof_lane_sha_token("mini-347-3ea14be3-ios-r3"),
        Some("3ea14be3")
    );
    assert_eq!(proof_lane_sha_token("nixer-app-11-ios"), None);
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
    now: Mutex<Option<jiff::Timestamp>>,
}

impl MockAct {
    fn set_now(&self, ts: jiff::Timestamp) {
        *self.now.lock().unwrap() = Some(ts);
    }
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

    fn now(&self) -> jiff::Timestamp {
        self.now
            .lock()
            .unwrap()
            .unwrap_or_else(jiff::Timestamp::now)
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
fn a_fresh_single_parked_lane_does_not_block_claim_but_a_fail_wakes() {
    let r = rig("");
    r.gh.issue(REPO, 347, &["atr:go"]);
    let mut parked = cli_task(
        "mini-347-3ea14be3-ios-r3",
        "nixer-app",
        "waiting",
        "success",
    );
    parked["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
    r.st.set("mini", Some(status(&[], vec![parked])));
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
    let mut failed = cli_task("mini-22-aabbccd-ios", "nixer-app", "waiting", "failed");
    failed["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
    r.st.set("mini", Some(status(&[], vec![failed])));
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
    }];
    let prs = vec![
        HubIssue {
            number: 347,
            title: "pr".into(),
            labels: vec!["atr:test".into(), "owner:nixer".into()],
        },
        HubIssue {
            number: 10,
            title: "same".into(),
            labels: vec!["extra".into()],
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
    let found = api.list("NixerTechnologies/nixer-app", "atr:test").unwrap();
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
    r.cfg.repos[0].notify_agent = "termo".into();
    two_lane_issue(&r, 16);
    r.st.set(
        "mini",
        Some(status(
            &[],
            vec![task("nixer-app-16-ios", 16, "waiting", "success")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("nixer-app-16-android", 16, "done", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].0, "termo");
}

#[test]
fn repo_without_notify_agent_falls_back_to_the_hub_agent() {
    let r = rig("");
    assert_eq!(r.cfg.hub_notify_agent(REPO), "nixer");
    assert_eq!(r.cfg.hub_notify_agent("other/unknown"), "nixer");
}

#[test]
fn repo_notify_agent_is_parsed_and_validated() {
    let ok = crate::config::parse_config_toml(
        "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n[[repo]]\nname=\"atr\"\npath=\"/tmp\"\ngithub=\"o/atr\"\nnotify_agent=\" Termo \"\n",
    )
    .unwrap();
    assert_eq!(ok.hub_notify_agent("o/atr"), "termo");
    let bad = crate::config::parse_config_toml(
        "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n[[repo]]\nname=\"atr\"\npath=\"/tmp\"\ngithub=\"o/atr\"\nnotify_agent=\"a b\"\n",
    );
    assert!(bad.is_err());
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

#[test]
fn claim_timed_out_pure_checks() {
    let t0 = crate::rfc3339::parse("2026-12-01T16:30:00Z").unwrap();
    let timeout = Duration::from_secs(600);
    let mut lane = HubLane {
        intake: "atr:test".into(),
        state: "assigned".into(),
        created: "2026-12-01T16:30:00.000Z".into(),
        assigned_at: "2026-12-01T16:30:00.000Z".into(),
        ..HubLane::default()
    };
    assert!(!claim_timed_out(
        &lane,
        t0 + jiff::SignedDuration::from_secs(599),
        timeout
    ));
    assert!(claim_timed_out(
        &lane,
        t0 + jiff::SignedDuration::from_secs(600),
        timeout
    ));
    // Once a task is seen, claim timeout never fires.
    lane.task_key = "nixer-app-350-ios".into();
    assert!(!claim_timed_out(
        &lane,
        t0 + jiff::SignedDuration::from_hours(2),
        timeout
    ));
    lane.task_key.clear();
    // Observed lane (empty intake) never hits claim timeout.
    lane.intake.clear();
    assert!(!claim_timed_out(
        &lane,
        t0 + jiff::SignedDuration::from_hours(2),
        timeout
    ));
    lane.intake = "atr:test".into();
    // Moved lane uses assigned_at rather than created.
    lane.assigned_at = "2026-12-01T16:40:00.000Z".into();
    assert!(!claim_timed_out(
        &lane,
        t0 + jiff::SignedDuration::from_mins(15),
        timeout
    ));
    assert!(claim_timed_out(
        &lane,
        t0 + jiff::SignedDuration::from_mins(20),
        timeout
    ));
    // Pre-v5 row with empty assigned_at falls back to created.
    lane.assigned_at.clear();
    assert!(claim_timed_out(
        &lane,
        t0 + jiff::SignedDuration::from_mins(10),
        timeout
    ));
}

#[test]
fn assigned_lane_with_no_task_times_out_and_closes_cycle() {
    let mut r = rig("claim_timeout = \"10m\"");
    with_live_classes(&mut r);
    let t0 = crate::rfc3339::parse("2026-12-01T16:30:00Z").unwrap();
    r.act.set_now(t0);
    // mini is busy with a proof, so both lanes of #350 go to m1.
    r.st.set("mini", Some(status(&["other-1-ios"], vec![])));
    r.gh.issue(REPO, 350, &["atr:test"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert_eq!(r.lanes(350).len(), 2);
    assert!(r
        .lanes(350)
        .iter()
        .all(|l| l.worker == "m1" && l.state == "assigned" && l.task_key.is_empty()));

    // Before claim_timeout: m1 is reachable with no task -> stays assigned, cycle stays open.
    r.act.set_now(t0 + jiff::SignedDuration::from_mins(9));
    r.hub().outcome_tick().unwrap();
    assert!(r.lanes(350).iter().all(|l| l.state == "assigned"));
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.act.wakes.lock().unwrap().is_empty());

    // At claim_timeout: mini is still busy, so both lanes fail, stale labels and
    // kept class label are removed, one urgent wake is sent, and the cycle closes.
    r.act.set_now(t0 + jiff::SignedDuration::from_mins(10));
    r.hub().outcome_tick().unwrap();
    let lanes = r.lanes(350);
    assert!(lanes.iter().all(|l| l.state == "failed"), "{lanes:?}");
    assert!(lanes
        .iter()
        .all(|l| l.detail.contains("did not start task within 10m")));
    assert!(!r.gh.labels(350).contains(&"atr:test".to_string()));
    assert!(!r.gh.labels(350).contains(&"atr:m1:ios".to_string()));
    assert!(!r.gh.labels(350).contains(&"atr:m1:android".to_string()));
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1);
    assert!(wakes[0].2, "timeout failure wake is urgent");
    assert!(
        wakes[0].1.contains("did not start task within 10m"),
        "{}",
        wakes[0].1
    );

    // Re-labelling after the timed-out cycle starts a clean new cycle.
    r.st.set("mini", Some(status(&[], vec![])));
    r.gh.issues
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|(_, i)| i.number == 350)
        .for_each(|(_, i)| i.labels.push("atr:test".into()));
    r.act.set_now(t0 + jiff::SignedDuration::from_mins(12));
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert!(r.lanes(350).iter().all(|l| l.state == "assigned"));
}

#[test]
fn claim_timeout_moves_remote_lane_once_with_fresh_window_then_fails() {
    let r = rig("claim_timeout = \"10m\"");
    let t0 = crate::rfc3339::parse("2026-12-01T16:00:00Z").unwrap();
    r.act.set_now(t0);
    two_lane_issue(&r, 351);
    // ios (mini) finishes cleanly; android (m1) never creates a task.
    r.st.set(
        "mini",
        Some(status(
            &[],
            vec![task("nixer-app-351-ios", 351, "done", "success")],
        )),
    );
    r.act.set_now(t0 + jiff::SignedDuration::from_mins(5));
    r.hub().outcome_tick().unwrap();
    let android = || {
        r.lanes(351)
            .into_iter()
            .find(|l| l.lane == "android")
            .unwrap()
    };
    assert_eq!(
        (android().worker.as_str(), android().state.as_str()),
        ("m1", "assigned")
    );

    // At +10m android times out on m1 and moves to free mini with a fresh window.
    r.act.set_now(t0 + jiff::SignedDuration::from_mins(10));
    r.hub().outcome_tick().unwrap();
    let moved = android();
    assert_eq!(
        (
            moved.worker.as_str(),
            moved.label.as_str(),
            moved.tries,
            moved.state.as_str()
        ),
        ("mini", "atr:mini:android", 1, "assigned")
    );
    assert!(r.gh.labels(351).contains(&"atr:mini:android".to_string()));
    assert!(!r.gh.labels(351).contains(&"atr:m1:android".to_string()));
    assert!(r.act.wakes.lock().unwrap().is_empty());

    // At +15m (only 5m after the move): still within mini's fresh 10m window.
    r.act.set_now(t0 + jiff::SignedDuration::from_mins(15));
    r.hub().outcome_tick().unwrap();
    assert_eq!(android().state, "assigned");
    assert!(r.act.wakes.lock().unwrap().is_empty());

    // At +20m (10m after the move): mini never picked it up either -> final fail.
    r.act.set_now(t0 + jiff::SignedDuration::from_mins(20));
    r.hub().outcome_tick().unwrap();
    let final_android = android();
    assert_eq!(final_android.state, "failed");
    assert!(
        final_android
            .detail
            .contains("failed after retry/move: worker mini did not start task within 10m"),
        "{}",
        final_android.detail
    );
    assert!(!r.gh.labels(351).contains(&"atr:mini:android".to_string()));
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
}

#[test]
fn claim_timeout_moves_local_lane_with_no_task_to_free_remote_worker() {
    let r = rig("claim_timeout = \"10m\"");
    let t0 = crate::rfc3339::parse("2026-12-01T16:00:00Z").unwrap();
    r.act.set_now(t0);
    r.gh.issue(REPO, 352, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert_eq!(r.lanes(352)[0].worker, "mini");

    // mini (local) never starts the task; m1 is free -> moves to m1.
    r.act.set_now(t0 + jiff::SignedDuration::from_mins(10));
    r.hub().outcome_tick().unwrap();
    let lane = &r.lanes(352)[0];
    assert_eq!(
        (
            lane.worker.as_str(),
            lane.label.as_str(),
            lane.tries,
            lane.state.as_str()
        ),
        ("m1", "atr:m1", 1, "assigned")
    );
    assert!(r.act.retries.lock().unwrap().is_empty());
    assert!(r.gh.labels(352).contains(&"atr:m1".to_string()));
    assert!(!r.gh.labels(352).contains(&"atr:mini".to_string()));

    // m1 picks up and finishes the moved task -> passed.
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("nixer-app-352", 352, "done", "success")],
        )),
    );
    r.act.set_now(t0 + jiff::SignedDuration::from_mins(12));
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.lanes(352)[0].state, "passed");
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    assert!(r.act.wakes.lock().unwrap()[0].1.contains("#352 passed"));
}

#[test]
fn running_task_never_hits_claim_timeout() {
    let r = rig("claim_timeout = \"10m\"");
    let t0 = crate::rfc3339::parse("2026-12-01T16:00:00Z").unwrap();
    r.act.set_now(t0);
    r.gh.issue(REPO, 353, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    r.st.set(
        "mini",
        Some(status(
            &["nixer-app-353"],
            vec![task("nixer-app-353", 353, "running", "")],
        )),
    );
    r.act.set_now(t0 + jiff::SignedDuration::from_hours(2));
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.lanes(353)[0].state, "assigned");
    assert_eq!(r.lanes(353)[0].task_key, "nixer-app-353");
    assert!(r.act.wakes.lock().unwrap().is_empty());
}

#[test]
fn pre_v5_stuck_lane_without_assigned_at_times_out_from_created() {
    let r = rig("claim_timeout = \"10m\"");
    let t0 = crate::rfc3339::parse("2026-12-01T16:31:00Z").unwrap();
    // Simulate a row written before v5 (assigned_at empty) stuck for hours.
    r.db.hub_replace_issue(
        REPO,
        354,
        &[HubLane {
            repo: REPO.into(),
            issue: 354,
            lane: String::new(),
            intake: "atr:code".into(),
            kind: "coding".into(),
            worker: "m1".into(),
            label: "atr:m1".into(),
            state: "assigned".into(),
            created: "2026-12-01T16:31:00.000Z".into(),
            assigned_at: String::new(),
            ..HubLane::default()
        }],
    )
    .unwrap();
    {
        let conn = rusqlite::Connection::open(r._dir.path().join("s.db")).unwrap();
        conn.execute(
            "UPDATE hub_lanes SET assigned_at = '' WHERE repo = ?1 AND issue = 354",
            rusqlite::params![REPO],
        )
        .unwrap();
    }
    assert_eq!(r.lanes(354)[0].assigned_at, "");
    // Make mini busy so m1 fails cleanly on this tick.
    r.st.set("mini", Some(status(&["other-1"], vec![])));
    r.act.set_now(t0 + jiff::SignedDuration::from_hours(12));
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.lanes(354)[0].state, "failed");
    assert!(r.lanes(354)[0]
        .detail
        .contains("did not start task within 10m"));
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
}
