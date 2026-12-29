use super::*;
use crate::app::Shared;
use client::{draft_due, draft_payload, send_message_mode};
use commands::update_thread_id;
use std::sync::Arc;

mod automations;
mod bot_mail;
mod escalation;
mod hub_bot;
mod hub_forward;
mod items;
mod roster;
mod roster_automations;
mod roster_items;
mod skills;
mod suggestions;

#[test]
fn human_reset_date_uses_the_offset_local_date() {
    assert_eq!(
        human_reset_date("2026-10-05T23:30:00-04:00").as_deref(),
        Some("5 Oct")
    );
}

fn harness_shared() -> Arc<Shared> {
    harness_shared_with("")
}

fn harness_shared_with(extra: &str) -> Arc<Shared> {
    // A test that panicked earlier on this thread may have left questions.
    items_cmds::ASKED.take();
    let dir = tempfile::tempdir().unwrap();
    let dbp = dir.path().join("s.db");
    let cfg = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[github]
poll_interval = "60s"
[telegram]
enabled = true
bot_token_env = "ATR_TEST_TG_TOKEN"
allowed_chat_ids = [42]
prefix = "atr:"
notify_interval = "1s"
daily_summary = ""
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
        db = dbp.display(),
        root = dir.path().display(),
        extra = extra.replace("{root}", &dir.path().display().to_string()),
    );
    std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let path = dir.path().join("c.toml");
    std::fs::write(&path, &cfg).unwrap();
    let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
    let parsed = crate::config::Config::from_raw(raw).unwrap();
    let shared = Shared::from_config(path, parsed).unwrap();
    // leak tempdir
    std::mem::forget(dir);
    shared
}

#[test]
fn ignores_unknown_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd =
        json!({"message":{"chat":{"id":99,"type":"private"},"from":{"id":99},"text":"/status"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out.is_empty());
}

#[test]
fn repos_lists_watch_targets() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let repo = shared.config.read().effective_repos()[0].clone();
    let expected = repo_bullet(
        &repo.name,
        nonempty(&repo.github),
        nonempty(&repo.label),
        repo.enabled,
    );
    let upd =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/repos"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert_eq!(out.len(), 1);
    assert!(out[0].text.starts_with("Repos\n"), "{}", out[0].text);
    assert!(out[0].text.contains(&expected), "{}", out[0].text);
    assert!(
        out[0].text.contains(" — on") || out[0].text.contains(" — off"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("enabled"), "{}", out[0].text);
    assert!(!out[0].text.contains('\t'), "{}", out[0].text);
    assert!(
        is_driveable_command("/repos"),
        "/repos must be assistant-driveable"
    );
}

#[test]
fn providers_list_is_readable_on_phone() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/providers"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.starts_with("Providers\n"), "{}", out[0].text);
    assert!(
        out[0].text.contains("• claude · claude · on"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("kind="), "{}", out[0].text);
    assert!(!out[0].text.contains("enabled="), "{}", out[0].text);
    assert!(!out[0].text.contains("en="), "{}", out[0].text);
    // #500: the chat assistant's order, here the default.
    assert!(
        out[0]
            .text
            .contains("\nChat: first available (grok first)\n"),
        "{}",
        out[0].text
    );

    shared.db.set_enabled_override("claude", false).unwrap();
    let out = handle_update(&shared, &upd).unwrap();
    assert!(
        out[0].text.contains("• claude · claude · off (config on)"),
        "{}",
        out[0].text
    );
}

#[test]
fn providers_list_shows_the_chat_assistant_order() {
    let shared = harness_shared();
    shared.config.write().telegram.assistant.providers =
        vec!["grok".into(), "agy".into(), "spark".into()];
    let text = format::format_providers(&shared.config, &shared.db);
    assert!(text.ends_with("Chat: grok > agy > spark\n"), "{text}");
    let mut cfg = shared.config.snapshot();
    cfg.telegram.assistant.providers.clear();
    cfg.telegram.assistant.provider = "claude".into();
    assert_eq!(chat_providers_line(&cfg), "Chat: claude");
}

#[test]
fn tasks_and_task_are_readable_on_phone() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let empty =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/tasks"}});
    let out = handle_update(&shared, &empty).unwrap();
    assert!(out[0].text.contains("Tasks · 24 hours"), "{}", out[0].text);
    assert!(out[0].text.contains("UTC"), "{}", out[0].text);
    assert!(out[0].text.contains("(none)"), "{}", out[0].text);

    shared.db.upsert_task("acme-1", "/repo", None).unwrap();
    shared.db.set_status("acme-1", "waiting").unwrap();
    shared
        .db
        .set_provider_session("acme-1", Some("claude"), None)
        .unwrap();
    shared.db.set_task_title("acme-1", "fix login").unwrap();
    shared.db.upsert_task("acme-1-a", "/repo", None).unwrap();
    shared.db.set_parent_key("acme-1-a", "acme-1").unwrap();
    shared.db.set_status("acme-1-a", "queued").unwrap();
    let run = shared.db.start_run("acme-1", "claude", "m").unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();

    let list =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/tasks"}});
    let out = handle_update(&shared, &list).unwrap();
    assert!(
        out[0].text.contains("<code>acme-1</code>"),
        "{}",
        out[0].text
    );
    assert!(out[0].text.contains("idle"), "{}", out[0].text);
    assert!(out[0].text.contains("claude"), "{}", out[0].text);
    assert!(!out[0].text.contains('\t'), "{}", out[0].text);
    assert!(!out[0].text.contains("repo="), "{}", out[0].text);

    let missing =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/task"}});
    let out = handle_update(&shared, &missing).unwrap();
    assert_eq!(out[0].text, "usage: /task <key>");

    let one = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/task acme-1"}});
    let out = handle_update(&shared, &one).unwrap();
    assert!(
        out[0].text.contains("<code>acme-1</code> — idle"),
        "{}",
        out[0].text
    );
    assert!(out[0].text.contains("fix login"), "{}", out[0].text);
    assert!(out[0].text.contains("Children"), "{}", out[0].text);
    assert!(
        out[0].text.contains("<code>acme-1-a</code> — queued"),
        "{}",
        out[0].text
    );
    assert!(out[0].text.contains("Last run success"), "{}", out[0].text);
    assert!(!out[0].text.contains("status="), "{}", out[0].text);
    assert!(!out[0].text.contains("parent="), "{}", out[0].text);
    assert!(!out[0].text.contains("shadow="), "{}", out[0].text);
}

#[test]
fn shadow_report_is_readable_on_phone() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let empty =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/shadow"}});
    let out = handle_update(&shared, &empty).unwrap();
    assert!(out[0].text.starts_with("Shadow · UTC"), "{}", out[0].text);
    assert!(
        out[0].text.contains("• claude — not reported"),
        "{}",
        out[0].text
    );
    assert!(out[0].text.contains("(no runs)"), "{}", out[0].text);
    assert!(!out[0].text.contains("timezone "), "{}", out[0].text);

    shared
        .db
        .insert_shadow_result(&crate::db::ShadowResult {
            task_key: "acme-s".into(),
            run_id: None,
            provider: "claude".into(),
            outcome: "success".into(),
            duration_ms: 1200,
            input: 100,
            output: 50,
            cache_read: 800,
            cache_write: 20,
            cost_usd: 0.0123,
            cache_hit: Some(0.89),
            tests: "ok\nextra".into(),
            diff: String::new(),
            diffstat: "2 files".into(),
            verify: "pass".into(),
            recorded: crate::db::now_rfc3339(),
        })
        .unwrap();
    let out = handle_update(&shared, &empty).unwrap();
    assert!(
        out[0].text.contains("• acme-s · claude — success"),
        "{}",
        out[0].text
    );
    assert!(out[0].text.contains("in 100"), "{}", out[0].text);
    assert!(out[0].text.contains("cache 800"), "{}", out[0].text);
    assert!(out[0].text.contains("hit 89%"), "{}", out[0].text);
    assert!(out[0].text.contains("$0.0123"), "{}", out[0].text);
    assert!(out[0].text.contains("2 files"), "{}", out[0].text);
    assert!(out[0].text.contains("verify pass"), "{}", out[0].text);
    assert!(out[0].text.contains("tests ok"), "{}", out[0].text);
    assert!(out[0].text.contains("Totals · 1 runs"), "{}", out[0].text);
    assert!(!out[0].text.contains('\t'), "{}", out[0].text);
}

#[test]
fn status_from_allowed_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert_eq!(out.len(), 1);
    assert!(out[0].text.contains("atr ·"), "{}", out[0].text);
    assert!(out[0].text.contains("intake on"), "{}", out[0].text);
    assert!(
        out[0].text.contains("usage not reported"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("en="), "{}", out[0].text);
    assert!(!out[0].text.contains("tok-secret"));
}

#[test]
fn status_filters_match_cli_group_flags() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.db.upsert_task("bad-1", "/repo", None).unwrap();
    shared.db.set_status("bad-1", "failed").unwrap();
    shared.db.upsert_task("idle-1", "/repo", None).unwrap();
    shared.db.set_status("idle-1", "waiting").unwrap();
    shared.db.upsert_task("hold-1", "/repo", None).unwrap();
    shared.db.set_status("hold-1", "held").unwrap();

    let done = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status done"}});
    let out = handle_update(&shared, &done).unwrap();
    assert_eq!(out.len(), 1);
    assert!(out[0].text.contains("Done ("), "{}", out[0].text);
    assert!(
        out[0].text.contains("<code>idle-1</code>"),
        "{}",
        out[0].text
    );
    assert!(out[0].text.contains("idle"), "{}", out[0].text);
    assert!(!out[0].text.contains("Failing ("), "{}", out[0].text);
    assert!(!out[0].text.contains("Waiting ("), "{}", out[0].text);

    let failed = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status failed"}});
    let out = handle_update(&shared, &failed).unwrap();
    assert!(out[0].text.contains("Failing ("), "{}", out[0].text);
    assert!(
        out[0].text.contains("<code>bad-1</code>"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("Done ("), "{}", out[0].text);

    let waiting = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status waiting"}});
    let out = handle_update(&shared, &waiting).unwrap();
    assert!(out[0].text.contains("Waiting ("), "{}", out[0].text);
    assert!(
        out[0].text.contains("<code>hold-1</code>"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("Done ("), "{}", out[0].text);

    let idle = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status idle"}});
    let out = handle_update(&shared, &idle).unwrap();
    assert!(out[0].text.contains("Done ("), "{}", out[0].text);
    assert!(
        out[0].text.contains("<code>idle-1</code>"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("Waiting ("), "{}", out[0].text);

    let running = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status running"}});
    let out = handle_update(&shared, &running).unwrap();
    assert!(out[0].text.contains("Running ("), "{}", out[0].text);
    assert!(!out[0].text.contains("Done ("), "{}", out[0].text);

    let all = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status all"}});
    let out = handle_update(&shared, &all).unwrap();
    assert!(out[0].text.contains("Failing ("), "{}", out[0].text);
    assert!(out[0].text.contains("Waiting ("), "{}", out[0].text);
    assert!(out[0].text.contains("Done ("), "{}", out[0].text);
}

#[test]
fn parse_status_args_treats_group_names_not_as_repo() {
    let done = parse_status_args(&["done"]);
    assert!(done.full);
    assert_eq!(done.filter, status::GroupFilter::from_name("done").unwrap());
    assert!(done.repo.is_none());
    let idle = parse_status_args(&["idle"]);
    assert!(idle.full);
    assert_eq!(idle.filter, status::GroupFilter::from_name("idle").unwrap());
    assert_eq!(idle.filter, status::GroupFilter::from_name("done").unwrap());
    let repo = parse_status_args(&["app-team"]);
    assert!(repo.full);
    assert_eq!(repo.repo.as_deref(), Some("app-team"));
    assert!(repo.scope == crate::telegram::format::TgStatusScope::recent());
    // #403: every fixed window is a window, not a repo name.
    let week = parse_status_args(&["7d", "app"]);
    assert!(
        week.scope == crate::telegram::format::TgStatusScope::Window(crate::period::Choice::Days7)
    );
    assert_eq!(week.repo.as_deref(), Some("app"));
    let both = parse_status_args(&["failed", "app-team"]);
    assert!(both.full);
    assert!(both.filter.failing && !both.filter.done);
    assert_eq!(both.repo.as_deref(), Some("app-team"));
}

#[test]
fn format_status_is_readable_on_phone() {
    let v = json!({
        "repos": [
            {"name": "scratch", "enabled": true, "github": "", "label": ""},
            {
                "name": "app-team",
                "enabled": true,
                "github": "OtherOrg/app-repo",
                "label": "for:annie"
            },
        ],
        "providers": [
            {
                "name": "claude",
                "enabled": true,
                "inflight": 0,
                "max_parallel": 2,
                "cooling": false,
                "skip_new": false,
                "quota_reset": "2026-10-15 07:00 Europe/Vilnius",
                "usage": "session 1.0% used; weekly 3.0% used"
            },
            {
                "name": "grok",
                "enabled": true,
                "inflight": 0,
                "max_parallel": 2,
                "cooling": false,
                "skip_new": false,
                "quota_reset": "2026-10-16 00:00 Europe/Vilnius",
                "usage": "weekly 0.0% used; extra credits $140.32"
            },
            {
                "name": "cursor",
                "enabled": true,
                "inflight": 0,
                "max_parallel": 2,
                "cooling": false,
                "skip_new": false,
                "quota_reset": "-",
                "usage": "usage: not reported"
            },
            {
                "name": "kimi",
                "enabled": false,
                "inflight": 1,
                "max_parallel": 2,
                "cooling": true,
                "skip_new": true,
                "quota_reset": "2026-10-15T12:34:56Z",
                "usage": "weekly 1.0% used, resets Oct 16 07:36 UTC; extra credits $1.00"
            }
        ],
        "cache": {
            "headline_hit": 0.83,
            "first_run_hit": 0.85,
            "resume_hit": 0.60,
            "short_hit": 0.47
        }
    });
    let q = parse_status_args(&[]);
    let text = format_status_body(&v, false, &q, true);
    assert!(text.contains("24 hours (UTC)"), "{text}");
    assert!(text.contains("intake on"), "{text}");
    assert!(!text.contains("Repos"), "{text}");
    assert!(!text.contains("headline 83%"), "{text}");
    assert!(text.contains("claude"), "{text}");
    assert!(text.contains("session 1% · week 3%"), "{text}");
    assert!(text.contains("resets 15 Oct"), "{text}");
    let claude_line = text.lines().find(|l| l.contains("claude")).unwrap();
    assert_eq!(
        claude_line.matches("resets").count(),
        1,
        "reset date once: {claude_line}"
    );
    assert!(text.contains("week 0% · extra $140.32"), "{text}");
    assert!(text.contains("usage not reported"), "{text}");
    assert!(text.contains("cooling"), "{text}");
    assert!(text.contains("week 1% · extra $1.00"), "{text}");
    assert!(!text.contains("en="), "{text}");
    assert!(!text.contains("in="), "{text}");
    assert!(!text.contains("cool="), "{text}");
    assert!(!text.contains("skip="), "{text}");
    assert!(!text.contains("usage:"), "{text}");
    assert!(!text.contains("2026-10-15T"), "{text}");
    assert!(text.len() < MAX_TEXT, "{}", text.len());
    let claude = text.lines().find(|l| l.contains("claude")).unwrap();
    assert!(!claude.contains("cooling"), "{claude}");
    assert!(!claude.contains("skipping"), "{claude}");
}

#[test]
fn format_status_groups_mixed_tasks_on_phone() {
    let shared = harness_shared();
    shared.db.upsert_task("bad-1", "/repo", None).unwrap();
    shared.db.set_status("bad-1", "failed").unwrap();
    shared
        .db
        .set_task_result("bad-1", "compile error\nstack", "", None)
        .unwrap();
    shared.db.upsert_task("live-1", "/repo", None).unwrap();
    shared.db.set_status("live-1", "running").unwrap();
    let run = shared.db.start_run("live-1", "claude", "opus").unwrap();
    shared
        .db
        .insert_event(run, "tool", r#"{"tool":"Read","text":"src/lib.rs"}"#)
        .unwrap();
    shared.db.upsert_task("hold-1", "/repo", None).unwrap();
    shared.db.set_status("hold-1", "held").unwrap();
    shared
        .db
        .set_hold("hold-1", "after x failed", false)
        .unwrap();
    shared.db.upsert_task("queue-1", "/repo", None).unwrap();
    shared
        .db
        .set_retry("queue-1", 1, Some("2026-11-09T16:02:00Z"), "rate limit")
        .unwrap();
    shared.db.upsert_task("idle-1", "/repo", None).unwrap();
    shared.db.set_status("idle-1", "waiting").unwrap();
    shared.db.upsert_task("done-1", "/repo", None).unwrap();
    shared.db.set_status("done-1", "done").unwrap();

    let v = shared.status_json();
    assert!(v.get("groups").is_some(), "{v}");
    let q = parse_status_args(&["all"]);
    let text = format_status_body(&v, false, &q, false);
    let fail = text.find("Failing (").expect(&text);
    let run = text.find("Running (").expect(&text);
    let wait = text.find("Waiting (").expect(&text);
    let done = text.find("Done (").expect(&text);
    assert!(fail < run && run < wait && wait < done, "{text}");
    assert!(text.contains("• bad-1 — failed"), "{text}");
    assert!(text.contains("• live-1 —"), "{text}");
    assert!(text.contains("• hold-1 — held"), "{text}");
    assert!(text.contains("• idle-1 — idle"), "{text}");
    let idle = text.find("• idle-1").unwrap();
    assert!(
        idle > done,
        "stored waiting must be under Done, not Waiting:\n{text}"
    );
    assert!(!text.contains("Tasks held="), "{text}");
    assert!(text.len() < MAX_TEXT, "{}", text.len());
}

#[test]
fn cancel_needs_confirm_then_runs() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.db.upsert_task("acme-1", "/repo", None).unwrap();
    shared.db.set_status("acme-1", "waiting").unwrap();
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/cancel acme-1"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("Cancel"));
    let data = out[0].markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let cb = json!({"callback_query":{"from":{"id":42},"data":data,"message":{"chat":{"id":42,"type":"private"}}}});
    let out = handle_update(&shared, &cb).unwrap();
    assert!(out[0].text.contains("cancelled"));
    assert_eq!(
        shared.db.get_task("acme-1").unwrap().unwrap().status,
        "failed"
    );
}

#[test]
fn cancel_button_only_for_own_assistant_task() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let key = assistant_task_key(42);
    shared.db.upsert_task(&key, "/repo", None).unwrap();
    shared.db.set_status(&key, "waiting").unwrap();
    let other = json!({"callback_query":{"from":{"id":42},"data":"cx:tg7","message":{"chat":{"id":42,"type":"private"}}}});
    assert!(handle_update(&shared, &other).unwrap()[0]
        .text
        .contains("not for this chat"));
    let stranger = json!({"callback_query":{"from":{"id":99},"data":format!("cx:{key}"),"message":{"chat":{"id":99,"type":"private"}}}});
    assert!(handle_update(&shared, &stranger).unwrap().is_empty());
    let mine = json!({"callback_query":{"from":{"id":42},"data":format!("cx:{key}"),"message":{"chat":{"id":42,"type":"private"}}}});
    assert!(handle_update(&shared, &mine).unwrap()[0]
        .text
        .contains("cancelled"));
    let m = cancel_markup(&key);
    assert_eq!(
        m["inline_keyboard"][0][0]["callback_data"],
        format!("cx:{key}")
    );
    assert!(format!("cx:{key}").len() <= 64);
}

#[test]
fn doctor_and_tokens_commands_never_leak_values() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let out = handle_update(
        &shared,
        &json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/tokens"}}),
    )
    .unwrap();
    assert!(out[0].text.contains("GitHub tokens"), "{}", out[0].text);
    assert!(!out[0].text.contains("tok-secret"));
    let out = handle_update(
        &shared,
        &json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/doctor"}}),
    )
    .unwrap();
    assert!(out[0].text.starts_with("doctor:"), "{}", out[0].text);
    assert!(!out[0].text.contains("tok-secret"));
    let cb = json!({"callback_query":{"from":{"id":42},"data":"doctor","message":{"chat":{"id":42,"type":"private"}}}});
    assert!(handle_update(&shared, &cb).unwrap()[0]
        .text
        .starts_with("doctor:"));
}

#[test]
fn doctor_problems_text_only_bad_lines() {
    use crate::doctor::{Check, Report, Status};
    let mk = |n: &str, s: Status| Check {
        name: n.into(),
        status: s,
        detail: "d".into(),
        hint: Some("h".into()),
    };
    let r = Report {
        checks: vec![
            mk("a", Status::Ok),
            mk("b", Status::Warn),
            mk("c", Status::Fail),
        ],
        problems: 2,
    };
    let t = doctor_problems_text(&r);
    assert!(
        t.contains("warn b") && t.contains("FAIL c") && !t.contains(" a "),
        "{t}"
    );
    let ok = Report {
        checks: vec![mk("a", Status::Ok)],
        problems: 0,
    };
    assert!(doctor_problems_text(&ok).contains("all 1 checks ok"));
}

#[test]
fn bot_commands_menu_equals_the_command_table() {
    // One command table (#400): the `/` menu is exactly the table.
    let p = bot_commands_payload(command_table::Shown::default());
    let cmds = p["commands"].as_array().unwrap();
    let names: Vec<&str> = cmds
        .iter()
        .map(|c| c["command"].as_str().unwrap())
        .collect();
    let table: Vec<&str> = command_table::TABLE
        .iter()
        .filter(|c| {
            c.group != command_table::Group::Agent
                && c.group != command_table::Group::Items
                && c.group != command_table::Group::Automations
                && c.group != command_table::Group::Skills
                && c.group != command_table::Group::Suggestions
        })
        .map(|c| c.name)
        .collect();
    assert_eq!(names, table);
    for c in [
        "dashboard",
        "status",
        "usage",
        "diag",
        "tasks",
        "pause",
        "resume",
        "retry",
        "cancel",
        "new",
        "help",
    ] {
        assert!(names.contains(&c), "{c}");
    }
    for c in cmds {
        let d = c["description"].as_str().unwrap();
        assert!(!d.is_empty() && d.chars().count() <= 38, "{d}");
    }
    assert!(!names.iter().any(|c| *c == "sh" || *c == "shell"));
    assert!(!is_driveable_command("/sh"));
    assert!(is_driveable_command("/dashboard") && is_driveable_command("/ui"));
    let help = commands_text(command_table::Shown::default());
    assert!(!help.contains("/sh "));
    assert!(help.contains("/doctor") && help.contains("/tokens"));
    assert!(help.contains("/status [done|failed|running|waiting|idle|all]"));
    // With the agent on the menu adds exactly the agent commands; with
    // items and automations on too, every command.
    let mut cfg = TelegramConfig::default();
    cfg.agent.enabled = true;
    let items = command_table::TABLE
        .iter()
        .filter(|c| {
            matches!(
                c.group,
                command_table::Group::Items
                    | command_table::Group::Automations
                    | command_table::Group::Skills
                    | command_table::Group::Suggestions
            )
        })
        .count();
    let on = agent_commands_payload(&cfg);
    assert_eq!(
        on["commands"].as_array().unwrap().len(),
        command_table::TABLE.len() - items
    );
    cfg.items.enabled = true;
    cfg.automations.enabled = true;
    cfg.skills.enabled = true;
    cfg.suggestions.enabled = true;
    let all = agent_commands_payload(&cfg);
    assert_eq!(
        all["commands"].as_array().unwrap().len(),
        command_table::TABLE.len()
    );
    assert_eq!(agent_commands_payload(&TelegramConfig::default()), p);
    // Every command the short /help card names exists in the table.
    let card = commands::help_card(&harness_shared(), 42, false, None).text;
    for word in card.split(|c: char| c.is_whitespace() || c == '|' || c == '·') {
        if let Some(cmd) = word.strip_prefix('/') {
            let cmd = cmd.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
            if !cmd.is_empty() && cmd.chars().all(|c| c.is_ascii_lowercase()) {
                assert!(
                    command_table::lookup(cmd).is_some(),
                    "/help card names /{cmd}"
                );
            }
        }
    }
    assert_eq!(
        doctor_markup()["inline_keyboard"][0][0]["callback_data"],
        "doctor"
    );
}

#[test]
fn sanitize_full_does_not_truncate() {
    let long = "x".repeat(MAX_TEXT * 3);
    assert_eq!(sanitize_full(&long, &[]).len(), long.len());
    assert!(sanitize(&long, &[]).len() <= MAX_TEXT + 20);
}

#[test]
fn sanitize_strips_token_and_prompts() {
    let s = sanitize(
        "token tok-secret ----- atr variable ----- hello",
        &["tok-secret"],
    );
    assert!(!s.contains("tok-secret"));
    assert!(!s.contains("atr variable"));
}

#[test]
fn sanitize_full_redacts_common_token_shapes() {
    let s = sanitize_full(
        "bot 123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawA \
         sk-abcdefghijklmnopqrstuvwxyz012345 \
         TOKEN=supersecretvalue Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
        &[],
    );
    assert!(!s.contains("AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsawA"), "{s}");
    assert!(!s.contains("sk-abcdefgh"), "{s}");
    assert!(!s.contains("supersecretvalue"), "{s}");
    assert!(!s.contains("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9"), "{s}");
    assert_eq!(
        sanitize_full("listen=127.0.0.1:9 task_key=acme-1", &[]),
        "listen=127.0.0.1:9 task_key=acme-1"
    );
}

#[test]
fn sanitize_truncates() {
    let s = sanitize(&"x".repeat(5000), &[]);
    assert!(s.len() <= MAX_TEXT + 5);
    assert!(s.contains("truncated"));
}

#[test]
fn enable_needs_confirm() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/enable claude"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("Enable claude"));
    assert!(out[0].markup.is_some());
    let data = out[0].markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let cb = json!({"callback_query":{"from":{"id":42},"data":data,"message":{"chat":{"id":42,"type":"private"}}}});
    let out = handle_update(&shared, &cb).unwrap();
    assert!(out[0].text.contains("enabled claude"));
    assert_eq!(shared.db.enabled_override("claude").unwrap(), Some(true));
}

#[test]
fn daily_summary_has_no_secrets() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let text = daily_summary_text(&shared.config, &shared.db);
    assert!(text.contains("daily"));
    assert!(!text.contains("tok-secret"));
    assert!(!text.contains("ATR_TEST_TG_TOKEN"));
}

#[test]
fn usage_today_uses_timezone() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/usage today"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("Usage"), "{}", out[0].text);
    assert!(out[0].text.contains("UTC"));
    assert!(out[0].text.contains("last 24 hours"), "{}", out[0].text);
    assert!(!out[0].text.contains("in="), "{}", out[0].text);
}

#[test]
fn usage_month_includes_savings() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.db.upsert_task("acme-u", "/repo", None).unwrap();
    let run = shared.db.start_run("acme-u", "claude", "m").unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    shared
        .db
        .insert_usage(
            run,
            None,
            "claude",
            100,
            50,
            800,
            20,
            Some(2.05),
            Some("est"),
            "{}",
        )
        .unwrap();
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/usage month"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(
        out[0].text.contains("Usage · last 30 days"),
        "{}",
        out[0].text
    );
    assert!(out[0].text.contains("UTC"), "{}", out[0].text);
    assert!(out[0].text.contains("• claude"), "{}", out[0].text);
    // #403: "in" is everything read (100 + 800 + 20), as on the hub dashboard.
    assert!(
        out[0].text.contains("920 in · 87% cached"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("cached="), "{}", out[0].text);
    assert!(!out[0].text.contains("saved=800"), "{}", out[0].text);
    assert!(out[0].text.contains("Total"), "{}", out[0].text);
    assert!(out[0].text.contains("Cache"), "{}", out[0].text);
    assert!(out[0].text.contains("saved $"), "{}", out[0].text);
}

fn confirm_and_apply(shared: &Shared, text: &str) -> String {
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":text}});
    let out = handle_update(shared, &upd).unwrap();
    assert_eq!(out.len(), 1, "{text}: {out:?}");
    let data = out[0].markup.as_ref().expect(text)["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let prompt = out[0].text.clone();
    let cb = json!({"callback_query":{"from":{"id":42},"data":data,"message":{"chat":{"id":42,"type":"private"}}}});
    let out = handle_update(shared, &cb).unwrap();
    format!("{prompt}\n---\n{}", out[0].text)
}

#[test]
fn config_get_set_and_secrets() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/config get listen"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("127.0.0.1:0"), "{}", out[0].text);

    let unknown = json!({"message":{"chat":{"id":99,"type":"private"},"from":{"id":99},"text":"/config get listen"}});
    assert!(handle_update(&shared, &unknown).unwrap().is_empty());

    let secret = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/config get telegram.bot_token_env"}});
    let out = handle_update(&shared, &secret).unwrap();
    assert!(out[0].text.contains("refused"), "{}", out[0].text);
    assert!(
        !out[0].text.contains("ATR_TEST_TG_TOKEN"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("tok-secret"), "{}", out[0].text);

    let set_secret = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/config set telegram.bot_token_env LEAK"}});
    let out = handle_update(&shared, &set_secret).unwrap();
    assert!(out[0].text.contains("refused"), "{}", out[0].text);
    assert!(out[0].markup.is_none());

    let body = confirm_and_apply(&shared, "/config set listen 127.0.0.1:9");
    assert!(body.contains("127.0.0.1:0"), "{body}");
    assert!(body.contains("127.0.0.1:9"), "{body}");
    assert!(body.contains("set listen"), "{body}");
    assert_eq!(shared.config.read().listen, "127.0.0.1:9");
    assert!(shared.config.path.with_file_name("c.toml.bak").exists());

    let body = confirm_and_apply(&shared, "/config set github.label for:atr");
    assert!(body.contains("github.label"), "{body}");
    assert!(body.contains("for:atr"), "{body}");
    assert_eq!(shared.config.read().github.label, "for:atr");
}

#[test]
fn providers_add_enable_model_via_config() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    crate::opencode_cfg::set_test_path(Some(
        shared.config.path.parent().unwrap().join("opencode.json"),
    ));

    let missing = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/providers add kimi"}});
    let out = handle_update(&shared, &missing).unwrap();
    assert!(out[0].text.contains("<key>"), "{}", out[0].text);
    assert!(out[0].markup.is_none());

    let body = confirm_and_apply(&shared, "/providers add kimi sk-moon-test");
    assert!(body.contains("(none) →"), "{body}");
    assert!(body.contains("kind=opencode"), "{body}");
    assert!(body.contains("preset=kimi"), "{body}");
    assert!(body.contains("added kimi"), "{body}");
    assert!(
        !body.contains("sk-moon-test"),
        "confirm must not echo the key: {body}"
    );
    assert!(shared.config.read().provider("kimi").is_some());
    let cfg_text = std::fs::read_to_string(&shared.config.path).unwrap();
    assert!(!cfg_text.contains("sk-moon-test"), "{cfg_text}");
    let shadow =
        std::fs::read_to_string(shared.config.path.parent().unwrap().join("shadow.env")).unwrap();
    assert!(shadow.contains("MOONSHOT_API_KEY=sk-moon-test"), "{shadow}");
    crate::opencode_cfg::set_test_path(None);

    let body = confirm_and_apply(&shared, "/providers model claude sonnet");
    assert!(
        body.contains("opus") || body.contains("(unset)") || body.contains("→"),
        "{body}"
    );
    assert!(body.contains("sonnet"), "{body}");
    assert_eq!(
        shared.config.read().provider("claude").unwrap().model,
        "sonnet"
    );

    let body = confirm_and_apply(&shared, "/providers disable claude");
    assert!(body.contains("true") || body.contains("false"), "{body}");
    assert!(body.contains("disabled claude"), "{body}");
    assert!(!shared.config.read().provider("claude").unwrap().enabled);
}

#[test]
fn ui_sends_public_url_as_html_link() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().dashboard.public_url = "https://ai.t.ts.net/".into();
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/ui"}});
    let out = handle_update(&shared, &upd).unwrap();
    let t = &out[0].text;
    assert!(t.starts_with(HTML_MARK), "{t}");
    assert!(t.contains(r#"<a href="https://ai.t.ts.net/">"#), "{t}");
    assert!(!t.contains("Local only"), "{t}");
    assert!(commands_text(command_table::Shown::default())
        .contains("/dashboard — Dashboard link (also /ui)"));
    assert!(is_driveable_command("/ui"));
}

#[test]
fn dashboard_and_ui_both_answer_with_the_url_and_a_button() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().dashboard.public_url = "https://dash.example.com/".into();
    for cmd in ["/dashboard", "/ui"] {
        let upd =
            json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":cmd}});
        let out = handle_update(&shared, &upd).unwrap();
        assert!(
            out[0].text.contains("https://dash.example.com/"),
            "{cmd}: {}",
            out[0].text
        );
        let btn = &out[0].markup.as_ref().unwrap()["inline_keyboard"][0][0];
        assert_eq!(btn["url"], "https://dash.example.com/", "{cmd}");
        assert!(btn["text"].as_str().unwrap().contains("Open Dashboard"));
    }
}

/// A `hub.toml` beside the harness config: the host runs a hub service.
fn write_hub_config(shared: &Shared, dashboard: &str) -> std::path::PathBuf {
    let path = shared.config.path.with_file_name("hub.toml");
    let dir = path.parent().unwrap().display().to_string();
    std::fs::write(
        &path,
        format!(
            r#"
listen = "127.0.0.1:47421"
state_db = "{dir}/hub.db"
{dashboard}
[hub]
enabled = true
[[worker]]
name = "here"
status_url = "http://127.0.0.1:47420/status"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#
        ),
    )
    .unwrap();
    path
}

/// #258: on a host that runs a hub service the bot is in the worker, and
/// `/ui` sends the hub's `public_url`, not the worker's.
#[test]
fn ui_sends_the_hub_public_url_on_a_host_with_a_hub_service() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().dashboard.public_url = "https://worker.t.ts.net/".into();
    // No hub.toml yet: this process's own key, as before.
    let out = handle_update(&shared, &tg_msg("/ui")).unwrap();
    assert!(out[0].text.contains("https://worker.t.ts.net/"));

    write_hub_config(
        &shared,
        "[dashboard]\npublic_url = \"https://hub.t.ts.net:8443/\"",
    );
    let out = handle_update(&shared, &tg_msg("/ui")).unwrap();
    let t = &out[0].text;
    assert!(
        t.contains(r#"<a href="https://hub.t.ts.net:8443/">"#),
        "{t}"
    );
    assert!(!t.contains("worker.t.ts.net"), "{t}");
    assert!(!t.contains("Local only"), "{t}");
    let kb = out[0].markup.as_ref().unwrap().to_string();
    assert!(
        kb.contains("Open Dashboard") && kb.contains("https://hub.t.ts.net:8443/"),
        "{kb}"
    );
    // The `/help` button is the same link.
    let help = handle_update(&shared, &tg_msg("/help")).unwrap();
    let kb = help[0].markup.as_ref().unwrap().to_string();
    assert!(kb.contains("https://hub.t.ts.net:8443/"), "{kb}");
    assert!(!kb.contains("worker.t.ts.net"), "{kb}");

    // A hub.toml without the key: the worker's own key still works.
    write_hub_config(&shared, "");
    let out = handle_update(&shared, &tg_msg("/ui")).unwrap();
    assert!(out[0].text.contains("https://worker.t.ts.net/"));
}

#[test]
fn ui_reply_escapes_and_flags_local() {
    let t = ui_reply("https://x/?a=1&b=\"2\"", false, false);
    assert!(t.contains("a=1&amp;b=&quot;2&quot;"), "{t}");
    assert!(!t.contains("Local only"), "{t}");
    let t = ui_reply("http://127.0.0.1:7420/", true, false);
    assert!(
        t.ends_with("Local only. Set [dashboard] public_url or use Tailscale Serve."),
        "{t}"
    );
    let t = ui_reply("http://127.0.0.1:7421/", true, true);
    assert!(t.contains("public_url in hub.toml"), "{t}");
    assert!(ui_markup("http://127.0.0.1:7421/", true).is_none());
    assert!(ui_markup("http://x.ts.net/", false).is_none());
    assert!(ui_markup("https://x.ts.net/", false).is_some());
}

#[test]
fn help_lists_commands() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/help"}});
    let out = handle_update(&shared, &upd).unwrap();
    let t = &out[0].text;
    assert!(t.starts_with(HTML_MARK), "{t}");
    for pillar in ["Chat", "Code &amp; Test", "Ops"] {
        assert!(t.contains(pillar), "{t}");
    }
    assert!(t.contains("/hosts"), "{t}");
    let kb = out[0].markup.as_ref().unwrap().to_string();
    assert!(kb.contains("hp:admin"), "{kb}");
    // Admin button edits in place into the full reference.
    let cb = json!({"callback_query":{"from":{"id":42},"data":"hp:admin","message":{"message_id":7,"chat":{"id":42,"type":"private"}}}});
    let admin = handle_update(&shared, &cb).unwrap();
    assert_eq!(admin[0].edit_message_id, Some(7));
    assert!(admin[0].text.contains("Watch\n"), "{}", admin[0].text);
    assert!(admin[0].text.contains("Control\n"), "{}", admin[0].text);
    assert!(
        admin[0]
            .text
            .contains("/config get|set &lt;key&gt; [value]"),
        "{}",
        admin[0].text
    );
    assert!(
        !admin[0].text.contains("providers: add"),
        "{}",
        admin[0].text
    );
    // The full reference is generated from the command table (#400): every
    // command is in it, and it still fits one Telegram message.
    for c in command_table::TABLE.iter().filter(|c| {
        c.group != command_table::Group::Agent
            && c.group != command_table::Group::Items
            && c.group != command_table::Group::Automations
            && c.group != command_table::Group::Skills
            && c.group != command_table::Group::Suggestions
    }) {
        assert!(
            admin[0].text.contains(&format!("• /{}", c.name)),
            "{}",
            c.name
        );
    }
    assert!(
        admin[0].text.chars().count() < 4000,
        "{}",
        admin[0].text.len()
    );
}

fn add_and_confirm(shared: &Shared, text: &str) -> String {
    confirm_and_apply(shared, text)
}

#[test]
fn add_command_queues_answer_only_task() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/add what is 2+2?"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("Queue this task?"), "{}", out[0].text);
    assert!(out[0].text.contains("answer-only"), "{}", out[0].text);
    assert!(out[0].markup.is_some());
    assert!(shared.db.list_tasks().unwrap().is_empty());
    let body = add_and_confirm(&shared, "/add what is 2+2?");
    assert!(body.contains("queued"), "{body}");
    let tasks = shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].issue, None);
    assert_eq!(tasks[0].workspace_kind, "none");
    assert_eq!(tasks[0].source_kind, "telegram");
    assert!(body.contains("answer-only"), "{body}");
}

#[test]
fn add_repo_name_queues_git_task() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
[[repo]]
name = "demo"
path = "{root}"
github = "o/demo"
enabled = true
[[repo]]
name = "off"
path = "{root}"
github = "o/off"
enabled = false
"#,
    );
    let root = shared.config.read().repo_by_name("demo").unwrap().path;
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/add demo fix the login"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("Queue this task?"), "{}", out[0].text);
    assert!(out[0].text.contains("repo demo"), "{}", out[0].text);
    assert!(shared.db.list_tasks().unwrap().is_empty());
    let body = add_and_confirm(&shared, "/add demo fix the login");
    assert!(body.contains("queued"), "{body}");
    assert!(body.contains("repo demo"), "{body}");
    let tasks = shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].workspace_kind, "git");
    assert_eq!(tasks[0].source_kind, "telegram");
    assert_eq!(tasks[0].repo.as_deref(), Some(root.to_str().unwrap()));
    assert!(tasks[0].provider_hint.is_empty());
    assert!(tasks[0].model_override.is_empty());
    assert!(!body.contains("answer-only"), "{body}");
}

#[test]
fn add_unknown_first_word_stays_answer_only() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
[[repo]]
name = "demo"
path = "{root}"
github = "o/demo"
"#,
    );
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/add what is 2+2?"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("answer-only"), "{}", out[0].text);
    assert!(shared.db.list_tasks().unwrap().is_empty());
    let _ = add_and_confirm(&shared, "/add what is 2+2?");
    let tasks = shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].workspace_kind, "none");
    assert!(tasks[0].repo.as_deref().unwrap_or("").is_empty());
}

#[test]
fn add_disabled_repo_is_rejected() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
[[repo]]
name = "off"
path = "{root}"
github = "o/off"
enabled = false
"#,
    );
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/add off do something"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("disabled"), "{}", out[0].text);
    assert!(shared.db.list_tasks().unwrap().is_empty());
}

#[test]
fn parse_add_flags_host_and_rejects_bad_values() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
host_dir = "{root}/ops"
[[repo]]
name = "demo"
path = "{root}"
github = "o/demo"
enabled = true
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#,
    );
    let cfg = shared.config.snapshot();
    let spec = parse_add_command(
        &cfg,
        "/add host --provider claude --model claude-sonnet-5-5 --agent ops fix login",
    )
    .unwrap();
    assert_eq!(spec.workspace, AddWorkspace::Host);
    assert_eq!(spec.provider.as_deref(), Some("claude"));
    assert_eq!(spec.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(spec.agent.as_deref(), Some("ops"));
    assert_eq!(spec.prompt, "fix login");
    assert!(!spec.check_only);
    let proof = parse_add_command(&cfg, "/add demo --check-only verify the pr").unwrap();
    assert!(proof.check_only);
    assert_eq!(proof.prompt, "verify the pr");
    assert_eq!(proof.workspace, AddWorkspace::Repo("demo".into()));
    let repo = parse_add_command(&cfg, "/add demo --provider grok ship it").unwrap();
    assert_eq!(repo.workspace, AddWorkspace::Repo("demo".into()));
    assert_eq!(repo.provider.as_deref(), Some("grok"));
    let mini_prompt = parse_add_command(&cfg, "/add mhost say hello").unwrap();
    assert_eq!(mini_prompt.workspace, AddWorkspace::None);
    assert_eq!(mini_prompt.prompt, "mhost say hello");
    assert!(parse_add_command(&cfg, "/add --provider nope hi")
        .unwrap_err()
        .contains("unknown provider"));
    assert!(parse_add_command(&cfg, "/add --model claude-sonnet-5-5 hi")
        .unwrap_err()
        .contains("provider"));
    assert!(parse_add_command(&cfg, "/add --provider claude --agent ops hi").is_ok());
    assert!(parse_add_command(&cfg, "/add --provider grok --agent ops hi").is_ok());
    let err = parse_add_command(&cfg, "/add --provider claude --banana x hi").unwrap_err();
    assert!(err.contains("unknown flag"), "{err}");
    let err = parse_add_command(&cfg, "/add --agent ops hi").unwrap_err();
    assert!(err.contains("--agent requires --provider"), "{err}");
    let err = parse_add_command(&cfg, "/add --provider claude --model nope hi").unwrap_err();
    assert!(
        err.to_lowercase().contains("model") || err.contains("nope"),
        "{err}"
    );
}

#[test]
fn parse_add_accepts_unicode_dashes_as_flag_prefix() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
host_dir = "{root}/ops"
[[provider]]
name = "spark"
kind = "opencode"
cli = "/bin/true"
"#,
    );
    let cfg = shared.config.snapshot();
    for raw in [
        "/add host --provider spark say ok",
        "/add host \u{2014}provider spark say ok",
        "/add host \u{2013}provider spark say ok",
        "/add host \u{2014}-provider spark say ok",
        "/add host \u{2013}-provider spark say ok",
    ] {
        let spec = parse_add_command(&cfg, raw).unwrap();
        assert_eq!(spec.workspace, AddWorkspace::Host, "{raw}");
        assert_eq!(spec.provider.as_deref(), Some("spark"), "{raw}");
        assert_eq!(spec.prompt, "say ok", "{raw}");
    }
    let body = parse_add_command(&cfg, "/add host keep \u{2014}provider in prompt").unwrap();
    assert_eq!(body.workspace, AddWorkspace::Host);
    assert!(body.provider.is_none());
    assert_eq!(body.prompt, "keep \u{2014}provider in prompt");
}

#[test]
fn parse_add_mini_selects_repo_when_configured() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
[[repo]]
name = "mhost"
path = "{root}"
github = "o/mhost"
enabled = true
"#,
    );
    let cfg = shared.config.snapshot();
    let spec = parse_add_command(&cfg, "/add mhost ship it").unwrap();
    assert_eq!(spec.workspace, AddWorkspace::Repo("mhost".into()));
    assert_eq!(spec.prompt, "ship it");
}

#[test]
fn add_host_and_provider_pin_queue_after_confirm() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
host_dir = "{root}/ops"
"#,
    );
    shared.config.write().task_key_prefix = "scratch".into();
    let body = add_and_confirm(
        &shared,
        "/add host --provider claude --model claude-sonnet-5-5 --agent ops do the thing",
    );
    assert!(body.contains("queued"), "{body}");
    assert!(body.contains("host"), "{body}");
    assert!(!body.contains("mhost"), "{body}");
    let tasks = shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].workspace_kind, "dir");
    assert!(tasks[0].repo.as_deref().unwrap().ends_with("/ops"));
    assert_eq!(tasks[0].provider_hint, "claude");
    assert_eq!(tasks[0].model_override, "claude-sonnet-5-5");
    assert_eq!(shared.db.task_agent(&tasks[0].key).unwrap(), "ops");
    assert!(
        tasks[0].key.starts_with("host-"),
        "host tasks must not use scratch-: {}",
        tasks[0].key
    );
    assert!(!tasks[0].key.starts_with("scratch-"), "{}", tasks[0].key);
    assert!(shared.config.read().telegram.host_dir.contains("ops"));
    assert!(std::path::Path::new(tasks[0].repo.as_deref().unwrap()).is_dir());
}

#[test]
fn add_host_unicode_dash_uses_host_prefix() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
host_dir = "{root}/ops"
[[provider]]
name = "spark"
kind = "opencode"
cli = "/bin/true"
"#,
    );
    shared.config.write().task_key_prefix = "scratch".into();
    let confirm = handle_update(
        &shared,
        &json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/add host \u{2014}provider spark say ok"}}),
    )
    .unwrap();
    assert!(
        confirm[0].text.contains("workspace: host"),
        "{}",
        confirm[0].text
    );
    assert!(
        confirm[0].text.contains("provider: spark"),
        "{}",
        confirm[0].text
    );
    assert!(confirm[0].text.contains("say ok"), "{}", confirm[0].text);
    let body = add_and_confirm(&shared, "/add host \u{2014}provider spark say ok");
    assert!(body.contains("queued"), "{body}");
    assert!(body.contains("host"), "{body}");
    let tasks = shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].key.starts_with("host-"), "{}", tasks[0].key);
    assert!(
        !tasks[0].key.contains("provider-spark"),
        "flags must not leak into the key: {}",
        tasks[0].key
    );
    assert_eq!(tasks[0].provider_hint, "spark");
    assert_eq!(tasks[0].workspace_kind, "dir");
}

#[test]
fn add_agent_rejected_on_cursor() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
[[provider]]
name = "cursor"
kind = "cursor"
cli = "/bin/true"
"#,
    );
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/add --provider cursor --agent ops hi"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("not supported"), "{}", out[0].text);
    assert!(out[0].markup.is_none());
    assert!(shared.db.list_tasks().unwrap().is_empty());
}

#[test]
fn typed_add_confirm_rejected_from_wrong_user_or_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/add what is 2+2?"}});
    let out = handle_update(&shared, &upd).unwrap();
    let yes = out[0].markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let stranger = json!({"callback_query":{"from":{"id":99},"data":yes,"message":{"chat":{"id":42,"type":"private"}}}});
    assert!(handle_update(&shared, &stranger).unwrap().is_empty());
    assert!(shared.db.list_tasks().unwrap().is_empty());
    let other = json!({"callback_query":{"from":{"id":42},"data":yes,"message":{"chat":{"id":99,"type":"private"}}}});
    assert!(handle_update(&shared, &other).unwrap().is_empty());
    assert!(shared.db.list_tasks().unwrap().is_empty());
    let ok = json!({"callback_query":{"from":{"id":42},"data":yes,"message":{"chat":{"id":42,"type":"private"}}}});
    assert!(handle_update(&shared, &ok).unwrap()[0]
        .text
        .contains("queued"));
    assert_eq!(shared.db.list_tasks().unwrap().len(), 1);
}

#[test]
fn at_provider_routes_one_message_and_assistant_persists() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
[telegram.assistant]
enabled = true
provider = "grok"
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#,
    );
    let show =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/assistant"}});
    let out = handle_update(&shared, &show).unwrap();
    assert!(out[0].text.contains("config default"), "{}", out[0].text);
    let set = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/assistant claude"}});
    let out = handle_update(&shared, &set).unwrap();
    assert!(out[0].text.contains("claude"), "{}", out[0].text);
    let show =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/assistant"}});
    assert!(handle_update(&shared, &show).unwrap()[0]
        .text
        .contains("claude"));
    let bad = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/assistant nope"}});
    assert!(handle_update(&shared, &bad).unwrap()[0]
        .text
        .contains("unknown provider"));

    let at = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"@grok how do I add kimi?"}});
    let out = handle_update(&shared, &at).unwrap();
    assert!(out[0].text.contains("is thinking"), "{}", out[0].text);
    assert!(!out[0].text.contains("grok"), "{}", out[0].text);
    let t = shared.db.get_task("tg42").unwrap().unwrap();
    assert_eq!(t.provider_hint, "grok");
    let pending = shared.db.pending_messages("tg42").unwrap();
    assert!(pending[0].body.contains("kimi"), "{}", pending[0].body);
    assert!(!pending[0].body.contains("@grok"), "{}", pending[0].body);

    let unknown =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"@nope hi"}});
    let out = handle_update(&shared, &unknown).unwrap();
    assert!(
        out[0].text.contains("is thinking"),
        "unknown @handle is chat text, got {}",
        out[0].text
    );
    assert!(!out[0].text.contains("unknown provider"), "{}", out[0].text);
    assert!(is_driveable_command("/assistant"));
    assert!(is_driveable_command("/new"));
}

#[test]
fn lockdown_drops_group_chat_even_when_id_allowed() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd =
        json!({"message":{"chat":{"id":42,"type":"group"},"from":{"id":42},"text":"/status"}});
    assert!(handle_update(&shared, &upd).unwrap().is_empty());
    let super_g =
        json!({"message":{"chat":{"id":42,"type":"supergroup"},"from":{"id":42},"text":"/status"}});
    assert!(handle_update(&shared, &super_g).unwrap().is_empty());
}

#[test]
fn lockdown_drops_private_chat_with_wrong_from() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":99},"text":"/status"}});
    assert!(handle_update(&shared, &upd).unwrap().is_empty());
}

#[test]
fn lockdown_drops_callback_from_non_allowed_user() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let cb = json!({"callback_query":{"from":{"id":99},"data":"doctor","message":{"chat":{"id":42,"type":"private"}}}});
    assert!(handle_update(&shared, &cb).unwrap().is_empty());
}

#[test]
fn lockdown_handles_allowed_private_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/help"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert_eq!(out.len(), 1);
    assert!(out[0].text.contains("atr Telegram"), "{}", out[0].text);
}

#[test]
fn free_text_without_assistant_tips_enable() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"how do I add kimi?"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert_eq!(out[0].text, ASSISTANT_OFF_TIP);
    assert!(out[0].text.contains("Assistant is off"), "{}", out[0].text);
    assert!(
        out[0]
            .text
            .contains("/config set telegram.assistant.enabled true"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("atr Telegram"), "{}", out[0].text);
    assert!(shared.db.get_task("tg42").unwrap().is_none());
}

#[test]
fn free_text_assistant_submits_and_resumes() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().telegram.assistant.enabled = true;
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"how do I add kimi?"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert_eq!(out[0].text, "⏳ atr is thinking…");
    let task = shared.db.get_task("tg42").unwrap().unwrap();
    assert_eq!(task.status, "queued");
    let pending = shared.db.pending_messages("tg42").unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].body.contains("kimi"), "{}", pending[0].body);

    shared.db.set_status("tg42", "running").unwrap();
    let again = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"why did smoke fail?"}});
    let out = handle_update(&shared, &again).unwrap();
    assert!(out[0].text.contains("queued"), "{}", out[0].text);
    assert_eq!(shared.db.pending_messages("tg42").unwrap().len(), 2);
}

#[test]
fn unknown_chat_free_text_ignored() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().telegram.assistant.enabled = true;
    let upd = json!({"message":{"chat":{"id":99,"type":"private"},"from":{"id":99},"text":"how do I add kimi?"}});
    assert!(handle_update(&shared, &upd).unwrap().is_empty());
}

#[test]
fn parse_atr_commands_only_driveable() {
    let text = "Add Kimi with the preset.\nATR: /providers add kimi\natr: /config set listen 127.0.0.1:9\n/status\nrm -rf /\nATR: /shell echo hi\n";
    let cmds = parse_atr_commands(text);
    assert_eq!(
        cmds,
        vec![
            "/providers add kimi".to_string(),
            "/config set listen 127.0.0.1:9".to_string(),
        ]
    );
    assert!(!cmds.iter().any(|c| c == "/status"));
}

#[test]
fn assistant_reply_turns_tables_into_list_lines() {
    let shared = harness_shared();
    shared.db.upsert_task("tg42", "/repo", None).unwrap();
    let run = shared.db.start_run("tg42", "claude", "opus").unwrap();
    let text = "## Providers\n| Provider | Slots |\n|---|---|\n| claude | 0/2 |\n| grok | 1/1 |";
    let ev =
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}});
    shared
        .db
        .insert_event(run, "assistant", &ev.to_string())
        .unwrap();
    let outs = assistant_reply(&shared, "tg42", run, "success");
    assert_eq!(
        outs[0].text,
        "**Providers**\n**Provider — Slots**\n• claude — 0/2\n• grok — 1/1"
    );
    let slack = crate::slack::format::assistant_markdown_to_mrkdwn(&outs[0].text);
    assert_eq!(
        slack,
        "*Providers*\n*Provider — Slots*\n• claude — 0/2\n• grok — 1/1"
    );
}

#[test]
fn assistant_prompt_says_the_chat_has_no_tables() {
    assert!(assistant_stable_suffix().contains("no Markdown tables"));
}

#[test]
fn assistant_reply_confirm_old_to_new() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.db.upsert_task("tg42", "/repo", None).unwrap();
    let run = shared.db.start_run("tg42", "claude", "opus").unwrap();
    shared
        .db
        .insert_event(
            run,
            "assistant",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Set listen.\nATR: /config set listen 127.0.0.1:9"}]}}"#,
        )
        .unwrap();
    let outs = assistant_reply(&shared, "tg42", run, "success");
    assert!(outs[0].text.contains("Set listen"), "{outs:?}");
    assert!(!outs[0].text.contains("ATR:"), "{outs:?}");
    let confirm = outs
        .iter()
        .find(|o| o.markup.is_some())
        .expect("confirm button");
    assert!(confirm.text.contains("127.0.0.1:0"), "{}", confirm.text);
    assert!(confirm.text.contains("127.0.0.1:9"), "{}", confirm.text);
    assert!(
        confirm.text.contains('→') || confirm.text.contains("->"),
        "{}",
        confirm.text
    );
}

fn queued_non_assistant(shared: &Shared) -> Vec<String> {
    shared
        .db
        .list_tasks()
        .unwrap()
        .into_iter()
        .filter(|t| !is_assistant_key(&t.key))
        .map(|t| t.key)
        .collect()
}

fn assistant_add_proposal(shared: &Shared) -> (Vec<Outgoing>, String, String) {
    shared.db.upsert_task("tg42", "/repo", None).unwrap();
    let run = shared.db.start_run("tg42", "claude", "opus").unwrap();
    shared
        .db
        .insert_event(
            run,
            "assistant",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Sure.\nATR: /add what is 2+2?"}]}}"#,
        )
        .unwrap();
    let outs = assistant_reply(shared, "tg42", run, "success");
    let confirm = outs
        .iter()
        .find(|o| o.markup.is_some())
        .expect("confirm button");
    let kb = &confirm.markup.as_ref().unwrap()["inline_keyboard"][0];
    let yes = kb[0]["callback_data"].as_str().unwrap().to_string();
    let no = kb[1]["callback_data"].as_str().unwrap().to_string();
    (outs, yes, no)
}

#[test]
fn assistant_add_queues_only_after_confirm() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let (outs, yes, no) = assistant_add_proposal(&shared);
    let confirm = outs
        .iter()
        .find(|o| o.markup.is_some())
        .expect("confirm button");
    assert!(
        confirm.text.contains("Queue this task?"),
        "{}",
        confirm.text
    );
    assert!(confirm.text.contains("what is 2+2?"), "{}", confirm.text);
    assert!(confirm.text.contains("workspace:"), "{}", confirm.text);
    assert!(yes.starts_with("y:"), "{yes}");
    assert!(no.starts_with("n:"), "{no}");
    assert!(
        queued_non_assistant(&shared).is_empty(),
        "proposed /add must not queue until Confirm"
    );

    let cancel = json!({"callback_query":{"from":{"id":42},"data":no,"message":{"chat":{"id":42,"type":"private"}}}});
    let out = handle_update(&shared, &cancel).unwrap();
    assert!(out[0].text.contains("Cancelled"), "{}", out[0].text);
    assert!(queued_non_assistant(&shared).is_empty());

    let stale = json!({"callback_query":{"from":{"id":42},"data":"y:999999","message":{"chat":{"id":42,"type":"private"}}}});
    let out = handle_update(&shared, &stale).unwrap();
    assert!(out[0].text.contains("expired"), "{}", out[0].text);
    assert!(queued_non_assistant(&shared).is_empty());

    let (_, yes, _) = assistant_add_proposal(&shared);
    let ok = json!({"callback_query":{"from":{"id":42},"data":yes,"message":{"chat":{"id":42,"type":"private"}}}});
    let out = handle_update(&shared, &ok).unwrap();
    assert!(out[0].text.contains("queued"), "{}", out[0].text);
    assert_eq!(queued_non_assistant(&shared).len(), 1);
}

#[test]
fn assistant_add_confirm_rejected_from_wrong_user_or_chat() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let (_, yes, _) = assistant_add_proposal(&shared);
    let stranger = json!({"callback_query":{"from":{"id":99},"data":yes,"message":{"chat":{"id":42,"type":"private"}}}});
    assert!(handle_update(&shared, &stranger).unwrap().is_empty());
    assert!(queued_non_assistant(&shared).is_empty());
    let other_chat = json!({"callback_query":{"from":{"id":42},"data":yes,"message":{"chat":{"id":99,"type":"private"}}}});
    assert!(handle_update(&shared, &other_chat).unwrap().is_empty());
    assert!(queued_non_assistant(&shared).is_empty());

    let ok = json!({"callback_query":{"from":{"id":42},"data":yes,"message":{"chat":{"id":42,"type":"private"}}}});
    let out = handle_update(&shared, &ok).unwrap();
    assert!(out[0].text.contains("queued"), "{}", out[0].text);
    assert_eq!(queued_non_assistant(&shared).len(), 1);
}

#[test]
fn assistant_reply_stalled_says_timed_out() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.db.upsert_task("tg42", "/repo", None).unwrap();
    let run = shared.db.start_run("tg42", "claude", "opus").unwrap();
    let outs = assistant_reply(&shared, "tg42", run, "stalled");
    assert!(outs[0].text.contains("timed out"), "{outs:?}");
    assert!(!outs[0].text.contains("stalled"), "{outs:?}");
}

#[test]
fn assistant_keys_parse_negative_chat() {
    assert_eq!(assistant_task_key(-100), "tg-100");
    assert_eq!(chat_from_assistant_key("tg-100"), Some(-100));
    assert!(is_assistant_key("tg42"));
    assert!(!is_assistant_key("acme-1"));
}

mod send_retry {
    use super::super::*;
    use std::time::Duration;

    fn fast() -> SendPolicy {
        SendPolicy::default()
    }

    #[test]
    fn success_first_try_sends_once() {
        let mut calls = 0;
        let mut sleeps = vec![];
        let r = retry_send(
            &fast(),
            "tok",
            || {
                calls += 1;
                SendOutcome::Sent
            },
            |d| sleeps.push(d),
        );
        assert_eq!(r, Ok(1));
        assert_eq!(calls, 1);
        assert!(sleeps.is_empty());
    }

    #[test]
    fn transient_then_success_with_backoff() {
        let mut calls = 0;
        let mut sleeps = vec![];
        let r = retry_send(
            &fast(),
            "tok",
            || {
                calls += 1;
                if calls < 3 {
                    SendOutcome::Retry {
                        msg: "timed out".into(),
                        after: None,
                    }
                } else {
                    SendOutcome::Sent
                }
            },
            |d| sleeps.push(d),
        );
        assert_eq!(r, Ok(3));
        assert_eq!(sleeps, vec![Duration::from_secs(1), Duration::from_secs(2)]);
    }

    #[test]
    fn gives_up_after_max_attempts_and_redacts_token() {
        let mut calls = 0;
        let r = retry_send(
            &fast(),
            "SECRET",
            || {
                calls += 1;
                SendOutcome::Retry {
                    msg: "https://x/botSECRET/sendMessage timed out".into(),
                    after: None,
                }
            },
            |_| {},
        );
        assert_eq!(calls, 4);
        let e = r.unwrap_err();
        assert!(!e.contains("SECRET"), "{e}");
    }

    #[test]
    fn fatal_not_retried() {
        let mut calls = 0;
        let r = retry_send(
            &fast(),
            "t",
            || {
                calls += 1;
                classify_status(400, r#"{"ok":false}"#)
            },
            |_| {},
        );
        assert!(r.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn honors_retry_after_and_total_bound() {
        let o = classify_status(429, r#"{"ok":false,"parameters":{"retry_after":7}}"#);
        assert!(
            matches!(o, SendOutcome::Retry { after: Some(d), .. } if d == Duration::from_secs(7))
        );
        let mut sleeps = vec![];
        let mut calls = 0;
        let r = retry_send(
            &fast(),
            "t",
            || {
                calls += 1;
                if calls == 1 {
                    classify_status(429, r#"{"parameters":{"retry_after":7}}"#)
                } else {
                    SendOutcome::Sent
                }
            },
            |d| sleeps.push(d),
        );
        assert_eq!(r, Ok(2));
        assert_eq!(sleeps, vec![Duration::from_secs(7)]);
        // retry_after beyond the total budget: give up without sleeping
        let mut slept = false;
        let r = retry_send(
            &fast(),
            "t",
            || classify_status(429, r#"{"parameters":{"retry_after":120}}"#),
            |_| slept = true,
        );
        assert!(r.is_err());
        assert!(!slept);
    }

    #[test]
    fn five_xx_is_retryable() {
        assert!(matches!(
            classify_status(502, "bad gateway"),
            SendOutcome::Retry { .. }
        ));
        assert!(matches!(
            classify_status(403, "forbidden"),
            SendOutcome::Fatal(_)
        ));
    }

    #[test]
    fn read_timeout_is_not_retried_connect_is() {
        let o = classify_transport(ureq::ErrorKind::Io, "timed out reading response".into());
        assert!(matches!(o, SendOutcome::Fatal(_)));
        let mut calls = 0;
        let _ = retry_send(
            &fast(),
            "t",
            || {
                calls += 1;
                classify_transport(ureq::ErrorKind::Io, "timed out reading response".into())
            },
            |_| {},
        );
        assert_eq!(calls, 1, "ambiguous read timeout must not double-send");
        assert!(matches!(
            classify_transport(ureq::ErrorKind::ConnectionFailed, "refused".into()),
            SendOutcome::Retry { .. }
        ));
        assert!(matches!(
            classify_transport(ureq::ErrorKind::Dns, "dns".into()),
            SendOutcome::Retry { .. }
        ));
    }

    #[test]
    fn markdown_renders_to_telegram_html() {
        let h = markdown_to_telegram_html(
            "# Title\n**bold** and `a<b>` & [x](https://e.com)\n```\nfn x() -> i32 {}\n```",
        );
        assert_eq!(h, "<b>Title</b>\n<b>bold</b> and <code>a&lt;b&gt;</code> &amp; <a href=\"https://e.com\">x</a>\n<pre>\nfn x() -&gt; i32 {}\n</pre>");
        assert_eq!(
            markdown_to_telegram_html("2 * 3 ** x <tag>"),
            "2 * 3 ** x &lt;tag&gt;"
        );
        assert_eq!(
            markdown_to_telegram_html("```\nopen"),
            "<pre>\nopen\n</pre>"
        );
    }

    #[test]
    fn interim_texts_are_short() {
        assert_eq!(provider_label("claude", "opus"), "claude (opus)");
        assert_eq!(provider_label("claude", ""), "claude");
        assert_eq!(interim_working_text(Some("Atr")), "⏳ Atr is thinking…");
        assert_eq!(interim_working_text(Some("  ")), "⏳ Atr is thinking…");
        assert_eq!(interim_working_text(None), "⏳ Atr is thinking…");
        assert_eq!(interim_working_text(Some("Ops")), "⏳ Ops is thinking…");
        assert_eq!(interim_done_text("claude", 6, true), "✓ claude · 6s");
        assert!(INTERIM_QUEUED_TEXT.starts_with(INTERIM_PREFIX));
    }

    #[test]
    fn poll_client_timeout_exceeds_long_poll() {
        assert!(poll_http_timeout() > Duration::from_secs(LONG_POLL_SECS));
    }

    #[test]
    fn strip_bot_mention_preserves_at_in_arguments() {
        assert_eq!(
            strip_bot_mention("/add@mybot repo fix user@example.com"),
            "/add repo fix user@example.com"
        );
        assert_eq!(
            strip_bot_mention("/remember email is owner@example.com"),
            "/remember email is owner@example.com"
        );
        assert_eq!(strip_bot_mention("/status@mybot"), "/status");
    }

    #[test]
    fn parse_atr_commands_ignores_fenced_code_blocks() {
        let reply = "Done.\n```\n/add repo ignored example\nATR: /status\n```\n/tasks\n";
        assert_eq!(parse_atr_commands(reply), Vec::<String>::new());
    }

    #[test]
    fn pending_sweeps_expired_and_drops_lock() {
        let stale_id = next_id();
        {
            let mut map = pending().lock().unwrap();
            map.insert(
                stale_id,
                Pending {
                    chat_id: 77,
                    action: Action::Pause,
                    prompt: "Pause intake?".into(),
                    expires: Instant::now() - Duration::from_secs(5),
                },
            );
        }
        let fresh_id = insert_pending(77, Action::Resume);
        {
            let map = pending().lock().unwrap();
            assert!(!map.contains_key(&stale_id));
            assert!(map.contains_key(&fresh_id));
        }
        assert!(take_pending(fresh_id, 999).is_none());
        // A wrong chat guessing the id must not burn the owner's confirmation.
        assert!(take_pending(fresh_id, 77).is_some());
        assert!(take_pending(fresh_id, 77).is_none());
        // Re-insert for matching chat and verify take removes it cleanly.
        let fresh_id2 = insert_pending(77, Action::Resume);
        assert!(take_pending(fresh_id2, 77).is_some());
        assert!(take_pending(fresh_id2, 77).is_none());
    }

    #[test]
    fn poll_backoff_respects_exponential_and_retry_after() {
        assert_eq!(poll_backoff_delay(1, None), Duration::from_secs(2));
        assert_eq!(poll_backoff_delay(2, None), Duration::from_secs(4));
        assert_eq!(poll_backoff_delay(3, None), Duration::from_secs(8));
        assert_eq!(poll_backoff_delay(10, None), Duration::from_secs(60));
        assert_eq!(poll_backoff_delay(1, Some(15)), Duration::from_secs(15));
        assert_eq!(poll_backoff_delay(1, Some(300)), Duration::from_secs(120));
    }
}

#[test]
fn status_defaults_to_today_and_hides_old_failures() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let old = "2020-01-01T00:00:00.000Z";
    for i in 0..5 {
        let key = format!("old-{i}");
        shared.db.upsert_task(&key, "/repo", None).unwrap();
        shared.db.set_status(&key, "failed").unwrap();
    }
    shared
        .db
        .set_task_result("old-0", "<b>boom & co</b>", "", None)
        .unwrap();
    for i in 0..5 {
        let key = format!("old-{i}");
        shared.db.set_timestamps(&key, old, old).unwrap();
    }
    shared.db.upsert_task("live-1", "/repo", None).unwrap();
    shared.db.set_status("live-1", "running").unwrap();
    shared.db.set_timestamps("live-1", old, old).unwrap();
    shared.db.upsert_task("done-today", "/repo", None).unwrap();
    shared.db.set_status("done-today", "done").unwrap();

    let upd =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status"}});
    let out = handle_update(&shared, &upd).unwrap();
    let text = &out[0].text;
    assert!(text.contains("24 hours (UTC)"), "{text}");
    assert!(text.contains("<code>live-1</code>"), "{text}");
    assert!(text.contains("<code>done-today</code>"), "{text}");
    assert!(!text.contains("old-0"), "{text}");
    assert!(text.contains("History: 5 older failed/attn"), "{text}");
    assert!(!text.contains("<b>boom"), "{text}");
    assert!(out[0].markup.is_some());
    assert!(out[0].edit_message_id.is_none());

    let failed = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status failed"}});
    let out = handle_update(&shared, &failed).unwrap();
    let text = &out[0].text;
    assert!(text.contains("All (UTC)"), "{text}");
    for i in 0..5 {
        assert!(text.contains(&format!("old-{i}")), "{text}");
    }
    assert!(
        text.contains("&lt;b&gt;boom &amp; co&lt;/b&gt;"),
        "task text must be escaped: {text}"
    );
    assert!(!text.contains("<b>boom"), "{text}");
}

#[test]
fn status_all_splits_instead_of_truncating_at_3500() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    for i in 0..80 {
        let key = format!("long-task-key-{i:03}-padding");
        shared.db.upsert_task(&key, "/repo", None).unwrap();
        shared.db.set_status(&key, "failed").unwrap();
    }
    let upd = json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status all"}});
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out.len() > 1, "expected a split, got {}", out.len());
    let joined = out
        .iter()
        .map(|o| o.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!joined.contains("…[truncated]"), "{joined}");
    assert!(joined.contains("long-task-key-000-padding"), "{joined}");
    assert!(joined.contains("long-task-key-079-padding"), "{joined}");
    for o in &out {
        let body = o.text.strip_prefix(HTML_MARK).unwrap_or(&o.text);
        assert!(
            body.len() <= status::TG_MSG_LIMIT,
            "chunk {} exceeds 4096",
            body.len()
        );
        assert!(!body.contains("…[truncated]"));
    }
}

#[test]
fn status_tab_callback_edits_in_place() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.db.upsert_task("old-fail", "/repo", None).unwrap();
    shared.db.set_status("old-fail", "failed").unwrap();
    let cb = json!({"callback_query":{
        "from":{"id":42},
        "data":"st:fail",
        "message":{"message_id":77,"chat":{"id":42,"type":"private"}}
    }});
    let out = handle_update(&shared, &cb).unwrap();
    assert_eq!(out[0].edit_message_id, Some(77));
    assert!(out[0].text.starts_with(HTML_MARK), "{}", out[0].text);
    assert!(out[0].text.contains("old-fail"), "{}", out[0].text);
    assert!(out[0].text.contains("All (UTC)"), "{}", out[0].text);
    let label = out[0].markup.as_ref().unwrap()["inline_keyboard"][0][2]["text"]
        .as_str()
        .unwrap();
    assert!(label.contains("Failed"), "{label}");
}

#[test]
fn tasks_paginates_without_midword_truncation() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let now = jiff::Timestamp::now();
    for i in 0..30 {
        let key = format!("page-task-{i:02}");
        shared.db.upsert_task(&key, "/repo", None).unwrap();
        shared.db.set_status(&key, "done").unwrap();
        let stamp = crate::rfc3339::millis(now - jiff::SignedDuration::from_secs(i as i64));
        shared.db.set_timestamps(&key, &stamp, &stamp).unwrap();
    }
    let upd =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/tasks"}});
    let out = handle_update(&shared, &upd).unwrap();
    let text = &out[0].text;
    assert!(text.contains("24 hours (30)"), "{text}");
    assert!(text.contains("<code>page-task-00</code>"), "{text}");
    assert!(text.contains("<code>page-task-07</code>"), "{text}");
    assert!(!text.contains("page-task-08"), "{text}");
    assert!(text.contains("Showing 1–8 of 30"), "{text}");
    assert!(!text.contains("…[truncated]"), "{text}");
    let next = out[0].markup.as_ref().unwrap()["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .find(|b| b["text"] == "Next ▶")
        .unwrap()["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(next, "ts:24h:1");
    let cb = json!({"callback_query":{
        "from":{"id":42},
        "data": next,
        "message":{"message_id":9,"chat":{"id":42,"type":"private"}}
    }});
    let out = handle_update(&shared, &cb).unwrap();
    assert_eq!(out[0].edit_message_id, Some(9));
    assert!(
        out[0].text.contains("Showing 9–16 of 30"),
        "{}",
        out[0].text
    );
    assert!(
        out[0].text.contains("<code>page-task-08</code>"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("page-task-07"), "{}", out[0].text);
    assert!(!out[0].text.contains("…[truncated]"), "{}", out[0].text);
    let lines: Vec<&str> = out[0].text.lines().collect();
    for line in &lines {
        if let Some(rest) = line.trim().strip_prefix(|c: char| c.is_ascii_digit()) {
            if rest.starts_with(". <code>") {
                assert!(line.contains("</code>"), "split mid-tag: {line}");
            }
        }
    }
    let last = json!({"callback_query":{
        "from":{"id":42},
        "data":"ts:today:99",
        "message":{"message_id":9,"chat":{"id":42,"type":"private"}}
    }});
    let out = handle_update(&shared, &last).unwrap();
    assert!(
        out[0].text.contains("Showing 25–30 of 30"),
        "{}",
        out[0].text
    );
    assert!(out[0].text.contains("page-task-29"), "{}", out[0].text);
    let buttons = out[0].markup.as_ref().unwrap()["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .map(|b| b["text"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert!(buttons.iter().any(|t| t == "◀ Prev"), "{buttons:?}");
    assert!(!buttons.iter().any(|t| t.contains("Next")), "{buttons:?}");
}

fn empty_keyboard() -> Value {
    json!({"inline_keyboard": []})
}

#[test]
fn confirm_callback_edits_original_message_and_clears_markup() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let id = insert_pending(42, Action::Pause);
    let data = format!("y:{id}");
    assert!(data.len() <= 64, "{data}");
    let cb = json!({"callback_query":{
        "id": "cb-1",
        "from": {"id": 42},
        "data": data,
        "message": {"message_id": 55, "chat": {"id": 42, "type": "private"}}
    }});
    let out = handle_update(&shared, &cb).unwrap();
    assert_eq!(out[0].edit_message_id, Some(55));
    assert_eq!(out[0].markup, Some(empty_keyboard()));
    assert!(out[0].text.contains("Confirmed"), "{}", out[0].text);
    assert!(out[0].text.contains("intake paused"), "{}", out[0].text);
    assert_eq!(out[0].callback_toast.as_deref(), Some("Confirmed"));
    assert!(shared
        .intake
        .paused
        .load(std::sync::atomic::Ordering::Relaxed));
    assert!(
        take_pending(id, 42).is_none(),
        "first tap consumes the pending id"
    );
}

#[test]
fn cancel_callback_edits_original_message_to_cancelled() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.set_intake_paused(true);
    let id = insert_pending(42, Action::Resume);
    let cb = json!({"callback_query":{
        "from": {"id": 42},
        "data": format!("n:{id}"),
        "message": {"message_id": 56, "chat": {"id": 42, "type": "private"}}
    }});
    let out = handle_update(&shared, &cb).unwrap();
    assert_eq!(out[0].edit_message_id, Some(56));
    assert_eq!(out[0].markup, Some(empty_keyboard()));
    assert!(out[0].text.contains("Cancelled"), "{}", out[0].text);
    assert_eq!(out[0].callback_toast.as_deref(), Some("Cancelled"));
    assert!(shared
        .intake
        .paused
        .load(std::sync::atomic::Ordering::Relaxed));
    let stale = json!({"callback_query":{
        "from": {"id": 42},
        "data": format!("y:{id}"),
        "message": {"message_id": 56, "chat": {"id": 42, "type": "private"}}
    }});
    let out = handle_update(&shared, &stale).unwrap();
    assert_eq!(out[0].callback_toast.as_deref(), Some("Expired"));
    assert!(out[0].text.contains("expired"), "{}", out[0].text);
    assert_eq!(out[0].markup, Some(empty_keyboard()));
}

#[test]
fn pending_confirm_ttl_is_ten_minutes() {
    let id = insert_pending(4242, Action::Pause);
    let left = {
        let map = pending().lock().unwrap();
        map.get(&id)
            .unwrap()
            .expires
            .saturating_duration_since(Instant::now())
    };
    assert!(left > Duration::from_secs(9 * 60), "{left:?}");
    assert!(left <= PENDING_TTL, "{left:?}");
    assert!(take_pending(id, 4242).is_some());
}

#[test]
fn parse_atr_commands_ignores_bare_slash_lines_in_prose() {
    let prose = "Try running:\n/status\nto check.\nATR: /status\natr: /tasks today\n";
    assert_eq!(
        parse_atr_commands(prose),
        vec!["/status".to_string(), "/tasks today".to_string()]
    );
}

#[test]
fn assistant_footer_is_italic_provider_and_seconds() {
    assert_eq!(assistant_footer_html("grok", 6), "<i>grok · 6s</i>");
    assert_eq!(assistant_footer_html("a<b>", 1), "<i>a&lt;b&gt; · 1s</i>");
    let payload = client::chat_action_payload(42, "typing").unwrap();
    assert_eq!(payload["action"], "typing");
    assert!(client::chat_action_payload(42, "record_audio").is_none());
}

#[test]
fn typing_ticker_pulses_every_four_seconds_then_stops() {
    let chat = 88_001;
    disarm_typing(chat);
    let t0 = Instant::now();
    assert!(!typing_due(t0).contains(&chat));
    arm_typing(chat);
    assert!(typing_due(t0).contains(&chat));
    mark_typing_sent(chat, t0);
    assert!(!typing_due(t0 + Duration::from_secs(3)).contains(&chat));
    assert!(typing_due(t0 + TYPING_INTERVAL).contains(&chat));
    mark_typing_sent(chat, t0 + TYPING_INTERVAL);
    assert!(!typing_due(t0 + TYPING_INTERVAL + Duration::from_secs(3)).contains(&chat));
    disarm_typing(chat);
    assert!(!typing_due(t0 + Duration::from_secs(30)).contains(&chat));
}

#[test]
fn slow_commands_are_doctor_label_and_diag() {
    assert!(update_is_slow(&json!({"message":{"text":"/doctor"}})));
    assert!(update_is_slow(
        &json!({"message":{"text":"/doctor@atrbot"}})
    ));
    assert!(update_is_slow(
        &json!({"message":{"text":"/label app-repo 345 atr:test"}})
    ));
    assert!(update_is_slow(&json!({"callback_query":{"data":"doctor"}})));
    // Typed /diag runs atr (up to a minute): off the poll thread too.
    assert!(update_is_slow(&json!({"message":{"text":"/diag status"}})));
    assert!(update_is_slow(
        &json!({"message":{"text":"/diag@atrbot tasks"}})
    ));
    assert!(!update_is_slow(&json!({"message":{"text":"/status"}})));
    assert!(!update_is_slow(
        &json!({"message":{"text":"please run /doctor"}})
    ));
    assert!(!update_is_slow(
        &json!({"callback_query":{"data":"st:today"}})
    ));
}

#[test]
fn doctor_handler_does_not_block_other_updates() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().telegram.api_base = "http://127.0.0.1:1".into();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    hold_slow_update(9001, barrier.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    capture_slow_update(9001, tx);
    let doctor = json!({
        "update_id": 9001,
        "message": {"chat": {"id": 42, "type": "private"}, "from": {"id": 42}, "text": "/doctor"}
    });
    let started = std::time::Instant::now();
    assert!(dispatch_polled_update(&shared, &doctor));
    let status =
        json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/status"}});
    let out = handle_update(&shared, &status).unwrap();
    assert!(out[0].text.contains("24 hours"), "{}", out[0].text);
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "status waited on /doctor ({:?})",
        started.elapsed()
    );
    assert!(
        rx.try_recv().is_err(),
        "doctor finished before the gate opened"
    );
    assert!(
        typing_due(Instant::now() + TYPING_INTERVAL).contains(&42),
        "typing stays armed while doctor runs"
    );
    barrier.wait();
    let done = rx
        .recv_timeout(Duration::from_secs(90))
        .expect("doctor result");
    assert!(done[0].text.starts_with("doctor:"), "{}", done[0].text);
    disarm_typing(42);
}

#[test]
fn assistant_snapshot_uses_today_status_not_historical_failures() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let old = "2020-01-01T00:00:00.000Z";
    shared
        .db
        .upsert_task("old-fail-snap", "/repo", None)
        .unwrap();
    shared.db.set_status("old-fail-snap", "failed").unwrap();
    shared.db.set_timestamps("old-fail-snap", old, old).unwrap();
    shared
        .db
        .upsert_task("done-today-snap", "/repo", None)
        .unwrap();
    shared.db.set_status("done-today-snap", "done").unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let snap = rt.block_on(assistant_snapshot(&shared));
    assert!(snap.contains("done-today-snap"), "{snap}");
    assert!(snap.contains("24 hours"), "{snap}");
    assert!(!snap.contains("old-fail-snap"), "{snap}");
    assert!(
        snap.contains("older failed/attn") || snap.contains("History:"),
        "{snap}"
    );
}

/// #540: the chat's snapshot no longer waits for a full doctor run. With
/// no report yet it waits at most `DOCTOR_FIRST_WAIT` (before: the whole
/// run, 28 s on a real worker); with one it takes no doctor time at all. A
/// resumed turn whose doctor and config did not change gets one line.
#[test]
fn assistant_snapshot_does_not_wait_for_a_slow_doctor() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    // A doctor run that takes 30 s, like one that reads GitHub and the
    // workers on a busy host.
    super::assistant::set_doctor_test_delay(&shared.config.path, Duration::from_secs(30));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let t = Instant::now();
    let (snap, source) = rt.block_on(assistant_snapshot_timed(&shared, Some(("tg77", None))));
    let cold = t.elapsed();
    assert_eq!(source, "pending", "{snap}");
    assert!(snap.contains("not checked yet"), "{snap}");
    assert!(cold < Duration::from_secs(20), "waited {cold:?}");
    // A report is there (the background run or self-heal left it).
    note_doctor_report(&shared.config.path, "ok    config   MARK-DOCTOR\n".into());
    let t = Instant::now();
    let (snap, source) = rt.block_on(assistant_snapshot_timed(&shared, Some(("tg77", None))));
    let warm = t.elapsed();
    assert_eq!(source, "cached");
    assert!(snap.contains("MARK-DOCTOR"), "{snap}");
    // That turn's CLI did not start: the next one gets it all again.
    let (snap, _) = rt.block_on(assistant_snapshot_timed(
        &shared,
        Some(("tg77", Some("s1"))),
    ));
    assert!(
        snap.contains("MARK-DOCTOR"),
        "not taken, sent again: {snap}"
    );
    // Its CLI took it (a session came back).
    commit_snapshot_hash(&shared.db, "tg77", "s1");
    // The next turn resumes its session: doctor and config are the same.
    let (snap, _) = rt.block_on(assistant_snapshot_timed(
        &shared,
        Some(("tg77", Some("s1"))),
    ));
    assert!(!snap.contains("MARK-DOCTOR"), "{snap}");
    assert!(snap.contains("Unchanged since the last snapshot"), "{snap}");
    assert!(snap.contains("### status"), "status every turn: {snap}");
    // #543: another session of the chat (another provider's) never got it.
    let (snap, _) = rt.block_on(assistant_snapshot_timed(
        &shared,
        Some(("tg77", Some("other-provider-session"))),
    ));
    assert!(snap.contains("MARK-DOCTOR"), "{snap}");
    commit_snapshot_hash(&shared.db, "tg77", "s1");
    // A changed report goes again in full, and again after a turn whose
    // CLI failed to start.
    note_doctor_report(&shared.config.path, "warn  config   MARK-CHANGED\n".into());
    let (snap, _) = rt.block_on(assistant_snapshot_timed(
        &shared,
        Some(("tg77", Some("s1"))),
    ));
    assert!(snap.contains("MARK-CHANGED"), "{snap}");
    let (snap, _) = rt.block_on(assistant_snapshot_timed(
        &shared,
        Some(("tg77", Some("s1"))),
    ));
    assert!(snap.contains("MARK-CHANGED"), "{snap}");
    commit_snapshot_hash(&shared.db, "tg77", "s1");
    let (snap, _) = rt.block_on(assistant_snapshot_timed(
        &shared,
        Some(("tg77", Some("s1"))),
    ));
    assert!(!snap.contains("MARK-CHANGED"), "{snap}");
    eprintln!("snapshot timing: no report {cold:?} (doctor 30s), cached {warm:?}");
    rt.shutdown_background();
}

fn priv_msg(text: &str) -> Value {
    json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":text}})
}

#[test]
fn new_command_clears_assistant_session_and_keeps_provider_pref() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().telegram.assistant.enabled = true;
    shared
        .db
        .meta_set("telegram.assistant.42", "claude")
        .unwrap();
    handle_update(&shared, &priv_msg("hello")).unwrap();
    shared
        .db
        .set_provider_session("tg42", Some("claude"), Some("sess-keep"))
        .unwrap();
    shared.db.set_status("tg42", "done").unwrap();
    let out = handle_update(&shared, &priv_msg("/new")).unwrap();
    assert!(
        out[0].text.contains("Fresh chat started"),
        "{}",
        out[0].text
    );
    assert!(out[0].text.contains("claude"), "{}", out[0].text);
    assert!(out[0].markup.is_none());
    assert!(shared.db.get_task("tg42").unwrap().is_none());
    assert_eq!(
        shared
            .db
            .meta_get("telegram.assistant.42")
            .unwrap()
            .as_deref(),
        Some("claude")
    );
}

#[test]
fn new_command_offers_stop_confirm_when_assistant_running() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().telegram.assistant.enabled = true;
    shared
        .db
        .meta_set("telegram.assistant.42", "claude")
        .unwrap();
    handle_update(&shared, &priv_msg("hello")).unwrap();
    shared.db.set_status("tg42", "running").unwrap();
    let out = handle_update(&shared, &priv_msg("/new")).unwrap();
    assert!(out[0].text.contains("Stop"), "{}", out[0].text);
    assert!(out[0].markup.is_some());
    assert_eq!(
        shared.db.get_task("tg42").unwrap().unwrap().status,
        "running"
    );
    let data = out[0].markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    assert!(data.len() <= 64, "{data}");
    let cb = json!({"callback_query":{"id":"cb1","from":{"id":42},"data":data,"message":{"message_id":9,"chat":{"id":42,"type":"private"}}}});
    let done = handle_update(&shared, &cb).unwrap();
    assert!(
        done[0].text.contains("Fresh chat started"),
        "{}",
        done[0].text
    );
    assert!(shared.db.get_task("tg42").unwrap().is_none());
    assert_eq!(
        shared
            .db
            .meta_get("telegram.assistant.42")
            .unwrap()
            .as_deref(),
        Some("claude")
    );
}

#[test]
fn assistant_picker_shows_buttons_and_auto_clears_pin() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let out = handle_update(&shared, &priv_msg("/assistant")).unwrap();
    assert!(out[0].text.contains("config default"), "{}", out[0].text);
    let kb = out[0].markup.as_ref().unwrap()["inline_keyboard"]
        .as_array()
        .unwrap();
    let datas: Vec<&str> = kb
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .map(|b| b["callback_data"].as_str().unwrap())
        .collect();
    assert!(datas.contains(&"as:claude"), "{datas:?}");
    assert!(datas.contains(&"as:auto"), "{datas:?}");
    assert!(datas.contains(&"as:new"), "{datas:?}");
    assert!(datas.iter().all(|d| d.len() <= 64));
    let cb = json!({"callback_query":{"id":"cb","from":{"id":42},"data":"as:claude","message":{"message_id":3,"chat":{"id":42,"type":"private"}}}});
    let set = handle_update(&shared, &cb).unwrap();
    assert!(set[0].text.contains("claude"), "{}", set[0].text);
    assert_eq!(set[0].edit_message_id, Some(3));
    assert_eq!(
        shared
            .db
            .meta_get("telegram.assistant.42")
            .unwrap()
            .as_deref(),
        Some("claude")
    );
    let cleared = handle_update(&shared, &priv_msg("/assistant auto")).unwrap();
    assert!(cleared[0].text.contains("auto"), "{}", cleared[0].text);
    assert_eq!(
        shared
            .db
            .meta_get("telegram.assistant.42")
            .unwrap()
            .as_deref(),
        Some("")
    );
}

#[test]
fn at_unknown_handle_falls_through_to_assistant_instead_of_error() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().telegram.assistant.enabled = true;
    let out = handle_update(&shared, &priv_msg("@someone check this")).unwrap();
    assert!(out[0].text.contains("is thinking"), "{}", out[0].text);
    assert!(!out[0].text.contains("unknown provider"), "{}", out[0].text);
    let pending = shared.db.pending_messages("tg42").unwrap();
    assert!(
        pending[0].body.contains("@someone check this"),
        "{}",
        pending[0].body
    );
}

#[test]
fn reply_to_task_card_queues_followup_on_that_task_key() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.db.upsert_task("demo-fix", "/repo", None).unwrap();
    shared.db.set_status("demo-fix", "running").unwrap();
    let card = handle_update(&shared, &priv_msg("/task demo-fix")).unwrap();
    assert_eq!(card[0].task_key.as_deref(), Some("demo-fix"));
    bind_task_message(&shared.config, &shared.db, 42, 77, "demo-fix");
    let reply = json!({
        "message": {
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 42},
            "text": "also cover the empty state",
            "reply_to_message": {"message_id": 77, "text": card[0].text}
        }
    });
    let out = handle_update(&shared, &reply).unwrap();
    assert!(
        out[0].text.contains("Follow-up queued on demo-fix"),
        "{}",
        out[0].text
    );
    let data = out[0].markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    assert_eq!(data, "ix:demo-fix");
    assert!(data.len() <= 64);
    let pending = shared.db.pending_messages("demo-fix").unwrap();
    assert!(
        pending.iter().any(|m| m.body.contains("empty state")),
        "{pending:?}"
    );
    assert!(shared.db.get_task("tg42").unwrap().is_none());
}

#[test]
fn markdown_supports_italic_strike_blockquote_and_language_fence() {
    let h = markdown_to_telegram_html(
        "say *yes* and _no_ and ~~gone~~\n> quoted *bit*\n```rust\nfn x() {}\n```",
    );
    assert!(h.contains("<i>yes</i>"), "{h}");
    assert!(h.contains("<i>no</i>"), "{h}");
    assert!(h.contains("<s>gone</s>"), "{h}");
    assert!(
        h.contains("<blockquote expandable>quoted <i>bit</i></blockquote>"),
        "{h}"
    );
    assert!(
        h.contains("<pre><code class=\"language-rust\">\nfn x() {}\n</code></pre>"),
        "{h}"
    );
    assert_eq!(
        markdown_to_telegram_html("2 * 3 ** x <tag>"),
        "2 * 3 ** x &lt;tag&gt;"
    );
}

fn seed_done_task(shared: &Shared, key: &str, diff: &str, text: &str, pr: &str) {
    shared.db.upsert_task(key, "/repo", None).unwrap();
    shared.db.set_status(key, "waiting").unwrap();
    shared
        .db
        .set_task_result(key, text, diff, (!pr.is_empty()).then_some(pr))
        .unwrap();
}

fn all_callbacks(markup: &Option<Value>) -> Vec<String> {
    markup
        .as_ref()
        .and_then(|m| m["inline_keyboard"].as_array())
        .into_iter()
        .flatten()
        .flat_map(|r| r.as_array().cloned().unwrap_or_default())
        .filter_map(|b| b["callback_data"].as_str().map(str::to_string))
        .collect()
}

const SMALL_DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1,2 @@\n-old\n+new\n+more\n";

#[test]
fn task_card_displays_pr_url_diffstat_result_and_contextual_buttons() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    seed_done_task(
        &shared,
        "card-1",
        SMALL_DIFF,
        "Summary: fixed it",
        "https://github.com/o/r/pull/9",
    );
    let out = handle_update(&shared, &priv_msg("/task card-1")).unwrap();
    let t = &out[0].text;
    assert!(t.starts_with(HTML_MARK), "{t}");
    assert!(t.contains("1 files, +2 −1"), "{t}");
    assert!(t.contains("src/a.rs +2 −1"), "{t}");
    assert!(t.contains("href=\"https://github.com/o/r/pull/9\""), "{t}");
    assert!(t.contains("Summary: fixed it"), "{t}");
    let cbs = all_callbacks(&out[0].markup);
    for want in ["df:card-1", "rt:card-1", "dl:card-1", "tk:card-1"] {
        assert!(cbs.iter().any(|c| c == want), "{want} in {cbs:?}");
    }
    let m = out[0].markup.as_ref().unwrap().to_string();
    assert!(
        m.contains("\"url\":\"https://github.com/o/r/pull/9\""),
        "{m}"
    );

    shared.db.upsert_task("run-1", "/repo", None).unwrap();
    shared.db.set_status("run-1", "running").unwrap();
    let out = handle_update(&shared, &priv_msg("/task run-1")).unwrap();
    let cbs = all_callbacks(&out[0].markup);
    assert!(cbs.contains(&"cn:run-1".to_string()), "{cbs:?}");
    assert!(!cbs.iter().any(|c| c.starts_with("rt:")), "{cbs:?}");

    shared.db.upsert_task("bad-9", "/repo", None).unwrap();
    shared.db.set_status("bad-9", "failed").unwrap();
    let out = handle_update(&shared, &priv_msg("/task bad-9")).unwrap();
    assert!(all_callbacks(&out[0].markup).contains(&"rt:bad-9".to_string()));
}

#[test]
fn long_result_goes_in_expandable_quote_and_is_escaped() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let long = format!("<b>x</b> {}", "word ".repeat(120));
    seed_done_task(&shared, "card-long", "", &long, "");
    let out = handle_update(&shared, &priv_msg("/task card-long")).unwrap();
    assert!(
        out[0].text.contains("<blockquote expandable>&lt;b&gt;x"),
        "{}",
        out[0].text
    );
}

#[test]
fn callback_data_never_exceeds_64_bytes_for_long_task_keys() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let key = format!("scratch-{}", "very-long-task-key-".repeat(6));
    assert!(key.len() > 100);
    seed_done_task(&shared, &key, SMALL_DIFF, "ok", "");
    let out = handle_update(&shared, &priv_msg(&format!("/task {key}"))).unwrap();
    let cbs = all_callbacks(&out[0].markup);
    assert!(cbs.len() >= 4, "{cbs:?}");
    for c in &cbs {
        assert!(c.len() <= 64, "{c} is {} bytes", c.len());
    }
    // The hashed token resolves back to the real key.
    let df = cbs.iter().find(|c| c.starts_with("df:")).unwrap();
    let o = handle_callback(&shared, 42, df, Some(5));
    assert!(o.text.contains("Diff"), "{}", o.text);
    let rt = cbs.iter().find(|c| c.starts_with("rt:")).unwrap();
    let o = handle_callback(&shared, 42, rt, Some(5));
    assert!(o.text.starts_with("Retry scratch-"), "{}", o.text);
    // Unknown or malformed tokens are refused.
    for bad in ["df:#zzzzzzzzzzzzzzzz", "df:#0123456789abcdef", "df:#short"] {
        assert_eq!(
            handle_callback(&shared, 42, bad, Some(5))
                .callback_toast
                .as_deref(),
            Some("Invalid")
        );
    }
}

#[test]
fn diff_command_inline_expandable_when_small_and_document_when_large() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    seed_done_task(&shared, "df-small", SMALL_DIFF, "", "");
    match task_card::diff_reply(&shared.config, &shared.db, 42, "df-small") {
        task_card::DiffReply::Inline(h) => {
            assert!(
                h.contains("<blockquote expandable><pre><code class=\"language-diff\">"),
                "{h}"
            );
            assert!(h.contains("1 files changed, +2 −1"), "{h}");
        }
        _ => panic!("small diff should be inline"),
    }
    let big = format!("{SMALL_DIFF}{}", "+line of added text\n".repeat(400));
    seed_done_task(&shared, "df-big", &big, "", "");
    match task_card::diff_reply(&shared.config, &shared.db, 42, "df-big") {
        task_card::DiffReply::Document { name, bytes, .. } => {
            assert_eq!(name, "df-big.diff");
            assert!(bytes.len() > 2500);
        }
        _ => panic!("large diff should be a document"),
    }
    let out = handle_update(&shared, &priv_msg("/diff df-small")).unwrap();
    assert!(out[0].text.starts_with(HTML_MARK), "{}", out[0].text);
    let out = handle_update(&shared, &priv_msg("/diff nope")).unwrap();
    assert_eq!(out[0].text, "unknown task nope");
    seed_done_task(&shared, "df-none", "", "", "");
    assert!(matches!(
        task_card::diff_reply(&shared.config, &shared.db, 42, "df-none"),
        task_card::DiffReply::Message(_)
    ));
}

#[test]
fn diff_output_redacts_shadow_env_and_token_patterns() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let leak = format!(
        "{SMALL_DIFF}+token ghp_{}\n+key sk-{}\n",
        "a".repeat(36),
        "b".repeat(30)
    );
    seed_done_task(
        &shared,
        "df-leak",
        &leak,
        &format!("done ghp_{}", "c".repeat(36)),
        "",
    );
    match task_card::diff_reply(&shared.config, &shared.db, 42, "df-leak") {
        task_card::DiffReply::Inline(h) => {
            assert!(!h.contains("ghp_aaaa"), "{h}");
            assert!(!h.contains("sk-bbbb"), "{h}");
        }
        _ => panic!("expected inline"),
    }
    let out = handle_update(&shared, &priv_msg("/task df-leak")).unwrap();
    assert!(!out[0].text.contains("ghp_cccc"), "{}", out[0].text);
}

#[test]
fn task_buttons_are_chat_scoped_and_confirm_gated() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    seed_done_task(&shared, "btn-1", SMALL_DIFF, "ok", "");
    let o = handle_callback(&shared, 42, "cn:btn-1", Some(3));
    assert!(o.text.starts_with("Cancel btn-1?"), "{}", o.text);
    assert!(all_callbacks(&o.markup).iter().any(|c| c.starts_with("y:")));
    // Another chat's assistant session is not reachable.
    shared.db.upsert_task("tg999", "/repo", None).unwrap();
    let o = handle_callback(&shared, 42, "tk:tg999", Some(3));
    assert_eq!(o.callback_toast.as_deref(), Some("Invalid"));
    // Refresh edits in place.
    let o = handle_callback(&shared, 42, "tk:btn-1", Some(3));
    assert_eq!(o.edit_message_id, Some(3));
}

#[test]
fn telegram_add_reply_delivers_even_when_events_excludes_finished() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with("events = [\"failed\"]");
    seed_done_task(&shared, "add-1", SMALL_DIFF, "All done", "");
    shared
        .db
        .upsert_task_spec(
            "add-1",
            "/repo",
            None,
            Some("git"),
            Some("reply"),
            Some("42"),
            Some("telegram"),
        )
        .unwrap();
    let task = shared.db.get_task("add-1").unwrap().unwrap();
    let o = task_card::task_reply_outgoing(&shared.config, &shared.db, &task, "All done")
        .expect("delivered to chat 42");
    assert_eq!(o.chat_id, 42);
    assert_eq!(o.task_key.as_deref(), Some("add-1"));
    assert!(o.text.contains("All done"), "{}", o.text);
    assert!(all_callbacks(&o.markup).contains(&"df:add-1".to_string()));
    // A chat outside the allow-list gets nothing.
    shared
        .db
        .upsert_task_spec(
            "add-2",
            "/repo",
            None,
            Some("git"),
            Some("reply"),
            Some("777"),
            Some("telegram"),
        )
        .unwrap();
    let other = shared.db.get_task("add-2").unwrap().unwrap();
    assert!(task_card::task_reply_outgoing(&shared.config, &shared.db, &other, "x").is_none());
}

const CODE_REPO_CFG: &str = r#"
[[repo]]
name = "demo"
path = "{root}"
github = "o/demo"
enabled = true
[[repo]]
name = "off"
path = "{root}"
github = "o/off"
enabled = false
"#;

fn tap(shared: &Shared, data: &str) -> Outgoing {
    let cb = json!({"callback_query":{"id":"1","from":{"id":42},"data":data,"message":{"message_id":7,"chat":{"id":42,"type":"private"}}}});
    handle_update(shared, &cb).unwrap().remove(0)
}

fn callbacks_of(o: &Outgoing) -> Vec<String> {
    all_callbacks(&o.markup)
}

#[test]
fn code_bare_returns_repo_picker_keyboard() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(CODE_REPO_CFG);
    let out = handle_update(&shared, &priv_msg("/code")).unwrap();
    assert!(out[0].text.starts_with(HTML_MARK), "{}", out[0].text);
    assert!(out[0].text.contains("Start a coding task"));
    let cbs = callbacks_of(&out[0]);
    assert_eq!(cbs, vec!["cd:demo".to_string()], "disabled repos hidden");
    assert!(cbs.iter().all(|c| c.len() <= 64));
    assert!(shared.db.list_tasks().unwrap().is_empty());
    // A prompt without a repo also lands on the picker.
    let out = handle_update(&shared, &priv_msg("/code fix the login")).unwrap();
    assert!(callbacks_of(&out[0]).contains(&"cd:demo".to_string()));
    // Tapping a repo explains the next step and clears the buttons.
    let o = tap(&shared, "cd:demo");
    assert_eq!(o.edit_message_id, Some(7));
    assert!(o.text.contains("/code demo"), "{}", o.text);
    assert_eq!(o.markup, Some(json!({"inline_keyboard": []})));
    let bad = tap(&shared, "cd:off");
    assert!(bad.text.contains("not available"), "{}", bad.text);
}

#[test]
fn code_with_repo_proposes_confirm_with_auto_pr_option_and_code_class() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!(
        "{CODE_REPO_CFG}\n[labels.\"atr:code\"]\nproviders = [\"claude\"]\n[hub]\ncoding_class_label = \"atr:code\"\n"
    ));
    let out = handle_update(&shared, &priv_msg("/code demo fix <the> login")).unwrap();
    let t = &out[0].text;
    assert!(t.starts_with(HTML_MARK), "{t}");
    assert!(t.contains("Queue coding task?"), "{t}");
    assert!(t.contains("Repo: <b>demo</b> (o/demo)"), "{t}");
    assert!(t.contains("Class:"), "{t}");
    assert!(t.contains("fix &lt;the&gt; login"), "prompt escaped: {t}");
    // Compact: no noisy defaults.
    assert!(!t.contains("(default)") && !t.contains("check-only"), "{t}");
    let cbs = callbacks_of(&out[0]);
    assert_eq!(cbs.len(), 3, "{cbs:?}");
    assert!(cbs.iter().all(|c| c.len() <= 64));
    assert!(cbs[0].starts_with("y:") && cbs[1].starts_with("y:") && cbs[2].starts_with("n:"));
    assert!(shared.db.list_tasks().unwrap().is_empty());
    // Plain Confirm: reply output, class label attached.
    let done = tap(&shared, &cbs[0]);
    assert!(done.text.contains("queued"), "{}", done.text);
    let tasks = shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].output_kind, "reply");
    assert_eq!(tasks[0].labels, "atr:code");
    assert_eq!(tasks[0].workspace_kind, "git");
}

#[test]
fn code_confirm_auto_pr_sets_output_kind_pr_and_notifies_telegram() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(CODE_REPO_CFG);
    let out = handle_update(&shared, &priv_msg("/code demo --pr add a badge")).unwrap();
    // --pr already chosen: no second Auto-PR button.
    assert_eq!(callbacks_of(&out[0]).len(), 2);
    assert!(out[0].text.contains("PR when done"), "{}", out[0].text);
    let out = handle_update(&shared, &priv_msg("/code demo add a badge")).unwrap();
    let cbs = callbacks_of(&out[0]);
    let done = tap(&shared, &cbs[1]);
    assert!(done.text.contains("queued"), "{}", done.text);
    let t = &shared.db.list_tasks().unwrap()[0];
    assert_eq!(t.output_kind, "pr");
    assert_eq!(t.output_spec, "42");
    assert_eq!(t.source_kind, "telegram");
    // The chat is the delivery target, so the PR link goes back to it.
    let mut done_task = shared.db.get_task(&t.key).unwrap().unwrap();
    done_task.result_pr_url = "https://github.com/o/demo/pull/5".into();
    let o = task_card::task_reply_outgoing(&shared.config, &shared.db, &done_task, "ok").unwrap();
    assert_eq!(o.chat_id, 42);
    // Misuse is refused up front.
    let bad = handle_update(&shared, &priv_msg("/add --pr what is 2+2?")).unwrap();
    assert!(bad[0].text.contains("--pr needs a repo"), "{}", bad[0].text);
    let bad = handle_update(&shared, &priv_msg("/code demo")).unwrap();
    assert!(bad[0].text.starts_with("usage: /code"), "{}", bad[0].text);
}

#[test]
fn add_summary_omits_default_lines() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(CODE_REPO_CFG);
    let out = handle_update(&shared, &priv_msg("/add demo fix it")).unwrap();
    let t = &out[0].text;
    assert!(
        t.contains("workspace: repo demo") && t.contains("prompt: fix it"),
        "{t}"
    );
    for noisy in ["(default)", "(none)", "check-only", "agent:"] {
        assert!(!t.contains(noisy), "{noisy} in {t}");
    }
    let out = handle_update(
        &shared,
        &priv_msg("/add demo --check-only --provider claude fix it"),
    )
    .unwrap();
    assert!(out[0].text.contains("check-only: yes") && out[0].text.contains("provider: claude"));
}

fn git_ok(dir: &std::path::Path, args: &[&str]) {
    assert!(std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap()
        .success());
}

/// A git task whose worktree is a real repo on branch `atr/<key>` with one edit.
fn seed_git_task(shared: &Shared, key: &str) -> std::path::PathBuf {
    let dir = tempfile::tempdir().unwrap().keep();
    crate::worktree::init_sample_repo(&dir).unwrap();
    git_ok(&dir, &["checkout", "-q", "-b", &format!("atr/{key}")]);
    std::fs::write(dir.join("README.md"), "test repo\nedited\n").unwrap();
    shared
        .db
        .upsert_task_spec(
            key,
            &dir.display().to_string(),
            None,
            Some("git"),
            Some("reply"),
            Some("42"),
            Some("telegram"),
        )
        .unwrap();
    shared
        .db
        .set_worktree(key, &dir.display().to_string())
        .unwrap();
    shared.db.set_task_title(key, "Edit readme").unwrap();
    shared.db.set_status(key, "waiting").unwrap();
    shared
        .db
        .set_task_result(key, "done", SMALL_DIFF, None)
        .unwrap();
    dir
}

#[test]
fn pr_command_requires_confirm_and_refuses_answer_only_or_empty_diff() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    // Usage and unknown key.
    let o = handle_update(&shared, &priv_msg("/pr")).unwrap().remove(0);
    assert!(o.text.starts_with("usage: /pr"));
    let o = handle_update(&shared, &priv_msg("/pr nope"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("unknown task"));
    // Answer-only task: no git worktree.
    shared
        .db
        .upsert_task_spec(
            "ans-1",
            "",
            None,
            Some("none"),
            Some("reply"),
            Some("42"),
            Some("telegram"),
        )
        .unwrap();
    let o = handle_update(&shared, &priv_msg("/pr ans-1"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("no git worktree"), "{}", o.text);
    assert!(o.markup.is_none());
    // Git task with a clean worktree: nothing to open.
    let dir = seed_git_task(&shared, "pr-clean");
    git_ok(&dir, &["checkout", "-q", "--", "."]);
    let o = handle_update(&shared, &priv_msg("/pr pr-clean"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("no changes"), "{}", o.text);
    // With changes: a Confirm card, nothing executed yet.
    let dir = seed_git_task(&shared, "pr-ok");
    let o = handle_update(&shared, &priv_msg("/pr pr-ok"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("Open a PR for pr-ok?"), "{}", o.text);
    assert!(o.text.contains("1 files (+2 −1)"), "{}", o.text);
    let cbs = callbacks_of(&o);
    assert!(
        cbs[0].starts_with("y:") && cbs[1].starts_with("n:"),
        "{cbs:?}"
    );
    assert!(
        crate::output::has_uncommitted(&dir).unwrap(),
        "no commit before Confirm"
    );
    // The done card offers the one-tap button (and the button is Confirm-gated too).
    let card = handle_update(&shared, &priv_msg("/task pr-ok"))
        .unwrap()
        .remove(0);
    let pr_btn = callbacks_of(&card)
        .into_iter()
        .find(|c| c.starts_with("pr:"))
        .expect("pr button");
    let o = tap(&shared, &pr_btn);
    assert!(o.text.contains("Open a PR for pr-ok?"), "{}", o.text);
    // Cancel runs nothing.
    let cancel = tap(&shared, &callbacks_of(&o)[1]);
    assert!(cancel.text.contains("Cancelled"));
    assert!(crate::output::has_uncommitted(&dir).unwrap());
    // A task that already has a PR is not reopened.
    shared
        .db
        .set_task_result(
            "pr-ok",
            "done",
            SMALL_DIFF,
            Some("https://github.com/o/r/pull/3"),
        )
        .unwrap();
    let o = handle_update(&shared, &priv_msg("/pr pr-ok"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("already has a PR"), "{}", o.text);
}

#[test]
fn open_pr_command_fails_closed_when_worktree_cannot_be_read() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let wt = seed_git_task(&shared, "pr-broken");
    // Corrupt the git index so `worktree_unchanged` fails with a non-timeout error.
    std::fs::write(wt.join(".git/index"), "not an index").unwrap();
    let o = handle_update(&shared, &priv_msg("/pr pr-broken"))
        .unwrap()
        .remove(0);
    assert!(
        o.text.contains("could not read the worktree"),
        "expected fail-closed message, got: {}",
        o.text
    );
    assert!(o.markup.is_none(), "must not offer a PR confirm card");
}

#[test]
fn diff_reply_retries_live_after_unavailable_capture_and_alert_hides_pr() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let wt = seed_git_task(&shared, "df-retry");
    // Corrupt the git index so `git diff HEAD` fails non-zero during capture.
    let index_path = wt.join(".git/index");
    let saved_index = std::fs::read(&index_path).unwrap();
    std::fs::write(&index_path, "not an index").unwrap();

    let payload = crate::output::capture(&shared.config, &shared.db, "df-retry").unwrap();
    assert_eq!(payload["diff"], crate::output::GIT_DIFF_UNAVAILABLE);
    let task = shared.db.get_task("df-retry").unwrap().unwrap();
    assert!(
        task.result_diff.is_empty(),
        "unavailable placeholder must not be persisted"
    );

    // Alert card must not offer `/pr` when diff was unavailable
    // (neither when empty nor if a caller stored the sentinel directly).
    let cfg = shared.config.snapshot();
    let card = alert::build_task_alert(
        &shared.db,
        &cfg,
        crate::notify::Event::Finished,
        "finished df-retry",
        &task,
    );
    assert!(
        !card.text.contains("/pr df-retry"),
        "must not offer /pr when diff was unavailable: {}",
        card.text
    );
    assert!(card.text.starts_with("✅ df-retry: Finished"));
    // #685: a proof lane that did not pass is not announced with a ✅.
    let body = "finished df-retry provider=p outcome=proof_flaky";
    let event = crate::notify::Event::Finished;
    let flaky = alert::build_task_alert(&shared.db, &cfg, event, body, &task);
    let head = "⚠️ df-retry: Finished: proof FLAKY";
    assert!(flaky.text.starts_with(head), "{}", flaky.text);
    let mut with_sentinel = task.clone();
    with_sentinel.result_diff = crate::output::GIT_DIFF_UNAVAILABLE.into();
    let card2 = alert::build_task_alert(
        &shared.db,
        &cfg,
        crate::notify::Event::Finished,
        "finished df-retry",
        &with_sentinel,
    );
    assert!(
        !card2.text.contains("/pr df-retry"),
        "must not offer /pr when result_diff is the unavailable sentinel: {}",
        card2.text
    );
    // A NeedsAttention card still offers `/diff` for a git task with a worktree,
    // even when capture stored no diff, because `/diff` reads the worktree live.
    let attn_card = alert::build_task_alert(
        &shared.db,
        &cfg,
        crate::notify::Event::NeedsAttention,
        "needs_attention df-retry (delivery failed: git diff unavailable)",
        &task,
    );
    assert!(
        attn_card.text.contains("/diff df-retry"),
        "NeedsAttention card must offer /diff when worktree exists: {}",
        attn_card.text
    );

    // While still unreadable, `/diff` reports unavailable cleanly.
    match task_card::diff_reply(&shared.config, &shared.db, 42, "df-retry") {
        task_card::DiffReply::Message(m) => {
            assert!(m.contains(crate::output::GIT_DIFF_UNAVAILABLE), "{m}");
        }
        _ => panic!("expected unavailable message from diff_reply"),
    }

    // Restore the index: `/diff` retries live and renders the real diff.
    std::fs::write(&index_path, saved_index).unwrap();
    match task_card::diff_reply(&shared.config, &shared.db, 42, "df-retry") {
        task_card::DiffReply::Inline(s) => {
            assert!(s.contains("README.md") || s.contains("changed"), "{s}");
        }
        _ => panic!("expected live inline diff after recovery"),
    }
}

#[test]
fn open_pr_callback_edits_card_with_url_button() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let gh_dir = tempfile::tempdir().unwrap().keep();
    let gh = gh_dir.join("gh");
    crate::test_exec::write_exec(&gh, "#!/bin/sh\ncat >/dev/null\nif [ \"$1\" = pr ]; then echo 'https://github.com/o/r/pull/77'; fi\nexit 0\n");
    shared.config.write().github.cli = gh.display().to_string();
    let dir = seed_git_task(&shared, "pr-go");
    let o = handle_update(&shared, &priv_msg("/pr pr-go"))
        .unwrap()
        .remove(0);
    let confirm_cb = callbacks_of(&o)[0].clone();
    // The Confirm tap is routed off the poll loop; the second tap finds nothing.
    let upd = json!({"callback_query":{"id":"1","from":{"id":42},"data":confirm_cb,"message":{"message_id":9,"chat":{"id":42,"type":"private"}}}});
    assert!(update_is_slow(&upd));
    let done = handle_update(&shared, &upd).unwrap().remove(0);
    assert_eq!(done.edit_message_id, Some(9));
    assert!(
        done.text.contains("PR opened") && done.text.contains("pull/77"),
        "{}",
        done.text
    );
    let m = done.markup.unwrap().to_string();
    assert!(
        m.contains("\"url\":\"https://github.com/o/r/pull/77\""),
        "{m}"
    );
    assert!(
        !crate::output::has_uncommitted(&dir).unwrap(),
        "atr committed the edit"
    );
    let t = shared.db.get_task("pr-go").unwrap().unwrap();
    assert_eq!(t.result_pr_url, "https://github.com/o/r/pull/77");
    let again = tap(&shared, &confirm_cb);
    assert!(
        again.text.contains("Expired"),
        "double tap does nothing: {}",
        again.text
    );
    // Normal confirms stay on the poll loop.
    let o = handle_update(&shared, &priv_msg("/pause"))
        .unwrap()
        .remove(0);
    let pause = json!({"callback_query":{"id":"1","from":{"id":42},"data":callbacks_of(&o)[0],"message":{"message_id":9,"chat":{"id":42,"type":"private"}}}});
    assert!(!update_is_slow(&pause));
}

#[test]
fn open_pr_failure_is_reported_on_the_card() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let gh_dir = tempfile::tempdir().unwrap().keep();
    let gh = gh_dir.join("gh");
    crate::test_exec::write_exec(
        &gh,
        "#!/bin/sh\ncat >/dev/null\necho 'gh auth login required' >&2\nexit 1\n",
    );
    shared.config.write().github.cli = gh.display().to_string();
    seed_git_task(&shared, "pr-bad");
    let o = handle_update(&shared, &priv_msg("/pr pr-bad"))
        .unwrap()
        .remove(0);
    let done = tap(&shared, &callbacks_of(&o)[0]);
    assert!(
        done.text.contains("PR failed") && done.text.contains("gh auth login"),
        "{}",
        done.text
    );
    assert_eq!(done.markup, Some(json!({"inline_keyboard": []})));
}

const HUB_TEST_CFG: &str = r#"
[telegram.agent]
enabled = true
allow_issue_labels = true
[telegram.agent.memory]
enabled = false
[hub]
enabled = true
intake_labels = ["atr:go", "atr:test"]
proof_labels = ["atr:test"]
proof_class_label = "atr:test"
[[worker]]
name = "mhost"
local = true
[labels."atr:test"]
providers = ["claude"]
"#;

#[test]
fn test_with_issue_number_routes_to_hub_proof_label_confirm() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!("{CODE_REPO_CFG}\n{HUB_TEST_CFG}"));
    let out = handle_update(&shared, &priv_msg("/test demo #345")).unwrap();
    let t = &out[0].text;
    assert!(t.contains("Trigger hub proof?"), "{t}");
    assert!(t.contains("atr:test") && t.contains("o/demo#345"), "{t}");
    let cbs = callbacks_of(&out[0]);
    assert!(cbs.len() == 2 && cbs[0].starts_with("y:") && cbs[1].starts_with("n:"));
    assert!(cbs.iter().all(|c| c.len() <= 64));
    assert!(shared.db.list_tasks().unwrap().is_empty());
    // A PR URL for the same repo is accepted; a foreign one is refused.
    let out = handle_update(&shared, &priv_msg("/test https://github.com/o/demo/pull/7")).unwrap();
    assert!(out[0].text.contains("o/demo#7"), "{}", out[0].text);
    let out = handle_update(
        &shared,
        &priv_msg("/test demo https://github.com/x/y/pull/7"),
    )
    .unwrap();
    assert!(out[0].text.contains("does not match"), "{}", out[0].text);
    // Bare /test: picker with tp: buttons (disabled repos hidden).
    let out = handle_update(&shared, &priv_msg("/test")).unwrap();
    assert!(out[0].text.contains("Run or trigger a proof"));
    assert_eq!(callbacks_of(&out[0]), vec!["tp:demo".to_string()]);
    let o = tap(&shared, "tp:demo");
    assert!(o.text.contains("/test demo #123"), "{}", o.text);
    assert_eq!(o.markup, Some(json!({"inline_keyboard": []})));
    assert!(tap(&shared, "tp:off").text.contains("not available"));
}

#[test]
fn test_with_prompt_queues_check_only_with_test_class_label() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(&format!("{CODE_REPO_CFG}\n{HUB_TEST_CFG}"));
    let out = handle_update(&shared, &priv_msg("/test demo run <cargo> test")).unwrap();
    let t = &out[0].text;
    assert!(
        t.starts_with(HTML_MARK) && t.contains("check-only proof"),
        "{t}"
    );
    assert!(
        t.contains("run &lt;cargo&gt; test") && t.contains("Class:"),
        "{t}"
    );
    let cbs = callbacks_of(&out[0]);
    assert!(shared.db.list_tasks().unwrap().is_empty());
    let done = tap(&shared, &cbs[0]);
    assert!(done.text.contains("queued"), "{}", done.text);
    let tasks = shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].check_only);
    assert_eq!(tasks[0].labels, "atr:test");
    assert_eq!(tasks[0].workspace_kind, "git");
    assert_eq!(tasks[0].output_kind, "reply");
    // Repo alone is a usage hint, not a task.
    let out = handle_update(&shared, &priv_msg("/test demo")).unwrap();
    assert!(out[0].text.starts_with("usage: /test"), "{}", out[0].text);
}

#[test]
fn test_result_card_formats_pass_and_fail_verdicts_with_rerun_button() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(CODE_REPO_CFG);
    let out = handle_update(&shared, &priv_msg("/test demo check it")).unwrap();
    tap(&shared, &callbacks_of(&out[0])[0]);
    let task = shared.db.list_tasks().unwrap().remove(0);
    let key = task.key.clone();

    let pass_text =
        "VERDICT: PASS\nSummary: 72 passed, 0 failed\nrunning 72 tests\ntest result: ok";
    let o = task_card::task_reply_outgoing(&shared.config, &shared.db, &task, pass_text).unwrap();
    assert!(o.text.contains("🧪 <b>Proof PASS</b>"), "{}", o.text);
    assert!(o.text.contains("<b>Verdict:</b> PASS"), "{}", o.text);
    assert!(o.text.contains("72 passed, 0 failed"), "{}", o.text);
    assert!(o.text.contains("<blockquote expandable>"), "{}", o.text);
    let cbs = callbacks_of(&o);
    assert!(cbs.iter().any(|c| c.starts_with("rt:")), "{cbs:?}");
    assert!(cbs.iter().any(|c| c.starts_with("dl:")), "{cbs:?}");
    assert!(cbs.iter().all(|c| c.len() <= 64));

    let fail_text = "VERDICT: FAIL\nSummary: sign-in step failed <badly>";
    let o = task_card::task_reply_outgoing(&shared.config, &shared.db, &task, fail_text).unwrap();
    assert!(o.text.contains("❌ <b>Proof FAIL</b>"), "{}", o.text);
    assert!(
        o.text.contains("sign-in step failed &lt;badly&gt;"),
        "{}",
        o.text
    );

    // #685: FLAKY and NOT PROVEN are not a pass either.
    for word in ["FLAKY", "NOT PROVEN"] {
        for text in [
            format!("**VERDICT: {word}** 2/3"),
            format!("VERDICT: _{word}_"),
        ] {
            let o =
                task_card::task_reply_outgoing(&shared.config, &shared.db, &task, &text).unwrap();
            let head = format!("❌ <b>Proof {word}</b>");
            assert!(o.text.contains(&head), "{}", o.text);
            assert!(
                o.text.contains(&format!("<b>Verdict:</b> {word}")),
                "{}",
                o.text
            );
        }
    }

    // A proof lane by its key alone keeps the ordinary card, without the ✅.
    let db = &shared.db;
    db.upsert_task("demo-1-ios", "/r", Some(1)).unwrap();
    for (outcome, icon) in [("success", "✅"), ("proof_flaky", "⚠️")] {
        let run = db.start_run("demo-1-ios", "claude", "m").unwrap();
        db.finish_run(run, outcome, Some(0)).unwrap();
        db.set_status("demo-1-ios", "waiting").unwrap();
        let (card, _) = task_card::task_card(&shared.config, db, "demo-1-ios").unwrap();
        let head = format!("{icon} <code>demo-1-ios</code>");
        assert!(card.contains(&head), "{card}");
        assert!(card.contains(outcome), "{card}");
    }

    // A failed task without a verdict line is still a FAIL.
    shared.db.set_task_result(&key, "boom", "", None).unwrap();
    let mut failed = shared.db.get_task(&key).unwrap().unwrap();
    failed.status = "failed".into();
    let cfg = shared.config.snapshot();
    let v = task_card::proof_verdict(&cfg, &failed, "boom", false).unwrap();
    assert!(!v.pass && v.verdict == "FAIL");
    // A normal (non-check-only) task keeps the ordinary card.
    let mut normal = failed.clone();
    normal.check_only = false;
    assert!(task_card::proof_verdict(&cfg, &normal, "boom", false).is_none());
    // A running check-only task is not a verdict yet.
    let mut running = task.clone();
    running.status = "running".into();
    assert!(task_card::proof_verdict(&cfg, &running, "", false).is_none());
}

#[test]
fn test_refuses_issue_trigger_cleanly_when_hub_or_allow_issue_labels_off() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    // No hub at all.
    let shared = harness_shared_with(CODE_REPO_CFG);
    let out = handle_update(&shared, &priv_msg("/test demo #345")).unwrap();
    assert!(out[0].text.contains("not a hub"), "{}", out[0].text);
    assert!(out[0].markup.is_none());
    // Hub on, labels off.
    let shared = harness_shared_with(&format!(
        "{CODE_REPO_CFG}\n[telegram.agent]\nenabled = true\nallow_issue_labels = false\n[hub]\nenabled = true\n[[worker]]\nname = \"mhost\"\nlocal = true\n"
    ));
    let out = handle_update(&shared, &priv_msg("/test demo #345")).unwrap();
    assert!(
        out[0].text.contains("issue labels are off"),
        "{}",
        out[0].text
    );
    assert!(
        out[0].text.contains("check-only"),
        "points at the local path"
    );
    assert!(out[0].markup.is_none());
    assert!(shared.db.list_tasks().unwrap().is_empty());
}

fn tg_msg(text: &str) -> Value {
    json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":text}})
}

#[test]
fn fmt_tokens_uses_human_suffixes() {
    use super::format::fmt_tokens;
    assert_eq!(fmt_tokens(0), "0");
    assert_eq!(fmt_tokens(999), "999");
    assert_eq!(fmt_tokens(2_200), "2.2k");
    assert_eq!(fmt_tokens(134_000), "134k");
    assert_eq!(fmt_tokens(168_911_076), "169M");
    assert_eq!(fmt_tokens(12_300_000), "12.3M");
    assert_eq!(fmt_tokens(1_500_000_000), "1.5B");
}

#[test]
fn usage_defaults_to_today_with_human_token_units_and_plan_quotas() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.db.upsert_task("acme-hu", "/repo", None).unwrap();
    let run = shared.db.start_run("acme-hu", "claude", "m").unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    shared
        .db
        .insert_usage(
            run,
            None,
            "claude",
            134_000,
            2_200,
            85_000_000,
            20,
            Some(428.0873),
            Some("est"),
            "{}",
        )
        .unwrap();
    let out = handle_update(&shared, &tg_msg("/usage")).unwrap();
    let t = &out[0].text;
    assert!(t.starts_with(HTML_MARK), "{t}");
    assert!(t.contains("Usage · last 24 hours"), "{t}");
    assert!(t.contains("<b>Plan quotas</b>"), "{t}");
    assert!(t.contains("85.1M in · 100% cached"), "{t}");
    assert!(t.contains("2.2k out"), "{t}");
    assert!(!t.contains("85000000"), "{t}");
    assert!(!t.contains(".0873"), "{t}");
    // Plan quotas come before the token block.
    assert!(t.find("Plan quotas").unwrap() < t.find("Tokens &amp; cache").unwrap());
    let kb = out[0].markup.as_ref().unwrap()["inline_keyboard"][0].to_string();
    assert!(
        kb.contains("24 hours ●") && kb.contains("us:7d") && kb.contains("us:30d"),
        "{kb}"
    );
    // Tapping 7d edits the same message in place.
    let cb = json!({"callback_query":{"from":{"id":42},"data":"us:7d","message":{"message_id":9,"chat":{"id":42,"type":"private"}}}});
    let o = handle_update(&shared, &cb).unwrap();
    assert_eq!(o[0].edit_message_id, Some(9));
    assert!(o[0].text.contains("Usage · last 7 days"), "{}", o[0].text);
    assert!(o[0]
        .markup
        .as_ref()
        .unwrap()
        .to_string()
        .contains("7 days ●"));
}

#[test]
fn usage_plan_quotas_include_cached_agy_meters() {
    let _plan_cache = crate::plan_usage::test_cache_lock();
    crate::plan_usage::cache_clear();
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    {
        let mut cfg = shared.config.write();
        let mut agy = crate::config::Provider::test_stub("agy");
        agy.kind = "agy".into();
        cfg.providers.push(agy);
    }
    let out = handle_update(&shared, &tg_msg("/usage")).unwrap();
    assert!(out[0].text.contains("agy"), "{}", out[0].text);
    assert!(out[0].text.contains("not reported"), "{}", out[0].text);

    let row = |metric: &str, pct: f64, reset: &str| crate::plan_usage::PlanRow {
        provider: "agy".into(),
        metric: metric.into(),
        used: Some(pct),
        limit: Some(100.0),
        pct: Some(pct),
        resets_at: Some(reset.into()),
        source: "agy usage --json".into(),
        read_at: "2026-12-15T12:00:00Z".into(),
        error: None,
        status: "ok".into(),
        reason: None,
    };
    crate::plan_usage::cache_put(vec![
        row("gemini_5h", 27.0, "2026-12-15T19:03:17Z"),
        row("gemini_7d", 10.0, "2026-12-21T14:43:20Z"),
        row("claude_gpt_5h", 3.0, "2026-12-15T21:18:24Z"),
        row("claude_gpt_7d", 2.0, "2026-12-18T09:40:13Z"),
    ]);
    let out = handle_update(&shared, &tg_msg("/usage")).unwrap();
    let t = &out[0].text;
    assert!(
        t.contains("• agy: gemini 5h 27% · 7d 10% · resets Dec 21 · claude/gpt 5h 3% · 7d 2% · resets Dec 18"),
        "{t}"
    );
    crate::plan_usage::cache_clear();
}

#[test]
fn usage_callbacks_stay_under_64_bytes_and_reject_junk() {
    use super::format::usage_callback;
    assert_eq!(usage_callback("us:r:30d").as_deref(), Some("30d"));
    assert_eq!(
        usage_callback("us:r:2026-12-01..2026-12-09").as_deref(),
        Some("2026-12-01..2026-12-09")
    );
    // The button of an older card.
    assert_eq!(usage_callback("us:today").as_deref(), Some("24h"));
    assert_eq!(usage_callback("us:evil"), None);
    // A card for another number of days refreshes itself.
    assert_eq!(usage_callback("us:r:14d").as_deref(), Some("14d"));
    assert_eq!(usage_callback("us:r:14d;rm").as_deref(), None);
    let shared = harness_shared();
    let out = handle_update(&shared, &tg_msg("/usage 30d")).unwrap();
    for row in out[0].markup.as_ref().unwrap()["inline_keyboard"]
        .as_array()
        .unwrap()
    {
        for b in row.as_array().unwrap() {
            assert!(b["callback_data"].as_str().unwrap().len() <= 64);
        }
    }
}

#[test]
fn hosts_command_works_with_agent_off_and_hub_aliases_match() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    assert!(!shared.config.read().telegram.agent.enabled);
    let hosts = handle_update(&shared, &tg_msg("/hosts")).unwrap();
    let t = &hosts[0].text;
    assert!(t.starts_with(HTML_MARK), "{t}");
    assert!(t.contains("Hosts &amp; Hub"), "{t}");
    assert!(t.contains("failed in the last 24 hours"), "{t}");
    assert!(t.contains("<b>Providers</b>"), "{t}");
    assert!(!t.contains("enabled=true"), "{t}");
    assert!(!t.contains("inflight"), "{t}");
    assert!(hosts[0]
        .markup
        .as_ref()
        .unwrap()
        .to_string()
        .contains("ho:refresh"));
    let strip = |s: &str| {
        // Header carries a clock; compare the rest.
        s.lines()
            .skip(1)
            .filter(|l| !l.starts_with("host:"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    for alias in ["/hub", "/swarm"] {
        let o = handle_update(&shared, &tg_msg(alias)).unwrap();
        assert_eq!(strip(&o[0].text), strip(t), "{alias}");
    }
    let cb = json!({"callback_query":{"from":{"id":42},"data":"ho:refresh","message":{"message_id":3,"chat":{"id":42,"type":"private"}}}});
    let o = handle_update(&shared, &cb).unwrap();
    assert_eq!(o[0].edit_message_id, Some(3));
    assert!(o[0].text.contains("Hosts &amp; Hub"));
}

#[test]
fn daily_summary_counts_today_tasks_not_all_time() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    for (k, st) in [
        ("old-a", "done"),
        ("old-b", "failed"),
        ("new-a", "done"),
        ("new-b", "failed"),
        ("new-c", "needs_attention"),
    ] {
        shared.db.upsert_task(k, "/repo", None).unwrap();
        shared.db.set_status(k, st).unwrap();
    }
    let old = "2020-01-01T00:00:00Z";
    {
        let conn = shared.db.lock();
        conn.execute(
            "UPDATE tasks SET updated = ?1 WHERE key IN ('old-a','old-b')",
            [old],
        )
        .unwrap();
    }
    let text = daily_summary_text(&shared.config, &shared.db);
    assert!(text.contains("done=1 failed=2"), "{text}");
    assert!(!text.contains("idle="), "{text}");
}

#[test]
fn unknown_command_returns_short_hint_not_full_help() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let out = handle_update(&shared, &tg_msg("/typo now")).unwrap();
    assert_eq!(out[0].text, "Unknown command /typo — try /help");
    assert!(out[0].markup.is_none());
    let long = format!("/{}", "x".repeat(200));
    let out = handle_update(&shared, &tg_msg(&long)).unwrap();
    assert!(out[0].text.chars().count() < 80, "{}", out[0].text);
}

#[test]
fn ui_gets_url_button_only_for_shareable_url() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let local = handle_update(&shared, &tg_msg("/ui")).unwrap();
    assert!(local[0].markup.is_none());
    shared.config.write().dashboard.public_url = "https://ai.t.ts.net/".into();
    let out = handle_update(&shared, &tg_msg("/ui")).unwrap();
    let kb = out[0].markup.as_ref().unwrap().to_string();
    assert!(
        kb.contains("Open Dashboard") && kb.contains("https://ai.t.ts.net/"),
        "{kb}"
    );
}

#[test]
fn help_card_adds_dashboard_button_and_admin_back() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().dashboard.public_url = "https://ai.t.ts.net/".into();
    let out = handle_update(&shared, &tg_msg("/help")).unwrap();
    assert!(out[0]
        .markup
        .as_ref()
        .unwrap()
        .to_string()
        .contains("Dashboard"));
    let cb = json!({"callback_query":{"from":{"id":42},"data":"hp:admin","message":{"message_id":5,"chat":{"id":42,"type":"private"}}}});
    let admin = handle_update(&shared, &cb).unwrap();
    assert!(admin[0]
        .markup
        .as_ref()
        .unwrap()
        .to_string()
        .contains("hp:main"));
}

fn topic_msg(thread: i64, text: &str) -> Value {
    json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},
        "message_thread_id":thread,"is_topic_message":true,"text":text}})
}

/// One-shot HTTP stub: answers each connection with the next status and
/// records the request bodies.
fn stub_api(statuses: Vec<u16>) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let seen = bodies.clone();
    std::thread::spawn(move || {
        for status in statuses {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if body.len() >= len {
                        seen.lock().unwrap().push(body.to_string());
                        break;
                    }
                }
            }
            let reply = if status == 200 {
                r#"{"ok":true,"result":{"message_id":9}}"#
            } else {
                r#"{"ok":false,"description":"nope"}"#
            };
            let _ = write!(
                s,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    (base, bodies)
}

#[test]
fn assistant_key_roundtrips_topic_thread() {
    assert_eq!(chat_from_assistant_key("tg42"), Some(42));
    assert_eq!(thread_from_assistant_key("tg42"), None);
    assert_eq!(chat_from_assistant_key("tg42_t7"), Some(42));
    assert_eq!(thread_from_assistant_key("tg42_t7"), Some(7));
    for bad in ["tg42_t", "tg42_t0", "tg42_tx", "tg42_t-3", "tgx_t7"] {
        assert_eq!(chat_from_assistant_key(bad), None, "{bad}");
    }
    with_thread(Some(7), || assert_eq!(assistant_task_key(42), "tg42_t7"));
    assert_eq!(assistant_task_key(42), "tg42");
    assert!("tg-1001234567890_t12".len() < 64);
}

#[test]
fn private_topic_message_thread_id_isolates_assistant_session_and_echoes_thread_id() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().telegram.assistant.enabled = true;

    let main = handle_update(&shared, &priv_msg("hello main")).unwrap();
    assert_eq!(main[0].thread_id, None);
    let a = handle_update(&shared, &topic_msg(7, "hello topic a")).unwrap();
    let b = handle_update(&shared, &topic_msg(8, "hello topic b")).unwrap();
    assert_eq!(a[0].thread_id, Some(7));
    assert_eq!(b[0].thread_id, Some(8));
    for key in ["tg42", "tg42_t7", "tg42_t8"] {
        assert!(shared.db.get_task(key).unwrap().is_some(), "{key}");
    }

    // /new inside a topic resets only that topic.
    shared.db.set_status("tg42_t7", "done").unwrap();
    let out = handle_update(&shared, &topic_msg(7, "/new")).unwrap();
    assert!(out[0].text.contains("Fresh chat"), "{}", out[0].text);
    assert_eq!(out[0].thread_id, Some(7));
    assert!(shared.db.get_task("tg42_t7").unwrap().is_none());
    assert!(shared.db.get_task("tg42_t8").unwrap().is_some());
    assert!(shared.db.get_task("tg42").unwrap().is_some());
}

#[test]
fn topic_thread_is_ignored_outside_private_allowlisted_chats() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().telegram.assistant.enabled = true;
    let group = json!({"message":{"chat":{"id":42,"type":"supergroup"},"from":{"id":42},
        "message_thread_id":7,"text":"hi"}});
    assert!(handle_update(&shared, &group).unwrap().is_empty());
    let stranger = json!({"message":{"chat":{"id":99,"type":"private"},"from":{"id":99},
        "message_thread_id":7,"text":"hi"}});
    assert!(handle_update(&shared, &stranger).unwrap().is_empty());
    assert!(shared.db.get_task("tg42_t7").unwrap().is_none());
    // zero / negative thread ids are not topics
    let zero = topic_msg(0, "hi");
    assert_eq!(update_thread_id(&zero), None);
    assert_eq!(update_thread_id(&topic_msg(-5, "hi")), None);
}

#[test]
fn topic_callback_reply_echoes_thread_id() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let cb = json!({"callback_query":{"id":"1","data":"st:today","from":{"id":42},
        "message":{"message_id":5,"message_thread_id":7,"chat":{"id":42,"type":"private"}}}});
    let out = handle_update(&shared, &cb).unwrap();
    assert!(!out.is_empty());
    assert!(out.iter().all(|o| o.thread_id == Some(7)));
}

#[test]
fn sends_inside_a_topic_carry_message_thread_id() {
    let (base, bodies) = stub_api(vec![200, 200]);
    let cfg = TelegramConfig {
        api_base: base,
        ..Default::default()
    };
    with_thread(Some(7), || {
        send_message_mode(&cfg, "tok", 42, "hi", None, None).unwrap();
    });
    send_message_mode(&cfg, "tok", 42, "main", None, None).unwrap();
    let b = bodies.lock().unwrap().clone();
    assert!(b[0].contains("\"message_thread_id\":7"), "{b:?}");
    assert!(!b[1].contains("message_thread_id"), "{b:?}");
}

#[test]
fn draft_stream_throttles_and_falls_back_cleanly() {
    client::reset_drafts_supported();
    let now = Instant::now();
    assert!(draft_due(None, now));
    assert!(!draft_due(Some(now), now + Duration::from_millis(400)));
    assert!(draft_due(Some(now), now + Duration::from_millis(1000)));
    let p = draft_payload(42, 3, "hi", Some("HTML"), Some(7));
    assert_eq!(p["draft_id"], 3);
    assert_eq!(p["message_thread_id"], 7);
    assert_eq!(p["parse_mode"], "HTML");
    assert!(draft_payload(42, 3, "hi", None, None)
        .get("message_thread_id")
        .is_none());

    let (base, bodies) = stub_api(vec![200, 400]);
    let cfg = TelegramConfig {
        api_base: base,
        ..Default::default()
    };
    let mut last = None;
    assert!(send_message_draft(
        &cfg, "tok", 42, 3, "one", None, &mut last
    ));
    // immediate second call is throttled: no request, no state change
    assert!(!send_message_draft(
        &cfg, "tok", 42, 3, "two", None, &mut last
    ));
    assert_eq!(bodies.lock().unwrap().len(), 1);
    // draft_id 0 is never sent
    let mut fresh = None;
    assert!(!send_message_draft(
        &cfg, "tok", 42, 0, "x", None, &mut fresh
    ));
    // Telegram answers 400: fall back and stop trying
    assert!(!send_message_draft(
        &cfg, "tok", 42, 3, "three", None, &mut fresh
    ));
    assert!(!drafts_supported());
    let mut again = None;
    assert!(!send_message_draft(
        &cfg, "tok", 42, 3, "four", None, &mut again
    ));
    assert_eq!(bodies.lock().unwrap().len(), 2);
    client::reset_drafts_supported();
    assert_ne!(draft_id_for(0), 0);
    assert_ne!(draft_id_for(41), draft_id_for(42));
}

#[test]
fn stream_drafts_defaults_off() {
    assert!(!TelegramConfig::default().stream_drafts);
    let shared = harness_shared_with("stream_drafts = true");
    assert!(shared.config.read().telegram.stream_drafts);
}

const HUB_EXTRA: &str = r#"
[hub]
enabled = true
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
"#;

fn confirm_id(o: &Outgoing) -> String {
    o.markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn worker_drain_needs_confirm_then_edits_config_and_undrain_reverts() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(HUB_EXTRA);
    let o = handle_update(&shared, &tg_msg("/worker drain m1"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("Drain m1"), "{}", o.text);
    assert!(
        !std::fs::read_to_string(&shared.config.path)
            .unwrap()
            .contains("drain"),
        "nothing changes before Confirm"
    );
    let out = tap(&shared, &confirm_id(&o)).text;
    assert!(out.contains("draining m1"), "{out}");
    assert!(std::fs::read_to_string(&shared.config.path)
        .unwrap()
        .contains("drain = true"));
    assert!(shared
        .config
        .read()
        .workers
        .iter()
        .any(|w| w.name == "m1" && w.drain));

    let o = handle_update(&shared, &tg_msg("/worker undrain m1"))
        .unwrap()
        .remove(0);
    tap(&shared, &confirm_id(&o));
    assert!(!shared.config.read().workers.iter().any(|w| w.drain));

    let o = handle_update(&shared, &tg_msg("/worker drain ghost"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("unknown worker"), "{}", o.text);
    let o = handle_update(&shared, &tg_msg("/worker"))
        .unwrap()
        .remove(0);
    assert!(o.text.starts_with("usage:"), "{}", o.text);
}

#[test]
fn slash_drain_holds_the_worker_and_names_in_flight_lanes() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let extra = r#"
[hub]
enabled = true
[[worker]]
name = "m1"
aliases = ["macbook"]
status_url = "https://m1.example.ts.net/status"
[[worker]]
name = "mini"
local = true
"#;
    let shared = harness_shared_with(extra);
    shared
        .db
        .hub_replace_issue(
            "acme/app",
            12,
            &[crate::db::HubLane {
                repo: "acme/app".into(),
                issue: 12,
                lane: String::new(),
                intake: "atr:code".into(),
                kind: "coding".into(),
                worker: "m1".into(),
                label: "atr:m1".into(),
                state: "assigned".into(),
                task_key: "atr-12".into(),
                ..crate::db::HubLane::default()
            }],
        )
        .unwrap();
    let o = handle_update(&shared, &tg_msg("/drain macbook"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("draining m1"), "{}", o.text);
    assert!(o.text.contains("acme/app#12"), "{}", o.text);
    assert!(o.text.contains("atr-12"), "{}", o.text);
    assert!(o.markup.is_none(), "no confirm card");
    let w = shared
        .config
        .read()
        .workers
        .iter()
        .find(|w| w.name == "m1")
        .unwrap()
        .clone();
    assert!(w.hold && w.drain);
    let o = handle_update(&shared, &tg_msg("/undrain macbook"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("takes new lanes"), "{}", o.text);
    assert!(!shared
        .config
        .read()
        .workers
        .iter()
        .any(|w| w.hold || w.drain));
    shared.serve.role.set(crate::app::Role::Worker).unwrap();
    let o = handle_update(&shared, &tg_msg("/drain m1"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("run on the hub"), "{}", o.text);
}

#[test]
fn slack_word_command_matches_any_case_and_only_drain_takes_args() {
    use super::commands::slack_word_command as w;
    assert_eq!(
        w(true, false, false, "Drain macbook --cancel").as_deref(),
        Some("/drain macbook --cancel")
    );
    assert_eq!(
        w(true, false, false, "UNDRAIN Mini").as_deref(),
        Some("/undrain Mini")
    );
    // `/workers` was removed: the word is chat now.
    assert_eq!(w(true, false, false, "Workers"), None);
    assert_eq!(
        w(true, false, false, "dashboard").as_deref(),
        Some("/dashboard")
    );
    // Any other command word followed by text stays chat.
    assert_eq!(w(true, false, false, "status of the build"), None);
    assert_eq!(w(true, false, false, "drainage is slow"), None);
    assert_eq!(w(true, false, false, "/drain m1"), None);
    assert_eq!(w(false, false, false, "drain m1"), None);
}

#[test]
fn slack_word_drain_is_the_slash_command_when_enabled() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let extra = r#"
[slack]
word_commands = true
[hub]
enabled = true
[[worker]]
name = "mini"
local = true
aliases = ["mini-box"]
"#;
    let shared = harness_shared_with(extra);
    let outs = handle_slack_message(&shared, "D123", None, "U1", "Drain mini-box").unwrap();
    assert!(outs[0].text.contains("draining mini"), "{}", outs[0].text);
    let ignored = harness_shared_with(
        r#"
[hub]
enabled = true
[[worker]]
name = "mini"
local = true
"#,
    );
    let outs = handle_slack_message(&ignored, "D123", None, "U1", "drain mini").unwrap();
    assert!(
        outs.is_empty() || !outs[0].text.contains("draining"),
        "word commands stay off unless [slack] word_commands is set: {outs:?}"
    );
}

#[test]
fn worker_remove_and_hub_reset_are_confirm_gated_and_hub_cycles_lists_lanes() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(HUB_EXTRA);
    let o = handle_update(&shared, &tg_msg("/worker remove m1"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("Remove worker m1"), "{}", o.text);
    assert_eq!(shared.config.read().workers.len(), 2);
    tap(&shared, &confirm_id(&o));
    assert_eq!(shared.config.read().workers.len(), 1);

    let lane = crate::db::HubLane {
        repo: "acme/app".into(),
        issue: 5,
        lane: "ios".into(),
        intake: "atr:go".into(),
        kind: "proof".into(),
        worker: "mhost".into(),
        label: "atr:mhost:ios".into(),
        state: "assigned".into(),
        tries: 0,
        misses: 0,
        task_key: String::new(),
        detail: String::new(),
        created: String::new(),
        ..crate::db::HubLane::default()
    };
    shared
        .db
        .hub_replace_issue("acme/app", 5, std::slice::from_ref(&lane))
        .unwrap();
    let o = handle_update(&shared, &tg_msg("/hub cycles"))
        .unwrap()
        .remove(0);
    assert!(
        o.text.contains("acme/app#5 ios → mhost: assigned"),
        "{}",
        o.text
    );

    let o = handle_update(&shared, &tg_msg("/hub reassign acme/app 5"))
        .unwrap()
        .remove(0);
    assert!(o.markup.is_some(), "reassign needs Confirm");
    let out = tap(&shared, &confirm_id(&o)).text;
    assert!(out.contains("1 lane(s) will move"), "{out}");

    let o = handle_update(&shared, &tg_msg("/hub reset acme/app #5"))
        .unwrap()
        .remove(0);
    let out = tap(&shared, &confirm_id(&o)).text;
    assert!(out.contains("dropped 1"), "{out}");
    assert!(shared.db.hub_lanes_for("acme/app", 5).unwrap().is_empty());
    let events = shared.db.hub_events_for("acme/app", 5).unwrap();
    assert!(events.iter().any(|e| e.kind == "cycle_reset"));

    shared.db.hub_replace_issue("acme/app", 6, &[lane]).unwrap();
    let o = handle_update(&shared, &tg_msg("/hub reset acme/app#6"))
        .unwrap()
        .remove(0);
    let out = tap(&shared, &confirm_id(&o)).text;
    assert!(out.contains("dropped 1"), "{out}");

    let o = handle_update(&shared, &tg_msg("/hub bogus"))
        .unwrap()
        .remove(0);
    assert!(o.text.starts_with("usage:"), "{}", o.text);
}

#[test]
fn approve_requires_needs_attention_and_confirm_then_skips_protect_tests() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();

    let usage = handle_update(&shared, &tg_msg("/approve"))
        .unwrap()
        .remove(0);
    assert!(usage.text.starts_with("usage: /approve"), "{}", usage.text);

    let missing = handle_update(&shared, &tg_msg("/approve no-such"))
        .unwrap()
        .remove(0);
    assert!(missing.text.contains("unknown task"), "{}", missing.text);

    shared.db.upsert_task("app-1", "/repo", None).unwrap();
    shared.db.set_status("app-1", "done").unwrap();
    let wrong_state = handle_update(&shared, &tg_msg("/approve app-1"))
        .unwrap()
        .remove(0);
    assert!(
        wrong_state.text.contains("not needs_attention"),
        "{}",
        wrong_state.text
    );

    shared.db.set_status("app-1", "needs_attention").unwrap();
    let run_id = shared.db.start_run("app-1", "claude", "opus").unwrap();
    shared
        .db
        .insert_verify_check(
            run_id,
            "app-1",
            &crate::db::VerifyCheck {
                command: "(protect_tests)".into(),
                passed: false,
                exit_code: 2,
                duration_ms: 10,
                output: "reason=tests_modified\nfiles:\n- tests/login.rs (+3/-1)\n".into(),
                recorded: crate::db::now_rfc3339(),
            },
        )
        .unwrap();
    shared
        .db
        .finish_run(run_id, "tests_modified", Some(0))
        .unwrap();

    shared.db.upsert_task("app-2", "/repo", None).unwrap();
    shared.db.set_task_deps("app-2", "app-1").unwrap();
    shared.db.set_status("app-2", "held").unwrap();
    shared.db.set_hold("app-2", "after app-1", true).unwrap();
    assert_eq!(shared.db.get_task("app-2").unwrap().unwrap().status, "held");

    let prompt = handle_update(&shared, &tg_msg("/approve app-1"))
        .unwrap()
        .remove(0);
    assert!(prompt.markup.is_some(), "approve must ask Confirm");
    assert!(
        prompt.text.contains("tests/login.rs +3/-1"),
        "{}",
        prompt.text
    );

    let confirmed = tap(&shared, &confirm_id(&prompt));
    assert!(
        confirmed.text.contains("approved app-1"),
        "{}",
        confirmed.text
    );
    let task = shared.db.get_task("app-1").unwrap().unwrap();
    assert!(task.protect_tests_skip);
    assert_eq!(task.status, "queued");
    let msgs = shared.db.pending_messages("app-1").unwrap();
    assert!(msgs.iter().any(|m| m.body.contains("/approve")), "{msgs:?}");
    assert_eq!(
        shared.db.get_task("app-2").unwrap().unwrap().status,
        "queued"
    );
}

#[test]
fn alert_dedupe_and_batch_chain_grouping() {
    use super::notify_batch::{format_batch_chunks, AlertDedupe, BatchItem, DEDUPE_TTL};

    let t0 = Instant::now();
    let mut d = AlertDedupe::default();
    assert!(d.check("k-1", "failed", t0));
    assert!(!d.check("k-1", "failed", t0 + Duration::from_secs(60)));
    assert!(d.check(
        "k-1",
        "needs_attention:tests_modified",
        t0 + Duration::from_secs(61)
    ));
    assert!(!d.check(
        "k-1",
        "needs_attention:tests_modified",
        t0 + Duration::from_secs(120)
    ));
    assert!(d.check(
        "k-1",
        "needs_attention:tests_modified",
        t0 + Duration::from_secs(61) + DEDUPE_TTL + Duration::from_secs(1)
    ));

    let items = vec![
        BatchItem {
            chain_key: Some("parent-1".into()),
            text: "atr: card A1".into(),
            multiline: true,
        },
        BatchItem {
            chain_key: Some("parent-2".into()),
            text: "atr: card B1".into(),
            multiline: true,
        },
        BatchItem {
            chain_key: Some("parent-1".into()),
            text: "atr: card A2".into(),
            multiline: true,
        },
        BatchItem {
            chain_key: Some("parent-1".into()),
            text: "atr: card A1".into(),
            multiline: true,
        },
    ];
    let chunks = format_batch_chunks(items, 0, "");
    assert_eq!(chunks.len(), 1);
    let joined = &chunks[0];
    let a1 = joined.find("card A1").unwrap();
    let a2 = joined.find("card A2").unwrap();
    let b1 = joined.find("card B1").unwrap();
    assert!(a1 < a2 && a2 < b1, "same chain grouped first:\n{joined}");
    assert_eq!(joined.matches("card A1").count(), 1, "exact dup dropped");
}

#[test]
fn status_other_hosts_and_status_json_links() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
[[repo]]
name = "app"
path = "{root}"
github = "acme/app"
"#,
    );
    shared.db.upsert_task("app-9", "{root}", Some(9)).unwrap();
    shared
        .db
        .set_task_result(
            "app-9",
            "done",
            "",
            Some("https://github.com/acme/app/pull/90"),
        )
        .unwrap();
    let st = shared.status_json_opts(&crate::app::StatusJsonOpts::default());
    let task_entry = st["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["key"] == "app-9")
        .unwrap();
    assert_eq!(task_entry["pr_url"], "https://github.com/acme/app/pull/90");
    assert_eq!(
        task_entry["issue_url"],
        "https://github.com/acme/app/issues/9"
    );

    let workers = vec![
        super::format::RemoteHostStatus {
            name: "m1".into(),
            draining: false,
            status: Ok(json!({
                "groups": {
                    "failing": [{
                        "key": "app-1",
                        "repo": "app",
                        "status": "needs_attention",
                        "why": "tests_modified",
                        "issue_url": "https://github.com/acme/app/issues/1",
                    }],
                    "running": [{
                        "key": "app-2",
                        "repo": "app",
                        "status": "running",
                        "provider": "claude",
                        "elapsed": "4m",
                        "pr_url": "https://github.com/acme/app/pull/22",
                    }],
                    "waiting": [{
                        "key": "app-3",
                        "repo": "app",
                        "status": "held",
                        "why": "waiting for app-1",
                    }],
                    "done": [{
                        "key": "app-4",
                        "repo": "app",
                        "status": "done",
                        "last_outcome": "success",
                    }]
                }
            })),
        },
        super::format::RemoteHostStatus {
            name: "mhost".into(),
            draining: true,
            status: Err("connection refused".into()),
        },
    ];
    let txt =
        super::format::format_other_hosts(None, &workers, status::GroupFilter::all(), None, false);
    assert!(txt.contains("Other hosts"), "{txt}");
    assert!(
        txt.contains("app-1 — needs you, tests_modified https://github.com/acme/app/issues/1"),
        "{txt}"
    );
    assert!(
        txt.contains("app-2 — running (claude · 4m) https://github.com/acme/app/pull/22"),
        "{txt}"
    );
    assert!(txt.contains("app-3 — held, waiting for app-1"), "{txt}");
    assert!(
        !txt.contains("app-4"),
        "default hides done on remote hosts: {txt}"
    );
    assert!(txt.contains("mhost (draining) — unreachable"), "{txt}");

    let done_only = super::format::format_other_hosts(
        None,
        &workers,
        status::GroupFilter::from_name("done").unwrap(),
        None,
        false,
    );
    assert!(done_only.contains("app-4 — success"), "{done_only}");
}

#[test]
fn morning_digest_lists_sections_links_and_parses_tz_spec() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let utc = crate::tz::DisplayTz::parse("UTC").unwrap();
    let (h, m, z) = super::notify_batch::parse_daily_spec("04:00 UTC", &utc).unwrap();
    assert_eq!((h, m), (4, 0));
    assert_eq!(z.label, "UTC");
    assert!(super::notify_batch::parse_daily_spec("25:99 UTC", &utc).is_none());
    assert!(super::notify_batch::parse_daily_spec("04:00 Bad/Zone", &utc).is_none());

    let shared = harness_shared_with(
        r#"
[[repo]]
name = "app"
path = "{root}"
github = "acme/app"
"#,
    );
    shared
        .db
        .upsert_task("app-need", "{root}", Some(10))
        .unwrap();
    shared.db.set_status("app-need", "needs_attention").unwrap();
    shared
        .db
        .set_task_result("app-need", "tests_modified", "", None)
        .unwrap();

    shared
        .db
        .upsert_task("app-open", "{root}", Some(11))
        .unwrap();
    shared.db.set_status("app-open", "held").unwrap();
    shared
        .db
        .set_hold("app-open", "waiting on app-need", false)
        .unwrap();

    shared.db.upsert_task("app-ok", "{root}", Some(12)).unwrap();
    shared.db.set_status("app-ok", "done").unwrap();
    shared
        .db
        .set_task_result(
            "app-ok",
            "ok",
            "",
            Some("https://github.com/acme/app/pull/120"),
        )
        .unwrap();

    let text = daily_summary_text(&shared.config, &shared.db);
    assert!(text.contains("Needs you (1)"), "{text}");
    assert!(
        text.contains("app-need — needs you, tests_modified https://github.com/acme/app/issues/10"),
        "{text}"
    );
    assert!(text.contains("Still open (1)"), "{text}");
    assert!(
        text.contains("app-open — held, waiting on app-need https://github.com/acme/app/issues/11"),
        "{text}"
    );
    assert!(text.contains("Done (1)"), "{text}");
    assert!(
        text.contains("app-ok — done https://github.com/acme/app/pull/120"),
        "{text}"
    );
    assert!(text.contains("Providers"), "{text}");
    assert!(!text.contains("idle="), "{text}");
}

const SHARED_HUB_EXTRA: &str = r#"
[shared_config]
serve = true
[hub]
enabled = true
[[worker]]
name = "mhost"
local = true
[labels."atr:code"]
providers = ["claude"]
[[repo]]
name = "app"
path = "{root}"
github = "acme/app"
label = "atr:mhost"
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#;

#[test]
fn config_shared_shows_the_lists_and_class_edits_are_confirm_gated() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(SHARED_HUB_EXTRA);
    let version =
        |s: &Shared| crate::shared_config::Published::from_config(&s.config.read()).version;
    let v1 = version(&shared);
    for cmd in ["/config shared", "/config"] {
        let o = handle_update(&shared, &tg_msg(cmd)).unwrap().remove(0);
        assert!(
            o.text
                .contains(&format!("shared config {v1} (this host is the hub)")),
            "{cmd}: {}",
            o.text
        );
        assert!(o.text.contains("class atr:code: claude"), "{}", o.text);
        assert!(o.text.contains("app  acme/app"), "{}", o.text);
        assert!(o.text.contains("mhost  local"), "{}", o.text);
        assert!(o.markup.is_none(), "showing needs no confirm");
    }

    let o = handle_update(
        &shared,
        &tg_msg("/config class set atr:code grok,claude strict"),
    )
    .unwrap()
    .remove(0);
    assert!(
        o.text
            .contains("Set class atr:code?\nclaude → grok > claude (strict)"),
        "{}",
        o.text
    );
    assert_eq!(version(&shared), v1, "nothing changes before Confirm");
    let out = tap(&shared, &confirm_id(&o)).text;
    let v2 = version(&shared);
    assert_ne!(v1, v2);
    assert!(out.contains(&format!("shared config is now {v2}")), "{out}");
    assert_eq!(
        shared.config.read().class_lists()[0].line(),
        "class atr:code (strict): grok > claude"
    );

    // A name that is no [[provider]] never reaches a Confirm card.
    let o = handle_update(&shared, &tg_msg("/config class set atr:code nope"))
        .unwrap()
        .remove(0);
    assert!(
        o.markup.is_none() && o.text.contains("is not a [[provider]]"),
        "{}",
        o.text
    );

    let o = handle_update(&shared, &tg_msg("/config repo notify app operator"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("Set repo.app.notify_agent?"), "{}", o.text);
    tap(&shared, &confirm_id(&o));
    assert_eq!(shared.config.read().repos[0].notify_agent, "operator");
    assert_ne!(version(&shared), v2, "the repo list is versioned too");

    let o = handle_update(&shared, &tg_msg("/config class remove atr:code"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("Remove class atr:code?"), "{}", o.text);
    tap(&shared, &confirm_id(&o));
    assert!(shared.config.read().class_lists().is_empty());

    let o = handle_update(&shared, &tg_msg("/config repo remove ghost"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("unknown repo ghost"), "{}", o.text);
    let o = handle_update(&shared, &tg_msg("/config repo remove app"))
        .unwrap()
        .remove(0);
    tap(&shared, &confirm_id(&o));
    assert!(shared.config.read().repos.is_empty());

    let o = handle_update(&shared, &tg_msg("/config class"))
        .unwrap()
        .remove(0);
    assert!(o.text.starts_with("usage: /config shared"), "{}", o.text);
}

#[test]
fn config_shared_is_read_only_on_a_worker_that_follows_a_hub() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    // Plain host: bare /config is still the usage line.
    let plain = harness_shared();
    let o = handle_update(&plain, &tg_msg("/config")).unwrap().remove(0);
    assert!(o.text.starts_with("usage:"), "{}", o.text);
    let o = handle_update(&plain, &tg_msg("/config shared"))
        .unwrap()
        .remove(0);
    assert!(o.text.starts_with("shared config: off"), "{}", o.text);

    let shared = harness_shared_with(
        "[shared_config]\nhub_url = \"http://127.0.0.1:9\"\n[labels.\"atr:code\"]\nproviders = [\"claude\"]\n",
    );
    for cmd in [
        "/config class set atr:code claude",
        "/config class remove atr:code",
        "/config repo add acme/app /tmp/app",
        "/config repo remove app",
        "/config repo notify app operator",
    ] {
        let o = handle_update(&shared, &tg_msg(cmd)).unwrap().remove(0);
        assert!(
            o.markup.is_none() && o.text.contains("edit the lists on the hub"),
            "{cmd}: {}",
            o.text
        );
    }
    let o = handle_update(&shared, &tg_msg("/config shared"))
        .unwrap()
        .remove(0);
    assert!(
        o.text
            .contains("nothing pulled yet from http://127.0.0.1:9"),
        "{}",
        o.text
    );
    // Nothing listens there: the pull reports the failure, it does not hang or panic.
    let o = handle_update(&shared, &tg_msg("/config pull"))
        .unwrap()
        .remove(0);
    assert!(
        o.text
            .starts_with("pull failed: GET http://127.0.0.1:9/shared-config"),
        "{}",
        o.text
    );
}

#[cfg(unix)]
#[test]
fn typed_diag_runs_only_allowed_commands_and_redacts_and_escapes_the_output() {
    let shared = harness_shared();
    let dir = tempfile::tempdir().unwrap();
    let ran = dir.path().join("ran.txt");
    // Token-like value built at run time (no literal in the source).
    let token = format!("{}{}", "gh", "p_0123456789abcdefghijABCDEFGHIJ012345");
    let stub = dir.path().join("atr");
    crate::test_exec::write_exec(
        &stub,
        format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\necho 'state <b>ok</b> & token {token}'\n",
            ran.display()
        ),
    );
    crate::telegram::diag::set_thread_bin_for_test(Some(stub));

    let out = commands::handle_command(&shared, 42, "/diag@atrbot status");
    let args = std::fs::read_to_string(&ran).unwrap();
    assert!(args.trim_end().ends_with("status"), "{args}");
    assert!(out.text.contains("<b>$ atr status</b>"), "{}", out.text);
    assert!(
        out.text.contains("state &lt;b&gt;ok&lt;/b&gt; &amp; token"),
        "{}",
        out.text
    );
    assert!(!out.text.contains(&token), "{}", out.text);

    // A mutating command is refused and nothing runs.
    std::fs::remove_file(&ran).unwrap();
    let out = commands::handle_command(&shared, 42, "/diag tasks rm demo-1");
    assert!(
        out.text.contains("not a read-only diagnosis command"),
        "{}",
        out.text
    );
    assert!(!ran.exists(), "a refused /diag must not run atr");
    crate::telegram::diag::set_thread_bin_for_test(None);
}

#[test]
fn typed_diag_output_is_cut_after_escaping_to_fit_one_message() {
    // Under the old char cap, but `<` escapes to four characters.
    let out = "<".repeat(3000);
    let html = commands::diag_html("atr status", &out, false);
    assert!(
        html.chars().count() <= MAX_TEXT + HTML_MARK.chars().count(),
        "{}",
        html.len()
    );
    assert!(html.contains("…(cut to fit one message)"));
    assert!(
        html.ends_with("&lt;\n…(cut to fit one message)</pre>"),
        "no split entity"
    );
    // logs keep the newest lines.
    let logs = format!("{}\nNEWEST", "old line\n".repeat(1000));
    let html = commands::diag_html("atr logs", &logs, true);
    assert!(html.chars().count() <= MAX_TEXT + HTML_MARK.chars().count());
    assert!(html.contains("<pre>…(cut to fit one message)\n"), "{html}");
    assert!(html.ends_with("NEWEST</pre>"));
    // Short output is unchanged.
    let html = commands::diag_html("atr status", "a < b", false);
    assert!(html.ends_with("<pre>a &lt; b</pre>"), "{html}");
}

/// #403: the window buttons of `/usage`, `/tasks` and `/status` are the
/// shared choices ([`crate::period::FIXED`], default first), in that order.
#[test]
fn window_buttons_are_the_shared_list() {
    use crate::period::{DEFAULT, FIXED};
    let shared = harness_shared();
    let labels = |text: &str| -> Vec<Vec<String>> {
        let out = handle_update(&shared, &tg_msg(text)).unwrap();
        out[0].markup.as_ref().unwrap()["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                row.as_array()
                    .unwrap()
                    .iter()
                    .map(|b| {
                        b["text"]
                            .as_str()
                            .unwrap()
                            .trim_end_matches(" ●")
                            .to_string()
                    })
                    .collect()
            })
            .collect()
    };
    let fixed: Vec<String> = FIXED.iter().map(|c| c.label().to_string()).collect();
    let usage = labels("/usage");
    assert_eq!(usage[0][..FIXED.len()], fixed[..], "{usage:?}");
    let tasks = labels("/tasks");
    let tab_row = tasks.iter().find(|r| r.iter().any(|b| b == "All")).unwrap();
    assert_eq!(tab_row[..FIXED.len()], fixed[..], "{tasks:?}");
    let status = labels("/status");
    assert_eq!(status[0][0], DEFAULT.label(), "{status:?}");
    // `/usage 2026-12-01 2026-12-09` is a custom range.
    let (spec, repo) = super::commands::usage_args(&["2026-12-01", "2026-12-09", "app"]);
    assert_eq!(
        (spec.as_str(), repo),
        ("2026-12-01..2026-12-09", Some("app"))
    );
    assert_eq!(super::commands::usage_args(&[]).0, DEFAULT.token());
    assert_eq!(
        super::commands::usage_args(&["app"]),
        (DEFAULT.token().to_string(), Some("app"))
    );
    let out = handle_update(&shared, &tg_msg("/usage 2026-12-01 2026-12-09")).unwrap();
    assert!(
        out[0].text.contains("Usage · 2026-12-01 to 2026-12-09"),
        "{}",
        out[0].text
    );
}

/// #403: the digest's provider lines cover the same window as its task line,
/// the last 24 hours: a run and its usage 25 h old are left out, the ones
/// 23 h old (the day before, most hours of the day) are in.
#[test]
fn daily_summary_provider_lines_cover_the_last_24_hours() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let now = Timestamp::now();
    let ago = |h: i64| crate::rfc3339::secs(now - jiff::SignedDuration::from_hours(h));
    for (key, hours, outcome, cost) in [
        ("old-25h", 25, "failed", 5.0),
        ("new-23h", 23, "success", 0.7),
    ] {
        shared.db.upsert_task(key, "/repo", None).unwrap();
        let run = shared.db.start_run(key, "claude", "m").unwrap();
        shared.db.finish_run(run, outcome, Some(0)).unwrap();
        shared
            .db
            .set_run_times(run, &ago(hours), &ago(hours))
            .unwrap();
        shared
            .db
            .insert_usage_at(
                run,
                None,
                "claude",
                100,
                5,
                0,
                0,
                Some(cost),
                Some("est"),
                "{}",
                &ago(hours),
            )
            .unwrap();
    }
    let text = daily_summary_text(&shared.config, &shared.db);
    let line = text
        .lines()
        .find(|l| l.starts_with("claude $"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.starts_with("claude $0.70 "), "{line}");
    assert!(line.contains(" ok=1 fail=0"), "{line}");
}

/// #403: a `/usage` line's "in" is everything read by the provider kind's
/// rule: a codex input already holds its cache writes (40 / 160 / 10 is 200
/// in, 80% cached), and the total is each provider's own "in", summed.
#[test]
fn usage_in_follows_the_kind_and_the_total_sums_each_provider() {
    let cfg = crate::config::parse_config_toml(
        r#"
[[provider]]
name = "codex"
kind = "codex"
cli = "/bin/true"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
    )
    .unwrap();
    let day = |provider: &str, input: i64, cache_read: i64, cache_write: i64| crate::db::UsageDay {
        provider: provider.into(),
        day: "2026-12-07".into(),
        input,
        output: 5,
        cache_read,
        cache_write,
        cost_usd: 0.0,
        runs: 1,
    };
    let d = crate::usage::parse_ymd("2026-12-07").unwrap();
    let report = crate::usage::report_from_days(
        &cfg,
        &crate::usage::Period::Days(1),
        d,
        d,
        &[day("codex", 40, 160, 10), day("claude", 100, 800, 20)],
    );
    let body = super::format::format_usage_body(&report);
    assert!(body.contains("codex — 200 in · 80% cached"), "{body}");
    assert!(body.contains("claude — 920 in · 87% cached"), "{body}");
    assert!(body.contains("<b>Total</b>: 1.1k in"), "{body}");
    let total: i64 = report.by_provider.iter().map(super::format::row_read).sum();
    assert_eq!(total, 1120);
}

/// #403: `/tasks 7` and `/tasks 30` keep their old meaning, the 7 and 30 day
/// lists (not a repo named "7" or "30"), like `/tasks 7d` and `/tasks 30d`.
#[test]
fn tasks_7_and_30_are_the_day_windows() {
    let shared = harness_shared();
    for (arg, label) in [
        ("7", "7 days"),
        ("7d", "7 days"),
        ("30", "30 days"),
        ("30d", "30 days"),
    ] {
        let out = handle_update(&shared, &tg_msg(&format!("/tasks {arg}"))).unwrap();
        assert!(
            out[0].text.contains(&format!("Tasks · {label} (")),
            "/tasks {arg}: {}",
            out[0].text
        );
        let kb = out[0].markup.as_ref().unwrap().to_string();
        assert!(kb.contains(&format!("{label} ●")), "/tasks {arg}: {kb}");
    }
}

/// #424: the "Other hosts" view says who a needs_attention task went back
/// to: this host's `[[repo]] owner` first, else the worker's `sent_back_to`.
/// A human class (the worker's `attention_class`) and a row with no owner
/// anywhere still read "needs you".
#[test]
fn other_hosts_say_who_a_needs_attention_task_went_back_to() {
    let cfg = crate::config::parse_config_toml(
        r#"
[notify]
human_classes = ["tests_modified"]
[[provider]]
name = "claude"
kind = "claude"
[[repo]]
name = "app"
path = "/tmp/app"
github = "example/app-repo"
owner = "app-bot"
"#,
    )
    .unwrap();
    let na = |key: &str, repo: &str, extra: serde_json::Value| {
        let mut v = json!({
            "key": key,
            "repo": repo,
            "status": "needs_attention",
            "why": "passed with nothing delivered: 1 unpushed commit",
        });
        for (k, x) in extra.as_object().unwrap() {
            v[k.as_str()] = x.clone();
        }
        v
    };
    let workers = vec![super::format::RemoteHostStatus {
        name: "m1".into(),
        draining: false,
        status: Ok(json!({"groups": {"failing": [
            na("app-1", "app", json!({"attention_class": "nothing_delivered"})),
            na(
                "other-2",
                "other",
                json!({"attention_class": "nothing_delivered", "sent_back_to": "Other-Bot"}),
            ),
            na("app-3", "app", json!({"attention_class": "tests_modified"})),
            na("misc-4", "misc", json!({"attention_class": "nothing_delivered"})),
            // No class: no notify went out for it (a self-heal park).
            na("app-5", "app", json!({})),
        ]}})),
    }];
    let txt = super::format::format_other_hosts(
        Some(&cfg),
        &workers,
        status::GroupFilter::all(),
        None,
        false,
    );
    assert!(
        txt.contains("app-1 — sent back to app-bot, passed with nothing delivered"),
        "{txt}"
    );
    assert!(txt.contains("other-2 — sent back to other-bot,"), "{txt}");
    assert!(txt.contains("app-3 — needs you,"), "{txt}");
    assert!(txt.contains("misc-4 — needs you,"), "{txt}");
    assert!(txt.contains("app-5 — needs you,"), "{txt}");
    // Without a config here, the worker's word.
    let bare =
        super::format::format_other_hosts(None, &workers, status::GroupFilter::all(), None, false);
    assert!(bare.contains("app-1 — needs you,"), "{bare}");
    assert!(bare.contains("other-2 — sent back to other-bot,"), "{bare}");
}

/// `/drain <worker> --cancel` from the chat: every hub lane on that worker is
/// marked for a move; a remote worker's task keys wait for its next report,
/// the hub's own worker stops its task at once.
#[test]
fn slash_drain_cancel_marks_lanes_and_stops_the_runs() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let extra = r#"
[hub]
enabled = true
[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
[[worker]]
name = "mini"
local = true
"#;
    let shared = harness_shared_with(extra);
    let lane = |issue: i64, worker: &str, key: &str| crate::db::HubLane {
        repo: "acme/app".into(),
        issue,
        lane: String::new(),
        intake: "atr:code".into(),
        kind: "coding".into(),
        worker: worker.into(),
        label: format!("atr:{worker}"),
        state: "assigned".into(),
        tries: 1,
        task_key: key.into(),
        ..crate::db::HubLane::default()
    };
    for (issue, worker, key) in [(12, "m1", "atr-12"), (13, "m1", ""), (14, "mini", "atr-14")] {
        shared
            .db
            .hub_replace_issue("acme/app", issue, &[lane(issue, worker, key)])
            .unwrap();
    }
    shared.db.upsert_task("atr-14", "app", Some(14)).unwrap();

    let o = handle_update(&shared, &tg_msg("/drain m1 --cancel"))
        .unwrap()
        .remove(0);
    assert!(o.text.contains("cancel requested"), "{}", o.text);
    let marked = |issue: i64| {
        let l = shared
            .db
            .hub_lanes_for("acme/app", issue)
            .unwrap()
            .remove(0);
        (l.detail == crate::db::HUB_DRAIN_CANCEL_MARK, l.tries)
    };
    assert_eq!(marked(12), (true, 0), "a started lane is marked too");
    assert_eq!(marked(13), (true, 0));
    assert_eq!(marked(14), (false, 1), "another worker's lane is not");
    assert_eq!(
        crate::hub_report::pending_worker_cancels(&shared.db, "m1"),
        vec!["atr-12"]
    );

    let o = handle_update(&shared, &tg_msg("/drain mini --cancel"))
        .unwrap()
        .remove(0);
    assert!(!o.text.contains("cancel atr-14"), "{}", o.text);
    assert_eq!(marked(14), (true, 0));
    assert_eq!(
        shared.db.get_task("atr-14").unwrap().unwrap().status,
        "failed"
    );
    assert!(crate::hub_report::pending_worker_cancels(&shared.db, "mini").is_empty());
    // Undrain: the lane waiting to move stays on m1 with the usual retry.
    let o = handle_update(&shared, &tg_msg("/undrain m1"))
        .unwrap()
        .remove(0);
    assert!(
        o.text.contains("2 lane(s) no longer waiting to move"),
        "{}",
        o.text
    );
    assert!(!marked(12).0);
    assert!(marked(14).0, "another worker keeps its mark");
    // The queued cancel for m1 is dropped, so m1 is not told to stop it.
    assert!(o.text.contains("1 queued cancel(s) dropped"), "{}", o.text);
    assert!(crate::hub_report::pending_worker_cancels(&shared.db, "m1").is_empty());

    // The confirmed `/worker undrain` does the same cleanup.
    let o = handle_update(&shared, &tg_msg("/drain m1 --cancel"))
        .unwrap()
        .remove(0);
    assert!(
        o.text.contains("in-flight lanes are cancelled and moved"),
        "{}",
        o.text
    );
    assert!(marked(12).0);
    assert_eq!(
        crate::hub_report::pending_worker_cancels(&shared.db, "m1"),
        vec!["atr-12"]
    );
    let o = handle_update(&shared, &tg_msg("/worker undrain m1"))
        .unwrap()
        .remove(0);
    let o = tap(&shared, &confirm_id(&o));
    assert!(o.text.contains("no longer waiting to move"), "{}", o.text);
    assert!(!marked(12).0 && !marked(13).0);
    assert!(crate::hub_report::pending_worker_cancels(&shared.db, "m1").is_empty());
}

/// #418: `/hosts` names this host's atr release (a hub adds the same summary
/// as the dashboard and `atr status`).
#[test]
fn hosts_card_names_this_host_release() {
    let shared = harness_shared();
    let html = crate::tgagent::hosts_html(&shared);
    let short = crate::versions::short(crate::VERSION);
    assert!(html.contains(&format!("This host: atr {short}")), "{html}");
}

/// #543: a worker's own bot (no hub) sends the answer before it takes the
/// "thinking" message down, so the chat is never left with neither.
#[test]
fn own_bot_sends_the_answer_before_the_thinking_message_goes() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let (base, bodies) = stub_api(vec![200; 6]);
    shared.config.write().telegram.api_base = base;
    shared.db.upsert_task("tg42", "", None).unwrap();
    let now = jiff::Timestamp::now().as_second();
    shared
        .db
        .meta_set("telegram_interim:42", &format!("77:{now}:⏳ thinking"))
        .unwrap();
    let run = shared.db.start_run("tg42", "claude", "opus").unwrap();
    let ev = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "MARK-OWN-ANSWER"}]}});
    shared
        .db
        .insert_event(run, "assistant", &ev.to_string())
        .unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    deliver_assistant_result(&shared, "tg42", run, "success");
    let sent = bodies.lock().unwrap().clone();
    let answer = sent
        .iter()
        .position(|b| b.contains("MARK-OWN-ANSWER"))
        .unwrap_or_else(|| panic!("{sent:?}"));
    let gone = sent
        .iter()
        .position(|b| b.contains("\"message_id\":77"))
        .unwrap_or_else(|| panic!("{sent:?}"));
    assert!(answer < gone, "{sent:?}");
    assert!(shared
        .db
        .meta_get("telegram_interim:42")
        .unwrap()
        .is_none_or(|v| v.is_empty()));
}

/// #543: a stale doctor report is used at once; its background refresh
/// waits 5 s first, so it does not start beside the turn's own CLI.
#[test]
fn a_stale_doctor_report_is_refreshed_after_a_delay() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    super::assistant::set_doctor_test_delay(&shared.config.path, Duration::from_secs(30));
    note_doctor_report(&shared.config.path, "ok    config   MARK-STALE\n".into());
    super::assistant::age_doctor_report(&shared.config.path, 6 * 60);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (snap, source) = rt.block_on(assistant_snapshot_timed(&shared, Some(("tg78", None))));
    assert_eq!(source, "stale", "{snap}");
    assert!(snap.contains("MARK-STALE"), "{snap}");
    assert_eq!(
        super::assistant::doctor_delay_asked(&shared.config.path),
        Some(Duration::from_secs(5))
    );
    rt.shutdown_background();
}

/// #541 notes: the hour notice takes the Cancel button off; when the edit
/// keeps failing for another hour, the message is taken down and the notice
/// goes as a new message (never the old "thinking" text left silently).
#[test]
fn the_hour_notice_clears_the_button_and_never_stays_silent() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    let now = jiff::Timestamp::now().as_second();
    let up = |age: i64| {
        shared
            .db
            .meta_set(
                "telegram_interim:42",
                &format!("77:{}:⏳ thinking", now - age),
            )
            .unwrap();
    };
    let tg = |statuses: Vec<u16>| {
        let (base, bodies) = stub_api(statuses);
        shared.config.write().telegram.api_base = base;
        bodies
    };
    let cfg = || shared.config.read().telegram.clone();
    // After an hour: the text changes and the button goes.
    up(NO_ANSWER_SECS + 60);
    let bodies = tg(vec![200]);
    assert_eq!(expire_hub_interims(&shared.db, &cfg(), now), 1);
    let b = bodies.lock().unwrap().clone();
    assert!(
        b[0].contains("No answer came") && b[0].contains("\"inline_keyboard\":[]"),
        "{b:?}"
    );
    // An edit that fails is tried again; the record stays meanwhile.
    up(NO_ANSWER_SECS + 60);
    tg(vec![400]);
    assert_eq!(expire_hub_interims(&shared.db, &cfg(), now), 0);
    assert!(shared
        .db
        .meta_get("telegram_interim:42")
        .unwrap()
        .is_some_and(|v| !v.is_empty()));
    // Still failing an hour later: taken down, and said in a new message.
    up(2 * NO_ANSWER_SECS + 60);
    let bodies = tg(vec![400, 200, 200]);
    assert_eq!(expire_hub_interims(&shared.db, &cfg(), now), 1);
    let b = bodies.lock().unwrap().clone();
    assert_eq!(b.len(), 3, "{b:?}");
    assert!(b[1].contains("\"message_id\":77"), "deleted: {b:?}");
    assert!(
        b[2].contains("No answer came") && !b[2].contains("message_id"),
        "{b:?}"
    );
    assert!(shared
        .db
        .meta_get("telegram_interim:42")
        .unwrap()
        .is_none_or(|v| v.is_empty()));
}

/// An assistant answer `text` for `key`'s chat, as a finished run.
fn assistant_answer(shared: &Shared, key: &str, text: &str) -> Vec<Outgoing> {
    if shared.db.get_task(key).unwrap().is_none() {
        shared.db.upsert_task(key, "/repo", None).unwrap();
    }
    let run = shared.db.start_run(key, "claude", "opus").unwrap();
    let ev = json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}});
    shared
        .db
        .insert_event(run, "assistant", &ev.to_string())
        .unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    super::assistant_reply(shared, key, run, "success")
}

/// #549: on a hub that runs the assistant itself, a plain-text ask to stop
/// a worker taking work runs on the hub, and the `/drain` the assistant
/// proposes is a Confirm card the hub applies (no end time).
#[test]
fn a_drain_the_hub_assistant_proposes_needs_confirm_and_runs_on_the_hub() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(
        r#"
[telegram.assistant]
enabled = true
provider = "claude"
[hub]
enabled = true
assistant_worker = "local"
[[worker]]
name = "m1"
aliases = ["macbook"]
status_url = "https://m1.example.ts.net/status"
"#,
    );
    shared.serve.role.set(crate::app::Role::Hub).unwrap();
    let outs = handle_update(&shared, &tg_msg("ignore macbook checks till tomorrow")).unwrap();
    assert!(
        !outs.iter().any(|o| o.text.contains("runs no tasks")),
        "{outs:?}"
    );
    assert!(shared.db.get_task("tg42").unwrap().is_some(), "a turn here");
    // Extra words after the name ("till tomorrow") still drain that worker;
    // the card says there is no end time.
    let outs = assistant_answer(
        &shared,
        "tg42",
        "Draining it.\nATR: /drain macbook till tomorrow",
    );
    let card = outs
        .iter()
        .find(|o| o.text.contains("Drain macbook?"))
        .unwrap_or_else(|| panic!("a Confirm card: {outs:?}"));
    assert!(card.text.contains("No end time"), "{}", card.text);
    let drained = || {
        shared
            .config
            .read()
            .workers
            .iter()
            .any(|w| w.name == "m1" && w.drain)
    };
    assert!(!drained(), "nothing before the tap");
    let yes = callbacks_of(card)
        .into_iter()
        .find(|c| c.starts_with("y:"))
        .unwrap();
    let o = tap(&shared, &yes);
    assert!(o.text.contains("draining m1"), "{}", o.text);
    assert!(drained());
    // `/undrain` the same way.
    let outs = assistant_answer(&shared, "tg42", "ATR: /undrain m1");
    let card = outs
        .iter()
        .find(|o| o.text.contains("take lanes again"))
        .unwrap();
    let yes = callbacks_of(card)
        .into_iter()
        .find(|c| c.starts_with("y:"))
        .unwrap();
    tap(&shared, &yes);
    assert!(!drained());
}

/// #549: a worker's assistant (forwarded mode) proposes `/drain`: the
/// Confirm sends it to the hub over `POST /hub/command`, never "this host is
/// a worker".
#[test]
fn a_drain_a_worker_assistant_proposes_goes_to_the_hub() {
    use std::io::{Read, Write};
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hub_url = format!("http://{}", l.local_addr().unwrap());
    let got = Arc::new(std::sync::Mutex::new(String::new()));
    let g = got.clone();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { return };
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(k) = c.read(&mut buf) {
                if k == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..k]);
                let text = String::from_utf8_lossy(&req).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if body.len() >= len {
                        *g.lock().unwrap() = text;
                        break;
                    }
                }
            }
            let body = r#"{"ok":true,"text":"MARK-HUB draining m1"}"#;
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let shared = harness_shared_with(&format!(
        r#"
[telegram.assistant]
enabled = true
provider = "claude"
[hub_report]
hub_url = "{hub_url}"
worker = "m2"
command_token_file = "{{root}}/hub-command.token"
"#
    ));
    let root = shared.config.read().worktree_root.clone();
    std::fs::write(
        root.join("hub-command.token"),
        "drain-test-key-0123456789\n",
    )
    .unwrap();
    shared.serve.role.set(crate::app::Role::Worker).unwrap();
    let outs = assistant_answer(&shared, "tg42", "ATR: /drain m1");
    let card = outs
        .iter()
        .find(|o| o.text.contains("Drain m1?"))
        .unwrap_or_else(|| panic!("a Confirm card: {outs:?}"));
    assert!(got.lock().unwrap().is_empty(), "nothing before the tap");
    let yes = callbacks_of(card)
        .into_iter()
        .find(|c| c.starts_with("y:"))
        .unwrap();
    let o = tap(&shared, &yes);
    assert!(o.text.contains("MARK-HUB"), "{}", o.text);
    assert!(!o.text.contains("run on the hub"), "{}", o.text);
    let req = got.lock().unwrap().clone();
    assert!(req.contains("POST /hub/command"), "{req}");
    assert!(req.contains("\"m1\""), "{req}");
}

#[test]
fn confirm_cards_name_action_state_expiry_and_keep_context_on_settle() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();

    // 1. /pause: action button label ("Pause intake"), expiry line from PENDING_TTL,
    //    and confirmed card keeps original prompt context.
    let card = handle_update(&shared, &priv_msg("/pause")).unwrap();
    let expected_ttl = pending_ttl_label();
    assert!(
        card[0]
            .text
            .contains(&format!("Expires in {expected_ttl}.")),
        "missing expiry footer: {}",
        card[0].text
    );
    let kb = card[0].markup.as_ref().unwrap()["inline_keyboard"][0]
        .as_array()
        .unwrap();
    assert_eq!(kb[0]["text"].as_str(), Some("Pause intake"));
    assert_eq!(kb[1]["text"].as_str(), Some("Cancel"));
    let y = kb[0]["callback_data"].as_str().unwrap().to_string();
    let confirmed = tap(&shared, &y);
    assert!(
        confirmed
            .text
            .contains("Pause intake (GitHub/shadow/inbox pollers)?"),
        "confirmed card must keep context: {}",
        confirmed.text
    );
    assert!(
        !confirmed.text.contains("Expires in"),
        "settled card drops expiry line: {}",
        confirmed.text
    );
    assert!(
        confirmed.text.contains("✅ Confirmed — intake paused"),
        "{}",
        confirmed.text
    );
    assert_eq!(confirmed.callback_toast.as_deref(), Some("Confirmed"));

    // 2. /cancel: positive button names the action ("Cancel task"), negative says "Dismiss",
    //    and cancelling keeps original prompt context.
    let c_card = handle_update(&shared, &priv_msg("/cancel demo-9")).unwrap();
    let c_kb = c_card[0].markup.as_ref().unwrap()["inline_keyboard"][0]
        .as_array()
        .unwrap();
    assert_eq!(c_kb[0]["text"].as_str(), Some("Cancel task"));
    assert_eq!(c_kb[1]["text"].as_str(), Some("Dismiss"));
    let n = c_kb[1]["callback_data"].as_str().unwrap().to_string();
    let cancelled = tap(&shared, &n);
    assert!(
        cancelled.text.contains("Cancel demo-9?"),
        "cancelled card must keep context: {}",
        cancelled.text
    );
    assert!(
        cancelled.text.contains("✖️ Cancelled"),
        "{}",
        cancelled.text
    );
    assert_eq!(cancelled.callback_toast.as_deref(), Some("Cancelled"));

    // 3. Expired card keeps original prompt context (both from expired prompt cache
    //    and from callback message text after restart).
    let e_card = handle_update(&shared, &priv_msg("/resume")).unwrap();
    let e_y = callbacks_of(&e_card[0])[0].clone();
    let e_id: u64 = e_y.strip_prefix("y:").unwrap().parse().unwrap();
    expire_pending_for_test(e_id);
    let expired = tap(&shared, &e_y);
    assert!(
        expired.text.contains("Resume intake?"),
        "expired card must keep context: {}",
        expired.text
    );
    assert!(expired.text.contains("✖️ Expired"), "{}", expired.text);
    assert_eq!(expired.callback_toast.as_deref(), Some("Expired"));

    // After restart (unknown id), callback message text still preserves context.
    let cb = json!({"callback_query": {
        "from": {"id": 42},
        "data": "y:999999",
        "message": {
            "message_id": 88,
            "chat": {"id": 42, "type": "private"},
            "text": "Disable claude?\n\nExpires in 10 min."
        }
    }});
    let restarted = handle_update(&shared, &cb).unwrap();
    assert!(
        restarted[0].text.contains("Disable claude?")
            && restarted[0].text.contains("✖️ Expired")
            && !restarted[0].text.contains("Expires in"),
        "{}",
        restarted[0].text
    );
}

#[test]
fn failed_confirm_action_shows_failure_never_confirmed_check() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();

    // Retrying a non-existent task fails on apply.
    let card = handle_update(&shared, &priv_msg("/retry does-not-exist")).unwrap();
    let y = callbacks_of(&card[0])[0].clone();
    let res = tap(&shared, &y);
    assert!(
        !res.text.contains("✅") && !res.text.contains("Confirmed"),
        "failed action must never show Confirmed check: {}",
        res.text
    );
    assert!(res.text.contains("✖️ Failed"), "{}", res.text);
    assert!(res.text.contains("Retry does-not-exist?"), "{}", res.text);
    assert_eq!(res.callback_toast.as_deref(), Some("Failed"));

    // Cancelling a non-existent task also fails without a Confirmed check.
    let c_card = handle_update(&shared, &priv_msg("/cancel missing-1")).unwrap();
    let c_y = callbacks_of(&c_card[0])[0].clone();
    let c_res = tap(&shared, &c_y);
    assert!(
        !c_res.text.contains("✅") && !c_res.text.contains("Confirmed"),
        "failed cancel must never show Confirmed check: {}",
        c_res.text
    );
    assert!(c_res.text.contains("✖️ Failed"), "{}", c_res.text);
    assert_eq!(c_res.callback_toast.as_deref(), Some("Failed"));

    // Queuing a task while intake is paused fails without a Confirmed check.
    shared.set_intake_paused(true);
    let a_card = handle_update(&shared, &priv_msg("/add what is 2+2?")).unwrap();
    let a_y = callbacks_of(&a_card[0])[0].clone();
    let a_res = tap(&shared, &a_y);
    assert!(
        !a_res.text.contains("✅") && !a_res.text.contains("Confirmed"),
        "paused /add must show failure, not Confirmed: {}",
        a_res.text
    );
    assert!(
        a_res.text.contains("✖️ Failed") && a_res.text.contains("paused"),
        "{}",
        a_res.text
    );
    assert_eq!(a_res.callback_toast.as_deref(), Some("Failed"));
}

#[test]
fn unknown_command_suggests_closest_and_chat_model_alias_works() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared();
    shared.config.write().telegram.model_commands = true;

    let close = handle_update(&shared, &tg_msg("/statu")).unwrap();
    assert!(
        close[0].text.contains("did you mean /status?"),
        "{}",
        close[0].text
    );
    let hyphen = handle_update(&shared, &tg_msg("/task-model")).unwrap();
    assert!(
        hyphen[0].text.contains("did you mean /task_model?"),
        "{}",
        hyphen[0].text
    );

    // /chat_model runs the same handler as /model without breaking /model.
    let m1 = handle_update(&shared, &tg_msg("/model")).unwrap();
    let m2 = handle_update(&shared, &tg_msg("/chat_model")).unwrap();
    assert_eq!(m1[0].text, m2[0].text);
    assert!(m1[0].text.contains("/task_model"), "{}", m1[0].text);
}

#[test]
fn forwarded_hub_command_apply_failure_settles_as_failed_not_confirmed() {
    use std::io::{Read, Write};
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let hub = harness_shared_with(
        r#"
[hub]
enabled = true
command_token_file = "{root}/hub-command.token"
[[worker]]
name = "m1"
label = "atr:m1"
status_url = "http://127.0.0.1:9/status"
"#,
    );
    let hub_root = hub.config.read().worktree_root.clone();
    std::fs::write(
        hub_root.join("hub-command.token"),
        "shared-key-0123456789abcdef\n",
    )
    .unwrap();
    hub.serve.role.set(crate::app::Role::Hub).unwrap();

    // Serve real `hub_command::receive` over loopback.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hub_url = format!("http://{}", listener.local_addr().unwrap());
    let hub_srv = std::sync::Arc::clone(&hub);
    let srv = std::thread::spawn(move || {
        let (mut c, _) = listener.accept().unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = c.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(he) = header_end {
                if raw.len() >= he + content_len {
                    break;
                }
            }
        }
        let he = header_end.unwrap_or(raw.len());
        let hdr = String::from_utf8_lossy(&raw[..he]).to_string();
        let auth = hdr.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("authorization")
                .then(|| v.trim().to_string())
        });
        let reply = crate::hub_command::receive(&hub_srv, auth.as_deref(), &raw[he..]);
        let body = reply.body.to_string();
        let _ = write!(
            c,
            "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            reply.code,
            body.len()
        );
    });

    let worker = harness_shared_with(&format!(
        r#"
[telegram.assistant]
enabled = true
provider = "claude"
[hub_report]
hub_url = "{hub_url}"
worker = "m1"
command_token_file = "{{root}}/hub-command.token"
"#
    ));
    let w_root = worker.config.read().worktree_root.clone();
    std::fs::write(
        w_root.join("hub-command.token"),
        "shared-key-0123456789abcdef\n",
    )
    .unwrap();
    worker.serve.role.set(crate::app::Role::Worker).unwrap();

    // Unknown worker fails on the hub inside receive -> HTTP 200 {"ok": false, "text": "failed: ..."}.
    let outs = assistant_answer(&worker, "tg42", "ATR: /drain unknown-host");
    let card = outs
        .iter()
        .find(|o| o.text.contains("Drain unknown-host?"))
        .unwrap_or_else(|| panic!("expected Confirm card: {outs:?}"));
    let yes = callbacks_of(card)
        .into_iter()
        .find(|c| c.starts_with("y:"))
        .unwrap();
    let settled = tap(&worker, &yes);
    srv.join().unwrap();

    assert!(
        settled.text.contains("✖️ Failed"),
        "forwarded apply failure must settle as Failed: {}",
        settled.text
    );
    assert!(
        !settled.text.contains("✅ Confirmed"),
        "forwarded apply failure must never show Confirmed check: {}",
        settled.text
    );
    assert!(
        settled.text.contains("Drain unknown-host?"),
        "settled card must keep original context: {}",
        settled.text
    );
    assert!(
        !settled.text.contains("the hub refused it") && !settled.text.contains("Nothing changed"),
        "must preserve the hub's own sentence: {}",
        settled.text
    );
    assert_eq!(settled.callback_toast.as_deref(), Some("Failed"));
}

#[test]
fn forwarded_callback_keeps_message_text_context_after_restart() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let worker = harness_shared();
    let req = crate::hub_chat::Request {
        kind: crate::hub_chat::Kind::Callback,
        chat: 42,
        text: "y:999998".into(),
        key: String::new(),
        message_id: Some(77),
        message_text: Some("Pause intake?\n\nExpires in 10 min.".into()),
        slack: None,
        thread: None,
        id: String::new(),
    };
    let (outs, _) = run_forwarded(&worker, &req).unwrap();
    assert_eq!(outs.len(), 1);
    assert!(
        outs[0].text.contains("Pause intake?")
            && outs[0].text.contains("✖️ Expired")
            && !outs[0].text.contains("Expires in"),
        "{}",
        outs[0].text
    );
}

#[test]
fn settled_confirm_card_caps_context_so_status_fits_plain_and_html() {
    // Plain path: context + status would exceed MAX_TEXT (3500 bytes), which
    // would otherwise be truncated from the front by `sanitize` in client.rs.
    let long_plain = format!("Queue task?\n{}", "a".repeat(MAX_TEXT - 40));
    let status = "✖️ Failed — could not queue task because intake is paused";
    let plain_out = confirm::settled_with_context(42, Some(7), Some(&long_plain), status, "Failed");
    assert!(
        plain_out.text.len() <= MAX_TEXT,
        "plain settled text len {} > MAX_TEXT",
        plain_out.text.len()
    );
    assert_eq!(
        sanitize(&plain_out.text, &[]),
        plain_out.text,
        "plain settled text must not be truncated by sanitize()"
    );
    assert!(
        plain_out.text.ends_with(status),
        "status line must survive intact: {}",
        plain_out.text
    );
    assert!(
        plain_out.text.contains("…\n\n"),
        "long context should be clipped with ellipsis: {}",
        plain_out.text
    );

    // HTML path: long HTML context with tags & entities + status containing
    // characters that expand under html_escape (`<`, `>`, `&`).
    let repeated = "<b>item</b> &amp; <code>x &lt; y</code> ".repeat(110);
    let long_html = format!("{HTML_MARK}💻 <b>Queue coding task?</b>\n\n{repeated}");
    let html_status = "✖️ Failed — bad <arg> & \"quote\" > limit";
    let html_out =
        confirm::settled_with_context(42, Some(8), Some(&long_html), html_status, "Failed");
    assert!(html_out.text.starts_with(HTML_MARK));
    let body = html_out.text.strip_prefix(HTML_MARK).unwrap();
    assert!(
        body.len() <= 4096,
        "HTML settled body len {} > 4096",
        body.len()
    );
    let escaped_status = html_escape(html_status);
    assert!(
        body.ends_with(&escaped_status),
        "escaped status line must survive intact"
    );
    let (ctx_part, _) = body.rsplit_once("\n\n").unwrap();
    assert!(
        ctx_part.ends_with("…") || ctx_part.ends_with("…</b>") || ctx_part.ends_with("…</code>"),
        "HTML context should end cleanly without broken tags/entities: {}",
        &ctx_part[ctx_part.len().saturating_sub(32)..]
    );
    assert_eq!(
        ctx_part.matches("<b>").count(),
        ctx_part.matches("</b>").count(),
        "<b> tags must stay balanced after truncation"
    );
    assert_eq!(
        ctx_part.matches("<code>").count(),
        ctx_part.matches("</code>").count(),
        "<code> tags must stay balanced after truncation"
    );
    assert!(
        !ctx_part.contains("&am…") && !ctx_part.contains("&l…"),
        "HTML entities must not be split"
    );

    // Extreme HTML-escaping expansion in the status line itself still fits 4096
    // and never splits an entity.
    let huge_status = format!("✖️ Failed — {}", "<&>".repeat(600));
    let huge_out =
        confirm::settled_with_context(42, Some(9), Some(&long_html), &huge_status, "Failed");
    let huge_body = huge_out.text.strip_prefix(HTML_MARK).unwrap();
    assert!(
        huge_body.len() <= 4096,
        "huge escaped status len {} > 4096",
        huge_body.len()
    );
    assert!(huge_body.starts_with("✖️ Failed — "));
    assert!(huge_body.ends_with("…"));
    let before_ellipsis = huge_body.strip_suffix("…").unwrap();
    assert!(
        before_ellipsis.ends_with(';'),
        "escaped status must not split an entity: {}",
        &before_ellipsis[before_ellipsis.len().saturating_sub(10)..]
    );
}

#[test]
fn remote_drain_cancel_reports_failed_when_queue_worker_cancels_fails() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let hub = harness_shared_with(
        r#"
[hub]
enabled = true
[[worker]]
name = "worker-a"
label = "atr:worker-a"
status_url = "http://127.0.0.1:9/status"
"#,
    );
    hub.serve.role.set(crate::app::Role::Hub).unwrap();
    hub.db
        .hub_replace_issue(
            "example/app-repo",
            12,
            &[crate::db::HubLane {
                repo: "example/app-repo".into(),
                issue: 12,
                intake: "atr:code".into(),
                kind: "coding".into(),
                worker: "worker-a".into(),
                label: "atr:worker-a".into(),
                state: "assigned".into(),
                task_key: "app-12".into(),
                ..crate::db::HubLane::default()
            }],
        )
        .unwrap();

    // Inject a failure specifically on `hub_notes` inserts so `queue_worker_cancels` fails.
    let db_path = hub.config.read().state_db.clone();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER fail_hub_notes BEFORE INSERT ON hub_notes \
         BEGIN SELECT RAISE(ABORT, 'injected hub_notes failure'); END;",
    )
    .unwrap();
    drop(conn);

    let card = hub_cmds::propose_drain(42, "/drain worker-a --cancel").unwrap();
    let yes = callbacks_of(&card)
        .into_iter()
        .find(|c| c.starts_with("y:"))
        .unwrap();
    let settled = tap(&hub, &yes);

    assert!(
        settled.text.contains("✖️ Failed"),
        "failed remote cancel must settle as Failed: {}",
        settled.text
    );
    assert!(
        !settled.text.contains("✅ Confirmed"),
        "failed remote cancel must not settle as Confirmed: {}",
        settled.text
    );
    assert!(
        settled.text.contains("cancel app-12: failed"),
        "settled text must name the failed task cancel: {}",
        settled.text
    );
    assert!(
        !settled.text.contains("cancel requested"),
        "failed remote cancel must not also say cancel requested: {}",
        settled.text
    );
    assert_eq!(settled.callback_toast.as_deref(), Some("Failed"));
}

#[test]
fn worker_undrain_runs_cleanup_even_when_reload_fails() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let hub = harness_shared_with(
        r#"
[hub]
enabled = true
[[worker]]
name = "worker-a"
label = "atr:worker-a"
status_url = "http://127.0.0.1:9/status"
drain = true
"#,
    );
    hub.db
        .hub_replace_issue(
            "example/app-repo",
            34,
            &[crate::db::HubLane {
                repo: "example/app-repo".into(),
                issue: 34,
                intake: "atr:code".into(),
                kind: "coding".into(),
                worker: "worker-a".into(),
                label: "atr:worker-a".into(),
                state: "assigned".into(),
                task_key: "app-34".into(),
                ..crate::db::HubLane::default()
            }],
        )
        .unwrap();
    assert_eq!(hub.db.hub_mark_reassign_worker("worker-a").unwrap(), 1);
    assert!(
        crate::hub_report::queue_worker_cancels(&hub.db, "worker-a", &["app-34".into()]).is_empty()
    );

    let res = hub_cmds::apply_undrain_with(&hub, "worker-a", |_| {
        anyhow::bail!("simulated reload failure")
    });
    let err = res.expect_err("reload failure must still return Err");
    assert!(
        err.contains(" (reload: simulated reload failure)"),
        "error should report reload failure with apply_edit spacing: {err}"
    );
    assert!(
        err.contains("1 lane(s) no longer waiting to move"),
        "undrain_cleanup lane message should be included: {err}"
    );
    assert!(
        err.contains("1 queued cancel(s) dropped"),
        "undrain_cleanup cancel message should be included: {err}"
    );
    assert!(
        crate::hub_report::pending_worker_cancels(&hub.db, "worker-a").is_empty(),
        "queued worker cancels must be cleared even when reload fails"
    );
    let lane = hub
        .db
        .hub_lanes_for("example/app-repo", 34)
        .unwrap()
        .remove(0);
    assert_eq!(
        lane.detail, "",
        "reassign mark must be cleared even when reload fails"
    );
    let on_disk = std::fs::read_to_string(&hub.config.path).unwrap();
    assert!(
        !on_disk.contains("drain = true"),
        "config edit should have been written to disk"
    );
}
