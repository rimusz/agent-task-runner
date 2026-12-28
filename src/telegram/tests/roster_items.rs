//! The assistant roster (#673, part 2): each item belongs to one bot.
use super::*;
use crate::items::{LinkKind, Status};
use crate::notify::Event;

const ROSTER_ITEMS: &str = r#"
[telegram.items]
enabled = true

[telegram.assistant]
enabled = true

[[telegram.bot]]
name = "alpha"
telegram_chats = [7]
slack_channels = ["D0ALPHA01"]

[[telegram.bot]]
name = "beta"
telegram_chats = [8]
token_env = "ATR_TEST_TG_TOKEN_BETA_ITEMS"
"#;

fn roster() -> Arc<Shared> {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    std::env::set_var("ATR_TEST_TG_TOKEN_BETA_ITEMS", "tok-beta-items");
    harness_shared_with(ROSTER_ITEMS)
}

fn say(shared: &Shared, chat: i64, text: &str) -> Outgoing {
    let upd =
        json!({"message":{"chat":{"id":chat,"type":"private"},"from":{"id":chat},"text":text}});
    handle_update(shared, &upd).unwrap().remove(0)
}

fn tap_in(shared: &Shared, chat: i64, data: &str) -> Outgoing {
    let cb = json!({"callback_query":{"id":"1","from":{"id":chat},"data":data,"message":{"message_id":7,"chat":{"id":chat,"type":"private"}}}});
    handle_update(shared, &cb).unwrap().remove(0)
}

/// `/add` and its Confirm in `chat`; the key of the queued task.
fn start_task(shared: &Shared, chat: i64, prompt: &str) -> String {
    let card = say(shared, chat, &format!("/add {prompt}"));
    let o = tap_in(shared, chat, &callbacks_of(&card)[0]);
    assert!(o.text.contains("· item #"), "{}", o.text);
    o.task_key.expect("the queued task")
}

fn event(shared: &Shared, key: &str, event: Event, status: &str) {
    let mut task = shared.db.get_task(key).unwrap().unwrap();
    task.status = status.into();
    let cfg = shared.config.snapshot();
    crate::items::on_task_event(shared, &cfg, event, "body", &task);
}

/// The questions sent since the last call; each must be about `key`.
fn asked_about(key: &str) -> Vec<(String, String, Option<Value>)> {
    let sent = items_cmds::ASKED.take();
    assert!(
        sent.iter().all(|(_, text, _)| text.contains(key)),
        "{sent:?}"
    );
    sent
}

fn item(shared: &Shared, id: i64) -> crate::items::Item {
    shared.db.item_get(id).unwrap().unwrap()
}

#[test]
fn a_chat_sees_and_changes_only_its_own_bots_items() {
    let shared = roster();
    say(&shared, 42, "/item new Default plan");
    say(&shared, 7, "/item new Alpha plan");
    say(&shared, 8, "/item new Beta plan");
    let owners: Vec<String> = (1..=3).map(|id| item(&shared, id).bot).collect();
    assert_eq!(owners, vec!["", "alpha", "beta"]);

    for (chat, own, title) in [(42, 1, "Default"), (7, 2, "Alpha"), (8, 3, "Beta")] {
        for cmd in ["/items", "/items all"] {
            let list = say(&shared, chat, cmd).text;
            assert!(list.contains("Items · 1 open"), "{chat}: {list}");
            assert!(list.contains(&format!("{title} plan")), "{chat}: {list}");
            assert_eq!(list.matches(" plan").count(), 1, "{chat}: {list}");
        }
        for other in (1..=3).filter(|n| *n != own) {
            for cmd in [
                format!("/item {other}"),
                format!("/item {other} note hi"),
                format!("/done {other}"),
                format!("/needs_you {other} ok? | Yes"),
            ] {
                let o = say(&shared, chat, &cmd);
                assert_eq!(o.text, format!("no item #{other}"), "{chat}: {cmd}");
            }
        }
    }
    for id in 1..=3 {
        assert_eq!(item(&shared, id).status, Status::InProgress);
        assert!(shared.db.item_comments(id).unwrap().is_empty());
    }
    assert_eq!(say(&shared, 7, "/done 2").text, "✅ #2 done: Alpha plan");
}

#[test]
fn a_quick_reply_answers_only_an_item_of_that_chats_bot() {
    let shared = roster();
    say(&shared, 7, "/item new Alpha plan");
    let card = say(&shared, 7, "/needs_you 1 Go? | Yes | No");
    let yes = callbacks_of(&card).remove(0);
    for chat in [8, 42] {
        let o = tap_in(&shared, chat, &yes);
        assert!(!o.text.contains("Alpha plan"), "{}", o.text);
        assert!(o.text.contains("belongs to another bot"), "{}", o.text);
        assert_eq!(o.callback_toast.as_deref(), Some("Other bot"));
        assert_eq!(item(&shared, 1).status, Status::NeedsYou);
    }
    let o = tap_in(&shared, 7, &yes);
    assert!(o.text.contains("you answered: Yes"), "{}", o.text);
}

#[test]
fn a_bots_task_updates_its_item_and_asks_in_its_chat_with_its_token() {
    let shared = roster();
    let cfg = shared.config.read().telegram.clone();
    for (chat, bot, token) in [
        (42, "", "tok-secret"),
        (7, "alpha", "tok-secret"),
        (8, "beta", "tok-beta-items"),
    ] {
        let key = start_task(&shared, chat, &format!("question of {chat}"));
        let ids = shared.db.items_linked_to(LinkKind::Task, &key).unwrap();
        assert_eq!(ids.len(), 1, "{bot}: one item per task");
        let id = ids[0];
        assert_eq!(item(&shared, id).bot, bot);

        shared.db.item_set_status(id, Status::Waiting).unwrap();
        event(&shared, &key, Event::Start, "running");
        assert_eq!(item(&shared, id).status, Status::InProgress);

        event(&shared, &key, Event::Failed, "failed");
        let failed = item(&shared, id);
        assert_eq!(failed.status, Status::NeedsYou);
        assert!(failed.question.contains("failed"), "{}", failed.question);

        event(&shared, &key, Event::Finished, "waiting");
        assert_eq!(item(&shared, id).options, vec!["Done", "Not yet"]);
        let sent = asked_about(&key);
        assert_eq!(sent.len(), 1, "{bot}: {sent:?}");
        assert_eq!(sent[0].0, format!("tg:{chat}"));
        assert_eq!(token_for_chat(&cfg, chat).as_deref(), Some(token));

        let done = all_callbacks(&sent[0].2).remove(0);
        let o = tap_in(&shared, chat, &done);
        assert!(o.text.contains("you answered: Done"), "{}", o.text);
        assert_eq!(item(&shared, id).status, Status::Done);
    }
}

#[test]
fn a_notice_never_goes_to_a_chat_that_now_belongs_to_another_bot() {
    let shared = roster();
    // Each item was asked for in a chat that is another bot's now.
    for (bot, origin, told) in [
        ("alpha", "tg:8", Some("tg:7")),
        ("beta", "sl:D0ALPHA01", Some("tg:8")),
        ("", "tg:7", Some("tg:42")),
        ("gone", "tg:42", None),
        ("alpha", "sl:D0ALPHA01", Some("sl:D0ALPHA01")),
        ("alpha", "", None),
    ] {
        let key = format!("moved-{bot}-{}", origin.replace(':', "-"));
        shared.db.upsert_task(&key, "/r", None).unwrap();
        let id = shared
            .db
            .item_create_linked(bot, "Moved", "", origin, LinkKind::Task, &key)
            .unwrap();
        event(&shared, &key, Event::Finished, "waiting");
        let sent: Vec<String> = asked_about(&format!("{key} finished"))
            .into_iter()
            .map(|s| s.0)
            .collect();
        assert_eq!(sent, told.into_iter().collect::<Vec<_>>(), "{key}");
        // Told or not, the item keeps the question.
        assert_eq!(item(&shared, id).status, Status::NeedsYou);
    }
}

/// With owners listed the items are the owners': a moved notice goes only to
/// an owner's chat, never to a guest's.
#[test]
fn a_moved_notice_goes_only_to_an_owner_when_owners_are_listed() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        "[telegram.items]\nenabled = true\n[telegram.agent]\nenabled = true\n\
         [[telegram.agent.owner]]\nname = \"owner\"\ntelegram = 9\n\
         [[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7, 9]\n\
         [[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8]\n",
    );
    for (bot, origin, told) in [("alpha", "tg:8", Some("tg:9")), ("beta", "tg:7", None)] {
        let key = format!("owned-{bot}");
        shared.db.upsert_task(&key, "/r", None).unwrap();
        shared
            .db
            .item_create_linked(bot, "Moved", "", origin, LinkKind::Task, &key)
            .unwrap();
        event(&shared, &key, Event::Finished, "waiting");
        let sent: Vec<String> = asked_about(&key).into_iter().map(|s| s.0).collect();
        assert_eq!(sent, told.into_iter().collect::<Vec<_>>(), "{key}");
    }
}

/// A moved notice falls back only to a front end that can deliver it: with
/// Telegram off here (and no hub to send it), the bot's Slack entry.
#[test]
fn a_moved_notice_skips_a_front_end_that_is_off() {
    let shared = roster();
    shared.config.write().telegram.enabled = false;
    shared.config.write().slack.enabled = true;
    let key = "moved-off".to_string();
    shared.db.upsert_task(&key, "/r", None).unwrap();
    shared
        .db
        .item_create_linked("alpha", "Moved", "", "tg:8", LinkKind::Task, &key)
        .unwrap();
    event(&shared, &key, Event::Finished, "waiting");
    let sent: Vec<String> = asked_about(&key).into_iter().map(|s| s.0).collect();
    assert_eq!(sent, vec!["sl:D0ALPHA01".to_string()]);
    // Slack off too: nowhere, and the item keeps the question.
    shared.config.write().slack.enabled = false;
    let key = "moved-off-both".to_string();
    shared.db.upsert_task(&key, "/r", None).unwrap();
    let id = shared
        .db
        .item_create_linked("alpha", "Moved", "", "tg:8", LinkKind::Task, &key)
        .unwrap();
    event(&shared, &key, Event::Finished, "waiting");
    assert!(asked_about(&key).is_empty());
    assert_eq!(item(&shared, id).status, Status::NeedsYou);
}

/// A task's config can predate a reload that moved its chat to another
/// bot: the question follows the live config, not the task's copy.
#[test]
fn a_question_is_routed_by_the_live_config_after_a_reload() {
    let shared = roster();
    let key = start_task(&shared, 7, "reloaded work");
    let stale = shared.config.snapshot();
    {
        let mut cfg = shared.config.write();
        // Alpha's Slack DM is its next home; Slack must be on to reach it.
        cfg.slack.enabled = true;
        let bots = &mut cfg.telegram.bots;
        bots.iter_mut()
            .find(|b| b.name == "alpha")
            .unwrap()
            .telegram_chats = vec![];
        bots.iter_mut()
            .find(|b| b.name == "beta")
            .unwrap()
            .telegram_chats = vec![8, 7];
    }
    let mut task = shared.db.get_task(&key).unwrap().unwrap();
    task.status = "waiting".into();
    crate::items::on_task_event(&shared, &stale, Event::Finished, "body", &task);
    // Chat 7 is beta's now; alpha's next home is its Slack DM.
    let sent: Vec<String> = asked_about(&key).into_iter().map(|s| s.0).collect();
    assert_eq!(sent, vec!["sl:D0ALPHA01".to_string()]);
}

#[test]
fn a_replys_item_lines_act_as_the_bot_the_run_ran_as() {
    let shared = roster();
    let run =
        |bot: &str, cmd: &str| items_cmds::handle_for_session(&shared, 7, "tg7", cmd, bot).text;
    assert!(run("alpha", "/item new From alpha").contains("#1 From alpha"));
    assert_eq!(item(&shared, 1).bot, "alpha");
    // The chat's other bots, and one that left the config, see nothing.
    assert_eq!(run("beta", "/items"), "No open items in this chat.");
    assert_eq!(run("beta", "/item 1"), "no item #1");
    assert!(run("gone", "/item new Lost").contains("no longer configured"));
    assert_eq!(shared.db.items_list(false, 10).unwrap().len(), 1);
    // The turn's prompt holds that bot's items only.
    assert!(crate::items::prompt_block(&shared.db, "alpha", "tg:7").contains("From alpha"));
    assert_eq!(crate::items::prompt_block(&shared.db, "", "tg:7"), "");
}

/// The shape a later handoff needs: a bot can own an item it did not ask
/// for, and an event of a task two bots' items link reaches both.
#[test]
fn an_item_made_for_another_bot_is_that_bots() {
    let shared = roster();
    let key = start_task(&shared, 7, "shared work");
    let handed = shared
        .db
        .item_create_linked("beta", "Handed over", "", "tg:8", LinkKind::Task, &key)
        .unwrap();
    assert!(say(&shared, 8, "/items").text.contains("Handed over"));
    assert!(!say(&shared, 7, "/items").text.contains("Handed over"));
    event(&shared, &key, Event::Finished, "waiting");
    let mut told: Vec<String> = asked_about(&key).into_iter().map(|s| s.0).collect();
    told.sort();
    assert_eq!(told, vec!["tg:7", "tg:8"]);
    assert_eq!(item(&shared, handed).status, Status::NeedsYou);
}

/// Off by default: with no `[[telegram.bot]]` every item is the default
/// assistant's, and the replies and notices are, byte for byte, the ones of
/// a build without the roster.
#[test]
fn no_roster_leaves_items_exactly_as_they_were() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with("[telegram.items]\nenabled = true\n");
    assert!(!shared.config.read().has_bots());
    assert_eq!(
        say(&shared, 42, "/items").text,
        "No open items. /items all shows closed ones; /item new <title> adds one."
    );
    say(&shared, 42, "/item new Plan | it works");
    // Made in another chat: a typed list holds every chat's items.
    shared.db.item_create("Elsewhere", "", "tg:43").unwrap();
    let key = start_task(&shared, 42, "what is 2+2?");
    assert_eq!(
        say(&shared, 42, "/items").text,
        "Items · 3 open (0 need you)\n\
         #3 ▶ in progress · what is 2+2?\n\
         #2 ▶ in progress · Elsewhere\n\
         #1 ▶ in progress · Plan\n\
         /item <n> · /done <n> · /needs_you <n> · /items all"
    );
    assert!((1..=3).all(|id| item(&shared, id).bot.is_empty()));

    event(&shared, &key, Event::Finished, "waiting");
    let sent = asked_about(&key);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "tg:42");
    assert_eq!(
        sent[0].1,
        format!("❓ #3 what is 2+2?\nTask {key} finished. Is this done?")
    );
    // A question goes to its origin, whatever chat that is.
    shared.db.item_needs_you(2, "elsewhere-ok?", &[]).unwrap();
    items_cmds::ask_owner(&shared, &item(&shared, 2));
    let sent = asked_about("elsewhere-ok?");
    assert_eq!(sent[0].0, "tg:43");
    assert_eq!(
        sent[0].1,
        "❓ #2 Elsewhere\nelsewhere-ok?\n/item 2 · /done 2"
    );
    assert_eq!(
        crate::items::prompt_block(&shared.db, "", "tg:43"),
        "## Your items (open)\n#2 needs you · Elsewhere — asked: elsewhere-ok?\n"
    );
    assert_eq!(say(&shared, 42, "/done 2").text, "✅ #2 done: Elsewhere");
}
