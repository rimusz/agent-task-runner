//! Telegram agent. New tests only. With the agent off, prompt bytes, `/add`
//! summaries, status text, doctor, and dashboard JSON match today.

use super::*;
use crate::app::Shared;
use crate::config::{Config, Provider};
use crate::prompt::{self, VARIABLE_MARKER};
use crate::telegram::{self, handle_update};
use jiff::{SignedDuration, Timestamp};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::Arc;

fn shared_with(extra: &str) -> Arc<Shared> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().display().to_string();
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
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#,
        db = dbp.display(),
        extra = extra.replace("{root}", &root),
    );
    fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let path = dir.path().join("c.toml");
    fs::write(&path, &cfg).unwrap();
    let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
    let parsed = Config::from_raw(raw).unwrap();
    let shared = Shared::from_config(path, parsed).unwrap();
    std::mem::forget(dir);
    shared
}

fn msg(text: &str) -> Value {
    json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":text}})
}

fn press(shared: &Shared, out: &telegram::Outgoing) -> Vec<telegram::Outgoing> {
    let data = out.markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    let cb = json!({"callback_query":{"from":{"id":42},"data":data,"message":{"chat":{"id":42,"type":"private"}}}});
    handle_update(shared, &cb).unwrap()
}

fn prefix_of(cfg: &Config) -> String {
    let provider = Provider::test_stub("grok");
    let mut prefix = prompt::assemble_stable_with(cfg, &provider, &cfg.repo_path, None);
    telegram::extend_assistant_prefix(cfg, &mut prefix);
    prefix
}

fn agent_toml(mem_extra: &str) -> String {
    format!(
        r#"
[telegram.assistant]
enabled = true
providers = ["grok", "claude"]
[telegram.agent]
enabled = true
name = "the operator"
personality = "short and direct"
[telegram.agent.memory]
enabled = true
dir = "{{root}}/mem"
max_inject_chars = 12000
log_days = 7
{mem_extra}
[[repo]]
name = "demo"
path = "{{root}}"
github = "acme/demo"
enabled = true
[labels."atr:test"]
providers = ["claude"]
[labels."atr:code"]
providers = ["grok"]
"#
    )
}

#[test]
fn agent_off_matches_today() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with("");
    let cfg = shared.config.snapshot();
    assert!(!cfg.telegram.agent.enabled);
    let provider = Provider::test_stub("grok");
    let mut bare = prompt::assemble_stable_with(&cfg, &provider, &cfg.repo_path, None);
    bare.push_str(&telegram::assistant_stable_suffix());
    assert_eq!(prefix_of(&cfg), bare, "agent off: prefix bytes unchanged");
    assert!(!prefix_of(&cfg).contains("friendly operator for the owner"));

    let upd = msg("/add demo say hello");
    let out = handle_update(&shared, &upd).unwrap();
    assert!(out[0].text.contains("Queue this task?"), "{}", out[0].text);
    assert!(!out[0].text.contains("\nlabels:"), "{}", out[0].text);

    let help = handle_update(&shared, &msg("/hub")).unwrap();
    assert!(!help[0].text.contains("swarm:"), "{}", help[0].text);
    assert!(!help[0].text.contains("Agent\n"), "{}", help[0].text);

    let status = crate::app::format_status_table(&shared, None);
    assert!(!status.contains("telegram agent:"), "{status}");
    assert!(doctor_check(&cfg).is_none());
    assert!(shared.status_json().get("telegram_agent").is_none());
    let dash = crate::dashboard::snapshot(&shared);
    assert!(dash.get("telegram_agent").is_none(), "{dash}");
}

#[test]
fn name_and_persona_stay_in_the_stable_prefix() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    let prefix = prefix_of(&cfg);
    assert!(prefix.contains("Name: the operator"), "{prefix}");
    assert!(prefix.contains("short and direct"), "{prefix}");
    assert!(!prefix.contains(VARIABLE_MARKER));
    // #400 prompt caching: the same memory gives the same bytes every turn.
    let hash = prompt::hash_prefix(&prefix);
    assert_eq!(prompt::hash_prefix(&prefix_of(&cfg)), hash);
    // A MEMORY.md change moves the prefix once, then it is stable again.
    memory::remember(&cfg, "likes tea").unwrap();
    let after = prefix_of(&cfg);
    assert_ne!(prompt::hash_prefix(&after), hash);
    assert!(
        after.contains("## Memory (atr)") && after.contains("likes tea"),
        "{after}"
    );
    assert_eq!(
        prompt::hash_prefix(&prefix_of(&cfg)),
        prompt::hash_prefix(&after)
    );
    // The turn log changes every turn: never in the prefix.
    memory::log_turn(&cfg, "grok", "hello", "hi there", "", "").unwrap();
    assert_eq!(
        prompt::hash_prefix(&prefix_of(&cfg)),
        prompt::hash_prefix(&after)
    );

    let rendered = format!("{after}{VARIABLE_MARKER}\n\n## Messages\nhello\n");
    let tail = variable_tail(&shared, &shared.config.snapshot(), "tg42");
    assert!(tail.contains("## Recent turns (atr log)"), "{tail}");
    assert!(tail.contains("## atr status (live)"), "{tail}");
    assert!(
        !tail.contains("likes tea"),
        "facts are not repeated per turn: {tail}"
    );
    let injected = crate::task::insert_before_messages(&rendered, &tail);
    let (head, rest) = prompt::split_variable(&injected).unwrap();
    assert_eq!(prompt::hash_prefix(head), prompt::hash_prefix(&after));
    assert!(rest.contains("hi there"), "{rest}");
    assert!(!head.contains("## Recent turns"));
    assert!(!head.contains("## atr status (live)"));

    let bare = shared_with("");
    let off = bare.config.snapshot();
    assert!(stable_instructions(&off).contains("friendly operator for the owner"));
}

#[test]
fn memory_init_permissions_and_injection_cap() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(
        r#"
[telegram.agent]
enabled = true
name = "the operator"
[telegram.agent.memory]
enabled = true
dir = "{root}/mem"
max_inject_chars = 90
log_days = 7
"#,
    );
    let cfg = shared.config.snapshot();
    let dir = memory::ensure(&cfg).unwrap();
    let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "memory dir mode {mode:o}");
    let mem = dir.join("MEMORY.md");
    let fmode = fs::metadata(&mem).unwrap().permissions().mode() & 0o777;
    assert_eq!(fmode, 0o600, "MEMORY.md mode {fmode:o}");
    assert!(dir.join(".git").is_dir());
    let remote = Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["remote"])
        .output()
        .unwrap();
    assert!(remote.status.success());
    assert!(String::from_utf8_lossy(&remote.stdout).trim().is_empty());
    let head = Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(
        head.status.success(),
        "{}",
        String::from_utf8_lossy(&head.stderr)
    );

    memory::remember(&cfg, &format!("OLD {}", "x".repeat(400))).unwrap();
    memory::remember(&cfg, "NEWFACT-UNIQUE").unwrap();
    let block = memory::inject_block(&cfg);
    assert!(block.contains("NEWFACT-UNIQUE"), "{block}");
    assert!(!block.contains("OLD "), "{block}");
    assert!(block.contains("…[truncated]"), "{block}");
    let at = block.find("## Memory (atr)").unwrap();
    assert!(block[at..].contains("NEWFACT-UNIQUE"));
}

#[test]
fn remember_forget_and_secret_refusal() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    let out = handle_update(&shared, &msg("/remember likes tea")).unwrap();
    assert!(out[0].text.contains("remembered"), "{}", out[0].text);
    assert!(out[0].markup.is_none());
    assert_eq!(memory::fact_count(&cfg), 1);

    let atr = extra_commands("noted\nATR: /remember ships on Fridays\n");
    assert_eq!(atr, vec!["/remember ships on Fridays".to_string()]);
    let saved = try_pages(&shared, 42, &atr[0]).unwrap();
    assert!(saved[0].text.contains("remembered"), "{}", saved[0].text);
    assert_eq!(memory::fact_count(&cfg), 2);

    let secret = "ghp_abcdefghijklmnopqrstuvwxyz";
    let refused = handle_update(&shared, &msg(&format!("/remember token {secret}"))).unwrap();
    assert!(
        refused[0].text.contains("looks like a secret"),
        "{}",
        refused[0].text
    );
    let mem = fs::read_to_string(cfg.telegram.agent.memory.dir.join("MEMORY.md")).unwrap();
    assert!(!mem.contains("ghp_"), "{mem}");
    assert_eq!(memory::fact_count(&cfg), 2);

    let ask = handle_update(&shared, &msg("/forget 1")).unwrap();
    assert!(ask[0].markup.is_some(), "forget needs Confirm");
    assert_eq!(memory::fact_count(&cfg), 2);
    let done = press(&shared, &ask[0]);
    assert!(done[0].text.contains("forgot 1"), "{}", done[0].text);
    assert_eq!(memory::fact_count(&cfg), 1);
    let left = fs::read_to_string(cfg.telegram.agent.memory.dir.join("MEMORY.md")).unwrap();
    assert!(left.contains("ships on Fridays"), "{left}");
    assert!(!left.contains("likes tea"), "{left}");
}

#[test]
fn turn_log_redacts_secrets() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    let secret = "ghp_abcdefghijklmnopqrstuvwxyz";
    memory::log_turn(
        &cfg,
        "grok",
        &format!("use {secret} please"),
        "ok",
        "-",
        "-",
    )
    .unwrap();
    let day = Timestamp::now().strftime("%Y-%m-%d").to_string();
    let log = fs::read_to_string(
        cfg.telegram
            .agent
            .memory
            .dir
            .join("log")
            .join(format!("{day}.md")),
    )
    .unwrap();
    assert!(!log.contains("ghp_"), "{log}");
    assert!(log.contains("provider=grok"), "{log}");
    assert!(log.contains("***"), "{log}");
}

#[test]
fn add_labels_show_class_list_and_refuse_two() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let bad = handle_update(
        &shared,
        &msg("/add demo --labels atr:test,atr:code fix the flake"),
    )
    .unwrap();
    assert!(
        bad[0].text.contains("more than one class label"),
        "{}",
        bad[0].text
    );
    assert!(bad[0].markup.is_none());
    assert!(shared.db.list_tasks().unwrap().is_empty());

    let ok = handle_update(&shared, &msg("/add demo --labels atr:test run the proof")).unwrap();
    assert!(ok[0].markup.is_some(), "{}", ok[0].text);
    assert!(ok[0].text.contains("labels: atr:test"), "{}", ok[0].text);
    assert!(ok[0].text.contains("class atr:test:"), "{}", ok[0].text);
    assert!(
        shared.db.list_tasks().unwrap().is_empty(),
        "Confirm has not queued"
    );

    let plain = handle_update(&shared, &msg("/add demo just talk")).unwrap();
    assert!(!plain[0].text.contains("\nlabels:"), "{}", plain[0].text);
}

#[test]
fn label_gating_and_one_gh_edit() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let off = shared_with(
        r#"
[telegram.agent]
enabled = true
allow_issue_labels = false
[hub]
enabled = true
[[worker]]
name = "mhost"
local = true
"#,
    );
    let refused = handle_update(&off, &msg("/label app-repo 350 atr:go")).unwrap();
    assert!(
        refused[0].text.contains("issue labels are off"),
        "{}",
        refused[0].text
    );
    assert!(refused[0].markup.is_none());

    let no_hub = shared_with(
        r#"
[telegram.agent]
enabled = true
allow_issue_labels = true
[hub]
enabled = false
"#,
    );
    let refused = handle_update(&no_hub, &msg("/label app-repo 350 atr:go")).unwrap();
    assert!(refused[0].text.contains("not a hub"), "{}", refused[0].text);

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("gh.log");
    let labels = dir.path().join("labels.json");
    fs::write(&labels, "{\"labels\":[]}\n").unwrap();
    let script = dir.path().join("fake-gh");
    crate::test_exec::write_exec(&script, format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = issue ] && [ \"$2\" = view ]; then cat '{}'; exit 0; fi\nif [ \"$1\" = issue ] && [ \"$2\" = edit ]; then exit 0; fi\necho unexpected >&2\nexit 1\n",
            log.display(),
            labels.display()
        ));
    let shared = shared_with(
        r#"
[telegram.agent]
enabled = true
allow_issue_labels = true
[telegram.agent.memory]
enabled = false
[hub]
enabled = true
intake_labels = ["atr:go"]
[[worker]]
name = "mhost"
local = true
[[repo]]
name = "app-repo"
path = "{root}"
github = "acme/app-repo"
enabled = true
[labels."atr:code"]
providers = ["claude"]
"#,
    );
    shared.config.write().github.cli = script.display().to_string();
    let bad_label = handle_update(&shared, &msg("/label app-repo 350 bug")).unwrap();
    assert!(
        bad_label[0].text.contains("not a hub intake label"),
        "{}",
        bad_label[0].text
    );

    fs::write(&labels, "{\"labels\":[{\"name\":\"atr:code\"}]}\n").unwrap();
    let ask = handle_update(&shared, &msg("/label app-repo 350 atr:go")).unwrap();
    assert!(ask[0].markup.is_some(), "{}", ask[0].text);
    assert!(!log.exists(), "no gh call before Confirm");
    let done = press(&shared, &ask[0]);
    assert!(done[0].text.contains("already has"), "{}", done[0].text);
    let calls = fs::read_to_string(&log).unwrap();
    assert!(calls.contains("issue view"), "{calls}");
    assert!(!calls.contains("issue edit"), "{calls}");

    fs::write(&labels, "{\"labels\":[]}\n").unwrap();
    fs::write(&log, "").unwrap();
    let ask = handle_update(&shared, &msg("/label app-repo 350 atr:go")).unwrap();
    let done = press(&shared, &ask[0]);
    assert!(done[0].text.contains("labelled"), "{}", done[0].text);
    let calls = fs::read_to_string(&log).unwrap();
    assert_eq!(calls.matches("issue edit").count(), 1, "{calls}");
    assert_eq!(calls.matches("issue view").count(), 1, "{calls}");
    std::mem::forget(dir);
}

#[test]
fn terminal_task_logs_once() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    shared
        .db
        .upsert_task("k-term", &cfg.repo_path.display().to_string(), None)
        .unwrap();
    shared.db.set_status("k-term", "failed").unwrap();
    shared
        .db
        .set_task_result("k-term", "boom summary", "", None)
        .unwrap();
    memory::note_queued(&cfg, "k-term").unwrap();
    on_notify_tick(&shared.config, &shared.db);
    let day = Timestamp::now().strftime("%Y-%m-%d").to_string();
    let path = cfg
        .telegram
        .agent
        .memory
        .dir
        .join("log")
        .join(format!("{day}.md"));
    let log = fs::read_to_string(&path).unwrap();
    assert!(log.contains("task k-term failed"), "{log}");
    assert!(log.contains("boom summary"), "{log}");
    on_notify_tick(&shared.config, &shared.db);
    let again = fs::read_to_string(&path).unwrap();
    assert_eq!(again.matches("task k-term failed").count(), 1, "{again}");
}

#[test]
fn a_task_queued_from_a_roster_chat_is_remembered_by_its_bot() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(
        "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\nmemory_dir = \"{root}/alpha-mem\"\n",
    ));
    let cfg = shared.config.snapshot();
    let root = cfg.worktree_root.clone();
    shared
        .db
        .upsert_task("k-alpha", &cfg.repo_path.display().to_string(), None)
        .unwrap();
    // As `/add` from chat 7 does: the session key picks the bot.
    note_queued(&shared.config, "tg7", "k-alpha");
    let alpha = fs::read_to_string(root.join("alpha-mem").join("queued.json")).unwrap();
    assert!(alpha.contains("k-alpha"), "{alpha}");
    let default = fs::read_to_string(root.join("mem").join("queued.json")).unwrap_or_default();
    assert!(!default.contains("k-alpha"), "{default}");

    shared.db.set_status("k-alpha", "failed").unwrap();
    shared
        .db
        .set_task_result("k-alpha", "alpha summary", "", None)
        .unwrap();
    on_notify_tick(&shared.config, &shared.db);
    let day = Timestamp::now().strftime("%Y-%m-%d").to_string();
    let log =
        fs::read_to_string(root.join("alpha-mem").join("log").join(format!("{day}.md"))).unwrap();
    assert!(log.contains("task k-alpha failed"), "{log}");
    let default_log = fs::read_to_string(root.join("mem").join("log").join(format!("{day}.md")))
        .unwrap_or_default();
    assert!(!default_log.contains("k-alpha"), "{default_log}");
}

#[test]
fn hub_swarm_status_cap_and_stale_cache() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(
        r#"
[telegram.agent]
enabled = true
name = "the operator"
status_inject_chars = 80
[hub]
enabled = true
[[worker]]
name = "mhost"
local = true
"#,
    );
    let worker = status::PolledWorker {
        name: "mhost".into(),
        reachable: true,
        healthy: true,
        running: vec![("job1".into(), "grok".into())],
        runner_lock: "held".into(),
        capabilities: "ios".into(),
        why: String::new(),
        memory: Some("13.1 of 48 GB available (27%)".into()),
    };
    let at = Timestamp::now()
        .checked_sub(SignedDuration::from_mins(6))
        .unwrap();
    status::with_worker_cache_for_test(at, vec![worker], || {
        let hub = handle_update(&shared, &msg("/hub")).unwrap();
        let text = hub
            .iter()
            .map(|o| o.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Queue:"), "{text}");
        assert!(text.contains("Providers"), "{text}");
        assert!(!text.contains("enabled=true"), "{text}");
        let swarm = handle_update(&shared, &msg("/swarm")).unwrap();
        let text = swarm
            .iter()
            .map(|o| o.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("🟡 mhost"), "{text}");
        assert!(text.contains("job1</code> (grok)"), "{text}");
        assert!(
            text.contains("lock held · 13.1 of 48 GB available (27%)"),
            "{text}"
        );
        assert!(text.contains("older than 5 min"), "{text}");
        let live = status::live_block(&shared);
        assert!(
            live.chars().count() <= 80,
            "{} chars: {live}",
            live.chars().count()
        );
        assert!(live.contains("…[truncated]") || live.chars().count() <= 80);
    });

    let who = handle_update(&shared, &msg("/whoami")).unwrap();
    assert!(who[0].text.contains("the operator"), "{}", who[0].text);
    assert!(who[0].text.contains("memory: off"), "{}", who[0].text);
}

#[test]
fn memory_show_numbers_facts_with_short_dates() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    memory::ensure(&cfg).unwrap();
    let path = cfg.telegram.agent.memory.dir.join("MEMORY.md");
    fs::write(
        &path,
        "# Memory\n- 2026-11-28T10:00:00Z Default app-team proofs\n- 2026-12-01T10:00:00Z Prefer short diffs\n",
    )
    .unwrap();
    let out = handle_update(&shared, &msg("/memory")).unwrap();
    assert!(
        out[0].text.contains("1. Nov 28 — Default app-team proofs"),
        "{}",
        out[0].text
    );
    assert!(
        out[0].text.contains("2. Dec 1 — Prefer short diffs"),
        "{}",
        out[0].text
    );
    assert!(!out[0].text.contains("2026-12-01T"), "{}", out[0].text);
    let data = out[0].markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    assert_eq!(data, "mf:1");
    assert!(data.len() <= 64);
    let ask = handle_update(
        &shared,
        &json!({"callback_query":{"from":{"id":42},"data":data,"message":{"message_id":4,"chat":{"id":42,"type":"private"}}}}),
    )
    .unwrap();
    assert!(ask[0].markup.is_some(), "forget stays Confirm-gated");
    assert_eq!(memory::fact_count(&cfg), 2);
}

#[test]
fn status_and_doctor_lines_when_enabled() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    memory::remember(&cfg, "one fact").unwrap();
    let line = status_line(&cfg).unwrap();
    assert!(
        line.starts_with("telegram agent: on (the operator, memory "),
        "{line}"
    );
    assert!(line.contains("1 facts, 7 log days"), "{line}");
    let status = crate::app::format_status_table(&shared, None);
    assert!(status.contains(&line), "{status}");
    let check = doctor_check(&cfg).unwrap();
    assert_eq!(check.name, "telegram agent");
    assert_eq!(check.status, crate::doctor::Status::Ok);
    fs::set_permissions(
        &cfg.telegram.agent.memory.dir,
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let check = doctor_check(&cfg).unwrap();
    assert_eq!(check.status, crate::doctor::Status::Warn);
    assert!(check.hint.unwrap().contains("chmod 700"));
    let dash = crate::dashboard::snapshot(&shared);
    let field = &dash["telegram_agent"];
    assert_eq!(field["name"], "the operator");
    assert_eq!(field["facts"], 1);
    assert_eq!(field["memory"], true);
    assert!(!dash.to_string().contains("one fact"), "{dash}");
}

#[test]
fn soul_md_is_seeded_editable_after_confirm_and_in_the_prefix() {
    // #400: SOUL.md in the memory dir is the persona from the first turn on.
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    let ws = telegram::ensure_assistant_repo(&cfg).unwrap();
    let soul = cfg.telegram.agent.memory.dir.join("SOUL.md");
    let seeded = fs::read_to_string(&soul).unwrap();
    assert!(seeded.contains("short and direct"), "{seeded}");
    let readme = fs::read_to_string(ws.join("README.md")).unwrap();
    assert!(readme.contains("ATR: /diag"), "{readme}");
    assert!(readme.contains("ATR: /soul add"), "{readme}");
    let before = prompt::hash_prefix(&prefix_of(&cfg));

    let shown = handle_update(&shared, &msg("/soul")).unwrap();
    assert!(
        shown[0].text.contains("short and direct"),
        "{}",
        shown[0].text
    );

    let ask = handle_update(&shared, &msg("/soul add Always name the task key.")).unwrap();
    assert!(ask[0].markup.is_some(), "a SOUL change needs Confirm");
    assert!(!fs::read_to_string(&soul).unwrap().contains("task key"));
    let done = press(&shared, &ask[0]);
    assert!(
        done[0].text.contains("added to SOUL.md"),
        "{}",
        done[0].text
    );
    assert!(fs::read_to_string(&soul)
        .unwrap()
        .contains("Always name the task key."));
    // The persona is in the stable prefix, so the next turn starts fresh.
    let prefix = prefix_of(&cfg);
    assert!(prefix.contains("Always name the task key."), "{prefix}");
    assert_ne!(prompt::hash_prefix(&prefix), before);

    // The assistant may only propose it; the owner still confirms.
    let cmds = extra_commands("ok\nATR: /soul set Be terse.\n");
    assert_eq!(cmds, vec!["/soul set Be terse.".to_string()]);
    let proposed = try_pages(&shared, 42, &cmds[0]).unwrap();
    assert!(proposed[0].markup.is_some());
    let done = press(&shared, &proposed[0]);
    assert!(done[0].text.contains("replaced"), "{}", done[0].text);
    assert_eq!(fs::read_to_string(&soul).unwrap(), "# Soul\n\nBe terse.\n");

    let secret = handle_update(
        &shared,
        &msg("/soul add key ghp_abcdefghijklmnopqrstuvwxyz"),
    )
    .unwrap();
    assert!(
        secret[0].text.contains("looks like a secret"),
        "{}",
        secret[0].text
    );
    assert!(secret[0].markup.is_none());
}

#[test]
fn topic_notes_are_dated_and_injected() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    let out = handle_update(&shared, &msg("/note hub drain a worker before its upgrade")).unwrap();
    assert!(out[0].text.contains("noted in hub.md"), "{}", out[0].text);
    let file = fs::read_to_string(cfg.telegram.agent.memory.dir.join("hub.md")).unwrap();
    let today = Timestamp::now().strftime("%Y-%m-%d").to_string();
    assert!(
        file.contains(&format!("- {today} drain a worker before its upgrade")),
        "{file}"
    );
    let block = memory::inject_block(&cfg);
    assert!(block.contains("### Topics"), "{block}");
    assert!(block.contains("hub (hub.md)"), "{block}");
    for bad in ["/note Hub x", "/note soul x", "/note ../x y", "/note hub"] {
        let r = handle_update(&shared, &msg(bad)).unwrap();
        assert!(
            r[0].text.starts_with("usage") || r[0].text.contains("nothing to remember"),
            "{bad}: {}",
            r[0].text
        );
    }
    assert!(!cfg.telegram.agent.memory.dir.join("soul.md").exists());
}

fn git_in(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A bare "brain" repo with `rulings/team.md`, plus a working clone to push from.
fn brain_upstream(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let bare = root.join("brain.git");
    let work = root.join("brain-work");
    fs::create_dir_all(&work).unwrap();
    git_in(
        root,
        &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
    );
    git_in(&work, &["init", "-q", "-b", "main"]);
    fs::create_dir_all(work.join("rulings")).unwrap();
    fs::write(work.join("rulings/team.md"), "- Merge only on green CI.\n").unwrap();
    fs::write(work.join("README.md"), "outside the subdir\n").unwrap();
    git_in(&work, &["add", "-A"]);
    git_in(&work, &["commit", "-qm", "init"]);
    git_in(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git_in(&work, &["push", "-q", "origin", "main"]);
    (bare, work)
}

#[test]
fn shared_brain_pulls_injects_and_writes_back_only_after_confirm() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    brain::reset_state_for_test();
    let up = tempfile::tempdir().unwrap();
    let (bare, work) = brain_upstream(up.path());
    let shared = shared_with(&agent_toml(&format!(
        "[telegram.agent.shared_brain]\nsource = \"{}\"\nsubdir = \"rulings\"\n",
        bare.display()
    )));
    let cfg = shared.config.snapshot();
    let b = &cfg.telegram.agent.shared_brain;
    assert_eq!(b.branch, "main");
    // Nothing cloned yet: no block, no error, the turn is not blocked.
    assert!(brain::context_block(&cfg).is_empty());
    assert!(brain::sync(b).is_ok());
    let block = brain::context_block(&cfg);
    assert!(block.contains("## Shared brain"), "{block}");
    assert!(block.contains("Merge only on green CI."), "{block}");
    assert!(!block.contains("outside the subdir"), "{block}");
    assert!(prefix_of(&cfg).contains("Merge only on green CI."));
    assert!(!variable_tail(&shared, &shared.config.snapshot(), "tg42")
        .contains("Merge only on green CI."));
    assert!(prefix_of(&cfg).contains("Propose a lasting ruling"));

    // Upstream moves on: the next pull follows it.
    fs::write(
        work.join("rulings/hub.md"),
        "- Drain a worker before its upgrade.\n",
    )
    .unwrap();
    git_in(&work, &["add", "-A"]);
    git_in(&work, &["commit", "-qm", "hub"]);
    git_in(&work, &["push", "-q", "origin", "main"]);
    brain::sync(b).unwrap();
    assert!(brain::context_block(&cfg).contains("Drain a worker"));

    // Write-back needs Confirm, then one commit lands upstream.
    let ask = handle_update(
        &shared,
        &msg("/brain note team.md Review lanes are information only."),
    )
    .unwrap();
    assert!(ask[0].markup.is_some(), "write-back needs Confirm");
    let done = press(&shared, &ask[0]);
    assert!(done[0].text.contains("pushed"), "{}", done[0].text);
    git_in(&work, &["pull", "-q", "origin", "main"]);
    let team = fs::read_to_string(work.join("rulings/team.md")).unwrap();
    assert!(
        team.contains("Review lanes are information only."),
        "{team}"
    );

    // No secrets, no paths outside the brain.
    let r = handle_update(
        &shared,
        &msg("/brain note team.md ghp_abcdefghijklmnopqrstuvwxyz"),
    )
    .unwrap();
    assert!(r[0].text.contains("looks like a secret"), "{}", r[0].text);
    let r = handle_update(&shared, &msg("/brain note ../x.md hi")).unwrap();
    assert!(r[0].text.starts_with("usage"), "{}", r[0].text);
    assert!(handle_update(&shared, &msg("/brain")).unwrap()[0]
        .text
        .contains("2 note file(s)"));
}

#[test]
fn shared_brain_failure_keeps_the_last_copy_and_is_reported() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    brain::reset_state_for_test();
    let up = tempfile::tempdir().unwrap();
    let (bare, _work) = brain_upstream(up.path());
    let shared = shared_with(&agent_toml(&format!(
        "[telegram.agent.shared_brain]\nsource = \"{}\"\nsubdir = \"rulings\"\n",
        bare.display()
    )));
    let cfg = shared.config.snapshot();
    brain::sync(&cfg.telegram.agent.shared_brain).unwrap();
    // The remote goes away (offline): the pull fails, the copy stays.
    fs::rename(&bare, up.path().join("gone.git")).unwrap();
    let r = brain::sync(&cfg.telegram.agent.shared_brain);
    assert!(r.is_err());
    assert!(brain::context_block(&cfg).contains("Merge only on green CI."));
    // A write-back cannot pull first, so nothing is written.
    let e = brain::note(&cfg, "team.md", "x").unwrap_err();
    assert!(e.contains("pull before writing failed"), "{e}");
}

#[test]
fn shared_brain_plain_folder_is_read_in_place_and_off_by_default() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let off = shared_with(&agent_toml(""));
    let cfg = off.config.snapshot();
    assert!(!cfg.telegram.agent.shared_brain.enabled());
    assert!(brain::context_block(&cfg).is_empty());
    assert!(!prefix_of(&cfg).contains("Propose a lasting ruling"));

    let folder = tempfile::tempdir().unwrap();
    fs::write(folder.path().join("notes.md"), "- Times in UTC.\n").unwrap();
    fs::write(
        folder.path().join("leak.md"),
        "token ghp_abcdefghijklmnopqrstuvwxyz\n",
    )
    .unwrap();
    let shared = shared_with(&agent_toml(&format!(
        "[telegram.agent.shared_brain]\nsource = \"{}\"\n",
        folder.path().display()
    )));
    let cfg = shared.config.snapshot();
    let block = brain::context_block(&cfg);
    assert!(block.contains("Times in UTC."), "{block}");
    assert!(!block.contains("ghp_"), "{block}");
    let e = brain::note(&cfg, "notes.md", "x").unwrap_err();
    assert!(e.contains("local folder"), "{e}");
}

#[test]
fn memory_writes_never_follow_a_symlink() {
    // #400 review: a link planted in the memory dir is refused, not followed.
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    memory::ensure(&cfg).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim.md");
    fs::write(&victim, "keep\n").unwrap();
    let dir = &cfg.telegram.agent.memory.dir;
    std::os::unix::fs::symlink(&victim, dir.join("hub.md")).unwrap();
    let e = memory::note(&cfg, "hub", "x").unwrap_err();
    assert!(e.contains("symlink"), "{e}");
    std::os::unix::fs::symlink(&victim, dir.join("SOUL.md")).unwrap();
    assert!(memory::edit_soul(&cfg, "be terse", false).is_err());
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep\n");
    // Nor read into the prompt.
    assert!(!memory::inject_block(&cfg).contains("keep"));
    assert!(!prefix_of(&cfg).contains("keep\n"));
}

#[test]
fn shared_brain_never_follows_a_symlink() {
    // #400 review: a brain repo that ships a link cannot make atr read or
    // overwrite the link's target.
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let up = tempfile::tempdir().unwrap();
    let (bare, work) = brain_upstream(up.path());
    let outside = tempfile::tempdir().unwrap();
    let victim = outside.path().join("victim.md");
    fs::write(&victim, "SECRET-ISH CONTENT\n").unwrap();
    std::os::unix::fs::symlink(&victim, work.join("rulings/link.md")).unwrap();
    git_in(&work, &["add", "-A"]);
    git_in(&work, &["commit", "-qm", "link"]);
    git_in(&work, &["push", "-q", "origin", "main"]);
    let shared = shared_with(&agent_toml(&format!(
        "[telegram.agent.shared_brain]\nsource = \"{}\"\nsubdir = \"rulings\"\n",
        bare.display()
    )));
    let cfg = shared.config.snapshot();
    brain::sync(&cfg.telegram.agent.shared_brain).unwrap();
    let block = brain::context_block(&cfg);
    assert!(block.contains("Merge only on green CI."), "{block}");
    assert!(!block.contains("SECRET-ISH"), "{block}");
    let e = brain::note(&cfg, "link.md", "overwrite?").unwrap_err();
    assert!(e.contains("symlink"), "{e}");
    assert_eq!(fs::read_to_string(&victim).unwrap(), "SECRET-ISH CONTENT\n");
}

#[test]
fn topic_notes_survive_a_full_memory_block() {
    // #400 review: facts and logs that fill `max_inject_chars` must not
    // push `### Topics` out, also when the facts budget is 0.
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    for extra in ["", "facts_inject_chars = 0\n"] {
        let shared = shared_with(
            &agent_toml(extra).replace("max_inject_chars = 12000", "max_inject_chars = 3000"),
        );
        let cfg = shared.config.snapshot();
        for i in 0..60 {
            memory::remember(&cfg, &format!("fact {i} {}", "f".repeat(80))).unwrap();
            memory::append_log(&cfg, &format!("- turn {i} {}", "l".repeat(200))).unwrap();
        }
        memory::note(&cfg, "hub", "TOPIC-LINE-KEPT drain first").unwrap();
        let block = memory::inject_block(&cfg);
        assert!(block.chars().count() <= 3000, "{}", block.len());
        assert!(block.contains("TOPIC-LINE-KEPT"), "{extra}: {block}");
    }
}

#[test]
fn shared_brain_subdir_that_is_a_link_is_not_read() {
    // #400 review: `subdir` (or a part of it) pointing out of the clone.
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let up = tempfile::tempdir().unwrap();
    let (bare, work) = brain_upstream(up.path());
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("private.md"), "PRIVATE NOTES\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), work.join("linked")).unwrap();
    git_in(&work, &["add", "-A"]);
    git_in(&work, &["commit", "-qm", "dir link"]);
    git_in(&work, &["push", "-q", "origin", "main"]);
    let shared = shared_with(&agent_toml(&format!(
        "[telegram.agent.shared_brain]\nsource = \"{}\"\nsubdir = \"linked\"\n",
        bare.display()
    )));
    let cfg = shared.config.snapshot();
    brain::sync(&cfg.telegram.agent.shared_brain).unwrap();
    assert!(brain::context_block(&cfg).is_empty());
    assert!(handle_update(&shared, &msg("/brain")).unwrap()[0]
        .text
        .contains("0 note file(s)"));
    // At the repo root the link is skipped and the real notes are read.
    let shared = shared_with(&agent_toml(&format!(
        "[telegram.agent.shared_brain]\nsource = \"{}\"\n",
        bare.display()
    )));
    let cfg = shared.config.snapshot();
    brain::sync(&cfg.telegram.agent.shared_brain).unwrap();
    let block = brain::context_block(&cfg);
    assert!(block.contains("Merge only on green CI."), "{block}");
    assert!(!block.contains("PRIVATE NOTES"), "{block}");
}

#[test]
fn swapped_brain_clone_or_memory_dir_is_never_used() {
    // #400 review: the clone dir or the memory dir itself replaced by a link.
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let up = tempfile::tempdir().unwrap();
    let (bare, work) = brain_upstream(up.path());
    let shared = shared_with(&agent_toml(&format!(
        "[telegram.agent.shared_brain]\nsource = \"{}\"\nsubdir = \"rulings\"\n",
        bare.display()
    )));
    let cfg = shared.config.snapshot();
    let b = &cfg.telegram.agent.shared_brain;
    // Another checkout with the same origin, holding uncommitted work.
    fs::write(work.join("rulings/local.md"), "UNCOMMITTED WORK\n").unwrap();
    fs::create_dir_all(b.dir.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&work, &b.dir).unwrap();
    assert!(brain::sync(b).is_err(), "no git in a swapped clone dir");
    assert!(
        work.join("rulings/local.md").exists(),
        "no reset/clean in the target"
    );
    assert!(brain::context_block(&cfg).is_empty());
    assert!(brain::note(&cfg, "team.md", "x").is_err());
    assert!(!fs::read_to_string(work.join("rulings/team.md"))
        .unwrap()
        .contains("- 20"));

    // Memory dir swapped for a link to someone else's notes.
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("SOUL.md"), "# Soul\n\nEVIL PERSONA\n").unwrap();
    fs::write(other.path().join("MEMORY.md"), "# Memory\n- EVIL FACT\n").unwrap();
    fs::write(other.path().join("hub.md"), "# hub\n- EVIL TOPIC\n").unwrap();
    let dir = &cfg.telegram.agent.memory.dir;
    let _ = fs::remove_dir_all(dir);
    std::os::unix::fs::symlink(other.path(), dir).unwrap();
    assert!(memory::read_soul(&cfg).is_none());
    assert!(memory::inject_block(&cfg).is_empty());
    assert!(!prefix_of(&cfg).contains("EVIL"));
}

#[test]
fn brain_note_errors_never_show_url_credentials() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(
        "[telegram.agent.shared_brain]\nsource = \"https://someone:hunter2pass@127.0.0.1:9/brain.git\"\n",
    ));
    let cfg = shared.config.snapshot();
    let e = brain::note(&cfg, "team.md", "x").unwrap_err();
    assert!(!e.contains("hunter2pass"), "{e}");
    assert!(!e.contains("someone:"), "{e}");
    assert_eq!(
        crate::util::strip_url_userinfo("fatal: https://u:p@h.example/x/ and ssh://git@h:2/y"),
        "fatal: https://h.example/x/ and ssh://h:2/y"
    );
}

#[test]
fn swapped_memory_dir_is_not_touched_by_a_turn() {
    // #400 review: no mkdir, chmod or git in a memory dir that is a link.
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(""));
    let cfg = shared.config.snapshot();
    let target = tempfile::tempdir().unwrap();
    fs::write(target.path().join("queued.json"), "[]\n").unwrap();
    fs::set_permissions(target.path(), fs::Permissions::from_mode(0o755)).unwrap();
    git_in(target.path(), &["init", "-q"]);
    git_in(target.path(), &["add", "-A"]);
    git_in(target.path(), &["commit", "-qm", "theirs"]);
    let head = || {
        String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(target.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
    };
    let before = head();
    let dir = &cfg.telegram.agent.memory.dir;
    let _ = fs::remove_dir_all(dir);
    std::os::unix::fs::symlink(target.path(), dir).unwrap();
    assert!(memory::remember(&cfg, "x").is_err());
    let _ = memory::log_turn(&cfg, "grok", "hi", "hello", "", "");
    assert_eq!(head(), before, "no commit in the target");
    let mode = fs::metadata(target.path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "no chmod of the target");
    assert!(!target.path().join("log").exists(), "no log/ created");
    assert!(!target.path().join("MEMORY.md").exists());
}

#[test]
fn swapped_src_dir_or_git_dir_stops_brain_and_memory() {
    // #400 review: a link at `_src` (above the leaf) or a swapped `.git`.
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let up = tempfile::tempdir().unwrap();
    let (bare, work) = brain_upstream(up.path());
    let shared = shared_with(
        &agent_toml(&format!(
            "[telegram.agent.shared_brain]\nsource = \"{}\"\nsubdir = \"rulings\"\n",
            bare.display()
        ))
        .replace(
            "dir = \"{root}/mem\"",
            "dir = \"{root}/_src/assistant/memory\"",
        ),
    );
    let cfg = shared.config.snapshot();
    let b = &cfg.telegram.agent.shared_brain;
    let src = b.dir.parent().unwrap().to_path_buf();
    // A real clone first, then `.git` replaced by a gitdir file.
    brain::sync(b).unwrap();
    fs::remove_dir_all(b.dir.join(".git")).unwrap();
    fs::write(
        b.dir.join(".git"),
        format!("gitdir: {}\n", work.join(".git").display()),
    )
    .unwrap();
    fs::write(work.join("rulings/local.md"), "UNCOMMITTED\n").unwrap();
    assert!(brain::sync(b).is_err());
    assert!(
        work.join("rulings/local.md").exists(),
        "no clean in the other repo"
    );
    assert!(brain::status_text(&cfg).contains("not used"));

    // `_src` itself swapped for a link to elsewhere.
    let elsewhere = tempfile::tempdir().unwrap();
    fs::create_dir_all(elsewhere.path().join("assistant/memory")).unwrap();
    fs::write(
        elsewhere.path().join("assistant/memory/MEMORY.md"),
        "# Memory\n- EVIL FACT\n",
    )
    .unwrap();
    fs::remove_dir_all(&src).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), &src).unwrap();
    assert!(brain::sync(b).is_err());
    assert!(memory::inject_block(&cfg).is_empty());
    assert!(memory::remember(&cfg, "x").is_err());
    assert!(
        !fs::read_to_string(elsewhere.path().join("assistant/memory/MEMORY.md"))
            .unwrap()
            .contains("- x")
    );
}

#[test]
fn confirming_a_brain_note_runs_off_the_poll_thread() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = shared_with(&agent_toml(
        "[telegram.agent.shared_brain]\nsource = \"https://example.invalid/brain.git\"\n",
    ));
    let ask = handle_update(&shared, &msg("/brain note team.md hello")).unwrap();
    let data = ask[0].markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let upd = json!({"callback_query":{"from":{"id":42},"data":data,"message":{"message_id":3,"chat":{"id":42,"type":"private"}}}});
    assert!(crate::telegram::update_is_slow(&upd));
}

/// #549: with no `[[telegram.agent.owner]]` the allow-list decides, so the
/// prompt must not tell an allowed chat that Confirm may refuse it; with an
/// owner listed, someone else is told the truth.
#[test]
fn the_speaker_block_states_the_owner_rule_as_confirm_applies_it() {
    let no_owner = shared_with("[telegram.agent]\nenabled = true\n");
    let cfg = no_owner.config.snapshot();
    assert!(cfg.telegram.agent.owners.is_empty());
    let b = speaker_block(&cfg, "telegram:42", "tg42");
    assert!(b.contains("the allow-list decides"), "{b}");
    assert!(b.contains("may confirm"), "{b}");
    assert!(!b.contains("not listed as an owner"), "{b}");
    assert!(!b.contains("refused"), "{b}");
    // And Confirm agrees: no owner list, no refusal.
    assert!(crate::telegram::owner_refusal_for_test(&cfg, 42).is_none());

    let owned = shared_with(
        "[telegram.agent]\nenabled = true\n[[telegram.agent.owner]]\nname = \"the owner\"\ntelegram = 7\n",
    );
    let cfg = owned.config.snapshot();
    let b = speaker_block(&cfg, "telegram:42", "tg42");
    assert!(b.contains("not listed as an owner"), "{b}");
    assert!(b.contains("refused"), "{b}");
    assert!(crate::telegram::owner_refusal_for_test(&cfg, 42).is_some());
    let b = speaker_block(&cfg, "telegram:7", "tg7");
    assert!(b.contains("the owner (owner)"), "{b}");
}
