//! `/model` and `/task_model` (#402): the chat's own provider/model and the
//! default for tasks it starts, chosen from the chat, both soft.
#[allow(dead_code)]
mod common;
#[path = "../src/test_exec.rs"]
mod test_exec;

use common::Harness;
use std::time::Duration;

const KEY: &str = "tg42";

async fn harness() -> Harness {
    let h = Harness::with_providers(
        &[
            ("grok", true, "success"),
            ("claude", true, "assistant"),
            ("cursor", false, "success"),
        ],
        "127.0.0.1:0",
    )
    .await;
    {
        let mut cfg = h.shared.config.write().unwrap();
        cfg.telegram.enabled = true;
        cfg.telegram.allowed_chat_ids = vec![42];
        cfg.telegram.assistant.enabled = true;
        cfg.telegram.assistant.timeout = Duration::from_secs(120);
        cfg.telegram.model_commands = true;
        for p in &mut cfg.providers {
            p.run_timeout = Duration::from_secs(120);
            p.heartbeat_timeout = Duration::from_secs(60);
            p.health.startup_timeout = Duration::from_secs(60);
            p.health.heartbeat_timeout = Duration::from_secs(60);
        }
    }
    h
}

fn say(h: &Harness, text: &str) -> Vec<atr::telegram::Outgoing> {
    let upd = serde_json::json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":text}});
    atr::telegram::handle_update(&h.shared, &upd).unwrap()
}

fn press_first(h: &Harness, out: &atr::telegram::Outgoing) -> Vec<atr::telegram::Outgoing> {
    let data = out.markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let cb = serde_json::json!({"callback_query":{"from":{"id":42},"data":data,"message":{"message_id":5,"chat":{"id":42,"type":"private"}}}});
    atr::telegram::handle_update(&h.shared, &cb).unwrap()
}

fn runs(h: &Harness) -> Vec<atr::db::RunRow> {
    h.shared.db.list_runs(Some(KEY)).unwrap()
}

async fn turn(h: &Harness, text: &str, n: usize) {
    say(h, text);
    h.wait_until(KEY, 60_000, |h| {
        let r = runs(h);
        r.len() >= n
            && r.iter().all(|r| r.outcome.is_some())
            && h.shared
                .db
                .get_task(KEY)
                .ok()
                .flatten()
                .is_some_and(|t| t.status == "waiting")
    })
    .await;
}

fn claude_args(h: &Harness) -> Vec<Vec<String>> {
    h.invocations()
        .into_iter()
        .filter(|v| v["kind"] == "claude")
        .map(|v| {
            v["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap_or("").to_string())
                .collect()
        })
        .collect()
}

/// The task's soft model (`/task_model`, `--prefer`), stored before queueing.
fn soft(h: &Harness, key: &str) -> String {
    h.shared
        .db
        .meta_get(&atr::scheduler::soft_model_key(key))
        .unwrap()
        .unwrap_or_default()
}

fn has_model(args: &[String], model: &str) -> bool {
    args.windows(2).any(|w| w[0] == "--model" && w[1] == model)
}

#[tokio::test]
async fn model_shows_validates_switches_and_resets_the_chat() {
    let h = harness().await;
    let shown = say(&h, "/model")[0].text.clone();
    assert!(shown.contains("chat: default"), "{shown}");
    assert!(
        shown.contains("• grok") && shown.contains("• claude"),
        "{shown}"
    );
    assert!(
        shown.contains("cursor") && shown.contains("disabled"),
        "{shown}"
    );

    let alias = say(&h, "/model claude opus")[0].text.clone();
    assert!(alias.contains("Claude alias"), "{alias}");
    let bad = say(&h, "/model nope")[0].text.clone();
    assert!(
        bad.contains("unknown provider nope") && bad.contains("choices:"),
        "{bad}"
    );
    let off = say(&h, "/model cursor")[0].text.clone();
    assert!(off.contains("cursor is disabled"), "{off}");

    // Default order: grok first.
    turn(&h, "hello", 1).await;
    assert_eq!(runs(&h)[0].provider, "grok");

    let set = say(&h, "/model claude claude-opus-5-5")[0].text.clone();
    assert!(
        set.contains("chat now uses claude / claude-opus-5-5"),
        "{set}"
    );
    turn(&h, "and now?", 2).await;
    let r = runs(&h);
    assert_eq!(r[1].provider, "claude");
    let args = claude_args(&h);
    assert!(has_model(&args[0], "claude-opus-5-5"), "{:?}", args[0]);
    // The fake claude's --help lists the flag (#626): the turn passes it.
    assert!(
        args[0]
            .iter()
            .any(|a| a == "--exclude-dynamic-system-prompt-sections"),
        "{:?}",
        args[0]
    );
    assert!(say(&h, "/model")[0]
        .text
        .contains("chat: claude / claude-opus-5-5"));

    // Same provider, another model: a fresh session, not a resume.
    say(&h, "/model claude claude-sonnet-5-5");
    turn(&h, "third", 3).await;
    let args = claude_args(&h);
    assert!(has_model(&args[1], "claude-sonnet-5-5"), "{:?}", args[1]);
    assert!(
        !args[1].iter().any(|a| a == "--resume" || a == "-r"),
        "model change starts fresh: {:?}",
        args[1]
    );

    assert_eq!(
        h.shared.db.get_task(KEY).unwrap().unwrap().provider_hint,
        "claude"
    );
    let reset = say(&h, "/model reset")[0].text.clone();
    assert!(reset.contains("chat: default"), "{reset}");
    turn(&h, "fourth", 4).await;
    assert_eq!(runs(&h)[3].provider, "grok");
    // The reset turn clears the hint `/model claude` left, so a cooling
    // default falls through the assistant order, not back to claude.
    assert_eq!(
        h.shared.db.get_task(KEY).unwrap().unwrap().provider_hint,
        "",
        "/model reset must not leave the last provider as the hint"
    );
}

#[tokio::test]
async fn a_different_assistant_pin_drops_the_chat_model() {
    let h = harness().await;
    say(&h, "/model claude claude-opus-5-5");
    say(&h, "/assistant claude");
    assert!(say(&h, "/model")[0]
        .text
        .contains("chat: claude / claude-opus-5-5"));
    say(&h, "/assistant grok");
    let shown = say(&h, "/model")[0].text.clone();
    assert!(shown.contains("chat: grok\ntasks:"), "{shown}");
    say(&h, "/model claude claude-opus-5-5");
    say(&h, "/assistant auto");
    assert!(say(&h, "/model")[0].text.contains("chat: default"));
    assert!(
        h.shared
            .db
            .meta_get("telegram.assistant.model.42")
            .unwrap()
            .unwrap_or_default()
            .is_empty(),
        "/assistant auto clears the /model id too"
    );
}

#[tokio::test]
async fn a_cooled_chat_model_is_not_passed_to_the_cli_again() {
    // #402 review: the soft model hit its own quota and cools; the next turn
    // stays on the chat's provider with the provider's own model.
    let h = harness().await;
    say(&h, "/model claude claude-opus-5-5");
    let until = atr::db::cooldown_rfc3339(Duration::from_secs(3600));
    h.shared
        .db
        .set_model_cooldown("claude", "claude-opus-5-5", &until)
        .unwrap();
    turn(&h, "hello", 1).await;
    assert_eq!(runs(&h)[0].provider, "claude");
    let args = claude_args(&h);
    assert!(!has_model(&args[0], "claude-opus-5-5"), "{:?}", args[0]);
}

#[tokio::test]
async fn a_queued_follow_up_keeps_its_soft_model_soft() {
    // #402 review: a follow-up queued behind a live run must not turn the
    // soft model into the strict `model_override` pin.
    let h = harness().await;
    let key = "host-follow-up";
    h.shared.db.upsert_task(key, "/repo", None).unwrap();
    h.shared.db.set_status(key, "running").unwrap();
    let out = h
        .shared
        .submit_with_model(
            key,
            "and this",
            "telegram",
            None,
            None,
            false,
            true,
            atr::SubmitOpts {
                provider_hint: Some("claude".into()),
                soft_model: Some("claude-opus-5-5".into()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
    assert!(matches!(out, atr::SubmitOutcome::Queued));
    let t = h.shared.db.get_task(key).unwrap().unwrap();
    assert_eq!(soft(&h, key), "claude-opus-5-5");
    assert!(
        t.model_override.is_empty() && !atr::scheduler::strictly_pinned(&t),
        "a soft model never pins"
    );
}

#[tokio::test]
async fn task_model_is_the_soft_default_for_tasks_started_from_chat() {
    let h = harness().await;
    let set = say(&h, "/task_model claude claude-opus-5-5")[0]
        .text
        .clone();
    assert!(set.contains("tasks: claude / claude-opus-5-5"), "{set}");
    assert!(
        set.contains("chat: default"),
        "the chat itself is unchanged: {set}"
    );

    let card = say(&h, "/add host check the disk");
    assert!(
        card[0].text.contains("provider: claude")
            && card[0]
                .text
                .contains("model: claude-opus-5-5 (preferred; falls back)"),
        "the Confirm card shows the /task_model default: {}",
        card[0].text
    );
    let done = press_first(&h, &card[0]);
    assert!(
        done[0].text.contains("on claude/claude-opus-5-5"),
        "{}",
        done[0].text
    );
    let task = h
        .shared
        .db
        .list_tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.key.starts_with("host-"))
        .unwrap();
    assert_eq!(task.provider_hint, "claude");
    assert_eq!(soft(&h, &task.key), "claude-opus-5-5");
    assert!(
        task.model_override.is_empty() && !atr::scheduler::strictly_pinned(&task),
        "soft: class order, limits and fallback still apply"
    );
    // The run on claude gets that model on its command line.
    let key = task.key.clone();
    h.wait_until(&key, 60_000, |h| {
        h.shared
            .db
            .list_runs(Some(&key))
            .unwrap()
            .iter()
            .any(|r| r.outcome.is_some())
    })
    .await;
    assert!(
        claude_args(&h)
            .iter()
            .any(|a| has_model(a, "claude-opus-5-5")),
        "{:?}",
        claude_args(&h)
    );

    // A line that names its own provider wins over the default.
    let card = say(&h, "/add host --provider grok --prefer grok-4.6 tidy logs");
    let done = press_first(&h, &card[0]);
    assert!(
        done[0].text.contains("on grok/grok-4.6"),
        "{}",
        done[0].text
    );
    let t = h
        .shared
        .db
        .list_tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.title.contains("tidy logs"))
        .unwrap();
    assert_eq!(
        (
            t.provider_hint.as_str(),
            soft(&h, &t.key).as_str(),
            atr::scheduler::strictly_pinned(&t)
        ),
        ("grok", "grok-4.6", false)
    );

    let bad = say(&h, "/add host --prefer opus tidy")[0].text.clone();
    assert!(bad.contains("--prefer requires --provider"), "{bad}");
    let reset = say(&h, "/task_model reset")[0].text.clone();
    assert!(reset.contains("tasks: default"), "{reset}");
}

#[tokio::test]
async fn model_commands_are_off_by_default() {
    let h = harness().await;
    h.shared.config.write().unwrap().telegram.model_commands = false;
    for cmd in [
        "/model",
        "/model claude claude-opus-5-5",
        "/task_model grok",
    ] {
        let t = say(&h, cmd)[0].text.clone();
        assert!(t.contains("model_commands = true"), "{cmd}: {t}");
    }
}

#[tokio::test]
async fn a_soft_model_never_pins_a_task_to_a_cooling_provider() {
    // `/task_model claude <model>` while claude cools down: the task runs on
    // the next provider, with that provider's own model, instead of waiting.
    let h = harness().await;
    say(&h, "/task_model claude claude-opus-5-5");
    let until = atr::db::cooldown_rfc3339(Duration::from_secs(3600));
    h.shared.db.set_cooldown("claude", &until).unwrap();
    let card = say(&h, "/add host check the disk");
    press_first(&h, &card[0]);
    let key = h
        .shared
        .db
        .list_tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.key.starts_with("host-"))
        .unwrap()
        .key;
    h.wait_until(&key, 60_000, |h| {
        h.shared
            .db
            .list_runs(Some(&key))
            .unwrap()
            .iter()
            .any(|r| r.outcome.is_some())
    })
    .await;
    let runs = h.shared.db.list_runs(Some(&key)).unwrap();
    assert!(
        runs.iter().all(|r| r.provider != "claude"),
        "{:?}",
        runs.iter().map(|r| &r.provider).collect::<Vec<_>>()
    );
    for inv in h.invocations() {
        let args: Vec<String> = inv["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap_or("").to_string())
            .collect();
        assert!(!has_model(&args, "claude-opus-5-5"), "{args:?}");
    }
}

#[tokio::test]
async fn a_soft_model_at_its_limit_cools_and_the_provider_runs_its_own_model() {
    // #402: claude has no fallback_models. The soft model hits its quota:
    // that model cools, the task stays on claude, and the next run has no
    // `--model` for it.
    let h = harness().await;
    std::fs::write(
        h.fake_dir.join("claude.behavior.claude-opus-5-5"),
        "rate_limit",
    )
    .unwrap();
    say(&h, "/task_model claude claude-opus-5-5");
    let card = say(&h, "/add host check the disk");
    press_first(&h, &card[0]);
    let key = h
        .shared
        .db
        .list_tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.key.starts_with("host-"))
        .unwrap()
        .key;
    h.wait_until(&key, 60_000, |h| {
        h.shared
            .db
            .list_runs(Some(&key))
            .unwrap()
            .iter()
            .any(|r| r.outcome.as_deref() == Some("success"))
    })
    .await;
    let runs = h.shared.db.list_runs(Some(&key)).unwrap();
    assert!(
        runs.iter().all(|r| r.provider == "claude"),
        "stays on claude: {:?}",
        runs.iter()
            .map(|r| (&r.provider, &r.outcome))
            .collect::<Vec<_>>()
    );
    assert!(h
        .shared
        .db
        .cooled_models("claude")
        .unwrap()
        .iter()
        .any(|m| m == "claude-opus-5-5"));
    let args = claude_args(&h);
    assert!(has_model(&args[0], "claude-opus-5-5"), "{:?}", args[0]);
    assert!(
        !has_model(args.last().unwrap(), "claude-opus-5-5"),
        "{:?}",
        args.last()
    );
    assert!(
        !h.shared.db.provider_blocked("claude").unwrap().0,
        "the provider itself is not cooled"
    );
}

#[tokio::test]
async fn only_an_owner_changes_the_chat_or_task_model() {
    // #402: like `/assistant`, setting or resetting is owner-only once
    // owners are listed; showing the settings is not.
    let h = harness().await;
    {
        let mut cfg = h.shared.config.write().unwrap();
        cfg.telegram.allowed_chat_ids = vec![42, 43];
        cfg.telegram.agent.enabled = true;
        cfg.telegram.agent.owners = vec![atr::config::Owner {
            name: "Owner".into(),
            telegram: 42,
            slack: String::new(),
        }];
    }
    let say_as = |chat: i64, text: &str| -> String {
        let upd = serde_json::json!({"message":{"chat":{"id":chat,"type":"private"},"from":{"id":chat},"text":text}});
        atr::telegram::handle_update(&h.shared, &upd).unwrap()[0]
            .text
            .clone()
    };
    for cmd in [
        "/model claude",
        "/model reset",
        "/task_model grok",
        "/task_model reset",
    ] {
        let t = say_as(43, cmd);
        assert!(t.contains("only an owner"), "{cmd}: {t}");
    }
    assert!(say_as(43, "/model").contains("choices:"), "showing is open");
    assert!(say_as(42, "/model claude").contains("chat now uses claude"));
    assert!(say_as(42, "/model reset").contains("chat model reset"));
    assert!(say_as(42, "/task_model grok").contains("prefer grok"));
}
