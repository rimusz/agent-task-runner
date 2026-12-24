//! Ratatui chat host: transcript, composer, under-input status strip.
//!
//! The TUI is a provider proxy, not a second personality. Mouse capture
//! stays off so the terminal can select/copy; scroll is PgUp/PgDn.
//! Does not open the alternate screen for `atr ask`. Slash handling is
//! [`super::step_line`] — atr-local host commands plus provider proxy.

use super::history::InputHistory;
use super::proxy;
use super::slash;
use super::{
    busy_enter_action, collect_result, composer_status_line, enqueue_turn, esc_action,
    normalize_draft, park_busy_line, step_line, truncate_middle_end, turn_is_idle,
    workspace_chrome_line, BusyEnter, EscAction, PendingTurns, Step, Workspace,
};
use crate::app::{ConfigHandle, Shared};
use crate::config::TuiTheme;
use crate::scheduler;
use crate::tz::DisplayTz;
use crate::util::ResultLogExt;
use anyhow::{Context, Result};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use jiff::Timestamp;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::io::{self, Stdout};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

enum LoopEnd {
    Quit {
        code: ExitCode,
        note: Option<String>,
    },
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitReason {
    CtrlC,
    CtrlD,
    QuitCmd,
}

const MAX_COMPOSER_TEXT_ROWS: u16 = 8;

#[derive(Debug, Clone, Copy)]
struct Palette {
    canvas: Style,
    title: Style,
    composer_well: Style,
    composer_hint: Style,
    composer_prompt: Style,
    strip_primary: Style,
    strip_secondary: Style,
    overlay_border: Style,
    overlay_highlight: Style,
    system: Style,
    error: Style,
    user_bar: Style,
    user_dim: Style,
    md_h1: Style,
    md_h3: Style,
    md_bullet: Style,
    divider: Style,
    divider_scrolled: Style,
}

impl Palette {
    fn for_theme(theme: TuiTheme) -> Self {
        match theme {
            TuiTheme::Dark => Self {
                canvas: Style::default(),
                title: Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::BOLD),
                composer_well: Style::default().bg(Color::Rgb(18, 18, 22)),
                composer_hint: Style::default().fg(Color::DarkGray),
                composer_prompt: Style::default().fg(Color::Cyan),
                strip_primary: Style::default().fg(Color::Gray),
                strip_secondary: Style::default().fg(Color::DarkGray),
                overlay_border: Style::default().fg(Color::DarkGray),
                overlay_highlight: Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
                system: Style::default().fg(Color::DarkGray),
                error: Style::default().fg(Color::Red),
                user_bar: Style::default().bg(Color::Rgb(28, 28, 32)),
                user_dim: Style::default().fg(Color::DarkGray),
                md_h1: Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
                md_h3: Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::BOLD),
                md_bullet: Style::default().fg(Color::Gray),
                divider: Style::default().fg(Color::DarkGray),
                divider_scrolled: Style::default().fg(Color::Gray),
            },
            TuiTheme::Light => {
                // Fill the full canvas with a soft light background so light
                // theme stays legible even when launched on a dark terminal.
                let paper = Color::Rgb(248, 248, 250);
                let muted = Color::Rgb(95, 99, 108);
                let well_bg = Color::Rgb(235, 237, 242);
                Self {
                    canvas: Style::default().fg(Color::Black).bg(paper),
                    title: Style::default()
                        .fg(Color::Black)
                        .bg(paper)
                        .add_modifier(Modifier::BOLD),
                    composer_well: Style::default().fg(Color::Black).bg(well_bg),
                    composer_hint: Style::default().fg(muted).bg(well_bg),
                    composer_prompt: Style::default()
                        .fg(Color::Blue)
                        .bg(well_bg)
                        .add_modifier(Modifier::BOLD),
                    strip_primary: Style::default().fg(Color::Black).bg(paper),
                    strip_secondary: Style::default().fg(muted).bg(paper),
                    overlay_border: Style::default().fg(muted).bg(paper),
                    overlay_highlight: Style::default()
                        .fg(Color::White)
                        .bg(Color::Blue)
                        .add_modifier(Modifier::BOLD),
                    system: Style::default().fg(muted).bg(paper),
                    error: Style::default()
                        .fg(Color::Red)
                        .bg(paper)
                        .add_modifier(Modifier::BOLD),
                    user_bar: Style::default()
                        .fg(Color::Black)
                        .bg(Color::Rgb(228, 232, 240)),
                    user_dim: Style::default().fg(muted),
                    md_h1: Style::default()
                        .fg(Color::Blue)
                        .bg(paper)
                        .add_modifier(Modifier::BOLD),
                    md_h3: Style::default()
                        .fg(Color::Black)
                        .bg(paper)
                        .add_modifier(Modifier::BOLD),
                    md_bullet: Style::default().fg(muted).bg(paper),
                    divider: Style::default().fg(muted).bg(paper),
                    divider_scrolled: Style::default()
                        .fg(Color::Black)
                        .bg(paper)
                        .add_modifier(Modifier::BOLD),
                }
            }
            TuiTheme::Plain => Self {
                canvas: Style::default(),
                title: Style::default().add_modifier(Modifier::BOLD),
                composer_well: Style::default(),
                composer_hint: Style::default().add_modifier(Modifier::DIM),
                composer_prompt: Style::default().add_modifier(Modifier::BOLD),
                strip_primary: Style::default(),
                strip_secondary: Style::default().add_modifier(Modifier::DIM),
                overlay_border: Style::default().add_modifier(Modifier::DIM),
                overlay_highlight: Style::default()
                    .add_modifier(Modifier::REVERSED | Modifier::BOLD),
                system: Style::default().add_modifier(Modifier::DIM),
                error: Style::default().add_modifier(Modifier::BOLD),
                user_bar: Style::default(),
                user_dim: Style::default().add_modifier(Modifier::DIM),
                md_h1: Style::default().add_modifier(Modifier::BOLD),
                md_h3: Style::default().add_modifier(Modifier::BOLD),
                md_bullet: Style::default(),
                divider: Style::default().add_modifier(Modifier::DIM),
                divider_scrolled: Style::default().add_modifier(Modifier::BOLD),
            },
        }
    }
}

/// Honour `NO_COLOR` (https://no-color.org/: any non-empty value disables
/// colour), then `ATR_TUI_THEME`, then `[tui] theme` from config. Returns an
/// optional warning when `ATR_TUI_THEME` holds an unrecognized value.
fn resolve_theme(
    configured: TuiTheme,
    no_color: Option<&str>,
    env_theme: Option<&str>,
) -> (TuiTheme, Option<String>) {
    if no_color.is_some_and(|v| !v.is_empty()) {
        return (TuiTheme::Plain, None);
    }
    if let Some(raw) = env_theme.filter(|s| !s.trim().is_empty()) {
        match TuiTheme::parse(raw) {
            Ok(t) => return (t, None),
            Err(_) => {
                return (
                    configured,
                    Some(format!(
                        "ignoring invalid ATR_TUI_THEME={raw:?} (expected dark, light, or plain); using {}",
                        configured.as_str()
                    )),
                );
            }
        }
    }
    (configured, None)
}

fn current_theme_resolution(config: &ConfigHandle) -> (TuiTheme, Option<String>) {
    let configured = config.read().tui.theme;
    let no_color = std::env::var("NO_COLOR").ok();
    let env_theme = std::env::var("ATR_TUI_THEME").ok();
    resolve_theme(configured, no_color.as_deref(), env_theme.as_deref())
}

fn current_palette(config: &ConfigHandle) -> Palette {
    Palette::for_theme(current_theme_resolution(config).0)
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore();
    }
}

fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = restore();
            prev(info);
        }));
    });
}

pub(crate) async fn run(
    shared: Arc<Shared>,
    key: String,
    ws: Workspace,
    pin: Option<String>,
) -> Result<ExitCode> {
    install_panic_hook();
    let _quiet = crate::logrotate::TuiConsoleQuiet::enter();
    let mut ws = ws;
    let mut app = App::new(&shared, &key);
    proxy::begin_session_models_refresh(&shared, &key, &ws);
    loop {
        let _guard = TerminalGuard;
        let mut term = setup()?;
        let end = event_loop(&mut term, &shared, &key, &mut ws, pin.as_deref(), &mut app).await;
        drop(_guard);
        match end? {
            LoopEnd::Quit { code, note } => {
                if let Some(msg) = note {
                    eprintln!("{msg}");
                }
                return Ok(code);
            }
            LoopEnd::Native => {
                let sh = Arc::clone(&shared);
                let k = key.clone();
                let w = ws.clone();
                let msg =
                    match tokio::task::spawn_blocking(move || proxy::run_native_cli(&sh, &k, &w))
                        .await
                    {
                        Ok(Ok(m)) => m,
                        Ok(Err(e)) => format!("{e:#}"),
                        Err(e) => format!("{e:#}"),
                    };
                app.push(Role::System, msg);
            }
        }
    }
}

fn setup() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode().context("enable raw mode")?;
    let mut out = io::stdout();
    // No mouse capture: the terminal keeps native selection for copy/paste.
    // Scroll is keyboard-only (PgUp/PgDn). Do not EnableMouseCapture.
    execute!(out, EnterAlternateScreen, EnableBracketedPaste).context("enter alt screen")?;
    // Best-effort Kitty keyboard disambiguation so Shift+Enter / Alt+Enter are
    // distinguishable where supported; Ctrl+J works in every terminal.
    if crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
        && execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok()
    {
        KEYBOARD_ENHANCED.store(true, Ordering::Relaxed);
    }
    let backend = CrosstermBackend::new(out);
    Terminal::new(backend).context("ratatui terminal")
}

fn restore() -> Result<()> {
    let mut out = io::stdout();
    if KEYBOARD_ENHANCED.swap(false, Ordering::Relaxed) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        out,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    Ok(())
}

struct App {
    messages: Vec<Msg>,
    input: String,
    cursor: usize,
    composer_scroll: usize,
    scroll: u16,
    follow: bool,
    busy: bool,
    /// Esc stopped the live turn; don't report it as "turn failed".
    interrupted: bool,
    /// Last completed run id before the current turn was enqueued, so stale
    /// previous-turn text is not shown before the new run row appears.
    turn_prev_run_id: Option<i64>,
    pending: PendingTurns,
    picker: Option<Picker>,
    slash_menu: Option<SlashMenu>,
    history: InputHistory,
}

struct SlashMenu {
    items: Vec<SlashRow>,
    state: ListState,
}

struct SlashRow {
    name: String,
    hint: String,
}

struct Picker {
    title: String,
    items: Vec<String>,
    all: Vec<String>,
    filter: String,
    state: ListState,
    kind: PickerKind,
}

#[derive(Clone, Copy)]
enum PickerKind {
    Provider,
    Model,
    Effort,
    Context,
    Repo,
}

#[derive(Clone, Copy)]
enum Role {
    You,
    Assistant,
    System,
    Error,
}

struct Msg {
    role: Role,
    text: String,
    at: Timestamp,
}

const MAX_APP_MESSAGES: usize = 2000;

impl App {
    fn new(shared: &Shared, key: &str) -> Self {
        let welcome = super::banner_text(shared, key).trim_end().to_string();
        let mut messages = vec![Msg {
            role: Role::System,
            text: welcome,
            at: Timestamp::now(),
        }];
        if let (_, Some(warn)) = current_theme_resolution(&shared.config) {
            tracing::warn!("{warn}");
            messages.push(Msg {
                role: Role::System,
                text: warn,
                at: Timestamp::now(),
            });
        }
        Self {
            messages,
            input: String::new(),
            cursor: 0,
            composer_scroll: 0,
            scroll: 0,
            follow: true,
            busy: false,
            interrupted: false,
            turn_prev_run_id: None,
            pending: PendingTurns::default(),
            picker: None,
            slash_menu: None,
            history: InputHistory::default(),
        }
    }

    fn trim_messages(&mut self) {
        if self.messages.len() > MAX_APP_MESSAGES {
            let excess = self.messages.len() - MAX_APP_MESSAGES;
            self.messages.drain(..excess);
        }
    }

    fn push(&mut self, role: Role, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        self.messages.push(Msg {
            role,
            text,
            at: Timestamp::now(),
        });
        self.trim_messages();
        self.follow = true;
        self.scroll = 0;
    }

    fn last_assistant_mut(&mut self) -> &mut String {
        if !matches!(self.messages.last().map(|m| m.role), Some(Role::Assistant)) {
            self.messages.push(Msg {
                role: Role::Assistant,
                text: String::new(),
                at: Timestamp::now(),
            });
            self.trim_messages();
        }
        &mut self.messages.last_mut().unwrap().text
    }
}

struct ChromeSnapshot {
    status: String,
    workspace: String,
    ws_debug: String,
    refreshed_at: std::time::Instant,
    inflight: Option<tokio::task::JoinHandle<(String, String, String)>>,
    dirty: bool,
}

impl ChromeSnapshot {
    fn new(shared: &Shared, key: &str, ws: &Workspace) -> Self {
        Self {
            status: composer_status_line(shared, key),
            workspace: workspace_chrome_line(&shared.config, &shared.db, ws),
            ws_debug: format!("{ws:?}"),
            refreshed_at: std::time::Instant::now(),
            inflight: None,
            dirty: false,
        }
    }

    async fn poll(&mut self, shared: &Arc<Shared>, key: &str, ws: &Workspace) {
        if let Some(h) = &self.inflight {
            if h.is_finished() {
                if let Some(h) = self.inflight.take() {
                    if let Ok((ws_d, status, workspace)) = h.await {
                        self.ws_debug = ws_d;
                        self.status = status;
                        self.workspace = workspace;
                        self.refreshed_at = std::time::Instant::now();
                    }
                }
            }
        }
        let ws_now = format!("{ws:?}");
        if ws_now != self.ws_debug {
            self.dirty = true;
        }
        if self.inflight.is_none()
            && (self.dirty || self.refreshed_at.elapsed() >= Duration::from_secs(3))
        {
            self.dirty = false;
            let sh = Arc::clone(shared);
            let k = key.to_string();
            let w = ws.clone();
            self.inflight = Some(tokio::task::spawn_blocking(move || {
                (
                    ws_now,
                    composer_status_line(&sh, &k),
                    workspace_chrome_line(&sh.config, &sh.db, &w),
                )
            }));
        }
    }
}

async fn event_loop(
    term: &mut Terminal<CrosstermBackend<Stdout>>,
    shared: &Arc<Shared>,
    key: &str,
    ws: &mut Workspace,
    pin: Option<&str>,
    app: &mut App,
) -> Result<LoopEnd> {
    let mut ticks = 0u32;
    let mut owner_ticks = 0u32;
    let mut chrome = ChromeSnapshot::new(shared, key, ws);
    loop {
        owner_ticks += 1;
        if owner_ticks >= 50 {
            owner_ticks = 0;
            shared.db.touch_owner().or_log("db.touch_owner");
        }
        sync_model_picker(app, shared, key, ws);
        chrome.poll(shared, key, ws).await;
        term.draw(|f| draw(f, app, &shared.config, key, &chrome))?;
        if app.busy {
            scheduler::dispatch_key(shared, key).await?;
            ticks += 1;
            let latest_run_id = shared
                .db
                .list_runs(Some(key))
                .ok()
                .and_then(|r| r.last().map(|x| x.id));
            let idle = turn_is_idle(&shared.db, &shared.run, key)?;
            let run_started = latest_run_id != app.turn_prev_run_id;
            let snap = if run_started || idle {
                let s = collect_result(shared, key);
                if !s.text.is_empty() {
                    *app.last_assistant_mut() = s.text.clone();
                }
                Some(s)
            } else {
                None
            };
            if idle {
                app.busy = false;
                ticks = 0;
                chrome.dirty = true;
                if let Some(s) = snap {
                    if !s.ok && !std::mem::take(&mut app.interrupted) {
                        app.push(Role::Error, "turn failed");
                    }
                }
                app.interrupted = false;
                if let Some(end) = flush_parked(app, shared, key, ws, pin)? {
                    return Ok(end);
                }
            } else if ticks >= 3 {
                if let Err(e) = super::check_provider_available(shared, key) {
                    app.busy = false;
                    ticks = 0;
                    chrome.dirty = true;
                    app.push(Role::Error, format!("{e:#}"));
                    if let Some(end) = flush_parked(app, shared, key, ws, pin)? {
                        return Ok(end);
                    }
                }
            }
        }

        if !event::poll(Duration::from_millis(40))? {
            continue;
        }
        match event::read()? {
            Event::Key(k) if key_down(&k) => {
                chrome.dirty = true;
                match handle_key(app, shared, key, ws, pin, k)? {
                    Some(LoopEnd::Quit { code, note }) => {
                        return Ok(LoopEnd::Quit { code, note });
                    }
                    Some(LoopEnd::Native) => return Ok(LoopEnd::Native),
                    None => {}
                }
            }
            Event::Paste(text) => {
                chrome.dirty = true;
                handle_paste(app, &text);
            }
            Event::Resize(_, _) => {}
            _ => {}
        }
    }
}

fn key_down(k: &KeyEvent) -> bool {
    !matches!(k.kind, KeyEventKind::Release)
}

fn handle_key(
    app: &mut App,
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    pin: Option<&str>,
    ev: KeyEvent,
) -> Result<Option<LoopEnd>> {
    if ev.modifiers.contains(KeyModifiers::CONTROL) && matches!(ev.code, KeyCode::Char('c')) {
        return ctrl_c(app, shared, key);
    }
    if ev.modifiers.contains(KeyModifiers::CONTROL) && matches!(ev.code, KeyCode::Char('d')) {
        if app.input.is_empty() && app.picker.is_none() {
            return Ok(Some(quit_with_cancel(app, shared, key, ExitReason::CtrlD)));
        }
        return Ok(None);
    }
    if matches!(ev.code, KeyCode::Esc) {
        let overlay = app.picker.is_some() || app.slash_menu.is_some();
        match esc_action(overlay, app.busy, app.pending.len()) {
            EscAction::Dismiss => {
                app.picker = None;
                app.slash_menu = None;
            }
            EscAction::Ignore => {}
            EscAction::Interrupt => esc_interrupt(app, shared, key, ws, pin, None)?,
            EscAction::InterruptWithParked => {
                let msg = app.pending.drain_joined();
                esc_interrupt(app, shared, key, ws, pin, msg)?;
            }
        }
        return Ok(None);
    }
    if app.picker.is_some() {
        return handle_picker(app, shared, key, ws, ev);
    }
    match ev.code {
        KeyCode::Enter
            if ev.modifiers.contains(KeyModifiers::SHIFT)
                || ev.modifiers.contains(KeyModifiers::ALT) =>
        {
            insert_char(app, '\n');
            refresh_slash_menu(app);
            Ok(None)
        }
        KeyCode::Char('j') if ev.modifiers.contains(KeyModifiers::CONTROL) => {
            insert_char(app, '\n');
            refresh_slash_menu(app);
            Ok(None)
        }
        KeyCode::Enter => submit_or_queue(app, shared, key, ws, pin),
        KeyCode::Tab => {
            complete_slash(app);
            Ok(None)
        }
        KeyCode::Backspace => {
            delete_prev(app);
            refresh_slash_menu(app);
            Ok(None)
        }
        KeyCode::Delete => {
            delete_next(app);
            refresh_slash_menu(app);
            Ok(None)
        }
        KeyCode::Left => {
            move_left(app);
            Ok(None)
        }
        KeyCode::Right => {
            move_right(app);
            Ok(None)
        }
        KeyCode::Home => {
            move_line_start(app);
            Ok(None)
        }
        KeyCode::End => {
            move_line_end(app);
            Ok(None)
        }
        KeyCode::Char('a') if ev.modifiers.contains(KeyModifiers::CONTROL) => {
            move_line_start(app);
            Ok(None)
        }
        KeyCode::Char('e') if ev.modifiers.contains(KeyModifiers::CONTROL) => {
            move_line_end(app);
            Ok(None)
        }
        KeyCode::Up => {
            if !slash_nav(app, -1) && !move_cursor_line(app, -1) {
                if let Some(line) = app.history.up(&app.input) {
                    set_input(app, &line);
                    refresh_slash_menu(app);
                }
            }
            Ok(None)
        }
        KeyCode::Down => {
            if !slash_nav(app, 1) && !move_cursor_line(app, 1) {
                if let Some(line) = app.history.down() {
                    set_input(app, &line);
                    refresh_slash_menu(app);
                }
            }
            Ok(None)
        }
        KeyCode::PageUp => {
            let page = page_rows(term_rows());
            apply_page_up(app, page);
            Ok(None)
        }
        KeyCode::PageDown => {
            let page = page_rows(term_rows());
            apply_page_down(app, page);
            Ok(None)
        }
        KeyCode::Char('u') if ev.modifiers.contains(KeyModifiers::CONTROL) => {
            set_input(app, "");
            refresh_slash_menu(app);
            Ok(None)
        }
        KeyCode::Char(c) if !ev.modifiers.contains(KeyModifiers::CONTROL) => {
            insert_char(app, c);
            refresh_slash_menu(app);
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// Esc while busy: send any parked lines as the next message, then stop the
/// live turn so the scheduler resumes the same session with them.
fn esc_interrupt(
    app: &mut App,
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    pin: Option<&str>,
    message: Option<String>,
) -> Result<()> {
    if let Some(m) = &message {
        enqueue_turn(shared, key, ws, m, pin)?;
        app.push(Role::You, m.clone());
    }
    match shared.interrupt_live(key)? {
        crate::InterruptOutcome::Interrupted => {
            app.interrupted = true;
            if message.is_some() {
                app.push(Role::System, "interrupted · resuming with your message");
                app.push(Role::Assistant, " ");
            } else {
                app.push(Role::System, "interrupted · type to continue");
            }
        }
        crate::InterruptOutcome::NotResumable => app.push(
            Role::System,
            "this provider cannot resume a session; not interrupted (message waits for this turn)",
        ),
        crate::InterruptOutcome::NotRunning => {}
    }
    Ok(())
}

fn ctrl_c(app: &mut App, shared: &Shared, key: &str) -> Result<Option<LoopEnd>> {
    // Ctrl+C always leaves atr; report what it cancelled after leaving the
    // alternate screen so cancellation is never silent.
    debug_assert_eq!(super::classify_interrupt(), "quit");
    Ok(Some(quit_with_cancel(app, shared, key, ExitReason::CtrlC)))
}

fn quit_with_cancel(app: &mut App, shared: &Shared, key: &str, reason: ExitReason) -> LoopEnd {
    let was_busy = app.busy;
    let cancel_err = if was_busy {
        app.busy = false;
        shared.cancel(key, true).err().map(|e| format!("{e:#}"))
    } else {
        None
    };
    let dropped_pending = app.pending.len();
    let _ = app.pending.drain_joined();
    let had_draft = !app.input.trim().is_empty();
    let note = exit_note(
        reason,
        key,
        was_busy,
        cancel_err.as_deref(),
        dropped_pending,
        had_draft,
    );
    LoopEnd::Quit {
        code: ExitCode::SUCCESS,
        note,
    }
}

fn exit_note(
    reason: ExitReason,
    key: &str,
    was_busy: bool,
    cancel_err: Option<&str>,
    dropped_pending: usize,
    had_draft: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    if was_busy {
        match cancel_err {
            Some(err) => parts.push(format!("cancel of live turn ({key}) failed: {err}")),
            None => parts.push(format!("cancelled live turn ({key})")),
        }
    }
    if dropped_pending > 0 {
        parts.push(format!(
            "dropped {dropped_pending} queued message{}",
            if dropped_pending == 1 { "" } else { "s" }
        ));
    }
    if had_draft {
        parts.push("discarded unsent draft".to_string());
    }
    match reason {
        ExitReason::CtrlC => {
            if parts.is_empty() {
                Some("atr tui: exited (Ctrl+C)".into())
            } else {
                Some(format!("atr tui: {}; exited (Ctrl+C)", parts.join(", ")))
            }
        }
        ExitReason::CtrlD | ExitReason::QuitCmd => {
            if parts.is_empty() {
                None
            } else {
                Some(format!("atr tui: {}; exited", parts.join(", ")))
            }
        }
    }
}

fn flush_parked(
    app: &mut App,
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    pin: Option<&str>,
) -> Result<Option<LoopEnd>> {
    let Some(next) = app.pending.pop() else {
        return Ok(None);
    };
    submit_line(app, shared, key, ws, pin, &next)
}

fn submit_or_queue(
    app: &mut App,
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    pin: Option<&str>,
) -> Result<Option<LoopEnd>> {
    if let Some(cmd) = take_slash_selection(app) {
        app.history.push(&cmd);
        set_input(app, "");
        return submit_line(app, shared, key, ws, pin, &cmd);
    }
    let line = app.input.clone();
    set_input(app, "");
    app.slash_menu = None;
    let Some(body) = normalize_draft(&line) else {
        return Ok(None);
    };
    if !body.contains('\n') && slash::is_bare_slash(body) {
        return Ok(None);
    }
    if !super::is_turn_text(body) && slash::parse_slash(body).is_none() {
        return Ok(None);
    }
    app.history.push(body);
    if app.busy {
        match busy_enter_action(body) {
            BusyEnter::Host => return submit_line(app, shared, key, ws, pin, body),
            BusyEnter::Queue => {
                park_busy_line(&mut app.pending, body);
                return Ok(None);
            }
            BusyEnter::Ignore => return Ok(None),
        }
    }
    submit_line(app, shared, key, ws, pin, body)
}

fn set_input(app: &mut App, s: &str) {
    app.input = s.to_string();
    app.cursor = app.input.len();
    app.composer_scroll = 0;
}

fn sanitize_paste(raw: &str, single_line: bool) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '\n' => {
                if single_line {
                    out.push(' ');
                } else {
                    out.push('\n');
                }
            }
            '\t' => out.push_str(if single_line { " " } else { "  " }),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    if single_line {
        out.trim().to_string()
    } else {
        out
    }
}

fn handle_paste(app: &mut App, raw: &str) {
    if let Some(picker) = app.picker.as_mut() {
        let clean = sanitize_paste(raw, true);
        if !clean.is_empty() {
            picker.filter.push_str(&clean);
            apply_picker_filter(picker);
        }
        return;
    }
    let clean = sanitize_paste(raw, false);
    if !clean.is_empty() {
        insert_str(app, &clean);
        refresh_slash_menu(app);
    }
}

fn refresh_slash_menu(app: &mut App) {
    let hits = slash::filter_host_commands(&app.input);
    if hits.is_empty() {
        app.slash_menu = None;
        return;
    }
    let keep = app
        .slash_menu
        .as_ref()
        .and_then(|m| m.state.selected())
        .and_then(|i| m_name_at(app, i));
    let items: Vec<SlashRow> = hits
        .into_iter()
        .map(|c| SlashRow {
            name: c.name.to_string(),
            hint: c.hint.to_string(),
        })
        .collect();
    let sel = keep
        .and_then(|n| items.iter().position(|r| r.name == n))
        .unwrap_or(0);
    let mut state = ListState::default();
    state.select(Some(sel));
    app.slash_menu = Some(SlashMenu { items, state });
}

fn m_name_at(app: &App, i: usize) -> Option<String> {
    app.slash_menu
        .as_ref()
        .and_then(|m| m.items.get(i).map(|r| r.name.clone()))
}

fn slash_nav(app: &mut App, delta: i32) -> bool {
    let Some(menu) = app.slash_menu.as_mut() else {
        return false;
    };
    if menu.items.is_empty() {
        return false;
    }
    let i = menu.state.selected().unwrap_or(0) as i32;
    let n = menu.items.len() as i32;
    let next = (i + delta).clamp(0, n - 1) as usize;
    menu.state.select(Some(next));
    true
}

fn take_slash_selection(app: &mut App) -> Option<String> {
    let menu = app.slash_menu.take()?;
    let i = menu.state.selected().unwrap_or(0);
    menu.items.get(i).map(|r| r.name.clone())
}

fn complete_slash(app: &mut App) {
    let Some(menu) = app.slash_menu.as_ref() else {
        return;
    };
    let i = menu.state.selected().unwrap_or(0);
    let Some(name) = menu.items.get(i).map(|r| r.name.clone()) else {
        return;
    };
    let with_space = matches!(
        name.as_str(),
        "/model" | "/provider" | "/repo" | "/effort" | "/context"
    );
    set_input(app, &if with_space { format!("{name} ") } else { name });
    refresh_slash_menu(app);
}

fn handle_picker(
    app: &mut App,
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    ev: KeyEvent,
) -> Result<Option<LoopEnd>> {
    let Some(picker) = app.picker.as_mut() else {
        return Ok(None);
    };
    match ev.code {
        KeyCode::Up | KeyCode::Char('k') if picker.filter.is_empty() => {
            let i = picker.state.selected().unwrap_or(0);
            picker.state.select(Some(i.saturating_sub(1)));
        }
        KeyCode::Down | KeyCode::Char('j') if picker.filter.is_empty() => {
            let i = picker.state.selected().unwrap_or(0);
            let n = picker.items.len().saturating_sub(1);
            picker.state.select(Some((i + 1).min(n)));
        }
        KeyCode::Up => {
            let i = picker.state.selected().unwrap_or(0);
            picker.state.select(Some(i.saturating_sub(1)));
        }
        KeyCode::Down => {
            let i = picker.state.selected().unwrap_or(0);
            let n = picker.items.len().saturating_sub(1);
            picker.state.select(Some((i + 1).min(n)));
        }
        KeyCode::Enter => {
            let i = picker.state.selected().unwrap_or(0);
            if let Some(name) = picker.items.get(i).cloned() {
                let kind = picker.kind;
                app.picker = None;
                picker_apply(app, shared, key, ws, kind, &name)?;
            }
        }
        KeyCode::Backspace => {
            picker.filter.pop();
            apply_picker_filter(picker);
        }
        KeyCode::Char(c) if c.is_ascii_digit() && picker.filter.is_empty() => {
            let n = c.to_digit(10).unwrap_or(0) as usize;
            if n >= 1 && n <= picker.items.len() {
                let name = picker.items[n - 1].clone();
                let kind = picker.kind;
                app.picker = None;
                picker_apply(app, shared, key, ws, kind, &name)?;
            }
        }
        KeyCode::Char(c) => {
            picker.filter.push(c);
            apply_picker_filter(picker);
        }
        _ => {}
    }
    Ok(None)
}

fn apply_picker_filter(picker: &mut Picker) {
    picker.items = match picker.kind {
        PickerKind::Repo => slash::filter_repo_items(&picker.all, &picker.filter),
        PickerKind::Provider | PickerKind::Model | PickerKind::Effort | PickerKind::Context => {
            slash::filter_names(&picker.all, &picker.filter)
        }
    };
    if picker.items.is_empty() {
        picker.state.select(None);
    } else {
        let i = picker.state.selected().unwrap_or(0);
        picker.state.select(Some(i.min(picker.items.len() - 1)));
    }
}

fn picker_apply(
    _app: &mut App,
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    kind: PickerKind,
    name: &str,
) -> Result<()> {
    // Overlay pick: strip already shows the new provider/model/repo.
    // Do not push You/System confirmations into the transcript.
    let _step = match kind {
        PickerKind::Provider => super::apply_provider_pick(shared, key, ws, name)?,
        PickerKind::Model => super::apply_model_pick(shared, key, ws, name)?,
        PickerKind::Effort => {
            super::apply_knob_pick(shared, key, super::knobs::Knob::Effort, name)?
        }
        PickerKind::Context => {
            super::apply_knob_pick(shared, key, super::knobs::Knob::Context, name)?
        }
        PickerKind::Repo => super::apply_repo_pick(shared, key, ws, name)?,
    };
    Ok(())
}

fn submit_line(
    app: &mut App,
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    pin: Option<&str>,
    line: &str,
) -> Result<Option<LoopEnd>> {
    let quiet = slash::quiet_transcript(line);
    if !quiet {
        app.push(Role::You, line.to_string());
    }
    let step = step_line(shared, key, ws, pin, line)?;
    apply_step(app, shared, key, ws, pin, quiet, step)
}

fn apply_step(
    app: &mut App,
    shared: &Shared,
    key: &str,
    ws: &mut Workspace,
    pin: Option<&str>,
    quiet: bool,
    step: Step,
) -> Result<Option<LoopEnd>> {
    match step {
        Step::Quit => Ok(Some(quit_with_cancel(
            app,
            shared,
            key,
            ExitReason::QuitCmd,
        ))),
        Step::Note(msg) => {
            if !quiet {
                app.push(Role::System, msg);
            }
            Ok(None)
        }
        Step::OpenProviderPicker => {
            let list = slash::list_providers(shared, key);
            if list.is_empty() {
                if !quiet {
                    app.push(Role::System, slash::provider_pick_usage(&list));
                }
                return Ok(None);
            }
            let sel = list.iter().position(|p| p.current).unwrap_or(0);
            let mut state = ListState::default();
            state.select(Some(sel));
            let items: Vec<String> = list.iter().map(|p| p.name.clone()).collect();
            app.picker = Some(Picker {
                title: "Provider  (Enter / type to find · Esc)".into(),
                items: items.clone(),
                all: items,
                filter: String::new(),
                state,
                kind: PickerKind::Provider,
            });
            Ok(None)
        }
        Step::OpenModelPicker => {
            // Fast sources + warm cache only. Never spawn a models CLI
            // here — every kind (claude / cursor / codex / grok / opencode)
            // must paint the overlay on the next frame.
            proxy::begin_session_models_refresh(shared, key, ws);
            let list = proxy::collect_models(shared, key, ws, proxy::CliFetch::Cached);
            let (kind, _, pname) = proxy::current_kind_cli(shared, key)
                .unwrap_or_else(|| ("?".into(), Default::default(), "none".into()));
            if list.is_empty() && proxy::models_argv(&kind).is_none() {
                if !quiet {
                    app.push(Role::System, slash::model_empty_hint(&pname, &kind));
                }
                return Ok(None);
            }
            let sel = list.iter().position(|m| m.current).unwrap_or(0);
            let mut state = ListState::default();
            state.select(Some(sel));
            let items: Vec<String> = list.iter().map(|m| m.name.clone()).collect();
            app.picker = Some(Picker {
                title: "Model  (Enter / type to find · Esc)".into(),
                items: items.clone(),
                all: items,
                filter: String::new(),
                state,
                kind: PickerKind::Model,
            });
            Ok(None)
        }
        Step::OpenEffortPicker => {
            let (kind, _) = super::proxy::current_kind_cli(shared, key)
                .map(|(k, _, n)| (k, n))
                .unwrap_or_else(|| ("?".into(), "none".into()));
            if super::knobs::values(super::knobs::Knob::Effort, &kind).is_none() {
                if !quiet {
                    app.push(
                        Role::System,
                        super::knobs::unsupported_note(super::knobs::Knob::Effort, &kind),
                    );
                }
                return Ok(None);
            }
            open_knob_picker(app, super::knobs::Knob::Effort, &kind);
            Ok(None)
        }
        Step::OpenContextPicker => {
            let (kind, _) = super::proxy::current_kind_cli(shared, key)
                .map(|(k, _, n)| (k, n))
                .unwrap_or_else(|| ("?".into(), "none".into()));
            if super::knobs::values(super::knobs::Knob::Context, &kind).is_none() {
                if !quiet {
                    app.push(
                        Role::System,
                        super::knobs::unsupported_note(super::knobs::Knob::Context, &kind),
                    );
                }
                return Ok(None);
            }
            open_knob_picker(app, super::knobs::Knob::Context, &kind);
            Ok(None)
        }
        Step::OpenRepoPicker => {
            let list = super::repo_choices(&shared.config, &shared.db, ws);
            if list.is_empty() {
                if !quiet {
                    app.push(Role::System, super::slash::repo_pick_usage(&list));
                }
                return Ok(None);
            }
            let sel = list.iter().position(|p| p.current).unwrap_or(0);
            let mut state = ListState::default();
            state.select(Some(sel));
            let items: Vec<String> = list.iter().map(|p| p.token.clone()).collect();
            app.picker = Some(Picker {
                title: "Repo  (Enter / type to find · Esc)".into(),
                items: items.clone(),
                all: items,
                filter: String::new(),
                state,
                kind: PickerKind::Repo,
            });
            Ok(None)
        }
        Step::NativeCli => {
            if app.busy {
                let _ = shared.cancel(key, true);
                app.busy = false;
            }
            Ok(Some(LoopEnd::Native))
        }
        Step::Turn(text) => {
            app.turn_prev_run_id = shared
                .db
                .list_runs(Some(key))
                .ok()
                .and_then(|r| r.last().map(|x| x.id));
            enqueue_turn(shared, key, ws, &text, pin)?;
            app.busy = true;
            Ok(None)
        }
    }
}

fn open_knob_picker(app: &mut App, knob: super::knobs::Knob, kind: &str) {
    let items = super::knobs::picker_items(knob, kind);
    let mut state = ListState::default();
    state.select(Some(0));
    let title = match knob {
        super::knobs::Knob::Effort => "Effort  (Enter / type to find · Esc)",
        super::knobs::Knob::Context => "Context  (Enter / type to find · Esc)",
    };
    app.picker = Some(Picker {
        title: title.into(),
        items: items.clone(),
        all: items,
        filter: String::new(),
        state,
        kind: match knob {
            super::knobs::Knob::Effort => PickerKind::Effort,
            super::knobs::Knob::Context => PickerKind::Context,
        },
    });
}

fn sync_model_picker(app: &mut App, shared: &Shared, key: &str, ws: &Workspace) {
    let Some(picker) = app.picker.as_mut() else {
        return;
    };
    if !matches!(picker.kind, PickerKind::Model) {
        return;
    }
    let list = proxy::collect_models(shared, key, ws, proxy::CliFetch::Cached);
    let names: Vec<String> = list.iter().map(|m| m.name.clone()).collect();
    if names == picker.all {
        return;
    }
    let keep = picker
        .state
        .selected()
        .and_then(|i| picker.items.get(i).cloned());
    picker.all = names;
    apply_picker_filter(picker);
    if let Some(n) = keep {
        if let Some(i) = picker.items.iter().position(|x| *x == n) {
            picker.state.select(Some(i));
        }
    } else if let Some(i) = list.iter().position(|m| m.current) {
        let name = list[i].name.clone();
        if let Some(j) = picker.items.iter().position(|x| *x == name) {
            picker.state.select(Some(j));
        }
    }
}

fn insert_char(app: &mut App, c: char) {
    app.input.insert(app.cursor, c);
    app.cursor += c.len_utf8();
}

fn insert_str(app: &mut App, s: &str) {
    app.input.insert_str(app.cursor, s);
    app.cursor += s.len();
}

fn delete_prev(app: &mut App) {
    if app.cursor == 0 {
        return;
    }
    let prev = app.input[..app.cursor]
        .chars()
        .next_back()
        .map(|c| c.len_utf8())
        .unwrap_or(1);
    let start = app.cursor - prev;
    app.input.replace_range(start..app.cursor, "");
    app.cursor = start;
}

fn delete_next(app: &mut App) {
    if app.cursor >= app.input.len() {
        return;
    }
    let next = app.input[app.cursor..]
        .chars()
        .next()
        .map(|c| c.len_utf8())
        .unwrap_or(1);
    let end = app.cursor + next;
    app.input.replace_range(app.cursor..end, "");
}

fn move_left(app: &mut App) {
    if app.cursor == 0 {
        return;
    }
    let prev = app.input[..app.cursor]
        .chars()
        .next_back()
        .map(|c| c.len_utf8())
        .unwrap_or(1);
    app.cursor -= prev;
}

fn move_right(app: &mut App) {
    if app.cursor >= app.input.len() {
        return;
    }
    let next = app.input[app.cursor..]
        .chars()
        .next()
        .map(|c| c.len_utf8())
        .unwrap_or(1);
    app.cursor += next;
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn move_line_start(app: &mut App) {
    let cur = clamp_char_boundary(&app.input, app.cursor);
    app.cursor = app.input[..cur].rfind('\n').map_or(0, |i| i + 1);
}

fn move_line_end(app: &mut App) {
    let cur = clamp_char_boundary(&app.input, app.cursor);
    app.cursor = app.input[cur..]
        .find('\n')
        .map_or(app.input.len(), |rel| cur + rel);
}

/// Move cursor up (`delta < 0`) or down (`delta > 0`) one logical line within
/// multiline input. Returns `false` when already on the first/last line so
/// callers can fall through to input history.
fn move_cursor_line(app: &mut App, delta: i32) -> bool {
    if !app.input.contains('\n') {
        return false;
    }
    let cur = clamp_char_boundary(&app.input, app.cursor);
    let line_start = app.input[..cur].rfind('\n').map_or(0, |i| i + 1);
    let col_chars = app.input[line_start..cur].chars().count();
    if delta < 0 {
        if line_start == 0 {
            return false;
        }
        let prev_end = line_start - 1;
        let prev_start = app.input[..prev_end].rfind('\n').map_or(0, |i| i + 1);
        app.cursor = byte_offset_for_col(&app.input[prev_start..prev_end], prev_start, col_chars);
        true
    } else {
        let Some(rel_nl) = app.input[cur..].find('\n') else {
            return false;
        };
        let next_start = cur + rel_nl + 1;
        let next_end = app.input[next_start..]
            .find('\n')
            .map_or(app.input.len(), |r| next_start + r);
        app.cursor = byte_offset_for_col(&app.input[next_start..next_end], next_start, col_chars);
        true
    }
}

fn byte_offset_for_col(line: &str, line_start: usize, col_chars: usize) -> usize {
    match line.char_indices().nth(col_chars) {
        Some((rel, _)) => line_start + rel,
        None => line_start + line.len(),
    }
}

struct ComposerRow {
    text: String,
    first_visual: bool,
}

struct ComposerLayout {
    rows: Vec<ComposerRow>,
    cursor_row: usize,
    cursor_col: u16,
    view_top: usize,
    visible_rows: u16,
}

/// Maximum composer text rows that fit while leaving title (1), transcript
/// minimum (3), divider (1), composer hint (1), and status strip (2) intact.
fn composer_max_text_rows(area_height: u16) -> u16 {
    area_height
        .saturating_sub(8)
        .clamp(1, MAX_COMPOSER_TEXT_ROWS)
}

fn layout_composer(
    input: &str,
    cursor: usize,
    total_width: u16,
    max_text_rows: u16,
    prev_scroll: usize,
) -> ComposerLayout {
    let cursor = clamp_char_boundary(input, cursor);
    let text_width = total_width.saturating_sub(2).max(1) as usize;
    let mut rows: Vec<ComposerRow> = Vec::new();
    let mut cursor_row = 0usize;
    let mut cursor_col = 0u16;
    let mut cursor_found = false;

    let mut line_start = 0usize;
    for seg in input.split('\n') {
        if seg.is_empty() {
            let row_idx = rows.len();
            rows.push(ComposerRow {
                text: String::new(),
                first_visual: row_idx == 0,
            });
            if cursor == line_start {
                cursor_row = row_idx;
                cursor_col = 0;
                cursor_found = true;
            }
        } else {
            let mut cur = String::new();
            let mut col = 0usize;
            for (rel_idx, ch) in seg.char_indices() {
                let byte_pos = line_start + rel_idx;
                if col == text_width {
                    let first = rows.is_empty();
                    rows.push(ComposerRow {
                        text: std::mem::take(&mut cur),
                        first_visual: first,
                    });
                    col = 0;
                }
                if byte_pos == cursor {
                    cursor_row = rows.len();
                    cursor_col = col.min(u16::MAX as usize) as u16;
                    cursor_found = true;
                }
                cur.push(ch);
                col += 1;
            }
            let line_end = line_start + seg.len();
            if cursor == line_end {
                cursor_row = rows.len();
                cursor_col = col.min(text_width.saturating_sub(1)).min(u16::MAX as usize) as u16;
                cursor_found = true;
            }
            let first = rows.is_empty();
            rows.push(ComposerRow {
                text: cur,
                first_visual: first,
            });
        }
        line_start = line_start.saturating_add(seg.len()).saturating_add(1);
    }

    if rows.is_empty() {
        rows.push(ComposerRow {
            text: String::new(),
            first_visual: true,
        });
    }
    if !cursor_found {
        cursor_row = rows.len().saturating_sub(1);
        cursor_col = rows[cursor_row].text.chars().count().min(u16::MAX as usize) as u16;
    }

    let cap = max_text_rows.max(1);
    let visible_rows = (rows.len().min(u16::MAX as usize) as u16).clamp(1, cap);
    let vis = visible_rows as usize;
    let max_top = rows.len().saturating_sub(vis);
    let mut view_top = prev_scroll.min(max_top);
    if cursor_row < view_top {
        view_top = cursor_row;
    } else if cursor_row >= view_top + vis {
        view_top = cursor_row + 1 - vis;
    }
    view_top = view_top.min(max_top);

    ComposerLayout {
        rows,
        cursor_row,
        cursor_col,
        view_top,
        visible_rows,
    }
}

fn draw(f: &mut Frame, app: &mut App, config: &ConfigHandle, key: &str, chrome: &ChromeSnapshot) {
    let area = f.area();
    let pal = current_palette(config);
    if pal.canvas != Style::default() {
        f.render_widget(Block::default().style(pal.canvas), area);
    }
    let max_text_rows = composer_max_text_rows(area.height);
    let composer = layout_composer(
        &app.input,
        app.cursor,
        area.width,
        max_text_rows,
        app.composer_scroll,
    );
    app.composer_scroll = composer.view_top;
    let composer_height = 1u16.saturating_add(composer.visible_rows);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(composer_height),
            Constraint::Length(2),
        ])
        .split(area);

    let title = super::session_title(key);
    f.render_widget(Paragraph::new(title).style(pal.title), chunks[0]);

    let width = chunks[1].width.max(1);
    let height = chunks[1].height.max(1);
    let tz = config.read().display_timezone.clone();
    let body = transcript_lines(app, width, &tz, &pal);
    let scroll = scroll_pair_for_len(app, height, body.len());
    // Lines are already wrapped to `width`; wrap stays on as a safety net.
    let para = Paragraph::new(body)
        .style(pal.canvas)
        .wrap(Wrap { trim: false })
        .scroll(scroll);
    f.render_widget(para, chunks[1]);

    f.render_widget(
        Paragraph::new(divider_line(app, width, &pal)).style(pal.canvas),
        chunks[2],
    );

    let hint = composer_hint_line(app, &composer, chunks[3].width);
    let mut input_lines = Vec::with_capacity(1 + composer.visible_rows as usize);
    input_lines.push(Line::from(Span::styled(hint, pal.composer_hint)));
    let end_row = (composer.view_top + composer.visible_rows as usize).min(composer.rows.len());
    for row in &composer.rows[composer.view_top..end_row] {
        let prefix = if row.first_visual { "› " } else { "  " };
        input_lines.push(Line::from(vec![
            Span::styled(prefix.to_string(), pal.composer_prompt),
            Span::raw(row.text.clone()),
        ]));
    }
    let input = Paragraph::new(input_lines).style(pal.composer_well);
    f.render_widget(input, chunks[3]);

    let workspace = truncate_middle_end(&chrome.workspace, chunks[4].width.max(1) as usize);
    let strip = vec![
        Line::from(Span::styled(chrome.status.clone(), pal.strip_primary)),
        Line::from(Span::styled(workspace, pal.strip_secondary)),
    ];
    f.render_widget(Paragraph::new(strip).style(pal.canvas), chunks[4]);

    if let Some(menu) = &app.slash_menu {
        draw_slash_menu(f, chunks[1], chunks[3], menu, &pal);
    }

    if let Some(picker) = &app.picker {
        let pop = centered(chunks[1], picker.items.len() as u16 + 2);
        f.render_widget(Clear, pop);
        let items: Vec<ListItem> = picker
            .items
            .iter()
            .enumerate()
            .map(|(i, n)| ListItem::new(format!(" {:>2}  {n}", i + 1)))
            .collect();
        let title = slash::picker_filter_title(&picker.title, &picker.filter);
        let list = List::new(items)
            .style(pal.canvas)
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .style(pal.canvas)
                    .border_style(pal.overlay_border),
            )
            .highlight_style(pal.overlay_highlight);
        let mut state = picker.state;
        f.render_stateful_widget(list, pop, &mut state);
    }

    let cur_x = (chunks[3].x + 2 + composer.cursor_col).min(chunks[3].right().saturating_sub(1));
    let cur_y = (chunks[3].y + 1 + (composer.cursor_row - composer.view_top) as u16)
        .min(chunks[3].bottom().saturating_sub(1));
    f.set_cursor_position((cur_x, cur_y));
}

fn truncate_end(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    if max == 1 {
        return "…".into();
    }
    format!("{}…", s.chars().take(max - 1).collect::<String>())
}

fn composer_hint_line(app: &App, composer: &ComposerLayout, width: u16) -> String {
    truncate_end(&composer_hint(app, composer), width as usize)
}

fn composer_hint(app: &App, composer: &ComposerLayout) -> String {
    if app.picker.is_some() {
        return "↵ pick  type to find  Esc".into();
    }
    if app.slash_menu.is_some() {
        return "↵ apply  Tab complete  ↑↓  Esc".into();
    }
    let pos = if composer.rows.len() > 1 {
        format!("Ln {}/{}  ", composer.cursor_row + 1, composer.rows.len())
    } else {
        String::new()
    };
    if app.busy {
        return if app.pending.is_empty() {
            format!("{pos}↵ queue  Esc interrupt  ^C cancel & quit  PgUp scroll")
        } else {
            format!(
                "{pos}↵ queue · {} waiting  Esc send now  ^C cancel & quit",
                app.pending.len()
            )
        };
    }
    if !app.follow {
        return format!("{pos}↑ scrolled  PgUp/PgDn  PgDn latest  / commands");
    }
    format!("{pos}↵ send  ^J/Shift+↵ newline  ↑↓ history  / commands  ^C quit")
}

fn draw_slash_menu(f: &mut Frame, body: Rect, input: Rect, menu: &SlashMenu, pal: &Palette) {
    if body.height == 0 || input.width == 0 {
        return;
    }
    let h = (menu.items.len() as u16 + 2)
        .min(body.height.saturating_sub(1).max(1))
        .max(3.min(body.height));
    let y = input.y.saturating_sub(h);
    let pop = Rect {
        x: input.x,
        y: y.max(body.y),
        width: input.width,
        height: h,
    };
    f.render_widget(Clear, pop);
    let items: Vec<ListItem> = menu
        .items
        .iter()
        .map(|r| ListItem::new(format!("  {:<10}  {}", r.name, r.hint)))
        .collect();
    let list = List::new(items)
        .style(pal.canvas)
        .block(
            Block::default()
                .title(" commands ")
                .borders(Borders::ALL)
                .style(pal.canvas)
                .border_style(pal.overlay_border),
        )
        .highlight_style(pal.overlay_highlight);
    let mut state = menu.state;
    f.render_stateful_widget(list, pop, &mut state);
}

fn transcript_lines(app: &App, width: u16, tz: &DisplayTz, pal: &Palette) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut prev: Option<Role> = None;
    for m in &app.messages {
        if m.text.is_empty() {
            continue;
        }
        match m.role {
            Role::You => {
                if prev.is_some() {
                    lines.push(Line::from(""));
                }
                lines.extend(user_turn_lines(&m.text, width, &tz.format_ampm(m.at), pal));
            }
            Role::Assistant => {
                lines.extend(assistant_lines(&m.text, width, pal));
            }
            Role::System => {
                if prev.is_some() {
                    lines.push(Line::from(""));
                }
                lines.extend(styled_wrap(&m.text, width, pal.system));
            }
            Role::Error => {
                if prev.is_some() {
                    lines.push(Line::from(""));
                }
                lines.extend(styled_wrap(&m.text, width, pal.error));
            }
        }
        prev = Some(m.role);
    }
    lines
}

fn user_turn_lines(text: &str, width: u16, clock: &str, pal: &Palette) -> Vec<Line<'static>> {
    let width = width.max(1) as usize;
    let mut rows = text.split('\n');
    let first = rows.next().unwrap_or("");
    let (head, rest) = split_user_head(first, width, clock);
    let mut out = vec![user_first_line(&head, width, clock, pal)];
    if !rest.is_empty() {
        out.extend(wrap_prefixed("  ", &rest, width));
    }
    for row in rows {
        out.extend(wrap_prefixed("  ", row, width));
    }
    out
}

fn wrap_prefixed(prefix: &str, text: &str, width: usize) -> Vec<Line<'static>> {
    let w = width.max(1);
    let indent = prefix.chars().count();
    let inner = w.saturating_sub(indent).max(1);
    wrap_cols(text, inner)
        .into_iter()
        .map(|piece| Line::from(format!("{prefix}{piece}")))
        .collect()
}

fn split_user_head(first: &str, width: usize, clock: &str) -> (String, String) {
    let prefix_w: usize = 2;
    let clock_w = clock.chars().count();
    let budget = width.saturating_sub(prefix_w.saturating_add(clock_w).saturating_add(1));
    if budget == 0 || first.chars().count() <= budget {
        return (first.to_string(), String::new());
    }
    let head: String = first.chars().take(budget).collect();
    let rest: String = first.chars().skip(budget).collect();
    (head, rest)
}

fn user_first_line(text: &str, width: usize, clock: &str, pal: &Palette) -> Line<'static> {
    let dim = pal.user_dim;
    let bar = pal.user_bar;
    if width < 8 {
        return Line::from(vec![
            Span::styled("> ".to_string(), dim),
            Span::raw(text.to_string()),
        ])
        .style(bar);
    }
    let clock_w = clock.chars().count();
    let used = 2 + text.chars().count();
    let pad = width.saturating_sub(used.saturating_add(clock_w));
    Line::from(vec![
        Span::styled("> ".to_string(), dim),
        Span::raw(text.to_string()),
        Span::raw(" ".repeat(pad)),
        Span::styled(clock.to_string(), dim),
    ])
    .style(bar)
}

#[cfg(test)]
fn line_plain(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

fn styled_wrap(text: &str, width: u16, style: Style) -> Vec<Line<'static>> {
    let w = width.max(1) as usize;
    let mut out = Vec::new();
    for row in text.split('\n') {
        for piece in wrap_cols(row, w) {
            out.push(Line::from(Span::styled(piece, style)));
        }
    }
    out
}

fn assistant_lines(text: &str, width: u16, pal: &Palette) -> Vec<Line<'static>> {
    let w = width.max(1) as usize;
    let mut out = Vec::new();
    for row in text.split('\n') {
        let style = md_row_style(row, pal);
        for (i, piece) in wrap_cols(row, w).into_iter().enumerate() {
            let st = if i == 0 { style } else { Style::default() };
            out.push(Line::from(Span::styled(piece, st)));
        }
    }
    out
}

fn md_row_style(row: &str, pal: &Palette) -> Style {
    let t = row.trim_start();
    if t.starts_with("### ") {
        pal.md_h3
    } else if t.starts_with("## ") || t.starts_with("# ") {
        pal.md_h1
    } else if t.starts_with("- ") || t.starts_with("* ") {
        pal.md_bullet
    } else {
        Style::default()
    }
}

fn wrap_cols(s: &str, width: usize) -> Vec<String> {
    let w = width.max(1);
    if s.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut n = 0;
    for ch in s.chars() {
        if n == w {
            out.push(std::mem::take(&mut cur));
            n = 0;
        }
        cur.push(ch);
        n += 1;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn divider_line(app: &App, width: u16, pal: &Palette) -> Line<'static> {
    let dim = pal.divider;
    let w = width.max(1) as usize;
    if app.follow {
        return Line::from(Span::styled("─".repeat(w), dim));
    }
    let tag = " ↑ scrolled · PgDn latest ";
    let tag_w = tag.chars().count();
    if w <= tag_w {
        return Line::from(Span::styled(tag.chars().take(w).collect::<String>(), dim));
    }
    let left = (w.saturating_sub(tag_w)) / 2;
    let right = w.saturating_sub(left + tag_w);
    Line::from(vec![
        Span::styled("─".repeat(left), dim),
        Span::styled(tag.to_string(), pal.divider_scrolled),
        Span::styled("─".repeat(right), dim),
    ])
}

fn term_rows() -> u16 {
    crossterm::terminal::size().map(|(_, h)| h).unwrap_or(24)
}

fn page_rows(term_h: u16) -> u16 {
    // title + divider + composer + strip ≈ 6 rows
    term_h.saturating_sub(7).max(3)
}

fn apply_page_up(app: &mut App, page: u16) {
    app.follow = false;
    app.scroll = app.scroll.saturating_add(page);
}

fn apply_page_down(app: &mut App, page: u16) {
    if app.scroll <= page {
        app.scroll = 0;
        app.follow = true;
    } else {
        app.scroll = app.scroll.saturating_sub(page);
    }
}

fn scroll_pair_for_len(app: &App, height: u16, n: usize) -> (u16, u16) {
    let max = u16::try_from(n.saturating_sub(height as usize)).unwrap_or(u16::MAX);
    if app.follow {
        (max, 0)
    } else {
        (max.saturating_sub(app.scroll.min(max)), 0)
    }
}

#[cfg(test)]
fn scroll_pair(app: &App, height: u16, width: u16, tz: &DisplayTz) -> (u16, u16) {
    scroll_pair_for_len(app, height, wrapped_count(app, width, tz))
}

#[cfg(test)]
fn wrapped_count(app: &App, width: u16, tz: &DisplayTz) -> usize {
    transcript_lines(app, width, tz, &Palette::for_theme(TuiTheme::Dark)).len()
}

fn centered(area: Rect, height: u16) -> Rect {
    let h = height
        .min(area.height.saturating_sub(1).max(1))
        .max(3.min(area.height));
    let w = area.width.saturating_sub(4).clamp(area.width.min(20), 48);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_app() -> App {
        App {
            messages: Vec::new(),
            input: String::new(),
            cursor: 0,
            composer_scroll: 0,
            scroll: 0,
            follow: true,
            busy: false,
            interrupted: false,
            turn_prev_run_id: None,
            pending: PendingTurns::default(),
            picker: None,
            slash_menu: None,
            history: InputHistory::default(),
        }
    }

    #[test]
    fn transcript_has_no_you_or_atr_chips() {
        let mut app = test_app();
        app.messages.push(Msg {
            role: Role::You,
            text: "what about Helium?".into(),
            at: crate::clock::utc(2026, 10, 28, 11, 4, 0),
        });
        app.push(Role::Assistant, "Brave: no.");
        let tz = DisplayTz::parse("UTC").unwrap();
        let pal = Palette::for_theme(TuiTheme::Dark);
        let lines = transcript_lines(&app, 48, &tz, &pal);
        let texts: Vec<String> = lines.iter().map(line_plain).collect();
        let joined = texts.join("\n");
        assert!(
            texts
                .iter()
                .any(|t| t.contains("> what about Helium?") && t.contains("11:04 AM")),
            "user row must be `>` + local clock: {joined:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Brave: no."),
            "assistant text starts with no role chip: {joined:?}"
        );
        for chip in ["You", "you", "atr", "Grok", "err"] {
            assert!(
                !texts.iter().any(|t| t.trim() == chip),
                "role chip {chip:?} leaked into {joined:?}"
            );
        }
    }

    #[test]
    fn wrap_cols_splits_long_row() {
        let pieces = wrap_cols(&"x".repeat(200), 40);
        assert_eq!(pieces.len(), 5);
        assert!(pieces.iter().all(|p| p.chars().count() <= 40));
    }

    #[test]
    fn huge_assistant_wrap_count_matches_display_rows() {
        let mut app = test_app();
        app.push(Role::Assistant, "word ".repeat(400));
        let tz = DisplayTz::parse("UTC").unwrap();
        let width = 40;
        let n = wrapped_count(&app, width, &tz);
        assert!(
            n >= 50,
            "long assistant blob must wrap into many rows, got {n}"
        );
        assert_eq!(
            n,
            transcript_lines(&app, width, &tz, &Palette::for_theme(TuiTheme::Dark)).len()
        );
    }

    #[test]
    fn page_up_moves_by_viewport_not_three_lines() {
        let mut app = test_app();
        app.push(Role::Assistant, "line\n".repeat(200));
        let page = page_rows(24);
        assert!(page >= 10, "page size {page} should be viewport-sized");
        apply_page_up(&mut app, page);
        assert!(!app.follow);
        assert_eq!(app.scroll, page);
        apply_page_up(&mut app, page);
        assert_eq!(app.scroll, page * 2);
        let (y, _) = scroll_pair(&app, 17, 40, &DisplayTz::parse("UTC").unwrap());
        assert!(y < 200, "scrolled-up pair must leave the bottom: {y}");
        apply_page_down(&mut app, page);
        apply_page_down(&mut app, page);
        assert!(app.follow);
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn follow_scroll_pair_pins_bottom() {
        let mut app = test_app();
        app.push(Role::Assistant, "line\n".repeat(80));
        let tz = DisplayTz::parse("UTC").unwrap();
        let n = wrapped_count(&app, 40, &tz);
        let (y, _) = scroll_pair(&app, 10, 40, &tz);
        assert_eq!(y, n.saturating_sub(10) as u16);
        app.follow = false;
        app.scroll = 12;
        let (y2, _) = scroll_pair(&app, 10, 40, &tz);
        assert_eq!(y2, (n.saturating_sub(10) as u16).saturating_sub(12));
    }

    #[test]
    fn divider_marks_scrolled() {
        let mut app = test_app();
        let pal = Palette::for_theme(TuiTheme::Dark);
        let follow = line_plain(&divider_line(&app, 40, &pal));
        assert!(!follow.contains("scrolled"));
        app.follow = false;
        let up = line_plain(&divider_line(&app, 40, &pal));
        assert!(up.contains("scrolled"), "{up}");
    }

    #[test]
    fn bracketed_paste_preserves_multiline_and_normalizes_line_endings() {
        let mut app = test_app();
        handle_paste(&mut app, "line 1\r\nline\t2\rline 3\u{0007}");
        assert_eq!(app.input, "line 1\nline  2\nline 3");
        assert_eq!(app.cursor, app.input.len());
        // Paste into middle of buffer preserves surrounding text.
        app.cursor = 6;
        handle_paste(&mut app, " (a)\n(b)");
        assert_eq!(app.input, "line 1 (a)\n(b)\nline  2\nline 3");
    }

    #[test]
    fn bracketed_paste_flattens_into_picker_filter() {
        let mut app = test_app();
        let mut state = ListState::default();
        state.select(Some(0));
        app.picker = Some(Picker {
            title: "Model".into(),
            items: vec!["claude-sonnet".into(), "grok-4".into()],
            all: vec!["claude-sonnet".into(), "grok-4".into()],
            filter: String::new(),
            state,
            kind: PickerKind::Model,
        });
        handle_paste(&mut app, "grok\r\n");
        let p = app.picker.as_ref().unwrap();
        assert_eq!(p.filter, "grok");
        assert_eq!(p.items, vec!["grok-4"]);
    }

    #[test]
    fn multiline_cursor_navigation_stays_in_box_until_edge() {
        let mut app = test_app();
        set_input(&mut app, "first\nsecond line\nthird");
        // Cursor starts at end of "third" (col 5).
        move_line_start(&mut app);
        assert_eq!(&app.input[app.cursor..], "third");
        move_line_end(&mut app);
        assert_eq!(app.cursor, app.input.len());
        assert!(!move_cursor_line(&mut app, 1), "already on last line");
        assert!(move_cursor_line(&mut app, -1));
        assert_eq!(&app.input[app.cursor..app.cursor + 1], "d");
        assert!(move_cursor_line(&mut app, -1));
        assert_eq!(&app.input[..app.cursor], "first");
        assert!(!move_cursor_line(&mut app, -1), "already on first line");
        assert!(move_cursor_line(&mut app, 1));
        assert_eq!(&app.input[app.cursor..app.cursor + 1], "d");
    }

    #[test]
    fn composer_grows_with_content_and_caps_with_scroll() {
        let empty = layout_composer("", 0, 40, MAX_COMPOSER_TEXT_ROWS, 0);
        assert_eq!(empty.visible_rows, 1);
        assert_eq!((empty.cursor_row, empty.cursor_col), (0, 0));

        let three = layout_composer("a\nb\nc", 5, 40, MAX_COMPOSER_TEXT_ROWS, 0);
        assert_eq!(three.visible_rows, 3);
        assert_eq!((three.cursor_row, three.cursor_col), (2, 1));
        assert!(three.rows[0].first_visual);
        assert!(!three.rows[1].first_visual);

        // Exact-width line followed by another line must not insert an extra empty row.
        let exact = layout_composer("abcdefghij\nnext", 10, 12, MAX_COMPOSER_TEXT_ROWS, 0);
        assert_eq!(exact.rows.len(), 2);
        assert_eq!(exact.rows[0].text, "abcdefghij");
        assert_eq!(exact.rows[1].text, "next");
        assert_eq!(exact.cursor_row, 0);
        assert_eq!(exact.cursor_col, 9);

        // Long wrapped single line grows too (width 12 -> text width 10).
        let wrapped = layout_composer("abcdefghijk", 11, 12, MAX_COMPOSER_TEXT_ROWS, 0);
        assert_eq!(wrapped.rows.len(), 2);
        assert_eq!(wrapped.visible_rows, 2);
        assert_eq!((wrapped.cursor_row, wrapped.cursor_col), (1, 1));

        // Hint leads with ^J and truncates cleanly to narrow terminal widths.
        let app = test_app();
        let full_hint = composer_hint(&app, &empty);
        assert!(full_hint.contains("^J/Shift+↵ newline"), "{full_hint}");
        let narrow = composer_hint_line(&app, &empty, 20);
        assert!(narrow.chars().count() <= 20, "{narrow:?}");
        assert!(narrow.ends_with('…'), "{narrow:?}");

        // 12 lines cap at MAX_COMPOSER_TEXT_ROWS and scroll to keep cursor visible.
        let tall_text = (1..=12)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tall = layout_composer(&tall_text, tall_text.len(), 40, MAX_COMPOSER_TEXT_ROWS, 0);
        assert_eq!(tall.rows.len(), 12);
        assert_eq!(tall.visible_rows, MAX_COMPOSER_TEXT_ROWS);
        assert_eq!(tall.cursor_row, 11);
        assert_eq!(tall.view_top, 12 - MAX_COMPOSER_TEXT_ROWS as usize);

        // Tiny terminal caps text rows so transcript still has room.
        assert_eq!(composer_max_text_rows(10), 2);
        assert_eq!(composer_max_text_rows(8), 1);
        assert_eq!(composer_max_text_rows(40), MAX_COMPOSER_TEXT_ROWS);
    }

    #[test]
    fn ctrl_c_exit_note_reports_what_was_cancelled() {
        let idle = exit_note(ExitReason::CtrlC, "cli-default", false, None, 0, false).unwrap();
        assert!(idle.contains("Ctrl+C"), "{idle}");

        let busy = exit_note(ExitReason::CtrlC, "cli-default", true, None, 2, true).unwrap();
        assert!(busy.contains("cancelled live turn (cli-default)"), "{busy}");
        assert!(busy.contains("dropped 2 queued messages"), "{busy}");
        assert!(busy.contains("discarded unsent draft"), "{busy}");

        let err = exit_note(
            ExitReason::CtrlC,
            "cli-work",
            true,
            Some("db locked"),
            0,
            false,
        )
        .unwrap();
        assert!(
            err.contains("cancel of live turn (cli-work) failed: db locked"),
            "{err}"
        );

        assert_eq!(
            exit_note(ExitReason::QuitCmd, "cli-default", false, None, 0, false),
            None
        );
        let quit_draft =
            exit_note(ExitReason::QuitCmd, "cli-default", false, None, 0, true).unwrap();
        assert!(
            quit_draft.contains("discarded unsent draft"),
            "{quit_draft}"
        );
        let ctrld_draft =
            exit_note(ExitReason::CtrlD, "cli-default", false, None, 0, true).unwrap();
        assert!(
            ctrld_draft.contains("discarded unsent draft"),
            "{ctrld_draft}"
        );
        let quit_busy =
            exit_note(ExitReason::QuitCmd, "cli-default", true, None, 0, false).unwrap();
        assert!(
            quit_busy.contains("cancelled live turn (cli-default)"),
            "{quit_busy}"
        );
    }

    #[test]
    fn no_color_and_theme_resolution_work() {
        // Non-empty NO_COLOR forces plain regardless of config or ATR_TUI_THEME.
        assert_eq!(
            resolve_theme(TuiTheme::Dark, Some("1"), Some("light")),
            (TuiTheme::Plain, None)
        );
        assert_eq!(
            resolve_theme(TuiTheme::Light, Some("true"), None),
            (TuiTheme::Plain, None)
        );
        // Empty NO_COLOR does not disable color (per no-color.org).
        assert_eq!(
            resolve_theme(TuiTheme::Light, Some(""), None),
            (TuiTheme::Light, None)
        );
        // ATR_TUI_THEME overrides config when NO_COLOR is unset.
        assert_eq!(
            resolve_theme(TuiTheme::Dark, None, Some("light")),
            (TuiTheme::Light, None)
        );
        let (fallback, warn) = resolve_theme(TuiTheme::Light, None, Some("invalid"));
        assert_eq!(fallback, TuiTheme::Light);
        assert!(
            warn.as_deref()
                .is_some_and(|w| w.contains("ATR_TUI_THEME") && w.contains("invalid")),
            "{warn:?}"
        );

        // Light theme fills a light canvas background so black text stays legible
        // even on a dark terminal.
        let light = Palette::for_theme(TuiTheme::Light);
        assert!(light.canvas.bg.is_some(), "light canvas must set bg");
        assert!(light.title.bg.is_some(), "light title must set bg");
        assert!(light.strip_primary.bg.is_some(), "light strip must set bg");

        // Plain palette must emit zero fg/bg colors anywhere.
        let p = Palette::for_theme(TuiTheme::Plain);
        for st in [
            p.canvas,
            p.title,
            p.composer_well,
            p.composer_hint,
            p.composer_prompt,
            p.strip_primary,
            p.strip_secondary,
            p.overlay_border,
            p.overlay_highlight,
            p.system,
            p.error,
            p.user_bar,
            p.user_dim,
            p.md_h1,
            p.md_h3,
            p.md_bullet,
            p.divider,
            p.divider_scrolled,
        ] {
            assert!(
                st.fg.is_none() && st.bg.is_none(),
                "Plain style leaked color: {st:?}"
            );
        }
    }

    #[test]
    fn multiline_submit_skips_slash_parser_and_preserves_indentation() {
        let dir = tempfile::TempDir::new().unwrap();
        let cfg = crate::config::parse_config_toml(&format!(
            r#"
state_db = "{db}"
worktree_root = "{wt}"
[github]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("state.db").display(),
            wt = dir.path().join("work").display(),
        ))
        .unwrap();
        let shared = Shared::from_config(dir.path().join("config.toml"), cfg).unwrap();
        let mut ws = Workspace {
            kind: crate::task::WorkspaceKind::None,
            repo: None,
        };

        // 1. "hello\n  world" -> one Turn preserving both lines and indentation.
        assert_eq!(
            step_line(&shared, "cli-default", &mut ws, None, "hello\n  world").unwrap(),
            Step::Turn("hello\n  world".into())
        );

        // 2. Leading/trailing newlines stripped, leading spaces and tabs kept.
        let pasted = "\n  indented first\n\tsecond line\n";
        assert_eq!(
            step_line(&shared, "cli-default", &mut ws, None, pasted).unwrap(),
            Step::Turn("  indented first\n\tsecond line".into())
        );

        // 3. Multiline drafts starting with host slashes are chat turns, not host commands.
        assert_eq!(
            step_line(&shared, "cli-default", &mut ws, None, "/new\nkeep me").unwrap(),
            Step::Turn("/new\nkeep me".into())
        );
        assert_eq!(
            step_line(&shared, "cli-default", &mut ws, None, "/quit\nno").unwrap(),
            Step::Turn("/quit\nno".into())
        );
        assert_eq!(
            step_line(&shared, "cli-default", &mut ws, None, "/model\nsonnet").unwrap(),
            Step::Turn("/model\nsonnet".into())
        );

        // 4. Whitespace-only multiline buffer is ignored.
        assert_eq!(
            step_line(&shared, "cli-default", &mut ws, None, "  \n\t\n  ").unwrap(),
            Step::Note(String::new())
        );

        // 5. submit_or_queue stores and queues exact indentation without slash dispatch.
        let mut app = test_app();
        app.busy = true;
        set_input(&mut app, "\n  indented\n\tkeep tabs\n");
        let end = submit_or_queue(&mut app, &shared, "cli-default", &mut ws, None).unwrap();
        assert!(end.is_none());
        assert_eq!(
            app.history.up("").as_deref(),
            Some("  indented\n\tkeep tabs")
        );
        assert_eq!(
            app.pending.pop().as_deref(),
            Some("  indented\n\tkeep tabs")
        );

        // Busy submit_or_queue with "/quit\nno" parks it as chat instead of quitting.
        set_input(&mut app, "/quit\nno");
        let end = submit_or_queue(&mut app, &shared, "cli-default", &mut ws, None).unwrap();
        assert!(end.is_none(), "/quit\\nno must not quit");
        assert_eq!(app.pending.pop().as_deref(), Some("/quit\nno"));

        // Idle submit_or_queue with "/quit\nno" enqueues a chat turn rather than quitting.
        app.busy = false;
        set_input(&mut app, "/quit\nno");
        let end = submit_or_queue(&mut app, &shared, "cli-default", &mut ws, None).unwrap();
        assert!(end.is_none(), "idle /quit\\nno must not quit");
        assert!(app.busy, "idle /quit\\nno must enqueue a turn");
        let msgs = shared.db.pending_messages("cli-default").unwrap();
        assert_eq!(msgs.last().map(|m| m.body.as_str()), Some("/quit\nno"));
    }
}
