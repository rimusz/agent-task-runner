//! `/remind`, `/automations`, `/automation` and the reminder tick (#402, part B).
use super::*;

const ON: &str = "[telegram.automations]\nenabled = true\n";

fn say(shared: &Shared, text: &str) -> Outgoing {
    handle_update(shared, &tg_msg(text)).unwrap().remove(0)
}

fn table_exists(shared: &Shared) -> bool {
    let path = shared.config.read().unwrap().state_db.clone();
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'automations'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    n > 0
}

/// What the reminder tick sent with `marker` in it (other tests send too).
fn sent_with(marker: &str) -> Vec<(String, String)> {
    SENT_TO_ORIGIN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, t)| t.contains(marker))
        .cloned()
        .collect()
}

#[test]
fn automations_off_answer_off_and_the_tick_reads_nothing() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    for cmd in ["/remind in 30m x", "/automations", "/automation 1 cancel"] {
        assert_eq!(
            say(&shared, cmd).text,
            automations_cmds::AUTOMATIONS_OFF,
            "{cmd}"
        );
    }
    crate::automations::on_tick(&shared);
    assert!(!table_exists(&shared));
    let help = tap(&shared, "hp:admin");
    assert!(!help.text.contains("/remind"), "{}", help.text);
}

#[test]
fn a_reminder_is_set_listed_shown_and_cancelled() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let o = say(&shared, "/remind me in 30m to check the release build");
    assert!(o.text.starts_with("⏰ Reminder #1 at "), "{}", o.text);
    assert!(
        o.text.contains("(in 30m): check the release build"),
        "{}",
        o.text
    );
    let a = shared.db.automation_get(1).unwrap().unwrap();
    assert_eq!(a.origin, "tg:42");
    assert_eq!(a.spec, "in 30m");
    let due = crate::rfc3339::parse(a.next_at.as_deref().unwrap()).unwrap();
    let left = (due - jiff::Timestamp::now()).as_secs();
    assert!((1700..=1800).contains(&left), "{left}");
    let list = say(&shared, "/automations");
    assert!(list.text.contains("#1 ⏰ at "), "{}", list.text);
    assert!(say(&shared, "/automation 1")
        .text
        .contains("asked as: in 30m"));
    let o = say(&shared, "/automation 1 cancel");
    assert_eq!(o.text, "✖ automation #1 cancelled: check the release build");
    assert!(say(&shared, "/automations")
        .text
        .starts_with("No active automations"));
    assert!(say(&shared, "/automations all")
        .text
        .contains("#1 ⏰ cancelled"));
    assert_eq!(
        say(&shared, "/automation 1 cancel").text,
        "automation #1 is not active"
    );
    // Usage errors say what to type, and a huge span is refused, never a panic.
    let o = say(&shared, "/remind in 3000000d far away");
    assert!(o.text.starts_with("that is too far ahead"), "{}", o.text);
    for bad in ["/remind", "/remind soon x", "/remind 17:00"] {
        assert!(say(&shared, bad).text.contains("usage: /remind"), "{bad}");
    }
    assert_eq!(say(&shared, "/automation 9").text, "no automation #9");
    let help = say(&shared, "/help");
    assert!(help.text.contains("⏰ Reminders: /remind"), "{}", help.text);
}

#[test]
fn the_tick_sends_a_due_reminder_once_to_the_chat_that_asked() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let marker = "water-the-plants-7c1";
    let past = crate::rfc3339::millis(jiff::Timestamp::now() - jiff::SignedDuration::from_mins(10));
    let id = shared
        .db
        .automation_create(
            crate::automations::Kind::Remind,
            "17:00",
            marker,
            "tg:42",
            Some(&past),
        )
        .unwrap();
    let future =
        crate::rfc3339::millis(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1));
    let later = shared
        .db
        .automation_create(
            crate::automations::Kind::Remind,
            "",
            "not-yet-7c1",
            "tg:42",
            Some(&future),
        )
        .unwrap();
    crate::automations::on_tick(&shared);
    let sent = sent_with(marker);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, "tg:42");
    assert!(
        sent[0]
            .1
            .starts_with(&format!("⏰ Reminder #{id}: {marker}")),
        "{}",
        sent[0].1
    );
    assert!(sent[0].1.contains("(late: it was due at"), "{}", sent[0].1);
    assert!(sent_with("not-yet-7c1").is_empty());
    let a = shared.db.automation_get(id).unwrap().unwrap();
    assert_eq!(a.state, crate::automations::State::Done);
    crate::automations::on_tick(&shared);
    assert_eq!(sent_with(marker).len(), 1, "sent once");
    assert_eq!(
        shared.db.automation_get(later).unwrap().unwrap().state,
        crate::automations::State::Active
    );
}

#[test]
fn a_broken_store_never_stops_the_tick() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let path = shared.config.read().unwrap().state_db.clone();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE automations (x TEXT)")
        .unwrap();
    crate::automations::on_tick(&shared);
    assert!(shared
        .db
        .meta_get(crate::automations::LAST_ERROR_KEY)
        .unwrap()
        .is_some());
}

#[test]
fn with_owners_listed_only_an_owner_sets_reminders_and_the_assistant_only_in_their_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!(
        "{ON}[telegram.agent]\nenabled = true\n[[telegram.agent.owner]]\nname = \"owner\"\ntelegram = 7\n"
    ));
    assert!(say(&shared, "/remind in 30m x")
        .text
        .contains("only an owner"));
    // The owner's chat (7) through an assistant line; a guest chat (43) not.
    let owner_key = assistant_task_key(7);
    let o =
        automations_cmds::handle_for_session(&shared, 7, &owner_key, "/remind in 2h owner-plan");
    assert!(o.text.contains("Reminder #1"), "{}", o.text);
    assert_eq!(shared.db.automation_get(1).unwrap().unwrap().origin, "tg:7");
    let guest = assistant_task_key(43);
    let o = automations_cmds::handle_for_session(&shared, 43, &guest, "/automations");
    assert!(o.text.contains("only an owner"), "{}", o.text);
}

#[test]
fn an_assistant_line_sees_only_its_own_chats_automations() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let future =
        crate::rfc3339::millis(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1));
    let other = shared
        .db
        .automation_create(
            crate::automations::Kind::Remind,
            "",
            "elsewhere",
            "tg:99",
            Some(&future),
        )
        .unwrap();
    // Many sooner reminders of another chat do not hide this chat's own.
    let soon = crate::rfc3339::millis(jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5));
    for n in 0..40 {
        shared
            .db
            .automation_create(
                crate::automations::Kind::Remind,
                "",
                &format!("other {n}"),
                "tg:99",
                Some(&soon),
            )
            .unwrap();
    }
    let later =
        crate::rfc3339::millis(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(5));
    shared
        .db
        .automation_create(
            crate::automations::Kind::Remind,
            "",
            "mine-later",
            "tg:42",
            Some(&later),
        )
        .unwrap();
    let key = assistant_task_key(42);
    let o = automations_cmds::handle_for_session(&shared, 42, &key, "/automations");
    assert!(!o.text.contains("elsewhere"), "{}", o.text);
    assert!(o.text.contains("mine-later"), "{}", o.text);
    let o = automations_cmds::handle_for_session(
        &shared,
        42,
        &key,
        &format!("/automation {other} cancel"),
    );
    assert_eq!(o.text, format!("no automation #{other}"));
    assert_eq!(
        shared.db.automation_get(other).unwrap().unwrap().state,
        crate::automations::State::Active
    );
}

#[test]
fn slack_reminder_words_need_automations_on_and_a_time() {
    use super::commands::slack_word_command as w;
    assert_eq!(
        w(true, false, true, "remind me at 17:00 to call back").as_deref(),
        Some("/remind me at 17:00 to call back")
    );
    assert_eq!(
        w(true, false, true, "Automations").as_deref(),
        Some("/automations")
    );
    assert_eq!(
        w(true, false, true, "automation 3 cancel").as_deref(),
        Some("/automation 3 cancel")
    );
    assert_eq!(w(true, false, true, "remind me what we did"), None);
    assert_eq!(w(true, false, true, "automations are neat"), None);
    assert_eq!(w(true, false, false, "remind me at 17:00 x"), None);
    assert_eq!(w(false, false, true, "remind me at 17:00 x"), None);
}

#[test]
fn the_prompt_prefix_says_how_to_remind_only_while_on() {
    let shared = harness_shared();
    let off_cfg = shared.config.read().unwrap().clone();
    let mut off = String::new();
    extend_assistant_prefix(&off_cfg, &mut off);
    assert!(!off.contains("## Reminders"));
    let mut on_cfg = off_cfg.clone();
    on_cfg.telegram.automations.enabled = true;
    let mut on = String::new();
    extend_assistant_prefix(&on_cfg, &mut on);
    assert!(on.starts_with(&off));
    assert!(on.contains("ATR: /remind <when> <text>"), "{on}");
}

// --- part 2: one-shot waits ---

#[test]
fn a_task_wait_tells_the_chat_once_when_the_task_ends() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    shared.db.upsert_task("wait-k1", "/r", None).unwrap();
    shared.db.set_status("wait-k1", "running").unwrap();
    let o = say(&shared, "/when task wait-k1 then open the PR");
    assert!(
        o.text
            .starts_with("🔔 #1: I will tell you here when task wait-k1 ends"),
        "{}",
        o.text
    );
    let a = shared.db.automation_get(1).unwrap().unwrap();
    assert_eq!(
        (a.kind, a.spec.as_str()),
        (crate::automations::Kind::WhenTask, "wait-k1")
    );
    assert!(say(&shared, "/automations")
        .text
        .contains("#1 🔔 when task wait-k1 ends · waiting · then open the PR"));
    let cfg = shared.config.read().unwrap().clone();
    let mut task = shared.db.get_task("wait-k1").unwrap().unwrap();
    // A start does not end it.
    crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Start, "start", &task);
    assert!(sent_with("task wait-k1").is_empty());
    task.status = "waiting".into();
    crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Finished, "", &task);
    let sent = sent_with("task wait-k1 finished");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, "tg:42");
    assert!(sent[0].1.contains("then open the PR"), "{}", sent[0].1);
    crate::automations::on_task_event(&shared, &cfg, crate::notify::Event::Finished, "", &task);
    assert_eq!(sent_with("task wait-k1 finished").len(), 1, "once");
    // An ended task or an unknown one: no wait.
    shared.db.set_status("wait-k1", "waiting").unwrap();
    assert!(say(&shared, "/when task wait-k1")
        .text
        .contains("has already ended"));
    assert_eq!(
        say(&shared, "/when task nope-1").text,
        "unknown task nope-1"
    );
    assert!(say(&shared, "/when").text.starts_with("usage: /when"));
}

#[test]
fn a_pull_request_wait_checks_until_green_and_then_tells_once() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let dir = tempfile::tempdir().unwrap();
    let answer = dir.path().join("answer.json");
    let gh = dir.path().join("gh");
    std::fs::write(&gh, format!("#!/bin/sh\ncat '{}'\n", answer.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let shared = harness_shared_with(ON);
    {
        let mut cfg = shared.config.write().unwrap();
        cfg.github.cli = gh.display().to_string();
        cfg.github.repo = "example/app-repo".into();
    }
    let o = say(&shared, "/when pr #77");
    assert!(
        o.text.contains("when example/app-repo#77 is green"),
        "{}",
        o.text
    );
    assert!(o.text.contains("checked every 5m"), "{}", o.text);
    std::fs::write(
        &answer,
        r#"{"state":"OPEN","headRefOid":"abc1234ff","statusCheckRollup":[{"name":"linux","status":"IN_PROGRESS","conclusion":""}]}"#,
    )
    .unwrap();
    crate::automations::on_tick(&shared);
    let a = shared.db.automation_get(1).unwrap().unwrap();
    assert_eq!(
        a.state,
        crate::automations::State::Active,
        "still running: keep waiting"
    );
    let next = crate::rfc3339::parse(a.next_at.as_deref().unwrap()).unwrap();
    assert!(
        (next - jiff::Timestamp::now()).as_secs() > 200,
        "next check later"
    );
    // Due again, and green now.
    shared
        .db
        .automation_reschedule(1, &crate::db::now_rfc3339())
        .unwrap();
    std::fs::write(
        &answer,
        r#"{"state":"OPEN","headRefOid":"abc1234ff","statusCheckRollup":[{"name":"linux","status":"COMPLETED","conclusion":"SUCCESS"}]}"#,
    )
    .unwrap();
    crate::automations::on_tick(&shared);
    let sent = sent_with("example/app-repo#77: all 1 checks passed");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        shared.db.automation_get(1).unwrap().unwrap().state,
        crate::automations::State::Done
    );
    crate::automations::on_tick(&shared);
    assert_eq!(
        sent_with("example/app-repo#77: all 1 checks passed").len(),
        1
    );
    assert!(say(&shared, "/when pr nope").text.contains("usage: /when"));
}

#[test]
fn slack_when_words_need_a_key_or_a_pull_request() {
    use super::commands::slack_word_command as w;
    assert_eq!(
        w(true, false, true, "when task task-12-fix").as_deref(),
        Some("/when task task-12-fix")
    );
    assert_eq!(
        w(true, false, true, "when pr example/app-repo#7").as_deref(),
        Some("/when pr example/app-repo#7")
    );
    assert_eq!(w(true, false, true, "when task runner restarts"), None);
    assert_eq!(w(true, false, true, "when pr is green tell me"), None);
    assert_eq!(w(true, false, false, "when task task-12-fix"), None);
}

// --- part 3: repeating schedules ---

#[test]
fn a_repeating_reminder_fires_and_moves_to_its_next_time() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let o = say(&shared, "/every day at 09:00 to log the standup-3e9");
    assert!(
        o.text
            .starts_with("🔁 #1 every day at 09:00 (UTC), first at "),
        "{}",
        o.text
    );
    let a = shared.db.automation_get(1).unwrap().unwrap();
    assert_eq!(
        (a.kind, a.spec.as_str()),
        (crate::automations::Kind::Every, "day 09:00")
    );
    assert!(say(&shared, "/automations")
        .text
        .contains("#1 🔁 every day at 09:00 · next "));
    // Due now: sent once, and the next time is tomorrow-ish, still active.
    shared
        .db
        .automation_reschedule(
            1,
            &crate::rfc3339::millis(jiff::Timestamp::now() - jiff::SignedDuration::from_hours(30)),
        )
        .unwrap();
    crate::automations::on_tick(&shared);
    let sent = sent_with("standup-3e9");
    assert_eq!(
        sent.len(),
        1,
        "once after downtime, not once per missed day: {sent:?}"
    );
    assert_eq!(sent[0].1, "🔁 #1: log the standup-3e9");
    let a = shared.db.automation_get(1).unwrap().unwrap();
    assert_eq!(a.state, crate::automations::State::Active);
    assert_eq!(a.fired_count, 1);
    let next = crate::rfc3339::parse(a.next_at.as_deref().unwrap()).unwrap();
    let ahead = (next - jiff::Timestamp::now()).as_secs();
    assert!((1..=86400).contains(&ahead), "{ahead}");
    crate::automations::on_tick(&shared);
    assert_eq!(sent_with("standup-3e9").len(), 1);
    assert!(say(&shared, "/automation 1 cancel")
        .text
        .contains("cancelled"));
    assert!(say(&shared, "/every 5m too often")
        .text
        .contains("between every 15m and every 7d"));
    assert!(say(&shared, "/every").text.contains("usage: /every"));
}

#[test]
fn a_wait_on_a_chat_session_task_is_refused() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let key = assistant_task_key(42);
    shared.db.upsert_task(&key, "/r", None).unwrap();
    shared.db.set_status(&key, "running").unwrap();
    let o = say(&shared, &format!("/when task {key}"));
    assert!(o.text.contains("chat or shadow session"), "{}", o.text);
    assert!(shared.db.automations_list(true, 10).unwrap().is_empty());
}

#[test]
fn slack_every_words_need_a_schedule() {
    use super::commands::slack_word_command as w;
    assert_eq!(
        w(true, false, true, "every day at 09:00 standup").as_deref(),
        Some("/every day at 09:00 standup")
    );
    assert_eq!(w(true, false, true, "every time I ask"), None);
    assert_eq!(w(true, false, false, "every day at 09:00 x"), None);
}
