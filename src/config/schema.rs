//! The config schema table (#557): one row per config key serde accepts, with
//! its table, type, built-in default and doc text. Three things come from it
//! (`tests/config_schema.rs`):
//!
//! - the key index of `docs/CONFIG.md` (`render_key_index`);
//! - `config/example.toml`, laid out by `schema_example::LAYOUT` over the
//!   rows' doc text (`schema_example::render`);
//! - the vocabulary of the unknown-key check (`known_names`, for the "did you
//!   mean" hint of `atr doctor`).
//!
//! A test fails when a serde field has no row, a row is not a serde field, or
//! a row's default is not what serde gives when the key is absent. A new key
//! needs a row; run `ATR_UPDATE_SCHEMA_DOCS=1 cargo test --test
//! config_schema` to rewrite the generated files after editing the table.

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
    /// A key serde accepts that neither the example nor the key index lists.
    Unlisted,
}

/// What a key is when the config does not set it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dflt {
    /// This TOML value (what serde gives when the key is absent).
    Value(&'static str),
    /// Absent means "not set": an `Option`, or an empty value filled in later.
    Unset,
    /// The table cannot be read without it.
    Required,
}

/// One config key.
#[derive(Clone, Copy, Debug)]
pub struct Key {
    /// Table name (`""` = top level, `"telegram.agent"`, `"repo"` for `[[repo]]`).
    pub table: &'static str,
    /// `true` for an array of tables (`[[repo]]`).
    pub array: bool,
    pub key: &'static str,
    /// TOML type (`string`, `bool`, `integer`, `float`, `array`, `table`);
    /// empty for a user-named key.
    pub ty: &'static str,
    pub default: Dflt,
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
    default: Dflt,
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
        default,
        place,
        doc,
        link_text,
        anchor,
    }
}

impl Key {
    /// Shown in the main part of the key index.
    fn in_index(&self) -> bool {
        !matches!(self.place, Place::DocsOnly | Place::Unlisted)
    }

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
    for k in KEYS.iter().filter(|k| k.in_index()) {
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

/// Every name the schema knows (for the "did you mean" hint): the keys and
/// the table names (`planner`, `dashboard`), without user-chosen names.
pub fn known_names() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |n: &str| {
        if !n.is_empty()
            && !n.starts_with('"')
            && !n.starts_with('<')
            && !out.iter().any(|o| o == n)
        {
            out.push(n.to_string());
        }
    };
    for k in KEYS {
        add(k.key);
        for seg in k.table.split('.') {
            add(seg);
        }
    }
    out
}

#[rustfmt::skip]
pub static KEYS: &[Key] = &[
    key("", false, "listen", "string", Dflt::Value(r#""127.0.0.1:7420""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "state_db", "string", Dflt::Value(r#""~/.local/share/atr/state.db""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "worktree_root", "string", Dflt::Value(r#""~/atr-work""#), Place::Live, "Tasks land in {worktree_root}/{repo}/{task-key}.", "", "#useful-keys"),
    key("", false, "repo_path", "string", Dflt::Value(r#""""#), Place::Live, r#"One-repo shorthand for git worktrees. Required only when GitHub intake
is on (or you pass --repo / workspace = "git"). Empty is fine for
answer-only and --dir tasks. See README Giving it work."#, "", "#useful-keys"),
    key("", false, "repo_default_branch", "string", Dflt::Value(r#""main""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "worktree_branch_prefix", "string", Dflt::Value(r#""atr""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "system_prompt_file", "string", Dflt::Value(r#""~/.config/atr/system-prompt.md""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "cache_hit_warn_threshold", "float", Dflt::Value("0.7"), Place::Live, "", "", "#useful-keys"),
    key("", false, "shell_command_timeout", "string", Dflt::Value(r#""15m""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "task_timeout", "string", Dflt::Value(r#""4h""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "kill_grace", "string", Dflt::Value(r#""30s""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "dry_run", "bool", Dflt::Value("false"), Place::Live, "", "", "#useful-keys"),
    key("", false, "task_key_prefix", "string", Dflt::Value(r#""task""#), Place::Live, "", "", "#useful-keys"),
    key("", false, "max_prompt_bytes", "string", Dflt::Value(r#""256k""#), Place::Live, "Cap for CLI/HTTP/MCP prompts and the default inbox file size (256 KiB).", "", "#useful-keys"),
    key("", false, "display_timezone", "string", Dflt::Value(r#""""#), Place::Live, r#"IANA zone for status, usage, tasks, Telegram clocks, and the shadow report.
Empty or "local" uses the system local zone. `[ui] timezone` overrides this."#, "", "#useful-keys"),
    key("", false, "driver", "string", Dflt::Value(r#""""#), Place::Live, "Planning/review provider. Empty = grok if enabled, else first enabled.", "", "#choosing-the-driver-provider-and-model"),
    key("", false, "overflow_on_cap", "bool", Dflt::Unset, Place::Commented, r#"Per-run wall-clock cap (`[[provider]] run_timeout`, default 90m). Hitting
it is `cap reached …`, not a stall / CLI hang, and not a usage limit.
Task flags and `[labels.<name>]` override the provider default
(task > label > provider). A pinned provider does not overflow on cap
exhaustion unless overflow_on_cap is true."#, "", "#run-wall-clock-cap"),
    key("ui", false, "timezone", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#display-timezone"),
    key("planner", false, "mode", "string", Dflt::Value(r#""auto""#), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("planner", false, "auto_chars", "integer", Dflt::Value("4000"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("planner", false, "max_turns", "integer", Dflt::Value("8"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("planner", false, "max_subtasks", "integer", Dflt::Value("8"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("review", false, "enabled", "bool", Dflt::Value("false"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("review", false, "max_rounds", "integer", Dflt::Value("2"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("review", false, "max_turns", "integer", Dflt::Value("15"), Place::Live, "", "", "#choosing-the-driver-provider-and-model"),
    key("plugin", false, "test_command", "string", Dflt::Value(r#""""#), Place::Live, "", "", "HOW-IT-WORKS.md"),
    key("mcp", false, "enabled", "bool", Dflt::Value("true"), Place::Live, "", "", "#mcp"),
    key("mcp", false, "token_env", "string", Dflt::Value(r#""ATR_MCP_TOKEN""#), Place::Live, "", "", "#mcp"),
    key("mcp", false, "token_file", "string", Dflt::Value(r#""~/.config/atr/mcp.token""#), Place::Live, "", "", "#mcp"),
    key("cache", false, "worktree_pool", "bool", Dflt::Value("true"), Place::Live, "", "", "#cache"),
    key("cache", false, "headline_min_input", "integer", Dflt::Value("40000"), Place::Live, "Headline hit% ignores runs below this prompt-token count.", "", "#cache"),
    key("cache", false, "slot_ignore_untracked", "array", Dflt::Unset, Place::Commented, "Untracked tool caches that never count as undelivered work in a pool slot.", "", "#cache"),
    key("worktree", false, "held_slot_release_after", "string", Dflt::Unset, Place::Commented, "", "", "#held-worktree-slots-worktree"),
    key("worktree", false, "held_slot_idle_release", "string", Dflt::Unset, Place::Commented, r#"Opt-in (off when absent): an idle TUI, Telegram or Slack assistant session
holding a slot gives it up after this long without a turn, the same way."#, "", "#held-worktree-slots-worktree"),
    key("update", false, "github_repo", "string", Dflt::Value(r#""rimusz/agent-task-runner""#), Place::Live, "GitHub repo used by `atr upgrade`.", "", "INSTALL.md"),
    key("tui", false, "providers", "array", Dflt::Value("[]"), Place::Commented, "", "", "#useful-keys"),
    key("tui", false, "theme", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#useful-keys"),
    key("handoff", false, "max_bytes", "integer", Dflt::Value("16384"), Place::Live, "", "", "DESIGN.md"),
    key("handoff", false, "include_diff", "bool", Dflt::Value("true"), Place::Live, "", "", "DESIGN.md"),
    key("github", false, "enabled", "bool", Dflt::Value("false"), Place::Live, "", "", "#repos"),
    key("github", false, "cli", "string", Dflt::Value(r#""gh""#), Place::Live, "", "", "#repos"),
    key("github", false, "repo", "string", Dflt::Value(r#""""#), Place::Live, "", "", "#repos"),
    key("github", false, "label", "string", Dflt::Value(r#""for:atr""#), Place::Live, r#"Watch label. Default `for:atr`. Override here or via `/config set github.label`.
Existing configs keep their value; atr never rewrites it.
Unused for polling once [[repo]] entries exist (each has its own label)."#, "", "#repos"),
    key("github", false, "poll_interval", "string", Dflt::Value(r#""60s""#), Place::Live, "", "", "#repos"),
    key("repo", true, "name", "string", Dflt::Required, Place::Commented, "", "", "#repos"),
    key("repo", true, "path", "string", Dflt::Required, Place::Commented, "", "", "#repos"),
    key("repo", true, "github", "string", Dflt::Required, Place::Commented, "", "", "#repos"),
    key("repo", true, "label", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "enabled", "bool", Dflt::Value("true"), Place::Commented, "", "", "#repos"),
    key("repo", true, "branch_prefix", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "base", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "system_prompt_file", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#repos"),
    key("repo", true, "max_parallel", "integer", Dflt::Value("0"), Place::Commented, "", "", "#repos"),
    key("source", true, "kind", "string", Dflt::Required, Place::Commented, "", "", "#inbox-folder"),
    key("source", true, "enabled", "bool", Dflt::Value("true"), Place::Commented, "", "", "#inbox-folder"),
    key("source", true, "dir", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#inbox-folder"),
    key("source", true, "poll_interval", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#inbox-folder"),
    key("shadow", false, "enabled", "bool", Dflt::Value("false"), Place::Live, "", "", "#sources"),
    key("shadow", false, "repo", "string", Dflt::Value(r#""""#), Place::Live, "", "", "#sources"),
    key("shadow", false, "labels", "array", Dflt::Value("[]"), Place::Live, "", "", "#sources"),
    key("shadow", false, "poll_interval", "string", Dflt::Value(r#""60s""#), Place::Live, "", "", "#sources"),
    key("shadow", false, "max_parallel", "integer", Dflt::Value("1"), Place::Live, "", "", "#sources"),
    key("shadow", false, "key_prefix", "string", Dflt::Value(r#""""#), Place::Live, "", "", "#sources"),
    key("shadow", false, "repo_path", "string", Dflt::Value(r#""""#), Place::Live, "Local clone for shadow worktrees. Empty = `{worktree_root}/_src/<repo-name>`.", "", "#sources"),
    key("shadow", false, "gh_token_env", "string", Dflt::Value(r#""ATR_SHADOW_GH_TOKEN""#), Place::Live, "", "", "#sources"),
    key("shadow", false, "verify_mode", "string", Dflt::Value(r#""record""#), Place::Live, "record = store check results without a follow-up. retry = same-session fix turn.", "", "#sources"),
    key("verify", false, "enabled", "bool", Dflt::Value("false"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "only_listed_repos", "bool", Dflt::Value("true"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "timeout", "string", Dflt::Value(r#""15m""#), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "max_retries", "integer", Dflt::Value("1"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "no_shell_extra_retries", "integer", Dflt::Value("1"), Place::Live, "Extra follow-ups for a provider with no shell (OpenCode without allow_shell).", "", "#verify-retries"),
    key("verify", false, "commands", "array", Dflt::Value("[]"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "protect_tests", "bool", Dflt::Value("true"), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "protect_tests_skip_label", "string", Dflt::Value(r#""atr:tests-ok""#), Place::Live, "", "", "#verify-retries"),
    key("verify", false, "test_globs", "array", Dflt::Value("[]"), Place::Live, "", "", "#verify-retries"),
    key("verify.repo", true, "path", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#verify-retries"),
    key("verify.repo", true, "enabled", "bool", Dflt::Value("true"), Place::Commented, "", "", "#verify-retries"),
    key("verify.repo", true, "commands", "array", Dflt::Value("[]"), Place::Commented, "", "", "#verify-retries"),
    key("scratch", false, "drop", "bool", Dflt::Value("true"), Place::Live, "", "", "#scratch-files"),
    key("scratch", false, "revert_docs", "bool", Dflt::Value("true"), Place::Live, "", "", "#scratch-files"),
    key("scratch", false, "scope", "string", Dflt::Value(r#""no_shell""#), Place::Live, "", "", "#scratch-files"),
    key("checklist", false, "enabled", "bool", Dflt::Value("true"), Place::Live, "", "", "DESIGN.md"),
    key("checklist", false, "max_bytes", "integer", Dflt::Value("4096"), Place::Live, "", "", "DESIGN.md"),
    key("telegram", false, "enabled", "bool", Dflt::Value("false"), Place::Live, "", "", "#telegram"),
    key("telegram", false, "bot_token_env", "string", Dflt::Value(r#""ATR_TELEGRAM_TOKEN""#), Place::Live, r#"Bot token is ATR_TELEGRAM_TOKEN in ~/.config/atr/shadow.env (mode 0600).
Never put the token here. Chat ids live only in allowed_chat_ids
(`atr init` / `atr telegram setup` write both)."#, "", "#telegram"),
    key("telegram", false, "allowed_chat_ids", "array", Dflt::Value("[]"), Place::Live, "", "", "#telegram"),
    key("telegram", false, "allowed_user_ids", "array", Dflt::Value("[]"), Place::Live, "Optional. Empty = from.id is checked against allowed_chat_ids.", "", "#telegram"),
    key("telegram", false, "events", "array", Dflt::Value("[]"), Place::Live, r#"Empty = send every task event. Unknown names fail at load.
Example (problems only): events = ["failed", "needs_attention", "stalled"]"#, "", "#telegram"),
    key("telegram", false, "token_file", "string", Dflt::Value(r#""""#), Place::Live, "", "", "#telegram"),
    key("telegram", false, "chat_id_file", "string", Dflt::Value(r#""""#), Place::Live, "", "", "#telegram"),
    key("telegram", false, "prefix", "string", Dflt::Value(r#""atr:""#), Place::Live, "", "", "#telegram"),
    key("telegram", false, "notify_interval", "string", Dflt::Value(r#""20s""#), Place::Live, "", "", "#telegram"),
    key("telegram", false, "alerts", "string", Dflt::Value(r#""""#), Place::Live, r#""all" (default) sends every event that passes `events`. "failures" keeps
only failed, needs_attention, held, and run-time cap alerts with no
resumes left. Both filters apply."#, "", "#telegram"),
    key("telegram", false, "daily_summary", "string", Dflt::Value(r#""""#), Place::Live, r#"Morning digest time: "HH:MM" in display_timezone, or "HH:MM <timezone>".
Empty = off. Example: daily_summary = "04:00 UTC""#, "", "#telegram"),
    key("telegram", false, "host_dir", "string", Dflt::Value(r#""""#), Place::Live, r#"Plain-dir ops workspace for `/add host` (created if missing).
`mini_dir` is still accepted as a deprecated alias."#, "", "#telegram"),
    key("telegram", false, "report_back", "bool", Dflt::Value("false"), Place::Commented, "A task started from a chat reports failures and check-only results back there.", "", "#telegram"),
    key("telegram", false, "model_commands", "bool", Dflt::Value("false"), Place::Commented, r#"/model and /task_model: pick the chat's provider/model and a soft default for
tasks the chat starts (off by default)."#, "", "#telegram"),
    key("telegram.deny", false, "rules", "array", Dflt::Value("[]"), Place::Commented, "", "", "#telegram"),
    key("telegram.deny", false, "wrapper", "bool", Dflt::Value("false"), Place::Commented, "", "", "#telegram"),
    key("notify.tincan", false, "enabled", "bool", Dflt::Value("false"), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "bin", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "default_agent", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "events", "array", Dflt::Value("[]"), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "timeout", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("notify.tincan", false, "urgent", "bool", Dflt::Value("false"), Place::Commented, "", "", "#tincan-task-pings-notifytincan"),
    key("telegram.assistant", false, "enabled", "bool", Dflt::Value("false"), Place::Live, "", "", "#telegram"),
    key("telegram.assistant", false, "provider", "string", Dflt::Value(r#""""#), Place::Live, "Empty (and no `providers` list) = Grok Build first, then the other providers in file order.", "", "#telegram"),
    key("telegram.assistant", false, "timeout", "string", Dflt::Value(r#""10m""#), Place::Live, "", "", "#telegram"),
    key("telegram.assistant", false, "session_max_idle", "string", Dflt::Value(r#""1h""#), Place::Commented, r#"A chat session idle longer than this starts fresh with a short summary. "0" = never by age."#, "", "#telegram"),
    key("telegram.watch", false, "enabled", "bool", Dflt::Value("false"), Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "stuck_after", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "quiet_hours", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "auto_actions", "array", Dflt::Unset, Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "pr_check_interval", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#telegram"),
    key("telegram.watch", false, "max_turns_per_day", "integer", Dflt::Value("0"), Place::Commented, "", "", "#telegram"),
    key("dashboard", false, "enabled", "bool", Dflt::Value("true"), Place::Live, "", "", "#dashboard"),
    key("dashboard", false, "bind", "string", Dflt::Value(r#""127.0.0.1""#), Place::Live, "", "", "#dashboard"),
    key("dashboard", false, "public_url", "string", Dflt::Value(r#""""#), Place::Commented, r#"The link Telegram /ui sends, for example the Tailscale Serve address of the
dashboard. Empty: atr looks for a Tailscale Serve address, then uses the
local one. On a host that also runs a hub service (a hub.toml beside this
file) set it in hub.toml: the dashboard is the hub's, so /ui reads that
file first and this one only when hub.toml has none."#, "", "#dashboard"),
    key("dashboard", false, "worker_page", "bool", Dflt::Value("false"), Place::Commented, r#"Only for `atr serve --role worker`: true keeps this machine's full page at
/machine, on the machine itself only."#, "", "#dashboard"),
    key("hub", false, "enabled", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "intake_labels", "array", Dflt::Value(r#"["atr:go"]"#), Place::Commented, "Labels on an issue that ask the hub for work.", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "coding_labels", "array", Dflt::Value("[]"), Place::Commented, r#"Which of those labels mean what. A label in none of the three lists is a
proof label: the issue is split into an iOS and an Android test run."#, "", "#hub-mode-hub-and-worker"),
    key("hub", false, "research_labels", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "review_labels", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "proof_labels", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "proof_class_label", "string", Dflt::Value(r#""""#), Place::Commented, "A label the hub adds when it hands the issue out. Empty = none.", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "coding_class_label", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "research_class_label", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "review_class_label", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "repos", "array", Dflt::Value("[]"), Place::Commented, r#"[[repo]] names the hub watches. Empty = every enabled [[repo]] with a
GitHub slug."#, "", "#hub-mode-hub-and-worker"),
    key("hub", false, "poll_interval", "string", Dflt::Value(r#""60s""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "status_poll_interval", "string", Dflt::Value(r#""2m""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "retry_once", "bool", Dflt::Value("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "notify_agent", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("labels.<name>", false, "max_tokens", "integer", Dflt::Unset, Place::DocsOnly, "", "", "#per-task-kill-switch"),
    key("labels.<name>", false, "max_cost_usd", "float", Dflt::Unset, Place::DocsOnly, "", "", "#per-task-kill-switch"),
    key("labels.<name>", false, "max_turns_total", "integer", Dflt::Unset, Place::DocsOnly, "", "", "#per-task-kill-switch"),
    key("labels.<name>", false, "max_repeated_failures", "integer", Dflt::Unset, Place::DocsOnly, "", "", "#per-task-kill-switch"),
    key("provider", true, "max_tokens", "integer", Dflt::Unset, Place::DocsOnly, "", "", "#per-task-kill-switch"),
    key("provider", true, "max_cost_usd", "float", Dflt::Unset, Place::DocsOnly, "", "", "#per-task-kill-switch"),
    key("provider", true, "max_turns_total", "integer", Dflt::Unset, Place::DocsOnly, "", "", "#per-task-kill-switch"),
    key("provider", true, "max_repeated_failures", "integer", Dflt::Unset, Place::DocsOnly, "", "", "#per-task-kill-switch"),
    key("hub", false, "review_status_prefix", "string", Dflt::Value(r#""atr""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "listen_agent", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "audit_comment", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "ack_timeout", "string", Dflt::Value(r#""3m""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "cycle_max_age", "string", Dflt::Value(r#""6h""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "placement", "bool", Dflt::Value("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "placement_max_load", "float", Dflt::Value("0.85"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "upgrade_hold", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "command_token_file", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "assistant_worker", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "assistant_hosts", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "assistant_move_after", "string", Dflt::Value(r#""60s""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "pr_watch", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "pr_watch_interval", "string", Dflt::Value(r#""5m""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "pr_watch_quiet_after", "string", Dflt::Value(r#""120m""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub", false, "pr_watch_max_tries", "integer", Dflt::Value("2"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "name", "string", Dflt::Required, Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "label", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "status_url", "string", Dflt::Value(r#""""#), Place::Commented, r#"The address of that worker's /status. On the hub's own host this is the
worker service on loopback. No token."#, "", "#hub-mode-hub-and-worker"),
    key("worker", true, "local", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "capabilities", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "preferred_capabilities", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "proof", "bool", Dflt::Value("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "daytime_only", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "window", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "timezone", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "weekends", "bool", Dflt::Value("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "aliases", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "runner_lock", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "enabled", "bool", Dflt::Value("true"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "drain", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("worker", true, "hold", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.allowed_workers", false, r#""owner/<repo>""#, "", Dflt::Unset, Place::Placeholder, "", "", "#hub-mode-hub-and-worker"),
    key("hub.allowed_workers", false, "coding", "array", Dflt::Unset, Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.author_agents", false, r#""<login>""#, "", Dflt::Unset, Place::Placeholder, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.coding", false, "cores", "float", Dflt::Unset, Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.coding", false, "memory_mb", "integer", Dflt::Unset, Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.proof", false, "cores", "float", Dflt::Unset, Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.proof", false, "memory_mb", "integer", Dflt::Unset, Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.research", false, "cores", "float", Dflt::Unset, Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.cost.research", false, "memory_mb", "integer", Dflt::Unset, Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "enabled", "bool", Dflt::Unset, Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "spark_provider", "string", Dflt::Value(r#""spark""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "quota_threshold", "float", Dflt::Value("0.9"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "easy_labels", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "normal_labels", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router", false, "hard_labels", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router.tiers", false, "easy", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router.tiers", false, "normal", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub.router.tiers", false, "hard", "array", Dflt::Value("[]"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("shared_config", false, "serve", "bool", Dflt::Value("false"), Place::Commented, "", "", "#shared-config-shared_config"),
    key("shared_config", false, "hub_url", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#shared-config-shared_config"),
    key("shared_config", false, "worker", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#shared-config-shared_config"),
    key("shared_config", false, "poll_interval", "string", Dflt::Value(r#""60s""#), Place::Commented, "", "", "#shared-config-shared_config"),
    key("hub_report", false, "hub_url", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub_report", false, "worker", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub_report", false, "heartbeat_interval", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub_report", false, "command_token_file", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("hub_report", false, "trust_plain_http", "bool", Dflt::Value("false"), Place::Commented, "", "", "#hub-mode-hub-and-worker"),
    key("prompt_alert", false, "enabled", "bool", Dflt::Value("false"), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("prompt_alert", false, "interval", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("prompt_alert", false, "login_check", "bool", Dflt::Value("false"), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("prompt_alert", false, "login_interval", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("prompt_alert", false, "login_warn_before", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#worker-human-prompt-and-cli-login-health-checks-prompt_alert"),
    key("upgrade", false, "follow_hub", "bool", Dflt::Value("false"), Place::Commented, "", "", "#follow-the-hubs-version-upgrade-follow_hub"),
    key("log", false, "path", "string", Dflt::Value(r#""""#), Place::Live, r#"Rotated by size and count. `atr logs` reads this path.
macOS LaunchAgent: prefer ~/Library/Logs/atr/atr.log (atr init sets that)."#, "", "#service-stderr-file"),
    key("log", false, "max_bytes", "string", Dflt::Value(r#""5m""#), Place::Live, "", "", "#service-stderr-file"),
    key("log", false, "keep", "integer", Dflt::Value("5"), Place::Live, "", "", "#service-stderr-file"),
    key("retry", false, "enabled", "bool", Dflt::Value("true"), Place::Live, "", "", "#transient-retries"),
    key("retry", false, "max_attempts", "integer", Dflt::Value("4"), Place::Live, "", "", "#transient-retries"),
    key("retry", false, "backoff", "array", Dflt::Value(r#"["1m", "2m", "4m", "8m"]"#), Place::Live, "", "", "#transient-retries"),
    key("restart", false, "resume", "bool", Dflt::Value("true"), Place::Live, "", "", "#serve-restart-recovery"),
    key("selfheal", false, "enabled", "bool", Dflt::Value("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "reap", "bool", Dflt::Value("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "settle", "bool", Dflt::Value("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "cleanup", "bool", Dflt::Value("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "check", "bool", Dflt::Value("true"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "interval", "string", Dflt::Value(r#""30s""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "check_interval", "string", Dflt::Value(r#""5m""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "stuck_timeout", "string", Dflt::Value(r#""10m""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "artifact_age", "string", Dflt::Value(r#""14d""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "slot_grace", "string", Dflt::Value(r#""2m""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "disk_min_mb", "integer", Dflt::Value("512"), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "health_dir", "string", Dflt::Value(r#""~/.local/state/atr""#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "lock_files", "array", Dflt::Value(r#"["~/.local/state/m1-runner.lock"]"#), Place::Live, "", "", "#self-heal"),
    key("selfheal", false, "prune_dirs", "array", Dflt::Value("[]"), Place::Commented, "", "", "#self-heal"),
    key("selfheal", false, "summary_names", "array", Dflt::Value(r#"["summary.md"]"#), Place::Live, "", "", "#self-heal"),
    key("labels.<name>", false, "run_timeout", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#run-wall-clock-cap"),
    key("labels.<name>", false, "stall_resumes", "integer", Dflt::Unset, Place::Commented, "", "", "#run-wall-clock-cap"),
    key("labels.<name>", false, "notify_agent", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#run-wall-clock-cap"),
    key("host", false, "enabled", "bool", Dflt::Value("true"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_load", "float", Dflt::Value("0.85"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "min_memory_mb", "integer", Dflt::Value("512"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "settle", "string", Dflt::Value(r#""30s""#), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_total", "integer", Dflt::Value("0"), Place::Live, r#"How many tasks run at once on this host, by kind. `0` = no cap (only the
load/memory gate above limits starts). A task over a cap stays queued.
`max_total` is testing + coding; research has its own cap. `max_heavy`
counts coding runs, proof lanes that boot a simulator or emulator, plus
live external heavy-job markers. Set these on every host that runs tasks;
`atr doctor` shows them as `host slots`."#, "", "#host-resource-gate"),
    key("host", false, "max_testing", "integer", Dflt::Value("0"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_coding", "integer", Dflt::Value("0"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_research", "integer", Dflt::Value("0"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "max_heavy", "integer", Dflt::Value("0"), Place::Live, "", "", "#host-resource-gate"),
    key("host", false, "adaptive", "bool", Dflt::Value("false"), Place::Commented, r#"Opt-in: on an idle host let testing + coding go above max_total, up to
max_total_adaptive, while load per core < adaptive_max_load and available
memory >= adaptive_min_available_pct of the RAM (and memory pressure is
not warn/critical). See docs/CONFIG.md, "Adaptive admission"."#, "", "#host-resource-gate"),
    key("host", false, "max_total_adaptive", "integer", Dflt::Value("0"), Place::Commented, "", "", "#host-resource-gate"),
    key("host", false, "adaptive_max_load", "float", Dflt::Value("0.5"), Place::Commented, "", "", "#host-resource-gate"),
    key("host", false, "adaptive_min_available_pct", "integer", Dflt::Value("30"), Place::Commented, "", "", "#host-resource-gate"),
    key("gc", false, "daily", "string", Dflt::Value(r#""03:00""#), Place::Live, r#"Local HH:MM in display_timezone. "" or "off" disables automatic gc in
serve. gc never removes undelivered work: `atr gc --dry-run` shows what a
run would remove and what it keeps. See docs/CONFIG.md, "Cleanup"."#, "", "#cleanup-gc"),
    key("gc", false, "on_task_end", "string", Dflt::Value(r#""delivered""#), Place::Live, r#"A task's own worktree when the task ends: "delivered" removes it when it
is clean and its work is pushed, "save" also saves a failed task's
leftovers under refs/atr/leftover/ first, "off" keeps it."#, "", "#cleanup-gc"),
    key("gc", false, "worktree_retention", "string", Dflt::Value(r#""14d""#), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "shadow_min_age", "string", Dflt::Value(r#""7d""#), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "pool_idle_days", "integer", Dflt::Value("7"), Place::Live, "Remove a clean pool slot nothing holds after this many unused days (0 = never).", "", "#cleanup-gc"),
    key("gc", false, "pool_clean", "array", Dflt::Value(r#"["target"]"#), Place::Live, "Build output (git-ignored files only) removed from idle pool slots.", "", "#cleanup-gc"),
    key("gc", false, "pool_git_gc", "bool", Dflt::Value("true"), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "min_free_gb", "integer", Dflt::Value("0"), Place::Live, "Run gc at once when worktree_root has less free space than this (0 = off).", "", "#cleanup-gc"),
    key("gc", false, "warn_size_gb", "integer", Dflt::Value("20"), Place::Live, "`atr doctor` warns when worktree_root holds more than this (0 = off).", "", "#cleanup-gc"),
    key("gc", false, "event_retention", "string", Dflt::Value(r#""30d""#), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "run_retention", "string", Dflt::Value(r#""30d""#), Place::Live, "", "", "#cleanup-gc"),
    key("gc", false, "session_files", "bool", Dflt::Value("false"), Place::Live, "", "", "#cleanup-gc"),
    key("provider", true, "name", "string", Dflt::Required, Place::Live, "", "", "#provider-capabilities"),
    key("provider", true, "kind", "string", Dflt::Required, Place::Live, "", "", "#provider-capabilities"),
    key("provider", true, "enabled", "bool", Dflt::Value("true"), Place::Live, "", "", "#provider-capabilities"),
    key("provider", true, "cache_window", "string", Dflt::Value(r#""""#), Place::Commented, "cli, args, permission_mode, reported_usage come from kind.", "", "#provider-capabilities"),
    key("provider", true, "system_prompt_flag", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "keep_alive", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "keepwarm", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "keepwarm_max_pings", "integer", Dflt::Unset, Place::Commented, "                               # resumable session before its 1h prompt cache expires", "", "#provider-capabilities"),
    key("provider", true, "plugin", "bool", Dflt::Value("false"), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "config_overrides", "array", Dflt::Unset, Place::Commented, "Optional model (CLI default if omitted). Override ChatGPT-plan routing if needed:", "", "#provider-capabilities"),
    key("provider", true, "fallback_models", "array", Dflt::Unset, Place::Commented, r#"# Antigravity CLI: stream-json in and out, prompt is a stdin user event,
# --dangerously-skip-permissions, resume --conversation. Sign in with `agy`.
# After a Gemini quota limit, retry on these models before cooling agy.
# Omit the key for this default; set [] to disable."#, "", "#provider-capabilities"),
    key("provider", true, "preset", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider", true, "model", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#provider-capabilities"),
    key("provider.quota", true, "window", "string", Dflt::Required, Place::Commented, "", "", "#plan-usage-read-only"),
    key("provider.quota", true, "budget", "float", Dflt::Required, Place::Commented, "", "", "#plan-usage-read-only"),
    key("provider.quota", true, "unit", "string", Dflt::Value("\"usd\""), Place::Commented, "", "", "#plan-usage-read-only"),
    key("provider.quota", true, "threshold", "float", Dflt::Value("0.85"), Place::Commented, "", "", "#plan-usage-read-only"),
    key("proof", false, "app_repos", "array", Dflt::Value("[]"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "standing_approval", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "scope_file", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "simulator_idle_shutdown_minutes", "integer", Dflt::Value("20"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "emulator_idle_shutdown_minutes", "integer", Dflt::Value("20"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "loop_count_fast", "integer", Dflt::Value("0"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "loop_count_slow", "integer", Dflt::Value("3"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof", false, "loop_minutes_threshold", "integer", Dflt::Value("10"), Place::Commented, "", "", "#loop-count-by-cost-proof-loop_count_"),
    key("proof.repo.<name>", false, "config_only_globs", "array", Dflt::Value("[]"), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "config_only_loop_flows", "array", Dflt::Value("[]"), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "carry_over", "bool", Dflt::Value("false"), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "preflight", "bool", Dflt::Value("false"), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "env_file", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "ios_bundle_id", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "android_package", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("proof.repo.<name>", false, "e2e_dir", "string", Dflt::Value(r#""""#), Place::Commented, "", "", "#per-app-repo-proofreponame"),
    key("telegram.assistant", false, "providers", "array", Dflt::Value("[]"), Place::DocsOnly, "", "", "#telegram"),
    key("telegram.agent", false, "enabled", "bool", Dflt::Value("false"), Place::DocsOnly, "", "", "#telegram"),
    key("telegram.agent", false, "owner", "array", Dflt::Value("[]"), Place::DocsOnly, "", "", "#telegram"),
    key("telegram", false, "bot", "array", Dflt::Value("[]"), Place::DocsOnly, "", "", "#assistant-roster"),
    key("telegram.bot", true, "name", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#assistant-roster"),
    key("telegram.bot", true, "persona_file", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#assistant-roster"),
    key("telegram.bot", true, "memory_dir", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#assistant-roster"),
    key("telegram.bot", true, "telegram_chats", "array", Dflt::Value("[]"), Place::DocsOnly, "", "", "#assistant-roster"),
    key("telegram.bot", true, "slack_channels", "array", Dflt::Value("[]"), Place::DocsOnly, "", "", "#assistant-roster"),
    key("telegram.bot", true, "token_env", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#assistant-roster"),
    key("telegram.bot", true, "token_file", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#assistant-roster"),
    key("telegram.bot", true, "provider", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#assistant-roster"),
    key("telegram.bot", true, "escalation", "table", Dflt::Value("{}"), Place::DocsOnly, "", "", "#escalation-rules"),
    key("telegram.bot", true, "daily_turns", "integer", Dflt::Value("0"), Place::DocsOnly, "", "", "#per-bot-daily-budgets"),
    key("telegram.bot", true, "daily_tokens", "integer", Dflt::Value("0"), Place::DocsOnly, "", "", "#per-bot-daily-budgets"),
    key("telegram.bot", true, "daily_tasks", "integer", Dflt::Value("0"), Place::DocsOnly, "", "", "#per-bot-daily-budgets"),
    key("telegram.bot_messages", false, "enabled", "bool", Dflt::Value("true"), Place::DocsOnly, "", "", "#messages-between-bots"),
    key("telegram.bot_messages", false, "max_hops", "integer", Dflt::Value("4"), Place::DocsOnly, "", "", "#messages-between-bots"),
    key("telegram.bot_messages", false, "max_messages", "integer", Dflt::Value("8"), Place::DocsOnly, "", "", "#messages-between-bots"),
    key("telegram.items", false, "enabled", "bool", Dflt::Value("false"), Place::DocsOnly, "", "", "#telegram"),
    key("telegram.automations", false, "enabled", "bool", Dflt::Value("false"), Place::DocsOnly, "", "", "#telegram"),
    key("telegram.automations", false, "pr_check_interval", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#telegram"),
    key("telegram.suggestions", false, "enabled", "bool", Dflt::Value("false"), Place::DocsOnly, "", "", "#telegram"),
    key("telegram.suggestions", false, "every", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#telegram"),
    key("telegram.suggestions", false, "focus", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#telegram"),
    key("telegram.suggestions", false, "max_turns_per_day", "integer", Dflt::Value("0"), Place::DocsOnly, "", "", "#telegram"),
    key("telegram.skills", false, "enabled", "bool", Dflt::Value("false"), Place::DocsOnly, "", "", "#telegram"),
    key("slack", false, "enabled", "bool", Dflt::Value("false"), Place::DocsOnly, "", "", "#slack-slack"),
    key("slack", false, "word_commands", "bool", Dflt::Value("false"), Place::DocsOnly, "", "", "#slack-slack"),
    key("slack", false, "mention_channels", "array", Dflt::Value("[]"), Place::DocsOnly, "", "", "#slack-slack"),
    key("lessons", false, "enabled", "bool", Dflt::Value("false"), Place::DocsOnly, "", "", "#lessons"),
    key("lessons", false, "provider", "string", Dflt::Value(r#""""#), Place::DocsOnly, "", "", "#lessons"),
    key("lessons", false, "ttl", "string", Dflt::Value(r#""30d""#), Place::DocsOnly, "", "", "#lessons"),
    key("selfcheck", false, "enabled", "bool", Dflt::Value("true"), Place::DocsOnly, "", "", "#self-check-selfcheck"),
    key("swarm_awareness", false, "enabled", "bool", Dflt::Value("false"), Place::DocsOnly, "", "", "#swarm-awareness"),
    key("verify", false, "pass_env", "array", Dflt::Value("[]"), Place::DocsOnly, "", "Verify environment", "#verify-environment"),
    key("repo", true, "pr_watch", "bool", Dflt::Unset, Place::DocsOnly, "", "", "#repos"),
    key("provider", true, "keepwarm_min_tokens", "integer", Dflt::Unset, Place::DocsOnly, "", "", "#provider-capabilities"),
    key("", false, "allowed_hosts", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("", false, "desktop_check", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("", false, "liveness_paths", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("cache", false, "avoidable_miss_warn_rate", "float", Dflt::Value("0.25"), Place::Unlisted, "", "", ""),
    key("source", true, "max_bytes", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("repo", true, "lessons", "bool", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("repo", true, "notify_agent", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("repo", true, "owner", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("preset", true, "name", "string", Dflt::Required, Place::Unlisted, "", "", ""),
    key("preset", true, "kind", "string", Dflt::Required, Place::Unlisted, "", "", ""),
    key("preset", true, "model", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("preset", true, "cli", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("notify", false, "command", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("notify", false, "timeout", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("notify", false, "human_classes", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("selfcheck", false, "fix", "bool", Dflt::Value("true"), Place::Unlisted, "", "", ""),
    key("selfcheck", false, "alert", "bool", Dflt::Value("true"), Place::Unlisted, "", "", ""),
    key("selfcheck", false, "interval", "string", Dflt::Value(r#""10m""#), Place::Unlisted, "", "", ""),
    key("selfcheck", false, "stall_after", "string", Dflt::Value(r#""30m""#), Place::Unlisted, "", "", ""),
    key("selfcheck", false, "held_after", "string", Dflt::Value(r#""10m""#), Place::Unlisted, "", "", ""),
    key("selfcheck", false, "assign_after", "string", Dflt::Value(r#""30m""#), Place::Unlisted, "", "", ""),
    key("selfcheck", false, "slot_idle", "string", Dflt::Value(r#""1h""#), Place::Unlisted, "", "", ""),
    key("host", false, "min_testing_memory_mb", "integer", Dflt::Value("0"), Place::Unlisted, "", "", ""),
    key("host", false, "max_memory_pressure", "string", Dflt::Value(r#""off""#), Place::Unlisted, "", "", ""),
    key("host", false, "min_memory_free_pct", "integer", Dflt::Value("0"), Place::Unlisted, "", "", ""),
    key("host", false, "max_swap_used_mb", "integer", Dflt::Value("0"), Place::Unlisted, "", "", ""),
    key("host", false, "gate_cooldown", "string", Dflt::Value(r#""0s""#), Place::Unlisted, "", "", ""),
    key("host", false, "runner_lock_path", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("host", false, "external_jobs_dir", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("host", false, "external_job_ttl", "string", Dflt::Value(r#""6h""#), Place::Unlisted, "", "", ""),
    key("host", false, "build_jobs", "integer", Dflt::Value("0"), Place::Unlisted, "", "", ""),
    key("host", false, "build_jobs_load", "float", Dflt::Value("0.7"), Place::Unlisted, "", "", ""),
    key("host", false, "nice", "integer", Dflt::Value("0"), Place::Unlisted, "", "", ""),
    key("host", false, "verify_wait", "string", Dflt::Value(r#""5m""#), Place::Unlisted, "", "", ""),
    key("labels.<name>", false, "overflow_on_cap", "bool", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("labels.<name>", false, "liveness_paths", "array", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("labels.<name>", false, "providers", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("labels.<name>", false, "strict", "bool", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("labels.<name>", false, "priority", "integer", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("labels.<name>", false, "output", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("github", false, "coding_labels", "array", Dflt::Value(r#"["atr:code"]"#), Place::Unlisted, "", "", ""),
    key("github", false, "coding_output", "string", Dflt::Value(r#""pr""#), Place::Unlisted, "", "", ""),
    key("telegram", false, "api_base", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram", false, "stream_drafts", "bool", Dflt::Value("false"), Place::Unlisted, "", "", ""),
    key("telegram", false, "mini_dir", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.deny", false, "protected_branches", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("telegram.skills", false, "dir", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.agent", false, "name", "string", Dflt::Value(r#""atr""#), Place::Unlisted, "", "", ""),
    key("telegram.agent", false, "personality", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.agent", false, "persona_file", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.agent", false, "allow_issue_labels", "bool", Dflt::Value("false"), Place::Unlisted, "", "", ""),
    key("telegram.agent", false, "status_inject_chars", "integer", Dflt::Value("4000"), Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "enabled", "bool", Dflt::Value("false"), Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "dir", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "max_inject_chars", "integer", Dflt::Value("12000"), Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "facts_inject_chars", "integer", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "log_inject_chars", "integer", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "context_inject_chars", "integer", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "context_digest_chars", "integer", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "log_days", "integer", Dflt::Value("7"), Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "context_files", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("telegram.agent.memory", false, "context_digest_files", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("telegram.agent.shared_brain", false, "source", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.agent.shared_brain", false, "branch", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.agent.shared_brain", false, "subdir", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.agent.shared_brain", false, "interval", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.agent.shared_brain", false, "inject_chars", "integer", Dflt::Value("0"), Place::Unlisted, "", "", ""),
    key("telegram.agent.owner", true, "name", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("telegram.agent.owner", true, "telegram", "integer", Dflt::Value("0"), Place::Unlisted, "", "", ""),
    key("telegram.agent.owner", true, "slack", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("slack", false, "bot_token_env", "string", Dflt::Value(r#""ATR_SLACK_BOT_TOKEN""#), Place::Unlisted, "", "", ""),
    key("slack", false, "app_token_env", "string", Dflt::Value(r#""ATR_SLACK_APP_TOKEN""#), Place::Unlisted, "", "", ""),
    key("slack", false, "allowed_user_ids", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("slack", false, "events", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("slack", false, "prefix", "string", Dflt::Value(r#""atr:""#), Place::Unlisted, "", "", ""),
    key("slack", false, "daily_summary", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("slack", false, "api_base", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("slack.alerts", false, "channel", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("slack.alerts", false, "mode", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "cli", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "expected_version", "string", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("provider", true, "version_args", "array", Dflt::Value(r#"["--version"]"#), Place::Unlisted, "", "", ""),
    key("provider", true, "model_flag", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "max_parallel", "integer", Dflt::Value("1"), Place::Unlisted, "", "", ""),
    key("provider", true, "cooldown_after_limit", "string", Dflt::Value(r#""30m""#), Place::Unlisted, "", "", ""),
    key("provider", true, "degraded_after_stall", "string", Dflt::Value(r#""2m""#), Place::Unlisted, "", "", ""),
    key("provider", true, "heartbeat_timeout", "string", Dflt::Value(r#""10m""#), Place::Unlisted, "", "", ""),
    key("provider", true, "run_timeout", "string", Dflt::Value(r#""90m""#), Place::Unlisted, "", "", ""),
    key("provider", true, "resume_flag", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "session_id_flag", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "cwd_flag", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "permission_mode", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "permission_mode_flag", "string", Dflt::Value(r#""--permission-mode""#), Place::Unlisted, "", "", ""),
    key("provider", true, "prompt_mode", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "prompt_file_prefix", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "profile", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "sandbox", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "args", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("provider", true, "extra_args", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("provider", true, "extra_config", "array", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("provider", true, "reported_usage", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "max_turns", "integer", Dflt::Value("0"), Place::Unlisted, "", "", ""),
    key("provider", true, "skip_at", "float", Dflt::Value("0.9"), Place::Unlisted, "", "", ""),
    key("provider", true, "reported_usage_interval", "string", Dflt::Value(r#""10m""#), Place::Unlisted, "", "", ""),
    key("provider", true, "reported_usage_timeout", "string", Dflt::Value(r#""20s""#), Place::Unlisted, "", "", ""),
    key("provider", true, "keepwarm_ttl", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider", true, "capabilities", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("provider", true, "allow_shell", "bool", Dflt::Value("false"), Place::Unlisted, "", "", ""),
    key("provider", true, "native_agents_md", "bool", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("provider.health", false, "startup_timeout", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider.health", false, "heartbeat_timeout", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("provider.health", false, "stall_resumes", "integer", Dflt::Unset, Place::Unlisted, "", "", ""),
    key("provider.health", false, "unhealthy_cooldown", "string", Dflt::Value(r#""""#), Place::Unlisted, "", "", ""),
    key("verify", false, "max_output_bytes", "integer", Dflt::Value("65536"), Place::Unlisted, "", "", ""),
    key("verify.repo", true, "test_globs", "array", Dflt::Value("[]"), Place::Unlisted, "", "", ""),
    key("lessons", false, "max_entries", "integer", Dflt::Value("20"), Place::Unlisted, "", "", ""),
    key("lessons", false, "max_bytes", "string", Dflt::Value(r#""4k""#), Place::Unlisted, "", "", ""),
    key("lessons", false, "on", "array", Dflt::Value(r#"["task_timeout", "run_timeout", "stalled", "verify_failed", "verify_retry_passed", "tests_modified", "needs_attention", "review_request_changes"]"#), Place::Unlisted, "", "", ""),
    key("swarm_awareness", false, "opt_out_label", "string", Dflt::Value(r#""atr:no-swarm""#), Place::Unlisted, "", "", ""),
    key("swarm_awareness", false, "check_interval", "string", Dflt::Value(r#""15s""#), Place::Unlisted, "", "", ""),
    key("swarm_awareness", false, "rate_limit", "string", Dflt::Value(r#""5m""#), Place::Unlisted, "", "", ""),
    key("swarm_awareness", false, "max_notes", "integer", Dflt::Value("5"), Place::Unlisted, "", "", ""),
    key("hub", false, "author_agents", "table", Dflt::Value("{}"), Place::Unlisted, "", "", ""),
    key("hub", false, "allowed_workers", "table", Dflt::Value("{}"), Place::Unlisted, "", "", ""),
    key("github", false, "tokens", "table", Dflt::Value("{}"), Place::Unlisted, "", "", ""),
];
