use super::defaults::{
    default_bot_max_hops, default_bot_max_messages, default_emulator_idle_shutdown_minutes,
    default_loop_count_slow, default_loop_minutes, default_simulator_idle_shutdown_minutes,
};
use super::*;

#[derive(Debug, Clone, Deserialize)]
pub struct RawConfig {
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Extra `Host` names accepted when `listen` is loopback. Exact names
    /// only (no `*`). Tailscale Serve keeps the TCP peer on loopback but sets
    /// `Host` to this machine's MagicDNS name; that name is allowed
    /// automatically when it ends in `.ts.net`. Use this list for any other
    /// name a reverse proxy puts in `Host`.
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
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
    pub slack: RawSlack,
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
    pub proof: RawProof,
    #[serde(default)]
    pub scratch: RawScratch,
    #[serde(default)]
    pub lessons: RawLessons,
    #[serde(default)]
    pub swarm_awareness: RawSwarmAwareness,
    #[serde(default)]
    pub log: RawLog,
    #[serde(default)]
    pub gc: RawGc,
    #[serde(default)]
    pub update: RawUpdate,
    /// `[upgrade]`: follow the hub's atr version (#418). Off by default.
    #[serde(default)]
    pub upgrade: RawUpgrade,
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
    /// `[worktree]`: held pool slots (#364).
    #[serde(default)]
    pub worktree: RawWorktree,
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
    /// Periodic self-check sweep: detect stuck work, fix what is safe, alert once.
    #[serde(default)]
    pub selfcheck: RawSelfcheck,
    /// Opt-in hub mode (`docs/HUB.md`). Off unless `enabled = true`.
    #[serde(default)]
    pub hub: crate::hub_config::RawHub,
    /// Worker side of hub mode: push task reports and a heartbeat to the hub
    /// (`docs/HUB.md`). Off unless `hub_url` is set.
    #[serde(default)]
    pub hub_report: crate::hub_report::RawHubReport,
    /// Opt-in per-worker check for macOS prompts waiting on a human and daily
    /// CLI login health (#510). Off by default; only the hub notifies.
    #[serde(default)]
    pub prompt_alert: crate::prompt_alert::RawPromptAlert,
    /// Hub worker list (`[[worker]]`).
    #[serde(rename = "worker", default)]
    pub workers: Vec<crate::hub_config::RawWorker>,
    /// Hub-owned shared class lists and repo list (`docs/hub-and-workers.md`).
    /// Off unless `serve` (hub) or `hub_url` (worker) is set.
    #[serde(default)]
    pub shared_config: crate::shared_config::RawSharedConfig,
    /// When a run hits the wall-clock cap and same-session resumes are
    /// exhausted: `true` always overflow, `false` never overflow. Omit =
    /// overflow only if the task did not pin a provider.
    #[serde(default)]
    pub overflow_on_cap: Option<bool>,
    /// Extra directories (besides the worktree) whose recent file writes count
    /// as heartbeat liveness (e.g. `["~/app-qa"]`).
    #[serde(default)]
    pub liveness_paths: Vec<String>,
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
    /// `atr doctor` warns when a provider's 24h avoidable-miss rate exceeds this.
    #[serde(default = "default_avoidable_miss_warn_rate")]
    pub avoidable_miss_warn_rate: f64,
    /// Untracked paths that are tool caches, not task work: they neither
    /// hold a pool slot nor get saved as leftovers. Unset = built-in list.
    #[serde(default)]
    pub slot_ignore_untracked: Option<Vec<String>>,
}

impl Default for RawCache {
    fn default() -> Self {
        Self {
            worktree_pool: true,
            headline_min_input: default_headline_min_input(),
            avoidable_miss_warn_rate: default_avoidable_miss_warn_rate(),
            slot_ignore_untracked: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawWorktree {
    /// Release a pool slot a finished task (`needs_attention` or idle) holds
    /// with undelivered work once the task has rested this long, saving the
    /// work under `refs/atr/leftover/...` first (#364). `off` or `0s` never
    /// releases one. Absent means `24h`.
    #[serde(default)]
    pub held_slot_release_after: Option<String>,
    /// Release the pool slot of an idle TUI or chat assistant session
    /// (Telegram or Slack) after this long without a turn (same
    /// save-then-release path). Absent or `off` (the default) never releases
    /// a session's slot.
    #[serde(default)]
    pub held_slot_idle_release: Option<String>,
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
    /// Colour theme for `atr tui`: `dark` (default), `light`, or `plain`.
    /// Overridden by a non-empty `NO_COLOR` env var (`plain`).
    #[serde(default)]
    pub theme: String,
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
    /// Hub end-wake agent for this repo; empty = `[hub] notify_agent`.
    #[serde(default)]
    pub notify_agent: String,
    /// Agent that owns this repo's needs-attention tasks (#424); empty = off.
    #[serde(default)]
    pub owner: String,
    /// Per-repo opt-in/opt-out for hub per-PR watch (#511); omitted = `[hub] pr_watch`.
    #[serde(default)]
    pub pr_watch: Option<bool>,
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

/// `[upgrade]` (#418).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawUpgrade {
    /// A worker that reports to a hub upgrades itself to the hub's exact
    /// version when it is idle. Default off.
    #[serde(default)]
    pub follow_hub: bool,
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
    /// Needs-attention classes that stay with the human (#424); empty = none.
    #[serde(default)]
    pub human_classes: Vec<String>,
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
    /// Alert filter: `"all"` (default) or `"failures"` (failed, needs_attention, held, cap-exhausted).
    #[serde(default)]
    pub alerts: String,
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
    /// Stream assistant prose into a `sendMessageDraft` while a turn runs
    /// (Bot API 9.3+, private chats). Default off.
    #[serde(default)]
    pub stream_drafts: bool,
    /// A task started from a chat reports failed / needs_attention and a
    /// check-only result back to that chat or Slack thread (#400). Default off.
    #[serde(default)]
    pub report_back: bool,
    /// `/model` and `/task_model` from the chat (#402). Default off.
    #[serde(default)]
    pub model_commands: bool,
    #[serde(default)]
    pub assistant: RawTelegramAssistant,
    /// Exception-only supervision of tasks by the assistant (#402).
    #[serde(default)]
    pub watch: RawWatch,
    /// The assistant's items list (#402). Absent = off.
    #[serde(default)]
    pub items: RawItems,
    /// Reminders and other automations (#402). Absent = off.
    #[serde(default)]
    pub automations: RawAutomations,
    /// Messages between roster bots (#673). Only with two or more bots.
    #[serde(default)]
    pub bot_messages: RawBotMessages,
    /// The assistant's local skills folder (#402). Absent = off.
    #[serde(default)]
    pub skills: RawSkills,
    /// A periodic read-only suggestions pass by the assistant (#402). Absent = off.
    #[serde(default)]
    pub suggestions: RawSuggestions,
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
    /// `[[telegram.bot]]` (#673): a roster of named assistants. Absent = the
    /// single assistant, exactly as before.
    #[serde(default, rename = "bot")]
    pub bots: Vec<RawAssistantBot>,
}

/// `[[telegram.bot]]` (#673): one named assistant of the roster.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawAssistantBot {
    /// Unique name (`a-z`, `0-9`, `_`, `-`).
    #[serde(default)]
    pub name: String,
    /// Persona file. Empty = `SOUL.md` in `memory_dir`, else the built-in persona.
    #[serde(default)]
    pub persona_file: String,
    /// Memory folder. Empty = `<worktree_root>/_src/assistant-bots/assistant-<name>/memory`.
    #[serde(default)]
    pub memory_dir: String,
    /// Telegram chat ids this bot answers.
    #[serde(default)]
    pub telegram_chats: Vec<i64>,
    /// Slack channel ids, or `channel/thread_ts` for one thread.
    #[serde(default)]
    pub slack_channels: Vec<String>,
    /// Env var with this bot's own Telegram token. Empty = the shared bot.
    #[serde(default)]
    pub token_env: String,
    /// File with this bot's own Telegram token. Empty = none.
    #[serde(default)]
    pub token_file: String,
    /// Assistant provider for this bot. Empty = `[telegram.assistant]`.
    #[serde(default)]
    pub provider: String,
    /// Escalation rules (#676): action class → `allow`, `approve` or `deny`.
    /// Empty = no rules (today's behaviour).
    #[serde(default)]
    pub escalation: std::collections::BTreeMap<String, String>,
    /// Daily budget (#675): chat turns a day. 0 = no limit.
    #[serde(default)]
    pub daily_turns: u64,
    /// Daily budget (#675): input + output tokens a day, where the provider
    /// reports them. 0 = no limit.
    #[serde(default)]
    pub daily_tokens: u64,
    /// Daily budget (#675): tasks started from this bot's chats a day.
    /// 0 = no limit.
    #[serde(default)]
    pub daily_tasks: u64,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawSlackAlerts {
    /// Slack channel ID (e.g. `C01234567`) where atr posts alerts.
    #[serde(default)]
    pub channel: String,
    /// Alert filter: `"all"` (default) or `"failures"`.
    #[serde(default)]
    pub mode: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawSlack {
    #[serde(default)]
    pub enabled: bool,
    /// Env var holding the Slack bot token (`xoxb-...`). Never put the token in config.toml.
    #[serde(default = "default_slack_bot_token_env")]
    pub bot_token_env: String,
    /// Env var holding the Slack app-level token (`xapp-...`) for Socket Mode.
    #[serde(default = "default_slack_app_token_env")]
    pub app_token_env: String,
    /// Slack user IDs (e.g. `["U01234567"]`) allowed to DM atr assistant. Empty serves nobody.
    #[serde(default)]
    pub allowed_user_ids: Vec<String>,
    /// Channel IDs where an @mention opens a thread session (#400). Empty =
    /// no channel: team channels are opt-in, one by one.
    #[serde(default)]
    pub mention_channels: Vec<String>,
    /// A single command word in a DM or mention ("dashboard") runs that
    /// command (#400). Default off: such a word goes to the chat as before.
    #[serde(default)]
    pub word_commands: bool,
    /// Task-lifecycle event names. Empty = all task events (same semantics as `[telegram] events`).
    #[serde(default)]
    pub events: Vec<String>,
    /// Prefix prepended to Slack alert messages.
    #[serde(default = "default_tg_prefix")]
    pub prefix: String,
    /// Local `HH:MM [TZ]` for the daily summary posted to `[slack.alerts] channel`. Empty disables it.
    #[serde(default)]
    pub daily_summary: String,
    /// Override Slack Web API base URL (tests). Empty = `https://slack.com/api`.
    #[serde(default)]
    pub api_base: String,
    #[serde(default)]
    pub alerts: RawSlackAlerts,
}

impl Default for RawSlack {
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
            alerts: RawSlackAlerts::default(),
        }
    }
}

/// `[telegram.suggestions]` (#402): a periodic read-only suggestions pass.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawSuggestions {
    #[serde(default)]
    pub enabled: bool,
    /// How often. Empty = 24h; at least 1h.
    #[serde(default)]
    pub every: String,
    /// What to look at, in plain words. Empty = the whole host.
    #[serde(default)]
    pub focus: String,
    /// Assistant turns per UTC day for suggestions (the token budget). 0 = 2.
    #[serde(default)]
    pub max_turns_per_day: u32,
}

/// `[telegram.skills]` (#402): a folder of markdown how-tos for the assistant.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawSkills {
    #[serde(default)]
    pub enabled: bool,
    /// The folder. Empty = `~/.config/atr/assistant-skills`.
    #[serde(default)]
    pub dir: String,
}

/// `[telegram.automations]` (#402): reminders and other automations.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawAutomations {
    #[serde(default)]
    pub enabled: bool,
    /// How often a "tell me when PR … is green" wait checks the pull request. Empty = 5m.
    #[serde(default)]
    pub pr_check_interval: String,
}

/// `[telegram.bot_messages]` (#673): messages between the roster's bots.
#[derive(Debug, Clone, Deserialize)]
pub struct RawBotMessages {
    /// On by default, but only with two or more `[[telegram.bot]]`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Longest chain of answers in one thread after its first message (1-50).
    #[serde(default = "default_bot_max_hops")]
    pub max_hops: u32,
    /// Most messages in one thread (2-50).
    #[serde(default = "default_bot_max_messages")]
    pub max_messages: u32,
}

impl Default for RawBotMessages {
    fn default() -> Self {
        Self {
            enabled: true,
            max_hops: default_bot_max_hops(),
            max_messages: default_bot_max_messages(),
        }
    }
}

/// `[telegram.items]` (#402): the durable list of what the assistant took on.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawItems {
    #[serde(default)]
    pub enabled: bool,
}

/// `[telegram.watch]` (#402): exception-only task supervision.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawWatch {
    #[serde(default)]
    pub enabled: bool,
    /// A task running (or queued) longer than this is "stuck". Empty = 2h.
    #[serde(default)]
    pub stuck_after: String,
    /// `"23:00-07:00"` in the display time zone: hold messages until it ends.
    #[serde(default)]
    pub quiet_hours: String,
    /// Automatic safe actions. Missing or `[]` = none; `["retry_flake"]`.
    #[serde(default)]
    pub auto_actions: Option<Vec<String>>,
    /// How often open pull requests are checked for ready-to-merge. Empty = 10m.
    #[serde(default)]
    pub pr_check_interval: String,
    /// Assistant turns watch may use per UTC day; past it, plain cards. 0 = 20.
    #[serde(default)]
    pub max_turns_per_day: u32,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawTelegramAssistant {
    #[serde(default)]
    pub enabled: bool,
    /// Empty (and no `providers`) = Grok Build first, then `[[provider]]` order.
    #[serde(default)]
    pub provider: String,
    /// Ordered preference: the first enabled provider that is not busy,
    /// cooling down, rate-limited or at quota. Wins over `provider`.
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default = "default_assistant_timeout")]
    pub timeout: String,
    /// A stored chat session idle longer than this starts fresh with a short
    /// summary of the chat instead of resuming (#400). "0" = never by age.
    #[serde(default = "default_assistant_session_max_idle")]
    pub session_max_idle: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawTelegramDeny {
    /// Empty = built-in defaults (`rm -rf`, force-push, …).
    #[serde(default)]
    pub rules: Vec<String>,
    /// PATH-prepended git/rm/launchctl/sudo shims. Off by default.
    #[serde(default)]
    pub wrapper: bool,
    /// Branches besides `main` and `develop` that `git branch -D` must not
    /// delete (default rules and the git shim).
    #[serde(default)]
    pub protected_branches: Vec<String>,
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
    /// Optional reserved char budget for `MEMORY.md` facts. Unset = split from `max_inject_chars`.
    #[serde(default)]
    pub facts_inject_chars: Option<usize>,
    /// Optional reserved char budget for recent log lines. Unset = split from `max_inject_chars`.
    #[serde(default)]
    pub log_inject_chars: Option<usize>,
    /// Optional reserved char budget for `context_files`. Unset = split from `max_inject_chars`.
    #[serde(default)]
    pub context_inject_chars: Option<usize>,
    /// Optional reserved char budget for `context_digest_files`. Unset = split from `max_inject_chars`.
    #[serde(default)]
    pub context_digest_chars: Option<usize>,
    #[serde(default = "default_memory_log_days")]
    pub log_days: u32,
    /// Extra read-only files (or directories / `*.md` globs) injected after the log. Never written.
    #[serde(default)]
    pub context_files: Vec<String>,
    /// Extra read-only files (or directories / `*.md` globs) injected as a compact digest. Never written.
    #[serde(default)]
    pub context_digest_files: Vec<String>,
}

impl Default for RawTelegramAgentMemory {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: String::new(),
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
    #[serde(default)]
    pub shared_brain: RawSharedBrain,
    /// `[[telegram.agent.owner]]`: one person across Telegram and Slack.
    #[serde(default, rename = "owner")]
    pub owners: Vec<RawOwner>,
}

/// `[[telegram.agent.owner]]` (#400): who the assistant talks to, by
/// Telegram chat id and Slack user id.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawOwner {
    #[serde(default)]
    pub name: String,
    /// Telegram private chat id (= user id). 0 = none.
    #[serde(default)]
    pub telegram: i64,
    /// Slack user id (`U…`). Empty = none.
    #[serde(default)]
    pub slack: String,
}

/// `[telegram.agent.shared_brain]` (#400): a git repo (or local path) of
/// rulings and notes, pulled read-only into the assistant's context.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawSharedBrain {
    /// Git URL or local path. Empty = off.
    #[serde(default)]
    pub source: String,
    /// Empty = `main`.
    #[serde(default)]
    pub branch: String,
    /// Only `*.md` under this folder of the repo. Empty = the repo root.
    #[serde(default)]
    pub subdir: String,
    /// Pull this often (and when a chat session starts). Empty = `30m`.
    #[serde(default)]
    pub interval: String,
    /// Characters of the brain in a turn's context. 0 = `6000`.
    #[serde(default)]
    pub inject_chars: usize,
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
            shared_brain: RawSharedBrain::default(),
            owners: Vec::new(),
        }
    }
}

pub(super) fn parse_telegram_agent(raw: RawTelegramAgent, worktree_root: &Path) -> TelegramAgent {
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
            facts_inject_chars: raw.memory.facts_inject_chars,
            log_inject_chars: raw.memory.log_inject_chars,
            context_inject_chars: raw.memory.context_inject_chars,
            context_digest_chars: raw.memory.context_digest_chars,
            log_days: raw.memory.log_days,
            context_files: raw
                .memory
                .context_files
                .into_iter()
                .map(|p| expand_path(p.trim()))
                .filter(|p| !p.as_os_str().is_empty())
                .collect(),
            context_digest_files: raw
                .memory
                .context_digest_files
                .into_iter()
                .map(|p| expand_path(p.trim()))
                .filter(|p| !p.as_os_str().is_empty())
                .collect(),
        },
        shared_brain: SharedBrain {
            source: raw.shared_brain.source.trim().to_string(),
            branch: match raw.shared_brain.branch.trim() {
                "" => "main".to_string(),
                b => b.to_string(),
            },
            subdir: raw.shared_brain.subdir.trim().trim_matches('/').to_string(),
            interval: parse_duration(raw.shared_brain.interval.trim())
                .unwrap_or(std::time::Duration::from_secs(1800)),
            inject_chars: match raw.shared_brain.inject_chars {
                0 => 6000,
                n => n,
            },
            dir: worktree_root.join("_src").join("assistant-brain"),
        },
        owners: raw
            .owners
            .into_iter()
            .filter(|o| !o.name.trim().is_empty())
            .map(|o| Owner {
                name: o.name.trim().to_string(),
                telegram: o.telegram,
                slack: o.slack.trim().to_string(),
            })
            .collect(),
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
    /// `None` = kind default (agy: Sonnet then Opus). `Some([])` = off.
    #[serde(default)]
    pub fallback_models: Option<Vec<String>>,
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
    /// The CLI loads the repo's `AGENTS.md` itself, so atr leaves it out of
    /// its stable prefix (#627). Unset = kind default (`codex`, `opencode`,
    /// `cursor`: true; others false).
    #[serde(default)]
    pub native_agents_md: Option<bool>,
    /// Per-task kill-switch (#665): input + output tokens summed over all
    /// runs of a task. Unset or 0 = off.
    #[serde(default)]
    pub max_tokens: Option<u64>,
    /// Per-task kill-switch: reported cost in USD summed over all runs.
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
    /// Per-task kill-switch: agent turns summed over all runs.
    #[serde(default)]
    pub max_turns_total: Option<u64>,
    /// Loop cutoff: the same failure this many runs in a row stops the task.
    #[serde(default)]
    pub max_repeated_failures: Option<u32>,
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
    /// Extra directories whose recent file writes count as heartbeat liveness
    /// for tasks with this label. Overrides global `liveness_paths` when set.
    #[serde(default)]
    pub liveness_paths: Option<Vec<String>>,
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
    /// GitHub intake output for issues with this label: `pr`, `branch`, or
    /// `reply`. Empty = not set (coding labels give `[github] coding_output`).
    #[serde(default)]
    pub output: String,
    /// Per-task kill-switch (#665): input + output tokens summed over all
    /// runs of a task. Unset or 0 = off.
    #[serde(default)]
    pub max_tokens: Option<u64>,
    /// Per-task kill-switch: reported cost in USD summed over all runs.
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
    /// Per-task kill-switch: agent turns summed over all runs.
    #[serde(default)]
    pub max_turns_total: Option<u64>,
    /// Loop cutoff: the same failure this many runs in a row stops the task.
    #[serde(default)]
    pub max_repeated_failures: Option<u32>,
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
    /// Available RAM floor for a testing/proof start. `0` uses `min_memory_mb`.
    #[serde(default)]
    pub min_testing_memory_mb: u64,
    /// `"off"` (default) | `"normal"` | `"warn"`. Opt-in; does not change admission until set.
    #[serde(default = "default_host_pressure")]
    pub max_memory_pressure: String,
    /// Available-memory percent floor (`0` ignores): available memory (macOS
    /// free + inactive + purgeable, Linux MemAvailable) over installed RAM.
    #[serde(default)]
    pub min_memory_free_pct: u8,
    /// Swap used, MiB. `0` ignores swap.
    #[serde(default)]
    pub max_swap_used_mb: u64,
    #[serde(default = "default_host_settle")]
    pub settle: String,
    /// Clean readings required after a host-gate block. `0s` (default) adds no extra wait.
    #[serde(default = "default_host_cooldown")]
    pub gate_cooldown: String,
    /// mkdir-style runner lock dir (`owner`/`pid`/`started` inside). Shown in
    /// `/status` as `runner_lock`; empty = not reported.
    #[serde(default)]
    pub runner_lock_path: String,
    /// Testing + coding tasks at once. `0` (default) does not cap. Research is separate.
    #[serde(default)]
    pub max_total: u32,
    /// Testing/proof tasks at once. `0` (default) does not cap.
    #[serde(default)]
    pub max_testing: u32,
    /// Coding tasks at once. `0` (default) does not cap.
    #[serde(default)]
    pub max_coding: u32,
    /// Light research tasks at once. `0` (default) does not cap. Not part of `max_total`.
    #[serde(default)]
    pub max_research: u32,
    /// Heavy runs at once: atr coding runs, proof lanes that boot a
    /// simulator or emulator, plus live external heavy-job markers. `0`
    /// (default) does not cap.
    #[serde(default)]
    pub max_heavy: u32,
    /// Opt-in load/memory-aware admission (#508). `false` (default) = the
    /// fixed caps only, as before.
    #[serde(default)]
    pub adaptive: bool,
    /// Testing + coding cap while load and memory are under the adaptive
    /// thresholds. Must be above `max_total` to do anything. `0` (default).
    #[serde(default)]
    pub max_total_adaptive: u32,
    /// Load per core under which the adaptive room is open. Default `0.5`.
    #[serde(default = "default_host_adaptive_load")]
    pub adaptive_max_load: f64,
    /// Available memory, percent of installed RAM, at or above which the
    /// adaptive room is open. Default `30`; `0` ignores it.
    #[serde(default = "default_host_adaptive_avail_pct")]
    pub adaptive_min_available_pct: u8,
    /// Directory where outside tools drop heavy-job marker files (first
    /// token = pid). Empty (default) = off.
    #[serde(default)]
    pub external_jobs_dir: String,
    /// A marker without a readable pid counts for this long after its mtime.
    #[serde(default = "default_host_external_ttl")]
    pub external_job_ttl: String,
    /// `CARGO_BUILD_JOBS` / `RUST_TEST_THREADS` for agent and verify children
    /// when the host is busy. `0` (default) = auto from cores and heavy runs.
    #[serde(default)]
    pub build_jobs: u32,
    /// Load per core at or above which `build_jobs` applies. `0` = never cap.
    #[serde(default = "default_host_build_jobs_load")]
    pub build_jobs_load: f64,
    /// `nice` increment for agent and verify children (`0..=19`). `0` = off.
    #[serde(default)]
    pub nice: i32,
    /// Longest wait for the host gate before verify commands run. `0s` = no wait.
    #[serde(default = "default_host_verify_wait")]
    pub verify_wait: String,
}

impl Default for RawHost {
    fn default() -> Self {
        Self {
            enabled: true,
            max_load: default_host_load(),
            min_memory_mb: default_host_mem(),
            min_testing_memory_mb: 0,
            max_memory_pressure: default_host_pressure(),
            min_memory_free_pct: 0,
            max_swap_used_mb: 0,
            settle: default_host_settle(),
            gate_cooldown: default_host_cooldown(),
            runner_lock_path: String::new(),
            max_total: 0,
            max_testing: 0,
            max_coding: 0,
            max_research: 0,
            max_heavy: 0,
            adaptive: false,
            max_total_adaptive: 0,
            adaptive_max_load: default_host_adaptive_load(),
            adaptive_min_available_pct: default_host_adaptive_avail_pct(),
            external_jobs_dir: String::new(),
            external_job_ttl: default_host_external_ttl(),
            build_jobs: 0,
            build_jobs_load: default_host_build_jobs_load(),
            nice: 0,
            verify_wait: default_host_verify_wait(),
        }
    }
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
    /// Keep this machine's full page in `atr serve --role worker`, at
    /// `/machine` (loopback only). The worker's small page at `/` needs no key.
    #[serde(default)]
    pub worker_page: bool,
}

impl Default for RawDashboard {
    fn default() -> Self {
        Self {
            enabled: true,
            bind: default_dashboard_bind(),
            public_url: String::new(),
            worker_page: false,
        }
    }
}

pub(super) fn parse_selfheal(raw: RawSelfheal) -> Result<SelfhealConfig> {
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawSelfcheck {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Apply the safe auto-actions. `false` = detect and alert only.
    #[serde(default = "default_true")]
    pub fix: bool,
    /// Telegram alert plus hub notify for what it cannot fix.
    #[serde(default = "default_true")]
    pub alert: bool,
    #[serde(default = "default_selfcheck_interval")]
    pub interval: String,
    /// Live run with no output or liveness progress for this long is stalled.
    #[serde(default = "default_selfcheck_stall_after")]
    pub stall_after: String,
    /// Held task whose dependency is no longer failed, for this long.
    #[serde(default = "default_selfcheck_held_after")]
    pub held_after: String,
    /// Hub lane assigned to a worker that shows no task for this long.
    #[serde(default = "default_selfcheck_assign_after")]
    pub assign_after: String,
    /// Finished task's pool slot left dirty and idle for this long.
    #[serde(default = "default_selfcheck_slot_idle")]
    pub slot_idle: String,
}

impl Default for RawSelfcheck {
    fn default() -> Self {
        Self {
            enabled: true,
            fix: true,
            alert: true,
            interval: default_selfcheck_interval(),
            stall_after: default_selfcheck_stall_after(),
            held_after: default_selfcheck_held_after(),
            assign_after: default_selfcheck_assign_after(),
            slot_idle: default_selfcheck_slot_idle(),
        }
    }
}

pub(super) fn parse_selfcheck(raw: RawSelfcheck) -> Result<SelfcheckConfig> {
    let dur = |s: &str, fallback: &str, what: &str| -> Result<Duration> {
        let t = s.trim();
        parse_duration(if t.is_empty() { fallback } else { t })
            .with_context(|| format!("[selfcheck] {what}"))
    };
    Ok(SelfcheckConfig {
        enabled: raw.enabled,
        fix: raw.fix,
        alert: raw.alert,
        interval: dur(&raw.interval, "10m", "interval")?,
        stall_after: dur(&raw.stall_after, "30m", "stall_after")?,
        held_after: dur(&raw.held_after, "10m", "held_after")?,
        assign_after: dur(&raw.assign_after, "30m", "assign_after")?,
        slot_idle: dur(&raw.slot_idle, "1h", "slot_idle")?,
    })
}

pub(super) fn parse_retry(raw: RawRetry) -> Result<RetryConfig> {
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

pub(super) fn parse_host(raw: RawHost) -> Result<HostConfig> {
    if !raw.max_load.is_finite() || raw.max_load < 0.0 {
        bail!(
            "[host] max_load {} must be a finite number >= 0",
            raw.max_load
        );
    }
    if raw.min_memory_free_pct > 100 {
        bail!(
            "[host] min_memory_free_pct {} must be 0..=100",
            raw.min_memory_free_pct
        );
    }
    if !raw.adaptive_max_load.is_finite() || raw.adaptive_max_load < 0.0 {
        bail!(
            "[host] adaptive_max_load {} must be a finite number >= 0",
            raw.adaptive_max_load
        );
    }
    if raw.adaptive_min_available_pct > 100 {
        bail!(
            "[host] adaptive_min_available_pct {} must be 0..=100",
            raw.adaptive_min_available_pct
        );
    }
    if !raw.build_jobs_load.is_finite() || raw.build_jobs_load < 0.0 {
        bail!(
            "[host] build_jobs_load {} must be a finite number >= 0",
            raw.build_jobs_load
        );
    }
    if !(0..=19).contains(&raw.nice) {
        bail!("[host] nice {} must be 0..=19", raw.nice);
    }
    let external_job_ttl = if raw.external_job_ttl.trim().is_empty() {
        default_host_external_ttl()
    } else {
        raw.external_job_ttl.clone()
    };
    let verify_wait = if raw.verify_wait.trim().is_empty() {
        default_host_verify_wait()
    } else {
        raw.verify_wait.clone()
    };
    let max_memory_pressure = match raw.max_memory_pressure.trim().to_ascii_lowercase().as_str() {
        "" | "off" => MemoryPressureCap::Off,
        "normal" => MemoryPressureCap::Normal,
        "warn" => MemoryPressureCap::Warn,
        other => {
            bail!("[host] max_memory_pressure {other:?} must be \"off\", \"normal\", or \"warn\"")
        }
    };
    let settle = if raw.settle.trim().is_empty() {
        default_host_settle()
    } else {
        raw.settle
    };
    let gate_cooldown = if raw.gate_cooldown.trim().is_empty() {
        default_host_cooldown()
    } else {
        raw.gate_cooldown
    };
    Ok(HostConfig {
        enabled: raw.enabled,
        max_load: raw.max_load,
        min_memory_mb: raw.min_memory_mb,
        min_testing_memory_mb: raw.min_testing_memory_mb,
        max_memory_pressure,
        min_memory_free_pct: raw.min_memory_free_pct,
        max_swap_used_mb: raw.max_swap_used_mb,
        settle: parse_duration(&settle).context("[host] settle")?,
        gate_cooldown: parse_duration(&gate_cooldown).context("[host] gate_cooldown")?,
        runner_lock_path: if raw.runner_lock_path.trim().is_empty() {
            PathBuf::new()
        } else {
            expand_path(raw.runner_lock_path.trim())
        },
        max_total: raw.max_total,
        max_testing: raw.max_testing,
        max_coding: raw.max_coding,
        max_research: raw.max_research,
        max_heavy: raw.max_heavy,
        adaptive: raw.adaptive,
        max_total_adaptive: raw.max_total_adaptive,
        adaptive_max_load: raw.adaptive_max_load,
        adaptive_min_available_pct: raw.adaptive_min_available_pct,
        external_jobs_dir: if raw.external_jobs_dir.trim().is_empty() {
            PathBuf::new()
        } else {
            expand_path(raw.external_jobs_dir.trim())
        },
        external_job_ttl: parse_duration(&external_job_ttl).context("[host] external_job_ttl")?,
        build_jobs: raw.build_jobs,
        build_jobs_load: raw.build_jobs_load,
        nice: raw.nice,
        verify_wait: parse_duration(&verify_wait).context("[host] verify_wait")?,
    })
}

pub(super) fn parse_label_policy(name: &str, raw: &RawLabelPolicy) -> Result<LabelPolicy> {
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
    let liveness_paths = raw.liveness_paths.as_deref().map(expand_paths);
    let output = if raw.output.trim().is_empty() {
        None
    } else {
        Some(
            intake_output(&raw.output)
                .with_context(|| format!("[labels.{name}] output"))?
                .to_string(),
        )
    };
    Ok(LabelPolicy {
        run_timeout,
        stall_resumes: raw.stall_resumes,
        overflow_on_cap: raw.overflow_on_cap,
        notify_agent,
        liveness_paths,
        providers: if providers.is_empty() {
            None
        } else {
            Some(providers)
        },
        strict: raw.strict,
        priority: raw.priority,
        providers_from: None,
        output,
        kill_switch: raw_kill_switch(
            &format!("[labels.{name}]"),
            raw.max_tokens,
            raw.max_cost_usd,
            raw.max_turns_total,
            raw.max_repeated_failures,
        )?,
    })
}

/// The kill-switch keys of one table (#665). 0 = off; a negative or
/// non-finite `max_cost_usd` is an error.
pub(super) fn raw_kill_switch(
    table: &str,
    max_tokens: Option<u64>,
    max_cost_usd: Option<f64>,
    max_turns_total: Option<u64>,
    max_repeated_failures: Option<u32>,
) -> Result<crate::kill_switch::Limits> {
    if let Some(c) = max_cost_usd {
        if !c.is_finite() || c < 0.0 {
            bail!("{table} max_cost_usd must be a number >= 0 (0 = off), got {c}");
        }
    }
    Ok(crate::kill_switch::Limits {
        max_tokens,
        max_cost_usd,
        max_turns_total,
        max_repeated_failures,
    }
    .normalized())
}

/// GitHub intake output names: `pr`, `branch`, or `reply` (normalised).
pub(super) fn intake_output(raw: &str) -> Result<&'static str> {
    let kind = crate::task::OutputKind::parse(raw)?;
    match kind {
        crate::task::OutputKind::PullRequest
        | crate::task::OutputKind::Branch
        | crate::task::OutputKind::Reply => Ok(kind.as_str()),
        other => bail!(
            "output {:?} is not allowed for GitHub intake (use pr, branch, or reply)",
            other.as_str()
        ),
    }
}

/// Normalise `[github] coding_labels` / `coding_output`.
pub(super) fn validate_github(mut raw: GithubConfig) -> Result<GithubConfig> {
    let mut labels: Vec<String> = Vec::new();
    for l in &raw.coding_labels {
        let l = l.trim();
        if !l.is_empty() && !labels.iter().any(|x| x.eq_ignore_ascii_case(l)) {
            labels.push(l.to_string());
        }
    }
    raw.coding_labels = labels;
    raw.coding_output = if raw.coding_output.trim().is_empty() {
        "pr".into()
    } else {
        intake_output(&raw.coding_output)
            .context("[github] coding_output")?
            .to_string()
    };
    Ok(raw)
}

pub(super) fn parse_tincan(raw: RawTincan) -> Result<TincanConfig> {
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawGc {
    /// Local `HH:MM` in display_timezone. `""` or `"off"` disables automatic
    /// gc. Absent means `03:00`.
    #[serde(default = "default_gc_daily")]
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
    /// What happens to a per-task worktree when its task ends:
    /// `delivered` (remove a clean tree whose work is delivered), `save`
    /// (also save the leftovers of a failed or cancelled task under
    /// `refs/atr/leftover/...`, then remove), `off`.
    #[serde(default = "default_gc_on_task_end")]
    pub on_task_end: String,
    /// Remove a clean pool slot nothing holds after this many unused days.
    /// `0` never removes a pool slot.
    #[serde(default = "default_gc_pool_idle_days")]
    pub pool_idle_days: u32,
    /// Directories (relative to the slot) whose git-ignored files are
    /// removed from an idle pool slot. Empty cleans nothing.
    #[serde(default = "default_gc_pool_clean")]
    pub pool_clean: Vec<String>,
    /// Run `git gc --auto` in a repo after gc worked on its pool slots.
    #[serde(default = "default_true")]
    pub pool_git_gc: bool,
    /// Run gc at once when the worktree_root volume has less free space
    /// than this, with or without `daily`. `0` is off.
    #[serde(default)]
    pub min_free_gb: u64,
    /// `atr doctor` warns when worktree_root holds more than this. `0` is off.
    #[serde(default = "default_gc_warn_size_gb")]
    pub warn_size_gb: u64,
}

impl Default for RawGc {
    fn default() -> Self {
        Self {
            daily: default_gc_daily(),
            worktree_retention: default_gc_worktree(),
            shadow_min_age: default_gc_shadow(),
            event_retention: default_gc_events(),
            run_retention: default_gc_runs(),
            session_files: false,
            on_task_end: default_gc_on_task_end(),
            pool_idle_days: default_gc_pool_idle_days(),
            pool_clean: default_gc_pool_clean(),
            pool_git_gc: true,
            min_free_gb: 0,
            warn_size_gb: default_gc_warn_size_gb(),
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

/// `[proof]`: an app repo whose proof lanes get the loop-flow scope and a
/// standing approval note. Empty = no repo is such an app repo.
#[derive(Debug, Clone, Deserialize)]
pub struct RawProof {
    /// Repo names (the last part of a path or GitHub slug, any case).
    #[serde(default)]
    pub app_repos: Vec<String>,
    /// Text added to the pre-authorized block of a proof lane on such a repo.
    #[serde(default)]
    pub standing_approval: String,
    /// Proof scope file used when the repo has none of its own
    /// (`.atr/proof-scope.toml`, `qa/e2e/proof-scope.toml`). Empty = the
    /// built-in example.
    #[serde(default)]
    pub scope_file: String,
    /// Minutes with no iOS lane running or queued after which atr shuts
    /// down the iOS simulators it booted itself (`simidle`). `0` = never.
    #[serde(default = "default_simulator_idle_shutdown_minutes")]
    pub simulator_idle_shutdown_minutes: u64,
    /// Minutes with no Android lane running or queued after which atr stops
    /// the Android emulators it started itself (`emuidle`). `0` = never.
    #[serde(default = "default_emulator_idle_shutdown_minutes")]
    pub emulator_idle_shutdown_minutes: u64,
    /// Loops of the selected flows when one loop takes
    /// `loop_minutes_threshold` minutes or less. `0` = the scope file's
    /// `loop_count` (default 5).
    #[serde(default)]
    pub loop_count_fast: u32,
    /// Loops when one loop takes longer than `loop_minutes_threshold`.
    #[serde(default = "default_loop_count_slow")]
    pub loop_count_slow: u32,
    /// Minutes one loop may take and still get `loop_count_fast` loops.
    /// `0` = always `loop_count_fast`.
    #[serde(default = "default_loop_minutes")]
    pub loop_minutes_threshold: u32,
    /// Per app repo settings: `[proof.repo.<name>]`.
    #[serde(default)]
    pub repo: BTreeMap<String, RawProofRepo>,
}

impl Default for RawProof {
    fn default() -> Self {
        Self {
            app_repos: Vec::new(),
            standing_approval: String::new(),
            scope_file: String::new(),
            simulator_idle_shutdown_minutes: default_simulator_idle_shutdown_minutes(),
            emulator_idle_shutdown_minutes: default_emulator_idle_shutdown_minutes(),
            loop_count_fast: 0,
            loop_count_slow: default_loop_count_slow(),
            loop_minutes_threshold: default_loop_minutes(),
            repo: BTreeMap::new(),
        }
    }
}

/// `[proof.repo.<name>]`: one app repo's proof lane settings. Every key is
/// off when unset.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawProofRepo {
    /// Globs of config or startup paths. A diff where every path matches one
    /// (and no flow rule) loops only `config_only_loop_flows`.
    #[serde(default)]
    pub config_only_globs: Vec<String>,
    /// The smoke subset a config-only diff loops.
    #[serde(default)]
    pub config_only_loop_flows: Vec<String>,
    /// Carry passed flow runs over to a retry on the same head and build.
    #[serde(default)]
    pub carry_over: bool,
    /// Check the host before a lane starts.
    #[serde(default)]
    pub preflight: bool,
    /// The env file the lane needs: absolute, or relative to the checkout.
    #[serde(default)]
    pub env_file: String,
    /// The Dev Client's iOS bundle id.
    #[serde(default)]
    pub ios_bundle_id: String,
    /// The Dev Client's Android package.
    #[serde(default)]
    pub android_package: String,
    /// The E2E package whose dependencies preflight installs from its
    /// lockfile: absolute, or relative to the worktree.
    #[serde(default)]
    pub e2e_dir: String,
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

#[derive(Debug, Clone, Deserialize)]
pub struct RawSwarmAwareness {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_swarm_opt_out_label")]
    pub opt_out_label: String,
    #[serde(default = "default_swarm_check_interval")]
    pub check_interval: String,
    #[serde(default = "default_swarm_rate_limit")]
    pub rate_limit: String,
    #[serde(default = "default_swarm_max_notes")]
    pub max_notes: u32,
}

impl Default for RawSwarmAwareness {
    fn default() -> Self {
        Self {
            enabled: false,
            opt_out_label: default_swarm_opt_out_label(),
            check_interval: default_swarm_check_interval(),
            rate_limit: default_swarm_rate_limit(),
            max_notes: default_swarm_max_notes(),
        }
    }
}
