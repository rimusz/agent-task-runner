use super::*;
use crate::util::ResultLogExt;

pub fn is_tui_key(key: &str) -> bool {
    key.strip_prefix(SESSION_PREFIX)
        .is_some_and(|rest| !rest.is_empty())
}

/// `work` or `cli-work` → `cli-work`. Default name is [`DEFAULT_SESSION`].
/// Keep this key stable: `/model` meta is `tui-model:<key>:<provider>`.
pub fn tui_task_key(name: &str) -> Result<String> {
    let raw = name.trim();
    let raw = raw.strip_prefix(SESSION_PREFIX).unwrap_or(raw);
    if raw.is_empty() {
        bail!("session name is empty");
    }
    if raw.len() > 40 {
        bail!("session name is too long (max 40)");
    }
    if !raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("session name {raw:?} must be letters, digits, '-' or '_'");
    }
    Ok(format!("{SESSION_PREFIX}{raw}"))
}

/// User-facing session label. `None` for the default `cli-default` key
/// so chrome does not shout the internal task id as if it were a model.
pub fn session_chrome_label(key: &str) -> Option<&str> {
    let name = key.strip_prefix(SESSION_PREFIX).unwrap_or(key);
    if name == DEFAULT_SESSION {
        None
    } else {
        Some(name)
    }
}

/// Bold title: `atr tui` for the default session, `atr tui  work` otherwise.
pub fn session_title(key: &str) -> String {
    match session_chrome_label(key) {
        None => " atr tui ".into(),
        Some(name) => format!(" atr tui  {name} "),
    }
}

/// True when composer text is a provider turn: any non-slash line that
/// is not empty, not whitespace, and not control-only garbage.
/// Real English (including `what can you do for me?`) is always a turn.
pub fn is_turn_text(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && t.chars().any(|c| !c.is_control())
}

pub fn model_meta_key(task_key: &str, provider: &str) -> String {
    format!("{MODEL_META_PREFIX}{task_key}:{provider}")
}

pub(super) fn model_meta_legacy_key(task_key: &str) -> String {
    format!("{MODEL_META_PREFIX}{task_key}")
}

/// Launch preference from `--provider`. The `[tui] providers` list is a
/// fallback order, not a pin.
pub fn launch_provider(opts_provider: Option<&str>) -> Option<String> {
    opts_provider
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Provider the next turn / `/model` list should use — same value as
/// the footer and under-input strip. Pin / hint / `[tui] providers`,
/// then last run, then the first enabled provider. Not "last run first"
/// (that disagreed with `/model` when the session had moved on).
pub fn session_provider_now(shared: &Shared, key: &str) -> Option<String> {
    if let Some(p) = tui_provider_now(shared, key) {
        return Some(p);
    }
    if let Ok(runs) = shared.db.list_runs(Some(key)) {
        if let Some(p) = runs
            .last()
            .map(|r| r.provider.clone())
            .filter(|s| !s.is_empty())
        {
            return Some(p);
        }
    }
    crate::util::read_or_recover(&shared.config)
        .providers
        .iter()
        .find(|p| p.enabled)
        .map(|p| p.name.clone())
}

/// Provider this TUI session would use now: session pin, then
/// `[tui] providers`, else `None` (first available at dispatch).
pub fn tui_provider_now(shared: &Shared, key: &str) -> Option<String> {
    if let Ok(Some(t)) = shared.db.get_task(key) {
        if let Some(p) = t
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(p.to_string());
        }
        if !t.provider_hint.trim().is_empty() {
            return Some(t.provider_hint.trim().to_string());
        }
    }
    if let Ok(Some(pin)) = shared.db.meta_get(&format!("tui-pin:{key}")) {
        let pin = pin.trim();
        if !pin.is_empty() {
            return Some(pin.to_string());
        }
    }
    let names = crate::util::read_or_recover(&shared.config)
        .tui
        .providers
        .clone();
    if names.is_empty() {
        return None;
    }
    scheduler::listed_provider_now(shared, &names)
}

pub fn session_model_for(db: &Db, key: &str, provider: &str) -> Option<String> {
    let provider = provider.trim();
    if provider.is_empty() {
        return None;
    }
    db.meta_get(&model_meta_key(key, provider))
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// `/model` override for the session's **current** provider only.
pub fn session_model(shared: &Shared, key: &str) -> Option<String> {
    let p = session_provider_now(shared, key)?;
    session_model_for(&shared.db, key, &p)
}

/// Last run that used this provider name (not a foreign provider's model).
/// Catalog junk (`Available`, …) is dropped — never a spawn `--model`.
pub(crate) fn last_run_model_for(shared: &Shared, key: &str, provider: &str) -> Option<String> {
    let runs = shared.db.list_runs(Some(key)).ok()?;
    let raw = runs
        .iter()
        .rev()
        .find(|r| r.provider == provider)
        .and_then(|r| r.model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)?;
    let kind = shared
        .config
        .read()
        .ok()?
        .provider(provider)
        .map(|p| p.kind.clone())
        .unwrap_or_default();
    proxy::accept_model_name(&kind, &raw).then_some(raw)
}

/// Apply a stored `/model <id>` override onto the provider used for this turn.
pub fn apply_session_model(provider: &mut crate::config::Provider, db: &Db, key: &str) {
    if let Some(m) = session_model_for(db, key, &provider.name) {
        if proxy::accept_model_name(&provider.kind, &m) {
            provider.model = m;
        }
    }
    sanitize_spawn_model(provider);
}

/// Apply stored `/effort` / `/context` after model sanitize (Cursor brackets
/// must not be treated as a junk `--model` id).
pub fn apply_session_knobs(provider: &mut crate::config::Provider, db: &Db, key: &str) {
    knobs::apply_session_knobs(provider, db, key);
}

/// Same check the TUI `/model` picker uses for a provider kind.
pub fn accept_model(kind: &str, model: &str) -> bool {
    proxy::accept_model_name(kind, model)
}

/// Why a configured `model` never reaches the CLI as `--model`, in plain
/// words (log line and `atr doctor`). `None` when the model is usable.
pub fn unusable_model_reason(kind: &str, model: &str) -> Option<String> {
    let model = model.trim();
    if model.is_empty() || proxy::accept_model_name(kind, model) {
        return None;
    }
    let alias = |list: &[&str]| list.iter().any(|a| a.eq_ignore_ascii_case(model));
    Some(match kind {
        "claude" if alias(proxy::CLAUDE_ALIASES) => {
            format!("`{model}` is a Claude alias and atr only passes full model ids (claude-…)")
        }
        "claude" => format!("`{model}` is not a full Claude model id (claude-…)"),
        "gemini" if alias(proxy::GEMINI_ALIASES) => {
            format!("`{model}` is a Gemini alias and atr only passes full model ids (gemini-…)")
        }
        "gemini" => format!("`{model}` is not a full Gemini model id (gemini-…)"),
        _ => format!("`{model}` is not a usable model id for kind {kind}"),
    })
}

/// True the first time this process sees `(provider, model)`.
fn first_unusable_model_warning(provider: &str, model: &str) -> bool {
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<(String, String)>>> =
        std::sync::Mutex::new(None);
    SEEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Default::default)
        .insert((provider.to_string(), model.to_string()))
}

/// Drop catalog-junk / alias `--model` values before CLI argv is built.
/// The run then uses the CLI's own default model. Warned once per provider
/// and model for the life of the process (#212), not on every spawn.
pub fn sanitize_spawn_model(provider: &mut crate::config::Provider) {
    let Some(why) = unusable_model_reason(&provider.kind, &provider.model) else {
        if !proxy::accept_model_name(&provider.kind, &provider.model) {
            provider.model.clear();
        }
        return;
    };
    if first_unusable_model_warning(&provider.name, &provider.model) {
        tracing::warn!(
            provider = %provider.name,
            kind = %provider.kind,
            model = %provider.model,
            "ignoring unusable --model: {why}; no --model is passed, so the CLI picks its default. Fix: atr providers model {} <full id> (logged once)",
            provider.name
        );
    }
    provider.model.clear();
}

pub(super) fn store_session_model(shared: &Shared, key: &str, model: &str) -> Result<()> {
    let Some(provider) = session_provider_now(shared, key) else {
        bail!("no provider for session {key}");
    };
    let model = model.trim();
    let kind = crate::util::read_or_recover(&shared.config)
        .provider(&provider)
        .map(|p| p.kind.clone());
    if let Some(kind) = kind {
        if !proxy::accept_model_name(&kind, model) {
            bail!("not a usable model id: {model}");
        }
    }
    shared.db.meta_set(&model_meta_key(key, &provider), model)?;
    Ok(())
}

pub fn set_session_model(shared: &Shared, key: &str, model: &str) -> Result<()> {
    store_session_model(shared, key, model)
}

pub(super) fn resolve_workspace(shared: &Shared, key: &str, opts: &TuiOpts) -> Result<Workspace> {
    if let Some(d) = &opts.dir {
        let p = task::resolve_dir(&d.display().to_string())?;
        return Ok(Workspace {
            kind: WorkspaceKind::Dir,
            repo: Some(p.display().to_string()),
        });
    }
    if let Some(r) = opts.repo.as_deref() {
        return resolve_repo_spec(shared, r);
    }
    if let Some(ws) = load_workspace(shared, key) {
        return Ok(ws);
    }
    Ok(Workspace {
        kind: WorkspaceKind::None,
        repo: None,
    })
}

pub(super) fn reload_tui_config(shared: &Shared) {
    if let Err(e) = shared.reload() {
        tracing::warn!(error = %e, "tui config reload skipped");
    }
}

/// Same resolve as `atr tui --repo` / `resolve_repo_filter`, plus `.` and `none`.
/// Config entries that are not git roots are refused (no mega-repo).
pub(super) fn resolve_repo_spec(shared: &Shared, spec: &str) -> Result<Workspace> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("empty /repo spec");
    }
    if spec.eq_ignore_ascii_case("none") {
        return Ok(Workspace {
            kind: WorkspaceKind::None,
            repo: None,
        });
    }
    if spec == "." {
        let Some(root) = slash::cwd_git_root() else {
            bail!("current directory is not inside a git repository");
        };
        return Ok(Workspace {
            kind: WorkspaceKind::Git,
            repo: Some(root.display().to_string()),
        });
    }
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    if let Some(entry) = cfg.resolve_repo_filter(spec) {
        if crate::worktree::is_git_repo(&entry.path) {
            return Ok(Workspace {
                kind: WorkspaceKind::Git,
                repo: Some(entry.path.display().to_string()),
            });
        }
        // Shorthand mega-folder (`repo_path=~/src`) is not one repo. Fall
        // through to a one-level child name or a typed git path.
    }
    if let Some(p) = slash::mega_folder_child(&cfg, spec) {
        return Ok(Workspace {
            kind: WorkspaceKind::Git,
            repo: Some(p.display().to_string()),
        });
    }
    let p = task::resolve_git_repo(spec)?;
    Ok(Workspace {
        kind: WorkspaceKind::Git,
        repo: Some(p.display().to_string()),
    })
}

pub(super) fn switch_workspace(
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    next: Workspace,
) -> Result<()> {
    if workspace_same(ws, &next) {
        return Ok(());
    }
    // Any existing cli-* row (even a leftover answer-only `_none` tree)
    // must die so the next spawn cannot resume that cwd / grok session.
    if shared.db.get_task(key)?.is_some() {
        reset_session(shared, key)?;
    }
    if next.kind == WorkspaceKind::Git {
        if let Some(p) = next.repo.as_deref() {
            remember_recent_repo(shared, p);
        }
    }
    *ws = next;
    save_workspace(shared, key, ws);
    Ok(())
}

pub(super) fn workspace_same(a: &Workspace, b: &Workspace) -> bool {
    if a.kind != b.kind {
        return false;
    }
    match (a.repo.as_deref(), b.repo.as_deref()) {
        (None, None) => true,
        (Some(x), Some(y)) => crate::config::paths_eq(Path::new(x), Path::new(y)),
        _ => false,
    }
}

/// Drop a leftover `_none` tree / provider session when chrome is now git/dir
/// so the next dispatch cannot resume answer-only cwd.
pub(super) fn reconcile_task_workspace(shared: &Shared, key: &str, ws: &Workspace) -> Result<()> {
    let Some(t) = shared.db.get_task(key)? else {
        return Ok(());
    };
    if workspace_matches_task(&t, ws) {
        return Ok(());
    }
    let running = t.status == "running"
        || crate::util::lock_or_recover(&shared.run.inflight).contains_key(key);
    if running {
        return Ok(());
    }
    forget_task_sessions(shared, key)?;
    shared.db.clear_worktree(key)?;
    Ok(())
}

pub(super) fn workspace_matches_task(t: &crate::db::Task, ws: &Workspace) -> bool {
    let kind = WorkspaceKind::parse(&t.workspace_kind)
        .unwrap_or_else(|_| task::infer_workspace_kind(t.repo.as_deref().unwrap_or("")));
    if kind != ws.kind {
        return false;
    }
    match ws.kind {
        WorkspaceKind::None => !t
            .worktree
            .as_deref()
            .is_some_and(|w| !crate::worktree::is_none_workspace(Path::new(w)) && !w.is_empty()),
        WorkspaceKind::Dir | WorkspaceKind::Git => {
            let want = ws.repo.as_deref().unwrap_or("");
            let have = t.repo.as_deref().unwrap_or("");
            !want.is_empty()
                && crate::config::paths_eq(Path::new(have), Path::new(want))
                && t.worktree
                    .as_deref()
                    .is_none_or(|w| !crate::worktree::is_none_workspace(Path::new(w)))
        }
    }
}

pub(super) fn forget_task_sessions(shared: &Shared, key: &str) -> Result<()> {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    for p in &cfg.providers {
        shared
            .db
            .set_provider_session(key, Some(&p.name), None)
            .or_log("db.set_provider_session");
    }
    shared
        .db
        .set_provider_session(key, None, None)
        .or_log("db.set_provider_session");
    Ok(())
}

pub(super) fn save_workspace(shared: &Shared, key: &str, ws: &Workspace) {
    let value = match ws.kind {
        WorkspaceKind::None => "none".to_string(),
        WorkspaceKind::Dir => format!("dir\t{}", ws.repo.as_deref().unwrap_or("")),
        WorkspaceKind::Git => format!("git\t{}", ws.repo.as_deref().unwrap_or("")),
    };
    shared
        .db
        .meta_set(&format!("{WS_META_PREFIX}{key}"), &value)
        .or_log("db.meta_set");
}

pub(super) fn load_workspace(shared: &Shared, key: &str) -> Option<Workspace> {
    let raw = shared
        .db
        .meta_get(&format!("{WS_META_PREFIX}{key}"))
        .ok()??;
    let raw = raw.trim();
    if raw.is_empty() || raw == "none" {
        return Some(Workspace {
            kind: WorkspaceKind::None,
            repo: None,
        });
    }
    let (kind, path) = raw.split_once('\t').unwrap_or((raw, ""));
    let repo = path.trim();
    match kind {
        "dir" if !repo.is_empty() => Some(Workspace {
            kind: WorkspaceKind::Dir,
            repo: Some(repo.to_string()),
        }),
        "git" if !repo.is_empty() => Some(Workspace {
            kind: WorkspaceKind::Git,
            repo: Some(repo.to_string()),
        }),
        "none" => Some(Workspace {
            kind: WorkspaceKind::None,
            repo: None,
        }),
        _ => None,
    }
}

pub(crate) fn load_recent_repos(shared: &Shared) -> Vec<String> {
    let raw = shared
        .db
        .meta_get(REPO_RECENT_META)
        .ok()
        .flatten()
        .unwrap_or_default();
    raw.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

pub(super) fn remember_recent_repo(shared: &Shared, path: &str) {
    let path = path.trim();
    if path.is_empty() {
        return;
    }
    let mut items = load_recent_repos(shared);
    items.retain(|p| !crate::config::paths_eq(Path::new(p), Path::new(path)));
    items.insert(0, path.to_string());
    items.truncate(REPO_RECENT_MAX);
    shared
        .db
        .meta_set(REPO_RECENT_META, &items.join("\n"))
        .or_log("db.meta_set");
}

/// Queued TUI turn whose preferred provider is at `max_parallel` (serve and
/// TUI share the limit). Shown in chrome; the turn waits.
pub fn provider_at_limit(shared: &Shared, key: &str) -> bool {
    let inflight = crate::util::lock_or_recover(&shared.run.inflight).contains_key(key);
    let status = shared
        .db
        .get_task(key)
        .ok()
        .flatten()
        .map(|t| t.status)
        .unwrap_or_default();
    if inflight || status != "queued" {
        return false;
    }
    provider_block_reason(shared, key) == Some("full")
}

pub(super) fn provider_block_reason(shared: &Shared, key: &str) -> Option<&'static str> {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let inflight = crate::util::lock_or_recover(&shared.run.inflight).clone();
    shared.db.get_task(key).ok().flatten()?;
    let name = session_provider_now(shared, key)?;
    let p = cfg.provider(&name)?;
    scheduler::provider_skip_reason(
        &cfg,
        p,
        &shared.db,
        &inflight,
        true,
        &crate::clock::Clock::system(),
    )
    .ok()
    .flatten()
}

pub(super) fn reset_session(shared: &Shared, key: &str) -> Result<()> {
    if let Some(t) = shared.db.get_task(key)? {
        if t.status == "running"
            || crate::util::lock_or_recover(&shared.run.inflight).contains_key(key)
        {
            bail!("session {key} is running");
        }
        if t.status == "queued" {
            shared.db.set_status(key, "cancelled")?;
        }
        if let Some(reason) = shared.db.delete_refuse_reason(key)? {
            if !reason.contains("unknown task") {
                bail!("{reason}");
            }
        } else {
            shared.db.delete_task(key)?;
        }
    }
    shared
        .db
        .meta_set(&model_meta_legacy_key(key), "")
        .or_log("db.meta_set");
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    for p in &cfg.providers {
        shared
            .db
            .meta_set(&model_meta_key(key, &p.name), "")
            .or_log("db.meta_set");
        knobs::clear_session_knobs(&shared.db, key, &p.name);
    }
    Ok(())
}

pub(super) fn pin_session_provider(shared: &Shared, key: &str, name: &str) -> Result<()> {
    if shared.db.get_task(key)?.is_none() {
        return Ok(());
    }
    let sid = shared.db.task_session(key, name).ok().flatten();
    shared
        .db
        .set_provider_session(key, Some(name), sid.as_deref())?;
    shared.db.set_provider_hint(key, name)?;
    Ok(())
}

pub(super) fn set_session_provider(shared: &Shared, key: &str, name: &str) -> Result<()> {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    if cfg.provider(name).is_none() {
        bail!("provider {name:?} is not in config");
    }
    if shared.db.get_task(key)?.is_none() {
        shared.db.meta_set(&format!("tui-pin:{key}"), name)?;
        return Ok(());
    }
    pin_session_provider(shared, key, name)
}

pub(super) async fn run_turn(
    shared: &Arc<Shared>,
    key: &str,
    ws: &Workspace,
    text: &str,
    launch_pin: Option<&str>,
) -> Result<TurnResult> {
    enqueue_turn(shared, key, ws, text, launch_pin)?;
    wait_turn(shared, key).await?;
    Ok(collect_result(shared, key))
}

pub(crate) fn enqueue_turn(
    shared: &Shared,
    key: &str,
    ws: &Workspace,
    text: &str,
    launch_pin: Option<&str>,
) -> Result<()> {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    task::check_prompt_bytes(text, cfg.max_prompt_bytes)?;
    let none = ws.kind == WorkspaceKind::None;
    reconcile_task_workspace(shared, key, ws)?;
    let _ = shared.submit_with(
        key,
        text,
        "cli",
        ws.repo.as_deref(),
        None,
        false,
        true,
        SubmitOpts {
            workspace_kind: Some(ws.kind.as_str().to_string()),
            output_kind: Some(OutputKind::Reply.as_str().to_string()),
            output_spec: None,
            source_kind: Some("cli".into()),
            title: Some(format!("tui {}", key.trim_start_matches(SESSION_PREFIX))),
            allow_empty_repo: none,
            provider_hint: launch_pin.map(|s| s.to_string()),
            needs: Vec::new(),
            after: Vec::new(),
            agent: None,
            check_only: false,
            ..Default::default()
        },
    )?;
    if shared.db.get_task(key)?.is_some_and(|t| t.role == "plan") {
        shared.db.set_task_role(key, "").or_log("db.set_task_role");
    }
    if let Some(p) = launch_pin {
        pin_session_provider(shared, key, p)?;
    } else if let Ok(Some(pending)) = shared.db.meta_get(&format!("tui-pin:{key}")) {
        if !pending.trim().is_empty() {
            pin_session_provider(shared, key, pending.trim())?;
            shared
                .db
                .meta_set(&format!("tui-pin:{key}"), "")
                .or_log("db.meta_set");
        }
    }
    Ok(())
}

pub(super) async fn wait_turn(shared: &Arc<Shared>, key: &str) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3600);
    let mut ticks = 0u32;
    loop {
        scheduler::dispatch_key(shared, key).await?;
        ticks += 1;
        if turn_is_idle(shared, key)? {
            return Ok(());
        }
        if ticks >= 3 {
            check_provider_available(shared, key)?;
        }
        shared.db.touch_owner().or_log("db.touch_owner");
        if tokio::time::Instant::now() > deadline {
            bail!("timed out waiting for session {key}");
        }
        tokio::select! {
            _ = shared.run.kick.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(40)) => {}
        }
    }
}

pub(crate) fn turn_is_idle(shared: &Shared, key: &str) -> Result<bool> {
    let inflight = crate::util::lock_or_recover(&shared.run.inflight).contains_key(key);
    let task = shared.db.get_task(key)?;
    let status = task.as_ref().map(|t| t.status.as_str()).unwrap_or("");
    let pending = shared.db.pending_messages(key).ok().unwrap_or_default();
    Ok(!inflight
        && pending.is_empty()
        && matches!(
            status,
            "waiting" | "done" | "failed" | "needs_attention" | "cancelled" | "held"
        ))
}

pub fn check_provider_available(shared: &Shared, key: &str) -> Result<()> {
    let inflight = crate::util::lock_or_recover(&shared.run.inflight).contains_key(key);
    let task = shared.db.get_task(key)?;
    let status = task.as_ref().map(|t| t.status.as_str()).unwrap_or("");
    if inflight || status != "queued" {
        return Ok(());
    }
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let empty = std::collections::HashMap::new();
    if let Some(t) = &task {
        if scheduler::pick_provider(&cfg, &shared.db, &empty, t, &crate::clock::Clock::system())?
            .is_none()
        {
            if provider_block_reason(shared, key) == Some("full") {
                return Ok(());
            }
            bail!("no provider available for session {key}");
        }
    }
    Ok(())
}

/// Assistant bubble for the **latest** run only. Never falls back to
/// `tasks.result_text` (that can be an older success — host-b painted
/// Claude's "stray keystroke" over a dead grok run).
pub fn collect_result(shared: &Shared, key: &str) -> TurnResult {
    let runs = shared.db.list_runs(Some(key)).unwrap_or_default();
    let last = runs.last();
    let ok = last
        .and_then(|r| r.outcome.as_deref())
        .is_some_and(|o| o == "success");
    let from_events = last.and_then(|r| {
        let events = shared.db.events_for_run(r.id).ok()?;
        crate::handoff::last_assistant_text(&events)
    });
    let text = if let Some(t) = from_events.filter(|s| !s.trim().is_empty()) {
        t
    } else {
        last.and_then(|r| r.outcome.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "(no assistant text)".into())
    };
    let footer = footer_line(shared, key);
    let (provider, model) = last
        .map(|r| (r.provider.clone(), r.model.clone().unwrap_or_default()))
        .unwrap_or_else(|| (String::new(), String::new()));
    TurnResult {
        key: key.to_string(),
        ok,
        text,
        footer,
        provider,
        model,
    }
}
