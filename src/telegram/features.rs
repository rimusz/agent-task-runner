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
        ("slack", cfg.slack.enabled, None),
    ];
    out.shrink_to_fit();
    out
}

/// `atr doctor` line: `bot features: assistant on, agent off, …` plus the
/// chat's use today (runs and tokens) when the assistant is on.
pub fn doctor_check(cfg: &Config) -> crate::doctor::Check {
    let mut c = doctor_check_without_usage(cfg);
    if cfg.telegram.assistant.enabled && cfg.state_db.exists() {
        if let Ok(db) = crate::db::Db::open(&cfg.state_db) {
            let day = jiff::Timestamp::now()
                .strftime("%Y-%m-%dT00:00:00")
                .to_string();
            if let Ok((runs, tokens)) = db.assistant_usage_since(&day) {
                c.detail
                    .push_str(&format!("; chat today: {runs} runs, {tokens} tokens"));
            }
        }
    }
    c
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
        "Optional chat features on this host: {}. Do not offer what is off; say it can be switched on in config (docs/OPTIONAL-FEATURES.md).\n",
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
}
