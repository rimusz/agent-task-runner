//! The assistant roster (#673, part 1): chat resolution and routing.
use super::*;

const ROSTER: &str = r#"
[telegram.assistant]
enabled = true

[[telegram.bot]]
name = "alpha"
telegram_chats = [7]

[[telegram.bot]]
name = "beta"
telegram_chats = [8]
token_env = "ATR_TEST_TG_TOKEN_BETA"
"#;

fn msg(chat: i64, text: &str) -> Value {
    json!({"message":{"chat":{"id":chat,"type":"private"},"from":{"id":chat},"text":text}})
}

fn workspace_of(shared: &Shared, key: &str) -> String {
    shared.db.get_task(key).unwrap().unwrap().repo.unwrap()
}

#[test]
fn each_chat_goes_to_its_own_bot() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ROSTER);
    let out = handle_update(&shared, &msg(7, "hello")).unwrap();
    assert_eq!(out[0].text, "⏳ alpha is thinking…");
    assert_eq!(shared.db.task_bot("tg7").unwrap().as_deref(), Some("alpha"));
    assert!(
        workspace_of(&shared, "tg7").ends_with("_src/assistant-bots/assistant-alpha"),
        "{}",
        workspace_of(&shared, "tg7")
    );

    let out = handle_update(&shared, &msg(8, "hello")).unwrap();
    assert_eq!(out[0].text, "⏳ beta is thinking…");
    assert_eq!(shared.db.task_bot("tg8").unwrap().as_deref(), Some("beta"));
    assert!(workspace_of(&shared, "tg8").ends_with("_src/assistant-bots/assistant-beta"));

    // A chat that matches no bot keeps the single assistant.
    let out = handle_update(&shared, &msg(42, "hello")).unwrap();
    assert_eq!(out[0].text, "⏳ atr is thinking…");
    assert_eq!(shared.db.task_bot("tg42").unwrap().as_deref(), Some(""));
    assert!(workspace_of(&shared, "tg42").ends_with("_src/assistant"));

    // A chat in neither list is still ignored.
    assert!(handle_update(&shared, &msg(99, "hello"))
        .unwrap()
        .is_empty());
}

#[test]
fn a_roster_chat_only_takes_its_own_person() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ROSTER);
    let cfg = shared.config.read().telegram.clone();
    assert!(update_allowed(&cfg, &msg(7, "hi")));
    let stranger =
        json!({"message":{"chat":{"id":7,"type":"private"},"from":{"id":99},"text":"hi"}});
    assert!(!update_allowed(&cfg, &stranger));
    let group = json!({"message":{"chat":{"id":7,"type":"group"},"from":{"id":7},"text":"hi"}});
    assert!(!update_allowed(&cfg, &group));
    assert_eq!(served_chats(&cfg), vec![42, 7, 8]);
    assert_eq!(
        allowed_chats(&cfg),
        vec![42],
        "broadcasts stay as they were"
    );
}

#[test]
fn a_bot_with_its_own_token_sends_through_it() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    std::env::set_var("ATR_TEST_TG_TOKEN_BETA", "tok-beta");
    let shared = harness_shared_with(ROSTER);
    let cfg = shared.config.read().telegram.clone();
    assert_eq!(
        chat_token(&cfg, "tok-secret", 8).as_deref(),
        Some("tok-beta")
    );
    assert_eq!(
        chat_token(&cfg, "tok-secret", 7).as_deref(),
        Some("tok-secret")
    );
    assert_eq!(
        chat_token(&cfg, "tok-secret", 42).as_deref(),
        Some("tok-secret")
    );
    // Its updates are answered with its own settings.
    let beta = telegram_cfg_for_update(&shared.config, &msg(8, "hi"));
    assert_eq!(bot_token(&beta).as_deref(), Some("tok-beta"));
    let shared_bot = telegram_cfg_for_update(&shared.config, &msg(7, "hi"));
    assert_eq!(bot_token(&shared_bot).as_deref(), Some("tok-secret"));
}

#[test]
fn a_chat_moved_to_another_bot_starts_a_fresh_session() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ROSTER);
    handle_update(&shared, &msg(7, "hello")).unwrap();
    // As if the chat had belonged to another bot before a config change.
    shared.db.set_task_bot("tg7", "beta").unwrap();
    shared
        .db
        .set_provider_session("tg7", Some("claude"), Some("sid-1"))
        .unwrap();
    assert!(shared.db.task_session("tg7", "claude").unwrap().is_some());
    shared.db.set_status("tg7", "waiting").unwrap();
    handle_update(&shared, &msg(7, "again")).unwrap();
    assert_eq!(shared.db.task_session("tg7", "claude").unwrap(), None);
    assert_eq!(shared.db.task_bot("tg7").unwrap().as_deref(), Some("alpha"));
}

/// Off by default: with no `[[telegram.bot]]` nothing about the assistant
/// changes (the prompt prefix, the workspace, the chats, the tokens).
#[test]
fn no_roster_keeps_the_single_assistant() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        "[telegram.assistant]\nenabled = true\n[telegram.agent]\nenabled = true\n",
    );
    let cfg = shared.config.snapshot();
    assert!(!cfg.has_bots());
    let mut before = String::new();
    extend_assistant_prefix(&cfg, &mut before);
    let mut after = String::new();
    extend_assistant_prefix(&cfg.clone().with_bot_for_key("tg42"), &mut after);
    assert_eq!(before, after);
    assert_eq!(served_chats(&cfg.telegram), allowed_chats(&cfg.telegram));
    assert_eq!(
        chat_token(&cfg.telegram, "tok-secret", 42).as_deref(),
        Some("tok-secret")
    );
    assert_eq!(
        crate::telegram::roster::offset_key(cfg.telegram_poller_for_chat(42)),
        "telegram_offset"
    );
    let out = handle_update(&shared, &msg(42, "hello")).unwrap();
    assert!(out[0].text.ends_with("is thinking…"), "{}", out[0].text);
    assert_eq!(shared.db.task_bot("tg42").unwrap().as_deref(), Some(""));
    assert!(workspace_of(&shared, "tg42").ends_with("_src/assistant"));
}

#[test]
fn a_bot_turn_carries_its_own_persona_and_memory() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        "[telegram.assistant]\nenabled = true\n[telegram.agent]\nenabled = true\npersonality = \"Default persona line.\"\n\
         [[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\npersona_file = \"{root}/alpha.md\"\nmemory_dir = \"{root}/alpha-memory\"\n",
    );
    let root = shared.config.read().worktree_root.clone();
    std::fs::write(root.join("alpha.md"), "Alpha persona line.\n").unwrap();
    let cfg = shared.config.snapshot();
    let mut alpha = String::new();
    extend_assistant_prefix(&cfg.for_key("tg7"), &mut alpha);
    assert!(alpha.contains("Alpha persona line."), "{alpha}");
    assert!(!alpha.contains("Default persona line."));
    let mut default = String::new();
    extend_assistant_prefix(&cfg.for_key("tg42"), &mut default);
    assert!(default.contains("Default persona line."));
    assert!(!default.contains("Alpha persona line."));
    assert_eq!(
        cfg.for_key("tg7").telegram.agent.memory.dir,
        root.join("alpha-memory")
    );
}

#[test]
fn an_own_token_chat_never_falls_back_to_the_shared_token() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        "[telegram.assistant]\nenabled = true\n[[telegram.bot]]\nname = \"gamma\"\ntelegram_chats = [9]\ntoken_env = \"ATR_TEST_TG_TOKEN_UNSET_GAMMA\"\n",
    );
    std::env::remove_var("ATR_TEST_TG_TOKEN_UNSET_GAMMA");
    let cfg = shared.config.read().telegram.clone();
    assert!(chat_token(&cfg, "tok-secret", 9).is_none());
    assert_eq!(token_for_chat(&cfg, 9), None);
    assert_eq!(token_for_chat(&cfg, 42).as_deref(), Some("tok-secret"));
}

#[test]
fn a_turn_queued_by_another_path_follows_the_chats_bot() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ROSTER);
    // As watch or suggestions queue it: the default workspace, no bot.
    let cfg = shared.config.snapshot();
    let default_ws = ensure_assistant_repo(&cfg).unwrap();
    shared
        .db
        .upsert_task("tg7", &default_ws.display().to_string(), None)
        .unwrap();
    shared
        .db
        .set_provider_session("tg7", Some("claude"), Some("sid-default"))
        .unwrap();
    reconcile_bot(&shared.db, &cfg.for_key("tg7"), "tg7").unwrap();
    assert!(workspace_of(&shared, "tg7").ends_with("_src/assistant-bots/assistant-alpha"));
    assert_eq!(shared.db.task_bot("tg7").unwrap().as_deref(), Some("alpha"));
    assert_eq!(shared.db.task_session("tg7", "claude").unwrap(), None);
    // The default assistant's own rows are never touched.
    shared
        .db
        .upsert_task("tg42", "/somewhere/else", None)
        .unwrap();
    reconcile_bot(&shared.db, &cfg.for_key("tg42"), "tg42").unwrap();
    assert_eq!(workspace_of(&shared, "tg42"), "/somewhere/else");
}

#[test]
fn a_memory_confirm_is_refused_after_the_chat_moved_to_another_bot() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ROSTER);
    let id = insert_pending(
        7,
        Action::Agent(crate::tgagent::AgentAction::Forget { n: 1 }, "beta".into()),
    );
    let cb = json!({"callback_query":{
        "id": "cb-1",
        "from": {"id": 7},
        "data": format!("y:{id}"),
        "message": {"message_id": 55, "chat": {"id": 7, "type": "private"}}
    }});
    let out = handle_update(&shared, &cb).unwrap();
    assert!(
        out[0].text.contains("now talks to another assistant"),
        "{}",
        out[0].text
    );
}

#[test]
fn a_suggestions_pass_into_a_roster_chat_keeps_its_bot_and_workspace() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        "[telegram.suggestions]\nenabled = true\n[telegram.assistant]\nenabled = true\n[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [42]\n",
    );
    crate::telegram::suggestions::on_tick(&shared);
    let past = jiff::Timestamp::now() - jiff::SignedDuration::from_mins(1);
    shared
        .db
        .meta_set("suggestions.next_at", &crate::rfc3339::millis(past))
        .unwrap();
    shared
        .db
        .upsert_task("tg42", "", None)
        .and_then(|_| shared.db.set_task_bot("tg42", "alpha"))
        .unwrap();
    shared
        .db
        .set_provider_session("tg42", Some("claude"), Some("sid-alpha"))
        .unwrap();
    shared.db.set_status("tg42", "waiting").unwrap();
    crate::telegram::suggestions::on_tick(&shared);
    assert_eq!(shared.db.pending_messages("tg42").unwrap().len(), 1);
    assert!(workspace_of(&shared, "tg42").ends_with("_src/assistant-bots/assistant-alpha"));
    assert_eq!(
        shared.db.task_bot("tg42").unwrap().as_deref(),
        Some("alpha")
    );
    assert_eq!(
        shared.db.task_session("tg42", "claude").unwrap().as_deref(),
        Some("sid-alpha"),
        "the bot's own session is kept"
    );
}

#[test]
fn roster_tokens_are_redacted_like_the_shared_one() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    std::env::set_var("ATR_TEST_TG_TOKEN_BETA", "tok-beta");
    let shared = harness_shared_with(ROSTER);
    let cfg = shared.config.snapshot();
    let secrets = assistant::snapshot_secrets(&cfg);
    assert!(secrets.iter().any(|s| s == "tok-beta"), "{secrets:?}");
    let all = crate::dashboard::collect_secrets_with_path(&cfg, None);
    assert!(all.iter().any(|s| s == "tok-beta"));
}

/// A turn claimed after the chat moved to another bot: the claim sets
/// `running` before prepare, and prepare still moves the row (no run is open
/// yet), so the turn never resumes the other bot's session.
#[test]
fn a_claimed_turn_moves_to_the_chats_new_bot() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ROSTER);
    let cfg = shared.config.snapshot();
    handle_update(&shared, &msg(7, "hello")).unwrap();
    shared.db.set_task_bot("tg7", "beta").unwrap();
    shared
        .db
        .set_task_repo("tg7", "/old/beta/workspace")
        .unwrap();
    shared
        .db
        .set_provider_session("tg7", Some("claude"), Some("sid-beta"))
        .unwrap();
    assert!(shared.db.claim_task("tg7").unwrap());
    assert_eq!(
        shared.db.get_task("tg7").unwrap().unwrap().status,
        "running"
    );
    assert!(reconcile_bot(&shared.db, &cfg.for_key("tg7"), "tg7").unwrap());
    assert_eq!(shared.db.task_bot("tg7").unwrap().as_deref(), Some("alpha"));
    assert_eq!(shared.db.task_session("tg7", "claude").unwrap(), None);
    assert!(workspace_of(&shared, "tg7").ends_with("_src/assistant-bots/assistant-alpha"));
}

/// While the old bot's run is open, nothing moves: not by the reconcile and
/// not by a message typed meanwhile. After that run, the next turn moves it.
#[test]
fn an_open_run_keeps_its_row_until_it_ends() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ROSTER);
    let cfg = shared.config.snapshot();
    handle_update(&shared, &msg(7, "hello")).unwrap();
    shared.db.set_task_bot("tg7", "beta").unwrap();
    shared
        .db
        .set_task_repo("tg7", "/old/beta/workspace")
        .unwrap();
    shared
        .db
        .set_provider_session("tg7", Some("claude"), Some("sid-beta"))
        .unwrap();
    shared.db.set_status("tg7", "running").unwrap();
    let run = shared.db.start_run("tg7", "claude", "m").unwrap();
    assert!(!reconcile_bot(&shared.db, &cfg.for_key("tg7"), "tg7").unwrap());
    // A follow-up typed now is queued but moves nothing.
    handle_update(&shared, &msg(7, "and another thing")).unwrap();
    assert_eq!(shared.db.task_bot("tg7").unwrap().as_deref(), Some("beta"));
    assert_eq!(workspace_of(&shared, "tg7"), "/old/beta/workspace");
    assert!(shared.db.task_session("tg7", "claude").unwrap().is_some());
    // That run ends (and wrote its session back); the next turn moves the row.
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    shared.db.set_status("tg7", "queued").unwrap();
    assert!(shared.db.claim_task("tg7").unwrap());
    assert!(reconcile_bot(&shared.db, &cfg.for_key("tg7"), "tg7").unwrap());
    assert_eq!(shared.db.task_bot("tg7").unwrap().as_deref(), Some("alpha"));
    assert_eq!(shared.db.task_session("tg7", "claude").unwrap(), None);
    assert!(workspace_of(&shared, "tg7").ends_with("_src/assistant-bots/assistant-alpha"));
}

#[test]
fn a_label_confirm_belongs_to_no_bot() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(ROSTER);
    let id = insert_pending(
        7,
        Action::Agent(
            crate::tgagent::AgentAction::Label {
                repo: "example/app-repo".into(),
                issue: 1,
                label: "atr:proof".into(),
            },
            String::new(),
        ),
    );
    let cb = json!({"callback_query":{
        "id": "cb-1",
        "from": {"id": 7},
        "data": format!("y:{id}"),
        "message": {"message_id": 55, "chat": {"id": 7, "type": "private"}}
    }});
    let out = handle_update(&shared, &cb).unwrap();
    assert!(
        !out[0].text.contains("now talks to another assistant"),
        "{}",
        out[0].text
    );
}

/// A memory command in a reply acts on the bot the run ran as (`runs.bot`),
/// even when the chat belongs to another bot by the time the reply is read.
#[test]
fn a_reply_memory_command_stays_with_the_bot_that_ran() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        "[telegram.assistant]\nenabled = true\n[telegram.agent]\nenabled = true\n[telegram.agent.memory]\nenabled = true\n\
         [[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\nmemory_dir = \"{root}/alpha-mem\"\n\
         [[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8]\nmemory_dir = \"{root}/beta-mem\"\n",
    );
    let root = shared.config.read().worktree_root.clone();
    // Chat 7 is alpha's now, but the run ran as beta.
    crate::tgagent::try_pages_as(&shared, 7, "/remember the beta fact", Some("beta")).unwrap();
    let beta = std::fs::read_to_string(root.join("beta-mem/MEMORY.md")).unwrap_or_default();
    assert!(beta.contains("the beta fact"), "{beta}");
    let alpha = std::fs::read_to_string(root.join("alpha-mem/MEMORY.md")).unwrap_or_default();
    assert!(!alpha.contains("the beta fact"), "{alpha}");
    // A bot gone from the config: nothing is written anywhere.
    let out = crate::tgagent::try_pages_as(&shared, 7, "/remember lost", Some("gone")).unwrap();
    assert!(
        out[0].text.contains("no longer configured"),
        "{}",
        out[0].text
    );
    // A typed command acts on the chat's bot as the config says now.
    crate::tgagent::try_pages(&shared, 7, "/remember the alpha fact").unwrap();
    let alpha = std::fs::read_to_string(root.join("alpha-mem/MEMORY.md")).unwrap_or_default();
    assert!(alpha.contains("the alpha fact"), "{alpha}");
}

const BUDGET_ROSTER: &str = r#"
[telegram.assistant]
enabled = true

[[telegram.bot]]
name = "alpha"
telegram_chats = [7]
daily_turns = 1
daily_tasks = 1
"#;

/// #675: a roster bot over its daily turn budget answers with the refusal in
/// its own chat and queues nothing; another chat is not affected.
#[test]
fn a_bot_over_its_daily_turns_refuses_in_its_own_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(BUDGET_ROSTER);
    let out = handle_update(&shared, &msg(7, "hello")).unwrap();
    assert_eq!(out[0].text, "⏳ alpha is thinking…");
    // That turn ran (and ended) as alpha.
    let run = shared
        .db
        .try_start_run_as("tg7", "claude", "", 8, "alpha")
        .unwrap()
        .unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    let pending = shared.db.pending_messages("tg7").unwrap().len();

    let out = handle_update(&shared, &msg(7, "again")).unwrap();
    assert_eq!(
        out[0].text,
        "⛔ alpha has used its daily budget: 1 of 1 chat turns today. It takes new chat turns again after midnight (UTC)."
    );
    assert_eq!(
        shared.db.pending_messages("tg7").unwrap().len(),
        pending,
        "nothing queued"
    );
    // The default assistant has no budget.
    let out = handle_update(&shared, &msg(42, "hello")).unwrap();
    assert_eq!(out[0].text, "⏳ atr is thinking…");
}

/// #675: a task started from a bot's chat belongs to that bot (`tasks.bot`)
/// and counts against its `daily_tasks`.
#[test]
fn tasks_started_from_a_bot_chat_count_against_its_budget() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(BUDGET_ROSTER);
    let out = super::super::commands::handle_add(&shared, 7, "/add what is 2+2?");
    let key = out
        .task_key
        .clone()
        .unwrap_or_else(|| panic!("{}", out.text));
    assert_eq!(shared.db.task_bot(&key).unwrap().as_deref(), Some("alpha"));
    let out = super::super::commands::handle_add(&shared, 7, "/add and 3+3?");
    assert!(out.task_key.is_none());
    assert_eq!(
        out.text,
        "⛔ alpha has used its daily budget: 1 of 1 tasks started today. It takes new tasks again after midnight (UTC)."
    );
    // The shared chat starts tasks as before; they belong to no bot.
    let out = super::super::commands::handle_add(&shared, 42, "/add what is 4+4?");
    let key = out
        .task_key
        .clone()
        .unwrap_or_else(|| panic!("{}", out.text));
    assert_eq!(shared.db.task_bot(&key).unwrap().as_deref(), Some(""));
    let dash =
        crate::telegram::budget::dashboard_view(&shared.config.snapshot(), &shared.db).unwrap();
    assert_eq!(dash["bots"][0]["tasks"]["used"], 1);
    assert_eq!(dash["bots"][0]["stopped"], json!(["tasks"]));
}

/// #675 off by default: no roster (or a roster without budgets) never refuses
/// a turn or a task, and the dashboard has no budget field without a roster.
#[test]
fn no_budget_keeps_today_s_behaviour() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    for extra in ["[telegram.assistant]\nenabled = true\n", ROSTER] {
        let shared = harness_shared_with(extra);
        for i in 0..3 {
            let out = handle_update(&shared, &msg(42, &format!("hello {i}"))).unwrap();
            assert!(
                out[0].text.ends_with("is thinking…") || out[0].text.contains("queued"),
                "{}",
                out[0].text
            );
            let run = shared
                .db
                .try_start_run_as("tg42", "claude", "", 8, "")
                .unwrap()
                .unwrap();
            shared.db.finish_run(run, "success", Some(0)).unwrap();
            let out = super::super::commands::handle_add(&shared, 42, &format!("/add q{i}"));
            assert!(out.task_key.is_some(), "{}", out.text);
        }
        let cfg = shared.config.snapshot();
        assert_eq!(
            crate::telegram::budget::dashboard_view(&cfg, &shared.db).is_some(),
            cfg.has_bots()
        );
    }
}

/// #675: the end of a run of a task a bot started sends that bot's owner
/// alert (`scheduler::dispatch::run_ended` calls `after_run`).
#[test]
fn the_end_of_a_bot_task_run_checks_its_alerts() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        "[telegram.assistant]\nenabled = true\n\n[[telegram.bot]]\nname = \"delta-run\"\ntelegram_chats = [7]\ndaily_tokens = 100\n",
    );
    let out = super::super::commands::handle_add(&shared, 7, "/add what is 2+2?");
    let key = out.task_key.unwrap_or_else(|| panic!("{}", out.text));
    let run = shared.db.start_run(&key, "claude", "").unwrap();
    shared
        .db
        .insert_usage(run, None, "claude", 90, 0, 0, 0, None, None, "{}")
        .unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    crate::telegram::budget::after_run(&shared, &key);
    let sent: Vec<String> = crate::util::lock_or_recover(&crate::telegram::budget::SENT)
        .iter()
        .filter(|t| t.starts_with("delta-run "))
        .cloned()
        .collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].contains("90% of its daily budget of 100 tokens"),
        "{}",
        sent[0]
    );
}
