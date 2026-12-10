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
name = "mini"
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
        "https://mini.example.ts.net",
        "https://mini.example.ts.net/",
        "https://mini.example.ts.net/hub/report",
    ] {
        let s = parse_settings(raw(url, "m1", "10s")).unwrap();
        assert_eq!(s.hub_url, "https://mini.example.ts.net");
        assert_eq!(s.heartbeat_interval, Duration::from_secs(10));
    }
    assert_eq!(
        parse_settings(raw("http://127.0.0.1:7421", "mini", ""))
            .unwrap()
            .hub_url,
        "http://127.0.0.1:7421"
    );
    for (url, worker, every, want) in [
        ("mini.example.ts.net", "m1", "", "http:// or https://"),
        ("https://", "m1", "", "plain base URL"),
        ("https://user:pw@mini", "m1", "", "plain base URL"),
        ("https://mini/?token=x", "m1", "", "plain base URL"),
        ("https://mini", "", "", "[[worker]] name"),
        ("https://mini", "bad name", "", "[[worker]] name"),
        ("https://mini", "m1", "1s", "between 5s and 10m"),
        ("https://mini", "m1", "1h", "between 5s and 10m"),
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
            worker: "mini".into()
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
    // This hub is also the local worker `mini`: it reports in process.
    assert_eq!(st["hub_report"]["target"], "this process");
    let lines = status_lines(&st).join("\n");
    assert!(
        lines.starts_with("hub report: as mini to this process")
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
    assert!(line("mini").ends_with("· no heartbeat yet"), "{text}");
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
    assert_eq!(first.worker, "mini");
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
    assert_eq!(st["hub_report"]["worker"], "mini");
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
    assert_eq!(got["worker"], "mini");
    // The boot report asks for one outcome pass.
    assert!(s.hub_link.take_pushed());
    assert_eq!(s.db.hub_heartbeats().unwrap()[0].worker, "mini");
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
        "[hub]\nenabled = true\n[[worker]]\nname = \"mini\"\nlocal = true\ndrain = true\n[[worker]]\nname = \"m1\"\nstatus_url = \"http://127.0.0.1:1/status\"\n",
    );
    let report = |worker: &str| Report {
        worker: worker.into(),
        interval_secs: 30,
        ..Report::default()
    };
    assert_eq!(receive(&hub, report("mini")).body["drain"], true);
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

#[test]
fn needs_attention_of_an_owned_repo_goes_to_the_owner_through_the_hub() {
    let dir = tempfile::tempdir().unwrap();
    let tincan_bin = dir.path().join("tincan");
    let log_path = dir.path().join("tincan.log");
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-tincan.sh"),
        &tincan_bin,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = std::fs::metadata(&tincan_bin).unwrap().permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&tincan_bin, p).unwrap();
    }

    let repo_dir = dir.path().join("app");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let worker_dir = dir.path().join("worker");
    std::fs::create_dir_all(&worker_dir).unwrap();
    let worker_cfg = crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
[host]
enabled = false
[hub_report]
hub_url = "http://127.0.0.1:9999"
worker = "worker-a"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[notify]
human_classes = ["tests_modified"]
[[repo]]
name = "app"
path = "{repo}"
github = "acme/app"
owner = "owner-a"
"#,
        d = worker_dir.display(),
        repo = repo_dir.display(),
    ))
    .unwrap();
    let worker = Shared::from_config(worker_dir.join("config.toml"), worker_cfg.clone()).unwrap();
    let tgt = target(&worker_cfg).unwrap();
    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &worker_cfg, &tgt).unwrap();
    rep.settle(&worker, boot.events.len(), &Ok(Value::Null));

    // Seed an owned needs_attention task and verify worker-side notify gate.
    worker
        .db
        .upsert_task("app-7", &repo_dir.display().to_string(), Some(7))
        .unwrap();
    worker.db.set_status("app-7", "needs_attention").unwrap();
    // Model text does not name the class. The stored class is what the note uses.
    worker
        .db
        .set_task_result("app-7", "the model rewrote the login screen", "", None)
        .unwrap();
    crate::notify::note_attention_class(&worker.db, "app-7", "verify_failed");
    let task_owned = worker.db.get_task("app-7").unwrap().unwrap();
    assert!(crate::notify::left_to_hub(
        &worker_cfg,
        crate::notify::Event::NeedsAttention,
        "needs_attention app-7 (verify failed)",
        Some(&task_owned),
    ));
    assert!(!crate::notify::left_to_hub(
        &worker_cfg,
        crate::notify::Event::NeedsAttention,
        "needs_attention app-7 (tests_modified)",
        Some(&task_owned),
    ));

    let r = rep.step(&worker, &worker_cfg, &tgt).unwrap();
    rep.settle(&worker, r.events.len(), &Ok(Value::Null));
    assert_eq!(r.events.len(), 1);
    let ev = &r.events[0];
    assert_eq!(ev.owner, "owner-a");
    assert_eq!(ev.repo, "acme/app");
    assert!(!ev.note.is_empty());
    assert!(ev.note.len() <= MAX_NOTE_BYTES, "{}", ev.note.len());
    assert!(ev.note.contains("app-7"), "{}", ev.note);
    assert!(ev.note.contains("class=verify_failed"), "{}", ev.note);

    // Hub receives the report and sends once via tincan; a duplicate report is deduped.
    let hub_dir = dir.path().join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();
    let hub = shared_with(
        &hub_dir,
        &format!(
            r#"
[hub]
enabled = true
[[worker]]
name = "worker-a"
status_url = "http://127.0.0.1:1/status"
[[worker]]
name = "local-w"
local = true
[notify.tincan]
enabled = true
bin = "{bin}"
default_agent = "fallback"
[[repo]]
name = "app"
path = "{repo}"
github = "acme/app"
owner = "owner-hub"
"#,
            bin = tincan_bin.display(),
            repo = repo_dir.display(),
        ),
    );
    let reply = receive(&hub, r.clone());
    assert_eq!(reply.code, 200);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if log_path.exists()
            && std::fs::read_to_string(&log_path)
                .unwrap_or_default()
                .contains("owner-hub")
        {
            break;
        }
        assert!(Instant::now() < deadline, "tincan was not called");
        std::thread::sleep(Duration::from_millis(20));
    }
    let first_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(first_log.contains("ask\nowner-hub\n"), "{first_log}");
    assert!(first_log.contains("class=verify_failed"), "{first_log}");
    assert!(first_log.contains("owner=owner-hub"), "{first_log}");
    assert!(!first_log.contains("owner=owner-a"), "{first_log}");
    assert!(!first_log.contains("not-the-hub"), "{first_log}");
    assert_eq!(first_log.matches("app-7").count(), 1, "{first_log}");

    // The worker's checkout is not the hub's. The task key still names the hub's repo.
    let mut aimed = r.clone();
    aimed.events[0].at = "t-aimed".into();
    aimed.events[0].task = "app-aimed".into();
    aimed.events[0].repo = "/worker/other/checkout".into();
    aimed.events[0].owner = "not-the-hub".into();
    let aimed_reply = receive(&hub, aimed);
    assert_eq!(aimed_reply.code, 200);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if log.matches("ask\nowner-hub\n").count() >= 2 {
            break;
        }
        assert!(Instant::now() < deadline, "hub owner was not asked: {log}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let aimed_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(aimed_log.contains("owner=owner-hub"), "{aimed_log}");
    assert!(!aimed_log.contains("owner=owner-a"), "{aimed_log}");
    assert!(!aimed_log.contains("not-the-hub"), "{aimed_log}");

    // No hub repo for this key: do not ask the agent the worker supplied.
    let mut stranger = r.clone();
    stranger.events[0].at = "t-stranger".into();
    stranger.events[0].task = "stranger-1".into();
    stranger.events[0].repo = "/worker/other/checkout".into();
    stranger.events[0].owner = "evil-agent".into();
    stranger.events[0].note = "ping evil-agent".into();
    assert_eq!(receive(&hub, stranger).code, 200);
    std::thread::sleep(Duration::from_millis(150));
    let after_stranger = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(after_stranger, aimed_log);
    assert!(!after_stranger.contains("evil-agent"), "{after_stranger}");

    // A shadow needs_attention stays silent: the worker does not leave it to
    // the hub, and the report carries no owner, so the hub does not ping.
    worker
        .db
        .upsert_task("app-8", &repo_dir.display().to_string(), Some(8))
        .unwrap();
    worker.db.mark_shadow("app-8").unwrap();
    worker.db.set_status("app-8", "needs_attention").unwrap();
    worker
        .db
        .set_task_result("app-8", "the model rewrote the login screen", "", None)
        .unwrap();
    crate::notify::note_attention_class(&worker.db, "app-8", "verify_failed");
    let shadow_task = worker.db.get_task("app-8").unwrap().unwrap();
    assert!(shadow_task.shadow);
    assert!(!crate::notify::left_to_hub(
        &worker_cfg,
        crate::notify::Event::NeedsAttention,
        "needs_attention app-8 (verify failed)",
        Some(&shadow_task),
    ));
    let shadow_report = rep.step(&worker, &worker_cfg, &tgt).unwrap();
    let shadow_ev = shadow_report
        .events
        .iter()
        .find(|e| e.task == "app-8")
        .expect("shadow task is still reported");
    assert!(shadow_ev.owner.is_empty(), "{}", shadow_ev.owner);
    assert!(shadow_ev.note.is_empty(), "{}", shadow_ev.note);
    assert_eq!(receive(&hub, shadow_report).code, 200);
    std::thread::sleep(Duration::from_millis(150));
    let after_shadow = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(after_shadow, aimed_log);

    // Duplicate event with same (worker, task, at) is deduped.
    let dup = receive(&hub, r);
    assert_eq!(dup.code, 200);
    std::thread::sleep(Duration::from_millis(100));
    let after_dup = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(after_dup, after_shadow);

    // Local worker report skips hub forwarding (local worker notifies directly).
    let local_hub_cfg = hub.config.read().unwrap().clone();
    let local_tgt = Target::Local {
        worker: "local-w".into(),
    };
    let mut local_rep = Reporter::default();
    let lboot = local_rep.step(&hub, &local_hub_cfg, &local_tgt).unwrap();
    local_rep.settle(&hub, lboot.events.len(), &Ok(Value::Null));
    hub.db
        .upsert_task("app-9", &repo_dir.display().to_string(), Some(9))
        .unwrap();
    hub.db.set_status("app-9", "needs_attention").unwrap();
    let lr = local_rep.step(&hub, &local_hub_cfg, &local_tgt).unwrap();
    assert!(lr.events[0].owner.is_empty());
    assert!(lr.events[0].note.is_empty());
    let mut fake_local_ev = lr.clone();
    fake_local_ev.events[0].owner = "owner-hub".into();
    fake_local_ev.events[0].note = "should not send".into();
    assert_eq!(receive(&hub, fake_local_ev).code, 200);
    std::thread::sleep(Duration::from_millis(100));
    let after_local = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(after_local, after_shadow);
}

#[test]
fn report_note_uses_the_stored_class_not_the_model_text() {
    let dir = tempfile::tempdir().unwrap();
    let repo_dir = dir.path().join("app");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let worker_dir = dir.path().join("worker");
    std::fs::create_dir_all(&worker_dir).unwrap();
    let worker_cfg = crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
[host]
enabled = false
[hub_report]
hub_url = "http://127.0.0.1:9999"
worker = "worker-a"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app"
path = "{repo}"
github = "acme/app"
owner = "owner-a"
"#,
        d = worker_dir.display(),
        repo = repo_dir.display(),
    ))
    .unwrap();
    let worker = Shared::from_config(worker_dir.join("config.toml"), worker_cfg.clone()).unwrap();
    let tgt = target(&worker_cfg).unwrap();
    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &worker_cfg, &tgt).unwrap();
    rep.settle(&worker, boot.events.len(), &Ok(Value::Null));

    // The scheduler's notify body is `needs_attention <key> (tests_modified)`
    // (and the same shape for verify and review). That line is not written
    // into result_text; the class is stored beside the task.
    let model = "the model rewrote the login screen";
    for (key, class) in [
        ("app-tm", "tests_modified"),
        ("app-vf", "verify_failed"),
        ("app-rv", "review"),
    ] {
        worker
            .db
            .upsert_task(key, &repo_dir.display().to_string(), Some(1))
            .unwrap();
        worker.db.set_status(key, "needs_attention").unwrap();
        worker.db.set_task_result(key, model, "", None).unwrap();
        crate::notify::note_attention_class(&worker.db, key, class);
        let task = worker.db.get_task(key).unwrap().unwrap();
        assert_eq!(
            crate::notify::needs_attention_class(&task.result_text),
            "other",
            "{key}"
        );
    }
    let report = rep.step(&worker, &worker_cfg, &tgt).unwrap();
    assert_eq!(report.events.len(), 3, "{:?}", report.events);
    for (key, class) in [
        ("app-tm", "tests_modified"),
        ("app-vf", "verify_failed"),
        ("app-rv", "review"),
    ] {
        let ev = report
            .events
            .iter()
            .find(|e| e.task == key)
            .unwrap_or_else(|| panic!("missing {key}"));
        assert_eq!(ev.owner, "owner-a");
        assert!(
            ev.note.contains(&format!("class={class}")),
            "{}: {}",
            key,
            ev.note
        );
        assert!(!ev.note.contains("class=other"), "{}: {}", key, ev.note);
    }
}

#[test]
fn a_failed_owner_ping_is_not_acked_and_a_retry_sends_once() {
    let dir = tempfile::tempdir().unwrap();
    let tincan_bin = dir.path().join("tincan");
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-tincan.sh"),
        &tincan_bin,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = std::fs::metadata(&tincan_bin).unwrap().permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&tincan_bin, p).unwrap();
    }
    std::fs::write(dir.path().join("tincan.fail"), "1").unwrap();

    let repo_dir = dir.path().join("app");
    std::fs::create_dir_all(&repo_dir).unwrap();
    let hub = shared_with(
        dir.path(),
        &format!(
            r#"
[hub]
enabled = true
[[worker]]
name = "worker-a"
status_url = "http://127.0.0.1:1/status"
[notify.tincan]
enabled = true
bin = "{bin}"
default_agent = "fallback"
[[repo]]
name = "app"
path = "{repo}"
github = "acme/app"
owner = "owner-hub"
"#,
            bin = tincan_bin.display(),
            repo = repo_dir.display(),
        ),
    );
    let report = Report {
        worker: "worker-a".into(),
        events: vec![TaskEvent {
            kind: "fail".into(),
            task: "app-7".into(),
            status: "needs_attention".into(),
            repo: "acme/app".into(),
            owner: "owner-a".into(),
            note: "atr needs_attention app-7 owner=owner-a class=verify_failed".into(),
            at: "t-fail".into(),
            ..TaskEvent::default()
        }],
        ..Report::default()
    };
    let failed = receive(&hub, report.clone());
    assert_eq!(failed.code, 503, "{:?}", failed.body);
    let log_path = dir.path().join("tincan.log");
    let failed_log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert_eq!(
        failed_log.matches("ask\nowner-hub\n").count(),
        1,
        "{failed_log}"
    );

    std::fs::remove_file(dir.path().join("tincan.fail")).unwrap();
    let ok = receive(&hub, report.clone());
    assert_eq!(ok.code, 200, "{:?}", ok.body);
    let sent = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(sent.matches("ask\nowner-hub\n").count(), 2, "{sent}");

    let dup = receive(&hub, report);
    assert_eq!(dup.code, 200, "{:?}", dup.body);
    let after = std::fs::read_to_string(&log_path).unwrap();
    assert_eq!(after, sent, "{after}");
}
