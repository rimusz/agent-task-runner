//! The config schema table (#557): one row per documented key, with its
//! table, type, example value and doc text. `docs/CONFIG.md` (the key index)
//! is generated from it and `config/example.toml` is checked against it, so
//! the three cannot drift (`tests/config_schema.rs`).
//!
//! A new key in `config/example.toml` needs a row here; run
//! `ATR_UPDATE_SCHEMA_DOCS=1 cargo test --test config_schema` to rewrite the
//! generated part of `docs/CONFIG.md` after editing the table.

/// Where a row's key shows up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// An uncommented assignment in `config/example.toml`.
    Live,
    /// A commented example assignment in `config/example.toml`.
    Commented,
    /// A key that is a user-chosen name (`"owner/<repo>"`), shown in the
    /// example as a placeholder only.
    Placeholder,
    /// Documented in `docs/CONFIG.md` only, not in the example.
    DocsOnly,
}

/// One documented config key.
#[derive(Clone, Copy, Debug)]
pub struct Key {
    /// Table name (`""` = top level, `"telegram.agent"`, `"repo"` for `[[repo]]`).
    pub table: &'static str,
    /// `true` for an array of tables (`[[repo]]`).
    pub array: bool,
    pub key: &'static str,
    /// TOML type of the example value (`string`, `bool`, `integer`, `float`,
    /// `array`, `table`); empty when the example has no value.
    pub ty: &'static str,
    /// The value the example shows, as TOML text. It is the built-in default
    /// unless `doc` says otherwise.
    pub example: Option<&'static str>,
    pub place: Place,
    /// The comment lines directly above the key in the example, without `# `.
    pub doc: &'static str,
    /// Link text in the key index when it is not the table label.
    pub link_text: &'static str,
    /// The `docs/CONFIG.md` anchor (or file) that explains the key.
    pub anchor: &'static str,
}

#[allow(clippy::too_many_arguments)]
const fn key(
    table: &'static str,
    array: bool,
    key: &'static str,
    ty: &'static str,
    example: Option<&'static str>,
    place: Place,
    doc: &'static str,
    link_text: &'static str,
    anchor: &'static str,
) -> Key {
    Key {
        table,
        array,
        key,
        ty,
        example,
        place,
        doc,
        link_text,
        anchor,
    }
}

impl Key {
    /// `[ui]`, `[[repo]]`; `Top level` for the top level.
    pub fn label(&self) -> String {
        match (self.table.is_empty(), self.array) {
            (true, _) => "Top level".to_string(),
            (false, true) => format!("[[{}]]", self.table),
            (false, false) => format!("[{}]", self.table),
        }
    }

    fn entry(&self) -> String {
        let name = if self.table.is_empty() {
            format!("`{}`", self.key)
        } else {
            format!("`{} {}`", self.label(), self.key)
        };
        let text = if self.link_text.is_empty() {
            self.label()
        } else {
            self.link_text.to_string()
        };
        format!("- {name} — [{text}]({})", self.anchor)
    }
}

/// The key index of `docs/CONFIG.md`, generated from [`KEYS`].
pub fn render_key_index() -> String {
    let mut out = String::new();
    let mut prev: Option<(&str, bool)> = None;
    for k in KEYS.iter().filter(|k| k.place != Place::DocsOnly) {
        if prev != Some((k.table, k.array)) {
            if prev.is_some() {
                out.push('\n');
            }
            out.push_str(&format!(
                "**{}** — [{}]({})\n\n",
                k.label(),
                k.label(),
                k.anchor
            ));
            prev = Some((k.table, k.array));
        }
        out.push_str(&k.entry());
        out.push('\n');
    }
    out.push_str(
        "\n**Also documented here** (in the section, not as an assignment in the example file)\n",
    );
    for k in KEYS.iter().filter(|k| k.place == Place::DocsOnly) {
        out.push_str(&k.entry());
        out.push('\n');
    }
    out
}

/// Start and end line of the generated part of `docs/CONFIG.md`.
pub const INDEX_START: &str =
    "<!-- schema:key-index:start (generated from src/config/schema.rs) -->";
pub const INDEX_END: &str = "<!-- schema:key-index:end -->";

/// `text` with the part between the two markers replaced by the generated
/// key index; `None` when a marker is missing.
pub fn with_key_index(text: &str) -> Option<String> {
    let start = text.find(INDEX_START)? + INDEX_START.len();
    let end = text.find(INDEX_END)?;
    (start <= end).then(|| format!("{}\n{}{}", &text[..start], render_key_index(), &text[end..]))
}

#[rustfmt::skip]
pub static KEYS: &[Key] = &[
    key("", false, "listen", "string", Some(r#""127.0.0.1:7420""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "state_db", "string", Some(r#""~/.local/share/atr/state.db""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "worktree_root", "string", Some(r#""~/atr-work""#), Place::Live, "Tasks land in {worktree_root}/{repo}/{task-key}.", "", "#useful-keys"),
    key("", false, "repo_path", "string", Some(r#""~/src/my-repo""#), Place::Live, r#"One-repo shorthand for git worktrees. Required only when GitHub intake
is on (or you pass --repo / workspace = "git"). Empty is fine for
answer-only and --dir tasks. See README Giving it work."#, "", "#useful-keys"),
    key("", false, "repo_default_branch", "string", Some(r#""main""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "worktree_branch_prefix", "string", Some(r#""atr""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "system_prompt_file", "string", Some(r#""~/.config/atr/system-prompt.md""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "cache_hit_warn_threshold", "float", Some("0.70"), Place::Live, "", "", "#useful-keys"),
    key("", false, "shell_command_timeout", "string", Some(r#""15m""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "task_timeout", "string", Some(r#""4h""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "kill_grace", "string", Some(r#""30s""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "dry_run", "bool", Some("false"), Place::Live, "", "", "#useful-keys"),
    key("", false, "task_key_prefix", "string", Some(r#""task""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "max_prompt_bytes", "string", Some(r#""256k""#), Place::Live, "Cap for CLI/HTTP/MCP prompts and the default inbox file size (256 KiB).", "", "#useful-keys"),
    key("", false, "display_timezone", "string", Some(r#""""#), Place::Live, r#"IANA zone for status, usage, tasks, Telegram clocks, and the shadow report.
Empty or "local" uses the system local zone. `[ui] timezone` overrides this."#, "", "#useful-keys"),
    key("", false, "driver", "string", Some(r#""""#), Place::Live, "Planning/review provider. Empty = grok if enabled, else first enabled.", "", "#choosing-the-driver-provider-and-model"),
    key("", false, "overflow_on_cap", "bool", Some("false"), Place::Commented, r#"Per-run wall-clock cap (`[[provider]] run_timeout`, default 90m). Hitting
it is `cap reached …`, not a stall / CLI hang, and not a usage limit.
Task flags and `[labels.<name>]` override the provider default
(task > label > provider). A pinned provider does not overflow on cap
exhaustion unless overflow_on_cap is true."#, "", "#run-wall-clock-cap"),
    key("ui", false, "timezone", "string", Some(r#""Asia/Dubai""#), Place::Commented, "", "", "#display-timezone"),
    key("planner", false, "mode", "string", Some(r#""auto""#), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("planner", false, "auto_chars", "integer", Some("4000"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("planner", false, "max_turns", "integer", Some("8"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("planner", false, "max_subtasks", "integer", Some("8"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("review", false, "enabled", "bool", Some("false"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("review", false, "max_rounds", "integer", Some("2"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("review", false, "max_turns", "integer", Some("15"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("plugin", false, "test_command", "string", Some(r#""""#), Place::Live, "", "", "HOW-IT-WORKS.md"),
    key("mcp", false, "enabled", "bool", Some("true"), Place::Live, "", "", "#mcp"),
    key("mcp", false, "token_env", "string", Some(r#""ATR_MCP_TOKEN""#), Place::Live, "", "", "#mcp"),
    key("mcp", false, "token_file", "string", Some(r#""~/.config/atr/mcp.token""#), Place::Live, "", "", "#mcp"),
    key("cache", false, "worktree_pool", "bool", Some("true"), Place::Live, "", "", "#cache"),
    key("cache", false, "headline_min_input", "integer", Some("40000"), Place::Live, "Headline hit% ignores runs below this prompt-token count.", "", "#cache"),
    key("cache", false, "slot_ignore_untracked", "array", Some(r#"[".boost", ".boostgraph"]"#), Place::Commented, "Untracked tool caches that never count as undelivered work in a pool slot.", "", "#cache"),
    key("worktree", false, "held_slot_release_after", "string", Some(r#""24h""#), Place::Commented, "", "", "#held-worktree-slots-worktree"),
    key("worktree", false, "held_slot_idle_release", "string", Some(r#""24h""#), Place::Commented, r#"Opt-in (off when absent): an idle TUI, Telegram or Slack assistant session
holding a slot gives it up after this long without a turn, the same way."#, "", "#held-worktree-slots-worktree"),
    key("update", false, "github_repo", "string", Some(r#""rimusz/agent-task-runner""#), Place::Live, "GitHub repo used by `atr upgrade`.", "", "INSTALL.md"),
    key("tui", false, "providers", "array", Some(r#"["grok", "claude"]"#), Place::Commented, "", "", "#useful-keys"),
    key("tui", false, "theme", "string", Some(r#""dark""#), Place::Commented, "", "", "#useful-keys"),
    key("handoff", false, "max_bytes", "integer", Some("16384"), Place::Live, "", "", "DESIGN.md"),
    key("handoff", false, "include_diff", "bool", Some("true"), Place::Live, "", "", "DESIGN.md"),
    key("github", false, "enabled", "bool", Some("false"), Place::Live, "", "", "#repos"),
    key("github", false, "cli", "string", Some(r#""gh""#), Place::Live, "", "", "#repos"),
    key("github", false, "repo", "string", Some(r#""""#), Place::Live, "", "", "#repos"),
    key("github", false, "label", "string", Some(r#""for:atr""#), Place::Live, r#"Watch label. Default `for:atr`. Override here or via `/config set github.label`.
Existing configs keep their value; atr never rewrites it.
Unused for polling once [[repo]] entries exist (each has its own label)."#, "", "#repos"),
    key("github", false, "poll_interval", "string", Some(r#""60s""#), Place::Live, "", "", "#repos"),
    key("repo", true, "name", "string", Some(r#""my-repo""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "path", "string", Some(r#""~/src/my-repo""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "github", "string", Some(r#""owner/my-repo""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "label", "string", Some(r#""for:atr""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "enabled", "bool", Some("true"), Place::Commented, "", "", "#repos"),
    key("repo", true, "branch_prefix", "string", Some(r#""atr""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "base", "string", Some(r#""main""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "system_prompt_file", "string", Some(r#""""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "max_parallel", "integer", Some("0"), Place::Commented, "", "", "#repos"),
    key("source", true, "kind", "string", Some(r#""inbox""#), Place::Commented, "", "", "#inbox-folder"),
    key("source", true, "enabled", "bool", Some("true"), Place::Commented, "", "", "#inbox-folder"),
    key("source", true, "dir", "string", Some(r#""~/.local/share/atr/inbox""#), Place::Commented, "", "", "#inbox-folder"),
    key("source", true, "poll_interval", "string", Some(r#""5s""#), Place::Commented, "", "", "#inbox-folder"),
    key("shadow", false, "enabled", "bool", Some("false"), Place::Live, "", "", "#sources"),
    key("shadow", false, "repo", "string", Some(r#""""#), Place::Live, "", "", "#sources"),
    key("shadow", false, "labels", "array", Some("[]"), Place::Live, "", "", "#sources"),
    key("shadow", false, "poll_interval", "string", Some(r#""60s""#), Place::Live, "", "", "#sources"),
    key("shadow", false, "max_parallel", "integer", Some("1"), Place::Live, "", "", "#sources"),
    key("shadow", false, "key_prefix", "string", Some(r#""""#), Place::Live, "", "", "#sources"),
    key("shadow", false, "repo_path", "string", Some(r#""""#), Place::Live, "Local clone for shadow worktrees. Empty = `{worktree_root}/_src/<repo-name>`.", "", "#sources"),
    key("shadow", false, "gh_token_env", "string", Some(r#""ATR_SHADOW_GH_TOKEN""#), Place::Live, "", "", "#sources"),
    key("shadow", false, "verify_mode", "string", Some(r#""record""#), Place::Live, "record = store check results without a follow-up. retry = same-session fix turn.", "", "#sources"),
    key("verify", false, "enabled", "bool", Some("false"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "only_listed_repos", "bool", Some("true"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "timeout", "string", Some(r#""15m""#), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "max_retries", "integer", Some("1"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "no_shell_extra_retries", "integer", Some("1"), Place::Live, "Extra follow-ups for a provider with no shell (OpenCode without allow_shell).", "", "#verify-retries"),
    key("verify", false, "commands", "array", Some("[]"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "protect_tests", "bool", Some("true"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "protect_tests_skip_label", "string", Some(r#""atr:tests-ok""#), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "test_globs", "array", Some(r#"["**/*.test.*", "**/*.spec.*", "**/__tests__/**", "tests/**"]"#), Place::Live, "", "", "#verify-retries"),
    key("verify.repo", true, "path", "string", Some(r#""~/src/my-repo""#), Place::Commented, "", "", "#verify-retries"),
    key("verify.repo", true, "enabled", "bool", Some("true"), Place::Commented, "", "", "#verify-retries"),
    key("verify.repo", true, "commands", "array", Some(r#"["npm test"]"#), Place::Commented, "", "", "#verify-retries"),
    key("scratch", false, "drop", "bool", Some("true"), Place::Live, "", "", "#scratch-files"),
    key("scratch", false, "revert_docs", "bool", Some("true"), Place::Live, "", "", "#scratch-files"),
    key("scratch", false, "scope", "string", Some(r#""no_shell""#), Place::Live, "", "", "#scratch-files"),
    key("checklist", false, "enabled", "bool", Some("true"), Place::Live, "", "", "DESIGN.md"),
    key("checklist", false, "max_bytes", "integer", Some("4096"), Place::Live, "", "", "DESIGN.md"),
    key("telegram", false, "enabled", "bool", Some("false"), Place::Live, "", "", "#telegram"),
    key("telegram", false, "bot_token_env", "string", Some(r#""ATR_TELEGRAM_TOKEN""#), Place::Live, r#"Bot token is ATR_TELEGRAM_TOKEN in ~/.config/atr/shadow.env (mode 0600).
Never put the token here. Chat ids live only in allowed_chat_ids
(`atr init` / `atr telegram setup` write both)."#, "", "#telegram"),
    key("telegram", false, "allowed_chat_ids", "array", Some("[]"), Place::Live, "", "", "#telegram"),
    key("telegram", false, "allowed_user_ids", "array", Some("[]"), Place::Live, "Optional. Empty = from.id is checked against allowed_chat_ids.", "", "#telegram"),
    key("telegram", false, "events", "array", Some("[]"), Place::Live, r#"Empty = send every task event. Unknown names fail at load.
Example (problems only): events = ["failed", "needs_attention", "stalled"]"#, "", "#telegram"),
    key("telegram", false, "token_file", "string", Some(r#""""#), Place::Live, "", "", "#telegram"),
    key("telegram", false, "chat_id_file", "string", Some(r#""""#), Place::Live, "", "", "#telegram"),
    key("telegram", false, "prefix", "string", Some(r#""atr:""#), Place::Live, "", "", "#telegram"),
    key("telegram", false, "notify_interval", "string", Some(r#""20s""#), Place::Live, "", "", "#telegram"),
    key("telegram", false, "alerts", "string", Some(r#""all""#), Place::Live, r#""all" (default) sends every event that passes `events`. "failures" keeps
only failed, needs_attention, held, and run-time cap alerts with no
resumes left. Both filters apply."#, "", "#telegram"),
    key("telegram", false, "daily_summary", "string", Some(r#""""#), Place::Live, r#"Morning digest time: "HH:MM" in display_timezone, or "HH:MM <timezone>".
Empty = off. Example: daily_summary = "04:00 UTC""#, "", "#telegram"),
    key("telegram", false, "host_dir", "string", Some(r#""~/atr-ops""#), Place::Live, r#"Plain-dir ops workspace for `/add host` (created if missing).
`mini_dir` is still accepted as a deprecated alias."#, "", "#telegram"),
    key("telegram", false, "report_back", "bool", Some("false"), Place::Commented, "A task started from a chat reports failures and check-only results back there.", "", "#telegram"),
    key("telegram", false, "model_commands", "bool", Some("false"), Place::Commented, r#"/model and /task_model: pick the chat's provider/model and a soft default for
tasks the chat starts (off by default)."#, "", "#telegram"),
    key("telegram.deny", false, "rules", "array", Some("[]"), Place::Commented, "", "", "#telegram"),
    key("telegram.deny", false, "wrapper", "bool", Some("false"), Place::Commented, "", "", "#telegram"),
    key("notify.tincan", false, "enabled", "bool", Some("false"), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "bin", "string", Some(r#""tincan""#), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "default_agent", "string", Some(r#""app-team""#), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "events", "array", Some("[]"), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "timeout", "string", Some(r#""10s""#), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "urgent", "bool", Some("false"), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("telegram.assistant", false, "enabled", "bool", Some("false"), Place::Live, "", "", "#telegram"),
    key("telegram.assistant", false, "provider", "string", Some(r#""""#), Place::Live, "Empty (and no `providers` list) = Grok Build first, then the other providers in file order.", "", "#telegram"),
    key("telegram.assistant", false, "timeout", "string", Some(r#""10m""#), Place::Live, "", "", "#telegram"),
    key("telegram.assistant", false, "session_max_idle", "string", Some(r#""1h""#), Place::Commented, r#"A chat session idle longer than this starts fresh with a short summary. "0" = never by age."#, "", "#telegram"),
    key("telegram.watch", false, "enabled", "bool", Some("false"), Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "stuck_after", "string", Some(r#""2h""#), Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "quiet_hours", "string", Some(r#""23:00-07:00""#), Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "auto_actions", "array", Some("[]"), Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "pr_check_interval", "string", Some(r#""10m""#), Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "max_turns_per_day", "integer", Some("20"), Place::Commented, "", "", "#telegram"),
    key("dashboard", false, "enabled", "bool", Some("true"), Place::Live, "", "", "#dashboard"),
    key("dashboard", false, "bind", "string", Some(r#""127.0.0.1""#), Place::Live, "", "", "#dashboard"),
    key("dashboard", false, "public_url", "string", Some(r#""https://my-host.my-tailnet.ts.net/""#), Place::Commented, r#"The link Telegram /ui sends, for example the Tailscale Serve address of the
dashboard. Empty: atr looks for a Tailscale Serve address, then uses the
local one. On a host that also runs a hub service (a hub.toml beside this
file) set it in hub.toml: the dashboard is the hub's, so /ui reads that
file first and this one only when hub.toml has none."#, "", "#dashboard"),
    key("dashboard", false, "worker_page", "bool", Some("false"), Place::Commented, r#"Only for `atr serve --role worker`: true keeps this machine's full page at
/machine, on the machine itself only."#, "", "#dashboard"),
    key("hub", false, "enabled", "bool", Some("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "intake_labels", "array", Some(r#"["atr:go"]"#), Place::Commented, "Labels on an issue that ask the hub for work.", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "coding_labels", "array", Some("[]"), Place::Commented, r#"Which of those labels mean what. A label in none of the three lists is a
proof label: the issue is split into an iOS and an Android test run."#, "", "#hub-mode-hub-and-worker"),
    key("hub", false, "research_labels", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "review_labels", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "proof_labels", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "proof_class_label", "string", Some(r#""""#), Place::Commented, "A label the hub adds when it hands the issue out. Empty = none.", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "coding_class_label", "string", Some(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "research_class_label", "string", Some(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "review_class_label", "string", Some(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "repos", "array", Some("[]"), Place::Commented, r#"[[repo]] names the hub watches. Empty = every enabled [[repo]] with a
GitHub slug."#, "", "#hub-mode-hub-and-worker"),
    key("hub", false, "poll_interval", "string", Some(r#""60s""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "status_poll_interval", "string", Some(r#""2m""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "retry_once", "bool", Some("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "notify_agent", "string", Some(r#""app-team""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "review_status_prefix", "string", Some(r#""atr""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "listen_agent", "string", Some(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "audit_comment", "bool", Some("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "ack_timeout", "string", Some(r#""3m""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "cycle_max_age", "string", Some(r#""6h""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "placement", "bool", Some("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "placement_max_load", "float", Some("0.85"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "upgrade_hold", "bool", Some("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "command_token_file", "string", Some(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "assistant_worker", "string", Some(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "assistant_hosts", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "assistant_move_after", "string", Some(r#""60s""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "pr_watch", "bool", Some("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "pr_watch_interval", "string", Some(r#""5m""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "pr_watch_quiet_after", "string", Some(r#""120m""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "pr_watch_max_tries", "integer", Some("2"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "name", "string", Some(r#""mhost""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "label", "string", Some(r#""atr:mhost""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "status_url", "string", Some(r#""http://127.0.0.1:7420/status""#), Place::Commented, r#"The address of that worker's /status. On the hub's own host this is the
worker service on loopback. No token."#, "", "#hub-mode-hub-and-worker"),
    key("worker", true, "local", "bool", Some("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "capabilities", "array", Some(r#"["ios", "android"]"#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "proof", "bool", Some("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "daytime_only", "bool", Some("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "window", "string", Some(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "timezone", "string", Some(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "weekends", "bool", Some("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "aliases", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "runner_lock", "bool", Some("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "enabled", "bool", Some("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "drain", "bool", Some("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "hold", "bool", Some("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.allowed_workers", false, r#""owner/<repo>""#, "", None, Place::Placeholder, "", "", "#hub-mode-hub-and-worker"),
    key("hub.allowed_workers", false, "coding", "array", Some(r#"["mhost"]"#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.author_agents", false, r#""<login>""#, "", None, Place::Placeholder, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.coding", false, "cores", "float", Some("4.0"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.coding", false, "memory_mb", "integer", Some("4096"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.proof", false, "cores", "float", Some("3.0"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.proof", false, "memory_mb", "integer", Some("6144"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.research", false, "cores", "float", Some("0.5"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.research", false, "memory_mb", "integer", Some("512"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "enabled", "bool", Some("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "spark_provider", "string", Some(r#""spark""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "quota_threshold", "float", Some("0.90"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "easy_labels", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "normal_labels", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "hard_labels", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router.tiers", false, "easy", "array", Some(r#"["spark"]"#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router.tiers", false, "normal", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router.tiers", false, "hard", "array", Some("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("shared_config", false, "serve", "bool", Some("true"), Place::Commented, "", "", "#shared-config-shared_config"),
    key("shared_config", false, "hub_url", "string", Some(r#""http://127.0.0.1:7421""#), Place::Commented, "", "", "#shared-config-shared_config"),
    key("shared_config", false, "worker", "string", Some(r#""mhost""#), Place::Commented, "", "", "#shared-config-shared_config"),
    key("shared_config", false, "poll_interval", "string", Some(r#""60s""#), Place::Commented, "", "", "#shared-config-shared_config"),
    key("hub_report", false, "hub_url", "string", Some(r#""http://127.0.0.1:7421""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub_report", false, "worker", "string", Some(r#""mhost""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub_report", false, "heartbeat_interval", "string", Some(r#""30s""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub_report", false, "command_token_file", "string", Some(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub_report", false, "trust_plain_http", "bool", Some("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("prompt_alert", false, "enabled", "bool", Some("false"), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("prompt_alert", false, "interval", "string", Some(r#""5m""#), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("prompt_alert", false, "login_check", "bool", Some("false"), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("prompt_alert", false, "login_interval", "string", Some(r#""24h""#), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("prompt_alert", false, "login_warn_before", "string", Some(r#""72h""#), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("upgrade", false, "follow_hub", "bool", Some("false"), Place::Commented, "", "", "#follow-the-hubs-version-upgrade-follow_hub"),
    key("log", false, "path", "string", Some(r#""~/.local/share/atr/atr.log""#), Place::Live, r#"Rotated by size and count. `atr logs` reads this path.
macOS LaunchAgent: prefer ~/Library/Logs/atr/atr.log (atr init sets that)."#, "", "#service-stderr-file"),
    key("log", false, "max_bytes", "string", Some(r#""5m""#), Place::Live, "", "", "#service-stderr-file"),
    key("log", false, "keep", "integer", Some("5"), Place::Live, "", "", "#service-stderr-file"),
    key("retry", false, "enabled", "bool", Some("true"), Place::Live, "", "", "#transient-retries"),
    key("retry", false, "max_attempts", "integer", Some("4"), Place::Live, "", "", "#transient-retries"),
    key("retry", false, "backoff", "array", Some(r#"["1m", "2m", "4m", "8m"]"#), Place::Live, "", "", "#transient-retries"),
    key("restart", false, "resume", "bool", Some("true"), Place::Live, "", "", "#serve-restart-recovery"),
    key("selfheal", false, "enabled", "bool", Some("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "reap", "bool", Some("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "settle", "bool", Some("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "cleanup", "bool", Some("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "check", "bool", Some("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "interval", "string", Some(r#""30s""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "check_interval", "string", Some(r#""5m""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "stuck_timeout", "string", Some(r#""10m""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "artifact_age", "string", Some(r#""14d""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "slot_grace", "string", Some(r#""2m""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "disk_min_mb", "integer", Some("512"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "health_dir", "string", Some(r#""~/.local/state/atr""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "lock_files", "array", Some(r#"["~/.local/state/m1-runner.lock"]"#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "prune_dirs", "array", Some(r#"["~/.local/share/atr/evidence"]"#), Place::Commented, "", "", "#self-heal"),
    key("selfheal", false, "summary_names", "array", Some(r#"["summary.md"]"#), Place::Live, "", "", "#self-heal"),
    key("labels.<name>", false, "run_timeout", "string", Some(r#""3h""#), Place::Commented, "", "", "#run-wall-clock-cap"),
    key("labels.<name>", false, "stall_resumes", "integer", Some("4"), Place::Commented, "", "", "#run-wall-clock-cap"),
    key("labels.<name>", false, "notify_agent", "string", Some(r#""app-team""#), Place::Commented, "", "", "#run-wall-clock-cap"),
    key("host", false, "enabled", "bool", Some("true"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_load", "float", Some("0.85"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "min_memory_mb", "integer", Some("512"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "settle", "string", Some(r#""30s""#), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_total", "integer", Some("0"), Place::Live, r#"How many tasks run at once on this host, by kind. `0` = no cap (only the
load/memory gate above limits starts). A task over a cap stays queued.
`max_total` is testing + coding; research has its own cap. `max_heavy`
counts coding runs, proof lanes that boot a simulator or emulator, plus
live external heavy-job markers. Set these on every host that runs tasks;
`atr doctor` shows them as `host slots`."#, "", "#host-resource-gate"),
    key("host", false, "max_testing", "integer", Some("0"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_coding", "integer", Some("0"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_research", "integer", Some("0"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_heavy", "integer", Some("0"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "adaptive", "bool", Some("false"), Place::Commented, r#"Opt-in: on an idle host let testing + coding go above max_total, up to
max_total_adaptive, while load per core < adaptive_max_load and available
memory >= adaptive_min_available_pct of the RAM (and memory pressure is
not warn/critical). See docs/CONFIG.md, "Adaptive admission"."#, "", "#host-resource-gate"),
    key("host", false, "max_total_adaptive", "integer", Some("0"), Place::Commented, "", "", "#host-resource-gate"),
    key("host", false, "adaptive_max_load", "float", Some("0.5"), Place::Commented, "", "", "#host-resource-gate"),
    key("host", false, "adaptive_min_available_pct", "integer", Some("30"), Place::Commented, "", "", "#host-resource-gate"),
    key("gc", false, "daily", "string", Some(r#""03:00""#), Place::Live, r#"Local HH:MM in display_timezone. "" or "off" disables automatic gc in
serve. gc never removes undelivered work: `atr gc --dry-run` shows what a
run would remove and what it keeps. See docs/CONFIG.md, "Cleanup"."#, "", "#cleanup-gc"),
    key("gc", false, "on_task_end", "string", Some(r#""delivered""#), Place::Live, r#"A task's own worktree when the task ends: "delivered" removes it when it
is clean and its work is pushed, "save" also saves a failed task's
leftovers under refs/atr/leftover/ first, "off" keeps it."#, "", "#cleanup-gc"),
    key("gc", false, "worktree_retention", "string", Some(r#""14d""#), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "shadow_min_age", "string", Some(r#""7d""#), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "pool_idle_days", "integer", Some("7"), Place::Live, "Remove a clean pool slot nothing holds after this many unused days (0 = never).", "", "#cleanup-gc"),
    key("gc", false, "pool_clean", "array", Some(r#"["target"]"#), Place::Live, "Build output (git-ignored files only) removed from idle pool slots.", "", "#cleanup-gc"),
    key("gc", false, "pool_git_gc", "bool", Some("true"), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "min_free_gb", "integer", Some("0"), Place::Live, "Run gc at once when worktree_root has less free space than this (0 = off).", "", "#cleanup-gc"),
    key("gc", false, "warn_size_gb", "integer", Some("20"), Place::Live, "`atr doctor` warns when worktree_root holds more than this (0 = off).", "", "#cleanup-gc"),
    key("gc", false, "event_retention", "string", Some(r#""30d""#), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "run_retention", "string", Some(r#""30d""#), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "session_files", "bool", Some("false"), Place::Live, "", "", "#cleanup-gc"),
    key("provider", true, "name", "string", Some(r#""claude""#), Place::Live, "", "", "#provider-capabilities"),
    key("provider", true, "kind", "string", Some(r#""claude""#), Place::Live, "", "", "#provider-capabilities"),
    key("provider", true, "enabled", "bool", Some("true"), Place::Live, "", "", "#provider-capabilities"),
    key("provider", true, "cache_window", "string", Some(r#""5m""#), Place::Commented, "cli, args, permission_mode, reported_usage come from kind.", "", "#provider-capabilities"),
    key("provider", true, "system_prompt_flag", "string", Some(r#""--append-system-prompt-file""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "keep_alive", "string", Some(r#""24h""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "keepwarm", "string", Some(r#""off""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "keepwarm_max_pings", "integer", Some("3"), Place::Commented, "                               # resumable session before its 1h prompt cache expires", "", "#provider-capabilities"),
    key("provider", true, "plugin", "bool", Some("true"), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "config_overrides", "array", Some(r#"["model_provider=\"openai\""]"#), Place::Commented, "Optional model (CLI default if omitted). Override ChatGPT-plan routing if needed:", "", "#provider-capabilities"),
    key("provider", true, "fallback_models", "array", Some(r#"["claude-sonnet-5-5-medium", "claude-opus-5-5-medium"]"#), Place::Commented, r#"# Antigravity CLI: stream-json in and out, prompt is a stdin user event,
# --dangerously-skip-permissions, resume --conversation. Sign in with `agy`.
# After a Gemini quota limit, retry on these models before cooling agy.
# Omit the key for this default; set [] to disable."#, "", "#provider-capabilities"),
    key("provider", true, "preset", "string", Some(r#""spark""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "model", "string", Some(r#""spark/deepseek-v4-flash-0731""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider.quota", true, "window", "string", Some(r#""5h""#), Place::Commented, "", "", "#plan-usage-read-only"),
    key("provider.quota", true, "budget", "integer", Some("50"), Place::Commented, "", "", "#plan-usage-read-only"),
    key("provider.quota", true, "unit", "string", Some(r#""usd""#), Place::Commented, "", "", "#plan-usage-read-only"),
    key("provider.quota", true, "threshold", "float", Some("0.85"), Place::Commented, "", "", "#plan-usage-read-only"),
    key("proof", false, "app_repos", "array", Some(r#"["my-app"]"#), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "standing_approval", "string", Some(r#""""#), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "scope_file", "string", Some(r#""""#), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "simulator_idle_shutdown_minutes", "integer", Some("20"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "emulator_idle_shutdown_minutes", "integer", Some("20"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "loop_count_fast", "integer", Some("0"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "loop_count_slow", "integer", Some("3"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "loop_minutes_threshold", "integer", Some("10"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof.repo.<name>", false, "config_only_globs", "array", Some("[]"), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "config_only_loop_flows", "array", Some("[]"), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "carry_over", "bool", Some("false"), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "preflight", "bool", Some("false"), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "env_file", "string", Some(r#""""#), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "ios_bundle_id", "string", Some(r#""""#), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "android_package", "string", Some(r#""""#), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("telegram.assistant", false, "providers", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.agent", false, "enabled", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.agent", false, "owner", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.items", false, "enabled", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.automations", false, "enabled", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.automations", false, "pr_check_interval", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.suggestions", false, "enabled", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.suggestions", false, "every", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.suggestions", false, "focus", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.suggestions", false, "max_turns_per_day", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("telegram.skills", false, "enabled", "", None, Place::DocsOnly, "", "", "#telegram"),
    key("slack", false, "enabled", "", None, Place::DocsOnly, "", "", "#slack-slack"),
    key("slack", false, "word_commands", "", None, Place::DocsOnly, "", "", "#slack-slack"),
    key("slack", false, "mention_channels", "", None, Place::DocsOnly, "", "", "#slack-slack"),
    key("lessons", false, "enabled", "", None, Place::DocsOnly, "", "", "#lessons"),
    key("lessons", false, "provider", "", None, Place::DocsOnly, "", "", "#lessons"),
    key("lessons", false, "ttl", "", None, Place::DocsOnly, "", "", "#lessons"),
    key("selfcheck", false, "enabled", "", None, Place::DocsOnly, "", "", "#self-check-selfcheck"),
    key("swarm_awareness", false, "enabled", "", None, Place::DocsOnly, "", "", "#swarm-awareness"),
    key("verify", false, "pass_env", "", None, Place::DocsOnly, "", "Verify environment", "#verify-environment"),
    key("repo", true, "pr_watch", "", None, Place::DocsOnly, "", "", "#repos"),
    key("provider", true, "keepwarm_min_tokens", "", None, Place::DocsOnly, "", "", "#provider-capabilities"),
];
