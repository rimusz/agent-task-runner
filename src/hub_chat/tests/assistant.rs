//! The assistant, `/watch` and the assistant's commands from the chat bot in
//! the hub service (#447 part 3), over real HTTP: the hub's bot hands them to
//! worker `m1`, whose answers ride on its reports back to the hub's bot.

use super::*;

const ASSISTANT: &str = "[telegram.assistant]\nenabled = true\nprovider = \"claude\"\n\
                         [telegram.watch]\nenabled = true\n";

fn assistant_mesh() -> Mesh {
    mesh_with(ASSISTANT)
}

fn sent_by_hub(m: &Mesh, needle: &str) -> Option<String> {
    m.hub_tg
        .lock()
        .unwrap()
        .iter()
        .find(|b| b.contains(needle))
        .cloned()
}

#[test]
fn chat_from_a_hub_bot_runs_on_the_assistant_worker_and_says_where() {
    let m = assistant_mesh();
    let outs = say(&m.hub, &tg_msg("hello there"));
    // The first time, a line says which worker runs the assistant.
    assert!(
        outs[0].text.contains("The assistant runs on worker m1"),
        "{outs:?}"
    );
    // Then the worker's "thinking" message, its Cancel kept on the hub for m1.
    let thinking = &outs[1];
    assert!(
        thinking.text.starts_with(crate::telegram::INTERIM_PREFIX),
        "{outs:?}"
    );
    let cancel = buttons(thinking);
    assert!(
        !cancel.is_empty() && cancel.iter().all(|d| d.starts_with(CB_PREFIX)),
        "{cancel:?}"
    );
    assert_eq!(kept_callback(&m.hub.db, &cancel[0]).unwrap().0, "m1");
    // The turn is queued on the worker, in its own workspace; none on the hub.
    let t = m.worker.db.get_task("tg42").unwrap().expect("queued on m1");
    let ws = m.worker.config.read().unwrap().worktree_root.join("_src");
    assert!(
        std::path::Path::new(t.repo.as_deref().unwrap_or("")).starts_with(&ws),
        "{} not under {}",
        t.repo.as_deref().unwrap_or(""),
        ws.display()
    );
    assert!(m.hub.db.list_tasks().unwrap().is_empty());
    // The next message names nobody new.
    let outs = say(&m.hub, &tg_msg("and another thing"));
    assert!(!outs[0].text.contains("The assistant runs on"), "{outs:?}");
    // An assistant command goes there too, and says where it ran; /help
    // stays on the hub.
    let outs = say(&m.hub, &tg_msg("/new"));
    let last = outs.last().unwrap();
    assert!(
        last.text.contains("assistant on worker m1"),
        "{}",
        last.text
    );
    let help = say(&m.hub, &tg_msg("/help")).remove(0).text;
    assert!(!help.contains("assistant on worker"), "{help}");
    // Slack goes the same way: a DM session on the worker.
    let outs =
        crate::telegram::handle_slack_message(&m.hub, "D123", None, "U1", "hi from slack").unwrap();
    assert!(!outs.is_empty());
    assert!(m.worker.db.get_task("sl_D123").unwrap().is_some());
}

#[test]
fn an_assistant_answer_comes_back_through_the_hubs_bot_with_its_confirm() {
    let m = assistant_mesh();
    report_once(&m);
    // The hub's bot sent the "thinking" message for the turn.
    let outs = say(&m.hub, &tg_msg("can you change the port?"));
    for o in outs {
        crate::telegram::send_outgoing_for_test(&m.hub, o);
    }
    assert!(m
        .hub
        .db
        .meta_get("telegram_interim:42")
        .unwrap()
        .is_some_and(|v| !v.is_empty()));
    // m1 runs the turn: an answer with a proposal (a Confirm card).
    std::fs::write(
        &m.worker.config_path,
        "listen = \"127.0.0.1:0\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
    )
    .unwrap();
    let run = m.worker.db.start_run("tg42", "claude", "opus").unwrap();
    m.worker
        .db
        .insert_event(
            run,
            "assistant",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"MARK-ANSWER **sure**.\nATR: /config set listen 127.0.0.1:9"}]}}"#,
        )
        .unwrap();
    m.worker.db.finish_run(run, "success", Some(0)).unwrap();
    crate::telegram::deliver_assistant_result(&m.worker, "tg42", run, "success");
    // Nothing went out with the worker's own token: it is held for the hub.
    assert!(!m
        .worker_tg
        .lock()
        .unwrap()
        .iter()
        .any(|b| b.contains("MARK-ANSWER")));
    assert!(held_replies(&m) >= 2, "answer and Confirm card");
    let reply = report_once(&m);
    assert!(
        reply["alerts_stored"].as_array().unwrap().len() >= 2,
        "{reply}"
    );
    let hcfg = m.hub.config.read().unwrap().clone();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let answer = sent_by_hub(&m, "MARK-ANSWER").expect("the hub's bot sent the answer");
    assert!(answer.contains("<b>sure</b>"), "Markdown as HTML: {answer}");
    assert!(answer.contains("on worker m1"), "says where: {answer}");
    // The Confirm card's button is kept on the hub for m1 (the report had
    // the key), so a tap goes back to m1.
    let card = sent_by_hub(&m, "127.0.0.1:9")
        .unwrap_or_else(|| panic!("the Confirm card: {:?}", m.hub_tg.lock().unwrap()));
    let v: Value = serde_json::from_str(&card).unwrap();
    let data: Vec<String> = v["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r.as_array().unwrap().clone())
        .filter_map(|b| b["callback_data"].as_str().map(str::to_string))
        .collect();
    let yes = data
        .iter()
        .find(|d| {
            kept_callback(&m.hub.db, d).is_some_and(|(w, d)| w == "m1" && d.starts_with("y:"))
        })
        .unwrap_or_else(|| panic!("no kept Confirm in {card}"));
    assert!(yes.starts_with(CB_PREFIX));
    // The "thinking" message is gone, and the answer is no task: a reply to
    // it is chat again.
    assert!(m
        .hub
        .db
        .meta_get("telegram_interim:42")
        .unwrap()
        .is_none_or(|v| v.is_empty()));
    assert!(m.hub.db.meta_get("tg_msg_task:42:501").unwrap().is_none());
}

#[test]
fn watch_cards_reminders_and_item_questions_come_through_the_hub() {
    let m = assistant_mesh();
    report_once(&m);
    // `/watch on` reaches every worker; each says what it did.
    let out = say(&m.hub, &tg_msg("/watch on")).remove(0).text;
    assert!(out.contains("worker m1"), "{out}");
    assert!(out.to_lowercase().contains("watch"), "{out}");
    assert_eq!(
        m.worker.db.meta_get("watch.target").unwrap().as_deref(),
        Some("tg:42"),
        "m1 watches for this chat"
    );
    assert!(m.hub.db.meta_get("watch.target").unwrap().is_none());
    // A reminder that m1 sends is held for the hub and sent by its bot.
    let wcfg = m.worker.config.read().unwrap().clone();
    crate::telegram::send_to_origin(&m.worker, &wcfg, "tg:42", "MARK-REMIND at noon");
    assert_eq!(held_replies(&m), 1);
    report_once(&m);
    let hcfg = m.hub.config.read().unwrap().clone();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    assert!(sent_by_hub(&m, "MARK-REMIND").is_some());
    assert!(
        m.hub.db.meta_get("tg_msg_task:42:501").unwrap().is_none(),
        "a reminder is bound to no task"
    );
}

#[test]
fn a_down_assistant_worker_sends_nothing_and_says_so() {
    let m = assistant_mesh();
    // Named in [hub] assistant_worker and gone: nothing is sent.
    m.hub.config.write().unwrap().hub.assistant_worker = "m1".into();
    m.hub.config.write().unwrap().workers[0].status_url = "http://127.0.0.1:1/status".into();
    let out = say(&m.hub, &tg_msg("hello")).remove(0).text;
    assert!(out.contains("assistant runs on worker m1"), "{out}");
    assert!(out.contains("not reachable"), "{out}");
    assert!(out.contains("not sent"), "{out}");
    // A name that is no worker.
    m.hub.config.write().unwrap().hub.assistant_worker = "nosuch".into();
    let out = say(&m.hub, &tg_msg("hello")).remove(0).text;
    assert!(out.contains("assistant_worker = \"nosuch\""), "{out}");
    // `hub-host`: m1's status_url is on loopback.
    m.hub.config.write().unwrap().hub.assistant_worker = "hub-host".into();
    assert_eq!(
        crate::hub_chat::assistant::pick(&m.hub, &[])
            .unwrap()
            .0
            .name,
        "m1"
    );
    // Picked by the hub, with no worker up: nothing is sent.
    m.hub.config.write().unwrap().hub.assistant_worker.clear();
    let out = say(&m.hub, &tg_msg("hello")).remove(0).text;
    assert!(out.contains("not sent"), "{out}");
    assert!(m.worker.db.list_tasks().unwrap().is_empty());
    assert!(m.hub.db.list_tasks().unwrap().is_empty());
}

#[test]
fn the_hub_moves_the_assistant_off_a_worker_that_went_away_and_says_so() {
    let m = assistant_mesh();
    // The hub had picked worker `old`, which answered once and is gone now.
    {
        let mut c = m.hub.config.write().unwrap();
        let mut old = c.workers[0].clone();
        old.name = "old".into();
        old.label = "atr:old".into();
        old.status_url = "http://127.0.0.1:1/status".into();
        c.workers.insert(0, old);
    }
    let st = m.worker.status_json();
    m.hub.hub_view.note("old", Ok(&st), jiff::Timestamp::now());
    m.hub.db.meta_set("hub_assistant_worker", "old").unwrap();
    let outs = say(&m.hub, &tg_msg("hello"));
    assert!(
        outs[0]
            .text
            .contains("moved from worker old (not reachable) to worker m1"),
        "{outs:?}"
    );
    assert!(m.worker.db.get_task("tg42").unwrap().is_some());
    // It stays on m1.
    let outs = say(&m.hub, &tg_msg("again"));
    assert!(!outs[0].text.contains("moved"), "{outs:?}");
    assert_eq!(
        m.hub
            .db
            .meta_get("hub_assistant_worker")
            .unwrap()
            .as_deref(),
        Some("m1")
    );
}

#[test]
fn an_assistant_answer_waits_for_the_hub_and_the_worker_sends_it_when_the_hub_is_down() {
    let m = assistant_mesh();
    report_once(&m);
    let wcfg = m.worker.config.read().unwrap().clone();
    assert!(crate::hub_report::leave_chat_to_hub(
        &m.worker,
        &wcfg,
        "tg42",
        "tg:42",
        "MARK-LATE-ANSWER",
        None,
    ));
    crate::hub_report::age_held_for_test(&m.worker, 3600);
    m.worker.config.write().unwrap().hub_report.hub_url = "http://127.0.0.1:1".into();
    let cfg = m.worker.config.read().unwrap().clone();
    assert!(crate::hub_report::report_now_for_test(&m.worker, &cfg).is_err());
    assert!(
        m.worker_tg
            .lock()
            .unwrap()
            .iter()
            .any(|b| b.contains("MARK-LATE-ANSWER")),
        "the worker sent it itself"
    );
}

#[test]
fn an_older_worker_and_the_routes_checks() {
    let m = assistant_mesh();
    // A worker older than this part refuses kind `chat`.
    let old = serve(axum::Router::new().route(
        ROUTE,
        // Drain the POST body before replying 400 so the client never hits TCP RST.
        axum::routing::post(|_body: axum::body::Bytes| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(json!({"ok": false, "error": "bad request: unknown variant `chat`"})),
            )
        }),
    ));
    m.hub.config.write().unwrap().workers[0].status_url = format!("{old}/status");
    m.hub.config.write().unwrap().hub.assistant_worker = "m1".into();
    let out = say(&m.hub, &tg_msg("hello")).remove(0).text;
    assert!(out.contains("older atr"), "{out}");
    // The worker's route takes only chat and the assistant's commands.
    let post = |body: Value| -> u16 {
        match ureq::post(&format!("{}{ROUTE}", m.worker_url))
            .set("Authorization", &format!("Bearer {KEY}"))
            .send_json(body)
        {
            Ok(r) => r.status(),
            Err(ureq::Error::Status(c, _)) => c,
            Err(e) => panic!("{e}"),
        }
    };
    let chat = |text: &str| json!({"kind": "chat", "chat": 42, "text": text});
    assert_eq!(post(chat("/config set telegram.enabled true")), 400);
    assert_eq!(post(chat("/add app do it")), 400);
    assert_eq!(post(chat("  ")), 400);
    assert_eq!(post(chat("/new")), 200);
    assert_eq!(post(chat("what runs now?")), 200);
    // Plain `drain <worker>` is chat here, never a hub command.
    m.worker.db.delete_task("tg42").ok();
    assert_eq!(post(chat("drain m1")), 200);
    assert!(
        m.worker.db.get_task("tg42").unwrap().is_some(),
        "an assistant turn"
    );
    assert!(
        !m.hub.config.read().unwrap().workers[0].hold,
        "nothing drained"
    );
    assert_eq!(
        post(json!({"kind": "chat", "chat": 7, "text": "hi"})),
        403,
        "a chat the worker does not know"
    );
}

#[test]
fn single_host_keeps_its_own_assistant() {
    // A worker with its own bot on sends its own answers: nothing is held.
    let m = assistant_mesh();
    report_once(&m);
    m.worker.config.write().unwrap().telegram.enabled = true;
    let wcfg = m.worker.config.read().unwrap().clone();
    assert!(!crate::hub_report::leave_chat_to_hub(
        &m.worker, &wcfg, "tg42", "tg:42", "x", None
    ));
    // Chat on a worker's own bot is never handed anywhere.
    assert!(!routes_here(&m.worker));
}

#[test]
fn assistant_routing_pieces() {
    for w in [
        "/new",
        "/model",
        "/task_model",
        "/assistant",
        "/watch",
        "/memory",
        "/remember",
        "/items",
        "/needs-you",
        "/remind",
        "/skills",
        "/suggestions",
    ] {
        assert!(assistant_word(w), "{w}");
    }
    for w in [
        "/help", "/label", "/status", "/add", "/drain", "/config", "/nosuch",
    ] {
        assert!(!assistant_word(w), "{w}");
    }
    assert!(crate::hub_chat::assistant::on_hub_host(
        "http://127.0.0.1:7420/status"
    ));
    assert!(crate::hub_chat::assistant::on_hub_host(
        "http://localhost:7420/status"
    ));
    assert!(crate::hub_chat::assistant::on_hub_host(
        "http://[::1]:7420/status"
    ));
    assert!(!crate::hub_chat::assistant::on_hub_host(
        "https://host-a.example.com/status"
    ));
    assert!(!crate::hub_chat::assistant::on_hub_host(
        "http://127.0.0.2:7420/status"
    ));
    // A report's key: only the hub's own.
    let m = assistant_mesh();
    let hcfg = m.hub.config.read().unwrap().clone();
    assert!(crate::hub_report::report_keyed(
        &hcfg,
        Some(&format!("Bearer {KEY}"))
    ));
    assert!(!crate::hub_report::report_keyed(&hcfg, Some("Bearer nope")));
    assert!(!crate::hub_report::report_keyed(&hcfg, None));
    // The worker sends it only to an https or loopback hub.
    let mut wcfg = m.worker.config.read().unwrap().clone();
    assert_eq!(crate::hub_report::report_key(&wcfg).as_deref(), Some(KEY));
    wcfg.hub_report.hub_url = "http://hub.example.com:7421".into();
    assert!(crate::hub_report::report_key(&wcfg).is_none());
}

#[test]
fn a_report_without_the_key_drops_the_assistants_confirm() {
    let m = assistant_mesh();
    report_once(&m);
    let wcfg = m.worker.config.read().unwrap().clone();
    let markup = json!({"inline_keyboard": [
        [{"text": "Confirm", "callback_data": "y:3"}],
        [{"text": "Docs", "url": "https://example.com/docs"}],
    ]});
    assert!(crate::hub_report::leave_chat_to_hub(
        &m.worker,
        &wcfg,
        "tg42",
        "tg:42",
        "MARK-NOKEY",
        Some(&markup),
    ));
    // The hub's key changed: the worker's report comes without a good key.
    let other = m._dirs.0.path().join("other.token");
    std::fs::write(&other, "another-key").unwrap();
    m.hub.config.write().unwrap().hub.command_token_file = Some(other);
    report_once(&m);
    let hcfg = m.hub.config.read().unwrap().clone();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let msg = sent_by_hub(&m, "MARK-NOKEY").expect("the text still goes out");
    assert!(msg.contains("example.com/docs"), "{msg}");
    assert!(
        !msg.contains(CB_PREFIX),
        "no Confirm without the key: {msg}"
    );
}

#[test]
fn a_private_chat_topic_keeps_its_own_session_and_gets_its_answer() {
    let m = assistant_mesh();
    report_once(&m);
    let topic = |text: &str| {
        json!({"message": {"chat": {"id": 42, "type": "private"}, "from": {"id": 42},
            "message_thread_id": 7, "is_topic_message": true, "text": text}})
    };
    let outs = say(&m.hub, &topic("hello from a topic"));
    assert!(outs.iter().all(|o| o.thread_id == Some(7)), "{outs:?}");
    // The worker keeps the topic's own session.
    assert!(m.worker.db.get_task("tg42_t7").unwrap().is_some());
    assert!(m.worker.db.get_task("tg42").unwrap().is_none());
    let run = m.worker.db.start_run("tg42_t7", "claude", "opus").unwrap();
    m.worker
        .db
        .insert_event(
            run,
            "assistant",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"MARK-TOPIC answer"}]}}"#,
        )
        .unwrap();
    m.worker.db.finish_run(run, "success", Some(0)).unwrap();
    crate::telegram::deliver_assistant_result(&m.worker, "tg42_t7", run, "success");
    report_once(&m);
    let hcfg = m.hub.config.read().unwrap().clone();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let sent = sent_by_hub(&m, "MARK-TOPIC").expect("the hub's bot sent it");
    assert!(
        sent.contains("\"message_thread_id\":7"),
        "into the topic: {sent}"
    );
    // The worker sends it into the topic too when the hub is down.
    let wcfg = m.worker.config.read().unwrap().clone();
    assert!(crate::hub_report::leave_chat_to_hub(
        &m.worker,
        &wcfg,
        "tg42_t7",
        "tg:42/t7",
        "MARK-TOPIC-LATE",
        None,
    ));
    crate::hub_report::age_held_for_test(&m.worker, 3600);
    m.worker.config.write().unwrap().hub_report.hub_url = "http://127.0.0.1:1".into();
    let cfg = m.worker.config.read().unwrap().clone();
    assert!(crate::hub_report::report_now_for_test(&m.worker, &cfg).is_err());
    let late = m
        .worker_tg
        .lock()
        .unwrap()
        .iter()
        .find(|b| b.contains("MARK-TOPIC-LATE"))
        .cloned()
        .expect("sent by the worker");
    assert!(late.contains("\"message_thread_id\":7"), "{late}");
    assert_eq!(
        crate::telegram::parse_tg_target("tg:42/t7"),
        Some((42, Some(7)))
    );
    assert_eq!(crate::telegram::parse_tg_target("tg:42"), Some((42, None)));
    assert_eq!(crate::telegram::parse_tg_target("tg:42/tx"), None);
    assert_eq!(crate::telegram::tg_target(42, Some(7)), "tg:42/t7");
}

/// #513: a worker's watch card rides to the hub with the incident it is
/// about, so a hub that runs watch too can keep to one message.
#[test]
fn a_watch_card_rides_to_the_hub_with_its_incident() {
    let m = assistant_mesh();
    report_once(&m);
    let wcfg = m.worker.config.read().unwrap().clone();
    assert!(crate::hub_report::leave_watch_to_hub(
        &m.worker,
        &wcfg,
        "tg:42",
        "⚠️ app-9 failed (provider claude).",
        None,
        "app-9|failed",
    ));
    report_once(&m);
    let outbox = m.hub.db.meta_with_prefix("chat_outbox:").unwrap();
    assert!(
        outbox
            .iter()
            .any(|(_, v)| v.contains("\"incident\":\"app-9|failed\"")),
        "{outbox:?}"
    );
}
