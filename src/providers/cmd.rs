use super::*;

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
#[allow(clippy::too_many_arguments)]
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
    if p.kind == "claude"
        && !args
            .iter()
            .chain(&p.extra_args)
            .any(|a| a == CLAUDE_EXCLUDE_DYNAMIC)
        && claude_supports_exclude_dynamic(&p.cli)
    {
        args.push(CLAUDE_EXCLUDE_DYNAMIC.into());
    }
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
pub(super) fn build_agy(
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
pub(super) fn codex_overrides_instructions(overrides: &[String]) -> bool {
    codex_override_sets(overrides, CODEX_INSTRUCTIONS_KEY)
}

/// True when a `-c key=value` override sets `key`.
fn codex_override_sets(overrides: &[String], key: &str) -> bool {
    overrides
        .iter()
        .any(|ov| ov.split_once('=').is_some_and(|(k, _)| k.trim() == key))
}

/// codex-cli config key that picks who reviews approval requests
/// (`user`, `auto_review`; `guardian_subagent` is the old alias).
pub const CODEX_APPROVALS_REVIEWER_KEY: &str = "approvals_reviewer";

/// The `-c` override atr pins on every headless Codex run. Codex 0.180 made eligible
/// `workspace-write` sessions default to automatic approval review; pinning
/// `user` keeps headless runs the same across Codex versions. A `-c`
/// override (not the 0.180 `--approvals-reviewer` flag) so older CLIs that
/// know the key accept it too.
pub const CODEX_APPROVALS_REVIEWER_PIN: &str = "approvals_reviewer=\"user\"";

/// codex-cli config key that controls the built-in web search tool
/// (`"disabled"`, `"cached"`, `"live"`).
pub const CODEX_WEB_SEARCH_KEY: &str = "web_search";

/// Default `-c` override added for codex-kind providers pointing at a
/// non-OpenAI `base_url` (#689). Some OpenAI-compatible servers reject the
/// Codex `web_search` tool with HTTP 400.
pub const CODEX_WEB_SEARCH_DISABLED: &str = "web_search=\"disabled\"";

/// Extract raw `key=value` override strings from `-c` / `--config` across
/// `args`, `extra_args`, and `config_overrides`, in CLI precedence order.
fn codex_override_strings<'a>(p: &'a Provider) -> Vec<&'a str> {
    let mut out = Vec::new();
    let cli: Vec<&'a str> = p
        .args
        .iter()
        .chain(&p.extra_args)
        .map(String::as_str)
        .collect();
    let mut i = 0;
    while i < cli.len() {
        let a = cli[i];
        if (a == "-c" || a == "--config") && i + 1 < cli.len() {
            out.push(cli[i + 1]);
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--config=").or_else(|| {
            a.strip_prefix("-c")
                .map(|r| r.strip_prefix('=').unwrap_or(r))
        }) {
            if rest.contains('=') {
                out.push(rest);
            }
        }
        i += 1;
    }
    for ov in &p.config_overrides {
        out.push(ov.as_str());
    }
    out
}

fn codex_override_has_key(p: &Provider, key: &str) -> bool {
    codex_override_strings(p)
        .into_iter()
        .any(|ov| ov.split_once('=').is_some_and(|(k, _)| k.trim() == key))
}

fn unquote_toml_str(v: &str) -> &str {
    let v = v.trim();
    if (v.starts_with('"') && v.ends_with('"') && v.len() >= 2)
        || (v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2)
    {
        &v[1..v.len() - 1]
    } else {
        v
    }
}

/// Parse a single `-c` override value as TOML (handling escaped strings and
/// inline tables), falling back to unquoted Codex CLI shorthand. Only the
/// single assigned value is read; any trailing newline-separated assignment is
/// never interpreted as another key.
fn parse_codex_override_value(raw_val: &str) -> toml::Value {
    let trimmed = raw_val.trim();
    if let Ok(mut table) = toml::from_str::<toml::Table>(&format!("v = {trimmed}")) {
        if let Some(v) = table.remove("v") {
            return v;
        }
    }
    toml::Value::String(unquote_toml_str(trimmed).to_string())
}

fn parse_single_toml_key_segment(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        if let toml::Value::String(decoded) = parse_codex_override_value(s) {
            return (!decoded.is_empty()).then_some(decoded);
        }
        return None;
    }
    if s.contains('.') || s.contains(char::is_whitespace) {
        return None;
    }
    Some(s.to_string())
}

fn model_provider_base_url_id(key: &str) -> Option<String> {
    let rest = key
        .strip_prefix("model_providers.")?
        .strip_suffix(".base_url")?;
    parse_single_toml_key_segment(rest)
}

fn model_provider_table_id(key: &str) -> Option<String> {
    let rest = key.strip_prefix("model_providers.")?;
    parse_single_toml_key_segment(rest)
}

enum CodexBaseUrlEntry {
    /// `url = None` means the provider table was replaced without a `base_url`,
    /// invalidating any earlier URL for that provider.
    Provider {
        id: String,
        url: Option<String>,
    },
    OpenAiAlias(Option<String>),
    Bare(Option<String>),
}

/// Effective `base_url` configured on a Codex provider via `config_overrides`
/// (or `-c`/`--config` in `args`/`extra_args`), if any.
///
/// Parses each override's value as TOML (handling escaped strings and inline
/// tables such as `model_providers.local={base_url="..."}`), falling back to
/// unquoted Codex CLI shorthand.
///
/// When `model_provider` is omitted, Codex defaults to the built-in `openai`
/// provider, so only URLs that apply to the active provider are considered
/// (`openai_base_url` applies only to `openai`).
fn codex_base_url(p: &Provider) -> Option<String> {
    let mut active_provider: Option<String> = None;
    let mut entries: Vec<CodexBaseUrlEntry> = Vec::new();

    for ov in codex_override_strings(p) {
        let Some((raw_key, raw_val)) = ov.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let val = parse_codex_override_value(raw_val);
        if key == "model_provider" {
            if let Some(s) = val.as_str() {
                active_provider = Some(s.to_string());
            }
        } else if key == "openai_base_url" {
            entries.push(CodexBaseUrlEntry::OpenAiAlias(
                val.as_str().map(str::to_string),
            ));
        } else if key == "base_url" {
            entries.push(CodexBaseUrlEntry::Bare(val.as_str().map(str::to_string)));
        } else if let Some(id) = model_provider_base_url_id(key) {
            entries.push(CodexBaseUrlEntry::Provider {
                id,
                url: val.as_str().map(str::to_string),
            });
        } else if let Some(id) = model_provider_table_id(key) {
            if let Some(tbl) = val.as_table() {
                let url = tbl
                    .get("base_url")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                entries.push(CodexBaseUrlEntry::Provider { id, url });
            }
        }
    }

    let latest = match active_provider.as_deref().unwrap_or("openai") {
        "openai" => entries.iter().rev().find(|e| match e {
            CodexBaseUrlEntry::Provider { id, .. } => id == "openai",
            CodexBaseUrlEntry::OpenAiAlias(_) | CodexBaseUrlEntry::Bare(_) => true,
        }),
        active => entries.iter().rev().find(|e| match e {
            CodexBaseUrlEntry::Provider { id, .. } => id == active,
            CodexBaseUrlEntry::Bare(_) => true,
            CodexBaseUrlEntry::OpenAiAlias(_) => false,
        }),
    };

    let url = match latest {
        Some(
            CodexBaseUrlEntry::Provider { url, .. }
            | CodexBaseUrlEntry::OpenAiAlias(url)
            | CodexBaseUrlEntry::Bare(url),
        ) => url.as_deref(),
        None => None,
    };

    url.map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
}

fn extract_url_host(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let after_scheme = match s.split_once("://") {
        Some((_, rest)) => rest,
        None => s,
    };
    let authority = after_scheme.split(['/', '?', '#']).next()?.trim();
    if authority.is_empty() || authority.contains(char::is_whitespace) {
        return None;
    }
    let hostport = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        let (addr, _) = rest.split_once(']')?;
        addr
    } else {
        hostport.split_once(':').map(|(h, _)| h).unwrap_or(hostport)
    };
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// True for OpenAI and Azure OpenAI endpoints (`openai.com`, `*.openai.com`,
/// `*.openai.azure.com`).
fn is_openai_host(host: &str) -> bool {
    let h = host.strip_suffix('.').unwrap_or(host);
    if h.is_empty() || h.starts_with('.') {
        return false;
    }
    h == "openai.com" || h.ends_with(".openai.com") || h.ends_with(".openai.azure.com")
}

fn codex_has_non_openai_base_url(p: &Provider) -> bool {
    let Some(url) = codex_base_url(p) else {
        return false;
    };
    extract_url_host(&url).is_some_and(|h| !is_openai_host(&h))
}

/// True when the operator already chose `web_search`, through a
/// `-c web_search=...` override or `--search` in `args` / `extra_args`.
fn codex_web_search_chosen(p: &Provider) -> bool {
    let flag = p.args.iter().chain(&p.extra_args).any(|a| a == "--search");
    flag || codex_override_has_key(p, CODEX_WEB_SEARCH_KEY)
}

/// True when the operator already chose the approvals reviewer, through a
/// `-c approvals_reviewer=...` override or a reviewer flag in `args` /
/// `extra_args`. atr then leaves the choice alone.
fn codex_reviewer_chosen(p: &Provider) -> bool {
    let flag = p.args.iter().chain(&p.extra_args).any(|a| {
        a == "--approvals-reviewer"
            || a.starts_with("--approvals-reviewer=")
            || a == "--approve-for-me"
            || a == "--dangerously-bypass-approvals-and-sandbox"
    });
    flag || codex_override_has_key(p, CODEX_APPROVALS_REVIEWER_KEY)
}

pub(super) fn build_codex(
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
    if !codex_reviewer_chosen(p) {
        args.push("-c".into());
        args.push(CODEX_APPROVALS_REVIEWER_PIN.into());
    }
    if codex_has_non_openai_base_url(p) && !codex_web_search_chosen(p) {
        args.push("-c".into());
        args.push(CODEX_WEB_SEARCH_DISABLED.into());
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

pub(super) fn build_opencode(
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

/// Claude Code flag that moves the per-machine system-prompt sections (cwd,
/// environment, memory paths, git status) into the first user message, so the
/// base system prompt plus atr's `--append-system-prompt-file` prefix is the
/// same bytes for every task, slot and branch (#626).
pub const CLAUDE_EXCLUDE_DYNAMIC: &str = "--exclude-dynamic-system-prompt-sections";

#[cfg(test)]
thread_local! {
    static TEST_CLAUDE_HELP: std::cell::RefCell<std::collections::HashMap<PathBuf, bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Test hook: while the returned guard lives, the Claude CLI at `cli` does
/// (or does not) list [`CLAUDE_EXCLUDE_DYNAMIC`] in `--help`. Per thread, so
/// parallel tests do not see each other's answers; unset means unsupported.
/// Dropping the guard clears the entry, also when the test panics.
#[cfg(test)]
pub fn fake_claude_exclude_dynamic(cli: &Path, supported: bool) -> FakeClaudeHelp {
    let guard = FakeClaudeHelp(cli.to_path_buf());
    guard.set(supported);
    guard
}

/// Guard from [`fake_claude_exclude_dynamic`].
#[cfg(test)]
pub struct FakeClaudeHelp(PathBuf);

#[cfg(test)]
impl FakeClaudeHelp {
    /// Change the faked answer for the same CLI.
    pub fn set(&self, supported: bool) {
        TEST_CLAUDE_HELP.with(|m| m.borrow_mut().insert(self.0.clone(), supported));
    }
}

#[cfg(test)]
impl Drop for FakeClaudeHelp {
    fn drop(&mut self) {
        // `try_with`: never panic while the thread-local is being torn down.
        let _ = TEST_CLAUDE_HELP.try_with(|m| m.borrow_mut().remove(&self.0));
    }
}

/// True when `cli --help` lists [`CLAUDE_EXCLUDE_DYNAMIC`]. Older Claude Code
/// builds reject unknown flags, so the flag is only passed when the CLI says it
/// has it. Cached per resolved binary and its mtime, so an upgrade in place is
/// probed again; a missing binary or a failed probe is `false`.
pub fn claude_supports_exclude_dynamic(cli: &Path) -> bool {
    #[cfg(test)]
    {
        // Unit tests never run a real `claude --help`: off unless set.
        TEST_CLAUDE_HELP.with(|m| m.borrow().get(cli).copied().unwrap_or(false))
    }
    #[cfg(not(test))]
    {
        probe_claude_help(cli)
    }
}

type HelpKey = (PathBuf, Option<std::time::SystemTime>);
type HelpCache = std::sync::Mutex<std::collections::HashMap<HelpKey, HelpProbe>>;

/// How long a failed `--help` probe is remembered before it is tried again.
pub(super) const HELP_PROBE_RETRY: Duration = Duration::from_secs(600);

/// A cached `--help` probe: a definite answer, or the time a probe failed.
#[derive(Clone, Copy)]
pub(super) enum HelpProbe {
    Known(bool),
    FailedAt(std::time::Instant),
}

#[cfg_attr(test, allow(dead_code))]
fn probe_claude_help(cli: &Path) -> bool {
    use std::sync::OnceLock;
    static CACHE: OnceLock<HelpCache> = OnceLock::new();
    let resolved = if cli.components().count() > 1 {
        Some(cli.to_path_buf())
    } else {
        crate::config::find_in_path(&cli.to_string_lossy())
    };
    let Some(resolved) = resolved.and_then(|p| std::fs::canonicalize(p).ok()) else {
        return false;
    };
    let mtime = std::fs::metadata(&resolved).and_then(|m| m.modified()).ok();
    let cache = CACHE.get_or_init(Default::default);
    cached_help_probe(cache, (resolved, mtime), std::time::Instant::now(), || {
        let mut cmd = std::process::Command::new(cli);
        // Run from a neutral directory: `--help` must never act on whatever
        // repo atr happens to be started in.
        cmd.arg("--help")
            .stdin(Stdio::null())
            .current_dir(std::env::temp_dir());
        let out = crate::util::output_with_timeout(&mut cmd, Duration::from_secs(15)).ok()?;
        if !out.status.success() {
            return None;
        }
        // Some builds print help to stderr; read both.
        let mut help = out.stdout;
        help.push(b'\n');
        help.extend_from_slice(&out.stderr);
        Some(help_lists_flag(&help, CLAUDE_EXCLUDE_DYNAMIC))
    })
}

/// Look `key` up in `cache`, else run `probe`. A definite answer (`Some`,
/// from a successful `--help`) is cached for good. A timeout, spawn error or
/// non-zero exit is `false` and is remembered for [`HELP_PROBE_RETRY`], so a
/// broken CLI is not probed (up to 15s) on every command, yet is tried again
/// later. A racing probe can never turn a cached `true` into `false`.
pub(super) fn cached_help_probe(
    cache: &HelpCache,
    key: HelpKey,
    now: std::time::Instant,
    probe: impl FnOnce() -> Option<bool>,
) -> bool {
    match cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        Some(HelpProbe::Known(v)) => return *v,
        Some(HelpProbe::FailedAt(t)) if now.saturating_duration_since(*t) < HELP_PROBE_RETRY => {
            return false
        }
        _ => {}
    }
    let result = probe();
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    let slot = cache.entry(key).or_insert(HelpProbe::FailedAt(now));
    match (result, *slot) {
        (Some(v), HelpProbe::Known(old)) => *slot = HelpProbe::Known(old || v),
        (Some(v), HelpProbe::FailedAt(_)) => *slot = HelpProbe::Known(v),
        (None, HelpProbe::Known(_)) => {}
        (None, HelpProbe::FailedAt(_)) => *slot = HelpProbe::FailedAt(now),
    }
    matches!(slot, HelpProbe::Known(true))
}

/// `flag` appears as a whole word in `--help` output.
/// ANSI escapes (bold, colour) are stripped first.
pub(super) fn help_lists_flag(help: &[u8], flag: &str) -> bool {
    crate::detect::strip_ansi(&String::from_utf8_lossy(help))
        .split(|c: char| c.is_whitespace() || c == ',' || c == '=' || c == '[' || c == ']')
        .any(|w| w == flag)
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
pub(super) fn grok_rules_flag_is_text(flag: &str) -> bool {
    matches!(flag, "--rules" | "--append-system-prompt")
}

/// Largest `--rules` value this OS will accept as one argv element.
///
/// Linux `execve` rejects a single string longer than `MAX_ARG_STRLEN`
/// (32 pages, not counting the trailing NUL). Other Unixes bound the whole
/// argv plus environment by `ARG_MAX`; 64 KiB is left for the rest of the
/// command. The value is passed with `Command::arg`, which does not run a
/// shell, so the limit is the kernel's, not quoting.
pub(super) fn grok_rules_arg_limit() -> usize {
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
pub(super) fn sysconf_usize(name: libc::c_int) -> Option<usize> {
    // SAFETY: `sysconf` reads a process-wide limit. `name` is a `_SC_*`
    // constant; a negative return means the call failed.
    let v = unsafe { libc::sysconf(name) };
    if v > 0 {
        Some(v as usize)
    } else {
        None
    }
}

pub(super) fn read_grok_rules(path: &Path) -> Result<String> {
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

/// Whether the stable prefix goes to the CLI's system-prompt slot (written
/// to `system.md`) instead of the prompt text. Codex always has one
/// (`model_instructions_file`); Claude, Grok and OpenCode through
/// `system_prompt_flag`. agy has none (#524): its only system-prompt input is
/// an `always_on` rules file in the workspace (`.agents/rules/`), truncated
/// past 24 KB, and its prompt cache does not reach across conversations, so
/// the prefix stays at the top of the prompt. A `system_prompt_flag` set on
/// an agy provider is ignored rather than dropping the prefix.
pub fn has_system_prompt_slot(p: &Provider) -> bool {
    match p.kind.as_str() {
        "codex" => true,
        "agy" => false,
        _ => !p.system_prompt_flag.trim().is_empty(),
    }
}

pub(super) fn attach_system_prompt(
    p: &Provider,
    args: &mut Vec<String>,
    path: Option<&Path>,
) -> Result<()> {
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

pub(super) fn attach_prompt(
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
