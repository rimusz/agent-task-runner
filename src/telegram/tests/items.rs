//! `/items`, `/item`, `/done`, `/needs_you` (#402, part A).
use super::*;

const ITEMS_ON: &str = "[telegram.items]\nenabled = true\n";

fn say(shared: &Shared, text: &str) -> Outgoing {
    handle_update(shared, &tg_msg(text)).unwrap().remove(0)
}

/// The items tables of the state db, read with a separate read-only
/// connection (a read never creates them).
fn items_tables(shared: &Shared) -> i64 {
    let path = shared.config.read().unwrap().state_db.clone();
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('items', 'item_links', 'item_comments')",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn items_off_answers_off_hides_the_commands_and_touches_no_table() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    for cmd in [
        "/items",
        "/items all",
        "/item 1",
        "/item new x",
        "/done 1",
        "/needs_you 1",
        "/needs-you 1 ok?",
    ] {
        let o = say(&shared, cmd);
        assert_eq!(o.text, items_cmds::ITEMS_OFF, "{cmd}");
        assert!(o.markup.is_none());
    }
    let o = tap(&shared, "iy:1:0:00000000");
    assert_eq!(o.text, items_cmds::ITEMS_OFF);
    assert_eq!(items_tables(&shared), 0, "items off: no table made");
    let help = say(&shared, "/help");
    assert!(!help.text.contains("/needs_you"), "{}", help.text);
    let full = tap(&shared, "hp:admin");
    assert!(!full.text.contains("/needs_you"), "{}", full.text);
}

#[test]
fn an_item_from_new_through_needs_you_and_a_quick_reply_to_done() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ITEMS_ON);
    assert!(say(&shared, "/items").text.starts_with("No open items"));
    assert_eq!(items_tables(&shared), 0, "listing makes no table");

    let o = say(
        &shared,
        "/item new Ship the login fix | PR merged and green",
    );
    assert!(
        o.text.starts_with("Added.\n#1 Ship the login fix"),
        "{}",
        o.text
    );
    assert!(
        o.text.contains("done means: PR merged and green"),
        "{}",
        o.text
    );
    let it = shared.db.item_get(1).unwrap().unwrap();
    assert_eq!(it.origin, "tg:42");

    let o = say(&shared, "/needs_you 1 Merge now? | Yes | Later");
    assert!(o.text.contains("needs you: Merge now?"), "{}", o.text);
    let buttons = callbacks_of(&o);
    assert_eq!(buttons.len(), 2, "{buttons:?}");
    let row = &o.markup.as_ref().unwrap()["inline_keyboard"][0];
    assert_eq!(row[0]["text"], "Yes");
    assert_eq!(row[1]["text"], "Later");

    let list = say(&shared, "/items");
    assert!(list.text.contains("1 open (1 need you)"), "{}", list.text);
    assert!(
        list.text
            .contains("#1 ❓ needs you · Ship the login fix — Merge now?"),
        "{}",
        list.text
    );

    // The owner taps "Yes": kept as a note, back to in progress.
    let o = tap(&shared, &buttons[0]);
    assert!(o.text.contains("you answered: Yes"), "{}", o.text);
    assert_eq!(o.edit_message_id, Some(7));
    let it = shared.db.item_get(1).unwrap().unwrap();
    assert_eq!(it.status, crate::items::Status::InProgress);
    assert!(it.question.is_empty() && it.options.is_empty());
    let notes = shared.db.item_comments(1).unwrap();
    assert_eq!(notes[0].author, "owner");
    assert_eq!(notes[0].body, "answered: Yes");
    // The same button again changes nothing.
    let again = tap(&shared, &buttons[1]);
    assert!(again.text.contains("already answered"), "{}", again.text);
    assert_eq!(shared.db.item_comments(1).unwrap().len(), 1);

    let o = say(&shared, "/item #1 note CI is green");
    assert!(o.text.starts_with("Noted."), "{}", o.text);
    assert!(o.text.contains("owner: CI is green"), "{}", o.text);

    let o = say(&shared, "/done 1");
    assert_eq!(o.text, "✅ #1 done: Ship the login fix");
    assert!(say(&shared, "/items").text.starts_with("No open items"));
    let all = say(&shared, "/items all");
    assert!(
        all.text.contains("#1 ✅ done · Ship the login fix"),
        "{}",
        all.text
    );

    // The hyphen form and usage errors.
    let o = say(&shared, "/needs-you 1");
    assert!(o.text.contains("❓ needs you"), "{}", o.text);
    assert_eq!(say(&shared, "/done 99").text, "no item #99");
    assert!(say(&shared, "/item x").text.starts_with("usage: /item"));
    assert!(say(&shared, "/done").text.starts_with("usage: /done"));
    assert!(say(&shared, "/item new").text.starts_with("usage: /item"));
    let help = say(&shared, "/help");
    assert!(help.text.contains("📋 Items: /items"), "{}", help.text);
    let full = tap(&shared, "hp:admin");
    assert!(full.text.contains("/needs_you &lt;n&gt;"), "{}", full.text);
    assert!(full.text.chars().count() < 4000, "{}", full.text.len());
}

#[test]
fn the_full_help_with_agent_and_items_on_fits_one_message() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!("{ITEMS_ON}[telegram.agent]\nenabled = true\n"));
    let full = tap(&shared, "hp:admin");
    assert!(full.text.contains("/whoami") && full.text.contains("/needs_you"));
    assert!(
        full.text.chars().count() < 4096,
        "{}",
        full.text.chars().count()
    );
}

#[test]
fn a_button_from_an_older_question_does_not_answer_the_new_one() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ITEMS_ON);
    say(&shared, "/item new Release");
    let old = callbacks_of(&say(&shared, "/needs_you 1 Cut it? | Yes | No"));
    let new = callbacks_of(&say(&shared, "/needs_you 1 Which day? | Mon | Tue"));
    let o = tap(&shared, &old[0]);
    assert!(o.text.contains("has changed"), "{}", o.text);
    assert_eq!(
        shared.db.item_get(1).unwrap().unwrap().status,
        crate::items::Status::NeedsYou
    );
    let o = tap(&shared, &new[1]);
    assert!(o.text.contains("you answered: Tue"), "{}", o.text);
}

#[test]
fn with_owners_listed_only_an_owner_uses_items() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!(
        "{ITEMS_ON}[telegram.agent]\nenabled = true\n[[telegram.agent.owner]]\nname = \"owner\"\ntelegram = 7\n"
    ));
    shared.db.item_create("Mine", "", "tg:7").unwrap();
    let opts: Vec<String> = vec!["Yes".into()];
    shared.db.item_needs_you(1, "ok?", &opts).unwrap();
    for cmd in [
        "/items",
        "/item 1",
        "/done 1",
        "/needs_you 1",
        "/item new x",
    ] {
        let o = say(&shared, cmd);
        assert!(o.text.contains("only an owner"), "{cmd}: {}", o.text);
    }
    let it = shared.db.item_get(1).unwrap().unwrap();
    let data = items_cmds::quick_reply_markup(&it).unwrap()["inline_keyboard"][0][0]
        ["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let o = tap(&shared, &data);
    assert!(o.text.contains("only an owner"), "{}", o.text);
    assert_eq!(o.callback_toast.as_deref(), Some(OWNER_ONLY_TOAST));
    assert_eq!(shared.db.items_list(true, 10).unwrap().len(), 1);
    assert_eq!(
        shared.db.item_get(1).unwrap().unwrap().status,
        crate::items::Status::NeedsYou
    );
}

#[test]
fn items_commands_run_where_the_bot_runs_even_in_the_hub_service() {
    assert!(!commands::needs_task_runner("/items", false));
    assert!(!commands::needs_task_runner("/needs-you 3", false));
    assert!(!commands::needs_task_runner("/done 3", false));
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ITEMS_ON);
    shared.role.set(crate::app::Role::Hub).unwrap();
    let o = say(&shared, "/item new On the hub");
    assert!(o.text.contains("#1 On the hub"), "{}", o.text);
}

#[test]
fn slack_items_words_need_items_on_and_a_number() {
    use super::commands::slack_word_command as w;
    assert_eq!(w(true, true, false, "items").as_deref(), Some("/items"));
    assert_eq!(
        w(true, true, false, "Items all").as_deref(),
        Some("/items all")
    );
    assert_eq!(w(true, true, false, "done 3").as_deref(), Some("/done 3"));
    assert_eq!(w(true, true, false, "Done #3").as_deref(), Some("/done #3"));
    assert_eq!(
        w(true, true, false, "needs-you 3 Merge? | Yes").as_deref(),
        Some("/needs_you 3 Merge? | Yes")
    );
    assert_eq!(
        w(true, true, false, "item 2 note looks good").as_deref(),
        Some("/item 2 note looks good")
    );
    assert_eq!(
        w(true, true, false, "item new Buy milk").as_deref(),
        Some("/item new Buy milk")
    );
    // Chat stays chat.
    assert_eq!(w(true, true, false, "done"), None);
    assert_eq!(w(true, true, false, "done with that, thanks"), None);
    assert_eq!(w(true, true, false, "items are piling up"), None);
    assert_eq!(w(true, true, false, "item of note"), None);
    // Items off, or word commands off: as before.
    assert_eq!(w(true, false, false, "items"), None);
    assert_eq!(w(true, false, false, "done 3"), None);
    assert_eq!(w(false, true, false, "done 3"), None);
}

// --- part 3: the assistant and task events ---

fn asked() -> Vec<(String, String, Option<Value>)> {
    std::mem::take(&mut *items_cmds::ASKED.lock().unwrap_or_else(|e| e.into_inner()))
}

#[test]
fn a_task_started_from_chat_gets_an_item_and_its_events_update_it() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ITEMS_ON);
    let body = add_and_confirm(&shared, "/add what is 2+2?");
    assert!(body.contains("· item #1"), "{body}");
    let key = shared.db.list_tasks().unwrap()[0].key.clone();
    let it = shared.db.item_get(1).unwrap().unwrap();
    assert_eq!(it.title, "what is 2+2?");
    assert_eq!(it.origin, "tg:42");
    assert_eq!(
        shared
            .db
            .items_linked_to(crate::items::LinkKind::Task, &key)
            .unwrap(),
        vec![1]
    );

    // The task's events, as the scheduler sends them.
    let cfg = shared.config.read().unwrap().clone();
    let mut task = shared.db.get_task(&key).unwrap().unwrap();
    crate::items::on_task_event(&shared, &cfg, crate::notify::Event::Start, "start", &task);
    assert_eq!(
        shared.db.item_get(1).unwrap().unwrap().status,
        crate::items::Status::InProgress
    );
    task.status = "waiting".into();
    let _ = asked();
    crate::items::on_task_event(
        &shared,
        &cfg,
        crate::notify::Event::Finished,
        &format!("finished {key} provider=claude"),
        &task,
    );
    let it = shared.db.item_get(1).unwrap().unwrap();
    assert_eq!(it.status, crate::items::Status::NeedsYou);
    assert_eq!(it.options, vec!["Done", "Not yet"]);
    let sent: Vec<_> = asked()
        .into_iter()
        .filter(|(_, text, _)| text.contains(&key))
        .collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    let (target, text, markup) = &sent[0];
    assert_eq!(target, "tg:42");
    assert!(text.contains("Is this done?"), "{text}");
    // The owner taps Done: the item is closed.
    let done = markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    // "Not yet" on a second finish puts it back to in progress.
    crate::items::on_task_event(&shared, &cfg, crate::notify::Event::Finished, "", &task);
    let again = asked().pop().unwrap();
    let not_yet = again.2.as_ref().unwrap()["inline_keyboard"][0][1]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let o = tap(&shared, &not_yet);
    assert!(
        o.text
            .contains("you answered: Not yet (back to in progress)"),
        "{}",
        o.text
    );
    assert_eq!(
        shared.db.item_get(1).unwrap().unwrap().status,
        crate::items::Status::InProgress
    );
    // The first question's button was answered already; a new finish asks
    // again and Done closes it.
    let o = tap(&shared, &done);
    assert!(o.text.contains("already answered"), "{}", o.text);
    crate::items::on_task_event(&shared, &cfg, crate::notify::Event::Finished, "", &task);
    let done = asked().pop().unwrap().2.unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let o = tap(&shared, &done);
    assert!(o.text.contains("you answered: Done (done)"), "{}", o.text);
    assert_eq!(
        shared.db.item_get(1).unwrap().unwrap().status,
        crate::items::Status::Done
    );
}

#[test]
fn items_off_a_chat_task_gets_no_item_and_events_read_nothing() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let body = add_and_confirm(&shared, "/add what is 2+2?");
    assert!(!body.contains("item #"), "{body}");
    let cfg = shared.config.read().unwrap().clone();
    let mut task = shared.db.list_tasks().unwrap().remove(0);
    task.status = "waiting".into();
    crate::items::on_task_event(&shared, &cfg, crate::notify::Event::Finished, "x", &task);
    assert_eq!(items_tables(&shared), 0);
    assert_eq!(
        shared.db.meta_get(crate::items::LAST_ERROR_KEY).unwrap(),
        None
    );
}

#[test]
fn a_broken_items_store_never_stops_a_chat_task_or_an_event() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ITEMS_ON);
    let path = shared.config.read().unwrap().state_db.clone();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE items (x TEXT); CREATE TABLE item_links (y TEXT); CREATE TABLE item_comments (z TEXT)")
        .unwrap();
    let body = add_and_confirm(&shared, "/add what is 2+2?");
    assert!(
        body.contains("queued") && !body.contains("item #"),
        "{body}"
    );
    assert_eq!(shared.db.list_tasks().unwrap().len(), 1);
    let cfg = shared.config.read().unwrap().clone();
    let task = shared.db.list_tasks().unwrap().remove(0);
    crate::items::on_task_event(&shared, &cfg, crate::notify::Event::Start, "start", &task);
    let last = shared
        .db
        .meta_get(crate::items::LAST_ERROR_KEY)
        .unwrap()
        .expect("the error is kept for doctor");
    assert!(!last.is_empty());
}

#[test]
fn the_assistant_drives_items_commands_only_while_items_are_on() {
    let reply = "Sure.\nATR: /item new Tidy the docs | page merged\nATR: /needs_you 2 Which first? | A | B\nATR: /done 2\nATR: /items\n```\nATR: /items all\n```\n";
    assert_eq!(
        items_cmds::extra_commands(reply),
        vec![
            "/item new Tidy the docs | page merged",
            "/needs_you 2 Which first? | A | B",
            "/items",
        ]
    );
    // Not in the always-driveable list: off, an `ATR: /items` line does nothing.
    assert!(parse_atr_commands(reply).is_empty());
}

#[test]
fn the_prompt_prefix_is_unchanged_with_items_off_and_says_how_with_items_on() {
    let shared = harness_shared();
    let off_cfg = shared.config.read().unwrap().clone();
    let mut off = String::new();
    extend_assistant_prefix(&off_cfg, &mut off);
    assert!(!off.contains("## Items"));
    let mut on_cfg = off_cfg.clone();
    on_cfg.telegram.items.enabled = true;
    let mut on = String::new();
    extend_assistant_prefix(&on_cfg, &mut on);
    assert!(
        on.starts_with(&off),
        "items only add to the end of the prefix"
    );
    assert!(
        on.contains("## Items") && on.contains("ATR: /needs_you"),
        "{on}"
    );
}

#[test]
fn a_chat_turn_sees_only_the_items_asked_for_in_that_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    // The owner in chat 42, a guest allowed in chat 43.
    let shared = harness_shared_with(&format!(
        "{ITEMS_ON}[telegram.agent]\nenabled = true\n[[telegram.agent.owner]]\nname = \"owner\"\ntelegram = 42\n"
    ));
    let owners = shared
        .db
        .item_create("Owner secret plan", "", "tg:42")
        .unwrap();
    shared
        .db
        .item_comment(owners, "owner", "private note")
        .unwrap();
    let guest_key = assistant_task_key(43);
    let owner_key = assistant_task_key(42);
    assert_eq!(item_origin_of_session(&owner_key).as_deref(), Some("tg:42"));
    let guest_origin = item_origin_of_session(&guest_key).unwrap();
    assert_eq!(guest_origin, "tg:43");
    let guest_block = crate::items::prompt_block(&shared.db, &guest_origin);
    assert!(!guest_block.contains("Owner secret plan"), "{guest_block}");
    assert!(!guest_block.contains("private note"), "{guest_block}");
    let owner_block = crate::items::prompt_block(&shared.db, "tg:42");
    assert!(owner_block.contains("Owner secret plan"), "{owner_block}");
    // A topic of the owner's chat is the same chat.
    let topic = format!("{owner_key}_t9");
    assert_eq!(item_origin_of_session(&topic).as_deref(), Some("tg:42"));
    // A Slack thread session maps back to the origin its items were made with.
    let slack = watch::Target::Slack {
        channel: "C42".into(),
        thread: Some("1700000000.000100".into()),
    };
    let key = crate::slack::assistant_task_key("C42", Some("1700000000.000100"));
    assert_eq!(item_origin_of_session(&key), Some(slack.encode()));
    let dm = crate::slack::assistant_task_key("D1", None);
    assert_eq!(item_origin_of_session(&dm).as_deref(), Some("sl:D1"));
}

#[test]
fn an_item_for_a_task_that_was_not_queued_is_cancelled() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ITEMS_ON);
    let id = items_cmds::item_for_new_task(&shared, 42, "k-x", "Try it").unwrap();
    items_cmds::cancel_unqueued_item(&shared, Some(id), "k-x");
    let it = shared.db.item_get(id).unwrap().unwrap();
    assert_eq!(it.status, crate::items::Status::Cancelled);
    assert_eq!(
        shared.db.item_comments(id).unwrap().pop().unwrap().body,
        "task k-x was not queued"
    );
    items_cmds::cancel_unqueued_item(&shared, None, "k-y");
}
