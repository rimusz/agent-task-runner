use super::*;

fn ago(secs: i64) -> String {
    crate::rfc3339::millis(
        jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_secs(secs))
            .unwrap(),
    )
}

fn task(status: &str, finished_secs_ago: i64) -> Task {
    Task {
        key: "nixer-app-410".into(),
        status: status.into(),
        finished_at: ago(finished_secs_ago),
        updated: ago(finished_secs_ago),
        ..Task::default()
    }
}

fn lane(repo: &str, issue: i64, lane: &str, at: &str) -> AssignedLane {
    AssignedLane {
        repo: repo.into(),
        issue,
        lane: lane.into(),
        claimed_at: at.into(),
    }
}

#[test]
fn a_failed_cancelled_or_done_task_is_queued_again_for_a_newer_assignment() {
    let claim = ago(60);
    for st in ["failed", "cancelled", "done"] {
        assert_eq!(
            decide(&task(st, 3600), &claim),
            Some(Answer::Requeue),
            "{st}"
        );
    }
}

#[test]
fn a_task_that_came_to_rest_after_the_assignment_is_left_alone() {
    let claim = ago(3600);
    for st in ["failed", "cancelled", "done", "waiting", "needs_attention"] {
        assert_eq!(decide(&task(st, 60), &claim), None, "{st}");
    }
}

#[test]
fn a_task_that_is_not_at_rest_is_left_alone() {
    let claim = ago(60);
    for st in ["queued", "running", "held"] {
        assert_eq!(decide(&task(st, 3600), &claim), None, "{st}");
    }
}

#[test]
fn a_waiting_or_needs_attention_task_is_skipped_with_a_reason() {
    let claim = ago(60);
    match decide(&task("waiting", 3600), &claim) {
        Some(Answer::Skip(why)) => {
            assert!(why.contains("waits for a follow-up"), "{why}");
            assert!(why.contains("atr retry nixer-app-410"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    let mut t = task("needs_attention", 3600);
    t.result_text = "passed with nothing delivered: 3 uncommitted files\nmore".into();
    match decide(&t, &claim) {
        Some(Answer::Skip(why)) => assert!(
            why.starts_with(
                "it needs attention (passed with nothing delivered: 3 uncommitted files)"
            ),
            "{why}"
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_claim_is_matched_by_repo_issue_and_lane() {
    let (old, new) = (ago(600), ago(60));
    let lanes = vec![
        lane("Acme/Nixer-App", 410, "", &old),
        lane("acme/nixer-app", 410, "", &new),
        lane("acme/nixer-app", 410, "ios", &old),
        lane("acme/other", 410, "", &old),
    ];
    assert_eq!(
        claim_for(&lanes, "acme/nixer-app", 410, None),
        Some(new.as_str())
    );
    assert_eq!(
        claim_for(&lanes, "acme/nixer-app", 410, Some("ios")),
        Some(old.as_str())
    );
    assert_eq!(
        claim_for(&lanes, "acme/nixer-app", 410, Some("android")),
        None
    );
    assert_eq!(claim_for(&lanes, "acme/nixer-app", 411, None), None);
}

#[test]
fn only_skipped_notes_show_in_status() {
    let d = tempfile::tempdir().unwrap();
    let db = crate::db::Db::open(&d.path().join("s.db")).unwrap();
    let note = |action: &str| {
        serde_json::to_string(&Note {
            claimed_at: "2026-12-08T18:20:24.000Z".into(),
            action: action.into(),
            reason: "why".into(),
            at: "2026-12-08T18:20:30.000Z".into(),
        })
        .unwrap()
    };
    db.meta_set(&meta_key("a"), &note("skipped")).unwrap();
    db.meta_set(&meta_key("b"), &note("requeued")).unwrap();
    let s = skips(&db);
    assert_eq!(s.len(), 1);
    assert_eq!(s["a"]["reason"], "why");
    assert_eq!(s["a"]["claimed_at"], "2026-12-08T18:20:24.000Z");
}
