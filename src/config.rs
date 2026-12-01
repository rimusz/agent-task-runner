use crate::duration::parse_duration;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Deserialize)]
pub struct RawConfig {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_state_db")]
    pub state_db: String,
    #[serde(default = "default_worktree_root")]
    pub worktree_root: String,
    #[serde(default)]
    pub repo_path: String,
    #[serde(default = "default_branch")]
    pub repo_default_branch: String,
    #[serde(default = "default_branch_prefix")]
    pub worktree_branch_prefix: String,
    #[serde(default = "default_system_prompt")]
    pub system_prompt_file: String,
    #[serde(default = "default_cache_warn")]
    pub cache_hit_warn_threshold: f64,
    #[serde(default = "default_shell_timeout")]
    pub shell_command_timeout: String,
    #[serde(default = "default_task_timeout")]
    pub task_timeout: String,
    #[serde(default = "default_kill_grace")]
    pub kill_grace: String,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_task_prefix")]
    pub task_key_prefix: String,
    /// IANA zone or empty/`local` for the system local zone.
    #[serde(default)]
    pub display_timezone: String,
    #[serde(default)]
    pub github: GithubConfig,
    #[serde(default)]
    pub telegram: RawTelegram,
    #[serde(default)]
    pub dashboard: RawDashboard,
    #[serde(default)]
    pub handoff: RawHandoff,
    #[serde(default)]
    pub shadow: RawShadow,
    #[serde(default)]
    pub verify: RawVerify,
    #[serde(default)]
    pub checklist: RawChecklist,
    #[serde(default)]
    pub scratch: RawScratch,
    #[serde(default)]
    pub lessons: RawLessons,
    #[serde(default)]
    pub log: RawLog,
    #[serde(default)]
    pub gc: RawGc,
    #[serde(default)]
    pub update: RawUpdate,
    #[serde(default)]
    pub notify: RawNotify,
    /// Optional custom name → kind + model. Built-ins live in `presets.rs`.
    /// Never holds API keys.
    #[serde(rename = "preset", default)]
    pub presets: Vec<RawPreset>,
    #[serde(rename = "provider", default)]
    pub providers: Vec<RawProvider>,
    /// Repeatable watch targets. Empty = use top-level `repo_path` + `[github].repo`.
    #[serde(rename = "repo", default)]
    pub repos: Vec<RawRepo>,
    /// Planning/review provider. Empty = grok if enabled, else first enabled.
    #[serde(default)]
    pub driver: String,
    #[serde(default)]
    pub planner: RawPlannerIn,
    #[serde(default)]
    pub review: RawReview,
    #[serde(default)]
    pub plugin: RawPlugin,
    #[serde(default)]
    pub mcp: RawMcp,
    #[serde(default)]
    pub cache: RawCache,
    /// Optional TUI / ask provider order (bare `atr` / `atr tui` / `atr ask`). Empty = global `[[provider]]`.
    #[serde(default)]
    pub tui: RawTui,
    /// Display timezone for status / Telegram (`[ui] timezone`). Empty = `display_timezone` / local.
    #[serde(default)]
    pub ui: RawUi,
    /// Repeatable intake sources. Empty = current defaults (GitHub if `[github]
    /// enabled`, MCP/CLI/HTTP always, Telegram if enabled, inbox off).
    #[serde(rename = "source", default)]
    pub sources: Vec<RawSource>,
    /// Cap for CLI/HTTP/MCP prompts and the default inbox file size.
    #[serde(default = "default_max_prompt_bytes")]
    pub max_prompt_bytes: String,
    /// Command whose exit 0 means a logged-in, unlocked graphical session is
    /// available for `needs = ["desktop"]` tasks. Empty = built-in detection.
    #[serde(default)]
    pub desktop_check: String,
    /// Transient provider-error retries (overloaded, 429 without reset, 5xx).
    #[serde(default)]
    pub retry: RawRetry,
    /// Re-queue a turn cut off only because `atr serve` restarted.
    #[serde(default)]
    pub restart: RawRestart,
    /// Host CPU/memory gate before starting a new task.
    #[serde(default)]
    pub host: RawHost,
    /// Automatic reaper, sealed-summary settle, cleanup, and health file.
    #[serde(default)]
    pub selfheal: RawSelfheal,
    /// Opt-in hub mode (`docs/HUB.md`). Off unless `enabled = true`.
    #[serde(default)]
    pub hub: crate::hub_config::RawHub,
    /// Hub worker list (`[[worker]]`).
    #[serde(rename = "worker", default)]
    pub workers: Vec<crate::hub_config::RawWorker>,
    /// When a run hits the wall-clock cap and same-session resumes are
    /// exhausted: `true` always overflow, `false` never overflow. Omit =
    /// overflow only if the task did not pin a provider.
    #[serde(default)]
    pub overflow_on_cap: Option<bool>,
    /// Per-label overrides (`[labels.proof]`) for the run wall-clock cap.
    #[serde(default)]
    pub labels: BTreeMap<String, RawLabelPolicy>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawCache {
    /// Reuse `.atr/wt/<provider>-<n>` folders so cwd stays cacheable.
    #[serde(default = "default_true")]
    pub worktree_pool: bool,
    /// Headline hit% ignores runs below this prompt-token count.
    #[serde(default = "default_headline_min_input")]
    pub headline_min_input: i64,
}

impl Default for RawCache {
    fn default() -> Self {
        Self {
            worktree_pool: true,
            headline_min_input: default_headline_min_input(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawUi {
    /// IANA zone, or empty/`local` for the host local zone.
    #[serde(default)]
    pub timezone: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawTui {
    /// Ordered preference for bare `atr` / `atr tui` / `atr ask`. First usable
    /// name wins; empty = global `[[provider]]` order (after a session pin or
    /// `--provider`).
    #[serde(default)]
    pub providers: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TuiConfig {
    pub providers: Vec<String>,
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawMcp {
    /// HTTP `/mcp` on the existing listener. `atr mcp` stdio is always available.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_mcp_token_env")]
    pub token_env: String,
    #[serde(default = "default_mcp_token_file")]
    pub token_file: String,
}

impl Default for RawMcp {
    fn default() -> Self {
        Self {
            enabled: true,
            token_env: default_mcp_token_env(),
            token_file: default_mcp_token_file(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum RawPlannerIn {
    Mode(String),
    Table(RawPlanner),
}

impl Default for RawPlannerIn {
    fn default() -> Self {
        Self::Mode(default_planner_mode())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawPlanner {
    #[serde(default = "default_planner_mode")]
    pub mode: String,
    #[serde(default = "default_planner_chars")]
    pub auto_chars: usize,
    #[serde(default = "default_planner_turns")]
    pub max_turns: u32,
    #[serde(default = "default_planner_subtasks")]
    pub max_subtasks: u32,
}

impl Default for RawPlanner {
    fn default() -> Self {
        Self {
            mode: default_planner_mode(),
            auto_chars: default_planner_chars(),
            max_turns: default_planner_turns(),
            max_subtasks: default_planner_subtasks(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawReview {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_review_rounds")]
    pub max_rounds: u32,
    #[serde(default = "default_review_turns")]
    pub max_turns: u32,
}

impl Default for RawReview {
    fn default() -> Self {
        Self {
            enabled: false,
            max_rounds: default_review_rounds(),
            max_turns: default_review_turns(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawPlugin {
    /// Stop hook runs this command and blocks until it passes. Empty = off.
    #[serde(default)]
    pub test_command: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawSource {
    pub kind: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Inbox directory (`kind = "inbox"`).
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub poll_interval: String,
    /// Inbox file size cap. Empty = `max_prompt_bytes` (default 256k).
    #[serde(default)]
    pub max_bytes: String,
}

#[derive(Debug, Clone)]
pub struct SourceEntry {
    pub kind: crate::task::SourceKind,
    pub enabled: bool,
    pub dir: PathBuf,
    pub poll_interval: Duration,
    pub max_bytes: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawRepo {
    pub name: String,
    pub path: String,
    pub github: String,
    /// Empty or absent inherits `[github] label`.
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub branch_prefix: String,
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub system_prompt_file: String,
    /// 0 / omitted = no per-repo cap (global + provider limits still apply).
    #[serde(default)]
    pub max_parallel: u32,
    /// Per-repo lessons opt-in/out; omitted = `[lessons] enabled`.
    #[serde(default)]
    pub lessons: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawPreset {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub cli: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawUpdate {
    #[serde(default = "default_update_repo")]
    pub github_repo: String,
}

/// `[notify]`: optional shell hook run for operator alerts (GitHub auth
/// failing / recovered / token expiring). Telegram stays built in.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawNotify {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub timeout: String,
    #[serde(default)]
    pub tincan: RawTincan,
}

/// `[notify.tincan]`: push task events to an Agent Tincan teammate.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawTincan {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bin: String,
    #[serde(default)]
    pub default_agent: String,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub timeout: String,
    /// `--urgent` on failed / needs_attention / cap_reached.
    #[serde(default)]
    pub urgent: bool,
}

impl Default for RawUpdate {
    fn default() -> Self {
        Self {
            github_repo: default_update_repo(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawHandoff {
    #[serde(default = "default_handoff_bytes")]
    pub max_bytes: usize,
    #[serde(default = "default_true")]
    pub include_diff: bool,
}

impl Default for RawHandoff {
    fn default() -> Self {
        Self {
            max_bytes: default_handoff_bytes(),
            include_diff: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HandoffConfig {
    pub max_bytes: usize,
    pub include_diff: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawShadow {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default = "default_poll")]
    pub poll_interval: String,
    #[serde(default = "default_shadow_parallel")]
    pub max_parallel: u32,
    #[serde(default)]
    pub key_prefix: String,
    /// Local clone for shadow worktrees. Empty = `{worktree_root}/_src/<repo>`.
    #[serde(default)]
    pub repo_path: String,
    /// Env var with a read-only token used only by the poller/clone, never the agent.
    #[serde(default = "default_shadow_token_env")]
    pub gh_token_env: String,
    /// `record` stores verify results without a follow-up; `retry` sends one.
    #[serde(default = "default_shadow_verify_mode")]
    pub verify_mode: String,
}

impl Default for RawShadow {
    fn default() -> Self {
        Self {
            enabled: false,
            repo: String::new(),
            labels: Vec::new(),
            poll_interval: default_poll(),
            max_parallel: default_shadow_parallel(),
            key_prefix: String::new(),
            repo_path: String::new(),
            gh_token_env: default_shadow_token_env(),
            verify_mode: default_shadow_verify_mode(),
        }
    }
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
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawTelegram {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_tg_token_env")]
    pub bot_token_env: String,
    #[serde(default)]
    pub allowed_chat_ids: Vec<i64>,
    /// When empty, `from.id` is checked against `allowed_chat_ids`.
    #[serde(default)]
    pub allowed_user_ids: Vec<i64>,
    /// When empty, every task event is sent. Unknown names fail at load.
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub token_file: String,
    #[serde(default)]
    pub chat_id_file: String,
    #[serde(default = "default_tg_prefix")]
    pub prefix: String,
    #[serde(default = "default_tg_notify")]
    pub notify_interval: String,
    /// Local `HH:MM` for the daily summary. Empty disables it.
    #[serde(default)]
    pub daily_summary: String,
    /// Override API host (tests). Empty = `https://api.telegram.org`.
    #[serde(default)]
    pub api_base: String,
    #[serde(default)]
    pub assistant: RawTelegramAssistant,
    /// Plain-dir ops workspace for `/add host` (created if missing).
    #[serde(default)]
    pub host_dir: String,
    /// Deprecated alias for `host_dir`. Used only when `host_dir` is empty.
    #[serde(default)]
    pub mini_dir: String,
    #[serde(default)]
    pub deny: RawTelegramDeny,
    /// Optional conversational agent. Absent = off (today's bot).
    #[serde(default)]
    pub agent: RawTelegramAgent,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawTelegramAssistant {
    #[serde(default)]
    pub enabled: bool,
    /// Empty = first available provider in order.
    #[serde(default)]
    pub provider: String,
    /// Ordered preference: the first enabled provider that is not busy,
    /// cooling down, rate-limited or at quota. Wins over `provider`.
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default = "default_assistant_timeout")]
    pub timeout: String,
}

#[derive(Debug, Clone)]
pub struct TelegramAssistant {
    pub enabled: bool,
    pub provider: String,
    /// Ordered provider list (deduplicated, validated against `[[provider]]`).
    pub providers: Vec<String>,
    pub timeout: Duration,
}

impl Default for TelegramAssistant {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: String::new(),
            providers: Vec::new(),
            timeout: Duration::from_secs(600),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawTelegramDeny {
    /// Empty = built-in defaults (`rm -rf`, force-push, …).
    #[serde(default)]
    pub rules: Vec<String>,
    /// PATH-prepended git/rm/launchctl/sudo shims. Off by default.
    #[serde(default)]
    pub wrapper: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TelegramDeny {
    pub rules: Vec<String>,
    pub wrapper: bool,
}

fn default_agent_name() -> String {
    "atr".into()
}

fn default_status_inject_chars() -> usize {
    4000
}

fn default_memory_inject_chars() -> usize {
    12_000
}

fn default_memory_log_days() -> u32 {
    7
}

/// `[telegram.agent.memory]`. All defaults keep memory off.
#[derive(Debug, Clone, Deserialize)]
pub struct RawTelegramAgentMemory {
    #[serde(default)]
    pub enabled: bool,
    /// Empty = `<worktree_root>/_src/assistant/memory`.
    #[serde(default)]
    pub dir: String,
    #[serde(default = "default_memory_inject_chars")]
    pub max_inject_chars: usize,
    #[serde(default = "default_memory_log_days")]
    pub log_days: u32,
    /// Extra read-only files injected after the log. Never written.
    #[serde(default)]
    pub context_files: Vec<String>,
}

impl Default for RawTelegramAgentMemory {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: String::new(),
            max_inject_chars: default_memory_inject_chars(),
            log_days: default_memory_log_days(),
            context_files: Vec::new(),
        }
    }
}

/// `[telegram.agent]`. `enabled = false` is the full off-switch.
#[derive(Debug, Clone, Deserialize)]
pub struct RawTelegramAgent {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_agent_name")]
    pub name: String,
    /// Short inline persona. Empty = the built-in operator text.
    #[serde(default)]
    pub personality: String,
    /// File wins over `personality` when set and readable.
    #[serde(default)]
    pub persona_file: String,
    /// `ATR: /label` and typed `/label`. Off unless this host is a hub.
    #[serde(default)]
    pub allow_issue_labels: bool,
    #[serde(default = "default_status_inject_chars")]
    pub status_inject_chars: usize,
    #[serde(default)]
    pub memory: RawTelegramAgentMemory,
}

impl Default for RawTelegramAgent {
    fn default() -> Self {
        Self {
            enabled: false,
            name: default_agent_name(),
            personality: String::new(),
            persona_file: String::new(),
            allow_issue_labels: false,
            status_inject_chars: default_status_inject_chars(),
            memory: RawTelegramAgentMemory::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TelegramAgentMemory {
    pub enabled: bool,
    pub dir: PathBuf,
    pub max_inject_chars: usize,
    pub log_days: u32,
    pub context_files: Vec<PathBuf>,
}

impl Default for TelegramAgentMemory {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: PathBuf::from("_src/assistant/memory"),
            max_inject_chars: default_memory_inject_chars(),
            log_days: default_memory_log_days(),
            context_files: Vec::new(),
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
        }
    }
}

fn parse_telegram_agent(raw: RawTelegramAgent, worktree_root: &Path) -> TelegramAgent {
    let name = raw.name.trim();
    TelegramAgent {
        enabled: raw.enabled,
        name: if name.is_empty() {
            default_agent_name()
        } else {
            name.to_string()
        },
        personality: raw.personality,
        persona_file: if raw.persona_file.trim().is_empty() {
            PathBuf::new()
        } else {
            expand_path(raw.persona_file.trim())
        },
        allow_issue_labels: raw.allow_issue_labels,
        status_inject_chars: raw.status_inject_chars,
        memory: TelegramAgentMemory {
            enabled: raw.memory.enabled,
            dir: if raw.memory.dir.trim().is_empty() {
                worktree_root.join("_src").join("assistant").join("memory")
            } else {
                expand_path(raw.memory.dir.trim())
            },
            max_inject_chars: raw.memory.max_inject_chars,
            log_days: raw.memory.log_days,
            context_files: raw
                .memory
                .context_files
                .into_iter()
                .map(|p| expand_path(p.trim()))
                .filter(|p| !p.as_os_str().is_empty())
                .collect(),
        },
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
    pub token_file: String,
    pub chat_id_file: String,
    pub prefix: String,
    pub notify_interval: Duration,
    pub daily_summary: String,
    pub api_base: String,
    pub assistant: TelegramAssistant,
    pub host_dir: String,
    pub deny: TelegramDeny,
    /// Conversational agent. Off unless `[telegram.agent] enabled = true`.
    pub agent: TelegramAgent,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bot_token_env: default_tg_token_env(),
            allowed_chat_ids: Vec::new(),
            allowed_user_ids: Vec::new(),
            events: Vec::new(),
            token_file: String::new(),
            chat_id_file: String::new(),
            prefix: default_tg_prefix(),
            notify_interval: Duration::from_secs(20),
            daily_summary: String::new(),
            api_base: String::new(),
            assistant: TelegramAssistant::default(),
            host_dir: default_host_dir(),
            deny: TelegramDeny::default(),
            agent: TelegramAgent::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawProvider {
    pub name: String,
    pub kind: String,
    /// Built-in or config `[[preset]]` name. Fills default model when omitted.
    #[serde(default)]
    pub preset: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub cli: String,
    /// Removed feature (CLI version pins). Still accepted so old configs
    /// load; ignored. Doctor prints a one-line note when present.
    #[serde(default)]
    pub expected_version: Option<String>,
    #[serde(default = "default_version_args")]
    pub version_args: Vec<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub model_flag: String,
    #[serde(default = "default_parallel")]
    pub max_parallel: u32,
    #[serde(default = "default_cooldown")]
    pub cooldown_after_limit: String,
    #[serde(default = "default_degraded_stall")]
    pub degraded_after_stall: String,
    #[serde(default = "default_heartbeat")]
    pub heartbeat_timeout: String,
    #[serde(default = "default_run_timeout")]
    pub run_timeout: String,
    #[serde(default)]
    pub resume_flag: String,
    /// When set (Grok: `--session-id`), a new session is started with a
    /// generated UUID so a stall can resume even if the CLI never emitted an id.
    #[serde(default)]
    pub session_id_flag: String,
    #[serde(default)]
    pub cwd_flag: String,
    /// Headless trust, e.g. Claude `bypassPermissions`. Empty omits the flag.
    #[serde(default)]
    pub permission_mode: String,
    #[serde(default = "default_permission_mode_flag")]
    pub permission_mode_flag: String,
    #[serde(default = "default_prompt_mode")]
    pub prompt_mode: String,
    #[serde(default = "default_at")]
    pub prompt_file_prefix: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub sandbox: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// `None` = fill from kind. `Some([])` = no overrides.
    #[serde(default, alias = "extra_config")]
    pub config_overrides: Option<Vec<String>>,
    #[serde(default)]
    pub quota: Vec<RawQuota>,
    /// `claude_stream`, `grok_billing`, or empty/`none`.
    #[serde(default)]
    pub reported_usage: String,
    /// Grok only: use `grok agent --plugin-dir … stdio` instead of `-p`.
    #[serde(default)]
    pub plugin: bool,
    /// `--max-turns` for this provider. 0 = role default (worker 30).
    #[serde(default)]
    pub max_turns: u32,
    #[serde(default = "default_skip_at")]
    pub skip_at: f64,
    #[serde(default = "default_reported_interval")]
    pub reported_usage_interval: String,
    #[serde(default = "default_reported_timeout")]
    pub reported_usage_timeout: String,
    #[serde(default)]
    pub health: RawHealth,
    /// How long this provider's prompt cache stays warm (Claude ~5m).
    #[serde(default)]
    pub cache_window: String,
    /// Claude only: ping a throwaway fork of an idle, resumable session after
    /// this much idle time so its prompt cache stays warm. `off` (default).
    #[serde(default)]
    pub keepwarm: String,
    /// Prompt-cache lifetime keep-warm assumes. Empty = 1h (Claude Code subscription).
    #[serde(default)]
    pub keepwarm_ttl: String,
    /// Pings per idle stretch (reset by the next real run). Default 3.
    #[serde(default)]
    pub keepwarm_max_pings: Option<u32>,
    /// Skip sessions whose last run had fewer prompt tokens. Default 50000.
    #[serde(default)]
    pub keepwarm_min_tokens: Option<u64>,
    /// CLI flag that takes a *file path* for the stable prefix. Empty = none.
    #[serde(default)]
    pub system_prompt_flag: String,
    /// OpenCode/Ollama `keep_alive`. Empty = kind default (`24h` for Ollama).
    #[serde(default)]
    pub keep_alive: String,
    /// What this provider can do beyond text/code: `browser`, `desktop`.
    /// Tasks with `needs` only run on providers listing every need.
    #[serde(default, deserialize_with = "crate::task::de_needs")]
    pub capabilities: Vec<String>,
    /// OpenCode only: let the model use its shell tool. Default false: atr
    /// denies `shell`/`execute` and does git, gh, and comments itself.
    #[serde(default)]
    pub allow_shell: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawHealth {
    #[serde(default)]
    pub startup_timeout: String,
    #[serde(default)]
    pub heartbeat_timeout: String,
    #[serde(default)]
    pub stall_resumes: Option<u32>,
    #[serde(default)]
    pub unhealthy_cooldown: String,
}

/// `[labels.<name>]` overrides for the per-run wall-clock cap, and an
/// optional ordered provider list for tasks that carry the label.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawLabelPolicy {
    #[serde(default)]
    pub run_timeout: String,
    #[serde(default)]
    pub stall_resumes: Option<u32>,
    #[serde(default)]
    pub overflow_on_cap: Option<bool>,
    /// Agent Tincan teammate for tasks with this label (`[notify.tincan]`).
    #[serde(default)]
    pub notify_agent: String,
    /// Ordered provider names. Empty or missing = no class list.
    #[serde(default)]
    pub providers: Vec<String>,
    /// When true, a task with this label never leaves `providers`.
    /// Missing stays unset so a later label can fill it.
    #[serde(default)]
    pub strict: Option<bool>,
    /// Lower runs first. Missing stays unset (a task with none counts as 0).
    #[serde(default)]
    pub priority: Option<i32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawQuota {
    pub window: String,
    pub budget: f64,
    #[serde(default = "default_quota_unit")]
    pub unit: String,
    #[serde(default = "default_quota_threshold")]
    pub threshold: f64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: String,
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
    pub dashboard: DashboardConfig,
    pub handoff: HandoffConfig,
    pub shadow: ShadowConfig,
    pub verify: VerifyConfig,
    pub checklist: ChecklistConfig,
    pub scratch: ScratchConfig,
    pub lessons: LessonsConfig,
    pub log: LogConfig,
    pub gc: GcConfig,
    pub update: UpdateConfig,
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
    pub tui: TuiConfig,
    /// Explicit `[[source]]` entries. Empty means built-in defaults.
    pub sources: Vec<SourceEntry>,
    pub max_prompt_bytes: u64,
    pub desktop_check: String,
    pub retry: RetryConfig,
    /// Re-queue in-flight turns cut off only because `atr serve` restarted.
    pub restart: RestartConfig,
    pub host: HostConfig,
    /// `[hub]`: off by default.
    pub hub: crate::hub_config::HubConfig,
    /// `[[worker]]` entries (used only when the hub is enabled).
    pub workers: Vec<crate::hub_config::WorkerEntry>,
    /// Automatic reaper, sealed-summary settle, cleanup, and health file.
    pub selfheal: SelfhealConfig,
    /// Omit = overflow on cap only when the task did not pin a provider.
    pub overflow_on_cap: Option<bool>,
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

#[derive(Debug, Clone)]
pub struct RepoEntry {
    pub name: String,
    pub path: PathBuf,
    pub github: String,
    pub label: String,
    pub enabled: bool,
    pub branch_prefix: String,
    pub base: String,
    pub system_prompt_file: PathBuf,
    pub max_parallel: u32,
    /// `[[repo]] lessons`; `None` = follow `[lessons] enabled`.
    pub lessons: Option<bool>,
    /// True when synthesized from top-level `repo_path` + `[github]` (no `[[repo]]`).
    pub shorthand: bool,
}

impl RepoEntry {
    /// Labels that put an issue on this repo's intake (any of them).
    pub fn labels(&self) -> Vec<String> {
        parse_labels(&self.label)
    }
}

#[derive(Debug, Clone)]
pub struct Preset {
    pub name: String,
    pub kind: String,
    pub model: String,
    pub cli: String,
}

#[derive(Debug, Clone, Default)]
pub struct NotifyConfig {
    /// `sh -c` command; empty = off.
    pub command: String,
    pub timeout: Duration,
    pub tincan: TincanConfig,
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawRetry {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Retries after the first failure (4 → waits of 1, 2, 4, 8 minutes).
    #[serde(default = "default_retry_attempts")]
    pub max_attempts: u32,
    #[serde(default = "default_retry_backoff")]
    pub backoff: Vec<String>,
}

impl Default for RawRetry {
    fn default() -> Self {
        Self {
            enabled: true,
            max_attempts: default_retry_attempts(),
            backoff: default_retry_backoff(),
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawRestart {
    /// Re-queue a genuine in-flight turn after `atr serve` restarts.
    #[serde(default = "default_true")]
    pub resume: bool,
}

impl Default for RawRestart {
    fn default() -> Self {
        Self { resume: true }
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawSelfheal {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Re-queue a serve-owned running task whose CLI is gone, once.
    #[serde(default = "default_true")]
    pub reap: bool,
    /// Settle stored `waiting` tasks (shown as `idle`) that have a sealed `summary.md` to `done`.
    #[serde(default = "default_true")]
    pub settle: bool,
    /// Drop stale worktrees/slots, dead lock files, and old prune_dirs.
    #[serde(default = "default_true")]
    pub cleanup: bool,
    /// Periodic doctor + queue health file.
    #[serde(default = "default_true")]
    pub check: bool,
    #[serde(default = "default_selfheal_interval")]
    pub interval: String,
    #[serde(default = "default_selfheal_check_interval")]
    pub check_interval: String,
    /// Quiet/dead-pid running task older than this is stuck.
    #[serde(default = "default_selfheal_stuck")]
    pub stuck_timeout: String,
    /// Age after which terminal worktrees and prune_dirs are removed.
    #[serde(default = "default_selfheal_artifact")]
    pub artifact_age: String,
    /// Do not reclaim a pool slot whose owner changed status more recently
    /// than this (queued / just-retried / still starting).
    #[serde(default = "default_selfheal_slot_grace")]
    pub slot_grace: String,
    #[serde(default = "default_selfheal_disk")]
    pub disk_min_mb: u64,
    #[serde(default = "default_selfheal_health_dir")]
    pub health_dir: String,
    /// Explicit lock files to drop when the holding PID is dead and the
    /// file is older than `stuck_timeout` (default `m1-runner.lock`).
    #[serde(default = "default_selfheal_locks")]
    pub lock_files: Vec<String>,
    /// Extra evidence/log directories whose old subdirs are pruned.
    #[serde(default)]
    pub prune_dirs: Vec<String>,
    /// Filenames looked for in a task worktree (and `.atr/`).
    #[serde(default = "default_selfheal_summaries")]
    pub summary_names: Vec<String>,
}

impl Default for RawSelfheal {
    fn default() -> Self {
        Self {
            enabled: true,
            reap: true,
            settle: true,
            cleanup: true,
            check: true,
            interval: default_selfheal_interval(),
            check_interval: default_selfheal_check_interval(),
            stuck_timeout: default_selfheal_stuck(),
            artifact_age: default_selfheal_artifact(),
            slot_grace: default_selfheal_slot_grace(),
            disk_min_mb: default_selfheal_disk(),
            health_dir: default_selfheal_health_dir(),
            lock_files: default_selfheal_locks(),
            prune_dirs: Vec::new(),
            summary_names: default_selfheal_summaries(),
        }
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawHost {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 1-minute load / cores. `0` ignores CPU.
    #[serde(default = "default_host_load")]
    pub max_load: f64,
    /// Available RAM in MiB. `0` ignores memory.
    #[serde(default = "default_host_mem")]
    pub min_memory_mb: u64,
    #[serde(default = "default_host_settle")]
    pub settle: String,
    /// mkdir-style runner lock dir (`owner`/`pid`/`started` inside). Shown in
    /// `/status` as `runner_lock`; empty = not reported.
    #[serde(default)]
    pub runner_lock_path: String,
}

impl Default for RawHost {
    fn default() -> Self {
        Self {
            enabled: true,
            max_load: default_host_load(),
            min_memory_mb: default_host_mem(),
            settle: default_host_settle(),
            runner_lock_path: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub enabled: bool,
    pub max_load: f64,
    pub min_memory_mb: u64,
    pub settle: Duration,
    pub runner_lock_path: PathBuf,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_load: default_host_load(),
            min_memory_mb: default_host_mem(),
            settle: Duration::from_secs(30),
            runner_lock_path: PathBuf::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateConfig {
    pub github_repo: String,
}

#[derive(Debug, Clone)]
pub struct Provider {
    pub name: String,
    pub kind: String,
    pub preset: String,
    pub enabled: bool,
    pub cli: PathBuf,
    /// Old config still has `expected_version` (ignored; safe to delete).
    pub legacy_expected_version: bool,
    pub version_args: Vec<String>,
    pub model: String,
    pub model_flag: String,
    pub max_parallel: u32,
    pub cooldown_after_limit: Duration,
    pub degraded_after_stall: Duration,
    pub heartbeat_timeout: Duration,
    pub run_timeout: Duration,
    pub resume_flag: String,
    pub session_id_flag: String,
    pub cwd_flag: String,
    pub permission_mode: String,
    pub permission_mode_flag: String,
    pub prompt_mode: String,
    pub prompt_file_prefix: String,
    pub profile: String,
    pub sandbox: String,
    pub args: Vec<String>,
    pub extra_args: Vec<String>,
    pub config_overrides: Vec<String>,
    pub quota: Vec<QuotaWindow>,
    pub reported_usage: String,
    pub skip_at: f64,
    pub reported_usage_interval: Duration,
    pub reported_usage_timeout: Duration,
    pub health: ProviderHealth,
    pub plugin: bool,
    pub max_turns: u32,
    pub cache_window: Duration,
    /// Claude prompt-cache keep-warm; `None` = off (default).
    pub keepwarm: Option<crate::keepwarm::KeepWarm>,
    pub system_prompt_flag: String,
    pub keep_alive: String,
    pub capabilities: Vec<String>,
    /// OpenCode only: keep the model's shell tool (default: denied).
    pub allow_shell: bool,
}

impl Provider {
    /// False for a provider whose shell atr denies (OpenCode without
    /// `allow_shell`): the model cannot run tests or commands itself.
    pub fn has_shell(&self) -> bool {
        self.kind != "opencode" || self.allow_shell
    }

    pub fn is_ollama(&self) -> bool {
        is_ollama_model(&self.preset, &self.model)
    }
}

#[derive(Debug, Clone)]
pub struct ProviderHealth {
    pub startup_timeout: Duration,
    pub heartbeat_timeout: Duration,
    pub stall_resumes: u32,
    pub unhealthy_cooldown: Duration,
}

impl Default for ProviderHealth {
    fn default() -> Self {
        Self {
            startup_timeout: Duration::from_secs(90),
            heartbeat_timeout: Duration::from_secs(600),
            stall_resumes: 1,
            unhealthy_cooldown: Duration::from_secs(600),
        }
    }
}

/// `atr status` / intake error when a task carries two class lists.
pub fn one_class_label_reason(names: &[String]) -> String {
    format!(
        "more than one class label: {} (one allowed)",
        names.join(", ")
    )
}

/// Why a provider was skipped after the run wall-clock cap (not a usage limit).
pub const WALL_CLOCK_CAP_REASON: &str = "wall_clock_cap";

/// Run outcome when `run_timeout` fires. Distinct from heartbeat `stalled`.
pub const RUN_TIMEOUT_OUTCOME: &str = "run_timeout";

/// Unset fields on `[labels.<name>]` (and the matching task columns).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelPolicy {
    pub run_timeout: Option<Duration>,
    pub stall_resumes: Option<u32>,
    pub overflow_on_cap: Option<bool>,
    pub notify_agent: Option<String>,
    /// Ordered class list. `None` = this label does not name providers.
    pub providers: Option<Vec<String>>,
    /// `None` = this label did not set `strict`.
    pub strict: Option<bool>,
    /// `None` = this label did not set `priority` (callers treat that as 0).
    pub priority: Option<i32>,
    /// Config key of the label that supplied `providers`.
    pub providers_from: Option<String>,
}

/// One `[labels.<name>]` that names a provider list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassList {
    pub name: String,
    pub providers: Vec<String>,
    pub strict: bool,
    pub priority: i32,
}

impl ClassList {
    /// `class atr:test: claude > grok` or `class atr:code (strict): claude > agy`.
    pub fn line(&self) -> String {
        let strict = if self.strict { " (strict)" } else { "" };
        format!(
            "class {}{}: {}",
            self.name,
            strict,
            self.providers.join(" > ")
        )
    }
}

impl LabelPolicy {
    /// Merged class line, when some label named a provider list.
    pub fn list_line(&self) -> Option<String> {
        let names = self.providers.as_ref().filter(|n| !n.is_empty())?;
        let name = self.providers_from.as_deref().unwrap_or("label");
        Some(
            ClassList {
                name: name.to_string(),
                providers: names.clone(),
                strict: self.strict.unwrap_or(false),
                priority: self.priority.unwrap_or(0),
            }
            .line(),
        )
    }

    /// True when this policy must not leave its provider list.
    pub fn is_strict_list(&self) -> bool {
        self.strict.unwrap_or(false) && self.providers.as_ref().is_some_and(|p| !p.is_empty())
    }

    pub fn priority_or_zero(&self) -> i32 {
        self.priority.unwrap_or(0)
    }
}

/// Resolved run-cap policy for one task on one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapPolicy {
    pub run_timeout: Duration,
    pub stall_resumes: u32,
    pub overflow_on_cap: bool,
}

impl Provider {
    #[cfg(test)]
    pub fn test_stub(name: &str) -> Self {
        Self {
            name: name.into(),
            kind: name.into(),
            preset: String::new(),
            enabled: true,
            cli: PathBuf::from(name),
            legacy_expected_version: false,
            version_args: vec!["--version".into()],
            model: "m".into(),
            model_flag: "--model".into(),
            max_parallel: 1,
            cooldown_after_limit: Duration::from_secs(1),
            degraded_after_stall: Duration::from_secs(2),
            heartbeat_timeout: Duration::from_secs(1),
            run_timeout: Duration::from_secs(1),
            resume_flag: "--resume".into(),
            session_id_flag: String::new(),
            cwd_flag: String::new(),
            permission_mode: String::new(),
            permission_mode_flag: "--permission-mode".into(),
            prompt_mode: "arg".into(),
            prompt_file_prefix: "@".into(),
            profile: String::new(),
            sandbox: String::new(),
            args: vec![],
            extra_args: vec![],
            config_overrides: vec![],
            quota: vec![],
            reported_usage: String::new(),
            skip_at: 0.9,
            reported_usage_interval: Duration::from_secs(600),
            reported_usage_timeout: Duration::from_secs(20),
            health: ProviderHealth::default(),
            plugin: false,
            max_turns: 0,
            cache_window: Duration::from_secs(3600),
            keepwarm: None,
            system_prompt_flag: String::new(),
            keep_alive: String::new(),
            capabilities: Vec::new(),
            allow_shell: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct QuotaWindow {
    pub window: Duration,
    pub window_raw: String,
    pub budget: f64,
    pub unit: QuotaUnit,
    pub threshold: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaUnit {
    Usd,
    Tokens,
    Runs,
}

impl QuotaUnit {
    pub fn as_str(self) -> &'static str {
        match self {
            QuotaUnit::Usd => "usd",
            QuotaUnit::Tokens => "tokens",
            QuotaUnit::Runs => "runs",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "usd" | "dollars" | "dollar" | "cost" => Ok(QuotaUnit::Usd),
            "tokens" | "token" => Ok(QuotaUnit::Tokens),
            "runs" | "run" => Ok(QuotaUnit::Runs),
            other => bail!("quota unit {other:?} must be usd, tokens, or runs"),
        }
    }
}

fn default_listen() -> String {
    "127.0.0.1:7420".into()
}
fn default_state_db() -> String {
    "~/.local/share/atr/state.db".into()
}
fn default_worktree_root() -> String {
    "~/atr-work".into()
}
fn default_system_prompt() -> String {
    "~/.config/atr/system-prompt.md".into()
}
fn default_update_repo() -> String {
    "rimusz/agent-task-runner".into()
}
fn default_branch() -> String {
    "main".into()
}
fn default_branch_prefix() -> String {
    "atr".into()
}
fn default_cache_warn() -> f64 {
    0.70
}
fn default_shell_timeout() -> String {
    "15m".into()
}
fn default_task_timeout() -> String {
    "4h".into()
}
fn default_kill_grace() -> String {
    "30s".into()
}
fn default_task_prefix() -> String {
    "task".into()
}
fn default_max_prompt_bytes() -> String {
    "256k".into()
}
fn default_gh() -> String {
    "gh".into()
}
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

fn default_gh_label() -> String {
    DEFAULT_GITHUB_LABEL.into()
}
fn default_poll() -> String {
    "60s".into()
}
fn default_tg_prefix() -> String {
    "atr:".into()
}
fn default_tg_token_env() -> String {
    "ATR_TELEGRAM_TOKEN".into()
}
fn default_tg_notify() -> String {
    "20s".into()
}
fn default_dashboard_bind() -> String {
    "127.0.0.1".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawDashboard {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_dashboard_bind")]
    pub bind: String,
    /// Link Telegram `/ui` sends, e.g. a Tailscale Serve `https://…ts.net/`.
    #[serde(default)]
    pub public_url: String,
}

impl Default for RawDashboard {
    fn default() -> Self {
        Self {
            enabled: true,
            bind: default_dashboard_bind(),
            public_url: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DashboardConfig {
    pub enabled: bool,
    pub bind: String,
    pub public_url: String,
}

impl Default for DashboardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind: default_dashboard_bind(),
            public_url: String::new(),
        }
    }
}
fn default_host_dir() -> String {
    "~/atr-ops".into()
}

/// `host_dir` wins over the deprecated `mini_dir` alias. Empty → `~/atr-ops`.
fn resolve_host_dir(host_dir: &str, mini_dir: &str) -> String {
    let host = host_dir.trim();
    if !host.is_empty() {
        return host.to_string();
    }
    let alias = mini_dir.trim();
    if !alias.is_empty() {
        return alias.to_string();
    }
    default_host_dir()
}

fn default_assistant_timeout() -> String {
    "10m".into()
}
fn default_true() -> bool {
    true
}

fn default_retry_attempts() -> u32 {
    4
}

fn default_retry_backoff() -> Vec<String> {
    vec!["1m".into(), "2m".into(), "4m".into(), "8m".into()]
}

fn default_host_load() -> f64 {
    0.85
}

fn default_host_mem() -> u64 {
    512
}

fn default_selfheal_interval() -> String {
    "30s".into()
}
fn default_selfheal_check_interval() -> String {
    "5m".into()
}
fn default_selfheal_stuck() -> String {
    "10m".into()
}
fn default_selfheal_artifact() -> String {
    "14d".into()
}
fn default_selfheal_slot_grace() -> String {
    "2m".into()
}
fn default_selfheal_disk() -> u64 {
    512
}
fn default_selfheal_health_dir() -> String {
    "~/.local/state/atr".into()
}
fn default_selfheal_locks() -> Vec<String> {
    vec!["~/.local/state/m1-runner.lock".into()]
}
fn default_selfheal_summaries() -> Vec<String> {
    vec!["summary.md".into()]
}

fn parse_selfheal(raw: RawSelfheal) -> Result<SelfhealConfig> {
    let dur = |s: &str, fallback: &str, what: &str| -> Result<Duration> {
        let t = s.trim();
        parse_duration(if t.is_empty() { fallback } else { t })
            .with_context(|| format!("[selfheal] {what}"))
    };
    let names: Vec<String> = raw
        .summary_names
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    Ok(SelfhealConfig {
        enabled: raw.enabled,
        reap: raw.reap,
        settle: raw.settle,
        cleanup: raw.cleanup,
        check: raw.check,
        interval: dur(&raw.interval, "30s", "interval")?,
        check_interval: dur(&raw.check_interval, "5m", "check_interval")?,
        stuck_timeout: dur(&raw.stuck_timeout, "10m", "stuck_timeout")?,
        artifact_age: dur(&raw.artifact_age, "14d", "artifact_age")?,
        slot_grace: dur(&raw.slot_grace, "2m", "slot_grace")?,
        disk_min_mb: raw.disk_min_mb,
        health_dir: expand_path(if raw.health_dir.trim().is_empty() {
            "~/.local/state/atr"
        } else {
            raw.health_dir.trim()
        }),
        lock_files: raw
            .lock_files
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        prune_dirs: raw
            .prune_dirs
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        summary_names: if names.is_empty() {
            default_selfheal_summaries()
        } else {
            names
        },
    })
}

fn default_host_settle() -> String {
    "30s".into()
}

fn parse_retry(raw: RawRetry) -> Result<RetryConfig> {
    let backoff_raw = if raw.backoff.is_empty() {
        default_retry_backoff()
    } else {
        raw.backoff
    };
    let mut backoff = Vec::with_capacity(backoff_raw.len());
    for s in &backoff_raw {
        backoff.push(parse_duration(s).with_context(|| format!("[retry] backoff {s}"))?);
    }
    Ok(RetryConfig {
        enabled: raw.enabled,
        max_attempts: raw.max_attempts,
        backoff,
        backoff_raw,
    })
}

fn parse_host(raw: RawHost) -> Result<HostConfig> {
    if !raw.max_load.is_finite() || raw.max_load < 0.0 {
        bail!(
            "[host] max_load {} must be a finite number >= 0",
            raw.max_load
        );
    }
    let settle = if raw.settle.trim().is_empty() {
        default_host_settle()
    } else {
        raw.settle
    };
    Ok(HostConfig {
        enabled: raw.enabled,
        max_load: raw.max_load,
        min_memory_mb: raw.min_memory_mb,
        settle: parse_duration(&settle).context("[host] settle")?,
        runner_lock_path: if raw.runner_lock_path.trim().is_empty() {
            PathBuf::new()
        } else {
            expand_path(raw.runner_lock_path.trim())
        },
    })
}

fn parse_label_policy(name: &str, raw: &RawLabelPolicy) -> Result<LabelPolicy> {
    let run_timeout = if raw.run_timeout.trim().is_empty() {
        None
    } else {
        Some(
            parse_duration(&raw.run_timeout)
                .with_context(|| format!("[labels] run_timeout {:?}", raw.run_timeout))?,
        )
    };
    let notify_agent = {
        let a = raw.notify_agent.trim();
        if a.is_empty() {
            None
        } else {
            Some(crate::tincan::validate_agent(
                &format!("labels.{name}.notify_agent"),
                a,
            )?)
        }
    };
    let mut providers: Vec<String> = Vec::new();
    for n in &raw.providers {
        let n = n.trim();
        if !n.is_empty() && !providers.iter().any(|x| x == n) {
            providers.push(n.to_string());
        }
    }
    if raw.strict == Some(true) && providers.is_empty() {
        bail!("[labels.{name}] strict = true needs a non-empty providers list");
    }
    Ok(LabelPolicy {
        run_timeout,
        stall_resumes: raw.stall_resumes,
        overflow_on_cap: raw.overflow_on_cap,
        notify_agent,
        providers: if providers.is_empty() {
            None
        } else {
            Some(providers)
        },
        strict: raw.strict,
        priority: raw.priority,
        providers_from: None,
    })
}

fn default_tincan_bin() -> String {
    "tincan".into()
}

fn parse_tincan(raw: RawTincan) -> Result<TincanConfig> {
    let events = if raw.events.iter().all(|e| e.trim().is_empty()) {
        crate::notify::default_tincan_event_names()
    } else {
        crate::notify::parse_event_names_in(&raw.events, "notify.tincan.events")?
    };
    let timeout = if raw.timeout.trim().is_empty() {
        Duration::from_secs(10)
    } else {
        parse_duration(&raw.timeout).context("[notify.tincan] timeout")?
    };
    if timeout < Duration::from_millis(100) {
        bail!("[notify.tincan] timeout must be at least 100ms");
    }
    let bin = {
        let b = raw.bin.trim();
        if b.is_empty() {
            default_tincan_bin()
        } else {
            b.to_string()
        }
    };
    Ok(TincanConfig {
        enabled: raw.enabled,
        bin,
        default_agent: crate::tincan::validate_agent(
            "notify.tincan.default_agent",
            &raw.default_agent,
        )?,
        events,
        timeout,
        urgent: raw.urgent,
    })
}

fn default_planner_mode() -> String {
    "auto".into()
}

fn default_planner_chars() -> usize {
    4000
}

fn default_planner_turns() -> u32 {
    8
}

fn default_planner_subtasks() -> u32 {
    8
}

fn default_review_rounds() -> u32 {
    2
}

fn default_review_turns() -> u32 {
    15
}

fn default_mcp_token_env() -> String {
    "ATR_MCP_TOKEN".into()
}

fn default_mcp_token_file() -> String {
    "~/.config/atr/mcp.token".into()
}

fn default_headline_min_input() -> i64 {
    40_000
}

pub fn is_ollama_model(preset: &str, model: &str) -> bool {
    preset.eq_ignore_ascii_case("ollama")
        || model.to_ascii_lowercase().starts_with("ollama/")
        || model.to_ascii_lowercase().contains("/ollama")
}

pub fn default_cache_window(kind: &str) -> Duration {
    match kind {
        "claude" => Duration::from_secs(5 * 60),
        _ => Duration::from_secs(60 * 60),
    }
}

pub fn default_system_prompt_flag(kind: &str) -> &'static str {
    match kind {
        "claude" => "--append-system-prompt-file",
        // Text, not a path. Grok Build 1.0.89 `--help`: `--rules <RULES>`.
        "grok" => "--rules",
        // OpenCode 2.x has no `--system` flag; attach the prefix as the
        // first `--file` (before the task prompt) instead.
        "opencode" => "--file",
        _ => "",
    }
}

pub fn default_keep_alive(preset: &str, model: &str) -> String {
    if is_ollama_model(preset, model) {
        "24h".into()
    } else {
        String::new()
    }
}
fn default_version_args() -> Vec<String> {
    vec!["--version".into()]
}
fn default_parallel() -> u32 {
    1
}
fn default_cooldown() -> String {
    "30m".into()
}
fn default_degraded_stall() -> String {
    "2m".into()
}
fn default_heartbeat() -> String {
    "10m".into()
}
fn default_run_timeout() -> String {
    "90m".into()
}
fn default_prompt_mode() -> String {
    String::new()
}
fn default_at() -> String {
    String::new()
}
fn default_permission_mode_flag() -> String {
    "--permission-mode".into()
}
fn default_handoff_bytes() -> usize {
    16_384
}
fn default_shadow_parallel() -> u32 {
    1
}
fn default_shadow_token_env() -> String {
    "ATR_SHADOW_GH_TOKEN".into()
}
fn default_verify_timeout() -> String {
    "15m".into()
}
fn default_verify_retries() -> u32 {
    1
}
fn default_no_shell_extra_retries() -> u32 {
    1
}
fn default_verify_output() -> usize {
    64 * 1024
}
fn default_protect_skip_label() -> String {
    "atr:tests-ok".into()
}
pub fn default_test_globs() -> Vec<String> {
    vec![
        "**/*.test.*".into(),
        "**/*.spec.*".into(),
        "**/__tests__/**".into(),
        "tests/**".into(),
    ]
}
fn default_checklist_bytes() -> usize {
    4096
}
fn default_shadow_verify_mode() -> String {
    "record".into()
}
fn default_quota_unit() -> String {
    "usd".into()
}
fn default_quota_threshold() -> f64 {
    0.85
}
fn default_skip_at() -> f64 {
    0.9
}
fn default_reported_interval() -> String {
    "10m".into()
}
fn default_reported_timeout() -> String {
    "20s".into()
}
fn default_log_bytes() -> String {
    "5m".into()
}
fn default_log_keep() -> u32 {
    5
}
fn default_gc_worktree() -> String {
    "14d".into()
}
fn default_gc_shadow() -> String {
    "7d".into()
}
fn default_gc_events() -> String {
    "30d".into()
}
fn default_gc_runs() -> String {
    "30d".into()
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawLog {
    #[serde(default)]
    pub path: String,
    #[serde(default = "default_log_bytes")]
    pub max_bytes: String,
    #[serde(default = "default_log_keep")]
    pub keep: u32,
}

impl Default for RawLog {
    fn default() -> Self {
        Self {
            path: String::new(),
            max_bytes: default_log_bytes(),
            keep: default_log_keep(),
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawGc {
    /// Local `HH:MM` in display_timezone. Empty disables automatic gc.
    #[serde(default)]
    pub daily: String,
    #[serde(default = "default_gc_worktree")]
    pub worktree_retention: String,
    #[serde(default = "default_gc_shadow")]
    pub shadow_min_age: String,
    #[serde(default = "default_gc_events")]
    pub event_retention: String,
    #[serde(default = "default_gc_runs")]
    pub run_retention: String,
    /// Delete finished CLI session files from known paths only.
    #[serde(default)]
    pub session_files: bool,
}

impl Default for RawGc {
    fn default() -> Self {
        Self {
            daily: String::new(),
            worktree_retention: default_gc_worktree(),
            shadow_min_age: default_gc_shadow(),
            event_retention: default_gc_events(),
            run_retention: default_gc_runs(),
            session_files: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GcConfig {
    pub daily: String,
    pub worktree_retention: Duration,
    pub shadow_min_age: Duration,
    pub event_retention: Duration,
    pub run_retention: Duration,
    pub session_files: bool,
}

impl Default for GcConfig {
    fn default() -> Self {
        Self {
            daily: String::new(),
            worktree_retention: Duration::from_secs(14 * 86400),
            shadow_min_age: Duration::from_secs(7 * 86400),
            event_retention: Duration::from_secs(30 * 86400),
            run_retention: Duration::from_secs(30 * 86400),
            session_files: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawVerify {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_verify_timeout")]
    pub timeout: String,
    #[serde(default = "default_verify_retries")]
    pub max_retries: u32,
    /// Extra verify follow-ups for a provider with no shell (OpenCode with
    /// `allow_shell = false`): it cannot run the tests itself, so the verify
    /// follow-up is its only test loop.
    #[serde(default = "default_no_shell_extra_retries")]
    pub no_shell_extra_retries: u32,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default = "default_verify_output")]
    pub max_output_bytes: usize,
    /// When true (default), auto-detection runs only for listed `[[verify.repo]]` entries.
    #[serde(default = "default_true")]
    pub only_listed_repos: bool,
    /// Restore base versions of matching tests before verify.
    #[serde(default = "default_true")]
    pub protect_tests: bool,
    #[serde(default = "default_protect_skip_label")]
    pub protect_tests_skip_label: String,
    #[serde(default)]
    pub test_globs: Vec<String>,
    /// Env names verify commands keep despite the ATR_* and GitHub token scrub.
    #[serde(default)]
    pub pass_env: Vec<String>,
    #[serde(default, rename = "repo")]
    pub repos: Vec<RawVerifyRepo>,
}

impl Default for RawVerify {
    fn default() -> Self {
        Self {
            enabled: false,
            timeout: default_verify_timeout(),
            max_retries: default_verify_retries(),
            no_shell_extra_retries: default_no_shell_extra_retries(),
            commands: Vec::new(),
            max_output_bytes: default_verify_output(),
            only_listed_repos: true,
            protect_tests: true,
            protect_tests_skip_label: default_protect_skip_label(),
            test_globs: Vec::new(),
            pass_env: Vec::new(),
            repos: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawVerifyRepo {
    #[serde(default)]
    pub path: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub test_globs: Vec<String>,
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

/// `[scratch]`: drop new untracked scratch files (root-level files and
/// `debug*`/`run_test*`/`verify_*`-style names the task never named) from a
/// worktree before atr verifies or commits it, and restore tracked docs
/// files (README, CHANGELOG, `*.md`, `docs/`) the task never asked about.
/// Both on by default, but only for providers without a shell (OpenCode
/// without `allow_shell`) unless `scope = "all"`: frontier agents that run
/// their own tests keep the files they create (e.g. a new `pyproject.toml`)
/// and the docs they update, as in v0.1.34.
#[derive(Debug, Clone, Deserialize)]
pub struct RawScratch {
    #[serde(default = "default_true")]
    pub drop: bool,
    #[serde(default = "default_true")]
    pub revert_docs: bool,
    #[serde(default)]
    pub scope: ScratchScope,
}

impl Default for RawScratch {
    fn default() -> Self {
        Self {
            drop: true,
            revert_docs: true,
            scope: ScratchScope::default(),
        }
    }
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawChecklist {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_checklist_bytes")]
    pub max_bytes: usize,
}

impl Default for RawChecklist {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes: default_checklist_bytes(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawLessons {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_lessons_entries")]
    pub max_entries: usize,
    #[serde(default = "default_lessons_bytes")]
    pub max_bytes: String,
    /// Reflect provider; empty = the driver.
    #[serde(default)]
    pub provider: String,
    #[serde(default = "default_lessons_ttl")]
    pub ttl: String,
    #[serde(default = "default_lessons_on")]
    pub on: Vec<String>,
}

impl Default for RawLessons {
    fn default() -> Self {
        Self {
            enabled: false,
            max_entries: default_lessons_entries(),
            max_bytes: default_lessons_bytes(),
            provider: String::new(),
            ttl: default_lessons_ttl(),
            on: default_lessons_on(),
        }
    }
}

fn default_lessons_ttl() -> String {
    "30d".into()
}

/// Outcome signals that trigger an automatic reflection by default.
pub fn default_lessons_on() -> Vec<String> {
    [
        "task_timeout",
        "run_timeout",
        "stalled",
        "verify_failed",
        "verify_retry_passed",
        "tests_modified",
        "needs_attention",
        "review_request_changes",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn default_lessons_entries() -> usize {
    20
}

fn default_lessons_bytes() -> String {
    "4k".into()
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

#[derive(Debug, Clone)]
pub struct ChecklistConfig {
    pub enabled: bool,
    pub max_bytes: usize,
}

/// Per-kind defaults so a `[[provider]]` can be just `name` + `kind`.
pub struct KindDefaults {
    pub cli_names: &'static [&'static str],
    pub model_flag: &'static str,
    pub args: &'static [&'static str],
    pub resume_flag: &'static str,
    pub session_id_flag: &'static str,
    pub cwd_flag: &'static str,
    pub permission_mode: &'static str,
    pub permission_mode_flag: &'static str,
    pub prompt_mode: &'static str,
    pub prompt_file_prefix: &'static str,
    pub reported_usage: &'static str,
    pub sandbox: &'static str,
    pub config_overrides: &'static [&'static str],
}

pub fn kind_defaults(kind: &str) -> Option<KindDefaults> {
    match kind {
        "claude" => Some(KindDefaults {
            cli_names: &["claude"],
            model_flag: "--model",
            args: &["-p", "--output-format", "stream-json", "--verbose"],
            resume_flag: "--resume",
            session_id_flag: "",
            cwd_flag: "",
            permission_mode: "bypassPermissions",
            permission_mode_flag: "--permission-mode",
            prompt_mode: "stdin",
            prompt_file_prefix: "@",
            reported_usage: "claude_stream",
            sandbox: "",
            config_overrides: &[],
        }),
        "grok" => Some(KindDefaults {
            cli_names: &["grok"],
            model_flag: "--model",
            args: &["--output-format", "streaming-json", "--always-approve"],
            resume_flag: "--resume",
            session_id_flag: "--session-id",
            cwd_flag: "--cwd",
            permission_mode: "",
            permission_mode_flag: "--permission-mode",
            prompt_mode: "file",
            prompt_file_prefix: "--prompt-file=",
            reported_usage: "grok_billing",
            sandbox: "",
            config_overrides: &[],
        }),
        "cursor" => Some(KindDefaults {
            cli_names: &["cursor-agent"],
            model_flag: "--model",
            args: &["-p", "--force", "--output-format", "stream-json"],
            resume_flag: "--resume",
            session_id_flag: "",
            cwd_flag: "",
            permission_mode: "",
            permission_mode_flag: "--permission-mode",
            prompt_mode: "stdin",
            prompt_file_prefix: "@",
            reported_usage: "none",
            sandbox: "",
            config_overrides: &[],
        }),
        "opencode" => Some(KindDefaults {
            cli_names: &["opencode"],
            model_flag: "--model",
            args: &[],
            resume_flag: "--session",
            session_id_flag: "",
            cwd_flag: "--dir",
            permission_mode: "",
            permission_mode_flag: "--permission-mode",
            prompt_mode: "stdin",
            prompt_file_prefix: "@",
            reported_usage: "none",
            sandbox: "",
            config_overrides: &[],
        }),
        "codex" => Some(KindDefaults {
            cli_names: &["codex"],
            model_flag: "-m",
            args: &[],
            resume_flag: "",
            session_id_flag: "",
            cwd_flag: "",
            permission_mode: "",
            permission_mode_flag: "--permission-mode",
            prompt_mode: "stdin",
            prompt_file_prefix: "@",
            reported_usage: "none",
            sandbox: "workspace-write",
            config_overrides: &["model_provider=\"openai\""],
        }),
        // Gemini CLI (`gemini`): headless is a non-TTY stdin pipe (atr always
        // pipes stdin) or `--prompt` / `-p`. `--prompt` takes a string, so it
        // must not sit in `args` as a boolean `-p` the way Claude/Cursor do
        // or `--output-format` would become the prompt. Workers auto-approve
        // with `--approval-mode yolo` (not deprecated `--yolo`).
        // Docs: https://google-gemini.github.io/gemini-cli/docs/cli/headless.html
        // https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/cli-reference.md
        "gemini" => Some(KindDefaults {
            cli_names: &["gemini"],
            model_flag: "--model",
            args: &[
                "--output-format",
                "stream-json",
                "--skip-trust",
                "--approval-mode",
                "yolo",
            ],
            resume_flag: "--resume",
            session_id_flag: "",
            cwd_flag: "",
            permission_mode: "",
            permission_mode_flag: "--permission-mode",
            prompt_mode: "stdin",
            prompt_file_prefix: "@",
            reported_usage: "none",
            sandbox: "",
            config_overrides: &[],
        }),
        // Antigravity CLI (`agy`). Headless prompt is one JSON line on stdin
        // (`--input-format stream-json`); `-p` is ignored in that mode.
        // https://antigravity.google/docs/cli/headless
        // https://antigravity.google/docs/cli/reference/
        "agy" => Some(KindDefaults {
            cli_names: &["agy"],
            model_flag: "--model",
            args: &[
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
                "--dangerously-skip-permissions",
            ],
            resume_flag: "--conversation",
            session_id_flag: "",
            cwd_flag: "",
            permission_mode: "",
            permission_mode_flag: "--permission-mode",
            prompt_mode: "stdin",
            prompt_file_prefix: "@",
            reported_usage: "none",
            sandbox: "",
            config_overrides: &[],
        }),
        _ => None,
    }
}

pub fn known_kinds_hint() -> &'static str {
    "claude, grok, cursor, codex, opencode, gemini, or agy"
}

pub fn is_known_kind(kind: &str) -> bool {
    matches!(
        kind,
        "claude" | "grok" | "cursor" | "codex" | "opencode" | "gemini" | "agy"
    )
}

fn fill_string(configured: String, kind_val: &str) -> String {
    if configured.trim().is_empty() {
        kind_val.to_string()
    } else {
        configured
    }
}

pub fn find_in_path(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let p = Path::new(name);
    if p.is_absolute() && p.exists() {
        return Some(p.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn resolve_cli(kind: &str, configured: &str) -> PathBuf {
    if !configured.trim().is_empty() {
        return expand_path(configured);
    }
    if let Some(d) = kind_defaults(kind) {
        for name in d.cli_names {
            if let Some(p) = find_in_path(name) {
                return p;
            }
        }
        return PathBuf::from(d.cli_names.first().copied().unwrap_or(kind));
    }
    PathBuf::from(kind)
}

pub fn expand_path(p: &str) -> PathBuf {
    PathBuf::from(shellexpand::tilde(p.trim()).into_owned())
}

/// Always `~/.config/atr` on every OS. `dirs::config_dir()` is not used:
/// on macOS it would be `~/Library/Application Support`.
pub fn default_atr_dir() -> PathBuf {
    expand_path("~/.config/atr")
}

pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("ATR_CONFIG") {
        if !p.is_empty() {
            return expand_path(&p);
        }
    }
    default_atr_dir().join("config.toml")
}

/// SQLite lives under XDG data, not next to config. A Mini upgrade that
/// pointed `state_db` at `~/.config/atr/state.db` would otherwise open a
/// brand-new empty database and drop the live task/run history.
pub fn default_state_db_path() -> PathBuf {
    expand_path("~/.local/share/atr/state.db")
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

pub fn load_config(path: &Path) -> Result<Config> {
    if !path.exists() {
        bail!("config not found at {}; run atr init", path.display());
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    parse_config_toml(&text)
}

/// Parse config text. Unknown keys are ignored with an info line (and listed
/// in `Config::unknown_keys` for `atr doctor`), so a config written for a newer
/// atr still loads on an older binary. Secret-looking unknown keys are still a
/// hard error: secrets belong in `shadow.env`, never in config.toml.
pub fn parse_config_toml(text: &str) -> Result<Config> {
    let (raw, unknown) = parse_raw(text)?;
    reject_secret_keys(&unknown)?;
    for k in &unknown {
        tracing::info!(key = %k.path, nearest = k.nearest.as_deref().unwrap_or(""), "ignoring unknown config key");
    }
    let mut cfg = Config::from_raw(raw)?;
    cfg.unknown_keys = unknown;
    validate_assistant_providers(&cfg)?;
    validate_tui_providers(&cfg)?;
    validate_label_providers(&cfg)?;
    Ok(cfg)
}

/// Every `[telegram.assistant] providers` name must be a `[[provider]]`.
fn validate_assistant_providers(cfg: &Config) -> Result<()> {
    for n in &cfg.telegram.assistant.providers {
        if cfg.provider(n).is_none() {
            let known: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
            bail!(
                "telegram.assistant.providers: {n:?} is not a [[provider]] (known: {})",
                known.join(", ")
            );
        }
    }
    Ok(())
}

/// Every `[labels.<name>] providers` name must be a `[[provider]]`.
fn validate_label_providers(cfg: &Config) -> Result<()> {
    for (name, policy) in &cfg.labels {
        let Some(list) = &policy.providers else {
            continue;
        };
        for n in list {
            if cfg.provider(n).is_none() {
                let known: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
                bail!(
                    "[labels.{name}] providers: {n:?} is not a [[provider]] (known: {})",
                    known.join(", ")
                );
            }
        }
    }
    Ok(())
}

/// Every `[tui] providers` name must be a `[[provider]]`.
fn validate_tui_providers(cfg: &Config) -> Result<()> {
    for n in &cfg.tui.providers {
        if cfg.provider(n).is_none() {
            let known: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
            bail!(
                "tui.providers: {n:?} is not a [[provider]] (known: {})",
                known.join(", ")
            );
        }
    }
    Ok(())
}

impl TelegramAssistant {
    /// `providers` and a non-empty `provider` are both set (`providers` wins).
    pub fn both_set(&self) -> bool {
        !self.providers.is_empty() && !self.provider.trim().is_empty()
    }

    /// Human form of the configured choice: `grok > codex > claude`, the
    /// single pin, or `first available`.
    pub fn display(&self) -> String {
        if !self.providers.is_empty() {
            self.providers.join(" > ")
        } else if !self.provider.trim().is_empty() {
            self.provider.trim().to_string()
        } else {
            "first available".into()
        }
    }
}

/// Unknown keys in `text` (empty if it does not parse).
pub fn unknown_keys(text: &str) -> Vec<UnknownKey> {
    parse_raw(text).map(|(_, u)| u).unwrap_or_default()
}

fn parse_raw(text: &str) -> Result<(RawConfig, Vec<UnknownKey>)> {
    let mut paths = Vec::new();
    let de = toml::Deserializer::new(text);
    let raw: RawConfig = serde_ignored::deserialize(de, |path| paths.push(path.to_string()))
        .context("parse config toml")?;
    let known = known_field_names();
    let unknown = paths
        .into_iter()
        .map(|path| {
            let leaf = path.rsplit('.').next().unwrap_or(&path).to_string();
            let nearest = nearest_key(&leaf, &known).filter(|n| *n != leaf);
            UnknownKey { path, nearest }
        })
        .collect();
    Ok((raw, unknown))
}

fn reject_secret_keys(unknown: &[UnknownKey]) -> Result<()> {
    for k in unknown {
        let leaf = k
            .path
            .rsplit('.')
            .next()
            .unwrap_or(&k.path)
            .to_ascii_lowercase();
        let secretish = ["api_key", "apikey", "secret", "password", "passwd"]
            .iter()
            .any(|s| leaf.contains(s))
            || leaf == "token"
            || leaf.ends_with("_token");
        if secretish {
            bail!(
                "config key `{}` looks like a secret; secrets never go in config.toml (put the value in ~/.config/atr/shadow.env and reference the env var name)",
                k.path
            );
        }
    }
    Ok(())
}

/// Every field name any config table accepts (for "did you mean" hints).
fn known_field_names() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for fields in [
        introspect::fields::<RawConfig>(),
        introspect::fields::<RawCache>(),
        introspect::fields::<RawTui>(),
        introspect::fields::<RawUi>(),
        introspect::fields::<RawMcp>(),
        introspect::fields::<RawPlanner>(),
        introspect::fields::<RawReview>(),
        introspect::fields::<RawPlugin>(),
        introspect::fields::<RawSource>(),
        introspect::fields::<RawRepo>(),
        introspect::fields::<RawPreset>(),
        introspect::fields::<RawUpdate>(),
        introspect::fields::<RawNotify>(),
        introspect::fields::<RawTincan>(),
        introspect::fields::<RawRetry>(),
        introspect::fields::<RawRestart>(),
        introspect::fields::<RawSelfheal>(),
        introspect::fields::<RawHost>(),
        introspect::fields::<crate::hub_config::RawHub>(),
        introspect::fields::<crate::hub_config::RawWorker>(),
        introspect::fields::<RawLabelPolicy>(),
        introspect::fields::<RawHandoff>(),
        introspect::fields::<RawShadow>(),
        introspect::fields::<GithubConfig>(),
        introspect::fields::<RawTelegram>(),
        introspect::fields::<RawTelegramAssistant>(),
        introspect::fields::<RawTelegramDeny>(),
        introspect::fields::<RawTelegramAgent>(),
        introspect::fields::<RawTelegramAgentMemory>(),
        introspect::fields::<RawProvider>(),
        introspect::fields::<RawHealth>(),
        introspect::fields::<RawQuota>(),
        introspect::fields::<RawDashboard>(),
        introspect::fields::<RawLog>(),
        introspect::fields::<RawGc>(),
        introspect::fields::<RawVerify>(),
        introspect::fields::<RawVerifyRepo>(),
        introspect::fields::<RawChecklist>(),
        introspect::fields::<RawLessons>(),
    ] {
        for f in fields {
            if !out.iter().any(|o| o == f) {
                out.push((*f).to_string());
            }
        }
    }
    out
}

/// Reads the field list serde derives for a struct, without any input.
mod introspect {
    use serde::de::{self, Deserialize, Deserializer, Visitor};

    #[derive(Debug)]
    struct Done;
    impl std::fmt::Display for Done {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("introspect")
        }
    }
    impl std::error::Error for Done {}
    impl de::Error for Done {
        fn custom<T: std::fmt::Display>(_: T) -> Self {
            Done
        }
    }

    struct Capture<'a>(&'a mut &'static [&'static str]);

    impl<'de> Deserializer<'de> for Capture<'_> {
        type Error = Done;
        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Done> {
            Err(Done)
        }
        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Done> {
            *self.0 = fields;
            Err(Done)
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    pub fn fields<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
        let mut out: &'static [&'static str] = &[];
        let _ = T::deserialize(Capture(&mut out));
        out
    }
}

pub fn valid_repo_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `owner/name` from a slug, HTTPS URL, or `git@github.com:` URL.
#[cfg(test)]
mod github_tokens_tests {
    #[test]
    fn parses_github_tokens_table() {
        let cfg = super::parse_config_toml(
            "[github]\nenabled = false\n[github.tokens]\nrimusz = \"ATR_GH_TOKEN_RIMUSZ\"\nTaskrApps = \"ATR_GH_TOKEN_TASKRAPPS\"\n\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
        )
        .unwrap();
        assert_eq!(cfg.github.tokens.len(), 2);
        assert_eq!(
            crate::gh_token::owner_key(&cfg.github.tokens, "taskrapps"),
            Some("ATR_GH_TOKEN_TASKRAPPS")
        );
    }
}

pub fn parse_github_slug(raw: &str) -> Result<String> {
    let s = raw.trim();
    let s = s.trim_end_matches('/');
    let s = s.trim_end_matches(".git");
    let s = s.strip_prefix("https://github.com/").unwrap_or(s);
    let s = s.strip_prefix("http://github.com/").unwrap_or(s);
    let s = s.strip_prefix("git@github.com:").unwrap_or(s);
    let s = s.strip_prefix("ssh://git@github.com/").unwrap_or(s);
    let s = s.trim_start_matches('/');
    let parts: Vec<_> = s.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() != 2
        || parts
            .iter()
            .any(|p| p.chars().any(|c| c.is_whitespace() || c == ':'))
    {
        bail!("github repo must be owner/name, got {raw:?}");
    }
    Ok(format!("{}/{}", parts[0], parts[1]))
}

pub fn repo_short_name(github: &str) -> String {
    github
        .rsplit('/')
        .next()
        .unwrap_or(github)
        .trim()
        .to_string()
}

pub fn short_repo_name(repo: Option<&str>) -> String {
    let Some(r) = repo.filter(|s| !s.is_empty()) else {
        return "-".into();
    };
    Path::new(r)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(r)
        .to_string()
}

pub fn paths_eq(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a.as_os_str() == b.as_os_str(),
    }
}

fn nearest_key(got: &str, known: &[String]) -> Option<String> {
    known
        .iter()
        .map(|k| (levenshtein(got, k), k.clone()))
        .min_by_key(|(d, _)| *d)
        .filter(|(d, k)| *d <= 3 || *d * 2 <= k.len().max(got.len()))
        .map(|(_, k)| k)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur.push((prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost));
        }
        prev = cur;
    }
    prev[b.len()]
}

fn fill_model_from_preset(configured: String, preset: &str, presets: &[Preset]) -> String {
    if !configured.trim().is_empty() {
        return configured;
    }
    if preset.is_empty() {
        return String::new();
    }
    if let Some(b) = crate::presets::builtin(preset) {
        return b.model.to_string();
    }
    presets
        .iter()
        .find(|p| p.name == preset)
        .map(|p| p.model.clone())
        .unwrap_or_default()
}

impl Config {
    pub fn from_raw(raw: RawConfig) -> Result<Self> {
        if raw.providers.is_empty() {
            bail!("config has no [[provider]] entries; order must be set in TOML");
        }
        let mut presets = Vec::with_capacity(raw.presets.len());
        let mut preset_names = std::collections::HashSet::new();
        for pr in raw.presets {
            if !preset_names.insert(pr.name.clone()) {
                bail!("duplicate preset name {:?}", pr.name);
            }
            if !is_known_kind(&pr.kind) {
                bail!(
                    "preset {:?} has unknown kind {}; use {}",
                    pr.name,
                    pr.kind,
                    known_kinds_hint()
                );
            }
            presets.push(Preset {
                name: pr.name,
                kind: pr.kind,
                model: pr.model,
                cli: pr.cli,
            });
        }
        let mut providers = Vec::with_capacity(raw.providers.len());
        let mut seen = std::collections::HashSet::new();
        for p in raw.providers {
            if !seen.insert(p.name.clone()) {
                bail!("duplicate provider name {:?}", p.name);
            }
            if !is_known_kind(&p.kind) {
                bail!(
                    "provider {:?} has unknown kind {}; use {}",
                    p.name,
                    p.kind,
                    known_kinds_hint()
                );
            }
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
        let tz_raw = {
            let ui = raw.ui.timezone.trim();
            if !ui.is_empty() {
                ui.to_string()
            } else {
                raw.display_timezone.trim().to_string()
            }
        };
        let (display_timezone, timezone_error) = match crate::tz::DisplayTz::parse(&tz_raw) {
            Ok(tz) => (tz, None),
            Err(e) => (crate::tz::DisplayTz::system(), Some(e.to_string())),
        };
        let hub = crate::hub_config::parse_hub(raw.hub)?;
        let worktree_root = expand_path(&raw.worktree_root);
        Ok(Config {
            unknown_keys: Vec::new(),
            listen: raw.listen,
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
            github: raw.github,
            dashboard: DashboardConfig {
                enabled: raw.dashboard.enabled,
                bind: if raw.dashboard.bind.trim().is_empty() {
                    default_dashboard_bind()
                } else {
                    raw.dashboard.bind.trim().to_string()
                },
                public_url: raw.dashboard.public_url.trim().to_string(),
            },
            telegram: {
                let t = raw.telegram;
                TelegramConfig {
                    enabled: t.enabled,
                    bot_token_env: if t.bot_token_env.trim().is_empty() {
                        default_tg_token_env()
                    } else {
                        t.bot_token_env
                    },
                    allowed_chat_ids: t.allowed_chat_ids,
                    allowed_user_ids: t.allowed_user_ids,
                    events: crate::notify::parse_event_names(&t.events)?,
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
                    },
                    agent: parse_telegram_agent(t.agent, &worktree_root),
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
            notify: NotifyConfig {
                command: raw.notify.command.trim().to_string(),
                timeout: if raw.notify.timeout.trim().is_empty() {
                    Duration::from_secs(10)
                } else {
                    parse_duration(&raw.notify.timeout)?
                },
                tincan: parse_tincan(raw.notify.tincan)?,
            },
            retry: parse_retry(raw.retry)?,
            restart: RestartConfig {
                resume: raw.restart.resume,
            },
            host: parse_host(raw.host)?,
            workers: crate::hub_config::parse_workers(raw.workers, &hub)?,
            hub,
            selfheal: parse_selfheal(raw.selfheal)?,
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
                            name,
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

    pub fn preset(&self, name: &str) -> Option<&Preset> {
        self.presets.iter().find(|p| p.name == name)
    }

    pub fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// First matching `[labels.<name>]` fills each unset field (task label
    /// order). Lookup is case-insensitive.
    pub fn label_policy(&self, labels: &str) -> LabelPolicy {
        let mut out = LabelPolicy::default();
        for name in labels.split(',') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let Some((key, p)) = self
                .labels
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            if out.run_timeout.is_none() {
                out.run_timeout = p.run_timeout;
            }
            if out.stall_resumes.is_none() {
                out.stall_resumes = p.stall_resumes;
            }
            if out.overflow_on_cap.is_none() {
                out.overflow_on_cap = p.overflow_on_cap;
            }
            if out.notify_agent.is_none() {
                out.notify_agent = p.notify_agent.clone();
            }
            if out.providers.is_none() {
                if let Some(list) = &p.providers {
                    if !list.is_empty() {
                        out.providers = Some(list.clone());
                        out.providers_from = Some(key.clone());
                    }
                }
            }
            if out.strict.is_none() {
                out.strict = p.strict;
            }
            if out.priority.is_none() {
                out.priority = p.priority;
            }
        }
        out
    }

    /// Class labels on a task: `[labels.<name>]` with a non-empty `providers`
    /// list. Config keys, in the order they appear in `labels`, deduped.
    pub fn class_labels_of(&self, labels: &str) -> Vec<String> {
        let mut out = Vec::new();
        for raw in labels.split(',') {
            let name = raw.trim();
            if name.is_empty() {
                continue;
            }
            let Some((key, p)) = self
                .labels
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            if !p.providers.as_ref().is_some_and(|v| !v.is_empty()) {
                continue;
            }
            if out.iter().any(|o: &String| o.eq_ignore_ascii_case(key)) {
                continue;
            }
            out.push(key.clone());
        }
        out
    }

    /// Refuse a task that names more than one class list.
    pub fn ensure_one_class_label(&self, labels: &str) -> Result<()> {
        let names = self.class_labels_of(labels);
        if names.len() > 1 {
            bail!(one_class_label_reason(&names));
        }
        Ok(())
    }

    /// True when `name` is a `[labels.<name>]` with a non-empty provider list.
    pub fn is_class_list_label(&self, name: &str) -> bool {
        self.labels.iter().any(|(k, p)| {
            k.eq_ignore_ascii_case(name) && p.providers.as_ref().is_some_and(|v| !v.is_empty())
        })
    }

    /// Labels that name a provider list, in config-key order.
    pub fn class_lists(&self) -> Vec<ClassList> {
        self.labels
            .iter()
            .filter_map(|(name, p)| {
                let providers = p.providers.clone().filter(|n| !n.is_empty())?;
                Some(ClassList {
                    name: name.clone(),
                    providers,
                    strict: p.strict.unwrap_or(false),
                    priority: p.priority.unwrap_or(0),
                })
            })
            .collect()
    }

    /// Read-only `class_lists` array for status and the dashboard.
    pub fn class_lists_value(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.class_lists()
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "name": c.name,
                        "providers": c.providers,
                        "strict": c.strict,
                        "priority": c.priority,
                        "line": c.line(),
                    })
                })
                .collect(),
        )
    }

    /// Task > label > global / provider default.
    /// `overflow_on_cap` omit = overflow only when the task did not pin a provider.
    pub fn cap_policy(&self, task: &crate::db::Task, provider: &Provider) -> CapPolicy {
        let from_labels = self.label_policy(&task.labels);
        let run_timeout = {
            let raw = task.run_timeout.trim();
            if raw.is_empty() {
                from_labels.run_timeout
            } else {
                parse_duration(raw).ok().or(from_labels.run_timeout)
            }
        }
        .unwrap_or(provider.run_timeout);
        let stall_resumes = task
            .stall_resumes
            .or(from_labels.stall_resumes)
            .unwrap_or(provider.health.stall_resumes);
        let overflow_on_cap = task
            .overflow_on_cap
            .or(from_labels.overflow_on_cap)
            .or(self.overflow_on_cap)
            .unwrap_or_else(|| !crate::task::pinned_provider(task));
        CapPolicy {
            run_timeout,
            stall_resumes,
            overflow_on_cap,
        }
    }

    /// Configured driver name, or grok when enabled, else the first enabled
    /// provider. Empty when nothing is enabled.
    pub fn driver_name(&self) -> Option<String> {
        let want = self.driver.trim();
        if !want.is_empty() {
            return Some(want.to_string());
        }
        if self.provider("grok").is_some_and(|p| p.enabled) {
            return Some("grok".into());
        }
        self.providers
            .iter()
            .find(|p| p.enabled)
            .map(|p| p.name.clone())
    }

    pub fn driver(&self) -> Option<&Provider> {
        self.driver_name().and_then(|n| self.provider(&n))
    }

    pub fn worker_max_turns(provider: &Provider) -> u32 {
        if provider.max_turns > 0 {
            provider.max_turns
        } else {
            30
        }
    }

    pub fn has_explicit_repos(&self) -> bool {
        !self.repos.is_empty()
    }

    /// Watch targets: explicit `[[repo]]` when present, otherwise one entry
    /// synthesized from `repo_path` + `[github].repo` / `label`.
    pub fn effective_repos(&self) -> Vec<RepoEntry> {
        if !self.repos.is_empty() {
            return self.repos.clone();
        }
        vec![self.shorthand_repo()]
    }

    pub fn shorthand_repo(&self) -> RepoEntry {
        RepoEntry {
            name: self.task_key_prefix.clone(),
            path: self.repo_path.clone(),
            github: self.github.repo.clone(),
            label: parse_labels(&self.github.label).join(","),
            enabled: true,
            branch_prefix: String::new(),
            base: String::new(),
            system_prompt_file: PathBuf::new(),
            max_parallel: 0,
            lessons: None,
            shorthand: true,
        }
    }

    pub fn enabled_watch_repos(&self) -> Vec<RepoEntry> {
        self.effective_repos()
            .into_iter()
            .filter(|r| r.enabled)
            .collect()
    }

    pub fn repo_by_name(&self, name: &str) -> Option<RepoEntry> {
        self.effective_repos().into_iter().find(|r| r.name == name)
    }

    pub fn resolve_repo_filter(&self, filter: &str) -> Option<RepoEntry> {
        let f = filter.trim();
        if f.is_empty() {
            return None;
        }
        self.effective_repos().into_iter().find(|r| {
            r.name == f
                || r.github == f
                || r.path.as_os_str() == std::ffi::OsStr::new(f)
                || r.path.to_string_lossy() == f
                || r.path.file_name().and_then(|n| n.to_str()) == Some(f)
                || r.github.rsplit('/').next() == Some(f)
        })
    }

    pub fn repo_for_path(&self, path: &Path) -> Option<RepoEntry> {
        self.effective_repos()
            .into_iter()
            .find(|r| paths_eq(&r.path, path))
    }

    pub fn repo_for_task(&self, task: &crate::db::Task) -> Option<RepoEntry> {
        let repos = self.effective_repos();
        if let Some(path) = task.repo.as_deref() {
            if let Some(r) = repos.iter().find(|r| paths_eq(&r.path, Path::new(path))) {
                return Some(r.clone());
            }
        }
        if let Some(r) = repos
            .iter()
            .find(|r| task.key == r.name || task.key.starts_with(&format!("{}-", r.name)))
        {
            return Some(r.clone());
        }
        None
    }

    pub fn task_repo_name(&self, task: &crate::db::Task) -> String {
        if let Some(r) = self.repo_for_task(task) {
            return r.name;
        }
        short_repo_name(task.repo.as_deref())
    }

    /// Whether lessons apply to this task's repo: `[[repo]] lessons` wins,
    /// else `[lessons] enabled`. Never for tasks outside a known repo.
    pub fn lessons_enabled_for(&self, task: &crate::db::Task) -> bool {
        match self.repo_for_task(task) {
            Some(r) => r.lessons.unwrap_or(self.lessons.enabled),
            None => false,
        }
    }

    pub fn task_matches_repo(&self, task: &crate::db::Task, filter: &str) -> bool {
        let f = filter.trim();
        if f.is_empty() {
            return true;
        }
        if let Some(r) = self.resolve_repo_filter(f) {
            if let Some(p) = task.repo.as_deref() {
                if paths_eq(Path::new(p), &r.path) {
                    return true;
                }
            }
            return self.task_repo_name(task) == r.name
                || task.key.starts_with(&format!("{}-", r.name));
        }
        task.repo
            .as_deref()
            .map(|p| p == f || Path::new(p).file_name().and_then(|n| n.to_str()) == Some(f))
            .unwrap_or(false)
            || self.task_repo_name(task) == f
    }

    pub fn issue_task_key(&self, repo: &RepoEntry, issue: i64) -> String {
        if repo.shorthand {
            format!("{}-{}", self.task_key_prefix, issue)
        } else {
            format!("{}-{}", repo.name, issue)
        }
    }

    pub fn listen_is_loopback(&self) -> bool {
        self.listen.starts_with("127.0.0.1:")
            || self.listen.starts_with("localhost:")
            || self.listen.starts_with("[::1]:")
    }

    /// Required settings that `atr serve` will not start without.
    pub fn missing_required(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.listen.trim().is_empty() {
            missing.push("listen");
        }
        if self.worktree_root.as_os_str().is_empty() {
            missing.push("worktree_root");
        }
        if self.intake_allows(crate::task::SourceKind::Github) {
            if self.repos.is_empty() {
                if self.repo_path.as_os_str().is_empty() {
                    missing.push("repo_path");
                }
            } else if !self.repos.iter().any(|r| !r.path.as_os_str().is_empty()) {
                missing.push("[[repo]].path");
            }
        } else if !self.repos.is_empty()
            && !self.repos.iter().any(|r| !r.path.as_os_str().is_empty())
        {
            missing.push("[[repo]].path");
        }
        if self.system_prompt_file.as_os_str().is_empty() {
            missing.push("system_prompt_file");
        }
        if self.providers.is_empty() {
            missing.push("[[provider]]");
        }
        if self.intake_allows(crate::task::SourceKind::Github) {
            let watch = self.effective_repos();
            let any = watch
                .iter()
                .any(|r| r.enabled && !r.github.trim().is_empty() && !r.label.trim().is_empty());
            if !any {
                if self.repos.is_empty() {
                    if self.github.repo.trim().is_empty() {
                        missing.push("github.repo");
                    }
                    if self.github.label.trim().is_empty() {
                        missing.push("github.label");
                    }
                } else {
                    missing.push("[[repo]].github");
                }
            }
        }
        if self.telegram.enabled && self.telegram.allowed_chat_ids.is_empty() {
            missing.push("telegram.allowed_chat_ids");
        }
        missing
    }

    pub fn validate_for_serve(&self) -> Result<()> {
        let missing = self.missing_required();
        if missing.is_empty() {
            return Ok(());
        }
        bail!(
            "cannot start atr serve; set these required settings: {}",
            missing.join(", ")
        )
    }

    /// Whether intake of this kind is on. An explicit `[[source]]` for that
    /// kind wins. Otherwise: GitHub follows `[github].enabled`, Telegram
    /// follows `[telegram].enabled`, inbox is off, MCP/CLI/HTTP are on.
    pub fn intake_allows(&self, kind: crate::task::SourceKind) -> bool {
        if let Some(s) = self.sources.iter().find(|s| s.kind == kind) {
            return s.enabled;
        }
        match kind {
            crate::task::SourceKind::Github => self.github.enabled,
            crate::task::SourceKind::Telegram => self.telegram.enabled,
            crate::task::SourceKind::Inbox => false,
            crate::task::SourceKind::Mcp
            | crate::task::SourceKind::Cli
            | crate::task::SourceKind::Http => true,
        }
    }

    pub fn inbox_sources(&self) -> Vec<&SourceEntry> {
        self.sources
            .iter()
            .filter(|s| s.kind == crate::task::SourceKind::Inbox && s.enabled)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_shell_providers_get_one_more_verify_retry() {
        const P: &str = "[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";
        let v = parse_config_toml(P).unwrap().verify;
        assert_eq!((v.max_retries, v.no_shell_extra_retries), (1, 1));
        let mut oc = Provider::test_stub("opencode");
        assert!(!oc.has_shell());
        assert_eq!(v.retries_for(&oc), 2);
        oc.allow_shell = true;
        assert!(oc.has_shell());
        assert_eq!(v.retries_for(&oc), 1);
        assert_eq!(v.retries_for(&Provider::test_stub("claude")), 1);
        let v = parse_config_toml(&format!(
            "[verify]\nmax_retries = 3\nno_shell_extra_retries = 0\n{P}"
        ))
        .unwrap()
        .verify;
        assert_eq!(v.retries_for(&Provider::test_stub("opencode")), 3);
        let s = parse_config_toml(P).unwrap().scratch;
        assert!(s.drop && s.revert_docs);
        let s = parse_config_toml(&format!("[scratch]\nrevert_docs = false\n{P}"))
            .unwrap()
            .scratch;
        assert!(s.drop && !s.revert_docs);
        // Default scope: only no-shell providers get cleaned up.
        let s = parse_config_toml(P).unwrap().scratch;
        assert_eq!(s.scope, ScratchScope::NoShell);
        assert!(s.applies_to(Some(&Provider::test_stub("opencode"))));
        for kind in ["claude", "grok", "cursor", "codex", "gemini"] {
            assert!(!s.applies_to(Some(&Provider::test_stub(kind))), "{kind}");
        }
        let mut oc = Provider::test_stub("opencode");
        oc.allow_shell = true;
        assert!(!s.applies_to(Some(&oc)));
        assert!(!s.applies_to(None));
        let s = parse_config_toml(&format!("[scratch]\nscope = \"all\"\n{P}"))
            .unwrap()
            .scratch;
        assert_eq!(s.scope, ScratchScope::All);
        assert!(s.applies_to(Some(&Provider::test_stub("claude"))));
        assert!(parse_config_toml(&format!("[scratch]\nscope = \"bogus\"\n{P}")).is_err());
    }

    #[test]
    fn keepwarm_parses_and_is_claude_only() {
        let text = std::fs::read_to_string("config/example.toml").unwrap();
        let on = text.replacen(
            "kind = \"claude\"\n",
            "kind = \"claude\"\nkeepwarm = \"50m\"\nkeepwarm_max_pings = 2\n",
            1,
        );
        let cfg = parse_config_toml(&on).unwrap();
        let kw = cfg.provider("claude").unwrap().keepwarm.clone().unwrap();
        assert_eq!(kw.interval, Duration::from_secs(50 * 60));
        assert_eq!(kw.ttl, Duration::from_secs(3600));
        assert_eq!(kw.max_pings, 2);
        assert_eq!(cfg.provider("grok").unwrap().keepwarm, None);
        let off = text.replacen(
            "kind = \"claude\"\n",
            "kind = \"claude\"\nkeepwarm = \"off\"\n",
            1,
        );
        assert_eq!(
            parse_config_toml(&off)
                .unwrap()
                .provider("claude")
                .unwrap()
                .keepwarm,
            None
        );
        let grok = text.replacen(
            "kind = \"grok\"\n",
            "kind = \"grok\"\nkeepwarm = \"50m\"\n",
            1,
        );
        assert!(parse_config_toml(&grok).is_err());
        let too_long = text.replacen(
            "kind = \"claude\"\n",
            "kind = \"claude\"\nkeepwarm = \"2h\"\n",
            1,
        );
        assert!(parse_config_toml(&too_long).is_err());
    }

    #[test]
    fn example_config_parses() {
        let text = std::fs::read_to_string("config/example.toml").unwrap();
        let cfg = parse_config_toml(&text).unwrap();
        let names: Vec<_> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["claude", "grok", "cursor", "codex"]);
        let joined = text.to_ascii_lowercase();
        for banned in ["acme", "com.rimas", "/opt/homebrew", "for:legacy"] {
            assert!(
                !joined.contains(banned),
                "example must stay neutral, found {banned}"
            );
        }
        let grok = cfg.provider("grok").unwrap();
        assert!(!grok.args.iter().any(|a| a == "-p"));
        assert_eq!(grok.prompt_file_prefix, "--prompt-file=");
        assert_eq!(grok.prompt_mode, "file");
        assert_eq!(grok.session_id_flag, "--session-id");
        assert_eq!(grok.resume_flag, "--resume");
        assert_eq!(grok.reported_usage, "grok_billing");
        assert!(cfg.cache.worktree_pool);
        assert_eq!(cfg.cache.headline_min_input, 40_000);
        let claude = cfg.provider("claude").unwrap();
        assert_eq!(claude.permission_mode, "bypassPermissions");
        assert_eq!(claude.permission_mode_flag, "--permission-mode");
        assert_eq!(claude.cache_window, Duration::from_secs(5 * 60));
        assert_eq!(claude.keepwarm, None, "keep-warm is off by default");
        assert_eq!(claude.system_prompt_flag, "--append-system-prompt-file");
        assert_eq!(grok.system_prompt_flag, "--rules");
        assert_eq!(grok.cache_window, Duration::from_secs(60 * 60));
        assert_eq!(claude.reported_usage, "claude_stream");
        assert_eq!(claude.prompt_mode, "stdin");
        assert!(
            cfg.state_db
                .to_string_lossy()
                .ends_with(".local/share/atr/state.db")
                || cfg.state_db.exists()
                || cfg
                    .state_db
                    .to_string_lossy()
                    .ends_with(".config/atr/state.db"),
            "example must keep the data-dir default (or migrate), got {}",
            cfg.state_db.display()
        );
        let codex = cfg.provider("codex").unwrap();
        assert!(codex
            .config_overrides
            .iter()
            .any(|c| c.contains("model_provider")));
        assert!(codex.model.is_empty(), "codex model is optional");
        assert!(cfg.handoff.max_bytes >= 256);
        assert!(!cfg.shadow.enabled);
        assert_eq!(cfg.github.label, DEFAULT_GITHUB_LABEL);
        assert!(cfg.shadow.labels.is_empty());
        assert!(
            cfg.worktree_root.to_string_lossy().ends_with("atr-work"),
            "{}",
            cfg.worktree_root.display()
        );
        assert!(cfg.shadow.repo_path.as_os_str().is_empty());
        assert_eq!(cfg.task_key_prefix, "task");
        assert_eq!(cfg.worktree_branch_prefix, "atr");
        assert_eq!(cfg.update.github_repo, "rimusz/agent-task-runner");
        assert_eq!(cfg.shadow.verify_mode, ShadowVerifyMode::Record);
        assert_eq!(cfg.provider("cursor").unwrap().reported_usage, "none");
        assert_eq!(cfg.log.keep, 5);
        assert!(
            cfg.log
                .path
                .to_string_lossy()
                .ends_with(".local/share/atr/atr.log"),
            "{}",
            cfg.log.path.display()
        );
        assert!(!cfg.gc.session_files);
        assert!(cfg.mcp.enabled);
        assert_eq!(cfg.mcp.token_env, "ATR_MCP_TOKEN");
        assert!(text.contains("name = \"spark\""));
        assert!(text.contains("kind = \"codex\""));
        assert!(text.contains("kind = \"opencode\""));
        assert!(text.contains("preset = \"spark\""));
        let kimi = crate::presets::builtin("kimi").unwrap();
        assert_eq!(kimi.kind, "opencode");
        assert_eq!(kimi.model, "moonshotai/kimi-k2.6");
        assert!(crate::presets::builtin("ollama").is_some());
        assert_eq!(crate::presets::builtin("spark").unwrap().kind, "opencode");
        for p in &cfg.presets {
            assert!(
                p.cli.is_empty() || !p.cli.to_ascii_lowercase().contains("key"),
                "preset must not store keys"
            );
        }
    }

    #[test]
    fn provider_preset_fills_default_model() {
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp"
[[provider]]
name = "kimi"
kind = "opencode"
preset = "kimi"
"#,
        )
        .unwrap();
        let k = cfg.provider("kimi").unwrap();
        assert_eq!(k.preset, "kimi");
        assert_eq!(k.model, "moonshotai/kimi-k2.6");
        assert_eq!(k.kind, "opencode");
        assert_eq!(k.reported_usage, "none");
    }

    #[test]
    fn preset_rejects_api_key_field() {
        let err = parse_config_toml(
            r#"
repo_path = "/tmp"
[[preset]]
name = "kimi"
kind = "opencode"
model = "moonshotai/kimi-k2.6"
api_key = "secret"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("api_key"), "{err}");
    }

    #[test]
    fn unknown_config_key_is_ignored_with_nearest_hint() {
        let cfg = parse_config_toml(
            r#"
listen = "127.0.0.1:0"
repo_path = "/tmp/repo"
worktree_root = "/tmp/wt"
system_prompt_file = "/tmp/p.md"
repoo_path = "/oops"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert_eq!(cfg.repo_path, std::path::PathBuf::from("/tmp/repo"));
        assert_eq!(
            cfg.unknown_keys,
            vec![UnknownKey {
                path: "repoo_path".into(),
                nearest: Some("repo_path".into()),
            }]
        );
        assert!(cfg.unknown_keys[0].to_string().contains("repo_path"));
    }

    #[test]
    fn newer_sections_and_nested_keys_do_not_break_older_binaries() {
        // A config written for a newer atr (new tables, new keys inside known
        // tables and inside [[provider]]) must still load.
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[future_table]
enabled = true
arms = ["grok", "claude"]
[future_table.variants]
minimal = "Prefer the smallest change."
[another_future]
max_entries = 20
[telegram]
brand_new_knob = 3
[[provider]]
name = "claude"
kind = "claude"
future_flag = true
[[repo]]
name = "app"
path = "/tmp/app"
github = "o/app"
future_knob = true
"#,
        )
        .unwrap();
        assert_eq!(cfg.providers.len(), 1);
        let paths: Vec<&str> = cfg.unknown_keys.iter().map(|k| k.path.as_str()).collect();
        assert!(paths.contains(&"future_table"), "{paths:?}");
        assert!(paths.contains(&"another_future"), "{paths:?}");
        assert!(paths.contains(&"telegram.brand_new_knob"), "{paths:?}");
        assert!(paths.contains(&"provider.0.future_flag"), "{paths:?}");
        assert!(paths.contains(&"repo.0.future_knob"), "{paths:?}");
        assert_eq!(
            unknown_keys("repo_path = \"/x\"\n"),
            Vec::<UnknownKey>::new()
        );
    }

    #[test]
    fn unknown_secret_looking_key_is_still_an_error() {
        for key in [
            "api_key",
            "openai_api_key",
            "token",
            "bot_token",
            "password",
        ] {
            let err = parse_config_toml(&format!(
                "repo_path = \"/tmp\"\n[telegram]\n{key} = \"x\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(err.contains(key) && err.contains("secret"), "{key}: {err}");
        }
    }

    #[test]
    fn telegram_events_rejects_unknown_names() {
        let err = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[telegram]
events = ["failed", "nope"]
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown telegram.events"), "{err}");
        assert!(err.contains("nope"), "{err}");

        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[telegram]
events = ["failed", "needs_attention", "stalled", "failed"]
allowed_user_ids = [7]
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.telegram.events,
            vec!["failed", "needs_attention", "stalled"]
        );
        assert_eq!(cfg.telegram.allowed_user_ids, vec![7]);
    }

    #[test]
    fn tincan_section_parses_and_fills_default_events() {
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[notify.tincan]
enabled = true
default_agent = "Nixer"
[labels.proof]
notify_agent = "Proofy"
run_timeout = "3h"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(cfg.notify.tincan.enabled);
        assert_eq!(cfg.notify.tincan.bin, "tincan");
        assert_eq!(cfg.notify.tincan.default_agent, "nixer");
        assert_eq!(
            cfg.notify.tincan.events,
            crate::notify::default_tincan_event_names()
        );
        assert_eq!(cfg.notify.tincan.timeout, Duration::from_secs(10));
        assert!(!cfg.notify.tincan.urgent);
        assert_eq!(
            cfg.label_policy("proof").notify_agent.as_deref(),
            Some("proofy")
        );
    }

    #[test]
    fn tincan_events_reject_unknown_names() {
        let err = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[notify.tincan]
events = ["failed", "nope"]
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("unknown notify.tincan.events"), "{err}");
        assert!(err.contains("nope"), "{err}");
    }

    #[test]
    fn tincan_rejects_multi_agent_and_zero_timeout() {
        let agent = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[notify.tincan]
default_agent = "nixer,other"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(agent.contains("single agent name"), "{agent}");
        let label = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[labels.proof]
notify_agent = "-nixer"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(label.contains("labels.proof.notify_agent"), "{label}");
        let timeout = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[notify.tincan]
timeout = "0s"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(timeout.contains("at least 100ms"), "{timeout}");
    }

    #[test]
    fn known_field_names_cover_nested_tables() {
        let known = known_field_names();
        for k in [
            "repo_path",
            "token_env",
            "max_parallel",
            "allowed_chat_ids",
            "allowed_user_ids",
            "events",
            "label",
            "backoff",
            "min_memory_mb",
            "resume",
            "timezone",
            "default_agent",
            "notify_agent",
            "urgent",
        ] {
            assert!(known.iter().any(|f| f == k), "{k} missing");
        }
    }

    #[test]
    fn ui_timezone_overrides_display_timezone() {
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp"
display_timezone = "UTC"
[ui]
timezone = "Asia/Dubai"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert_eq!(cfg.display_timezone.label, "Asia/Dubai");
        assert!(cfg.timezone_error.is_none());
    }

    #[test]
    fn invalid_timezone_loads_with_error_for_doctor() {
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp"
[ui]
timezone = "Not/AZone"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(cfg.timezone_error.is_some(), "{:?}", cfg.timezone_error);
        assert!(
            cfg.timezone_error.as_deref().unwrap().contains("Not/AZone"),
            "{:?}",
            cfg.timezone_error
        );
    }

    #[test]
    fn retry_and_host_defaults() {
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(cfg.retry.enabled);
        assert_eq!(cfg.retry.max_attempts, 4);
        assert_eq!(cfg.retry.backoff_raw, ["1m", "2m", "4m", "8m"]);
        assert!(cfg.restart.resume);
        assert!(cfg.host.enabled);
        assert!((cfg.host.max_load - 0.85).abs() < f64::EPSILON);
        assert_eq!(cfg.host.min_memory_mb, 512);
        assert_eq!(cfg.host.settle, Duration::from_secs(30));
        assert!(cfg.selfheal.enabled);
        assert!(cfg.selfheal.reap);
        assert!(cfg.selfheal.settle);
        assert!(cfg.selfheal.cleanup);
        assert!(cfg.selfheal.check);
        assert_eq!(cfg.selfheal.interval, Duration::from_secs(30));
        assert_eq!(cfg.selfheal.check_interval, Duration::from_secs(5 * 60));
        assert_eq!(cfg.selfheal.stuck_timeout, Duration::from_secs(10 * 60));
        assert_eq!(cfg.selfheal.artifact_age, Duration::from_secs(14 * 86400));
        assert_eq!(cfg.selfheal.slot_grace, Duration::from_secs(2 * 60));
        assert_eq!(cfg.selfheal.disk_min_mb, 512);
        assert_eq!(cfg.selfheal.lock_files, ["~/.local/state/m1-runner.lock"]);
        assert_eq!(cfg.selfheal.summary_names, ["summary.md"]);
    }

    #[test]
    fn short_provider_block_fills_kind_defaults() {
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "spark"
kind = "codex"
"#,
        )
        .unwrap();
        let c = cfg.provider("claude").unwrap();
        assert_eq!(c.reported_usage, "claude_stream");
        assert_eq!(c.permission_mode, "bypassPermissions");
        assert!(c.args.iter().any(|a| a == "-p"));
        let g = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[[provider]]
name = "gemini"
kind = "gemini"
"#,
        )
        .unwrap();
        let gem = g.provider("gemini").unwrap();
        assert!(gem.permission_mode.is_empty());
        assert_eq!(gem.resume_flag, "--resume");
        assert_eq!(gem.prompt_mode, "stdin");
        assert!(gem
            .args
            .windows(2)
            .any(|w| w == ["--output-format", "stream-json"]));
        assert!(gem.args.iter().any(|a| a == "--skip-trust"));
        assert!(gem
            .args
            .windows(2)
            .any(|w| w == ["--approval-mode", "yolo"]));
        assert!(!gem
            .args
            .iter()
            .any(|a| a == "-p" || a == "--yolo" || a == "-y"));
        let s = cfg.provider("spark").unwrap();
        assert_eq!(s.kind, "codex");
        assert!(s
            .config_overrides
            .iter()
            .any(|o| o.contains("model_provider")));
    }

    #[test]
    fn mini_shaped_verbose_config_still_parses() {
        let cfg = parse_config_toml(
            r#"
listen = "127.0.0.1:7420"
state_db = "~/.local/share/atr/state.db"
worktree_root = "~/atr-work"
repo_path = "~/src/acme"
worktree_branch_prefix = "otto"
task_key_prefix = "acme"
system_prompt_file = "~/.config/atr/system-prompt.md"
[github]
enabled = true
repo = "owner/acme"
label = "for:legacy"
[[provider]]
name = "claude"
kind = "claude"
enabled = true
cli = "/opt/homebrew/bin/claude"
expected_version = "2.1.287"
model = "opus"
heartbeat_timeout = "10m"
[provider.health]
heartbeat_timeout = "10m"
stall_resumes = 1
"#,
        )
        .unwrap();
        assert_eq!(cfg.task_key_prefix, "acme");
        assert_eq!(cfg.worktree_branch_prefix, "otto");
        assert_eq!(cfg.github.label, "for:legacy");
        assert!(
            cfg.repos.is_empty(),
            "Mini shorthand must not invent [[repo]]"
        );
        let watch = cfg.effective_repos();
        assert_eq!(watch.len(), 1);
        assert!(watch[0].shorthand);
        assert_eq!(watch[0].name, "acme");
        assert_eq!(watch[0].github, "owner/acme");
        assert_eq!(cfg.issue_task_key(&watch[0], 123), "acme-123");
        let omitted = parse_config_toml(
            r#"
listen = "127.0.0.1:7420"
repo_path = "~/src/acme"
system_prompt_file = "~/.config/atr/system-prompt.md"
[github]
enabled = true
repo = "owner/acme"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert_eq!(omitted.github.label, DEFAULT_GITHUB_LABEL);
        let c = cfg.provider("claude").unwrap();
        assert_eq!(c.model, "opus");
        assert_eq!(c.cli, PathBuf::from("/opt/homebrew/bin/claude"));
        assert_eq!(c.health.stall_resumes, 1);
    }

    #[test]
    fn missing_config_tells_you_to_run_init() {
        let err = load_config(Path::new("/no/such/atr-config.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("run atr init"), "{err}");
    }

    #[test]
    fn serve_names_empty_required_settings() {
        let cfg = parse_config_toml(
            r#"
repo_path = ""
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        cfg.validate_for_serve()
            .expect("github off: empty repo_path is allowed");
        let gh = parse_config_toml(
            r#"
repo_path = ""
[github]
enabled = true
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        let err = gh.validate_for_serve().unwrap_err().to_string();
        assert!(err.contains("repo_path"), "{err}");
    }

    #[test]
    fn source_table_overrides_and_defaults() {
        let none = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(none.sources.is_empty());
        assert!(!none.intake_allows(crate::task::SourceKind::Github));
        assert!(none.intake_allows(crate::task::SourceKind::Mcp));
        assert!(none.intake_allows(crate::task::SourceKind::Cli));
        assert!(!none.intake_allows(crate::task::SourceKind::Inbox));
        let with = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[[source]]
kind = "inbox"
dir = "/tmp/atr-inbox"
[[source]]
kind = "github"
enabled = false
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(with.intake_allows(crate::task::SourceKind::Inbox));
        assert!(!with.intake_allows(crate::task::SourceKind::Github));
        assert!(with.intake_allows(crate::task::SourceKind::Mcp));
        assert_eq!(with.inbox_sources()[0].dir, PathBuf::from("/tmp/atr-inbox"));
    }

    #[test]
    fn telegram_chat_id_comes_only_from_allowed_chat_ids() {
        std::env::set_var("ATR_TELEGRAM_CHAT_ID", "99");
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[telegram]
enabled = false
allowed_chat_ids = []
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(
            cfg.telegram.allowed_chat_ids.is_empty(),
            "ATR_TELEGRAM_CHAT_ID must not fill allowed_chat_ids"
        );
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[telegram]
enabled = true
allowed_chat_ids = [42]
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert_eq!(cfg.telegram.allowed_chat_ids, vec![42]);
        assert!(cfg.telegram.allowed_user_ids.is_empty());
        assert!(cfg.telegram.events.is_empty());
        assert!(!cfg.telegram.assistant.enabled);
        assert!(cfg.telegram.assistant.provider.is_empty());
        assert_eq!(cfg.telegram.assistant.timeout, Duration::from_secs(600));
        assert_eq!(cfg.telegram.host_dir, "~/atr-ops");
        assert!(!cfg.telegram.deny.wrapper);
        assert!(cfg.telegram.deny.rules.is_empty());

        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[telegram]
enabled = true
allowed_chat_ids = [42]
[telegram.assistant]
enabled = true
provider = "claude"
timeout = "2m"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(cfg.telegram.assistant.enabled);
        assert_eq!(cfg.telegram.assistant.provider, "claude");
        assert_eq!(cfg.telegram.assistant.timeout, Duration::from_secs(120));
        assert!(cfg.telegram.assistant.providers.is_empty());
        assert!(cfg.dashboard.enabled);
        assert_eq!(cfg.dashboard.bind, "127.0.0.1");

        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[dashboard]
enabled = false
bind = "100.64.0.10"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(!cfg.dashboard.enabled);
        assert_eq!(cfg.dashboard.bind, "100.64.0.10");
    }

    #[test]
    fn telegram_host_dir_wins_over_deprecated_mini_dir() {
        let alias = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[telegram]
mini_dir = "~/old-ops"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert_eq!(alias.telegram.host_dir, "~/old-ops");

        let both = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[telegram]
host_dir = "~/atr-ops"
mini_dir = "~/old-ops"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert_eq!(both.telegram.host_dir, "~/atr-ops");

        let host = parse_config_toml(
            r#"
repo_path = "/tmp/repo"
[telegram]
host_dir = "/tmp/ops"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert_eq!(host.telegram.host_dir, "/tmp/ops");
    }

    #[test]
    fn default_paths_use_dot_config_on_every_os() {
        let dir = default_atr_dir();
        let dir_s = dir.to_string_lossy();
        assert!(
            dir_s.ends_with(".config/atr") || dir_s.ends_with(".config/atr/"),
            "{dir_s}"
        );
        assert!(
            !dir_s.contains("Application Support"),
            "must not use macOS Application Support: {dir_s}"
        );
        let db = default_state_db_path();
        assert!(
            db.to_string_lossy().ends_with(".local/share/atr/state.db"),
            "{}",
            db.display()
        );
    }

    #[test]
    fn resolve_state_db_reuses_legacy_when_default_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let default_new = tmp.path().join("share").join("state.db");
        let legacy = tmp.path().join("config").join("state.db");
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&legacy, "legacy-db").unwrap();

        let resolved =
            resolve_state_db_paths(default_new.clone(), legacy.clone(), default_new.clone());
        assert_eq!(resolved, legacy, "must not open a fresh default database");

        let custom = tmp.path().join("custom").join("state.db");
        let resolved = resolve_state_db_paths(custom.clone(), legacy.clone(), default_new.clone());
        assert_eq!(
            resolved, custom,
            "a non-default path that does not exist yet is created, not redirected"
        );

        std::fs::create_dir_all(default_new.parent().unwrap()).unwrap();
        std::fs::write(&default_new, "new-db").unwrap();
        let resolved = resolve_state_db_paths(default_new.clone(), legacy, default_new.clone());
        assert_eq!(resolved, default_new, "existing configured path wins");
    }

    #[test]
    fn explicit_repos_win_over_shorthand() {
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp/old"
task_key_prefix = "old"
[github]
enabled = true
repo = "owner/old"
label = "for:atr"
[[repo]]
name = "demo-1"
path = "/tmp/demo-1"
github = "owner/demo-1"
[[repo]]
name = "demo-2"
path = "/tmp/demo-2"
github = "owner/demo-2"
label = "for:team"
enabled = false
max_parallel = 1
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert_eq!(cfg.repos.len(), 2);
        let watch = cfg.effective_repos();
        assert_eq!(watch.len(), 2);
        assert!(!watch[0].shorthand);
        assert_eq!(watch[0].name, "demo-1");
        assert_eq!(watch[0].label, DEFAULT_GITHUB_LABEL);
        assert_eq!(cfg.issue_task_key(&watch[0], 9), "demo-1-9");
        assert!(!watch[1].enabled);
        assert_eq!(watch[1].label, "for:team");
        assert_eq!(watch[1].max_parallel, 1);
        assert_eq!(cfg.enabled_watch_repos().len(), 1);
        assert!(cfg.missing_required().is_empty());
        assert_eq!(
            cfg.resolve_repo_filter("demo-1").map(|r| r.name),
            Some("demo-1".into())
        );
        assert_eq!(
            cfg.resolve_repo_filter("owner/demo-2").map(|r| r.name),
            Some("demo-2".into())
        );
    }

    #[test]
    fn serve_allows_empty_repo_path_when_repos_present() {
        let cfg = parse_config_toml(
            r#"
repo_path = ""
[github]
enabled = true
[[repo]]
name = "demo-1"
path = "/tmp/demo-1"
github = "owner/demo-1"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(
            cfg.missing_required().is_empty(),
            "{:?}",
            cfg.missing_required()
        );
        cfg.validate_for_serve().unwrap();
    }

    #[test]
    fn driver_defaults_to_grok_then_first_enabled() {
        let grok_first = parse_config_toml(
            r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
"#,
        )
        .unwrap();
        assert_eq!(grok_first.driver_name().as_deref(), Some("grok"));
        assert_eq!(grok_first.planner.mode, PlannerMode::Auto);
        assert!(!grok_first.review.enabled);

        let named = parse_config_toml(
            r#"
repo_path = "/tmp"
driver = "claude"
planner = "always"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
"#,
        )
        .unwrap();
        assert_eq!(named.driver_name().as_deref(), Some("claude"));
        assert_eq!(named.planner.mode, PlannerMode::Always);

        let no_grok = parse_config_toml(
            r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
enabled = true
[[provider]]
name = "grok"
kind = "grok"
enabled = false
"#,
        )
        .unwrap();
        assert_eq!(no_grok.driver_name().as_deref(), Some("claude"));
    }

    #[test]
    fn mcp_defaults_without_table() {
        let cfg = parse_config_toml(
            r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap();
        assert!(cfg.mcp.enabled);
        assert_eq!(cfg.mcp.token_env, "ATR_MCP_TOKEN");
        assert!(cfg
            .mcp
            .token_file
            .to_string_lossy()
            .ends_with(".config/atr/mcp.token"));
    }

    #[test]
    fn parse_github_slug_accepts_urls() {
        assert_eq!(parse_github_slug("owner/name").unwrap(), "owner/name");
        assert_eq!(
            parse_github_slug("https://github.com/owner/name.git").unwrap(),
            "owner/name"
        );
        assert_eq!(
            parse_github_slug("git@github.com:owner/name.git").unwrap(),
            "owner/name"
        );
        assert!(parse_github_slug("not-a-slug").is_err());
    }
}

#[cfg(test)]
mod assistant_providers_tests {
    use super::*;

    const PROVIDERS: &str = r#"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
[[provider]]
name = "codex"
kind = "codex"
"#;

    #[test]
    fn assistant_providers_parse_dedupe_and_display() {
        let cfg = parse_config_toml(&format!(
            "[telegram.assistant]\nenabled = true\nprovider = \"claude\"\nproviders = [\"grok\", \" codex \", \"grok\", \"claude\"]\n{PROVIDERS}"
        ))
        .unwrap();
        let ast = &cfg.telegram.assistant;
        assert_eq!(ast.providers, vec!["grok", "codex", "claude"]);
        assert!(ast.both_set());
        assert_eq!(ast.display(), "grok > codex > claude");
        let cfg = parse_config_toml(PROVIDERS).unwrap();
        assert!(cfg.telegram.assistant.providers.is_empty());
        assert_eq!(cfg.telegram.assistant.display(), "first available");
    }

    #[test]
    fn assistant_providers_must_name_configured_providers() {
        let err = parse_config_toml(&format!(
            "[telegram.assistant]\nproviders = [\"grok\", \"kimi\"]\n{PROVIDERS}"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("\"kimi\" is not a [[provider]]"), "{err}");
        assert!(err.contains("claude, grok, codex"), "{err}");
    }
}

#[cfg(test)]
mod tui_providers_tests {
    use super::*;

    const PROVIDERS: &str = r#"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
"#;

    #[test]
    fn tui_providers_parse_dedupe_and_display() {
        let cfg = parse_config_toml(&format!(
            "[tui]\nproviders = [\"grok\", \" claude \", \"grok\"]\n{PROVIDERS}"
        ))
        .unwrap();
        assert_eq!(cfg.tui.providers, vec!["grok", "claude"]);
        assert_eq!(cfg.tui.display(), "grok > claude");
        let cfg = parse_config_toml(PROVIDERS).unwrap();
        assert!(cfg.tui.providers.is_empty());
        assert_eq!(cfg.tui.display(), "first available");
    }

    #[test]
    fn tui_providers_must_name_configured_providers() {
        let err = parse_config_toml(&format!("[tui]\nproviders = [\"kimi\"]\n{PROVIDERS}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"kimi\" is not a [[provider]]"), "{err}");
    }

    #[test]
    fn parse_labels_trims_drops_empties_and_dedupes() {
        assert_eq!(
            parse_labels("for:atr, for:agnt"),
            vec!["for:atr", "for:agnt"]
        );
        assert_eq!(
            parse_labels(" for:atr ,, for:agnt ,FOR:ATR,"),
            vec!["for:atr", "for:agnt"]
        );
        assert_eq!(parse_labels("for:atr"), vec!["for:atr"]);
        assert!(parse_labels(" , ").is_empty());
        assert!(parse_labels("").is_empty());
    }

    fn label_cfg(section: &str) -> Config {
        let text = format!(
            "repo_path = \"/tmp/r\"\ntask_key_prefix = \"demo\"\n{section}\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n"
        );
        Config::from_raw(toml::from_str::<RawConfig>(&text).unwrap()).unwrap()
    }

    #[test]
    fn repo_label_takes_a_list_and_empty_still_defaults() {
        let list = "[[repo]]\nname = \"a\"\npath = \"/tmp/a\"\ngithub = \"o/a\"\nlabel = \"for:atr, for:agnt,,\"\n";
        let cfg = label_cfg(list);
        assert_eq!(cfg.repos[0].labels(), vec!["for:atr", "for:agnt"]);
        assert_eq!(cfg.repos[0].label, "for:atr,for:agnt");
        let blank =
            "[[repo]]\nname = \"a\"\npath = \"/tmp/a\"\ngithub = \"o/a\"\nlabel = \" , \"\n";
        assert_eq!(
            label_cfg(blank).repos[0].labels(),
            vec![DEFAULT_GITHUB_LABEL]
        );
    }

    #[test]
    fn github_label_shorthand_takes_a_list_and_empty_stays_off() {
        let cfg = label_cfg("[github]\nrepo = \"o/a\"\nlabel = \"for:atr, for:agnt\"\n");
        assert_eq!(cfg.shorthand_repo().labels(), vec!["for:atr", "for:agnt"]);
        let off = label_cfg("[github]\nrepo = \"o/a\"\nlabel = \"\"\n");
        assert!(off.shorthand_repo().labels().is_empty());
        assert!(off.shorthand_repo().label.is_empty());
    }

    const LABEL_REPO: &str = "[[repo]]\nname = \"a\"\npath = \"/tmp/a\"\ngithub = \"o/a\"\n";

    #[test]
    fn repo_without_a_label_inherits_the_github_label() {
        let absent = format!("[github]\nlabel = \"for:atr, for:agnt\"\n{LABEL_REPO}");
        assert_eq!(
            label_cfg(&absent).repos[0].labels(),
            vec!["for:atr", "for:agnt"]
        );
        let empty = format!("[github]\nlabel = \"for:atr,for:agnt\"\n{LABEL_REPO}label = \" \"\n");
        assert_eq!(
            label_cfg(&empty).repos[0].labels(),
            vec!["for:atr", "for:agnt"]
        );
    }

    #[test]
    fn repo_with_its_own_label_keeps_it() {
        let own =
            format!("[github]\nlabel = \"for:atr,for:agnt\"\n{LABEL_REPO}label = \"for:team\"\n");
        assert_eq!(label_cfg(&own).repos[0].labels(), vec!["for:team"]);
    }

    #[test]
    fn repo_label_defaults_when_both_are_empty() {
        let explicit = format!("[github]\nlabel = \"\"\n{LABEL_REPO}");
        assert_eq!(
            label_cfg(&explicit).repos[0].labels(),
            vec![DEFAULT_GITHUB_LABEL]
        );
        assert_eq!(
            label_cfg(LABEL_REPO).repos[0].labels(),
            vec![DEFAULT_GITHUB_LABEL]
        );
    }

    fn cap_cfg(extra: &str) -> Config {
        parse_config_toml(&format!(
            r#"
repo_path = "/tmp"
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
run_timeout = "90m"
[provider.health]
stall_resumes = 1
"#
        ))
        .unwrap()
    }

    fn cap_task(labels: &str, hint: &str) -> crate::db::Task {
        crate::db::Task {
            labels: labels.into(),
            provider_hint: hint.into(),
            ..Default::default()
        }
    }

    #[test]
    fn cap_policy_precedence_is_task_then_label_then_provider() {
        let cfg = cap_cfg(
            r#"
overflow_on_cap = false
[labels.proof]
run_timeout = "3h"
stall_resumes = 4
overflow_on_cap = true
[labels.other]
run_timeout = "10m"
"#,
        );
        let claude = cfg.provider("claude").unwrap();
        let from_label = cfg.cap_policy(&cap_task("proof", "claude"), claude);
        assert_eq!(from_label.run_timeout, Duration::from_secs(3 * 3600));
        assert_eq!(from_label.stall_resumes, 4);
        assert!(from_label.overflow_on_cap);

        let mut task = cap_task("proof", "claude");
        task.run_timeout = "2h".into();
        task.stall_resumes = Some(2);
        task.overflow_on_cap = Some(false);
        let from_task = cfg.cap_policy(&task, claude);
        assert_eq!(from_task.run_timeout, Duration::from_secs(2 * 3600));
        assert_eq!(from_task.stall_resumes, 2);
        assert!(!from_task.overflow_on_cap);

        let unlabelled = cfg.cap_policy(&cap_task("", "claude"), claude);
        assert_eq!(unlabelled.run_timeout, Duration::from_secs(90 * 60));
        assert_eq!(unlabelled.stall_resumes, 1);
        assert!(
            !unlabelled.overflow_on_cap,
            "global overflow_on_cap = false"
        );
    }

    #[test]
    fn cap_overflow_defaults_off_for_pinned_provider() {
        let cfg = cap_cfg("");
        let claude = cfg.provider("claude").unwrap();
        let pinned = cfg.cap_policy(&cap_task("", "claude"), claude);
        assert!(
            !pinned.overflow_on_cap,
            "explicit provider pin must not overflow on cap"
        );
        let free = cfg.cap_policy(&cap_task("", ""), claude);
        assert!(
            free.overflow_on_cap,
            "unpinned tasks keep overflow on cap by default"
        );
    }

    #[test]
    fn label_policy_is_case_insensitive_and_first_match_wins() {
        let cfg = cap_cfg(
            r#"
[labels.Proof]
run_timeout = "3h"
stall_resumes = 4
[labels.later]
run_timeout = "10m"
stall_resumes = 9
"#,
        );
        let p = cfg.label_policy("for:atr,PROOF,later");
        assert_eq!(p.run_timeout, Some(Duration::from_secs(3 * 3600)));
        assert_eq!(p.stall_resumes, Some(4));
    }
}

#[cfg(test)]
mod label_class_tests {
    use super::*;

    const PROVIDERS: &str = r#"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
[[provider]]
name = "agy"
kind = "agy"
[[provider]]
name = "spark"
kind = "opencode"
"#;

    fn parse(extra: &str) -> Result<Config> {
        parse_config_toml(&format!("{extra}\n{PROVIDERS}"))
    }

    #[test]
    fn quoted_colon_keys_parse_dedupe_and_default() {
        let cfg = parse(
            r#"
[labels."atr:test"]
providers = ["claude", " grok ", "claude", "", "agy", "spark"]
priority = 0
[labels."atr:code"]
providers = ["claude", "agy", "grok", "spark"]
strict = true
priority = 10
[labels.proof]
run_timeout = "3h"
"#,
        )
        .unwrap();
        let test = cfg.labels.get("atr:test").unwrap();
        assert_eq!(
            test.providers.clone().unwrap(),
            ["claude", "grok", "agy", "spark"]
                .map(str::to_string)
                .to_vec()
        );
        assert_eq!(test.strict, None);
        assert_eq!(test.priority, Some(0));
        let code = cfg.labels.get("atr:code").unwrap();
        assert_eq!(code.strict, Some(true));
        assert_eq!(code.priority, Some(10));
        let proof = cfg.labels.get("proof").unwrap();
        assert!(proof.providers.is_none());
        assert_eq!(proof.strict, None);
        assert_eq!(proof.priority, None);
        let lists = cfg.class_lists();
        assert_eq!(
            lists[0].line(),
            "class atr:code (strict): claude > agy > grok > spark"
        );
        assert_eq!(
            lists[1].line(),
            "class atr:test: claude > grok > agy > spark"
        );
        let merged = cfg.label_policy("ATR:TEST");
        assert_eq!(merged.providers_from.as_deref(), Some("atr:test"));
        assert!(!merged.is_strict_list());
        assert_eq!(merged.priority_or_zero(), 0);
        let bare = cfg.label_policy("proof");
        assert!(bare.providers.is_none());
        assert_eq!(bare.priority_or_zero(), 0);
    }

    #[test]
    fn first_label_fills_each_unset_class_field() {
        let cfg = parse(
            r#"
[labels."atr:code"]
providers = ["claude", "agy"]
priority = 10
[labels."atr:test"]
providers = ["grok"]
strict = true
priority = 0
"#,
        )
        .unwrap();
        let both = cfg.label_policy("atr:code,atr:test");
        assert_eq!(
            both.providers.clone().unwrap(),
            ["claude", "agy"].map(str::to_string).to_vec()
        );
        assert_eq!(both.providers_from.as_deref(), Some("atr:code"));
        assert_eq!(
            both.strict,
            Some(true),
            "strict was unset on the first label"
        );
        assert!(both.is_strict_list());
        assert_eq!(both.priority, Some(10));
        // strict on the first label is false when set, and blocks the later true.
        let cfg = parse(
            r#"
[labels."atr:code"]
providers = ["claude"]
strict = false
[labels."atr:test"]
providers = ["grok"]
strict = true
"#,
        )
        .unwrap();
        let p = cfg.label_policy("atr:code,atr:test");
        assert_eq!(p.strict, Some(false));
        assert!(!p.is_strict_list());
    }

    #[test]
    fn unknown_provider_and_strict_without_a_list_are_load_errors() {
        let err = parse("[labels.\"atr:test\"]\nproviders = [\"claude\", \"kimi\"]\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"kimi\" is not a [[provider]]"), "{err}");
        assert!(err.contains("[labels.atr:test]"), "{err}");
        let err = parse("[labels.\"atr:code\"]\nstrict = true\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("strict = true needs a non-empty providers list"),
            "{err}"
        );
    }
}
