//! Proof-lane evidence monitoring for early stop on hard flow failures.
//!
//! Maestro proof runs write driver progress (such as `lanes.txt` and `flow.log`)
//! into configured `liveness_paths` or evidence directories mentioned in the
//! prompt/output. When the driver records a hard stop (`stopped on <flow>`),
//! atr terminates the CLI after a short grace period instead of letting the
//! agent loop until `run_timeout`.

use crate::db::Task;
use ring::digest::{Context, SHA256};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Grace period after detecting a hard flow failure before atr terminates the CLI,
/// giving the agent a brief window to stop and summarize on its own.
pub const DEFAULT_STOP_GRACE: Duration = Duration::from_secs(60);

/// How often the runner polls proof evidence files.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);

const MAX_WALK_DEPTH: u32 = 4;
const MAX_WALK_ENTRIES: u32 = 4000;
const MAX_LANES_BYTES: usize = 256 * 1024;
const MAX_FLOW_LOG_BYTES: usize = 64 * 1024;
const MAX_DYNAMIC_PATHS: usize = 32;
const MAX_EXCERPT_CHARS: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardFlowFailure {
    pub path: PathBuf,
    pub line: String,
    pub flow: String,
    pub flow_log_excerpt: Option<String>,
}

impl HardFlowFailure {
    /// Human-readable report for `task.result_text` and notifications.
    /// Line 1 is used by `status::failing_why`.
    pub fn format_report(&self) -> String {
        let mut out = format!(
            "proof hard flow failure: {}\nevidence: {}\nflow: {}",
            self.line,
            self.path.display(),
            self.flow
        );
        if let Some(excerpt) = &self.flow_log_excerpt {
            if !excerpt.is_empty() {
                out.push_str("\nflow.log: ");
                out.push_str(excerpt);
            }
        }
        out
    }

    pub fn event_json(&self) -> serde_json::Value {
        json!({
            "type": crate::config::PROOF_HARD_FAIL_OUTCOME,
            "flow": self.flow,
            "line": self.line,
            "path": self.path.display().to_string(),
            "flow_log": self.flow_log_excerpt,
        })
    }
}

#[derive(Debug, Clone)]
struct FileBaseline {
    len: u64,
    modified: Option<SystemTime>,
    hash: [u8; 32],
}

#[derive(Debug, Clone)]
pub struct ProofEvidenceWatch {
    initial_roots: Vec<(PathBuf, bool)>,
    dynamic_paths: Vec<PathBuf>,
    lane: Option<String>,
    issue: Option<i64>,
    started_at: SystemTime,
    baseline: HashMap<PathBuf, FileBaseline>,
}

impl ProofEvidenceWatch {
    pub fn new(task: &Task, worktree: &Path, liveness_paths: &[PathBuf], prompt: &str) -> Self {
        let (lane, issue) = task_lane_and_issue(task);
        let mut initial_roots: Vec<(PathBuf, bool)> = Vec::new();
        let mut seen_roots: HashSet<PathBuf> = HashSet::new();
        let mut push_root = |path: PathBuf, skip_meta: bool| {
            if path.as_os_str().is_empty() || !is_safe_evidence_root(&path) {
                return;
            }
            if seen_roots.insert(path.clone()) {
                initial_roots.push((path, skip_meta));
            }
        };
        for p in liveness_paths {
            push_root(p.clone(), false);
        }
        if !worktree.as_os_str().is_empty() {
            push_root(worktree.to_path_buf(), true);
        }
        for p in extract_evidence_paths(prompt) {
            push_root(p, false);
        }

        let started_at = SystemTime::now();
        let mut baseline = HashMap::new();
        for (root, skip_meta) in &initial_roots {
            for candidate in collect_lanes_files(root, *skip_meta, lane.as_deref(), issue) {
                if let Some(base) = snapshot_file(&candidate) {
                    baseline.insert(candidate, base);
                }
            }
        }

        Self {
            initial_roots,
            dynamic_paths: Vec::new(),
            lane,
            issue,
            started_at,
            baseline,
        }
    }

    /// Observe streamed CLI stdout/tool text for newly mentioned `lanes.txt` paths.
    pub fn observe_text(&mut self, text: &str) {
        if !text.contains("lanes.txt") || self.dynamic_paths.len() >= MAX_DYNAMIC_PATHS {
            return;
        }
        let home = std::env::var("HOME").ok();
        for path in extract_lanes_txt_paths(text, home.as_deref()) {
            if self.dynamic_paths.len() >= MAX_DYNAMIC_PATHS {
                break;
            }
            if !self.dynamic_paths.contains(&path) {
                self.dynamic_paths.push(path);
            }
        }
    }

    /// Poll watched evidence files for a newly recorded hard flow failure.
    pub fn poll(&self) -> Option<HardFlowFailure> {
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut candidates: Vec<(Option<SystemTime>, PathBuf, bool)> = Vec::new();

        for (root, skip_meta) in &self.initial_roots {
            for path in collect_lanes_files(root, *skip_meta, self.lane.as_deref(), self.issue) {
                if !dir_matches_task(&path, self.lane.as_deref(), self.issue) {
                    continue;
                }
                if seen.insert(path.clone()) {
                    let mtime = std::fs::metadata(&path)
                        .ok()
                        .and_then(|m| m.modified().ok());
                    candidates.push((mtime, path, false));
                }
            }
        }
        for path in &self.dynamic_paths {
            if !dir_matches_task(path, self.lane.as_deref(), self.issue) {
                continue;
            }
            if seen.insert(path.clone()) {
                let mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
                candidates.push((mtime, path.clone(), true));
            }
        }

        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        for (_, path, is_dynamic) in candidates {
            let Some(content) = self.read_new_content(&path, is_dynamic) else {
                continue;
            };
            for raw_line in content.lines() {
                if let Some((flow, line)) =
                    parse_hard_flow_failure_line(raw_line, self.lane.as_deref())
                {
                    let flow_log_excerpt = find_flow_log_excerpt(path.parent(), &flow);
                    return Some(HardFlowFailure {
                        path,
                        line,
                        flow,
                        flow_log_excerpt,
                    });
                }
            }
        }
        None
    }

    fn read_new_content(&self, path: &Path, is_dynamic: bool) -> Option<String> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        let len = meta.len();
        let modified = meta.modified().ok();
        if let Some(base) = self.baseline.get(path) {
            if len > base.len {
                return read_tail_range(path, base.len, len, MAX_LANES_BYTES);
            }
            if len == base.len && modified == base.modified {
                return None;
            }
            let tail = read_tail_bytes(path, len, MAX_LANES_BYTES)?;
            if sha256_bytes(&tail) == base.hash {
                return None;
            }
            return Some(String::from_utf8_lossy(&tail).into_owned());
        }

        if is_dynamic {
            let cutoff = self
                .started_at
                .checked_sub(Duration::from_secs(2))
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let mtime = modified?;
            if mtime < cutoff {
                return None;
            }
        }
        let tail = read_tail_bytes(path, len, MAX_LANES_BYTES)?;
        Some(String::from_utf8_lossy(&tail).into_owned())
    }
}

/// True when a `lanes.txt` of this task's lane under `roots` was written at
/// or after `since`.
pub fn fresh_lanes(roots: &[PathBuf], task: &Task, since: SystemTime) -> bool {
    let (lane, issue) = task_lane_and_issue(task);
    roots
        .iter()
        .filter(|r| is_safe_evidence_root(r))
        .flat_map(|r| collect_lanes_files(r, false, lane.as_deref(), issue))
        .any(|p| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .is_ok_and(|m| m >= since)
        })
}

fn task_lane_and_issue(task: &Task) -> (Option<String>, Option<i64>) {
    if let Some(parsed) = crate::hub::parse_proof_lane_key(&task.key) {
        return (Some(parsed.lane.to_string()), Some(parsed.issue));
    }
    let lower = task.key.to_ascii_lowercase();
    let lane = if lower.ends_with("-android") || lower.contains("-android-") {
        Some("android".to_string())
    } else if lower.ends_with("-ios") || lower.contains("-ios-") {
        Some("ios".to_string())
    } else {
        None
    };
    (lane, task.issue)
}

fn snapshot_file(path: &Path) -> Option<FileBaseline> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    let modified = meta.modified().ok();
    let tail = read_tail_bytes(path, len, MAX_LANES_BYTES)?;
    Some(FileBaseline {
        len,
        modified,
        hash: sha256_bytes(&tail),
    })
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut ctx = Context::new(&SHA256);
    ctx.update(bytes);
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn read_tail_bytes(path: &Path, len: u64, max_bytes: usize) -> Option<Vec<u8>> {
    read_tail_range_bytes(path, 0, len, max_bytes)
}

fn read_tail_range(path: &Path, start: u64, len: u64, max_bytes: usize) -> Option<String> {
    let bytes = read_tail_range_bytes(path, start, len, max_bytes)?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_tail_range_bytes(path: &Path, start: u64, len: u64, max_bytes: usize) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let cap = max_bytes as u64;
    let offset = if len.saturating_sub(start) > cap {
        len.saturating_sub(cap)
    } else {
        start
    };
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).ok()?;
    }
    let to_read = len.saturating_sub(offset).min(cap) as usize;
    let mut buf = Vec::with_capacity(to_read);
    file.take(to_read as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn is_safe_evidence_root(path: &Path) -> bool {
    if !path.is_absolute() || path == Path::new("/") {
        return false;
    }
    if let Ok(home) = std::env::var("HOME") {
        let home_path = Path::new(&home);
        if path == home_path {
            return false;
        }
    }
    let normal_count = path
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    normal_count >= 2
}

fn expand_home_token(raw: &str, home: Option<&str>) -> Option<PathBuf> {
    let trimmed = raw
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | ':'
            )
        })
        .trim_end_matches('\\');
    if trimmed.is_empty() {
        return None;
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Some(h) = home.filter(|s| !s.is_empty()) {
            format!("{}/{rest}", h.trim_end_matches('/'))
        } else {
            shellexpand::tilde(trimmed).into_owned()
        }
    } else if let Some(rest) = trimmed
        .strip_prefix("$HOME/")
        .or_else(|| trimmed.strip_prefix("${HOME}/"))
    {
        let h = home.filter(|s| !s.is_empty())?;
        format!("{}/{rest}", h.trim_end_matches('/'))
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        return None;
    };
    let path = PathBuf::from(expanded);
    is_safe_evidence_root(&path).then_some(path)
}

fn line_mentions_evidence(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("lanes.txt") || lower.contains("evidence") || lower.contains("-qa") {
        return true;
    }
    // Match `E-<digits>-` (case-insensitive)
    let bytes = lower.as_bytes();
    for (i, win) in bytes.windows(2).enumerate() {
        if win == b"e-" {
            let boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > i + 2 && j < bytes.len() && bytes[j] == b'-' {
                    return true;
                }
            }
        }
    }
    false
}

fn extract_evidence_paths(prompt: &str) -> Vec<PathBuf> {
    let home = std::env::var("HOME").ok();
    let mut out = Vec::new();
    for line in prompt.lines() {
        let context_hit = line_mentions_evidence(line);
        for tok in line.split_whitespace() {
            let clean = tok.trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | ':'
                )
            });
            let is_path_tok = clean.starts_with("~/")
                || clean.starts_with("$HOME/")
                || clean.starts_with("${HOME}/")
                || clean.starts_with('/');
            if !is_path_tok {
                continue;
            }
            let is_lanes = clean.ends_with("/lanes.txt") || clean.ends_with("lanes.txt");
            if !is_lanes && !context_hit {
                continue;
            }
            if let Some(p) = expand_home_token(clean, home.as_deref()) {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

fn extract_lanes_txt_paths(text: &str, home: Option<&str>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    // Unescape common JSON string escapes so paths inside stream-json tool calls parse cleanly.
    let normalized = text.replace("\\\"", "\"").replace("\\n", " ");
    for tok in normalized.split(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | ',' | ';' | '(' | ')')
    }) {
        if !tok.ends_with("/lanes.txt") {
            continue;
        }
        if let Some(p) = expand_home_token(tok, home) {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

fn dir_name_matches_task(name: &str, lane: Option<&str>, issue: Option<i64>) -> bool {
    let lower = name.to_ascii_lowercase();
    if let Some(want_lane) = lane {
        if want_lane.eq_ignore_ascii_case("android") && lower.ends_with("-ios") {
            return false;
        }
        if want_lane.eq_ignore_ascii_case("ios") && lower.ends_with("-android") {
            return false;
        }
    }
    if let Some(want_issue) = issue {
        if let Some(rest) = lower.strip_prefix("e-") {
            let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits_len > 0 {
                let after = rest.as_bytes().get(digits_len).copied();
                if after.is_none() || after == Some(b'-') {
                    if let Ok(found) = rest[..digits_len].parse::<i64>() {
                        if found != want_issue {
                            return false;
                        }
                    }
                }
            }
        }
    }
    true
}

fn dir_matches_task(path: &Path, lane: Option<&str>, issue: Option<i64>) -> bool {
    let Some(parent) = path.parent() else {
        return true;
    };
    let Some(name) = parent.file_name().and_then(|n| n.to_str()) else {
        return true;
    };
    dir_name_matches_task(name, lane, issue)
}

fn collect_lanes_files(
    root: &Path,
    skip_worktree_meta: bool,
    lane: Option<&str>,
    issue: Option<i64>,
) -> Vec<PathBuf> {
    fn walk(
        dir: &Path,
        depth: u32,
        left: &mut u32,
        skip_worktree_meta: bool,
        lane: Option<&str>,
        issue: Option<i64>,
        out: &mut Vec<PathBuf>,
    ) {
        if *left == 0 || depth > MAX_WALK_DEPTH {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for ent in rd.flatten() {
            if *left == 0 {
                return;
            }
            let name = ent.file_name();
            if skip_worktree_meta && depth == 0 && (name == ".git" || name == ".atr") {
                continue;
            }
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            *left = left.saturating_sub(1);
            if ft.is_file() {
                if name == "lanes.txt" {
                    let p = ent.path();
                    if dir_matches_task(&p, lane, issue) {
                        out.push(p);
                    }
                }
            } else if ft.is_dir() {
                if let Some(s) = name.to_str() {
                    if !dir_name_matches_task(s, lane, issue) {
                        continue;
                    }
                }
                walk(
                    &ent.path(),
                    depth + 1,
                    left,
                    skip_worktree_meta,
                    lane,
                    issue,
                    out,
                );
            }
        }
    }

    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() {
        return Vec::new();
    }
    if meta.is_file() {
        if root.file_name().is_some_and(|n| n == "lanes.txt") && dir_matches_task(root, lane, issue)
        {
            return vec![root.to_path_buf()];
        }
        return Vec::new();
    }
    if !meta.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut left = MAX_WALK_ENTRIES;
    walk(
        root,
        0,
        &mut left,
        skip_worktree_meta,
        lane,
        issue,
        &mut out,
    );
    out
}

/// Parse a `lanes.txt` line recording a hard stop (`stopped on <flow>`).
/// Returns `(flow, trimmed_line)`.
pub fn parse_hard_flow_failure_line(
    line: &str,
    expected_lane: Option<&str>,
) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rest = strip_leading_timestamps(trimmed);
    if let Some(first_tok) = rest.split_whitespace().next() {
        if first_tok.eq_ignore_ascii_case("ios") || first_tok.eq_ignore_ascii_case("android") {
            if let Some(want) = expected_lane {
                if !first_tok.eq_ignore_ascii_case(want) {
                    return None;
                }
            }
        }
    }
    let lower = rest.to_ascii_lowercase();
    let needle = "stopped on ";
    let mut search_from = 0;
    let mut match_end = None;
    while let Some(rel_idx) = lower[search_from..].find(needle) {
        let idx = search_from + rel_idx;
        let boundary = idx == 0
            || matches!(
                lower.as_bytes()[idx - 1],
                b' ' | b'\t' | b':' | b'-' | b'"' | b'\'' | b'['
            );
        if boundary {
            match_end = Some(idx + needle.len());
            break;
        }
        search_from = idx + needle.len();
    }
    let end = match_end?;
    let after = rest[end..].trim_start();
    let raw_flow = after.split_whitespace().next()?;
    let flow = raw_flow.trim_end_matches([',', ';', ':', ')', '"', '\'']);
    if flow.is_empty() || !flow.chars().any(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let remainder = &after[raw_flow.len()..];
    let has_pass = contains_word_ci(remainder, "pass");
    let has_fail = contains_word_ci(remainder, "fail");
    let has_nonzero_rc = contains_nonzero_rc(remainder);
    if has_pass && !has_fail && !has_nonzero_rc {
        return None;
    }
    Some((flow.to_string(), trimmed.to_string()))
}

fn strip_leading_timestamps(mut s: &str) -> &str {
    for _ in 0..2 {
        s = s.trim_start();
        if let Some(after_bracket) = s.strip_prefix('[') {
            if let Some(close) = after_bracket.find(']') {
                let inside = &after_bracket[..close];
                if looks_like_timestamp(inside) {
                    s = &after_bracket[close + 1..];
                    continue;
                }
            }
        }
        let Some(tok) = s.split_whitespace().next() else {
            break;
        };
        if looks_like_timestamp(tok) {
            s = &s[tok.len()..];
        } else {
            break;
        }
    }
    s.trim_start()
}

fn looks_like_timestamp(tok: &str) -> bool {
    let t = tok.trim();
    if t.len() < 5 {
        return false;
    }
    let bytes = t.as_bytes();
    // Matches `10:01:45Z`, `2026-12-02T10:01:45Z`, `2026-12-02`, `10:01:45.123+00:00`
    let has_digit = bytes.iter().any(|b| b.is_ascii_digit());
    let first_digit = bytes[0].is_ascii_digit();
    let sep = t.contains(':') || (t.len() == 10 && bytes[4] == b'-' && bytes[7] == b'-');
    let allowed = bytes.iter().all(|b| {
        b.is_ascii_digit() || matches!(b, b'-' | b':' | b'T' | b't' | b'Z' | b'z' | b'.' | b'+')
    });
    has_digit && first_digit && sep && allowed
}

fn contains_word_ci(text: &str, word: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let needle = word.to_ascii_lowercase();
    let mut from = 0;
    while let Some(rel) = lower[from..].find(&needle) {
        let start = from + rel;
        let end = start + needle.len();
        let before_ok = start == 0 || !lower.as_bytes()[start - 1].is_ascii_alphanumeric();
        let after_ok = end == lower.len() || !lower.as_bytes()[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        from = end;
    }
    false
}

fn contains_nonzero_rc(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    while let Some(rel) = lower[from..].find("rc=") {
        let start = from + rel;
        let before_ok = start == 0 || !lower.as_bytes()[start - 1].is_ascii_alphanumeric();
        let val_start = start + 3;
        if before_ok && val_start < lower.len() {
            let rest = &lower[val_start..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(code) = digits.parse::<i64>() {
                if code != 0 {
                    return true;
                }
            }
        }
        from = val_start;
    }
    false
}

fn find_flow_log_excerpt(dir: Option<&Path>, flow: &str) -> Option<String> {
    let dir = dir?;
    let direct = dir.join("flow.log");
    let log_path = if direct.is_file() {
        Some(direct)
    } else {
        let flow_dir_log = dir.join(flow).join("flow.log");
        if flow_dir_log.is_file() {
            Some(flow_dir_log)
        } else {
            newest_flow_log(dir)
        }
    }?;
    let meta = std::fs::metadata(&log_path).ok()?;
    let bytes = read_tail_bytes(&log_path, meta.len(), MAX_FLOW_LOG_BYTES)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut best: Option<(u8, usize, &str)> = None;
    for (idx, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let prio = if t.contains("Unknown Property:")
            || t.contains("SyntaxError")
            || t.contains("ParseError")
            || t.contains("Exception")
            || t.contains("Fatal")
        {
            2
        } else if t.contains("Error:")
            || t.contains("ERROR")
            || t.contains("FAILED")
            || t.contains("FAIL")
        {
            1
        } else {
            0
        };
        if prio == 0 {
            continue;
        }
        if best.is_none_or(|(bp, bi, _)| (prio, idx) > (bp, bi)) {
            best = Some((prio, idx, t));
        }
    }
    let chosen = best.map(|(_, _, s)| s)?;
    Some(clip_chars(chosen, MAX_EXCERPT_CHARS))
}

fn newest_flow_log(root: &Path) -> Option<PathBuf> {
    fn walk(
        dir: &Path,
        depth: u32,
        left: &mut u32,
        best: &mut Option<(Option<SystemTime>, PathBuf)>,
    ) {
        if *left == 0 || depth > 3 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for ent in rd.flatten() {
            if *left == 0 {
                return;
            }
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            *left = left.saturating_sub(1);
            if ft.is_file() {
                if ent.file_name() == "flow.log" {
                    let p = ent.path();
                    let mtime = ent.metadata().ok().and_then(|m| m.modified().ok());
                    if best.as_ref().is_none_or(|(bt, bp)| (mtime, &p) > (*bt, bp)) {
                        *best = Some((mtime, p));
                    }
                }
            } else if ft.is_dir() {
                walk(&ent.path(), depth + 1, left, best);
            }
        }
    }
    let mut left = 200;
    let mut best = None;
    walk(root, 0, &mut left, &mut best);
    best.map(|(_, p)| p)
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proof_task(key: &str, issue: Option<i64>) -> Task {
        Task {
            key: key.into(),
            issue,
            labels: "proof".into(),
            ..Default::default()
        }
    }

    #[test]
    fn parse_hard_flow_failure_line_matches_stop_and_ignores_non_stop() {
        assert_eq!(
            parse_hard_flow_failure_line(
                "android stopped on customer.smoke smoke FAIL rc=1",
                Some("android")
            ),
            Some((
                "customer.smoke".into(),
                "android stopped on customer.smoke smoke FAIL rc=1".into()
            ))
        );
        assert_eq!(
            parse_hard_flow_failure_line(
                "2026-12-02T10:01:45Z android stopped on customer.smoke smoke FAIL rc=1",
                Some("android")
            ),
            Some((
                "customer.smoke".into(),
                "2026-12-02T10:01:45Z android stopped on customer.smoke smoke FAIL rc=1".into()
            ))
        );
        assert_eq!(
            parse_hard_flow_failure_line("[10:01:45Z] stopped on provider.smoke rc=1", Some("ios")),
            Some((
                "provider.smoke".into(),
                "[10:01:45Z] stopped on provider.smoke rc=1".into()
            ))
        );
        assert_eq!(
            parse_hard_flow_failure_line("android drive start 09:57:47Z", Some("android")),
            None
        );
        assert_eq!(
            parse_hard_flow_failure_line(
                "ios stopped on customer.smoke smoke FAIL rc=1",
                Some("android")
            ),
            None
        );
        assert_eq!(
            parse_hard_flow_failure_line("android customer.messaging loop2 FAIL", Some("android")),
            None
        );
        assert_eq!(
            parse_hard_flow_failure_line("android stopped on customer.smoke PASS", Some("android")),
            None
        );
    }

    #[test]
    fn poll_detects_new_lanes_txt_with_flow_log_excerpt() {
        let dir = tempfile::tempdir().unwrap();
        let qa = dir.path().join("app-qa");
        let run_dir = qa.join("E-356-M1-0bb1067b-android");
        std::fs::create_dir_all(&run_dir).unwrap();

        let task = proof_task("app-repo-356-android", Some(356));
        let watch = ProofEvidenceWatch::new(&task, dir.path(), std::slice::from_ref(&qa), "");
        assert!(watch.poll().is_none());

        std::fs::write(
            run_dir.join("flow.log"),
            "Running customer.smoke...\nUnknown Property: visibilityPercentage in qa/e2e/maestro/flows/customer/smoke.yaml\n",
        )
        .unwrap();
        std::fs::write(
            run_dir.join("lanes.txt"),
            "android drive start 09:57:47Z\nandroid stopped on customer.smoke smoke FAIL rc=1\n",
        )
        .unwrap();

        let hit = watch.poll().expect("should detect hard stop");
        assert_eq!(hit.flow, "customer.smoke");
        assert_eq!(
            hit.line,
            "android stopped on customer.smoke smoke FAIL rc=1"
        );
        assert_eq!(
            hit.flow_log_excerpt.as_deref(),
            Some("Unknown Property: visibilityPercentage in qa/e2e/maestro/flows/customer/smoke.yaml")
        );
        let report = hit.format_report();
        assert!(report.starts_with("proof hard flow failure: android stopped on customer.smoke"));
        assert!(report.contains("flow.log: Unknown Property: visibilityPercentage"));
    }

    #[test]
    fn poll_ignores_baseline_and_detects_appended_stop_line() {
        let dir = tempfile::tempdir().unwrap();
        let qa = dir.path().join("app-qa");
        let run_dir = qa.join("E-356-M1-0bb1067b-android");
        std::fs::create_dir_all(&run_dir).unwrap();
        let lanes = run_dir.join("lanes.txt");
        std::fs::write(
            &lanes,
            "android stopped on old.flow FAIL rc=1\nandroid drive start 09:57:47Z\n",
        )
        .unwrap();

        let task = proof_task("app-repo-356-android", Some(356));
        let watch = ProofEvidenceWatch::new(&task, dir.path(), std::slice::from_ref(&qa), "");
        assert!(
            watch.poll().is_none(),
            "pre-existing baseline stop line must not trigger"
        );

        let mut prev = std::fs::read_to_string(&lanes).unwrap();
        prev.push_str("android stopped on customer.smoke smoke FAIL rc=1\n");
        std::fs::write(&lanes, prev).unwrap();

        let hit = watch.poll().expect("appended stop line must trigger");
        assert_eq!(hit.flow, "customer.smoke");
    }

    #[test]
    fn poll_isolates_by_lane_and_issue() {
        let dir = tempfile::tempdir().unwrap();
        let qa = dir.path().join("app-qa");
        let ios_dir = qa.join("E-356-HOSTA-0bb1067b-ios");
        let other_issue_dir = qa.join("E-357-M1-deadbeef-android");
        std::fs::create_dir_all(&ios_dir).unwrap();
        std::fs::create_dir_all(&other_issue_dir).unwrap();

        let task = proof_task("app-repo-356-android", Some(356));
        let watch = ProofEvidenceWatch::new(&task, dir.path(), std::slice::from_ref(&qa), "");

        std::fs::write(
            ios_dir.join("lanes.txt"),
            "ios stopped on customer.smoke smoke FAIL rc=1\n",
        )
        .unwrap();
        std::fs::write(
            other_issue_dir.join("lanes.txt"),
            "android stopped on customer.smoke smoke FAIL rc=1\n",
        )
        .unwrap();

        assert!(
            watch.poll().is_none(),
            "other lane and other issue dirs must be ignored"
        );
    }

    #[test]
    fn observe_text_discovers_dynamic_lanes_txt_path() {
        let dir = tempfile::tempdir().unwrap();
        let external = dir.path().join("custom-evidence").join("E-356-android");
        std::fs::create_dir_all(&external).unwrap();
        let lanes = external.join("lanes.txt");

        let task = proof_task("app-repo-356-android", Some(356));
        let mut watch = ProofEvidenceWatch::new(&task, dir.path(), &[], "");
        assert!(watch.poll().is_none());

        std::fs::write(
            &lanes,
            "android stopped on customer.smoke smoke FAIL rc=1\n",
        )
        .unwrap();
        let stream_line = format!(
            "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"name\":\"Bash\",\"input\":{{\"command\":\"cat {}\"}}}}]}}}}",
            lanes.display()
        );
        watch.observe_text(&stream_line);

        let hit = watch.poll().expect("dynamic lanes.txt should be detected");
        assert_eq!(hit.flow, "customer.smoke");
        assert_eq!(hit.path, lanes);
    }

    #[test]
    fn extract_evidence_paths_rejects_home_and_root() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/Users/test".into());
        let prompt = format!(
            "Check evidence at /\nCheck $HOME\nCheck ~\nCheck {home}\nCheck /tmp/app-qa/E-356-M1-0bb1067b-android/lanes.txt\n"
        );
        let paths = extract_evidence_paths(&prompt);
        assert!(!paths.contains(&PathBuf::from("/")));
        assert!(!paths.contains(&PathBuf::from(&home)));
        assert!(paths.contains(&PathBuf::from(
            "/tmp/app-qa/E-356-M1-0bb1067b-android/lanes.txt"
        )));
    }
}
