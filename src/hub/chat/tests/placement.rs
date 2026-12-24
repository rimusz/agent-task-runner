//! #525 over real HTTP: with `[hub] assistant_hosts` the hub places each
//! chat turn by the load the workers report, shows on the "thinking"
//! message whether it is queued (and why) or running, and moves a turn that
//! waited too long on a busy worker to an idle one.

use super::layouts::remote;
use super::*;
use crate::app::RunState;
use crate::db::Db;

const ASSISTANT: &str = "[telegram.assistant]\nenabled = true\nprovider = \"claude\"\n";

/// A worker's `/status` as the hub reads it: its host, and its tasks.
fn report(load: f64, waiting: Option<&str>, tasks: Value, groups: Value) -> Value {
    json!({
        "tasks": tasks,
        "groups": groups,
        "host": {
            "enabled": true, "load": load, "cores": 8, "waiting": waiting,
            "compute": {"cores": 8, "load1": load, "available_memory_mb": 30000},
            "limits": {"enabled": true, "max_load": 1.0},
        }
    })
}

fn seen(m: &Mesh, worker: &str, status: Value) {
    m.hub
        .fleet
        .hub_view
        .note(worker, Ok(&status), jiff::Timestamp::now());
}

fn turn(m: &Mesh) -> Option<crate::hub_chat::placement::Turn> {
    m.hub
        .db
        .meta_get("hub_assistant_turn:42")
        .unwrap()
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn age_turn(m: &Mesh, secs: i64) {
    let mut t = turn(m).expect("a turn the hub tends");
    t.at -= secs;
    t.first -= secs;
    t.posted -= secs;
    m.hub
        .db
        .meta_set("hub_assistant_turn:42", &serde_json::to_string(&t).unwrap())
        .unwrap();
}

fn hub_sent(m: &Mesh, needle: &str) -> bool {
    m.hub_tg.lock().unwrap().iter().any(|b| b.contains(needle))
}

#[test]
fn a_turn_is_placed_by_load_shown_queued_then_moved_and_running() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    {
        let mut cfg = m.hub.config.write();
        cfg.hub.assistant_hosts = vec!["least_loaded".into()];
        cfg.hub.assistant_move_after = std::time::Duration::ZERO;
    }
    // m2 is busy, m1 idle: the turn goes to m1 and says it is thinking there.
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(
        &m,
        "m2",
        report(
            12.0,
            Some("CPU load 12.00 on 8 cores > 1.00 per core"),
            json!([]),
            json!({}),
        ),
    );
    let outs = say(&m.hub, &tg_msg("hello there"));
    let thinking = outs
        .iter()
        .find(|o| o.text.starts_with(crate::telegram::INTERIM_PREFIX))
        .unwrap_or_else(|| panic!("{outs:?}"));
    assert!(
        thinking.text.starts_with("⏳ ") && thinking.text.ends_with(" is thinking… (worker m1)"),
        "{}",
        thinking.text
    );
    assert!(m.worker.db.get_task("tg42").unwrap().is_some());
    assert!(m2.shared.db.get_task("tg42").unwrap().is_none());
    assert_eq!(turn(&m).unwrap().worker, "m1");
    for o in outs {
        crate::telegram::send_outgoing_for_test(&m.hub.config, &m.hub.db, o);
    }
    // Sent as it is, not rewritten to a plain "thinking".
    assert!(hub_sent(&m, "(worker m1)"));

    // m1 got busy and the turn waits there: the message says so, in place.
    // assistant_move_after = 0: it is never moved.
    let busy = "CPU load 14.00 on 8 cores > 1.00 per core";
    let queued_on_m1 = || {
        report(
            14.0,
            Some(busy),
            json!([{"key": "tg42", "status": "queued"}]),
            json!({"waiting": [{"key": "tg42", "why": format!("waiting: {busy}")}]}),
        )
    };
    seen(&m, "m1", queued_on_m1());
    seen(&m, "m2", report(0.2, None, json!([]), json!({})));
    age_turn(&m, 120);
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(hub_sent(&m, &format!("queued on worker m1: {busy}")));
    assert_eq!(turn(&m).unwrap().worker, "m1");
    assert!(m2.shared.db.get_task("tg42").unwrap().is_none());

    // With a move limit, a turn queued longer than it moves to idle m2: m1
    // drops it (not started), m2 gets the same message.
    m.hub.config.write().hub.assistant_move_after = std::time::Duration::from_secs(60);
    seen(&m, "m1", queued_on_m1());
    seen(&m, "m2", report(0.2, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).expect("still tended");
    assert_eq!(t.worker, "m2", "{t:?}");
    assert_eq!(t.from, "m1");
    assert_eq!(t.moves, 1);
    let left = m.worker.db.get_task("tg42").unwrap().unwrap();
    assert_eq!(left.status, "waiting");
    assert!(m.worker.db.pending_messages("tg42").unwrap().is_empty());
    let pending = m2.shared.db.pending_messages("tg42").unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].body.contains("hello there"), "{pending:?}");
    assert!(hub_sent(&m, "moved from worker m1 (queued"));
    assert_eq!(
        m.hub
            .db
            .meta_get("hub_assistant_worker")
            .unwrap()
            .as_deref(),
        Some("m2")
    );

    // Its run starts on m2: the message says it is thinking there. The hub
    // tends it until the answer takes the message's place.
    seen(
        &m,
        "m2",
        report(
            0.3,
            None,
            json!([{"key": "tg42", "status": "running"}]),
            json!({}),
        ),
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(hub_sent(&m, "is thinking… (worker m2)"));
    assert_eq!(turn(&m).unwrap().worker, "m2");
    let hcfg = m.hub.config.read().telegram.clone();
    crate::telegram::end_hub_interim(&m.hub.db, &hcfg, 42, None);
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).is_none());
}

#[test]
fn a_turn_that_started_stays_and_an_answer_ends_the_tending() {
    let m = mesh_with(ASSISTANT);
    let _m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["m1".into(), "least_loaded".into()];
    seen(&m, "m1", report(3.0, None, json!([]), json!({})));
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    let outs = say(&m.hub, &tg_msg("first"));
    assert!(
        outs.iter()
            .any(|o| o.text.ends_with(" is thinking… (worker m1)")),
        "a named worker first, though heavier: {outs:?}"
    );
    for o in outs {
        crate::telegram::send_outgoing_for_test(&m.hub.config, &m.hub.db, o);
    }
    // The worker side refuses to drop a turn that is not queued.
    m.worker.db.set_status("tg42", "running").unwrap();
    assert!(crate::hub_chat::placement::release_queued(
        &m.worker.db,
        &m.worker.run,
        "tg42",
        1,
        false
    )
    .is_err());
    m.worker.db.set_status("tg42", "queued").unwrap();
    // The hub's view says queued, but m1 started it meanwhile: it stays.
    m.worker.run.inflight.lock().unwrap().insert(
        "tg42".into(),
        crate::app::InFlight {
            provider: "claude".into(),
            pid: 0,
            run_id: 0,
            kill: Arc::new(Mutex::new(None)),
            shadow: false,
        },
    );
    seen(
        &m,
        "m1",
        report(
            14.0,
            Some("CPU load high"),
            json!([{"key": "tg42", "status": "queued"}]),
            json!({}),
        ),
    );
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    age_turn(&m, 90);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert_eq!(t.worker, "m1");
    assert!(t.stay, "{t:?}");
    assert!(hub_sent(&m, "queued on worker m1: CPU load high"));
    // Its answer takes the "thinking" message's place: tending ends.
    let hcfg = m.hub.config.read().telegram.clone();
    crate::telegram::end_hub_interim(&m.hub.db, &hcfg, 42, None);
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).is_none());
}

#[test]
fn without_assistant_hosts_nothing_changes() {
    let m = mesh_with(ASSISTANT);
    let outs = say(&m.hub, &tg_msg("hello there"));
    assert!(
        outs[0].text.contains("The assistant runs on worker m1"),
        "{outs:?}"
    );
    assert!(
        outs.iter().all(|o| !o.text.contains("(worker m1)")),
        "{outs:?}"
    );
    assert!(turn(&m).is_none());
}

fn send_all(m: &Mesh, outs: Vec<Outgoing>) {
    for o in outs {
        crate::telegram::send_outgoing_for_test(&m.hub.config, &m.hub.db, o);
    }
}

fn bodies(db: &Db) -> Vec<String> {
    db.pending_messages("tg42")
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect()
}

fn running_on(run_state: &RunState) {
    run_state.inflight.lock().unwrap().insert(
        "tg42".into(),
        crate::app::InFlight {
            provider: "claude".into(),
            pid: 0,
            run_id: 0,
            kill: Arc::new(Mutex::new(None)),
            shadow: false,
        },
    );
}

#[test]
fn a_follow_up_joins_the_queued_turn_and_a_move_carries_both() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(
        &m,
        "m2",
        report(9.0, Some("CPU load high"), json!([]), json!({})),
    );
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    // m2 is now the lighter one, but the chat's turn waits on m1: the
    // follow-up joins it there, one session.
    seen(&m, "m1", report(3.0, None, json!([]), json!({})));
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    let outs = say(&m.hub, &tg_msg("second message"));
    assert!(
        outs.iter().any(|o| o.text == "⏳ queued on worker m1…"),
        "{outs:?}"
    );
    send_all(&m, outs);
    assert_eq!(bodies(&m.worker.db), ["first message", "second message"]);
    assert!(bodies(&m2.shared.db).is_empty());
    assert_eq!(turn(&m).unwrap().worker, "m1");
    // m1 gets busy; the turn moves with both messages, in order, as one.
    seen(
        &m,
        "m1",
        report(
            14.0,
            Some("CPU load high"),
            json!([{"key": "tg42", "status": "queued"}]),
            json!({}),
        ),
    );
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    age_turn(&m, 90);
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert_eq!(turn(&m).unwrap().worker, "m2");
    assert_eq!(bodies(&m2.shared.db), ["first message\n\nsecond message"]);
    assert!(bodies(&m.worker.db).is_empty(), "none stranded on m1");
}

#[test]
fn a_follow_up_behind_a_running_reply_stays_behind_then_moves() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first")));
    // m1 runs the first reply; a follow-up waits behind it there.
    running_on(&m.worker.run);
    let outs = say(&m.hub, &tg_msg("second"));
    assert!(
        outs.iter()
            .any(|o| o.text == "⏳ queued behind the current reply on worker m1…"),
        "{outs:?}"
    );
    send_all(&m, outs);
    let running = || {
        report(
            0.5,
            None,
            json!([{"key": "tg42", "status": "running"}]),
            json!({}),
        )
    };
    seen(&m, "m1", running());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).expect("still tended while behind");
    assert!(t.behind && t.worker == "m1", "{t:?}");
    assert!(t.shown.starts_with("⏳ queued behind"), "{}", t.shown);
    // The first reply ended; the follow-up is queued on a busy m1. Its own
    // wait starts now, and past the limit it moves.
    m.worker.run.inflight.lock().unwrap().clear();
    m.worker.db.set_status("tg42", "queued").unwrap();
    let busy = || {
        report(
            14.0,
            Some("CPU load high"),
            json!([{"key": "tg42", "status": "queued"}]),
            json!({}),
        )
    };
    seen(&m, "m1", busy());
    age_turn(&m, 600);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.behind && t.worker == "m1", "the wait restarts: {t:?}");
    assert!(
        t.shown.contains("queued on worker m1: CPU load high"),
        "{}",
        t.shown
    );
    age_turn(&m, 90);
    seen(&m, "m1", busy());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert_eq!(turn(&m).unwrap().worker, "m2");
    assert_eq!(bodies(&m2.shared.db), ["first\n\nsecond"]);
}

#[test]
fn a_follow_up_during_a_running_reply_stays_on_that_busy_worker() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first")));
    // The reply runs on m1, which is busy now; m2 is idle. The hub has seen
    // it running a few times.
    running_on(&m.worker.run);
    seen(
        &m,
        "m1",
        report(
            14.0,
            Some("CPU load high"),
            json!([{"key": "tg42", "status": "running"}]),
            json!({}),
        ),
    );
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert_eq!(turn(&m).expect("tended while running").worker, "m1");
    // A follow-up joins the reply in progress on m1, not a fresh session.
    let outs = say(&m.hub, &tg_msg("second"));
    assert!(
        outs.iter()
            .any(|o| o.text == "⏳ queued behind the current reply on worker m1…"),
        "{outs:?}"
    );
    send_all(&m, outs);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.behind && t.worker == "m1", "{t:?}");
    assert!(m2.shared.db.get_task("tg42").unwrap().is_none());
}

#[test]
fn a_move_the_new_worker_refuses_goes_back_whole() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    send_all(&m, say(&m.hub, &tg_msg("second message")));
    // m2 now holds another key: it refuses the turn.
    let key = m2
        .shared
        .config
        .read()
        .hub_report
        .command_token_file
        .clone()
        .expect("m2 key file");
    std::fs::write(&key, "another-key-0123456789\n").unwrap();
    seen(
        &m,
        "m1",
        report(
            14.0,
            Some("CPU load high"),
            json!([{"key": "tg42", "status": "queued"}]),
            json!({}),
        ),
    );
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    age_turn(&m, 90);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m1" && t.stay && t.moves == 0, "{t:?}");
    // One request was refused: nothing on m2, every message back on m1 as
    // it was (#538: taken back by the drop's mark, not sent again), in
    // order and pending together (one turn), waiting there again.
    assert!(bodies(&m2.shared.db).is_empty());
    assert_eq!(bodies(&m.worker.db), ["first message", "second message"]);
    assert_eq!(
        m.worker.db.get_task("tg42").unwrap().unwrap().status,
        "queued"
    );
}

fn set_turn(m: &Mesh, f: impl FnOnce(&mut crate::hub_chat::placement::Turn)) {
    let mut t = turn(m).unwrap();
    f(&mut t);
    m.hub
        .db
        .meta_set("hub_assistant_turn:42", &serde_json::to_string(&t).unwrap())
        .unwrap();
}

fn busy_queued() -> Value {
    report(
        14.0,
        Some("CPU load high"),
        json!([{"key": "tg42", "status": "queued"}]),
        json!({}),
    )
}

#[test]
fn a_lost_drop_answer_is_asked_again_and_moves_what_the_worker_handed_over() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    send_all(&m, say(&m.hub, &tg_msg("second message")));
    // The drop went through on m1 but its answer was lost; the hub's view
    // of m1 is the old one (still queued).
    let dropped =
        crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
            .unwrap();
    assert_eq!(dropped, ["first message", "second message"]);
    // Asked again, m1 gives the same messages; a plain drop has none left.
    assert_eq!(
        crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, true)
            .unwrap(),
        dropped
    );
    assert_eq!(
        crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
            .unwrap_err(),
        "it already ran"
    );
    set_turn(&m, |t| t.dropping = true);
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m2" && !t.dropping && !t.stay, "{t:?}");
    assert_eq!(bodies(&m2.shared.db), ["first message\n\nsecond message"]);
    assert!(bodies(&m.worker.db).is_empty());
}

#[test]
fn a_lost_drop_answer_for_a_turn_that_ran_moves_nothing() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    // The drop never landed: the gate opened and m1 ran the turn, which
    // leaves it waiting, as a drop would.
    let ids: Vec<i64> = m
        .worker
        .db
        .pending_messages("tg42")
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    let run = m.worker.db.start_run("tg42", "claude", "opus").unwrap();
    m.worker.db.mark_consumed(&ids, run).unwrap();
    m.worker.db.finish_run(run, "success", Some(0)).unwrap();
    m.worker.db.set_status("tg42", "waiting").unwrap();
    assert_eq!(
        crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, true)
            .unwrap_err(),
        "it already ran"
    );
    set_turn(&m, |t| t.dropping = true);
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m1" && t.stay && !t.dropping, "{t:?}");
    assert!(
        m2.shared.db.get_task("tg42").unwrap().is_none(),
        "not placed again"
    );
}

#[test]
fn a_slack_turn_is_placed_but_not_tended() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    let outs =
        crate::telegram::handle_slack_message(&m.hub, "D123", None, "U1", "hi from slack").unwrap();
    assert!(!outs.is_empty());
    assert!(m.worker.db.get_task("sl_D123").unwrap().is_some());
    assert!(m
        .hub
        .db
        .meta_with_prefix("hub_assistant_turn:")
        .unwrap()
        .is_empty());
}

#[test]
fn a_message_after_the_answer_starts_a_turn_of_its_own() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first")));
    set_turn(&m, |t| {
        t.moves = 1;
        t.stay = true;
    });
    // Its answer took the "thinking" message's place, as the hub's flush
    // does it; no tend since.
    let mut kept = std::collections::HashSet::new();
    assert!(crate::hub_chat::placement::answer_ends_interim(
        &m.hub.config,
        &m.hub.db,
        42,
        None,
        &mut kept
    ));
    let hcfg = m.hub.config.read().telegram.clone();
    crate::telegram::end_hub_interim(&m.hub.db, &hcfg, 42, None);
    send_all(&m, say(&m.hub, &tg_msg("next")));
    let t = turn(&m).unwrap();
    assert!(t.texts == ["next"] && t.moves == 0 && !t.stay, "{t:?}");
}

#[test]
fn a_follow_up_waits_for_a_move_and_goes_where_the_turn_went() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    // While the chat's lock is held (a move under way), a message waits.
    let lock = crate::hub_chat::placement::chat_lock(42, None);
    let held = lock.lock().unwrap();
    let hub = m.hub.clone();
    let waiting = std::thread::spawn(move || say(&hub, &tg_msg("while moving")));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!waiting.is_finished(), "routed during the move");
    drop(held);
    send_all(&m, waiting.join().unwrap());
    // The turn moves to m2; a later follow-up joins it there.
    seen(
        &m,
        "m1",
        report(
            14.0,
            Some("CPU load high"),
            json!([{"key": "tg42", "status": "queued"}]),
            json!({}),
        ),
    );
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    age_turn(&m, 90);
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert_eq!(turn(&m).unwrap().worker, "m2");
    seen(&m, "m1", report(0.1, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("after the move")));
    assert_eq!(turn(&m).unwrap().worker, "m2");
    assert!(bodies(&m.worker.db).is_empty());
    assert_eq!(
        bodies(&m2.shared.db),
        ["first message\n\nwhile moving", "after the move"]
    );
    // The chat's own last worker, kept per chat.
    assert_eq!(
        crate::hub_chat::placement::last_for(&m.hub.db, 42, None).as_deref(),
        Some("m2")
    );
    assert_eq!(
        crate::hub_chat::placement::last_for(&m.hub.db, 7, None),
        None
    );
}

fn at(secs: i64) -> String {
    crate::rfc3339::secs(jiff::Timestamp::from_second(secs).unwrap())
}

#[test]
fn a_follow_up_behind_a_reply_shows_thinking_when_its_own_run_starts() {
    let m = mesh_with(ASSISTANT);
    let _m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first")));
    running_on(&m.worker.run);
    send_all(&m, say(&m.hub, &tg_msg("second")));
    let joined = turn(&m).unwrap().joined;
    let run = |started: String| {
        report(
            0.5,
            None,
            json!([{"key": "tg42", "status": "running", "run_started_at": started}]),
            json!({}),
        )
    };
    // The reply it waits behind started before it joined.
    seen(&m, "m1", run(at(joined - 30)));
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).unwrap().behind);
    // A run started after it joined: its own.
    seen(&m, "m1", run(at(joined + 5)));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.behind, "{t:?}");
    assert!(t.shown.ends_with("is thinking… (worker m1)"), "{}", t.shown);
}

#[test]
fn a_follow_up_whose_own_run_is_the_first_read_shows_thinking() {
    let m = mesh_with(ASSISTANT);
    let _m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first")));
    running_on(&m.worker.run);
    send_all(&m, say(&m.hub, &tg_msg("second")));
    let joined = turn(&m).unwrap().joined;
    // The reply ended and the follow-up's run started before the next read.
    seen(
        &m,
        "m1",
        report(
            0.5,
            None,
            json!([{"key": "tg42", "status": "running", "run_started_at": at(joined + 2)}]),
            json!({}),
        ),
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.behind, "{t:?}");
    assert!(t.shown.ends_with("is thinking… (worker m1)"), "{}", t.shown);
}

#[test]
fn a_follow_up_after_the_run_ended_still_waits_for_its_answer() {
    let m = mesh_with(ASSISTANT);
    let _m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first")));
    // The hub saw the first run start.
    seen(
        &m,
        "m1",
        report(
            0.5,
            None,
            json!([{"key": "tg42", "status": "running"}]),
            json!({}),
        ),
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).unwrap().started);
    // The run ended on m1 (not in flight) but its answer is not through
    // the hub yet: a follow-up is accepted there and joins the turn.
    send_all(&m, say(&m.hub, &tg_msg("second")));
    let t = turn(&m).unwrap();
    assert!(t.prior_answer && !t.behind, "{t:?}");
    // The first answer is flushed: the follow-up keeps the turn.
    let mut kept = std::collections::HashSet::new();
    assert!(!crate::hub_chat::placement::answer_ends_interim(
        &m.hub.config,
        &m.hub.db,
        42,
        None,
        &mut kept
    ));
    assert!(turn(&m).is_some());
    assert!(crate::telegram::hub_interim(&m.hub.db, 42, None).is_some());
    // That answer is used up: a run from now on is the follow-up's own, so
    // a second follow-up waits for no earlier answer.
    let t = turn(&m).unwrap();
    assert!(!t.started && !t.prior_answer, "{t:?}");
    send_all(&m, say(&m.hub, &tg_msg("third")));
    let t = turn(&m).unwrap();
    assert!(!t.prior_answer && !t.started, "{t:?}");
    let mut kept = std::collections::HashSet::new();
    assert!(crate::hub_chat::placement::answer_ends_interim(
        &m.hub.config,
        &m.hub.db,
        42,
        None,
        &mut kept
    ));
    assert!(turn(&m).is_none());
}

#[test]
fn the_first_answer_keeps_the_message_for_a_follow_up_that_then_moves() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    report_once(&m);
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    // A long first message (alone near the request limit) runs on m1.
    let long = "x".repeat(4000);
    send_all(&m, say(&m.hub, &tg_msg(&long)));
    running_on(&m.worker.run);
    // The follow-up edits the one "thinking" message, not a second one.
    let outs = say(&m.hub, &tg_msg("short follow-up"));
    let bubble = outs
        .iter()
        .find(|o| o.text.starts_with("⏳ queued behind"))
        .unwrap_or_else(|| panic!("{outs:?}"));
    assert_eq!(bubble.edit_message_id, Some(501));
    send_all(&m, outs);
    // The first reply's answer comes back through the hub's bot.
    m.worker.run.inflight.lock().unwrap().clear();
    let first: Vec<i64> = m
        .worker
        .db
        .pending_messages("tg42")
        .unwrap()
        .iter()
        .filter(|x| x.body == long)
        .map(|x| x.id)
        .collect();
    let run = m.worker.db.start_run("tg42", "claude", "opus").unwrap();
    m.worker.db.mark_consumed(&first, run).unwrap();
    m.worker
        .db
        .insert_event(
            run,
            "assistant",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"FIRST-ANSWER"}]}}"#,
        )
        .unwrap();
    m.worker.db.finish_run(run, "success", Some(0)).unwrap();
    m.worker.db.set_status("tg42", "queued").unwrap();
    crate::telegram::deliver_assistant_result(&m.worker, "tg42", run, "success");
    report_once(&m);
    let hcfg = m.hub.config.snapshot();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    assert!(hub_sent(&m, "FIRST-ANSWER"));
    // The message stays up for the follow-up, whose own wait starts now.
    assert!(crate::telegram::hub_interim(&m.hub.db, 42, None).is_some());
    let t = turn(&m).expect("the follow-up is still tended");
    assert!(!t.behind && t.worker == "m1", "{t:?}");
    // Queued on a busy m1 past the limit: it moves. The hub's copy is over
    // one request, but only the waiting message moves, and it fits.
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    age_turn(&m, 90);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m2" && !t.stay, "{t:?}");
    assert_eq!(bodies(&m2.shared.db), ["short follow-up"]);
    assert!(bodies(&m.worker.db).is_empty());
}

#[test]
fn a_follow_up_after_a_lost_drop_answer_moves_with_the_turn() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    // m1 dropped the turn but the hub never got the answer.
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    set_turn(&m, |t| t.dropping = true);
    // A follow-up: the drop is settled first, under the chat's lock, so the
    // turn moves whole and the follow-up joins it on m2.
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("follow-up")));
    let t = turn(&m).unwrap();
    assert!(t.worker == "m2" && !t.dropping, "{t:?}");
    assert_eq!(bodies(&m2.shared.db), ["first message", "follow-up"]);
    assert!(bodies(&m.worker.db).is_empty());
    assert!(m.worker.db.open_run_for_task("tg42").unwrap().is_none());
    // The follow-up came to m1 before the retry (another hub): the retry
    // gives both, in order.
    let m3 = mesh_with(ASSISTANT);
    send_all(&m3, say(&m3.hub, &tg_msg("one")));
    crate::hub_chat::placement::release_queued(&m3.worker.db, &m3.worker.run, "tg42", 1, false)
        .unwrap();
    m3.worker
        .db
        .enqueue_message("tg42", "two", "telegram")
        .unwrap();
    m3.worker.db.set_status("tg42", "queued").unwrap();
    assert_eq!(
        crate::hub_chat::placement::release_queued(&m3.worker.db, &m3.worker.run, "tg42", 1, true)
            .unwrap(),
        ["one", "two"]
    );
    assert!(bodies(&m3.worker.db).is_empty());
}

#[test]
fn a_follow_up_before_the_first_thinking_message_is_sent_joins_the_turn() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["hub".into(), "least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    // The first message is routed; its "thinking" message is not sent yet.
    let first = say(&m.hub, &tg_msg("first"));
    assert!(crate::telegram::hub_interim(&m.hub.db, 42, None).is_none());
    // m1 is busy now and m2 free: a new turn would go to m2, but this one
    // joins the turn on m1, with no second "thinking" message.
    seen(
        &m,
        "m1",
        report(14.0, Some("CPU load high"), json!([]), json!({})),
    );
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    let second = say(&m.hub, &tg_msg("second"));
    assert!(
        second
            .iter()
            .all(|o| !o.text.starts_with(crate::telegram::INTERIM_PREFIX)),
        "{second:?}"
    );
    assert_eq!(bodies(&m.worker.db), ["first", "second"]);
    assert!(m2.shared.db.get_task("tg42").unwrap().is_none());
    let t = turn(&m).unwrap();
    assert!(t.worker == "m1" && t.texts == ["first", "second"], "{t:?}");
    // The one "thinking" message goes out; the tending edits it.
    send_all(&m, first);
    send_all(&m, second);
    assert!(crate::telegram::hub_interim(&m.hub.db, 42, None).is_some());
}

#[test]
fn the_earlier_answer_flushed_after_the_follow_up_started_keeps_its_turn() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first")));
    running_on(&m.worker.run);
    send_all(&m, say(&m.hub, &tg_msg("second")));
    // The first run ended and the follow-up is queued on m1: the tending
    // sees that before the first answer reaches the hub's flush.
    seen(&m, "m1", busy_queued());
    seen(
        &m,
        "m2",
        report(9.0, Some("CPU load high"), json!([]), json!({})),
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.behind && t.prior_answer, "{t:?}");
    // Now the first answer is flushed: it is the earlier reply's, so the
    // turn and its message stay.
    let mut kept = std::collections::HashSet::new();
    assert!(!crate::hub_chat::placement::answer_ends_interim(
        &m.hub.config,
        &m.hub.db,
        42,
        None,
        &mut kept
    ));
    let t = turn(&m).expect("the follow-up is still tended");
    assert!(!t.prior_answer, "{t:?}");
    assert!(crate::telegram::hub_interim(&m.hub.db, 42, None).is_some());
    // Its own run later shows up with another start: still tended; its own
    // answer then ends it.
    seen(
        &m,
        "m1",
        report(
            0.5,
            None,
            json!([{"key": "tg42", "status": "running", "run_started_at": at(turn(&m).unwrap().joined + 5)}]),
            json!({}),
        ),
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).is_some());
    let mut kept = std::collections::HashSet::new();
    assert!(crate::hub_chat::placement::answer_ends_interim(
        &m.hub.config,
        &m.hub.db,
        42,
        None,
        &mut kept
    ));
    assert!(turn(&m).is_none());
    assert!(m2.shared.db.get_task("tg42").unwrap().is_none());
}

/// A worker URL whose answers are all lost (HTTP 500: it may or may not
/// have done it).
fn lost_answers() -> String {
    serve(
        axum::Router::new().fallback(|_body: axum::body::Bytes| async {
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"ok": false, "error": "lost"})),
            )
        }),
    )
}

#[test]
fn a_follow_up_while_a_drop_is_not_settled_waits_on_the_hub_and_moves_with_the_turn() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    // m1 dropped the turn but the answer was lost, and so is the answer to
    // the retry the follow-up sets off.
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    set_turn(&m, |t| t.dropping = true);
    let m1_url = m.hub.config.read().workers[0].status_url.clone();
    m.hub.config.write().workers[0].status_url = format!("{}/status", lost_answers());
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    let outs = say(&m.hub, &tg_msg("follow-up"));
    assert!(outs.is_empty(), "{outs:?}");
    // Kept on the hub: not sent to m1 (which let the turn go) nor anywhere.
    let t = turn(&m).unwrap();
    assert!(t.dropping && t.worker == "m1", "{t:?}");
    assert_eq!(t.held, ["follow-up"]);
    assert!(bodies(&m.worker.db).is_empty() && bodies(&m2.shared.db).is_empty());
    // An answer meanwhile (the drop may not have landed) leaves the
    // message up for the turn.
    let mut kept = std::collections::HashSet::new();
    assert!(!crate::hub_chat::placement::answer_ends_interim(
        &m.hub.config,
        &m.hub.db,
        42,
        None,
        &mut kept
    ));
    // m1 answers again: the drop is settled and the turn moves whole.
    m.hub.config.write().workers[0].status_url = m1_url;
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(
        t.worker == "m2" && !t.dropping && t.held.is_empty(),
        "{t:?}"
    );
    assert_eq!(bodies(&m2.shared.db), ["first message\n\nfollow-up"]);
    assert!(bodies(&m.worker.db).is_empty());
}

#[test]
fn a_follow_up_kept_while_a_drop_was_not_settled_goes_where_the_turn_ran() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    // The drop's answer was lost and it never landed; the retry is lost too.
    set_turn(&m, |t| t.dropping = true);
    let m1_url = m.hub.config.read().workers[0].status_url.clone();
    m.hub.config.write().workers[0].status_url = format!("{}/status", lost_answers());
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    assert!(say(&m.hub, &tg_msg("follow-up")).is_empty());
    assert_eq!(turn(&m).unwrap().held, ["follow-up"]);
    // m1 ran the turn meanwhile.
    let ids: Vec<i64> = m
        .worker
        .db
        .pending_messages("tg42")
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    let run = m.worker.db.start_run("tg42", "claude", "opus").unwrap();
    m.worker.db.mark_consumed(&ids, run).unwrap();
    m.worker.db.finish_run(run, "success", Some(0)).unwrap();
    m.worker.db.set_status("tg42", "waiting").unwrap();
    // Settled: it stays on m1, and the kept follow-up goes there.
    m.hub.config.write().workers[0].status_url = m1_url;
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(
        t.worker == "m1" && t.stay && !t.dropping && t.held.is_empty(),
        "{t:?}"
    );
    assert_eq!(bodies(&m.worker.db), ["follow-up"]);
    assert!(bodies(&m2.shared.db).is_empty());
}

#[test]
fn a_retried_drop_gives_its_messages_even_after_a_later_run() {
    let m = mesh_with(ASSISTANT);
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    let mark = 7;
    let dropped = crate::hub_chat::placement::release_queued(
        &m.worker.db,
        &m.worker.run,
        "tg42",
        mark,
        false,
    )
    .unwrap();
    assert_eq!(dropped, ["first message"]);
    // A later message ran there since: the retry still gives what that
    // drop took, and nothing of the other run.
    m.worker
        .db
        .enqueue_message("tg42", "later", "telegram")
        .unwrap();
    let ids: Vec<i64> = m
        .worker
        .db
        .pending_messages("tg42")
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    let run = m.worker.db.start_run("tg42", "claude", "opus").unwrap();
    m.worker.db.mark_consumed(&ids, run).unwrap();
    assert_eq!(
        crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", mark, true)
            .unwrap(),
        dropped
    );
    m.worker.db.finish_run(run, "success", Some(0)).unwrap();
    assert_eq!(
        crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", mark, true)
            .unwrap(),
        dropped
    );
    // Another drop's mark took nothing.
    assert_eq!(
        crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 8, true)
            .unwrap_err(),
        "it already ran"
    );
}

#[test]
fn a_hand_back_that_does_not_reach_the_old_worker_is_tried_again() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    set_turn(&m, |t| t.dropping = true);
    // m1 (alone) hands the turn over, then refuses it back.
    let flaky = serve(axum::Router::new().route(
        ROUTE,
        axum::routing::post(|body: axum::body::Bytes| async move {
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let undo = req["text"].as_str().is_some_and(|t| t.starts_with("undo"));
            if req["kind"] == "move" && !undo {
                (
                    axum::http::StatusCode::OK,
                    axum::Json(json!({"ok": true, "outgoing": [{"text": "first message"}]})),
                )
            } else {
                (
                    axum::http::StatusCode::CONFLICT,
                    axum::Json(json!({"ok": false, "error": "busy"})),
                )
            }
        }),
    ));
    let m1_url = m.hub.config.read().workers[0].status_url.clone();
    m.hub.config.write().workers[0].status_url = format!("{flaky}/status");
    seen(&m, "m1", busy_queued());
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.dropping && !t.stay, "{t:?}");
    // Asked again where it is: the turn goes back there whole.
    m.hub.config.write().workers[0].status_url = m1_url;
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.dropping && t.stay && t.worker == "m1", "{t:?}");
    assert_eq!(bodies(&m.worker.db), ["first message"]);
}

/// A worker URL that hands a request to `real` (a worker's base URL) and
/// then loses the answer to a hand-back (`kind: move`, `undo …`): it landed
/// there, the hub cannot tell.
fn lost_undo_answers(real: String) -> String {
    serve(axum::Router::new().route(
        ROUTE,
        axum::routing::post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let real = real.clone();
                async move {
                    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let undo = req["text"].as_str().is_some_and(|t| t.starts_with("undo"));
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let (code, answer) = tokio::task::spawn_blocking(move || {
                        match ureq::post(&format!("{real}{ROUTE}"))
                            .set("Authorization", &auth)
                            .send_bytes(&body)
                        {
                            Ok(r) => (200, r.into_json::<Value>().unwrap_or(Value::Null)),
                            Err(ureq::Error::Status(c, r)) => {
                                (c, r.into_json::<Value>().unwrap_or(Value::Null))
                            }
                            Err(e) => (502, json!({"ok": false, "error": e.to_string()})),
                        }
                    })
                    .await
                    .unwrap();
                    if undo {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(json!({"ok": false, "error": "lost"})),
                        );
                    }
                    (
                        axum::http::StatusCode::from_u16(code).unwrap(),
                        axum::Json(answer),
                    )
                }
            },
        ),
    ))
}

/// #538: a hand-back goes back by the drop's mark, so one whose answer is
/// lost is asked again and the old worker ends with each message once.
#[test]
fn a_hand_back_whose_answer_is_lost_is_asked_again_and_sends_nothing_twice() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    // m2 refuses the turn (another key), so it goes back to m1, whose
    // answer to the hand-back is lost after it landed.
    let key = m2
        .shared
        .config
        .read()
        .hub_report
        .command_token_file
        .clone()
        .unwrap();
    std::fs::write(&key, "another-key-0123456789\n").unwrap();
    let m1_url = m.hub.config.read().workers[0].status_url.clone();
    let m1_base = m1_url.trim_end_matches("/status").to_string();
    m.hub.config.write().workers[0].status_url = format!("{}/status", lost_undo_answers(m1_base));
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    age_turn(&m, 90);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.dropping && !t.stay && t.worker == "m1", "{t:?}");
    assert_eq!(bodies(&m.worker.db), ["first message"], "taken back once");
    // Asked again: the drop takes it again and it goes back once more.
    m.hub.config.write().workers[0].status_url = m1_url;
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.dropping && t.stay && t.worker == "m1", "{t:?}");
    assert_eq!(bodies(&m.worker.db), ["first message"], "never twice");
    assert!(bodies(&m2.shared.db).is_empty());
}

/// #538: a worker where the chat already has a turn queued or running is
/// no place to move to (its row would not show whether a lost request
/// landed there).
#[test]
fn a_turn_never_moves_to_a_worker_where_the_chat_has_a_live_turn() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    seen(&m, "m1", busy_queued());
    seen(
        &m,
        "m2",
        report(
            0.1,
            None,
            json!([{"key": "tg42", "status": "running"}]),
            json!({}),
        ),
    );
    age_turn(&m, 90);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m1" && t.moves == 0 && !t.dropping, "{t:?}");
    assert_eq!(bodies(&m.worker.db), ["first message"]);
    assert!(bodies(&m2.shared.db).is_empty());
}

/// #538: while a drop is not settled, a `running` row (a dispatch tick that
/// claimed the emptied task for a moment) is not the turn's run: the drop
/// is asked again and the turn moves.
#[test]
fn a_running_row_while_a_drop_is_not_settled_does_not_start_the_turn() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    set_turn(&m, |t| t.dropping = true);
    seen(
        &m,
        "m1",
        report(
            14.0,
            Some("CPU load high"),
            json!([{"key": "tg42", "status": "running"}]),
            json!({}),
        ),
    );
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m2" && !t.dropping && !t.started, "{t:?}");
    assert_eq!(bodies(&m2.shared.db), ["first message"]);
}

/// #538: a `/status` read that failed keeps the last good one; the tending
/// does not act on it (no move on what may be old).
#[test]
fn a_failed_status_read_is_not_acted_on() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    seen(&m, "m1", busy_queued());
    m.hub
        .fleet
        .hub_view
        .note("m1", Err("timed out"), jiff::Timestamp::now());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    age_turn(&m, 90);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m1" && t.moves == 0, "{t:?}");
    assert!(bodies(&m2.shared.db).is_empty());
    // The next good read is acted on.
    seen(&m, "m1", busy_queued());
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert_eq!(turn(&m).unwrap().worker, "m2");
}

/// #538: a drop takes the messages and sets the task back to waiting in
/// one write: when the second part fails, nothing is taken.
#[test]
fn a_drop_that_fails_half_way_takes_nothing() {
    let m = mesh_with(ASSISTANT);
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    m.worker
        .db
        .execute_batch_for_test(
            "CREATE TRIGGER no_waiting BEFORE UPDATE OF status ON tasks \
             WHEN NEW.status = 'waiting' BEGIN SELECT RAISE(ABORT, 'no'); END;",
        )
        .unwrap();
    assert!(crate::hub_chat::placement::release_queued(
        &m.worker.db,
        &m.worker.run,
        "tg42",
        3,
        false
    )
    .is_err());
    assert_eq!(bodies(&m.worker.db), ["first message"]);
    assert!(m.worker.db.marked("tg42", -3).unwrap().is_empty());
}

/// #541: the hub's placement loop reads a worker whose last read is old,
/// so a chat turn places from it without reading; a fresh one is left.
#[test]
fn warm_views_reads_only_the_old_reads() {
    let m = mesh_with(ASSISTANT);
    let _m2 = remote(&m, "m2", "other", ASSISTANT);
    let old = jiff::Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_secs(
            crate::hub_chat::WARM_SECS + 5,
        ))
        .unwrap();
    m.hub
        .fleet
        .hub_view
        .note("m1", Ok(&json!({"mark": "old"})), old);
    seen(&m, "m2", json!({"mark": "fresh"}));
    crate::hub_chat::warm_views(&m.hub);
    let snap = m.hub.fleet.hub_view.snapshot();
    let m1 = snap["m1"].status.clone().unwrap();
    assert!(
        m1.get("mark").is_none() && m1.get("tasks").is_some(),
        "{m1}"
    );
    assert_eq!(snap["m2"].status.as_ref().unwrap()["mark"], "fresh");
}

/// #541: the hub's reads of a worker's `/status` share one client, so they
/// reuse the connection.
#[test]
fn status_reads_reuse_one_connection() {
    let (base, accepted) = crate::util::keepalive_server_for_test();
    for _ in 0..3 {
        crate::hub::http_status(&format!("{base}/status"), std::time::Duration::from_secs(5))
            .unwrap();
    }
    assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// #538 review: an unsettled drop is asked again even when the worker's
/// `/status` read failed, and past the usual 30 minutes: its messages are
/// never left taken on the old worker.
#[test]
fn an_unsettled_drop_is_asked_again_when_the_status_read_fails() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    set_turn(&m, |t| t.dropping = true);
    // m1 stops answering for a while: the turn is kept past 30 minutes.
    let m1_url = m.hub.config.read().workers[0].status_url.clone();
    m.hub.config.write().workers[0].status_url = format!("{}/status", lost_answers());
    m.hub
        .fleet
        .hub_view
        .note("m1", Err("timed out"), jiff::Timestamp::now());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    age_turn(&m, 31 * 60);
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(
        turn(&m).is_some_and(|t| t.dropping),
        "kept while the drop is unsettled"
    );
    // m1 answers its route again, its `/status` read still failing: the
    // drop is asked again and the turn moves whole.
    m.hub.config.write().workers[0].status_url = m1_url;
    m.hub
        .fleet
        .hub_view
        .note("m1", Err("timed out"), jiff::Timestamp::now());
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m2" && !t.dropping, "{t:?}");
    assert_eq!(bodies(&m2.shared.db), ["first message"]);
}

/// #541 review: the hour limit leaves the "thinking" message of a turn the
/// hub still tends (a long run): a follow-up still joins it on its worker.
/// Once no one tends it, the message says no answer came.
#[test]
fn the_hour_limit_leaves_a_tended_turn_alone() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    let tg = m.hub.config.read().telegram.clone();
    let later = jiff::Timestamp::now().as_second() + crate::telegram::NO_ANSWER_SECS + 1;
    assert_eq!(
        crate::telegram::expire_hub_interims(&m.hub.db, &tg, later),
        0
    );
    assert!(crate::telegram::hub_interim(&m.hub.db, 42, None).is_some());
    assert!(turn(&m).is_some());
    // m1 is busy now, but the follow-up still joins the turn there.
    seen(
        &m,
        "m1",
        report(
            14.0,
            Some("CPU load high"),
            json!([{"key": "tg42", "status": "running"}]),
            json!({}),
        ),
    );
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("follow-up")));
    assert!(bodies(&m.worker.db).iter().any(|b| b.contains("follow-up")));
    assert!(bodies(&m2.shared.db).is_empty());
    // No one tends it any more: the message says so.
    m.hub.db.meta_delete("hub_assistant_turn:42").unwrap();
    assert_eq!(
        crate::telegram::expire_hub_interims(&m.hub.db, &tg, later),
        1
    );
    assert!(crate::telegram::hub_interim(&m.hub.db, 42, None).is_none());
}

/// A worker URL that hands every request to `real` (a worker's base URL),
/// except the first chat message, which it refuses.
fn refuses_first_chat(real: String) -> String {
    proxy(
        real,
        Proxy {
            refuse_chat: Some(1),
            ..Proxy::default()
        },
    )
}

/// A worker URL in front of `real` that answers `undo` as a worker older
/// than it does (`not a move`), drops the ids it does not know, and hands
/// the rest on.
fn older_worker(real: String) -> String {
    proxy(
        real,
        Proxy {
            older: true,
            ..Proxy::default()
        },
    )
}

/// What [`proxy`] does to the requests it hands on.
#[derive(Clone, Copy, Default)]
struct Proxy {
    /// Answers `undo` with `not a move` and strips `id`, as an older worker.
    older: bool,
    /// Refuses the n-th chat message (from 1).
    refuse_chat: Option<usize>,
    /// Hands the n-th chat message on, then loses its answer (HTTP 500).
    lose_chat: Option<usize>,
}

fn proxy(real: String, p: Proxy) -> String {
    let chats = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    serve(axum::Router::new().route(
        ROUTE,
        axum::routing::post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let real = real.clone();
                let chats = chats.clone();
                async move {
                    let mut req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let undo = req["text"].as_str().is_some_and(|t| t.starts_with("undo"));
                    if p.older && undo {
                        return (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(json!({"ok": false, "error": "not a move"})),
                        );
                    }
                    if p.older {
                        if let Some(o) = req.as_object_mut() {
                            o.remove("id");
                        }
                    }
                    let nth = if req["kind"] == "chat" {
                        chats.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
                    } else {
                        0
                    };
                    if p.refuse_chat == Some(nth) {
                        return (
                            axum::http::StatusCode::CONFLICT,
                            axum::Json(json!({"ok": false, "error": "busy"})),
                        );
                    }
                    let body = serde_json::to_vec(&req).unwrap();
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let (code, answer) = tokio::task::spawn_blocking(move || {
                        match ureq::post(&format!("{real}{ROUTE}"))
                            .set("Authorization", &auth)
                            .send_bytes(&body)
                        {
                            Ok(r) => (200, r.into_json::<Value>().unwrap_or(Value::Null)),
                            Err(ureq::Error::Status(c, r)) => {
                                (c, r.into_json::<Value>().unwrap_or(Value::Null))
                            }
                            Err(e) => (502, json!({"ok": false, "error": e.to_string()})),
                        }
                    })
                    .await
                    .unwrap();
                    if p.lose_chat == Some(nth) {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(json!({"ok": false, "error": "lost"})),
                        );
                    }
                    (
                        axum::http::StatusCode::from_u16(code).unwrap(),
                        axum::Json(answer),
                    )
                }
            },
        ),
    ))
}

/// #538 review: a message the hub kept while a drop was not settled, whose
/// send after the hand-back failed, is sent on a later pass even while the
/// turn runs there, once.
#[test]
fn a_kept_message_whose_send_failed_after_the_hand_back_is_sent_later() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    set_turn(&m, |t| {
        t.dropping = true;
        t.held = vec!["follow-up".into()];
    });
    let m1_url = m.hub.config.read().workers[0].status_url.clone();
    let m1_base = m1_url.trim_end_matches("/status").to_string();
    m.hub.config.write().workers[0].status_url = format!("{}/status", refuses_first_chat(m1_base));
    seen(&m, "m1", busy_queued());
    // m1 alone: the turn goes back there (undo), and the kept message is
    // refused once.
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.dropping && t.held == ["follow-up"], "{t:?}");
    assert_eq!(bodies(&m.worker.db), ["first message"]);
    // The turn runs there; the next pass sends the kept message.
    seen(
        &m,
        "m1",
        report(
            14.0,
            Some("CPU load high"),
            json!([{"key": "tg42", "status": "running"}]),
            json!({}),
        ),
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).unwrap().held.is_empty());
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert_eq!(bodies(&m.worker.db), ["first message", "follow-up"]);
}

/// LOCKSTEP: a worker older than the undo answers it `not a move`; the hub
/// then hands the turn back by sending its messages, as before.
#[test]
fn an_older_worker_gets_the_turn_back_as_a_message() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    set_turn(&m, |t| t.dropping = true);
    let m1_url = m.hub.config.read().workers[0].status_url.clone();
    let m1_base = m1_url.trim_end_matches("/status").to_string();
    m.hub.config.write().workers[0].status_url = format!("{}/status", older_worker(m1_base));
    seen(&m, "m1", busy_queued());
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.dropping && t.stay, "{t:?}");
    // Still taken by the drop's mark, and sent back as a new message.
    assert_eq!(m.worker.db.marked("tg42", -1).unwrap(), ["first message"]);
    assert_eq!(bodies(&m.worker.db), ["first message"]);
}

/// Worker `m1` behind `proxy`, the turn's drop not settled (taken on m1 by
/// mark 1) with `held` kept on the hub; returns m1's own URL.
fn behind_proxy(m: &Mesh, p: Proxy, held: &[&str]) -> String {
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    set_turn(m, |t| {
        t.dropping = true;
        t.held = held.iter().map(|h| h.to_string()).collect();
    });
    let m1_url = m.hub.config.read().workers[0].status_url.clone();
    let m1_base = m1_url.trim_end_matches("/status").to_string();
    m.hub.config.write().workers[0].status_url = format!("{}/status", proxy(m1_base, p));
    seen(m, "m1", busy_queued());
    m1_url
}

/// #538 notes: a kept message whose answer was lost after it landed is sent
/// again with the same id, and the worker takes it once.
#[test]
fn a_kept_message_whose_answer_was_lost_is_sent_again_and_taken_once() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    behind_proxy(
        &m,
        Proxy {
            lose_chat: Some(1),
            ..Proxy::default()
        },
        &["follow-up"],
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.dropping && t.held == ["follow-up"], "kept: {t:?}");
    assert_eq!(
        bodies(&m.worker.db),
        ["first message", "follow-up"],
        "it landed"
    );
    seen(&m, "m1", busy_queued());
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).unwrap().held.is_empty());
    assert_eq!(
        bodies(&m.worker.db),
        ["first message", "follow-up"],
        "taken once"
    );
}

/// #538 notes: a drop that did not settle in a day is given back: the old
/// worker takes its messages back (not left taken there for good).
#[test]
fn a_drop_unsettled_for_a_day_gives_the_messages_back() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    assert!(bodies(&m.worker.db).is_empty());
    set_turn(&m, |t| {
        t.dropping = true;
        t.first -= 25 * 3600;
    });
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m1" && !t.dropping && t.stay, "{t:?}");
    assert_eq!(bodies(&m.worker.db), ["first message"]);
    assert!(m.worker.db.marked("tg42", -1).unwrap().is_empty());
    assert!(bodies(&m2.shared.db).is_empty());
}

/// #538 notes: an older worker gets a long turn back part by part; a part
/// it refuses, and the parts after it, are kept and sent on the next pass.
#[test]
fn an_older_worker_gets_the_parts_it_refused_on_the_next_pass() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    let a = format!("part-a {}", "a".repeat(2500));
    let b = format!("part-b {}", "b".repeat(2500));
    send_all(&m, say(&m.hub, &tg_msg(&a)));
    send_all(&m, say(&m.hub, &tg_msg(&b)));
    behind_proxy(
        &m,
        Proxy {
            older: true,
            refuse_chat: Some(2),
            ..Proxy::default()
        },
        &[],
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.dropping && t.stay && t.held == [b.clone()], "{t:?}");
    seen(&m, "m1", busy_queued());
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).unwrap().held.is_empty());
    let got = bodies(&m.worker.db);
    assert_eq!(got.len(), 2, "{}", got.len());
    assert!(got[0].starts_with("part-a") && got[1].starts_with("part-b"));
}

/// #538 review: an older worker that refuses the whole hand-back keeps the
/// messages the hub held; they go with the turn when the drop is asked
/// again.
#[test]
fn an_older_worker_refusing_the_hand_back_keeps_the_held_messages() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    behind_proxy(
        &m,
        Proxy {
            older: true,
            refuse_chat: Some(1),
            ..Proxy::default()
        },
        &["follow-up"],
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.dropping && t.held == ["follow-up"], "{t:?}");
    seen(&m, "m1", busy_queued());
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.dropping && t.held.is_empty(), "{t:?}");
    assert_eq!(bodies(&m.worker.db), ["first message\n\nfollow-up"]);
}

/// #538 review: two kept messages with the same text are two messages, each
/// with its own id: both are queued.
#[test]
fn two_kept_messages_with_the_same_text_are_both_sent() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    let same = format!("again {}", "x".repeat(3000));
    behind_proxy(&m, Proxy::default(), &[&same, &same]);
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.dropping && t.held.is_empty(), "{t:?}");
    assert_eq!(bodies(&m.worker.db), ["first message", &same, &same]);
}

/// #538 review: when the second of three kept messages lands but its answer
/// is lost, the next pass sends it again under the same id (taken once)
/// and then the third: each arrives once, in order.
#[test]
fn a_lost_answer_in_the_middle_of_the_kept_messages_takes_each_once() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    behind_proxy(
        &m,
        Proxy {
            lose_chat: Some(2),
            ..Proxy::default()
        },
        &["one", "two", "three"],
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(!t.dropping && t.held == ["two", "three"], "{t:?}");
    seen(&m, "m1", busy_queued());
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).unwrap().held.is_empty());
    assert_eq!(
        bodies(&m.worker.db),
        ["first message", "one", "two", "three"]
    );
}

/// #538 review: during an unsettled drop, a target whose fresh `/status`
/// read fails is not a reason to hand the turn back: nothing changes, and
/// the next pass moves it once the read is good.
#[test]
fn a_failed_read_of_the_target_during_an_unsettled_drop_hands_nothing_back() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    set_turn(&m, |t| t.dropping = true);
    // m2 was read 10 s ago (fresh enough to place on, old enough to read
    // again before the move), and its next read fails.
    let m2_url = m.hub.config.read().workers[1].status_url.clone();
    m.hub.config.write().workers[1].status_url = format!("{}/status", lost_answers());
    let ten_ago = jiff::Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_secs(10))
        .unwrap();
    m.hub
        .fleet
        .hub_view
        .note("m2", Ok(&report(0.1, None, json!([]), json!({}))), ten_ago);
    seen(&m, "m1", busy_queued());
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.dropping && !t.stay && t.worker == "m1", "{t:?}");
    assert!(bodies(&m.worker.db).is_empty(), "not handed back");
    // m2 reads fine again: the turn moves there.
    m.hub.config.write().workers[1].status_url = m2_url;
    seen(&m, "m1", busy_queued());
    seen(&m, "m2", report(0.1, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m2" && !t.dropping, "{t:?}");
    assert_eq!(bodies(&m2.shared.db), ["first message"]);
}

/// #538 review: during an unsettled drop, a target that turns out to have
/// a live turn of the chat is skipped for the next one, not a hand-back.
#[test]
fn a_live_turn_on_the_target_during_an_unsettled_drop_tries_the_next_worker() {
    let m = mesh_with(ASSISTANT);
    let m2 = remote(&m, "m2", "other", ASSISTANT);
    let m3 = remote(&m, "m3", "third", ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    seen(&m, "m2", report(2.0, None, json!([]), json!({})));
    seen(&m, "m3", report(3.0, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    crate::hub_chat::placement::release_queued(&m.worker.db, &m.worker.run, "tg42", 1, false)
        .unwrap();
    set_turn(&m, |t| t.dropping = true);
    seen(&m, "m1", busy_queued());
    // The lightest, m2, shows a live turn of the chat; m3 is free.
    seen(
        &m,
        "m2",
        report(
            0.1,
            None,
            json!([{"key": "tg42", "status": "queued"}]),
            json!({}),
        ),
    );
    seen(&m, "m3", report(0.2, None, json!([]), json!({})));
    crate::hub_chat::placement::tend_turns(&m.hub);
    let t = turn(&m).unwrap();
    assert!(t.worker == "m3" && !t.dropping, "{t:?}");
    assert_eq!(bodies(&m3.shared.db), ["first message"]);
    assert!(bodies(&m2.shared.db).is_empty() && bodies(&m.worker.db).is_empty());
}

/// #538 review: a new message while messages kept earlier still wait for
/// the turn's worker goes behind them, in order.
#[test]
fn a_new_message_waits_behind_the_kept_ones() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    set_turn(&m, |t| t.held = vec!["kept".into()]);
    send_all(&m, say(&m.hub, &tg_msg("new one")));
    assert_eq!(bodies(&m.worker.db), ["first message", "kept", "new one"]);
    assert!(turn(&m).unwrap().held.is_empty());
}

/// #538 review: a kept message whose send failed still reaches the worker
/// after the turn's answer ended it (and its "thinking" message), once.
#[test]
fn a_kept_message_outlives_the_answer_that_ends_its_turn() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    behind_proxy(
        &m,
        Proxy {
            refuse_chat: Some(1),
            ..Proxy::default()
        },
        &["follow-up"],
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert_eq!(turn(&m).unwrap().held, ["follow-up"]);
    // The turn's answer comes through and takes its message down.
    let mut kept = std::collections::HashSet::new();
    assert!(crate::hub_chat::placement::answer_ends_interim(
        &m.hub.config,
        &m.hub.db,
        42,
        None,
        &mut kept
    ));
    m.hub.db.meta_delete("telegram_interim:42").unwrap();
    assert_eq!(
        turn(&m).unwrap().held,
        ["follow-up"],
        "kept past the answer"
    );
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert_eq!(bodies(&m.worker.db), ["first message", "follow-up"]);
    assert!(turn(&m).is_none(), "over once it got there");
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert_eq!(bodies(&m.worker.db), ["first message", "follow-up"]);
}

/// #538 review: kept messages that cannot reach the worker for a day are
/// given up, and the chat is told.
#[test]
fn kept_messages_given_up_after_a_day_tell_the_chat() {
    let m = mesh_with(ASSISTANT);
    m.hub.config.write().hub.assistant_hosts = vec!["least_loaded".into()];
    seen(&m, "m1", report(0.5, None, json!([]), json!({})));
    send_all(&m, say(&m.hub, &tg_msg("first message")));
    set_turn(&m, |t| {
        t.held = vec!["follow-up".into()];
        t.first -= 25 * 3600;
    });
    m.hub.config.write().workers[0].status_url = format!("{}/status", lost_answers());
    crate::hub_chat::placement::tend_turns(&m.hub);
    assert!(turn(&m).is_none());
    assert!(hub_sent(&m, "could not reach the assistant on worker m1"));
}
