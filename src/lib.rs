pub mod app;
pub(crate) mod assistant_skills;
pub(crate) mod auth_probe;
pub mod automations;
pub mod bootlog;
pub(crate) mod bot_lock;
pub mod bot_mail;
pub mod bot_move;
pub(crate) mod bounded_lines;
pub(crate) mod cache_miss;
pub(crate) mod checklist;
pub mod clock;
pub mod compare;
pub(crate) mod compute;
pub mod config;
pub mod config_edit;
pub mod dashboard;
pub mod db;
pub(crate) mod deny;
pub(crate) mod deps;
pub(crate) mod desktop;
pub mod detect;
pub(crate) mod devices;
pub mod doctor;
pub mod duration;
pub mod follow_hub;
// Entry points for the cargo-fuzz targets under `fuzz/`; `cargo fuzz` sets
// `--cfg fuzzing`, normal builds never see this module.
#[cfg(fuzzing)]
#[doc(hidden)]
pub mod fuzz_api;
pub mod gc;
pub(crate) mod gh_token;
pub mod gh_token_cli;
pub mod github;
pub(crate) mod github_auth;
pub(crate) mod grok_stdio;
pub(crate) mod handoff;
pub(crate) mod host;
pub(crate) mod hostcaps;
pub mod http;
pub mod hub;
pub(crate) mod idle;
pub(crate) mod inbox;
pub mod init;
pub mod intake;
pub mod items;
pub(crate) mod keepwarm;
pub mod kill_switch;
pub mod lane;
pub mod lessons;
pub(crate) mod live_state;
pub mod logrotate;
pub mod mcp;
pub(crate) mod model_fallback;
pub(crate) mod notify;
pub(crate) mod opencode_cfg;
pub mod output;
pub(crate) mod owner;
#[cfg(test)]
mod parser_props;
pub mod period;
pub(crate) mod plan;
pub mod plan_usage;
pub(crate) mod plugin;
pub mod poolslots;
pub(crate) mod presets;
pub mod probe;
pub mod prompt;
pub mod prompt_alert;
pub mod proof;
pub mod providers;
pub mod providers_edit;
pub(crate) mod public_text;
pub(crate) mod quota;
pub mod repair;
pub(crate) mod reported;
pub mod repos;
pub mod reset;
pub(crate) mod retry;
pub(crate) mod review;
pub mod rfc3339;
pub(crate) mod roster_page;
pub(crate) mod runner;
pub(crate) mod runnerlock;
pub mod scheduler;
pub(crate) mod scratch;
pub mod selfcheck;
pub mod selfheal;
pub(crate) mod served;
pub mod service;
pub mod shadow;
pub mod shared_config;
pub mod skill;
pub mod slack;
pub(crate) mod slots;
pub mod split;
pub(crate) mod status;
pub mod swarm;
pub mod target_branch;
pub mod task;
pub mod telegram;
#[cfg(test)]
pub(crate) mod test_support;
pub mod tgagent;
pub(crate) mod tincan;
pub mod triage;
pub mod tui;
pub(crate) mod tz;
pub mod ui;
pub mod upgrade;
pub mod usage;
pub mod util;
pub(crate) mod verify;
pub(crate) mod versions;
pub mod worker_cmd;
pub(crate) mod worker_page;
pub mod worktree;

// Family re-exports (#557): the modules moved into a family directory keep
// their old crate-root paths.
pub(crate) use devices::{emu as emuidle, idle as devidle, sim as simidle};
pub(crate) use hub::{
    chat as hub_chat, command as hub_command, config as hub_config, task as hub_task,
    watch as hub_watch,
};
pub use hub::{cmd as hub_cmd, report as hub_report};
pub(crate) use lane::review as review_lane;
pub use lane::{result as lane_result, verdict as lane_verdict};
pub use proof::target as proof_target;
pub(crate) use proof::{
    attempt as proof_attempt, credit as proof_credit, evidence as proof_evidence,
    preflight as proof_preflight, scope as proof_scope, tree as proof_tree,
};
pub(crate) use telegram::health as telegram_health;
pub use telegram::setup as telegram_setup;
#[cfg(test)]
pub(crate) use test_support::{exec as test_exec, trace as test_trace};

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
