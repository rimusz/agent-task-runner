mod bots;
mod defaults;
mod escalation;
mod provider;
mod raw;
mod repo;
pub mod schema;
pub mod schema_example;
mod validate;

#[cfg(test)]
mod tests;

use crate::duration::parse_duration;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use bots::{valid_bot_name, AssistantBot, BotBudget, DEFAULT_BOT};
use defaults::{
    default_agent_name, default_assistant_session_max_idle, default_assistant_timeout, default_at,
    default_avoidable_miss_warn_rate, default_bot_max_hops, default_bot_max_messages,
    default_branch, default_branch_prefix, default_cache_warn, default_checklist_bytes,
    default_cooldown, default_dashboard_bind, default_degraded_stall, default_gc_daily,
    default_gc_events, default_gc_on_task_end, default_gc_pool_clean, default_gc_pool_idle_days,
    default_gc_runs, default_gc_shadow, default_gc_warn_size_gb, default_gc_worktree, default_gh,
    default_gh_coding_labels, default_gh_coding_output, default_gh_label, default_handoff_bytes,
    default_headline_min_input, default_heartbeat, default_host_adaptive_avail_pct,
    default_host_adaptive_load, default_host_build_jobs_load, default_host_cooldown,
    default_host_dir, default_host_external_ttl, default_host_load, default_host_mem,
    default_host_pressure, default_host_settle, default_host_verify_wait, default_kill_grace,
    default_lessons_bytes, default_lessons_entries, default_lessons_ttl, default_listen,
    default_log_bytes, default_log_keep, default_max_prompt_bytes, default_mcp_token_env,
    default_mcp_token_file, default_memory_inject_chars, default_memory_log_days,
    default_no_shell_extra_retries, default_parallel, default_permission_mode_flag,
    default_planner_chars, default_planner_mode, default_planner_subtasks, default_planner_turns,
    default_poll, default_prompt_mode, default_protect_skip_label, default_quota_threshold,
    default_quota_unit, default_reported_interval, default_reported_timeout,
    default_retry_attempts, default_retry_backoff, default_review_rounds, default_review_turns,
    default_run_timeout, default_selfcheck_assign_after, default_selfcheck_held_after,
    default_selfcheck_interval, default_selfcheck_slot_idle, default_selfcheck_stall_after,
    default_selfheal_artifact, default_selfheal_check_interval, default_selfheal_disk,
    default_selfheal_health_dir, default_selfheal_interval, default_selfheal_locks,
    default_selfheal_slot_grace, default_selfheal_stuck, default_selfheal_summaries,
    default_shadow_parallel, default_shadow_token_env, default_shadow_verify_mode,
    default_shell_timeout, default_skip_at, default_slack_app_token_env,
    default_slack_bot_token_env, default_state_db, default_status_inject_chars,
    default_swarm_check_interval, default_swarm_max_notes, default_swarm_opt_out_label,
    default_swarm_rate_limit, default_system_prompt, default_task_prefix, default_task_timeout,
    default_tg_notify, default_tg_prefix, default_tg_token_env, default_tincan_bin, default_true,
    default_update_repo, default_verify_output, default_verify_retries, default_verify_timeout,
    default_version_args, default_worktree_root, resolve_host_dir,
};
pub use defaults::{
    default_atr_dir, default_cache_window, default_config_path, default_keep_alive,
    default_lessons_on, default_native_agents_md, default_state_db_path,
    default_system_prompt_flag, default_test_globs, is_ollama_model,
};
pub use escalation::{ActionClass, Decision, Escalation};
use provider::{fill_model_from_preset, fill_string};
pub use provider::{
    find_in_path, is_known_kind, kind_defaults, known_kinds_hint, removed_kind_reason, resolve_cli,
    CapPolicy, KindDefaults, Provider, ProviderHealth, QuotaUnit, QuotaWindow,
};
use raw::{
    parse_host, parse_label_policy, parse_retry, parse_selfcheck, parse_selfheal,
    parse_telegram_agent, parse_tincan, validate_github,
};
pub use raw::{
    RawAssistantBot, RawCache, RawChecklist, RawConfig, RawDashboard, RawGc, RawHandoff, RawHealth,
    RawHost, RawLabelPolicy, RawLessons, RawLog, RawMcp, RawNotify, RawPlanner, RawPlannerIn,
    RawPlugin, RawPreset, RawProof, RawProofRepo, RawProvider, RawQuota, RawRepo, RawRestart,
    RawRetry, RawReview, RawScratch, RawSelfcheck, RawSelfheal, RawShadow, RawSlack,
    RawSlackAlerts, RawSource, RawSwarmAwareness, RawTelegram, RawTelegramAgent,
    RawTelegramAgentMemory, RawTelegramAssistant, RawTelegramDeny, RawTincan, RawTui, RawUi,
    RawUpdate, RawUpgrade, RawVerify, RawVerifyRepo, RawWorktree,
};
pub use repo::{
    one_class_label_reason, parse_github_slug, paths_eq, repo_short_name, short_repo_name,
    valid_repo_name, ClassList, LabelPolicy, Preset, RepoEntry, SourceEntry,
};
#[cfg(test)]
use validate::known_field_names;
pub use validate::{
    hub_table_fields, load_config, parse_config_toml, serde_tables, unknown_keys, SerdeTable,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TuiTheme {
    #[default]
    Dark,
    Light,
    Plain,
}

impl TuiTheme {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            "plain" | "none" | "no-color" | "nocolor" => Ok(Self::Plain),
            other => bail!("[tui] theme {other:?} must be dark, light, or plain"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::Plain => "plain",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TuiConfig {
    pub providers: Vec<String>,
    pub theme: TuiTheme,
}

impl TuiConfig {
    /// Human form: `grok > claude`, or `first available`.
    pub fn display(&self) -> String {
        if self.providers.is_empty() {
            "first available".into()
        } else {
            self.providers.join(" > ")
        }
    }
}

#[derive(Debug, Clone)]
pub struct HandoffConfig {
    pub max_bytes: usize,
    pub include_diff: bool,
}

#[derive(Debug, Clone)]
pub struct ShadowConfig {
    pub enabled: bool,
    pub repo: String,
    pub labels: Vec<String>,
    pub poll_interval: Duration,
    pub max_parallel: u32,
    pub key_prefix: String,
    pub repo_path: PathBuf,
    pub gh_token_env: String,
    pub verify_mode: ShadowVerifyMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowVerifyMode {
    Record,
    Retry,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GithubConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_gh")]
    pub cli: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default = "default_gh_label")]
    pub label: String,
    #[serde(default = "default_poll")]
    pub poll_interval: String,
    /// `[github.tokens]`: owner -> env var NAME holding that owner's token
    /// (fine-grained PATs are single-owner). Case-insensitive owner match;
    /// unmapped owners use the default token chain.
    #[serde(default)]
    pub tokens: std::collections::BTreeMap<String, String>,
    /// Issue labels that mark coding work: a green run delivers
    /// `coding_output` instead of a reply. `[hub] coding_labels` and
    /// `[hub] coding_class_label` count too. Default `["atr:code"]`.
    #[serde(default = "default_gh_coding_labels")]
    pub coding_labels: Vec<String>,
    /// Output for coding issues: `pr` (default), `branch`, or `reply`.
    #[serde(default = "default_gh_coding_output")]
    pub coding_output: String,
}

impl Default for GithubConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cli: default_gh(),
            repo: String::new(),
            label: default_gh_label(),
            poll_interval: default_poll(),
            tokens: Default::default(),
            coding_labels: default_gh_coding_labels(),
            coding_output: default_gh_coding_output(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TelegramAssistant {
    pub enabled: bool,
    pub provider: String,
    /// Ordered provider list (deduplicated, validated against `[[provider]]`).
    pub providers: Vec<String>,
    pub timeout: Duration,
    /// A chat session idle longer than this starts fresh with a short
    /// summary (#400). Zero = never by age (a changed prompt prefix still does).
    pub session_max_idle: Duration,
}

/// `[telegram.watch]` (#402): the assistant watches tasks and speaks only on
/// an exception (failed, needs attention, stuck, limit failover, ready PR).
#[derive(Debug, Clone)]
pub struct WatchConfig {
    pub enabled: bool,
    pub stuck_after: Duration,
    pub quiet_hours: String,
    pub auto_actions: Vec<String>,
    pub pr_check_interval: Duration,
    /// Assistant turns per UTC day for incidents (the bot token budget).
    pub max_turns_per_day: u32,
}

/// `[telegram.items]` (#402): a small durable list of what the assistant
/// took on (title, what "done" means, status, links, comments), kept in the
/// state db of the process that runs the chat bot. Off: nothing reads or
/// writes the items tables, and they are never created.
#[derive(Debug, Clone, Default)]
pub struct ItemsConfig {
    pub enabled: bool,
}

/// `[telegram.automations]` (#402): reminders ("remind me at 17:00 …")
/// kept in the state db of the process that runs the chat bot and sent by
/// its notify tick to the chat that asked. Off: nothing reads or writes the
/// automations table, and it is never created.
#[derive(Debug, Clone)]
pub struct AutomationsConfig {
    pub enabled: bool,
    /// How often a pull request wait (`/when pr`) checks it (default 5m, at least 1m).
    pub pr_check_interval: Duration,
}

/// `[telegram.bot_messages]` (#673, part 4): questions and handoffs between
/// the bots of the roster. In effect only with two or more bots
/// ([`Config::bot_messages_on`]). A thread that reaches a limit stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotMessagesConfig {
    pub enabled: bool,
    /// Longest chain of answers after a thread's first message.
    pub max_hops: u32,
    /// Most messages in one thread, whoever sent them.
    pub max_messages: u32,
}

impl Default for BotMessagesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_hops: default_bot_max_hops(),
            max_messages: default_bot_max_messages(),
        }
    }
}

/// `[telegram.skills]` (#402): a folder of small markdown how-tos (release
/// steps, troubleshooting, how to cut a PR) the operator writes for this
/// host. While on, they are copied into the assistant's workspace beside
/// the knowledge pack and the prompt lists them. Off: the folder is never
/// read.
#[derive(Debug, Clone)]
pub struct SkillsConfig {
    pub enabled: bool,
    pub dir: PathBuf,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: expand_path(DEFAULT_SKILLS_DIR),
        }
    }
}

/// `[telegram.suggestions]` (#402): every `every`, the assistant looks at
/// the live status (read-only) and sends the owner chat at most three next
/// steps. Off: nothing runs and no token is spent.
#[derive(Debug, Clone)]
pub struct SuggestionsConfig {
    pub enabled: bool,
    pub every: Duration,
    pub focus: String,
    /// Assistant turns per UTC day for suggestions (the token budget).
    pub max_turns_per_day: u32,
}

impl Default for SuggestionsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            every: Duration::from_secs(24 * 3600),
            focus: String::new(),
            max_turns_per_day: 2,
        }
    }
}

/// Where the assistant's local skills live unless `[telegram.skills] dir` says.
pub const DEFAULT_SKILLS_DIR: &str = "~/.config/atr/assistant-skills";

impl Default for AutomationsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            pr_check_interval: Duration::from_secs(300),
        }
    }
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            stuck_after: Duration::from_secs(2 * 3600),
            quiet_hours: String::new(),
            auto_actions: Vec::new(),
            pr_check_interval: Duration::from_secs(600),
            max_turns_per_day: 20,
        }
    }
}

impl Default for TelegramAssistant {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: String::new(),
            providers: Vec::new(),
            timeout: Duration::from_secs(600),
            session_max_idle: Duration::from_secs(3600),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TelegramDeny {
    pub rules: Vec<String>,
    pub wrapper: bool,
    /// Extra protected branch names, checked at load (letters, digits,
    /// `.`, `_`, `-`, `/`).
    pub protected_branches: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct TelegramAgentMemory {
    pub enabled: bool,
    pub dir: PathBuf,
    pub max_inject_chars: usize,
    pub facts_inject_chars: Option<usize>,
    pub log_inject_chars: Option<usize>,
    pub context_inject_chars: Option<usize>,
    pub context_digest_chars: Option<usize>,
    pub log_days: u32,
    pub context_files: Vec<PathBuf>,
    pub context_digest_files: Vec<PathBuf>,
}

impl Default for TelegramAgentMemory {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: PathBuf::from("_src/assistant/memory"),
            max_inject_chars: default_memory_inject_chars(),
            facts_inject_chars: None,
            log_inject_chars: None,
            context_inject_chars: None,
            context_digest_chars: None,
            log_days: default_memory_log_days(),
            context_files: Vec::new(),
            context_digest_files: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TelegramAgent {
    pub enabled: bool,
    pub name: String,
    pub personality: String,
    pub persona_file: PathBuf,
    pub allow_issue_labels: bool,
    pub status_inject_chars: usize,
    pub memory: TelegramAgentMemory,
    pub shared_brain: SharedBrain,
    /// `[[telegram.agent.owner]]`: the same person on Telegram and Slack (#400).
    pub owners: Vec<Owner>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owner {
    pub name: String,
    /// Telegram chat id; 0 = none.
    pub telegram: i64,
    /// Slack user id; empty = none.
    pub slack: String,
}

/// `[telegram.agent.shared_brain]`: read-only rulings and notes from git (#400).
#[derive(Debug, Clone, Default)]
pub struct SharedBrain {
    /// Git URL or local path; empty = off.
    pub source: String,
    pub branch: String,
    /// Folder of the repo whose `*.md` files are read; empty = root.
    pub subdir: String,
    pub interval: Duration,
    pub inject_chars: usize,
    /// Local clone: `<worktree_root>/_src/assistant-brain`.
    pub dir: PathBuf,
}

impl SharedBrain {
    pub fn enabled(&self) -> bool {
        !self.source.is_empty()
    }
}

impl Default for TelegramAgent {
    fn default() -> Self {
        Self {
            enabled: false,
            name: default_agent_name(),
            personality: String::new(),
            persona_file: PathBuf::new(),
            allow_issue_labels: false,
            status_inject_chars: default_status_inject_chars(),
            memory: TelegramAgentMemory::default(),
            shared_brain: SharedBrain::default(),
            owners: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TelegramAlerts {
    #[default]
    All,
    Failures,
}

impl TelegramAlerts {
    pub fn parse(raw: &str) -> Result<Self> {
        Self::parse_in(raw, "telegram.alerts")
    }

    pub fn parse_in(raw: &str, field: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "all" => Ok(Self::All),
            "failures" => Ok(Self::Failures),
            other => bail!("unknown {field} value {other:?}; expected all or failures"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Failures => "failures",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SlackAlertsConfig {
    pub channel: String,
    pub mode: TelegramAlerts,
}

#[derive(Debug, Clone)]
pub struct SlackConfig {
    pub enabled: bool,
    pub bot_token_env: String,
    pub app_token_env: String,
    pub allowed_user_ids: Vec<String>,
    /// Channels where @mentions are served (#400); empty = none.
    pub mention_channels: Vec<String>,
    /// `[slack] word_commands` (#400, default off): "dashboard" runs /dashboard.
    pub word_commands: bool,
    /// Canonical event names. Empty = send every task event.
    pub events: Vec<String>,
    pub prefix: String,
    pub daily_summary: String,
    pub api_base: String,
    pub alerts: SlackAlertsConfig,
}

impl Default for SlackConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bot_token_env: default_slack_bot_token_env(),
            app_token_env: default_slack_app_token_env(),
            allowed_user_ids: Vec::new(),
            mention_channels: Vec::new(),
            word_commands: false,
            events: Vec::new(),
            prefix: default_tg_prefix(),
            daily_summary: String::new(),
            api_base: String::new(),
            alerts: SlackAlertsConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub enabled: bool,
    pub bot_token_env: String,
    pub allowed_chat_ids: Vec<i64>,
    pub allowed_user_ids: Vec<i64>,
    /// Canonical event names. Empty = send every task event.
    pub events: Vec<String>,
    pub alerts: TelegramAlerts,
    pub token_file: String,
    pub chat_id_file: String,
    pub prefix: String,
    pub notify_interval: Duration,
    pub daily_summary: String,
    pub api_base: String,
    /// `[telegram] stream_drafts`: live `sendMessageDraft` while the assistant works.
    pub stream_drafts: bool,
    /// `[telegram] report_back` (#400, default off): chat-started tasks report
    /// failures and check-only results back to their chat / Slack thread.
    pub report_back: bool,
    /// `[telegram] model_commands` (#402, default off): `/model`, `/task_model`.
    pub model_commands: bool,
    pub assistant: TelegramAssistant,
    /// `[telegram.watch]`: exception-only supervision (#402).
    pub watch: WatchConfig,
    /// `[telegram.items]`: the items list (#402).
    pub items: ItemsConfig,
    /// `[telegram.automations]`: reminders (#402).
    pub automations: AutomationsConfig,
    /// `[telegram.bot_messages]`: messages between roster bots (#673).
    pub bot_messages: BotMessagesConfig,
    /// `[telegram.skills]`: the assistant's local skills folder (#402).
    pub skills: SkillsConfig,
    /// `[telegram.suggestions]`: the periodic suggestions pass (#402).
    pub suggestions: SuggestionsConfig,
    pub host_dir: String,
    pub deny: TelegramDeny,
    /// Conversational agent. Off unless `[telegram.agent] enabled = true`.
    pub agent: TelegramAgent,
    /// `[[telegram.bot]]`: the assistant roster (#673). Empty = the single
    /// assistant.
    pub bots: Vec<AssistantBot>,
    /// The bot this config was laid out for by [`Config::for_bot`];
    /// [`DEFAULT_BOT`] (empty) on the config as loaded.
    pub active_bot: String,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bot_token_env: default_tg_token_env(),
            allowed_chat_ids: Vec::new(),
            allowed_user_ids: Vec::new(),
            events: Vec::new(),
            alerts: TelegramAlerts::All,
            token_file: String::new(),
            chat_id_file: String::new(),
            prefix: default_tg_prefix(),
            notify_interval: Duration::from_secs(20),
            daily_summary: String::new(),
            api_base: String::new(),
            stream_drafts: false,
            report_back: false,
            model_commands: false,
            assistant: TelegramAssistant::default(),
            watch: WatchConfig::default(),
            items: ItemsConfig::default(),
            automations: AutomationsConfig::default(),
            bot_messages: BotMessagesConfig::default(),
            skills: SkillsConfig::default(),
            suggestions: SuggestionsConfig::default(),
            host_dir: default_host_dir(),
            deny: TelegramDeny::default(),
            agent: TelegramAgent::default(),
            bots: Vec::new(),
            active_bot: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: String,
    /// See [`raw::RawConfig::allowed_hosts`].
    pub allowed_hosts: Vec<String>,
    pub state_db: PathBuf,
    pub worktree_root: PathBuf,
    pub repo_path: PathBuf,
    pub repo_default_branch: String,
    pub worktree_branch_prefix: String,
    pub system_prompt_file: PathBuf,
    pub cache_hit_warn_threshold: f64,
    pub shell_command_timeout: Duration,
    pub shell_command_timeout_raw: String,
    pub task_timeout: Duration,
    pub kill_grace: Duration,
    pub dry_run: bool,
    pub task_key_prefix: String,
    pub display_timezone: crate::tz::DisplayTz,
    /// Set when `display_timezone` or `[ui] timezone` is not a valid IANA name.
    /// Config still loads (falls back to local); `atr doctor` warns.
    pub timezone_error: Option<String>,
    pub github: GithubConfig,
    pub github_poll_interval: Duration,
    pub telegram: TelegramConfig,
    pub slack: SlackConfig,
    pub dashboard: DashboardConfig,
    pub handoff: HandoffConfig,
    pub shadow: ShadowConfig,
    pub verify: VerifyConfig,
    pub checklist: ChecklistConfig,
    /// `[proof]`: app repos with a loop-flow scope and a standing approval.
    pub proof: ProofConfig,
    pub scratch: ScratchConfig,
    pub lessons: LessonsConfig,
    /// `[swarm_awareness]`: same-repo parallel-task overlap notes & messaging (off by default).
    pub swarm_awareness: SwarmAwarenessConfig,
    pub log: LogConfig,
    pub gc: GcConfig,
    pub update: UpdateConfig,
    /// `[upgrade]`: follow the hub's version (#418).
    pub upgrade: UpgradeConfig,
    pub notify: NotifyConfig,
    pub presets: Vec<Preset>,
    pub providers: Vec<Provider>,
    /// Explicit `[[repo]]` entries only. Use [`Config::effective_repos`] for the
    /// watch list (falls back to `repo_path` + `[github].repo`).
    pub repos: Vec<RepoEntry>,
    pub driver: String,
    pub planner: PlannerConfig,
    pub review: ReviewConfig,
    pub plugin: PluginConfig,
    pub mcp: McpConfig,
    pub cache: CacheConfig,
    pub worktree: WorktreeConfig,
    pub tui: TuiConfig,
    /// Explicit `[[source]]` entries. Empty means built-in defaults.
    pub sources: Vec<SourceEntry>,
    pub max_prompt_bytes: u64,
    pub desktop_check: String,
    pub retry: RetryConfig,
    /// Re-queue in-flight turns cut off only because `atr serve` restarted.
    pub restart: RestartConfig,
    pub host: HostConfig,
    /// `[hub_report]`: where this worker pushes its task reports and
    /// heartbeat. Off (empty `hub_url`) by default.
    pub hub_report: crate::hub_report::Settings,
    /// `[prompt_alert]`: opt-in worker check for macOS human prompts and daily
    /// CLI login health (#510). Off by default.
    pub prompt_alert: crate::prompt_alert::Settings,
    /// `[hub]`: off by default.
    pub hub: crate::hub_config::HubConfig,
    /// `[[worker]]` entries (used only when the hub is enabled).
    pub workers: Vec<crate::hub_config::WorkerEntry>,
    /// `[shared_config]`: publish (hub) or follow (worker) the shared class
    /// lists and repo list. Off by default.
    pub shared_config: crate::shared_config::Settings,
    /// Set by `load_config` on a worker that applied the hub's lists.
    pub shared_applied: Option<crate::shared_config::Applied>,
    /// Automatic reaper, sealed-summary settle, cleanup, and health file.
    pub selfheal: SelfhealConfig,
    /// `[selfcheck]`: periodic stuck-work sweep (detect, safe fix, alert once).
    pub selfcheck: SelfcheckConfig,
    /// Omit = overflow on cap only when the task did not pin a provider.
    pub overflow_on_cap: Option<bool>,
    /// Extra directories (besides the worktree) whose recent file writes count
    /// as heartbeat liveness.
    pub liveness_paths: Vec<PathBuf>,
    /// `[labels.<name>]` overrides. Lookup is case-insensitive on the name.
    pub labels: BTreeMap<String, LabelPolicy>,
    /// Keys in the file this binary does not know (ignored; `atr doctor` warns).
    /// Dotted paths such as `compare.enabled` or `provider.0.foo`.
    pub unknown_keys: Vec<UnknownKey>,
}

/// A config key this binary does not recognise. Ignored on load so a config
/// written for a newer atr still works after a rollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownKey {
    pub path: String,
    pub nearest: Option<String>,
}

impl std::fmt::Display for UnknownKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.nearest {
            Some(n) => write!(f, "`{}` (did you mean `{n}`?)", self.path),
            None => write!(f, "`{}`", self.path),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CacheConfig {
    pub worktree_pool: bool,
    pub headline_min_input: i64,
    pub avoidable_miss_warn_rate: f64,
    /// Untracked paths (relative to the worktree root) that never count as
    /// undelivered work in a pool slot. Default `.boost`, `.boostgraph`.
    pub slot_ignore_untracked: Vec<String>,
}

/// `[worktree]` (#364).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeConfig {
    /// How long a finished task may hold a pool slot with undelivered work
    /// before atr releases it like `atr slots release`. `None` = never.
    pub held_slot_release_after: Option<Duration>,
    /// How long a TUI or chat assistant session (Telegram or Slack) may sit
    /// idle holding a pool slot with undelivered work before atr releases it
    /// the same way.
    /// `None` (the default) = never.
    pub held_slot_idle_release: Option<Duration>,
}

/// The default of `[worktree] held_slot_release_after`, and the age past
/// which `atr doctor` warns about a held slot while auto-release is off.
pub const HELD_SLOT_RELEASE_AFTER_DEFAULT: Duration = Duration::from_secs(24 * 3600);

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            held_slot_release_after: Some(HELD_SLOT_RELEASE_AFTER_DEFAULT),
            held_slot_idle_release: None,
        }
    }
}

/// `held_slot_release_after`: absent = 24h; `off`, `never`, `none`, `0`,
/// `0s` or empty = never.
pub(crate) fn parse_held_slot_release_after(raw: Option<&str>) -> Result<Option<Duration>> {
    let Some(raw) = raw else {
        return Ok(Some(HELD_SLOT_RELEASE_AFTER_DEFAULT));
    };
    let t = raw.trim();
    if t.is_empty()
        || matches!(
            t.to_ascii_lowercase().as_str(),
            "off" | "never" | "none" | "0"
        )
    {
        return Ok(None);
    }
    let d = parse_duration(t).context("[worktree] held_slot_release_after")?;
    Ok((!d.is_zero()).then_some(d))
}

/// `held_slot_idle_release`: absent, `off`, `never`, `none`, `0`, `0s` or
/// empty = never (opt-in); otherwise a duration.
pub(crate) fn parse_held_slot_idle_release(raw: Option<&str>) -> Result<Option<Duration>> {
    let Some(t) = raw.map(str::trim) else {
        return Ok(None);
    };
    if t.is_empty()
        || matches!(
            t.to_ascii_lowercase().as_str(),
            "off" | "never" | "none" | "0"
        )
    {
        return Ok(None);
    }
    let d = parse_duration(t).context("[worktree] held_slot_idle_release")?;
    Ok((!d.is_zero()).then_some(d))
}

#[derive(Debug, Clone)]
pub struct McpConfig {
    pub enabled: bool,
    pub token_env: String,
    pub token_file: PathBuf,
}

#[derive(Debug, Clone)]
pub struct PlannerConfig {
    pub mode: PlannerMode,
    pub auto_chars: usize,
    pub max_turns: u32,
    pub max_subtasks: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannerMode {
    Auto,
    Always,
    Off,
}

impl PlannerMode {
    fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "always" | "on" | "true" => Ok(Self::Always),
            "off" | "false" | "disabled" => Ok(Self::Off),
            other => bail!("planner mode {other:?} must be auto, always, or off"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReviewConfig {
    pub enabled: bool,
    pub max_rounds: u32,
    pub max_turns: u32,
}

#[derive(Debug, Clone)]
pub struct PluginConfig {
    pub test_command: String,
}

#[derive(Debug, Clone, Default)]
pub struct NotifyConfig {
    /// `sh -c` command; empty = off.
    pub command: String,
    pub timeout: Duration,
    pub tincan: TincanConfig,
    /// `[notify] human_classes`: needs-attention classes that are not sent
    /// back to the repo owner (#424). Empty = every class goes to the owner.
    pub human_classes: Vec<String>,
}

/// `[notify.tincan]`. Empty `events` after parse is the built-in default set.
#[derive(Debug, Clone)]
pub struct TincanConfig {
    pub enabled: bool,
    pub bin: String,
    pub default_agent: String,
    /// Canonical event names. Empty input at load becomes
    /// [`crate::notify::TINCAN_DEFAULT_EVENTS`].
    pub events: Vec<String>,
    pub timeout: Duration,
    pub urgent: bool,
}

impl Default for TincanConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bin: default_tincan_bin(),
            default_agent: String::new(),
            events: crate::notify::default_tincan_event_names(),
            timeout: Duration::from_secs(10),
            urgent: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub enabled: bool,
    pub max_attempts: u32,
    pub backoff: Vec<Duration>,
    pub backoff_raw: Vec<String>,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_attempts: default_retry_attempts(),
            backoff: vec![
                Duration::from_secs(60),
                Duration::from_secs(120),
                Duration::from_secs(240),
                Duration::from_secs(480),
            ],
            backoff_raw: default_retry_backoff(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RestartConfig {
    pub resume: bool,
}

impl Default for RestartConfig {
    fn default() -> Self {
        Self { resume: true }
    }
}

#[derive(Debug, Clone)]
pub struct SelfhealConfig {
    pub enabled: bool,
    pub reap: bool,
    pub settle: bool,
    pub cleanup: bool,
    pub check: bool,
    pub interval: Duration,
    pub check_interval: Duration,
    pub stuck_timeout: Duration,
    pub artifact_age: Duration,
    pub slot_grace: Duration,
    pub disk_min_mb: u64,
    pub health_dir: PathBuf,
    pub lock_files: Vec<String>,
    pub prune_dirs: Vec<String>,
    pub summary_names: Vec<String>,
}

impl Default for SelfhealConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            reap: true,
            settle: true,
            cleanup: true,
            check: true,
            interval: Duration::from_secs(30),
            check_interval: Duration::from_secs(5 * 60),
            stuck_timeout: Duration::from_secs(10 * 60),
            artifact_age: Duration::from_secs(14 * 86400),
            slot_grace: Duration::from_secs(2 * 60),
            disk_min_mb: default_selfheal_disk(),
            health_dir: expand_path(&default_selfheal_health_dir()),
            lock_files: default_selfheal_locks(),
            prune_dirs: Vec::new(),
            summary_names: default_selfheal_summaries(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SelfcheckConfig {
    pub enabled: bool,
    pub fix: bool,
    pub alert: bool,
    pub interval: Duration,
    pub stall_after: Duration,
    pub held_after: Duration,
    pub assign_after: Duration,
    pub slot_idle: Duration,
}

impl Default for SelfcheckConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            fix: true,
            alert: true,
            interval: Duration::from_secs(10 * 60),
            stall_after: Duration::from_secs(30 * 60),
            held_after: Duration::from_secs(10 * 60),
            assign_after: Duration::from_secs(30 * 60),
            slot_idle: Duration::from_secs(60 * 60),
        }
    }
}

/// How high kernel memory pressure may be before a start waits.
/// `Off` is the default so an upgrade does not change admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPressureCap {
    /// Ignore pressure.
    Off,
    /// Wait on warn and critical.
    Normal,
    /// Wait only on critical.
    Warn,
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub enabled: bool,
    pub max_load: f64,
    pub min_memory_mb: u64,
    /// Available-RAM floor for a testing start. `0` uses [`Self::min_memory_mb`].
    pub min_testing_memory_mb: u64,
    pub max_memory_pressure: MemoryPressureCap,
    /// Available memory floor as a percent of the installed RAM (the same
    /// available figure as `min_memory_mb`). `0` ignores it.
    pub min_memory_free_pct: u8,
    /// Swap used, MiB. `0` ignores swap.
    pub max_swap_used_mb: u64,
    pub settle: Duration,
    /// Extra clean time after a load/memory/pressure/swap block before the next start.
    pub gate_cooldown: Duration,
    pub runner_lock_path: PathBuf,
    /// Concurrent testing + coding tasks. `0` does not cap. Research is not included.
    pub max_total: u32,
    /// Concurrent testing/proof tasks. `0` does not cap.
    pub max_testing: u32,
    /// Concurrent coding tasks. `0` does not cap.
    pub max_coding: u32,
    /// Concurrent light research tasks. `0` does not cap. Does not count toward `max_total`.
    pub max_research: u32,
    /// Concurrent heavy runs (atr coding runs, proof lanes that boot a
    /// simulator or emulator, and live external markers). `0` does not cap.
    pub max_heavy: u32,
    /// Opt-in load/memory-aware admission (#508). Off = fixed caps only.
    pub adaptive: bool,
    /// Testing + coding cap while the host is idle enough. Only above
    /// `max_total`; `0` (or not above it) leaves adaptive admission off.
    pub max_total_adaptive: u32,
    /// Load per core under which the adaptive room is open.
    pub adaptive_max_load: f64,
    /// Available memory percent (of installed RAM) at or above which the
    /// adaptive room is open. `0` ignores it.
    pub adaptive_min_available_pct: u8,
    /// External heavy-job marker directory. Empty = off.
    pub external_jobs_dir: PathBuf,
    /// How long a marker without a readable pid still counts.
    pub external_job_ttl: Duration,
    /// Build/test parallelism for children on a busy host. `0` = auto.
    pub build_jobs: u32,
    /// Load per core at which the build-jobs cap applies. `0` = never.
    pub build_jobs_load: f64,
    /// `nice` increment for agent and verify children. `0` = off.
    pub nice: i32,
    /// Longest wait for the host gate before verify commands. Zero = no wait.
    pub verify_wait: Duration,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_load: default_host_load(),
            min_memory_mb: default_host_mem(),
            min_testing_memory_mb: 0,
            max_memory_pressure: MemoryPressureCap::Off,
            min_memory_free_pct: 0,
            max_swap_used_mb: 0,
            settle: Duration::from_secs(30),
            gate_cooldown: Duration::ZERO,
            runner_lock_path: PathBuf::new(),
            max_total: 0,
            max_testing: 0,
            max_coding: 0,
            max_research: 0,
            max_heavy: 0,
            adaptive: false,
            max_total_adaptive: 0,
            adaptive_max_load: default_host_adaptive_load(),
            adaptive_min_available_pct: default_host_adaptive_avail_pct(),
            external_jobs_dir: PathBuf::new(),
            external_job_ttl: Duration::from_secs(6 * 3600),
            build_jobs: 0,
            build_jobs_load: default_host_build_jobs_load(),
            nice: 0,
            verify_wait: Duration::from_secs(300),
        }
    }
}

fn build_presets(raw_presets: Vec<RawPreset>) -> Result<Vec<Preset>> {
    let mut presets = Vec::with_capacity(raw_presets.len());
    let mut preset_names = std::collections::HashSet::new();
    for pr in raw_presets {
        if !preset_names.insert(pr.name.clone()) {
            bail!("duplicate preset name {:?}", pr.name);
        }
        provider::validate_kind("preset", &pr.name, &pr.kind)?;
        presets.push(Preset {
            name: pr.name,
            kind: pr.kind,
            model: pr.model,
            cli: pr.cli,
        });
    }
    Ok(presets)
}

fn display_tz_raw(ui_timezone: &str, display_timezone: &str) -> String {
    {
        let ui = ui_timezone.trim();
        if !ui.is_empty() {
            ui.to_string()
        } else {
            display_timezone.trim().to_string()
        }
    }
}

impl Config {
    /// Provider concurrency passed to `try_start_run`. `max_parallel = 0` defers
    /// to host slots (no per-provider cap).
    pub fn provider_run_cap(&self, max_parallel: u32) -> u32 {
        if max_parallel == 0 {
            u32::MAX
        } else {
            max_parallel
        }
    }

    /// Worktree pool width. An explicit provider cap wins. `0` uses the widest
    /// host slot, or 4 when every host slot is unset.
    pub fn provider_pool_width(&self, max_parallel: u32) -> u32 {
        if max_parallel > 0 {
            return max_parallel;
        }
        let n = self
            .host
            .max_total
            .max(self.host.max_coding)
            .max(self.host.max_testing)
            .max(self.host.max_research);
        if n == 0 {
            4
        } else {
            n
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateConfig {
    pub github_repo: String,
}

/// `[upgrade]` (#418).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpgradeConfig {
    /// Upgrade to the hub's exact version when idle (`src/follow_hub.rs`).
    pub follow_hub: bool,
}

/// Why a provider was skipped after the run wall-clock cap (not a usage limit).
pub const WALL_CLOCK_CAP_REASON: &str = "wall_clock_cap";

/// Run outcome when `run_timeout` fires. Distinct from heartbeat `stalled`.
pub const RUN_TIMEOUT_OUTCOME: &str = "run_timeout";
/// Run outcome when a proof lane's evidence records a hard flow failure
/// (e.g. `lanes.txt` `stopped on <flow>`) and atr stops the run early.
pub const PROOF_HARD_FAIL_OUTCOME: &str = "proof_hard_fail";
/// Run outcome when a proof lane that was to run again reported a verdict
/// without a suite run of its own (#686, `src/proof/attempt.rs`).
pub const PROOF_NOT_RERUN_OUTCOME: &str = "proof_not_rerun";
/// Default `[github] label`. Existing configs keep whatever they already set.
pub const DEFAULT_GITHUB_LABEL: &str = "for:atr";

/// A `label` setting as its label set: comma-separated, any of them matches.
/// Trims, drops empties, and dedupes (GitHub label names ignore case).
pub fn parse_labels(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for label in raw.split(',').map(str::trim).filter(|l| !l.is_empty()) {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(label)) {
            out.push(label.to_string());
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct DashboardConfig {
    pub enabled: bool,
    pub bind: String,
    pub public_url: String,
    /// `atr serve --role worker` serves its own small page at `/` either way
    /// (`crate::worker_page`). With this set, this machine's full page also
    /// answers at `/machine`, local requests only. See `dashboard::Surface`.
    pub worker_page: bool,
}

impl Default for DashboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind: default_dashboard_bind(),
            public_url: String::new(),
            worker_page: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogConfig {
    pub path: PathBuf,
    pub max_bytes: u64,
    pub keep: u32,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            max_bytes: 5 * 1024 * 1024,
            keep: default_log_keep(),
        }
    }
}

/// `[gc] on_task_end`: what happens to a per-task worktree when its task ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskEndGc {
    /// Keep the tree until `worktree_retention`.
    Off,
    /// Remove a clean tree whose work is delivered. Anything else stays.
    Delivered,
    /// `Delivered`, and a failed or cancelled task's leftovers are saved
    /// under `refs/atr/leftover/...` before its tree is removed.
    Save,
}

impl TaskEndGc {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "delivered" => Ok(Self::Delivered),
            "save" => Ok(Self::Save),
            "off" => Ok(Self::Off),
            other => bail!("[gc] on_task_end must be delivered, save or off (got {other:?})"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Delivered => "delivered",
            Self::Save => "save",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GcConfig {
    /// Local `HH:MM`. `""` and `"off"` mean no automatic gc.
    pub daily: String,
    pub worktree_retention: Duration,
    pub shadow_min_age: Duration,
    pub event_retention: Duration,
    pub run_retention: Duration,
    pub session_files: bool,
    pub on_task_end: TaskEndGc,
    /// `0` never removes a pool slot.
    pub pool_idle_days: u32,
    /// Plain relative directories; only git-ignored files in them are removed.
    pub pool_clean: Vec<String>,
    pub pool_git_gc: bool,
    /// `0` is off.
    pub min_free_gb: u64,
    /// `0` is off.
    pub warn_size_gb: u64,
}

impl GcConfig {
    /// The daily gc time, or `None` when automatic gc is off (`""`, `"off"`)
    /// or the value is not `HH:MM`.
    pub fn daily_time(&self) -> Option<(u32, u32)> {
        let spec = self.daily.trim();
        if self.daily_off() {
            return None;
        }
        let (h, m) = spec.split_once(':')?;
        let (h, m): (u32, u32) = (h.trim().parse().ok()?, m.trim().parse().ok()?);
        (h < 24 && m < 60).then_some((h, m))
    }

    /// `daily` was turned off on purpose (not a typo).
    pub fn daily_off(&self) -> bool {
        let spec = self.daily.trim();
        spec.is_empty() || spec.eq_ignore_ascii_case("off")
    }

    /// How long a pool slot must be unused before gc may remove it.
    pub fn pool_idle(&self) -> Option<Duration> {
        (self.pool_idle_days > 0)
            .then(|| Duration::from_secs(u64::from(self.pool_idle_days) * 86400))
    }
}

impl Default for GcConfig {
    fn default() -> Self {
        Self {
            daily: default_gc_daily(),
            worktree_retention: Duration::from_secs(14 * 86400),
            shadow_min_age: Duration::from_secs(7 * 86400),
            event_retention: Duration::from_secs(30 * 86400),
            run_retention: Duration::from_secs(30 * 86400),
            session_files: false,
            on_task_end: TaskEndGc::Delivered,
            pool_idle_days: default_gc_pool_idle_days(),
            pool_clean: default_gc_pool_clean(),
            pool_git_gc: true,
            min_free_gb: 0,
            warn_size_gb: default_gc_warn_size_gb(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VerifyConfig {
    pub enabled: bool,
    pub timeout: Duration,
    pub max_retries: u32,
    pub no_shell_extra_retries: u32,
    pub commands: Vec<String>,
    pub max_output_bytes: usize,
    pub only_listed_repos: bool,
    pub protect_tests: bool,
    pub protect_tests_skip_label: String,
    pub test_globs: Vec<String>,
    pub pass_env: Vec<String>,
    pub repos: Vec<VerifyRepo>,
}

impl VerifyConfig {
    /// Verify follow-ups allowed for a task on `p`: `max_retries`, plus
    /// `no_shell_extra_retries` when the provider has no shell.
    pub fn retries_for(&self, p: &Provider) -> u32 {
        if p.has_shell() {
            self.max_retries
        } else {
            self.max_retries.saturating_add(self.no_shell_extra_retries)
        }
    }
}

#[derive(Debug, Clone)]
pub struct VerifyRepo {
    pub path: PathBuf,
    pub enabled: bool,
    pub commands: Vec<String>,
    pub test_globs: Vec<String>,
}

/// Which providers `[scratch]` cleanup applies to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScratchScope {
    /// Only providers without a shell (`Provider::has_shell() == false`).
    #[default]
    NoShell,
    /// Every provider.
    All,
}

#[derive(Debug, Clone)]
pub struct ScratchConfig {
    pub drop: bool,
    pub revert_docs: bool,
    pub scope: ScratchScope,
}

impl ScratchConfig {
    /// Whether cleanup runs for this provider (`None`: unknown provider,
    /// treated as having a shell).
    pub fn applies_to(&self, provider: Option<&Provider>) -> bool {
        if !(self.drop || self.revert_docs) {
            return false;
        }
        match self.scope {
            ScratchScope::All => true,
            ScratchScope::NoShell => provider.is_some_and(|p| !p.has_shell()),
        }
    }
}

/// `[lessons]`: short per-repo notes from earlier runs, injected into the
/// per-task prompt tail on first runs. Off by default.
#[derive(Debug, Clone)]
pub struct LessonsConfig {
    pub enabled: bool,
    /// Max stored lessons per repo (oldest unpinned pruned first).
    pub max_entries: usize,
    /// Max bytes of the injected `## Repo lessons (atr)` block.
    pub max_bytes: usize,
    /// Provider for the automatic reflect step; empty = the driver.
    pub provider: String,
    /// Unpinned lessons not created or injected within this long are dropped.
    pub ttl: Duration,
    /// Signals that trigger a reflection after a task ends.
    pub on: Vec<String>,
}

impl Default for LessonsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_entries: default_lessons_entries(),
            max_bytes: 4096,
            provider: String::new(),
            ttl: Duration::from_secs(30 * 86_400),
            on: default_lessons_on(),
        }
    }
}

/// `[swarm_awareness]`: overlap notes when another parallel task edits a file
/// this task already read, plus same-repo task-to-task messages. Off by default.
#[derive(Debug, Clone)]
pub struct SwarmAwarenessConfig {
    pub enabled: bool,
    /// Per-task label that opts a task out of swarm awareness.
    pub opt_out_label: String,
    /// Periodic worktree diff check interval while parallel tasks run.
    pub check_interval: Duration,
    /// Rate-limit window for overlap notes delivered to one task.
    pub rate_limit: Duration,
    /// Maximum overlap notes queued to one task within `rate_limit`.
    pub max_notes: u32,
}

impl Default for SwarmAwarenessConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            opt_out_label: default_swarm_opt_out_label(),
            check_interval: Duration::from_secs(15),
            rate_limit: Duration::from_secs(300),
            max_notes: default_swarm_max_notes(),
        }
    }
}

/// `Default` is for tests and struct updates only: it leaves both idle
/// shutdown windows at `0` (never). The live defaults (20 minutes each)
/// come from `RawProof`, which every loaded config goes through.
#[derive(Debug, Clone, Default)]
pub struct ProofConfig {
    /// Lower-case repo names (last path or slug part).
    pub app_repos: Vec<String>,
    pub standing_approval: String,
    /// Expanded `scope_file`, `None` when unset.
    pub scope_file: Option<PathBuf>,
    /// Idle minutes before atr shuts down the iOS simulators it booted
    /// (`crate::simidle`). `0` = never.
    pub simulator_idle_shutdown_minutes: u64,
    /// Idle minutes before atr stops the Android emulators it started
    /// (`crate::emuidle`). `0` = never.
    pub emulator_idle_shutdown_minutes: u64,
    /// Loops when one loop is quick; `0` = the scope file's `loop_count`.
    pub loop_count_fast: u32,
    /// Loops when one loop takes longer than `loop_minutes_threshold`.
    pub loop_count_slow: u32,
    /// `0` = the loop count does not depend on the loop's cost.
    pub loop_minutes_threshold: u32,
    /// `[proof.repo.<name>]`, the name lower-case.
    pub repos: Vec<ProofRepo>,
}

/// `[proof.repo.<name>]`: one app repo's proof lane settings
/// (`crate::proof_scope`, `crate::proof_credit`, `crate::proof_preflight`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProofRepo {
    /// Lower-case repo name (last path or slug part).
    pub name: String,
    pub config_only_globs: Vec<String>,
    pub config_only_loop_flows: Vec<String>,
    pub carry_over: bool,
    pub preflight: bool,
    /// Trimmed and `~`-expanded; empty = no env file check.
    pub env_file: String,
    pub ios_bundle_id: String,
    pub android_package: String,
    /// Trimmed and `~`-expanded (so `~/…` is absolute, not under the
    /// worktree); empty = no E2E dependency install (#697).
    pub e2e_dir: String,
}

impl ProofRepo {
    /// The Dev Client id for `lane` (`ios` / `android`); `None` when unset.
    pub fn dev_client_for(&self, lane: &str) -> Option<&str> {
        let id = match lane {
            "android" => self.android_package.as_str(),
            _ => self.ios_bundle_id.as_str(),
        };
        Some(id).filter(|s| !s.is_empty())
    }
}

impl ProofConfig {
    /// Whether `repo` (a path, a GitHub slug or a name) is one of `app_repos`.
    pub fn is_app_repo(&self, repo: &str) -> bool {
        crate::proof_scope::name_listed(&self.app_repos, repo)
    }

    /// The `[proof.repo.<name>]` table for `repo` (a path, a GitHub slug or
    /// a name), matched like `app_repos`.
    pub fn repo_settings(&self, repo: &str) -> Option<&ProofRepo> {
        let name = crate::proof_scope::repo_basename(repo);
        if name.is_empty() {
            return None;
        }
        self.repos
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(&name))
    }
}

#[derive(Debug, Clone)]
pub struct ChecklistConfig {
    pub enabled: bool,
    pub max_bytes: usize,
}

fn proof_repos(raw: &BTreeMap<String, raw::RawProofRepo>) -> Vec<ProofRepo> {
    fn list(v: &[String]) -> Vec<String> {
        v.iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
    raw.iter()
        .filter_map(|(name, r)| {
            let name = crate::proof_scope::repo_basename(name).to_ascii_lowercase();
            (!name.is_empty()).then(|| ProofRepo {
                name,
                config_only_globs: list(&r.config_only_globs),
                config_only_loop_flows: list(&r.config_only_loop_flows),
                carry_over: r.carry_over,
                preflight: r.preflight,
                env_file: Some(r.env_file.trim())
                    .filter(|s| !s.is_empty())
                    .map(|s| expand_path(s).display().to_string())
                    .unwrap_or_default(),
                ios_bundle_id: r.ios_bundle_id.trim().to_string(),
                android_package: r.android_package.trim().to_string(),
                e2e_dir: Some(r.e2e_dir.trim())
                    .filter(|s| !s.is_empty())
                    .map(|s| expand_path(s).display().to_string())
                    .unwrap_or_default(),
            })
        })
        .collect()
}

pub fn expand_path(p: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(p.trim()).into_owned())
}

pub(super) fn expand_paths(raw: &[String]) -> Vec<PathBuf> {
    raw.iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(expand_path)
        .collect()
}

/// If the configured path is the default and does not exist yet, reuse an
/// existing `~/.config/atr/state.db` instead of starting a silent empty DB.
pub fn resolve_state_db(configured: PathBuf) -> PathBuf {
    resolve_state_db_paths(
        configured,
        expand_path("~/.config/atr/state.db"),
        default_state_db_path(),
    )
}

pub fn resolve_state_db_paths(
    configured: PathBuf,
    legacy: PathBuf,
    default_new: PathBuf,
) -> PathBuf {
    if configured.exists() {
        return configured;
    }
    if configured == default_new && legacy.exists() {
        tracing::warn!(
            configured = %configured.display(),
            existing = %legacy.display(),
            "configured state_db does not exist; using existing ~/.config/atr/state.db so an upgrade does not start a fresh database"
        );
        return legacy;
    }
    configured
}

impl TelegramAssistant {
    /// `providers` and a non-empty `provider` are both set (`providers` wins).
    pub fn both_set(&self) -> bool {
        !self.providers.is_empty() && !self.provider.trim().is_empty()
    }

    /// Human form of the configured choice: `grok > codex > claude`, the
    /// single pin, or `first available (grok first)` (the default order, #400).
    pub fn display(&self) -> String {
        if !self.providers.is_empty() {
            self.providers.join(" > ")
        } else if !self.provider.trim().is_empty() {
            self.provider.trim().to_string()
        } else {
            "first available (grok first)".into()
        }
    }
}
impl Config {
    /// Ordered provider list for a Telegram/Slack assistant turn (#400):
    /// `[telegram.assistant] providers` when set; empty when only the single
    /// `provider` pin is set (that keeps its own path); otherwise every
    /// `[[provider]]` with the Grok Build (`kind = "grok"`) ones first, then
    /// the rest in file order. A limited or cooling provider is skipped, so
    /// the turn fails over down this list.
    pub fn assistant_order(&self) -> Vec<String> {
        self.order_of(&self.telegram.assistant)
    }

    fn order_of(&self, ast: &TelegramAssistant) -> Vec<String> {
        if !ast.providers.is_empty() {
            return ast.providers.clone();
        }
        if !ast.provider.trim().is_empty() {
            return Vec::new();
        }
        let grok = self.providers.iter().filter(|p| p.kind == "grok");
        let rest = self.providers.iter().filter(|p| p.kind != "grok");
        grok.chain(rest).map(|p| p.name.clone()).collect()
    }

    pub fn from_raw(raw: RawConfig) -> Result<Self> {
        if raw.providers.is_empty() {
            bail!("config has no [[provider]] entries; order must be set in TOML");
        }
        let presets = build_presets(raw.presets)?;
        let mut providers = Vec::with_capacity(raw.providers.len());
        let mut seen = std::collections::HashSet::new();
        for p in raw.providers {
            if !seen.insert(p.name.clone()) {
                bail!("duplicate provider name {:?}", p.name);
            }
            provider::validate_kind("provider", &p.name, &p.kind)?;
            let kd = kind_defaults(&p.kind);
            let kd_ref = kd.as_ref();
            let reported_raw = if p.reported_usage.trim().is_empty() {
                kd_ref
                    .map(|k| k.reported_usage.to_string())
                    .unwrap_or_else(|| "none".into())
            } else {
                p.reported_usage.trim().to_ascii_lowercase()
            };
            let reported_usage = match reported_raw.as_str() {
                "" | "none" => "none".into(),
                "claude_stream" | "grok_billing" => reported_raw,
                other => bail!(
                    "provider {:?} reported_usage {other:?} must be claude_stream, grok_billing, or none",
                    p.name
                ),
            };
            if !(0.0..=1.0).contains(&p.skip_at) {
                bail!(
                    "provider {:?} skip_at {} must be between 0 and 1",
                    p.name,
                    p.skip_at
                );
            }
            let args = if p.args.is_empty() {
                kd_ref
                    .map(|k| k.args.iter().map(|s| (*s).to_string()).collect())
                    .unwrap_or_default()
            } else {
                p.args
            };
            let config_overrides = match p.config_overrides {
                Some(v) => v,
                None => kd_ref
                    .map(|k| {
                        k.config_overrides
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            let heartbeat_raw = if !p.health.heartbeat_timeout.trim().is_empty() {
                p.health.heartbeat_timeout.clone()
            } else if !p.heartbeat_timeout.trim().is_empty() {
                p.heartbeat_timeout.clone()
            } else {
                default_heartbeat()
            };
            let model = fill_model_from_preset(p.model, &p.preset, &presets);
            let fallback_models = match p.fallback_models {
                Some(v) => v
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
                None if p.kind == "agy" => crate::model_fallback::AGY_DEFAULT_FALLBACK
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                None => Vec::new(),
            };
            let keep_alive = if p.keep_alive.trim().is_empty() {
                default_keep_alive(&p.preset, &model)
            } else {
                p.keep_alive.trim().to_string()
            };
            let keepwarm = crate::keepwarm::KeepWarm::from_raw(
                &p.kind,
                &p.keepwarm,
                &p.keepwarm_ttl,
                p.keepwarm_max_pings,
                p.keepwarm_min_tokens,
            )
            .with_context(|| format!("[[provider]] {}", p.name))?;
            providers.push(Provider {
                keepwarm,
                capabilities: p.capabilities.clone(),
                allow_shell: p.allow_shell,
                native_agents_md: p
                    .native_agents_md
                    .unwrap_or_else(|| default_native_agents_md(&p.kind)),
                kill_switch: raw::raw_kill_switch(
                    &format!("[[provider]] {}", p.name),
                    p.max_tokens,
                    p.max_cost_usd,
                    p.max_turns_total,
                    p.max_repeated_failures,
                )?,
                name: p.name,
                kind: p.kind.clone(),
                preset: p.preset.clone(),
                enabled: p.enabled,
                cli: resolve_cli(&p.kind, &p.cli),
                legacy_expected_version: p
                    .expected_version
                    .as_deref()
                    .is_some_and(|s| !s.is_empty()),
                version_args: p.version_args,
                model,
                fallback_models,
                model_flag: fill_string(
                    p.model_flag,
                    kd_ref.map(|k| k.model_flag).unwrap_or("--model"),
                ),
                max_parallel: p.max_parallel.max(1),
                cooldown_after_limit: parse_duration(&p.cooldown_after_limit)?,
                degraded_after_stall: parse_duration(&p.degraded_after_stall)?,
                heartbeat_timeout: parse_duration(&heartbeat_raw)?,
                run_timeout: parse_duration(&p.run_timeout)?,
                resume_flag: fill_string(
                    p.resume_flag,
                    kd_ref.map(|k| k.resume_flag).unwrap_or(""),
                ),
                session_id_flag: fill_string(
                    p.session_id_flag,
                    kd_ref.map(|k| k.session_id_flag).unwrap_or(""),
                ),
                cwd_flag: fill_string(p.cwd_flag, kd_ref.map(|k| k.cwd_flag).unwrap_or("")),
                permission_mode: fill_string(
                    p.permission_mode,
                    kd_ref.map(|k| k.permission_mode).unwrap_or(""),
                ),
                permission_mode_flag: fill_string(
                    p.permission_mode_flag,
                    kd_ref
                        .map(|k| k.permission_mode_flag)
                        .unwrap_or("--permission-mode"),
                ),
                prompt_mode: fill_string(
                    p.prompt_mode,
                    kd_ref.map(|k| k.prompt_mode).unwrap_or("file"),
                ),
                prompt_file_prefix: fill_string(
                    p.prompt_file_prefix,
                    kd_ref.map(|k| k.prompt_file_prefix).unwrap_or("@"),
                ),
                profile: p.profile,
                sandbox: fill_string(p.sandbox, kd_ref.map(|k| k.sandbox).unwrap_or("")),
                args,
                extra_args: p.extra_args,
                config_overrides,
                quota: {
                    let mut q = Vec::new();
                    for w in p.quota {
                        if !w.budget.is_finite() || w.budget <= 0.0 {
                            continue;
                        }
                        let threshold = if !w.threshold.is_finite() || w.threshold <= 0.0 {
                            default_quota_threshold()
                        } else {
                            w.threshold.min(1.0)
                        };
                        q.push(QuotaWindow {
                            window: parse_duration(&w.window)?,
                            window_raw: w.window,
                            budget: w.budget,
                            unit: QuotaUnit::parse(&w.unit)?,
                            threshold,
                        });
                    }
                    q
                },
                reported_usage,
                skip_at: p.skip_at,
                reported_usage_interval: parse_duration(
                    if p.reported_usage_interval.trim().is_empty() {
                        "10m"
                    } else {
                        &p.reported_usage_interval
                    },
                )?,
                reported_usage_timeout: parse_duration(
                    if p.reported_usage_timeout.trim().is_empty() {
                        "20s"
                    } else {
                        &p.reported_usage_timeout
                    },
                )?,
                health: ProviderHealth {
                    startup_timeout: parse_duration(
                        if p.health.startup_timeout.trim().is_empty() {
                            "90s"
                        } else {
                            &p.health.startup_timeout
                        },
                    )?,
                    heartbeat_timeout: parse_duration(&heartbeat_raw)?,
                    stall_resumes: p.health.stall_resumes.unwrap_or(1),
                    unhealthy_cooldown: parse_duration(
                        if p.health.unhealthy_cooldown.trim().is_empty() {
                            "10m"
                        } else {
                            &p.health.unhealthy_cooldown
                        },
                    )?,
                },
                plugin: p.plugin,
                max_turns: p.max_turns,
                cache_window: if p.cache_window.trim().is_empty() {
                    default_cache_window(&p.kind)
                } else {
                    parse_duration(&p.cache_window)?
                },
                system_prompt_flag: if p.system_prompt_flag.trim().is_empty() {
                    default_system_prompt_flag(&p.kind).to_string()
                } else {
                    p.system_prompt_flag.trim().to_string()
                },
                keep_alive,
            });
        }
        let github_label = raw.github.label.clone();
        let tz_raw = display_tz_raw(&raw.ui.timezone, &raw.display_timezone);
        let (display_timezone, timezone_error) = match crate::tz::DisplayTz::parse(&tz_raw) {
            Ok(tz) => (tz, None),
            Err(e) => (crate::tz::DisplayTz::system(), Some(e.to_string())),
        };
        let hub = crate::hub_config::parse_hub(raw.hub)?;
        let worktree_root = expand_path(&raw.worktree_root);
        Ok(Config {
            unknown_keys: Vec::new(),
            listen: raw.listen,
            allowed_hosts: raw
                .allowed_hosts
                .into_iter()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty() && !h.contains('*'))
                .collect(),
            state_db: resolve_state_db(expand_path(&raw.state_db)),
            worktree_root: worktree_root.clone(),
            repo_path: expand_path(&raw.repo_path),
            repo_default_branch: raw.repo_default_branch,
            worktree_branch_prefix: raw.worktree_branch_prefix,
            system_prompt_file: expand_path(&raw.system_prompt_file),
            cache_hit_warn_threshold: raw.cache_hit_warn_threshold,
            shell_command_timeout: parse_duration(&raw.shell_command_timeout)?,
            shell_command_timeout_raw: raw.shell_command_timeout,
            task_timeout: parse_duration(&raw.task_timeout)?,
            kill_grace: parse_duration(&raw.kill_grace)?,
            dry_run: raw.dry_run,
            task_key_prefix: raw.task_key_prefix,
            max_prompt_bytes: crate::duration::parse_bytes(
                if raw.max_prompt_bytes.trim().is_empty() {
                    "256k"
                } else {
                    &raw.max_prompt_bytes
                },
            )?,
            desktop_check: raw.desktop_check.trim().to_string(),
            display_timezone,
            timezone_error,
            github_poll_interval: parse_duration(if raw.github.poll_interval.trim().is_empty() {
                "60s"
            } else {
                &raw.github.poll_interval
            })?,
            github: validate_github(raw.github)?,
            dashboard: DashboardConfig {
                enabled: raw.dashboard.enabled,
                bind: if raw.dashboard.bind.trim().is_empty() {
                    default_dashboard_bind()
                } else {
                    raw.dashboard.bind.trim().to_string()
                },
                public_url: raw.dashboard.public_url.trim().to_string(),
                worker_page: raw.dashboard.worker_page,
            },
            telegram: {
                let mut t = raw.telegram;
                let shared_env = match t.bot_token_env.trim() {
                    "" => default_tg_token_env(),
                    e => e.to_string(),
                };
                let bots = bots::parse_bots(
                    std::mem::take(&mut t.bots),
                    &worktree_root,
                    &shared_env,
                    &t.token_file,
                    &t.allowed_chat_ids,
                    &t.chat_id_file,
                )?;
                TelegramConfig {
                    bots,
                    active_bot: String::new(),
                    enabled: t.enabled,
                    // The same trimmed name the roster checks read (#673).
                    bot_token_env: shared_env,
                    allowed_chat_ids: t.allowed_chat_ids,
                    allowed_user_ids: t.allowed_user_ids,
                    events: crate::notify::parse_event_names(&t.events)?,
                    alerts: TelegramAlerts::parse(&t.alerts)?,
                    token_file: t.token_file,
                    chat_id_file: t.chat_id_file,
                    prefix: if t.prefix.is_empty() {
                        default_tg_prefix()
                    } else {
                        t.prefix
                    },
                    notify_interval: parse_duration(&t.notify_interval)
                        .unwrap_or(Duration::from_secs(20)),
                    daily_summary: t.daily_summary,
                    api_base: t.api_base,
                    stream_drafts: t.stream_drafts,
                    report_back: t.report_back,
                    model_commands: t.model_commands,
                    watch: WatchConfig {
                        enabled: t.watch.enabled,
                        stuck_after: parse_duration(t.watch.stuck_after.trim())
                            .unwrap_or(Duration::from_secs(2 * 3600)),
                        quiet_hours: t.watch.quiet_hours.trim().to_string(),
                        auto_actions: t
                            .watch
                            .auto_actions
                            .clone()
                            .unwrap_or_default(),
                        pr_check_interval: parse_duration(t.watch.pr_check_interval.trim())
                            .unwrap_or(Duration::from_secs(600)),
                        max_turns_per_day: match t.watch.max_turns_per_day {
                            0 => 20,
                            n => n,
                        },
                    },
                    items: ItemsConfig {
                        enabled: t.items.enabled,
                    },
                    suggestions: SuggestionsConfig {
                        enabled: t.suggestions.enabled,
                        every: parse_duration(t.suggestions.every.trim())
                            .unwrap_or(Duration::from_secs(24 * 3600))
                            .max(Duration::from_secs(3600)),
                        focus: t.suggestions.focus.trim().to_string(),
                        max_turns_per_day: match t.suggestions.max_turns_per_day {
                            0 => 2,
                            n => n,
                        },
                    },
                    skills: SkillsConfig {
                        enabled: t.skills.enabled,
                        dir: expand_path(if t.skills.dir.trim().is_empty() {
                            DEFAULT_SKILLS_DIR
                        } else {
                            t.skills.dir.trim()
                        }),
                    },
                    bot_messages: bots::parse_bot_messages(&t.bot_messages)?,
                    automations: AutomationsConfig {
                        enabled: t.automations.enabled,
                        pr_check_interval: parse_duration(t.automations.pr_check_interval.trim())
                            .unwrap_or(Duration::from_secs(300))
                            .max(Duration::from_secs(60)),
                    },
                    assistant: TelegramAssistant {
                        enabled: t.assistant.enabled,
                        provider: t.assistant.provider,
                        providers: {
                            let mut v: Vec<String> = Vec::new();
                            for n in &t.assistant.providers {
                                let n = n.trim();
                                if !n.is_empty() && !v.iter().any(|x| x == n) {
                                    v.push(n.to_string());
                                }
                            }
                            v
                        },
                        timeout: parse_duration(&t.assistant.timeout)
                            .unwrap_or(Duration::from_secs(600)),
                        session_max_idle: match t.assistant.session_max_idle.trim() {
                            "0" => Duration::ZERO,
                            v => parse_duration(v).unwrap_or(Duration::from_secs(3600)),
                        },
                    },
                    host_dir: resolve_host_dir(&t.host_dir, &t.mini_dir),
                    deny: TelegramDeny {
                        rules: t
                            .deny
                            .rules
                            .into_iter()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect(),
                        wrapper: t.deny.wrapper,
                        protected_branches: crate::deny::protected_branches_of(
                            &t.deny.protected_branches,
                        )?,
                    },
                    agent: parse_telegram_agent(t.agent, &worktree_root),
                }
            },
            slack: {
                let s = raw.slack;
                let mut allowed_user_ids = Vec::new();
                for uid in s.allowed_user_ids {
                    let uid = uid.trim();
                    if !uid.is_empty() && !allowed_user_ids.iter().any(|u| u == uid) {
                        allowed_user_ids.push(uid.to_string());
                    }
                }
                SlackConfig {
                    enabled: s.enabled,
                    bot_token_env: if s.bot_token_env.trim().is_empty() {
                        default_slack_bot_token_env()
                    } else {
                        s.bot_token_env.trim().to_string()
                    },
                    app_token_env: if s.app_token_env.trim().is_empty() {
                        default_slack_app_token_env()
                    } else {
                        s.app_token_env.trim().to_string()
                    },
                    allowed_user_ids,
                    mention_channels: s
                        .mention_channels
                        .iter()
                        .map(|c| c.trim().to_string())
                        .filter(|c| !c.is_empty())
                        .collect(),
                    word_commands: s.word_commands,
                    events: crate::notify::parse_event_names_in(&s.events, "slack.events")?,
                    prefix: if s.prefix.is_empty() {
                        default_tg_prefix()
                    } else {
                        s.prefix
                    },
                    daily_summary: s.daily_summary.trim().to_string(),
                    api_base: s.api_base.trim().to_string(),
                    alerts: SlackAlertsConfig {
                        channel: s.alerts.channel.trim().to_string(),
                        mode: TelegramAlerts::parse_in(&s.alerts.mode, "slack.alerts.mode")?,
                    },
                }
            },
            handoff: HandoffConfig {
                max_bytes: raw.handoff.max_bytes.max(256),
                include_diff: raw.handoff.include_diff,
            },
            shadow: ShadowConfig {
                enabled: raw.shadow.enabled,
                repo: raw.shadow.repo,
                labels: raw.shadow.labels,
                poll_interval: parse_duration(&raw.shadow.poll_interval)?,
                max_parallel: raw.shadow.max_parallel.max(1),
                key_prefix: raw.shadow.key_prefix,
                repo_path: if raw.shadow.repo_path.trim().is_empty() {
                    PathBuf::new()
                } else {
                    expand_path(&raw.shadow.repo_path)
                },
                gh_token_env: if raw.shadow.gh_token_env.trim().is_empty() {
                    default_shadow_token_env()
                } else {
                    raw.shadow.gh_token_env
                },
                verify_mode: match raw.shadow.verify_mode.trim().to_ascii_lowercase().as_str() {
                    "" | "record" => ShadowVerifyMode::Record,
                    "retry" => ShadowVerifyMode::Retry,
                    other => bail!("shadow.verify_mode {other:?} must be record or retry"),
                },
            },
            verify: VerifyConfig {
                enabled: raw.verify.enabled,
                timeout: parse_duration(&raw.verify.timeout)?,
                max_retries: raw.verify.max_retries,
                no_shell_extra_retries: raw.verify.no_shell_extra_retries,
                commands: raw.verify.commands,
                max_output_bytes: raw.verify.max_output_bytes.max(256),
                only_listed_repos: raw.verify.only_listed_repos,
                protect_tests: raw.verify.protect_tests,
                protect_tests_skip_label: if raw.verify.protect_tests_skip_label.trim().is_empty() {
                    default_protect_skip_label()
                } else {
                    raw.verify.protect_tests_skip_label
                },
                test_globs: if raw.verify.test_globs.is_empty() {
                    default_test_globs()
                } else {
                    raw.verify.test_globs
                },
                pass_env: raw.verify.pass_env,
                repos: raw
                    .verify
                    .repos
                    .into_iter()
                    .map(|r| VerifyRepo {
                        path: expand_path(&r.path),
                        enabled: r.enabled,
                        commands: r.commands,
                        test_globs: r.test_globs,
                    })
                    .collect(),
            },
            checklist: ChecklistConfig {
                enabled: raw.checklist.enabled,
                max_bytes: raw.checklist.max_bytes.max(256),
            },
            proof: ProofConfig {
                app_repos: raw
                    .proof
                    .app_repos
                    .iter()
                    .map(|r| crate::proof_scope::repo_basename(r).to_ascii_lowercase())
                    .filter(|r| !r.is_empty())
                    .collect(),
                standing_approval: raw.proof.standing_approval.trim().to_string(),
                scope_file: Some(raw.proof.scope_file.trim())
                    .filter(|s| !s.is_empty())
                    .map(expand_path),
                simulator_idle_shutdown_minutes: raw.proof.simulator_idle_shutdown_minutes,
                emulator_idle_shutdown_minutes: raw.proof.emulator_idle_shutdown_minutes,
                loop_count_fast: raw.proof.loop_count_fast,
                loop_count_slow: raw.proof.loop_count_slow,
                loop_minutes_threshold: raw.proof.loop_minutes_threshold,
                repos: proof_repos(&raw.proof.repo),
            },
            scratch: ScratchConfig {
                drop: raw.scratch.drop,
                revert_docs: raw.scratch.revert_docs,
                scope: raw.scratch.scope,
            },
            lessons: LessonsConfig {
                enabled: raw.lessons.enabled,
                max_entries: raw.lessons.max_entries.clamp(1, 200),
                max_bytes: crate::duration::parse_bytes(
                    if raw.lessons.max_bytes.trim().is_empty() {
                        "4k"
                    } else {
                        &raw.lessons.max_bytes
                    },
                )
                .context("[lessons] max_bytes")?
                .clamp(256, 64 * 1024) as usize,
                provider: raw.lessons.provider.trim().to_string(),
                ttl: parse_duration(if raw.lessons.ttl.trim().is_empty() {
                    "30d"
                } else {
                    &raw.lessons.ttl
                })
                .context("[lessons] ttl")?,
                on: {
                    let mut on = Vec::new();
                    for s in &raw.lessons.on {
                        let s = s.trim();
                        if crate::lessons::SIGNALS.contains(&s) && s != "manual" {
                            on.push(s.to_string());
                        } else {
                            tracing::info!(signal = %s, "ignoring unknown [lessons] on signal");
                        }
                    }
                    on
                },
            },
            swarm_awareness: SwarmAwarenessConfig {
                enabled: raw.swarm_awareness.enabled,
                opt_out_label: raw.swarm_awareness.opt_out_label.trim().to_string(),
                check_interval: {
                    let d =
                        parse_duration(if raw.swarm_awareness.check_interval.trim().is_empty() {
                            "15s"
                        } else {
                            &raw.swarm_awareness.check_interval
                        })
                        .context("[swarm_awareness] check_interval")?;
                    if d < Duration::from_millis(100) {
                        bail!("[swarm_awareness] check_interval must be at least 100ms");
                    }
                    d
                },
                rate_limit: {
                    let d = parse_duration(if raw.swarm_awareness.rate_limit.trim().is_empty() {
                        "5m"
                    } else {
                        &raw.swarm_awareness.rate_limit
                    })
                    .context("[swarm_awareness] rate_limit")?;
                    if d < Duration::from_secs(1) {
                        bail!("[swarm_awareness] rate_limit must be at least 1s");
                    }
                    d
                },
                max_notes: raw.swarm_awareness.max_notes.clamp(1, 100),
            },
            log: LogConfig {
                path: if raw.log.path.trim().is_empty() {
                    PathBuf::new()
                } else {
                    expand_path(&raw.log.path)
                },
                max_bytes: crate::duration::parse_bytes(if raw.log.max_bytes.trim().is_empty() {
                    "5m"
                } else {
                    &raw.log.max_bytes
                })
                .unwrap_or(5 * 1024 * 1024),
                keep: raw.log.keep.max(1),
            },
            update: UpdateConfig {
                github_repo: if raw.update.github_repo.trim().is_empty() {
                    default_update_repo()
                } else {
                    raw.update.github_repo
                },
            },
            upgrade: UpgradeConfig {
                follow_hub: raw.upgrade.follow_hub,
            },
            notify: NotifyConfig {
                command: raw.notify.command.trim().to_string(),
                timeout: if raw.notify.timeout.trim().is_empty() {
                    Duration::from_secs(10)
                } else {
                    parse_duration(&raw.notify.timeout)?
                },
                tincan: parse_tincan(raw.notify.tincan)?,
                human_classes: crate::notify::parse_human_classes(&raw.notify.human_classes)?,
            },
            retry: parse_retry(raw.retry)?,
            restart: RestartConfig {
                resume: raw.restart.resume,
            },
            hub_report: crate::hub_report::parse_settings(raw.hub_report)?,
            prompt_alert: crate::prompt_alert::parse_settings(raw.prompt_alert)?,
            host: parse_host(raw.host)?,
            workers: crate::hub_config::parse_workers(raw.workers, &hub)?,
            hub,
            shared_config: crate::shared_config::parse_settings(raw.shared_config)?,
            shared_applied: None,
            selfheal: parse_selfheal(raw.selfheal)?,
            selfcheck: parse_selfcheck(raw.selfcheck)?,
            repos: {
                let mut seen = std::collections::BTreeSet::new();
                raw.repos
                    .into_iter()
                    .map(|r| {
                        let name = r.name.trim().to_string();
                        if !valid_repo_name(&name) {
                            bail!("[[repo]] name {name:?} must be letters, digits, '-' or '_'");
                        }
                        if !seen.insert(name.clone()) {
                            bail!("duplicate [[repo]] name {name}");
                        }
                        Ok(RepoEntry {
                            name: name.clone(),
                            path: expand_path(&r.path),
                            github: r.github.trim().to_string(),
                            label: [&r.label, &github_label]
                                .into_iter()
                                .map(|l| parse_labels(l))
                                .find(|l| !l.is_empty())
                                .map_or_else(default_gh_label, |l| l.join(",")),
                            enabled: r.enabled,
                            branch_prefix: r.branch_prefix.trim().to_string(),
                            base: r.base.trim().to_string(),
                            system_prompt_file: if r.system_prompt_file.trim().is_empty() {
                                PathBuf::new()
                            } else {
                                expand_path(&r.system_prompt_file)
                            },
                            max_parallel: r.max_parallel,
                            lessons: r.lessons,
                            notify_agent: if r.notify_agent.trim().is_empty() {
                                String::new()
                            } else {
                                crate::tincan::validate_agent(
                                    &format!("[[repo]] {name} notify_agent"),
                                    &r.notify_agent,
                                )?
                            },
                            owner: if r.owner.trim().is_empty() {
                                String::new()
                            } else {
                                crate::tincan::validate_agent(
                                    &format!("[[repo]] {name} owner"),
                                    &r.owner,
                                )?
                            },
                            pr_watch: r.pr_watch,
                            shorthand: false,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
            },
            gc: GcConfig {
                daily: raw.gc.daily,
                worktree_retention: parse_duration(
                    if raw.gc.worktree_retention.trim().is_empty() {
                        "14d"
                    } else {
                        &raw.gc.worktree_retention
                    },
                )?,
                shadow_min_age: parse_duration(if raw.gc.shadow_min_age.trim().is_empty() {
                    "7d"
                } else {
                    &raw.gc.shadow_min_age
                })?,
                event_retention: parse_duration(if raw.gc.event_retention.trim().is_empty() {
                    "30d"
                } else {
                    &raw.gc.event_retention
                })?,
                run_retention: parse_duration(if raw.gc.run_retention.trim().is_empty() {
                    "30d"
                } else {
                    &raw.gc.run_retention
                })?,
                session_files: raw.gc.session_files,
                on_task_end: TaskEndGc::parse(&raw.gc.on_task_end)?,
                pool_idle_days: raw.gc.pool_idle_days,
                pool_clean: raw
                    .gc
                    .pool_clean
                    .iter()
                    .filter_map(|e| {
                        let ok = crate::worktree::normalize_slot_ignore(e);
                        if ok.is_none() {
                            tracing::warn!(
                                entry = %e,
                                "[gc] pool_clean: ignoring entry (want a plain path relative to the worktree root)"
                            );
                        }
                        ok
                    })
                    .collect(),
                pool_git_gc: raw.gc.pool_git_gc,
                min_free_gb: raw.gc.min_free_gb,
                warn_size_gb: raw.gc.warn_size_gb,
            },
            presets,
            providers,
            driver: raw.driver.trim().to_string(),
            planner: {
                let p = match raw.planner {
                    RawPlannerIn::Mode(mode) => RawPlanner {
                        mode,
                        ..RawPlanner::default()
                    },
                    RawPlannerIn::Table(t) => t,
                };
                PlannerConfig {
                    mode: PlannerMode::parse(&p.mode)?,
                    auto_chars: p.auto_chars.max(1),
                    max_turns: p.max_turns.max(1),
                    max_subtasks: p.max_subtasks.max(1),
                }
            },
            review: ReviewConfig {
                enabled: raw.review.enabled,
                max_rounds: raw.review.max_rounds.max(1),
                max_turns: raw.review.max_turns.max(1),
            },
            plugin: PluginConfig {
                test_command: raw.plugin.test_command.trim().to_string(),
            },
            mcp: {
                let token_file = if raw.mcp.token_file.trim().is_empty() {
                    default_mcp_token_file()
                } else {
                    raw.mcp.token_file.trim().to_string()
                };
                McpConfig {
                    enabled: raw.mcp.enabled,
                    token_env: if raw.mcp.token_env.trim().is_empty() {
                        default_mcp_token_env()
                    } else {
                        raw.mcp.token_env.trim().to_string()
                    },
                    token_file: expand_path(&token_file),
                }
            },
            cache: CacheConfig {
                worktree_pool: raw.cache.worktree_pool,
                headline_min_input: raw.cache.headline_min_input.max(0),
                avoidable_miss_warn_rate: raw.cache.avoidable_miss_warn_rate.clamp(0.0, 1.0),
                slot_ignore_untracked: match &raw.cache.slot_ignore_untracked {
                    None => crate::worktree::DEFAULT_SLOT_IGNORE_UNTRACKED
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    Some(list) => list
                        .iter()
                        .filter_map(|e| {
                            let ok = crate::worktree::normalize_slot_ignore(e);
                            if ok.is_none() {
                                tracing::warn!(
                                    entry = %e,
                                    "[cache] slot_ignore_untracked: ignoring entry (want a plain path relative to the worktree root)"
                                );
                            }
                            ok
                        })
                        .collect(),
                },
            },
            worktree: WorktreeConfig {
                held_slot_release_after: parse_held_slot_release_after(
                    raw.worktree.held_slot_release_after.as_deref(),
                )?,
                held_slot_idle_release: parse_held_slot_idle_release(
                    raw.worktree.held_slot_idle_release.as_deref(),
                )?,
            },
            tui: TuiConfig {
                providers: {
                    let mut v: Vec<String> = Vec::new();
                    for n in &raw.tui.providers {
                        let n = n.trim();
                        if !n.is_empty() && !v.iter().any(|x| x == n) {
                            v.push(n.to_string());
                        }
                    }
                    v
                },
                theme: TuiTheme::parse(&raw.tui.theme)?,
            },
            sources: {
                let mut out = Vec::new();
                for s in raw.sources {
                    let kind = crate::task::SourceKind::parse(&s.kind)?;
                    if kind == crate::task::SourceKind::Inbox
                        && s.dir.trim().is_empty()
                        && s.enabled
                    {
                        bail!("[[source]] kind = \"inbox\" needs dir");
                    }
                    let src_max = if s.max_bytes.trim().is_empty() {
                        0
                    } else {
                        crate::duration::parse_bytes(&s.max_bytes)?
                    };
                    out.push(SourceEntry {
                        kind,
                        enabled: s.enabled,
                        dir: if s.dir.trim().is_empty() {
                            PathBuf::new()
                        } else {
                            expand_path(&s.dir)
                        },
                        poll_interval: parse_duration(if s.poll_interval.trim().is_empty() {
                            "5s"
                        } else {
                            &s.poll_interval
                        })?,
                        max_bytes: src_max,
                    });
                }
                out
            },
            overflow_on_cap: raw.overflow_on_cap,
            liveness_paths: expand_paths(&raw.liveness_paths),
            labels: {
                let mut out = BTreeMap::new();
                for (name, raw_p) in raw.labels {
                    let name = name.trim();
                    if name.is_empty() {
                        continue;
                    }
                    out.insert(name.to_string(), parse_label_policy(name, &raw_p)?);
                }
                out
            },
        })
    }
}
