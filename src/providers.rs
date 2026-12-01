use crate::config::Provider;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageNumbers {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost_usd: Option<f64>,
}

/// Subscription CLIs with no dollar figure are `plan`; a reported estimate is `est`.
pub fn usage_cost_kind(cost_usd: Option<f64>) -> &'static str {
    if cost_usd.is_some() {
        "est"
    } else {
        "plan"
    }
}

impl UsageNumbers {
    pub fn merge(&mut self, other: &UsageNumbers) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.cost_usd = match (self.cost_usd, other.cost_usd) {
            (Some(a), Some(b)) => Some(a + b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedEvent {
    Heartbeat,
    Session(String),
    Usage {
        usage: UsageNumbers,
        raw: Value,
        result_text: Option<String>,
        is_error: bool,
    },
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    Limit,
    Auth,
    Server,
    Unavailable,
    Other,
}

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub stdin_text: Option<String>,
    /// Extra environment for the child (e.g. OpenCode's permission overlay).
    pub env: Vec<(String, String)>,
}

pub fn build_command(
    p: &Provider,
    worktree: &Path,
    prompt_path: &Path,
    prompt: &str,
    session: Option<&str>,
    new_session: bool,
) -> Result<CommandSpec> {
    build_command_opts(
        p,
        worktree,
        prompt_path,
        prompt,
        session,
        new_session,
        None,
        None,
    )
}

/// `fork_from` is the original Grok session to `-r` when retrying via
/// `--fork-session -s <new uuid>` so the original is not overwritten.
pub fn build_command_opts(
    p: &Provider,
    worktree: &Path,
    prompt_path: &Path,
    prompt: &str,
    session: Option<&str>,
    new_session: bool,
    fork_from: Option<&str>,
    system_prompt: Option<&Path>,
) -> Result<CommandSpec> {
    if p.kind == "codex" {
        return build_codex(p, worktree, prompt_path, prompt, session, system_prompt);
    }
    if p.kind == "opencode" {
        return build_opencode(
            p,
            worktree,
            prompt_path,
            session,
            new_session,
            system_prompt,
        );
    }
    if p.kind == "agy" {
        return build_agy(p, worktree, prompt, session);
    }

    let mut args = p.args.clone();
    if !p.model.is_empty() && !p.model_flag.is_empty() {
        args.push(p.model_flag.clone());
        args.push(p.model.clone());
    }
    if let Some(old) = fork_from.filter(|s| !s.is_empty()) {
        if let Some(new_id) = session {
            args.push("-r".into());
            args.push(old.to_string());
            args.push("--fork-session".into());
            args.push("-s".into());
            args.push(new_id.to_string());
        }
    } else if let Some(sid) = session {
        if new_session && !p.session_id_flag.is_empty() {
            args.push(p.session_id_flag.clone());
            args.push(sid.to_string());
        } else if !new_session && !p.resume_flag.is_empty() {
            args.push(p.resume_flag.clone());
            args.push(sid.to_string());
        }
    }
    if !p.permission_mode.is_empty() {
        let flag = if p.permission_mode_flag.is_empty() {
            "--permission-mode"
        } else {
            p.permission_mode_flag.as_str()
        };
        args.push(flag.into());
        args.push(p.permission_mode.clone());
    }
    if !p.cwd_flag.is_empty() {
        args.push(p.cwd_flag.clone());
        args.push(worktree.display().to_string());
    }
    args.extend(p.extra_args.iter().cloned());
    attach_system_prompt(p, &mut args, system_prompt)?;
    if p.kind == "grok" && !args.iter().any(|a| a == "--max-turns") {
        let n = crate::config::Config::worker_max_turns(p);
        args.push("--max-turns".into());
        args.push(n.to_string());
    }
    for ov in &p.config_overrides {
        args.push("-c".into());
        args.push(ov.clone());
    }

    let stdin_text = attach_prompt(p, &mut args, prompt_path, prompt);

    Ok(CommandSpec {
        program: p.cli.clone(),
        args,
        cwd: worktree.to_path_buf(),
        stdin_text,
        env: Vec::new(),
    })
}

/// Best-effort confinement for `--dir` workspaces. Codex already sandboxes
/// with `-s`; Claude gets `--add-dir` so the folder is an explicit allowlist
/// even if the CLI would otherwise walk up to a git root. Grok passes
/// `--cwd`; OpenCode runs with the folder as its cwd. Gemini gets
/// `--include-directories`. This is not a hard jail.
pub fn apply_dir_confinement(p: &Provider, spec: &mut CommandSpec, dir: &Path) {
    match p.kind.as_str() {
        "claude" if !spec.args.iter().any(|a| a == "--add-dir") => {
            spec.args.push("--add-dir".into());
            spec.args.push(dir.display().to_string());
        }
        "codex" if !spec.args.iter().any(|a| a == "-s") => {
            spec.args.push("-s".into());
            spec.args.push(if p.sandbox.is_empty() {
                "workspace-write".into()
            } else {
                p.sandbox.clone()
            });
        }
        "gemini" if !spec.args.iter().any(|a| a == "--include-directories") => {
            spec.args.push("--include-directories".into());
            spec.args.push(dir.display().to_string());
        }
        // https://antigravity.google/docs/cli/reference/ (`--add-dir`, repeatable)
        "agy" if !spec.args.iter().any(|a| a == "--add-dir") => {
            spec.args.push("--add-dir".into());
            spec.args.push(dir.display().to_string());
        }
        _ => {}
    }
}

/// Antigravity CLI headless turn.
///
/// `--input-format stream-json` reads prompts only from stdin. A `-p` argument
/// is dropped. One `user` event is one turn.
/// https://antigravity.google/docs/cli/headless
fn build_agy(
    p: &Provider,
    worktree: &Path,
    prompt: &str,
    session: Option<&str>,
) -> Result<CommandSpec> {
    let mut args = p.args.clone();
    if !args.iter().any(|a| a == "--output-format") {
        args.push("--output-format".into());
        args.push("stream-json".into());
    }
    if !args.iter().any(|a| a == "--input-format") {
        args.push("--input-format".into());
        args.push("stream-json".into());
    }
    if !p.model.is_empty() && !p.model_flag.is_empty() {
        args.push(p.model_flag.clone());
        args.push(p.model.clone());
    }
    if let Some(sid) = session.filter(|s| !s.is_empty()) {
        let flag = if p.resume_flag.is_empty() {
            "--conversation"
        } else {
            p.resume_flag.as_str()
        };
        args.push(flag.into());
        args.push(sid.to_string());
    }
    args.extend(p.extra_args.iter().cloned());
    let stdin_text = serde_json::json!({
        "event": "user",
        "message": { "content": prompt }
    })
    .to_string();
    Ok(CommandSpec {
        program: p.cli.clone(),
        args,
        cwd: worktree.to_path_buf(),
        stdin_text: Some(stdin_text),
        env: Vec::new(),
    })
}

/// codex-cli config key that replaces the model's base instructions.
pub const CODEX_INSTRUCTIONS_KEY: &str = "model_instructions_file";

/// True when a `-c` override already sets Codex's base instructions.
fn codex_overrides_instructions(overrides: &[String]) -> bool {
    overrides.iter().any(|ov| {
        ov.split_once('=')
            .is_some_and(|(k, _)| k.trim() == CODEX_INSTRUCTIONS_KEY)
    })
}

fn build_codex(
    p: &Provider,
    worktree: &Path,
    prompt_path: &Path,
    prompt: &str,
    session: Option<&str>,
    system_prompt: Option<&Path>,
) -> Result<CommandSpec> {
    let mut args = Vec::new();
    if let Some(sid) = session {
        args.push("exec".into());
        args.push("resume".into());
        args.push(sid.to_string());
        args.push("--json".into());
        args.push("--skip-git-repo-check".into());
    } else {
        args.push("exec".into());
        args.push("--json".into());
        // `dir` and `none` workspaces are not git repos (or not trusted);
        // without this codex exits 1 before reading the prompt.
        args.push("--skip-git-repo-check".into());
        args.push("-C".into());
        args.push(worktree.display().to_string());
        if !p.sandbox.is_empty() {
            args.push("-s".into());
            args.push(p.sandbox.clone());
        }
    }
    if !p.model.is_empty() {
        let flag = if p.model_flag.is_empty() {
            "-m"
        } else {
            p.model_flag.as_str()
        };
        args.push(flag.into());
        args.push(p.model.clone());
    }
    if !p.profile.is_empty() {
        args.push("--profile".into());
        args.push(p.profile.clone());
    }
    args.extend(p.args.iter().cloned());
    args.extend(p.extra_args.iter().cloned());
    for ov in &p.config_overrides {
        args.push("-c".into());
        args.push(ov.clone());
    }
    // `model_instructions_file` replaces Codex's built-in base prompt with
    // atr's stable prefix (codex-cli renamed `experimental_instructions_file`
    // to this in openai/codex#9555 and dropped the old name in #22724; the
    // older `instructions_file` was never read and is silently ignored).
    // An operator's own `model_instructions_file` override wins.
    if let Some(sys) = system_prompt {
        if !codex_overrides_instructions(&p.config_overrides) {
            args.push("-c".into());
            args.push(format!("{CODEX_INSTRUCTIONS_KEY}=\"{}\"", sys.display()));
        }
    }
    let _ = prompt_path;
    Ok(CommandSpec {
        program: p.cli.clone(),
        args,
        cwd: worktree.to_path_buf(),
        stdin_text: Some(prompt.to_string()),
        env: Vec::new(),
    })
}

fn build_opencode(
    p: &Provider,
    worktree: &Path,
    prompt_path: &Path,
    session: Option<&str>,
    new_session: bool,
    system_prompt: Option<&Path>,
) -> Result<CommandSpec> {
    // No `--dir`: OpenCode 2.x rejects it ("Unrecognized flag: --dir") and
    // exits 1 after printing help. The worktree is already the spawn cwd
    // (`CommandSpec.cwd`), which every OpenCode release uses as the project.
    let mut args = vec![
        "run".into(),
        "--format".into(),
        "json".into(),
        "--auto".into(),
    ];
    if !p.model.is_empty() {
        let flag = if p.model_flag.is_empty() {
            "--model"
        } else {
            p.model_flag.as_str()
        };
        args.push(flag.into());
        args.push(p.model.clone());
    }
    if let Some(sid) = session {
        if !new_session {
            let flag = if p.resume_flag.is_empty() {
                "--session"
            } else {
                p.resume_flag.as_str()
            };
            args.push(flag.into());
            args.push(sid.to_string());
        }
    }
    args.extend(p.args.iter().cloned());
    args.extend(p.extra_args.iter().cloned());
    // The stable prefix is attached first (default flag `--file`; OpenCode
    // 2.x has no `--system`), so its bytes lead the request and stay cacheable.
    let has_system = system_prompt.is_some() && !p.system_prompt_flag.trim().is_empty();
    attach_system_prompt(p, &mut args, system_prompt)?;
    // Prompt is a file attach, never argv/`ps`.
    args.push("--file".into());
    args.push(prompt_path.display().to_string());
    args.push(if has_system {
        "Follow the attached files: the first is your standing instructions, the second is the task.".into()
    } else {
        "Follow the attached prompt.".into()
    });
    let major = opencode_major(&p.cli);
    let env = vec![(
        "OPENCODE_CONFIG_CONTENT".to_string(),
        opencode_config_content(
            major,
            p.allow_shell,
            std::env::var("OPENCODE_CONFIG_CONTENT").ok().as_deref(),
        ),
    )];
    Ok(CommandSpec {
        program: p.cli.clone(),
        args,
        cwd: worktree.to_path_buf(),
        stdin_text: None,
        env,
    })
}

/// Tools atr denies on every OpenCode worker run. OpenCode 2.x names its
/// permission actions `shell` (was `bash`), `execute` (Code Mode scripts),
/// `subagent` (was `task`), `question`, `webfetch`, `websearch`, and
/// `external_directory`, and `skill`; 1.x uses a `permission` map with
/// `bash`, `webfetch`, `external_directory`, and `skill`.
///
/// Why: the model must never run shell commands (atr commits, pushes, opens
/// PRs, and posts comments itself through argv/stdin, never a shell string),
/// and must never touch files outside its worktree (the main checkout is
/// read-only to it). `skill` is denied because a worker loading skills
/// (e.g. the atr operator skill) gets instructions to run commands it cannot
/// run. `allow_shell = true` on the provider keeps `shell`.
pub const OPENCODE_V2_DENY: &[&str] = &[
    "shell",
    "execute",
    "subagent",
    "question",
    "webfetch",
    "websearch",
    "external_directory",
    "skill",
];

/// JSON for `OPENCODE_CONFIG_CONTENT`, which OpenCode loads last (it wins
/// over global and project config). `major` is the CLI's major version when
/// known; unknown emits both the 2.x `permissions` list and the 1.x
/// `permission` map (2.x ignores the map). An existing object in the
/// caller's own `OPENCODE_CONFIG_CONTENT` is kept, with atr's denies last.
pub fn opencode_config_content(
    major: Option<u32>,
    allow_shell: bool,
    existing: Option<&str>,
) -> String {
    let mut root = existing
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    let obj = root.as_object_mut().expect("object");
    let want_v2 = major.is_none_or(|m| m >= 2);
    let want_v1 = major.is_none_or(|m| m < 2);
    if want_v2 {
        let mut rules = obj
            .get("permissions")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        for action in OPENCODE_V2_DENY {
            if allow_shell && *action == "shell" {
                continue;
            }
            rules.push(serde_json::json!({
                "action": action,
                "resource": "*",
                "effect": "deny",
            }));
        }
        obj.insert("permissions".into(), Value::Array(rules));
    }
    if want_v1 {
        let mut map = obj
            .get("permission")
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if !allow_shell {
            map.insert("bash".into(), Value::from("deny"));
        }
        map.insert("webfetch".into(), Value::from("deny"));
        map.insert("external_directory".into(), Value::from("deny"));
        map.insert("skill".into(), Value::from("deny"));
        obj.insert("permission".into(), Value::Object(map));
    }
    root.to_string()
}

/// Major version of an OpenCode CLI (`opencode --version` prints
/// `opencode v2.0.28` on 2.x and `1.2.3` on 1.x). Cached per path; `None`
/// when the binary is missing or the output does not parse.
pub fn opencode_major(cli: &Path) -> Option<u32> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, u32>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&v) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(cli) {
        return Some(v);
    }
    let mut cmd = std::process::Command::new(cli);
    cmd.arg("--version").stdin(Stdio::null());
    let v = crate::util::output_with_timeout(&mut cmd, Duration::from_secs(10))
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_opencode_major(&String::from_utf8_lossy(&o.stdout)));
    if let Some(major) = v {
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cli.to_path_buf(), major);
    }
    v
}

pub fn parse_opencode_major(text: &str) -> Option<u32> {
    text.split_whitespace().find_map(|w| {
        let w = w.trim_start_matches('v');
        let major = w.split('.').next()?;
        if w.contains('.') {
            major.parse().ok()
        } else {
            None
        }
    })
}

/// Grok Build 1.0.89 `--help`: `--rules <RULES>` is "Extra rules to append to
/// the system prompt". `--append-system-prompt` is a clap alias of `--rules`.
/// `--rules-file` is rejected. `--prompt-file` is the task prompt, not rules.
fn grok_rules_flag_is_text(flag: &str) -> bool {
    matches!(flag, "--rules" | "--append-system-prompt")
}

/// Largest `--rules` value this OS will accept as one argv element.
///
/// Linux `execve` rejects a single string longer than `MAX_ARG_STRLEN`
/// (32 pages, not counting the trailing NUL). Other Unixes bound the whole
/// argv plus environment by `ARG_MAX`; 64 KiB is left for the rest of the
/// command. The value is passed with `Command::arg`, which does not run a
/// shell, so the limit is the kernel's, not quoting.
fn grok_rules_arg_limit() -> usize {
    #[cfg(unix)]
    {
        let arg_max = sysconf_usize(libc::_SC_ARG_MAX).unwrap_or(256 * 1024);
        // Linux MAX_ARG_STRLEN is 32 pages. macOS has no per-string cap of
        // that form; one argument is bounded by ARG_MAX with the rest of
        // argv and the environment.
        #[cfg(target_os = "linux")]
        let per_arg = 32 * sysconf_usize(libc::_SC_PAGESIZE).unwrap_or(4096) - 1;
        #[cfg(not(target_os = "linux"))]
        let per_arg = arg_max.saturating_sub(1);
        let total_budget = arg_max.saturating_sub(64 * 1024);
        per_arg.min(total_budget).max(4096)
    }
    #[cfg(not(unix))]
    {
        128 * 1024 - 1
    }
}

#[cfg(unix)]
fn sysconf_usize(name: libc::c_int) -> Option<usize> {
    // SAFETY: `sysconf` reads a process-wide limit. `name` is a `_SC_*`
    // constant; a negative return means the call failed.
    let v = unsafe { libc::sysconf(name) };
    if v > 0 {
        Some(v as usize)
    } else {
        None
    }
}

fn read_grok_rules(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "read grok rules file {} (--rules takes the text, not this path)",
            path.display()
        )
    })?;
    if text.as_bytes().contains(&0) {
        bail!(
            "grok rules file {} contains a NUL byte, which cannot be one --rules argument",
            path.display()
        );
    }
    let limit = grok_rules_arg_limit();
    if text.len() > limit {
        bail!(
            "grok rules file {} is {} bytes; this OS allows at most {limit} bytes in one --rules argument. Shorten the system prompt",
            path.display(),
            text.len()
        );
    }
    Ok(text)
}

fn attach_system_prompt(p: &Provider, args: &mut Vec<String>, path: Option<&Path>) -> Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    if p.kind == "codex" {
        return Ok(());
    }
    let flag = p.system_prompt_flag.trim();
    if flag.is_empty() {
        return Ok(());
    }
    args.push(flag.to_string());
    if p.kind == "grok" && grok_rules_flag_is_text(flag) {
        // One argv element. `Command::arg` does not invoke a shell, so `$`,
        // backticks, quotes and newlines stay literal.
        args.push(read_grok_rules(path)?);
        return Ok(());
    }
    args.push(path.display().to_string());
    Ok(())
}

fn attach_prompt(
    p: &Provider,
    args: &mut Vec<String>,
    prompt_path: &Path,
    prompt: &str,
) -> Option<String> {
    match p.prompt_mode.as_str() {
        "stdin" | "arg" => Some(prompt.to_string()),
        _ => {
            let prefix = p.prompt_file_prefix.as_str();
            args.push(format!("{prefix}{}", prompt_path.display()));
            None
        }
    }
}

pub fn parse_line(kind: &str, line: &str) -> Option<ParsedEvent> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    parse_value(kind, &value)
}

pub fn parse_blob(kind: &str, text: &str) -> Vec<ParsedEvent> {
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(ev) = parse_line(kind, line) {
            out.push(ev);
        }
    }
    if out.iter().any(|e| matches!(e, ParsedEvent::Usage { .. })) {
        return out;
    }
    if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
        if let Some(ev) = parse_value(kind, &value) {
            out.push(ev);
        }
    }
    out
}

pub fn parse_value(kind: &str, value: &Value) -> Option<ParsedEvent> {
    if kind == "agy" {
        if let Some(ev) = parse_agy_event(value) {
            return Some(ev);
        }
    }
    if let Some(id) = session_id(value) {
        if looks_like_usage(value) || is_error_event(value) || type_is(value, "error") {
            // fall through; session is also applied by the caller
        } else {
            return Some(ParsedEvent::Session(id));
        }
    }

    if type_is(value, "turn.failed") || type_is(value, "error") {
        let msg = value
            .pointer("/error/data/message")
            .or_else(|| value.pointer("/error/message"))
            .or_else(|| value.get("error"))
            .or_else(|| value.get("message"))
            .or_else(|| value.get("result"))
            .map(value_to_string)
            .unwrap_or_else(|| value.to_string());
        return Some(ParsedEvent::Failed(msg));
    }

    if let Some(err) = value.get("error") {
        if err.is_object() && !looks_like_usage(value) && !type_is(value, "result") {
            let msg = err
                .get("message")
                .map(value_to_string)
                .unwrap_or_else(|| value_to_string(err));
            return Some(ParsedEvent::Failed(msg));
        }
    }

    let ty = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if matches!(
        ty,
        "text"
            | "thought"
            | "tool_call"
            | "tool_call_update"
            | "end"
            | "SubagentCompleted"
            | "subagent_completed"
            | "message"
            | "tool_use"
            | "tool_result"
            | "init"
    ) {
        if looks_like_usage(value) {
            // fall through
        } else if session_id(value).is_some() {
            return Some(ParsedEvent::Session(session_id(value).unwrap()));
        } else {
            return Some(ParsedEvent::Heartbeat);
        }
    }

    if looks_like_usage(value) {
        let usage = extract_usage(kind, value);
        let is_error = value
            .get("is_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || type_is(value, "result")
                && value.get("subtype").and_then(|v| v.as_str()) == Some("error")
            || value.get("status").and_then(|v| v.as_str()) == Some("error")
            || value.get("error").is_some_and(|e| e.is_object())
            || result_needs_attention(value);
        let result_text = value
            .get("result")
            .or_else(|| value.get("text"))
            .or_else(|| value.get("response"))
            .map(value_to_string);
        return Some(ParsedEvent::Usage {
            usage,
            raw: value.clone(),
            result_text,
            is_error,
        });
    }

    if session_id(value).is_some() && type_is(value, "thread.started") {
        return Some(ParsedEvent::Session(session_id(value).unwrap()));
    }

    if value.is_object() {
        return Some(ParsedEvent::Heartbeat);
    }
    None
}

/// Antigravity stream-json: `event` is `init`, `step_update`, or `result`.
/// Per-step usage is not stored (the terminal `result.usage` is the turn total).
/// https://antigravity.google/docs/cli/headless
fn parse_agy_event(value: &Value) -> Option<ParsedEvent> {
    let event = value.get("event").and_then(|v| v.as_str())?;
    match event {
        "init" => Some(match session_id(value) {
            Some(id) => ParsedEvent::Session(id),
            None => ParsedEvent::Heartbeat,
        }),
        "step_update" | "user" => Some(ParsedEvent::Heartbeat),
        "result" => {
            let inner = value.get("result").unwrap_or(value);
            Some(agy_terminal(inner))
        }
        _ => None,
    }
}

fn agy_terminal(value: &Value) -> ParsedEvent {
    let status = value
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("SUCCESS");
    let failed = !status.eq_ignore_ascii_case("SUCCESS");
    if failed && value.get("usage").is_none() {
        let msg = value
            .get("error")
            .map(value_to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| status.to_string());
        return ParsedEvent::Failed(msg);
    }
    let usage = extract_usage("agy", value);
    let result_text = value
        .get("response")
        .or_else(|| value.get("error"))
        .map(value_to_string);
    ParsedEvent::Usage {
        usage,
        raw: value.clone(),
        result_text,
        is_error: failed || value.get("error").is_some_and(|e| !e.is_null()),
    }
}

fn type_is(value: &Value, want: &str) -> bool {
    value.get("type").and_then(|v| v.as_str()) == Some(want)
}

fn looks_like_usage(value: &Value) -> bool {
    value.get("usage").is_some()
        || value.get("total_cost_usd").is_some()
        || type_is(value, "turn.completed")
        || type_is(value, "result")
        || type_is(value, "step_finish")
        || type_is(value, "usage")
        || value.pointer("/part/tokens").is_some()
        || looks_like_gemini_stats(value)
}

fn looks_like_gemini_stats(value: &Value) -> bool {
    let Some(stats) = value.get("stats") else {
        return false;
    };
    stats.get("models").is_some()
        || stats.get("input_tokens").is_some()
        || stats.get("tokens").is_some()
        || stats.get("total_tokens").is_some()
}

/// Gemini CLI `--output-format json` / `stream-json` `result` stats.
/// JSON: `stats.models[name].tokens.{prompt,candidates,cached}`.
/// stream-json: `stats.{input_tokens,output_tokens,cached}` plus optional models.
/// `prompt` includes cached tokens; store uncached input like Codex.
/// https://google-gemini.github.io/gemini-cli/docs/cli/headless.html
fn extract_gemini_stats(value: &Value) -> Option<UsageNumbers> {
    let stats = value.get("stats")?;
    if let Some(models) = stats.get("models").and_then(|m| m.as_object()) {
        if !models.is_empty() {
            let mut input = 0u64;
            let mut output = 0u64;
            let mut cache_read = 0u64;
            for m in models.values() {
                let tokens = m.get("tokens").unwrap_or(m);
                input += grab_u64(tokens, &["prompt", "input_tokens", "input"]);
                output += grab_u64(tokens, &["candidates", "output_tokens", "output"]);
                cache_read += grab_u64(tokens, &["cached", "cache_read", "cached_tokens"]);
            }
            return Some(UsageNumbers {
                input: input.saturating_sub(cache_read),
                output,
                cache_read,
                cache_write: 0,
                cost_usd: None,
            });
        }
    }
    if stats.get("input_tokens").is_none()
        && stats.get("output_tokens").is_none()
        && stats.get("cached").is_none()
        && stats.get("total_tokens").is_none()
    {
        return None;
    }
    let input = grab_u64(stats, &["input_tokens", "input"]);
    let output = grab_u64(stats, &["output_tokens"]);
    let cache_read = grab_u64(stats, &["cached"]);
    Some(UsageNumbers {
        input: input.saturating_sub(cache_read),
        output,
        cache_read,
        cache_write: 0,
        cost_usd: None,
    })
}

/// xAI billing ticks per US dollar.
pub const GROK_TICKS_PER_USD: f64 = 10_000_000_000.0;

/// `grok usage <sid>` session object. `inputTokens` includes cache reads.
pub fn parse_grok_usage_cli(value: &Value) -> Option<UsageNumbers> {
    let session = value.get("session").unwrap_or(value);
    if session.get("inputTokens").is_none()
        && session.get("outputTokens").is_none()
        && session.get("cachedReadTokens").is_none()
    {
        return None;
    }
    let input_incl = grab_u64(session, &["inputTokens", "input_tokens"]);
    let cache_read = grab_u64(
        session,
        &[
            "cachedReadTokens",
            "cache_read_input_tokens",
            "cacheReadTokens",
        ],
    );
    let cache_write = grab_u64(
        session,
        &[
            "cacheCreationTokens",
            "cache_creation_input_tokens",
            "cacheWriteTokens",
        ],
    );
    let output = grab_u64(session, &["outputTokens", "output_tokens"]);
    // Grok Build reports cost in xAI "USD ticks": 1 USD = 10^10 ticks
    // (https://docs.x.ai/developers/cost-tracking). A plain dollar field is
    // taken as-is.
    let cost_usd = grab_f64(session, &["costUsdTicks", "cost_usd_ticks"])
        .map(|t| t / GROK_TICKS_PER_USD)
        .or_else(|| grab_f64(session, &["total_cost_usd", "cost_usd"]));
    Some(UsageNumbers {
        input: input_incl.saturating_sub(cache_read),
        output,
        cache_read,
        cache_write,
        cost_usd,
    })
}

/// The usage record atr writes after a grok run from `grok usage <sid>`.
pub fn is_grok_usage_record(value: &Value) -> bool {
    value.get("source").and_then(|v| v.as_str()) == Some("grok usage")
}

/// Whether atr can resume a stored session for this provider (resume flag,
/// or a CLI with a built-in resume subcommand).
pub fn supports_resume(p: &Provider) -> bool {
    matches!(p.kind.as_str(), "codex" | "opencode") || !p.resume_flag.is_empty()
}

pub fn session_id(value: &Value) -> Option<String> {
    for key in [
        "session_id",
        "sessionId",
        "sessionID",
        "thread_id",
        "threadId",
        "chatId",
        "chat_id",
        "conversation_id",
    ] {
        if let Some(s) = value.get(key).and_then(|v| v.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    if let Some(part) = value.get("part") {
        if let Some(id) = session_id(part) {
            return Some(id);
        }
    }
    None
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn grab_u64(obj: &Value, keys: &[&str]) -> u64 {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_u64() {
                return n;
            }
            if let Some(n) = v.as_i64() {
                return n.max(0) as u64;
            }
            if let Some(n) = v.as_f64() {
                return n.max(0.0) as u64;
            }
        }
    }
    0
}

fn grab_f64(obj: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_f64() {
                return Some(n);
            }
            if let Some(n) = v.as_u64() {
                return Some(n as f64);
            }
        }
    }
    None
}

pub fn extract_usage(kind: &str, value: &Value) -> UsageNumbers {
    // atr's own `grok usage` record (runner.rs) carries the CLI's camelCase
    // fields with `inputTokens` *including* cache reads. Parse it the same way
    // as the CLI output, or cache reads are dropped and input stays inclusive.
    if is_grok_usage_record(value) {
        if let Some(u) = value.get("usage").and_then(parse_grok_usage_cli) {
            return u;
        }
    }
    if let Some(u) = extract_gemini_stats(value) {
        return u;
    }
    let part_tokens = value.pointer("/part/tokens").cloned();
    let usage = value
        .get("usage")
        .cloned()
        .or(part_tokens)
        .unwrap_or_else(|| value.clone());
    let mut input = grab_u64(&usage, &["input_tokens", "inputTokens", "input"]);
    let output = grab_u64(&usage, &["output_tokens", "outputTokens", "output"]);
    let cache_obj = usage.get("cache");
    let cache_read = cache_obj
        .map(|c| grab_u64(c, &["read"]))
        .unwrap_or(0)
        .max(grab_u64(
            &usage,
            &[
                "cache_read_input_tokens",
                "cacheReadTokens",
                "cached_input_tokens",
                "cache_read_tokens",
                "cache_read",
            ],
        ));
    let cache_write = cache_obj
        .map(|c| grab_u64(c, &["write"]))
        .unwrap_or(0)
        .max(grab_u64(
            &usage,
            &[
                "cache_creation_input_tokens",
                "cacheWriteTokens",
                "cache_write_input_tokens",
                "cache_write",
            ],
        ));
    let cost = grab_f64(value, &["total_cost_usd", "cost_usd"])
        .or_else(|| {
            value
                .pointer("/part/cost")
                .and_then(|v| v.as_f64())
                .or_else(|| {
                    value
                        .pointer("/part/cost")
                        .and_then(|v| v.as_u64().map(|n| n as f64))
                })
        })
        .or_else(|| grab_f64(&usage, &["total_cost_usd", "cost_usd", "costUSD"]));
    // Codex (and spark via the Codex CLI) report OpenAI-style input that
    // already includes cached tokens (and cache_write). Store uncached so
    // totals match Claude/Grok/Cursor. Codex hit = cache_read / original
    // input (= input + cache_read after this subtract); do not add write.
    // Codex and Antigravity report input that already includes cache reads.
    // https://antigravity.google/docs/cli/headless (usage.input_tokens / cache_read_tokens)
    if kind == "codex" || kind == "agy" {
        input = input.saturating_sub(cache_read);
    }
    UsageNumbers {
        input,
        output,
        cache_read,
        cache_write,
        cost_usd: cost,
    }
}

/// Cache-hit ratio. `input` is uncached for every kind (Codex is normalized
/// at extract). Claude-style: cache_read / (input + cache_read + cache_write).
/// Codex-kind: cache_write is already inside the original input, so
/// hit = cache_read / (input + cache_read).
pub fn cache_hit_ratio(kind: &str, u: &UsageNumbers) -> Option<f64> {
    let mut den = u.input.saturating_add(u.cache_read);
    if kind != "codex" {
        den = den.saturating_add(u.cache_write);
    }
    if den == 0 {
        return None;
    }
    Some(u.cache_read as f64 / den as f64)
}

pub fn hit_ratio_from_sums(
    kind: &str,
    input: i64,
    cache_read: i64,
    cache_write: i64,
) -> Option<f64> {
    cache_hit_ratio(
        kind,
        &UsageNumbers {
            input: input.max(0) as u64,
            output: 0,
            cache_read: cache_read.max(0) as u64,
            cache_write: cache_write.max(0) as u64,
            cost_usd: None,
        },
    )
}

/// Classify only from a structured error/result event. Never scan free-text
/// stdout of a successful run — a Grok transcript that mentions "429" or
/// "quota" must not trigger a cooldown.
pub fn classify_error_value(value: &Value) -> Option<ErrorClass> {
    let is_err = is_error_event(value)
        || type_is(value, "error")
        || value.get("subtype").and_then(|v| v.as_str()) == Some("error");
    let error = value.get("error");
    if !is_err && error.is_none() {
        return None;
    }
    let code = error
        .and_then(|e| {
            e.get("code")
                .or_else(|| e.get("status"))
                .or_else(|| e.get("statusCode"))
                .or_else(|| e.pointer("/data/statusCode"))
        })
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_u64().map(|n| n as i64))
                .or_else(|| v.as_str()?.parse().ok())
        });
    let kind = error
        .and_then(|e| e.get("type").or_else(|| e.get("code")))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let msg = if is_err {
        value
            .pointer("/error/data/message")
            .or_else(|| value.pointer("/error/message"))
            .or_else(|| value.get("result"))
            .or_else(|| value.get("message"))
            .map(value_to_string)
            .unwrap_or_default()
    } else {
        error
            .and_then(|e| e.get("message"))
            .or_else(|| error.and_then(|e| e.pointer("/data/message")))
            .map(value_to_string)
            .unwrap_or_default()
    };
    classify_structured_fields(code, kind, &msg)
}

fn classify_structured_fields(code: Option<i64>, kind: &str, message: &str) -> Option<ErrorClass> {
    let kind_l = kind.to_ascii_lowercase().replace(['_', '-'], "");
    let msg = message.to_ascii_lowercase();
    if kind_l.contains("globalratelimit") {
        return Some(ErrorClass::Unavailable);
    }
    if code == Some(429)
        || kind_l.contains("ratelimited")
        || kind_l.contains("usagelimitreached")
        || kind_l.contains("usagepoolexhausted")
        || (kind_l.contains("rate") && kind_l.contains("limit") && !kind_l.contains("global"))
        || kind_l.contains("quota")
        || msg.contains("rate limit")
        || msg.contains("too many requests")
        || msg.contains("usage limit")
        || msg.contains("hit your limit")
        || msg.contains("out of extra usage")
        || (msg.contains("quota") && (msg.contains("exceed") || msg.contains("limit")))
        || msg.contains("turn limit")
        || msg.contains("maximum session turns")
        || msg.contains("session turns exceeded")
    {
        return Some(ErrorClass::Limit);
    }
    if code == Some(401)
        || code == Some(403)
        || kind_l.contains("auth")
        || kind_l.contains("unauthorized")
        || msg.contains("unauthorized")
        || msg.contains("not logged in")
        || msg.contains("authentication")
        || msg.contains("auth failed")
        || msg.contains("forbidden")
        || msg.contains("invalid api key")
        || msg.contains("missing api key")
        || msg.contains("no api key")
        || msg.contains("not authenticated")
    {
        return Some(ErrorClass::Auth);
    }
    if kind_l.contains("serviceunavailable")
        || kind_l.contains("networkerror")
        || matches!(code, Some(504 | 529))
        || msg.contains("connection reset")
        || msg.contains("connection refused")
        || msg.contains("name or service not known")
        || msg.contains("no such host")
        || msg.contains("nodename nor servname")
        || msg.contains("dns")
        || msg.contains("network is unreachable")
        || msg.contains("overloaded")
        || msg.contains("networkerror")
        || msg.contains("serviceunavailable")
    {
        return Some(ErrorClass::Unavailable);
    }
    if msg.contains("timed out") || msg.contains("timeout") || kind_l.contains("timeout") {
        return Some(ErrorClass::Unavailable);
    }
    if matches!(code, Some(500 | 502 | 503))
        || kind_l.contains("server")
        || msg.contains("internal server error")
        || msg.contains("service unavailable")
    {
        return Some(ErrorClass::Server);
    }
    None
}

pub fn looks_like_keychain_lock(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    if t.contains("user interaction is not allowed") {
        return true;
    }
    t.contains("keychain")
        && (t.contains("lock")
            || t.contains("denied")
            || t.contains("unable")
            || t.contains("could not")
            || t.contains("cannot")
            || t.contains("ssh")
            || t.contains("login"))
}

#[derive(Debug, Clone)]
pub struct VersionCheck {
    pub name: String,
    pub cli: PathBuf,
    pub ok_path: bool,
    pub version_text: Option<String>,
    pub error: Option<String>,
    pub keychain_locked: bool,
}

pub async fn check_version(p: &Provider) -> VersionCheck {
    let ok_path = p.cli.exists();
    if !ok_path {
        return VersionCheck {
            name: p.name.clone(),
            cli: p.cli.clone(),
            ok_path: false,
            version_text: None,
            error: Some("cli path does not exist".into()),
            keychain_locked: false,
        };
    }
    let mut cmd = Command::new(&p.cli);
    cmd.args(&p.version_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let result = timeout(
        Duration::from_secs(10),
        crate::util::output_retry_busy(&mut cmd),
    )
    .await;
    match result {
        Ok(Ok(out)) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let keychain_locked = looks_like_keychain_lock(&text);
            VersionCheck {
                name: p.name.clone(),
                cli: p.cli.clone(),
                ok_path: true,
                version_text: Some(text.trim().to_string()),
                error: keychain_locked
                    .then(|| "keychain locked (SSH session), run inside the GUI session".into()),
                keychain_locked,
            }
        }
        Ok(Err(e)) => {
            let keychain_locked = looks_like_keychain_lock(&e.to_string());
            VersionCheck {
                name: p.name.clone(),
                cli: p.cli.clone(),
                ok_path: true,
                version_text: None,
                error: Some(if keychain_locked {
                    "keychain locked (SSH session), run inside the GUI session".into()
                } else {
                    e.to_string()
                }),
                keychain_locked,
            }
        }
        Err(_) => VersionCheck {
            name: p.name.clone(),
            cli: p.cli.clone(),
            ok_path: true,
            version_text: None,
            error: Some("version check timed out".into()),
            keychain_locked: false,
        },
    }
}

/// `cli-versions.json` next to config: CLI versions seen by `atr serve` (which
/// runs in the session that can read the keychain) so `atr doctor` over SSH
/// can show them.
pub fn versions_path(config_path: &std::path::Path) -> PathBuf {
    config_path
        .parent()
        .map(|d| d.join("cli-versions.json"))
        .unwrap_or_else(|| PathBuf::from("cli-versions.json"))
}

/// Pre-rename file name, still read for compatibility.
fn legacy_versions_path(config_path: &std::path::Path) -> PathBuf {
    versions_path(config_path).with_file_name("cli-pins.json")
}

/// Service-seen version for `name`: `(version, checked_at)`.
pub fn recorded_version(config_path: &std::path::Path, name: &str) -> Option<(String, String)> {
    for path in [
        versions_path(config_path),
        legacy_versions_path(config_path),
    ] {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if let Some(e) = v.get(name) {
            let s = |k: &str| e.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            return Some((s("version"), s("checked_at")));
        }
    }
    None
}

pub async fn warn_versions(providers: &[Provider]) {
    warn_versions_recorded(providers, None).await
}

pub async fn warn_versions_recorded(providers: &[Provider], config_path: Option<&std::path::Path>) {
    let mut rec = serde_json::Map::new();
    let now = crate::rfc3339::auto(jiff::Timestamp::now());
    for p in providers {
        if !p.enabled {
            continue;
        }
        let v = check_version(p).await;
        if v.ok_path && !v.keychain_locked {
            rec.insert(
                p.name.clone(),
                serde_json::json!({
                    "version": v.version_text.clone().unwrap_or_default(),
                    "checked_at": now,
                }),
            );
        }
        if !v.ok_path {
            tracing::warn!(
                provider = %p.name,
                cli = %p.cli.display(),
                "CLI missing; will skip until the path exists"
            );
            continue;
        }
        if v.keychain_locked {
            tracing::warn!(
                provider = %p.name,
                "CLI version unreadable (keychain locked over SSH); continuing"
            );
            continue;
        }
        if let Some(err) = &v.error {
            tracing::warn!(provider = %p.name, %err, "could not read CLI version");
            continue;
        }
        tracing::info!(provider = %p.name, version = ?v.version_text, "CLI version");
    }
    if let Some(cp) = config_path {
        if !rec.is_empty() {
            let path = versions_path(cp);
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, serde_json::Value::Object(rec).to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

/// UUID v4 for CLIs that accept `--session-id` on a brand-new session.
pub fn new_session_uuid() -> String {
    let mut b = [0u8; 16];
    fill_random(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14],
        b[15]
    )
}

fn fill_random(buf: &mut [u8]) {
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(buf).is_ok() {
            return;
        }
    }
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for (i, b) in buf.iter_mut().enumerate() {
        *b ^= ((t >> ((i % 8) * 8)) & 0xff) as u8 ^ (i as u8).wrapping_mul(31);
    }
}

/// Claude can exit 0 with subtype=success and still say the work is
/// unfinished, or stop because a tool was denied. Those must not be success.
///
/// A non-empty `permission_denials` list on an otherwise finished successful
/// turn is not enough. Claude keeps denials from earlier in the session on
/// later `result` events (and on the final result) after the agent has
/// recovered and completed the work. Failing the run on that list requeues
/// the task; if the per-task wall clock has already elapsed, the requeue is
/// recorded as `task_timeout` even though the CLI exited 0.
pub fn result_needs_attention(value: &Value) -> bool {
    let stop = value
        .get("stop_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if stop.eq_ignore_ascii_case("permission_denied")
        || stop.eq_ignore_ascii_case("tool_denied")
        || stop.eq_ignore_ascii_case("unfinished")
    {
        return true;
    }
    let result = value
        .get("result")
        .or_else(|| value.get("text"))
        .map(value_to_string)
        .unwrap_or_default();
    let r = result.to_ascii_lowercase();
    if r.contains("permission den")
        || r.contains("don't have permission")
        || r.contains("do not have permission")
        || r.contains("wasn't able to finish")
        || r.contains("was not able to finish")
        || r.contains("unable to finish")
        || r.contains("couldn't complete")
        || r.contains("could not complete")
        || r.contains("not able to complete")
        || r.contains("work is not finished")
        || r.contains("i was blocked")
        || r.contains("blocked from")
    {
        return true;
    }
    let denied = value
        .get("permission_denials")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty());
    if !denied {
        return false;
    }
    // Recovered denial: the turn finished and the text does not say it was blocked.
    let subtype = value.get("subtype").and_then(|v| v.as_str()).unwrap_or("");
    let is_error = value
        .get("is_error")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let finished = !is_error
        && (subtype == "success" || subtype.is_empty())
        && (stop.is_empty() || stop.eq_ignore_ascii_case("end_turn"))
        && !result.trim().is_empty();
    !finished
}

pub fn is_error_event(value: &Value) -> bool {
    value
        .get("is_error")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || type_is(value, "turn.failed")
        || type_is(value, "error")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::Provider;
    use std::time::Duration;

    fn build_command(
        p: &Provider,
        worktree: &Path,
        prompt_path: &Path,
        prompt: &str,
        session: Option<&str>,
        new_session: bool,
    ) -> CommandSpec {
        super::build_command(p, worktree, prompt_path, prompt, session, new_session)
            .expect("build_command")
    }

    fn build_command_opts(
        p: &Provider,
        worktree: &Path,
        prompt_path: &Path,
        prompt: &str,
        session: Option<&str>,
        new_session: bool,
        fork_from: Option<&str>,
        system_prompt: Option<&Path>,
    ) -> CommandSpec {
        super::build_command_opts(
            p,
            worktree,
            prompt_path,
            prompt,
            session,
            new_session,
            fork_from,
            system_prompt,
        )
        .expect("build_command_opts")
    }

    pub(crate) fn stub(kind: &str) -> Provider {
        Provider {
            name: kind.into(),
            kind: kind.into(),
            preset: String::new(),
            enabled: true,
            cli: PathBuf::from(kind),
            legacy_expected_version: false,
            version_args: vec!["--version".into()],
            model: "m".into(),
            model_flag: if kind == "codex" {
                "-m".into()
            } else {
                "--model".into()
            },
            max_parallel: 1,
            cooldown_after_limit: Duration::from_secs(1),
            degraded_after_stall: Duration::from_secs(2),
            heartbeat_timeout: Duration::from_secs(1),
            run_timeout: Duration::from_secs(1),
            resume_flag: if kind == "agy" {
                "--conversation".into()
            } else {
                "--resume".into()
            },
            session_id_flag: String::new(),
            cwd_flag: String::new(),
            permission_mode: String::new(),
            permission_mode_flag: "--permission-mode".into(),
            prompt_mode: if kind == "gemini" || kind == "agy" {
                "stdin".into()
            } else {
                "arg".into()
            },
            prompt_file_prefix: "@".into(),
            profile: String::new(),
            sandbox: "workspace-write".into(),
            args: if kind == "codex" {
                vec![]
            } else if kind == "gemini" {
                vec![
                    "--output-format".into(),
                    "stream-json".into(),
                    "--skip-trust".into(),
                    "--approval-mode".into(),
                    "yolo".into(),
                ]
            } else if kind == "agy" {
                vec![
                    "--output-format".into(),
                    "stream-json".into(),
                    "--input-format".into(),
                    "stream-json".into(),
                    "--dangerously-skip-permissions".into(),
                ]
            } else {
                vec!["-p".into()]
            },
            extra_args: vec![],
            config_overrides: if kind == "codex" {
                vec!["model_provider=\"openai\"".into()]
            } else {
                vec![]
            },
            quota: vec![],
            reported_usage: String::new(),
            skip_at: 0.9,
            reported_usage_interval: Duration::from_secs(600),
            reported_usage_timeout: Duration::from_secs(20),
            health: Default::default(),
            plugin: false,
            max_turns: 0,
            cache_window: Duration::from_secs(3600),
            keepwarm: None,
            system_prompt_flag: crate::config::default_system_prompt_flag(kind).into(),
            keep_alive: String::new(),
            capabilities: Vec::new(),
            allow_shell: false,
        }
    }

    #[test]
    fn cost_kind_plan_when_no_dollars() {
        assert_eq!(usage_cost_kind(None), "plan");
        assert_eq!(usage_cost_kind(Some(0.01)), "est");
    }

    #[test]
    fn codex_kind_stores_uncached_input() {
        let v: Value = serde_json::from_str(
            r#"{"usage":{"input_tokens":200,"cached_input_tokens":160,"cache_write_input_tokens":10,"output_tokens":30}}"#,
        )
        .unwrap();
        let spark = extract_usage("codex", &v);
        assert_eq!(spark.input, 40);
        assert_eq!(spark.cache_read, 160);
        assert_eq!(spark.cache_write, 10);
        let hit = cache_hit_ratio("codex", &spark).unwrap();
        assert!(
            (hit - 160.0 / 200.0).abs() < 1e-9,
            "codex hit {hit} (cache_read / original input, no cache_write)"
        );
        let claude_shaped = extract_usage(
            "claude",
            &serde_json::from_str(
                r#"{"usage":{"input_tokens":100,"cache_read_input_tokens":800,"cache_creation_input_tokens":20,"output_tokens":50}}"#,
            )
            .unwrap(),
        );
        assert_eq!(
            claude_shaped.input, 100,
            "non-codex input stays uncached as reported"
        );
        assert_eq!(claude_shaped.cache_read, 800);
    }

    #[test]
    fn claude_result_shape() {
        let line = r#"{"type":"result","subtype":"success","session_id":"s1","total_cost_usd":0.02,"usage":{"input_tokens":11,"cache_creation_input_tokens":22,"cache_read_input_tokens":33,"output_tokens":44}}"#;
        match parse_line("claude", line).unwrap() {
            ParsedEvent::Usage { usage, .. } => {
                assert_eq!(usage.input, 11);
                assert_eq!(usage.cache_write, 22);
                assert_eq!(usage.cache_read, 33);
                assert_eq!(usage.output, 44);
                assert_eq!(usage.cost_usd, Some(0.02));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            session_id(&serde_json::from_str(line).unwrap()).as_deref(),
            Some("s1")
        );
    }

    #[test]
    fn grok_json_shape() {
        let blob = r#"{"text":"hi","sessionId":"g1","usage":{"input_tokens":1,"cache_read_input_tokens":2,"cache_creation_input_tokens":3,"output_tokens":4,"reasoning_tokens":5,"total_tokens":6},"total_cost_usd":0.01}"#;
        let evs = parse_blob("grok", blob);
        let usage = evs
            .iter()
            .find_map(|e| match e {
                ParsedEvent::Usage { usage, .. } => Some(usage.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(usage.input, 1);
        assert_eq!(usage.cache_read, 2);
        assert_eq!(usage.cache_write, 3);
        assert_eq!(usage.output, 4);
        assert_eq!(usage.cost_usd, Some(0.01));
    }

    #[test]
    fn cursor_camel_case() {
        let line = r#"{"type":"result","subtype":"success","result":"ok","session_id":"c1","usage":{"inputTokens":8,"outputTokens":9,"cacheReadTokens":10,"cacheWriteTokens":11}}"#;
        match parse_line("cursor", line).unwrap() {
            ParsedEvent::Usage { usage, .. } => {
                assert_eq!(
                    usage,
                    UsageNumbers {
                        input: 8,
                        output: 9,
                        cache_read: 10,
                        cache_write: 11,
                        cost_usd: None
                    }
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn codex_events() {
        let started = r#"{"type":"thread.started","thread_id":"thr-1"}"#;
        assert_eq!(
            parse_line("codex", started),
            Some(ParsedEvent::Session("thr-1".into()))
        );
        let done = r#"{"type":"turn.completed","usage":{"input_tokens":200,"cached_input_tokens":160,"cache_write_input_tokens":10,"output_tokens":30,"reasoning_output_tokens":8}}"#;
        match parse_line("codex", done).unwrap() {
            ParsedEvent::Usage { usage, .. } => {
                assert_eq!(usage.input, 40, "uncached = input - cached");
                assert_eq!(usage.cache_read, 160);
                assert_eq!(usage.cache_write, 10);
                assert_eq!(usage.output, 30);
                let hit = cache_hit_ratio("codex", &usage).unwrap();
                assert!(
                    (hit - 160.0 / 200.0).abs() < 1e-9,
                    "hit {hit} want 80% (160/200), not 160/210 from extra cache_write"
                );
            }
            other => panic!("{other:?}"),
        }
        let fail = r#"{"type":"turn.failed","error":{"message":"rate limit exceeded"}}"#;
        match parse_line("codex", fail).unwrap() {
            ParsedEvent::Failed(m) => assert!(m.contains("rate limit")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn opencode_json_events() {
        let start = r#"{"type":"step_start","sessionID":"ses_abc","part":{"type":"step-start"}}"#;
        match parse_line("opencode", start).unwrap() {
            ParsedEvent::Session(id) => assert_eq!(id, "ses_abc"),
            other => panic!("{other:?}"),
        }
        let done = r#"{"type":"step_finish","sessionID":"ses_abc","part":{"type":"step-finish","reason":"stop","cost":0.001,"tokens":{"input":671,"output":8,"reasoning":0,"cache":{"read":21415,"write":0}}}}"#;
        match parse_line("opencode", done).unwrap() {
            ParsedEvent::Usage { usage, .. } => {
                assert_eq!(usage.input, 671);
                assert_eq!(usage.output, 8);
                assert_eq!(usage.cache_read, 21415);
                assert_eq!(usage.cost_usd, Some(0.001));
            }
            other => panic!("{other:?}"),
        }
        let err = r#"{"type":"error","sessionID":"ses_abc","error":{"name":"APIError","data":{"message":"unauthorized","statusCode":401}}}"#;
        match parse_line("opencode", err).unwrap() {
            ParsedEvent::Failed(m) => assert!(m.contains("unauthorized"), "{m}"),
            other => panic!("{other:?}"),
        }
        let ev: Value = serde_json::from_str(err).unwrap();
        assert_eq!(classify_error_value(&ev), Some(ErrorClass::Auth));
    }

    #[test]
    fn gemini_stream_json_and_json_blob() {
        let init = r#"{"type":"init","timestamp":"2026-01-01T00:00:00.000Z","session_id":"ses-g1","model":"gemini-2.5-pro"}"#;
        match parse_line("gemini", init).unwrap() {
            ParsedEvent::Session(id) => assert_eq!(id, "ses-g1"),
            other => panic!("{other:?}"),
        }
        let msg =
            r#"{"type":"message","timestamp":"t","role":"assistant","content":"hi","delta":true}"#;
        assert_eq!(parse_line("gemini", msg), Some(ParsedEvent::Heartbeat));
        let result = r#"{"type":"result","timestamp":"t","status":"success","session_id":"ses-g1","stats":{"total_tokens":25113,"input_tokens":24939,"output_tokens":20,"cached":21263,"input":24939,"duration_ms":100,"tool_calls":0,"models":{"gemini-2.5-pro":{"tokens":{"prompt":24939,"candidates":20,"total":25113,"cached":21263,"thoughts":154,"tool":0}}}}}"#;
        match parse_line("gemini", result).unwrap() {
            ParsedEvent::Usage {
                usage,
                result_text,
                is_error,
                ..
            } => {
                assert_eq!(usage.input, 24939 - 21263);
                assert_eq!(usage.output, 20);
                assert_eq!(usage.cache_read, 21263);
                assert!(usage.cost_usd.is_none());
                assert!(!is_error);
                assert!(result_text.is_none());
            }
            other => panic!("{other:?}"),
        }
        let blob = r#"{"response":"The capital of France is Paris.","stats":{"models":{"gemini-2.5-pro":{"tokens":{"prompt":100,"candidates":8,"total":108,"cached":40,"thoughts":0,"tool":0}}}}}"#;
        let evs = parse_blob("gemini", blob);
        let usage = evs
            .iter()
            .find_map(|e| match e {
                ParsedEvent::Usage {
                    usage,
                    result_text,
                    is_error,
                    ..
                } => {
                    assert_eq!(
                        result_text.as_deref(),
                        Some("The capital of France is Paris.")
                    );
                    assert!(!*is_error);
                    Some(usage.clone())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(usage.input, 60);
        assert_eq!(usage.output, 8);
        assert_eq!(usage.cache_read, 40);

        let fixture = include_str!("../tests/fixtures/usage/gemini.json");
        let fixture_evs = parse_blob("gemini", fixture);
        let fixture_usage = fixture_evs
            .iter()
            .find_map(|e| match e {
                ParsedEvent::Usage { usage, .. } => Some(usage.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(fixture_usage.input, 24939 - 21263);
        assert_eq!(fixture_usage.output, 20);
        assert_eq!(fixture_usage.cache_read, 21263);

        let auth = r#"{"response":"","error":{"type":"AuthError","message":"not authenticated","code":401}}"#;
        match parse_blob("gemini", auth).into_iter().find(|e| {
            matches!(
                e,
                ParsedEvent::Failed(_) | ParsedEvent::Usage { is_error: true, .. }
            )
        }) {
            Some(ParsedEvent::Failed(m)) => assert!(m.contains("not authenticated"), "{m}"),
            Some(ParsedEvent::Usage { is_error, raw, .. }) => {
                assert!(is_error);
                assert_eq!(classify_error_value(&raw), Some(ErrorClass::Auth));
            }
            other => panic!("{other:?}"),
        }
        let auth_ev: Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"AuthError","message":"not authenticated","code":401}}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&auth_ev), Some(ErrorClass::Auth));
        let turns: Value = serde_json::from_str(
            r#"{"type":"error","severity":"error","message":"Maximum session turns exceeded"}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&turns), Some(ErrorClass::Limit));
    }

    #[test]
    fn gemini_command_uses_stdin_not_argv_prompt() {
        let p = stub("gemini");
        let spec = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "SECRET-PROMPT",
            Some("ses-g1"),
            false,
        );
        assert_eq!(spec.program, PathBuf::from("gemini"));
        assert!(
            spec.args
                .windows(2)
                .any(|w| w == ["--output-format", "stream-json"]),
            "{:?}",
            spec.args
        );
        assert!(
            spec.args.iter().any(|a| a == "--skip-trust"),
            "{:?}",
            spec.args
        );
        assert!(
            spec.args.windows(2).any(|w| w == ["--model", "m"]),
            "{:?}",
            spec.args
        );
        assert!(
            spec.args.windows(2).any(|w| w == ["--resume", "ses-g1"]),
            "{:?}",
            spec.args
        );
        assert!(
            spec.args
                .windows(2)
                .any(|w| w == ["--approval-mode", "yolo"]),
            "{:?}",
            spec.args
        );
        assert!(
            !spec
                .args
                .iter()
                .any(|a| a == "-p" || a == "--yolo" || a == "-y"),
            "gemini --prompt is a string flag; do not pass boolean -p/--yolo: {:?}",
            spec.args
        );
        assert!(!spec.args.iter().any(|a| a.contains("SECRET-PROMPT")));
        assert_eq!(spec.stdin_text.as_deref(), Some("SECRET-PROMPT"));
        assert_eq!(spec.cwd, PathBuf::from("/wt"));
    }

    #[test]
    fn agy_stream_json_and_stdin_user_event() {
        let init = r#"{"event":"init","conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","init":{"cwd":"/wt","permission_mode":"always-proceed"}}"#;
        match parse_line("agy", init).unwrap() {
            ParsedEvent::Session(id) => {
                assert_eq!(id, "c3b66b04-872b-4fbe-a3a4-058a026ef20a")
            }
            other => panic!("{other:?}"),
        }
        let step = r#"{"event":"step_update","step_update":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","state":"DONE","step_type":"agent_response","usage":{"input_tokens":10,"output_tokens":2,"cache_read_tokens":1,"total_tokens":12}}}"#;
        assert_eq!(parse_line("agy", step), Some(ParsedEvent::Heartbeat));
        let result = r#"{"event":"result","result":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","status":"SUCCESS","response":"pong\n","usage":{"input_tokens":10415,"output_tokens":657,"thinking_tokens":616,"cache_read_tokens":8113,"total_tokens":11072}}}"#;
        match parse_line("agy", result).unwrap() {
            ParsedEvent::Usage {
                usage,
                result_text,
                is_error,
                ..
            } => {
                assert_eq!(usage.input, 10415 - 8113);
                assert_eq!(usage.output, 657);
                assert_eq!(usage.cache_read, 8113);
                assert!(usage.cost_usd.is_none());
                assert!(!is_error);
                assert_eq!(result_text.as_deref(), Some("pong\n"));
            }
            other => panic!("{other:?}"),
        }
        let err = r#"{"event":"result","result":{"conversation_id":"x","status":"ERROR","error":"authentication required"}}"#;
        match parse_line("agy", err).unwrap() {
            ParsedEvent::Failed(m) => assert!(m.contains("authentication required"), "{m}"),
            other => panic!("{other:?}"),
        }

        let p = stub("agy");
        let spec = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "SECRET-PROMPT",
            Some("conv-1"),
            false,
        );
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--output-format", "stream-json"]));
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--input-format", "stream-json"]));
        assert!(spec
            .args
            .iter()
            .any(|a| a == "--dangerously-skip-permissions"));
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--conversation", "conv-1"]));
        assert!(!spec.args.iter().any(|a| a == "-p" || a.contains("SECRET")));
        let stdin: serde_json::Value =
            serde_json::from_str(spec.stdin_text.as_deref().unwrap()).unwrap();
        assert_eq!(stdin["event"], "user");
        assert_eq!(stdin["message"]["content"], "SECRET-PROMPT");
        let mut confined = spec.clone();
        apply_dir_confinement(&p, &mut confined, Path::new("/notes"));
        assert!(confined
            .args
            .windows(2)
            .any(|w| w == ["--add-dir", "/notes"]));
    }

    #[test]
    fn opencode_command_uses_file_not_argv_prompt() {
        let mut p = stub("opencode");
        p.model = "moonshotai/kimi-k2.6".into();
        p.cli = PathBuf::from("opencode");
        p.resume_flag = "--session".into();
        let spec = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "SECRET-PROMPT",
            Some("ses_1"),
            false,
        );
        assert_eq!(spec.program, PathBuf::from("opencode"));
        assert!(spec.args.iter().any(|a| a == "run"));
        assert!(spec.args.windows(2).any(|w| w == ["--format", "json"]));
        assert!(spec.args.contains(&"--auto".into()));
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--model", "moonshotai/kimi-k2.6"]));
        assert!(spec.args.windows(2).any(|w| w == ["--session", "ses_1"]));
        assert!(spec
            .args
            .windows(2)
            .any(|w| w == ["--file", "/wt/.atr/prompt.md"]));
        // OpenCode 2.x rejects both flags ("Unrecognized flag") and exits 1.
        assert!(!spec.args.iter().any(|a| a == "--dir"), "{:?}", spec.args);
        assert!(
            !spec.args.iter().any(|a| a == "--system"),
            "{:?}",
            spec.args
        );
        assert_eq!(spec.cwd, PathBuf::from("/wt"));
        assert!(!spec.args.iter().any(|a| a.contains("SECRET-PROMPT")));
        assert!(spec.stdin_text.is_none());
    }

    #[test]
    fn opencode_run_denies_shell_via_config_content() {
        let mut p = stub("opencode");
        p.cli = PathBuf::from("/nonexistent/opencode");
        let spec = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "x",
            None,
            true,
        );
        let (_, v) = spec
            .env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
            .expect("OPENCODE_CONFIG_CONTENT set");
        let j: Value = serde_json::from_str(v).unwrap();
        let denied: Vec<&str> = j["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["effect"] == "deny")
            .map(|r| r["action"].as_str().unwrap())
            .collect();
        for a in [
            "shell",
            "execute",
            "external_directory",
            "subagent",
            "skill",
        ] {
            assert!(denied.contains(&a), "{a} not denied: {v}");
        }
        // Unknown version (missing binary): the 1.x map is written too.
        assert_eq!(j["permission"]["bash"], "deny", "{v}");
        assert_eq!(j["permission"]["external_directory"], "deny", "{v}");
        assert_eq!(j["permission"]["skill"], "deny", "{v}");
        // Other CLIs get no extra env.
        let c = build_command(
            &stub("claude"),
            Path::new("/wt"),
            Path::new("/p"),
            "x",
            None,
            true,
        );
        assert!(c.env.is_empty());
    }

    #[test]
    fn opencode_config_content_by_version_and_opt_in() {
        let v2: Value =
            serde_json::from_str(&opencode_config_content(Some(2), false, None)).unwrap();
        assert!(v2.get("permission").is_none(), "{v2}");
        assert!(v2["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["action"] == "shell"));
        let v1: Value =
            serde_json::from_str(&opencode_config_content(Some(1), false, None)).unwrap();
        assert!(v1.get("permissions").is_none(), "{v1}");
        assert_eq!(v1["permission"]["bash"], "deny");
        // allow_shell keeps the shell but still denies leaving the worktree.
        let ok: Value =
            serde_json::from_str(&opencode_config_content(Some(2), true, None)).unwrap();
        let acts: Vec<_> = ok["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["action"].clone())
            .collect();
        assert!(!acts.contains(&Value::from("shell")), "{ok}");
        assert!(acts.contains(&Value::from("external_directory")), "{ok}");
        // The caller's own config content is kept; atr's denies come last.
        let mine =
            r#"{"model":"x/y","permissions":[{"action":"read","resource":"*","effect":"allow"}]}"#;
        let m: Value =
            serde_json::from_str(&opencode_config_content(Some(2), false, Some(mine))).unwrap();
        assert_eq!(m["model"], "x/y");
        let rules = m["permissions"].as_array().unwrap();
        assert_eq!(rules[0]["action"], "read");
        assert_eq!(rules.last().unwrap()["effect"], "deny");
        // Junk is ignored, not an error.
        assert!(opencode_config_content(None, false, Some("not json")).contains("permissions"));
    }

    #[test]
    fn parses_opencode_versions() {
        assert_eq!(parse_opencode_major("opencode v2.0.28\n"), Some(2));
        assert_eq!(parse_opencode_major("1.0.132"), Some(1));
        assert_eq!(parse_opencode_major("opencode 1.0.132"), Some(1));
        assert_eq!(parse_opencode_major("garbage"), None);
        assert_eq!(opencode_major(Path::new("/nonexistent/opencode")), None);
    }

    #[test]
    fn classify_only_structured_errors() {
        let success_mentions_quota: Value = serde_json::from_str(
            r#"{"type":"result","is_error":false,"result":"fixed issue 429 and mentioned quota","usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&success_mentions_quota), None);

        let limit: Value = serde_json::from_str(
            r#"{"type":"result","is_error":true,"result":"rate limit exceeded (429)"}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&limit), Some(ErrorClass::Limit));

        let auth: Value = serde_json::from_str(
            r#"{"type":"result","is_error":true,"result":"authentication failed: unauthorized"}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&auth), Some(ErrorClass::Auth));

        let failed: Value = serde_json::from_str(
            r#"{"type":"turn.failed","error":{"code":429,"message":"too many requests"}}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&failed), Some(ErrorClass::Limit));

        let grok_limit: Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"UsageLimitReached","message":"weekly cap"}}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&grok_limit), Some(ErrorClass::Limit));
        let grok_pool: Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"UsagePoolExhausted","message":"pool empty"}}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&grok_pool), Some(ErrorClass::Limit));
        let grok_rl: Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"RateLimited","message":"slow down"}}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&grok_rl), Some(ErrorClass::Limit));

        let grok_unavail: Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"ServiceUnavailable","message":"try later"}}"#,
        )
        .unwrap();
        assert_eq!(
            classify_error_value(&grok_unavail),
            Some(ErrorClass::Unavailable)
        );
        let grok_net: Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"NetworkError","message":"connection reset by peer"}}"#,
        )
        .unwrap();
        assert_eq!(
            classify_error_value(&grok_net),
            Some(ErrorClass::Unavailable)
        );
        let grok_global: Value = serde_json::from_str(
            r#"{"type":"error","error":{"type":"GlobalRateLimit","message":"global"}}"#,
        )
        .unwrap();
        assert_eq!(
            classify_error_value(&grok_global),
            Some(ErrorClass::Unavailable)
        );
        let dns: Value = serde_json::from_str(
            r#"{"type":"error","error":{"message":"getaddrinfo: nodename nor servname provided"}}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&dns), Some(ErrorClass::Unavailable));
        let over: Value = serde_json::from_str(
            r#"{"type":"result","is_error":true,"result":"overloaded (529)"}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&over), Some(ErrorClass::Unavailable));
        let gw: Value = serde_json::from_str(
            r#"{"type":"turn.failed","error":{"code":504,"message":"gateway timeout"}}"#,
        )
        .unwrap();
        assert_eq!(classify_error_value(&gw), Some(ErrorClass::Unavailable));
    }

    #[test]
    fn keychain_lock_is_detected() {
        assert!(looks_like_keychain_lock(
            "Could not access the login keychain (locked)"
        ));
        assert!(looks_like_keychain_lock("User interaction is not allowed."));
        assert!(!looks_like_keychain_lock("cursor-agent 2026.10.01"));
    }

    #[tokio::test]
    async fn version_check_detects_locked_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("cursor-agent");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'Could not access the login keychain (locked)' >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut p = stub("cursor");
        p.cli = script;
        let v = check_version(&p).await;
        assert!(v.keychain_locked);
        assert_eq!(
            v.error.as_deref(),
            Some("keychain locked (SSH session), run inside the GUI session")
        );
    }

    #[test]
    fn prompt_is_never_passed_on_argv() {
        let mut p = stub("claude");
        p.prompt_mode = "stdin".into();
        let spec = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "SECRET PROMPT BODY",
            None,
            false,
        );
        assert!(spec.args.iter().all(|a| !a.contains("SECRET PROMPT BODY")));
        assert_eq!(spec.stdin_text.as_deref(), Some("SECRET PROMPT BODY"));

        let mut g = stub("grok");
        g.prompt_mode = "file".into();
        g.prompt_file_prefix = "--prompt-file=".into();
        let spec = build_command(
            &g,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "SECRET PROMPT BODY",
            None,
            false,
        );
        assert!(spec
            .args
            .iter()
            .any(|a| a == "--prompt-file=/wt/.atr/prompt.md"));
        assert!(spec.args.iter().all(|a| !a.contains("SECRET PROMPT BODY")));
    }

    #[test]
    fn codex_command_uses_overrides() {
        let p = stub("codex");
        let spec = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "hello",
            None,
            false,
        );
        assert!(spec
            .args
            .windows(2)
            .any(|w| w[0] == "-c" && w[1].contains("model_provider")));
        assert!(spec.args.contains(&"exec".into()));
        assert!(spec.args.iter().all(|a| a != "hello"));
        assert_eq!(spec.stdin_text.as_deref(), Some("hello"));
        let resume = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "more",
            Some("thr-1"),
            false,
        );
        assert_eq!(resume.args[0], "exec");
        assert_eq!(resume.args[1], "resume");
        assert_eq!(resume.args[2], "thr-1");
    }

    #[test]
    fn grok_new_session_uses_session_id_flag() {
        let mut g = stub("grok");
        g.session_id_flag = "--session-id".into();
        g.resume_flag = "--resume".into();
        g.prompt_mode = "file".into();
        g.prompt_file_prefix = "--prompt-file=".into();
        let sid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let start = build_command(
            &g,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "hi",
            Some(sid),
            true,
        );
        assert!(
            start
                .args
                .windows(2)
                .any(|w| w[0] == "--session-id" && w[1] == sid),
            "new grok session must pass --session-id, got {:?}",
            start.args
        );
        assert!(!start.args.iter().any(|a| a == "--resume"));

        let resume = build_command(
            &g,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "more",
            Some(sid),
            false,
        );
        assert!(
            resume
                .args
                .windows(2)
                .any(|w| w[0] == "--resume" && w[1] == sid),
            "stall retry must --resume the generated id, got {:?}",
            resume.args
        );
        assert!(!resume.args.iter().any(|a| a == "--session-id"));
        assert!(start.args.windows(2).any(|w| w == ["--max-turns", "30"]));
    }

    #[test]
    fn grok_fork_session_flags() {
        let mut g = stub("grok");
        g.kind = "grok".into();
        g.prompt_mode = "file".into();
        g.prompt_file_prefix = "--prompt-file=".into();
        let spec = build_command_opts(
            &g,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "retry",
            Some("new-sid"),
            false,
            Some("old-sid"),
            None,
        );
        assert!(
            spec.args.windows(2).any(|w| w == ["-r", "old-sid"]),
            "{:?}",
            spec.args
        );
        assert!(spec.args.iter().any(|a| a == "--fork-session"));
        assert!(spec.args.windows(2).any(|w| w == ["-s", "new-sid"]));
        assert!(!spec.args.iter().any(|a| a == "--resume"));
    }

    #[test]
    fn grok_usage_cli_subtracts_cache_reads() {
        let v: Value = serde_json::from_str(
            r#"{"session":{"inputTokens":120,"cachedReadTokens":20,"cacheCreationTokens":5,"outputTokens":8,"costUsdTicks":2500,"turns":[{}]}}"#,
        )
        .unwrap();
        let u = parse_grok_usage_cli(&v).unwrap();
        assert_eq!(u.input, 100);
        assert_eq!(u.cache_read, 20);
        assert_eq!(u.cache_write, 5);
        assert_eq!(u.output, 8);
        assert!((u.cost_usd.unwrap() - 2.5e-7).abs() < 1e-15);
        // Real Grok Build 1.0.52 output from the Mini: 126833600 ticks = $0.0126836.
        let real: Value = serde_json::from_str(
            r#"{"sessionId":"s","session":{"inputTokens":19090,"outputTokens":142,"cachedReadTokens":1152,"cacheCreationTokens":0,"costUsdTicks":126833600,"primaryModelId":"grok-4.7-build"}}"#,
        )
        .unwrap();
        let r = parse_grok_usage_cli(&real).unwrap();
        assert!((r.cost_usd.unwrap() - 0.01268336).abs() < 1e-12);
        assert_eq!(r.input, 19090 - 1152);
    }

    #[test]
    fn grok_usage_record_keeps_cache_reads() {
        // Run 128 on the Mini (E-ATR-CACHE): `grok usage` reported 81792 of
        // 117874 input tokens as cache reads (69.4%); atr stored cache_read 0.
        let raw: Value = serde_json::from_str(
            r#"{"sessionId":"0f5cd62a-4e84-4649-9e0b-4d9558d478f6","source":"grok usage","usage":{"cacheCreationTokens":0,"cachedReadTokens":81792,"cost_usd":0.03995612,"inputTokens":117874,"outputTokens":743}}"#,
        )
        .unwrap();
        let u = extract_usage("grok", &raw);
        assert_eq!(u.cache_read, 81792);
        assert_eq!(u.input, 117874 - 81792, "input stored uncached");
        assert_eq!(u.cache_write, 0);
        assert_eq!(u.output, 743);
        assert!((u.cost_usd.unwrap() - 0.03995612).abs() < 1e-12);
        let hit = cache_hit_ratio("grok", &u).unwrap();
        assert!((hit - 0.6939).abs() < 0.001, "hit {hit}");
        // Same numbers as parsing the CLI's own output directly.
        let cli: Value = serde_json::from_str(
            r#"{"sessionId":"0f5cd62a-4e84-4649-9e0b-4d9558d478f6","session":{"inputTokens":117874,"outputTokens":743,"cachedReadTokens":81792,"cacheCreationTokens":0,"reasoningTokens":270,"totalTokens":118617,"modelCalls":6,"costUsdTicks":399561200,"turnCount":1,"primaryModelId":"grok-4.7-build"}}"#,
        )
        .unwrap();
        let c = parse_grok_usage_cli(&cli).unwrap();
        assert_eq!(
            (c.input, c.cache_read, c.output),
            (u.input, u.cache_read, u.output)
        );
    }

    #[test]
    fn grok_stream_timeline_types() {
        for ty in [
            "text",
            "thought",
            "tool_call",
            "tool_call_update",
            "end",
            "SubagentCompleted",
        ] {
            let line = format!(r#"{{"type":"{ty}","text":"x"}}"#);
            assert!(parse_line("grok", &line).is_some(), "{ty} should parse");
        }
        let usage = parse_line(
            "grok",
            r#"{"type":"usage","usage":{"input_tokens":1,"output_tokens":2}}"#,
        )
        .unwrap();
        assert!(matches!(usage, ParsedEvent::Usage { .. }));
    }

    #[test]
    fn claude_permission_mode_is_passed() {
        let mut p = stub("claude");
        p.permission_mode = "bypassPermissions".into();
        p.prompt_mode = "stdin".into();
        let spec = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "hi",
            None,
            false,
        );
        assert!(
            spec.args
                .windows(2)
                .any(|w| w[0] == "--permission-mode" && w[1] == "bypassPermissions"),
            "headless Claude needs --permission-mode, got {:?}",
            spec.args
        );
    }

    #[test]
    fn permission_denials_is_not_success() {
        // A denial with no finished text is still needs_attention.
        let empty: Value = serde_json::from_str(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"","permission_denials":[{"tool_name":"Edit"}],"usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
        .unwrap();
        assert!(result_needs_attention(&empty));
        match parse_value("claude", &empty).unwrap() {
            ParsedEvent::Usage { is_error, .. } => assert!(is_error),
            other => panic!("{other:?}"),
        }

        let errored: Value = serde_json::from_str(
            r#"{"type":"result","subtype":"error","is_error":true,"result":"ok","permission_denials":[{"tool_name":"Bash"}],"usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
        .unwrap();
        assert!(result_needs_attention(&errored));

        let stopped: Value = serde_json::from_str(
            r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"permission_denied","result":"VERDICT: PASS 48/48","permission_denials":[{"tool_name":"Bash"}],"usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
        .unwrap();
        assert!(result_needs_attention(&stopped));

        // Recovered denial on a finished successful turn (Mini #277 final result,
        // and M1 #277 intermediate result events). Must not poison the run.
        let recovered: Value = serde_json::from_str(
            r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","result":"VERDICT: PASS. TOTAL: 48/48","permission_denials":[{"tool_name":"Bash"}],"usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
        .unwrap();
        assert!(!result_needs_attention(&recovered));
        match parse_value("claude", &recovered).unwrap() {
            ParsedEvent::Usage { is_error, .. } => assert!(!is_error),
            other => panic!("{other:?}"),
        }

        let unfinished: Value = serde_json::from_str(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"I wasn't able to finish the work","permission_denials":[],"usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
        .unwrap();
        assert!(result_needs_attention(&unfinished));

        let ok: Value = serde_json::from_str(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"done","permission_denials":[],"usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
        .unwrap();
        assert!(!result_needs_attention(&ok));
    }

    #[test]
    fn session_uuid_is_v4() {
        let id = new_session_uuid();
        let parts: Vec<_> = id.split('-').collect();
        assert_eq!(parts.len(), 5, "{id}");
        assert_eq!(parts[0].len(), 8);
        assert_eq!(parts[1].len(), 4);
        assert_eq!(parts[2].len(), 4);
        assert!(parts[2].starts_with('4'), "{id}");
        assert_eq!(parts[3].len(), 4);
        assert!(
            matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'),
            "{id}"
        );
        assert_eq!(parts[4].len(), 12);
    }

    #[test]
    fn each_cli_gets_its_system_prompt_slot() {
        let sys = Path::new("/wt/.atr/system.md");
        let mut claude = stub("claude");
        claude.prompt_mode = "stdin".into();
        let c = build_command_opts(
            &claude,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(sys),
        );
        assert!(
            c.args
                .windows(2)
                .any(|w| w == ["--append-system-prompt-file", "/wt/.atr/system.md"]),
            "{:?}",
            c.args
        );
        assert!(!c.args.iter().any(|a| a == "var"), "prefix stays off argv");

        let dir = tempfile::tempdir().unwrap();
        let grok_sys = dir.path().join("system.md");
        let rules = "atr grok rules\n";
        std::fs::write(&grok_sys, rules).unwrap();
        let mut grok = stub("grok");
        grok.prompt_mode = "file".into();
        grok.prompt_file_prefix = "--prompt-file=".into();
        let g = build_command_opts(
            &grok,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(&grok_sys),
        );
        assert!(
            g.args
                .windows(2)
                .any(|w| w[0] == "--rules" && w[1] == rules),
            "{:?}",
            g.args
        );
        assert!(
            !g.args.iter().any(|a| a.contains("system.md")),
            "grok --rules must be the file text, got {:?}",
            g.args
        );

        let mut oc = stub("opencode");
        oc.kind = "opencode".into();
        let o = build_command_opts(
            &oc,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(sys),
        );
        assert!(
            o.args
                .windows(2)
                .any(|w| w == ["--file", "/wt/.atr/system.md"]),
            "{:?}",
            o.args
        );
        let sys_at = o
            .args
            .iter()
            .position(|a| a == "/wt/.atr/system.md")
            .unwrap();
        let prompt_at = o
            .args
            .iter()
            .position(|a| a == "/wt/.atr/prompt.md")
            .unwrap();
        assert!(
            sys_at < prompt_at,
            "stable prefix must be attached first: {:?}",
            o.args
        );

        let mut cx = stub("codex");
        cx.kind = "codex".into();
        let x = build_command_opts(
            &cx,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(sys),
        );
        assert!(
            x.args
                .iter()
                .any(|a| a.starts_with("model_instructions_file=") && a.contains("system.md")),
            "{:?}",
            x.args
        );
        assert_eq!(x.stdin_text.as_deref(), Some("var"));

        let resume = build_command_opts(
            &claude,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "only delta",
            Some("sid"),
            false,
            None,
            None,
        );
        assert!(!resume
            .args
            .iter()
            .any(|a| a.contains("append-system-prompt") || a == "--rules"));
    }

    #[test]
    fn grok_rules_argv_is_file_text_not_path() {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path().join("system.md");
        // Shell metacharacters must survive as one argv element. `Command::arg`
        // does not interpolate them; this asserts the vector we hand it.
        let rules = "Follow atr.\nDo not expand $HOME or `uname` or \"quotes\".\n$(echo no)\n";
        std::fs::write(&sys, rules).unwrap();
        let path = sys.display().to_string();
        let mut grok = stub("grok");
        grok.prompt_mode = "file".into();
        grok.prompt_file_prefix = "--prompt-file=".into();
        let g = super::build_command_opts(
            &grok,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(&sys),
        )
        .unwrap();
        assert!(
            g.args
                .windows(2)
                .any(|w| w[0] == "--rules" && w[1] == rules),
            "argv must contain the rules text: {:?}",
            g.args
        );
        assert!(
            !g.args.iter().any(|a| a == &path),
            "argv must not contain the rules path {path}: {:?}",
            g.args
        );

        grok.system_prompt_flag = "--append-system-prompt".into();
        let alias = super::build_command_opts(
            &grok,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(&sys),
        )
        .unwrap();
        assert!(
            alias
                .args
                .windows(2)
                .any(|w| w[0] == "--append-system-prompt" && w[1] == rules),
            "{:?}",
            alias.args
        );

        // A non-text override stays a path (no invented file flag).
        grok.system_prompt_flag = "--rules-file".into();
        let custom = super::build_command_opts(
            &grok,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(&sys),
        )
        .unwrap();
        assert!(
            custom
                .args
                .windows(2)
                .any(|w| w[0] == "--rules-file" && w[1] == path),
            "{:?}",
            custom.args
        );

        let missing = dir.path().join("missing.md");
        grok.system_prompt_flag = "--rules".into();
        let err = super::build_command_opts(
            &grok,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(&missing),
        )
        .unwrap_err();
        assert!(err.to_string().contains("read grok rules file"), "{err:#}");

        std::fs::write(&sys, "x".repeat(grok_rules_arg_limit() + 1)).unwrap();
        let err = super::build_command_opts(
            &grok,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(&sys),
        )
        .unwrap_err();
        assert!(err.to_string().contains("bytes"), "{err:#}");
    }

    #[test]
    fn codex_base_prompt_is_replaced_via_model_instructions_file() {
        let sys = Path::new("/wt/.atr/system.md");
        let mut cx = stub("codex");
        cx.kind = "codex".into();
        let x = build_command_opts(
            &cx,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(sys),
        );
        // `-c model_instructions_file="…"` as one pair; never the ignored
        // legacy `instructions_file` key.
        let at = x
            .args
            .iter()
            .position(|a| a == "model_instructions_file=\"/wt/.atr/system.md\"")
            .unwrap_or_else(|| panic!("{:?}", x.args));
        assert_eq!(x.args[at - 1], "-c");
        assert!(!x.args.iter().any(|a| a.starts_with("instructions_file=")));

        // No system file (resume delta): no key; codex keeps the base
        // instructions stored in the session.
        let r = build_command_opts(
            &cx,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "delta",
            Some("sid"),
            false,
            None,
            None,
        );
        assert!(!r.args.iter().any(|a| a.contains("instructions_file")));

        // An operator override wins; atr does not add a second one.
        cx.config_overrides = vec!["model_instructions_file = \"/mine.md\"".into()];
        let o = build_command_opts(
            &cx,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "var",
            None,
            true,
            None,
            Some(sys),
        );
        let n = o
            .args
            .iter()
            .filter(|a| a.contains("model_instructions_file"))
            .count();
        assert_eq!(n, 1, "{:?}", o.args);
        assert!(!o.args.iter().any(|a| a.contains("system.md")));
    }

    #[test]
    fn dir_confinement_adds_claude_add_dir_and_codex_sandbox() {
        let mut claude = stub("claude");
        claude.permission_mode = "bypassPermissions".into();
        let mut spec = build_command(
            &claude,
            Path::new("/notes"),
            Path::new("/state/prompts/t/prompt.md"),
            "hi",
            None,
            true,
        );
        apply_dir_confinement(&claude, &mut spec, Path::new("/notes"));
        assert!(
            spec.args.windows(2).any(|w| w == ["--add-dir", "/notes"]),
            "{:?}",
            spec.args
        );

        let mut codex = stub("codex");
        codex.sandbox = String::new();
        let mut spec = build_command(
            &codex,
            Path::new("/notes"),
            Path::new("/state/prompts/t/prompt.md"),
            "hi",
            None,
            true,
        );
        apply_dir_confinement(&codex, &mut spec, Path::new("/notes"));
        assert!(
            spec.args.windows(2).any(|w| w == ["-s", "workspace-write"]),
            "{:?}",
            spec.args
        );

        let gemini = stub("gemini");
        let mut spec = build_command(
            &gemini,
            Path::new("/notes"),
            Path::new("/state/prompts/t/prompt.md"),
            "hi",
            None,
            true,
        );
        apply_dir_confinement(&gemini, &mut spec, Path::new("/notes"));
        assert!(
            spec.args
                .windows(2)
                .any(|w| w == ["--include-directories", "/notes"]),
            "{:?}",
            spec.args
        );
    }
    #[test]
    fn codex_always_skips_git_repo_check() {
        // Regression: `dir`/`none` workspaces are not git repos; without the
        // flag codex exits 1 before reading the prompt. Both new and resumed
        // sessions must carry it.
        let p = stub("codex");
        for session in [None, Some("thr-9")] {
            let spec = build_command(
                &p,
                Path::new("/tmp/not-a-repo"),
                Path::new("/tmp/not-a-repo/.atr/prompt.md"),
                "hi",
                session,
                false,
            );
            assert!(
                spec.args.iter().any(|a| a == "--skip-git-repo-check"),
                "session={session:?} args={:?}",
                spec.args
            );
        }
    }

    #[test]
    fn grok_usage_cost_is_ticks_not_dollars() {
        // Regression: costUsdTicks is 1e-10 USD; reading it as dollars made
        // ~19k tokens show as $126.
        let v = serde_json::json!({"costUsdTicks": 1_268_336_000u64, "inputTokens": 19000});
        let u = parse_grok_usage_cli(&v).expect("usage");
        let cost = u.cost_usd.expect("cost");
        assert!((cost - 0.1268336).abs() < 1e-9, "cost={cost}");
        assert!(cost < 1.0);
        assert_eq!(GROK_TICKS_PER_USD, 1e10);
    }
}
