//! A proof lane that is proved again starts over (#686).
//!
//! A finished proof lane (its run ended with a `VERDICT:` line) that is
//! retried, or whose pull request moved on, runs again: what the earlier
//! attempt said and wrote is not a result for the new one. [`Attempt`]
//! draws that line in the state db: every run up to `after_run` belongs to
//! an earlier attempt. While it stands,
//!
//! - the CLI session, the checklist and the notes of the earlier attempt are
//!   not handed on, and the handoff block says a neutral [`note`] instead of
//!   the earlier summary (`handoff::build_for_switch`);
//! - a verdict counts only when this attempt ran something
//!   ([`missing_suite`]); else the run ends
//!   [`crate::config::PROOF_NOT_RERUN_OUTCOME`].
//!
//! Runs that continue one attempt (a stall, a cap, a provider switch half
//! way) are after the line and keep their handoff and session as before.

use crate::config::Config;
use crate::db::{Db, EventRow, RunRow, Task};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// `meta` prefix of a task's [`Attempt`] (removed with the task).
const META: &str = "proof_attempt:";
/// Folder in `.atr` that keeps the notes of earlier attempts.
const PREVIOUS_DIR: &str = "previous";
/// An attempt whose CLI does not report its tool calls and left no new
/// files is taken for one that ran nothing only when it was this short.
const UNSEEN_MIN: Duration = Duration::from_secs(120);
/// Bound of the walk for files an attempt left in its worktree.
const MAX_WALK_ENTRIES: u32 = 20_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    /// The commit the lane last started at (empty: unknown).
    #[serde(default)]
    pub head: String,
    /// Runs up to this id are an earlier attempt. 0: there is none.
    #[serde(default)]
    pub after_run: i64,
    /// The commit that earlier attempt ran on (empty: unknown).
    #[serde(default)]
    pub old_head: String,
    /// The earlier attempt's notes are still in the worktree.
    #[serde(default)]
    pub notes_left: bool,
}

impl Attempt {
    /// True when an earlier attempt of the lane ended before this one.
    pub fn is_rerun(&self) -> bool {
        self.after_run > 0
    }

    fn start_over(&mut self, last_run: i64) {
        self.after_run = last_run;
        self.old_head = self.head.clone();
        self.notes_left = true;
    }
}

pub fn meta_key(task: &str) -> String {
    format!("{META}{task}")
}

pub fn load(db: &Db, task: &str) -> Attempt {
    db.meta_get(&meta_key(task))
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

fn store(db: &Db, task: &str, a: &Attempt) -> Result<()> {
    db.meta_set(&meta_key(task), &serde_json::to_string(a)?)
}

/// Whether `run` ended its attempt: it wrote a verdict, or atr stopped it on
/// a hard flow failure.
fn has_result(db: &Db, run: &RunRow) -> bool {
    if run.outcome.as_deref() == Some(crate::config::PROOF_HARD_FAIL_OUTCOME) {
        return true;
    }
    let events = db.events_for_run(run.id).unwrap_or_default();
    crate::handoff::last_assistant_text(&events)
        .is_some_and(|t| crate::lane_verdict::parse(&t).is_some())
}

/// A run cut off half way: the next one continues it.
fn cut_off(run: &RunRow) -> bool {
    matches!(
        run.outcome.as_deref(),
        None | Some(
            "stalled"
                | "run_timeout"
                | "limit"
                | "auth"
                | "unavailable"
                | "interrupted"
                | "restarted"
                | "reaped"
        )
    )
}

/// `atr retry` of a proof lane: when the current attempt has its result, the
/// next run starts a new one, on a fresh session. Nothing for another task.
pub fn on_retry(db: &Db, cfg: &Config, task: &Task) -> Result<()> {
    if !crate::slots::is_proof_lane(cfg, task) {
        return Ok(());
    }
    let mut a = load(db, &task.key);
    let runs = db.list_runs(Some(&task.key))?;
    let Some(last) = runs.last().map(|r| r.id) else {
        return Ok(());
    };
    if !runs.iter().any(|r| r.id > a.after_run && has_result(db, r)) {
        return Ok(());
    }
    a.start_over(last);
    store(db, &task.key, &a)?;
    db.set_handoff(&task.key, None)?;
    db.clear_task_sessions(&task.key)
}

/// Before run `run_id` of a proof lane on `provider`, at commit `head`: a
/// commit that is not the last one's starts a new attempt, and so does a
/// lane that has its result and no session to continue. The earlier
/// attempt's sessions are dropped then. `None` for another task.
pub fn on_start(
    db: &Db,
    cfg: &Config,
    task: &Task,
    provider: &str,
    head: Option<&str>,
    run_id: i64,
) -> Result<Option<Attempt>> {
    if !crate::slots::is_proof_lane(cfg, task) {
        return Ok(None);
    }
    let mut a = load(db, &task.key);
    let head = head.unwrap_or_default();
    let runs = db.list_runs(Some(&task.key))?;
    let last = runs
        .iter()
        .rfind(|r| r.id < run_id)
        .filter(|r| r.id > a.after_run);
    if let Some(last) = last {
        let moved = !head.is_empty() && !a.head.is_empty() && a.head != head;
        let over = || -> Result<bool> {
            Ok(!cut_off(last)
                && db
                    .task_session(&task.key, provider)?
                    .is_none_or(|s| s.is_empty())
                && has_result(db, last))
        };
        if moved || over()? {
            a.start_over(last.id);
            db.set_handoff(&task.key, None)?;
            db.clear_task_sessions(&task.key)?;
        }
    }
    if !head.is_empty() {
        a.head = head.to_string();
    }
    store(db, &task.key, &a)?;
    Ok(Some(a))
}

/// Move the checklist and notes an earlier attempt left in `wt/.atr` out of
/// the way, once per new attempt (tried again while `notes_left`): their ticked boxes and timings are about
/// the earlier one. They are kept in `.atr/previous/<run>/`.
pub fn set_notes_aside(db: &Db, task: &str, a: &Attempt, wt: &Path) -> Result<()> {
    if !a.notes_left {
        return Ok(());
    }
    let atr = wt.join(".atr");
    let to = atr.join(PREVIOUS_DIR).join(a.after_run.to_string());
    for name in ["checklist.md", "handoff.md"] {
        let from = atr.join(name);
        if from.exists() {
            std::fs::create_dir_all(&to)?;
            std::fs::rename(&from, to.join(name))?;
        }
    }
    let done = Attempt {
        notes_left: false,
        ..a.clone()
    };
    store(db, task, &done)
}

/// When the attempt's first run started, or now when it has none yet.
pub fn started(db: &Db, task: &str, a: &Attempt) -> String {
    db.list_runs(Some(task))
        .unwrap_or_default()
        .into_iter()
        .find(|r| r.id > a.after_run)
        .map_or_else(crate::db::now_rfc3339, |r| r.started)
}

/// What the prompt says in place of the earlier attempt's summary. `since`
/// is [`started`]: what this attempt wrote before a provider switch counts.
pub fn note(a: &Attempt, since: &str) -> String {
    let short = |s: &str| s.chars().take(12).collect::<String>();
    let old = if a.old_head.is_empty() {
        "an earlier commit".to_string()
    } else {
        format!("head {}", short(&a.old_head))
    };
    let new = if a.head.is_empty() {
        "the current head".to_string()
    } else {
        format!("the current head {}", short(&a.head))
    };
    format!(
        "A previous attempt of this proof lane ran on {old}; its result does not apply. \
         Run the full suite again on {new} in this attempt. Do not restate an earlier verdict, \
         and do not use logs, timings or other artifacts written before {since} as results. \
         The only exception is a flow run that a `## Proof credit` section below lists as carried over. \
         atr does not accept a verdict from an attempt that ran nothing."
    )
}

/// What an attempt's events show about what it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Activity {
    /// At least one command or tool that may be a suite run.
    Ran,
    /// Every command and tool only looked at things or edited notes.
    OnlyLooked,
    /// The CLI does not say what it called.
    Unseen,
}

/// Why the verdict in `text` is not one of this attempt, or `None` when it
/// may be. What the agent called decides first: an attempt that only looked
/// at things is refused whatever files are new, since a note or a copied log
/// is new too. One that ran something is refused when every log `text` names
/// is older than the attempt. Files and time decide only for a CLI that does
/// not report its tool calls. It leans to accepting: an unknown command
/// counts as a suite run.
pub fn missing_suite(
    db: &Db,
    cfg: &Config,
    task: &Task,
    a: &Attempt,
    wt: &Path,
    text: &str,
) -> Option<String> {
    if !a.is_rerun() {
        return None;
    }
    let (_, line) = crate::lane_verdict::parse(text)?;
    // Runs that cannot be read prove nothing against the lane.
    let runs: Vec<RunRow> = db
        .list_runs(Some(&task.key))
        .ok()?
        .into_iter()
        .filter(|r| r.id > a.after_run)
        .collect();
    let started = crate::rfc3339::parse(&runs.first()?.started)?;
    let since = SystemTime::UNIX_EPOCH
        + Duration::from_millis(u64::try_from(started.as_millisecond()).ok()?);
    let mut ran = false;
    let mut unseen: Option<Duration> = None;
    for r in &runs {
        let kind = cfg.provider(&r.provider).map_or("", |p| p.kind.as_str());
        match activity(&db.events_for_run(r.id).ok()?, kind) {
            Activity::Ran => ran = true,
            Activity::OnlyLooked => {}
            Activity::Unseen => *unseen.get_or_insert_default() += took(r),
        }
    }
    let named = named_files(text, wt);
    let logs: Vec<&PathBuf> = named.iter().filter(|p| is_log(p)).collect();
    let old_logs = !logs.is_empty()
        && !logs
            .iter()
            .any(|p| written_since(p, since) || fresh_log_beside(p, since));
    let why = match unseen {
        _ if old_logs && (ran || unseen.is_some()) => {
            "every log its message names was written before this attempt started"
        }
        _ if ran => return None,
        Some(took)
            if took >= UNSEEN_MIN
                || named.iter().any(|p| written_since(p, since))
                || new_file_in(wt, since) =>
        {
            return None
        }
        _ => "atr saw no suite run in this attempt",
    };
    // Lower case: `lane_result::parse_proof` takes an upper-case `PASS`
    // anywhere in a result for the lane's verdict.
    let line = line.to_lowercase();
    Some(format!(
        "proof not rerun: {why}, so its verdict is not recorded. \
         Run it again: `atr retry {}`.\nThe agent's last line was \"{line}\".",
        task.key
    ))
}

/// How long a run took, up to now for the one that just ended.
fn took(run: &RunRow) -> Duration {
    let end = run
        .ended
        .as_deref()
        .and_then(crate::rfc3339::parse)
        .unwrap_or_else(jiff::Timestamp::now);
    crate::rfc3339::parse(&run.started)
        .and_then(|s| Duration::try_from(end.duration_since(s)).ok())
        .unwrap_or_default()
}

fn written_since(path: &Path, since: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|m| m >= since)
}

fn is_log(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "log")
        || path.file_name().is_some_and(|n| n == "lanes.txt")
}

/// The files `text` names that exist, without the runner's own in `.atr`.
fn named_files(text: &str, wt: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || "\"'`()[]<>,;|*".contains(c)) {
        let word = word.trim_end_matches(['.', ':']);
        if word.is_empty() {
            continue;
        }
        let path = wt.join(shellexpand::tilde(word).as_ref());
        if path.is_file() && !in_atr_dir(&path, wt) && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

fn in_atr_dir(path: &Path, wt: &Path) -> bool {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    real(path).starts_with(real(&wt.join(".atr")))
}

fn fresh_log_beside(log: &Path, since: SystemTime) -> bool {
    let Some(entries) = log.parent().and_then(|d| std::fs::read_dir(d).ok()) else {
        return false;
    };
    entries
        .flatten()
        .any(|e| is_log(&e.path()) && written_since(&e.path(), since))
}

/// Whether the attempt left a new file in its worktree. `.git` and `.atr`
/// are the runner's own and do not count. A tree too large to walk may hold
/// one, so it counts as yes: a refused real proof costs more.
fn new_file_in(wt: &Path, since: SystemTime) -> bool {
    let mut dirs = vec![wt.to_path_buf()];
    let mut left = MAX_WALK_ENTRIES;
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            left = left.saturating_sub(1);
            if left == 0 {
                return true;
            }
            let Ok(kind) = e.file_type() else { continue };
            let own = dir == wt && (e.file_name() == ".git" || e.file_name() == ".atr");
            if own {
                continue;
            }
            if kind.is_file() && written_since(&e.path(), since) {
                return true;
            }
            if kind.is_dir() {
                dirs.push(e.path());
            }
        }
    }
    false
}

/// Tools that look at things, plan, or edit files. Lower case, no `_`/`-`.
const LOOKING_TOOLS: &[&str] = &[
    "read",
    "readfile",
    "readmanyfiles",
    "view",
    "viewfile",
    "ls",
    "list",
    "listdir",
    "listdirectory",
    "glob",
    "grep",
    "greps",
    "search",
    "searchfiles",
    "grepsearch",
    "filesearch",
    "codebasesearch",
    "websearch",
    "webfetch",
    "fetch",
    "toolsearch",
    "todowrite",
    "todoread",
    "updateplan",
    "updatetodos",
    "write",
    "writefile",
    "edit",
    "multiedit",
    "editfile",
    "notebookedit",
    "strreplace",
    "searchreplace",
    "applypatch",
    "patch",
    "delete",
    "bashoutput",
    "taskoutput",
    "killshell",
    "killbash",
    "taskstop",
];

fn is_shell_tool(name: &str) -> bool {
    ["bash", "shell", "command", "terminal"]
        .iter()
        .any(|w| name.contains(w))
        || name == "exec"
}

fn activity(events: &[EventRow], kind: &str) -> Activity {
    let mut unnamed = false;
    for v in crate::handoff::event_values(events) {
        if crate::handoff::commands_in_value(&v)
            .iter()
            .any(|c| may_run_a_suite(c))
        {
            return Activity::Ran;
        }
        let (names, tool) = tool_names(&v);
        let mut shell = false;
        for name in &names {
            let name = name.to_ascii_lowercase().replace(['_', '-'], "");
            // First: `BashOutput` and `KillShell` have a shell's name too.
            if LOOKING_TOOLS.contains(&name.as_str()) {
                continue;
            }
            if !is_shell_tool(&name) {
                return Activity::Ran;
            }
            shell = true;
        }
        // A tool step with no name, or a shell call with no command to read.
        unnamed |=
            tool && (names.is_empty() || shell) && crate::handoff::commands_in_value(&v).is_empty();
    }
    // These print every tool call; the others may not.
    if unnamed || !matches!(kind, "claude" | "codex" | "opencode") {
        Activity::Unseen
    } else {
        Activity::OnlyLooked
    }
}

/// The tools one stream event calls, and whether it is a tool call at all.
fn tool_names(v: &Value) -> (Vec<String>, bool) {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
    // Claude: `message.content[]` items of type `tool_use`.
    if let Some(items) = v.pointer("/message/content").and_then(Value::as_array) {
        let calls: Vec<_> = items
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("tool_use"))
            .collect();
        let names = calls.iter().filter_map(|i| text(i.get("name"))).collect();
        return (names, !calls.is_empty());
    }
    // Codex: `item` of type `mcp_tool_call` (commands are read on their own).
    if let Some(item) = v.get("item") {
        let mcp = item.get("type").and_then(Value::as_str) == Some("mcp_tool_call");
        let names = text(item.get("tool")).filter(|_| mcp).into_iter().collect();
        return (names, mcp);
    }
    let call = matches!(
        v.get("type").and_then(Value::as_str),
        Some("tool_call" | "tool_use" | "tool" | "function_call")
    );
    // OpenCode `part.tool`, agy `step_update.tool_name`, else the event's own.
    let name = text(v.pointer("/part/tool"))
        .or_else(|| text(v.pointer("/step_update/tool_name")))
        .or_else(|| {
            ["name", "toolName", "tool_name"]
                .iter()
                .filter(|_| call)
                .find_map(|k| text(v.get(*k)))
        });
    let named = name.is_some();
    (name.into_iter().collect(), call || named)
}

/// Commands that only look at things, edit files or wait.
const LOOKING: &[&str] = &[
    "ls",
    "cat",
    "head",
    "tail",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "find",
    "sed",
    "awk",
    "wc",
    "stat",
    "file",
    "du",
    "df",
    "ps",
    "pgrep",
    "date",
    "echo",
    "printf",
    "pwd",
    "cd",
    "test",
    "[",
    "[[",
    "]",
    "]]",
    "true",
    "false",
    ":",
    "sort",
    "uniq",
    "cut",
    "tr",
    "jq",
    "diff",
    "cmp",
    "basename",
    "dirname",
    "realpath",
    "readlink",
    "which",
    "type",
    "printenv",
    "uname",
    "hostname",
    "whoami",
    "id",
    "sleep",
    "wait",
    "tee",
    "mkdir",
    "touch",
    "cp",
    "mv",
    "rm",
    "ln",
    "chmod",
    "set",
    "export",
    "unset",
    "local",
    "read",
    "column",
    "less",
    "more",
    "nl",
    "shasum",
    "md5",
    "md5sum",
    "sha256sum",
    "tree",
    "uptime",
    "sw_vers",
    "sysctl",
    "lsof",
    "kill",
    "pkill",
    "git",
    "gh",
    "atr",
    "exit",
    "return",
    "break",
    "continue",
    "for",
    "case",
    "esac",
    "done",
    "fi",
    "}",
    "in",
];

/// Words in front of the command they start.
const PREFIXES: &[&str] = &[
    "if", "then", "else", "elif", "while", "until", "do", "!", "{", "time", "nohup", "sudo", "env",
    "exec", "builtin", "command",
];

/// False when every command in the shell text `cmd` is known not to start a
/// suite.
pub(crate) fn may_run_a_suite(cmd: &str) -> bool {
    split_commands(cmd).iter().any(|words| {
        let mut words = words.as_slice();
        while let Some(w) = words.first() {
            // `command -v x` looks x up, `command x` runs it.
            let looks_up = w == "command"
                && words
                    .get(1)
                    .is_some_and(|f| f.starts_with('-') && f.to_ascii_lowercase().contains('v'));
            if looks_up {
                return false;
            }
            if PREFIXES.contains(&w.as_str()) || is_assignment(w) {
                words = &words[1..];
            } else {
                break;
            }
        }
        let Some((first, args)) = words.split_first() else {
            return false;
        };
        let name = first.rsplit('/').next().unwrap_or(first);
        let has = |list: &[&str]| args.iter().any(|a| list.contains(&a.as_str()));
        // `find … -exec cmd` runs cmd.
        if name == "find" && has(&["-exec", "-execdir", "-ok", "-okdir"]) {
            return true;
        }
        if LOOKING.contains(&name) || (!args.is_empty() && only_asks_version(args)) {
            return false;
        }
        match name {
            "bash" | "sh" | "zsh" => match args.iter().position(|a| is_c_flag(a)) {
                Some(at) => args.get(at + 1).is_none_or(|c| may_run_a_suite(c)),
                None => true,
            },
            "adb" => !has(&[
                "devices",
                "get-state",
                "getprop",
                "wait-for-device",
                "start-server",
                "dumpsys",
                "logcat",
            ]),
            "xcrun" => {
                !(has(&["simctl"]) && has(&["list", "boot", "bootstatus", "shutdown", "getenv"]))
            }
            "emulator" => !has(&["-list-avds"]),
            _ => true,
        }
    })
}

fn is_c_flag(arg: &str) -> bool {
    arg.starts_with('-') && !arg.starts_with("--") && arg.ends_with('c')
}

fn only_asks_version(args: &[String]) -> bool {
    args.iter()
        .all(|a| matches!(a.as_str(), "--version" | "-version" | "--help" | "version"))
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The commands in `cmd`, each as its words: split at `;`, `|`, `&`, new
/// lines and parentheses outside quotes. `$(…)` counts as commands of its
/// own, comments as nothing, and so is a here-document's body, unless it
/// is unquoted and has a `$(…)` or backtick in it (an unknown command).
fn split_commands(cmd: &str) -> Vec<Vec<String>> {
    split_nested(cmd, 0)
}

/// `$(…)` deeper than this is taken for an unknown command.
const MAX_NESTING: u32 = 16;

fn split_nested(cmd: &str, level: u32) -> Vec<Vec<String>> {
    if level > MAX_NESTING {
        return vec![vec!["$(".into()]];
    }
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    // The delimiter, and whether the body expands (an unquoted delimiter).
    let mut heredoc: Option<(String, bool)> = None;
    let c: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        let next = c.get(i + 1).copied();
        if quote != Some('\'') && ch == '$' && next == Some('(') {
            let from = i + 2;
            let mut depth = 1;
            let mut inner_quote: Option<char> = None;
            i = from;
            while i < c.len() && depth > 0 {
                match (inner_quote, c[i]) {
                    (Some('\''), '\'') => inner_quote = None,
                    (Some('\''), _) => {}
                    (_, '\\') => i += 1,
                    (Some(q), ch) if ch == q => inner_quote = None,
                    (None, ch @ ('\'' | '"')) => inner_quote = Some(ch),
                    // A comment: its quotes and parentheses are text.
                    (None, '#')
                        if i == from || c[i - 1].is_whitespace() || ";|&(".contains(c[i - 1]) =>
                    {
                        while i + 1 < c.len() && c[i + 1] != '\n' {
                            i += 1;
                        }
                    }
                    (None, '(') => depth += 1,
                    (None, ')') => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            i = i.min(c.len());
            let end = if depth == 0 { i - 1 } else { i };
            let inner: String = c[from..end].iter().collect();
            out.extend(split_nested(&inner, level + 1));
            in_word = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' && next.is_some() {
                word.extend(next);
                i += 1;
            } else {
                word.push(ch);
            }
            i += 1;
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                in_word = true;
            }
            '\\' => {
                if let Some(n) = next.filter(|n| *n != '\n') {
                    word.push(n);
                    in_word = true;
                }
                i += 1;
            }
            '#' if !in_word => {
                while i + 1 < c.len() && c[i + 1] != '\n' {
                    i += 1;
                }
            }
            '<' if next == Some('<') && c.get(i + 2) != Some(&'<') => {
                let mut end = String::new();
                let mut expands = true;
                i += 2;
                while i < c.len() && (matches!(c[i], '-' | ' ') && end.is_empty()) {
                    i += 1;
                }
                while i < c.len() && !c[i].is_whitespace() && !";|&)<>".contains(c[i]) {
                    if matches!(c[i], '\'' | '"' | '\\') {
                        expands = false;
                    } else {
                        end.push(c[i]);
                    }
                    i += 1;
                }
                heredoc = Some((end, expands));
                continue;
            }
            // `2>&1` and `&>file` are redirections, not separators.
            '&' if next == Some('>') || (i > 0 && c[i - 1] == '>') => {}
            _ if ch.is_whitespace() || ";|&()`".contains(ch) => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
                if (ch == '\n' || !ch.is_whitespace()) && !words.is_empty() {
                    out.push(std::mem::take(&mut words));
                }
                if ch == '\n' {
                    if let Some((end, expands)) = heredoc.take() {
                        let rest: String = c[i + 1..].iter().collect();
                        let mut skip = 0;
                        let mut runs = false;
                        for line in rest.split_inclusive('\n') {
                            skip += line.chars().count();
                            if line.trim() == end {
                                break;
                            }
                            runs |= expands && (line.contains("$(") || line.contains('`'));
                        }
                        // `$(…)` in an unquoted body runs: taken for an
                        // unknown command.
                        if runs {
                            out.push(vec!["$(".into()]);
                        }
                        i += skip;
                    }
                }
            }
            _ => {
                word.push(ch);
                in_word = true;
            }
        }
        i += 1;
    }
    if in_word {
        words.push(word);
    }
    if !words.is_empty() {
        out.push(words);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(v: Value) -> EventRow {
        EventRow {
            run_id: 1,
            kind: "x".into(),
            raw: v.to_string(),
        }
    }

    fn tool(name: &str, input: Value) -> EventRow {
        ev(
            serde_json::json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "name": name, "input": input}]}}),
        )
    }

    #[test]
    fn commands_that_only_look_are_not_a_suite_run() {
        for cmd in [
            "ls -la qa && cat qa/full.log | tail -40",
            "git log --oneline -3; gh pr view 7 --json headRefOid",
            "/bin/zsh -lc 'grep -E \"PASS|FAIL\" qa/full.log'",
            "HEAD=$(git rev-parse HEAD); echo \"at $(git rev-parse --short HEAD)\" 2>&1",
            "cat > .atr/checklist.md <<'EOF'\n- [x] maestro test full\nnpm test\nEOF\nls",
            "for f in qa/*.log; do tail -1 \"$f\"; done",
            "adb devices -l; xcrun simctl list devices booted",
            "maestro --version # maestro test",
            "if [ -f a ]; then cat a; fi",
            "command -v maestro",
            "echo \"$(echo hi # don't rerun\n)\"",
            "find qa -name '*.log' -print",
            "cat <<'EOF'\n$(./run-suite.sh)\nEOF",
        ] {
            assert!(!may_run_a_suite(cmd), "{cmd}");
        }
    }

    #[test]
    fn anything_else_may_be_a_suite_run() {
        for cmd in [
            "maestro test flows/",
            "cd app && npm run e2e",
            "bash -lc 'cd app && ./scripts/proof.sh full'",
            "OUT=$(cargo test 2>&1); echo \"$OUT\"",
            "echo \"$(maestro test flows/)\"",
            "echo \"$(printf ')' ; maestro test flows/)\"",
            "FOO=1 nohup ./run-lane.sh > qa/full.log 2>&1 &",
            "if ! make test; then echo no; fi",
            "bash scripts/proof.sh",
            "adb shell am instrument -w com.example.test",
            "cat <<EOF\nx\nEOF\nmaestro test a",
            "python3 run_suite.py",
            "command python3 suite.py",
            "python3 -c 'import unittest; unittest.main(module=\"t\")'",
            "python3 -c 'import subprocess; subprocess.run([\"maestro\"])'",
            "find . -name '*.yaml' -exec ./run-suite.sh {} \\;",
            "find flows -execdir maestro test {} +",
            "cat <<EOF\n$(./run-suite.sh)\nEOF",
            "cat <<EOF\n`./run-suite.sh`\nEOF",
        ] {
            assert!(may_run_a_suite(cmd), "{cmd}");
        }
    }

    #[test]
    fn activity_is_read_from_each_cli_s_tool_calls() {
        let look = tool("Read", serde_json::json!({"file_path": "qa/full.log"}));
        let bash = |c: &str| tool("Bash", serde_json::json!({"command": c}));
        assert_eq!(activity(&[], "claude"), Activity::OnlyLooked);
        assert_eq!(
            activity(&[look, bash("tail qa/full.log")], "claude"),
            Activity::OnlyLooked
        );
        assert_eq!(activity(&[bash("maestro test x")], "claude"), Activity::Ran);
        // Reading or stopping a background shell runs nothing.
        for name in ["BashOutput", "KillShell", "KillBash"] {
            let look = tool("Read", serde_json::json!({"file_path": "qa/full.log"}));
            let shell = tool(name, serde_json::json!({"bash_id": "1"}));
            assert_eq!(activity(&[shell, look], "claude"), Activity::OnlyLooked);
        }
        // A shell call with no command to read says nothing.
        assert_eq!(
            activity(&[tool("Bash", Value::Null)], "claude"),
            Activity::Unseen
        );
        // A device or subagent tool atr does not know may run the suite.
        assert_eq!(
            activity(&[tool("mcp__maestro__run_flow", Value::Null)], "claude"),
            Activity::Ran
        );
        let codex = |c: &str| {
            ev(serde_json::json!({"type": "item.completed",
                "item": {"type": "command_execution", "command": c}}))
        };
        assert_eq!(
            activity(&[codex("/bin/zsh -lc 'git status'")], "codex"),
            Activity::OnlyLooked
        );
        assert_eq!(
            activity(&[codex("/bin/zsh -lc 'npm test'")], "codex"),
            Activity::Ran
        );
        // No tool call shown says nothing on a CLI that may not show them.
        assert_eq!(activity(&[], "grok"), Activity::Unseen);
        assert_eq!(
            activity(&[ev(serde_json::json!({"type": "tool_call"}))], "claude"),
            Activity::Unseen
        );
    }

    #[test]
    fn only_new_files_of_the_agent_count() {
        let dir = tempfile::tempdir().unwrap();
        // A pool worktree lives under an `.atr` folder itself.
        let wt = dir.path().join(".atr/wt/claude-0");
        std::fs::create_dir_all(wt.join(".atr")).unwrap();
        std::fs::write(wt.join(".atr/prompt.md"), "x").unwrap();
        let since = SystemTime::now() - Duration::from_secs(60);
        assert!(named_files("See .atr/prompt.md", &wt).is_empty());
        assert!(!new_file_in(&wt, since));
        std::fs::create_dir_all(wt.join("a/b/c/d/e/f/g/h/i/j")).unwrap();
        std::fs::write(wt.join("a/b/c/d/e/f/g/h/i/j/junit.xml"), "x").unwrap();
        assert!(new_file_in(&wt, since));
        assert!(!new_file_in(
            &wt,
            SystemTime::now() + Duration::from_secs(60)
        ));
        assert_eq!(
            named_files("`a/b/c/d/e/f/g/h/i/j/junit.xml`.", &wt).len(),
            1
        );
    }

    #[test]
    fn the_note_names_both_heads_and_no_verdict() {
        let a = Attempt {
            head: "b".repeat(40),
            after_run: 3,
            old_head: "a".repeat(40),
            notes_left: false,
        };
        let n = note(&a, "2026-01-02T03:04:05.000Z");
        assert!(
            n.contains("ran on head aaaaaaaaaaaa; its result does not apply"),
            "{n}"
        );
        assert!(n.contains("current head bbbbbbbbbbbb"), "{n}");
        assert_eq!(crate::lane_verdict::parse(&n), None);
    }
}
