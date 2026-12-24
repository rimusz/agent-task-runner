//! Interactive terminal session (`atr tui`, also a bare `atr`) and
//! one-shot CI turns (`atr ask`).
//!
//! Product rule: the TUI is the provider CLI, with atr as the proxy
//! (session reuse + prompt-cache). Host chrome is slashes, pickers, and
//! the transcript layout. Plain composer text is always a provider turn
//! — atr never invents chat replies.
//!
//! A session is a normal atr task keyed `cli-<name>` (default
//! `cli-default` — the in-process TUI session, **not** a model id),
//! separate from Telegram's `tg<chat>` keys. The engine
//! runs in-process: `atr serve` is not required. Resume, the stable
//! prefix, worktree pool, and provider-switch handoff are the existing
//! task machinery.
//!
//! Serve owns daemon work (Telegram, GitHub, `atr add`, …). It never
//! auto-dispatches `cli-*` keys. The TUI / `ask` process owns those
//! sessions via [`crate::scheduler::dispatch_key`].
//!
//! The interactive UI is a session host: transcript, composer, and an
//! under-input status strip (provider / model, plus honest workspace
//! kind: `answer-only` / `dir …` / `git …`). atr-local slashes are
//! `/provider`, `/model`, `/effort`, `/context`, `/repo`, `/new`, `/quit`,
//! `/status`, `/help`, `/cli`. `/model`, `/effort`, `/context`, and `/repo`
//! are never sent as chat. Other `/…` may
//! be proxied. `atr ask` never opens the alternate screen.
//!
//! First run on a TTY offers [`crate::init::ensure_config`] (the normal
//! `atr init`) when config is missing, then continues. Non-TTY / CI
//! fails with a pointer to `atr init` / `atr init --yes`.

use crate::app::{ConfigHandle, Shared, SubmitOpts};
use crate::db::Db;
use crate::util::ResultLogExt;
mod chrome;
mod history;
mod knobs;
mod proxy;
mod session;
mod slash;
mod ui;

use crate::providers::{cache_hit_ratio, UsageNumbers};
use crate::scheduler;
use crate::task::{self, OutputKind, WorkspaceKind};
use anyhow::{bail, Result};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

#[cfg(test)]
pub(crate) use chrome::shorten_home_path;
pub use chrome::{
    banner_text, composer_path_line, composer_status_line, daemon_line, footer_line,
    format_daemon_line, provider_list_short, workspace_chrome_for,
};
use chrome::{native_cli_hint, print_oneshot, status_text, warn_if_no_provider};
pub(crate) use chrome::{truncate_middle_end, workspace_chrome_line};
#[cfg(test)]
use session::model_meta_legacy_key;
pub use session::{
    accept_model, apply_session_knobs, apply_session_model, check_provider_available,
    collect_result, is_tui_key, is_turn_text, launch_provider, model_meta_key, provider_at_limit,
    sanitize_spawn_model, session_chrome_label, session_model, session_model_for,
    session_provider_now, session_title, set_session_model, tui_provider_now, tui_task_key,
    unusable_model_reason,
};
pub(crate) use session::{enqueue_turn, last_run_model_for, load_recent_repos, turn_is_idle};
use session::{
    load_workspace, pin_session_provider, reload_tui_config, reset_session, resolve_repo_spec,
    resolve_workspace, run_turn, save_workspace, set_session_provider, store_session_model,
    switch_workspace,
};

/// Task-key prefix for in-process TUI / `atr ask` sessions (`cli-work`).
pub const SESSION_PREFIX: &str = "cli-";
/// Bare `atr` / `atr tui` session name. The stored task key is
/// [`tui_task_key`] → `cli-default`. That is the default chat session,
/// not a model. User-facing chrome omits it unless `/session` is set.
pub const DEFAULT_SESSION: &str = "default";
pub const ASK_PROMPT_REQUIRED: &str =
    "atr ask requires a prompt. Example: atr ask \"what is 2+2?\"  (use `atr tui` for the interactive session)";

pub(super) const MODEL_META_PREFIX: &str = "tui-model:";
pub(super) const WS_META_PREFIX: &str = "tui-ws:";
pub(super) const REPO_RECENT_META: &str = "tui-repo-recent";
pub(super) const REPO_RECENT_MAX: usize = 8;

#[derive(Debug, Clone, Default)]
pub struct TuiOpts {
    pub prompt: Option<String>,
    pub provider: Option<String>,
    pub session: Option<String>,
    pub dir: Option<PathBuf>,
    pub repo: Option<String>,
    pub new: bool,
    /// When true, a missing or blank prompt is an error (never the REPL).
    /// Used by `atr ask`.
    pub require_prompt: bool,
}

#[derive(Debug, Clone)]
pub struct TurnResult {
    pub key: String,
    pub ok: bool,
    pub text: String,
    pub footer: String,
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Workspace {
    pub kind: WorkspaceKind,
    pub repo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    Quit,
    Note(String),
    Turn(String),
    OpenProviderPicker,
    OpenModelPicker,
    OpenEffortPicker,
    OpenContextPicker,
    OpenRepoPicker,
    NativeCli,
}

pub async fn run(shared: Arc<Shared>, opts: TuiOpts) -> Result<ExitCode> {
    let session_name = opts
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SESSION);
    let key = tui_task_key(session_name)?;
    let pin = launch_provider(opts.provider.as_deref());
    if let Some(p) = pin.as_deref() {
        let cfg = shared.config.snapshot();
        if cfg.provider(p).is_none() {
            bail!("provider {p:?} is not in config");
        }
    }
    shared
        .db
        .register_owner(crate::owner::KIND_TUI)
        .or_log("db.register_owner");
    if opts.new {
        reset_session(&shared, &key)?;
        save_workspace(
            &shared.db,
            &key,
            &Workspace {
                kind: WorkspaceKind::None,
                repo: None,
            },
        );
    }
    let ws = resolve_workspace(&shared.config, &shared.db, &key, &opts)?;
    save_workspace(&shared.db, &key, &ws);
    warn_if_no_provider(
        &shared.config,
        opts.require_prompt || opts.prompt.as_deref().is_some_and(|s| !s.trim().is_empty()),
    )?;

    if let Some(text) = opts
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let out = run_turn(&shared, &key, &ws, text, pin.as_deref()).await?;
        print_oneshot(&out)?;
        return Ok(if out.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        });
    }
    if opts.require_prompt {
        bail!("{ASK_PROMPT_REQUIRED}");
    }

    interactive(shared, key, ws, pin).await
}

/// One-shot path used by `atr ask`. Never opens the interactive TUI.
pub async fn run_oneshot(shared: Arc<Shared>, mut opts: TuiOpts) -> Result<ExitCode> {
    opts.require_prompt = true;
    run(shared, opts).await
}

/// Next turn using the persisted `/repo` workspace (same as interactive Enter).
pub async fn run_session_turn(
    shared: Arc<Shared>,
    session: &str,
    text: &str,
) -> Result<TurnResult> {
    let key = tui_task_key(session)?;
    let ws = load_workspace(&shared.db, &key).unwrap_or(Workspace {
        kind: WorkspaceKind::None,
        repo: None,
    });
    run_turn(&shared, &key, &ws, text, None).await
}

pub(super) fn interactive_tty() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

pub(super) async fn interactive(
    shared: Arc<Shared>,
    key: String,
    ws: Workspace,
    pin: Option<String>,
) -> Result<ExitCode> {
    if interactive_tty() {
        match ui::run(shared.clone(), key.clone(), ws.clone(), pin.clone()).await {
            Ok(code) => return Ok(code),
            Err(e) => {
                eprintln!("tui: {e:#}; falling back to line mode");
            }
        }
    }
    line_interactive(shared, key, ws, pin).await
}

pub(super) async fn line_interactive(
    shared: Arc<Shared>,
    key: String,
    mut ws: Workspace,
    pin: Option<String>,
) -> Result<ExitCode> {
    let tty = std::io::stdin().is_terminal();
    if tty {
        eprint!("{}", banner_text(&shared, &key));
    }
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        if tty {
            eprint!("› ");
            let _ = std::io::stderr().flush();
        }
        let Some(line) = lines.next_line().await? else {
            break;
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        match step_line(&shared, &key, &mut ws, pin.as_deref(), &line)? {
            Step::Quit => break,
            Step::Note(msg) => {
                if !msg.is_empty() {
                    println!("{msg}");
                }
            }
            Step::OpenProviderPicker => {
                println!(
                    "{}",
                    slash::provider_pick_usage(&slash::list_providers(&shared, &key))
                );
            }
            Step::OpenModelPicker => {
                println!("{}", model_picker_text(&shared, &key, &ws));
            }
            Step::OpenEffortPicker => {
                println!("{}", knob_picker_text(&shared, &key, knobs::Knob::Effort));
            }
            Step::OpenContextPicker => {
                println!("{}", knob_picker_text(&shared, &key, knobs::Knob::Context));
            }
            Step::OpenRepoPicker => {
                println!("{}", repo_picker_text(&shared, &ws));
            }
            Step::NativeCli => {
                if interactive_tty() {
                    let sh = Arc::clone(&shared);
                    let k = key.clone();
                    let w = ws.clone();
                    match tokio::task::spawn_blocking(move || proxy::run_native_cli(&sh, &k, &w))
                        .await
                    {
                        Ok(Ok(msg)) => println!("{msg}"),
                        Ok(Err(e)) => eprintln!("{e:#}"),
                        Err(e) => eprintln!("{e:#}"),
                    }
                } else {
                    println!("{}", native_cli_hint(&shared, &key));
                }
            }
            Step::Turn(text) => {
                let out = run_turn(&shared, &key, &ws, &text, pin.as_deref()).await?;
                if !out.text.is_empty() {
                    println!("{}", out.text);
                }
                eprintln!("{}", out.footer);
                if !out.ok {
                    eprintln!("turn failed");
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Normalize a composer draft for submission, parking, or history:
/// return `None` when whitespace-only; otherwise strip leading and trailing
/// newlines (`\r` / `\n`) while keeping spaces and tabs intact.
pub(crate) fn normalize_draft(raw: &str) -> Option<&str> {
    if raw.trim().is_empty() {
        return None;
    }
    Some(raw.trim_matches(|c| c == '\n' || c == '\r'))
}

pub(crate) fn step_line(
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    pin: Option<&str>,
    line: &str,
) -> Result<Step> {
    let Some(body) = normalize_draft(line) else {
        return Ok(Step::Note(String::new()));
    };
    if !body.contains('\n') && slash::is_bare_slash(body) {
        return Ok(Step::Note(String::new()));
    }
    let parsed = slash::parse_slash(body);
    if parsed.is_none() && !is_turn_text(body) {
        return Ok(Step::Note(String::new()));
    }
    match parsed {
        None => Ok(Step::Turn(body.to_string())),
        Some(slash::Slash::Quit) => Ok(Step::Quit),
        Some(slash::Slash::Help) => Ok(Step::Note(slash::slash_help().to_string())),
        Some(slash::Slash::Status) => Ok(Step::Note(status_text(shared, key, ws))),
        Some(slash::Slash::New) => {
            reset_session(shared, key)?;
            if let Some(p) = pin {
                pin_session_provider(&shared.db, key, p)?;
            }
            Ok(Step::Note(format!("new session {key}")))
        }
        Some(slash::Slash::Provider(None)) => Ok(Step::OpenProviderPicker),
        Some(slash::Slash::Provider(Some(name))) => apply_provider_pick(shared, key, ws, &name),
        Some(slash::Slash::Model(None)) => Ok(Step::OpenModelPicker),
        Some(slash::Slash::Model(Some(name))) => apply_model_pick(shared, key, ws, &name),
        Some(slash::Slash::Effort(None)) => knob_open_or_note(shared, key, knobs::Knob::Effort),
        Some(slash::Slash::Effort(Some(v))) => {
            apply_knob_pick(shared, key, knobs::Knob::Effort, &v)
        }
        Some(slash::Slash::Context(None)) => knob_open_or_note(shared, key, knobs::Knob::Context),
        Some(slash::Slash::Context(Some(v))) => {
            apply_knob_pick(shared, key, knobs::Knob::Context, &v)
        }
        Some(slash::Slash::Repo(None)) => {
            reload_tui_config(shared);
            Ok(Step::OpenRepoPicker)
        }
        Some(slash::Slash::Repo(Some(spec))) => apply_repo_pick(shared, key, ws, &spec),
        Some(slash::Slash::Cli) => Ok(Step::NativeCli),
        Some(slash::Slash::Proxy(cmd)) => Ok(Step::Turn(cmd)),
    }
}

pub(crate) fn apply_model_pick(
    shared: &Shared,
    key: &str,
    ws: &Workspace,
    input: &str,
) -> Result<Step> {
    let list = proxy::collect_models(shared, key, ws, proxy::CliFetch::Cached);
    let names: Vec<String> = list.iter().map(|m| m.name.clone()).collect();
    if let Some(name) = slash::pick_choice(&names, input) {
        return set_model_note(shared, key, &name);
    }
    if input.trim().parse::<usize>().is_ok() {
        let (kind, _, pname) = proxy::current_kind_cli(shared, key)
            .unwrap_or_else(|| ("?".into(), Default::default(), "none".into()));
        return Ok(Step::Note(format!(
            "no model matching {input:?}.\n{}",
            slash::model_pick_usage(&pname, &kind, &list)
        )));
    }
    let name = input.trim();
    if name.is_empty() {
        return Ok(Step::OpenModelPicker);
    }
    if let Some((kind, _, pname)) = proxy::current_kind_cli(shared, key) {
        if !proxy::accept_model_name(&kind, name) {
            return Ok(Step::Note(format!(
                "no model matching {name:?}.\n{}",
                slash::model_pick_usage(&pname, &kind, &list)
            )));
        }
    }
    set_model_note(shared, key, name)
}

pub(super) fn current_kind_name(shared: &Shared, key: &str) -> (String, String) {
    match proxy::current_kind_cli(shared, key) {
        Some((kind, _, name)) => (kind, name),
        None => ("?".into(), "none".into()),
    }
}

pub(super) fn knob_open_or_note(shared: &Shared, key: &str, knob: knobs::Knob) -> Result<Step> {
    let (kind, _) = current_kind_name(shared, key);
    if knobs::values(knob, &kind).is_none() {
        return Ok(Step::Note(knobs::unsupported_note(knob, &kind)));
    }
    Ok(match knob {
        knobs::Knob::Effort => Step::OpenEffortPicker,
        knobs::Knob::Context => Step::OpenContextPicker,
    })
}

pub(crate) fn apply_knob_pick(
    shared: &Shared,
    key: &str,
    knob: knobs::Knob,
    input: &str,
) -> Result<Step> {
    let (kind, _) = current_kind_name(shared, key);
    let Some(provider) = session_provider_now(shared, key) else {
        bail!("no provider for session {key}");
    };
    let items = knobs::picker_items(knob, &kind);
    let picked = slash::pick_choice(&items, input).unwrap_or_else(|| input.trim().to_string());
    match knobs::parse_knob(knob, &kind, &picked) {
        Ok(value) => {
            knobs::store_knob(&shared.db, key, &provider, knob, value.as_deref())?;
            let ws = load_workspace(&shared.db, key).unwrap_or(Workspace {
                kind: WorkspaceKind::None,
                repo: None,
            });
            let shown = value.as_deref().unwrap_or("default");
            Ok(Step::Note(format!(
                "{} {shown} (this session; next spawn)\n{}",
                knob.word(),
                status_text(shared, key, &ws)
            )))
        }
        Err(msg) => Ok(Step::Note(msg)),
    }
}

pub(super) fn set_model_note(shared: &Shared, key: &str, name: &str) -> Result<Step> {
    store_session_model(shared, key, name)?;
    let ws = load_workspace(&shared.db, key).unwrap_or(Workspace {
        kind: WorkspaceKind::None,
        repo: None,
    });
    Ok(Step::Note(format!(
        "model {name} (this session; next turn uses the provider --model flag)\n{}",
        status_text(shared, key, &ws)
    )))
}

pub(crate) fn apply_repo_pick(
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    input: &str,
) -> Result<Step> {
    reload_tui_config(shared);
    let list = repo_choices(&shared.config, &shared.db, ws);
    let tokens: Vec<String> = list.iter().map(|r| r.token.clone()).collect();
    let spec = slash::pick_choice(&tokens, input).unwrap_or_else(|| input.trim().to_string());
    if spec.is_empty() {
        return Ok(Step::OpenRepoPicker);
    }
    match resolve_repo_spec(&shared.config, &spec) {
        Ok(next) => {
            switch_workspace(shared, key, ws, next)?;
            Ok(Step::Note(workspace_chrome_line(
                &shared.config,
                &shared.db,
                ws,
            )))
        }
        Err(e) => Ok(Step::Note(format!(
            "{e:#}.\n{}",
            slash::repo_pick_usage(&list)
        ))),
    }
}

pub(super) fn repo_picker_text(shared: &Shared, ws: &Workspace) -> String {
    reload_tui_config(shared);
    slash::repo_pick_usage(&repo_choices(&shared.config, &shared.db, ws))
}

pub(crate) fn repo_choices(
    config: &ConfigHandle,
    db: &Db,
    ws: &Workspace,
) -> Vec<slash::RepoChoice> {
    let cfg = config.snapshot();
    let current = ws
        .repo
        .as_deref()
        .filter(|_| ws.kind == WorkspaceKind::Git)
        .map(Path::new);
    slash::list_repos(&cfg, current, &load_recent_repos(db))
}

pub(super) fn model_picker_text(shared: &Shared, key: &str, ws: &Workspace) -> String {
    let list = proxy::collect_models(shared, key, ws, proxy::CliFetch::Blocking);
    let (kind, _, pname) = proxy::current_kind_cli(shared, key)
        .unwrap_or_else(|| ("?".into(), Default::default(), "none".into()));
    slash::model_pick_usage(&pname, &kind, &list)
}

pub(super) fn knob_picker_text(shared: &Shared, key: &str, knob: knobs::Knob) -> String {
    let (kind, _) = current_kind_name(shared, key);
    knobs::usage_line(knob, &kind)
}

/// Raw-mode Ctrl+C: always exit atr (same as `/quit`). Never "cancel the
/// turn and stay in the TUI". Esc interrupts a busy turn (see [`esc_action`]).
pub fn classify_interrupt() -> &'static str {
    "quit"
}

/// What Esc does in the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscAction {
    /// Close the picker / slash menu.
    Dismiss,
    /// Busy, nothing parked: stop the live turn; the task goes idle.
    Interrupt,
    /// Busy with parked lines: stop the live turn and resume the same
    /// session with the parked lines (then the unfinished task).
    InterruptWithParked,
    /// Idle: nothing to do.
    Ignore,
}

pub fn esc_action(overlay_open: bool, busy: bool, parked: usize) -> EscAction {
    if overlay_open {
        EscAction::Dismiss
    } else if !busy {
        EscAction::Ignore
    } else if parked > 0 {
        EscAction::InterruptWithParked
    } else {
        EscAction::Interrupt
    }
}

/// Local FIFO for composer lines parked while a turn is busy.
/// Never written to the live provider stdin or the task message table
/// until the current turn is idle and the line is submitted again.
#[derive(Debug, Default, Clone)]
pub struct PendingTurns {
    lines: VecDeque<String>,
}

impl PendingTurns {
    pub fn park(&mut self, line: &str) -> bool {
        let Some(t) = normalize_draft(line) else {
            return false;
        };
        self.lines.push_back(t.to_string());
        true
    }

    pub fn pop(&mut self) -> Option<String> {
        self.lines.pop_front()
    }

    /// Take every parked line as one message (blank-line separated).
    pub fn drain_joined(&mut self) -> Option<String> {
        if self.lines.is_empty() {
            return None;
        }
        let v: Vec<String> = self.lines.drain(..).collect();
        Some(v.join("\n\n"))
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// Enter while a provider turn is live: host slashes stay live; chat
/// and proxied `/…` park in [`PendingTurns`] (Grok / Claude / Codex style).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyEnter {
    Ignore,
    Host,
    Queue,
}

pub fn busy_enter_action(line: &str) -> BusyEnter {
    let Some(body) = normalize_draft(line) else {
        return BusyEnter::Ignore;
    };
    if !body.contains('\n') && slash::is_bare_slash(body) {
        return BusyEnter::Ignore;
    }
    let parsed = slash::parse_slash(body);
    if !is_turn_text(body) && parsed.is_none() {
        return BusyEnter::Ignore;
    }
    match parsed {
        Some(slash::Slash::Help)
        | Some(slash::Slash::Quit)
        | Some(slash::Slash::Status)
        | Some(slash::Slash::New)
        | Some(slash::Slash::Provider(_))
        | Some(slash::Slash::Model(_))
        | Some(slash::Slash::Effort(_))
        | Some(slash::Slash::Context(_))
        | Some(slash::Slash::Repo(_))
        | Some(slash::Slash::Cli) => BusyEnter::Host,
        None | Some(slash::Slash::Proxy(_)) => BusyEnter::Queue,
    }
}

/// Park a busy-Enter chat line. Host slashes are not parked.
pub fn park_busy_line(pending: &mut PendingTurns, line: &str) -> BusyEnter {
    let action = busy_enter_action(line);
    if action == BusyEnter::Queue {
        pending.park(line);
    }
    action
}

/// Submit the oldest parked line the same way idle Enter does (`run_turn`).
pub async fn submit_parked_turn(
    shared: Arc<Shared>,
    session: &str,
    pending: &mut PendingTurns,
) -> Result<Option<TurnResult>> {
    let Some(line) = pending.pop() else {
        return Ok(None);
    };
    let key = tui_task_key(session)?;
    let ws = load_workspace(&shared.db, &key).unwrap_or(Workspace {
        kind: WorkspaceKind::None,
        repo: None,
    });
    Ok(Some(run_turn(&shared, &key, &ws, &line, None).await?))
}

/// What a TUI line would do. Tests lock `/model` out of the turn path.
pub fn classify_line(line: &str) -> &'static str {
    let Some(body) = normalize_draft(line) else {
        return "ignore";
    };
    if !body.contains('\n') && slash::is_bare_slash(body) {
        return "slash-menu";
    }
    let parsed = slash::parse_slash(body);
    if !is_turn_text(body) && parsed.is_none() {
        return "ignore";
    }
    match parsed {
        None => "chat",
        Some(slash::Slash::Help) => "help",
        Some(slash::Slash::Quit) => "quit",
        Some(slash::Slash::Status) => "status",
        Some(slash::Slash::New) => "new",
        Some(slash::Slash::Provider(_)) => "provider",
        Some(slash::Slash::Model(_)) => "model",
        Some(slash::Slash::Effort(_)) => "effort",
        Some(slash::Slash::Context(_)) => "context",
        Some(slash::Slash::Repo(_)) => "repo",
        Some(slash::Slash::Cli) => "cli",
        Some(slash::Slash::Proxy(_)) => "proxy",
    }
}

/// Run a TUI slash/chat classify+apply without spawning a turn.
/// Returns `turn` only when the line would enqueue a provider run.
pub fn preview_line(shared: &Shared, key: &str, line: &str) -> Result<String> {
    let mut ws = load_workspace(&shared.db, key).unwrap_or(Workspace {
        kind: WorkspaceKind::None,
        repo: None,
    });
    match step_line(shared, key, &mut ws, None, line)? {
        Step::Turn(_) => Ok("turn".into()),
        Step::Note(s) => Ok(format!("note\n{s}")),
        Step::OpenModelPicker => Ok(format!(
            "model-picker\n{}",
            model_picker_text(shared, key, &ws)
        )),
        Step::OpenEffortPicker => Ok(format!(
            "effort-picker\n{}",
            knob_picker_text(shared, key, knobs::Knob::Effort)
        )),
        Step::OpenContextPicker => Ok(format!(
            "context-picker\n{}",
            knob_picker_text(shared, key, knobs::Knob::Context)
        )),
        Step::OpenProviderPicker => Ok("provider-picker".into()),
        Step::OpenRepoPicker => Ok(format!("repo-picker\n{}", repo_picker_text(shared, &ws))),
        Step::Quit => Ok("quit".into()),
        Step::NativeCli => Ok("cli".into()),
    }
}

pub(crate) fn apply_provider_pick(
    shared: &Shared,
    key: &str,
    ws: &Workspace,
    input: &str,
) -> Result<Step> {
    let list = slash::list_providers(shared, key);
    let names: Vec<String> = list.iter().map(|p| p.name.clone()).collect();
    match slash::pick_choice(&names, input) {
        Some(name) => {
            let prev = proxy::current_kind_cli(shared, key);
            set_session_provider(&shared.config, &shared.db, key, &name)?;
            if let Some((kind, cli, _)) = prev {
                let same = proxy::current_kind_cli(shared, key)
                    .is_some_and(|(k, c, _)| k == kind && c == cli);
                if !same {
                    proxy::invalidate_cli_models(&kind, &cli);
                }
            }
            proxy::begin_session_models_refresh(shared, key, ws);
            Ok(Step::Note(format!(
                "provider {name} (next turn; handoff if switching)"
            )))
        }
        None => Ok(Step::Note(format!(
            "no provider matching {input:?}.\n{}",
            slash::provider_pick_usage(&list)
        ))),
    }
}

/// Second welcome line. Host slashes stay visible here; `/repo` is one of them.
pub const BANNER_COMMANDS: &str = "/  host commands · /repo workspace · /cli provider TUI · /quit";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_key_shape() {
        assert_eq!(tui_task_key("default").unwrap(), "cli-default");
        assert_eq!(tui_task_key("cli-work").unwrap(), "cli-work");
        assert_eq!(tui_task_key("  review-1 ").unwrap(), "cli-review-1");
        assert!(tui_task_key("").is_err());
        assert!(tui_task_key("has space").is_err());
        assert!(tui_task_key("tg42").is_ok());
        assert!(is_tui_key("cli-default"));
        assert!(is_tui_key("cli-work"));
        assert!(!is_tui_key("tg42"));
        assert!(!is_tui_key("cli-"));
        assert!(!is_tui_key("demo-1"));
        assert_eq!(
            model_meta_key("cli-default", "cursor"),
            "tui-model:cli-default:cursor"
        );
        assert_ne!(
            model_meta_key("cli-default", "cursor"),
            model_meta_key("cli-default", "claude")
        );
        assert_eq!(
            model_meta_legacy_key("cli-default"),
            "tui-model:cli-default"
        );
    }

    #[test]
    fn launch_provider_uses_flag_only() {
        assert_eq!(launch_provider(Some("grok")).as_deref(), Some("grok"));
        assert_eq!(
            launch_provider(Some("  claude ")).as_deref(),
            Some("claude")
        );
        assert_eq!(launch_provider(Some("")), None);
        assert_eq!(launch_provider(None), None);
    }

    #[test]
    fn model_lines_never_classify_as_chat_or_proxy() {
        assert_eq!(classify_line("/model"), "model");
        assert_eq!(classify_line("/model sonnet"), "model");
        assert_eq!(classify_line("/m"), "model");
        assert_eq!(classify_line("/effort"), "effort");
        assert_eq!(classify_line("/effort high"), "effort");
        assert_eq!(classify_line("/context"), "context");
        assert_eq!(classify_line("/context 200k"), "context");
        assert_eq!(classify_line("/atr effort max"), "effort");
        assert_eq!(classify_line("/atr model opus"), "model");
        assert_eq!(classify_line("/compact"), "proxy");
        assert_eq!(classify_line("hello"), "chat");
        assert_eq!(classify_line("hello\n  world"), "chat");
        assert_eq!(classify_line("/new\nkeep me"), "chat");
        assert_eq!(classify_line("/quit\nno"), "chat");
        assert_eq!(classify_line("/model\nsonnet"), "chat");
        assert_eq!(busy_enter_action("/quit\nno"), BusyEnter::Queue);
        assert_eq!(busy_enter_action("/new\nkeep me"), BusyEnter::Queue);
        assert_eq!(busy_enter_action("   \n\t\n  "), BusyEnter::Ignore);
        assert_eq!(classify_line("   \n\t\n  "), "ignore");
        assert_eq!(
            normalize_draft("\n  indented\n\tsecond\n"),
            Some("  indented\n\tsecond")
        );
        assert_eq!(normalize_draft("  \n\t "), None);
        assert_eq!(classify_line("what can you do for me?"), "chat");
        assert_eq!(classify_line("/provider"), "provider");
        assert_eq!(classify_line("/repo"), "repo");
        assert_eq!(classify_line("/repo none"), "repo");
        assert_eq!(classify_line("/repo ."), "repo");
        assert_eq!(classify_line("/"), "slash-menu");
        assert_eq!(classify_line(" / "), "slash-menu");
        assert_eq!(classify_line(""), "ignore");
        assert_eq!(classify_line("   \t"), "ignore");
        assert_eq!(classify_line("\u{0001}\u{0007}"), "ignore");
        assert_eq!(classify_interrupt(), "quit");
        assert_eq!(esc_action(true, true, 2), EscAction::Dismiss);
        assert_eq!(esc_action(false, false, 0), EscAction::Ignore);
        assert_eq!(esc_action(false, true, 0), EscAction::Interrupt);
        assert_eq!(esc_action(false, true, 1), EscAction::InterruptWithParked);
        let mut q = PendingTurns::default();
        assert_eq!(q.drain_joined(), None);
        q.park("one");
        q.park("two");
        assert_eq!(q.drain_joined().as_deref(), Some("one\n\ntwo"));
        assert!(q.is_empty());
    }

    #[test]
    fn english_prompt_is_a_provider_turn() {
        assert!(is_turn_text("what can you do for me?"));
        assert!(is_turn_text("w"));
        assert!(is_turn_text("?"));
        assert!(!is_turn_text(""));
        assert!(!is_turn_text(" \n"));
        assert!(!is_turn_text("\u{0001}"));
    }

    #[test]
    fn busy_enter_queues_chat_keeps_host_slashes() {
        assert_eq!(busy_enter_action("hello"), BusyEnter::Queue);
        assert_eq!(busy_enter_action("/compact"), BusyEnter::Queue);
        assert_eq!(busy_enter_action("/repo"), BusyEnter::Host);
        assert_eq!(busy_enter_action("/model"), BusyEnter::Host);
        assert_eq!(busy_enter_action("/effort"), BusyEnter::Host);
        assert_eq!(busy_enter_action("/context 1m"), BusyEnter::Host);
        assert_eq!(busy_enter_action("/quit"), BusyEnter::Host);
        assert_eq!(busy_enter_action(""), BusyEnter::Ignore);
        let mut q = PendingTurns::default();
        assert_eq!(park_busy_line(&mut q, "first"), BusyEnter::Queue);
        assert_eq!(park_busy_line(&mut q, "second"), BusyEnter::Queue);
        assert_eq!(park_busy_line(&mut q, "/repo"), BusyEnter::Host);
        assert_eq!(q.len(), 2);
        assert_eq!(q.pop().as_deref(), Some("first"));
        assert_eq!(q.pop().as_deref(), Some("second"));
        assert!(q.pop().is_none());
    }

    #[test]
    fn default_session_chrome_omits_cli_default() {
        assert_eq!(session_chrome_label("cli-default"), None);
        assert_eq!(session_title("cli-default"), " atr tui ");
        assert_eq!(session_chrome_label("cli-work"), Some("work"));
        assert_eq!(session_title("cli-work"), " atr tui  work ");
    }

    #[test]
    fn home_path_uses_tilde() {
        let home = Path::new("/Users/me");
        let home_os = OsStr::new("/Users/me");
        assert_eq!(shorten_home_path(home, Some(home_os)), "~");
        assert_eq!(
            shorten_home_path(&home.join("Projects/github/rimusz"), Some(home_os)),
            "~/Projects/github/rimusz"
        );
        assert_eq!(
            shorten_home_path(Path::new("/opt/src"), Some(home_os)),
            "/opt/src"
        );
        assert_eq!(
            shorten_home_path(Path::new("/Users/me/x"), None),
            "/Users/me/x"
        );
        assert_eq!(truncate_middle_end("abcdefghij", 6), "…fghij");
        assert_eq!(truncate_middle_end("short", 12), "short");
    }

    #[test]
    fn ask_prompt_required_mentions_ask_and_tui() {
        assert!(ASK_PROMPT_REQUIRED.contains("atr ask"));
        assert!(ASK_PROMPT_REQUIRED.contains("atr tui"));
    }

    #[test]
    fn banner_helpers_are_tight() {
        assert!(BANNER_COMMANDS.contains("/repo"), "{BANNER_COMMANDS}");
        assert!(BANNER_COMMANDS.contains("/cli"), "{BANNER_COMMANDS}");
        assert!(BANNER_COMMANDS.contains("/quit"), "{BANNER_COMMANDS}");
        assert!(format_daemon_line(true).contains("atr status"));
        assert!(format_daemon_line(false).contains("atr service install"));
        assert!(daemon_line(std::path::Path::new("/tmp")).contains("atr"));
        let cfg = crate::config::parse_config_toml(
            r#"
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
        let list = provider_list_short(&cfg);
        assert!(list.contains("claude"), "{list}");
        assert!(list.contains("grok (off)"), "{list}");
    }

    fn grok_provider(model: &str) -> crate::config::Provider {
        let cfg = crate::config::parse_config_toml(&format!(
            r#"
[[provider]]
name = "grok"
kind = "grok"
model = "{model}"
enabled = true
"#
        ))
        .unwrap();
        cfg.provider("grok").unwrap().clone()
    }

    /// #212: the dropped `--model` is explained, and a usable id is silent.
    #[test]
    fn unusable_model_reason_names_the_alias() {
        let why = unusable_model_reason("claude", "opus").unwrap();
        assert!(why.contains("`opus` is a Claude alias"), "{why}");
        assert!(why.contains("full model ids"), "{why}");
        let why = unusable_model_reason("gemini", "flash").unwrap();
        assert!(why.contains("Gemini alias"), "{why}");
        assert!(unusable_model_reason("claude", "sonnet-latest")
            .unwrap()
            .contains("not a full Claude model id"));
        assert!(unusable_model_reason("grok", "Available")
            .unwrap()
            .contains("not a usable model id for kind grok"));
        assert_eq!(unusable_model_reason("claude", "claude-opus-5-5"), None);
        assert_eq!(unusable_model_reason("claude", ""), None);
        assert_eq!(unusable_model_reason("grok", "grok-4.7"), None);
    }

    #[test]
    fn available_is_never_a_spawn_model() {
        let mut p = grok_provider("Available");
        sanitize_spawn_model(&mut p);
        assert!(
            p.model.is_empty(),
            "Available must not reach --model: {:?}",
            p.model
        );
        let mut ok = grok_provider("grok-4.7");
        sanitize_spawn_model(&mut ok);
        assert_eq!(ok.model, "grok-4.7");
    }
}
