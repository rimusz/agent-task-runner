use super::*;
use crate::app::ConfigHandle;
use crate::db::Db;

pub(super) fn native_cli_hint(shared: &Shared, key: &str) -> String {
    match proxy::current_kind_cli(shared, key) {
        Some((kind, _, name)) => format!(
            "/cli needs a TTY so {name} ({kind}) can take over the terminal.\n\
             Run `{kind}` in a real terminal, or start `atr tui` on a TTY."
        ),
        None => "/cli needs a TTY and a provider. /provider first.".into(),
    }
}

pub(super) fn warn_if_no_provider(config: &ConfigHandle, oneshot: bool) -> Result<()> {
    let cfg = config.snapshot();
    let Some(msg) = crate::init::no_provider_next_steps(&cfg) else {
        return Ok(());
    };
    eprint!("{msg}");
    if oneshot {
        bail!("{}", msg.trim_end());
    }
    let tty = interactive_tty();
    if !tty {
        bail!("{}", msg.trim_end());
    }
    if !crate::init::yn(
        "Continue anyway (turns will fail until a provider is ready)",
        false,
        false,
    )? {
        bail!("{}", msg.trim_end());
    }
    Ok(())
}

pub fn banner_text(shared: &Shared, key: &str) -> String {
    let status = composer_status_line(shared, key);
    let ws = load_workspace(&shared.db, key).unwrap_or(Workspace {
        kind: WorkspaceKind::None,
        repo: None,
    });
    let workspace = workspace_chrome_line(&shared.config, &shared.db, &ws);
    let head = match session_chrome_label(key) {
        None => format!("atr tui · {status} · {workspace}"),
        Some(name) => format!("atr tui  {name} · {status} · {workspace}"),
    };
    format!("{head}\n{BANNER_COMMANDS}\n")
}

pub fn provider_list_short(cfg: &crate::config::Config) -> String {
    if cfg.providers.is_empty() {
        return "none".into();
    }
    cfg.providers
        .iter()
        .map(|p| {
            if p.enabled {
                p.name.clone()
            } else {
                format!("{} (off)", p.name)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn daemon_line(config_path: &std::path::Path) -> String {
    let label = crate::service::launchd_label_for(config_path);
    let loaded = crate::service::service_loaded(&label)
        || crate::service::service_loaded(crate::service::LAUNCHD_LABEL);
    format_daemon_line(loaded)
}

pub fn format_daemon_line(loaded: bool) -> String {
    if loaded {
        "daemon   loaded — check `atr status`".into()
    } else {
        "daemon   not loaded — `atr service install` or `atr serve` later".into()
    }
}

pub(super) fn print_oneshot(out: &TurnResult) -> Result<()> {
    if !out.text.is_empty() {
        println!("{}", out.text);
    }
    eprintln!("{}", out.footer);
    Ok(())
}

/// Honest workspace chrome: `answer-only` | `dir <path>` | `git <name|path> [@ branch]`.
/// Never paints process cwd as the workspace when [`WorkspaceKind::None`].
pub(crate) fn workspace_chrome_line(config: &ConfigHandle, db: &Db, ws: &Workspace) -> String {
    let mut line = workspace_kind_text(config, ws);
    if tui_serve_loaded(config, db) {
        line.push_str(" · serve");
    }
    line
}

pub(super) fn append_limit_notice(shared: &Shared, key: &str, line: &mut String) {
    if provider_at_limit(shared, key) {
        line.push_str(" · provider at limit");
    }
}

/// Test helper: chrome for an explicit kind/path (ignores session meta).
pub fn workspace_chrome_for(
    config: &ConfigHandle,
    db: &Db,
    kind: &str,
    repo: Option<&str>,
) -> Result<String> {
    let ws = match kind {
        "none" => Workspace {
            kind: WorkspaceKind::None,
            repo: None,
        },
        "dir" => Workspace {
            kind: WorkspaceKind::Dir,
            repo: Some(repo.unwrap_or("").to_string()),
        },
        "git" => Workspace {
            kind: WorkspaceKind::Git,
            repo: Some(repo.unwrap_or("").to_string()),
        },
        other => bail!("unknown workspace kind {other}"),
    };
    Ok(workspace_chrome_line(config, db, &ws))
}

pub(super) fn workspace_kind_text(config: &ConfigHandle, ws: &Workspace) -> String {
    match ws.kind {
        WorkspaceKind::None => "answer-only".into(),
        WorkspaceKind::Dir => {
            let path = ws.repo.as_deref().unwrap_or("");
            format!("dir {}", composer_path_line(Path::new(path)))
        }
        WorkspaceKind::Git => {
            let path = ws.repo.as_deref().unwrap_or("");
            let p = Path::new(path);
            let cfg = config.snapshot();
            let label = cfg
                .repo_for_path(p)
                .map(|r| r.name)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| composer_path_line(p));
            let mut s = format!("git {label}");
            if let Some(b) = crate::worktree::current_branch(p) {
                s.push_str(" @ ");
                s.push_str(&b);
            }
            if cfg.effective_repos().iter().any(|r| {
                r.enabled
                    && crate::worktree::is_git_repo(&r.path)
                    && crate::config::paths_eq(&r.path, p)
            }) {
                s.push_str(" (watched)");
            }
            s
        }
    }
}

pub(super) fn tui_serve_loaded(config: &ConfigHandle, db: &Db) -> bool {
    if db
        .live_owner_kind(crate::owner::KIND_SERVE)
        .unwrap_or(false)
    {
        return true;
    }
    let cfg = config.snapshot();
    if crate::util::pidfile_owner_alive(&cfg) {
        return true;
    }
    let label = crate::service::launchd_label_for(&config.path);
    crate::service::service_loaded(&label)
        || crate::service::service_loaded(crate::service::LAUNCHD_LABEL)
}

pub(super) fn status_text(shared: &Shared, key: &str, ws: &Workspace) -> String {
    let chrome = session_chrome(shared, key).footer_line(key);
    let workspace = workspace_chrome_line(&shared.config, &shared.db, ws);
    let mut line = if chrome.is_empty() {
        workspace
    } else {
        format!("{chrome} · {workspace}")
    };
    append_limit_notice(shared, key, &mut line);
    line
}

pub(super) struct SessionChrome {
    provider: String,
    model: String,
    extras: Vec<String>,
}

impl SessionChrome {
    /// `provider / model` plus cheap tok / cache extras.
    fn status_line(&self) -> String {
        let mut parts = vec![format!("{} / {}", self.provider, self.model)];
        parts.extend(self.extras.iter().cloned());
        parts.join(" · ")
    }

    fn footer_line(&self, key: &str) -> String {
        match session_chrome_label(key) {
            None => self.status_line(),
            Some(name) => format!("{name} · {}", self.status_line()),
        }
    }
}

pub(super) fn session_chrome(shared: &Shared, key: &str) -> SessionChrome {
    let cfg = shared.config.snapshot();
    let runs = shared.db.list_runs(Some(key)).unwrap_or_default();
    let last = runs.last();
    let provider = session_provider_now(shared, key).unwrap_or_else(|| "—".into());
    let (kind, cli) = cfg
        .provider(&provider)
        .map(|p| (p.kind.clone(), p.cli.clone()))
        .unwrap_or_default();
    let model = proxy::resolve_display_model(
        &kind,
        (!cli.as_os_str().is_empty()).then_some(cli.as_path()),
        &[
            session_model_for(&shared.db, key, &provider),
            last_run_model_for(&shared.config, &shared.db, key, &provider),
            cfg.provider(&provider)
                .map(|p| p.model.clone())
                .filter(|s| !s.is_empty()),
            cfg.provider(&provider)
                .and_then(|p| crate::detect::cli_default_model(&p.kind)),
        ],
    );
    let mut extras = Vec::new();
    if let Some(r) = last {
        if let Ok(rows) = shared.db.list_usage_for_run(r.id) {
            let mut u = UsageNumbers::default();
            for row in &rows {
                u.input += row.input.max(0) as u64;
                u.output += row.output.max(0) as u64;
                u.cache_read += row.cache_read.max(0) as u64;
                u.cache_write += row.cache_write.max(0) as u64;
            }
            let tok = u.input.saturating_add(u.output);
            if tok > 0 || u.cache_read > 0 {
                extras.push(format!("{tok} tok"));
            }
            let kind = cfg
                .provider(&provider)
                .map(|p| p.kind.as_str())
                .unwrap_or("");
            if let Some(hit) = cache_hit_ratio(kind, &u) {
                extras.push(format!("cache {:.0}%", hit * 100.0));
            }
        }
    }
    if let Some(e) = knobs::session_effort(&shared.db, key, &provider) {
        extras.push(format!("effort {e}"));
    }
    if let Some(c) = knobs::session_context(&shared.db, key, &provider) {
        extras.push(format!("ctx {c}"));
    }
    SessionChrome {
        provider,
        model,
        extras,
    }
}

/// Line-mode / `/status` chrome: `key · provider / model · tok · cache · workspace`.
/// Same session provider+model as [`composer_status_line`].
pub fn footer_line(shared: &Shared, key: &str) -> String {
    let ws = load_workspace(&shared.db, key).unwrap_or(Workspace {
        kind: WorkspaceKind::None,
        repo: None,
    });
    status_text(shared, key, &ws)
}

/// Under-composer primary strip: `provider / model` plus tok / cache.
/// Same source as [`footer_line`] (this provider's session model, then
/// this provider's last run, then config / detect).
pub fn composer_status_line(shared: &Shared, key: &str) -> String {
    let mut line = session_chrome(shared, key).status_line();
    append_limit_notice(shared, key, &mut line);
    line
}

/// Quiet workspace path for the under-composer strip (`~/…` when under `$HOME`).
pub fn composer_path_line(path: &Path) -> String {
    shorten_home_path(path, std::env::var_os("HOME").as_deref())
}

pub(crate) fn shorten_home_path(path: &Path, home: Option<&OsStr>) -> String {
    let display = path.to_string_lossy();
    let Some(home) = home.filter(|h| !h.is_empty()) else {
        return display.into_owned();
    };
    let home = Path::new(home);
    if path == home {
        return "~".into();
    }
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => display.into_owned(),
    }
}

pub(crate) fn truncate_middle_end(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max || max < 2 {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    format!("…{}", s.chars().skip(n - keep).collect::<String>())
}
