use super::*;
use crate::db::TaskReportRow;

fn shared_with(dir: &std::path::Path, extra: &str) -> Arc<Shared> {
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
{extra}
"#,
        d = dir.display()
    ))
    .unwrap();
    Shared::from_config(dir.join("config.toml"), cfg).unwrap()
}

const HUB: &str = r#"
[hub]
enabled = true
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "http://127.0.0.1:1/status"
"#;

fn row(key: &str, status: &str, last_run: i64) -> TaskReportRow {
    TaskReportRow {
        key: key.into(),
        status: status.into(),
        repo: "nixer-app".into(),
        issue: Some(7),
        role: "worker".into(),
        parent: String::new(),
        last_run,
    }
}

fn kinds(events: &[TaskEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .map(|e| (e.kind.clone(), e.task.clone()))
        .collect()
}

fn pair(kind: &str, task: &str) -> (String, String) {
    (kind.to_string(), task.to_string())
}

#[test]
fn settings_are_off_by_default_and_validate_the_url_and_worker() {
    let off = parse_settings(RawHubReport::default()).unwrap();
    assert_eq!(off, Settings::default());
    assert_eq!(off.heartbeat_interval, Duration::from_secs(30));

    let raw = |url: &str, worker: &str, every: &str| RawHubReport {
        hub_url: url.into(),
        worker: worker.into(),
        heartbeat_interval: every.into(),
    };
    // A trailing slash or the full route is accepted and normalised.
    for url in [
        "https://mhost.example.ts.net",
        "https://mhost.example.ts.net/",
        "https://mhost.example.ts.net/hub/report",
    ] {
        let s = parse_settings(raw(url, "m1", "10s")).unwrap();
        assert_eq!(s.hub_url, "https://mhost.example.ts.net");
        assert_eq!(s.heartbeat_interval, Duration::from_secs(10));
    }
    assert_eq!(
        parse_settings(raw("http://127.0.0.1:7421", "mhost", ""))
            .unwrap()
            .hub_url,
        "http://127.0.0.1:7421"
    );
    for (url, worker, every, want) in [
        ("mhost.example.ts.net", "m1", "", "http:// or https://"),
        ("https://", "m1", "", "plain base URL"),
        ("https://user:pw@mhost", "m1", "", "plain base URL"),
        ("https://mhost/?token=x", "m1", "", "plain base URL"),
        ("https://mhost", "", "", "[[worker]] name"),
        ("https://mhost", "bad name", "", "[[worker]] name"),
        ("https://mhost", "m1", "1s", "between 5s and 10m"),
        ("https://mhost", "m1", "1h", "between 5s and 10m"),
        ("", "", "soon", "heartbeat_interval"),
    ] {
        let err = format!("{:#}", parse_settings(raw(url, worker, every)).unwrap_err());
        assert!(err.contains(want), "{url} {worker} {every}: {err}");
    }
}

#[test]
fn config_key_parses_and_picks_the_target() {
    let d = tempfile::tempdir().unwrap();
    // Off: no [hub_report], no hub.
    assert_eq!(
        target(&shared_with(d.path(), "").config.read().unwrap()),
        None
    );
    // A worker that reports to a hub over HTTP.
    let w = shared_with(
        d.path(),
        "[hub_report]\nhub_url = \"http://127.0.0.1:7421/\"\nworker = \"m1\"\n",
    );
    assert_eq!(
        target(&w.config.read().unwrap()),
        Some(Target::Http {
            url: "http://127.0.0.1:7421/hub/report".into(),
            worker: "m1".into()
        })
    );
    // One process that is hub and local worker: in process, no URL needed.
    let both = shared_with(d.path(), HUB);
    assert_eq!(
        target(&both.config.read().unwrap()),
        Some(Target::Local {
            worker: "mhost".into()
        })
    );
    // A hub with remote workers only has nothing to report itself.
    let hub_only = shared_with(
        d.path(),
        "[hub]\nenabled = true\n[[worker]]\nname = \"m1\"\nstatus_url = \"http://127.0.0.1:1/status\"\n",
    );
    assert_eq!(target(&hub_only.config.read().unwrap()), None);
}

#[test]
fn diff_reports_queue_start_finish_and_fail_once_each() {
    let none = |_: &str| None;
    // First look: baseline only, whatever the tasks are doing.
    let (snap, ev) = diff(
        None,
        &[row("a", "running", 1), row("b", "done", 2)],
        &none,
        "t0",
    );
    assert!(ev.is_empty());
    assert_eq!(snap.len(), 2);

    // A new task is the ack (`queue`); a status change is reported by its new status.
    let (snap, ev) = diff(
        Some(&snap),
        &[
            row("a", "done", 1),
            row("b", "done", 2),
            row("c", "queued", 0),
            row("d", "held", 0),
        ],
        &none,
        "t1",
    );
    assert_eq!(
        kinds(&ev),
        vec![pair("finish", "a"), pair("queue", "c"), pair("queue", "d")]
    );
    assert_eq!(ev[0].status, "done");
    assert_eq!((ev[0].repo.as_str(), ev[0].issue), ("nixer-app", Some(7)));
    assert_eq!(ev[0].at, "t1");

    // Nothing changed: nothing reported.
    let rows = [
        row("a", "done", 1),
        row("b", "done", 2),
        row("c", "queued", 0),
        row("d", "held", 0),
    ];
    let (snap, ev) = diff(Some(&snap), &rows, &none, "t2");
    assert!(ev.is_empty());

    // start, then the three failed end states.
    let (snap, ev) = diff(
        Some(&snap),
        &[
            row("a", "failed", 1),
            row("b", "needs_attention", 2),
            row("c", "running", 3),
            row("d", "cancelled", 0),
        ],
        &none,
        "t3",
    );
    assert_eq!(
        kinds(&ev),
        vec![
            pair("fail", "a"),
            pair("fail", "b"),
            pair("start", "c"),
            pair("fail", "d")
        ]
    );

    // A parked task (`waiting`) is a finish or a fail by its last run, the
    // way the hub reads `/status`.
    let outcome = |key: &str| (key == "c").then(|| "stalled".to_string());
    let (snap, ev) = diff(
        Some(&snap),
        &[row("c", "waiting", 3), row("e", "waiting", 4)],
        &outcome,
        "t4",
    );
    assert_eq!(kinds(&ev), vec![pair("fail", "c"), pair("finish", "e")]);

    // A task that ran again between two looks and parked in the same status
    // is still reported (newer run id); a re-queue is the ack again.
    let (_snap, ev) = diff(
        Some(&snap),
        &[row("c", "queued", 3), row("e", "waiting", 5)],
        &none,
        "t5",
    );
    assert_eq!(kinds(&ev), vec![pair("queue", "c"), pair("finish", "e")]);
}

#[test]
fn diff_skips_helpers_chat_sessions_and_unknown_statuses() {
    let none = |_: &str| None;
    let (snap, _) = diff(None, &[], &none, "t0");
    let mut plan = row("x-plan", "running", 1);
    plan.role = "plan".into();
    let mut arm = row("x-a", "running", 2);
    arm.parent = "x".into();
    let chat = row("cli-work", "running", 3);
    let odd = row("y", "paused", 0);
    assert!(!reportable(&plan) && !reportable(&arm) && !reportable(&chat));
    let (_, ev) = diff(
        Some(&snap),
        &[plan, arm, chat, odd, row("z", "running", 4)],
        &none,
        "t1",
    );
    assert_eq!(kinds(&ev), vec![pair("start", "z")]);
    assert_eq!(kind_for("paused", None), None);
    assert_eq!(kind_for("done", Some("success")), Some("finish"));
    assert_eq!(kind_for("done", Some("failed")), Some("fail"));
}

#[test]
fn receive_refuses_a_non_hub_and_an_unknown_worker() {
    let d = tempfile::tempdir().unwrap();
    let plain = shared_with(d.path(), "");
    let r = receive(
        &plain,
        Report {
            worker: "m1".into(),
            ..Report::default()
        },
    );
    assert_eq!(r.code, 404);
    assert!(r.body["error"].as_str().unwrap().contains("not a hub"));
    assert!(plain.db.hub_heartbeats().unwrap().is_empty());

    let hub = shared_with(d.path(), HUB);
    let r = receive(
        &hub,
        Report {
            worker: "stranger".into(),
            events: vec![TaskEvent {
                kind: "finish".into(),
                task: "t".into(),
                ..TaskEvent::default()
            }],
            ..Report::default()
        },
    );
    assert_eq!(r.code, 404);
    assert!(r.body["error"].as_str().unwrap().contains("unknown worker"));
    // Nothing stored, and the hub loop is not asked to poll.
    assert!(hub.db.hub_heartbeats().unwrap().is_empty());
    assert!(!hub.hub_link.take_pushed());
}

#[test]
fn receive_stores_the_heartbeat_and_asks_for_a_poll_only_on_a_task_report() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(d.path(), HUB);
    let beat = Report {
        worker: "m1".into(),
        version: "0.1.75".into(),
        interval_secs: 30,
        heartbeat: Beat {
            running: vec!["nixer-app-7-ios".into()],
            queued: 2,
            ..Beat::default()
        },
        ..Report::default()
    };
    // A plain heartbeat: stored, no early poll.
    let r = receive(&hub, beat.clone());
    assert_eq!(r.code, 200, "{}", r.body);
    assert_eq!(r.body["poll"], false);
    assert!(!hub.hub_link.take_pushed());
    let rows = hub.db.hub_heartbeats().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].worker.as_str(),
            rows[0].running,
            rows[0].queued,
            rows[0].reports
        ),
        ("m1", 1, 2, 1)
    );
    assert_eq!(rows[0].version, "0.1.75");
    assert!(rows[0].last_event.is_empty());

    // A task report: stored, and the hub loop is told to read /status now.
    // An unknown kind is dropped, not stored and not a reason to poll.
    let mut with_event = beat.clone();
    with_event.events = vec![
        TaskEvent {
            kind: "delete-everything".into(),
            task: "x".into(),
            ..TaskEvent::default()
        },
        TaskEvent {
            kind: "finish".into(),
            task: "nixer-app-7-ios".into(),
            ..TaskEvent::default()
        },
    ];
    let r = receive(&hub, with_event);
    assert_eq!(
        (r.code, &r.body["events"], &r.body["poll"]),
        (200, &json!(1), &json!(true))
    );
    assert!(hub.hub_link.take_pushed());
    assert!(!hub.hub_link.take_pushed(), "one poll per push");
    let rows = hub.db.hub_heartbeats().unwrap();
    assert_eq!(rows[0].last_event, "finish nixer-app-7-ios");
    assert_eq!(rows[0].reports, 2);

    // The next plain heartbeat keeps the last task report.
    receive(&hub, beat.clone());
    let rows = hub.db.hub_heartbeats().unwrap();
    assert_eq!(rows[0].last_event, "finish nixer-app-7-ios");
    assert_eq!(rows[0].reports, 3);

    // A worker's first report after its start asks for a poll too.
    let mut boot = beat;
    boot.boot = true;
    assert_eq!(receive(&hub, boot).body["poll"], true);
    assert!(hub.hub_link.take_pushed());

    // Only an unknown kind: nothing to poll for.
    let junk = Report {
        worker: "m1".into(),
        events: vec![TaskEvent {
            kind: "nope".into(),
            task: "x".into(),
            ..TaskEvent::default()
        }],
        ..Report::default()
    };
    assert_eq!(receive(&hub, junk).body["poll"], false);
    assert!(!hub.hub_link.take_pushed());
}

#[test]
fn receive_bounds_what_a_worker_can_make_the_hub_store() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(d.path(), HUB);
    let long = "k".repeat(5000);
    let r = receive(
        &hub,
        Report {
            worker: "m1".into(),
            version: "v".repeat(500),
            interval_secs: u64::MAX,
            heartbeat: Beat {
                running: vec![long.clone(); 500],
                queued: u64::MAX,
                slots: Some(json!({"blob": "s".repeat(4000)})),
                ..Beat::default()
            },
            events: vec![TaskEvent {
                kind: "fail".into(),
                task: long,
                ..TaskEvent::default()
            }],
            ..Report::default()
        },
    );
    assert_eq!(r.code, 200);
    let h = &hub.db.hub_heartbeats().unwrap()[0];
    assert_eq!(h.version.len(), 40);
    assert_eq!(h.interval_secs, 600);
    assert_eq!(h.running, MAX_RUNNING_KEYS as i64);
    assert_eq!(h.queued, 1_000_000);
    assert!(
        h.last_event.len() <= MAX_KEY_BYTES + 5,
        "{}",
        h.last_event.len()
    );
    assert!(h.detail.len() < MAX_RUNNING_KEYS * (MAX_KEY_BYTES + 4) + 200);
    assert!(!h.detail.contains("blob"));
}

#[test]
fn heartbeat_view_shows_age_late_and_the_last_report() {
    let now: Timestamp = "2026-12-03T12:00:00Z".parse().unwrap();
    let hb = |at: &str, interval: i64, ev: &str, ev_at: &str| HubHeartbeat {
        worker: "m1".into(),
        at: at.into(),
        interval_secs: interval,
        last_event: ev.into(),
        last_event_at: ev_at.into(),
        ..HubHeartbeat::default()
    };
    let fresh = heartbeat_json(&hb("2026-12-03T11:59:48Z", 30, "", ""), now);
    assert_eq!(fresh["age_secs"], 12);
    assert_eq!(fresh["stale"], false);
    assert_eq!(heartbeat_text(Some(&fresh)), "heartbeat 12s ago");

    // Late after three missed intervals, never sooner than 90s.
    assert_eq!(stale_after(30), 90);
    assert_eq!(stale_after(5), 90);
    assert_eq!(stale_after(120), 360);
    let late = heartbeat_json(
        &hb(
            "2026-12-03T11:51:00Z",
            30,
            "finish nixer-app-7-ios",
            "2026-12-03T11:50:00Z",
        ),
        now,
    );
    assert_eq!(late["stale"], true);
    assert_eq!(
        heartbeat_text(Some(&late)),
        "heartbeat LATE 9m ago, last report finish nixer-app-7-ios 10m ago"
    );
    assert_eq!(heartbeat_text(None), "no heartbeat yet");
    assert_eq!(heartbeat_text(Some(&Value::Null)), "no heartbeat yet");
    assert_eq!(
        [
            fmt_age(59),
            fmt_age(60),
            fmt_age(3600),
            fmt_age(5400),
            fmt_age(200_000)
        ],
        ["59s", "1m", "1h", "1h30m", "2d"]
    );
}

#[test]
fn status_and_worker_list_carry_the_heartbeat_only_on_a_hub() {
    let d = tempfile::tempdir().unwrap();
    let plain = shared_with(d.path(), "");
    let st = plain.status_json();
    assert!(st["hub_heartbeats"].is_null() && st["hub_report"].is_null());
    assert!(status_lines(&st).is_empty());

    let hub = shared_with(d.path(), HUB);
    receive(
        &hub,
        Report {
            worker: "m1".into(),
            interval_secs: 30,
            events: vec![TaskEvent {
                kind: "start".into(),
                task: "nixer-app-7".into(),
                ..TaskEvent::default()
            }],
            ..Report::default()
        },
    );
    let st = hub.status_json();
    let beats = st["hub_heartbeats"].as_array().unwrap();
    assert_eq!(beats.len(), 1, "{beats:?}");
    assert_eq!(beats[0]["worker"], "m1");
    assert_eq!(beats[0]["last_event"], "start nixer-app-7");
    // This hub is also the local worker `mhost`: it reports in process.
    assert_eq!(st["hub_report"]["target"], "this process");
    let lines = status_lines(&st).join("\n");
    assert!(
        lines.starts_with("hub report: as mhost to this process")
            && lines.contains("hub heartbeats: m1 heartbeat ")
            && lines.contains("s ago, last report start nixer-app-7"),
        "{lines}"
    );

    let cfg = hub.config.read().unwrap().clone();
    let rows = crate::worker_cmd::list_with_heartbeats(
        &cfg,
        Some(&hub.db),
        &|_| anyhow::bail!("not checked"),
        false,
    );
    let text = crate::worker_cmd::list_text(&cfg, &rows);
    let line = |name: &str| {
        text.lines()
            .find(|l| l.starts_with(name))
            .unwrap()
            .to_string()
    };
    assert!(
        line("m1").contains("] · heartbeat ")
            && line("m1").contains("s ago, last report start nixer-app-7 "),
        "{text}"
    );
    assert!(line("mhost").ends_with("· no heartbeat yet"), "{text}");
    assert_eq!(rows[1]["heartbeat"]["worker"], "m1");
    assert!(rows[0]["heartbeat"].is_null());
    // Without the lookup the rows and text are as before.
    let bare = crate::worker_cmd::list(&cfg, &|_| anyhow::bail!("x"), false);
    assert!(bare[0].get("heartbeat").is_none());
    assert!(!crate::worker_cmd::list_text(&cfg, &bare).contains("heartbeat"));
}

#[test]
fn reporter_sends_boot_then_events_then_heartbeats_and_keeps_events_on_failure() {
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();

    s.db.upsert_task("nixer-app-7", "nixer-app", Some(7))
        .unwrap();
    // First step: a boot report with the heartbeat and no events (baseline).
    let first = rep.step(&s, &cfg, &tgt).expect("first report is due");
    assert!(first.boot);
    assert_eq!(first.worker, "mhost");
    assert_eq!(first.interval_secs, 30);
    assert!(first.events.is_empty());
    assert_eq!(first.heartbeat.queued, 1);
    assert!(first.heartbeat.slots.is_some());
    rep.settle(&s, 0, &Ok(Value::Null));
    let link = || delivery(&cfg, &s.db).unwrap();
    assert!(link().last_error.is_empty());
    assert!(!link().last_ok.is_empty());

    // Nothing changed and the interval has not passed: nothing to send.
    assert!(rep.step(&s, &cfg, &tgt).is_none());

    // A task starts: reported at once.
    s.db.set_status("nixer-app-7", "running").unwrap();
    let r = rep
        .step(&s, &cfg, &tgt)
        .expect("a task event is due at once");
    assert!(!r.boot);
    assert_eq!(kinds(&r.events), vec![pair("start", "nixer-app-7")]);

    // The hub is down: the event stays queued and is not re-sent every tick.
    rep.settle(
        &s,
        r.events.len(),
        &Err(anyhow::anyhow!("connection refused")),
    );
    assert_eq!((link().failures, link().pending_events), (1, 1));
    assert!(link().last_error.contains("connection refused"));
    // The time of the last good report survives a failure.
    assert!(!link().last_ok.is_empty());
    s.db.set_status("nixer-app-7", "done").unwrap();
    assert!(rep.step(&s, &cfg, &tgt).is_none(), "waits before the retry");

    // At the retry both events go out together, oldest first.
    rep.last_attempt = Some(Instant::now() - Duration::from_secs(60));
    let r = rep.step(&s, &cfg, &tgt).expect("retry is due");
    assert_eq!(
        kinds(&r.events),
        vec![pair("start", "nixer-app-7"), pair("finish", "nixer-app-7")]
    );
    rep.settle(&s, r.events.len(), &Ok(Value::Null));
    assert_eq!((link().failures, link().pending_events), (0, 0));
    assert!(link().last_error.is_empty());
    // The delivery state is in the state db, so `atr status` and `atr doctor`
    // (other processes) see what the serve process sees.
    let other = Shared::from_config(s.config_path.clone(), cfg.clone()).unwrap();
    let st = other.status_json();
    assert_eq!(st["hub_report"]["worker"], "mhost");
    assert_eq!(st["hub_report"]["failures"], 0);
    assert!(
        st["hub_report"]["last_ok_age_secs"].is_u64(),
        "{}",
        st["hub_report"]
    );
    assert!(
        status_lines(&st)[0].contains("last ok "),
        "{:?}",
        status_lines(&st)
    );

    // Quiet again until the heartbeat interval passes.
    assert!(rep.step(&s, &cfg, &tgt).is_none());
    rep.last_ok = Some(Instant::now() - Duration::from_secs(31));
    let r = rep.step(&s, &cfg, &tgt).expect("heartbeat is due");
    assert!(r.events.is_empty() && !r.boot);
}

#[test]
fn local_delivery_stores_the_heartbeat_and_wakes_the_hub_loop() {
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();
    let report = rep.step(&s, &cfg, &tgt).unwrap();
    let got = deliver(&s, &tgt, report).unwrap();
    assert_eq!(got["worker"], "mhost");
    // The boot report asks for one outcome pass.
    assert!(s.hub_link.take_pushed());
    assert_eq!(s.db.hub_heartbeats().unwrap()[0].worker, "mhost");
}

#[test]
fn doctor_reports_delivery_on_a_worker_and_late_heartbeats_on_a_hub() {
    let d = tempfile::tempdir().unwrap();
    let now = Timestamp::now();
    // Neither side configured: silent.
    let plain = shared_with(d.path(), "");
    assert!(doctor_findings(&plain.config.read().unwrap(), &plain.db, now).is_empty());

    // Worker: nothing sent yet, then failing, then ok.
    // A port nothing listens on: bound once, then released.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let wd = tempfile::tempdir().unwrap();
    let w = shared_with(
        wd.path(),
        &format!("[hub_report]\nhub_url = \"http://127.0.0.1:{port}\"\nworker = \"m1\"\n"),
    );
    let cfg = w.config.read().unwrap().clone();
    let f = doctor_findings(&cfg, &w.db, now);
    assert_eq!(f.len(), 1);
    assert!(!f[0].1 && f[0].2.contains("nothing sent yet"), "{f:?}");
    let mut rep = Reporter::default();
    let tgt = target(&cfg).unwrap();
    let r = rep.step(&w, &cfg, &tgt).unwrap();
    // Nobody listens there: the real POST fails fast.
    let res = deliver(&w, &tgt, r);
    assert!(res.is_err());
    rep.settle(&w, 0, &res);
    let f = doctor_findings(&cfg, &w.db, Timestamp::now());
    assert!(!f[0].1 && f[0].2.contains("failing"), "{f:?}");
    assert!(
        f[0].2
            .contains(&format!("http://127.0.0.1:{port}/hub/report")),
        "{f:?}"
    );
    rep.settle(&w, 0, &Ok(Value::Null));
    let f = doctor_findings(&cfg, &w.db, Timestamp::now());
    assert!(f[0].1 && f[0].2.contains("last ok"), "{f:?}");

    // Hub: a worker that never reported is not listed; a fresh one is ok; an
    // old one is flagged.
    let hd = tempfile::tempdir().unwrap();
    let hub = shared_with(hd.path(), HUB);
    let cfg = hub.config.read().unwrap().clone();
    assert!(doctor_findings(&cfg, &hub.db, now).is_empty());
    receive(
        &hub,
        Report {
            worker: "m1".into(),
            interval_secs: 30,
            ..Report::default()
        },
    );
    let f = doctor_findings(&cfg, &hub.db, Timestamp::now());
    assert_eq!(f.len(), 1);
    assert!(f[0].1 && f[0].0 == "hub heartbeat m1", "{f:?}");
    let later = Timestamp::now() + jiff::SignedDuration::from_secs(600);
    let f = doctor_findings(&cfg, &hub.db, later);
    assert!(!f[0].1 && f[0].2.contains("LATE"), "{f:?}");
    // Silent for more than a day: reporting was turned off, not a fault.
    let days = Timestamp::now() + jiff::SignedDuration::from_hours(49);
    let f = doctor_findings(&cfg, &hub.db, days);
    assert!(f[0].1 && f[0].2.contains("no longer reporting"), "{f:?}");
}

#[test]
fn receive_strips_control_characters_from_what_it_stores_and_logs() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(d.path(), HUB);
    receive(
        &hub,
        Report {
            worker: "m1".into(),
            version: "0.1.75\nINFO forged".into(),
            heartbeat: Beat {
                running: vec!["a\u{1b}[31mb".into()],
                ..Beat::default()
            },
            events: vec![TaskEvent {
                kind: "finish".into(),
                task: "nixer-app-7\nhub: end-wake sent".into(),
                ..TaskEvent::default()
            }],
            ..Report::default()
        },
    );
    let h = &hub.db.hub_heartbeats().unwrap()[0];
    assert_eq!(h.last_event, "finish nixer-app-7?hub: end-wake sent");
    assert_eq!(h.version, "0.1.75?INFO forged");
    assert!(h.detail.contains("a?[31mb"), "{}", h.detail);
}

/// #242: the worker's own page says "Draining", so the hub tells the worker
/// in its answer and the worker keeps the last word it got.
#[test]
fn the_hub_answer_tells_a_worker_it_is_draining_and_the_worker_keeps_it() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(
        d.path(),
        "[hub]\nenabled = true\n[[worker]]\nname = \"mhost\"\nlocal = true\ndrain = true\n[[worker]]\nname = \"m1\"\nstatus_url = \"http://127.0.0.1:1/status\"\n",
    );
    let report = |worker: &str| Report {
        worker: worker.into(),
        interval_secs: 30,
        ..Report::default()
    };
    assert_eq!(receive(&hub, report("mhost")).body["drain"], true);
    assert_eq!(receive(&hub, report("m1")).body["drain"], false);

    let cfg = hub.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let link = || delivery(&cfg, &hub.db).unwrap();
    let mut rep = Reporter::default();
    assert_eq!(link().drain, None, "nothing heard yet");
    let first = rep.step(&hub, &cfg, &tgt).unwrap();
    let answer = deliver(&hub, &tgt, first);
    rep.settle(&hub, 0, &answer);
    assert_eq!(link().drain, Some(true));
    assert_eq!(hub.status_json()["hub_report"]["drain"], true);
    // The hub stops answering: the last word stays.
    rep.settle(&hub, 0, &Err(anyhow::anyhow!("connection refused")));
    assert_eq!(link().drain, Some(true));
    rep.settle(&hub, 0, &Ok(json!({"ok": true, "drain": false})));
    assert_eq!(link().drain, Some(false));
    // A hub from before #242 does not say: unknown, never "draining".
    rep.settle(&hub, 0, &Ok(json!({"ok": true})));
    assert_eq!(link().drain, None);
}

/// #418: the worker keeps the hub's version from the answer and shows it in
/// `/status`, `atr status` and `atr doctor`; a mismatch is flagged.
#[test]
fn the_worker_keeps_the_hub_version_and_flags_a_mismatch() {
    let d = tempfile::tempdir().unwrap();
    let w = shared_with(
        d.path(),
        "[hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
    );
    let cfg = w.config.read().unwrap().clone();
    let link = || delivery(&cfg, &w.db).unwrap();
    let doctor = || {
        doctor_findings(&cfg, &w.db, Timestamp::now())
            .into_iter()
            .find(|f| f.0 == "hub version")
    };
    let own = crate::VERSION.split_whitespace().next().unwrap();
    let (major, rest) = own.split_once('.').unwrap();
    let newer = format!("{}.{rest} (abc1234)", major.parse::<u64>().unwrap() + 1);
    let older = "0.0.1 (abc1234)";
    let mut rep = Reporter::default();
    let tgt = target(&cfg).unwrap();
    rep.step(&w, &cfg, &tgt).unwrap();

    // A hub from before the field: nothing known, no doctor line.
    rep.settle(&w, 0, &Ok(json!({"ok": true})));
    assert_eq!(link().hub_version, "");
    assert!(doctor().is_none());
    assert!(w.status_json()["hub_report"]["version_skew"].is_null());

    // The hub runs the same release (another build): ok, no skew.
    let same = format!("{own} (fff0000)");
    rep.settle(&w, 0, &Ok(json!({"ok": true, "hub_version": same})));
    assert_eq!(link().hub_version, same);
    let f = doctor().unwrap();
    assert!(f.1, "{f:?}");
    assert_eq!(f.2, format!("this atr {own}, hub atr {own}"));
    let st = w.status_json();
    assert_eq!(st["hub_report"]["hub_version"], same.as_str());
    assert!(st["hub_report"]["version_skew"].is_null());
    assert!(
        status_lines(&st)[0].ends_with(&format!("; hub atr {own}")),
        "{:?}",
        status_lines(&st)
    );

    // The hub is newer: this worker is behind.
    rep.settle(&w, 0, &Ok(json!({"ok": true, "hub_version": newer})));
    let f = doctor().unwrap();
    assert!(!f.1, "{f:?}");
    assert!(f.2.contains("is behind the hub"), "{f:?}");
    let short = newer.split_whitespace().next().unwrap();
    assert!(
        f.3.as_deref()
            .unwrap()
            .contains(&format!("atr upgrade {short}")),
        "{f:?}"
    );
    let st = w.status_json();
    assert_eq!(st["hub_report"]["version_skew"], "behind");
    assert!(
        status_lines(&st)[0].ends_with(&format!("; hub atr {short} (this atr is behind)")),
        "{:?}",
        status_lines(&st)
    );

    // The hub is older: this worker is ahead, never told to go down.
    rep.settle(&w, 0, &Ok(json!({"ok": true, "hub_version": older})));
    let f = doctor().unwrap();
    assert!(!f.1 && f.2.contains("is ahead of the hub"), "{f:?}");
    assert!(
        !f.3.as_deref().unwrap().contains("atr upgrade 0.0.1"),
        "{f:?}"
    );
    assert_eq!(w.status_json()["hub_report"]["version_skew"], "ahead");

    // Control characters from the hub do not reach a status line.
    rep.settle(
        &w,
        0,
        &Ok(json!({"ok": true, "hub_version": "0.1.1\nforged"})),
    );
    assert_eq!(link().hub_version, "0.1.1?forged");

    // A record written before the field still loads.
    let old: Link = serde_json::from_str(r#"{"target": "t", "worker": "m1"}"#).unwrap();
    assert_eq!(old.hub_version, "");
}

/// #418: on the hub, `atr status` names each worker's atr release and says
/// when it is not the hub's.
#[test]
fn hub_status_names_each_worker_version_and_its_skew() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(d.path(), HUB);
    receive(
        &hub,
        Report {
            worker: "m1".into(),
            version: "0.0.1 (abc1234)".into(),
            interval_secs: 30,
            ..Report::default()
        },
    );
    let st = hub.status_json();
    let lines = status_lines(&st).join("\n");
    assert!(
        lines.contains("m1 heartbeat ") && lines.contains("s ago, atr 0.0.1 (behind the hub)"),
        "{lines}"
    );
    receive(
        &hub,
        Report {
            worker: "m1".into(),
            version: crate::VERSION.into(),
            interval_secs: 30,
            ..Report::default()
        },
    );
    let lines = status_lines(&hub.status_json()).join("\n");
    let own = crate::VERSION.split_whitespace().next().unwrap();
    assert!(lines.contains(&format!("s ago, atr {own}")), "{lines}");
    assert!(!lines.contains("the hub)"), "{lines}");
}

/// Everything `f` logs on this thread, one line per event, `DEBUG` and up.
fn capture_logs(f: impl FnOnce()) -> String {
    use std::io::Write;
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone)]
    struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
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

    let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Buf(buf.clone()))
        .with_max_level(tracing::Level::DEBUG)
        .with_target(false)
        .with_ansi(false)
        .compact()
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let bytes = buf.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

fn lines_with<'a>(logs: &'a str, needle: &str) -> Vec<&'a str> {
    logs.lines().filter(|l| l.contains(needle)).collect()
}

/// #248, as seen in the rehearsal: the outage starts with nothing to keep, a
/// task finishes and two are created while the hub is down, and the log has
/// to say how many events were kept once they are sent.
#[test]
fn an_outage_logs_no_stale_count_and_the_recovery_says_how_many_kept_events_went_out() {
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();
    let down = || Err(anyhow::anyhow!("connection refused"));
    let retry_now = |rep: &mut Reporter| {
        rep.last_attempt = Some(Instant::now() - Duration::from_secs(60));
    };

    s.db.upsert_task("nixer-app-7", "nixer-app", Some(7))
        .unwrap();
    s.db.set_status("nixer-app-7", "running").unwrap();
    let boot = rep.step(&s, &cfg, &tgt).expect("boot report");
    rep.settle(&s, boot.events.len(), &Ok(Value::Null));

    let logs = capture_logs(|| {
        // The hub goes down between two heartbeats: nothing is waiting.
        rep.last_ok = Some(Instant::now() - Duration::from_secs(31));
        let r = rep.step(&s, &cfg, &tgt).expect("heartbeat is due");
        assert!(r.events.is_empty());
        rep.settle(&s, 0, &down());

        // While it is down a task finishes and two are created.
        s.db.set_status("nixer-app-7", "done").unwrap();
        s.db.upsert_task("nixer-app-8", "nixer-app", Some(8))
            .unwrap();
        s.db.upsert_task("nixer-app-9", "nixer-app", Some(9))
            .unwrap();
        retry_now(&mut rep);
        let r = rep.step(&s, &cfg, &tgt).expect("retry is due");
        assert_eq!(r.events.len(), 3);
        rep.settle(&s, r.events.len(), &down());
        assert_eq!(delivery(&cfg, &s.db).unwrap().pending_events, 3);

        // The hub is back: the three kept events go out with the next report.
        retry_now(&mut rep);
        let r = rep.step(&s, &cfg, &tgt).expect("retry is due");
        assert_eq!(
            kinds(&r.events),
            vec![
                pair("finish", "nixer-app-7"),
                pair("queue", "nixer-app-8"),
                pair("queue", "nixer-app-9")
            ]
        );
        rep.settle(&s, r.events.len(), &Ok(Value::Null));
        assert_eq!(delivery(&cfg, &s.db).unwrap().pending_events, 0);

        // A later good report is not a recovery: no second line.
        rep.last_ok = Some(Instant::now() - Duration::from_secs(31));
        let r = rep.step(&s, &cfg, &tgt).expect("heartbeat is due");
        rep.settle(&s, r.events.len(), &Ok(Value::Null));
    });

    // One warning for the whole outage, with no count in it.
    let warns = lines_with(&logs, "WARN");
    assert_eq!(warns.len(), 1, "{logs}");
    assert!(
        warns[0].contains(
            "hub report failed: keeping task events from now on (up to 100) and retrying: \
             connection refused"
        ),
        "{logs}"
    );
    assert!(!logs.contains("kept 0"), "{logs}");
    // The later failure is quiet (debug) and carries the count so far.
    let again = lines_with(&logs, "hub report failed again");
    assert_eq!(again.len(), 1, "{logs}");
    assert!(
        again[0].contains("DEBUG") && again[0].contains("(3 task event(s) kept so far)"),
        "{logs}"
    );
    // One line when the hub is back, with the count that was sent.
    let back = lines_with(&logs, "the hub answers again");
    assert_eq!(back.len(), 1, "{logs}");
    assert!(
        back[0].contains("INFO")
            && back[0].ends_with("hub report: the hub answers again, sent 3 kept event(s)"),
        "{logs}"
    );
}

#[test]
fn a_recovery_with_nothing_kept_says_zero_and_one_past_the_limit_names_the_dropped_events() {
    assert_eq!(
        recovered_line(0, 0),
        "hub report: the hub answers again, sent 0 kept event(s)"
    );

    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();
    let boot = rep.step(&s, &cfg, &tgt).expect("boot report");
    rep.settle(&s, boot.events.len(), &Ok(Value::Null));

    let logs = capture_logs(|| {
        rep.last_ok = Some(Instant::now() - Duration::from_secs(31));
        let r = rep.step(&s, &cfg, &tgt).expect("heartbeat is due");
        rep.settle(&s, r.events.len(), &Err(anyhow::anyhow!("timed out")));

        // More tasks than the worker keeps, created over two looks.
        for n in 0..MAX_QUEUED_EVENTS + 2 {
            s.db.upsert_task(&format!("nixer-app-{n:03}"), "nixer-app", Some(n as i64))
                .unwrap();
        }
        assert!(rep.step(&s, &cfg, &tgt).is_none(), "waits before the retry");
        s.db.upsert_task("nixer-app-200", "nixer-app", Some(200))
            .unwrap();
        rep.last_attempt = Some(Instant::now() - Duration::from_secs(60));
        let r = rep.step(&s, &cfg, &tgt).expect("retry is due");
        assert_eq!(r.events.len(), MAX_QUEUED_EVENTS);
        // The oldest went first: the newest task is still in the report.
        assert_eq!(r.events.last().unwrap().task, "nixer-app-200");
        rep.settle(&s, r.events.len(), &Ok(Value::Null));

        // The count starts again with the next outage.
        rep.last_ok = Some(Instant::now() - Duration::from_secs(31));
        let r = rep.step(&s, &cfg, &tgt).expect("heartbeat is due");
        rep.settle(&s, r.events.len(), &Err(anyhow::anyhow!("timed out")));
        rep.last_attempt = Some(Instant::now() - Duration::from_secs(60));
        let r = rep.step(&s, &cfg, &tgt).expect("retry is due");
        rep.settle(&s, r.events.len(), &Ok(Value::Null));
    });

    // Dropping is said once, when it starts, not once per look.
    let dropping = lines_with(&logs, "dropping the oldest");
    assert_eq!(dropping.len(), 1, "{logs}");
    assert!(
        dropping[0].contains("WARN")
            && dropping[0].contains("more than 100 task events are waiting for the hub"),
        "{logs}"
    );
    let back = lines_with(&logs, "the hub answers again");
    assert_eq!(back.len(), 2, "{logs}");
    assert!(
        back[0].ends_with(
            "sent 100 kept event(s); 3 older event(s) were dropped (at most 100 are kept)"
        ),
        "{logs}"
    );
    assert!(back[1].ends_with("sent 0 kept event(s)"), "{logs}");
}

/// #362: the `finish` of a proof lane carries its verdict to the hub's log;
/// any other task and any other kind carries none, and an empty verdict is
/// not sent at all (an older hub reads the same JSON as before).
#[test]
fn a_proof_lane_finish_carries_its_verdict() {
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();
    for k in ["nixer-app-7-ios", "nixer-app-7-android", "nixer-app-8"] {
        s.db.upsert_task(k, "nixer-app", Some(7)).unwrap();
    }
    assert!(rep.step(&s, &cfg, &tgt).expect("boot").boot);
    rep.settle(&s, 0, &Ok(Value::Null));

    let text = [
        (
            "nixer-app-7-ios",
            "Ran the suite.\n**VERDICT: NOT PROVEN** fixtures",
        ),
        ("nixer-app-7-android", "Ran the suite; all green."),
        ("nixer-app-8", "VERDICT: PASS"),
    ];
    for (k, t) in text {
        s.db.set_task_result(k, t, "", None).unwrap();
        s.db.set_status(k, "waiting").unwrap();
    }
    let r = rep.step(&s, &cfg, &tgt).expect("finish events are due");
    let got: Vec<(&str, &str, &str)> = r
        .events
        .iter()
        .map(|e| (e.kind.as_str(), e.task.as_str(), e.verdict.as_str()))
        .collect();
    let want = |k: &str| got.iter().find(|g| g.1 == k).copied().unwrap();
    assert_eq!(
        want("nixer-app-7-ios"),
        ("finish", "nixer-app-7-ios", "NOT PROVEN")
    );
    assert_eq!(
        want("nixer-app-7-android"),
        ("finish", "nixer-app-7-android", "none")
    );
    assert_eq!(want("nixer-app-8"), ("finish", "nixer-app-8", ""));
    let json = serde_json::to_value(&r.events).unwrap();
    let plain = json
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["task"] == "nixer-app-8")
        .unwrap();
    assert!(plain.get("verdict").is_none(), "{plain}");

    // The hub takes it.
    assert_eq!(receive(&s, r).code, 200);
}

/// `/drain m1 --cancel`: the hub keeps asking until the worker acks or
/// reports the task over. The request is in the state db, so a restarted
/// hub (another `Shared` on the same db) still asks.
#[test]
fn the_hub_repeats_a_cancel_until_the_worker_acks_it_or_the_task_ends() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(d.path(), HUB);
    let report = |cancelled: &[&str], events: Vec<TaskEvent>| Report {
        worker: "m1".into(),
        interval_secs: 30,
        cancelled: cancelled.iter().map(|s| s.to_string()).collect(),
        events,
        ..Report::default()
    };
    // Nothing asked: an empty list.
    assert_eq!(receive(&hub, report(&[], vec![])).body["cancel"], json!([]));
    queue_worker_cancels(
        &hub.db,
        "m1",
        &["app-1".into(), "app-2".into(), " ".into(), "app-1".into()],
    );
    // A queued key is not in `running`; it is listed anyway, every time.
    for _ in 0..2 {
        assert_eq!(
            receive(&hub, report(&[], vec![])).body["cancel"],
            json!(["app-1", "app-2"])
        );
    }
    // Only for that worker.
    let other = Report {
        worker: "mhost".into(),
        ..Report::default()
    };
    assert_eq!(receive(&hub, other).body["cancel"], json!([]));
    // The hub restarts: the request is still there.
    let cfg = hub.config.read().unwrap().clone();
    let restarted = Shared::from_config(hub.config_path.clone(), cfg).unwrap();
    assert_eq!(
        pending_worker_cancels(&restarted.db, "m1"),
        vec!["app-1", "app-2"]
    );
    // An ack drops app-1 before the reply is built; a fail event drops app-2.
    let fail = TaskEvent {
        kind: "fail".into(),
        task: "app-2".into(),
        ..TaskEvent::default()
    };
    assert_eq!(
        receive(&restarted, report(&["app-1"], vec![fail])).body["cancel"],
        json!([])
    );
    assert!(pending_worker_cancels(&hub.db, "m1").is_empty());
}

/// The worker side: a queued task is cancelled and acked, an unknown or
/// finished task is acked without a change, and the acks ride the next
/// report until one is delivered.
#[test]
fn the_worker_applies_a_hub_cancel_and_acks_it_on_the_next_report() {
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    s.db.upsert_task("app-q", "nixer-app", Some(7)).unwrap();
    s.db.upsert_task("app-done", "nixer-app", Some(8)).unwrap();
    s.db.set_status("app-done", "done").unwrap();
    assert_eq!(s.db.get_task("app-q").unwrap().unwrap().status, "queued");

    let acked = apply_hub_cancel(&s, &json!({"cancel": ["app-q", "app-done", "nope", ""]}));
    assert_eq!(acked, vec!["app-q", "app-done", "nope"]);
    assert_eq!(s.db.get_task("app-q").unwrap().unwrap().status, "failed");
    assert_eq!(
        s.db.get_task("app-done").unwrap().unwrap().status,
        "done",
        "a task that ended meanwhile keeps its result"
    );
    assert!(apply_hub_cancel(&s, &json!({"ok": true})).is_empty());

    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();
    let first = rep.step(&s, &cfg, &tgt).unwrap();
    assert!(first.cancelled.is_empty());
    rep.settle(&s, 0, &Ok(json!({"ok": true, "cancel": ["app-q"]})));
    // The ack is on the next report; a failed delivery keeps it.
    rep.last_ok = Some(Instant::now() - Duration::from_secs(31));
    let r = rep.step(&s, &cfg, &tgt).unwrap();
    assert_eq!(r.cancelled, vec!["app-q"]);
    rep.settle(&s, 0, &Err(anyhow::anyhow!("connection refused")));
    rep.last_attempt = Some(Instant::now() - Duration::from_secs(60));
    let r = rep.step(&s, &cfg, &tgt).unwrap();
    assert_eq!(r.cancelled, vec!["app-q"]);
    rep.settle(&s, 0, &Ok(json!({"ok": true, "cancel": []})));
    rep.last_ok = Some(Instant::now() - Duration::from_secs(31));
    assert!(rep.step(&s, &cfg, &tgt).unwrap().cancelled.is_empty());
    // The serialized report leaves the field out when there is nothing to ack.
    assert!(serde_json::to_value(&first)
        .unwrap()
        .get("cancelled")
        .is_none());
}

/// A late heartbeat is no fault on a worker's weekend off or outside its
/// window, read in the worker's own `timezone`.
#[test]
fn a_late_heartbeat_follows_the_workers_weekend_and_timezone() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(
        d.path(),
        "[hub]\nenabled = true\n[[worker]]\nname = \"laptop\"\nstatus_url = \"http://127.0.0.1:1/status\"\ndaytime_only = true\nwindow = \"11:00-19:00\"\ntimezone = \"Europe/Vilnius\"\nweekends = false\n",
    );
    let cfg = hub.config.read().unwrap().clone();
    let at = |at: &str| {
        hub.db
            .hub_record_heartbeat(&HubHeartbeat {
                worker: "laptop".into(),
                at: at.into(),
                interval_secs: 30,
                ..HubHeartbeat::default()
            })
            .unwrap();
    };
    let ts = |s: &str| -> Timestamp { s.parse().unwrap() };
    // Saturday 14:20 in Vilnius: inside the window, but a weekend off.
    at("2026-12-12T12:00:00Z");
    let f = doctor_findings(&cfg, &hub.db, ts("2026-12-12T12:20:00Z"));
    assert!(f[0].1 && f[0].2.contains("weekend off"), "{f:?}");
    // Thursday 10:20 in Vilnius (08:20 UTC): before the window.
    at("2026-12-10T08:00:00Z");
    let f = doctor_findings(&cfg, &hub.db, ts("2026-12-10T08:20:00Z"));
    assert!(
        f[0].1 && f[0].2.contains("outside its daytime window"),
        "{f:?}"
    );
    // Thursday 12:20 in Vilnius: inside the window, so late is a fault.
    at("2026-12-10T10:00:00Z");
    let f = doctor_findings(&cfg, &hub.db, ts("2026-12-10T10:20:00Z"));
    assert!(!f[0].1 && f[0].2.contains("LATE"), "{f:?}");
}
