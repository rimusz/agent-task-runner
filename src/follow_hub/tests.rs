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

/// `l` as the answer to a report that got through at `at`.
fn answered(mut l: Link, at: &str) -> Link {
    l.last_ok = at.into();
    l
}

/// Two live answers in a row that both give the slot for `hub`, the second
/// at `at`: the first only marks the grant, the second goes.
fn granted_twice(own: &str, hub: &str, at: Timestamp, st: &State) -> (Step, State) {
    let first = answered(
        link(hub, Some(false), hub),
        &stamp(at.checked_sub(SignedDuration::from_secs(30)).unwrap()),
    );
    let mut i = input(own, &first, None);
    i.now = at;
    let (step, st) = decide(&i, st);
    assert!(
        matches!(step, Step::Ask(_)),
        "first grant only marks: {step:?}"
    );
    let second = answered(link(hub, Some(false), hub), &stamp(at));
    let mut i = input(own, &second, None);
    i.now = at;
    decide(&i, &st)
}

fn input<'a>(own: &'a str, l: &'a Link, busy: Option<&str>) -> Input<'a> {
    Input {
        follow: true,
        remote_hub: true,
        trusted_hub: true,
        own,
        link: Some(l),
        busy: busy.map(str::to_string),
        now: now(),
        on_disk: None,
    }
}

fn cfg_for_tests(follow: bool) -> Config {
    crate::config::parse_config_toml(&format!(
        "listen = \"127.0.0.1:0\"\nstate_db = \"/nonexistent/state.db\"\n[hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"host-a\"\n[upgrade]\nfollow_hub = {follow}\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n"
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
    // On, with no hub to report to: the doctor says it cannot work.
    let no_hub = crate::config::parse_config_toml(
        "listen = \"127.0.0.1:0\"\nstate_db = \"/nonexistent/state.db\"\n[upgrade]\nfollow_hub = true\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
    )
    .unwrap();
    let (ok, detail, hint) = doctor_line(&no_hub, &db, now()).unwrap();
    assert!(!ok && detail.contains("reports to no hub"), "{detail}");
    assert!(hint.unwrap().contains("[hub_report] hub_url"));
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
    // The slot: the first answer that gives it is only marked; the same
    // answer read again changes nothing.
    let l = answered(
        link("0.1.90", Some(false), "0.1.90"),
        "2026-12-10T11:59:30Z",
    );
    let (step, st) = decide(&input("0.1.80", &l, None), &st);
    assert_eq!(step, Step::Ask("0.1.90".into()));
    assert_eq!(st.slot_seen, "2026-12-10T11:59:30Z");
    let (step, st) = decide(&input("0.1.80", &l, None), &st);
    assert_eq!(step, Step::Ask("0.1.90".into()));
    // A later answer gives it again: go, to the hub's exact version, and
    // keep asking while it runs.
    let l = answered(
        link("0.1.90", Some(false), "0.1.90"),
        "2026-12-10T11:59:59Z",
    );
    let (step, st) = decide(&input("0.1.80", &l, None), &st);
    assert_eq!(step, Step::Go("0.1.90".into()));
    assert!(st.slot_seen.is_empty());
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
    let (step, st) = granted_twice(
        "0.1.80",
        "0.1.90",
        "2026-12-10T12:05:00Z".parse().unwrap(),
        &st,
    );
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
    assert_eq!(
        hold_in("- **WORKERS-FIRST**: roll out the workers first"),
        Some("WORKERS-FIRST")
    );
    assert_eq!(hold_in("## Notes\n> LOCKSTEP"), Some("LOCKSTEP"));
    assert_eq!(hold_in("Fixes and docs."), None);
    // Only a line that starts with the marker holds: a sentence that
    // mentions it (this feature's own changelog does) does not.
    assert_eq!(
        hold_in("- A release marked `LOCKSTEP` is rolled out by hand."),
        None
    );
    assert_eq!(hold_in("LOCKSTEPPED"), None);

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
    let text = run(&db, "0.1.80 (def5678)", "0.1.90", &u);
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
    // The doctor names it while the hub runs that release and this worker
    // is behind it.
    let d = tempfile::tempdir().unwrap();
    let s = shared(d.path(), true);
    let cfg = s.config.snapshot();
    let store_link = |hub: &str| {
        let l = Link {
            target: "http://127.0.0.1:1/hub/report".into(),
            worker: "host-a".into(),
            hub_version: hub.into(),
            ..Link::default()
        };
        s.db.meta_set("hub_report_state", &serde_json::to_string(&l).unwrap())
            .unwrap();
    };
    let mut held = st.clone();
    held.held_version = "999.0.0".into();
    save(&s.db, &held);
    store_link("999.0.0 (abc1234)");
    let (ok, detail, _) = doctor_line(&cfg, &s.db, now()).unwrap();
    assert!(!ok && detail.contains("999.0.0 held"), "{detail}");
    // The hub moved on: the old hold is history, doctor is quiet about it.
    store_link("999.0.1");
    let (ok, detail, _) = doctor_line(&cfg, &s.db, now()).unwrap();
    assert!(ok, "{detail}");
    // And the next check drops it, and follows the next release.
    let l = link("0.1.91", Some(false), "");
    let (step, st) = decide(&input("0.1.80", &l, None), &st);
    assert_eq!(step, Step::Ask("0.1.91".into()));
    assert!(st.held_version.is_empty() && st.held_reason.is_empty());
    // A worker that reached the held release by hand drops it too.
    let mut by_hand = State {
        held_version: "0.1.90".into(),
        held_reason: "LOCKSTEP".into(),
        ..State::default()
    };
    let l = link("0.1.90", Some(false), "");
    (_, by_hand) = decide(&input("0.1.90", &l, None), &by_hand);
    assert!(by_hand.held_version.is_empty());
}

/// Review of #423: a remembered grant is not a grant. The worker goes only
/// on a live answer (the last report got through, younger than the hub's
/// lease) confirmed by a later one; a hub that restarted in between and
/// gave the slot to another worker wins.
#[test]
fn a_stale_or_unconfirmed_grant_never_starts_an_upgrade() {
    let at: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
    let st = State {
        slot_seen: "2026-12-10T11:40:00Z".into(),
        ..State::default()
    };
    // The last good answer is older than the 15 minute lease.
    let old = answered(
        link("0.1.90", Some(false), "0.1.90"),
        "2026-12-10T11:44:00Z",
    );
    let mut i = input("0.1.80", &old, None);
    i.now = at;
    let (step, st2) = decide(&i, &st);
    assert_eq!(step, Step::Ask("0.1.90".into()));
    assert!(st2.running.is_empty());
    assert!(st2.slot_seen.is_empty(), "the old mark is dropped");
    // Reports are failing: the stored grant is not used, however fresh.
    let mut failing = answered(
        link("0.1.90", Some(false), "0.1.90"),
        "2026-12-10T11:59:50Z",
    );
    failing.failures = 2;
    let mut i = input("0.1.80", &failing, None);
    i.now = at;
    let (step, st2) = decide(&i, &st);
    assert_eq!(step, Step::Ask("0.1.90".into()));
    assert!(st2.running.is_empty());
    assert!(st2.slot_seen.is_empty(), "the old mark is dropped");
    // So one good answer after the outage only marks again.
    let back = answered(
        link("0.1.90", Some(false), "0.1.90"),
        "2026-12-10T11:59:59Z",
    );
    let mut i = input("0.1.80", &back, None);
    i.now = at;
    let (step, _) = decide(&i, &st2);
    assert_eq!(step, Step::Ask("0.1.90".into()));
    // The hub restarted after the first grant and gave the slot to another
    // worker: its answer says no slot, the mark is dropped, and the next
    // grant has to be confirmed again.
    let first = answered(
        link("0.1.90", Some(false), "0.1.90"),
        "2026-12-10T11:59:00Z",
    );
    let (_, st2) = decide(&input("0.1.80", &first, None), &State::default());
    assert_eq!(st2.slot_seen, "2026-12-10T11:59:00Z");
    let lost = answered(link("0.1.90", Some(false), ""), "2026-12-10T11:59:30Z");
    let (step, st2) = decide(&input("0.1.80", &lost, None), &st2);
    assert_eq!(step, Step::Ask("0.1.90".into()));
    assert!(st2.slot_seen.is_empty());
    let again = answered(
        link("0.1.90", Some(false), "0.1.90"),
        "2026-12-10T11:59:55Z",
    );
    let (step, _) = decide(&input("0.1.80", &again, None), &st2);
    assert_eq!(
        step,
        Step::Ask("0.1.90".into()),
        "a new first grant only marks"
    );
}

/// Review of #423: an upgrade whose own record was lost, on a worker that
/// now runs the target, is done, not a failure with a 6 hour back-off.
#[test]
fn a_lost_record_on_the_target_version_is_done_not_failed() {
    let st = State {
        running: "0.1.90".into(),
        running_since: "2026-12-10T11:30:00Z".into(),
        ..State::default()
    };
    let l = link("0.1.90", Some(false), "");
    let (step, st) = decide(&input("0.1.90 (abc1234)", &l, None), &st);
    assert_eq!(step, Step::Wait("on the hub's version 0.1.90".into()));
    let o = st.last.clone().unwrap();
    assert_eq!(o.kind, "done");
    assert!(st.backoff_until.is_empty());
    assert_eq!(
        event_of(&st, "host-a").unwrap().0,
        crate::notify::Event::UpgradeDone
    );
}

/// [`run_upgrade`] as the service starts it: the record already says this
/// version is being upgraded (what `decide` stores before the spawn).
fn run(db: &Db, own: &str, version: &str, u: &Upgrader) -> String {
    update(db, |st| {
        st.running = version.to_string();
        st.running_since = stamp(now());
    });
    run_upgrade(db, own, version, u, &now)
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
            anyhow::bail!("rollback refused")
        }
    }));
    let restore_binary: &'a dyn Fn() -> Result<String> = Box::leak(Box::new(move || {
        calls.borrow_mut().push("restore_binary");
        Ok("restored the binary".to_string())
    }));
    Upgrader {
        notes,
        busy,
        swap,
        restart,
        health,
        rollback,
        restore_binary,
        reopen: Box::leak(Box::new(|| -> Result<Db> {
            anyhow::bail!("no second connection in this test")
        })),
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
    let text = run(&db, "0.1.80 (def5678)", "0.1.90", &u);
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
    let text = run(&db, "0.1.80", "0.1.90", &u);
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
    let (step, _) = granted_twice(
        "0.1.80",
        "0.1.90",
        "2026-12-10T18:01:00Z".parse().unwrap(),
        &st,
    );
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
    run(&db, "0.1.80", "0.1.90", &u);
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
    run(&db, "0.1.80", "0.1.90", &u);
    let st = load(&db);
    assert_eq!(st.last.as_ref().unwrap().kind, "deferred");
    assert_eq!(st.next_try, "2026-12-10T12:30:00Z");
    assert!(event_of(&st, "host-a").is_none());

    let bad = |_: &str| -> Result<String> { anyhow::bail!("HTTP 503") };
    let u = stub(&calls, &bad, Ok(None), Ok(String::new()), true);
    run(&db, "0.1.80", "0.1.90", &u);
    assert!(load(&db)
        .last
        .unwrap()
        .line
        .contains("release notes not readable"));
    // Never newer than the hub's version, never a downgrade.
    let u = stub(&calls, &notes, Ok(None), Ok(String::new()), true);
    run(&db, "0.1.90", "0.1.80", &u);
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
    // The process died after the swap: the line says the installed binary
    // is not the running one, and what to do.
    let st = State {
        running: "0.1.90".into(),
        running_since: "2026-12-10T11:30:00Z".into(),
        ..State::default()
    };
    let mut i = input("0.1.80", &l, None);
    i.on_disk = Some("0.1.90 (abc1234)".into());
    let (_, st) = decide(&i, &st);
    let line = st.last.unwrap().line;
    assert!(
        line.contains("the installed binary is 0.1.90, not the running 0.1.80")
            && line.contains("`atr rollback`"),
        "{line}"
    );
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

/// #508: a failed try at the version this worker already runs is over:
/// `atr status` and doctor stop naming it, and its back-off holds nothing.
#[test]
fn a_failure_at_the_running_version_is_not_shown() {
    let mut st = State::default();
    fail(&mut st, "0.1.89", "0.1.90", "health check failed", now());
    st.note = "on the hub's version 0.1.90".into();
    // Still behind it: the failure and its back-off show.
    let v = json!({"follow_hub": status_json_of(true, &st, "0.1.89")});
    assert!(
        status_line(&v)
            .unwrap()
            .contains("last upgrade failed 0.1.90"),
        "{v}"
    );
    assert_eq!(v["follow_hub"]["backoff_until"], "2026-12-10T18:00:00Z");
    // On that version (upgraded by hand) or past it: gone.
    for own in ["0.1.90", "0.1.90 (abc1234)", "0.1.91"] {
        let v = json!({"follow_hub": status_json_of(true, &st, own)});
        assert_eq!(
            status_line(&v).unwrap(),
            "follow hub: on the hub's version 0.1.90",
            "{own}"
        );
        assert_eq!(v["follow_hub"]["backoff_until"], "", "{own}");
    }
    // A note from before the upgrade that still names the failure.
    st.note =
        "hub runs 0.1.90; the last upgrade failed, next try after 2026-12-10T18:00:00Z".into();
    let v = json!({"follow_hub": status_json_of(true, &st, "0.1.90")});
    assert_eq!(
        status_line(&v).unwrap(),
        "follow hub: waiting for the next check"
    );
    // Doctor shows the same rewrite, not the stale note (#508 review).
    let (_d, db) = db();
    save(&db, &st);
    let cfg = cfg_for_tests(true);
    let (ok, detail, _) = doctor_line_of(&cfg, &db, now(), "0.1.90").unwrap();
    assert!(ok, "{detail}");
    assert_eq!(detail, "waiting for the next check");
    // Still behind the failed version: doctor still names the note.
    let later = "2026-12-10T19:00:00Z".parse().unwrap();
    let (_, detail, _) = doctor_line_of(&cfg, &db, later, "0.1.89").unwrap();
    assert!(detail.contains("the last upgrade failed"), "{detail}");
    // A done upgrade is history worth showing on any version.
    let mut done = State::default();
    record_in(&mut done, "0.1.89", "0.1.90", "done", "ok", now());
    let v = json!({"follow_hub": status_json_of(true, &done, "0.1.90")});
    assert!(status_line(&v)
        .unwrap()
        .contains("last upgrade done 0.1.90"));
}

/// #508: the back-off of a failure this worker is past does not hold the
/// next release.
#[test]
fn a_failure_that_is_over_does_not_back_off_the_next_release() {
    let mut st = State::default();
    fail(&mut st, "0.1.89", "0.1.90", "health check failed", now());
    let l = answered(link("0.1.91", Some(false), ""), &stamp(now()));
    let (step, after) = decide(&input("0.1.90", &l, None), &st);
    assert!(matches!(step, Step::Ask(_)), "{step:?}");
    assert!(after.backoff_until.is_empty());
    // Still on the old version: the back-off holds.
    let (step, _) = decide(&input("0.1.89", &l, None), &st);
    assert!(
        matches!(&step, Step::Wait(w) if w.contains("last upgrade failed")),
        "{step:?}"
    );
}

fn shared(dir: &std::path::Path, follow: bool) -> std::sync::Arc<Shared> {
    shared_with(dir, follow, "")
}

fn shared_with(dir: &std::path::Path, follow: bool, extra: &str) -> std::sync::Arc<Shared> {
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
{extra}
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
    let cfg = s.config.snapshot();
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
    let step = tick(
        &s.config,
        &s.db,
        &cfg,
        "2026-12-11T12:00:00Z".parse().unwrap(),
    );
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
    let cfg = off.config.snapshot();
    assert!(matches!(
        tick(&off.config, &off.db, &cfg, now()),
        Step::Off(_)
    ));
    assert_eq!(asking(&off.db), "");
}

/// Review of #423: the outcome also runs the `[notify] command` hook, once.
#[test]
fn the_outcome_runs_the_notify_hook_once() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("hook.out");
    let s = shared_with(
        d.path(),
        true,
        &format!(
            "[notify]\ncommand = \"printf '%s %s %s;' \\\"$ATR_ALERT_KIND\\\" \\\"$ATR_UPGRADE_VERSION\\\" \\\"$ATR_WORKER\\\" >> {}\"\n",
            out.display()
        ),
    );
    let cfg = s.config.snapshot();
    record(&s.db, "0.1.80", "999.0.0", "done", "ok", now());
    tick(&s.config, &s.db, &cfg, now());
    tick(&s.config, &s.db, &cfg, now());
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "upgrade_done 999.0.0 host-a;"
    );
}

/// Review of #423: the rollback renames the saved state db over the live
/// file, so the outcome must be written through a new connection. Runs the
/// real restore against a temp backup with the first connection still
/// open, then reads the result through a fresh one.
#[test]
fn the_outcome_after_a_real_rollback_lands_in_the_restored_db() {
    let d = tempfile::tempdir().unwrap();
    let state = d.path().join("state.db");
    let cfg_path = d.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "listen = \"127.0.0.1:0\"\nstate_db = \"{}\"\nworktree_root = \"{}\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
            state.display(),
            d.path().join("work").display()
        ),
    )
    .unwrap();
    let marked = State {
        running: "0.1.90".into(),
        running_since: stamp(now()),
        ask: "0.1.90".into(),
        ..State::default()
    };
    // The live db, open for the whole upgrade, as `upgrade_cmd` holds it.
    let live = Db::open(&state).unwrap();
    save(&live, &marked);
    // The backup the swap made: the same state, in a db of its own.
    let backup = d.path().join("backup");
    std::fs::create_dir_all(&backup).unwrap();
    {
        let b = Db::open(&backup.join("state.db")).unwrap();
        save(&b, &marked);
    }
    std::fs::write(backup.join("atr"), b"old build").unwrap();
    let bin = d.path().join("atr");
    std::fs::write(&bin, b"new build").unwrap();

    let calls = RefCell::new(Vec::new());
    let notes = |_: &str| Ok(String::new());
    let mut u = stub(
        &calls,
        &notes,
        Ok(None),
        Err(anyhow::anyhow!("the worker did not answer within 180s")),
        true,
    );
    let rollback = || {
        crate::upgrade::rollback_forced_with(&cfg_path, &bin, &backup, &|| Ok("restarted".into()))
    };
    let reopen = || Db::open(&state);
    u.rollback = &rollback;
    u.reopen = &reopen;
    let text = run_upgrade(&live, "0.1.80", "0.1.90", &u, &now);
    assert!(text.contains("failed"), "{text}");
    assert_eq!(std::fs::read(&bin).unwrap(), b"old build");

    let st = load(&Db::open(&state).unwrap());
    assert!(st.running.is_empty(), "{st:?}");
    assert_eq!(st.backoff_until, "2026-12-10T18:00:00Z");
    let o = st.last.unwrap();
    assert_eq!(o.kind, "failed");
    assert!(o.line.contains("health check"), "{}", o.line);
}

/// Review of #423: a restart refused because work arrived during the
/// download puts only the binary back (no db restore, no restart: the work
/// is not interrupted) and tries again in 30 minutes, not 6 hours.
#[test]
fn a_restart_refused_for_new_work_defers_instead_of_failing() {
    let (_d, db) = db();
    let calls = RefCell::new(Vec::new());
    let notes = |_: &str| Ok(String::new());
    let mut u = stub(&calls, &notes, Ok(None), Ok(String::new()), true);
    let restart = || -> Result<String> {
        Err(crate::service::NotIdle(
            "worker is not idle: 1 queued (app-12). Not restarting: a restart would interrupt it."
                .into(),
        )
        .into())
    };
    u.restart = &restart;
    run(&db, "0.1.80", "0.1.90", &u);
    let st = load(&db);
    let o = st.last.clone().unwrap();
    assert_eq!(o.kind, "deferred", "{o:?}");
    assert!(st.backoff_until.is_empty());
    assert_eq!(st.next_try, "2026-12-10T12:30:00Z");
    assert!(event_of(&st, "host-a").is_none());
    assert_eq!(*calls.borrow(), vec!["swap", "restore_binary"]);
    // A health check that fails is the other path: the full rollback.
    let (_d2, db2) = self::db();
    let calls2 = RefCell::new(Vec::new());
    let u2 = stub(
        &calls2,
        &notes,
        Ok(None),
        Err(anyhow::anyhow!("no answer")),
        true,
    );
    run(&db2, "0.1.80", "0.1.90", &u2);
    assert_eq!(*calls2.borrow(), vec!["swap", "restart", "rollback"]);
    // An error that only reads like the busy one is a failure.
    let (_d3, db3) = self::db();
    let calls3 = RefCell::new(Vec::new());
    let mut u3 = stub(&calls3, &notes, Ok(None), Ok(String::new()), true);
    let restart3 = || -> Result<String> { anyhow::bail!("launchctl: worker is not idle (sic)") };
    u3.restart = &restart3;
    run(&db3, "0.1.80", "0.1.90", &u3);
    assert_eq!(load(&db3).last.unwrap().kind, "failed");
    assert_eq!(*calls3.borrow(), vec!["swap", "rollback"]);
}

/// Review of #423: the upgrade stops when the service's watchdog gave it up
/// (the hub slot went with it): before the swap nothing changes, after the
/// swap only the binary goes back and nothing restarts.
#[test]
fn an_upgrade_the_service_gave_up_never_restarts() {
    let notes = |_: &str| Ok(String::new());
    // Given up before the process starts its swap.
    let (_d, db) = db();
    let calls = RefCell::new(Vec::new());
    let u = stub(&calls, &notes, Ok(None), Ok("0.1.90".into()), true);
    let text = run_upgrade(&db, "0.1.80", "0.1.90", &u, &now);
    assert!(text.contains("stopped"), "{text}");
    assert!(calls.borrow().is_empty(), "{:?}", calls.borrow());
    // Given up during a slow swap.
    let (_d, db) = self::db();
    let calls = RefCell::new(Vec::new());
    let mut u = stub(&calls, &notes, Ok(None), Ok("0.1.90".into()), true);
    let swap = |_: &str| -> Result<String> {
        calls.borrow_mut().push("swap");
        // The watchdog fires meanwhile and records a failure.
        record(&db, "0.1.80", "0.1.90", "failed", "did not finish", now());
        Ok("upgraded".into())
    };
    u.swap = &swap;
    let text = run(&db, "0.1.80", "0.1.90", &u);
    assert!(
        text.contains("stopped") && text.contains("binary is back"),
        "{text}"
    );
    assert_eq!(*calls.borrow(), vec!["swap", "restore_binary"]);
}

/// Review of #423: a success ends the back-off of an earlier failure.
#[test]
fn a_done_upgrade_clears_an_old_back_off() {
    let (_d, db) = db();
    record(&db, "0.1.80", "0.1.90", "failed", "x", now());
    assert!(!load(&db).backoff_until.is_empty());
    record(&db, "0.1.80", "0.1.90", "done", "ok", now());
    assert!(load(&db).backoff_until.is_empty());
}

/// Review of #423: each step of the upgrade moves the watchdog's start, so
/// a slow step is not taken for a dead process.
#[test]
fn every_step_of_the_upgrade_moves_the_watchdog_start() {
    let (_d, db) = db();
    save(
        &db,
        &State {
            running: "0.1.90".into(),
            running_since: "2026-12-10T11:00:00Z".into(),
            ..State::default()
        },
    );
    let calls = RefCell::new(Vec::new());
    let notes = |_: &str| Ok(String::new());
    let mut u = stub(&calls, &notes, Ok(None), Ok("0.1.90".into()), true);
    let seen = RefCell::new(Vec::new());
    let health = |_: &str| -> Result<String> {
        seen.borrow_mut().push(load(&db).running_since);
        Ok("0.1.90".into())
    };
    u.health = &health;
    run(&db, "0.1.80", "0.1.90", &u);
    assert_eq!(*seen.borrow(), vec!["2026-12-10T12:00:00Z".to_string()]);
}

/// Review of #423: the swap's own idle gate refusing (work arrived after
/// the first check) changes nothing and is a 30 minute defer.
#[test]
fn a_swap_refused_for_new_work_defers() {
    let (_d, db) = db();
    let calls = RefCell::new(Vec::new());
    let notes = |_: &str| Ok(String::new());
    let mut u = stub(&calls, &notes, Ok(None), Ok(String::new()), true);
    let swap = |_: &str| -> Result<String> {
        Err(crate::service::NotIdle(
            "worker is not idle: 1 running (app-12). Not upgrading: a restart would interrupt it."
                .into(),
        )
        .into())
    };
    u.swap = &swap;
    run(&db, "0.1.80", "0.1.90", &u);
    let st = load(&db);
    assert_eq!(st.last.unwrap().kind, "deferred");
    assert!(st.backoff_until.is_empty());
    assert_eq!(st.next_try, "2026-12-10T12:30:00Z");
}

#[test]
fn a_plain_http_hub_on_another_host_is_not_followed() {
    // #555: the hub's version and slot could be changed on the way.
    let l = link("0.9.0", Some(false), "0.9.0");
    let mut i = input("0.8.0", &l, None);
    i.trusted_hub = false;
    let (step, st) = decide(&i, &State::default());
    match step {
        Step::Off(why) => assert!(why.contains("trust_plain_http"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(st.ask.is_empty());
}
