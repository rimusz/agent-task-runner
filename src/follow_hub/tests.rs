use super::*;
use std::cell::RefCell;

fn now() -> Timestamp {
    "2026-12-10T12:00:00Z".parse().unwrap()
}

fn link(hub: &str, hold: Option<bool>, slot: &str) -> Link {
    Link {
        target: "http://hub.example:7421/hub/report".into(),
        worker: "host-a".into(),
        hub_version: hub.into(),
        upgrade_hold: hold,
        upgrade_slot: slot.into(),
        ..Link::default()
    }
}

fn input<'a>(own: &'a str, l: &'a Link, busy: Option<&str>) -> Input<'a> {
    Input {
        follow: true,
        remote_hub: true,
        own,
        link: Some(l),
        busy: busy.map(str::to_string),
        now: now(),
    }
}

fn cfg_for_tests(follow: bool) -> Config {
    crate::config::parse_config_toml(&format!(
        "listen = \"127.0.0.1:0\"\nstate_db = \"/nonexistent/state.db\"\n[upgrade]\nfollow_hub = {follow}\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n"
    ))
    .unwrap()
}

fn db() -> (tempfile::TempDir, Db) {
    let d = tempfile::tempdir().unwrap();
    let db = Db::open(&d.path().join("state.db")).unwrap();
    (d, db)
}

#[test]
fn off_by_default_and_off_without_a_remote_hub() {
    let l = link("0.1.90 (abc1234)", Some(false), "");
    let mut i = input("0.1.80 (def5678)", &l, None);
    i.follow = false;
    let (step, st) = decide(&i, &State::default());
    assert!(matches!(step, Step::Off(_)), "{step:?}");
    assert!(st.ask.is_empty());
    i.follow = true;
    i.remote_hub = false;
    let (step, st) = decide(&i, &State::default());
    assert!(matches!(step, Step::Off(_)), "{step:?}");
    assert!(st.ask.is_empty());
    // A config that never turned it on shows nothing in /status or doctor.
    let (_d, db) = db();
    let cfg = cfg_for_tests(false);
    assert!(status_json(&cfg, &db).is_null());
    assert!(doctor_line(&cfg, &db, now()).is_none());
}

#[test]
fn the_same_release_or_an_older_hub_is_never_followed() {
    // The same release, another build.
    let l = link("0.1.80 (abc1234)", Some(false), "0.1.80");
    let (step, st) = decide(&input("0.1.80 (def5678)", &l, None), &State::default());
    assert_eq!(step, Step::Wait("on the hub's version 0.1.80".into()));
    assert!(st.ask.is_empty() && st.running.is_empty());
    // The hub is older: never a downgrade, even with a slot.
    let l = link("0.1.70", Some(false), "0.1.70");
    let (step, st) = decide(&input("0.1.80", &l, None), &State::default());
    assert!(
        matches!(&step, Step::Wait(t) if t.contains("never a downgrade")),
        "{step:?}"
    );
    assert!(st.ask.is_empty() && st.running.is_empty());
    // A hub that has not said its version.
    let l = link("", Some(false), "");
    let (step, _) = decide(&input("0.1.80", &l, None), &State::default());
    assert!(matches!(step, Step::Wait(_)));
}

#[test]
fn a_newer_hub_is_asked_for_the_slot_then_followed_to_its_exact_version() {
    let l = link("0.1.90 (abc1234)", Some(false), "");
    let (step, st) = decide(&input("0.1.80", &l, None), &State::default());
    assert_eq!(step, Step::Ask("0.1.90".into()));
    assert_eq!(st.ask, "0.1.90");
    assert!(st.running.is_empty());
    // A slot for another version is not this one.
    let l = link("0.1.90", Some(false), "0.1.89");
    let (step, _) = decide(&input("0.1.80", &l, None), &st);
    assert_eq!(step, Step::Ask("0.1.90".into()));
    // The slot: go, to the hub's exact version, and keep asking while it runs.
    let l = link("0.1.90", Some(false), "0.1.90");
    let (step, st) = decide(&input("0.1.80", &l, None), &st);
    assert_eq!(step, Step::Go("0.1.90".into()));
    assert_eq!(st.running, "0.1.90");
    assert_eq!(st.ask, "0.1.90");
    // The next check while it runs starts nothing new.
    let (step, st2) = decide(&input("0.1.80", &l, None), &st);
    assert_eq!(step, Step::Wait("upgrading to 0.1.90".into()));
    assert_eq!(st2.ask, "0.1.90");
}

#[test]
fn a_busy_worker_defers_with_a_growing_back_off() {
    let l = link("0.1.90", Some(false), "0.1.90");
    let (step, st) = decide(
        &input("0.1.80", &l, Some("1 running (a)")),
        &State::default(),
    );
    assert!(
        matches!(&step, Step::Wait(t) if t.contains("busy (1 running (a))")),
        "{step:?}"
    );
    // Busy: no ask (the slot goes to another worker), no upgrade.
    assert!(st.ask.is_empty() && st.running.is_empty());
    assert_eq!(st.busy_tries, 1);
    assert_eq!(st.next_try, "2026-12-10T12:01:00Z");
    // Before `next_try` nothing is checked, even when idle.
    let (step, _) = decide(&input("0.1.80", &l, None), &st);
    assert!(
        matches!(&step, Step::Wait(t) if t.contains("next check after")),
        "{step:?}"
    );
    // After it, busy again: the wait doubles.
    let mut later = input("0.1.80", &l, Some("1 queued (b)"));
    later.now = "2026-12-10T12:02:00Z".parse().unwrap();
    let (_, st) = decide(&later, &st);
    assert_eq!(st.busy_tries, 2);
    assert_eq!(st.next_try, "2026-12-10T12:04:00Z");
    assert_eq!(
        [
            busy_wait(1),
            busy_wait(2),
            busy_wait(3),
            busy_wait(6),
            busy_wait(40)
        ],
        [60, 120, 240, 1800, 1800].map(Duration::from_secs)
    );
    // Idle at last: the tries start over and it goes.
    let mut idle = input("0.1.80", &l, None);
    idle.now = "2026-12-10T12:05:00Z".parse().unwrap();
    let (step, st) = decide(&idle, &st);
    assert_eq!(step, Step::Go("0.1.90".into()));
    assert_eq!(st.busy_tries, 0);
    assert!(st.next_try.is_empty());
}

#[test]
fn a_hold_on_the_hub_or_an_old_hub_gives_no_upgrade() {
    for (hold, word) in [(Some(true), "held on the hub"), (None, "no upgrade slot")] {
        let l = link("0.1.90", hold, "0.1.90");
        let (step, st) = decide(&input("0.1.80", &l, None), &State::default());
        assert!(
            matches!(&step, Step::Wait(t) if t.contains(word)),
            "{step:?}"
        );
        assert!(st.ask.is_empty() && st.running.is_empty());
    }
}

/// The release-notes hold: a release marked LOCKSTEP or WORKERS-FIRST is not
/// applied, and that version is not tried again; the next one is.
#[test]
fn a_hold_marker_in_the_release_notes_blocks_that_version() {
    assert_eq!(
        hold_in("LOCKSTEP: all hosts must upgrade together"),
        Some("LOCKSTEP")
    );
    assert_eq!(hold_in("Roll out WORKERS-FIRST."), Some("WORKERS-FIRST"));
    assert_eq!(hold_in("Fixes and docs."), None);

    let (_d, db) = db();
    let calls = RefCell::new(Vec::<&str>::new());
    let notes = |_: &str| Ok("## Notes\nLOCKSTEP: all hosts must upgrade together".to_string());
    let u = stub(
        &calls,
        &notes,
        Ok(None),
        Ok("0.1.90 (abc1234)".into()),
        true,
    );
    let text = run_upgrade(&db, "0.1.80 (def5678)", "0.1.90", &u, &now);
    assert!(text.contains("held"), "{text}");
    assert_eq!(*calls.borrow(), Vec::<&str>::new(), "nothing swapped");
    let st = load(&db);
    assert_eq!(st.held_version, "0.1.90");
    assert!(st.held_reason.contains("LOCKSTEP"));
    assert!(event_of(&st, "host-a").is_none(), "a hold is no event");

    let l = link("0.1.90", Some(false), "0.1.90");
    let (step, st) = decide(&input("0.1.80", &l, None), &st);
    assert!(
        matches!(&step, Step::Wait(t) if t.contains("held: ")),
        "{step:?}"
    );
    assert!(st.ask.is_empty());
    // The doctor names it.
    let cfg = cfg_for_tests(true);
    save(&db, &st);
    let (ok, detail, _) = doctor_line(&cfg, &db, now()).unwrap();
    assert!(!ok && detail.contains("0.1.90 held"), "{detail}");
    // The next release is followed again.
    let l = link("0.1.91", Some(false), "");
    let (step, _) = decide(&input("0.1.80", &l, None), &st);
    assert_eq!(step, Step::Ask("0.1.91".into()));
}

type Notes<'a> = &'a dyn Fn(&str) -> Result<String>;

fn stub<'a>(
    calls: &'a RefCell<Vec<&'static str>>,
    notes: Notes<'a>,
    busy: Result<Option<String>>,
    health: Result<String>,
    rollback_ok: bool,
) -> Upgrader<'a> {
    let busy = RefCell::new(Some(busy));
    let health = RefCell::new(Some(health));
    let busy: &'a dyn Fn() -> Result<Option<String>> =
        Box::leak(Box::new(move || busy.borrow_mut().take().unwrap()));
    let health: &'a dyn Fn(&str) -> Result<String> =
        Box::leak(Box::new(move |_: &str| health.borrow_mut().take().unwrap()));
    let swap: &'a dyn Fn(&str) -> Result<String> = Box::leak(Box::new(move |_: &str| {
        calls.borrow_mut().push("swap");
        Ok("upgraded".to_string())
    }));
    let restart: &'a dyn Fn() -> Result<String> = Box::leak(Box::new(move || {
        calls.borrow_mut().push("restart");
        Ok("restarted".to_string())
    }));
    let rollback: &'a dyn Fn() -> Result<String> = Box::leak(Box::new(move || {
        calls.borrow_mut().push("rollback");
        if rollback_ok {
            Ok("rolled back".to_string())
        } else {
            anyhow::bail!("worker is not idle")
        }
    }));
    Upgrader {
        notes,
        busy,
        swap,
        restart,
        health,
        rollback,
    }
}

#[test]
fn a_good_upgrade_records_done_and_sends_one_event() {
    let (_d, db) = db();
    let calls = RefCell::new(Vec::new());
    let notes = |_: &str| Ok("Fixes.".to_string());
    let u = stub(
        &calls,
        &notes,
        Ok(None),
        Ok("0.1.90 (abc1234)".into()),
        true,
    );
    let text = run_upgrade(&db, "0.1.80 (def5678)", "0.1.90", &u, &now);
    assert!(text.contains("done"), "{text}");
    assert_eq!(*calls.borrow(), vec!["swap", "restart"]);
    let mut st = load(&db);
    let (event, body) = event_of(&st, "host-a").unwrap();
    assert_eq!(event, crate::notify::Event::UpgradeDone);
    assert_eq!(event.as_str(), "upgrade_done");
    assert!(
        body.contains("host-a") && body.contains("0.1.80 -> 0.1.90"),
        "{body}"
    );
    st.reported = true;
    assert!(event_of(&st, "host-a").is_none(), "once");
}

/// The new version fails its health check: the old binary comes back, the
/// worker backs off for 6 hours, and one `upgrade_failed` event goes out.
#[test]
fn a_failed_health_check_rolls_back_backs_off_six_hours_and_sends_one_event() {
    let (_d, db) = db();
    let calls = RefCell::new(Vec::new());
    let notes = |_: &str| Ok(String::new());
    let u = stub(
        &calls,
        &notes,
        Ok(None),
        Err(anyhow::anyhow!("the worker did not answer within 180s")),
        true,
    );
    // The worker had gone for it: running is cleared by the record.
    let mut st = State {
        running: "0.1.90".into(),
        running_since: "2026-12-10T12:00:00Z".into(),
        ask: "0.1.90".into(),
        ..State::default()
    };
    save(&db, &st);
    let text = run_upgrade(&db, "0.1.80", "0.1.90", &u, &now);
    assert!(text.contains("failed"), "{text}");
    assert_eq!(*calls.borrow(), vec!["swap", "restart", "rollback"]);
    st = load(&db);
    assert!(st.running.is_empty());
    assert_eq!(st.backoff_until, "2026-12-10T18:00:00Z");
    let o = st.last.clone().unwrap();
    assert_eq!(o.kind, "failed");
    assert!(
        o.line.contains("health check: the worker did not answer")
            && o.line.contains("rolled back to 0.1.80"),
        "{}",
        o.line
    );
    let (event, body) = event_of(&st, "host-a").unwrap();
    assert_eq!(event, crate::notify::Event::UpgradeFailed);
    assert!(
        body.contains("target 0.1.90") && body.contains("health check"),
        "{body}"
    );
    st.reported = true;
    assert!(event_of(&st, "host-a").is_none(), "one event");

    // Inside the 6 hours: no new try, even idle with the slot.
    let l = link("0.1.90", Some(false), "0.1.90");
    let mut i = input("0.1.80", &l, None);
    i.now = "2026-12-10T17:59:00Z".parse().unwrap();
    let (step, _) = decide(&i, &st);
    assert!(
        matches!(&step, Step::Wait(t) if t.contains("failed")),
        "{step:?}"
    );
    let cfg = cfg_for_tests(true);
    save(&db, &st);
    let (ok, detail, hint) = doctor_line(&cfg, &db, i.now).unwrap();
    assert!(!ok && detail.contains("failed"), "{detail}");
    assert!(hint.unwrap().contains("2026-12-10T18:00:00Z"));
    // After it: tried again.
    i.now = "2026-12-10T18:01:00Z".parse().unwrap();
    let (step, _) = decide(&i, &st);
    assert_eq!(step, Step::Go("0.1.90".into()));
}

#[test]
fn a_version_that_answers_wrong_or_a_failed_rollback_is_a_failure_too() {
    let (_d, db) = db();
    let calls = RefCell::new(Vec::new());
    let notes = |_: &str| Ok(String::new());
    let u = stub(
        &calls,
        &notes,
        Ok(None),
        Ok("0.1.80 (def5678)".into()),
        false,
    );
    run_upgrade(&db, "0.1.80", "0.1.90", &u, &now);
    let o = load(&db).last.unwrap();
    assert_eq!(o.kind, "failed");
    assert!(
        o.line.contains("answers with 0.1.80, not 0.1.90"),
        "{}",
        o.line
    );
    assert!(o.line.contains("run `atr rollback`"), "{}", o.line);
}

#[test]
fn busy_or_unreadable_notes_defer_without_a_swap_or_an_event() {
    let (_d, db) = db();
    let calls = RefCell::new(Vec::new());
    let notes = |_: &str| Ok(String::new());
    let u = stub(
        &calls,
        &notes,
        Ok(Some("1 queued (b)".into())),
        Ok(String::new()),
        true,
    );
    run_upgrade(&db, "0.1.80", "0.1.90", &u, &now);
    let st = load(&db);
    assert_eq!(st.last.as_ref().unwrap().kind, "deferred");
    assert_eq!(st.next_try, "2026-12-10T12:30:00Z");
    assert!(event_of(&st, "host-a").is_none());

    let bad = |_: &str| -> Result<String> { anyhow::bail!("HTTP 503") };
    let u = stub(&calls, &bad, Ok(None), Ok(String::new()), true);
    run_upgrade(&db, "0.1.80", "0.1.90", &u, &now);
    assert!(load(&db)
        .last
        .unwrap()
        .line
        .contains("release notes not readable"));
    // Never newer than the hub's version, never a downgrade.
    let u = stub(&calls, &notes, Ok(None), Ok(String::new()), true);
    run_upgrade(&db, "0.1.90", "0.1.80", &u, &now);
    assert!(load(&db).last.unwrap().line.contains("not newer"));
    assert!(calls.borrow().is_empty(), "{:?}", calls.borrow());
}

#[test]
fn an_upgrade_that_never_reports_back_counts_as_failed() {
    let st = State {
        running: "0.1.90".into(),
        running_since: "2026-12-10T11:30:00Z".into(),
        ..State::default()
    };
    let l = link("0.1.90", Some(false), "0.1.90");
    let (step, st) = decide(&input("0.1.80", &l, None), &st);
    assert!(
        matches!(&step, Step::Wait(t) if t.contains("failed")),
        "{step:?}"
    );
    assert!(st.running.is_empty());
    assert!(st
        .last
        .unwrap()
        .line
        .contains("did not finish within 20 min"));
    assert_eq!(st.backoff_until, "2026-12-10T18:00:00Z");
}

#[test]
fn status_shows_the_state_and_the_last_upgrade() {
    let (_d, db) = db();
    let cfg = cfg_for_tests(true);
    record(&db, "0.1.80", "0.1.90", "done", "ok", now());
    let mut st = load(&db);
    st.note = "on the hub's version 0.1.90".into();
    save(&db, &st);
    let v = json!({"follow_hub": status_json(&cfg, &db)});
    assert_eq!(v["follow_hub"]["enabled"], true);
    assert_eq!(
        status_line(&v).unwrap(),
        "follow hub: on the hub's version 0.1.90; last upgrade done 0.1.90 at 2026-12-10T12:00:00Z"
    );
    assert!(status_line(&json!({"follow_hub": null})).is_none());
}

fn shared(dir: &std::path::Path, follow: bool) -> std::sync::Arc<Shared> {
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
[host]
enabled = false
[hub_report]
hub_url = "http://127.0.0.1:1"
worker = "host-a"
[upgrade]
follow_hub = {follow}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
        d = dir.display()
    ))
    .unwrap();
    Shared::from_config(dir.join("config.toml"), cfg).unwrap()
}

/// The service's tick: a failure another process recorded goes out once,
/// and a newer hub with no slot yet makes the next report ask for one.
/// (No test reaches `Go`: that would start a real upgrade process.)
#[test]
fn the_tick_reports_an_outcome_once_and_asks_for_the_slot() {
    let d = tempfile::tempdir().unwrap();
    let s = shared(d.path(), true);
    let cfg = s.config.read().unwrap().clone();
    let l = Link {
        target: "http://127.0.0.1:1/hub/report".into(),
        worker: "host-a".into(),
        hub_version: "999.0.0 (abc1234)".into(),
        upgrade_hold: Some(false),
        ..Link::default()
    };
    s.db.meta_set("hub_report_state", &serde_json::to_string(&l).unwrap())
        .unwrap();
    // A failure recorded long ago: its back-off is over, its event unsent.
    record(
        &s.db,
        "0.1.80",
        "999.0.0",
        "failed",
        "health check: no answer",
        now(),
    );
    let step = tick(&s, &cfg, "2026-12-11T12:00:00Z".parse().unwrap());
    assert_eq!(step, Step::Ask("999.0.0".into()));
    let st = load(&s.db);
    assert!(st.reported, "the failure went out");
    assert_eq!(st.ask, "999.0.0");
    assert_eq!(asking(&s.db), "999.0.0");
    // A second tick sends nothing new.
    assert!(event_of(&st, "host-a").is_none());

    // Off with a record left: the tick still runs, asks for nothing.
    let d2 = tempfile::tempdir().unwrap();
    let off = shared(d2.path(), false);
    let cfg = off.config.read().unwrap().clone();
    assert!(matches!(tick(&off, &cfg, now()), Step::Off(_)));
    assert_eq!(asking(&off.db), "");
}
