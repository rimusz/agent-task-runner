//! Per-bot escalation rules (#676) at the assistant's command path.
use super::*;

const RULES: &str = r#"
[telegram.assistant]
enabled = true

[[telegram.bot]]
name = "alpha"
telegram_chats = [7]
escalation = { start_task = "allow", cancel = "approve", settings = "deny" }

[[telegram.bot]]
name = "beta"
telegram_chats = [8]
"#;

fn has_confirm(o: &Outgoing) -> bool {
    super::super::escalation::confirm_id(o).is_some()
}

fn button_labels(outs: &[Outgoing]) -> Vec<String> {
    outs.iter()
        .filter_map(|o| o.markup.as_ref())
        .filter_map(|m| m.get("inline_keyboard")?.as_array().cloned())
        .flatten()
        .filter_map(|r| r.as_array().cloned())
        .flatten()
        .filter_map(|b| b.get("text")?.as_str().map(str::to_string))
        .collect()
}

#[test]
fn a_denied_action_runs_nothing_and_says_why() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(RULES);
    let outs = assistant_answer(&shared, "tg7", "Pausing.\nATR: /pause");
    let deny = outs
        .iter()
        .find(|o| o.text.contains("Not done"))
        .expect("a refusal");
    assert!(
        deny.text
            .contains("alpha may not change atr settings (escalation rule settings = deny)"),
        "{}",
        deny.text
    );
    assert!(deny.text.contains("Proposed: /pause"), "{}", deny.text);
    assert!(outs.iter().all(|o| !has_confirm(o)), "{outs:?}");
    assert!(!shared
        .intake
        .paused
        .load(std::sync::atomic::Ordering::Relaxed));
}

#[test]
fn an_approval_action_shows_a_confirm_card_that_names_the_rule() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(RULES);
    let outs = assistant_answer(&shared, "tg7", "ATR: /cancel demo-1");
    let card = outs
        .iter()
        .find(|o| has_confirm(o))
        .expect("a Confirm card");
    assert!(
        card.text.starts_with(
            "🔐 alpha needs the owner's approval to cancel a task (escalation rule cancel = approve)."
        ),
        "{}",
        card.text
    );
    assert!(card.text.contains("Cancel demo-1?"), "{}", card.text);
    // The owner's tap settles it through the usual path.
    let id = super::super::escalation::confirm_id(card).unwrap();
    let tap = json!({"callback_query":{"from":{"id":7},"data":format!("n:{id}"),"message":{"chat":{"id":7,"type":"private"}}}});
    let out = handle_update(&shared, &tap).unwrap();
    assert!(out[0].text.contains("Cancelled"), "{}", out[0].text);
}

#[test]
fn an_allowed_action_runs_without_asking() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(RULES);
    let outs = assistant_answer(&shared, "tg7", "Sure.\nATR: /add what is 2+2?");
    assert!(outs.iter().all(|o| !has_confirm(o)), "{outs:?}");
    let done = outs
        .iter()
        .find(|o| o.text.contains("Done without asking"))
        .expect("a settled card");
    assert!(
        done.text
            .contains("✅ Done without asking (start_task = allow for alpha) — "),
        "{}",
        done.text
    );
    assert!(done.task_key.is_some(), "{done:?}");
    assert_eq!(queued_non_assistant(&shared).len(), 1);
}

#[test]
fn allow_keeps_the_card_where_only_an_owner_may_confirm() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!(
        "{RULES}\n[telegram.agent]\nenabled = true\n[[telegram.agent.owner]]\nname = \"owner\"\ntelegram = 42\n"
    ));
    let outs = assistant_answer(&shared, "tg7", "ATR: /add what is 2+2?");
    assert!(outs.iter().any(has_confirm), "{outs:?}");
    assert!(queued_non_assistant(&shared).is_empty());
}

#[test]
fn read_only_commands_and_unruled_classes_are_untouched() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(RULES);
    let cfg = shared.config.snapshot();
    use super::super::escalation::rule_for;
    assert!(rule_for(&cfg, "tg7", "", "/status").is_none());
    assert!(rule_for(&cfg, "tg7", "", "/config get listen").is_none());
    // alpha has no `open_pr` rule: today's path.
    assert!(rule_for(&cfg, "tg7", "", "/pr demo-1").is_none());
    // beta and the default assistant have no rules.
    assert!(rule_for(&cfg, "tg8", "", "/pause").is_none());
    assert!(rule_for(&cfg, "tg42", "", "/pause").is_none());
}

/// No rules configured = exactly today's behaviour: the same replies and
/// buttons as a config without any roster.
#[test]
fn no_rules_keep_todays_replies() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let plain = harness_shared();
    let roster = harness_shared_with(RULES);
    for text in [
        "Sure.\nATR: /add what is 2+2?",
        "ATR: /pause",
        "ATR: /cancel demo-1",
        "ATR: /retry demo-1",
    ] {
        let today = assistant_answer(&plain, "tg42", text);
        let default_bot = assistant_answer(&roster, "tg42", text);
        let beta = assistant_answer(&roster, "tg8", text);
        let texts = |o: &[Outgoing]| o.iter().map(|o| o.text.clone()).collect::<Vec<_>>();
        assert_eq!(texts(&today), texts(&default_bot), "{text}");
        assert_eq!(texts(&today), texts(&beta), "{text}");
        assert_eq!(button_labels(&today), button_labels(&beta), "{text}");
        assert_eq!(
            today.iter().filter(|o| has_confirm(o)).count(),
            beta.iter().filter(|o| has_confirm(o)).count(),
            "{text}"
        );
    }
    assert!(queued_non_assistant(&plain).is_empty());
    assert!(queued_non_assistant(&roster).is_empty());
}

#[test]
fn the_bot_is_told_its_rules_and_others_are_not() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(RULES);
    let cfg = shared.config.snapshot();
    let alpha = crate::tgagent::stable_instructions(&cfg.for_key("tg7"));
    assert!(
        alpha.contains(
            "Your escalation rules: start_task = allow, cancel = approve, settings = deny."
        ),
        "{alpha}"
    );
    for key in ["tg8", "tg42"] {
        let other = crate::tgagent::stable_instructions(&cfg.for_key(key));
        assert!(!other.contains("escalation"), "{key}: {other}");
    }
}

#[test]
fn a_bad_rule_fails_the_load() {
    for (rule, want) in [
        (
            "merge = \"deny\"",
            "escalation has unknown action \"merge\"",
        ),
        (
            "push = \"maybe\"",
            "escalation.push = \"maybe\" is not valid",
        ),
    ] {
        let text = format!(
            "worktree_root = \"/tmp/x\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\nescalation = {{ {rule} }}\n"
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let err = format!("{:#}", crate::config::Config::from_raw(raw).unwrap_err());
        assert!(err.contains(want), "{err}");
        assert!(err.contains("\"alpha\""), "{err}");
    }
}

/// The rules are those of the bot that proposed the command (the bot its
/// run ran as), also when the chat has since moved to another bot.
#[test]
fn the_rules_follow_the_bot_the_turn_ran_as() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(RULES);
    let cfg = shared.config.snapshot();
    use super::super::escalation::rule_for;
    let r = rule_for(&cfg, "tg8", "alpha", "/pause").expect("alpha's rule");
    assert_eq!(r.bot, "alpha");
    assert_eq!(r.decision, crate::config::Decision::Deny);
    assert!(rule_for(&cfg, "tg7", "beta", "/pause").is_none());
    // No bot recorded on the run: the chat's bot.
    assert!(rule_for(&cfg, "tg7", "", "/pause").is_some());
}
