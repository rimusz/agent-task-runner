use super::*;

#[test]
fn queue_unless_running_never_overwrites_running() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("q-1", "/tmp/r", None).unwrap();
    assert!(db.claim_task("q-1").unwrap());
    assert!(!db.queue_unless_running("q-1").unwrap());
    assert_eq!(db.get_task("q-1").unwrap().unwrap().status, "running");
    db.set_status("q-1", "waiting").unwrap();
    assert!(db.queue_unless_running("q-1").unwrap());
    assert_eq!(db.get_task("q-1").unwrap().unwrap().status, "queued");
}

/// #299: a follow-up carries no output and no source of its own. The
/// defaults (`reply`, `github` for a task with an issue) are for a new row
/// and must not replace what an existing row has.
#[test]
fn upsert_without_an_output_keeps_the_stored_output_and_source() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    // A new row with nothing named gets the defaults.
    let fresh = db.upsert_task("new-1", "/repo", Some(4)).unwrap();
    assert_eq!(fresh.output_kind, "reply");
    assert_eq!(fresh.source_kind, "github");
    assert_eq!(
        db.upsert_task("new-2", "/repo", None).unwrap().source_kind,
        ""
    );

    db.upsert_task_spec(
        "code-1",
        "/repo",
        Some(7),
        Some("git"),
        Some("pr"),
        Some("spec-a"),
        Some("telegram"),
    )
    .unwrap();
    for (out, src) in [(None, None), (Some(""), Some("")), (Some("  "), Some(" "))] {
        let t = db
            .upsert_task_spec("code-1", "/repo", Some(7), None, out, None, src)
            .unwrap();
        assert_eq!(t.output_kind, "pr", "given {out:?}");
        assert_eq!(t.output_spec, "spec-a");
        assert_eq!(t.source_kind, "telegram", "given {src:?}");
    }
    // A value the caller names is applied.
    let t = db
        .upsert_task_spec("code-1", "", None, None, Some("branch"), None, Some("cli"))
        .unwrap();
    assert_eq!(t.output_kind, "branch");
    assert_eq!(t.source_kind, "cli");
    assert_eq!(t.issue, Some(7));
}

/// #292: a stop of `atr serve` ends only a run that has no outcome yet.
#[test]
fn finish_run_if_open_keeps_the_outcome_a_run_already_has() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("t-1", "/repo", None).unwrap();
    let open = db.start_run("t-1", "claude", "").unwrap();
    assert!(db.finish_run_if_open(open, "restarted", Some(-15)).unwrap());
    let done = db.start_run("t-1", "claude", "").unwrap();
    db.finish_run(done, "success", Some(0)).unwrap();
    assert!(!db.finish_run_if_open(done, "restarted", Some(-15)).unwrap());
    // A second stop does not move the end time of the first.
    assert!(!db.finish_run_if_open(open, "failed", Some(-1)).unwrap());
    assert!(!db
        .finish_run_if_open(9_999, "restarted", Some(-15))
        .unwrap());
    let runs = db.list_runs(Some("t-1")).unwrap();
    let got: Vec<(Option<&str>, Option<i64>)> = runs
        .iter()
        .map(|r| (r.outcome.as_deref(), r.exit_code))
        .collect();
    assert_eq!(
        got,
        vec![(Some("restarted"), Some(-15)), (Some("success"), Some(0))]
    );
    assert!(runs.iter().all(|r| r.ended.is_some()));
    assert!(db.open_runs().unwrap().is_empty());
}

#[test]
fn ts_in_future_accepts_mixed_historical_strings() {
    let now = crate::rfc3339::parse("2026-10-13T12:00:00Z").unwrap();
    assert!(!ts_in_future(Some("2026-10-13T12:00:00.000Z"), now));
    assert!(!ts_in_future(Some("2026-10-13T12:00:00Z"), now));
    assert!(!ts_in_future(Some("2026-10-13T12:00:00.000+00:00"), now));
    assert!(ts_in_future(Some("2026-10-13T12:00:00.001Z"), now));
    assert!(!ts_in_future(Some("2026-10-13T11:59:59.000Z"), now));
}

fn new_lesson<'a>(repo: &'a str, text: &'a str) -> NewLesson<'a> {
    NewLesson {
        repo,
        text,
        signal: "manual",
        ..Default::default()
    }
}

#[test]
fn lessons_prune_oldest_unpinned_and_keep_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let a = db.add_lesson(&new_lesson("app", "a"), 3).unwrap();
    let b = db.add_lesson(&new_lesson("app", "b"), 3).unwrap();
    let c = db.add_lesson(&new_lesson("app", "c"), 3).unwrap();
    db.add_lesson(&new_lesson("other", "x"), 3).unwrap();
    assert!(db.set_lesson_pinned(a, true).unwrap());
    // b was hit recently, so c (older activity) goes first once over cap.
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE lessons SET created = '2026-01-01T00:00:00Z' WHERE repo = 'app'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE lessons SET last_hit = '2026-06-01T00:00:00Z' WHERE id = ?1",
            params![b],
        )
        .unwrap();
    }
    let d = db.add_lesson(&new_lesson("app", "d"), 3).unwrap();
    let ids: Vec<i64> = db
        .list_lessons(Some("app"))
        .unwrap()
        .iter()
        .map(|l| l.id)
        .collect();
    assert_eq!(ids.len(), 3);
    assert!(ids.contains(&a), "pinned kept");
    assert!(ids.contains(&b), "recently hit kept");
    assert!(ids.contains(&d), "new one kept");
    assert!(!ids.contains(&c), "oldest unpinned pruned");
    assert_eq!(ids[0], a, "pinned listed first");
    assert_eq!(db.list_lessons(Some("other")).unwrap().len(), 1);
    assert_eq!(db.list_lessons(None).unwrap().len(), 4);
    assert_eq!(
        db.lesson_counts().unwrap(),
        vec![("app".into(), 3), ("other".into(), 1)]
    );
}

#[test]
fn lessons_clear_pin_and_run_ids() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let a = db.add_lesson(&new_lesson("app", "a"), 20).unwrap();
    let b = db.add_lesson(&new_lesson("app", "b"), 20).unwrap();
    assert!(!db.set_lesson_pinned(999, true).unwrap());
    db.upsert_task("app-1", "", None).unwrap();
    let run = db.start_run("app-1", "claude", "").unwrap();
    db.record_lessons_injected(run, &[a, b]).unwrap();
    assert_eq!(db.run_lessons(run).unwrap(), vec![a, b]);
    assert_eq!(db.get_lesson(a).unwrap().unwrap().hits, 1);
    assert_eq!(db.clear_lessons("app", Some(a)).unwrap(), 1);
    assert_eq!(db.clear_lessons("other", None).unwrap(), 0);
    assert_eq!(db.clear_lessons("app", None).unwrap(), 1);
    assert!(db.list_lessons(Some("app")).unwrap().is_empty());
}
#[test]
fn degraded_flag_clears_when_window_expires() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let past = crate::rfc3339::millis(Timestamp::now() - SignedDuration::from_mins(1));
    db.set_degraded_until("claude", Some(&past)).unwrap();
    let (cooling, degraded) = db.provider_blocked("claude").unwrap();
    assert!(!cooling);
    assert!(!degraded, "expired degraded_until must not block");
    let conn = db.lock();
    let (flag, until): (i64, Option<String>) = conn
        .query_row(
            "SELECT degraded, degraded_until FROM provider_state WHERE name = 'claude'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(flag, 0);
    assert!(until.is_none());
}

#[test]
fn open_run_for_task_tracks_unfinished_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-live", "/repo", Some(1)).unwrap();
    assert!(db.open_run_for_task("acme-live").unwrap().is_none());
    let id = db.start_run("acme-live", "claude", "m").unwrap();
    assert_eq!(db.open_run_for_task("acme-live").unwrap(), Some(id));
    db.finish_run(id, "success", Some(0)).unwrap();
    assert!(db.open_run_for_task("acme-live").unwrap().is_none());
}

#[test]
fn leftover_degraded_flag_without_until_clears() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    {
        let conn = db.lock();
        conn.execute(
            "INSERT INTO provider_state (name, degraded, degraded_until) VALUES ('grok', 1, NULL)",
            [],
        )
        .unwrap();
    }
    let (_, degraded) = db.provider_blocked("grok").unwrap();
    assert!(!degraded);
    let conn = db.lock();
    let flag: i64 = conn
        .query_row(
            "SELECT degraded FROM provider_state WHERE name = 'grok'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(flag, 0);
}

#[test]
fn successful_session_runs_ignore_stalls() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-1", "/repo", Some(1)).unwrap();
    let stalled = db.start_run("acme-1", "grok", "m").unwrap();
    db.set_run_session(stalled, "sess-a").unwrap();
    db.finish_run(stalled, "stalled", None).unwrap();
    assert_eq!(db.finished_run_count("acme-1").unwrap(), 1);
    assert_eq!(db.successful_session_runs("acme-1", "sess-a").unwrap(), 0);
    let ok = db.start_run("acme-1", "grok", "m").unwrap();
    db.set_run_session(ok, "sess-a").unwrap();
    db.finish_run(ok, "success", Some(0)).unwrap();
    assert_eq!(db.successful_session_runs("acme-1", "sess-a").unwrap(), 1);
    assert_eq!(db.successful_session_runs("acme-1", "other").unwrap(), 0);
}

#[test]
fn parent_child_task_links() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("p", "/repo", Some(1)).unwrap();
    db.set_task_role("p", "parent").unwrap();
    db.upsert_task("p-s1", "/repo", Some(1)).unwrap();
    db.set_parent_key("p-s1", "p").unwrap();
    db.set_task_role("p-s1", "worker").unwrap();
    db.set_task_title("p-s1", "one").unwrap();
    db.upsert_task("p-s2", "/repo", Some(1)).unwrap();
    db.set_parent_key("p-s2", "p").unwrap();
    db.set_task_deps("p-s2", "p-s1").unwrap();
    let kids = db.children_of("p").unwrap();
    assert_eq!(kids.len(), 2);
    let t = db.get_task("p-s1").unwrap().unwrap();
    assert_eq!(t.parent_key.as_deref(), Some("p"));
    assert_eq!(t.role, "worker");
    assert_eq!(t.title, "one");
}

#[test]
fn task_sessions_are_isolated_per_provider() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-2", "/repo", Some(2)).unwrap();
    db.set_provider_session("acme-2", Some("claude"), Some("claude-sid"))
        .unwrap();
    db.set_provider_session("acme-2", Some("grok"), Some("grok-sid"))
        .unwrap();
    assert_eq!(
        db.task_session("acme-2", "claude").unwrap().as_deref(),
        Some("claude-sid")
    );
    assert_eq!(
        db.task_session("acme-2", "grok").unwrap().as_deref(),
        Some("grok-sid")
    );
    // Failover clears the task pointer, not the per-provider map.
    db.set_provider_session("acme-2", None, None).unwrap();
    let task = db.get_task("acme-2").unwrap().unwrap();
    assert!(task.session_id.is_none());
    assert!(task.provider.is_none());
    assert_eq!(
        db.task_session("acme-2", "claude").unwrap().as_deref(),
        Some("claude-sid")
    );
    assert_eq!(
        db.task_session("acme-2", "grok").unwrap().as_deref(),
        Some("grok-sid")
    );
    // Forgetting one provider leaves the others.
    db.set_provider_session("acme-2", Some("claude"), None)
        .unwrap();
    assert!(db.task_session("acme-2", "claude").unwrap().is_none());
    assert_eq!(
        db.task_session("acme-2", "grok").unwrap().as_deref(),
        Some("grok-sid")
    );
}

#[test]
fn usage_days_follow_display_timezone() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-tz", "/repo", None).unwrap();
    let run = db.start_run("acme-tz", "claude", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    // 02:00 UTC is the previous calendar day in America/New_York. A few
    // days back stays inside usage_by_day_tz(30) without a calendar date
    // that ages out of the window (2026-10-14 fell out on 2026-11-17).
    let day = (Timestamp::now() - SignedDuration::from_hours(48))
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .date();
    let recorded_utc = day
        .at(2, 0, 0, 0)
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .expect("02:00 UTC")
        .timestamp();
    let recorded = crate::rfc3339::secs(recorded_utc);
    db.insert_usage_at(
        run,
        None,
        "claude",
        10,
        2,
        0,
        0,
        Some(1.0),
        Some("est"),
        "{}",
        &recorded,
    )
    .unwrap();
    let utc = crate::tz::DisplayTz::parse("UTC").unwrap();
    let ny = crate::tz::DisplayTz::parse("America/New_York").unwrap();
    let utc_day = utc.day(recorded_utc);
    let ny_day = ny.day(recorded_utc);
    assert_ne!(
        utc_day, ny_day,
        "02:00 UTC must land on the previous NY calendar day"
    );
    let utc_days = db.usage_by_day_tz(30, &utc).unwrap();
    let ny_days = db.usage_by_day_tz(30, &ny).unwrap();
    assert!(
        utc_days
            .iter()
            .any(|d| d.day == utc_day && d.provider == "claude"),
        "{utc_days:?}"
    );
    assert!(
        ny_days
            .iter()
            .any(|d| d.day == ny_day && d.provider == "claude"),
        "{ny_days:?}"
    );
    let range = db.usage_by_day_range(&utc_day, &utc_day, &utc).unwrap();
    assert!(
        range
            .iter()
            .any(|d| d.day == utc_day && d.provider == "claude" && d.input == 10),
        "{range:?}"
    );
    let empty = db
        .usage_by_day_range("2000-01-01", "2000-01-01", &utc)
        .unwrap();
    assert!(empty.is_empty(), "{empty:?}");
    let ny_range = db.usage_by_day_range(&ny_day, &ny_day, &ny).unwrap();
    assert!(
        ny_range
            .iter()
            .any(|d| d.day == ny_day && d.provider == "claude"),
        "{ny_range:?}"
    );
}

#[test]
fn usage_upsert_keeps_one_row_per_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-u", "/repo", None).unwrap();
    let run = db.start_run("acme-u", "grok", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    db.insert_usage(run, None, "grok", 10, 2, 90, 5, None, Some("plan"), "{}")
        .unwrap();
    db.insert_usage(run, None, "grok", 10, 2, 90, 5, None, Some("plan"), "{}")
        .unwrap();
    db.insert_usage(
        run,
        None,
        "grok",
        10,
        2,
        90,
        5,
        Some(0.004),
        Some("est"),
        "{}",
    )
    .unwrap();
    let rows = db.list_usage_for_run(run).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].input, 10);
    assert_eq!(rows[0].output, 2);
    assert!((rows[0].cost_usd.unwrap() - 0.004).abs() < 1e-9);
    assert_eq!(rows[0].cost_kind.as_deref(), Some("est"));
    let days = db.usage_by_day(1).unwrap();
    let grok = days.iter().find(|d| d.provider == "grok").unwrap();
    assert_eq!(grok.input, 10);
    assert_eq!(grok.runs, 1);
    assert!((grok.cost_usd - 0.004).abs() < 1e-9);
}

#[test]
fn migrate_converts_old_grok_units_and_backfills_cost_kind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    {
        let db = Db::open(&path).unwrap();
        let reset = "2026-10-16T07:36:00.000+00:00";
        db.upsert_provider_usage(
            "grok",
            "weekly",
            None,
            Some(14032.0),
            Some(1.0),
            Some(reset),
            None,
            "2026-10-13T12:00:00.000+00:00",
        )
        .unwrap();
        db.upsert_task("acme-m", "/repo", None).unwrap();
        let cursor_run = db.start_run("acme-m", "cursor", "m").unwrap();
        db.finish_run(cursor_run, "success", Some(0)).unwrap();
        db.insert_usage(
            cursor_run, None, "cursor", 80, 40, 400, 15, None, None, "{}",
        )
        .unwrap();
        let spark_run = db.start_run("acme-m", "spark", "m").unwrap();
        db.finish_run(spark_run, "success", Some(0)).unwrap();
        db.insert_usage(spark_run, None, "spark", 1, 1, 0, 0, None, Some(""), "{}")
            .unwrap();
        let grok_run = db.start_run("acme-m", "grok", "m").unwrap();
        db.finish_run(grok_run, "success", Some(0)).unwrap();
        db.insert_usage(grok_run, None, "grok", 10, 2, 90, 5, None, None, "{}")
            .unwrap();
        let claude_run = db.start_run("acme-m", "claude", "m").unwrap();
        db.finish_run(claude_run, "success", Some(0)).unwrap();
        db.insert_usage(
            claude_run,
            None,
            "claude",
            100,
            50,
            800,
            20,
            Some(0.0123),
            None,
            "{}",
        )
        .unwrap();
        let grok_est = db.start_run("acme-m", "grok", "m").unwrap();
        db.finish_run(grok_est, "success", Some(0)).unwrap();
        db.insert_usage(
            grok_est,
            None,
            "grok",
            10,
            2,
            90,
            5,
            Some(0.004),
            None,
            "{}",
        )
        .unwrap();
        db.lock().pragma_update(None, "user_version", 0i64).unwrap();
    }
    let db = Db::open(&path).unwrap();
    let grok = db.list_provider_usage("grok").unwrap();
    assert_eq!(grok.len(), 1);
    assert!((grok[0].utilization.unwrap() - 0.01).abs() < 1e-9);
    assert!((grok[0].balance.unwrap() - 140.32).abs() < 1e-9);
    let tz = crate::tz::DisplayTz::parse("UTC").unwrap();
    let now = crate::rfc3339::parse("2026-10-13T12:00:00Z").unwrap();
    assert_eq!(
        crate::reported::format_provider_usage(
            &crate::reported::provider_usage_view(&db, "grok"),
            &tz,
            now,
        ),
        "weekly 1% · resets Oct 16"
    );
    let runs = db.list_runs(Some("acme-m")).unwrap();
    let by = |name: &str| {
        let id = runs.iter().find(|r| r.provider == name).unwrap().id;
        db.list_usage_for_run(id).unwrap().remove(0)
    };
    let cursor = by("cursor");
    assert_eq!(cursor.cost_kind.as_deref(), Some("plan"));
    assert!(cursor.cost_usd.is_none());
    let spark = runs
        .iter()
        .find(|r| r.provider == "spark")
        .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
        .unwrap();
    assert_eq!(spark.cost_kind.as_deref(), Some("plan"));
    let grok_plan = runs
        .iter()
        .filter(|r| r.provider == "grok")
        .find(|r| db.list_usage_for_run(r.id).unwrap()[0].cost_usd.is_none())
        .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
        .unwrap();
    assert_eq!(grok_plan.cost_kind.as_deref(), Some("plan"));
    let grok_est = runs
        .iter()
        .filter(|r| r.provider == "grok")
        .find(|r| db.list_usage_for_run(r.id).unwrap()[0].cost_usd.is_some())
        .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
        .unwrap();
    assert_eq!(grok_est.cost_kind.as_deref(), Some("est"));
    let claude = by("claude");
    assert_eq!(claude.cost_kind.as_deref(), Some("est"));
    // Second open must not divide again.
    drop(db);
    let db = Db::open(&path).unwrap();
    let grok = db.list_provider_usage("grok").unwrap();
    assert!((grok[0].utilization.unwrap() - 0.01).abs() < 1e-9);
    assert!((grok[0].balance.unwrap() - 140.32).abs() < 1e-9);
}

#[test]
fn migrate_grok_ticks_divides_old_cost_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let raw = r#"{"source":"grok usage","sessionId":"g","usage":{"inputTokens":19090,"cost_usd":126.8336}}"#;
    {
        let db = Db::open(&path).unwrap();
        db.upsert_task("acme-gt", "/repo", None).unwrap();
        let run = db.start_run("acme-gt", "grok", "m").unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
        db.insert_usage(
            run,
            None,
            "grok",
            1,
            1,
            0,
            0,
            Some(126.8336),
            Some("est"),
            raw,
        )
        .unwrap();
        let other = db.start_run("acme-gt", "claude", "m").unwrap();
        db.finish_run(other, "success", Some(0)).unwrap();
        db.insert_usage(
            other,
            None,
            "claude",
            1,
            1,
            0,
            0,
            Some(0.5),
            Some("est"),
            "{}",
        )
        .unwrap();
        db.meta_set("usage_grok_ticks_1e10", "0").unwrap();
        db.lock().pragma_update(None, "user_version", 0i64).unwrap();
    }
    for _ in 0..2 {
        let db = Db::open(&path).unwrap();
        let runs = db.list_runs(Some("acme-gt")).unwrap();
        let g = runs.iter().find(|r| r.provider == "grok").unwrap();
        let row = db.list_usage_for_run(g.id).unwrap().remove(0);
        assert!((row.cost_usd.unwrap() - 0.01268336).abs() < 1e-9);
        let c = runs.iter().find(|r| r.provider == "claude").unwrap();
        let row = db.list_usage_for_run(c.id).unwrap().remove(0);
        assert_eq!(row.cost_usd, Some(0.5));
    }
}

#[test]
fn migrate_grok_usage_record_recovers_cache_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let raw = r#"{"sessionId":"0f5cd62a-4e84-4649-9e0b-4d9558d478f6","source":"grok usage","usage":{"cacheCreationTokens":0,"cachedReadTokens":81792,"cost_usd":0.03995612,"inputTokens":117874,"outputTokens":743}}"#;
    {
        let db = Db::open(&path).unwrap();
        db.upsert_task("acme-gc", "/repo", None).unwrap();
        let run = db.start_run("acme-gc", "grok", "m").unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
        db.insert_usage(
            run,
            None,
            "grok",
            117874,
            743,
            0,
            0,
            Some(0.03995612),
            Some("est"),
            raw,
        )
        .unwrap();
        db.meta_set("usage_grok_cli_cache_read", "0").unwrap();
        db.lock().pragma_update(None, "user_version", 0i64).unwrap();
    }
    for _ in 0..2 {
        let db = Db::open(&path).unwrap();
        let runs = db.list_runs(Some("acme-gc")).unwrap();
        let row = db.list_usage_for_run(runs[0].id).unwrap().remove(0);
        assert_eq!(row.cache_read, 81792);
        assert_eq!(row.input, 117874 - 81792, "subtracted once");
        assert_eq!(row.output, 743);
    }
}

#[test]
fn migrate_codex_input_subtracts_cached_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    {
        let db = Db::open(&path).unwrap();
        db.upsert_task("acme-cx", "/repo", None).unwrap();
        let run = db.start_run("acme-cx", "codex", "m").unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
        db.insert_usage(
            run,
            None,
            "codex",
            200,
            30,
            160,
            10,
            None,
            Some("plan"),
            "{}",
        )
        .unwrap();
        let spark = db.start_run("acme-cx", "spark", "m").unwrap();
        db.finish_run(spark, "success", Some(0)).unwrap();
        db.insert_usage(
            spark,
            None,
            "spark",
            200,
            30,
            160,
            10,
            None,
            Some("plan"),
            "{}",
        )
        .unwrap();
        db.meta_set("usage_codex_input_uncached", "0").unwrap();
        db.lock().pragma_update(None, "user_version", 0i64).unwrap();
    }
    let db = Db::open(&path).unwrap();
    let runs = db.list_runs(Some("acme-cx")).unwrap();
    let codex = runs.iter().find(|r| r.provider == "codex").unwrap();
    let row = db.list_usage_for_run(codex.id).unwrap().remove(0);
    assert_eq!(row.input, 40);
    assert_eq!(row.cache_read, 160);
    let spark = runs.iter().find(|r| r.provider == "spark").unwrap();
    let row = db.list_usage_for_run(spark.id).unwrap().remove(0);
    assert_eq!(row.input, 40);
    drop(db);
    let db = Db::open(&path).unwrap();
    let runs = db.list_runs(Some("acme-cx")).unwrap();
    let codex = runs.iter().find(|r| r.provider == "codex").unwrap();
    let row = db.list_usage_for_run(codex.id).unwrap().remove(0);
    assert_eq!(row.input, 40, "second open must not subtract again");
}

#[test]
fn migrate_renames_and_dedupes_grok_window_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    {
        let _db = Db::open(&path).unwrap();
    }
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            r#"INSERT INTO provider_usage
               (provider, window, utilization, balance, credit_usage_percent, resets_at, status, updated_at)
               VALUES ('grok', 'usage_period_type_weekly', NULL, 14032.0, 1.0,
                       '2026-10-16T07:36:00.000+00:00', NULL, '2026-10-13T12:00:00.000+00:00')"#,
            [],
        )
        .unwrap();
        conn.execute(
            r#"INSERT INTO provider_usage
               (provider, window, utilization, balance, credit_usage_percent, resets_at, status, updated_at)
               VALUES ('grok', 'weekly', 0.01, 140.32, 1.0,
                       '2026-10-16T07:36:00.000+00:00', NULL, '2026-10-14T10:00:00.000+00:00')"#,
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 0i64).unwrap();
    }
    let db = Db::open(&path).unwrap();
    let grok = db.list_provider_usage("grok").unwrap();
    assert_eq!(grok.len(), 1, "{grok:?}");
    assert_eq!(grok[0].window, "weekly");
    assert!((grok[0].utilization.unwrap() - 0.01).abs() < 1e-9);
    assert!((grok[0].balance.unwrap() - 140.32).abs() < 1e-9);
    let tz = crate::tz::DisplayTz::parse("UTC").unwrap();
    let now = crate::rfc3339::parse("2026-10-13T12:00:00Z").unwrap();
    assert_eq!(
        crate::reported::format_provider_usage(
            &crate::reported::provider_usage_view(&db, "grok"),
            &tz,
            now,
        ),
        "weekly 1% · resets Oct 16"
    );
    db.upsert_provider_usage(
        "grok",
        "usage_period_type_weekly",
        Some(0.02),
        Some(140.32),
        Some(2.0),
        Some("2026-10-16T07:36:00.000+00:00"),
        None,
        "2026-10-14T11:00:00.000+00:00",
    )
    .unwrap();
    let grok = db.list_provider_usage("grok").unwrap();
    assert_eq!(grok.len(), 1, "upsert must canonicalize onto weekly");
    assert_eq!(grok[0].window, "weekly");
    assert!((grok[0].utilization.unwrap() - 0.02).abs() < 1e-9);
}

#[test]
fn migrate_renames_lone_prefixed_grok_window() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    {
        let _db = Db::open(&path).unwrap();
    }
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            r#"INSERT INTO provider_usage
               (provider, window, utilization, balance, credit_usage_percent, resets_at, status, updated_at)
               VALUES ('grok', 'usage_period_type_weekly', 0.01, 140.32, 1.0,
                       '2026-10-16T07:36:00.000+00:00', NULL, '2026-10-13T12:00:00.000+00:00')"#,
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 0i64).unwrap();
    }
    let db = Db::open(&path).unwrap();
    let grok = db.list_provider_usage("grok").unwrap();
    assert_eq!(grok.len(), 1);
    assert_eq!(grok[0].window, "weekly");
}

#[test]
fn migrate_recovers_grok_cost_kind_from_raw() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let grok_raw = r#"{"text":"done","sessionId":"g1","usage":{"input_tokens":10,"cache_read_input_tokens":90,"cache_creation_input_tokens":5,"output_tokens":12},"total_cost_usd":0.004}"#;
    {
        let db = Db::open(&path).unwrap();
        db.upsert_task("acme-gk", "/repo", None).unwrap();
        let from_raw = db.start_run("acme-gk", "grok", "m").unwrap();
        db.finish_run(from_raw, "success", Some(0)).unwrap();
        db.insert_usage(
            from_raw,
            None,
            "grok",
            10,
            12,
            90,
            5,
            None,
            Some("plan"),
            grok_raw,
        )
        .unwrap();
        let already_cost = db.start_run("acme-gk", "grok", "m").unwrap();
        db.finish_run(already_cost, "success", Some(0)).unwrap();
        db.insert_usage(
            already_cost,
            None,
            "grok",
            10,
            12,
            90,
            5,
            Some(0.007),
            Some("plan"),
            "{}",
        )
        .unwrap();
        let no_cost = db.start_run("acme-gk", "grok", "m").unwrap();
        db.finish_run(no_cost, "success", Some(0)).unwrap();
        db.insert_usage(
            no_cost,
            None,
            "grok",
            10,
            12,
            90,
            5,
            None,
            Some("plan"),
            "{}",
        )
        .unwrap();
        let codex = db.start_run("acme-gk", "codex", "m").unwrap();
        db.finish_run(codex, "success", Some(0)).unwrap();
        db.insert_usage(
            codex,
            None,
            "codex",
            40,
            30,
            160,
            10,
            None,
            Some("plan"),
            "{}",
        )
        .unwrap();
        db.lock().pragma_update(None, "user_version", 0i64).unwrap();
    }
    let db = Db::open(&path).unwrap();
    let runs = db.list_runs(Some("acme-gk")).unwrap();
    let grok_usage: Vec<_> = runs
        .iter()
        .filter(|r| r.provider == "grok")
        .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
        .collect();
    let recovered = grok_usage
        .iter()
        .find(|u| {
            u.cost_usd
                .map(|c| (c - 0.004).abs() < 1e-9)
                .unwrap_or(false)
        })
        .unwrap();
    assert_eq!(recovered.cost_kind.as_deref(), Some("est"));
    let flipped = grok_usage
        .iter()
        .find(|u| {
            u.cost_usd
                .map(|c| (c - 0.007).abs() < 1e-9)
                .unwrap_or(false)
        })
        .unwrap();
    assert_eq!(flipped.cost_kind.as_deref(), Some("est"));
    let still_plan = grok_usage.iter().find(|u| u.cost_usd.is_none()).unwrap();
    assert_eq!(still_plan.cost_kind.as_deref(), Some("plan"));
    let codex = runs
        .iter()
        .find(|r| r.provider == "codex")
        .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
        .unwrap();
    assert_eq!(codex.cost_kind.as_deref(), Some("plan"));
    assert!(codex.cost_usd.is_none());
}

#[test]
fn empty_repo_on_upsert_keeps_existing() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-1", "/shadow/src", Some(1)).unwrap();
    db.upsert_task("acme-1", "", Some(1)).unwrap();
    let t = db.get_task("acme-1").unwrap().unwrap();
    assert_eq!(t.repo.as_deref(), Some("/shadow/src"));
}

#[test]
fn migrate_keeps_existing_tasks_and_backfills_generic_fields() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tasks (
                key TEXT PRIMARY KEY,
                repo TEXT,
                issue INTEGER,
                status TEXT NOT NULL,
                provider TEXT,
                session_id TEXT,
                worktree TEXT,
                stall_retries INTEGER NOT NULL DEFAULT 0,
                handoff TEXT,
                tried TEXT,
                comment_cursor TEXT,
                created TEXT NOT NULL,
                updated TEXT NOT NULL,
                shadow INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO tasks (key, repo, issue, status, created, updated)
            VALUES ('acme-12', '/src/acme', 12, 'waiting', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO tasks (key, repo, issue, status, created, updated)
            VALUES ('local-1', '/tmp/notes', NULL, 'queued', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            "#,
        )
        .unwrap();
    }
    let db = Db::open(&path).unwrap();
    let gh = db.get_task("acme-12").unwrap().unwrap();
    assert_eq!(gh.issue, Some(12));
    assert_eq!(gh.repo.as_deref(), Some("/src/acme"));
    assert_eq!(gh.status, "waiting");
    assert_eq!(gh.workspace_kind, "git");
    assert_eq!(gh.output_kind, "reply");
    assert_eq!(gh.source_kind, "github");
    let local = db.get_task("local-1").unwrap().unwrap();
    assert_eq!(local.issue, None);
    assert_eq!(local.workspace_kind, "git");
    assert_eq!(local.source_kind, "cli");
    db.upsert_task("answer-1", "", None).unwrap();
    let none = db.get_task("answer-1").unwrap().unwrap();
    assert_eq!(none.workspace_kind, "none");
    assert_eq!(none.issue, None);
    assert!(!gh.check_only);
    assert!(!local.check_only);
    assert!(!none.check_only);
}

#[test]
fn migrate_adds_check_only_default_false_on_existing_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    write_v0_1_31_main_schema(&path);
    let cols = sqlite_columns(&path, "tasks");
    assert!(!cols.iter().any(|c| c == "check_only"), "{cols:?}");
    assert!(!cols.iter().any(|c| c == "loop_flows"), "{cols:?}");
    let db = Db::open(&path).unwrap();
    let t = db.get_task("acme-12").unwrap().unwrap();
    assert!(!t.check_only);
    assert!(t.loop_flows.is_empty(), "{}", t.loop_flows);
    assert!(t.loop_flows_note.is_empty(), "{}", t.loop_flows_note);
    let cols = sqlite_columns(&path, "tasks");
    assert!(cols.iter().any(|c| c == "check_only"), "{cols:?}");
    assert!(cols.iter().any(|c| c == "loop_flows"), "{cols:?}");
    assert!(cols.iter().any(|c| c == "loop_flows_note"), "{cols:?}");
    db.set_check_only("acme-12", true).unwrap();
    assert!(db.get_task("acme-12").unwrap().unwrap().check_only);
    db.upsert_task("next", "/r", None).unwrap();
    assert!(!db.get_task("next").unwrap().unwrap().check_only);
}

#[test]
fn prefix_hash_change_is_detected_per_session() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-1", "/repo", None).unwrap();
    let a = db.start_run("acme-1", "claude", "m").unwrap();
    db.set_run_session(a, "sid-1").unwrap();
    db.set_run_prefix_hash(a, "aaa").unwrap();
    db.finish_run(a, "success", Some(0)).unwrap();
    assert!(!db.session_prefix_changed("acme-1").unwrap());
    let b = db.start_run("acme-1", "claude", "m").unwrap();
    db.set_run_session(b, "sid-1").unwrap();
    db.set_run_prefix_hash(b, "bbb").unwrap();
    db.finish_run(b, "success", Some(0)).unwrap();
    assert!(db.session_prefix_changed("acme-1").unwrap());
    assert_eq!(
        db.last_prefix_hash("sid-1", "claude", b)
            .unwrap()
            .as_deref(),
        Some("aaa")
    );
}

fn count_for(db: &Db, sql: &str, key: &str) -> i64 {
    let conn = db.lock();
    conn.query_row(sql, params![key], |r| r.get(0)).unwrap()
}

#[test]
fn delete_task_removes_children_refuses_running() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("keep", "/repo-a", None).unwrap();
    db.set_status("keep", "waiting").unwrap();
    db.upsert_task("gone", "/repo-a", None).unwrap();
    db.set_status("gone", "waiting").unwrap();
    db.set_provider_session("gone", Some("claude"), Some("sid-gone"))
        .unwrap();
    let rid = db.start_run("gone", "claude", "m").unwrap();
    db.start_turn(rid, "gone").unwrap();
    db.finish_run(rid, "success", Some(0)).unwrap();
    db.insert_event(rid, "assistant", "{}").unwrap();
    db.enqueue_message("gone", "hello", "cli").unwrap();
    db.insert_verify_check(
        rid,
        "gone",
        &VerifyCheck {
            command: "true".into(),
            passed: true,
            exit_code: 0,
            duration_ms: 1,
            output: String::new(),
            recorded: now_rfc3339(),
        },
    )
    .unwrap();
    db.insert_shadow_result(&ShadowResult {
        task_key: "gone".into(),
        run_id: Some(rid),
        provider: "claude".into(),
        outcome: "success".into(),
        duration_ms: 1,
        input: 0,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        cost_usd: 0.0,
        cache_hit: None,
        tests: String::new(),
        diff: String::new(),
        diffstat: String::new(),
        verify: String::new(),
        recorded: now_rfc3339(),
    })
    .unwrap();

    db.meta_set(&crate::proof_tree::pin_meta_key("gone"), "aaaaaaaaaaaa")
        .unwrap();
    db.meta_set(&crate::proof_tree::pin_meta_key("keep"), "bbbbbbbbbbbb")
        .unwrap();

    db.delete_task("gone").unwrap();
    assert!(db.get_task("gone").unwrap().is_none());
    assert_eq!(
        db.meta_get(&crate::proof_tree::pin_meta_key("gone"))
            .unwrap(),
        None,
        "removing a task clears its stored head under test"
    );
    assert_eq!(
        db.meta_get(&crate::proof_tree::pin_meta_key("keep"))
            .unwrap()
            .as_deref(),
        Some("bbbbbbbbbbbb")
    );
    db.upsert_task("gone", "/repo-a", None).unwrap();
    assert_eq!(
        db.meta_get(&crate::proof_tree::pin_meta_key("gone"))
            .unwrap(),
        None,
        "a new task with the same key does not inherit the old head"
    );
    assert!(db.get_task("keep").unwrap().is_some());
    assert!(db.list_runs(Some("gone")).unwrap().is_empty());
    assert!(db.events_for_task("gone").unwrap().is_empty());
    assert!(db.all_messages("gone").unwrap().is_empty());
    assert!(db.task_session("gone", "claude").unwrap().is_none());
    assert_eq!(
        count_for(
            &db,
            "SELECT COUNT(*) FROM turns WHERE task_key = ?1",
            "gone"
        ),
        0
    );
    assert_eq!(
        count_for(
            &db,
            "SELECT COUNT(*) FROM verify_results WHERE task_key = ?1",
            "gone"
        ),
        0
    );
    assert_eq!(
        count_for(
            &db,
            "SELECT COUNT(*) FROM shadow_results WHERE task_key = ?1",
            "gone"
        ),
        0
    );

    db.upsert_task("live", "/repo-a", None).unwrap();
    db.set_status("live", "running").unwrap();
    let err = db.delete_task("live").unwrap_err().to_string();
    assert!(err.contains("running"), "{err}");
    assert!(db.get_task("live").unwrap().is_some());

    db.upsert_task("queued", "/repo-a", None).unwrap();
    let err = db.delete_task("queued").unwrap_err().to_string();
    assert!(err.contains("queued"), "{err}");

    db.upsert_task("open", "/repo-a", None).unwrap();
    db.set_status("open", "waiting").unwrap();
    db.start_run("open", "claude", "m").unwrap();
    let err = db.delete_task("open").unwrap_err().to_string();
    assert!(err.contains("open run"), "{err}");
    assert!(db.get_task("open").unwrap().is_some());
}

#[test]
fn try_start_run_enforces_max_parallel_in_a_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let a = Db::open(&path).unwrap();
    let b = Db::open(&path).unwrap();
    a.upsert_task("t1", "/r", None).unwrap();
    b.upsert_task("t2", "/r", None).unwrap();
    assert!(a.try_start_run("t1", "claude", "m", 1).unwrap().is_some());
    assert!(
        b.try_start_run("t2", "claude", "m", 1).unwrap().is_none(),
        "second process must not exceed max_parallel"
    );
    assert_eq!(a.live_provider_run_count("claude").unwrap(), 1);
    assert!(b.try_start_run("t2", "claude", "m", 2).unwrap().is_some());
    assert_eq!(a.live_provider_run_count("claude").unwrap(), 2);
}

#[test]
fn try_start_run_ignores_dead_owner_slots() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("dead", "/r", None).unwrap();
    db.upsert_task("next", "/r", None).unwrap();
    let run = db.start_run("dead", "claude", "m").unwrap();
    db.set_run_owner(
        run,
        Some(&crate::owner::OwnerId {
            pid: 1_999_999_999,
            started: "1".into(),
        }),
    )
    .unwrap();
    assert!(
        db.try_start_run("next", "claude", "m", 1)
            .unwrap()
            .is_some(),
        "dead owner must not hold a slot"
    );
}

#[test]
fn register_owner_detects_live_serve() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    assert!(!db.live_owner_kind(crate::owner::KIND_SERVE).unwrap());
    db.register_owner(crate::owner::KIND_SERVE).unwrap();
    assert!(db.live_owner_kind(crate::owner::KIND_SERVE).unwrap());
    assert!(!db.live_owner_kind(crate::owner::KIND_TUI).unwrap());
}

#[test]
fn retry_and_hold_columns_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("a", "/r", None).unwrap();
    db.set_retry("a", 2, Some("2026-01-01T00:02:00.000Z"), "overloaded")
        .unwrap();
    db.set_hold("a", "after b failed", true).unwrap();
    let t = db.get_task("a").unwrap().unwrap();
    assert_eq!(t.retry_attempt, 2);
    assert_eq!(t.retry_next_at, "2026-01-01T00:02:00.000Z");
    assert_eq!(t.retry_reason, "overloaded");
    assert_eq!(t.hold_reason, "after b failed");
    assert!(t.hold_notified);
    db.clear_retry("a").unwrap();
    db.clear_hold("a").unwrap();
    let t = db.get_task("a").unwrap().unwrap();
    assert_eq!(t.retry_attempt, 0);
    assert!(t.retry_next_at.is_empty());
    assert!(t.hold_reason.is_empty());
    assert!(!t.hold_notified);
}

/// Schema `atr` v0.1.31 (main) left after `migrate()`: `clock_started` and
/// `idempotency`, but no retry/hold columns, no owner stamps, no `owners`.
fn write_v0_1_31_main_schema(path: &std::path::Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE tasks (
            key TEXT PRIMARY KEY,
            repo TEXT,
            issue INTEGER,
            status TEXT NOT NULL,
            provider TEXT,
            session_id TEXT,
            worktree TEXT,
            stall_retries INTEGER NOT NULL DEFAULT 0,
            handoff TEXT,
            tried TEXT,
            comment_cursor TEXT,
            created TEXT NOT NULL,
            updated TEXT NOT NULL,
            shadow INTEGER NOT NULL DEFAULT 0,
            verify_retries INTEGER NOT NULL DEFAULT 0,
            protect_tests_skip INTEGER NOT NULL DEFAULT 0,
            labels TEXT,
            parent_key TEXT,
            role TEXT NOT NULL DEFAULT 'worker',
            deps TEXT NOT NULL DEFAULT '',
            review_rounds INTEGER NOT NULL DEFAULT 0,
            provider_hint TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL DEFAULT '',
            needs TEXT NOT NULL DEFAULT '',
            workspace_kind TEXT NOT NULL DEFAULT '',
            output_kind TEXT NOT NULL DEFAULT '',
            output_spec TEXT NOT NULL DEFAULT '',
            source_kind TEXT NOT NULL DEFAULT '',
            result_text TEXT NOT NULL DEFAULT '',
            result_diff TEXT NOT NULL DEFAULT '',
            result_pr_url TEXT NOT NULL DEFAULT '',
            pin_strict INTEGER NOT NULL DEFAULT 0,
            compare_decision TEXT NOT NULL DEFAULT '',
            clock_started TEXT NOT NULL DEFAULT ''
        );
        CREATE TABLE runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_key TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT,
            pid INTEGER,
            started TEXT NOT NULL,
            ended TEXT,
            outcome TEXT,
            last_event_at TEXT,
            exit_code INTEGER,
            session_id TEXT,
            handoff TEXT,
            prefix_hash TEXT,
            checklist TEXT,
            lessons TEXT,
            FOREIGN KEY(task_key) REFERENCES tasks(key)
        );
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_key TEXT NOT NULL,
            body TEXT NOT NULL,
            source TEXT NOT NULL,
            received TEXT NOT NULL,
            consumed_by_run INTEGER,
            FOREIGN KEY(task_key) REFERENCES tasks(key)
        );
        CREATE TABLE idempotency (
            id_key TEXT PRIMARY KEY,
            request_hash TEXT NOT NULL,
            task_key TEXT NOT NULL,
            outcome TEXT NOT NULL DEFAULT '',
            created TEXT NOT NULL
        );
        INSERT INTO tasks (key, repo, issue, status, created, updated, workspace_kind, output_kind, source_kind, clock_started)
        VALUES ('acme-12', '/src/acme', 12, 'waiting', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'git', 'reply', 'github', '2026-01-01T00:00:00Z');
        INSERT INTO runs (task_key, provider, model, started, ended, outcome)
        VALUES ('acme-12', 'claude', 'm', '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z', 'success');
        INSERT INTO messages (task_key, body, source, received)
        VALUES ('acme-12', 'fix it', 'cli', '2026-01-01T00:00:00Z');
        INSERT INTO idempotency (id_key, request_hash, task_key, outcome, created)
        VALUES ('ik-1', 'hash-1', 'acme-12', 'ok', '2026-01-01T00:00:00Z');
        "#,
    )
    .unwrap();
}

fn sqlite_columns(path: &std::path::Path, table: &str) -> Vec<String> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .unwrap();
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    rows
}

fn sqlite_has_table(path: &std::path::Path, name: &str) -> bool {
    let conn = rusqlite::Connection::open(path).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![name],
            |r| r.get(0),
        )
        .unwrap();
    n == 1
}

fn assert_v0_1_31_upgraded(path: &std::path::Path) {
    let db = Db::open(path).unwrap();
    let t = db.get_task("acme-12").unwrap().unwrap();
    assert_eq!(t.status, "waiting");
    assert_eq!(t.repo.as_deref(), Some("/src/acme"));
    assert_eq!(t.issue, Some(12));
    assert_eq!(t.clock_started, "2026-01-01T00:00:00Z");
    assert_eq!(t.retry_attempt, 0);
    assert!(t.retry_next_at.is_empty());
    assert!(t.retry_reason.is_empty());
    assert!(t.hold_reason.is_empty());
    assert!(!t.hold_notified);
    assert!(db.get_idempotency("ik-1").unwrap().is_some());
    assert_eq!(db.list_runs(Some("acme-12")).unwrap().len(), 1);
    assert_eq!(db.all_messages("acme-12").unwrap().len(), 1);

    let task_cols = sqlite_columns(path, "tasks");
    for col in [
        "retry_attempt",
        "retry_next_at",
        "retry_reason",
        "hold_reason",
        "hold_notified",
        "owner_pid",
        "owner_started",
        "clock_started",
        "check_only",
        "run_timeout",
        "stall_resumes",
        "overflow_on_cap",
        "loop_flows",
        "loop_flows_note",
        "liveness_paths",
    ] {
        assert!(task_cols.iter().any(|c| c == col), "missing tasks.{col}");
    }
    let run_cols = sqlite_columns(path, "runs");
    assert!(run_cols.iter().any(|c| c == "owner_pid"));
    assert!(run_cols.iter().any(|c| c == "owner_started"));
    assert!(sqlite_has_table(path, "owners"));

    db.register_owner(crate::owner::KIND_SERVE).unwrap();
    assert!(db.live_owner_kind(crate::owner::KIND_SERVE).unwrap());
    db.upsert_task("next", "/r", None).unwrap();
    assert!(db
        .try_start_run("next", "claude", "m", 1)
        .unwrap()
        .is_some());
}

#[test]
fn migrate_from_v0_1_31_main_db_is_additive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    write_v0_1_31_main_schema(&path);
    assert!(!sqlite_has_table(&path, "owners"));
    let before = sqlite_columns(&path, "tasks");
    assert!(!before.iter().any(|c| c == "retry_attempt"));
    assert!(!before.iter().any(|c| c == "owner_pid"));
    assert_v0_1_31_upgraded(&path);
}

#[test]
fn migrate_from_v0_1_31_applies_in_either_feature_order() {
    // Retry/hold columns first (as if that branch migrated), then coexist.
    let dir = tempfile::tempdir().unwrap();
    let retry_first = dir.path().join("retry-first.db");
    write_v0_1_31_main_schema(&retry_first);
    {
        let conn = rusqlite::Connection::open(&retry_first).unwrap();
        conn.execute_batch(
            r#"
            ALTER TABLE tasks ADD COLUMN retry_attempt INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE tasks ADD COLUMN retry_next_at TEXT NOT NULL DEFAULT '';
            ALTER TABLE tasks ADD COLUMN retry_reason TEXT NOT NULL DEFAULT '';
            ALTER TABLE tasks ADD COLUMN hold_reason TEXT NOT NULL DEFAULT '';
            ALTER TABLE tasks ADD COLUMN hold_notified INTEGER NOT NULL DEFAULT 0;
            "#,
        )
        .unwrap();
    }
    assert_v0_1_31_upgraded(&retry_first);

    // Owner stamps first, then retry/hold.
    let owner_first = dir.path().join("owner-first.db");
    write_v0_1_31_main_schema(&owner_first);
    {
        let conn = rusqlite::Connection::open(&owner_first).unwrap();
        conn.execute_batch(
            r#"
            ALTER TABLE runs ADD COLUMN owner_pid INTEGER;
            ALTER TABLE runs ADD COLUMN owner_started TEXT;
            ALTER TABLE tasks ADD COLUMN owner_pid INTEGER;
            ALTER TABLE tasks ADD COLUMN owner_started TEXT;
            CREATE TABLE IF NOT EXISTS owners (
                pid INTEGER NOT NULL,
                started TEXT NOT NULL,
                kind TEXT NOT NULL,
                heartbeat TEXT NOT NULL,
                PRIMARY KEY (pid, started)
            );
            "#,
        )
        .unwrap();
    }
    assert_v0_1_31_upgraded(&owner_first);
}

fn claude_slots(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = dir.join("wt");
    (
        root.join("repo/.atr/wt/claude-0"),
        root.join("repo/.atr/wt/claude-1"),
    )
}

#[test]
fn pool_slots_concurrent_dispatch_gets_distinct_slots() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("s.db");
    let db = Db::open(&db_path).unwrap();
    for key in ["mhost-299-fa2180dd-ios", "mhost-282-05f5f64e-ios"] {
        db.upsert_task(key, "/repo", None).unwrap();
        db.set_status(key, "running").unwrap();
    }
    drop(db);
    let (s0, s1) = claude_slots(dir.path());
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let mut handles = Vec::new();
    for key in ["mhost-299-fa2180dd-ios", "mhost-282-05f5f64e-ios"] {
        let db_path = db_path.clone();
        let barrier = barrier.clone();
        let s0 = s0.clone();
        let s1 = s1.clone();
        let key = key.to_string();
        handles.push(std::thread::spawn(move || {
            let db = Db::open(&db_path).unwrap();
            barrier.wait();
            let candidates = [(0u32, s0.as_path()), (1u32, s1.as_path())];
            db.allocate_pool_slot(&key, &candidates, None, &[])
                .unwrap()
                .expect("a free slot")
        }));
    }
    let mut slots: Vec<u32> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    slots.sort_unstable();
    assert_eq!(slots, vec![0, 1], "two live tasks must not share claude-0");
}

#[test]
fn pool_slot_lingering_finished_task_does_not_steal_a_live_slot() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let (s0, s1) = claude_slots(dir.path());
    let candidates = [(0u32, s0.as_path()), (1u32, s1.as_path())];

    db.upsert_task("mhost-29839d8b-ios-c", "/repo", None)
        .unwrap();
    db.set_worktree("mhost-29839d8b-ios-c", &s0.display().to_string())
        .unwrap();
    db.set_status("mhost-29839d8b-ios-c", "waiting").unwrap();
    assert!(db
        .hold_pool_slot("mhost-29839d8b-ios-c", 0, &s0, &[])
        .unwrap());

    db.upsert_task("mhost-299-fa2180dd-ios", "/repo", None)
        .unwrap();
    db.set_status("mhost-299-fa2180dd-ios", "running").unwrap();
    assert_eq!(
        db.allocate_pool_slot("mhost-299-fa2180dd-ios", &candidates, Some(&s0), &[])
            .unwrap(),
        Some(0),
        "a waiting task must not keep the slot"
    );
    db.set_worktree("mhost-299-fa2180dd-ios", &s0.display().to_string())
        .unwrap();
    assert_eq!(
        db.worktree_blocked_by(&s0, "mhost-282-05f5f64e-ios", &[])
            .unwrap()
            .as_deref(),
        Some("mhost-299-fa2180dd-ios")
    );

    // Retry / -c style reuse: B's stored path is still claude-0.
    db.upsert_task("mhost-282-05f5f64e-ios", "/repo", None)
        .unwrap();
    db.set_worktree("mhost-282-05f5f64e-ios", &s0.display().to_string())
        .unwrap();
    db.set_status("mhost-282-05f5f64e-ios", "running").unwrap();
    assert_eq!(
        db.allocate_pool_slot("mhost-282-05f5f64e-ios", &candidates, Some(&s0), &[])
            .unwrap(),
        Some(1)
    );

    db.upsert_task("mhost-300", "/repo", None).unwrap();
    db.set_status("mhost-300", "running").unwrap();
    assert_eq!(
        db.allocate_pool_slot("mhost-300", &candidates, None, &[])
            .unwrap(),
        None,
        "a full pool waits; it must not fall back to slot 0"
    );

    assert_eq!(
        db.allocate_pool_slot("mhost-299-fa2180dd-ios", &candidates, Some(&s0), &[])
            .unwrap(),
        Some(0),
        "the same task keeps its slot across retry"
    );
}

#[test]
fn user_version_is_idempotent_and_indexes_cover_hot_queries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let db = Db::open(&path).unwrap();
    db.upsert_task("parent-1", "/repo", None).unwrap();
    db.upsert_task_spec("child-1", "/repo", None, None, None, None, None)
        .unwrap();
    db.set_parent_key("child-1", "parent-1").unwrap();
    let rid = db.start_run("parent-1", "claude", "m").unwrap();
    db.insert_event(rid, "assistant", "{}").unwrap();
    db.finish_run(rid, "success", Some(0)).unwrap();
    drop(db);

    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, CURRENT_SCHEMA_VERSION);
        let plan = |sql: &str| -> String {
            let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            st.query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .filter_map(Result::ok)
                .collect::<Vec<_>>()
                .join(" | ")
        };
        assert!(
            plan("SELECT run_id, kind, raw_json FROM events WHERE run_id = 1")
                .contains("idx_events_run_id")
        );
        assert!(plan("SELECT key FROM tasks WHERE parent_key = 'parent-1'")
            .contains("idx_tasks_parent_key"));
        assert!(
            plan("SELECT id FROM runs WHERE task_key = 'parent-1'").contains("idx_runs_task_key")
        );
        assert!(plan(
            "SELECT id FROM messages WHERE task_key = 'parent-1' AND consumed_by_run IS NULL"
        )
        .contains("idx_messages_pending"));
    }

    // Reopen existing v2 database preserves rows and user_version.
    let db2 = Db::open(&path).unwrap();
    assert_eq!(db2.children_of("parent-1").unwrap().len(), 1);
    assert_eq!(db2.events_for_task("parent-1").unwrap().len(), 1);
}

#[test]
fn delete_task_keeps_fk_on_and_prune_runs_restores_fk_on() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();

    db.upsert_task("del-task", "/repo", None).unwrap();
    let rid = db.start_run("del-task", "claude", "m").unwrap();
    db.insert_usage_at(
        rid,
        None,
        "claude",
        10,
        2,
        0,
        0,
        Some(0.5),
        Some("est"),
        "{}",
        "2026-01-01T00:00:00Z",
    )
    .unwrap();
    db.finish_run(rid, "success", Some(0)).unwrap();
    db.set_status("del-task", "waiting").unwrap();
    db.delete_task("del-task").unwrap();
    let fk: i64 = db
        .lock()
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fk, 1);

    db.upsert_task("keep-task", "/repo", None).unwrap();
    let rid2 = db.start_run("keep-task", "claude", "m").unwrap();
    db.insert_usage_at(
        rid2,
        None,
        "claude",
        20,
        4,
        0,
        0,
        Some(1.0),
        Some("est"),
        "{}",
        "2025-01-01T00:00:00Z",
    )
    .unwrap();
    db.finish_run(rid2, "success", Some(0)).unwrap();
    db.set_run_times(rid2, "2025-01-01T00:00:00Z", "2025-01-01T00:01:00Z")
        .unwrap();
    db.set_status("keep-task", "waiting").unwrap();
    let pruned = db.prune_runs("2026-01-01T00:00:00Z", false).unwrap();
    assert_eq!(pruned, 1);
    let fk2: i64 = db
        .lock()
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fk2, 1, "prune_runs must restore foreign_keys = ON");
}

#[test]
fn migrate_v4_adds_liveness_paths_to_v3_db_missing_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    drop(Db::open(&path).unwrap());
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("ALTER TABLE tasks DROP COLUMN liveness_paths", [])
            .unwrap();
        conn.pragma_update(None, "user_version", 3i64).unwrap();
    }
    assert!(!sqlite_columns(&path, "tasks")
        .iter()
        .any(|c| c == "liveness_paths"));
    let db = Db::open(&path).unwrap();
    assert!(sqlite_columns(&path, "tasks")
        .iter()
        .any(|c| c == "liveness_paths"));
    db.upsert_task("t", "/r", None).unwrap();
    db.set_liveness_paths("t", Some(&["/x".to_string()]))
        .unwrap();
    assert_eq!(
        db.get_task("t").unwrap().unwrap().liveness_paths,
        Some(vec!["/x".to_string()])
    );
    drop(db);
    // Idempotent on reopen.
    Db::open(&path).unwrap();
}

#[test]
fn migrate_v5_adds_hub_columns_and_events_to_v4_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let db = Db::open(&path).unwrap();
    let seed_lane = crate::db::HubLane {
        repo: "acme/app".into(),
        issue: 42,
        lane: "ios".into(),
        intake: "atr:go".into(),
        kind: "proof".into(),
        worker: "mhost".into(),
        label: "atr:mhost:ios".into(),
        state: "assigned".into(),
        ..crate::db::HubLane::default()
    };
    db.hub_replace_issue("acme/app", 42, &[seed_lane]).unwrap();
    drop(db);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("ALTER TABLE hub_lanes DROP COLUMN head_sha", [])
            .unwrap();
        conn.execute("ALTER TABLE hub_lanes DROP COLUMN labels_sig", [])
            .unwrap();
        conn.execute("DROP TABLE hub_events", []).unwrap();
        conn.pragma_update(None, "user_version", 4i64).unwrap();
    }
    assert!(!sqlite_columns(&path, "hub_lanes")
        .iter()
        .any(|c| c == "head_sha"));
    let db = Db::open(&path).unwrap();
    let cols = sqlite_columns(&path, "hub_lanes");
    assert!(cols.iter().any(|c| c == "head_sha"));
    assert!(cols.iter().any(|c| c == "labels_sig"));
    let lanes = db.hub_lanes_for("acme/app", 42).unwrap();
    assert_eq!(lanes.len(), 1);
    assert_eq!(lanes[0].worker, "mhost");
    assert_eq!(lanes[0].head_sha, "");
    assert_eq!(lanes[0].labels_sig, "");

    db.hub_record_event(
        "acme/app",
        42,
        "ios",
        "ack_timeout_reassigned",
        "mhost -> m1",
    )
    .unwrap();
    let events = db.hub_events_for("acme/app", 42).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "ack_timeout_reassigned");
    assert_eq!(events[0].detail, "mhost -> m1");
    assert_eq!(db.hub_recent_events(10).unwrap().len(), 1);
    drop(db);
    // Idempotent on reopen.
    Db::open(&path).unwrap();
}

#[test]
fn migrate_v6_adds_cache_classification_columns_to_v5_db() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.db");
    let db = Db::open(&path).unwrap();
    db.upsert_task("c-1", "/repo", None).unwrap();
    let run = db.start_run("c-1", "claude", "claude-opus-5-5").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    drop(db);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        for col in [
            "cache_class",
            "cache_reason",
            "cache_sig",
            "cache_idle_secs",
        ] {
            conn.execute(&format!("ALTER TABLE runs DROP COLUMN {col}"), [])
                .unwrap();
        }
        conn.execute("DROP INDEX IF EXISTS idx_runs_session_id", [])
            .unwrap();
        conn.pragma_update(None, "user_version", 5i64).unwrap();
    }
    assert!(!sqlite_columns(&path, "runs")
        .iter()
        .any(|c| c == "cache_class"));
    let db = Db::open(&path).unwrap();
    let cols = sqlite_columns(&path, "runs");
    for col in [
        "cache_class",
        "cache_reason",
        "cache_sig",
        "cache_idle_secs",
    ] {
        assert!(cols.iter().any(|c| c == col), "missing {col}: {cols:?}");
    }
    db.set_run_session(run, "sid-c1").unwrap();
    db.set_run_cache_sig(run, r#"{"provider":"claude"}"#)
        .unwrap();
    db.set_run_cache_classification(run, "avoidable", "idle 65m > 60m", Some(3900))
        .unwrap();
    let loaded = db.run_by_id(run).unwrap().unwrap();
    assert_eq!(loaded.cache_class.as_deref(), Some("avoidable"));
    assert_eq!(loaded.cache_reason.as_deref(), Some("idle 65m > 60m"));
    assert_eq!(
        loaded.cache_sig.as_deref(),
        Some(r#"{"provider":"claude"}"#)
    );
    assert_eq!(loaded.cache_idle_secs, Some(3900));
    let prior = db
        .last_session_run("sid-c1", "claude", run + 1)
        .unwrap()
        .unwrap();
    assert_eq!(prior.id, run);
    assert_eq!(prior.cache_sig.as_deref(), Some(r#"{"provider":"claude"}"#));
    drop(db);
    // Idempotent on reopen.
    Db::open(&path).unwrap();
}

#[test]
fn migrate_v8_adds_hub_heartbeats_to_a_v7_database_and_keeps_its_lanes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v7.db");
    let db = Db::open(&path).unwrap();
    let lane = crate::db::HubLane {
        repo: "acme/app".into(),
        issue: 7,
        lane: "ios".into(),
        intake: "atr:go".into(),
        kind: "proof".into(),
        worker: "m1".into(),
        label: "atr:m1:ios".into(),
        state: "assigned".into(),
        ..crate::db::HubLane::default()
    };
    db.hub_replace_issue("acme/app", 7, std::slice::from_ref(&lane))
        .unwrap();
    drop(db);
    {
        // A database written by a v7 binary: no `hub_heartbeats` table.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("DROP TABLE hub_heartbeats", []).unwrap();
        conn.pragma_update(None, "user_version", 7i64).unwrap();
    }
    let db = Db::open(&path).unwrap();
    let ver: i64 = db
        .lock()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, CURRENT_SCHEMA_VERSION);
    // The in-flight lane is still there, and heartbeats can be stored.
    let lanes = db.hub_lanes_for("acme/app", 7).unwrap();
    assert_eq!(lanes.len(), 1);
    assert_eq!(
        (lanes[0].worker.as_str(), lanes[0].state.as_str()),
        ("m1", "assigned")
    );
    assert!(db.hub_heartbeats().unwrap().is_empty());
    let beat = crate::db::HubHeartbeat {
        worker: "m1".into(),
        at: "2026-12-03T12:00:00Z".into(),
        last_event: "start acme-7-ios".into(),
        last_event_at: "2026-12-03T12:00:00Z".into(),
        ..crate::db::HubHeartbeat::default()
    };
    db.hub_record_heartbeat(&beat).unwrap();
    // A plain heartbeat keeps the last task report and counts up.
    db.hub_record_heartbeat(&crate::db::HubHeartbeat {
        worker: "m1".into(),
        at: "2026-12-03T12:00:30Z".into(),
        running: 2,
        ..crate::db::HubHeartbeat::default()
    })
    .unwrap();
    let rows = db.hub_heartbeats().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].at.as_str(), rows[0].running, rows[0].reports),
        ("2026-12-03T12:00:30Z", 2, 2)
    );
    assert_eq!(rows[0].last_event, "start acme-7-ios");
    assert_eq!(rows[0].last_event_at, "2026-12-03T12:00:00Z");
    drop(db);
    // Reopening is a no-op and keeps the row (a hub restart).
    let db = Db::open(&path).unwrap();
    assert_eq!(db.hub_heartbeats().unwrap().len(), 1);
}

#[test]
fn migrate_v9_adds_hub_baseline_to_a_v8_database_and_keeps_its_lanes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v8.db");
    let db = Db::open(&path).unwrap();
    assert!(!db.hub_has_run().unwrap(), "a new db has held no cycle");
    let lane = crate::db::HubLane {
        repo: "acme/app".into(),
        issue: 7,
        lane: "ios".into(),
        intake: "atr:go".into(),
        kind: "proof".into(),
        worker: "m1".into(),
        label: "atr:m1:ios".into(),
        state: "assigned".into(),
        ..crate::db::HubLane::default()
    };
    db.hub_replace_issue("acme/app", 7, std::slice::from_ref(&lane))
        .unwrap();
    drop(db);
    {
        // A database written by a v8 binary (0.1.75): no `hub_baseline`.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("DROP TABLE hub_baseline", []).unwrap();
        conn.pragma_update(None, "user_version", 8i64).unwrap();
    }
    let db = Db::open(&path).unwrap();
    let ver: i64 = db
        .lock()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, CURRENT_SCHEMA_VERSION);
    assert_eq!(db.hub_lanes_for("acme/app", 7).unwrap().len(), 1);
    assert!(
        db.hub_has_run().unwrap(),
        "the lane says this hub ran before"
    );
    assert!(db.hub_baseline_rows().unwrap().is_empty());
    let row = |w: &str, k: &str, s: &str| (w.to_string(), k.to_string(), s.to_string());
    db.hub_baseline_put(&[
        row("m1", "", "recorded"),
        row("m1", "acme-7-ios", "needs_attention"),
        row("m1", "acme-8-ios", "waiting"),
    ])
    .unwrap();
    // A second write of the same task replaces its stamp.
    db.hub_baseline_put(&[row("m1", "acme-8-ios", "done")])
        .unwrap();
    db.hub_baseline_forget("m1", "acme-7-ios").unwrap();
    // The marker row is never dropped by a task forget.
    db.hub_baseline_forget("m1", "").unwrap();
    assert_eq!(
        db.hub_baseline_rows().unwrap(),
        vec![row("m1", "", "recorded"), row("m1", "acme-8-ios", "done")]
    );
    drop(db);
    // Reopening is a no-op and keeps the rows (a hub restart).
    let db = Db::open(&path).unwrap();
    assert_eq!(db.hub_baseline_rows().unwrap().len(), 2);
    assert_eq!(db.hub_baseline_forget_tasks().unwrap(), 1);
    assert_eq!(
        db.hub_baseline_rows().unwrap(),
        vec![row("m1", "", "recorded")]
    );
}

#[test]
fn task_report_rows_carry_status_parent_role_and_newest_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-1", "acme", Some(1)).unwrap();
    db.upsert_task("acme-1-plan", "acme", Some(1)).unwrap();
    db.set_task_role("acme-1-plan", "plan").unwrap();
    db.set_parent_key("acme-1-plan", "acme-1").unwrap();
    let first = db.start_run("acme-1", "claude", "m").unwrap();
    db.finish_run(first, "failed", Some(1)).unwrap();
    let second = db.start_run("acme-1", "claude", "m").unwrap();
    db.set_status("acme-1", "running").unwrap();
    let mut rows = db.task_report_rows().unwrap();
    rows.sort_by(|a, b| a.key.cmp(&b.key));
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (
            rows[0].key.as_str(),
            rows[0].status.as_str(),
            rows[0].last_run
        ),
        ("acme-1", "running", second)
    );
    assert_eq!((rows[0].repo.as_str(), rows[0].issue), ("acme", Some(1)));
    assert_eq!(
        (rows[0].role.as_str(), rows[0].parent.as_str()),
        ("worker", "")
    );
    assert_eq!(
        (
            rows[1].role.as_str(),
            rows[1].parent.as_str(),
            rows[1].last_run
        ),
        ("plan", "acme-1", 0)
    );
}

#[test]
fn migrate_v7_from_v5_and_v6_ends_at_v7_with_both_column_sets() {
    // Case 1: v5 database (missing both #203's v6 runs.cache_* columns and
    // #197's v7 tasks/hub_lanes.route_reason columns) upgrades to v7 with both.
    let dir = tempfile::tempdir().unwrap();
    let v5_path = dir.path().join("v5.db");
    let db = Db::open(&v5_path).unwrap();
    db.upsert_task("acme-99", "/repo", Some(99)).unwrap();
    let run = db
        .start_run("acme-99", "claude", "claude-opus-5-5")
        .unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    let seed_lane = crate::db::HubLane {
        repo: "acme/app".into(),
        issue: 99,
        lane: "".into(),
        intake: "atr:code".into(),
        kind: "coding".into(),
        worker: "mhost".into(),
        label: "atr:mhost".into(),
        state: "assigned".into(),
        ..crate::db::HubLane::default()
    };
    db.hub_replace_issue("acme/app", 99, std::slice::from_ref(&seed_lane))
        .unwrap();
    drop(db);
    {
        let conn = rusqlite::Connection::open(&v5_path).unwrap();
        for col in [
            "cache_class",
            "cache_reason",
            "cache_sig",
            "cache_idle_secs",
        ] {
            conn.execute(&format!("ALTER TABLE runs DROP COLUMN {col}"), [])
                .unwrap();
        }
        conn.execute("DROP INDEX IF EXISTS idx_runs_session_id", [])
            .unwrap();
        conn.execute("ALTER TABLE tasks DROP COLUMN route_reason", [])
            .unwrap();
        conn.execute("ALTER TABLE hub_lanes DROP COLUMN route_reason", [])
            .unwrap();
        conn.pragma_update(None, "user_version", 5i64).unwrap();
    }
    assert!(!sqlite_columns(&v5_path, "runs")
        .iter()
        .any(|c| c == "cache_class"));
    assert!(!sqlite_columns(&v5_path, "tasks")
        .iter()
        .any(|c| c == "route_reason"));
    assert!(!sqlite_columns(&v5_path, "hub_lanes")
        .iter()
        .any(|c| c == "route_reason"));

    let db = Db::open(&v5_path).unwrap();
    let ver: i64 = db
        .lock()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver, CURRENT_SCHEMA_VERSION);
    let run_cols = sqlite_columns(&v5_path, "runs");
    for col in [
        "cache_class",
        "cache_reason",
        "cache_sig",
        "cache_idle_secs",
    ] {
        assert!(run_cols.iter().any(|c| c == col), "missing runs.{col}");
    }
    assert!(sqlite_columns(&v5_path, "tasks")
        .iter()
        .any(|c| c == "route_reason"));
    assert!(sqlite_columns(&v5_path, "hub_lanes")
        .iter()
        .any(|c| c == "route_reason"));
    db.set_run_cache_classification(run, "hit", "warm cache", Some(120))
        .unwrap();
    db.set_task_route_reason("acme-99", "tier=easy -> spark (windows: spark unknown)")
        .unwrap();
    assert_eq!(
        db.run_by_id(run).unwrap().unwrap().cache_class.as_deref(),
        Some("hit")
    );
    assert_eq!(
        db.get_task("acme-99").unwrap().unwrap().route_reason,
        "tier=easy -> spark (windows: spark unknown)"
    );
    drop(db);
    Db::open(&v5_path).unwrap();

    // Case 2: v6 database (already has #203's runs.cache_* columns and data,
    // missing only #197's v7 route_reason columns) upgrades to v7 cleanly.
    let v6_path = dir.path().join("v6.db");
    let db = Db::open(&v6_path).unwrap();
    db.upsert_task("acme-100", "/repo", Some(100)).unwrap();
    let run6 = db
        .start_run("acme-100", "claude", "claude-opus-5-5")
        .unwrap();
    db.set_run_cache_classification(run6, "avoidable", "idle 65m > 60m", Some(3900))
        .unwrap();
    db.finish_run(run6, "success", Some(0)).unwrap();
    let mut lane6 = seed_lane;
    lane6.issue = 100;
    db.hub_replace_issue("acme/app", 100, &[lane6]).unwrap();
    drop(db);
    {
        let conn = rusqlite::Connection::open(&v6_path).unwrap();
        conn.execute("ALTER TABLE tasks DROP COLUMN route_reason", [])
            .unwrap();
        conn.execute("ALTER TABLE hub_lanes DROP COLUMN route_reason", [])
            .unwrap();
        conn.pragma_update(None, "user_version", 6i64).unwrap();
    }
    assert!(sqlite_columns(&v6_path, "runs")
        .iter()
        .any(|c| c == "cache_class"));
    assert!(!sqlite_columns(&v6_path, "tasks")
        .iter()
        .any(|c| c == "route_reason"));
    assert!(!sqlite_columns(&v6_path, "hub_lanes")
        .iter()
        .any(|c| c == "route_reason"));

    let db = Db::open(&v6_path).unwrap();
    let ver6: i64 = db
        .lock()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ver6, CURRENT_SCHEMA_VERSION);
    for col in [
        "cache_class",
        "cache_reason",
        "cache_sig",
        "cache_idle_secs",
    ] {
        assert!(
            sqlite_columns(&v6_path, "runs").iter().any(|c| c == col),
            "missing runs.{col}"
        );
    }
    assert!(sqlite_columns(&v6_path, "tasks")
        .iter()
        .any(|c| c == "route_reason"));
    assert!(sqlite_columns(&v6_path, "hub_lanes")
        .iter()
        .any(|c| c == "route_reason"));
    // Existing v6 cache classification data is preserved.
    let loaded6 = db.run_by_id(run6).unwrap().unwrap();
    assert_eq!(loaded6.cache_class.as_deref(), Some("avoidable"));
    assert_eq!(loaded6.cache_idle_secs, Some(3900));
    // New v7 route_reason columns work on both tasks and hub_lanes.
    db.set_task_route_reason("acme-100", "tier=hard -> claude (windows: claude 5h=10%)")
        .unwrap();
    assert_eq!(
        db.get_task("acme-100").unwrap().unwrap().route_reason,
        "tier=hard -> claude (windows: claude 5h=10%)"
    );
    let mut lane = db.hub_lanes_for("acme/app", 100).unwrap().remove(0);
    assert!(lane.route_reason.is_empty());
    lane.route_reason = "tier=hard -> claude (windows: claude 5h=10% 7d=20%)".into();
    db.hub_update_lane(&lane).unwrap();
    let reloaded = db.hub_lanes_for("acme/app", 100).unwrap();
    assert_eq!(
        reloaded[0].route_reason,
        "tier=hard -> claude (windows: claude 5h=10% 7d=20%)"
    );
    drop(db);
    // Idempotent on reopen.
    Db::open(&v6_path).unwrap();
}

// #246: `updated` moves on any write to the row, so it is not a finish time.
#[test]
fn finished_at_is_stamped_on_arrival_kept_while_resting_and_cleared_by_new_work() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let get = |key: &str| db.get_task(key).unwrap().unwrap();
    db.upsert_task("t-1", "/repo", Some(1)).unwrap();
    assert_eq!(get("t-1").finished_at, "");
    assert_eq!(get("t-1").finished_time(), None);
    assert!(db.claim_task("t-1").unwrap());
    assert_eq!(get("t-1").finished_at, "");

    db.set_status("t-1", "waiting").unwrap();
    let first = get("t-1");
    assert_eq!(first.finished_at, first.updated);
    assert_eq!(first.finished_time(), Some(first.finished_at.as_str()));
    // A finish long enough ago that any later write shows.
    let then = "2026-12-03T10:00:00.000Z";
    db.set_finished_at("t-1", then).unwrap();

    // Writes that are not a finish move `updated` only.
    db.set_status("t-1", "waiting").unwrap();
    db.set_task_title("t-1", "a title").unwrap();
    db.set_comment_cursor("t-1", "7").unwrap();
    db.mark_shadow("t-1").unwrap();
    db.upsert_task("t-1", "/repo", Some(1)).unwrap();
    let touched = get("t-1");
    assert_eq!(touched.finished_at, then);
    assert_ne!(touched.updated, then);

    // Another resting status is a new arrival.
    db.set_status("t-1", "needs_attention").unwrap();
    let escalated = get("t-1").finished_at;
    assert!(escalated.as_str() > then, "{escalated}");

    // New work clears it, by every way a task leaves rest.
    for leave in ["queued", "held", "running"] {
        db.set_status("t-1", "failed").unwrap();
        assert_ne!(get("t-1").finished_at, "");
        db.set_status("t-1", leave).unwrap();
        assert_eq!(get("t-1").finished_at, "", "{leave}");
        assert_eq!(get("t-1").finished_time(), None, "{leave}");
    }
    db.set_status("t-1", "done").unwrap();
    assert!(db.queue_unless_running("t-1").unwrap());
    assert_eq!(get("t-1").finished_at, "");
    db.set_status("t-1", "waiting").unwrap();
    assert!(db.claim_task("t-1").unwrap());
    assert_eq!(get("t-1").finished_at, "");

    for status in RESTING_STATUSES {
        db.set_status("t-1", "queued").unwrap();
        db.set_status("t-1", status).unwrap();
        assert_ne!(get("t-1").finished_at, "", "{status}");
    }
}

#[test]
fn finished_time_falls_back_to_updated_for_a_row_without_the_stamp() {
    let old = Task {
        status: "done".into(),
        updated: "2026-12-01T08:00:00.000Z".into(),
        ..Task::default()
    };
    assert_eq!(old.finished_time(), Some("2026-12-01T08:00:00.000Z"));
    let queued = Task {
        status: "queued".into(),
        updated: "2026-12-01T08:00:00.000Z".into(),
        finished_at: "2026-12-01T07:00:00.000Z".into(),
        ..Task::default()
    };
    assert_eq!(queued.finished_time(), None);
}

#[test]
fn set_task_labels_writes_the_row_only_when_the_labels_change() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("t-1", "/repo", Some(1)).unwrap();
    db.set_task_labels("t-1", "atr:m1,for:atr").unwrap();
    let then = "2026-12-03T10:00:00.000Z";
    db.set_timestamps("t-1", then, then).unwrap();
    for _ in 0..3 {
        db.set_task_labels("t-1", "atr:m1,for:atr").unwrap();
    }
    let same = db.get_task("t-1").unwrap().unwrap();
    assert_eq!(
        (same.labels.as_str(), same.updated.as_str()),
        ("atr:m1,for:atr", then)
    );
    db.set_task_labels("t-1", "atr:m1").unwrap();
    let changed = db.get_task("t-1").unwrap().unwrap();
    assert_eq!(changed.labels, "atr:m1");
    assert_ne!(changed.updated, then);
}

#[test]
fn migrate_v10_adds_finished_at_and_fills_it_from_the_newest_finished_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v9.db");
    let db = Db::open(&path).unwrap();
    for (key, status) in [
        ("ran-done", "waiting"),
        ("ran-failed", "failed"),
        ("never-ran", "cancelled"),
        ("ran-queued", "queued"),
    ] {
        db.upsert_task(key, "/repo", None).unwrap();
        if key != "never-ran" {
            let first = db.start_run(key, "claude", "m").unwrap();
            db.finish_run(first, "success", Some(0)).unwrap();
            let last = db.start_run(key, "claude", "m").unwrap();
            db.finish_run(last, "success", Some(0)).unwrap();
        }
        db.set_status(key, status).unwrap();
    }
    drop(db);
    let poll = "2026-12-04T10:51:00.000Z";
    {
        // A database written by a v9 binary: no `finished_at`, run ends an
        // hour apart, and `updated` rewritten by the label poll since.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("ALTER TABLE tasks DROP COLUMN finished_at", [])
            .unwrap();
        for key in ["ran-done", "ran-failed", "ran-queued"] {
            let ids: Vec<i64> = conn
                .prepare("SELECT id FROM runs WHERE task_key = ?1 ORDER BY id")
                .unwrap()
                .query_map([key], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            for (id, ended) in ids
                .iter()
                .zip(["2026-12-03T09:00:00.000Z", "2026-12-03T10:00:00.000Z"])
            {
                conn.execute(
                    "UPDATE runs SET ended = ?1 WHERE id = ?2",
                    params![ended, id],
                )
                .unwrap();
            }
        }
        conn.execute("UPDATE tasks SET updated = ?1", [poll])
            .unwrap();
        conn.pragma_update(None, "user_version", 9i64).unwrap();
    }
    assert!(!sqlite_columns(&path, "tasks")
        .iter()
        .any(|c| c == "finished_at"));

    let db = Db::open(&path).unwrap();
    let ver: i64 = db
        .lock()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert!(ver >= 10);
    assert_eq!(ver, CURRENT_SCHEMA_VERSION);
    let get = |key: &str| db.get_task(key).unwrap().unwrap();
    let last_run = "2026-12-03T10:00:00.000Z";
    assert_eq!(get("ran-done").finished_at, last_run);
    assert_eq!(get("ran-done").finished_time(), Some(last_run));
    assert_eq!(get("ran-failed").finished_at, last_run);
    // No run to read it from: the old answer, `updated`.
    assert_eq!(get("never-ran").finished_at, "");
    assert_eq!(get("never-ran").finished_time(), Some(poll));
    // Not resting: nothing to fill.
    assert_eq!(get("ran-queued").finished_at, "");
    assert_eq!(get("ran-queued").finished_time(), None);
    assert_eq!(get("ran-done").updated, poll);
    drop(db);
    // Idempotent on reopen, and a stamp already there is kept.
    let db = Db::open(&path).unwrap();
    assert_eq!(
        db.get_task("ran-done").unwrap().unwrap().finished_at,
        last_run
    );
}

// --- #283: the schema a state db is at ---

/// A state db as an atr at `schema` leaves it: made by the real steps up to
/// that version, with one finished task.
fn db_at_schema(path: &std::path::Path, schema: i64) {
    drop(Db::open_as_schema(path, schema, Newer::Refuse).unwrap());
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute(
        "INSERT INTO tasks (key, status, created, updated) VALUES ('old-1', 'done', ?1, ?1)",
        ["2026-12-01T10:00:00.000Z"],
    )
    .unwrap();
}

fn user_version_at(path: &std::path::Path) -> i64 {
    schema::schema_version_of(path).unwrap().unwrap()
}

/// The older binary stub of #283: an atr whose schema is 9 meets a db a
/// newer atr took to 10. It used to open it without a word.
#[test]
fn older_atr_refuses_a_newer_db_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let db = Db::open(&path).unwrap();
    db.upsert_task("new-1", "/repo", None).unwrap();
    db.set_status("new-1", "done").unwrap();
    drop(db);
    assert_eq!(user_version_at(&path), CURRENT_SCHEMA_VERSION);
    let before = std::fs::read(&path).unwrap();

    let older = CURRENT_SCHEMA_VERSION - 1;
    let err = Db::open_as_schema(&path, older, Newer::Refuse)
        .err()
        .expect("an older atr must not open a newer db");
    let too_new = err
        .downcast_ref::<SchemaTooNew>()
        .unwrap_or_else(|| panic!("{err:#}"));
    assert_eq!(too_new.db_schema, CURRENT_SCHEMA_VERSION);
    assert_eq!(too_new.atr_schema, older);
    assert_eq!(too_new.path, path);
    let msg = format!("{err:#}");
    for part in [
        format!("atr {} needs state db schema {older}", env!("ATR_VERSION")),
        format!("{} is schema {CURRENT_SCHEMA_VERSION}", path.display()),
        "upgrade atr (`atr upgrade`)".to_string(),
        "restore the backup".to_string(),
        "atr --allow-newer-db doctor".to_string(),
    ] {
        assert!(msg.contains(&part), "missing {part:?} in: {msg}");
    }

    // Not a byte of the db moved, and nothing appeared beside it.
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(user_version_at(&path), CURRENT_SCHEMA_VERSION);
    assert!(!schema::migration_backup_path(&path, older).exists());
    // The atr that wrote it still reads it.
    let db = Db::open(&path).unwrap();
    assert!(!db
        .get_task("new-1")
        .unwrap()
        .unwrap()
        .finished_at
        .is_empty());
}

/// The same for this binary: a db one schema ahead of it.
#[test]
fn this_atr_refuses_a_db_from_a_newer_atr() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    drop(Db::open(&path).unwrap());
    let newer = CURRENT_SCHEMA_VERSION + 1;
    rusqlite::Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", newer)
        .unwrap();
    for _ in 0..2 {
        let err = Db::open(&path).err().expect("refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!("needs state db schema {CURRENT_SCHEMA_VERSION}"))
                && msg.contains(&format!("is schema {newer}")),
            "{msg}"
        );
        assert_eq!(user_version_at(&path), newer);
    }
}

/// `--allow-newer-db`: the db opens, reads work, and SQLite rejects a write.
#[test]
fn newer_db_opens_read_only_when_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let db = Db::open(&path).unwrap();
    db.upsert_task("new-1", "/repo", None).unwrap();
    drop(db);
    let newer = CURRENT_SCHEMA_VERSION + 1;
    rusqlite::Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", newer)
        .unwrap();

    let db = Db::open_with(&path, Newer::ReadOnly).unwrap();
    assert_eq!(db.get_task("new-1").unwrap().unwrap().key, "new-1");
    assert_eq!(db.list_tasks().unwrap().len(), 1);
    let err = db.upsert_task("new-2", "/repo", None).unwrap_err();
    assert!(format!("{err:#}").contains("readonly"), "{err:#}");
    let err = db.set_status("new-1", "done").unwrap_err();
    assert!(format!("{err:#}").contains("readonly"), "{err:#}");
    drop(db);
    assert_eq!(user_version_at(&path), newer);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let (n, status): (i64, String) = conn
        .query_row("SELECT COUNT(*), MAX(status) FROM tasks", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((n, status.as_str()), (1, "queued"));
}

/// A db that holds tables is copied before it is migrated, by the binary
/// that migrates it; the copy is the db as the older atr left it.
#[test]
fn migration_copies_the_db_first_and_keeps_one_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    // Schema 9: the last one before `tasks.finished_at` (step 10).
    let from = 9;
    db_at_schema(&path, from);
    assert_eq!(user_version_at(&path), from);
    assert!(!sqlite_columns(&path, "tasks")
        .iter()
        .any(|c| c == "finished_at"));
    // A copy of an earlier migration, and two files that are not ours.
    let stale = schema::migration_backup_path(&path, 7);
    std::fs::write(&stale, b"old copy").unwrap();
    let not_ours = [
        dir.path().join("state.db.bak"),
        dir.path().join("state.db.schema-x.bak"),
    ];
    for f in &not_ours {
        std::fs::write(f, b"keep").unwrap();
    }

    let db = Db::open(&path).unwrap();
    assert_eq!(db.get_task("old-1").unwrap().unwrap().status, "done");
    drop(db);
    assert_eq!(user_version_at(&path), CURRENT_SCHEMA_VERSION);

    let bak = schema::migration_backup_path(&path, from);
    assert_eq!(
        bak,
        dir.path().join(format!("state.db.schema-{from}.bak")),
        "the copy is beside the db and names the schema"
    );
    assert_eq!(user_version_at(&bak), from);
    assert!(!sqlite_columns(&bak, "tasks")
        .iter()
        .any(|c| c == "finished_at"));
    let key: String = rusqlite::Connection::open(&bak)
        .unwrap()
        .query_row("SELECT key FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(key, "old-1");
    assert!(!stale.exists(), "one copy is kept, the newest");
    for f in &not_ours {
        assert_eq!(std::fs::read(f).unwrap(), b"keep");
    }
    assert!(!dir
        .path()
        .join(format!("state.db.schema-{from}.bak.tmp"))
        .exists());

    // Opening it again copies nothing.
    let copy = std::fs::read(&bak).unwrap();
    drop(Db::open(&path).unwrap());
    assert_eq!(std::fs::read(&bak).unwrap(), copy);
    assert!(!schema::migration_backup_path(&path, CURRENT_SCHEMA_VERSION).exists());

    // The older atr now refuses the db and names the copy to put back.
    let err = Db::open_as_schema(&path, from, Newer::Refuse)
        .err()
        .expect("refused");
    let msg = format!("{err:#}");
    assert!(msg.contains(&schema::restore_command(&bak, &path)), "{msg}");
    assert!(msg.contains("stop the services"), "{msg}");
}

#[test]
fn a_new_db_is_not_copied() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    drop(Db::open(&path).unwrap());
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".bak"))
        .collect();
    assert!(names.is_empty(), "{names:?}");
}

/// No copy, no migration: the db stays at the schema the older atr reads.
#[test]
fn migration_does_not_start_when_the_copy_cannot_be_made() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    // Schema 9: the last one before `tasks.finished_at` (step 10).
    let from = 9;
    db_at_schema(&path, from);
    // The copy is written to `<copy>.tmp` first; a folder with a file in it
    // cannot be replaced by one.
    let tmp = dir.path().join(format!("state.db.schema-{from}.bak.tmp"));
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("in-the-way"), b"x").unwrap();

    let err = Db::open(&path).err().expect("no copy, no migration");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("cannot back up")
            && msg.contains(&format!("from schema {from} to {CURRENT_SCHEMA_VERSION}"))
            && msg.contains("nothing was changed"),
        "{msg}"
    );
    assert_eq!(user_version_at(&path), from);
    assert!(!sqlite_columns(&path, "tasks")
        .iter()
        .any(|c| c == "finished_at"));
    assert!(!schema::migration_backup_path(&path, from).exists());

    // With the way clear the same db migrates.
    std::fs::remove_dir_all(&tmp).unwrap();
    let db = Db::open(&path).unwrap();
    assert_eq!(db.get_task("old-1").unwrap().unwrap().status, "done");
    assert_eq!(
        user_version_at(&schema::migration_backup_path(&path, from)),
        from
    );
}

/// Two processes that start on the same db after an upgrade (the service
/// and a command): the db is migrated once, and the copy is the db from
/// before the migration, not one caught half way through it.
#[test]
fn openers_that_start_together_migrate_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    // Schema 9: the last one before `tasks.finished_at` (step 10).
    let from = 9;
    db_at_schema(&path, from);
    let start = std::sync::Arc::new(std::sync::Barrier::new(6));
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let (path, start) = (path.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                let db = Db::open(&path).unwrap();
                db.get_task("old-1").unwrap().unwrap().status
            })
        })
        .collect();
    for h in handles {
        assert_eq!(h.join().unwrap(), "done");
    }
    assert_eq!(user_version_at(&path), CURRENT_SCHEMA_VERSION);
    let bak = schema::migration_backup_path(&path, from);
    assert_eq!(user_version_at(&bak), from);
    assert!(!sqlite_columns(&bak, "tasks")
        .iter()
        .any(|c| c == "finished_at"));
}

/// A step that fails leaves the db at the schema it had, not between two.
#[test]
fn a_failed_step_leaves_the_schema_it_found() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let from = 8;
    db_at_schema(&path, from);
    {
        // Step 10 reads `runs.ended`; without `runs` it fails after step 9
        // has made its table.
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute("DROP TABLE runs", []).unwrap();
    }
    assert!(Db::open(&path).is_err());
    assert_eq!(user_version_at(&path), from);
    assert!(
        !sqlite_has_table(&path, "hub_baseline"),
        "step 9 was rolled back with step 10"
    );
    assert!(!sqlite_columns(&path, "tasks")
        .iter()
        .any(|c| c == "finished_at"));
}

#[test]
fn provider_run_stats_and_usage_by_day_range_preserve_cost_and_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("d-1", "/repo", None).unwrap();

    // 2026-10-14 02:00 UTC is 2026-10-13 in America/New_York.
    let ts_boundary = crate::clock::utc(2026, 10, 14, 2, 0, 0);
    let ts_same = crate::clock::utc(2026, 10, 14, 15, 0, 0);
    let ts_out = crate::clock::utc(2026, 10, 10, 12, 0, 0);

    let r1 = db.start_run("d-1", "claude", "m").unwrap();
    db.finish_run(r1, "success", Some(0)).unwrap();
    db.set_run_times(
        r1,
        &crate::rfc3339::secs(ts_boundary),
        &crate::rfc3339::secs(ts_boundary),
    )
    .unwrap();
    db.insert_usage_at(
        r1,
        None,
        "claude",
        100,
        20,
        500,
        10,
        Some(1.25),
        Some("est"),
        "{}",
        &crate::rfc3339::secs(ts_boundary),
    )
    .unwrap();

    let r2 = db.start_run("d-1", "claude", "m").unwrap();
    db.finish_run(r2, "failed", Some(1)).unwrap();
    db.set_run_times(
        r2,
        &crate::rfc3339::secs(ts_same),
        &crate::rfc3339::secs(ts_same),
    )
    .unwrap();

    // Open run with no outcome yet counts toward runs but not successes.
    let r3 = db.start_run("d-1", "agy", "m").unwrap();
    db.set_run_times(r3, &crate::rfc3339::secs(ts_same), "")
        .unwrap();
    db.insert_usage_at(
        r3,
        None,
        "agy",
        40,
        5,
        0,
        0,
        None,
        Some("plan"),
        "{}",
        &crate::rfc3339::secs(ts_same),
    )
    .unwrap();

    // Out-of-range run must be excluded.
    let r_old = db.start_run("d-1", "claude", "m").unwrap();
    db.finish_run(r_old, "success", Some(0)).unwrap();
    db.set_run_times(
        r_old,
        &crate::rfc3339::secs(ts_out),
        &crate::rfc3339::secs(ts_out),
    )
    .unwrap();
    db.insert_usage_at(
        r_old,
        None,
        "claude",
        999,
        99,
        0,
        0,
        Some(9.99),
        Some("est"),
        "{}",
        &crate::rfc3339::secs(ts_out),
    )
    .unwrap();

    let utc = crate::tz::DisplayTz::parse("UTC").unwrap();
    let ny = crate::tz::DisplayTz::parse("America/New_York").unwrap();

    let run_stats = db
        .provider_run_stats_by_day_range("2026-10-13", "2026-10-14", &utc)
        .unwrap();
    assert_eq!(
        run_stats,
        vec![
            ProviderDayRunStats {
                day: "2026-10-14".into(),
                provider: "agy".into(),
                runs: 1,
                successes: 0,
            },
            ProviderDayRunStats {
                day: "2026-10-14".into(),
                provider: "claude".into(),
                runs: 2,
                successes: 1,
            },
        ]
    );

    let ny_stats = db
        .provider_run_stats_by_day_range("2026-10-13", "2026-10-14", &ny)
        .unwrap();
    assert_eq!(
        ny_stats,
        vec![
            ProviderDayRunStats {
                day: "2026-10-13".into(),
                provider: "claude".into(),
                runs: 1,
                successes: 1,
            },
            ProviderDayRunStats {
                day: "2026-10-14".into(),
                provider: "agy".into(),
                runs: 1,
                successes: 0,
            },
            ProviderDayRunStats {
                day: "2026-10-14".into(),
                provider: "claude".into(),
                runs: 1,
                successes: 0,
            },
        ]
    );

    let usage_cost = db
        .usage_by_day_range_with_cost("2026-10-13", "2026-10-14", &utc)
        .unwrap();
    let claude = usage_cost
        .iter()
        .find(|(u, _)| u.provider == "claude")
        .unwrap();
    assert_eq!(claude.0.day, "2026-10-14");
    assert_eq!(claude.0.input, 100);
    assert_eq!(claude.1, Some(1.25));
    let agy = usage_cost
        .iter()
        .find(|(u, _)| u.provider == "agy")
        .unwrap();
    assert_eq!(agy.0.day, "2026-10-14");
    assert_eq!(agy.0.input, 40);
    assert_eq!(agy.1, None);
}

#[test]
fn migrate_v11_adds_hub_usage_daily_and_keeps_the_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    db_at_schema(&path, 10);
    assert!(!sqlite_has_table(&path, "hub_usage_daily"));
    let db = Db::open(&path).unwrap();
    assert_eq!(user_version_at(&path), CURRENT_SCHEMA_VERSION);
    assert!(sqlite_has_table(&path, "hub_usage_daily"));
    assert_eq!(db.get_task("old-1").unwrap().unwrap().status, "done");
    assert!(db.hub_usage_daily_since("2000-01-01").unwrap().is_empty());
}

#[test]
fn migrate_v12_adds_hub_quota_samples_and_keeps_usage_daily() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    db_at_schema(&path, 11);
    assert!(sqlite_has_table(&path, "hub_usage_daily"));
    assert!(!sqlite_has_table(&path, "hub_quota_samples"));
    let db = Db::open(&path).unwrap();
    assert_eq!(user_version_at(&path), CURRENT_SCHEMA_VERSION);
    assert!(sqlite_has_table(&path, "hub_usage_daily"));
    assert!(sqlite_has_table(&path, "hub_quota_samples"));
    assert!(db.hub_quota_samples_since("").unwrap().is_empty());
    assert_eq!(db.get_task("old-1").unwrap().unwrap().status, "done");
}

#[test]
fn migrate_v13_adds_hub_worker_samples_and_keeps_quota_samples() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    db_at_schema(&path, 12);
    assert!(sqlite_has_table(&path, "hub_quota_samples"));
    assert!(!sqlite_has_table(&path, "hub_worker_samples"));
    let db = Db::open(&path).unwrap();
    assert_eq!(user_version_at(&path), CURRENT_SCHEMA_VERSION);
    assert!(sqlite_has_table(&path, "hub_usage_daily"));
    assert!(sqlite_has_table(&path, "hub_quota_samples"));
    assert!(sqlite_has_table(&path, "hub_worker_samples"));
    assert!(db.hub_worker_samples_since("").unwrap().is_empty());
    assert_eq!(db.get_task("old-1").unwrap().unwrap().status, "done");
}

#[test]
fn migrate_v14_adds_runs_pid_started_and_keeps_legacy_rows_null() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    db_at_schema(&path, 13);
    assert!(!sqlite_columns(&path, "runs")
        .iter()
        .any(|c| c == "pid_started"));
    // Insert a legacy open run row that has only a bare PID.
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO runs (task_key, provider, pid, started) VALUES ('old-1', 'claude', 12345, '2026-12-01T10:00:00.000Z')",
            [],
        )
        .unwrap();
    }
    let db = Db::open(&path).unwrap();
    assert_eq!(user_version_at(&path), CURRENT_SCHEMA_VERSION);
    assert!(sqlite_columns(&path, "runs")
        .iter()
        .any(|c| c == "pid_started"));
    let legacy = db.list_runs(Some("old-1")).unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].pid, Some(12345));
    assert_eq!(legacy[0].pid_started, None);

    // Recording a live child PID stores its OS start token and classifies
    // match, mismatch, missing-token, dead, and none states accurately.
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    let run = db.start_run("old-1", "claude", "").unwrap();
    db.set_run_pid(run, pid).unwrap();
    let row = db.run_by_id(run).unwrap().unwrap();
    assert_eq!(row.pid, Some(i64::from(pid)));
    assert!(
        row.pid_started.as_deref().is_some_and(|s| !s.is_empty()),
        "expected recorded start token: {:?}",
        row.pid_started
    );
    assert_eq!(row.pid_state(), RunPidState::Live);
    assert!(row.pid_live());

    // Mismatched start token -> Gone (PID reused).
    db.set_run_pid_with_token(run, pid, Some("stale-start-token"))
        .unwrap();
    let row = db.run_by_id(run).unwrap().unwrap();
    assert_eq!(row.pid_state(), RunPidState::Gone);
    assert!(!row.pid_live());

    // Missing start token on a live PID -> Unknown (never treated as live).
    db.set_run_pid_with_token(run, pid, None).unwrap();
    let row = db.run_by_id(run).unwrap().unwrap();
    assert_eq!(row.pid_state(), RunPidState::Unknown);
    assert!(!row.pid_live());

    // Missing start token on a dead PID -> Gone.
    db.set_run_pid_with_token(run, 1_999_999_999, None).unwrap();
    let row = db.run_by_id(run).unwrap().unwrap();
    assert_eq!(row.pid_state(), RunPidState::Gone);
    assert!(!row.pid_live());

    // No PID -> None.
    assert_eq!(run_pid_state(None, None), RunPidState::None);
    assert_eq!(run_pid_state(Some(0), Some("1")), RunPidState::None);

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn assistant_usage_counts_only_chat_runs_since() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    for key in ["tg42", "sl_C1_t1-2", "tgbot-task", "demo-1"] {
        db.upsert_task(key, "/r", None).unwrap();
        let run = db.start_run(key, "grok", "").unwrap();
        db.insert_usage(run, None, "grok", 100, 20, 30, 0, None, None, "{}")
            .unwrap();
    }
    let (runs, tokens) = db.assistant_usage_since("2000-01-01T00:00:00").unwrap();
    assert_eq!((runs, tokens), (2, 300), "tg42 and sl_… only");
    assert_eq!(
        db.assistant_usage_since("2999-01-01T00:00:00").unwrap(),
        (0, 0)
    );
}

/// A lane write from a read older than an owner's reassign mark keeps the
/// mark; a write that saw it, sets it, or moves the lane goes through.
#[test]
fn a_stale_lane_write_does_not_clear_a_reassign_mark() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let lane = crate::db::HubLane {
        repo: "acme/app".into(),
        issue: 7,
        lane: "ios".into(),
        intake: "atr:go".into(),
        kind: "proof".into(),
        worker: "m1".into(),
        label: "atr:m1:ios".into(),
        state: "assigned".into(),
        tries: 1,
        ..crate::db::HubLane::default()
    };
    db.hub_replace_issue("acme/app", 7, std::slice::from_ref(&lane))
        .unwrap();
    let read = || db.hub_lanes_for("acme/app", 7).unwrap().remove(0);
    let mut stale = read();
    assert_eq!(db.hub_mark_reassign_worker("m1").unwrap(), 1);
    stale.state = "failed".into();
    stale.detail = "boom".into();
    db.hub_update_lane(&stale).unwrap();
    let now = read();
    assert_eq!(
        (now.state.as_str(), now.detail.as_str(), now.tries),
        ("assigned", HUB_DRAIN_CANCEL_MARK, 0)
    );
    // A write that read the mark may end it.
    let mut seen = read();
    seen.misses = 1;
    seen.detail = "waiting".into();
    db.hub_update_lane(&seen).unwrap();
    assert_eq!(read().detail, "waiting");
    // A stale move to another worker goes through.
    db.hub_mark_reassign_worker("m1").unwrap();
    stale.worker = "m2".into();
    stale.state = "assigned".into();
    db.hub_update_lane(&stale).unwrap();
    assert_eq!(read().worker, "m2");
}

/// A lane read with the reassign mark, which `/undrain` then clears: a write
/// from that read neither restores the mark nor moves the lane.
#[test]
fn a_write_from_a_read_with_a_cleared_mark_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let lane = crate::db::HubLane {
        repo: "acme/app".into(),
        issue: 8,
        lane: "ios".into(),
        intake: "atr:go".into(),
        kind: "proof".into(),
        worker: "m1".into(),
        label: "atr:m1:ios".into(),
        state: "assigned".into(),
        ..crate::db::HubLane::default()
    };
    db.hub_replace_issue("acme/app", 8, std::slice::from_ref(&lane))
        .unwrap();
    db.hub_mark_reassign_worker("m1").unwrap();
    let read = || db.hub_lanes_for("acme/app", 8).unwrap().remove(0);
    let stale = read();
    assert_eq!(stale.seen_detail, HUB_DRAIN_CANCEL_MARK);
    assert_eq!(db.hub_clear_reassign_worker("m1").unwrap(), 1);
    // A pending write keeps the mark it read: not written back.
    let mut pending = stale.clone();
    pending.misses = 1;
    assert!(!db.hub_update_lane_checked(&pending).unwrap());
    assert_eq!((read().detail.as_str(), read().misses), ("", 0));
    // A move from that read does not go through either.
    let mut moved = stale;
    moved.worker = "m2".into();
    moved.detail = "moved from m1".into();
    db.hub_update_lane(&moved).unwrap();
    assert_eq!(read().worker, "m1");
    // A fresh read writes as usual.
    let mut fresh = read();
    fresh.misses = 2;
    db.hub_update_lane(&fresh).unwrap();
    assert_eq!(read().misses, 2);
}

// --- #402: the items tables are not a schema step ---

/// An old db (one schema back, with a finished task) opened by this atr:
/// it migrates as always and has no items tables. The first item makes them
/// without moving `user_version`, so the db stays the schema an atr of this
/// schema (and any older binary that opens it today) reads, the old rows are
/// untouched, and no backup is taken for them.
#[test]
fn items_tables_come_on_first_use_and_leave_the_schema_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let older = CURRENT_SCHEMA_VERSION - 1;
    db_at_schema(&path, older);

    let db = Db::open(&path).unwrap();
    assert_eq!(user_version_at(&path), CURRENT_SCHEMA_VERSION);
    assert!(!super::items::items_tables_exist_for_test(&db));
    // Items off: nothing touches them; reading is safe and makes nothing.
    assert!(db.items_list(false, 10).unwrap().is_empty());
    assert!(!super::items::items_tables_exist_for_test(&db));

    let id = db.item_create("Ship it", "merged", "").unwrap();
    db.item_link(id, crate::items::LinkKind::Task, "old-1")
        .unwrap();
    drop(db);
    assert_eq!(
        user_version_at(&path),
        CURRENT_SCHEMA_VERSION,
        "items are not a schema step"
    );
    assert!(!schema::migration_backup_path(&path, CURRENT_SCHEMA_VERSION).exists());

    // A binary of the same schema without items (the release before this
    // one) opens it, reads its own rows and writes as before.
    let same = Db::open_as_schema(&path, CURRENT_SCHEMA_VERSION, Newer::Refuse).unwrap();
    assert_eq!(same.get_task("old-1").unwrap().unwrap().status, "done");
    same.upsert_task("after", "/repo", None).unwrap();
    drop(same);

    // And this atr still has the item; opening again is idempotent.
    let db = Db::open(&path).unwrap();
    assert_eq!(db.item_get(id).unwrap().unwrap().title, "Ship it");
    assert_eq!(
        db.items_linked_to(crate::items::LinkKind::Task, "old-1")
            .unwrap(),
        vec![id]
    );
    db.item_create("second", "", "").unwrap();
    assert_eq!(db.item_counts().unwrap().open(), 2);
}

/// #479: `held_pool_slots` reads its rows, releases the db lock, and only
/// then looks up branches. While a lookup stalls (a hung `git`), other db
/// readers (`/status`, self-heal) go on at once.
#[test]
fn held_pool_slots_does_not_hold_the_db_lock_across_a_branch_lookup() {
    use std::sync::mpsc;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let db = std::sync::Arc::new(Db::open(&dir.path().join("s.db")).unwrap());
    let wt = "/home/user/repo/.atr/wt/host-a-1";
    db.upsert_task("park-1", "/home/user/repo", None).unwrap();
    db.set_worktree("park-1", wt).unwrap();
    db.set_status("park-1", "waiting").unwrap();

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let inspect = {
        let db = db.clone();
        std::thread::spawn(move || {
            // A stand-in for a stalled `git`: it waits to be let go. If the
            // test fails first, the sender drops and it returns at once.
            let branch_of = |_: &Path| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(30));
                Some("atr/park-1".to_string())
            };
            db.held_pool_slots_with(&branch_of, &|_: &Path, _: &str| true)
        })
    };
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the branch lookup ran");

    let (done_tx, done_rx) = mpsc::channel();
    {
        let db = db.clone();
        std::thread::spawn(move || {
            let tasks = db.list_tasks().unwrap().len();
            db.open_runs().unwrap();
            db.pool_hold_fingerprint().unwrap();
            let _ = done_tx.send(tasks);
        });
    }
    let tasks = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("db readers were blocked behind the branch lookup");
    assert_eq!(tasks, 1);

    release_tx.send(()).unwrap();
    let held = inspect.join().unwrap().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].task, "park-1");
    assert_eq!(held[0].path, wt);
    assert_eq!(held[0].slot, 1);
    assert!(held[0].parked);
}

/// #479: a tree on another task's branch is not held for this one, with
/// the lookup given; a lookup that gave up (unknown) keeps the tree.
#[test]
fn held_pool_slots_unknown_branch_is_treated_like_a_detached_head() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("park-2", "/home/user/repo", None).unwrap();
    db.set_worktree("park-2", "/home/user/repo/.atr/wt/host-a-0")
        .unwrap();
    db.set_status("park-2", "needs_attention").unwrap();
    let work = |_: &Path, _: &str| true;
    let other = db
        .held_pool_slots_with(&|_: &Path| Some("atr/other".into()), &work)
        .unwrap();
    assert!(other.is_empty(), "{other:?}");
    let unknown = db.held_pool_slots_with(&|_: &Path| None, &work).unwrap();
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].task, "park-2");
}

/// A task parked on `path` with undelivered work (as far as the db goes: the
/// tree check is given by the test).
fn park_task(db: &Db, key: &str, path: &Path) {
    db.upsert_task(key, "/repo", None).unwrap();
    db.set_worktree(key, &path.display().to_string()).unwrap();
    db.set_status(key, "waiting").unwrap();
}

#[test]
fn pool_allocation_runs_git_outside_the_db_lock() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let (s0, s1) = claude_slots(dir.path());
    let candidates = [(0u32, s0.as_path()), (1u32, s1.as_path())];
    park_task(&db, "parked-1", &s0);
    db.upsert_task("new-1", "/repo", None).unwrap();
    db.set_status("new-1", "running").unwrap();

    let calls = std::cell::Cell::new(0u32);
    let tree_check = |_: &Path, _: &str| {
        calls.set(calls.get() + 1);
        // A slow git here must not block other db users: the lock is free.
        assert!(db.conn.try_lock().is_ok(), "the db lock is held across git");
        true
    };
    let slot = db
        .allocate_pool_slot_with("new-1", &candidates, None, &[], &tree_check)
        .unwrap();
    assert_eq!(slot, Some(1), "the parked tree keeps slot 0");
    assert!(calls.get() >= 1, "the tree was checked");
    // One check per (tree, task): later rounds use the snapshot.
    assert_eq!(calls.get(), 1);
}

#[test]
fn pool_allocation_revalidates_a_row_that_changed_during_git() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let (s0, s1) = claude_slots(dir.path());
    let candidates = [(0u32, s0.as_path()), (1u32, s1.as_path())];
    park_task(&db, "parked-1", &s0);
    db.upsert_task("new-1", "/repo", None).unwrap();
    db.set_status("new-1", "running").unwrap();

    // While git runs, the parked task is delivered and finishes: its tree no
    // longer holds the slot, whatever git said about the tree.
    let tree_check = |_: &Path, _: &str| {
        db.set_status("parked-1", "done").unwrap();
        true
    };
    let slot = db
        .allocate_pool_slot_with("new-1", &candidates, Some(&s0), &[], &tree_check)
        .unwrap();
    assert_eq!(slot, Some(0), "the slot is free once its holder is done");
}
/// #556 review: a transient start-token read failure at record time is
/// retried a few quick times, and a gone PID stops the retries at once.
#[test]
fn set_run_pid_start_token_read_is_retried() {
    let me = i64::from(std::process::id());
    let mut calls = 0;
    let tok = runs::read_start_token_with(me, |_| {
        calls += 1;
        (calls >= 3).then(|| "tok-1".to_string())
    });
    assert_eq!(tok.as_deref(), Some("tok-1"));
    assert_eq!(calls, 3);

    let mut calls = 0;
    let tok = runs::read_start_token_with(me, |_| {
        calls += 1;
        None
    });
    assert_eq!(tok, None);
    assert!(calls > 1, "a live pid gets more than one attempt");

    let mut calls = 0;
    let tok = runs::read_start_token_with(1_999_999_998, |_| {
        calls += 1;
        None
    });
    assert_eq!(tok, None);
    assert_eq!(calls, 1, "a gone pid is not retried");
}

/// #556 review: a run of this process stored without a start token is
/// backfilled once a later read succeeds, so it is not left `Unknown`.
#[test]
fn backfill_run_pid_token_fills_a_missing_token_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("bf-1", "/r", None).unwrap();
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = child.id();
    let run = db.start_run("bf-1", "claude", "").unwrap();
    db.set_run_pid_with_token(run, pid, None).unwrap();
    assert_eq!(
        db.run_by_id(run).unwrap().unwrap().pid_state(),
        RunPidState::Unknown
    );
    // A different pid than the one recorded is never written.
    assert!(!db.backfill_run_pid_token(run, pid + 1).unwrap());
    assert!(db.backfill_run_pid_token(run, pid).unwrap());
    let row = db.run_by_id(run).unwrap().unwrap();
    assert_eq!(row.pid_state(), RunPidState::Live);
    // An existing token is never overwritten.
    assert!(!db.backfill_run_pid_token(run, pid).unwrap());

    // A closed run is left alone.
    let run2 = db.start_run("bf-1", "claude", "").unwrap();
    db.set_run_pid_with_token(run2, pid, None).unwrap();
    db.finish_run(run2, "failed", Some(1)).unwrap();
    assert!(!db.backfill_run_pid_token(run2, pid).unwrap());
    assert_eq!(db.run_by_id(run2).unwrap().unwrap().pid_started, None);

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn a_claim_follows_the_pin_the_pick_used() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("pin-1", "/tmp/r", None).unwrap();
    db.set_provider_hint("pin-1", "codex").unwrap();
    db.set_provider_session("pin-1", Some("codex"), Some("sid"))
        .unwrap();
    assert!(db.set_provider_pin("pin-1", "claude", None).unwrap());
    assert_eq!(db.task_session("pin-1", "codex").unwrap(), None);
    // The pick saw the old pin: the claim is refused and the task stays queued.
    assert!(!db.claim_task_pinned("pin-1", "codex", "").unwrap());
    assert_eq!(db.get_task("pin-1").unwrap().unwrap().status, "queued");
    assert!(db.claim_task_pinned("pin-1", "claude", "").unwrap());
}

/// #665: a task's spend sums every run since its wall clock started, across
/// providers, without prompt-cache reads; a retry (clock restart) starts over.
#[test]
fn task_spend_sums_runs_and_providers_in_the_clock_window() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("k-1", "/tmp/r", None).unwrap();
    assert_eq!(
        db.task_spend("k-1").unwrap(),
        crate::kill_switch::Totals::default()
    );
    let a = db.start_run("k-1", "claude", "m").unwrap();
    db.insert_usage(
        a,
        None,
        "claude",
        100,
        50,
        9_999,
        7,
        Some(0.5),
        Some("est"),
        "{}",
    )
    .unwrap();
    db.set_run_turns(a, 4).unwrap();
    db.finish_run(a, "run_timeout", None).unwrap();
    let b = db.start_run("k-1", "codex", "m").unwrap();
    db.insert_usage(b, None, "codex", 10, 5, 0, 0, None, Some("plan"), "{}")
        .unwrap();
    db.ensure_run_turn(b).unwrap();
    db.finish_run(b, "failed", None).unwrap();
    // A run with no usage adds nothing.
    let c = db.start_run("k-1", "grok", "m").unwrap();
    db.ensure_run_turn(c).unwrap();
    let spent = db.task_spend("k-1").unwrap();
    assert_eq!(spent.tokens, 165);
    assert!((spent.cost_usd - 0.5).abs() < 1e-9);
    assert_eq!(spent.turns, 5);
    // Another task's runs never count.
    db.upsert_task("k-2", "/tmp/r", None).unwrap();
    assert_eq!(db.task_spend("k-2").unwrap().tokens, 0);
    // A retry restarts the window.
    std::thread::sleep(std::time::Duration::from_millis(5));
    db.restart_task_clock("k-1").unwrap();
    assert_eq!(
        db.task_spend("k-1").unwrap(),
        crate::kill_switch::Totals::default()
    );
}

/// #665: the loop cutoff reads classified runs newest first; unclassified
/// runs (interrupted, marker runs) are skipped.
#[test]
fn past_failures_are_newest_first_and_skip_unclassified_runs() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("k-1", "/tmp/r", None).unwrap();
    let a = db.start_run("k-1", "claude", "m").unwrap();
    db.set_run_failure(a, "failed: boom", Some("t1")).unwrap();
    let _unclassified = db.start_run("k-1", "claude", "m").unwrap();
    let b = db.start_run("k-1", "claude", "m").unwrap();
    db.set_run_failure(b, "", None).unwrap();
    let c = db.start_run("k-1", "claude", "m").unwrap();
    db.set_run_failure(c, "failed: boom", None).unwrap();
    let all = db.past_failures("k-1", None, 10).unwrap();
    let sigs: Vec<&str> = all.iter().map(|r| r.signature.as_str()).collect();
    assert_eq!(sigs, ["failed: boom", "", "failed: boom"]);
    assert_eq!(all[2].progress.as_deref(), Some("t1"));
    let without_c = db.past_failures("k-1", Some(c), 10).unwrap();
    assert_eq!(without_c.len(), 2);
}

/// #665: a task's own limits survive a reload of the row.
#[test]
fn task_kill_switch_column_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("k-1", "/tmp/r", None).unwrap();
    assert!(db.get_task("k-1").unwrap().unwrap().kill_switch.is_off());
    let l = crate::kill_switch::Limits {
        max_tokens: Some(500),
        max_repeated_failures: Some(2),
        ..Default::default()
    };
    db.set_task_kill_switch("k-1", &l).unwrap();
    assert_eq!(db.get_task("k-1").unwrap().unwrap().kill_switch, l);
}

/// #665: a follow-up's keys merge into the task's limits; the rest stay.
#[test]
fn merge_task_kill_switch_keeps_unnamed_keys() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("k-1", "/tmp/r", None).unwrap();
    let tokens = crate::kill_switch::Limits {
        max_tokens: Some(400),
        ..Default::default()
    };
    let turns = crate::kill_switch::Limits {
        max_turns_total: Some(40),
        max_tokens: Some(0),
        ..Default::default()
    };
    db.merge_task_kill_switch("k-1", &tokens).unwrap();
    db.merge_task_kill_switch("k-1", &turns).unwrap();
    let got = db.get_task("k-1").unwrap().unwrap().kill_switch;
    assert_eq!(got.max_tokens, Some(400));
    assert_eq!(got.max_turns_total, Some(40));
    // An unknown task is a no-op, not an error.
    db.merge_task_kill_switch("nope", &tokens).unwrap();
}

/// #665: history cleanup keeps the current window of a task that can still
/// start, so its spend survives; a finished task's old runs go.
#[test]
fn prune_runs_keeps_the_current_window_of_a_startable_task() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let old = |key: &str| {
        db.upsert_task(key, "/repo", None).unwrap();
        let rid = db.start_run(key, "claude", "m").unwrap();
        db.insert_usage(rid, None, "claude", 300, 100, 0, 0, None, None, "{}")
            .unwrap();
        db.finish_run(rid, "failed", Some(1)).unwrap();
        db.set_run_times(rid, "2025-01-01T00:00:00Z", "2025-01-01T00:01:00Z")
            .unwrap();
    };
    old("live");
    old("done");
    db.set_status("done", "waiting").unwrap();
    db.set_status("live", "failed").unwrap();
    assert_eq!(db.prune_runs("2026-01-01T00:00:00Z", true).unwrap(), 1);
    assert_eq!(db.prune_runs("2026-01-01T00:00:00Z", false).unwrap(), 1);
    assert_eq!(db.task_spend("live").unwrap().tokens, 400);
    assert_eq!(db.task_spend("done").unwrap().tokens, 0);
    // Once the window moves on, the old run is history like any other.
    db.restart_task_clock("live").unwrap();
    assert_eq!(db.prune_runs("2026-01-01T00:00:00Z", false).unwrap(), 1);
}

/// #665: runs from before schema 15 that used tokens count one turn each, so
/// a window open across the upgrade keeps its turn total.
#[test]
fn migrate_v15_backfills_one_turn_for_usage_bearing_runs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    db_at_schema(&path, 14);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        for (id, tokens) in [(1, 120), (2, 0), (3, 80)] {
            conn.execute(
                "INSERT INTO runs (id, task_key, provider, started, ended)
                 VALUES (?1, 'old-1', 'claude', '2026-12-01T10:00:00.000Z',
                         '2026-12-01T10:05:00.000Z')",
                [id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO usage (run_id, provider, input, output, recorded)
                 VALUES (?1, 'claude', ?2, 0, '2026-12-01T10:05:00.000Z')",
                [id, tokens],
            )
            .unwrap();
        }
    }
    let db = Db::open(&path).unwrap();
    db.upsert_task("old-1", "/repo", None).unwrap();
    assert_eq!(db.task_spend("old-1").unwrap().turns, 2);
}

/// #673: schema 16 gives every chat session row (and every other task row)
/// a `bot` column; rows from before it belong to the default assistant.
#[test]
fn migrate_v16_assigns_existing_chats_to_the_default_bot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    db_at_schema(&path, 15);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute(
            "INSERT INTO tasks (key, status, created, updated) VALUES ('tg42', 'waiting', ?1, ?1)",
            ["2026-12-01T10:00:00.000Z"],
        )
        .unwrap();
    }
    let db = Db::open(&path).unwrap();
    assert_eq!(user_version_at(&path), 16);
    assert_eq!(
        db.task_bot("tg42").unwrap().as_deref(),
        Some(crate::config::DEFAULT_BOT)
    );
    assert_eq!(
        db.task_bot("old-1").unwrap().as_deref(),
        Some(crate::config::DEFAULT_BOT)
    );
    assert_eq!(db.task_bot("missing").unwrap(), None);
    db.set_task_bot("tg42", "alpha").unwrap();
    assert_eq!(db.task_bot("tg42").unwrap().as_deref(), Some("alpha"));
    let run = db.start_run("tg42", "claude", "m").unwrap();
    assert_eq!(db.run_bot(run).unwrap().as_deref(), Some(""));
    let run = db
        .try_start_run_as("tg42", "claude", "m", 4, "alpha")
        .unwrap()
        .unwrap();
    assert_eq!(db.run_bot(run).unwrap().as_deref(), Some("alpha"));
    drop(db);
    // Opening again runs nothing twice.
    let db = Db::open(&path).unwrap();
    assert_eq!(db.task_bot("tg42").unwrap().as_deref(), Some("alpha"));
}

/// #673: items and automations made before the roster get a `bot` column on
/// their next write, every old row on the default assistant.
#[test]
fn items_and_automations_from_before_the_roster_belong_to_the_default_bot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let db = Db::open(&path).unwrap();
    {
        let conn = db.lock();
        conn.execute_batch(
            r#"
            CREATE TABLE items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                title TEXT NOT NULL,
                done_means TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'in_progress',
                question TEXT NOT NULL DEFAULT '',
                options TEXT NOT NULL DEFAULT '[]',
                origin TEXT NOT NULL DEFAULT '',
                created TEXT NOT NULL,
                updated TEXT NOT NULL,
                closed_at TEXT
            );
            CREATE TABLE item_links (item_id INTEGER NOT NULL, kind TEXT NOT NULL,
                ref TEXT NOT NULL, added TEXT NOT NULL, PRIMARY KEY (item_id, kind, ref));
            CREATE TABLE item_comments (id INTEGER PRIMARY KEY AUTOINCREMENT,
                item_id INTEGER NOT NULL, at TEXT NOT NULL, author TEXT NOT NULL, body TEXT NOT NULL);
            INSERT INTO items (title, created, updated) VALUES ('old item', 'x', 'x');
            CREATE TABLE automations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT NOT NULL,
                spec TEXT NOT NULL DEFAULT '',
                text TEXT NOT NULL DEFAULT '',
                origin TEXT NOT NULL DEFAULT '',
                state TEXT NOT NULL DEFAULT 'active',
                next_at TEXT,
                fired_at TEXT,
                fired_count INTEGER NOT NULL DEFAULT 0,
                created TEXT NOT NULL,
                updated TEXT NOT NULL
            );
            INSERT INTO automations (kind, text, created, updated) VALUES ('remind', 'old', 'x', 'x');
            "#,
        )
        .unwrap();
    }
    db.item_create("new item", "", "tg:42").unwrap();
    db.automation_create(crate::automations::Kind::Remind, "", "new", "tg:42", None)
        .unwrap();
    let conn = db.lock();
    for table in ["items", "automations"] {
        let bots: Vec<String> = conn
            .prepare(&format!("SELECT bot FROM {table} ORDER BY id"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(bots, vec!["", ""], "{table}");
    }
}

/// #673: adding the `bot` column twice (two processes racing on one db) is
/// not an error, and only the two roster tables are accepted.
#[test]
fn ensure_bot_column_is_idempotent_and_takes_only_its_tables() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.item_create("x", "", "tg:42").unwrap();
    let conn = db.lock();
    super::ensure_bot_column(&conn, "items").unwrap();
    super::ensure_bot_column(&conn, "items").unwrap();
    assert!(super::ensure_bot_column(&conn, "tasks; DROP TABLE tasks").is_err());
}
