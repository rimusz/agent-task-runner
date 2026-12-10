//! #255: a wait the hub meets on every intake poll is one INFO line when it
//! starts, one when its reason changes and one reminder per
//! `placement::WAIT_REMIND`. Every other pass says it at DEBUG.

use super::*;
use placement::{WaitSay, WAIT_REMIND};

/// Run `f` and return what it logged, DEBUG and up, one `LEVEL message
/// fields` line per event.
pub(super) fn logged(f: impl FnOnce()) -> Vec<String> {
    use std::io::Write;
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    let buf = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Buf(buf.clone()))
        .with_max_level(tracing::Level::DEBUG)
        .with_target(false)
        .with_ansi(false)
        .without_time()
        .compact()
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let bytes = buf.lock().unwrap().clone();
    String::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|l| l.trim().to_string())
        .collect()
}

/// The lines of one level that carry `msg`.
fn at<'a>(lines: &'a [String], level: &str, msg: &str) -> Vec<&'a str> {
    lines
        .iter()
        .filter(|l| l.starts_with(level) && l.contains(msg))
        .map(|l| l.as_str())
        .collect()
}

/// Both workers over their load limit: a coding issue has nowhere to go.
fn overload(r: &Rig) {
    r.st.set("mhost", Some(status_compute(31.0, 14, 20_000)));
    r.st.set("m1", Some(status_compute(9.0, 10, 20_000)));
}

#[test]
fn say_wait_is_info_once_then_quiet_until_the_reason_changes_or_a_reminder_is_due() {
    let m = placement::Memo::new();
    let t0 = Instant::now();
    let secs = Duration::from_secs;
    assert_eq!(m.say_wait_at(REPO, 42, "a", t0), WaitSay::Started);
    // A 5s intake poll for almost ten minutes: nothing more at INFO.
    for i in 1..120 {
        assert_eq!(
            m.say_wait_at(REPO, 42, "a", t0 + secs(5 * i)),
            WaitSay::Quiet,
            "poll {i}"
        );
    }
    assert_eq!(
        m.say_wait_at(REPO, 42, "a", t0 + WAIT_REMIND),
        WaitSay::Reminder(WAIT_REMIND)
    );
    assert_eq!(
        m.say_wait_at(REPO, 42, "a", t0 + WAIT_REMIND + secs(5)),
        WaitSay::Quiet
    );
    // The next reminder counts from the last one and says the whole wait.
    assert_eq!(
        m.say_wait_at(REPO, 42, "a", t0 + WAIT_REMIND * 2 + secs(5)),
        WaitSay::Reminder(WAIT_REMIND * 2 + secs(5))
    );
    // Another reason is said at once and starts its own clock.
    let t1 = t0 + WAIT_REMIND * 2 + secs(10);
    assert_eq!(m.say_wait_at(REPO, 42, "b", t1), WaitSay::Changed);
    assert_eq!(m.say_wait_at(REPO, 42, "b", t1 + secs(5)), WaitSay::Quiet);
    assert_eq!(
        m.say_wait_at(REPO, 42, "b", t1 + WAIT_REMIND),
        WaitSay::Reminder(WAIT_REMIND)
    );
    // Back to the first reason is a change too.
    assert_eq!(
        m.say_wait_at(REPO, 42, "a", t1 + WAIT_REMIND + secs(5)),
        WaitSay::Changed
    );
    // Issues do not share a wait.
    assert_eq!(m.say_wait_at(REPO, 43, "a", t1), WaitSay::Started);
    assert_eq!(m.say_wait_at("acme/other", 42, "a", t1), WaitSay::Started);
}

#[test]
fn a_wait_that_ended_is_said_as_new_when_it_comes_back() {
    let m = placement::Memo::new();
    let t0 = Instant::now();
    let watched: HashSet<String> = [REPO.to_string()].into();
    let seen: HashSet<(String, i64)> = HashSet::new();
    // Claimed (or closed): the next wait for that issue is a new one.
    assert_eq!(m.say_wait_at(REPO, 42, "a", t0), WaitSay::Started);
    m.clear_wait(REPO, 42);
    assert_eq!(m.say_wait_at(REPO, 42, "a", t0), WaitSay::Started);
    // Met again in the next pass: kept, and still quiet.
    m.retain_waits(&watched, &seen);
    assert_eq!(m.say_wait_at(REPO, 42, "a", t0), WaitSay::Quiet);
    m.retain_waits(&watched, &seen);
    // A whole pass without it (label removed, issue gone): forgotten.
    m.retain_waits(&watched, &seen);
    assert_eq!(m.say_wait_at(REPO, 42, "a", t0), WaitSay::Started);
    // A pass over other repos does not touch it.
    let elsewhere: HashSet<String> = ["acme/other".to_string()].into();
    m.retain_waits(&elsewhere, &seen);
    m.retain_waits(&elsewhere, &seen);
    assert_eq!(m.say_wait_at(REPO, 42, "a", t0), WaitSay::Quiet);
}

#[test]
fn an_issue_nobody_can_take_logs_hub_waiting_once_not_on_every_poll() {
    let r = rig("");
    overload(&r);
    r.gh.issue(REPO, 42, &["atr:code"]);
    let lines = logged(|| {
        for _ in 0..6 {
            assert_eq!(r.hub().intake_tick().unwrap(), 0);
        }
    });
    let info = at(&lines, "INFO", "hub: waiting");
    assert_eq!(info.len(), 1, "{lines:#?}");
    assert!(
        info[0].contains("issue=42") && info[0].contains("no worker under limits"),
        "{info:?}"
    );
    assert!(!info[0].contains("waited="), "{info:?}");
    let debug = at(&lines, "DEBUG", "hub: waiting");
    assert_eq!(debug.len(), 5, "{lines:#?}");
    assert!(debug.iter().all(|l| l.contains("issue=42")), "{debug:?}");
    // `atr status` still has the reason on every pass.
    let st = r.memo.status_json();
    assert_eq!(st["waiting"][0]["issue"], format!("{REPO}#42"));

    // Ten minutes on, still the same reason: one reminder with how long.
    r.memo.advance(WAIT_REMIND);
    let lines = logged(|| {
        for _ in 0..3 {
            assert_eq!(r.hub().intake_tick().unwrap(), 0);
        }
    });
    let info = at(&lines, "INFO", "hub: waiting");
    assert_eq!(info.len(), 1, "{lines:#?}");
    assert!(
        info[0].contains("waited=10m") && info[0].contains("no worker under limits"),
        "{info:?}"
    );
    assert_eq!(at(&lines, "DEBUG", "hub: waiting").len(), 2, "{lines:#?}");

    // The reason changes (m1 stops answering): said at once, then quiet again.
    r.st.set("m1", None);
    let lines = logged(|| {
        for _ in 0..3 {
            assert_eq!(r.hub().intake_tick().unwrap(), 0);
        }
    });
    let info = at(&lines, "INFO", "hub: waiting");
    assert_eq!(info.len(), 1, "{lines:#?}");
    assert!(!info[0].contains("waited="), "{info:?}");
    assert_eq!(at(&lines, "DEBUG", "hub: waiting").len(), 2, "{lines:#?}");
}

#[test]
fn two_waiting_issues_each_get_their_own_line() {
    let r = rig("");
    overload(&r);
    r.gh.issue(REPO, 42, &["atr:code"]);
    r.gh.issue(REPO, 43, &["atr:code"]);
    let lines = logged(|| {
        for _ in 0..4 {
            assert_eq!(r.hub().intake_tick().unwrap(), 0);
        }
    });
    let info = at(&lines, "INFO", "hub: waiting");
    assert_eq!(info.len(), 2, "{lines:#?}");
    assert!(info[0].contains("issue=42") && info[1].contains("issue=43"));
    assert_eq!(at(&lines, "DEBUG", "hub: waiting").len(), 6, "{lines:#?}");
}

#[test]
fn a_wait_that_was_claimed_and_waits_again_is_said_again() {
    let r = rig("");
    overload(&r);
    r.gh.issue(REPO, 42, &["atr:code"]);
    let first = logged(|| {
        r.hub().intake_tick().unwrap();
        r.hub().intake_tick().unwrap();
    });
    assert_eq!(at(&first, "INFO", "hub: waiting").len(), 1, "{first:#?}");
    // The label goes for a pass, then comes back while nobody has room.
    r.gh.set_labels(42, &[]);
    r.hub().intake_tick().unwrap();
    r.gh.set_labels(42, &["atr:code"]);
    let again = logged(|| {
        r.hub().intake_tick().unwrap();
        r.hub().intake_tick().unwrap();
    });
    assert_eq!(at(&again, "INFO", "hub: waiting").len(), 1, "{again:#?}");
    assert_eq!(at(&again, "DEBUG", "hub: waiting").len(), 1, "{again:#?}");
}

#[test]
fn an_open_cycle_with_its_intake_label_logs_not_claiming_again_once() {
    // The class label is an intake label too, so it stays on the issue while
    // the cycle runs and every poll lists the issue again.
    let r = rig("coding_class_label = \"atr:code\"\n");
    const MSG: &str = "hub: cycle still open; not claiming again";
    r.gh.issue(REPO, 41, &["atr:code"]);
    let lines = logged(|| {
        assert_eq!(r.hub().intake_tick().unwrap(), 1);
        for _ in 0..5 {
            assert_eq!(r.hub().intake_tick().unwrap(), 0);
        }
    });
    assert!(r.gh.labels(41).contains(&"atr:code".to_string()));
    assert_eq!(r.lanes(41).len(), 1);
    let info = at(&lines, "INFO", MSG);
    assert_eq!(info.len(), 1, "{lines:#?}");
    assert!(
        info[0].contains("issue=41") && !info[0].contains("waited="),
        "{info:?}"
    );
    assert_eq!(at(&lines, "DEBUG", MSG).len(), 4, "{lines:#?}");

    r.memo.advance(WAIT_REMIND + Duration::from_secs(61));
    let lines = logged(|| {
        for _ in 0..3 {
            assert_eq!(r.hub().intake_tick().unwrap(), 0);
        }
    });
    let info = at(&lines, "INFO", MSG);
    assert_eq!(info.len(), 1, "{lines:#?}");
    assert!(info[0].contains("waited=11m"), "{info:?}");
    assert_eq!(at(&lines, "DEBUG", MSG).len(), 2, "{lines:#?}");
}
