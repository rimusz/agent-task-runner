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
        repo: "app-repo".into(),
        issue: Some(7),
        role: "worker".into(),
        parent: String::new(),
        last_run,
        shadow: false,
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
        command_token_file: String::new(),
        trust_plain_http: false,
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
    assert_eq!((ev[0].repo.as_str(), ev[0].issue), ("app-repo", Some(7)));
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
    assert!(!hub.fleet.hub_link.take_pushed());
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
            running: vec!["app-repo-7-ios".into()],
            queued: 2,
            ..Beat::default()
        },
        ..Report::default()
    };
    // A plain heartbeat: stored, no early poll.
    let r = receive(&hub, beat.clone());
    assert_eq!(r.code, 200, "{}", r.body);
    assert_eq!(r.body["poll"], false);
    assert!(!hub.fleet.hub_link.take_pushed());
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
            task: "app-repo-7-ios".into(),
            ..TaskEvent::default()
        },
    ];
    let r = receive(&hub, with_event);
    assert_eq!(
        (r.code, &r.body["events"], &r.body["poll"]),
        (200, &json!(1), &json!(true))
    );
    assert!(hub.fleet.hub_link.take_pushed());
    assert!(!hub.fleet.hub_link.take_pushed(), "one poll per push");
    let rows = hub.db.hub_heartbeats().unwrap();
    assert_eq!(rows[0].last_event, "finish app-repo-7-ios");
    assert_eq!(rows[0].reports, 2);

    // The next plain heartbeat keeps the last task report.
    receive(&hub, beat.clone());
    let rows = hub.db.hub_heartbeats().unwrap();
    assert_eq!(rows[0].last_event, "finish app-repo-7-ios");
    assert_eq!(rows[0].reports, 3);

    // A worker's first report after its start asks for a poll too.
    let mut boot = beat;
    boot.boot = true;
    assert_eq!(receive(&hub, boot).body["poll"], true);
    assert!(hub.fleet.hub_link.take_pushed());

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
    assert!(!hub.fleet.hub_link.take_pushed());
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
            "finish app-repo-7-ios",
            "2026-12-03T11:50:00Z",
        ),
        now,
    );
    assert_eq!(late["stale"], true);
    assert_eq!(
        heartbeat_text(Some(&late)),
        "heartbeat LATE 9m ago, last report finish app-repo-7-ios 10m ago"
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
                task: "app-repo-7".into(),
                ..TaskEvent::default()
            }],
            ..Report::default()
        },
    );
    let st = hub.status_json();
    let beats = st["hub_heartbeats"].as_array().unwrap();
    assert_eq!(beats.len(), 1, "{beats:?}");
    assert_eq!(beats[0]["worker"], "m1");
    assert_eq!(beats[0]["last_event"], "start app-repo-7");
    // This hub is also the local worker `mhost`: it reports in process.
    assert_eq!(st["hub_report"]["target"], "this process");
    let lines = status_lines(&st).join("\n");
    assert!(
        lines.starts_with("hub report: as mhost to this process")
            && lines.contains("hub heartbeats: m1 heartbeat ")
            && lines.contains("s ago, last report start app-repo-7"),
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
            && line("m1").contains("s ago, last report start app-repo-7 "),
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

/// #540: a chat reply held for the hub makes the next report due at once,
/// and wakes the report loop; before, it waited for a task event or 15 s.
#[test]
fn a_held_chat_reply_makes_the_next_report_due_at_once() {
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();
    rep.step(&s, &cfg, &tgt).expect("first report is due");
    rep.settle(&s, 0, &Ok(Value::Null));
    assert!(
        rep.step(&s, &cfg, &tgt).is_none(),
        "quiet after a good report"
    );
    s.fleet.hub_link.reply_held();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), s.fleet.hub_link.reply_wake())
            .await
            .expect("the report loop is woken at once");
    });
    assert!(
        rep.step(&s, &cfg, &tgt).is_some(),
        "a held chat reply is due now"
    );
    rep.settle(&s, 0, &Ok(Value::Null));
    assert!(rep.step(&s, &cfg, &tgt).is_none(), "once per held reply");
    // The rows of one answer: no wake and nothing due until all are held.
    {
        let _batch = s.fleet.hub_link.hold_batch("tg42:7");
        s.fleet.hub_link.reply_held();
        s.fleet.hub_link.reply_held();
        assert!(rep.step(&s, &cfg, &tgt).is_none(), "not while holding");
    }
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), s.fleet.hub_link.reply_wake())
            .await
            .expect("woken once the answer is held");
    });
    assert!(rep.step(&s, &cfg, &tgt).is_some(), "due once held");
}

#[test]
fn reporter_sends_boot_then_events_then_heartbeats_and_keeps_events_on_failure() {
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();

    s.db.upsert_task("app-repo-7", "app-repo", Some(7)).unwrap();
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
    s.db.set_status("app-repo-7", "running").unwrap();
    let r = rep
        .step(&s, &cfg, &tgt)
        .expect("a task event is due at once");
    assert!(!r.boot);
    assert_eq!(kinds(&r.events), vec![pair("start", "app-repo-7")]);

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
    s.db.set_status("app-repo-7", "done").unwrap();
    assert!(rep.step(&s, &cfg, &tgt).is_none(), "waits before the retry");

    // At the retry both events go out together, oldest first.
    rep.last_attempt = Some(Instant::now() - Duration::from_secs(60));
    let r = rep.step(&s, &cfg, &tgt).expect("retry is due");
    assert_eq!(
        kinds(&r.events),
        vec![pair("start", "app-repo-7"), pair("finish", "app-repo-7")]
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
    assert!(s.fleet.hub_link.take_pushed());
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
                task: "app-repo-7\nhub: end-wake sent".into(),
                ..TaskEvent::default()
            }],
            ..Report::default()
        },
    );
    let h = &hub.db.hub_heartbeats().unwrap()[0];
    assert_eq!(h.last_event, "finish app-repo-7?hub: end-wake sent");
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
    crate::test_trace::with_default(subscriber, f);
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

    s.db.upsert_task("app-repo-7", "app-repo", Some(7)).unwrap();
    s.db.set_status("app-repo-7", "running").unwrap();
    let boot = rep.step(&s, &cfg, &tgt).expect("boot report");
    rep.settle(&s, boot.events.len(), &Ok(Value::Null));

    let logs = capture_logs(|| {
        // The hub goes down between two heartbeats: nothing is waiting.
        rep.last_ok = Some(Instant::now() - Duration::from_secs(31));
        let r = rep.step(&s, &cfg, &tgt).expect("heartbeat is due");
        assert!(r.events.is_empty());
        rep.settle(&s, 0, &down());

        // While it is down a task finishes and two are created.
        s.db.set_status("app-repo-7", "done").unwrap();
        s.db.upsert_task("app-repo-8", "app-repo", Some(8)).unwrap();
        s.db.upsert_task("app-repo-9", "app-repo", Some(9)).unwrap();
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
                pair("finish", "app-repo-7"),
                pair("queue", "app-repo-8"),
                pair("queue", "app-repo-9")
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
            s.db.upsert_task(&format!("app-repo-{n:03}"), "app-repo", Some(n as i64))
                .unwrap();
        }
        assert!(rep.step(&s, &cfg, &tgt).is_none(), "waits before the retry");
        s.db.upsert_task("app-repo-200", "app-repo", Some(200))
            .unwrap();
        rep.last_attempt = Some(Instant::now() - Duration::from_secs(60));
        let r = rep.step(&s, &cfg, &tgt).expect("retry is due");
        assert_eq!(r.events.len(), MAX_QUEUED_EVENTS);
        // The oldest went first: the newest task is still in the report.
        assert_eq!(r.events.last().unwrap().task, "app-repo-200");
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
    for k in ["app-repo-7-ios", "app-repo-7-android", "app-repo-8"] {
        s.db.upsert_task(k, "app-repo", Some(7)).unwrap();
    }
    assert!(rep.step(&s, &cfg, &tgt).expect("boot").boot);
    rep.settle(&s, 0, &Ok(Value::Null));

    let text = [
        (
            "app-repo-7-ios",
            "Ran the suite.\n**VERDICT: NOT PROVEN** fixtures",
        ),
        ("app-repo-7-android", "Ran the suite; all green."),
        ("app-repo-8", "VERDICT: PASS"),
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
        want("app-repo-7-ios"),
        ("finish", "app-repo-7-ios", "NOT PROVEN")
    );
    assert_eq!(
        want("app-repo-7-android"),
        ("finish", "app-repo-7-android", "none")
    );
    assert_eq!(want("app-repo-8"), ("finish", "app-repo-8", ""));
    let json = serde_json::to_value(&r.events).unwrap();
    let plain = json
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["task"] == "app-repo-8")
        .unwrap();
    assert!(plain.get("verdict").is_none(), "{plain}");

    // The hub takes it.
    assert_eq!(receive(&s, r).code, 200);
}

/// #424: a worker that reports to a hub leaves a needs_attention of a repo
/// with an owner to the hub. It posts nothing itself (`left_to_hub`) and its
/// report names the owner and a note; the hub sends that note to the owner
/// once over `[notify.tincan]`. A human class, another event, a repo with no
/// owner and a `local = true` worker keep the usual route.
#[test]
fn needs_attention_of_an_owned_repo_goes_to_the_owner_through_the_hub() {
    use crate::notify::{left_to_hub, Event};
    let d = tempfile::tempdir().unwrap();
    let app = d.path().join("app");
    std::fs::create_dir_all(&app).unwrap();
    let repos = format!(
        r#"
[notify]
human_classes = ["tests_modified"]
[[repo]]
name = "app"
path = "{app}"
github = "example/app-repo"
owner = "app-bot"
[[repo]]
name = "other"
path = "{root}/other"
github = "example/other-repo"
"#,
        app = app.display(),
        root = d.path().display(),
    );
    let wd = d.path().join("worker");
    std::fs::create_dir_all(&wd).unwrap();
    let worker = shared_with(
        &wd,
        &format!("{repos}\n[hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n"),
    );
    let cfg = worker.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    assert!(matches!(tgt, Target::Http { .. }));
    let repo = app.display().to_string();
    for (k, n) in [("app-1", 1), ("app-2", 2), ("app-3", 3), ("app-4", 4)] {
        worker.db.upsert_task(k, &repo, Some(n)).unwrap();
    }
    worker.db.mark_shadow("app-4").unwrap();
    let mut rep = Reporter::default();
    rep.step(&worker, &cfg, &tgt).expect("boot report");
    rep.settle(&worker, 0, &Ok(Value::Null));

    let body = "NO-OP app-1: no file changes in the worktree";
    worker.db.set_task_result("app-1", body, "", None).unwrap();
    worker.db.set_status("app-1", "needs_attention").unwrap();
    crate::notify::record_class(
        &worker.db,
        &worker.db.get_task("app-1").unwrap().unwrap(),
        body,
    );
    worker.db.set_status("app-2", "needs_attention").unwrap();
    crate::notify::record_class(
        &worker.db,
        &worker.db.get_task("app-2").unwrap().unwrap(),
        "needs_attention app-2 (tests_modified)",
    );
    // `review`: the result keeps the model's text, the class is in the notify.
    worker
        .db
        .set_task_result("app-3", "Summary of the change.", "", None)
        .unwrap();
    worker.db.set_status("app-3", "needs_attention").unwrap();
    crate::notify::record_class(
        &worker.db,
        &worker.db.get_task("app-3").unwrap().unwrap(),
        "needs_attention app-3 (review)",
    );
    worker.db.set_task_result("app-4", body, "", None).unwrap();
    worker.db.set_status("app-4", "needs_attention").unwrap();
    crate::notify::record_class(
        &worker.db,
        &worker.db.get_task("app-4").unwrap().unwrap(),
        body,
    );
    // What `notify_run` does for a task `left_to_hub` keeps quiet.
    hold_for_hub(&worker.db, "app-1", Event::NeedsAttention, body).unwrap();
    hold_for_hub(
        &worker.db,
        "app-3",
        Event::NeedsAttention,
        "needs_attention app-3 (review)",
    )
    .unwrap();
    let t1 = worker.db.get_task("app-1").unwrap().unwrap();
    let t2 = worker.db.get_task("app-2").unwrap().unwrap();
    let t4 = worker.db.get_task("app-4").unwrap().unwrap();
    // A shadow task stays silent: not left to the hub, no owner in the report.
    assert!(t4.shadow);
    assert!(!left_to_hub(&cfg, Event::NeedsAttention, body, Some(&t4)));
    assert!(left_to_hub(&cfg, Event::NeedsAttention, body, Some(&t1)));
    assert!(!left_to_hub(&cfg, Event::Failed, body, Some(&t1)));
    // A wall-clock cap that parks the task takes the same decision.
    let park = crate::scheduler::cap_exhausted_text(
        "app-1",
        2,
        2,
        "not overflowing; marking needs_attention",
    );
    assert!(left_to_hub(&cfg, Event::CapReached, &park, Some(&t1)));
    let resume = "cap reached app-1, resuming same session (1/2)";
    assert!(!left_to_hub(&cfg, Event::CapReached, resume, Some(&t1)));
    assert!(!left_to_hub(
        &cfg,
        Event::NeedsAttention,
        "needs_attention app-2 (tests_modified)",
        Some(&t2)
    ));
    let mut stray = t1.clone();
    stray.repo = Some(d.path().join("other").display().to_string());
    stray.key = "other-3".into();
    assert!(!left_to_hub(
        &cfg,
        Event::NeedsAttention,
        body,
        Some(&stray)
    ));

    let r = rep.step(&worker, &cfg, &tgt).expect("fail events are due");
    // The held events ride after the status events, with owner and note.
    let owned = |k: &str| {
        r.events
            .iter()
            .find(|e| e.task == k && !e.owner.is_empty())
            .cloned()
    };
    let ev = |k: &str| owned(k).unwrap();
    let e1 = ev("app-1");
    assert_eq!((e1.kind.as_str(), e1.owner.as_str()), ("fail", "app-bot"));
    // Where the work is first, the model's words last; the hub names the
    // task and the owner it chose.
    assert!(
        e1.note.starts_with("class=no_op repo=app issue=1"),
        "{}",
        e1.note
    );
    assert!(
        e1.note
            .ends_with("· NO-OP app-1: no file changes in the worktree"),
        "{}",
        e1.note
    );
    assert!(owned("app-2").is_none(), "{:?}", r.events);
    let e3 = ev("app-3");
    assert_eq!(e3.owner, "app-bot");
    assert!(
        e3.note.starts_with("class=review repo=app issue=3"),
        "{}",
        e3.note
    );
    assert!(e3.note.ends_with("· Summary of the change."), "{}", e3.note);
    assert!(owned("app-4").is_none(), "{:?}", r.events);
    let e2 = r.events.iter().find(|e| e.task == "app-2").unwrap().clone();
    let e4 = r.events.iter().find(|e| e.task == "app-4").unwrap().clone();

    // The hub: a fake tincan records what it was asked to send.
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&hd).unwrap();
    let bin = hd.join("tincan");
    crate::test_exec::copy_exec(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh"),
        &bin,
    );
    // The hub decides: its own owner of `app` (found by the key, as the
    // checkout paths differ), not the worker's. An agent the hub's config
    // does not name is never sent to.
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\n\
             [[repo]]\nname = \"app\"\npath = \"{}\"\ngithub = \"example/app-repo\"\n\
             owner = \"hub-app-bot\"\n",
            bin.display(),
            hd.join("checkout").display()
        ),
    );
    let log = std::path::PathBuf::from(format!("{}.log", bin.display()));
    let sent = || std::fs::read_to_string(&log).unwrap_or_default();
    let asks = || sent().matches("ask\nhub-app-bot\n").count();
    let hcfg = hub.config.read().unwrap().clone();
    let flush = || flush_sent_back(&hcfg, &hub.db);
    let outbox = || hub.db.meta_with_prefix(OUTBOX).unwrap();
    let forged = TaskEvent {
        kind: "fail".into(),
        task: "misc-9".into(),
        status: "needs_attention".into(),
        repo: "/elsewhere/misc".into(),
        at: "2026-12-10T10:00:00Z".into(),
        owner: "someone-else".into(),
        note: "misc-9 sent back to someone-else".into(),
        ..TaskEvent::default()
    };
    let report = Report {
        worker: "m1".into(),
        events: vec![e1.clone(), e2.clone(), e4.clone(), forged],
        ..Report::default()
    };
    // Stored before the answer; nothing is sent until the hub loop flushes.
    // The answer names what was stored and what the hub will not send.
    let reply = receive(&hub, report.clone());
    assert_eq!(reply.code, 200);
    assert_eq!(
        reply.body["sent_back_stored"],
        json!([format!("app-1|{}", e1.at)]),
        "{}",
        reply.body
    );
    assert_eq!(
        reply.body["sent_back_refused"],
        json!(["misc-9|2026-12-10T10:00:00Z"]),
        "{}",
        reply.body
    );
    assert_eq!(outbox().len(), 1, "{:?}", outbox());
    assert_eq!(asks(), 0);
    flush();
    assert!(outbox().is_empty(), "{:?}", outbox());
    let got = sent();
    assert_eq!(asks(), 1, "{got}");
    assert!(!got.contains("ask\napp-bot\n"), "{got}");
    assert!(
        got.contains("atr needs_attention app-1 sent back to hub-app-bot\nworker=m1\nclass=no_op"),
        "{got}"
    );
    assert!(!got.contains("app-2") && !got.contains("app-4"), "{got}");
    assert!(!got.contains("someone-else"), "{got}");

    // The same report again (its answer was lost): not sent twice. The same
    // event from the hub's own `local = true` worker: never sent by the hub.
    assert_eq!(receive(&hub, report.clone()).code, 200);
    let mut local = report;
    local.worker = "mhost".into();
    assert_eq!(receive(&hub, local).code, 200);
    assert!(outbox().is_empty(), "{:?}", outbox());
    flush();
    assert_eq!(asks(), 1, "{}", sent());

    // `review` reaches the owner with its class, not the model's words.
    let review = Report {
        worker: "m1".into(),
        events: vec![e3],
        ..Report::default()
    };
    // A send that fails stays in the outbox and goes on a later pass.
    std::fs::write(format!("{}.fail", bin.display()), "").unwrap();
    assert_eq!(receive(&hub, review).code, 200);
    flush();
    let kept = outbox();
    assert_eq!(kept.len(), 1, "{kept:?}");
    let mut out: Outgoing = serde_json::from_str(&kept[0].1).unwrap();
    assert_eq!(out.tries, 1);
    flush(); // not before `next`
    assert_eq!(
        serde_json::from_str::<Outgoing>(&outbox()[0].1)
            .unwrap()
            .tries,
        1
    );
    std::fs::remove_file(format!("{}.fail", bin.display())).unwrap();
    out.next = String::new();
    hub.db
        .meta_set(
            &format!("{OUTBOX}{}", kept[0].0),
            &serde_json::to_string(&out).unwrap(),
        )
        .unwrap();
    flush();
    assert!(outbox().is_empty(), "{:?}", outbox());
    assert_eq!(asks(), 3, "{}", sent());
    assert!(
        sent().contains("class=review repo=app issue=3"),
        "{}",
        sent()
    );

    // The worker: what the hub stored leaves its state db; nothing is lost
    // before that (it rides on every report, a restart too).
    let held = || worker.db.meta_with_prefix(HELD).unwrap();
    assert_eq!(held().len(), 2, "{:?}", held());
    let mut again = Reporter::default();
    let boot = again.step(&worker, &cfg, &tgt).expect("boot report");
    assert_eq!(
        boot.events.iter().filter(|e| !e.owner.is_empty()).count(),
        2,
        "a restart sends the held ones again: {:?}",
        boot.events
    );
    let answer = receive(&hub, boot.clone());
    assert_eq!(answer.code, 200);
    again.settle(&worker, boot.events.len(), &Ok(answer.body));
    assert!(held().is_empty(), "{:?}", held());
    flush();
    assert_eq!(asks(), 3, "already sent, not sent again: {}", sent());

    // Not taken by the hub in time: sent from the worker, and no longer held.
    hold_for_hub(&worker.db, "app-1", Event::NeedsAttention, body).unwrap();
    let mut h: Held = serde_json::from_str(&held()[0].1).unwrap();
    h.at = "2026-01-01T00:00:00Z".into();
    worker
        .db
        .meta_set(&format!("{HELD}app-1"), &serde_json::to_string(&h).unwrap())
        .unwrap();
    assert!(held_events(&worker, &cfg).is_empty());
    assert!(held().is_empty(), "{:?}", held());
    // A retried task is not held any more either.
    hold_for_hub(&worker.db, "app-1", Event::NeedsAttention, body).unwrap();
    worker.db.set_status("app-1", "queued").unwrap();
    assert!(held_events(&worker, &cfg).is_empty());
    assert!(held().is_empty(), "{:?}", held());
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
    s.db.upsert_task("app-q", "app-repo", Some(7)).unwrap();
    s.db.upsert_task("app-done", "app-repo", Some(8)).unwrap();
    s.db.set_status("app-done", "done").unwrap();
    assert_eq!(s.db.get_task("app-q").unwrap().unwrap().status, "queued");

    let mut backlog = CancelBacklog::default();
    let acked = apply_hub_cancel(
        &s,
        &json!({"cancel": ["app-q", "app-done", "nope", ""]}),
        &mut backlog,
    );
    assert_eq!(acked, vec!["app-q", "app-done", "nope"]);
    assert_eq!(s.db.get_task("app-q").unwrap().unwrap().status, "failed");
    assert_eq!(
        s.db.get_task("app-done").unwrap().unwrap().status,
        "done",
        "a task that ended meanwhile keeps its result"
    );
    assert!(apply_hub_cancel(&s, &json!({"ok": true}), &mut backlog).is_empty());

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

/// #555: a worker whose hub_url is plain http to another host reports as
/// before but acts on nothing the hub answers (cancels, drain, the upgrade
/// slot) unless `trust_plain_http = true`.
#[test]
fn a_plain_http_hub_on_another_host_is_not_obeyed_unless_trusted() {
    let reply = json!({
        "ok": true,
        "cancel": ["app-q"],
        "drain": true,
        "upgrade_slot": true,
        "upgrade_hold": false,
        "hub_version": "9.9.9",
        "chat_alerts": true,
        "chat_replies": ["telegram"],
        "alerts_stored": ["app-q|t0|failed"],
    });
    for (trust, obeyed) in [("false", false), ("true", true)] {
        let d = tempfile::tempdir().unwrap();
        let s = shared_with(
            d.path(),
            &format!("[hub_report]\nhub_url = \"http://hub-a.example:7421\"\nworker = \"m1\"\ntrust_plain_http = {trust}\n"),
        );
        s.db.upsert_task("app-q", "app-repo", Some(7)).unwrap();
        let cfg = s.config.read().unwrap().clone();
        assert_eq!(hub_trusted(&cfg), obeyed);
        let finding = transport_finding(&cfg).expect("doctor names plain http");
        assert_eq!(finding.0.contains("ignores"), !obeyed, "{}", finding.0);
        let tgt = target(&cfg).unwrap();
        let mut rep = Reporter::default();
        rep.step(&s, &cfg, &tgt).unwrap();
        rep.asked = "9.9.9".into();
        rep.settle(&s, 0, &Ok(reply.clone()));
        let status = s.db.get_task("app-q").unwrap().unwrap().status;
        assert_eq!(status != "queued", obeyed, "trust {trust}: {status}");
        assert_eq!(rep.drain, obeyed.then_some(true));
        assert_eq!(rep.upgrade_slot.is_empty(), !obeyed);
        assert_eq!(rep.upgrade_hold, obeyed.then_some(false));
        assert_eq!(rep.cancel_acks.is_empty(), !obeyed);
        // The version is still shown (it is only words on the worker's page).
        assert_eq!(rep.hub_version, "9.9.9");
        // Delivery state is kept either way: ignoring it would send every
        // card twice, or never, for a worker whose chat goes through the hub
        // (see `Reporter::settle`).
        assert_eq!(
            s.db.meta_get(alerts::META_CHAT).unwrap().as_deref(),
            Some("1")
        );
        assert_eq!(
            s.db.meta_get(alerts::META_REPLIES).unwrap().as_deref(),
            Some("telegram")
        );
        // A doorbell answer (the key is not sent over plain http) sets no
        // upgrade hold on an untrusted link either.
        rep.settle(
            &s,
            0,
            &Ok(json!({"ok": true, "doorbell": true, "upgrade_hold": true})),
        );
        assert_eq!(rep.upgrade_hold, obeyed.then_some(true));
    }
    // https and loopback are trusted with nothing set, and doctor is quiet.
    for url in ["https://hub-a.example", "http://127.0.0.1:7421"] {
        let d = tempfile::tempdir().unwrap();
        let s = shared_with(
            d.path(),
            &format!("[hub_report]\nhub_url = \"{url}\"\nworker = \"m1\"\n"),
        );
        let cfg = s.config.read().unwrap().clone();
        assert!(hub_trusted(&cfg), "{url}");
        assert!(transport_finding(&cfg).is_none(), "{url}");
    }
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

/// #418: one worker at a time holds the upgrade slot; it is given back when
/// the worker stops asking or reports the version it asked for, and ends by
/// itself when the worker goes quiet.
#[test]
fn the_upgrade_slot_is_one_worker_at_a_time() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(d.path(), HUB);
    let db = &hub.db;
    let t0: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
    assert!(upgrade_slot(db, "a", "0.1.90", "0.1.80", t0));
    assert!(!upgrade_slot(db, "b", "0.1.90", "0.1.80", t0), "a holds it");
    // Asking again renews a's lease.
    assert!(upgrade_slot(db, "a", "0.1.90", "0.1.80", t0));
    // b reporting without an ask changes nothing for a.
    assert!(!upgrade_slot(db, "b", "", "0.1.80", t0));
    assert_eq!(upgrade_holder(db, t0).unwrap().0, "a");
    // a comes back on 0.1.90 and asks no more: the slot is free for b.
    assert!(!upgrade_slot(db, "a", "", "0.1.90 (abc1234)", t0));
    assert!(upgrade_holder(db, t0).is_none());
    assert!(upgrade_slot(db, "b", "0.1.90", "0.1.80", t0));
    // b goes quiet: after the lease, c gets it.
    assert!(!upgrade_slot(db, "c", "0.1.90", "0.1.80", t0));
    let later = t0 + jiff::SignedDuration::from_secs(UPGRADE_LEASE.as_secs() as i64 + 1);
    assert!(upgrade_slot(db, "c", "0.1.90", "0.1.80", later));
    // A worker that reports the version it asked for gives the slot back
    // even while it still asks (an old record).
    assert!(!upgrade_slot(db, "c", "0.1.90", "0.1.90", later));
    assert!(upgrade_holder(db, later).is_none());
}

/// Review of #423: the lease lives in the hub's state db, so a hub that
/// restarts while a worker is in the middle of its upgrade does not give
/// the slot to a second worker.
#[test]
fn a_hub_restart_keeps_the_upgrade_slot_with_the_worker_that_holds_it() {
    let d = tempfile::tempdir().unwrap();
    let t0: Timestamp = "2026-12-10T12:00:00Z".parse().unwrap();
    {
        let hub = shared_with(d.path(), HUB);
        assert!(upgrade_slot(&hub.db, "m1", "0.1.90", "0.1.80", t0));
    }
    // A new hub process on the same state db, five minutes later.
    let hub = shared_with(d.path(), HUB);
    let t1 = t0 + jiff::SignedDuration::from_secs(300);
    assert_eq!(
        upgrade_holder(&hub.db, t1),
        Some(("m1".to_string(), "0.1.90".to_string()))
    );
    assert!(!upgrade_slot(&hub.db, "mhost", "0.1.90", "0.1.80", t1));
    // The holder keeps it while it asks (its restarted worker still does).
    assert!(upgrade_slot(&hub.db, "m1", "0.1.90", "0.1.80", t1));
    // Through receive as well (it reads the real clock): m1 holds it now,
    // the hub restarts, and the second worker hears no.
    assert!(upgrade_slot(
        &hub.db,
        "m1",
        "0.1.90",
        "0.1.80",
        Timestamp::now()
    ));
    drop(hub);
    let hub = shared_with(d.path(), HUB);
    let r = receive(
        &hub,
        Report {
            worker: "mhost".into(),
            version: "0.1.80".into(),
            interval_secs: 30,
            upgrade_to: "0.1.90".into(),
            ..Report::default()
        },
    );
    assert_eq!(r.body["upgrade_slot"], false);
}

/// #418 over the hub's own receive: the answer carries `upgrade_slot` and
/// `upgrade_hold`, `[hub] upgrade_hold` gives no slot, and a report without
/// `upgrade_to` (every worker before #418) is answered as before.
#[test]
fn the_hub_answers_upgrade_asks_and_holds() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(d.path(), HUB);
    let ask = |worker: &str, to: &str| Report {
        worker: worker.into(),
        version: "0.1.80".into(),
        interval_secs: 30,
        upgrade_to: to.into(),
        ..Report::default()
    };
    let plain = receive(&hub, ask("m1", ""));
    assert_eq!(plain.body["upgrade_slot"], false);
    assert_eq!(plain.body["upgrade_hold"], false);
    assert_eq!(
        receive(&hub, ask("m1", "0.1.90")).body["upgrade_slot"],
        true
    );
    assert_eq!(
        receive(&hub, ask("mhost", "0.1.90")).body["upgrade_slot"],
        false
    );
    // An old worker's report has no field at all.
    let old: Report = serde_json::from_str(r#"{"worker": "m1", "version": "0.1.80"}"#).unwrap();
    assert_eq!(old.upgrade_to, "");
    assert!(!serde_json::to_string(&old).unwrap().contains("upgrade_to"));

    let held = HUB.replace(
        "[hub]\nenabled = true",
        "[hub]\nenabled = true\nupgrade_hold = true",
    );
    let hd = tempfile::tempdir().unwrap();
    let hub = shared_with(hd.path(), &held);
    let r = receive(&hub, ask("m1", "0.1.90"));
    assert_eq!(r.body["upgrade_slot"], false);
    assert_eq!(r.body["upgrade_hold"], true);
}

/// #418 on the worker: the report asks for the version `follow_hub` wants,
/// and the slot the hub gives is kept for that version only.
#[test]
fn the_reporter_carries_the_ask_and_keeps_the_slot_for_it() {
    let d = tempfile::tempdir().unwrap();
    let w = shared_with(
        d.path(),
        "[hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
    );
    let cfg = w.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let link = || delivery(&cfg, &w.db).unwrap();
    let mut rep = Reporter::default();
    let r = rep.step(&w, &cfg, &tgt).unwrap();
    assert_eq!(r.upgrade_to, "");
    rep.settle(
        &w,
        0,
        &Ok(json!({"ok": true, "upgrade_slot": true, "upgrade_hold": false})),
    );
    assert_eq!(
        link().upgrade_slot,
        "",
        "a slot nobody asked for is no slot"
    );
    assert_eq!(link().upgrade_hold, Some(false));

    crate::follow_hub::record(&w.db, "", "", "deferred", "", Timestamp::now());
    let mut st = crate::follow_hub::load(&w.db);
    st.ask = "0.1.90".into();
    w.db.meta_set("follow_hub_state", &serde_json::to_string(&st).unwrap())
        .unwrap();
    // A new ask goes out at once, not at the next heartbeat.
    let r = rep.step(&w, &cfg, &tgt).unwrap();
    assert_eq!(r.upgrade_to, "0.1.90");
    rep.settle(
        &w,
        0,
        &Ok(json!({"ok": true, "upgrade_slot": true, "upgrade_hold": false})),
    );
    assert_eq!(link().upgrade_slot, "0.1.90");
    let st = w.status_json();
    assert_eq!(st["hub_report"]["upgrade_slot"], "0.1.90");
    assert_eq!(st["hub_report"]["upgrade_hold"], false);
    // An older hub says nothing: no slot, and no hold word.
    rep.settle(&w, 0, &Ok(json!({"ok": true})));
    assert_eq!(link().upgrade_slot, "");
    assert_eq!(link().upgrade_hold, None);
}

/// #424: a hub with `[notify.tincan]` off cannot send a needs_attention on,
/// so it refuses it; the worker then sends it the usual way (here its own
/// Tincan ping to the repo owner) and holds it no longer.
#[test]
fn a_hub_that_cannot_send_refuses_and_the_worker_sends_it() {
    use crate::notify::Event;
    let d = tempfile::tempdir().unwrap();
    let app = d.path().join("app");
    std::fs::create_dir_all(&app).unwrap();
    let wd = d.path().join("worker");
    std::fs::create_dir_all(&wd).unwrap();
    let bin = wd.join("tincan");
    crate::test_exec::copy_exec(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh"),
        &bin,
    );
    let worker = shared_with(
        &wd,
        &format!(
            "[[repo]]\nname = \"app\"\npath = \"{}\"\ngithub = \"example/app-repo\"\n\
             owner = \"app-bot\"\n[notify.tincan]\nenabled = true\nbin = \"{}\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            app.display(),
            bin.display()
        ),
    );
    let cfg = worker.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let body = "NO-OP app-1: no file changes in the worktree";
    worker
        .db
        .upsert_task("app-1", &app.display().to_string(), Some(1))
        .unwrap();
    worker.db.set_task_result("app-1", body, "", None).unwrap();
    worker.db.set_status("app-1", "needs_attention").unwrap();
    crate::notify::record_class(
        &worker.db,
        &worker.db.get_task("app-1").unwrap().unwrap(),
        body,
    );
    hold_for_hub(&worker.db, "app-1", Event::NeedsAttention, body).unwrap();

    let hd = d.path().join("hub");
    std::fs::create_dir_all(&hd).unwrap();
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[[repo]]\nname = \"app\"\npath = \"{}\"\ngithub = \"example/app-repo\"\n\
             owner = \"app-bot\"\n",
            hd.join("checkout").display()
        ),
    );
    let mut rep = Reporter::default();
    let r = rep.step(&worker, &cfg, &tgt).expect("boot report");
    let e = r
        .events
        .iter()
        .find(|e| !e.owner.is_empty())
        .unwrap()
        .clone();
    let answer = receive(&hub, r.clone());
    assert_eq!(answer.code, 200);
    assert_eq!(
        answer.body["sent_back_refused"],
        json!([format!("app-1|{}", e.at)]),
        "{}",
        answer.body
    );
    assert!(hub.db.meta_with_prefix(OUTBOX).unwrap().is_empty());
    rep.settle(&worker, r.events.len(), &Ok(answer.body));
    assert!(worker.db.meta_with_prefix(HELD).unwrap().is_empty());
    let log = std::path::PathBuf::from(format!("{}.log", bin.display()));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&log)
        .unwrap_or_default()
        .contains("ask\napp-bot\n")
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let got = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(got.contains("ask\napp-bot\n"), "{got}");
    assert!(got.contains("owner=app-bot"), "{got}");
}

/// #513: a `fail` report of a failed task says what it said and how its last
/// run ended (the hub's watch reads the cause from them), and the heartbeat
/// says whether the worker runs watch itself. Workers need no watch config.
#[test]
fn a_fail_report_carries_the_error_and_the_heartbeat_says_whether_watch_runs_here() {
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();
    s.db.upsert_task("app-repo-8", "app-repo", None).unwrap();
    let first = rep.step(&s, &cfg, &tgt).unwrap();
    assert!(!first.heartbeat.watch, "no watch config here");
    rep.settle(&s, 0, &Ok(Value::Null));
    let run = s.db.start_run("app-repo-8", "claude", "m").unwrap();
    s.db.finish_run(run, "unavailable", Some(1)).unwrap();
    let long = format!("{}curl: (6) Could not resolve host", "x".repeat(400));
    s.db.set_task_result("app-repo-8", &long, "", None).unwrap();
    s.db.set_status("app-repo-8", "failed").unwrap();
    let r = rep.step(&s, &cfg, &tgt).unwrap();
    let e = r.events.iter().find(|e| e.kind == "fail").unwrap();
    assert_eq!(e.outcome, "unavailable");
    assert!(e.error.ends_with("Could not resolve host"), "{}", e.error);
    assert!(e.error.len() <= MAX_ERROR_BYTES);
    // Additive on the wire: absent when empty, so an older hub sees nothing new.
    let wire = serde_json::to_value(&r).unwrap();
    assert!(wire["heartbeat"].get("watch").is_none(), "{wire}");
    let start = serde_json::to_value(TaskEvent::default()).unwrap();
    assert!(start.get("error").is_none() && start.get("outcome").is_none());
}

/// #555: a received report is cut to what a worker sends: thousands of tiny
/// entries in a 64 KiB body are not each logged or stored.
#[test]
fn a_report_with_long_lists_is_cut_to_what_a_worker_sends() {
    let ev = |i: usize| TaskEvent {
        kind: "queue".into(),
        task: format!("t{i}"),
        ..TaskEvent::default()
    };
    let mut r = Report {
        worker: "m1".into(),
        events: (0..1000).map(ev).collect(),
        cancelled: (0..1000).map(|i| format!("c{i}")).collect(),
        ..Report::default()
    };
    r.heartbeat.running = (0..1000).map(|i| format!("r{i}")).collect();
    bound(&mut r);
    assert_eq!(r.events.len(), MAX_REPORT_EVENTS);
    assert_eq!(r.cancelled.len(), MAX_CANCELS);
    assert_eq!(r.heartbeat.running.len(), MAX_RUNNING_KEYS);
    assert_eq!(r.events[0].task, "t0", "the first ones are kept");
}

/// #555 review: at most MAX_CANCELS hub cancels per reply, and keys that
/// keep failing at the front of the hub's list do not hold back the rest:
/// the next reply tries the untried keys first, then the failed ones again.
#[test]
fn a_failing_hub_cancel_does_not_starve_the_keys_behind_it() {
    let keys: Vec<String> = (0..250).map(|i| format!("k{i}")).collect();
    let reply = json!({ "cancel": keys });
    let bad = |k: &str| k.trim_start_matches('k').parse::<usize>().unwrap() < MAX_CANCELS;
    let mut backlog = CancelBacklog::default();
    let mut tried = Vec::new();
    let acks = apply_cancels(&reply, &mut backlog, |k| {
        tried.push(k.to_string());
        !bad(k)
    });
    assert_eq!(tried.len(), MAX_CANCELS, "capped");
    assert!(acks.is_empty(), "the first 100 all fail");
    // The hub asks again for all 250: the 150 never tried come first.
    let mut tried = Vec::new();
    let acks = apply_cancels(&reply, &mut backlog, |k| {
        tried.push(k.to_string());
        !bad(k)
    });
    assert_eq!(acks.len(), MAX_CANCELS);
    assert_eq!(acks[0], "k100");
    // The acked ones leave the hub's list; the last 50 good ones go next,
    // then the failed ones are tried again.
    let left: Vec<&String> = keys.iter().filter(|k| !acks.contains(k)).collect();
    let mut tried = Vec::new();
    let acks = apply_cancels(&json!({ "cancel": left }), &mut backlog, |k| {
        tried.push(k.to_string());
        !bad(k)
    });
    assert_eq!(acks.len(), 50, "{acks:?}");
    assert_eq!(tried.len(), MAX_CANCELS);
    assert_eq!(
        tried[50], "k0",
        "a failed key is tried again after the rest"
    );
}

/// With `[hub] command_token_file` set, a report without the key is a
/// doorbell: it stores the heartbeat and nothing else. A keyed one (and any
/// report when no key is set) still does the rest.
#[test]
fn an_unkeyed_report_changes_no_hub_state_when_a_command_key_is_set() {
    use crate::prompt_alert::PromptState;
    let d = tempfile::tempdir().unwrap();
    let cfg = HUB.replace(
        "[hub]\nenabled = true",
        &format!(
            "[hub]\nenabled = true\ncommand_token_file = \"{}/key\"",
            d.path().display()
        ),
    );
    let hub = shared_with(d.path(), &cfg);
    assert!(hub.config.read().unwrap().hub.command_token_file.is_some());
    let report = |ask: &str, cancelled: &[&str]| Report {
        worker: "m1".into(),
        version: "0.1.80".into(),
        interval_secs: 30,
        upgrade_to: ask.into(),
        cancelled: cancelled.iter().map(|s| s.to_string()).collect(),
        prompt_state: Some(vec![PromptState {
            kind: "auth_prompt".into(),
            first_seen: "2026-12-15T14:21:00Z".into(),
        }]),
        ..Report::default()
    };
    let outbox = |h: &Shared| h.db.meta_with_prefix("prompt_alert_outbox:").unwrap().len();

    // Unkeyed: heartbeat stored, no lease, no cancel cleared, no card.
    queue_worker_cancels(&hub.db, "m1", &["app-1".into()]);
    let r = receive_keyed(&hub, report("0.1.90", &["app-1"]), false);
    assert_eq!(r.code, 200);
    assert_eq!(r.body["doorbell"], true);
    assert_eq!(r.body["upgrade_slot"], false);
    assert_eq!(r.body["cancel"], json!([]));
    assert_eq!(pending_worker_cancels(&hub.db, "m1"), vec!["app-1"]);
    assert!(upgrade_holder(&hub.db, Timestamp::now()).is_none());
    assert_eq!(outbox(&hub), 0);
    assert!(hub
        .db
        .hub_heartbeats()
        .unwrap()
        .iter()
        .any(|h| h.worker == "m1"));

    // A forged report cannot release a real lease either.
    assert_eq!(
        receive_keyed(&hub, report("0.1.90", &[]), true).body["upgrade_slot"],
        true
    );
    receive_keyed(&hub, report("", &[]), false);
    assert_eq!(
        upgrade_holder(&hub.db, Timestamp::now()).map(|h| h.0),
        Some("m1".to_string())
    );
    // ... nor squat a free one for another worker.
    let other = Report {
        worker: "mhost".into(),
        upgrade_to: "0.1.90".into(),
        ..Report::default()
    };
    assert_eq!(
        receive_keyed(&hub, other, false).body["upgrade_slot"],
        false
    );

    // Keyed: cancels cleared, card queued.
    let r = receive_keyed(&hub, report("0.1.90", &["app-1"]), true);
    assert_eq!(r.body["doorbell"], false);
    assert_eq!(r.body["cancel"], json!([]));
    assert!(pending_worker_cancels(&hub.db, "m1").is_empty());
    assert_eq!(r.body["upgrade_slot"], true);
    assert!(outbox(&hub) > 0);
}

/// Without a command key the hub cannot tell reports apart: they keep
/// working as before.
#[test]
fn without_a_command_key_an_unkeyed_report_still_takes_the_slot() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(d.path(), HUB);
    let r = Report {
        worker: "m1".into(),
        version: "0.1.80".into(),
        upgrade_to: "0.1.90".into(),
        ..Report::default()
    };
    assert_eq!(receive(&hub, r).body["upgrade_slot"], true);
}

/// An unkeyed report cannot flip the stored `intake_paused` the hub's watch
/// reads; a keyed one can.
#[test]
fn an_unkeyed_report_cannot_change_the_stored_intake_pause() {
    let d = tempfile::tempdir().unwrap();
    let cfg = HUB.replace(
        "[hub]\nenabled = true",
        &format!(
            "[hub]\nenabled = true\ncommand_token_file = \"{}/key\"",
            d.path().display()
        ),
    );
    let hub = shared_with(d.path(), &cfg);
    let report = |paused: bool| Report {
        worker: "m1".into(),
        heartbeat: Beat {
            intake_paused: paused,
            ..Beat::default()
        },
        ..Report::default()
    };
    let stored = |h: &Shared| {
        let rows = h.db.hub_heartbeats().unwrap();
        let row = rows.iter().find(|r| r.worker == "m1").unwrap();
        serde_json::from_str::<Beat>(&row.detail)
            .unwrap()
            .intake_paused
    };
    receive_keyed(&hub, report(false), false);
    assert!(!stored(&hub));
    receive_keyed(&hub, report(true), false);
    assert!(!stored(&hub), "unkeyed cannot pause");
    receive_keyed(&hub, report(true), true);
    assert!(stored(&hub));
    receive_keyed(&hub, report(false), false);
    assert!(stored(&hub), "unkeyed cannot resume");
    receive_keyed(&hub, report(false), true);
    assert!(!stored(&hub));
}

/// The hub's own in-process worker reports through `deliver`: it counts as
/// keyed (no HTTP route to forge) even when a command key is set, while the
/// same worker name over HTTP without the key stays a doorbell.
#[test]
fn the_in_process_worker_report_is_keyed_but_a_forged_one_for_it_is_not() {
    use crate::prompt_alert::PromptState;
    let d = tempfile::tempdir().unwrap();
    let cfg = HUB.replace(
        "[hub]\nenabled = true",
        &format!(
            "[hub]\nenabled = true\ncommand_token_file = \"{}/key\"",
            d.path().display()
        ),
    );
    let hub = shared_with(d.path(), &cfg);
    let report = |paused: bool| Report {
        worker: "mhost".into(),
        prompt_state: Some(vec![PromptState {
            kind: "auth_prompt".into(),
            first_seen: "2026-12-15T14:21:00Z".into(),
        }]),
        heartbeat: Beat {
            intake_paused: paused,
            ..Beat::default()
        },
        ..Report::default()
    };
    let outbox = |h: &Shared| h.db.meta_with_prefix("prompt_alert_outbox:").unwrap().len();
    let paused = |h: &Shared| {
        let rows = h.db.hub_heartbeats().unwrap();
        let row = rows.iter().find(|r| r.worker == "mhost").unwrap();
        serde_json::from_str::<Beat>(&row.detail)
            .unwrap()
            .intake_paused
    };
    // Forged, over HTTP: nothing queued, nothing paused.
    receive_keyed(&hub, report(true), false);
    assert_eq!(outbox(&hub), 0);
    assert!(!paused(&hub));
    // In process: prompt state is queued and the pause is stored.
    let tgt = Target::Local {
        worker: "mhost".into(),
    };
    deliver(&hub, &tgt, report(true)).unwrap();
    assert!(outbox(&hub) > 0);
    assert!(paused(&hub));
}

/// A doorbell answer (the hub took only the heartbeat, no key) keeps the
/// worker's events, so they go again once the key is accepted; the hub-side
/// unkeyed fail event is not read, and the keyed resend is.
#[test]
fn a_doorbell_answer_keeps_the_workers_events_for_a_keyed_report() {
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();
    s.db.upsert_task("app-repo-7", "app-repo", Some(7)).unwrap();
    rep.step(&s, &cfg, &tgt).expect("boot report");
    rep.settle(&s, 0, &Ok(Value::Null));
    s.db.set_status("app-repo-7", "running").unwrap();
    let r = rep.step(&s, &cfg, &tgt).expect("start is due");
    assert_eq!(kinds(&r.events), vec![pair("start", "app-repo-7")]);
    rep.settle(
        &s,
        r.events.len(),
        &Ok(json!({"ok": true, "doorbell": true, "hub_version": "0.1.99"})),
    );
    let link = delivery(&cfg, &s.db).unwrap();
    assert_eq!((link.failures, link.pending_events), (0, 1));
    // The next report carries the same event again.
    rep.last_attempt = Some(Instant::now() - Duration::from_secs(60));
    let r = rep.step(&s, &cfg, &tgt).expect("kept event goes again");
    assert_eq!(kinds(&r.events), vec![pair("start", "app-repo-7")]);
    rep.settle(&s, r.events.len(), &Ok(json!({"ok": true})));
    assert_eq!(delivery(&cfg, &s.db).unwrap().pending_events, 0);
}

/// The hub's `intake_paused` is kept by an unkeyed report in the same write
/// as the heartbeat (no read-then-write gap).
#[test]
fn the_db_keeps_the_stored_pause_for_an_unkeyed_heartbeat() {
    let d = tempfile::tempdir().unwrap();
    let hub = shared_with(d.path(), HUB);
    let row = |paused: bool| HubHeartbeat {
        worker: "m1".into(),
        at: crate::db::now_rfc3339(),
        detail: serde_json::to_string(&Beat {
            intake_paused: paused,
            ..Beat::default()
        })
        .unwrap(),
        ..HubHeartbeat::default()
    };
    let stored = || {
        let rows = hub.db.hub_heartbeats().unwrap();
        serde_json::from_str::<Beat>(&rows[0].detail)
            .unwrap()
            .intake_paused
    };
    hub.db
        .hub_record_heartbeat_keeping_pause(&row(true))
        .unwrap();
    assert!(!stored(), "nothing stored yet: unkeyed cannot pause");
    hub.db.hub_record_heartbeat(&row(true)).unwrap();
    assert!(stored());
    hub.db
        .hub_record_heartbeat_keeping_pause(&row(false))
        .unwrap();
    assert!(stored(), "unkeyed cannot resume");
    hub.db.hub_record_heartbeat(&row(false)).unwrap();
    assert!(!stored());
}

/// A keyed grant of the upgrade slot followed by a doorbell answer leaves no
/// slot on the worker: it cannot go on the stale grant.
#[test]
fn a_doorbell_answer_drops_a_stale_upgrade_grant() {
    use crate::follow_hub::{decide, Input, State, Step};
    let d = tempfile::tempdir().unwrap();
    let s = shared_with(d.path(), HUB);
    let cfg = s.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let mut rep = Reporter::default();
    rep.step(&s, &cfg, &tgt).expect("boot report");
    rep.settle(&s, 0, &Ok(Value::Null));
    rep.asked = "0.1.99".into();
    rep.settle(
        &s,
        0,
        &Ok(json!({"ok": true, "hub_version": "0.1.99", "upgrade_slot": true, "upgrade_hold": false})),
    );
    assert_eq!(delivery(&cfg, &s.db).unwrap().upgrade_slot, "0.1.99");
    rep.asked = "0.1.99".into();
    rep.settle(
        &s,
        0,
        &Ok(json!({"ok": true, "doorbell": true, "hub_version": "0.1.99", "upgrade_slot": false, "upgrade_hold": false})),
    );
    let link = delivery(&cfg, &s.db).unwrap();
    assert_eq!(link.upgrade_slot, "", "no stale grant");
    assert_eq!(link.upgrade_hold, Some(false));
    let now = Timestamp::now();
    let (step, _) = decide(
        &Input {
            follow: true,
            remote_hub: true,
            trusted_hub: true,
            own: "0.1.80",
            link: Some(&link),
            busy: None,
            now,
            on_disk: None,
        },
        &State::default(),
    );
    assert!(matches!(step, Step::Ask(_) | Step::Wait(_)), "{step:?}");
    // The kept events are not resent every tick: it backs off.
    assert!(rep.doorbell);
    assert!(
        rep.step(&s, &cfg, &tgt).is_none(),
        "backs off after a doorbell"
    );
}

fn count_lines(text: &str, needle: &str) -> usize {
    text.lines().filter(|l| *l == needle).count()
}

fn wait_tincan_asks(log: &std::path::Path, want: usize) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let got = std::fs::read_to_string(log).unwrap_or_default();
        if count_lines(&got, "ask") >= want
            && count_lines(&got, "ops-bot") >= want
            && count_lines(&got, "---") >= want
        {
            return got;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {want} tincan asks; got:\n{got}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn worker_with_hub_url_skips_tincan_on_finish_and_standalone_still_sends() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    std::fs::create_dir_all(&wd).unwrap();
    let w_bin = wd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);
    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    set_hub_tincan_pings(&w_cfg.state_db, true);
    worker
        .db
        .upsert_task("app-1", "example/app-repo", Some(7))
        .unwrap();
    worker.db.set_status("app-1", "waiting").unwrap();
    let w_task = worker.db.get_task("app-1").unwrap().unwrap();
    let w_card =
        crate::telegram::alert::build_task_alert(&worker, &w_cfg, Event::Finished, "done", &w_task);
    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-1",
        false,
        Some(&w_task),
    );
    crate::notify::emit_alert(
        &w_cfg,
        Event::Finished,
        "finished app-1",
        &w_card,
        false,
        Some(&w_task),
    );

    let sd = d.path().join("standalone");
    std::fs::create_dir_all(&sd).unwrap();
    let s_bin = sd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &s_bin);
    let standalone = shared_with(
        &sd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            s_bin.display()
        ),
    );
    let s_cfg = standalone.config.read().unwrap().clone();
    standalone
        .db
        .upsert_task("app-2", "example/app-repo", Some(8))
        .unwrap();
    standalone.db.set_status("app-2", "waiting").unwrap();
    let s_task = standalone.db.get_task("app-2").unwrap().unwrap();
    crate::notify::emit(
        &s_cfg,
        Event::Finished,
        "finished app-2",
        false,
        Some(&s_task),
    );

    let s_log = std::path::PathBuf::from(format!("{}.log", s_bin.display()));
    let got = wait_tincan_asks(&s_log, 1);
    assert_eq!(count_lines(&got, "ask"), 1, "{got}");
    assert_eq!(count_lines(&got, "ops-bot"), 1, "{got}");
    assert!(got.contains("atr finished app-2"), "{got}");

    let w_log = std::path::PathBuf::from(format!("{}.log", w_bin.display()));
    assert!(
        !w_log.exists(),
        "worker with hub_url must not call tincan: {}",
        std::fs::read_to_string(&w_log).unwrap_or_default()
    );
}

#[test]
fn hub_receive_sends_tincan_for_finish_and_fail_only() {
    let d = tempfile::tempdir().unwrap();
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&hd).unwrap();
    let bin = hd.join("tincan");
    crate::test_exec::copy_exec(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh"),
        &bin,
    );
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            bin.display()
        ),
    );

    // Heartbeat with no events sends nothing.
    let hb = receive(
        &hub,
        Report {
            worker: "m1".into(),
            ..Report::default()
        },
    );
    assert_eq!(hb.code, 200);

    // Queue, start, and shadow events send nothing.
    let ignored = receive(
        &hub,
        Report {
            worker: "m1".into(),
            events: vec![
                TaskEvent {
                    kind: "queue".into(),
                    task: "app-q".into(),
                    status: "queued".into(),
                    repo: "example/app-repo".into(),
                    issue: Some(1),
                    ..TaskEvent::default()
                },
                TaskEvent {
                    kind: "start".into(),
                    task: "app-s".into(),
                    status: "running".into(),
                    repo: "example/app-repo".into(),
                    issue: Some(2),
                    ..TaskEvent::default()
                },
                TaskEvent {
                    kind: "finish".into(),
                    task: "app-shadow".into(),
                    status: "waiting".into(),
                    repo: "example/app-repo".into(),
                    issue: Some(3),
                    shadow: true,
                    tincan_event: "finished".into(),
                    ..TaskEvent::default()
                },
                TaskEvent {
                    kind: "finish".into(),
                    task: "app-unsuppressed".into(),
                    status: "waiting".into(),
                    repo: "example/app-repo".into(),
                    issue: Some(4),
                    ..TaskEvent::default()
                },
            ],
            ..Report::default()
        },
    );
    assert_eq!(ignored.code, 200);

    // One finish and three fail statuses (failed, needs_attention, cancelled).
    let accepted = receive(
        &hub,
        Report {
            worker: "m1".into(),
            events: vec![
                TaskEvent {
                    kind: "finish".into(),
                    task: "app-10".into(),
                    status: "waiting".into(),
                    repo: "example/app-repo".into(),
                    issue: Some(10),
                    tincan_event: "finished".into(),
                    ..TaskEvent::default()
                },
                TaskEvent {
                    kind: "fail".into(),
                    task: "app-11".into(),
                    status: "failed".into(),
                    repo: "example/app-repo".into(),
                    issue: Some(11),
                    tincan_event: "failed".into(),
                    ..TaskEvent::default()
                },
                TaskEvent {
                    kind: "fail".into(),
                    task: "app-12".into(),
                    status: "needs_attention".into(),
                    repo: "example/app-repo".into(),
                    issue: Some(12),
                    tincan_event: "needs_attention".into(),
                    ..TaskEvent::default()
                },
                TaskEvent {
                    kind: "fail".into(),
                    task: "app-13".into(),
                    status: "cancelled".into(),
                    repo: "example/app-repo".into(),
                    issue: Some(13),
                    tincan_event: "cancelled".into(),
                    ..TaskEvent::default()
                },
            ],
            ..Report::default()
        },
    );
    assert_eq!(accepted.code, 200);

    let log = std::path::PathBuf::from(format!("{}.log", bin.display()));
    let got = wait_tincan_asks(&log, 4);
    assert_eq!(count_lines(&got, "ask"), 4, "{got}");
    assert_eq!(count_lines(&got, "ops-bot"), 4, "{got}");
    assert!(got.contains("atr finished app-10"), "{got}");
    assert!(
        got.contains("task=app-10 event=finished worker=m1 status=waiting repo=example/app-repo issue=https://github.com/example/app-repo/issues/10"),
        "{got}"
    );
    assert!(got.contains("atr failed app-11"), "{got}");
    assert!(got.contains("atr needs_attention app-12"), "{got}");
    assert!(got.contains("atr cancelled app-13"), "{got}");
    assert!(!got.contains("app-q"), "{got}");
    assert!(!got.contains("app-s"), "{got}");
    assert!(!got.contains("app-shadow"), "{got}");
    assert!(!got.contains("app-unsuppressed"), "{got}");
    assert!(!got.contains("branch="), "{got}");
    assert!(!got.contains("sha="), "{got}");
    assert!(!got.contains("pr="), "{got}");
}

#[test]
fn hub_receive_sends_nothing_when_tincan_disabled_and_respects_filter() {
    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    // Disabled [notify.tincan] on the hub sends nothing.
    let off_dir = d.path().join("hub-off");
    std::fs::create_dir_all(&off_dir).unwrap();
    let off_bin = off_dir.join("tincan");
    crate::test_exec::copy_exec(&fixture, &off_bin);
    let hub_off = shared_with(
        &off_dir,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = false\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            off_bin.display()
        ),
    );
    let r = receive(
        &hub_off,
        Report {
            worker: "m1".into(),
            events: vec![
                TaskEvent {
                    kind: "finish".into(),
                    task: "app-20".into(),
                    status: "waiting".into(),
                    tincan_event: "finished".into(),
                    ..TaskEvent::default()
                },
                TaskEvent {
                    kind: "fail".into(),
                    task: "app-21".into(),
                    status: "failed".into(),
                    tincan_event: "failed".into(),
                    ..TaskEvent::default()
                },
            ],
            ..Report::default()
        },
    );
    assert_eq!(r.code, 200);
    // It does not take the worker's pings either: the worker keeps them.
    assert_eq!(r.body["tincan_pings"], false);

    // Filtered [notify.tincan] on the hub sends only matching events.
    let flt_dir = d.path().join("hub-filter");
    std::fs::create_dir_all(&flt_dir).unwrap();
    let flt_bin = flt_dir.join("tincan");
    crate::test_exec::copy_exec(&fixture, &flt_bin);
    let hub_flt = shared_with(
        &flt_dir,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\nevents = [\"failed\"]\n",
            flt_bin.display()
        ),
    );
    let r = receive(
        &hub_flt,
        Report {
            worker: "m1".into(),
            events: vec![
                TaskEvent {
                    kind: "finish".into(),
                    task: "app-30".into(),
                    status: "waiting".into(),
                    tincan_event: "finished".into(),
                    ..TaskEvent::default()
                },
                TaskEvent {
                    kind: "fail".into(),
                    task: "app-31".into(),
                    status: "failed".into(),
                    tincan_event: "failed".into(),
                    ..TaskEvent::default()
                },
            ],
            ..Report::default()
        },
    );
    assert_eq!(r.code, 200);
    assert_eq!(r.body["tincan_pings"], true);
    let flt_log = std::path::PathBuf::from(format!("{}.log", flt_bin.display()));
    let got = wait_tincan_asks(&flt_log, 1);
    assert_eq!(count_lines(&got, "ask"), 1, "{got}");
    assert_eq!(count_lines(&got, "ops-bot"), 1, "{got}");
    assert!(got.contains("atr failed app-31"), "{got}");
    assert!(!got.contains("app-30"), "{got}");

    let off_log = std::path::PathBuf::from(format!("{}.log", off_bin.display()));
    assert!(
        !off_log.exists(),
        "disabled tincan must send nothing: {}",
        std::fs::read_to_string(&off_log).unwrap_or_default()
    );
}

#[test]
fn worker_with_hub_url_still_sends_non_hub_events_and_child_tasks() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    std::fs::create_dir_all(&wd).unwrap();
    let bin = wd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &bin);
    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            bin.display()
        ),
    );
    let cfg = worker.config.read().unwrap().clone();
    set_hub_tincan_pings(&cfg.state_db, true);

    // Reportable worker task.
    worker
        .db
        .upsert_task("app-1", "example/app-repo", Some(7))
        .unwrap();
    worker.db.set_status("app-1", "needs_attention").unwrap();
    let task = worker.db.get_task("app-1").unwrap().unwrap();

    // Child task (non-reportable because parent_key is set).
    worker
        .db
        .upsert_task("app-1-child", "example/app-repo", Some(7))
        .unwrap();
    worker.db.set_parent_key("app-1-child", "app-1").unwrap();
    worker.db.set_status("app-1-child", "waiting").unwrap();
    let child = worker.db.get_task("app-1-child").unwrap().unwrap();

    // Non-reportable plan / assistant / TUI tasks also stay local.
    let mut plan = task.clone();
    plan.role = "plan".into();
    assert!(!hub_handles_tincan(&cfg, Event::Finished, Some(&plan)));
    let mut assistant = task.clone();
    assistant.key = "tg123".into();
    assert!(!hub_handles_tincan(&cfg, Event::Finished, Some(&assistant)));
    let mut tui = task.clone();
    tui.key = "cli-1".into();
    assert!(!hub_handles_tincan(&cfg, Event::Finished, Some(&tui)));
    // Reportable task finish/fail/needs_attention/cancelled are hub-handled.
    assert!(hub_handles_tincan(&cfg, Event::Finished, Some(&task)));
    assert!(hub_handles_tincan(&cfg, Event::Failed, Some(&task)));
    assert!(hub_handles_tincan(&cfg, Event::NeedsAttention, Some(&task)));
    assert!(hub_handles_tincan(&cfg, Event::Cancelled, Some(&task)));

    // 1. Stall on reportable task.
    let stall_card =
        crate::telegram::alert::build_task_alert(&worker, &cfg, Event::Stalled, "stalled", &task);
    emit_task_alert(&worker, &cfg, Event::Stalled, "stalled", &stall_card, &task);

    // 2. Cap park on reportable task (status = needs_attention, event = CapReached).
    let cap_body = "run wall-clock cap exceeded after 10m (retries 2/2); parked";
    let cap_card =
        crate::telegram::alert::build_task_alert(&worker, &cfg, Event::CapReached, cap_body, &task);
    emit_task_alert(&worker, &cfg, Event::CapReached, cap_body, &cap_card, &task);

    // 3. Held on reportable task.
    crate::notify::emit(&cfg, Event::Held, "held app-1", false, Some(&task));

    // 4. Waiting for input on reportable task.
    crate::notify::emit(
        &cfg,
        Event::WaitingForInput,
        "waiting for input app-1",
        false,
        Some(&task),
    );

    // 5 & 6. Upgrade done and upgrade failed (no task).
    crate::notify::emit(&cfg, Event::UpgradeDone, "upgraded to v0.2.0", false, None);
    crate::notify::emit(&cfg, Event::UpgradeFailed, "upgrade failed", false, None);

    // 7 & 8. Child task finish and fail.
    let child_card = crate::telegram::alert::build_task_alert(
        &worker,
        &cfg,
        Event::Finished,
        "child done",
        &child,
    );
    emit_task_alert(
        &worker,
        &cfg,
        Event::Finished,
        "child done",
        &child_card,
        &child,
    );
    crate::notify::emit(&cfg, Event::Failed, "child failed", false, Some(&child));

    // Reportable task finish must still be skipped on the worker.
    crate::notify::emit(&cfg, Event::Finished, "finished app-1", false, Some(&task));

    let log = std::path::PathBuf::from(format!("{}.log", bin.display()));
    let got = wait_tincan_asks(&log, 8);
    assert_eq!(count_lines(&got, "ask"), 8, "{got}");
    assert!(got.contains("atr stalled app-1"), "{got}");
    assert!(got.contains("atr cap_reached app-1"), "{got}");
    assert!(got.contains(cap_body), "{got}");
    assert!(got.contains("atr held app-1"), "{got}");
    assert!(got.contains("atr waiting_for_input app-1"), "{got}");
    assert!(got.contains("atr upgrade_done -"), "{got}");
    assert!(got.contains("atr upgrade_failed -"), "{got}");
    assert!(got.contains("atr finished app-1-child"), "{got}");
    assert!(got.contains("atr failed app-1-child"), "{got}");
    assert!(!got.contains("atr finished app-1\n"), "{got}");
}

#[test]
fn hub_receive_dedupes_retried_report_tincan_pings() {
    let d = tempfile::tempdir().unwrap();
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&hd).unwrap();
    let bin = hd.join("tincan");
    crate::test_exec::copy_exec(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh"),
        &bin,
    );
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            bin.display()
        ),
    );

    let batch = Report {
        worker: "m1".into(),
        events: vec![
            TaskEvent {
                kind: "finish".into(),
                task: "app-40".into(),
                status: "waiting".into(),
                repo: "example/app-repo".into(),
                issue: Some(40),
                at: "2026-12-20T12:00:00Z".into(),
                tincan_event: "finished".into(),
                ..TaskEvent::default()
            },
            TaskEvent {
                kind: "fail".into(),
                task: "app-41".into(),
                status: "failed".into(),
                repo: "example/app-repo".into(),
                issue: Some(41),
                at: "2026-12-20T12:00:01Z".into(),
                tincan_event: "failed".into(),
                ..TaskEvent::default()
            },
        ],
        ..Report::default()
    };

    // First receive sends both pings.
    assert_eq!(receive(&hub, batch.clone()).code, 200);
    // Retried receive of the exact same events sends nothing.
    assert_eq!(receive(&hub, batch).code, 200);

    // A later run of app-40 with a new timestamp sends one new ping (3 total).
    let newer = Report {
        worker: "m1".into(),
        events: vec![TaskEvent {
            kind: "finish".into(),
            task: "app-40".into(),
            status: "waiting".into(),
            repo: "example/app-repo".into(),
            issue: Some(40),
            at: "2026-12-20T12:05:00Z".into(),
            tincan_event: "finished".into(),
            ..TaskEvent::default()
        }],
        ..Report::default()
    };
    assert_eq!(receive(&hub, newer).code, 200);

    let log = std::path::PathBuf::from(format!("{}.log", bin.display()));
    let got = wait_tincan_asks(&log, 3);
    assert_eq!(count_lines(&got, "ask"), 3, "{got}");
    assert_eq!(count_lines(&got, "ops-bot"), 3, "{got}");
    assert_eq!(
        got.matches("atr finished app-40").count(),
        2,
        "first + newer run only:\n{got}"
    );
    assert_eq!(
        got.matches("atr failed app-41").count(),
        1,
        "retried fail must not ask twice:\n{got}"
    );
}

#[test]
fn cancelled_run_worker_skips_and_hub_pings_cancelled_from_outcome() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&wd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let w_bin = wd.join("tincan");
    let h_bin = hd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);
    crate::test_exec::copy_exec(&fixture, &h_bin);

    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    let tgt = target(&w_cfg).unwrap();
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            h_bin.display()
        ),
    );

    worker
        .db
        .upsert_task("app-50", "example/app-repo", Some(50))
        .unwrap();
    worker.db.set_status("app-50", "running").unwrap();
    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &w_cfg, &tgt).expect("boot report");
    assert!(boot.boot);
    let boot_reply = receive(&hub, boot);
    assert_eq!(boot_reply.code, 200);
    rep.settle(&worker, 0, &Ok(boot_reply.body));

    // Match scheduler/execute.rs: a cancelled run stores status `failed` with
    // run outcome `cancelled` and emits `Event::Cancelled`.
    let run_id = worker.db.start_run("app-50", "claude", "").unwrap();
    worker
        .db
        .finish_run(run_id, "cancelled", Some(130))
        .unwrap();
    worker.db.set_status("app-50", "failed").unwrap();
    let task = worker.db.get_task("app-50").unwrap().unwrap();
    assert!(hub_handles_tincan(&w_cfg, Event::Cancelled, Some(&task)));
    crate::notify::emit(
        &w_cfg,
        Event::Cancelled,
        "cancelled app-50",
        false,
        Some(&task),
    );

    let report = rep
        .step(&worker, &w_cfg, &tgt)
        .expect("cancelled report due");
    assert_eq!(report.events.len(), 1);
    assert_eq!(report.events[0].kind, "fail");
    assert_eq!(report.events[0].status, "failed");
    assert_eq!(report.events[0].outcome, "cancelled");
    assert_eq!(report.events[0].tincan_event, "cancelled");

    assert_eq!(receive(&hub, report).code, 200);

    let h_log = std::path::PathBuf::from(format!("{}.log", h_bin.display()));
    let got = wait_tincan_asks(&h_log, 1);
    assert_eq!(count_lines(&got, "ask"), 1, "{got}");
    assert!(got.contains("atr cancelled app-50"), "{got}");
    assert!(!got.contains("atr failed app-50"), "{got}");

    let w_log = std::path::PathBuf::from(format!("{}.log", w_bin.display()));
    assert!(
        !w_log.exists(),
        "worker must skip local tincan for cancelled reportable task: {}",
        std::fs::read_to_string(&w_log).unwrap_or_default()
    );
}

#[test]
fn cap_park_and_compare_win_ping_locally_once_and_hub_skips_duplicate() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&wd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let w_bin = wd.join("tincan");
    let h_bin = hd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);
    crate::test_exec::copy_exec(&fixture, &h_bin);

    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             events = [\"cap_reached\", \"compare\", \"finished\", \"needs_attention\"]\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    let tgt = target(&w_cfg).unwrap();
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            h_bin.display()
        ),
    );

    worker
        .db
        .upsert_task("app-60", "example/app-repo", Some(60))
        .unwrap();
    worker.db.set_status("app-60", "running").unwrap();
    worker
        .db
        .upsert_task("app-61", "example/app-repo", Some(61))
        .unwrap();
    worker.db.set_task_role("app-61", "compare").unwrap();
    worker.db.set_status("app-61", "waiting").unwrap();

    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &w_cfg, &tgt).expect("boot report");
    assert!(boot.boot);
    let boot_reply = receive(&hub, boot);
    assert_eq!(boot_reply.code, 200);
    rep.settle(&worker, 0, &Ok(boot_reply.body));

    // 1. Cap park: status becomes `needs_attention` with cap_exhausted result text
    //    and worker emits `Event::CapReached`.
    let cap_msg = "run wall-clock cap exceeded after 10m (retries 2/2); parked";
    worker
        .db
        .set_task_result("app-60", cap_msg, "", None)
        .unwrap();
    worker.db.set_status("app-60", "needs_attention").unwrap();
    let t60 = worker.db.get_task("app-60").unwrap().unwrap();
    let c60 =
        crate::telegram::alert::build_task_alert(&worker, &w_cfg, Event::CapReached, cap_msg, &t60);
    emit_task_alert(&worker, &w_cfg, Event::CapReached, cap_msg, &c60, &t60);

    // 2. Compare win: parent promoted to `worker` + `waiting` with compare_decision
    //    (and no run of its own) and worker emits `Event::Compare`.
    worker.db.set_task_role("app-61", "worker").unwrap();
    worker
        .db
        .set_compare_decision("app-61", r#"{"winner":"app-61-a","reason":"cleaner"}"#)
        .unwrap();
    worker.db.set_status("app-61", "waiting").unwrap();
    let t61 = worker.db.get_task("app-61").unwrap().unwrap();
    crate::notify::emit(
        &w_cfg,
        Event::Compare,
        "compare app-61: app-61-a won",
        false,
        Some(&t61),
    );

    let report = rep
        .step(&worker, &w_cfg, &tgt)
        .expect("cap park + compare win report due");
    assert_eq!(report.events.len(), 2, "{:?}", report.events);
    assert!(
        report.events.iter().all(|e| e.tincan_event.is_empty()),
        "both local-pinged transitions must leave tincan_event empty: {:?}",
        report.events
    );
    assert_eq!(receive(&hub, report).code, 200);

    // Send one normal finish as a synchronization barrier on the hub tincan log.
    let barrier = Report {
        worker: "m1".into(),
        events: vec![TaskEvent {
            kind: "finish".into(),
            task: "app-62".into(),
            status: "waiting".into(),
            repo: "example/app-repo".into(),
            issue: Some(62),
            at: "2026-12-20T12:10:00Z".into(),
            tincan_event: "finished".into(),
            ..TaskEvent::default()
        }],
        ..Report::default()
    };
    assert_eq!(receive(&hub, barrier).code, 200);

    // Worker sent exactly one ask for each local event.
    let w_log = std::path::PathBuf::from(format!("{}.log", w_bin.display()));
    let w_got = wait_tincan_asks(&w_log, 2);
    assert_eq!(count_lines(&w_got, "ask"), 2, "{w_got}");
    assert!(w_got.contains("atr cap_reached app-60"), "{w_got}");
    assert!(w_got.contains("atr compare app-61"), "{w_got}");

    // Hub sent only the barrier event and skipped both local-pinged transitions.
    let h_log = std::path::PathBuf::from(format!("{}.log", h_bin.display()));
    let h_got = wait_tincan_asks(&h_log, 1);
    assert_eq!(count_lines(&h_got, "ask"), 1, "{h_got}");
    assert!(h_got.contains("atr finished app-62"), "{h_got}");
    assert!(!h_got.contains("app-60"), "{h_got}");
    assert!(!h_got.contains("app-61"), "{h_got}");
}

#[test]
fn interrupt_and_empty_inbox_to_waiting_send_no_tincan_while_real_events_do() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&wd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let w_bin = wd.join("tincan");
    let h_bin = hd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);
    crate::test_exec::copy_exec(&fixture, &h_bin);

    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    let tgt = target(&w_cfg).unwrap();
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            h_bin.display()
        ),
    );

    // Baseline tasks:
    // - app-70: interrupted with no pending messages -> parks `waiting` without notify_run
    // - app-71: claimed with empty inbox -> returns to `waiting` without notify_run
    // - app-72..75: real Finished, Failed, NeedsAttention, Cancelled via worker notify
    for (key, status) in [
        ("app-70", "running"),
        ("app-71", "queued"),
        ("app-72", "running"),
        ("app-73", "running"),
        ("app-74", "running"),
        ("app-75", "running"),
    ] {
        worker
            .db
            .upsert_task(key, "example/app-repo", None)
            .unwrap();
        worker.db.set_status(key, status).unwrap();
    }

    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &w_cfg, &tgt).expect("boot report");
    assert!(boot.boot);
    let boot_reply = receive(&hub, boot);
    assert_eq!(boot_reply.code, 200);
    rep.settle(&worker, 0, &Ok(boot_reply.body));

    // 1. Interrupt with no pending messages: last_run = "interrupted", status = "waiting", NO notify_run.
    let r70 = worker.db.start_run("app-70", "claude", "").unwrap();
    worker.db.finish_run(r70, "interrupted", Some(130)).unwrap();
    worker.db.set_status("app-70", "waiting").unwrap();

    // 2. Empty-inbox claim: queued -> waiting with NO notify_run.
    worker.db.set_status("app-71", "waiting").unwrap();

    // 3..6. Real Finished, Failed, NeedsAttention, Cancelled on reportable tasks.
    let r72 = worker.db.start_run("app-72", "claude", "").unwrap();
    worker.db.finish_run(r72, "success", Some(0)).unwrap();
    worker.db.set_status("app-72", "waiting").unwrap();
    let t72 = worker.db.get_task("app-72").unwrap().unwrap();
    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-72",
        false,
        Some(&t72),
    );

    let r73 = worker.db.start_run("app-73", "claude", "").unwrap();
    worker.db.finish_run(r73, "error", Some(1)).unwrap();
    worker.db.set_status("app-73", "failed").unwrap();
    let t73 = worker.db.get_task("app-73").unwrap().unwrap();
    crate::notify::emit(&w_cfg, Event::Failed, "failed app-73", false, Some(&t73));

    worker.db.set_status("app-74", "needs_attention").unwrap();
    let t74 = worker.db.get_task("app-74").unwrap().unwrap();
    let c74 = crate::telegram::alert::build_task_alert(
        &worker,
        &w_cfg,
        Event::NeedsAttention,
        "needs attention",
        &t74,
    );
    emit_task_alert(
        &worker,
        &w_cfg,
        Event::NeedsAttention,
        "needs attention",
        &c74,
        &t74,
    );

    let r75 = worker.db.start_run("app-75", "claude", "").unwrap();
    worker.db.finish_run(r75, "cancelled", Some(130)).unwrap();
    worker.db.set_status("app-75", "failed").unwrap();
    let t75 = worker.db.get_task("app-75").unwrap().unwrap();
    crate::notify::emit(
        &w_cfg,
        Event::Cancelled,
        "cancelled app-75",
        false,
        Some(&t75),
    );

    let report = rep.step(&worker, &w_cfg, &tgt).expect("report due");
    assert_eq!(report.events.len(), 6, "{:?}", report.events);
    let by_task = |k: &str| report.events.iter().find(|e| e.task == k).unwrap();
    assert_eq!(by_task("app-70").kind, "fail");
    assert_eq!(by_task("app-70").status, "waiting");
    assert!(by_task("app-70").tincan_event.is_empty());
    assert_eq!(by_task("app-71").kind, "finish");
    assert_eq!(by_task("app-71").status, "waiting");
    assert!(by_task("app-71").tincan_event.is_empty());
    assert_eq!(by_task("app-72").tincan_event, "finished");
    assert_eq!(by_task("app-73").tincan_event, "failed");
    assert_eq!(by_task("app-74").tincan_event, "needs_attention");
    assert_eq!(by_task("app-75").tincan_event, "cancelled");

    assert_eq!(receive(&hub, report).code, 200);

    let h_log = std::path::PathBuf::from(format!("{}.log", h_bin.display()));
    let h_got = wait_tincan_asks(&h_log, 4);
    assert_eq!(count_lines(&h_got, "ask"), 4, "{h_got}");
    assert!(h_got.contains("atr finished app-72"), "{h_got}");
    assert!(h_got.contains("atr failed app-73"), "{h_got}");
    assert!(h_got.contains("atr needs_attention app-74"), "{h_got}");
    assert!(h_got.contains("atr cancelled app-75"), "{h_got}");
    assert!(!h_got.contains("app-70"), "{h_got}");
    assert!(!h_got.contains("app-71"), "{h_got}");

    let w_log = std::path::PathBuf::from(format!("{}.log", w_bin.display()));
    assert!(
        !w_log.exists(),
        "worker must not send local tincan for suppressed events: {}",
        std::fs::read_to_string(&w_log).unwrap_or_default()
    );
}

#[test]
fn finish_waiting_finalize_overlap_and_queued_followup_ping_once_without_mislabel() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&wd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let w_bin = wd.join("tincan");
    let h_bin = hd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);
    crate::test_exec::copy_exec(&fixture, &h_bin);

    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    let tgt = target(&w_cfg).unwrap();
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            h_bin.display()
        ),
    );

    worker
        .db
        .upsert_task("app-80", "example/app-repo", Some(80))
        .unwrap();
    worker.db.set_status("app-80", "running").unwrap();
    worker
        .db
        .upsert_task("app-81", "example/app-repo", Some(81))
        .unwrap();
    worker.db.set_status("app-81", "running").unwrap();

    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &w_cfg, &tgt).expect("boot report");
    assert!(boot.boot);
    let boot_reply = receive(&hub, boot);
    assert_eq!(boot_reply.code, 200);
    rep.settle(&worker, 0, &Ok(boot_reply.body));

    // Case 1: `finish_waiting` sets `waiting`, then `Reporter::step` runs during
    // `output::finalize` before `notify_run_key(Finished)`.
    let r80 = worker.db.start_run("app-80", "claude", "").unwrap();
    worker.db.finish_run(r80, "success", Some(0)).unwrap();
    worker.db.set_status("app-80", "waiting").unwrap();

    let overlap = rep.step(&worker, &w_cfg, &tgt).expect("overlap report");
    assert_eq!(overlap.events.len(), 1);
    assert_eq!(overlap.events[0].task, "app-80");
    assert_eq!(overlap.events[0].kind, "finish");
    assert!(overlap.events[0].tincan_event.is_empty());
    let overlap_reply = receive(&hub, overlap);
    assert_eq!(overlap_reply.code, 200);
    rep.settle(&worker, 1, &Ok(overlap_reply.body));

    // Now `finalize` completes and `notify_run_key(Finished)` runs.
    let t80 = worker.db.get_task("app-80").unwrap().unwrap();
    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-80",
        false,
        Some(&t80),
    );
    let after_finalize = rep
        .step(&worker, &w_cfg, &tgt)
        .expect("suppressed finished must still be reported");
    assert_eq!(after_finalize.events.len(), 1);
    assert_eq!(after_finalize.events[0].task, "app-80");
    assert_eq!(after_finalize.events[0].kind, "finish");
    assert_eq!(after_finalize.events[0].tincan_event, "finished");
    assert!(after_finalize.events[0].tincan_only);
    let after_reply = receive(&hub, after_finalize);
    assert_eq!(after_reply.code, 200);
    rep.settle(&worker, 1, &Ok(after_reply.body));

    // A later silent interrupt to `waiting` on app-80 must NOT inherit a label.
    let r80b = worker.db.start_run("app-80", "claude", "").unwrap();
    worker
        .db
        .finish_run(r80b, "interrupted", Some(130))
        .unwrap();
    worker.db.set_status("app-80", "waiting").unwrap();
    let silent = rep.step(&worker, &w_cfg, &tgt).expect("interrupt report");
    assert_eq!(silent.events[0].task, "app-80");
    assert!(silent.events[0].tincan_event.is_empty());
    let silent_reply = receive(&hub, silent);
    assert_eq!(silent_reply.code, 200);
    rep.settle(&worker, 1, &Ok(silent_reply.body));

    // Case 2: `finish_waiting` sees a pending follow-up and sets `queued`,
    // then calls `notify_run_key(Finished)`. Live status is non-terminal
    // (`queued`), so the worker sends locally and nothing is stranded.
    let r81 = worker.db.start_run("app-81", "claude", "").unwrap();
    worker.db.finish_run(r81, "success", Some(0)).unwrap();
    worker.db.set_status("app-81", "queued").unwrap();
    let t81 = worker.db.get_task("app-81").unwrap().unwrap();
    assert!(!hub_handles_tincan(&w_cfg, Event::Finished, Some(&t81)));
    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-81",
        false,
        Some(&t81),
    );
    let queued_rep = rep.step(&worker, &w_cfg, &tgt).expect("queue report");
    assert_eq!(queued_rep.events[0].task, "app-81");
    assert_eq!(queued_rep.events[0].kind, "queue");
    assert!(queued_rep.events[0].tincan_event.is_empty());
    let queued_reply = receive(&hub, queued_rep);
    assert_eq!(queued_reply.code, 200);
    rep.settle(&worker, 1, &Ok(queued_reply.body));

    // A later empty-inbox return to `waiting` on app-81 must NOT ping either.
    worker.db.set_status("app-81", "waiting").unwrap();
    let empty_rep = rep
        .step(&worker, &w_cfg, &tgt)
        .expect("empty inbox waiting report");
    assert_eq!(empty_rep.events[0].task, "app-81");
    assert_eq!(empty_rep.events[0].kind, "finish");
    assert!(empty_rep.events[0].tincan_event.is_empty());
    let empty_reply = receive(&hub, empty_rep);
    assert_eq!(empty_reply.code, 200);
    rep.settle(&worker, 1, &Ok(empty_reply.body));

    // Barrier event on the hub to ensure all hub tincan worker jobs flushed.
    let barrier = Report {
        worker: "m1".into(),
        events: vec![TaskEvent {
            kind: "finish".into(),
            task: "app-82".into(),
            status: "waiting".into(),
            repo: "example/app-repo".into(),
            issue: Some(82),
            at: "2026-12-20T12:20:00Z".into(),
            tincan_event: "finished".into(),
            ..TaskEvent::default()
        }],
        ..Report::default()
    };
    assert_eq!(receive(&hub, barrier).code, 200);

    // Hub sent exactly one `finished` for app-80 plus the barrier app-82 (and none for app-81).
    let h_log = std::path::PathBuf::from(format!("{}.log", h_bin.display()));
    let h_got = wait_tincan_asks(&h_log, 2);
    assert_eq!(count_lines(&h_got, "ask"), 2, "{h_got}");
    assert_eq!(h_got.matches("atr finished app-80").count(), 1, "{h_got}");
    assert!(h_got.contains("atr finished app-82"), "{h_got}");
    assert!(!h_got.contains("app-81"), "{h_got}");

    // Worker sent exactly one `finished` for app-81 (and none for app-80).
    let w_log = std::path::PathBuf::from(format!("{}.log", w_bin.display()));
    let w_got = wait_tincan_asks(&w_log, 1);
    assert_eq!(count_lines(&w_got, "ask"), 1, "{w_got}");
    assert!(w_got.contains("atr finished app-81"), "{w_got}");
    assert!(!w_got.contains("app-80"), "{w_got}");
}

#[test]
fn older_hub_without_tincan_pings_flag_keeps_local_worker_pings() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    std::fs::create_dir_all(&wd).unwrap();
    let w_bin = wd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);

    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    let tgt = target(&w_cfg).unwrap();

    worker
        .db
        .upsert_task("app-old", "example/app-repo", Some(1))
        .unwrap();
    worker.db.set_status("app-old", "waiting").unwrap();
    let task = worker.db.get_task("app-old").unwrap().unwrap();

    // Before any hub reply, or after an older hub reply without `tincan_pings`,
    // the worker keeps sending `[notify.tincan]` locally.
    assert!(!hub_handles_tincan(&w_cfg, Event::Finished, Some(&task)));
    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &w_cfg, &tgt).expect("boot report");
    assert!(boot.boot);
    rep.settle(&worker, 0, &Ok(serde_json::json!({"ok": true})));
    assert!(!hub_handles_tincan(&w_cfg, Event::Finished, Some(&task)));

    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-old",
        false,
        Some(&task),
    );
    let w_log = std::path::PathBuf::from(format!("{}.log", w_bin.display()));
    let got = wait_tincan_asks(&w_log, 1);
    assert_eq!(count_lines(&got, "ask"), 1, "{got}");
    assert!(got.contains("atr finished app-old"), "{got}");
}

/// #555: a plain-http reply from another host may have been changed on the
/// way, so its `tincan_pings: true` does not stop the worker's own
/// lifecycle pings, nor does a flag stored from an earlier trusted link.
#[test]
fn untrusted_plain_http_reply_with_tincan_pings_keeps_local_worker_ping() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    std::fs::create_dir_all(&wd).unwrap();
    let w_bin = wd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);

    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://hub-a.example:7421\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    assert!(!hub_trusted(&w_cfg));
    let tgt = target(&w_cfg).unwrap();

    worker
        .db
        .upsert_task("app-plain", "example/app-repo", Some(1))
        .unwrap();
    worker.db.set_status("app-plain", "waiting").unwrap();
    let task = worker.db.get_task("app-plain").unwrap().unwrap();

    // A stored `1` from an earlier trusted link is not seeded on this one.
    worker.db.meta_set(META_TINCAN_PINGS, "1").unwrap();
    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &w_cfg, &tgt).expect("boot report");
    assert!(boot.boot);
    assert!(!hub_handles_tincan(&w_cfg, Event::Finished, Some(&task)));

    rep.settle(
        &worker,
        0,
        &Ok(serde_json::json!({"ok": true, "tincan_pings": true})),
    );
    assert!(!hub_handles_tincan(&w_cfg, Event::Finished, Some(&task)));
    assert_eq!(
        worker.db.meta_get(META_TINCAN_PINGS).unwrap().as_deref(),
        Some("0")
    );

    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-plain",
        false,
        Some(&task),
    );
    let w_log = std::path::PathBuf::from(format!("{}.log", w_bin.display()));
    let got = wait_tincan_asks(&w_log, 1);
    assert_eq!(count_lines(&got, "ask"), 1, "{got}");
    assert!(got.contains("atr finished app-plain"), "{got}");
}

/// A hub with `[notify.tincan]` off sends no lifecycle pings, so it answers
/// `tincan_pings: false` and the worker keeps sending its own.
#[test]
fn hub_with_tincan_disabled_leaves_finished_ping_on_worker() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&wd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let w_bin = wd.join("tincan");
    let h_bin = hd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);
    crate::test_exec::copy_exec(&fixture, &h_bin);

    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    assert!(hub_trusted(&w_cfg));
    let tgt = target(&w_cfg).unwrap();
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = false\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            h_bin.display()
        ),
    );

    worker
        .db
        .upsert_task("app-off", "example/app-repo", Some(1))
        .unwrap();
    worker.db.set_status("app-off", "running").unwrap();

    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &w_cfg, &tgt).expect("boot report");
    let boot_reply = receive_keyed(&hub, boot, true);
    assert_eq!(boot_reply.code, 200);
    assert_eq!(boot_reply.body["tincan_pings"], false);
    rep.settle(&worker, 0, &Ok(boot_reply.body));

    // The task finishes; the report carries the finish to the hub.
    let run = worker.db.start_run("app-off", "claude", "").unwrap();
    worker.db.finish_run(run, "success", Some(0)).unwrap();
    worker.db.set_status("app-off", "waiting").unwrap();
    let task = worker.db.get_task("app-off").unwrap().unwrap();
    assert!(task_reportable(&task));
    let fin = rep.step(&worker, &w_cfg, &tgt).expect("finish report");
    let sent = fin.events.len();
    assert!(sent > 0);
    let fin_reply = receive_keyed(&hub, fin, true);
    assert_eq!(fin_reply.code, 200);
    assert_eq!(fin_reply.body["tincan_pings"], false);
    rep.settle(&worker, sent, &Ok(fin_reply.body));
    assert!(!hub_handles_tincan(&w_cfg, Event::Finished, Some(&task)));
    assert_eq!(
        worker.db.meta_get(META_TINCAN_PINGS).unwrap().as_deref(),
        Some("0")
    );

    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-off",
        false,
        Some(&task),
    );
    let w_log = std::path::PathBuf::from(format!("{}.log", w_bin.display()));
    let got = wait_tincan_asks(&w_log, 1);
    assert_eq!(count_lines(&got, "ask"), 1, "{got}");
    assert!(got.contains("atr finished app-off"), "{got}");
    let h_log = std::path::PathBuf::from(format!("{}.log", h_bin.display()));
    assert!(
        !h_log.exists(),
        "a hub with tincan off sends nothing: {}",
        std::fs::read_to_string(&h_log).unwrap_or_default()
    );
}

#[test]
fn deferred_finished_with_same_tick_interrupt_or_queue_keeps_diff_unlabeled_and_watch_clock() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&wd).unwrap();
    std::fs::create_dir_all(&hd).unwrap();
    let w_bin = wd.join("tincan");
    let h_bin = hd.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);
    crate::test_exec::copy_exec(&fixture, &h_bin);

    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    let tgt = target(&w_cfg).unwrap();
    const TG_ENV: &str = "ATR_TEST_HUB_TINCAN_TG_TOKEN";
    std::env::set_var(TG_ENV, "tok");
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [telegram]\nenabled = true\nbot_token_env = \"{TG_ENV}\"\nallowed_chat_ids = [42]\n\
             [telegram.watch]\nenabled = true\n",
            h_bin.display()
        ),
    );
    let _ = hub.role.set(crate::app::Role::Hub);

    worker
        .db
        .upsert_task("app-90", "example/app-repo", Some(90))
        .unwrap();
    worker.db.set_status("app-90", "running").unwrap();
    worker
        .db
        .upsert_task("app-91", "example/app-repo", Some(91))
        .unwrap();
    worker.db.set_status("app-91", "running").unwrap();

    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &w_cfg, &tgt).expect("boot report");
    let boot_reply = receive_keyed(&hub, boot, true);
    assert_eq!(boot_reply.code, 200);
    rep.settle(&worker, 0, &Ok(boot_reply.body));

    // Both tasks set `waiting` during `output::finalize`, and tick 1 reports them unlabeled.
    let r90 = worker.db.start_run("app-90", "claude", "").unwrap();
    worker.db.finish_run(r90, "success", Some(0)).unwrap();
    worker.db.set_status("app-90", "waiting").unwrap();
    let r91 = worker.db.start_run("app-91", "claude", "").unwrap();
    worker.db.finish_run(r91, "success", Some(0)).unwrap();
    worker.db.set_status("app-91", "waiting").unwrap();
    let overlap = rep.step(&worker, &w_cfg, &tgt).expect("overlap report");
    let overlap_reply = receive_keyed(&hub, overlap, true);
    assert_eq!(overlap_reply.code, 200);
    rep.settle(&worker, 2, &Ok(overlap_reply.body));

    // Both `finalize` calls end and defer `Event::Finished`.
    let t90 = worker.db.get_task("app-90").unwrap().unwrap();
    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-90",
        false,
        Some(&t90),
    );
    let t91 = worker.db.get_task("app-91").unwrap().unwrap();
    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-91",
        false,
        Some(&t91),
    );

    // Before the next reporter tick:
    // - app-90 gets a silent interrupt (`kind=fail`, `status=waiting`)
    // - app-91 gets a follow-up `queue` (`kind=queue`, `status=queued`)
    let r90b = worker.db.start_run("app-90", "claude", "").unwrap();
    worker
        .db
        .finish_run(r90b, "interrupted", Some(130))
        .unwrap();
    worker.db.set_status("app-90", "waiting").unwrap();
    worker.db.set_status("app-91", "queued").unwrap();

    let next = rep.step(&worker, &w_cfg, &tgt).expect("next report");
    // Expect 4 events: unlabeled interrupt diff + unlabeled queue diff + 2 `tincan_only` finished extras.
    assert_eq!(next.events.len(), 4, "{:?}", next.events);
    let diff_90 = next
        .events
        .iter()
        .find(|e| e.task == "app-90" && !e.tincan_only)
        .unwrap();
    assert_eq!(diff_90.kind, "fail");
    assert_eq!(diff_90.status, "waiting");
    assert!(diff_90.tincan_event.is_empty());

    let diff_91 = next
        .events
        .iter()
        .find(|e| e.task == "app-91" && !e.tincan_only)
        .unwrap();
    assert_eq!(diff_91.kind, "queue");
    assert!(diff_91.tincan_event.is_empty());

    let extras: Vec<&TaskEvent> = next.events.iter().filter(|e| e.tincan_only).collect();
    assert_eq!(extras.len(), 2, "{:?}", next.events);
    assert!(extras.iter().all(|e| e.tincan_event == "finished"));

    let next_reply = receive_keyed(&hub, next, true);
    assert_eq!(next_reply.code, 200);
    rep.settle(&worker, 4, &Ok(next_reply.body));

    // Watch stuck clock for app-91 must still be set (not cleared by the `tincan_only` finished extra).
    assert!(
        hub.db
            .meta_get("hub_watch.since.m1/app-91")
            .unwrap()
            .is_some(),
        "tincan_only finished extra must not clear the watch stuck clock set by queue"
    );

    // Hub sent exactly two `finished` asks (app-90 and app-91) and no `failed` ask for the interrupt.
    let h_log = std::path::PathBuf::from(format!("{}.log", h_bin.display()));
    let h_got = wait_tincan_asks(&h_log, 2);
    assert_eq!(count_lines(&h_got, "ask"), 2, "{h_got}");
    assert!(h_got.contains("atr finished app-90"), "{h_got}");
    assert!(h_got.contains("atr finished app-91"), "{h_got}");
    assert!(!h_got.contains("atr failed app-90"), "{h_got}");
}

#[test]
fn hub_tincan_routes_by_task_label_and_leaves_no_marker_when_no_agent() {
    use crate::notify::Event;

    let d = tempfile::tempdir().unwrap();
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");

    let wd = d.path().join("worker");
    let hd1 = d.path().join("hub-with-default");
    let hd2 = d.path().join("hub-empty-default");
    std::fs::create_dir_all(&wd).unwrap();
    std::fs::create_dir_all(&hd1).unwrap();
    std::fs::create_dir_all(&hd2).unwrap();
    let w_bin = wd.join("tincan");
    let h1_bin = hd1.join("tincan");
    let h2_bin = hd2.join("tincan");
    crate::test_exec::copy_exec(&fixture, &w_bin);
    crate::test_exec::copy_exec(&fixture, &h1_bin);
    crate::test_exec::copy_exec(&fixture, &h2_bin);

    let worker = shared_with(
        &wd,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            w_bin.display()
        ),
    );
    let w_cfg = worker.config.read().unwrap().clone();
    let tgt = target(&w_cfg).unwrap();

    // Hub 1: default_agent = "ops-bot", label "team-a" overrides to "label-bot".
    let hub1 = shared_with(
        &hd1,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [labels.team-a]\nnotify_agent = \"label-bot\"\n",
            h1_bin.display()
        ),
    );
    // Hub 2: default_agent is empty, only label "team-a" has notify_agent = "label-bot".
    let hub2 = shared_with(
        &hd2,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"\"\n\
             [labels.team-a]\nnotify_agent = \"label-bot\"\n",
            h2_bin.display()
        ),
    );

    worker
        .db
        .upsert_task("app-lbl", "example/app-repo", Some(100))
        .unwrap();
    worker.db.set_task_labels("app-lbl", "team-a").unwrap();
    worker.db.set_status("app-lbl", "running").unwrap();
    worker
        .db
        .upsert_task("app-unlbl", "example/app-repo", Some(101))
        .unwrap();
    worker.db.set_status("app-unlbl", "running").unwrap();

    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &w_cfg, &tgt).expect("boot report");
    let boot_reply = receive(&hub1, boot);
    assert_eq!(boot_reply.code, 200);
    rep.settle(&worker, 0, &Ok(boot_reply.body));

    // Finish both tasks via worker notify -> deferred to hub with labels carried.
    worker.db.set_status("app-lbl", "waiting").unwrap();
    let t_lbl = worker.db.get_task("app-lbl").unwrap().unwrap();
    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-lbl",
        false,
        Some(&t_lbl),
    );
    worker.db.set_status("app-unlbl", "waiting").unwrap();
    let t_unlbl = worker.db.get_task("app-unlbl").unwrap().unwrap();
    crate::notify::emit(
        &w_cfg,
        Event::Finished,
        "finished app-unlbl",
        false,
        Some(&t_unlbl),
    );

    let report = rep.step(&worker, &w_cfg, &tgt).expect("finish report");
    assert_eq!(report.events.len(), 2);
    let ev_lbl = report.events.iter().find(|e| e.task == "app-lbl").unwrap();
    assert_eq!(ev_lbl.labels, "team-a");

    // Hub 1: labeled task goes to "label-bot" (not "ops-bot"), unlabeled goes to "ops-bot".
    assert_eq!(receive(&hub1, report.clone()).code, 200);
    let h1_log = std::path::PathBuf::from(format!("{}.log", h1_bin.display()));
    let deadline = Instant::now() + Duration::from_secs(10);
    let h1_got = loop {
        let got = std::fs::read_to_string(&h1_log).unwrap_or_default();
        if count_lines(&got, "ask") >= 2 && count_lines(&got, "---") >= 2 {
            break got;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for hub1 asks:\n{got}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(count_lines(&h1_got, "ask"), 2, "{h1_got}");
    assert_eq!(count_lines(&h1_got, "label-bot"), 1, "{h1_got}");
    assert_eq!(count_lines(&h1_got, "ops-bot"), 1, "{h1_got}");
    assert!(h1_got.contains("atr finished app-lbl"), "{h1_got}");
    assert!(h1_got.contains("atr finished app-unlbl"), "{h1_got}");

    // Hub 2: default_agent is empty -> only labeled task asks "label-bot",
    // unlabeled task is skipped with NO dedupe marker left behind.
    assert_eq!(receive(&hub2, report).code, 200);
    let h2_log = std::path::PathBuf::from(format!("{}.log", h2_bin.display()));
    let deadline = Instant::now() + Duration::from_secs(10);
    let h2_got = loop {
        let got = std::fs::read_to_string(&h2_log).unwrap_or_default();
        if count_lines(&got, "ask") >= 1 && count_lines(&got, "---") >= 1 {
            break got;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for hub2 ask:\n{got}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(count_lines(&h2_got, "ask"), 1, "{h2_got}");
    assert_eq!(count_lines(&h2_got, "label-bot"), 1, "{h2_got}");
    assert!(h2_got.contains("atr finished app-lbl"), "{h2_got}");
    assert!(!h2_got.contains("app-unlbl"), "{h2_got}");

    let markers = hub2.db.meta_with_prefix(TINCAN_PING_SENT).unwrap();
    assert_eq!(
        markers.len(),
        1,
        "only the sent ping gets a marker: {markers:?}"
    );
    assert!(
        markers[0].0.contains("|app-lbl|"),
        "expected marker for app-lbl only: {markers:?}"
    );
}

/// A worker that reports to a hub taking its pings, with a fake `tincan`
/// (its log path second) and tasks `keys` in `waiting` (#614).
fn deferring_worker(dir: &std::path::Path, keys: &[&str]) -> (Arc<Shared>, std::path::PathBuf) {
    std::fs::create_dir_all(dir).unwrap();
    let bin = dir.join("tincan");
    crate::test_exec::copy_exec(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh"),
        &bin,
    );
    let worker = shared_with(
        dir,
        &format!(
            "[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n\
             [hub_report]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m1\"\n",
            bin.display()
        ),
    );
    let cfg = worker.config.read().unwrap().clone();
    set_hub_tincan_pings(&cfg.state_db, true);
    for (i, key) in keys.iter().enumerate() {
        worker
            .db
            .upsert_task(key, "example/app-repo", Some(90 + i as i64))
            .unwrap();
        worker.db.set_status(key, "waiting").unwrap();
    }
    (
        worker,
        std::path::PathBuf::from(format!("{}.log", bin.display())),
    )
}

/// A hub reply that took every deferred ping in `events` (#616).
fn taken_all(events: &[TaskEvent]) -> Result<Value> {
    let taken: Vec<String> = events
        .iter()
        .filter(|e| !e.tincan_event.is_empty())
        .map(ping_ack_id)
        .collect();
    Ok(json!({"ok": true, "tincan_pings": true, "tincan_taken": taken}))
}

fn defer_finished(worker: &Shared, cfg: &Config, key: &str) {
    let t = worker.db.get_task(key).unwrap().unwrap();
    crate::notify::emit(cfg, crate::notify::Event::Finished, "done", false, Some(&t));
}

/// #614: a ping deferred to the hub survives a worker restart. One a landed
/// report carried is not reported again; one no report carried goes with the
/// first report after the restart, once.
#[test]
fn worker_restart_reports_undelivered_deferred_tincan_ping_once() {
    let d = tempfile::tempdir().unwrap();
    let (worker, log) = deferring_worker(&d.path().join("worker"), &["app-90", "app-91"]);
    let cfg = worker.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let deferred = |s: &Shared| s.db.meta_with_prefix(DEFERRED).unwrap();
    let ok = taken_all;

    // app-91 is deferred and a report carrying it lands.
    defer_finished(&worker, &cfg, "app-91");
    assert_eq!(deferred(&worker).len(), 1, "kept in the state db");
    let mut rep = Reporter::default();
    let first = rep.step(&worker, &cfg, &tgt).expect("boot report");
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].tincan_event, "finished");
    rep.settle(&worker, first.events.len(), &ok(&first.events));
    assert!(deferred(&worker).is_empty(), "landed: row cleared");

    // app-90 is deferred, then the worker dies before any report lands.
    defer_finished(&worker, &cfg, "app-90");
    assert_eq!(deferred(&worker).len(), 1);
    drop(drain_suppressed_tincan(&cfg.state_db));

    // Restart: the first report carries what is left, for the hub.
    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &cfg, &tgt).expect("boot report");
    assert_eq!(boot.events.len(), 1, "{:?}", boot.events);
    assert_eq!(boot.events[0].task, "app-90");
    assert_eq!(boot.events[0].tincan_event, "finished");
    assert!(boot.events[0].tincan_only);
    rep.settle(&worker, boot.events.len(), &ok(&boot.events));
    assert!(deferred(&worker).is_empty(), "landed: row cleared");

    // Another restart reports nothing more, and the worker pinged nothing.
    let again = Reporter::default().step(&worker, &cfg, &tgt).expect("boot");
    assert!(again.events.is_empty(), "{:?}", again.events);
    assert!(!log.exists(), "the hub sends these, not the worker");
}

/// #614: after a restart to a hub that no longer takes pings, the worker
/// sends a deferred ping itself, once.
#[test]
fn worker_restart_sends_deferred_ping_itself_when_hub_stopped_taking_them() {
    let d = tempfile::tempdir().unwrap();
    let (worker, log) = deferring_worker(&d.path().join("worker"), &["app-94"]);
    let cfg = worker.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    defer_finished(&worker, &cfg, "app-94");
    drop(drain_suppressed_tincan(&cfg.state_db));
    set_hub_tincan_pings(&cfg.state_db, false);

    // The tincan queue refuses it: the row stays for the next start.
    crate::tincan::drop_next_for_test();
    let boot = Reporter::default().step(&worker, &cfg, &tgt).expect("boot");
    assert!(boot.events.is_empty(), "{:?}", boot.events);
    assert_eq!(worker.db.meta_with_prefix(DEFERRED).unwrap().len(), 1);
    assert!(!log.exists(), "dropped: nothing sent");

    // This worker's own tincan would send nothing: the row stays too.
    let mut off = cfg.clone();
    off.notify.tincan.enabled = false;
    let _ = Reporter::default().step(&worker, &off, &tgt);
    assert_eq!(worker.db.meta_with_prefix(DEFERRED).unwrap().len(), 1);

    let _ = Reporter::default().step(&worker, &cfg, &tgt);
    let got = wait_tincan_asks(&log, 1);
    assert!(got.contains("atr finished app-94"), "{got}");
    assert!(worker.db.meta_with_prefix(DEFERRED).unwrap().is_empty());
    let _ = Reporter::default().step(&worker, &cfg, &tgt);
    std::thread::sleep(Duration::from_millis(200));
    let got = std::fs::read_to_string(&log).unwrap();
    assert_eq!(count_lines(&got, "ask"), 1, "{got}");

    // One left over a day ago is given up, not sent.
    let stale = PendingTincan {
        id: String::new(),
        task: "app-94".into(),
        kind: "finish".into(),
        status: "waiting".into(),
        repo: String::new(),
        issue: None,
        labels: String::new(),
        shadow: false,
        tincan_event: "finished".into(),
        at: "2020-01-01T00:00:00Z".into(),
        requeued: false,
    };
    worker
        .db
        .meta_set(
            &format!("{DEFERRED}old"),
            &serde_json::to_string(&stale).unwrap(),
        )
        .unwrap();
    let _ = Reporter::default().step(&worker, &cfg, &tgt);
    assert!(worker.db.meta_with_prefix(DEFERRED).unwrap().is_empty());
    std::thread::sleep(Duration::from_millis(200));
    let got = std::fs::read_to_string(&log).unwrap();
    assert_eq!(count_lines(&got, "ask"), 1, "{got}");
}

/// #614: a deferred ping whose event a full report queue drops rides the
/// next report instead of being lost.
#[test]
fn report_queue_overflow_keeps_deferred_tincan_ping() {
    let d = tempfile::tempdir().unwrap();
    let (worker, log) = deferring_worker(&d.path().join("worker"), &["app-93"]);
    let cfg = worker.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    defer_finished(&worker, &cfg, "app-93");
    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &cfg, &tgt).expect("boot report");
    assert_eq!(boot.events[0].tincan_event, "finished");
    rep.settle(
        &worker,
        boot.events.len(),
        &Err(anyhow::anyhow!("hub down")),
    );

    // The outage goes on: newer events push the deferred one out.
    rep.queue.extend((0..MAX_QUEUED_EVENTS).map(|i| TaskEvent {
        kind: "queue".into(),
        task: format!("app-x{i}"),
        status: "queued".into(),
        ..TaskEvent::default()
    }));
    let _ = rep.step(&worker, &cfg, &tgt);
    assert!(rep.queue.iter().all(|e| e.task != "app-93"), "dropped");
    let _ = rep.step(&worker, &cfg, &tgt);
    let back = rep.queue.last().expect("events");
    assert_eq!(back.task, "app-93");
    assert_eq!(back.tincan_event, "finished");
    assert!(back.tincan_only);
    assert_eq!(worker.db.meta_with_prefix(DEFERRED).unwrap().len(), 1);
    assert!(!log.exists(), "still the hub's to send");
}

/// #614: the hub marks a report ping sent only once the tincan queue took
/// it. A full queue leaves no marker, so the retried report sends it.
#[test]
fn hub_full_tincan_queue_leaves_no_marker_and_retry_sends() {
    let d = tempfile::tempdir().unwrap();
    let hd = d.path().join("hub");
    std::fs::create_dir_all(&hd).unwrap();
    let bin = hd.join("tincan");
    crate::test_exec::copy_exec(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh"),
        &bin,
    );
    let hub = shared_with(
        &hd,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            bin.display()
        ),
    );
    let batch = Report {
        worker: "m1".into(),
        events: vec![TaskEvent {
            kind: "finish".into(),
            task: "app-92".into(),
            status: "waiting".into(),
            repo: "example/app-repo".into(),
            issue: Some(92),
            at: "2026-12-20T12:00:00Z".into(),
            tincan_event: "finished".into(),
            ..TaskEvent::default()
        }],
        ..Report::default()
    };
    let markers = |s: &Shared| s.db.meta_with_prefix(TINCAN_PING_SENT).unwrap();

    crate::tincan::drop_next_for_test();
    assert_eq!(receive(&hub, batch.clone()).code, 200);
    assert!(markers(&hub).is_empty(), "dropped: no marker");
    let log = std::path::PathBuf::from(format!("{}.log", bin.display()));
    assert!(!log.exists(), "dropped: nothing sent");

    assert_eq!(receive(&hub, batch.clone()).code, 200);
    let got = wait_tincan_asks(&log, 1);
    assert!(got.contains("atr finished app-92"), "{got}");
    assert_eq!(markers(&hub).len(), 1, "sent: marked");

    assert_eq!(receive(&hub, batch).code, 200);
    std::thread::sleep(Duration::from_millis(200));
    let got = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        count_lines(&got, "ask"),
        1,
        "marked: not sent again:\n{got}"
    );
}

/// A hub with a fake `tincan` (its log path second) that takes `m1`'s pings.
fn pinging_hub(dir: &std::path::Path) -> (Arc<Shared>, std::path::PathBuf) {
    std::fs::create_dir_all(dir).unwrap();
    let bin = dir.join("tincan");
    crate::test_exec::copy_exec(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh"),
        &bin,
    );
    let hub = shared_with(
        dir,
        &format!(
            "{HUB}\n[notify.tincan]\nenabled = true\nbin = \"{}\"\ndefault_agent = \"ops-bot\"\n",
            bin.display()
        ),
    );
    (
        hub,
        std::path::PathBuf::from(format!("{}.log", bin.display())),
    )
}

/// Make the reporter's next look send a heartbeat report.
fn heartbeat_due(rep: &mut Reporter, cfg: &Config) {
    let back = cfg.hub_report.heartbeat_interval + Duration::from_secs(1);
    rep.last_ok = Instant::now().checked_sub(back);
}

/// #616: the hub answers 200 but its tincan queue refuses the ping. The
/// worker keeps the row and the next report (a normal heartbeat, not only a
/// restart) carries it again; once the hub takes it the row goes and the
/// ping was sent exactly once.
#[test]
fn hub_full_queue_keeps_worker_row_and_later_report_sends_ping_once() {
    let d = tempfile::tempdir().unwrap();
    let (worker, w_log) = deferring_worker(&d.path().join("worker"), &["app-95"]);
    let (hub, h_log) = pinging_hub(&d.path().join("hub"));
    let cfg = worker.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    let deferred = |s: &Shared| s.db.meta_with_prefix(DEFERRED).unwrap();
    defer_finished(&worker, &cfg, "app-95");

    let mut rep = Reporter::default();
    let first = rep.step(&worker, &cfg, &tgt).expect("boot report");
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].tincan_event, "finished");
    crate::tincan::drop_next_for_test();
    let reply = receive(&hub, first.clone());
    assert_eq!(reply.code, 200);
    assert_eq!(reply.body["tincan_taken"], json!([]), "{}", reply.body);
    rep.settle(&worker, first.events.len(), &Ok(reply.body));
    assert_eq!(deferred(&worker).len(), 1, "not taken: row kept");
    assert!(!h_log.exists(), "dropped: nothing sent");

    // Nothing else to say: the kept ping does not make a report due.
    assert!(rep.step(&worker, &cfg, &tgt).is_none());

    heartbeat_due(&mut rep, &cfg);
    let again = rep.step(&worker, &cfg, &tgt).expect("heartbeat report");
    assert_eq!(again.events.len(), 1, "{:?}", again.events);
    let e = &again.events[0];
    assert_eq!(
        (e.task.as_str(), e.tincan_event.as_str()),
        ("app-95", "finished")
    );
    assert!(e.tincan_only);
    assert_eq!(
        e.at, first.events[0].at,
        "same event: the hub's marker matches"
    );
    let reply = receive(&hub, again.clone());
    assert_eq!(reply.code, 200);
    assert_eq!(reply.body["tincan_taken"], json!([ping_ack_id(e)]));
    rep.settle(&worker, again.events.len(), &Ok(reply.body));
    assert!(deferred(&worker).is_empty(), "taken: row cleared");
    let got = wait_tincan_asks(&h_log, 1);
    assert!(got.contains("atr finished app-95"), "{got}");

    // No more resends, and the same report again is not sent twice.
    heartbeat_due(&mut rep, &cfg);
    let later = rep.step(&worker, &cfg, &tgt).expect("heartbeat report");
    assert!(later.events.is_empty(), "{:?}", later.events);
    let reply = receive(&hub, again);
    assert_eq!(reply.body["tincan_taken"].as_array().unwrap().len(), 1);
    std::thread::sleep(Duration::from_millis(200));
    let got = std::fs::read_to_string(&h_log).unwrap();
    assert_eq!(count_lines(&got, "ask"), 1, "{got}");
    assert!(!w_log.exists(), "the hub sends it, not the worker");
}

/// #616: a hub older than `tincan_taken` confirms no ping, so the worker
/// keeps the row and sends the same event (same `at`, so the old hub's
/// marker dedupes it) with its next report.
#[test]
fn old_hub_reply_without_tincan_taken_keeps_deferred_row() {
    let d = tempfile::tempdir().unwrap();
    let (worker, log) = deferring_worker(&d.path().join("worker"), &["app-96"]);
    let cfg = worker.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    defer_finished(&worker, &cfg, "app-96");
    let mut rep = Reporter::default();
    let first = rep.step(&worker, &cfg, &tgt).expect("boot report");
    assert_eq!(first.events[0].tincan_event, "finished");
    let old = || Ok(json!({"ok": true, "tincan_pings": true}));
    rep.settle(&worker, first.events.len(), &old());
    assert_eq!(worker.db.meta_with_prefix(DEFERRED).unwrap().len(), 1);

    heartbeat_due(&mut rep, &cfg);
    let again = rep.step(&worker, &cfg, &tgt).expect("heartbeat report");
    assert_eq!(again.events.len(), 1, "{:?}", again.events);
    assert_eq!(again.events[0].task, "app-96");
    assert_eq!(again.events[0].at, first.events[0].at);
    assert!(again.events[0].tincan_only);
    rep.settle(&worker, again.events.len(), &taken_all(&again.events));
    assert!(worker.db.meta_with_prefix(DEFERRED).unwrap().is_empty());
    assert!(!log.exists(), "still the hub's to send");
}

/// #616: kept pings whose hub stopped taking them are sent by the worker at
/// its next report, not only after a restart.
#[test]
fn kept_ping_is_sent_here_once_the_hub_stops_taking_pings() {
    let d = tempfile::tempdir().unwrap();
    let (worker, log) = deferring_worker(&d.path().join("worker"), &["app-97"]);
    let cfg = worker.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    defer_finished(&worker, &cfg, "app-97");
    let mut rep = Reporter::default();
    let first = rep.step(&worker, &cfg, &tgt).expect("boot report");
    let off = Ok(json!({"ok": true, "tincan_pings": false, "tincan_taken": []}));
    rep.settle(&worker, first.events.len(), &off);
    assert_eq!(worker.db.meta_with_prefix(DEFERRED).unwrap().len(), 1);

    heartbeat_due(&mut rep, &cfg);
    let again = rep.step(&worker, &cfg, &tgt).expect("heartbeat report");
    assert!(again.events.is_empty(), "{:?}", again.events);
    let got = wait_tincan_asks(&log, 1);
    assert!(got.contains("atr finished app-97"), "{got}");
    assert!(worker.db.meta_with_prefix(DEFERRED).unwrap().is_empty());
}

/// #616: a ping deferred on a normal finish rides that diff row; when the
/// hub's queue refuses it, the heartbeat resend carries the diff row's `at`
/// (not the defer time), so the hub's marker and ack match it.
#[test]
fn deferred_ping_on_a_diff_row_resends_with_that_rows_at() {
    let d = tempfile::tempdir().unwrap();
    let (worker, _) = deferring_worker(&d.path().join("worker"), &["app-98"]);
    let (hub, h_log) = pinging_hub(&d.path().join("hub"));
    let cfg = worker.config.read().unwrap().clone();
    let tgt = target(&cfg).unwrap();
    worker.db.set_status("app-98", "running").unwrap();
    let mut rep = Reporter::default();
    let boot = rep.step(&worker, &cfg, &tgt).expect("boot report");
    rep.settle(&worker, boot.events.len(), &taken_all(&boot.events));

    let run = worker.db.start_run("app-98", "claude", "").unwrap();
    worker.db.finish_run(run, "success", Some(0)).unwrap();
    worker.db.set_status("app-98", "waiting").unwrap();
    defer_finished(&worker, &cfg, "app-98");
    std::thread::sleep(Duration::from_millis(5));
    let first = rep.step(&worker, &cfg, &tgt).expect("finish report");
    let fin = first.events.iter().find(|e| e.kind == "finish").unwrap();
    assert_eq!(fin.tincan_event, "finished");
    assert!(!fin.tincan_only, "rides the diff row");
    crate::tincan::drop_next_for_test();
    let reply = receive(&hub, first.clone());
    rep.settle(&worker, first.events.len(), &Ok(reply.body));
    assert_eq!(worker.db.meta_with_prefix(DEFERRED).unwrap().len(), 1);

    heartbeat_due(&mut rep, &cfg);
    let again = rep.step(&worker, &cfg, &tgt).expect("heartbeat report");
    assert_eq!(again.events.len(), 1, "{:?}", again.events);
    assert!(again.events[0].tincan_only);
    assert_eq!(again.events[0].at, fin.at, "the diff row's at");
    let reply = receive(&hub, again.clone());
    rep.settle(&worker, again.events.len(), &Ok(reply.body));
    assert!(worker.db.meta_with_prefix(DEFERRED).unwrap().is_empty());
    let got = wait_tincan_asks(&h_log, 1);
    assert!(got.contains("atr finished app-98"), "{got}");
}

/// #616: pings the hub has nothing to send for (shadow, owner-held, filtered
/// or no agent) are in `tincan_taken`, so the worker drops them; one its
/// full queue refused is not.
#[test]
fn hub_acks_skipped_pings_but_not_a_refused_one() {
    let d = tempfile::tempdir().unwrap();
    let (hub, h_log) = pinging_hub(&d.path().join("hub"));
    let ev = |task: &str, shadow: bool, owner: &str| TaskEvent {
        kind: "finish".into(),
        task: task.into(),
        status: "waiting".into(),
        repo: "example/app-repo".into(),
        at: "2026-12-20T12:00:00Z".into(),
        tincan_event: "finished".into(),
        shadow,
        owner: owner.into(),
        ..TaskEvent::default()
    };
    let events = vec![
        ev("app-shadow", true, ""),
        ev("app-owned", false, "owner-bot"),
        ev("app-full", false, ""),
    ];
    let batch = Report {
        worker: "m1".into(),
        events: events.clone(),
        ..Report::default()
    };
    crate::tincan::drop_next_for_test();
    let reply = receive(&hub, batch);
    assert_eq!(reply.code, 200);
    assert_eq!(
        reply.body["tincan_taken"],
        json!([ping_ack_id(&events[0]), ping_ack_id(&events[1])]),
        "{}",
        reply.body
    );
    assert!(!h_log.exists(), "dropped: nothing sent");
}
