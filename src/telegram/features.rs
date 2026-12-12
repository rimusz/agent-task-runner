//! Optional chat ("bot") features and whether each is on (#400). Every one
//! is off unless its config switch is set; with all of them off atr runs
//! its core job exactly as before. `atr doctor` lists them, and the
//! assistant's prompt says which are on.

use crate::config::Config;

/// (name, on, warning) for every optional chat feature.
pub fn list(cfg: &Config) -> Vec<(&'static str, bool, Option<String>)> {
    let t = &cfg.telegram;
    let agent = t.agent.enabled;
    let mut out = vec![
        ("assistant", t.assistant.enabled, None),
        ("agent", agent, None),
        (
            "memory",
            agent && t.agent.memory.enabled,
            (!agent && t.agent.memory.enabled)
                .then(|| "[telegram.agent.memory] is on but [telegram.agent] is off".to_string()),
        ),
        (
            "shared brain",
            agent && t.agent.shared_brain.enabled(),
            (!agent && t.agent.shared_brain.enabled()).then(|| {
                "[telegram.agent.shared_brain] source is set but [telegram.agent] is off"
                    .to_string()
            }),
        ),
        (
            "owners",
            agent && !t.agent.owners.is_empty(),
            (!agent && !t.agent.owners.is_empty())
                .then(|| "[[telegram.agent.owner]] is set but [telegram.agent] is off".to_string()),
        ),
        ("report back", t.report_back, None),
        ("model commands", t.model_commands, None),
        ("watch", t.watch.enabled, None),
        (
            "automations",
            t.automations.enabled,
            (t.automations.enabled && !t.enabled && !cfg.slack.enabled).then(|| {
                "[telegram.automations] is on but neither [telegram] nor [slack] is on".to_string()
            }),
        ),
        ("skills", t.skills.enabled, None),
        (
            "suggestions",
            t.suggestions.enabled,
            (t.suggestions.enabled && !t.assistant.enabled).then(|| {
                "[telegram.suggestions] is on but [telegram.assistant] is off".to_string()
            }),
        ),
        (
            "items",
            t.items.enabled,
            (t.items.enabled && !t.enabled && !cfg.slack.enabled).then(|| {
                "[telegram.items] is on but neither [telegram] nor [slack] is on".to_string()
            }),
        ),
        ("slack", cfg.slack.enabled, None),
        (
            "slack word commands",
            cfg.slack.enabled && cfg.slack.word_commands,
            (!cfg.slack.enabled && cfg.slack.word_commands)
                .then(|| "[slack] word_commands is on but [slack] is off".to_string()),
        ),
    ];
    out.shrink_to_fit();
    out
}

/// `atr doctor` line: `bot features: assistant on, agent off, …` plus the
/// chat's use in the last 24 hours (runs and tokens) when the assistant is on.
pub fn doctor_check(cfg: &Config) -> crate::doctor::Check {
    let mut c = doctor_check_without_usage(cfg);
    for detail in [
        crate::items::doctor_detail(cfg),
        crate::automations::doctor_detail(cfg),
        crate::assistant_skills::doctor_detail(cfg),
        super::suggestions::doctor_detail(cfg),
    ] {
        match detail {
            Some(Ok(line)) => {
                c.detail.push_str("; ");
                c.detail.push_str(&line);
            }
            Some(Err(e)) => {
                c.status = crate::doctor::Status::Warn;
                c.hint = Some(match c.hint.take() {
                    Some(h) => format!("{h}; {e}"),
                    None => e,
                });
            }
            None => {}
        }
    }
    if cfg.telegram.assistant.enabled && cfg.state_db.exists() {
        if let Ok(db) = crate::db::Db::open(&cfg.state_db) {
            let since = window_since(jiff::Timestamp::now());
            if let Ok((runs, tokens)) = db.assistant_usage_since(&since) {
                c.detail.push_str(&format!(
                    "; chat, {}: {runs} runs, {tokens} tokens",
                    crate::period::DEFAULT.phrase()
                ));
            }
        }
    }
    c
}

/// Lower bound of the chat use window: the default window every front end
/// shows (the last 24 hours, rolling), in the same `…sssZ` form as
/// `runs.started` so the text comparison holds.
pub(crate) fn window_since(now: jiff::Timestamp) -> String {
    let span = crate::period::DEFAULT
        .span()
        .expect("a fixed default window");
    crate::rfc3339::millis(now - span)
}

fn doctor_check_without_usage(cfg: &Config) -> crate::doctor::Check {
    let items = list(cfg);
    let warns: Vec<String> = items.iter().filter_map(|(_, _, w)| w.clone()).collect();
    crate::doctor::Check {
        name: "bot features".into(),
        status: if warns.is_empty() {
            crate::doctor::Status::Ok
        } else {
            crate::doctor::Status::Warn
        },
        detail: items
            .iter()
            .map(|(n, on, _)| format!("{n} {}", if *on { "on" } else { "off" }))
            .collect::<Vec<_>>()
            .join(", "),
        hint: (!warns.is_empty()).then(|| warns.join("; ")),
    }
}

/// One stable prompt line: which optional features are on here.
pub fn prompt_line(cfg: &Config) -> String {
    let on: Vec<&str> = list(cfg)
        .into_iter()
        .filter(|(_, on, _)| *on)
        .map(|(n, _, _)| n)
        .collect();
    format!(
        "Optional chat features on this host: {}. Do not offer what is off; say it can be switched on in config (knowledge/docs/OPTIONAL-FEATURES.md).\n",
        if on.is_empty() { "none".to_string() } else { on.join(", ") }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Config {
        crate::config::parse_config_toml(
            "repo_path = \"/tmp/x\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
        )
        .unwrap()
    }

    #[test]
    fn all_off_by_default_and_warns_on_dead_settings() {
        let cfg = base();
        assert!(list(&cfg).iter().all(|(_, on, w)| !on && w.is_none()));
        let c = doctor_check(&cfg);
        assert_eq!(c.status, crate::doctor::Status::Ok);
        assert!(c.detail.contains("assistant off") && c.detail.contains("report back off"));
        assert!(prompt_line(&cfg).contains("on this host: none"));
        let mut cfg = base();
        cfg.telegram.agent.shared_brain.source = "git@example:o/b.git".into();
        let c = doctor_check(&cfg);
        assert_eq!(c.status, crate::doctor::Status::Warn);
        assert!(c.hint.unwrap().contains("shared_brain"));
    }

    #[test]
    fn chat_use_counts_the_last_24_hours_rolling() {
        let now = crate::clock::utc(2026, 10, 14, 21, 0, 0);
        let since = window_since(now);
        assert_eq!(since, "2026-10-13T21:00:00.000Z");
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        for (key, started) in [
            ("tg1", "2026-10-13T20:59:59.000Z"),
            ("tg2", "2026-10-13T21:00:00.000Z"),
            ("tg3", "2026-10-13T21:00:01.000Z"),
        ] {
            db.upsert_task(key, "/r", None).unwrap();
            let run = db.start_run(key, "grok", "").unwrap();
            db.set_run_times(run, started, started).unwrap();
            db.insert_usage(run, None, "grok", 10, 0, 0, 0, None, None, "{}")
                .unwrap();
        }
        assert_eq!(
            db.assistant_usage_since(&since).unwrap(),
            (2, 20),
            "the run one second before the window is out"
        );
    }

    #[test]
    fn doctor_shows_chat_use_when_the_assistant_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = base();
        cfg.state_db = dir.path().join("s.db");
        cfg.telegram.assistant.enabled = true;
        let db = crate::db::Db::open(&cfg.state_db).unwrap();
        db.upsert_task("tg1", "/r", None).unwrap();
        let run = db.start_run("tg1", "grok", "").unwrap();
        db.insert_usage(run, None, "grok", 7, 3, 0, 0, None, None, "{}")
            .unwrap();
        drop(db);
        let c = doctor_check(&cfg);
        assert!(
            c.detail.contains("chat, last 24 hours: 1 runs, 10 tokens"),
            "{}",
            c.detail
        );
    }

    #[test]
    fn items_are_off_unless_switched_on_and_doctor_counts_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = base();
        cfg.state_db = dir.path().join("s.db");
        assert!(!cfg.telegram.items.enabled);
        let c = doctor_check(&cfg);
        assert!(c.detail.contains("items off"), "{}", c.detail);
        assert!(!c.detail.contains("open"), "{}", c.detail);
        assert!(!cfg.state_db.exists(), "items off opens no db");

        let mut cfg = crate::config::parse_config_toml(&format!(
            "repo_path = \"/tmp/x\"\nstate_db = {:?}\n[telegram]\nenabled = true\n[telegram.items]\nenabled = true\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
            cfg.state_db.display().to_string()
        ))
        .unwrap();
        assert!(cfg.telegram.items.enabled);
        // No state db yet: on, nothing to count, nothing created.
        let c = doctor_check(&cfg);
        assert_eq!(c.status, crate::doctor::Status::Ok, "{c:?}");
        assert!(c.detail.contains("items on"), "{}", c.detail);
        assert!(!cfg.state_db.exists());
        assert!(prompt_line(&cfg).contains("items"));

        let db = crate::db::Db::open(&cfg.state_db).unwrap();
        let a = db.item_create("a", "", "").unwrap();
        db.item_create("b", "", "").unwrap();
        db.item_needs_you(a, "ok?", &[]).unwrap();
        drop(db);
        let c = doctor_check(&cfg);
        assert!(
            c.detail.contains("items: 2 open, 1 need you"),
            "{}",
            c.detail
        );

        // No chat front end on: a warning, the feature has no effect.
        cfg.telegram.enabled = false;
        let c = doctor_check(&cfg);
        assert_eq!(c.status, crate::doctor::Status::Warn);
        assert!(c.hint.unwrap().contains("[telegram.items]"));
    }

    #[test]
    fn unreadable_items_are_a_doctor_warning_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = base();
        cfg.state_db = dir.path().join("s.db");
        cfg.telegram.enabled = true;
        cfg.telegram.items.enabled = true;
        let db = crate::db::Db::open(&cfg.state_db).unwrap();
        db.execute_batch_for_test(
            "CREATE TABLE items (x TEXT); CREATE TABLE item_links (y TEXT);
             CREATE TABLE item_comments (z TEXT)",
        )
        .unwrap();
        drop(db);
        let c = doctor_check(&cfg);
        assert_eq!(c.status, crate::doctor::Status::Warn, "{c:?}");
        assert!(c.hint.unwrap().contains("items cannot be read"));
        assert!(c.detail.contains("items on"));
    }

    #[test]
    fn automations_are_off_by_default_and_doctor_counts_active_ones() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = base();
        cfg.state_db = dir.path().join("s.db");
        let c = doctor_check(&cfg);
        assert!(c.detail.contains("automations off"), "{}", c.detail);
        assert!(!cfg.state_db.exists(), "off opens no db");
        cfg.telegram.enabled = true;
        cfg.telegram.automations.enabled = true;
        let db = crate::db::Db::open(&cfg.state_db).unwrap();
        db.automation_create(
            crate::automations::Kind::Remind,
            "",
            "x",
            "tg:1",
            Some("2030-01-01T00:00:00.000Z"),
        )
        .unwrap();
        drop(db);
        let c = doctor_check(&cfg);
        assert_eq!(c.status, crate::doctor::Status::Ok, "{c:?}");
        assert!(c.detail.contains("automations on"), "{}", c.detail);
        assert!(c.detail.contains("automations: 1 active"), "{}", c.detail);
        cfg.telegram.enabled = false;
        let c = doctor_check(&cfg);
        assert_eq!(c.status, crate::doctor::Status::Warn);
        assert!(c.hint.unwrap().contains("[telegram.automations]"));
    }
}
