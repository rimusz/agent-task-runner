use super::*;

pub(super) fn default_agent_name() -> String {
    "atr".into()
}

pub(super) fn default_status_inject_chars() -> usize {
    4000
}

pub(super) fn default_memory_inject_chars() -> usize {
    12_000
}

pub(super) fn default_memory_log_days() -> u32 {
    7
}

/// `[proof] simulator_idle_shutdown_minutes`.
pub(super) fn default_simulator_idle_shutdown_minutes() -> u64 {
    20
}

/// `[proof] loop_count_slow`.
pub(super) fn default_loop_count_slow() -> u32 {
    3
}

/// `[proof] loop_minutes_threshold`.
pub(super) fn default_loop_minutes() -> u32 {
    10
}

/// `[proof] emulator_idle_shutdown_minutes`.
pub(super) fn default_emulator_idle_shutdown_minutes() -> u64 {
    20
}

pub(super) fn default_listen() -> String {
    "127.0.0.1:7420".into()
}
pub(super) fn default_state_db() -> String {
    "~/.local/share/atr/state.db".into()
}
pub(super) fn default_worktree_root() -> String {
    "~/atr-work".into()
}
pub(super) fn default_system_prompt() -> String {
    "~/.config/atr/system-prompt.md".into()
}
pub(super) fn default_update_repo() -> String {
    "rimusz/agent-task-runner".into()
}
pub(super) fn default_branch() -> String {
    "main".into()
}
pub(super) fn default_branch_prefix() -> String {
    "atr".into()
}
pub(super) fn default_cache_warn() -> f64 {
    0.70
}
pub(super) fn default_shell_timeout() -> String {
    "15m".into()
}
pub(super) fn default_task_timeout() -> String {
    "4h".into()
}
pub(super) fn default_kill_grace() -> String {
    "30s".into()
}
pub(super) fn default_task_prefix() -> String {
    "task".into()
}
pub(super) fn default_max_prompt_bytes() -> String {
    "256k".into()
}
pub(super) fn default_gh() -> String {
    "gh".into()
}

pub(super) fn default_gh_label() -> String {
    DEFAULT_GITHUB_LABEL.into()
}
pub(super) fn default_gh_coding_labels() -> Vec<String> {
    vec!["atr:code".into()]
}
pub(super) fn default_gh_coding_output() -> String {
    "pr".into()
}
pub(super) fn default_poll() -> String {
    "60s".into()
}
pub(super) fn default_tg_prefix() -> String {
    "atr:".into()
}
pub(super) fn default_tg_token_env() -> String {
    "ATR_TELEGRAM_TOKEN".into()
}
pub(super) fn default_slack_bot_token_env() -> String {
    "ATR_SLACK_BOT_TOKEN".into()
}
pub(super) fn default_slack_app_token_env() -> String {
    "ATR_SLACK_APP_TOKEN".into()
}
pub(super) fn default_tg_notify() -> String {
    "20s".into()
}
pub(super) fn default_dashboard_bind() -> String {
    "127.0.0.1".into()
}
pub(super) fn default_host_dir() -> String {
    "~/atr-ops".into()
}

/// `host_dir` wins over the deprecated `mini_dir` alias. Empty → `~/atr-ops`.
pub(super) fn resolve_host_dir(host_dir: &str, mini_dir: &str) -> String {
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

pub(super) fn default_assistant_timeout() -> String {
    "10m".into()
}
pub(super) fn default_assistant_session_max_idle() -> String {
    "1h".into()
}
/// `[telegram.bot_messages] max_hops` (#673).
pub(super) fn default_bot_max_hops() -> u32 {
    4
}

/// `[telegram.bot_messages] max_messages` (#673).
pub(super) fn default_bot_max_messages() -> u32 {
    8
}

pub(super) fn default_true() -> bool {
    true
}

pub(super) fn default_retry_attempts() -> u32 {
    4
}

pub(super) fn default_retry_backoff() -> Vec<String> {
    vec!["1m".into(), "2m".into(), "4m".into(), "8m".into()]
}

pub(super) fn default_host_load() -> f64 {
    0.85
}

pub(super) fn default_host_external_ttl() -> String {
    "6h".into()
}

pub(super) fn default_host_build_jobs_load() -> f64 {
    0.7
}

/// `[host] adaptive_max_load`: load per core under which `max_total_adaptive` applies.
pub(super) fn default_host_adaptive_load() -> f64 {
    0.5
}

/// `[host] adaptive_min_available_pct`.
pub(super) fn default_host_adaptive_avail_pct() -> u8 {
    30
}

pub(super) fn default_host_verify_wait() -> String {
    "5m".into()
}

pub(super) fn default_host_mem() -> u64 {
    512
}

pub(super) fn default_selfcheck_interval() -> String {
    "10m".into()
}
pub(super) fn default_selfcheck_stall_after() -> String {
    "30m".into()
}
pub(super) fn default_selfcheck_held_after() -> String {
    "10m".into()
}
pub(super) fn default_selfcheck_assign_after() -> String {
    "30m".into()
}
pub(super) fn default_selfcheck_slot_idle() -> String {
    "1h".into()
}
pub(super) fn default_selfheal_interval() -> String {
    "30s".into()
}
pub(super) fn default_selfheal_check_interval() -> String {
    "5m".into()
}
pub(super) fn default_selfheal_stuck() -> String {
    "10m".into()
}
pub(super) fn default_selfheal_artifact() -> String {
    "14d".into()
}
pub(super) fn default_selfheal_slot_grace() -> String {
    "2m".into()
}
pub(super) fn default_selfheal_disk() -> u64 {
    512
}
pub(super) fn default_selfheal_health_dir() -> String {
    "~/.local/state/atr".into()
}
pub(super) fn default_selfheal_locks() -> Vec<String> {
    vec!["~/.local/state/m1-runner.lock".into()]
}
pub(super) fn default_selfheal_summaries() -> Vec<String> {
    vec!["summary.md".into()]
}

pub(super) fn default_host_settle() -> String {
    "30s".into()
}

/// Opt-in. `"off"` does not look at kernel memory pressure.
pub(super) fn default_host_pressure() -> String {
    "off".into()
}

/// Opt-in. `0` does not add a wait after a host-gate block clears.
pub(super) fn default_host_cooldown() -> String {
    "0s".into()
}

pub(super) fn default_tincan_bin() -> String {
    "tincan".into()
}

pub(super) fn default_planner_mode() -> String {
    "auto".into()
}

pub(super) fn default_planner_chars() -> usize {
    4000
}

pub(super) fn default_planner_turns() -> u32 {
    8
}

pub(super) fn default_planner_subtasks() -> u32 {
    8
}

pub(super) fn default_review_rounds() -> u32 {
    2
}

pub(super) fn default_review_turns() -> u32 {
    15
}

pub(super) fn default_mcp_token_env() -> String {
    "ATR_MCP_TOKEN".into()
}

pub(super) fn default_mcp_token_file() -> String {
    "~/.config/atr/mcp.token".into()
}

pub(super) fn default_headline_min_input() -> i64 {
    40_000
}

pub(super) fn default_avoidable_miss_warn_rate() -> f64 {
    0.25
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

/// Kinds whose CLI loads `AGENTS.md` from its working directory by itself
/// (#627): atr leaves the file out of their stable prefix so it is not sent
/// twice. Claude Code reads `CLAUDE.md` (set `native_agents_md = true` when
/// it includes `@AGENTS.md`); Gemini reads `GEMINI.md`.
pub fn default_native_agents_md(kind: &str) -> bool {
    matches!(kind, "codex" | "opencode" | "cursor")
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
pub(super) fn default_version_args() -> Vec<String> {
    vec!["--version".into()]
}
pub(super) fn default_parallel() -> u32 {
    1
}
pub(super) fn default_cooldown() -> String {
    "30m".into()
}
pub(super) fn default_degraded_stall() -> String {
    "2m".into()
}
pub(super) fn default_heartbeat() -> String {
    "10m".into()
}
pub(super) fn default_run_timeout() -> String {
    "90m".into()
}
pub(super) fn default_prompt_mode() -> String {
    String::new()
}
pub(super) fn default_at() -> String {
    String::new()
}
pub(super) fn default_permission_mode_flag() -> String {
    "--permission-mode".into()
}
pub(super) fn default_handoff_bytes() -> usize {
    16_384
}
pub(super) fn default_shadow_parallel() -> u32 {
    1
}
pub(super) fn default_shadow_token_env() -> String {
    "ATR_SHADOW_GH_TOKEN".into()
}
pub(super) fn default_verify_timeout() -> String {
    "15m".into()
}
pub(super) fn default_verify_retries() -> u32 {
    1
}
pub(super) fn default_no_shell_extra_retries() -> u32 {
    1
}
pub(super) fn default_verify_output() -> usize {
    64 * 1024
}
pub(super) fn default_protect_skip_label() -> String {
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
pub(super) fn default_checklist_bytes() -> usize {
    4096
}
pub(super) fn default_shadow_verify_mode() -> String {
    "record".into()
}
pub(super) fn default_quota_unit() -> String {
    "usd".into()
}
pub(super) fn default_quota_threshold() -> f64 {
    0.85
}
pub(super) fn default_skip_at() -> f64 {
    0.9
}
pub(super) fn default_reported_interval() -> String {
    "10m".into()
}
pub(super) fn default_reported_timeout() -> String {
    "20s".into()
}
pub(super) fn default_log_bytes() -> String {
    "5m".into()
}
pub(super) fn default_log_keep() -> u32 {
    5
}
pub(super) fn default_gc_worktree() -> String {
    "14d".into()
}
pub(super) fn default_gc_shadow() -> String {
    "7d".into()
}
pub(super) fn default_gc_events() -> String {
    "30d".into()
}
pub(super) fn default_gc_runs() -> String {
    "30d".into()
}
/// Automatic gc is on when the key is absent. An explicit `""` or `"off"`
/// turns it off, so a config written before #282 (`daily = ""`) stays off.
pub(super) fn default_gc_daily() -> String {
    "03:00".into()
}
pub(super) fn default_gc_on_task_end() -> String {
    "delivered".into()
}
pub(super) fn default_gc_pool_idle_days() -> u32 {
    7
}
pub(super) fn default_gc_pool_clean() -> Vec<String> {
    vec!["target".into()]
}
pub(super) fn default_gc_warn_size_gb() -> u64 {
    20
}

pub(super) fn default_lessons_ttl() -> String {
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

pub(super) fn default_lessons_entries() -> usize {
    20
}

pub(super) fn default_lessons_bytes() -> String {
    "4k".into()
}

pub(super) fn default_swarm_opt_out_label() -> String {
    "atr:no-swarm".into()
}

pub(super) fn default_swarm_check_interval() -> String {
    "15s".into()
}

pub(super) fn default_swarm_rate_limit() -> String {
    "5m".into()
}

pub(super) fn default_swarm_max_notes() -> u32 {
    5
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

/// SQLite lives under XDG data, not next to config. An upgrade that
/// pointed `state_db` at `~/.config/atr/state.db` would otherwise open a
/// brand-new empty database and drop the live task/run history.
pub fn default_state_db_path() -> PathBuf {
    expand_path("~/.local/share/atr/state.db")
}
