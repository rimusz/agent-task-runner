//! #525: chat placement from fake worker reports, and the "thinking" text.

use super::*;

fn entry(name: &str, url: &str) -> WorkerEntry {
    WorkerEntry {
        name: name.into(),
        label: format!("atr:{name}"),
        status_url: url.into(),
        local: false,
        capabilities: vec![],
        preferred_capabilities: vec![],
        proof: true,
        daytime_only: false,
        window: None,
        window_raw: String::new(),
        runner_lock: false,
        enabled: true,
        drain: false,
        hold: false,
        aliases: vec![],
        timezone: String::new(),
        weekends: true,
    }
}

/// A worker's `/status` as it reports its host: 1-minute `load` on `cores`,
/// `avail` MiB available, and the gate's `waiting` reason, if any.
fn report(load: f64, cores: u32, avail: u64, waiting: Option<&str>) -> Value {
    json!({
        "tasks": [],
        "host": {
            "enabled": true,
            "load": load,
            "cores": cores,
            "waiting": waiting,
            "compute": {
                "cores": cores,
                "load1": load,
                "available_memory_mb": avail,
                "total_memory_mb": 65536,
            },
            "limits": {"enabled": true, "max_load": 1.0},
        }
    })
}

fn view(name: &str, url: &str, status: Value) -> View {
    View {
        worker: entry(name, url),
        status: Some(status),
        error: String::new(),
        misses: 0,
    }
}

const REMOTE: &str = "https://host-a.example.com/status";
const REMOTE_B: &str = "https://host-b.example.com/status";
const LOCAL: &str = "http://127.0.0.1:7420/status";

fn hosts(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn placed(views: &[View], order: &[&str], last: Option<&str>) -> Placed {
    place(views, &hosts(order), last, &[], 0.85).expect("a worker")
}

#[test]
fn a_busy_worker_is_skipped_and_an_idle_one_is_chosen() {
    let views = vec![
        view(
            "busy",
            REMOTE,
            report(
                14.0,
                8,
                4096,
                Some("CPU load 14.00 on 8 cores > 1.00 per core"),
            ),
        ),
        view("idle", REMOTE_B, report(0.4, 8, 30000, None)),
    ];
    let p = placed(&views, &[LEAST_LOADED], None);
    assert_eq!(p.worker.name, "idle");
    assert_eq!(p.busy, None);
    // Busy by its CPU alone (no gate reason): still skipped.
    let views = vec![
        view("hot", REMOTE, report(12.0, 8, 30000, None)),
        view("cool", REMOTE_B, report(1.0, 8, 30000, None)),
    ];
    assert_eq!(placed(&views, &[LEAST_LOADED], None).worker.name, "cool");
    let load = chat_load(&views[0], 0.85);
    assert_eq!(
        load.busy.as_deref(),
        Some("CPU load 12.00 on 8 cores > 1.00 per core")
    );
}

#[test]
fn affinity_holds_while_the_last_worker_is_not_busy() {
    let views = vec![
        view("a", REMOTE, report(3.0, 8, 20000, None)),
        view("b", REMOTE_B, report(0.1, 8, 60000, None)),
    ];
    // `a` is heavier than `b` but not busy: the chat stays on its warm session.
    let p = placed(&views, &[LEAST_LOADED], Some("a"));
    assert_eq!(p.worker.name, "a");
    assert!(p.left.is_none());
    // Once `a` is busy the turn moves, and says why.
    let views = vec![
        view(
            "a",
            REMOTE,
            report(13.0, 8, 2000, Some("available memory 2000 MiB < 4096 MiB")),
        ),
        view("b", REMOTE_B, report(0.1, 8, 60000, None)),
    ];
    let p = placed(&views, &[LEAST_LOADED], Some("a"));
    assert_eq!(p.worker.name, "b");
    assert_eq!(
        p.left,
        Some(("a".into(), "available memory 2000 MiB < 4096 MiB".into()))
    );
    // A last worker that is down: the turn moves and says so.
    let mut down = views.clone();
    down[0] = view("a", REMOTE, report(0.1, 8, 60000, None));
    down[0].error = "timed out".into();
    down[0].misses = 3;
    let p = placed(&down, &[LEAST_LOADED], Some("a"));
    assert_eq!(p.worker.name, "b");
    assert_eq!(p.left, Some(("a".into(), "not answering".into())));
}

#[test]
fn the_hub_host_comes_first_when_listed_and_not_busy() {
    let views = vec![
        view("remote", REMOTE, report(0.1, 8, 60000, None)),
        view("local", LOCAL, report(2.0, 8, 20000, None)),
    ];
    let p = placed(&views, &[HUB, LEAST_LOADED], None);
    assert_eq!(p.worker.name, "local", "hub first, even if heavier");
    // Busy on the hub's host: the next entry takes it.
    let views = vec![
        view("remote", REMOTE, report(0.1, 8, 60000, None)),
        view(
            "local",
            LOCAL,
            report(9.0, 8, 20000, Some("host gate cooldown (40s remaining)")),
        ),
    ];
    let p = placed(&views, &[HUB, LEAST_LOADED], Some("local"));
    assert_eq!(p.worker.name, "remote");
    assert_eq!(
        p.left,
        Some(("local".into(), "host gate cooldown (40s remaining)".into()))
    );
    // Only `hub` listed and it is busy: it still runs there (the owner asked
    // for that host), and the turn knows it is busy.
    let p = placed(&views, &[HUB], None);
    assert_eq!(p.worker.name, "local");
    assert!(p.busy.is_some());
    // No worker on the hub's host: the lightest one.
    let views = vec![
        view("a", REMOTE, report(4.0, 8, 60000, None)),
        view("b", REMOTE_B, report(0.5, 8, 60000, None)),
    ];
    assert_eq!(placed(&views, &[HUB], None).worker.name, "b");
}

#[test]
fn a_named_worker_and_every_one_busy() {
    let views = vec![
        view("a", REMOTE, report(0.1, 8, 60000, None)),
        view("b", REMOTE_B, report(0.5, 8, 60000, None)),
    ];
    assert_eq!(placed(&views, &["b", LEAST_LOADED], None).worker.name, "b");
    // All busy: the lightest one, with its reason.
    let views = vec![
        view(
            "a",
            REMOTE,
            report(
                15.0,
                8,
                60000,
                Some("CPU load 15.00 on 8 cores > 1.00 per core"),
            ),
        ),
        view(
            "b",
            REMOTE_B,
            report(
                10.0,
                8,
                60000,
                Some("CPU load 10.00 on 8 cores > 1.00 per core"),
            ),
        ),
    ];
    let p = placed(&views, &[LEAST_LOADED], None);
    assert_eq!(p.worker.name, "b");
    assert_eq!(
        p.busy.as_deref(),
        Some("CPU load 10.00 on 8 cores > 1.00 per core")
    );
    // Skipped (did not answer just now) and none left.
    assert!(place(
        &views,
        &hosts(&[LEAST_LOADED]),
        None,
        &hosts(&["a", "b"]),
        0.85
    )
    .is_none());
    // A held worker only when no other is up.
    let mut held = vec![
        view("a", REMOTE, report(0.1, 8, 60000, None)),
        view("b", REMOTE_B, report(5.0, 8, 60000, None)),
    ];
    held[0].worker.drain = true;
    assert_eq!(placed(&held, &[LEAST_LOADED], None).worker.name, "b");
}

#[test]
fn memory_breaks_a_tie_and_an_older_report_ranks_last() {
    let views = vec![
        view("old", REMOTE, json!({"tasks": []})),
        view("small", REMOTE_B, report(1.0, 8, 4000, None)),
        view("big", LOCAL, report(1.0, 8, 40000, None)),
    ];
    assert_eq!(placed(&views, &[LEAST_LOADED], None).worker.name, "big");
    let old = chat_load(&views[0], 0.85);
    assert_eq!(old.busy, None);
    assert_eq!(old.load_milli, u64::MAX);
    // A host gate turned off: its stale reason does not make it busy.
    let mut off = report(0.1, 8, 4000, Some("old reason"));
    off["host"]["enabled"] = json!(false);
    assert_eq!(chat_load(&view("x", REMOTE, off), 0.85).busy, None);
}

#[test]
fn the_thinking_message_says_queued_or_running_and_where_it_moved_from() {
    assert_eq!(
        state_text(
            "Atr",
            "host-a",
            TurnState::Queued(Some("waiting: CPU load 12.00 on 8 cores > 1.00 per core")),
            None
        ),
        "⏳ queued on worker host-a: CPU load 12.00 on 8 cores > 1.00 per core"
    );
    assert_eq!(
        state_text("Atr", "host-a", TurnState::Queued(None), None),
        "⏳ queued on worker host-a…"
    );
    assert_eq!(
        state_text("Atr", "host-a", TurnState::Behind, None),
        "⏳ queued behind the current reply on worker host-a…"
    );
    let running = state_text(
        "Atr",
        "host-b",
        TurnState::Running,
        Some((
            "host-a",
            "queued 61s: CPU load 12.00 on 8 cores > 1.00 per core",
        )),
    );
    assert_eq!(
        running,
        "⏳ Atr is thinking… (worker host-b)\nmoved from worker host-a (queued 61s: CPU load 12.00 on 8 cores > 1.00 per core)"
    );
    // The hub's bot shows these as they are, not as a plain "thinking".
    assert!(!crate::telegram::is_working_text(&running));
    assert!(crate::telegram::is_working_text(
        &crate::telegram::interim_working_text(Some("Atr"))
    ));
    assert!(!crate::telegram::is_working_text(
        crate::telegram::INTERIM_QUEUED_TEXT
    ));
}

#[test]
fn a_turn_row_is_read_from_the_workers_status() {
    let st = json!({
        "tasks": [{"key": "tg42", "status": "queued"}, {"key": "x", "status": "running"}],
        "groups": {"waiting": [{"key": "tg42", "why": "waiting: CPU load high"}]}
    });
    assert_eq!(
        row_of(&st, "tg42"),
        Some(("queued".into(), Some("waiting: CPU load high".into())))
    );
    assert_eq!(row_of(&st, "x"), Some(("running".into(), None)));
    assert_eq!(row_of(&st, "tg7"), None);
}

#[test]
fn assistant_hosts_parse_and_check() {
    let load = |extra: &str| {
        let raw: crate::hub_config::RawHub =
            toml::from_str(&format!("enabled = true\n{extra}")).unwrap();
        crate::hub_config::parse_hub(raw)
    };
    let cfg = load("assistant_hosts = [\" Hub-Host \", \"least-loaded\", \"m2\"]").unwrap();
    assert_eq!(cfg.assistant_hosts, hosts(&[HUB, LEAST_LOADED, "m2"]));
    assert_eq!(cfg.assistant_move_after, Duration::from_secs(60));
    let cfg = load("assistant_move_after = \"0\"").unwrap();
    assert!(cfg.assistant_hosts.is_empty());
    assert!(cfg.assistant_move_after.is_zero());
    assert_eq!(
        load("assistant_move_after = \"90s\"")
            .unwrap()
            .assistant_move_after,
        Duration::from_secs(90)
    );
    assert!(load("assistant_hosts = [\"hub\", \"hub-host\"]").is_err());
    assert!(load("assistant_hosts = [\" \"]").is_err());
    assert!(load("assistant_move_after = \"soon\"").is_err());
}

#[test]
fn a_lost_answer_is_read_again_before_anything_moves() {
    assert!(ambiguous(
        "no answer from worker m1 at http://x (timed out); it may or may not have done it. Check /status before trying again."
    ));
    assert!(!ambiguous(
        "worker m1 refused it (its run has started). The turn stays there."
    ));
    // After a lost chat answer: the new worker lists the turn, or a run of
    // it started since the hub sent it, so it took it; the read failed, not
    // known (the turn is not handed back blind).
    let sent = 1_800_000_000;
    assert_eq!(took_it(Some(Some(("queued", ""))), sent), Some(true));
    assert_eq!(took_it(Some(Some(("running", ""))), sent), Some(true));
    assert_eq!(
        took_it(Some(Some(("waiting", "2027-01-15T08:00:00Z"))), sent),
        Some(true),
        "it ran already"
    );
    assert_eq!(
        took_it(Some(Some(("waiting", "2020-01-01T00:00:00Z"))), sent),
        Some(false)
    );
    assert_eq!(took_it(Some(None), sent), Some(false));
    assert_eq!(took_it(None, sent), None);
}

#[test]
fn a_drop_refusal_keeps_the_turn_only_when_it_ran_or_the_worker_is_older() {
    assert!(stays(
        "worker m1 refused it (its run has started). The turn stays there."
    ));
    assert!(stays(
        "worker m1 refused it (it already ran). The turn stays there."
    ));
    assert!(stays(
        "worker m1 refused it (bad request: unknown variant `move`). The turn stays there."
    ));
    // A blip or a key problem: tried again after another wait.
    assert!(!stays(
        "worker m1 is not reachable at http://x (connection refused). The turn stays there."
    ));
    assert!(!stays("worker m1 refused the key: …"));
    assert!(!stays("worker m1 refused it (it is waiting, not queued)."));
}

#[test]
fn move_texts_carry_the_mark() {
    assert_eq!(parse_move(""), Some((1, false)));
    assert_eq!(parse_move("again"), Some((1, true)));
    assert_eq!(parse_move(&move_text(1712, false)), Some((1712, false)));
    assert_eq!(parse_move(&move_text(1712, true)), Some((1712, true)));
    assert_eq!(parse_move("0"), None);
    assert_eq!(parse_move("again -3"), None);
    assert_eq!(parse_move("later"), None);
}
