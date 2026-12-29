//! The assistant roster (#673, part 3): reminders, schedules and waits
//! belong to a bot and are sent as that bot.
use super::*;
use crate::automations::{Kind, State};
use crate::telegram::{SentAsBot, SENT_AS_BOT};

const ON: &str = "[telegram.automations]\nenabled = true\n";

const ROSTER: &str = r#"
[telegram.automations]
enabled = true

[telegram.assistant]
enabled = true

[[telegram.bot]]
name = "alpha"
telegram_chats = [7, 9]
persona_file = "{root}/alpha.md"
memory_dir = "{root}/alpha-memory"
provider = "claude"

[[telegram.bot]]
name = "beta"
telegram_chats = [8]
token_env = "ATR_TEST_TG_TOKEN_BETA_AUTO"
"#;

fn roster() -> Arc<Shared> {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    std::env::set_var("ATR_TEST_TG_TOKEN_BETA_AUTO", "tok-beta-auto");
    SENT_AS_BOT.take();
    harness_shared_with(ROSTER)
}

fn say(shared: &Shared, chat: i64, text: &str) -> Outgoing {
    let upd =
        json!({"message":{"chat":{"id":chat,"type":"private"},"from":{"id":chat},"text":text}});
    handle_update(shared, &upd).unwrap().remove(0)
}

fn past() -> String {
    crate::rfc3339::millis(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(30))
}

/// A due reminder of `bot` set in `origin`; its id.
fn due_reminder(shared: &Shared, bot: &str, origin: &str, text: &str) -> i64 {
    shared
        .db
        .automation_create_for(bot, Kind::Remind, "", text, origin, Some(&past()))
        .unwrap()
}

/// What the tick sent on this thread since the last call.
fn sent() -> Vec<SentAsBot> {
    SENT_AS_BOT.take()
}

fn automation(shared: &Shared, id: i64) -> crate::automations::Automation {
    shared.db.automation_get(id).unwrap().unwrap()
}

/// Off by default: with no `[[telegram.bot]]` every automation is the
/// default assistant's, every chat sees all of them as before, and the tick
/// sends each to the chat it was set in with the config unchanged.
#[test]
fn without_a_roster_automations_work_exactly_as_before() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    SENT_AS_BOT.take();
    let shared = harness_shared_with(ON);
    let cfg = shared.config.snapshot();
    assert!(!cfg.has_bots());
    let o = say(&shared, 42, "/remind in 1h stretch");
    assert!(o.text.starts_with("⏰ Reminder #1 at "), "{}", o.text);
    assert!(o
        .text
        .ends_with("(in 1h): stretch\n/automation 1 cancel to drop it"));
    say(&shared, 42, "/every day 09:00 standup");
    shared.db.upsert_task("plain-k1", "/r", None).unwrap();
    shared.db.set_status("plain-k1", "running").unwrap();
    say(&shared, 42, "/when task plain-k1");
    for id in 1..=3 {
        assert_eq!(automation(&shared, id).bot, "", "#{id}");
    }
    // A row from before the roster (no owner) and one from another chat
    // are seen by `/automations` in any chat, as before.
    let other = due_reminder(&shared, "", "tg:99", "from-elsewhere");
    let list = say(&shared, 42, "/automations").text;
    assert!(
        list.contains("stretch") && list.contains("standup"),
        "{list}"
    );
    assert!(list.contains("from-elsewhere"), "{list}");
    assert!(say(&shared, 42, &format!("/automation {other}"))
        .text
        .contains("from-elsewhere"));

    let mine = due_reminder(&shared, "", "tg:42", "drink-water");
    crate::automations::on_tick(&shared);
    let out = sent();
    let texts: Vec<(String, String)> = out
        .iter()
        .map(|s| (s.target.clone(), s.text.clone()))
        .collect();
    assert_eq!(
        texts,
        vec![
            (
                "tg:99".to_string(),
                format!("⏰ Reminder #{other}: from-elsewhere")
            ),
            (
                "tg:42".to_string(),
                format!("⏰ Reminder #{mine}: drink-water")
            ),
        ]
    );
    for s in &out {
        assert_eq!(s.bot, "");
        assert_eq!(s.persona, cfg.telegram.agent.name);
        assert_eq!(s.persona_file, cfg.telegram.agent.persona_file);
        assert_eq!(s.memory_dir, cfg.telegram.agent.memory.dir);
        assert_eq!(s.provider, cfg.telegram.assistant.provider);
        assert_eq!(s.token.as_deref(), Some("tok-secret"));
    }
    // A wait is told to its chat in the same words as before.
    let mut task = shared.db.get_task("plain-k1").unwrap().unwrap();
    task.status = "waiting".into();
    crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Finished, "", &task);
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].target, "tg:42");
    assert_eq!(
        out[0].text,
        "🔔 #3 ✅ task plain-k1 finished\n/task plain-k1"
    );
}

#[test]
fn an_automation_belongs_to_the_bot_of_the_chat_it_was_set_in() {
    let shared = roster();
    for (chat, what) in [(42, "default"), (7, "alpha"), (8, "beta")] {
        let o = say(&shared, chat, &format!("/remind in 1h {what}-plan"));
        assert!(o.text.contains(&format!("{what}-plan")), "{}", o.text);
    }
    say(&shared, 9, "/every 2h alpha-ping");
    shared.db.upsert_task("roster-k1", "/r", None).unwrap();
    shared.db.set_status("roster-k1", "running").unwrap();
    say(&shared, 8, "/when task roster-k1");
    let owners: Vec<String> = (1..=5).map(|id| automation(&shared, id).bot).collect();
    assert_eq!(owners, vec!["", "alpha", "beta", "alpha", "beta"]);
}

#[test]
fn a_chat_lists_and_changes_only_its_own_bots_automations() {
    let shared = roster();
    say(&shared, 42, "/remind in 1h default-plan");
    say(&shared, 7, "/remind in 1h alpha-plan");
    say(&shared, 8, "/remind in 1h beta-plan");
    say(&shared, 9, "/remind in 2h alpha-second-chat");
    for (chat, own, others) in [
        (42, vec!["default-plan"], vec!["alpha-plan", "beta-plan"]),
        // Every chat of one bot sees all of that bot's.
        (
            7,
            vec!["alpha-plan", "alpha-second-chat"],
            vec!["default-plan", "beta-plan"],
        ),
        (8, vec!["beta-plan"], vec!["default-plan", "alpha-plan"]),
    ] {
        for cmd in ["/automations", "/automations all"] {
            let list = say(&shared, chat, cmd).text;
            for t in &own {
                assert!(list.contains(t), "{chat} {cmd}: {list}");
            }
            for t in &others {
                assert!(!list.contains(t), "{chat} {cmd}: {list}");
            }
        }
    }
    // Another bot's number reads as no automation, and cancels nothing.
    assert_eq!(say(&shared, 42, "/automation 2").text, "no automation #2");
    assert_eq!(
        say(&shared, 8, "/automation 2 cancel").text,
        "no automation #2"
    );
    assert_eq!(automation(&shared, 2).state, State::Active);
    assert_eq!(
        say(&shared, 9, "/automation 2 cancel").text,
        "✖ automation #2 cancelled: alpha-plan"
    );
    // A chat of no bot has only the default assistant's.
    let empty = say(&shared, 42, "/automation 3").text;
    assert_eq!(empty, "no automation #3");
}

#[test]
fn a_replys_automation_lines_act_as_the_bot_the_run_ran_as() {
    let shared = roster();
    let key = assistant_task_key(7);
    let run = |bot: &str, cmd: &str| {
        automations_cmds::handle_for_session(&shared, 7, &key, cmd, bot).text
    };
    assert!(run("alpha", "/remind in 1h from-alpha").contains("Reminder #1"));
    assert_eq!(automation(&shared, 1).bot, "alpha");
    // Another bot's run in the same chat sees none of alpha's.
    assert!(run("beta", "/automations").starts_with("No active automations"));
    assert_eq!(run("beta", "/automation 1 cancel"), "no automation #1");
    assert!(run("alpha", "/automations").contains("from-alpha"));
    assert!(run("gone", "/remind in 1h lost").contains("no longer configured"));
    assert_eq!(shared.db.automations_list(true, 10).unwrap().len(), 1);
}

/// The tick sends each automation in its bot's chat as that bot: its
/// persona, memory folder and provider, and its own Telegram token when it
/// has one.
#[test]
fn the_tick_sends_each_automation_as_its_bot() {
    let shared = roster();
    let root = shared.config.read().worktree_root.clone();
    let d = due_reminder(&shared, "", "tg:42", "default-due");
    let a = due_reminder(&shared, "alpha", "tg:7", "alpha-due");
    let b = due_reminder(&shared, "beta", "tg:8", "beta-due");
    crate::automations::on_tick(&shared);
    let out = sent();
    let by = |marker: &str| {
        out.iter()
            .find(|s| s.text.contains(marker))
            .cloned()
            .unwrap_or_else(|| panic!("{marker} not sent: {out:?}"))
    };
    assert_eq!(out.len(), 3, "{out:?}");

    let s = by("default-due");
    assert_eq!((s.target.as_str(), s.bot.as_str()), ("tg:42", ""));
    assert_eq!(s.text, format!("⏰ Reminder #{d}: default-due"));
    assert_eq!(s.token.as_deref(), Some("tok-secret"));

    let s = by("alpha-due");
    assert_eq!((s.target.as_str(), s.bot.as_str()), ("tg:7", "alpha"));
    assert_eq!(s.text, format!("⏰ Reminder #{a}: alpha-due"));
    assert_eq!(s.persona, "alpha");
    assert_eq!(s.persona_file, root.join("alpha.md"));
    assert_eq!(s.memory_dir, root.join("alpha-memory"));
    assert_eq!(s.provider, "claude");
    assert_eq!(s.token.as_deref(), Some("tok-secret"), "the shared bot");

    let s = by("beta-due");
    assert_eq!((s.target.as_str(), s.bot.as_str()), ("tg:8", "beta"));
    assert_eq!(s.text, format!("⏰ Reminder #{b}: beta-due"));
    assert_eq!(s.persona, "beta");
    assert_eq!(s.token.as_deref(), Some("tok-beta-auto"), "its own token");

    // A repeating one and a task wait go the same way.
    shared
        .db
        .automation_create_for(
            "beta",
            Kind::Every,
            "2h",
            "beta-every",
            "tg:8",
            Some(&past()),
        )
        .unwrap();
    crate::automations::on_tick(&shared);
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(
        (out[0].bot.as_str(), out[0].target.as_str()),
        ("beta", "tg:8")
    );
    assert_eq!(out[0].token.as_deref(), Some("tok-beta-auto"));

    shared.db.upsert_task("roster-k2", "/r", None).unwrap();
    shared.db.set_status("roster-k2", "running").unwrap();
    say(&shared, 7, "/when task roster-k2");
    let mut task = shared.db.get_task("roster-k2").unwrap().unwrap();
    task.status = "waiting".into();
    let cfg = shared.config.snapshot();
    crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Finished, "", &task);
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(
        (out[0].bot.as_str(), out[0].target.as_str()),
        ("alpha", "tg:7")
    );
    assert!(out[0].text.contains("task roster-k2 finished"));
}

/// A chat that moved to another bot since does not hear the old bot's
/// automation; it goes to a chat that is still that bot's.
#[test]
fn a_chat_that_moved_to_another_bot_does_not_hear_the_old_bots_automation() {
    let shared = roster();
    let id = due_reminder(&shared, "alpha", "tg:7", "alpha-moved");
    {
        let mut cfg = shared.config.write();
        cfg.telegram.bots[0].telegram_chats = vec![9];
        cfg.telegram.bots[1].telegram_chats = vec![8, 7];
    }
    crate::automations::on_tick(&shared);
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(
        (out[0].target.as_str(), out[0].bot.as_str()),
        ("tg:9", "alpha")
    );
    assert_eq!(automation(&shared, id).state, State::Done);
}

/// An automation of a bot removed from the config stays, unsent and active,
/// until a bot of that name is back; the others are not held up by it.
#[test]
fn a_removed_bots_automation_waits_for_the_bot_to_come_back() {
    let shared = roster();
    let a = due_reminder(&shared, "alpha", "tg:7", "alpha-away");
    let d = due_reminder(&shared, "", "tg:42", "default-still");
    let alpha = shared.config.write().telegram.bots.remove(0);
    crate::automations::on_tick(&shared);
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(out[0].text.contains("default-still"));
    assert_eq!(automation(&shared, a).state, State::Active);
    assert_eq!(automation(&shared, d).state, State::Done);
    shared.config.write().telegram.bots.insert(0, alpha);
    crate::automations::on_tick(&shared);
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(
        (out[0].target.as_str(), out[0].bot.as_str()),
        ("tg:7", "alpha")
    );
}

/// A task that ends while its wait's bot is gone from the config: the event
/// hook keeps the end and its text, and once the bot is back the tick tells
/// it once.
#[test]
fn a_task_wait_whose_bot_was_away_at_the_end_is_told_when_it_is_back() {
    let shared = roster();
    shared.db.upsert_task("away-k1", "/r", None).unwrap();
    shared.db.set_status("away-k1", "running").unwrap();
    say(&shared, 8, "/when task away-k1");
    let beta = shared.config.write().telegram.bots.remove(1);
    let mut task = shared.db.get_task("away-k1").unwrap().unwrap();
    task.status = "waiting".into();
    shared.db.set_status("away-k1", "waiting").unwrap();
    let cfg = shared.config.snapshot();
    crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Finished, "", &task);
    crate::automations::on_tick(&shared);
    assert!(sent().is_empty());
    assert_eq!(automation(&shared, 1).state, State::Active);
    shared.config.write().telegram.bots.push(beta);
    crate::automations::on_tick(&shared);
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(
        (out[0].target.as_str(), out[0].bot.as_str()),
        ("tg:8", "beta")
    );
    assert_eq!(out[0].token.as_deref(), Some("tok-beta-auto"));
    assert_eq!(out[0].text, "🔔 #1 ✅ task away-k1 finished\n/task away-k1");
    crate::automations::on_tick(&shared);
    assert!(sent().is_empty(), "told once");
    assert_eq!(automation(&shared, 1).state, State::Done);
    // A wait on a task that is still running is left alone.
    shared.db.upsert_task("away-k2", "/r", None).unwrap();
    shared.db.set_status("away-k2", "running").unwrap();
    say(&shared, 8, "/when task away-k2");
    crate::automations::on_tick(&shared);
    assert!(sent().is_empty());
    assert_eq!(automation(&shared, 2).state, State::Active);
}

/// A task parked in `waiting` that has not ended (a plan parent waiting for
/// its parts, an empty-inbox park) sends no end event, and the tick never
/// reads one into its status: the wait stays active, with its bot there or
/// away.
#[test]
fn a_parked_task_is_not_an_end_for_a_wait() {
    let shared = roster();
    for key in ["park-k1", "park-k2"] {
        shared.db.upsert_task(key, "/r", None).unwrap();
        shared.db.set_status(key, "running").unwrap();
    }
    say(&shared, 8, "/when task park-k1");
    say(&shared, 7, "/when task park-k2");
    let beta = shared.config.write().telegram.bots.remove(1);
    for key in ["park-k1", "park-k2"] {
        shared.db.set_status(key, "waiting").unwrap();
        let task = shared.db.get_task(key).unwrap().unwrap();
        let cfg = shared.config.snapshot();
        crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Planned, "", &task);
    }
    crate::automations::on_tick(&shared);
    shared.config.write().telegram.bots.push(beta);
    crate::automations::on_tick(&shared);
    assert!(sent().is_empty());
    for id in [1, 2] {
        let a = automation(&shared, id);
        assert_eq!((a.state, a.next_at), (State::Active, None), "#{id}");
    }
}

/// Cancelling a wait whose end was kept while its bot was away drops that
/// end: nothing is sent when the bot is back.
#[test]
fn a_cancelled_wait_drops_its_kept_end() {
    let shared = roster();
    shared.db.upsert_task("drop-k1", "/r", None).unwrap();
    shared.db.set_status("drop-k1", "running").unwrap();
    say(&shared, 8, "/when task drop-k1");
    let beta = shared.config.write().telegram.bots.remove(1);
    let mut task = shared.db.get_task("drop-k1").unwrap().unwrap();
    task.status = "failed".into();
    let cfg = shared.config.snapshot();
    crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Failed, "boom", &task);
    let key = crate::automations::missed_key(1);
    assert!(shared
        .db
        .meta_get(&key)
        .unwrap()
        .unwrap()
        .contains("failed: boom"));
    shared.config.write().telegram.bots.push(beta);
    assert_eq!(
        say(&shared, 8, "/automation 1 cancel").text,
        "✖ automation #1 cancelled: drop-k1"
    );
    assert!(shared.db.meta_get(&key).unwrap().is_none());
    crate::automations::on_tick(&shared);
    assert!(sent().is_empty());
}

/// The caller's config predates the roster (a run that started before the
/// first `[[telegram.bot]]` was loaded): the hook and the send still route
/// with the live roster, and return.
#[test]
fn a_config_from_before_the_roster_routes_with_the_live_one() {
    let shared = roster();
    let mut stale = shared.config.snapshot();
    stale.telegram.bots.clear();
    assert!(!stale.has_bots());
    shared.db.upsert_task("stale-k1", "/r", None).unwrap();
    shared.db.set_status("stale-k1", "running").unwrap();
    say(&shared, 8, "/when task stale-k1");
    let mut task = shared.db.get_task("stale-k1").unwrap().unwrap();
    task.status = "waiting".into();
    crate::automations::on_task_event(&shared, &stale, crate::notify::Event::Finished, "", &task);
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(
        (out[0].bot.as_str(), out[0].target.as_str()),
        ("beta", "tg:8")
    );
    let id = due_reminder(&shared, "alpha", "tg:7", "stale-send");
    let a = automation(&shared, id);
    crate::telegram::send_automation(&shared, &stale, &a, "stale-send");
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(
        (out[0].bot.as_str(), out[0].target.as_str()),
        ("alpha", "tg:7")
    );
}

/// While its bot is away the first end is kept, as it would have used the
/// wait up; a later end of the same task does not replace it.
#[test]
fn the_first_end_while_the_bot_is_away_is_the_one_told() {
    let shared = roster();
    shared.db.upsert_task("first-k1", "/r", None).unwrap();
    shared.db.set_status("first-k1", "running").unwrap();
    say(&shared, 8, "/when task first-k1");
    let beta = shared.config.write().telegram.bots.remove(1);
    let cfg = shared.config.snapshot();
    let mut task = shared.db.get_task("first-k1").unwrap().unwrap();
    task.status = "failed".into();
    crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Failed, "boom", &task);
    task.status = "waiting".into();
    crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Finished, "", &task);
    shared.config.write().telegram.bots.push(beta);
    crate::automations::on_tick(&shared);
    let out = sent();
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(
        out[0].text.contains("task first-k1 failed: boom"),
        "{out:?}"
    );
    assert!(shared
        .db
        .meta_get(&crate::automations::missed_key(1))
        .unwrap()
        .is_none());
}

/// A pull request wait of a removed bot is not checked (no `gh` call) and
/// keeps its next time until the bot is back.
#[test]
fn a_removed_bots_pr_wait_is_not_checked() {
    let shared = roster();
    let at = past();
    let id = shared
        .db
        .automation_create_for(
            "alpha",
            Kind::WhenPr,
            "https://github.com/example/app-repo/pull/3",
            "https://github.com/example/app-repo/pull/3",
            "tg:7",
            Some(&at),
        )
        .unwrap();
    shared.config.write().telegram.bots.remove(0);
    crate::automations::on_tick(&shared);
    assert!(sent().is_empty());
    let a = automation(&shared, id);
    assert_eq!(
        (a.state, a.next_at.as_deref()),
        (State::Active, Some(at.as_str()))
    );
}
