//! Same-repo, same-host swarm awareness (#199):
//!
//! 1. **Overlap notification**: records per-run file paths read by each running
//!    task (from structured tool-use events on providers that expose them),
//!    periodically and at turn boundaries diffs peer worktrees on the same repo
//!    against their common base, and queues at most one rate-limited note per
//!    `(file, task)` pair onto the existing steer/submit message queue. Never
//!    interrupts a live turn.
//! 2. **Task-to-task messages**: lets a running task message one running peer
//!    or broadcast to all running peers on the same repo using the same message
//!    queue and owner-only auth as `steer_task`, logging the message on both
//!    sender and recipient.

use crate::app::Shared;
use crate::config::{Config, Provider};
use crate::db::{Db, Task};
use crate::task::WorkspaceKind;
use crate::util::ResultLogExt;
use anyhow::{bail, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const OVERLAP_SOURCE: &str = "swarm-overlap";
pub const OVERLAP_EVENT: &str = "swarm_overlap";
pub const UNSUPPORTED_EVENT: &str = "swarm_unsupported";
pub const MESSAGE_IN_EVENT: &str = "swarm_message_in";
pub const MESSAGE_OUT_EVENT: &str = "swarm_message_out";

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether a provider's headless stream exposes structured file-read tool events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadPathSupport {
    Supported,
    Unsupported(&'static str),
}

impl ReadPathSupport {
    pub fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }

    pub fn reason(self) -> Option<&'static str> {
        match self {
            Self::Supported => None,
            Self::Unsupported(r) => Some(r),
        }
    }

    pub fn status_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Unsupported(_) => "unsupported",
        }
    }
}

/// Check if `--output-format` was configured on `p` (looking in `extra_args`
/// last so an explicit override wins over default `args`).
fn configured_output_format(p: &Provider) -> Option<String> {
    let mut found = None;
    for slice in [&p.args, &p.extra_args] {
        let mut it = slice.iter();
        while let Some(arg) = it.next() {
            if arg == "--output-format" {
                if let Some(val) = it.next() {
                    found = Some(val.trim().to_ascii_lowercase());
                }
            } else if let Some(val) = arg.strip_prefix("--output-format=") {
                found = Some(val.trim().to_ascii_lowercase());
            }
        }
    }
    found
}

/// Determine whether `p` emits structured file-read tool-use events in its
/// headless stream.
pub fn read_path_support(p: &Provider) -> ReadPathSupport {
    let fmt = configured_output_format(p);
    match p.kind.as_str() {
        "claude" => match fmt.as_deref() {
            None | Some("stream-json") => ReadPathSupport::Supported,
            Some(_) => ReadPathSupport::Unsupported("claude output-format is not stream-json"),
        },
        "grok" => {
            if p.plugin {
                return ReadPathSupport::Supported;
            }
            match fmt.as_deref() {
                None | Some("streaming-json") | Some("stream-json") => ReadPathSupport::Supported,
                Some(_) => ReadPathSupport::Unsupported("grok output-format is not streaming-json"),
            }
        }
        "agy" => match fmt.as_deref() {
            None | Some("stream-json") => ReadPathSupport::Supported,
            Some(_) => ReadPathSupport::Unsupported("agy output-format is not stream-json"),
        },
        "opencode" => ReadPathSupport::Supported,
        "gemini" => match fmt.as_deref() {
            None | Some("stream-json") => ReadPathSupport::Supported,
            Some(_) => ReadPathSupport::Unsupported("gemini output-format is not stream-json"),
        },
        "codex" => ReadPathSupport::Unsupported(
            "codex exec --json does not expose structured file-read tool events",
        ),
        "cursor" => ReadPathSupport::Unsupported(
            "cursor-agent stream-json does not expose structured file-read tool events",
        ),
        _ => ReadPathSupport::Unsupported(
            "provider does not expose structured file-read tool events",
        ),
    }
}

/// True when `task` carries `[swarm_awareness] opt_out_label`.
pub fn opted_out(cfg: &Config, task: &Task) -> bool {
    let want = cfg.swarm_awareness.opt_out_label.trim();
    if want.is_empty() {
        return false;
    }
    task.labels
        .split([',', '\n'])
        .any(|l| l.trim().eq_ignore_ascii_case(want))
}

/// True when a task participates in overlap tracking / broadcasts.
pub fn eligible_for_swarm(cfg: &Config, task: &Task, ws_kind: WorkspaceKind) -> bool {
    if !cfg.swarm_awareness.enabled {
        return false;
    }
    if ws_kind != WorkspaceKind::Git || task.shadow {
        return false;
    }
    if crate::telegram::is_assistant_key(&task.key) || crate::tui::is_tui_key(&task.key) {
        return false;
    }
    if matches!(
        task.role.as_str(),
        "arm" | "compare" | "parent" | "reflect" | "plan"
    ) {
        return false;
    }
    !opted_out(cfg, task)
}

fn is_read_tool_name(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    matches!(
        n.as_str(),
        "read"
            | "read_file"
            | "readfile"
            | "file_read"
            | "fileread"
            | "view"
            | "view_file"
            | "viewfile"
            | "view_file_outline"
            | "view_code_item"
            | "notebookread"
            | "notebook_read"
            | "read_many_files"
            | "fs_read"
            | "get_file"
            | "cat_file"
    )
}

fn extract_paths_from_params(params: &Value, out: &mut Vec<String>) {
    let parsed;
    let obj = match params {
        Value::Object(m) => m,
        Value::String(s) => {
            let Ok(Value::Object(m)) = serde_json::from_str::<Value>(s) else {
                return;
            };
            parsed = m;
            &parsed
        }
        _ => return,
    };
    for key in [
        "file_path",
        "filePath",
        "path",
        "Path",
        "AbsolutePath",
        "absolute_path",
        "target_file",
        "notebook_path",
        "File",
        "file",
    ] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            out.push(s.to_string());
        }
    }
    for key in ["paths", "files", "file_paths"] {
        if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    out.push(s.to_string());
                } else if let Some(s) = item
                    .get("path")
                    .or_else(|| item.get("file_path"))
                    .and_then(|v| v.as_str())
                {
                    out.push(s.to_string());
                }
            }
        }
    }
}

fn extract_locations(value: &Value, out: &mut Vec<String>) {
    if let Some(arr) = value.get("locations").and_then(|v| v.as_array()) {
        for loc in arr {
            if let Some(s) = loc
                .get("path")
                .or_else(|| loc.get("file_path"))
                .and_then(|v| v.as_str())
            {
                out.push(s.to_string());
            } else if let Some(s) = loc.as_str() {
                out.push(s.to_string());
            }
        }
    }
}

fn extract_tool_obj(item: &Value, out: &mut Vec<String>) {
    let name = item
        .get("name")
        .or_else(|| item.get("tool_name"))
        .or_else(|| item.get("toolName"))
        .or_else(|| item.get("tool"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let kind_is_read = item
        .get("kind")
        .and_then(|v| v.as_str())
        .is_some_and(|k| k.eq_ignore_ascii_case("read"));
    if !is_read_tool_name(name) && !kind_is_read {
        return;
    }
    for key in [
        "input",
        "arguments",
        "args",
        "parameters",
        "rawInput",
        "raw_input",
        "tool_input",
        "toolInput",
    ] {
        if let Some(p) = item.get(key) {
            extract_paths_from_params(p, out);
        }
    }
    if let Some(state_in) = item.pointer("/state/input") {
        extract_paths_from_params(state_in, out);
    }
    extract_locations(item, out);
}

/// Normalize a raw path from a CLI tool-use event into a repo-relative
/// forward-slash path inside `worktree`. Returns `None` for paths outside the
/// worktree, internal `.git`/`.atr` paths, URLs, or empty paths.
pub fn normalize_repo_path(raw: &str, worktree: &Path) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains("://")
        || trimmed.starts_with('~')
    {
        return None;
    }
    let p = Path::new(trimmed);
    let rel = if p.is_absolute() {
        strip_worktree_prefix(p, worktree)?
    } else {
        p.to_path_buf()
    };

    let mut parts: Vec<String> = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str()?;
                if !s.is_empty() {
                    parts.push(s.to_string());
                }
            }
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    if parts[0] == ".git" || parts[0] == ".atr" {
        return None;
    }
    Some(parts.join("/"))
}

fn strip_worktree_prefix(path: &Path, worktree: &Path) -> Option<PathBuf> {
    if let Ok(r) = path.strip_prefix(worktree) {
        return Some(r.to_path_buf());
    }
    let wt_canon = std::fs::canonicalize(worktree).ok();
    if let Some(wt_c) = wt_canon.as_deref() {
        if let Ok(r) = path.strip_prefix(wt_c) {
            return Some(r.to_path_buf());
        }
        if let Ok(p_c) = std::fs::canonicalize(path) {
            if let Ok(r) = p_c.strip_prefix(wt_c) {
                return Some(r.to_path_buf());
            }
        }
        // Path may not exist on disk yet; canonicalize its deepest existing ancestor.
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            if let Ok(parent_c) = std::fs::canonicalize(parent) {
                if let Ok(r) = parent_c.join(name).strip_prefix(wt_c) {
                    return Some(r.to_path_buf());
                }
            }
        }
    }
    None
}

/// Extract normalized repo-relative file paths read in one parsed stream-json
/// event for `kind`. Unsupported provider kinds always return empty.
pub fn extract_read_paths(kind: &str, value: &Value, worktree: &Path) -> Vec<String> {
    let mut raw_paths = Vec::new();
    match kind {
        "claude" => {
            let ty = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if ty == "assistant" {
                if let Some(arr) = value.pointer("/message/content").and_then(|v| v.as_array()) {
                    for item in arr {
                        if item.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                            extract_tool_obj(item, &mut raw_paths);
                        }
                    }
                }
            } else if ty == "tool_use" {
                extract_tool_obj(value, &mut raw_paths);
            }
        }
        "grok" => {
            let ty = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if matches!(ty, "tool_call" | "tool_call_update" | "tool_use") {
                extract_tool_obj(value, &mut raw_paths);
                if let Some(inner) = value.get("tool_call").or_else(|| value.get("toolCall")) {
                    extract_tool_obj(inner, &mut raw_paths);
                }
            }
            if value.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                if let Some(params) = value.get("params") {
                    let upd = params.get("update").unwrap_or(params);
                    let su = upd
                        .get("sessionUpdate")
                        .or_else(|| upd.get("type"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if matches!(su, "tool_call" | "tool_call_update") {
                        extract_tool_obj(upd, &mut raw_paths);
                    }
                }
            }
        }
        "agy" => {
            if value.get("event").and_then(|v| v.as_str()) == Some("step_update") {
                if let Some(su) = value.get("step_update") {
                    if su.get("step_type").and_then(|v| v.as_str()) == Some("tool") {
                        if let Some(info) = su.get("tool_info") {
                            let name = info
                                .get("name")
                                .or_else(|| su.get("tool_name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if is_read_tool_name(name) {
                                if let Some(params) = info.get("parameters") {
                                    extract_paths_from_params(params, &mut raw_paths);
                                }
                            }
                        } else if let Some(name) = su.get("tool_name").and_then(|v| v.as_str()) {
                            if is_read_tool_name(name) {
                                extract_tool_obj(su, &mut raw_paths);
                            }
                        }
                    }
                }
            }
        }
        "opencode" => {
            let ty = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if ty == "tool_use" {
                if let Some(part) = value.get("part") {
                    if part.get("type").and_then(|v| v.as_str()) == Some("tool") {
                        extract_tool_obj(part, &mut raw_paths);
                    }
                } else {
                    extract_tool_obj(value, &mut raw_paths);
                }
            }
        }
        "gemini" => {
            let ty = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if matches!(ty, "tool_use" | "tool_call") {
                extract_tool_obj(value, &mut raw_paths);
            }
        }
        _ => return Vec::new(),
    }

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in raw_paths {
        if let Some(norm) = normalize_repo_path(&raw, worktree) {
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
struct TrackedTask {
    key: String,
    repo_canon: PathBuf,
    worktree: PathBuf,
    start_sha: String,
    run_id: i64,
    supported: bool,
    read_files: BTreeSet<String>,
}

#[derive(Default)]
struct TrackerState {
    tasks: HashMap<String, TrackedTask>,
    /// `(recipient_task_key, editor_task_key, rel_path)` already notified.
    notified: HashSet<(String, String, String)>,
    /// Per-recipient timestamps of queued overlap notes for rate limiting.
    rate_windows: HashMap<String, VecDeque<Instant>>,
}

/// Process-local runtime tracker for same-host swarm awareness.
#[derive(Default)]
pub struct SwarmTracker {
    state: Mutex<TrackerState>,
}

impl SwarmTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a task run for overlap tracking. Records a `swarm_unsupported`
    /// event once per run when the provider lacks read-path events.
    pub fn register_run(
        &self,
        db: &Db,
        key: &str,
        repo: &Path,
        worktree: &Path,
        run_id: i64,
        provider: &Provider,
    ) {
        let support = read_path_support(provider);
        let repo_canon = canon_path(repo);
        let start_sha = git_head_sha(worktree).unwrap_or_default();

        if let ReadPathSupport::Unsupported(reason) = support {
            tracing::info!(
                task = %key,
                provider = %provider.name,
                kind = %provider.kind,
                reason,
                "swarm awareness: provider read-path events unsupported"
            );
            let detail = json!({
                "type": UNSUPPORTED_EVENT,
                "status": "unsupported",
                "provider": provider.name,
                "kind": provider.kind,
                "reason": reason,
            });
            db.insert_event(run_id, UNSUPPORTED_EVENT, &detail.to_string())
                .or_log("db.insert_event");
        }

        let mut st = crate::util::lock_or_recover(&self.state);
        if let Some(existing) = st.tasks.get_mut(key) {
            let same_repo = existing.repo_canon == repo_canon;
            let same_wt = existing.worktree == worktree;
            existing.repo_canon = repo_canon;
            existing.worktree = worktree.to_path_buf();
            if !same_wt || existing.start_sha.is_empty() {
                existing.start_sha = start_sha;
            }
            existing.run_id = run_id;
            existing.supported = support.is_supported();
            if !same_repo {
                existing.read_files.clear();
            }
        } else {
            st.tasks.insert(
                key.to_string(),
                TrackedTask {
                    key: key.to_string(),
                    repo_canon,
                    worktree: worktree.to_path_buf(),
                    start_sha,
                    run_id,
                    supported: support.is_supported(),
                    read_files: BTreeSet::new(),
                },
            );
        }
    }

    /// Record any file read paths found in a parsed stream-json event for `key`.
    pub fn observe_json(&self, key: &str, kind: &str, value: &Value, worktree: &Path) {
        let supported = {
            let st = crate::util::lock_or_recover(&self.state);
            st.tasks.get(key).is_some_and(|t| t.supported)
        };
        if !supported {
            return;
        }
        let paths = extract_read_paths(kind, value, worktree);
        if paths.is_empty() {
            return;
        }
        let mut st = crate::util::lock_or_recover(&self.state);
        if let Some(entry) = st.tasks.get_mut(key) {
            for p in paths {
                entry.read_files.insert(p);
            }
        }
    }

    /// Snapshot read paths recorded for `key` (sorted).
    pub fn read_files_for(&self, key: &str) -> Vec<String> {
        let st = crate::util::lock_or_recover(&self.state);
        st.tasks
            .get(key)
            .map(|t| t.read_files.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Drop tracking state for `key` once it is no longer running or queued
    /// (keeps state across multi-turn resumes while `queued` -> `running`).
    pub fn prune_if_settled(&self, db: &Db, key: &str) {
        let active = db
            .get_task(key)
            .ok()
            .flatten()
            .is_some_and(|t| matches!(t.status.as_str(), "running" | "queued"));
        if active {
            return;
        }
        let mut st = crate::util::lock_or_recover(&self.state);
        st.tasks.remove(key);
        st.rate_windows.remove(key);
        let live: HashSet<String> = st.tasks.keys().cloned().collect();
        st.notified
            .retain(|(recip, editor, _)| live.contains(recip) || live.contains(editor));
    }

    /// Check deduplication (`(recipient, editor, path)`) and per-recipient rate
    /// limit (`max_notes` within `rate_limit`). Records the delivery when allowed.
    pub(crate) fn allow_overlap_note(
        &self,
        recipient: &str,
        editor: &str,
        path: &str,
        rate_limit: Duration,
        max_notes: u32,
        now: Instant,
    ) -> bool {
        let mut st = crate::util::lock_or_recover(&self.state);
        let pair = (recipient.to_string(), editor.to_string(), path.to_string());
        if st.notified.contains(&pair) {
            return false;
        }
        let window = st.rate_windows.entry(recipient.to_string()).or_default();
        while let Some(&front) = window.front() {
            if now.saturating_duration_since(front) >= rate_limit {
                window.pop_front();
            } else {
                break;
            }
        }
        if window.len() >= max_notes as usize {
            return false;
        }
        window.push_back(now);
        st.notified.insert(pair);
        true
    }

    fn snapshot_tasks(&self) -> Vec<TrackedTask> {
        let st = crate::util::lock_or_recover(&self.state);
        st.tasks.values().cloned().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangedFile {
    pub path: String,
    pub stat: String,
    pub untracked: bool,
}

pub(crate) fn canon_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn run_git(worktree: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(worktree).args(args).stdin(Stdio::null());
    let out = crate::util::output_with_timeout(&mut cmd, GIT_TIMEOUT).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn git_head_sha(worktree: &Path) -> Option<String> {
    let s = run_git(worktree, &["rev-parse", "HEAD"])?;
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn common_base_sha(
    editor_wt: &Path,
    recip_wt: &Path,
    editor_start: &str,
    recip_start: &str,
) -> Option<String> {
    let recip_ref = git_head_sha(recip_wt)
        .or_else(|| (!recip_start.is_empty()).then(|| recip_start.to_string()));
    if let Some(r) = recip_ref.as_deref() {
        if let Some(mb) = run_git(editor_wt, &["merge-base", "HEAD", r]) {
            let t = mb.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    if !editor_start.is_empty() {
        return Some(editor_start.to_string());
    }
    git_head_sha(editor_wt)
}

/// Files changed in `worktree` relative to `base_sha` (committed + staged +
/// unstaged + untracked excluding `.atr/`).
pub(crate) fn changed_files_against_base(worktree: &Path, base_sha: &str) -> Vec<ChangedFile> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(raw) = run_git(
        worktree,
        &["diff", "--no-renames", "--numstat", "-z", base_sha],
    ) {
        for rec in raw.split('\0') {
            if rec.is_empty() {
                continue;
            }
            let mut parts = rec.splitn(3, '\t');
            let Some(added) = parts.next() else {
                continue;
            };
            let Some(deleted) = parts.next() else {
                continue;
            };
            let Some(path) = parts.next() else {
                continue;
            };
            let path = path.trim();
            if path.is_empty() || path == ".atr" || path.starts_with(".atr/") {
                continue;
            }
            let stat = if added == "-" || deleted == "-" {
                "binary".to_string()
            } else {
                format!("+{added} -{deleted}")
            };
            if seen.insert(path.to_string()) {
                out.push(ChangedFile {
                    path: path.to_string(),
                    stat,
                    untracked: false,
                });
            }
        }
    }
    if let Some(raw) = run_git(
        worktree,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    ) {
        for path in raw.split('\0') {
            let p = path.trim();
            if p.is_empty() || p == ".atr" || p.starts_with(".atr/") {
                continue;
            }
            if seen.insert(p.to_string()) {
                out.push(ChangedFile {
                    path: p.to_string(),
                    stat: "new file".to_string(),
                    untracked: true,
                });
            }
        }
    }
    out
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b':' | b'@')
        })
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

pub(crate) fn format_overlap_note(
    editor_key: &str,
    editor_worktree: &Path,
    base_sha: &str,
    changed: &ChangedFile,
) -> String {
    let base_short = &base_sha[..base_sha.len().min(12)];
    let wt_q = shell_quote(&editor_worktree.display().to_string());
    let path_q = shell_quote(&changed.path);
    let diff_cmd = if changed.untracked {
        format!("git -C {wt_q} diff --no-index -- /dev/null {path_q}")
    } else {
        format!("git -C {wt_q} diff {base_short} -- {path_q}")
    };
    format!(
        "[swarm awareness] Parallel task `{editor_key}` changed `{}` (which you already read): {}.\nInspect diff: `{diff_cmd}`\nYou may ignore this note if it does not affect your work. To message that task: `atr message {} --body \"...\"`.",
        changed.path,
        changed.stat,
        shell_quote(editor_key)
    )
}

fn task_is_active_for_overlap(shared: &Shared, key: &str) -> bool {
    if crate::util::lock_or_recover(&shared.run.inflight).contains_key(key) {
        return true;
    }
    shared
        .db
        .get_task(key)
        .ok()
        .flatten()
        .is_some_and(|t| matches!(t.status.as_str(), "running" | "queued"))
}

/// Synchronous overlap check across active tracked tasks (all repos, or one).
/// Returns the number of overlap notes queued.
pub fn check_overlaps_sync(shared: &Shared, only_repo: Option<&Path>) -> usize {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    if !cfg.swarm_awareness.enabled {
        return 0;
    }
    let only_canon = only_repo.map(canon_path);
    let tracked = shared.caches.swarm.snapshot_tasks();
    if tracked.len() < 2 {
        return 0;
    }

    let mut by_repo: HashMap<PathBuf, Vec<TrackedTask>> = HashMap::new();
    for entry in tracked {
        if let Some(want) = only_canon.as_deref() {
            if entry.repo_canon != want {
                continue;
            }
        }
        if !task_is_active_for_overlap(shared, &entry.key) {
            continue;
        }
        let Ok(Some(task)) = shared.db.get_task(&entry.key) else {
            continue;
        };
        let ws = WorkspaceKind::parse(&task.workspace_kind).unwrap_or(WorkspaceKind::Git);
        if !eligible_for_swarm(&cfg, &task, ws) {
            continue;
        }
        by_repo
            .entry(entry.repo_canon.clone())
            .or_default()
            .push(entry);
    }

    let mut queued = 0usize;
    let now = Instant::now();
    for (_repo, mut group) in by_repo {
        if group.len() < 2 {
            continue;
        }
        group.sort_by(|a, b| a.key.cmp(&b.key));
        let mut diff_cache: HashMap<(PathBuf, String), Vec<ChangedFile>> = HashMap::new();

        for editor in &group {
            if !editor.worktree.exists() {
                continue;
            }
            for recip in &group {
                if recip.key == editor.key
                    || !recip.supported
                    || recip.read_files.is_empty()
                    || recip.worktree == editor.worktree
                {
                    continue;
                }
                let Some(base) = common_base_sha(
                    &editor.worktree,
                    &recip.worktree,
                    &editor.start_sha,
                    &recip.start_sha,
                ) else {
                    continue;
                };
                let cache_key = (editor.worktree.clone(), base.clone());
                let changed = diff_cache
                    .entry(cache_key)
                    .or_insert_with(|| changed_files_against_base(&editor.worktree, &base));
                for file in changed.iter() {
                    if !recip.read_files.contains(&file.path) {
                        continue;
                    }
                    if !shared.caches.swarm.allow_overlap_note(
                        &recip.key,
                        &editor.key,
                        &file.path,
                        cfg.swarm_awareness.rate_limit,
                        cfg.swarm_awareness.max_notes,
                        now,
                    ) {
                        continue;
                    }
                    let note = format_overlap_note(&editor.key, &editor.worktree, &base, file);
                    match shared.db.enqueue_message(&recip.key, &note, OVERLAP_SOURCE) {
                        Ok(msg_id) => {
                            queued += 1;
                            let detail = json!({
                                "type": OVERLAP_EVENT,
                                "editor": editor.key,
                                "recipient": recip.key,
                                "path": file.path,
                                "stat": file.stat,
                                "message_id": msg_id,
                            });
                            shared
                                .db
                                .insert_event(recip.run_id, OVERLAP_EVENT, &detail.to_string())
                                .or_log("db.insert_event");
                            tracing::info!(
                                recipient = %recip.key,
                                editor = %editor.key,
                                path = %file.path,
                                stat = %file.stat,
                                "swarm awareness: queued overlap note for next turn"
                            );
                            shared.run.kick.notify_waiters();
                        }
                        Err(e) => {
                            tracing::warn!(
                                recipient = %recip.key,
                                editor = %editor.key,
                                "swarm awareness: failed to queue overlap note: {e:#}"
                            );
                        }
                    }
                }
            }
        }
    }
    queued
}

/// Async wrapper running [`check_overlaps_sync`] on a blocking thread.
pub async fn check_overlaps(shared: &Arc<Shared>) -> usize {
    let sh = Arc::clone(shared);
    tokio::task::spawn_blocking(move || check_overlaps_sync(&sh, None))
        .await
        .unwrap_or(0)
}

/// Async wrapper checking overlaps for one repo (called at turn boundaries).
pub async fn check_overlaps_for_repo(shared: &Arc<Shared>, repo: &Path) -> usize {
    let sh = Arc::clone(shared);
    let repo = repo.to_path_buf();
    tokio::task::spawn_blocking(move || check_overlaps_sync(&sh, Some(&repo)))
        .await
        .unwrap_or(0)
}

/// Periodic timer loop spawned by `atr serve` (and `serve_background`).
pub async fn awareness_loop(shared: Arc<Shared>) {
    loop {
        let (enabled, interval) = {
            let cfg = crate::util::read_or_recover(&shared.config);
            (
                cfg.swarm_awareness.enabled,
                cfg.swarm_awareness.check_interval,
            )
        };
        let wait = if enabled {
            interval
        } else {
            Duration::from_secs(2)
        };
        tokio::time::sleep(wait).await;
        if enabled {
            let _ = check_overlaps(&shared).await;
        }
    }
}

/// Request to send a task-to-task message.
#[derive(Debug, Clone)]
pub struct TaskMessageRequest {
    pub from_key: String,
    pub to_key: Option<String>,
    pub broadcast: bool,
    pub message: String,
}

/// Delivery receipt returned by [`send_task_message`].
#[derive(Debug, Clone, Serialize)]
pub struct TaskMessageReceipt {
    pub ok: bool,
    pub from: String,
    pub broadcast: bool,
    pub delivered: Vec<String>,
    pub message_ids: Vec<i64>,
}

fn task_repo_canon(cfg: &Config, task: &Task) -> Option<PathBuf> {
    let ws = WorkspaceKind::parse(&task.workspace_kind).unwrap_or(WorkspaceKind::Git);
    if ws != WorkspaceKind::Git {
        return None;
    }
    if let Some(r) = task
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(canon_path(Path::new(r)));
    }
    if let Some(entry) = cfg.repo_for_task(task) {
        return Some(canon_path(&entry.path));
    }
    if !cfg.repo_path.as_os_str().is_empty() {
        return Some(canon_path(&cfg.repo_path));
    }
    None
}

fn task_is_running_now(shared: &Shared, task: &Task) -> bool {
    crate::util::lock_or_recover(&shared.run.inflight).contains_key(&task.key)
        || task.status == "running"
}

fn latest_run_id_for(db: &Db, key: &str) -> Option<i64> {
    if let Ok(Some(open)) = db.open_run_for_task(key) {
        return Some(open);
    }
    db.list_runs(Some(key))
        .ok()
        .and_then(|runs| runs.last().map(|r| r.id))
}

/// Send a task-to-task message from a running task to one running peer or all
/// running peers on the same repo. Uses the existing `messages` queue (same as
/// `steer_task`), never interrupts a live turn, and logs on both tasks.
pub fn send_task_message(shared: &Shared, req: TaskMessageRequest) -> Result<TaskMessageReceipt> {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    if !cfg.swarm_awareness.enabled {
        bail!("swarm awareness is disabled (set [swarm_awareness] enabled = true)");
    }
    let from_key = req.from_key.trim().to_string();
    if from_key.is_empty() {
        bail!(
            "missing sender task key (pass --from / from, or run inside a task with ATR_TASK_KEY)"
        );
    }
    let body = req.message.trim();
    if body.is_empty() {
        bail!("message is empty");
    }
    if body.len() as u64 > cfg.max_prompt_bytes {
        bail!(
            "message is {} bytes (max_prompt_bytes is {})",
            body.len(),
            cfg.max_prompt_bytes
        );
    }

    let Some(from_task) = shared.db.get_task(&from_key)? else {
        bail!("unknown sender task {from_key}");
    };
    if !task_is_running_now(shared, &from_task) {
        bail!(
            "sender task {from_key} is not running (status: {})",
            from_task.status
        );
    }
    if opted_out(&cfg, &from_task) {
        bail!("sender task {from_key} opted out of swarm awareness");
    }
    let Some(from_repo) = task_repo_canon(&cfg, &from_task) else {
        bail!("sender task {from_key} is not attached to a git repo");
    };

    let to_trimmed = req
        .to_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let broadcast = req.broadcast || matches!(to_trimmed, Some("*" | "all"));

    let recipients: Vec<Task> = if broadcast {
        let mut peers: Vec<Task> = shared
            .db
            .list_tasks()?
            .into_iter()
            .filter(|t| {
                t.key != from_key
                    && t.shadow == from_task.shadow
                    && !opted_out(&cfg, t)
                    && !crate::telegram::is_assistant_key(&t.key)
                    && !crate::tui::is_tui_key(&t.key)
                    && !matches!(
                        t.role.as_str(),
                        "arm" | "compare" | "parent" | "reflect" | "plan"
                    )
                    && task_is_running_now(shared, t)
                    && task_repo_canon(&cfg, t).as_deref() == Some(from_repo.as_path())
            })
            .collect();
        peers.sort_by(|a, b| a.key.cmp(&b.key));
        peers
    } else {
        let Some(to_key) = to_trimmed else {
            bail!("missing target task key (pass target key or broadcast=true)");
        };
        if to_key == from_key {
            bail!("cannot send a task-to-task message to self ({from_key})");
        }
        let Some(to_task) = shared.db.get_task(to_key)? else {
            bail!("unknown task {to_key}");
        };
        if to_task.shadow != from_task.shadow
            || task_repo_canon(&cfg, &to_task).as_deref() != Some(from_repo.as_path())
        {
            bail!("task {to_key} is not on the same repo as {from_key}");
        }
        if !task_is_running_now(shared, &to_task) {
            bail!("task {to_key} is not running (status: {})", to_task.status);
        }
        if opted_out(&cfg, &to_task) {
            bail!("task {to_key} opted out of swarm awareness");
        }
        vec![to_task]
    };

    let header = if broadcast {
        format!("[swarm broadcast from `{from_key}`]")
    } else {
        format!("[swarm message from `{from_key}`]")
    };
    let queued_body = format!("{header} {body}");
    let source = format!("swarm:{from_key}");
    let sender_run = latest_run_id_for(&shared.db, &from_key);

    let mut delivered = Vec::with_capacity(recipients.len());
    let mut message_ids = Vec::with_capacity(recipients.len());
    for recip in &recipients {
        let msg_id = shared
            .db
            .enqueue_message(&recip.key, &queued_body, &source)?;
        delivered.push(recip.key.clone());
        message_ids.push(msg_id);

        if let Some(rid) = latest_run_id_for(&shared.db, &recip.key) {
            let ev = json!({
                "type": MESSAGE_IN_EVENT,
                "from": from_key,
                "to": recip.key,
                "broadcast": broadcast,
                "body": body,
                "message_id": msg_id,
            });
            shared
                .db
                .insert_event(rid, MESSAGE_IN_EVENT, &ev.to_string())
                .or_log("db.insert_event");
        }
        if let Some(sid) = sender_run {
            let ev = json!({
                "type": MESSAGE_OUT_EVENT,
                "from": from_key,
                "to": recip.key,
                "broadcast": broadcast,
                "body": body,
                "message_id": msg_id,
            });
            shared
                .db
                .insert_event(sid, MESSAGE_OUT_EVENT, &ev.to_string())
                .or_log("db.insert_event");
        }
    }

    if broadcast && recipients.is_empty() {
        if let Some(sid) = sender_run {
            let ev = json!({
                "type": MESSAGE_OUT_EVENT,
                "from": from_key,
                "to": "*",
                "broadcast": true,
                "body": body,
                "delivered": [],
            });
            shared
                .db
                .insert_event(sid, MESSAGE_OUT_EVENT, &ev.to_string())
                .or_log("db.insert_event");
        }
    }

    if !delivered.is_empty() {
        tracing::info!(
            from = %from_key,
            broadcast,
            delivered = ?delivered,
            "swarm awareness: queued task-to-task message"
        );
        shared.run.kick.notify_waiters();
    }

    Ok(TaskMessageReceipt {
        ok: true,
        from: from_key,
        broadcast,
        delivered,
        message_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_provider(kind: &str) -> Provider {
        let raw_text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "/tmp/s.db"
worktree_root = "/tmp/wt"
repo_path = "/tmp/repo"
system_prompt_file = "/tmp/sys.md"
[[provider]]
name = "{kind}"
kind = "{kind}"
cli = "/bin/true"
model = "m"
"#
        );
        let cfg = crate::config::parse_config_toml(&raw_text).unwrap();
        cfg.providers.into_iter().next().unwrap()
    }

    #[test]
    fn provider_read_path_support_classification() {
        assert_eq!(
            read_path_support(&stub_provider("claude")),
            ReadPathSupport::Supported
        );
        assert_eq!(
            read_path_support(&stub_provider("grok")),
            ReadPathSupport::Supported
        );
        assert_eq!(
            read_path_support(&stub_provider("agy")),
            ReadPathSupport::Supported
        );
        assert_eq!(
            read_path_support(&stub_provider("opencode")),
            ReadPathSupport::Supported
        );
        assert_eq!(
            read_path_support(&stub_provider("gemini")),
            ReadPathSupport::Supported
        );
        assert!(!read_path_support(&stub_provider("codex")).is_supported());
        assert!(!read_path_support(&stub_provider("cursor")).is_supported());

        let mut claude_text = stub_provider("claude");
        claude_text.extra_args = vec!["--output-format".into(), "text".into()];
        assert!(!read_path_support(&claude_text).is_supported());

        let mut grok_plain = stub_provider("grok");
        grok_plain.extra_args = vec!["--output-format=plain".into()];
        assert!(!read_path_support(&grok_plain).is_supported());
    }

    #[test]
    fn extract_read_paths_claude_grok_agy_opencode_gemini_and_codex() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path();
        std::fs::create_dir_all(wt.join("src")).unwrap();
        std::fs::write(wt.join("src/lib.rs"), "fn main() {}\n").unwrap();

        let claude_ev = json!({
            "type": "assistant",
            "message": {
                "content": [
                    {"type": "tool_use", "name": "Read", "input": {"file_path": wt.join("src/lib.rs").display().to_string()}},
                    {"type": "tool_use", "name": "Bash", "input": {"command": "ls"}},
                    {"type": "tool_use", "name": "Read", "input": {"file_path": "/etc/hosts"}}
                ]
            }
        });
        assert_eq!(
            extract_read_paths("claude", &claude_ev, wt),
            vec!["src/lib.rs"]
        );

        let grok_ev = json!({
            "type": "tool_call",
            "name": "read_file",
            "arguments": "{\"path\": \"./src/lib.rs\"}"
        });
        assert_eq!(extract_read_paths("grok", &grok_ev, wt), vec!["src/lib.rs"]);

        let grok_acp = json!({
            "type": "tool_call",
            "kind": "read",
            "locations": [{"path": wt.join("src/lib.rs").display().to_string()}]
        });
        assert_eq!(
            extract_read_paths("grok", &grok_acp, wt),
            vec!["src/lib.rs"]
        );

        let agy_ev = json!({
            "event": "step_update",
            "step_update": {
                "step_type": "tool",
                "tool_name": "read_file",
                "tool_info": {
                    "name": "read_file",
                    "parameters": {"Path": wt.join("src/lib.rs").display().to_string()}
                }
            }
        });
        assert_eq!(extract_read_paths("agy", &agy_ev, wt), vec!["src/lib.rs"]);

        let oc_ev = json!({
            "type": "tool_use",
            "part": {
                "type": "tool",
                "tool": "read",
                "state": {"input": {"filePath": "src/lib.rs"}}
            }
        });
        assert_eq!(
            extract_read_paths("opencode", &oc_ev, wt),
            vec!["src/lib.rs"]
        );

        let gemini_ev = json!({
            "type": "tool_use",
            "tool_name": "read_many_files",
            "parameters": {"paths": ["src/lib.rs", ".git/config", "../outside.txt"]}
        });
        assert_eq!(
            extract_read_paths("gemini", &gemini_ev, wt),
            vec!["src/lib.rs"]
        );

        // Unsupported kind extracts nothing even if payload resembles tool_use.
        assert!(extract_read_paths("codex", &claude_ev, wt).is_empty());
        assert!(extract_read_paths("cursor", &grok_ev, wt).is_empty());
    }

    #[test]
    fn tracker_dedupes_pair_and_rate_limits_burst() {
        let tr = SwarmTracker::new();
        let t0 = Instant::now();
        let window = Duration::from_secs(60);

        assert!(tr.allow_overlap_note("t1", "t2", "src/a.rs", window, 2, t0));
        // Same (file, editor) pair is never notified twice.
        assert!(!tr.allow_overlap_note(
            "t1",
            "t2",
            "src/a.rs",
            window,
            2,
            t0 + Duration::from_secs(1)
        ));
        assert!(!tr.allow_overlap_note(
            "t1",
            "t2",
            "src/a.rs",
            window,
            2,
            t0 + Duration::from_secs(120)
        ));
        // Second distinct file within budget succeeds.
        assert!(tr.allow_overlap_note(
            "t1",
            "t2",
            "src/b.rs",
            window,
            2,
            t0 + Duration::from_secs(2)
        ));
        // Third distinct file inside the same window is rate-limited.
        assert!(!tr.allow_overlap_note(
            "t1",
            "t2",
            "src/c.rs",
            window,
            2,
            t0 + Duration::from_secs(3)
        ));
        // After the rate-limit window expires, a new file is allowed again.
        assert!(tr.allow_overlap_note(
            "t1",
            "t2",
            "src/c.rs",
            window,
            2,
            t0 + Duration::from_secs(65)
        ));
    }
}
