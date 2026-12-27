use super::*;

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
    /// Extra models tried, in order, after `model` hits a family quota.
    /// Empty disables the chain. For `kind = "agy"` an omitted config key
    /// fills [`crate::model_fallback::AGY_DEFAULT_FALLBACK`].
    pub fallback_models: Vec<String>,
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
    /// The CLI loads `AGENTS.md` itself; atr's stable prefix leaves it out (#627).
    pub native_agents_md: bool,
    /// Default kill-switch limits for tasks on this provider (#665).
    pub kill_switch: crate::kill_switch::Limits,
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

/// Resolved run-cap policy for one task on one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapPolicy {
    pub run_timeout: Duration,
    pub stall_resumes: u32,
    pub overflow_on_cap: bool,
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

    pub(super) fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "usd" | "dollars" | "dollar" | "cost" => Ok(QuotaUnit::Usd),
            "tokens" | "token" => Ok(QuotaUnit::Tokens),
            "runs" | "run" => Ok(QuotaUnit::Runs),
            other => bail!("quota unit {other:?} must be usd, tokens, or runs"),
        }
    }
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

pub(super) fn fill_string(configured: String, kind_val: &str) -> String {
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

pub(super) fn fill_model_from_preset(
    configured: String,
    preset: &str,
    presets: &[Preset],
) -> String {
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
