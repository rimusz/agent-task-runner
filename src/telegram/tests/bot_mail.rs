//! The assistant roster (#673, part 4): messages between bots.
use super::*;
use crate::bot_mail::{BotMessage, Kind, State, SOURCE};
use crate::telegram::{SentAsBot, SENT_AS_BOT};

const ROSTER: &str = r#"
[telegram.items]
enabled = true

[telegram.assistant]
enabled = true

[[telegram.bot]]
name = "alpha"
telegram_chats = [7]
persona_file = "{root}/alpha.md"

[[telegram.bot]]
name = "beta"
telegram_chats = [8]
persona_file = "{root}/beta.md"
memory_dir = "{root}/beta-memory"
token_env = "ATR_TEST_TG_TOKEN_BETA_MAIL"
"#;

fn with(extra: &str) -> Arc<Shared> {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    std::env::set_var("ATR_TEST_TG_TOKEN_BETA_MAIL", "tok-beta-mail");
    SENT_AS_BOT.take();
    harness_shared_with(extra)
}

fn roster() -> Arc<Shared> {
    with(ROSTER)
}

/// What went to a chat unasked since the last call.
fn sent() -> Vec<SentAsBot> {
    SENT_AS_BOT.take()
}

/// One finished turn of `bot` in `key` that answers `text`: it takes the
/// messages waiting there, as the scheduler does.
fn turn(shared: &Shared, key: &str, bot: &str, text: &str) -> Vec<Outgoing> {
    if shared.db.get_task(key).unwrap().is_none() {
        shared.db.upsert_task(key, "/repo", None).unwrap();
    }
    let run = shared
        .db
        .try_start_run_as(key, "claude", "", 8, bot)
        .unwrap()
        .unwrap();
    let ids: Vec<i64> = shared
        .db
        .pending_messages(key)
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    shared.db.mark_consumed(&ids, run).unwrap();
    let ev = json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}});
    shared
        .db
        .insert_event(run, "assistant", &ev.to_string())
        .unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    assistant_reply(shared, key, run, "success")
}

/// The one turn waiting in `key`, which must be a bot message.
fn waiting(shared: &Shared, key: &str) -> String {
    let mut msgs = shared.db.pending_messages(key).unwrap();
    assert_eq!(msgs.len(), 1, "{key}: {msgs:?}");
    let m = msgs.remove(0);
    assert_eq!(m.source, SOURCE);
    m.body
}

fn idle(shared: &Shared, key: &str) -> bool {
    shared.db.pending_messages(key).unwrap().is_empty()
}

fn msg(shared: &Shared, id: i64) -> BotMessage {
    shared.db.bot_message_get(id).unwrap().unwrap()
}

/// Off unless the roster has two bots: with none or one (or switched off) a
/// reply with these lines is, byte for byte, the reply without them, the
/// prompt says nothing, the tick does nothing and no table is made.
#[test]
fn fewer_than_two_bots_change_nothing() {
    let base = "[telegram.assistant]\nenabled = true\n";
    let one = format!("{base}[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [42]\n");
    let off = format!("{ROSTER}[telegram.bot_messages]\nenabled = false\n");
    for (extra, key, bot) in [
        (base.to_string(), "tg42", ""),
        (one, "tg42", "alpha"),
        (off, "tg7", "alpha"),
    ] {
        let shared = with(&extra);
        let lines = "ATR: /ask beta hello\nATR: /handoff beta Work | now\nATR: /reply 1 ok";
        let with_lines: Vec<String> = turn(&shared, key, bot, &format!("Sure.\n{lines}"))
            .into_iter()
            .map(|o| o.text)
            .collect();
        assert_eq!(with_lines, vec!["Sure."], "{extra}");
        assert_eq!(
            turn(&shared, key, bot, lines)[0].text,
            "(no assistant text)"
        );
        bot_mail_cmds::on_tick(&shared);
        assert!(sent().is_empty());
        assert!(!shared.db.bot_mail_tables_exist(), "{extra}");
        let cfg = shared.config.snapshot().with_bot_for_key(key);
        assert_eq!(crate::bot_mail::prompt_lines(&cfg), "");
        let mut prefix = String::new();
        extend_assistant_prefix(&cfg, &mut prefix);
        assert!(!prefix.contains("## Other assistants"), "{extra}");
    }
}

#[test]
fn a_bot_knows_the_others_and_the_default_assistant_does_not() {
    let shared = roster();
    let cfg = shared.config.snapshot();
    let lines = |key: &str| crate::bot_mail::prompt_lines(&cfg.for_key(key));
    assert!(lines("tg7").contains("You are alpha. The other assistants here are: beta."));
    assert!(lines("tg8").contains("You are beta. The other assistants here are: alpha."));
    assert_eq!(lines("tg42"), "");
}

/// A question is a turn of the recipient: in its chat, as that bot. Both
/// chats show it, each through its own bot's token.
#[test]
fn a_question_is_a_turn_of_the_other_bot_and_both_chats_show_it() {
    let shared = roster();
    let outs = turn(
        &shared,
        "tg7",
        "alpha",
        "I will ask beta.\nATR: /ask beta Is the build green?",
    );
    let shown = "✉️ alpha → beta · question #1\nIs the build green?";
    assert_eq!(outs.len(), 2, "{outs:?}");
    assert_eq!(outs[0].text, "I will ask beta.");
    assert_eq!((outs[1].chat_id, outs[1].text.as_str()), (7, shown));

    let told = sent();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].target, "tg:8");
    assert_eq!(told[0].text, shown);
    assert_eq!(told[0].bot, "beta");
    assert_eq!(told[0].token.as_deref(), Some("tok-beta-mail"));

    let body = waiting(&shared, "tg8");
    assert!(body.starts_with("## Bot message #1\n"), "{body}");
    assert!(body.contains("Is the build green?"), "{body}");
    assert!(body.contains("ATR: /reply 1 <answer>"), "{body}");
    // The turn runs as beta: its row, workspace, persona and memory.
    assert_eq!(shared.db.task_bot("tg8").unwrap().as_deref(), Some("beta"));
    let repo = shared.db.get_task("tg8").unwrap().unwrap().repo.unwrap();
    assert!(repo.ends_with("assistant-bots/assistant-beta"), "{repo}");
    let cfg = shared.config.snapshot().with_bot_for_key("tg8");
    assert!(cfg.telegram.agent.persona_file.ends_with("beta.md"));
    assert!(cfg.telegram.agent.memory.dir.ends_with("beta-memory"));
    let m = msg(&shared, 1);
    assert_eq!((m.kind, m.state), (Kind::Question, State::Delivered));
    assert!(idle(&shared, "tg7"));
}

/// A reply goes to the bot, chat and thread of the message it names.
#[test]
fn a_reply_comes_back_to_the_asking_chat_in_the_same_thread() {
    let shared = roster();
    // Asked in a topic of alpha's chat: the answer comes back to it.
    turn(&shared, "tg7_t5", "alpha", "ATR: /ask beta Which branch?");
    turn(&shared, "tg7_t5", "alpha", "ATR: /ask beta Unrelated?");
    sent();
    let outs = turn(
        &shared,
        "tg8",
        "beta",
        "It is main.\nATR: /reply 1 It is main.",
    );
    let shown = "✉️ beta → alpha · reply #3 to #1\nIt is main.";
    assert_eq!(outs[1].text, shown);
    let told = sent();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        (told[0].target.as_str(), told[0].text.as_str()),
        ("tg:7", shown)
    );
    assert_eq!(told[0].bot, "alpha");
    assert_eq!(told[0].token.as_deref(), Some("tok-secret"));
    let m = msg(&shared, 3);
    assert_eq!((m.thread, m.reply_to, m.hop), (1, Some(1), 1));
    assert_eq!(m.to_session, "tg7_t5");
    let body = waiting(&shared, "tg7_t5");
    assert!(
        body.contains("It follows question #1 (alpha → beta):"),
        "{body}"
    );
    assert!(body.contains("Which branch?"), "{body}");
    assert_eq!(shared.db.bot_thread_messages(1).unwrap().len(), 2);

    // Only a message written to this bot can be answered.
    shared
        .db
        .enqueue_message("tg8", "hello", "telegram")
        .unwrap();
    for id in [3, 99] {
        let outs = turn(&shared, "tg8", "beta", &format!("ATR: /reply {id} hm"));
        assert_eq!(
            outs[1].text,
            format!("✉️ Not sent: no message #{id} to beta")
        );
    }
}

/// A handoff is the recipient's item; it starts its task the usual way.
#[test]
fn a_handoff_makes_an_item_of_the_recipient_which_starts_tasks_as_usual() {
    let shared = roster();
    let outs = turn(
        &shared,
        "tg7",
        "alpha",
        "ATR: /handoff beta Fix the login | tests pass and a PR is open",
    );
    assert_eq!(
        outs[1].text,
        "✉️ alpha → beta · handoff #1 · item #1\nFix the login\ntests pass and a PR is open"
    );
    let it = shared.db.item_get(1).unwrap().unwrap();
    assert_eq!((it.bot.as_str(), it.origin.as_str()), ("beta", "tg:8"));
    assert_eq!(it.title, "Fix the login");
    assert_eq!(it.done_means, "tests pass and a PR is open");
    assert!(crate::items::prompt_block(&shared.db, "beta", "tg:8").contains("Fix the login"));
    assert_eq!(crate::items::prompt_block(&shared.db, "alpha", "tg:7"), "");
    assert!(waiting(&shared, "tg8").contains("It is your item #1."));
    // Nothing but the two chat turns exists: the handoff starts no task.
    assert!(queued_non_assistant(&shared).is_empty());
    let outs = turn(&shared, "tg8", "beta", "On it.\nATR: /add fix the login");
    assert!(outs[1].markup.is_some(), "asks first, as ever: {outs:?}");
    assert!(queued_non_assistant(&shared).is_empty());

    // With items off the work is still handed over.
    shared.config.write().telegram.items.enabled = false;
    let outs = turn(&shared, "tg7", "alpha", "ATR: /handoff beta More work");
    assert_eq!(outs[1].text, "✉️ alpha → beta · handoff #2\nMore work");
    assert_eq!(shared.db.items_list(false, 10).unwrap().len(), 1);
}

#[test]
fn only_another_bot_of_the_roster_can_be_written_to() {
    let shared = roster();
    for (line, why) in [
        ("/ask alpha hi", "alpha cannot message itself"),
        ("/ask @Alpha: hi", "alpha cannot message itself"),
        (
            "/ask gamma hi",
            "no assistant \"gamma\" in the roster (there are: beta)",
        ),
        ("/ask beta", "usage: /ask <bot> <question>"),
        (
            "/handoff beta | x",
            "usage: /handoff <bot> <title> | <what is needed>",
        ),
        ("/reply x hi", "usage: /reply <message number> <text>"),
    ] {
        let outs = turn(&shared, "tg7", "alpha", &format!("ATR: {line}"));
        assert_eq!(outs[1].text, format!("✉️ Not sent: {why}"), "{line}");
    }
    // The default assistant is no bot of the roster.
    let outs = turn(&shared, "tg42", "", "ATR: /ask beta hi");
    assert!(outs[1].text.contains("only an assistant of the roster"));
    assert!(sent().is_empty());
    assert!(shared.db.bot_messages_queued().unwrap().is_empty());
    assert!(idle(&shared, "tg8"));
}

/// Two bots that always answer each other stop at the cap: the last message
/// still arrives, both chats are told once, and nothing more is sent.
#[test]
fn a_ping_pong_stops_at_the_cap_and_tells_both_chats() {
    for (limits, why, stored) in [
        ("max_messages = 4\nmax_hops = 50", "max_messages = 4", 4),
        ("max_messages = 50\nmax_hops = 2", "max_hops = 2", 3),
        ("", "max_hops = 4", 5),
    ] {
        let shared = with(&format!("{ROSTER}[telegram.bot_messages]\n{limits}\n"));
        turn(&shared, "tg7", "alpha", "ATR: /ask beta ping?");
        let (mut stops, mut refused) = (Vec::new(), 0);
        let mut turns = 0;
        for _ in 0..60 {
            let (key, bot, other) = match (idle(&shared, "tg7"), idle(&shared, "tg8")) {
                (true, false) => ("tg8", "beta", "alpha"),
                (false, true) => ("tg7", "alpha", "beta"),
                (true, true) => break,
                (false, false) => panic!("two turns at once"),
            };
            turns += 1;
            let last = waiting(&shared, key).contains("reached its limit and is stopped");
            assert_eq!(last, turns == stored, "{why}");
            // A bot that opens a new question instead of a reply gets no
            // new thread either.
            for o in turn(&shared, key, bot, &format!("ATR: /ask {other} again?")) {
                refused +=
                    usize::from(o.text == format!("✉️ Not sent: thread #1 is stopped ({why})"));
                if o.text.starts_with("🛑") {
                    stops.push(o);
                }
            }
        }
        assert_eq!((turns, refused), (stored, 1), "{why}");
        assert_eq!(shared.db.bot_threads(10).unwrap().len(), 1, "one thread");
        assert_eq!(shared.db.bot_thread_messages(1).unwrap().len(), stored);
        let thread = shared.db.bot_thread_get(1).unwrap().unwrap();
        assert_eq!(thread.stopped.as_deref(), Some(why));

        assert_eq!(stops.len(), 1, "{stops:?}");
        let told: Vec<SentAsBot> = sent()
            .into_iter()
            .filter(|s| s.text.starts_with("🛑"))
            .collect();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].text, stops[0].text);
        assert!(told[0].text.contains(why), "{}", told[0].text);
        assert!(told[0].text.ends_with("again?"), "with the last message");
        let mut chats = vec![format!("tg:{}", stops[0].chat_id), told[0].target.clone()];
        chats.sort();
        assert_eq!(chats, vec!["tg:7", "tg:8"]);

        // A person can start a new one.
        shared
            .db
            .enqueue_message("tg7", "ask again", "telegram")
            .unwrap();
        turn(&shared, "tg7", "alpha", "ATR: /ask beta fresh?");
        assert_eq!(shared.db.bot_threads(10).unwrap().len(), 2);
    }
}

/// A third bot of the thread, in neither chat of the last message, is told.
#[test]
fn every_bot_of_a_stopped_thread_is_told() {
    let shared = with(&format!(
        "{ROSTER}[[telegram.bot]]\nname = \"gamma\"\ntelegram_chats = [9]\n\
         [telegram.bot_messages]\nmax_messages = 3\n"
    ));
    turn(&shared, "tg7", "alpha", "ATR: /ask beta who knows?");
    turn(&shared, "tg8", "beta", "ATR: /ask gamma do you know?");
    sent();
    turn(&shared, "tg9", "gamma", "ATR: /reply 2 no");
    let mut chats: Vec<String> = sent()
        .into_iter()
        .filter(|s| s.text.starts_with("🛑"))
        .map(|s| s.target)
        .collect();
    chats.sort();
    // gamma's own chat has it as the answer of its turn.
    assert_eq!(chats, vec!["tg:7", "tg:8"]);
}

/// A turn that handles one thread cannot write into another one, so the
/// limits of its own thread hold. A person's turn may answer any.
#[test]
fn a_reply_to_another_thread_waits_for_a_turn_of_a_person() {
    let shared = roster();
    turn(&shared, "tg7", "alpha", "ATR: /ask beta one?");
    turn(&shared, "tg8", "beta", "Later.");
    turn(&shared, "tg7", "alpha", "ATR: /ask beta two?");
    let outs = turn(&shared, "tg8", "beta", "ATR: /reply 1 yes");
    assert_eq!(
        outs[1].text,
        "✉️ Not sent: message #1 is of thread #1; this turn handles thread #2"
    );
    shared
        .db
        .enqueue_message("tg8", "answer the first too", "telegram")
        .unwrap();
    let outs = turn(&shared, "tg8", "beta", "ATR: /reply 1 yes");
    assert!(outs[1].text.contains("reply #3 to #1"), "{outs:?}");
}

/// A one-off `@provider` of an earlier message is gone; the chat's own
/// `/assistant` choice stays.
#[test]
fn a_bot_message_turn_uses_the_chats_provider_not_a_one_off() {
    let shared = roster();
    let hint = || shared.db.get_task("tg8").unwrap().unwrap().provider_hint;
    shared.db.upsert_task("tg8", "/repo", None).unwrap();
    shared.db.set_provider_hint("tg8", "one-off").unwrap();
    turn(&shared, "tg7", "alpha", "ATR: /ask beta one?");
    assert!(!idle(&shared, "tg8"));
    assert_eq!(hint(), "");
    turn(&shared, "tg8", "beta", "Yes.");
    crate::telegram::assistant::set_assistant_pin(&shared.config, &shared.db, 8, "claude");
    turn(&shared, "tg7", "alpha", "ATR: /ask beta two?");
    assert_eq!(hint(), "claude");
}

/// The turn after a bot message's `/diag` is still that message's turn.
#[test]
fn a_diag_round_does_not_leave_the_thread() {
    let shared = roster();
    turn(&shared, "tg7", "alpha", "ATR: /ask beta healthy?");
    turn(&shared, "tg8", "beta", "Checking.");
    shared
        .db
        .enqueue_message("tg8", "output", diag::DIAG_SOURCE)
        .unwrap();
    turn(&shared, "tg8", "beta", "ATR: /ask alpha which host?");
    let m = msg(&shared, 2);
    assert_eq!((m.thread, m.reply_to, m.hop), (1, Some(1), 1));
    // A person's message ends it.
    shared
        .db
        .enqueue_message("tg8", "hello", "telegram")
        .unwrap();
    turn(&shared, "tg8", "beta", "ATR: /ask alpha new topic?");
    assert_eq!(msg(&shared, 3).thread, 3);
}

/// A busy or over-budget recipient reads it later, once, from the tick.
#[test]
fn a_message_waits_for_a_free_chat_and_for_the_budget() {
    let shared = roster();
    turn(&shared, "tg7", "alpha", "ATR: /ask beta one?");
    let outs = turn(&shared, "tg7", "alpha", "ATR: /ask beta two?");
    assert!(
        outs[1]
            .text
            .ends_with("\n(beta reads it later: it is busy)"),
        "{}",
        outs[1].text
    );
    bot_mail_cmds::on_tick(&shared);
    assert!(waiting(&shared, "tg8").contains("one?"), "one per turn");
    turn(&shared, "tg8", "beta", "Yes.");
    {
        let mut cfg = shared.config.write();
        let beta = cfg.telegram.bots.iter_mut().find(|b| b.name == "beta");
        beta.unwrap().budget.turns = 1;
    }
    bot_mail_cmds::on_tick(&shared);
    assert!(idle(&shared, "tg8"), "its daily budget is used");
    assert_eq!(msg(&shared, 2).state, State::Queued);
    {
        let mut cfg = shared.config.write();
        let beta = cfg.telegram.bots.iter_mut().find(|b| b.name == "beta");
        beta.unwrap().budget.turns = 5;
    }
    bot_mail_cmds::on_tick(&shared);
    assert!(waiting(&shared, "tg8").contains("two?"));
    turn(&shared, "tg8", "beta", "Yes.");
    bot_mail_cmds::on_tick(&shared);
    assert!(idle(&shared, "tg8"), "delivered once");
}

/// A question of `from` to beta that waits, as if its chat was busy.
fn queued(shared: &Shared, from: &str, session: &str, to_session: &str) -> BotMessage {
    let new = crate::db::NewBotMessage {
        reply_to: None,
        from,
        to: "beta",
        kind: Kind::Question,
        body: "hi",
        from_session: session,
        to_session,
        item: None,
    };
    match shared.db.bot_message_send(&new, 4, 8).unwrap() {
        crate::db::BotSend::Stored { message, .. } => *message,
        other => panic!("{other:?}"),
    }
}

/// Senders and the tick that deliver to one bot at the same moment queue one
/// turn: the others see it busy, and a message is never delivered twice nor
/// marked failed by the one that came late.
#[test]
fn deliveries_at_the_same_time_queue_one_turn() {
    for _ in 0..5 {
        let shared = roster();
        let one = queued(&shared, "alpha", "tg7", "tg8");
        let two = queued(&shared, "alpha", "tg7_t5", "tg8");
        let cfg = shared.config.snapshot();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|s| {
            for m in [&one, &one, &two, &two] {
                let (shared, cfg, start) = (&shared, &cfg, &start);
                s.spawn(move || {
                    start.wait();
                    bot_mail_cmds::deliver(shared, cfg, m).unwrap();
                });
            }
        });
        waiting(&shared, "tg8");
        let mut states = [msg(&shared, one.id).state, msg(&shared, two.id).state];
        states.sort_by_key(|s| s.as_str());
        assert_eq!(states, [State::Delivered, State::Queued]);
    }
}

/// The budget is the bot's, not the chat's: with one turn left, a message in
/// its second chat waits while the first one's turn has not started.
#[test]
fn a_waiting_turn_in_another_chat_counts_for_the_budget() {
    let two_chats = ROSTER.replace(
        "telegram_chats = [8]",
        "telegram_chats = [8, 9]\ndaily_turns = 1",
    );
    let shared = with(&two_chats);
    let one = queued(&shared, "alpha", "tg7", "tg8");
    let two = queued(&shared, "alpha", "tg7", "tg9");
    let cfg = shared.config.snapshot();
    assert_eq!(bot_mail_cmds::deliver(&shared, &cfg, &one).unwrap(), None);
    let why = bot_mail_cmds::deliver(&shared, &cfg, &two).unwrap();
    assert_eq!(why.as_deref(), Some("it is busy"));
    turn(&shared, "tg8", "beta", "Yes.");
    let why = bot_mail_cmds::deliver(&shared, &cfg, &two).unwrap();
    assert!(why.is_some(), "the one turn is used");
    assert!(idle(&shared, "tg9"));
}

/// A third bot gets only what the bot in the middle wrote to it; the one
/// that asked sees its own question with the answer.
#[test]
fn a_third_bot_does_not_get_the_first_ones_text() {
    let shared = with(&format!(
        "{ROSTER}[[telegram.bot]]\nname = \"gamma\"\ntelegram_chats = [9]\n"
    ));
    turn(&shared, "tg7", "alpha", "ATR: /ask beta private-to-beta?");
    turn(
        &shared,
        "tg8",
        "beta",
        "ATR: /ask gamma only this?\nATR: /reply 1 I asked gamma",
    );
    let body = waiting(&shared, "tg9");
    assert!(body.contains("only this?"), "{body}");
    assert!(!body.contains("private-to-beta"), "{body}");
    assert!(!sent()
        .iter()
        .any(|s| s.target == "tg:9" && s.text.contains("private-to-beta")));
    assert!(waiting(&shared, "tg7").contains("private-to-beta"));
    // A handoff neither.
    turn(&shared, "tg9", "gamma", "ATR: /handoff alpha Look | please");
    turn(&shared, "tg7", "alpha", "Fine.");
    bot_mail_cmds::on_tick(&shared);
    assert!(!waiting(&shared, "tg7").contains("only this?"));
}

/// Slack: a bot with only a Slack entry takes the question there, and its
/// answer comes back.
#[test]
fn a_slack_bot_takes_part() {
    let shared = with(
        "[slack]\nenabled = true\n[telegram.assistant]\nenabled = true\n\
         [[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\n\
         [[telegram.bot]]\nname = \"beta\"\nslack_channels = [\"D0BETA001\"]\n",
    );
    turn(&shared, "tg7", "alpha", "ATR: /ask beta there?");
    let told = sent();
    assert_eq!(
        (told[0].target.as_str(), told[0].bot.as_str()),
        ("sl:D0BETA001", "beta")
    );
    let key = msg(&shared, 1).to_session;
    assert!(key.starts_with("sl_D0BETA001"), "{key}");
    assert!(waiting(&shared, &key).contains("there?"));
    turn(&shared, &key, "beta", "ATR: /reply 1 yes");
    assert!(waiting(&shared, "tg7").contains("yes"));
}

/// A turn that cannot be queued fails its message for good: both chats and
/// the state say so, and the tick does not try again.
#[test]
fn a_message_that_cannot_be_delivered_fails_once() {
    let shared = roster();
    let root = shared.config.read().worktree_root.join("_src");
    std::fs::create_dir_all(&root).unwrap();
    // A file where the bots' workspaces go.
    std::fs::write(root.join("assistant-bots"), "x").unwrap();
    let outs = turn(&shared, "tg7", "alpha", "ATR: /ask beta hi");
    assert!(outs[1].text.contains("\n(not delivered: "), "{outs:?}");
    assert_eq!(msg(&shared, 1).state, State::Failed);
    let told = sent();
    assert_eq!(told.len(), 2, "the message, then that it failed: {told:?}");
    assert!(told[1].target == "tg:8" && told[1].text.contains("not delivered: "));
    bot_mail_cmds::on_tick(&shared);
    assert!(sent().is_empty() && idle(&shared, "tg8"));
}

/// With owners listed, a guest's bot reaches no other bot, and nothing is
/// said in a guest's chat.
#[test]
fn with_owners_only_owner_chats_take_part() {
    let shared = with(
        "[telegram.assistant]\nenabled = true\n[telegram.agent]\nenabled = true\n\
         [[telegram.agent.owner]]\nname = \"owner\"\ntelegram = 7\n\
         [[telegram.agent.owner]]\nname = \"second\"\ntelegram = 9\n\
         [[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\n\
         [[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8, 9]\n\
         [[telegram.bot]]\nname = \"gamma\"\ntelegram_chats = [10]\n",
    );
    let outs = turn(&shared, "tg8", "beta", "ATR: /ask alpha tell me all");
    assert!(
        outs[1].text.contains("only from an owner's chat"),
        "{outs:?}"
    );
    let outs = turn(&shared, "tg7", "alpha", "ATR: /ask gamma hi");
    assert!(outs[1].text.contains("gamma has no chat"), "{outs:?}");
    assert!(sent().is_empty());
    turn(&shared, "tg7", "alpha", "ATR: /ask beta hi");
    assert_eq!(sent()[0].target, "tg:9");
    assert!(idle(&shared, "tg8") && !idle(&shared, "tg9"));
}

/// A watch or suggestions turn drives no command, so it sends nothing.
#[test]
fn a_read_only_turn_sends_nothing() {
    let shared = roster();
    shared.db.upsert_task("tg7", "/repo", None).unwrap();
    shared
        .db
        .enqueue_message("tg7", "pass", super::super::suggestions::SOURCE)
        .unwrap();
    let outs = turn(&shared, "tg7", "alpha", "Idea.\nATR: /ask beta hi");
    assert_eq!(outs.len(), 1, "{outs:?}");
    assert!(!shared.db.bot_mail_tables_exist());
}

/// The hub's check of whose chat a notice is for reads a topic too.
#[test]
fn a_topic_target_belongs_to_its_chats_bot() {
    let shared = roster();
    let cfg = shared.config.snapshot();
    assert!(target_is_bots(&cfg, "tg:7/t5", "alpha"));
    assert!(!target_is_bots(&cfg, "tg:7/t5", "beta"));
    assert!(target_is_bots(&cfg, "tg:8", "beta"));
}
