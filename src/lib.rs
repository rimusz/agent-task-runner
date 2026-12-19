pub mod app;
pub mod assistant_skills;
pub mod auth_probe;
pub mod automations;
pub mod bootlog;
pub mod bot_lock;
pub mod bot_move;
pub mod bounded_lines;
pub mod cache_miss;
pub mod checklist;
pub mod clock;
pub mod compare;
pub mod compute;
pub mod config;
pub mod config_edit;
pub mod dashboard;
pub mod db;
pub mod deny;
pub mod deps;
pub mod desktop;
pub mod detect;
pub mod devidle;
pub mod doctor;
pub mod duration;
pub mod emuidle;
pub mod follow_hub;
pub mod gc;
pub mod gh_token;
pub mod gh_token_cli;
pub mod github;
pub mod github_auth;
pub mod grok_stdio;
pub mod handoff;
pub mod host;
pub mod hostcaps;
pub mod http;
pub mod hub;
pub mod hub_chat;
pub mod hub_cmd;
pub mod hub_command;
pub mod hub_config;
pub mod hub_report;
pub mod hub_task;
pub mod hub_watch;
pub mod idle;
pub mod inbox;
pub mod init;
pub mod intake;
pub mod items;
pub mod keepwarm;
pub mod lane_result;
pub mod lane_verdict;
pub mod lessons;
pub mod live_state;
pub mod logrotate;
pub mod mcp;
pub mod model_fallback;
pub mod notify;
pub mod opencode_cfg;
pub mod output;
pub mod owner;
pub mod period;
pub mod plan;
pub mod plan_usage;
pub mod plugin;
pub mod poolslots;
pub mod presets;
pub mod probe;
pub mod prompt;
pub mod prompt_alert;
pub mod proof_credit;
pub mod proof_evidence;
pub mod proof_preflight;
pub mod proof_scope;
pub mod proof_target;
pub mod providers;
pub mod providers_edit;
pub mod public_text;
pub mod quota;
pub mod repair;
pub mod reported;
pub mod repos;
pub mod reset;
pub mod retry;
pub mod review;
pub mod review_lane;
pub mod rfc3339;
pub mod runner;
pub mod runnerlock;
pub mod scheduler;
pub mod scratch;
pub mod selfcheck;
pub mod selfheal;
pub mod served;
pub mod service;
pub mod shadow;
pub mod shared_config;
pub mod simidle;
pub mod skill;
pub mod slack;
pub mod slots;
pub mod split;
pub mod status;
pub mod swarm;
pub mod target_branch;
pub mod task;
pub mod telegram;
pub mod telegram_health;
pub mod telegram_setup;
#[cfg(test)]
pub(crate) mod test_exec;
#[cfg(test)]
mod test_exec_tests;
#[cfg(test)]
pub(crate) mod test_trace;
#[cfg(test)]
mod test_trace_tests;
pub mod tgagent;
pub mod tincan;
pub mod triage;
pub mod tui;
pub mod tz;
pub mod ui;
pub mod upgrade;
pub mod usage;
pub mod util;
pub mod verify;
pub mod versions;
pub mod worker_cmd;
pub mod worker_page;
pub mod worktree;

pub use app::{
    serve, serve_background, InterruptOutcome, Shared, StatusCli, SubmitOpts, SubmitOutcome,
    EX_TEMPFAIL,
};
pub use config::{default_config_path, load_config, Config};
pub use providers::new_session_uuid;

/// Release or Cargo version plus short git sha, e.g. `0.1.1 (abc1234)`.
pub const VERSION: &str = env!("ATR_VERSION_LONG");

#[cfg(test)]
mod version_tests {
    #[test]
    fn version_includes_semver_and_git_sha() {
        let v = crate::VERSION;
        let semver = v.split_whitespace().next().unwrap_or("");
        assert!(
            semver.split('.').count() == 3
                && semver
                    .split('.')
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
            "version {v:?} must start with semver"
        );
        let sha = v
            .rsplit_once('(')
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .unwrap_or("");
        assert!(
            sha == "unknown" || sha.chars().all(|c| c.is_ascii_hexdigit()),
            "short git sha in {v:?}"
        );
        assert!(!sha.is_empty(), "{v:?}");
    }
}
