//! The suggestions pass (#402, part D).
use super::*;

const ON: &str = "[telegram.suggestions]\nenabled = true\nfocus = \"open pull requests\"\n[telegram.assistant]\nenabled = true\n";

fn say(shared: &Shared, text: &str) -> Outgoing {
    handle_update(shared, &tg_msg(text)).unwrap().remove(0)
}

fn next_at(shared: &Shared) -> Option<jiff::Timestamp> {
    shared
        .db
        .meta_get("suggestions.next_at")
        .unwrap()
        .and_then(|s| crate::rfc3339::parse(&s))
}

fn make_due(shared: &Shared) {
    let past = jiff::Timestamp::now() - jiff::SignedDuration::from_mins(1);
    shared
        .db
        .meta_set("suggestions.next_at", &crate::rfc3339::millis(past))
        .unwrap();
}

#[test]
fn suggestions_off_do_nothing_and_say_so() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    assert!(say(&shared, "/suggestions")
        .text
        .starts_with("suggestions are off"));
    crate::telegram::suggestions::on_tick(&shared);
    assert_eq!(next_at(&shared), None, "off writes nothing");
    assert!(shared
        .db
        .pending_messages(&assistant_task_key(42))
        .unwrap()
        .is_empty());
}

#[test]
fn a_due_pass_queues_one_read_only_turn_in_the_owner_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    // The first tick only plans the first pass, one interval away.
    crate::telegram::suggestions::on_tick(&shared);
    let first = next_at(&shared).expect("planned");
    assert!((first - jiff::Timestamp::now()).as_secs() > 23 * 3600);
    assert!(shared
        .db
        .pending_messages(&assistant_task_key(42))
        .unwrap()
        .is_empty());
    make_due(&shared);
    crate::telegram::suggestions::on_tick(&shared);
    let msgs = shared.db.pending_messages(&assistant_task_key(42)).unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].source, crate::telegram::suggestions::SOURCE);
    assert!(
        msgs[0].body.contains("Focus: open pull requests"),
        "{}",
        msgs[0].body
    );
    assert!(msgs[0].body.contains("do not add ATR: lines"));
    assert!((next_at(&shared).unwrap() - jiff::Timestamp::now()).as_secs() > 23 * 3600);
    let status = say(&shared, "/suggestions");
    assert!(
        status.text.contains("budget: 1 of 2 turns today"),
        "{}",
        status.text
    );
    // While that turn waits, a due pass is not queued on top of it.
    make_due(&shared);
    crate::telegram::suggestions::on_tick(&shared);
    assert_eq!(
        shared
            .db
            .pending_messages(&assistant_task_key(42))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_suggestions_reply_drives_no_command_and_no_diag() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    assert!(say(&shared, "/suggestions now")
        .text
        .contains("Looking around"));
    let key = assistant_task_key(42);
    let run = shared.db.start_run(&key, "grok", "").unwrap();
    let ids: Vec<i64> = shared
        .db
        .pending_messages(&key)
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    shared.db.mark_consumed(&ids, run).unwrap();
    shared
        .db
        .insert_event(
            run,
            "text",
            r#"{"type":"text","data":"1. Retry demo-1.\nATR: /pause\nATR: /diag status"}"#,
        )
        .unwrap();
    let out = assistant_reply(&shared, &key, run, "success");
    assert_eq!(
        out.len(),
        1,
        "{:?}",
        out.iter().map(|o| &o.text).collect::<Vec<_>>()
    );
    assert!(out[0].markup.is_none());
    let (line, queued) = run_diag_followup(&shared, &key, run, "success");
    assert!(line.is_none() && !queued);
}

#[test]
fn the_budget_and_the_assistant_switch_hold_a_pass() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let day = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
    shared
        .db
        .meta_set(&format!("suggestions.turns.{day}"), "2")
        .unwrap();
    let o = say(&shared, "/suggestions now");
    assert!(
        o.text.contains("today's budget is used (2 of 2 turns)"),
        "{}",
        o.text
    );
    make_due(&shared);
    crate::telegram::suggestions::on_tick(&shared);
    assert!(shared
        .db
        .pending_messages(&assistant_task_key(42))
        .unwrap()
        .is_empty());
    assert!((next_at(&shared).unwrap() - jiff::Timestamp::now()).as_secs() > 23 * 3600);
    // Paused with /suggestions off: a due pass does nothing.
    let off = harness_shared_with(ON);
    say(&off, "/suggestions off");
    make_due(&off);
    crate::telegram::suggestions::on_tick(&off);
    assert!(off
        .db
        .pending_messages(&assistant_task_key(42))
        .unwrap()
        .is_empty());
    // The assistant itself off: no pass, and the doctor line warns.
    let no_assistant = harness_shared_with("[telegram.suggestions]\nenabled = true\n");
    let o = say(&no_assistant, "/suggestions now");
    assert!(o.text.contains("the assistant is off"), "{}", o.text);
    let cfg = no_assistant.config.snapshot();
    let c = features::doctor_check(&cfg);
    assert_eq!(c.status, crate::doctor::Status::Warn);
    assert!(c.hint.unwrap().contains("[telegram.assistant] is off"));
}

#[test]
fn with_owners_listed_only_an_owner_changes_suggestions() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!(
        "{ON}[telegram.agent]\nenabled = true\n[[telegram.agent.owner]]\nname = \"owner\"\ntelegram = 7\n"
    ));
    assert!(say(&shared, "/suggestions now")
        .text
        .contains("only an owner"));
    assert!(say(&shared, "/suggestions")
        .text
        .starts_with("suggestions: on"));
}

#[test]
fn an_owner_message_sharing_the_run_keeps_its_commands_and_diag() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    say(&shared, "/suggestions now");
    let key = assistant_task_key(42);
    shared
        .submit_with(
            &key,
            "pause intake please",
            "telegram",
            None,
            None,
            false,
            true,
            Default::default(),
        )
        .unwrap();
    let run = shared.db.start_run(&key, "grok", "").unwrap();
    let ids: Vec<i64> = shared
        .db
        .pending_messages(&key)
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(ids.len(), 2);
    shared.db.mark_consumed(&ids, run).unwrap();
    shared
        .db
        .insert_event(
            run,
            "text",
            r#"{"type":"text","data":"Sure.\nATR: /pause"}"#,
        )
        .unwrap();
    let out = assistant_reply(&shared, &key, run, "success");
    assert!(
        out.iter().any(|o| o.text.contains("Pause intake")),
        "the owner's command still gets its Confirm card: {:?}",
        out.iter().map(|o| &o.text).collect::<Vec<_>>()
    );
}

#[test]
fn the_budget_is_taken_once_even_by_two_callers() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let cfg = shared.config.snapshot();
    let now = jiff::Timestamp::now();
    let day = now.strftime("%Y-%m-%d").to_string();
    shared
        .db
        .meta_set(&format!("suggestions.turns.{day}"), "1")
        .unwrap();
    assert!(
        crate::telegram::suggestions::claim_turn(&shared.db, &cfg, now)
            .unwrap()
            .is_ok()
    );
    assert!(
        crate::telegram::suggestions::claim_turn(&shared.db, &cfg, now)
            .unwrap()
            .is_err()
    );
    assert_eq!(
        shared
            .db
            .meta_get(&format!("suggestions.turns.{day}"))
            .unwrap()
            .as_deref(),
        Some("2"),
        "never past the cap"
    );
}

#[test]
fn a_pass_now_moves_the_planned_pass_a_full_interval() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    make_due(&shared);
    assert!(say(&shared, "/suggestions now")
        .text
        .contains("Looking around"));
    assert!((next_at(&shared).unwrap() - jiff::Timestamp::now()).as_secs() > 23 * 3600);
}

#[test]
fn a_bot_in_the_hub_service_queues_no_pass() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    assert!(commands::needs_task_runner("/suggestions now", false));
    assert!(!commands::needs_task_runner("/suggestions", false));
    assert!(!commands::needs_task_runner("/suggestions off", false));
    let shared = harness_shared_with(ON);
    shared.serve.role.set(crate::app::Role::Hub).unwrap();
    let o = say(&shared, "/suggestions now");
    assert!(o.text.contains("runs no tasks"), "{}", o.text);
    make_due(&shared);
    crate::telegram::suggestions::on_tick(&shared);
    assert!(shared
        .db
        .pending_messages(&assistant_task_key(42))
        .unwrap()
        .is_empty());
    assert!(shared
        .db
        .get_task(&assistant_task_key(42))
        .unwrap()
        .is_none());
    let day = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
    assert_eq!(
        shared
            .db
            .meta_get(&format!("suggestions.turns.{day}"))
            .unwrap(),
        None,
        "no budget spent"
    );
    assert!(say(&shared, "/suggestions")
        .text
        .starts_with("suggestions: on"));
}

#[test]
fn a_second_tick_that_read_the_same_due_time_does_not_run_the_pass() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    make_due(&shared);
    let seen = shared.db.meta_get("suggestions.next_at").unwrap();
    // The winner moves the planned pass from the time both ticks read.
    let later =
        crate::rfc3339::millis(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24));
    assert!(crate::telegram::suggestions::claim_pass(&shared.db, seen.as_deref(), &later).unwrap());
    // The second tick still holds the old time: it loses and changes nothing.
    let other =
        crate::rfc3339::millis(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(48));
    assert!(
        !crate::telegram::suggestions::claim_pass(&shared.db, seen.as_deref(), &other).unwrap()
    );
    assert_eq!(
        shared.db.meta_get("suggestions.next_at").unwrap(),
        Some(later)
    );
    // And a real tick after the winner sees a future time: nothing is queued.
    crate::telegram::suggestions::on_tick(&shared);
    assert!(shared
        .db
        .pending_messages(&assistant_task_key(42))
        .unwrap()
        .is_empty());
}

fn turns(shared: &Shared) -> Option<String> {
    let day = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
    shared
        .db
        .meta_get(&format!("suggestions.turns.{day}"))
        .unwrap()
}

/// A pass skipped because the assistant was off stays due: turning the
/// assistant on runs it on the next tick, not a full interval later.
#[test]
fn a_pass_skipped_while_the_assistant_is_off_runs_once_it_is_on() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    shared.config.write().telegram.assistant.enabled = false;
    make_due(&shared);
    crate::telegram::suggestions::on_tick(&shared);
    assert!(shared
        .db
        .pending_messages(&assistant_task_key(42))
        .unwrap()
        .is_empty());
    assert!(
        next_at(&shared).unwrap() < jiff::Timestamp::now(),
        "still due"
    );
    assert_eq!(turns(&shared), None, "no budget spent");
    shared.config.write().telegram.assistant.enabled = true;
    crate::telegram::suggestions::on_tick(&shared);
    assert_eq!(
        shared
            .db
            .pending_messages(&assistant_task_key(42))
            .unwrap()
            .len(),
        1
    );
    assert!((next_at(&shared).unwrap() - jiff::Timestamp::now()).as_secs() > 23 * 3600);
}

/// `/suggestions now` takes the planned pass with the same claim as a tick,
/// before the day's turn: one that read a time another caller has moved
/// since queues nothing and never touches the budget, so the caller that
/// took the pass also gets the day's last turn.
#[test]
fn a_pass_now_that_loses_the_claim_queues_nothing() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let cfg = shared.config.snapshot();
    make_due(&shared);
    let seen = shared.db.meta_get("suggestions.next_at").unwrap();
    // A due tick (here or in another process) takes the pass first.
    let later =
        crate::rfc3339::millis(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24));
    assert!(crate::telegram::suggestions::claim_pass(&shared.db, seen.as_deref(), &later).unwrap());
    let out = crate::telegram::suggestions::pass_now_from(&shared, &cfg, seen).unwrap();
    assert_eq!(out, Err(crate::telegram::suggestions::Skip::Taken));
    assert!(shared
        .db
        .pending_messages(&assistant_task_key(42))
        .unwrap()
        .is_empty());
    assert_eq!(turns(&shared), None, "the budget is not touched");
    assert_eq!(
        shared.db.meta_get("suggestions.next_at").unwrap(),
        Some(later)
    );
}

/// `atr doctor` shows a `/suggestions off` pause.
#[test]
fn doctor_shows_a_suggestions_pause() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let cfg = shared.config.snapshot();
    let line = |c: &Config| crate::telegram::suggestions::doctor_detail(c).unwrap();
    assert!(!line(&cfg).unwrap().contains("paused"));
    say(&shared, "/suggestions off");
    let l = line(&cfg).unwrap();
    assert!(l.contains("paused with /suggestions off"), "{l}");
    say(&shared, "/suggestions on");
    assert!(!line(&cfg).unwrap().contains("paused"));
}

/// With no `/suggestions on` chat, a pass goes to the first owner's
/// Telegram chat before the first allowed chat.
#[test]
fn a_pass_goes_to_the_first_owner_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!(
        "{ON}[telegram.agent]\nenabled = true\n[[telegram.agent.owner]]\nname = \"owner\"\ntelegram = 7\n"
    ));
    make_due(&shared);
    crate::telegram::suggestions::on_tick(&shared);
    assert_eq!(
        shared
            .db
            .pending_messages(&assistant_task_key(7))
            .unwrap()
            .len(),
        1
    );
    assert!(shared
        .db
        .pending_messages(&assistant_task_key(42))
        .unwrap()
        .is_empty());
}

/// A `/suggestions now` refused before any tick planned a pass leaves no
/// plan behind that would block the first one: the next tick plans it, and
/// a later `now` is not told another pass started.
#[test]
fn a_refused_pass_now_before_the_first_tick_leaves_the_plan_free() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    let day = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
    shared
        .db
        .meta_set(&format!("suggestions.turns.{day}"), "2")
        .unwrap();
    let o = say(&shared, "/suggestions now");
    assert!(o.text.contains("today's budget is used"), "{}", o.text);
    assert_eq!(next_at(&shared), None, "no plan left by the refused now");
    crate::telegram::suggestions::on_tick(&shared);
    let first = next_at(&shared).expect("the first pass is planned");
    assert!((first - jiff::Timestamp::now()).as_secs() > 23 * 3600);
    // The same for a claim given back after a failed enqueue.
    let fresh = harness_shared_with(ON);
    let later =
        crate::rfc3339::millis(jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24));
    assert!(crate::telegram::suggestions::claim_pass(&fresh.db, None, &later).unwrap());
    crate::telegram::suggestions::unclaim_pass(&fresh.db, None, &later);
    assert!(say(&fresh, "/suggestions now")
        .text
        .contains("Looking around"));
}

/// No chat to send to keeps the pass due, like the assistant off.
#[test]
fn a_pass_with_no_chat_stays_due() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ON);
    shared.config.write().telegram.allowed_chat_ids.clear();
    make_due(&shared);
    crate::telegram::suggestions::on_tick(&shared);
    assert!(
        next_at(&shared).unwrap() < jiff::Timestamp::now(),
        "still due"
    );
    assert_eq!(turns(&shared), None, "no budget spent");
}

/// #675: a pass into the chat of a roster bot over its daily turns queues
/// nothing, spends no suggestions turn, waits a full interval and is no tick
/// error.
#[test]
fn a_roster_bot_over_its_daily_turns_skips_the_pass() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!(
        "{ON}[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [42]\ndaily_turns = 1\n"
    ));
    let key = assistant_task_key(42);
    shared.db.upsert_task(&key, "/r", None).unwrap();
    let run = shared
        .db
        .try_start_run_as(&key, "claude", "", 8, "alpha")
        .unwrap()
        .unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    let o = say(&shared, "/suggestions now");
    assert!(
        o.text
            .contains("alpha has used its daily budget: 1 of 1 chat turns"),
        "{}",
        o.text
    );
    make_due(&shared);
    crate::telegram::suggestions::on_tick(&shared);
    assert!(shared.db.pending_messages(&key).unwrap().is_empty());
    assert!((next_at(&shared).unwrap() - jiff::Timestamp::now()).as_secs() > 3600);
    let day = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
    assert_eq!(
        shared
            .db
            .meta_get(&format!("suggestions.turns.{day}"))
            .unwrap(),
        None
    );
    assert_eq!(shared.db.meta_get("suggestions.last_error").unwrap(), None);
}
