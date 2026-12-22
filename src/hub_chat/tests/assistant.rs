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

/// The hub's bot sent the "thinking" message for a new turn of chat 42.
fn thinking_up(m: &Mesh, text: &str) {
    for o in say(&m.hub, &tg_msg(text)) {
        crate::telegram::send_outgoing_for_test(&m.hub, o);
    }
    assert!(interim_up(m), "the thinking message is up");
}

fn interim_up(m: &Mesh) -> bool {
    m.hub
        .db
        .meta_get("telegram_interim:42")
        .unwrap()
        .is_some_and(|v| !v.is_empty())
}

/// m1 answers chat 42's turn with `text`; the answer is held for the hub.
fn answer_on_worker(m: &Mesh, text: &str) {
    let run = m.worker.db.start_run("tg42", "claude", "opus").unwrap();
    let ev = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}});
    m.worker
        .db
        .insert_event(run, "assistant", &ev.to_string())
        .unwrap();
    m.worker.db.finish_run(run, "success", Some(0)).unwrap();
    crate::telegram::deliver_assistant_result(&m.worker, "tg42", run, "success");
}

/// #540: the held answer wakes the worker's report loop, the stored answer
/// wakes the hub's chat-reply loop, and the answer goes out before the
/// "thinking" message is removed.
#[test]
fn an_answer_goes_out_at_once_and_before_the_thinking_message_goes() {
    let m = assistant_mesh();
    report_once(&m);
    m.worker.fleet.hub_link.take_reply();
    thinking_up(&m, "how is it going?");
    answer_on_worker(&m, "MARK-ORDER all fine");
    assert!(
        m.worker.fleet.hub_link.take_reply(),
        "the report loop is woken"
    );
    report_once(&m);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            m.hub.fleet.hub_link.chat_pushed(),
        )
        .await
        .expect("the hub's chat-reply loop is woken");
    });
    let before = m.hub_tg.lock().unwrap().len();
    let hcfg = m.hub.config.read().unwrap().clone();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let sent: Vec<String> = m.hub_tg.lock().unwrap()[before..].to_vec();
    let answer = sent
        .iter()
        .position(|b| b.contains("MARK-ORDER"))
        .unwrap_or_else(|| panic!("no answer in {sent:?}"));
    let gone = sent
        .iter()
        .position(|b| b.contains("\"message_id\":501") && !b.contains("MARK-ORDER"))
        .unwrap_or_else(|| panic!("the thinking message was not removed: {sent:?}"));
    assert!(answer < gone, "answer first: {sent:?}");
    assert!(!interim_up(&m));
}

/// #540, timing: with the worker's report loop and the hub's chat-reply
/// loop running, a held answer reaches Telegram in well under a second.
/// Before, an assistant answer (no task event) waited for the 15 s held
/// gap on a 2 s tick, then for a full hub pass.
#[test]
fn a_held_answer_reaches_telegram_without_waiting_for_a_tick() {
    let m = assistant_mesh();
    report_once(&m);
    thinking_up(&m, "timing");
    let _ = m.worker.db.meta_set("hub_report_state", "");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.spawn(crate::hub_report::report_loop(m.worker.clone(), false));
    rt.spawn(crate::hub::chat_reply_loop(m.hub.clone()));
    let wcfg = m.worker.config.read().unwrap().clone();
    let reported =
        || crate::hub_report::delivery(&wcfg, &m.worker.db).is_some_and(|l| !l.last_ok.is_empty());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !reported() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(reported(), "the report loop never reported");
    let t = std::time::Instant::now();
    answer_on_worker(&m, "MARK-FAST quick");
    let until = t + std::time::Duration::from_secs(60);
    while sent_by_hub(&m, "MARK-FAST").is_none() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let took = t.elapsed();
    assert!(sent_by_hub(&m, "MARK-FAST").is_some(), "never sent");
    eprintln!("held answer to Telegram: {took:?}");
    // Before: at least the 15 s held gap after the last good report.
    assert!(took < std::time::Duration::from_secs(10), "took {took:?}");
    rt.shutdown_background();
}

/// #540: an answer Telegram does not take stays in the hub's outbox, with
/// the "thinking" message up, and goes on a later pass; after three failed
/// tries it is dropped.
#[test]
fn an_answer_telegram_refuses_is_tried_again_then_dropped() {
    let m = assistant_mesh();
    report_once(&m);
    thinking_up(&m, "are you there?");
    answer_on_worker(&m, "MARK-RETRY yes");
    report_once(&m);
    let good = m.hub.config.read().unwrap().telegram.api_base.clone();
    m.hub.config.write().unwrap().telegram.api_base = "http://127.0.0.1:1".into();
    let hcfg = m.hub.config.read().unwrap().clone();
    let outbox = |m: &Mesh| m.hub.db.meta_with_prefix("chat_outbox:").unwrap().len();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    assert!(outbox(&m) > 0, "kept for another try");
    assert!(interim_up(&m), "the thinking message stays meanwhile");
    // Telegram is back: the next pass sends it and removes the message.
    m.hub.config.write().unwrap().telegram.api_base = good;
    let hcfg = m.hub.config.read().unwrap().clone();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    assert!(sent_by_hub(&m, "MARK-RETRY").is_some());
    assert_eq!(outbox(&m), 0);
    assert!(!interim_up(&m));
    // One that never gets through (Telegram answers 503 to every send) is
    // dropped after three tries, and the "thinking" message says so.
    thinking_up(&m, "still there?");
    answer_on_worker(&m, "MARK-NEVER no");
    report_once(&m);
    let (api, got) = telegram_answering(axum::http::StatusCode::SERVICE_UNAVAILABLE);
    m.hub.config.write().unwrap().telegram.api_base = api;
    let hcfg = m.hub.config.read().unwrap().clone();
    assert!(crate::hub_report::flush_chat_alerts(&m.hub, &hcfg), "kept");
    assert!(crate::hub_report::flush_chat_alerts(&m.hub, &hcfg), "kept");
    assert!(
        !crate::hub_report::flush_chat_alerts(&m.hub, &hcfg),
        "given up"
    );
    assert_eq!(outbox(&m), 0, "dropped after three tries");
    assert!(m
        .hub
        .db
        .meta_with_prefix("chat_outbox_tries:")
        .unwrap()
        .is_empty());
    assert!(!interim_up(&m));
    let edits = got.lock().unwrap().clone();
    assert!(
        edits
            .iter()
            .any(|(path, body)| path.ends_with("/editMessageText")
                && body.contains("could not be delivered")),
        "{edits:?}"
    );
}

/// A fake Telegram that answers `status` to every `sendMessage` and ok to
/// anything else; every (path, body) it got.
#[allow(clippy::type_complexity)]
fn telegram_answering(
    status: axum::http::StatusCode,
) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
    let got = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let g = got.clone();
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
        let g = g.clone();
        async move {
            let path = uri.path().to_string();
            g.lock()
                .unwrap()
                .push((path.clone(), String::from_utf8_lossy(&body).to_string()));
            if path.ends_with("/sendMessage") {
                (
                    status,
                    axum::Json(json!({"ok": false, "description": "no"})),
                )
            } else {
                (
                    axum::http::StatusCode::OK,
                    axum::Json(json!({"ok": true, "result": true})),
                )
            }
        }
    });
    (serve(app), got)
}

/// #540: an answer Telegram refused (HTTP 400, plain text too) is not sent
/// again (nor is one whose delivery is unknown, so it cannot post twice).
/// The refused one is not in the chat: the "thinking" message says so
/// instead of going as if it had been answered.
#[test]
fn an_answer_telegram_refuses_for_good_is_not_sent_again() {
    let m = assistant_mesh();
    report_once(&m);
    thinking_up(&m, "one more");
    answer_on_worker(&m, "MARK-REFUSED nope");
    report_once(&m);
    let (api, got) = telegram_answering(axum::http::StatusCode::BAD_REQUEST);
    m.hub.config.write().unwrap().telegram.api_base = api;
    let hcfg = m.hub.config.read().unwrap().clone();
    assert!(!crate::hub_report::flush_chat_alerts(&m.hub, &hcfg));
    assert!(m
        .hub
        .db
        .meta_with_prefix("chat_outbox:")
        .unwrap()
        .is_empty());
    let sends = |g: &Arc<Mutex<Vec<(String, String)>>>| {
        g.lock()
            .unwrap()
            .iter()
            .filter(|(p, b)| p.ends_with("/sendMessage") && b.contains("MARK-REFUSED"))
            .count()
    };
    let n = sends(&got);
    assert!(n >= 1);
    let seen = got.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|(p, b)| p.ends_with("/editMessageText") && b.contains("could not be delivered")),
        "the undelivered line: {seen:#?}"
    );
    assert!(
        !seen.iter().any(|(p, _)| p.ends_with("/deleteMessage")),
        "not taken down as answered: {seen:#?}"
    );
    assert!(!interim_up(&m));
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    assert_eq!(sends(&got), n, "not sent again");
}

/// The id of the "thinking" message the hub has on record for chat 42.
fn interim_id(m: &Mesh) -> Option<i64> {
    m.hub
        .db
        .meta_get("telegram_interim:42")
        .unwrap()
        .and_then(|v| v.split(':').next().and_then(|i| i.parse().ok()))
}

/// #540: one answer in two rows (a long answer in parts). A new turn is
/// routed, and its "thinking" message posted, while the first row is being
/// sent; the second row only gets through on a later pass. The first row
/// ends the old turn's message; neither row touches the new turn's.
#[test]
fn a_later_row_of_an_answer_leaves_the_next_turns_thinking_message() {
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    let m = assistant_mesh();
    report_once(&m);
    let got = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let fail_p2 = Arc::new(AtomicBool::new(true));
    let next_id = Arc::new(AtomicI64::new(1000));
    let (g, hub, fail, ids) = (got.clone(), m.hub.clone(), fail_p2.clone(), next_id.clone());
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
        let (g, hub, fail, ids) = (g.clone(), hub.clone(), fail.clone(), ids.clone());
        async move {
            let path = uri.path().to_string();
            let text = String::from_utf8_lossy(&body).to_string();
            g.lock().unwrap().push((path.clone(), text.clone()));
            let send = path.ends_with("/sendMessage");
            if send && text.contains("MARK-P1") {
                // The next message arrives meanwhile: routed, and its
                // "thinking" message posted.
                tokio::task::spawn_blocking(move || {
                    for o in say(&hub, &tg_msg("and the next question")) {
                        crate::telegram::send_outgoing_for_test(&hub, o);
                    }
                })
                .await
                .unwrap();
            }
            if send && text.contains("MARK-P2") && fail.load(Ordering::SeqCst) {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({"ok": false})),
                );
            }
            let id = ids.fetch_add(1, Ordering::SeqCst);
            (
                axum::http::StatusCode::OK,
                axum::Json(json!({"ok": true, "result": {"message_id": id}})),
            )
        }
    });
    m.hub.config.write().unwrap().telegram.api_base = serve(app);
    thinking_up(&m, "a long one please");
    let old = interim_id(&m).expect("the old turn's message");
    let long = format!(
        "MARK-P1 {} MARK-P2",
        "lorem ipsum dolor sit amet ".repeat(220)
    );
    answer_on_worker(&m, &long);
    report_once(&m);
    let outbox = |m: &Mesh| m.hub.db.meta_with_prefix("chat_outbox:").unwrap().len();
    assert!(outbox(&m) >= 2, "two rows");
    let hcfg = m.hub.config.read().unwrap().clone();
    assert!(
        crate::hub_report::flush_chat_alerts(&m.hub, &hcfg),
        "row 2 kept"
    );
    let new = interim_id(&m).expect("the new turn's message is up");
    assert_ne!(new, old);
    let deleted = |id: i64| {
        got.lock().unwrap().iter().any(|(p, b)| {
            p.ends_with("/deleteMessage") && b.contains(&format!("\"message_id\":{id}"))
        })
    };
    assert!(deleted(old), "the old turn's message is taken down");
    assert!(!deleted(new), "not the new turn's");
    // Row 2 gets through on a later pass: it ends nothing.
    fail_p2.store(false, Ordering::SeqCst);
    assert!(!crate::hub_report::flush_chat_alerts(&m.hub, &hcfg));
    assert_eq!(outbox(&m), 0);
    assert!(got
        .lock()
        .unwrap()
        .iter()
        .any(|(p, b)| p.ends_with("/sendMessage") && b.contains("MARK-P2")));
    assert_eq!(interim_id(&m), Some(new), "the new turn's message stays");
    assert!(!deleted(new));
    assert!(m
        .hub
        .db
        .meta_get("telegram_interim:42:answered")
        .unwrap()
        .is_none());
}

/// #540: the answer flush has taken its mark (no message up yet) and is in
/// its send when Telegram returns the "thinking" message for that turn: the
/// answer takes it down, as before.
#[test]
fn a_thinking_message_recorded_during_the_answer_send_is_taken_down() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let m = assistant_mesh();
    report_once(&m);
    let outs = say(&m.hub, &tg_msg("slow thinking"));
    answer_on_worker(&m, "MARK-SLOW done");
    report_once(&m);
    let got = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let answering = Arc::new(AtomicBool::new(false));
    let (g, hub, flag) = (got.clone(), m.hub.clone(), answering.clone());
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri, body: axum::body::Bytes| {
        let (g, hub, flag) = (g.clone(), hub.clone(), flag.clone());
        async move {
            let path = uri.path().to_string();
            let text = String::from_utf8_lossy(&body).to_string();
            g.lock().unwrap().push((path.clone(), text.clone()));
            let send = path.ends_with("/sendMessage");
            let wait = |done: &dyn Fn() -> bool| {
                let until = std::time::Instant::now() + Duration::from_secs(10);
                while !done() && std::time::Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
            };
            let mut id = 1;
            if send && text.contains(crate::telegram::INTERIM_PREFIX) {
                // Returned only once the answer is being sent.
                let flag = flag.clone();
                tokio::task::spawn_blocking(move || wait(&|| flag.load(Ordering::SeqCst)))
                    .await
                    .unwrap();
                id = 900;
            } else if send && text.contains("MARK-SLOW") {
                flag.store(true, Ordering::SeqCst);
                // Held until the "thinking" message is on record.
                let hub = hub.clone();
                tokio::task::spawn_blocking(move || {
                    wait(&|| {
                        hub.db
                            .meta_get("telegram_interim:42")
                            .unwrap()
                            .is_some_and(|v| !v.is_empty())
                    })
                })
                .await
                .unwrap();
                id = 901;
            }
            axum::Json(json!({"ok": true, "result": {"message_id": id}}))
        }
    });
    m.hub.config.write().unwrap().telegram.api_base = serve(app);
    let hub = m.hub.clone();
    let thinking = std::thread::spawn(move || {
        for o in outs {
            crate::telegram::send_outgoing_for_test(&hub, o);
        }
    });
    let hcfg = m.hub.config.read().unwrap().clone();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    thinking.join().unwrap();
    assert!(!interim_up(&m), "not left up");
    let seen = got.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|(p, b)| p.ends_with("/deleteMessage") && b.contains("\"message_id\":900")),
        "{seen:?}"
    );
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
    m.hub
        .fleet
        .hub_view
        .note("old", Ok(&st), jiff::Timestamp::now());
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
fn a_report_without_the_key_posts_none_of_the_assistants_messages() {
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
    // A report without the hub's key is a doorbell: the hub sends nothing
    // of it (the worker sends the message itself).
    assert!(
        sent_by_hub(&m, "MARK-NOKEY").is_none(),
        "an unkeyed report posts no message"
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

/// #541: the hub's "thinking" message goes out before "typing" (the chat
/// sees it one round trip sooner).
#[test]
fn the_thinking_message_goes_before_typing() {
    let m = assistant_mesh();
    let before = m.hub_tg.lock().unwrap().len();
    thinking_up(&m, "order please");
    let sent: Vec<String> = m.hub_tg.lock().unwrap()[before..].to_vec();
    let thinking = sent
        .iter()
        .position(|b| b.contains(crate::telegram::INTERIM_PREFIX))
        .unwrap_or_else(|| panic!("{sent:?}"));
    let typing = sent
        .iter()
        .position(|b| b.contains("\"action\":\"typing\""))
        .unwrap_or_else(|| panic!("{sent:?}"));
    assert!(thinking < typing, "{sent:?}");
}

/// #541: a "thinking" message with no answer after an hour says so; a late
/// answer still goes to the chat.
#[test]
fn a_thinking_message_with_no_answer_for_an_hour_says_so() {
    let m = assistant_mesh();
    report_once(&m);
    thinking_up(&m, "anyone there?");
    let hcfg = m.hub.config.read().unwrap().clone();
    let now = jiff::Timestamp::now().as_second();
    assert_eq!(
        crate::telegram::expire_hub_interims(&m.hub, &hcfg.telegram, now),
        0,
        "not yet"
    );
    assert!(interim_up(&m));
    let later = now + crate::telegram::NO_ANSWER_SECS + 1;
    assert_eq!(
        crate::telegram::expire_hub_interims(&m.hub, &hcfg.telegram, later),
        1
    );
    assert!(!interim_up(&m));
    let edit = m
        .hub_tg
        .lock()
        .unwrap()
        .iter()
        .find(|b| b.contains("No answer came from the worker"))
        .cloned()
        .unwrap_or_else(|| panic!("{:?}", m.hub_tg.lock().unwrap()));
    assert!(edit.contains("\"message_id\":501"), "{edit}");
    answer_on_worker(&m, "MARK-LATE-ANSWER");
    report_once(&m);
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    assert!(sent_by_hub(&m, "MARK-LATE-ANSWER").is_some());
}

/// #541: an answer whose HTML is much longer than its Markdown (escapes)
/// goes in parts sized on the HTML: each fits in one report row, so none is
/// cut inside a tag, and the whole text arrives.
#[test]
fn a_long_answer_is_split_on_its_html_not_cut_inside_it() {
    let m = assistant_mesh();
    report_once(&m);
    thinking_up(&m, "a long one");
    let line = "a<b & c>d **bold** & <tag> && << >> &&& \n";
    let text = format!("MARK-HEAD\n{}MARK-TAIL", line.repeat(120));
    answer_on_worker(&m, &text);
    report_once(&m);
    let hcfg = m.hub.config.read().unwrap().clone();
    let before = m.hub_tg.lock().unwrap().len();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let parts: Vec<Value> = m.hub_tg.lock().unwrap()[before..]
        .iter()
        .filter_map(|b| serde_json::from_str::<Value>(b).ok())
        .filter(|v| v["text"].as_str().is_some_and(|t| t.contains("&amp;")))
        .collect();
    assert!(parts.len() > 1, "{parts:?}");
    let all: String = parts
        .iter()
        .map(|v| v["text"].as_str().unwrap().to_string())
        .collect();
    assert!(
        all.contains("MARK-HEAD") && all.contains("MARK-TAIL"),
        "{all}"
    );
    for p in &parts {
        let t = p["text"].as_str().unwrap();
        assert!(t.len() <= crate::hub_report::MAX_REPLY_BYTES, "{}", t.len());
        assert_eq!(t.matches("<b>").count(), t.matches("</b>").count(), "{t}");
        assert!(!t.ends_with('&') && !t.contains("&am\n"), "{t}");
    }
}
