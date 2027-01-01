//! `[notify.tincan]`: push one task-status ping to an Agent Tincan teammate.
//!
//! Fire-and-forget. A hung or missing `tincan` binary never fails a run.

use crate::config::Config;
use crate::db::Task;
use crate::github_auth::redact_secrets;
use crate::notify::Event;
use crate::util::{git_capture, retry_exec_busy};
use anyhow::{bail, Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WARN_EVERY: Duration = Duration::from_secs(60);
const TINCAN_QUEUE_CAP: usize = 64;
const TINCAN_WORKERS: usize = 4;
static LAST_WARN: Mutex<Option<Instant>> = Mutex::new(None);
static TINCAN_TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<Box<dyn FnOnce() + Send>>> =
    std::sync::OnceLock::new();

fn notify_sender() -> &'static std::sync::mpsc::SyncSender<Box<dyn FnOnce() + Send>> {
    TINCAN_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Box<dyn FnOnce() + Send>>(TINCAN_QUEUE_CAP);
        let rx = std::sync::Arc::new(Mutex::new(rx));
        for i in 0..TINCAN_WORKERS {
            let rx = std::sync::Arc::clone(&rx);
            let _ = std::thread::Builder::new()
                .name(format!("tincan-notify-{i}"))
                .spawn(move || loop {
                    let job = {
                        let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recv()
                    };
                    match job {
                        Ok(f) => f(),
                        Err(_) => break,
                    }
                });
        }
        tx
    })
}

/// Fields copied off a task for one ping. Tests build this directly.
#[derive(Debug, Clone, Default)]
pub struct TincanTask {
    pub key: String,
    pub labels: String,
    pub repo: Option<String>,
    pub issue: Option<i64>,
    pub status: String,
    pub worktree: Option<String>,
    pub result_pr_url: String,
    /// Task-level owner. Wins over `[labels.*] notify_agent`.
    pub notify_agent: String,
    /// Tincan request id for `--about`. Empty omits the flag.
    pub about: String,
    /// Worker name when the hub sends a ping for a worker report. Empty for local tasks.
    pub worker: String,
}

impl TincanTask {
    pub fn from_task(t: &Task) -> Self {
        // Task rows have no tincan-owner / request-id columns yet. Routing
        // uses `[labels.*] notify_agent` then `default_agent`. `--about` is
        // omitted until intake stores a request id on the task.
        Self {
            key: t.key.clone(),
            labels: t.labels.clone(),
            repo: t.repo.clone(),
            issue: t.issue,
            status: t.status.clone(),
            worktree: t.worktree.clone(),
            result_pr_url: t.result_pr_url.clone(),
            notify_agent: String::new(),
            about: String::new(),
            worker: String::new(),
        }
    }
}

pub fn notify(cfg: &Config, event: Event, body: &str, shadow: bool, task: Option<&Task>) {
    let ctx = task.map(TincanTask::from_task);
    notify_ctx(cfg, event, body, shadow, ctx.as_ref());
}

pub fn notify_ctx(cfg: &Config, event: Event, body: &str, shadow: bool, task: Option<&TincanTask>) {
    let _ = try_notify_ctx(cfg, event, body, shadow, task);
}

#[cfg(test)]
thread_local! {
    /// Tests: the next ping queued from this thread is dropped as if the
    /// queue were full (#614).
    static DROP_NEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tests: drop the next ping this thread queues, as a full queue would.
#[cfg(test)]
pub(crate) fn drop_next_for_test() {
    DROP_NEXT.with(|d| d.set(true));
}

/// [`notify_ctx`] that says whether the ping is taken care of: `false` only
/// when a ping was due and the send queue refused it (full), so the caller
/// can keep it and try again (#614). Nothing to send (shadow, off, filtered,
/// no agent) is `true`.
pub fn try_notify_ctx(
    cfg: &Config,
    event: Event,
    body: &str,
    shadow: bool,
    task: Option<&TincanTask>,
) -> bool {
    if shadow {
        tracing::debug!("shadow task; skip tincan");
        return true;
    }
    if !cfg.notify.tincan.enabled {
        return true;
    }
    if !crate::notify::tincan_allows(&cfg.notify.tincan, event) {
        tracing::debug!(event = event.as_str(), "tincan event filtered");
        return true;
    }
    // #424: a needs_attention task goes back to its repo's owner, once, on
    // the same path; human-only classes keep the usual route. Hub-side pings
    // for worker reports skip this because `#424` sent-back routing already
    // runs on the hub via `send_back`.
    let is_hub_report = task.is_some_and(|t| !t.worker.trim().is_empty());
    let owner = if is_hub_report {
        None
    } else {
        task.and_then(|t| {
            crate::notify::needs_attention_owner(cfg, event, body, t.repo.as_deref(), &t.key)
        })
    };
    let Some(agent) = owner.or_else(|| route_agent(cfg, task)) else {
        tracing::debug!("tincan: no agent; skip");
        return true;
    };
    let cfg = cfg.clone();
    let task = task.cloned();
    let body = body.to_string();
    let job: Box<dyn FnOnce() + Send> = Box::new(move || {
        let budget = cfg.notify.tincan.timeout;
        let started = Instant::now();
        let mut ping = Ping {
            bin: cfg.notify.tincan.bin.clone(),
            agent,
            about: task
                .as_ref()
                .map(|t| t.about.trim().to_string())
                .filter(|s| !s.is_empty()),
            urgent: cfg.notify.tincan.urgent && urgent_event(event),
            timeout: budget,
            message: format_message(&cfg, event, &body, task.as_ref()),
            scrub: scrub_keys(&cfg),
        };
        let rest = budget.saturating_sub(started.elapsed());
        if rest < Duration::from_millis(100) {
            warn_fail(&"tincan notify timed out building the message");
            return;
        }
        ping.timeout = rest;
        if let Err(e) = deliver(&ping) {
            warn_fail(&e);
        }
    });
    #[cfg(test)]
    if DROP_NEXT.with(|d| d.replace(false)) {
        warn_fail(&"tincan notify dropped: test drop");
        return false;
    }
    match notify_sender().try_send(job) {
        Ok(()) => true,
        Err(e) => {
            warn_fail(&format!("tincan notify dropped: {e}"));
            false
        }
    }
}

/// Send one message to `agent` and wait for the result (the hub's end-wake).
/// Same binary, timeout and secret scrubbing as task pings; refuses when
/// `[notify.tincan]` is off so a disabled Tincan never runs.
pub fn send_message(cfg: &Config, agent: &str, message: &str, urgent: bool) -> Result<()> {
    if !cfg.notify.tincan.enabled {
        bail!("[notify.tincan] is disabled; the hub cannot send its end-wake");
    }
    let agent = validate_agent("hub.notify_agent", agent)?;
    if agent.is_empty() {
        bail!("no tincan agent to wake");
    }
    deliver(&Ping {
        bin: cfg.notify.tincan.bin.clone(),
        agent,
        about: None,
        urgent,
        timeout: cfg.notify.tincan.timeout,
        message: redact_secrets(message),
        scrub: scrub_keys(cfg),
    })
}

fn urgent_event(event: Event) -> bool {
    matches!(
        event,
        Event::Failed | Event::NeedsAttention | Event::CapReached | Event::WaitingForInput
    )
}

/// Owning agent: task-level `notify_agent`, else first matching label, else
/// `default_agent`. One name, lowercase.
pub fn route_agent(cfg: &Config, task: Option<&TincanTask>) -> Option<String> {
    if let Some(t) = task {
        let direct = t.notify_agent.trim();
        if !direct.is_empty() {
            if let Ok(agent) = validate_agent("notify_agent", direct) {
                if !agent.is_empty() {
                    return Some(agent);
                }
            }
        }
        if let Some(a) = cfg.label_policy(&t.labels).notify_agent {
            if !a.trim().is_empty() {
                return Some(normalize_agent(&a));
            }
        }
    }
    let d = cfg.notify.tincan.default_agent.trim();
    if d.is_empty() {
        None
    } else {
        Some(normalize_agent(d))
    }
}

pub fn normalize_agent(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// One teammate name. A comma is `tincan ask`'s multi-agent separator, and a
/// leading `-` is an argv flag. Empty is allowed (no owner configured).
pub fn validate_agent(field: &str, raw: &str) -> Result<String> {
    let agent = normalize_agent(raw);
    if agent.is_empty() {
        return Ok(agent);
    }
    if agent.contains(',')
        || agent.contains(char::is_whitespace)
        || agent.starts_with('-')
        || agent.contains('\0')
    {
        bail!("{field} must be a single agent name (no spaces, commas, or a leading '-')");
    }
    Ok(agent)
}

/// Agents doctor should ping: default plus unique per-label owners.
pub fn configured_agents(cfg: &Config) -> Vec<String> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<String>, raw: &str| {
        let a = normalize_agent(raw);
        if !a.is_empty() && !out.iter().any(|e| e == &a) {
            out.push(a);
        }
    };
    push(&mut out, &cfg.notify.tincan.default_agent);
    for p in cfg.labels.values() {
        if let Some(a) = &p.notify_agent {
            push(&mut out, a);
        }
    }
    out
}

pub fn format_message(cfg: &Config, event: Event, body: &str, task: Option<&TincanTask>) -> String {
    let key = task
        .map(|t| t.key.as_str())
        .filter(|k| !k.is_empty())
        .unwrap_or("-");
    let mut lines = vec![format!("atr {} {key}", event.as_str())];
    let mut fields: Vec<String> = vec![format!("task={key}"), format!("event={}", event.as_str())];
    if let Some(t) = task {
        if !t.worker.trim().is_empty() {
            fields.push(format!("worker={}", t.worker.trim()));
        }
        if !t.status.trim().is_empty() {
            fields.push(format!("status={}", t.status.trim()));
        }
        let labels = crate::config::parse_labels(&t.labels).join(",");
        if !labels.is_empty() {
            fields.push(format!("label={labels}"));
        }
        if let Some(repo) = t.repo.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            fields.push(format!("repo={repo}"));
            if let Some(n) = t.issue {
                if let Some(url) = issue_url(repo, n) {
                    fields.push(format!("issue={url}"));
                } else {
                    fields.push(format!("issue={n}"));
                }
            }
        } else if let Some(n) = t.issue {
            fields.push(format!("issue={n}"));
        }
        let pr = t.result_pr_url.trim();
        if !pr.is_empty() {
            fields.push(format!("pr={pr}"));
        }
        if t.worker.trim().is_empty() {
            if let Some(owner) =
                crate::notify::needs_attention_owner(cfg, event, body, t.repo.as_deref(), &t.key)
            {
                fields.push(format!("owner={owner}"));
                fields.push(format!(
                    "class={}",
                    crate::notify::needs_attention_class(body)
                ));
            }
        }
        if let Some(wt) = t
            .worktree
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let (branch, sha) = git_head(wt);
            if let Some(b) = branch {
                fields.push(format!("branch={b}"));
            }
            if let Some(s) = sha {
                fields.push(format!("sha={s}"));
            }
        }
    }
    // public_url or the local listen URL. Never `tailscale serve status`
    // (that has no timeout and would leak this worker).
    let dash = dashboard_link(cfg);
    if !dash.trim().is_empty() {
        fields.push(format!("dashboard={dash}"));
    }
    fields.push(format!("time={}", crate::db::now_rfc3339()));
    lines.push(fields.join(" "));
    let note = first_line(body);
    if !note.is_empty() {
        let head = lines[0].as_str();
        if note != head && !note.starts_with(head) {
            lines.push(note);
        }
    }
    redact_secrets(&lines.join("\n"))
}

/// One line for the hub to send on to the repo owner (#424): a worker that
/// reports to a hub leaves a needs_attention of an owned repo to the hub and
/// puts this in its report: the class, where the work is (repo, issue, pull
/// request, branch and head of the worktree), then what happened. The hub
/// adds the task key and the owner it chose.
///
/// `class` is the stored class ([`crate::notify::task_class`]): the result
/// text alone does not name `tests_modified`, `verify_failed` or `review`.
pub fn sent_back_note(cfg: &Config, task: &Task, class: &str) -> String {
    let why: String = first_line(&task.result_text).chars().take(120).collect();
    let mut fields = vec![
        format!("class={class}"),
        format!("repo={}", cfg.task_repo_name(task)),
    ];
    if let Some(n) = task.issue {
        fields.push(format!("issue={n}"));
    }
    let pr = task.result_pr_url.trim();
    if !pr.is_empty() {
        fields.push(format!("pr={pr}"));
    }
    if let Some(wt) = task
        .worktree
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (branch, sha) = git_head(wt);
        if let Some(b) = branch {
            fields.push(format!("branch={b}"));
        }
        if let Some(s) = sha {
            fields.push(format!("sha={s}"));
        }
    }
    // The hub names the owner it chose; fields first, so a cut drops the
    // model's words, not where the work is.
    if why.is_empty() {
        redact_secrets(&fields.join(" "))
    } else {
        redact_secrets(&format!("{} · {why}", fields.join(" ")))
    }
}

fn first_line(body: &str) -> String {
    let line = body.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return String::new();
    }
    let s: String = line.chars().take(200).collect();
    s
}

fn issue_url(repo: &str, n: i64) -> Option<String> {
    crate::config::parse_github_slug(repo)
        .ok()
        .map(|slug| format!("https://github.com/{slug}/issues/{n}"))
}

fn dashboard_link(cfg: &Config) -> String {
    let p = cfg.dashboard.public_url.trim();
    if !p.is_empty() {
        return p.to_string();
    }
    crate::ui::dashboard_url(&cfg.listen)
}

fn git_head(worktree: &str) -> (Option<String>, Option<String>) {
    // No `exists()` first: a stuck mount would block this worker with no
    // deadline. `git` fails fast when the path is missing, and `git_one`
    // kills it if it hangs.
    let p = Path::new(worktree);
    let branch = git_one(p, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let sha = git_one(p, &["rev-parse", "--short", "HEAD"]);
    (branch, sha)
}

const GIT_HEAD_TIMEOUT: Duration = Duration::from_secs(2);

fn git_one(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = git_capture();
    cmd.current_dir(cwd).args(args);
    isolate_group(&mut cmd);
    let child = retry_exec_busy(|| cmd.spawn()).ok()?;
    let (mut child, st) = wait_child(child, GIT_HEAD_TIMEOUT).ok()?;
    if !st.success() {
        return None;
    }
    let mut buf = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = std::io::Read::read_to_end(&mut out, &mut buf);
    }
    let s = String::from_utf8_lossy(&buf).trim().to_string();
    if s.is_empty() || s == "HEAD" {
        None
    } else {
        Some(s)
    }
}

struct Ping {
    bin: String,
    agent: String,
    about: Option<String>,
    urgent: bool,
    timeout: Duration,
    message: String,
    scrub: Vec<String>,
}

fn deliver(ping: &Ping) -> Result<()> {
    run_tincan(
        &ping.bin,
        &ask_args(
            &ping.agent,
            &ping.message,
            ping.about.as_deref(),
            ping.urgent,
        ),
        ping.timeout,
        &ping.scrub,
    )
    .map(|_| ())
}

pub fn ask_args(agent: &str, message: &str, about: Option<&str>, urgent: bool) -> Vec<String> {
    let mut args = vec![
        "ask".into(),
        agent.to_string(),
        message.to_string(),
        "--notify".into(),
        "--json".into(),
    ];
    if let Some(id) = about.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--about".into());
        args.push(id.to_string());
    }
    if urgent {
        args.push("--urgent".into());
    }
    args
}

pub fn ping_args(agent: &str) -> Vec<String> {
    vec!["ping".into(), agent.to_string()]
}

pub fn ping_args_with_wait(agent: &str, wait: Duration) -> Vec<String> {
    vec![
        "ping".into(),
        agent.to_string(),
        "--wait".into(),
        format_wait_duration(wait),
    ]
}

fn format_wait_duration(d: Duration) -> String {
    let clamped = d.max(Duration::from_millis(100));
    if clamped.subsec_nanos() != 0 || clamped.as_secs() == 0 {
        format!("{}ms", clamped.as_millis())
    } else {
        format!("{}s", clamped.as_secs())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingOutcome {
    Reachable,
    Slow {
        request_id: Option<String>,
        detail: String,
    },
    Failed {
        detail: String,
    },
}

/// Resolve `[notify.tincan] bin` (PATH name or absolute/relative path).
pub fn resolve_bin(bin: &str) -> Option<PathBuf> {
    let bin = bin.trim();
    if bin.is_empty() {
        return None;
    }
    let p = Path::new(bin);
    if p.is_absolute() || bin.contains('/') {
        return p.is_file().then(|| p.to_path_buf());
    }
    crate::detect::find_binary(bin, &crate::detect::current_env())
}

pub fn run_tincan(bin: &str, args: &[String], timeout: Duration, scrub: &[String]) -> Result<i32> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    isolate_group(&mut cmd);
    for k in scrub {
        cmd.env_remove(k);
    }
    let child = retry_exec_busy(|| cmd.spawn()).with_context(|| format!("spawn {bin}"))?;
    let limit = timeout.max(Duration::from_millis(100));
    match wait_child(child, limit) {
        Ok((_child, st)) => {
            if !st.success() {
                bail!("{bin} exited {st}");
            }
            Ok(st.code().unwrap_or(0))
        }
        Err(e) => bail!("{bin} {e}"),
    }
}

const MAX_CAPTURE_BYTES: usize = 8 * 1024;

enum CaptureResult {
    SpawnErr(String),
    Exited { status: ExitStatus, output: String },
    TimedOut { limit: Duration, output: String },
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    mut reader: R,
) -> (Arc<Mutex<Vec<u8>>>, mpsc::Receiver<()>) {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let buf_clone = Arc::clone(&buf);
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("tincan-pipe".into())
        .spawn(move || {
            let mut chunk = [0u8; 1024];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut guard = buf_clone.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.len() < MAX_CAPTURE_BYTES {
                            let avail = MAX_CAPTURE_BYTES - guard.len();
                            let take = n.min(avail);
                            guard.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
            }
            let _ = tx.send(());
        });
    (buf, rx)
}

fn collect_output(
    stdout_buf: &Arc<Mutex<Vec<u8>>>,
    stdout_done: &mpsc::Receiver<()>,
    stderr_buf: &Arc<Mutex<Vec<u8>>>,
    stderr_done: &mpsc::Receiver<()>,
) -> String {
    let _ = stdout_done.recv_timeout(Duration::from_millis(200));
    let _ = stderr_done.recv_timeout(Duration::from_millis(200));
    let out = {
        let g = stdout_buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&g).trim().to_string()
    };
    let err = {
        let g = stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&g).trim().to_string()
    };
    match (out.is_empty(), err.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out,
        (true, false) => err,
        (false, false) => format!("{out}\n{err}"),
    }
}

fn run_tincan_capture(
    bin: &str,
    args: &[String],
    timeout: Duration,
    scrub: &[String],
) -> CaptureResult {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate_group(&mut cmd);
    for k in scrub {
        cmd.env_remove(k);
    }
    let mut child = match retry_exec_busy(|| cmd.spawn()) {
        Ok(c) => c,
        Err(e) => return CaptureResult::SpawnErr(format!("spawn {bin}: {e}")),
    };
    let (out_buf, out_done) = match child.stdout.take() {
        Some(r) => spawn_pipe_reader(r),
        None => {
            let (tx, rx) = mpsc::channel();
            let _ = tx.send(());
            (Arc::new(Mutex::new(Vec::new())), rx)
        }
    };
    let (err_buf, err_done) = match child.stderr.take() {
        Some(r) => spawn_pipe_reader(r),
        None => {
            let (tx, rx) = mpsc::channel();
            let _ = tx.send(());
            (Arc::new(Mutex::new(Vec::new())), rx)
        }
    };
    let limit = timeout.max(Duration::from_millis(100));
    match wait_child(child, limit) {
        Ok((_child, status)) => CaptureResult::Exited {
            status,
            output: collect_output(&out_buf, &out_done, &err_buf, &err_done),
        },
        Err(_) => CaptureResult::TimedOut {
            limit,
            output: collect_output(&out_buf, &out_done, &err_buf, &err_done),
        },
    }
}

fn is_unknown_wait_flag(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("--wait")
        && (lower.contains("unknown flag") || lower.contains("flag provided but not defined"))
}

/// Run `tincan ping <agent> --wait <wait>` and classify whether the peer
/// replied, was accepted/queued by the relay without a pong in budget, or failed.
pub fn ping_peer(bin: &str, agent: &str, wait: Duration, scrub: &[String]) -> PingOutcome {
    let wait = wait.max(Duration::from_millis(100));
    let grace = (wait / 4).clamp(Duration::from_millis(250), Duration::from_secs(5));
    let outer_timeout = wait.saturating_add(grace);
    let mut res = run_tincan_capture(bin, &ping_args_with_wait(agent, wait), outer_timeout, scrub);
    if let CaptureResult::Exited { status, ref output } = res {
        if !status.success() && is_unknown_wait_flag(output) {
            res = run_tincan_capture(bin, &ping_args(agent), wait, scrub);
        }
    }
    match res {
        CaptureResult::SpawnErr(e) => PingOutcome::Failed {
            detail: redact_secrets(&e),
        },
        CaptureResult::Exited { status, output } => {
            if status.success() {
                PingOutcome::Reachable
            } else {
                classify_ping_failure(&output, false, format!("{bin} exited {status}"))
            }
        }
        CaptureResult::TimedOut { limit, output } => classify_ping_failure(
            &output,
            true,
            format!(
                "{bin} timed out after {}",
                format_wait_duration(wait.min(limit))
            ),
        ),
    }
}

fn first_nonempty_line(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    line.chars().take(200).collect()
}

fn is_req_id_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn take_req_id(s: &str) -> Option<String> {
    let end = s
        .as_bytes()
        .iter()
        .position(|&b| !is_req_id_char(b))
        .unwrap_or(s.len());
    let id = &s[..end];
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

fn extract_request_id(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if let Some(pos) = lower.find("(request ") {
        let rest = &text[pos + "(request ".len()..];
        if let Some(id) = take_req_id(rest.trim_start()) {
            return Some(id);
        }
    }
    if let Some(pos) = lower.find("\"request_id\"") {
        let after_key = &text[pos + "\"request_id\"".len()..];
        if let Some(colon) = after_key.find(':') {
            let after_colon = after_key[colon + 1..].trim_start();
            if let Some(inner) = after_colon.strip_prefix('"') {
                if let Some(id) = take_req_id(inner) {
                    return Some(id);
                }
            }
        }
    }
    for prefix in ["request_id=", "request="] {
        if let Some(pos) = lower.find(prefix) {
            let rest = &text[pos + prefix.len()..];
            if let Some(id) = take_req_id(rest) {
                return Some(id);
            }
        }
    }
    if let Some(pos) = lower.find("/v1/requests/") {
        let rest = &text[pos + "/v1/requests/".len()..];
        if let Some(id) = take_req_id(rest) {
            return Some(id);
        }
    }
    None
}

fn has_word(lower: &str, word: &str) -> bool {
    let bytes = lower.as_bytes();
    let wlen = word.len();
    let mut start = 0;
    while let Some(rel) = lower[start..].find(word) {
        let idx = start + rel;
        let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let after = idx + wlen;
        let after_ok = after >= bytes.len() || !bytes[after].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = idx + wlen;
    }
    false
}

fn has_hard_failure(lower: &str) -> bool {
    const HARD_FAILURES: &[&str] = &[
        "no such agent",
        "unknown agent",
        "unknown peer",
        "not found",
        "http 401",
        "http 403",
        "http 404",
        "http 500",
        "http 502",
        "http 503",
        "unauthorized",
        "forbidden",
        "connection refused",
        "refused",
        "rejected",
        "no relay configured",
        "not accepted",
        "not queued",
        "/v1/send",
    ];
    HARD_FAILURES.iter().any(|pat| lower.contains(pat))
}

fn has_timeout_signal(lower: &str, timed_out_by_atr: bool) -> bool {
    if timed_out_by_atr {
        return true;
    }
    const TIMEOUT_PATTERNS: &[&str] = &[
        "context deadline exceeded",
        "deadline exceeded",
        "timed out",
        "timeout",
        "no pong",
    ];
    TIMEOUT_PATTERNS.iter().any(|pat| lower.contains(pat))
}

pub(crate) fn classify_ping_failure(
    output: &str,
    timed_out_by_atr: bool,
    fallback_detail: String,
) -> PingOutcome {
    let redacted = redact_secrets(output);
    let fallback_redacted = redact_secrets(&fallback_detail);
    let summary = first_nonempty_line(&redacted);
    let lower = redacted.to_ascii_lowercase();
    let request_id = extract_request_id(&redacted);
    let accepted =
        request_id.is_some() || has_word(&lower, "queued") || has_word(&lower, "accepted");
    if accepted && !has_hard_failure(&lower) && has_timeout_signal(&lower, timed_out_by_atr) {
        let detail = if summary.is_empty() {
            fallback_redacted
        } else {
            summary
        };
        PingOutcome::Slow { request_id, detail }
    } else {
        let detail = if summary.is_empty() {
            fallback_redacted
        } else {
            format!("{fallback_redacted}: {summary}")
        };
        PingOutcome::Failed { detail }
    }
}

fn wait_child(
    mut child: std::process::Child,
    timeout: Duration,
) -> Result<(std::process::Child, std::process::ExitStatus)> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Ok((child, st)),
            Ok(None) if Instant::now() >= deadline => {
                // Kill the process group (the child and anything it spawned),
                // then reap on another thread. Forgetting the `Child` would
                // leave a zombie for the life of the atr process. Waiting
                // here could block this worker if the process is stuck in
                // uninterruptible sleep; the scheduler is not this thread.
                kill_group(&mut child);
                detach_reap(child);
                bail!(
                    "timed out after {}",
                    crate::duration::format_duration(timeout)
                );
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => bail!("wait: {e}"),
        }
    }
}

fn isolate_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        // SAFETY: `pid` is a child spawned with `process_group(0)`, so its
        // process-group id is `pid`. A negative pid signals that group (the
        // CLI and its children). A dead pid returns ESRCH.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

/// `wait` on a background thread so a stuck child cannot zombie and cannot
/// block the caller. If the reaper thread cannot start, `Child`'s drop
/// waits on this thread (the notify worker or a `spawn_blocking` doctor
/// thread, never the scheduler).
fn detach_reap(mut child: std::process::Child) {
    let _ = std::thread::Builder::new()
        .name("atr-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
}

pub fn scrub_keys(cfg: &Config) -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| {
            k.starts_with("ATR_")
                || crate::gh_token::is_token_var(k)
                || *k == cfg.shadow.gh_token_env
                || *k == cfg.telegram.bot_token_env
                || *k == cfg.slack.bot_token_env
                || *k == cfg.slack.app_token_env
                || *k == cfg.mcp.token_env
        })
        .collect()
}

fn warn_fail(err: &impl std::fmt::Display) {
    let text = redact_secrets(&err.to_string());
    let mut g = LAST_WARN.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if g.map(|t| now.saturating_duration_since(t) >= WARN_EVERY)
        .unwrap_or(true)
    {
        tracing::warn!("tincan notify failed: {text}");
        *g = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::{self, Event};

    fn fixture_bin() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh")
    }

    fn parse(extra: &str) -> Config {
        crate::config::parse_config_toml(&format!(
            r#"
repo_path = "/tmp/repo"
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#
        ))
        .unwrap()
    }

    fn tincan_cfg(extra: &str) -> Config {
        parse(&format!(
            r#"
[notify.tincan]
enabled = true
bin = "{bin}"
default_agent = "app-team"
{extra}
"#,
            bin = fixture_bin().display()
        ))
    }

    #[test]
    fn empty_events_become_default_set() {
        let cfg = tincan_cfg("");
        assert_eq!(
            cfg.notify.tincan.events,
            notify::default_tincan_event_names()
        );
        for e in notify::TINCAN_DEFAULT_EVENTS {
            assert!(
                notify::tincan_allows(&cfg.notify.tincan, *e),
                "{}",
                e.as_str()
            );
        }
        assert!(!cfg
            .notify
            .tincan
            .events
            .iter()
            .any(|e| e == Event::Start.as_str()));
    }

    #[test]
    fn default_set_filters_start() {
        let cfg = tincan_cfg("");
        assert!(notify::tincan_allows(&cfg.notify.tincan, Event::Failed));
        assert!(notify::tincan_allows(&cfg.notify.tincan, Event::Finished));
        assert!(notify::tincan_allows(&cfg.notify.tincan, Event::CapReached));
        assert!(!notify::tincan_allows(&cfg.notify.tincan, Event::Start));
        assert!(!notify::tincan_allows(&cfg.notify.tincan, Event::Hook));
    }

    #[test]
    fn explicit_events_filter_and_stalled_admits_cap() {
        let cfg = tincan_cfg(r#"events = ["failed", "stalled"]"#);
        assert!(notify::tincan_allows(&cfg.notify.tincan, Event::Failed));
        assert!(notify::tincan_allows(&cfg.notify.tincan, Event::Stalled));
        assert!(notify::tincan_allows(&cfg.notify.tincan, Event::CapReached));
        assert!(!notify::tincan_allows(&cfg.notify.tincan, Event::Finished));
    }

    fn owner_cfg(human: &str) -> Config {
        crate::config::parse_config_toml(&format!(
            r#"
[notify]
human_classes = [{human}]
[notify.tincan]
enabled = true
default_agent = "fallback"
[[provider]]
name = "claude"
kind = "claude"
[[repo]]
name = "app"
path = "/tmp/app"
github = "example/app-repo"
owner = "App-Bot"
[[repo]]
name = "other"
path = "/tmp/other"
github = "example/other-repo"
"#
        ))
        .unwrap()
    }

    #[test]
    fn needs_attention_goes_back_to_the_repo_owner() {
        let cfg = owner_cfg("");
        assert!(cfg.notify.human_classes.is_empty(), "empty by default");
        assert_eq!(
            cfg.repo_owner("example/app-repo").as_deref(),
            Some("app-bot")
        );
        assert_eq!(cfg.repo_owner("app").as_deref(), Some("app-bot"));
        // A task row stores the checkout path: that is the key in production.
        assert_eq!(cfg.repo_owner("/tmp/app").as_deref(), Some("app-bot"));
        assert_eq!(cfg.repo_owner("example/other-repo"), None);
        assert_eq!(cfg.repo_owner("/tmp/other"), None);
        // No repo on the row: the key's `<name>-` prefix.
        assert_eq!(
            cfg.repo_owner_for(None, "app-9").as_deref(),
            Some("app-bot")
        );
        assert_eq!(cfg.repo_owner_for(None, "apple-9"), None);
        // The longest `[[repo]] name` prefix wins.
        let two = crate::config::parse_config_toml(
            r#"
[[provider]]
name = "claude"
kind = "claude"
[[repo]]
name = "app"
path = "/tmp/app"
github = "example/app-repo"
owner = "app-bot"
[[repo]]
name = "app-web"
path = "/tmp/app-web"
github = "example/app-web"
owner = "web-bot"
"#,
        )
        .unwrap();
        assert_eq!(
            two.repo_owner_for(None, "app-web-3").as_deref(),
            Some("web-bot")
        );
        assert_eq!(
            two.repo_owner_for(None, "app-3").as_deref(),
            Some("app-bot")
        );
        let body = "needs_attention app-7 (passed with nothing delivered: 1 unpushed commit and no pull request)";
        let path = Some("/tmp/app");
        assert_eq!(
            notify::needs_attention_owner(&cfg, Event::NeedsAttention, body, path, "app-7")
                .as_deref(),
            Some("app-bot")
        );
        // Other events and repos without an owner keep today's route.
        assert_eq!(
            notify::needs_attention_owner(&cfg, Event::Failed, body, path, "app-7"),
            None
        );
        assert_eq!(
            notify::needs_attention_owner(
                &cfg,
                Event::NeedsAttention,
                body,
                Some("/tmp/other"),
                "other-7"
            ),
            None
        );
        assert_eq!(
            notify::needs_attention_owner(&cfg, Event::NeedsAttention, body, None, "misc-7"),
            None
        );
        // The ping itself: a task whose row holds the checkout path goes to
        // the owner, not to `default_agent`, and says so.
        let task = TincanTask {
            key: "app-7".into(),
            repo: Some("/tmp/app".into()),
            issue: Some(7),
            ..Default::default()
        };
        let owner = notify::needs_attention_owner(
            &cfg,
            Event::NeedsAttention,
            body,
            task.repo.as_deref(),
            &task.key,
        );
        assert_eq!(
            owner.or_else(|| route_agent(&cfg, Some(&task))).as_deref(),
            Some("app-bot")
        );
        let msg = format_message(&cfg, Event::NeedsAttention, body, Some(&task));
        assert!(msg.contains("owner=app-bot"), "{msg}");
        assert!(msg.contains("class=nothing_delivered"), "{msg}");
        assert!(msg.contains("repo=/tmp/app"), "{msg}");
        assert!(msg.contains("nothing delivered"), "{msg}");
    }

    #[test]
    fn human_classes_stay_on_the_usual_route() {
        let cfg = owner_cfg(r#""Tests_Modified", "cap_exhausted""#);
        assert_eq!(
            cfg.notify.human_classes,
            vec!["tests_modified", "cap_exhausted"]
        );
        let path = Some("/tmp/app");
        assert_eq!(
            notify::needs_attention_owner(
                &cfg,
                Event::NeedsAttention,
                "needs_attention app-7 (tests_modified)",
                path,
                "app-7"
            ),
            None
        );
        // A human class word in the model text of a no-op report does not
        // change its class: it still goes to the owner.
        let t = crate::db::Task {
            key: "app-7".into(),
            ..Default::default()
        };
        let noop = crate::output::noop_report(
            &t,
            "no file changes in the worktree",
            "tests_modified? verify failed (review) run wall-clock cap exceeded",
        );
        assert_eq!(notify::needs_attention_class(&noop), "no_op");
        assert_eq!(
            notify::needs_attention_owner(&cfg, Event::NeedsAttention, &noop, path, "app-7")
                .as_deref(),
            Some("app-bot")
        );
        let task = TincanTask {
            key: "app-7".into(),
            repo: Some("/tmp/app".into()),
            ..Default::default()
        };
        let msg = format_message(
            &cfg,
            Event::NeedsAttention,
            "needs_attention app-7 (tests_modified)",
            Some(&task),
        );
        assert!(!msg.contains("owner="), "{msg}");
    }

    /// A wall-clock cap that parks the task sends `CapReached`, not
    /// `NeedsAttention`; it takes the same owner / human decision. The
    /// overflow to the next provider is not a park.
    #[test]
    fn a_cap_park_takes_the_same_owner_decision() {
        let park = crate::scheduler::cap_exhausted_text(
            "app-7",
            2,
            2,
            &crate::scheduler::cap_exhausted_next_action(false, false, "claude"),
        );
        let overflow = crate::scheduler::cap_exhausted_text(
            "app-7",
            2,
            2,
            &crate::scheduler::cap_exhausted_next_action(true, false, "claude"),
        );
        let pinned = crate::scheduler::cap_exhausted_text(
            "app-7",
            2,
            2,
            &crate::scheduler::cap_exhausted_next_action(false, true, "claude"),
        );
        assert!(notify::is_attention(Event::CapReached, &park));
        assert!(notify::is_attention(Event::CapReached, &pinned));
        assert!(!notify::is_attention(Event::CapReached, &overflow));
        assert_eq!(notify::needs_attention_class(&park), "cap_exhausted");
        assert_eq!(
            notify::needs_attention_class(
                "run wall-clock cap exceeded after 30m (retries 2/2); not overflowing"
            ),
            "cap_exhausted"
        );
        let path = Some("/tmp/app");
        let cfg = owner_cfg("");
        assert_eq!(
            notify::needs_attention_owner(&cfg, Event::CapReached, &park, path, "app-7").as_deref(),
            Some("app-bot")
        );
        assert_eq!(
            notify::needs_attention_owner(&cfg, Event::CapReached, &overflow, path, "app-7"),
            None
        );
        let human = owner_cfg(r#""cap_exhausted""#);
        assert_eq!(
            notify::needs_attention_owner(&human, Event::CapReached, &park, path, "app-7"),
            None
        );
    }

    #[test]
    fn needs_attention_classes_and_bad_config() {
        let class = notify::needs_attention_class;
        assert_eq!(
            class("NO-OP k: no file changes. Nothing was delivered."),
            "no_op"
        );
        assert_eq!(
            class("check-only task modified files: src/a.rs\nLast model text: NO-OP"),
            "check_only_modified"
        );
        assert_eq!(class("needs_attention k (verify failed)"), "verify_failed");
        assert_eq!(class("needs_attention k (review)"), "review");
        assert_eq!(
            class("needs_attention k (tests_modified)"),
            "tests_modified"
        );
        assert_eq!(
            class("needs_attention k (source_modified)\n- src/app.rs"),
            "source_modified"
        );
        assert_eq!(
            class("passed with nothing delivered: 1 unpushed commit\nThe run ended green"),
            "nothing_delivered"
        );
        // Markers only count on the reason line, never in later model text.
        assert_eq!(
            class(
                "needs_attention k (compare: no arm passed verify)\n  tests_modified verify failed"
            ),
            "other"
        );
        assert_eq!(
            class("the agent said verify failed and tests_modified"),
            "other"
        );
        assert_eq!(class("something else"), "other");
        assert!(notify::parse_human_classes(&["a b".into()]).is_err());
        let bad = crate::config::parse_config_toml(
            r#"
[[provider]]
name = "claude"
kind = "claude"
[[repo]]
name = "app"
path = "/tmp/app"
github = "example/app-repo"
owner = "a,b"
"#,
        );
        assert!(bad.is_err());
    }

    #[test]
    fn route_prefers_task_then_label_then_default() {
        let cfg = parse(
            r#"
[notify.tincan]
enabled = true
default_agent = "app-team"
[labels.proof]
notify_agent = "proofy"
[labels.other]
notify_agent = "other"
"#,
        );
        assert_eq!(route_agent(&cfg, None).as_deref(), Some("app-team"));
        let labeled = TincanTask {
            labels: "for:atr,PROOF".into(),
            ..Default::default()
        };
        assert_eq!(route_agent(&cfg, Some(&labeled)).as_deref(), Some("proofy"));
        let both = TincanTask {
            labels: "proof".into(),
            notify_agent: "Direct".into(),
            ..Default::default()
        };
        assert_eq!(route_agent(&cfg, Some(&both)).as_deref(), Some("direct"));
        let multi = TincanTask {
            labels: "proof".into(),
            notify_agent: "a,b".into(),
            ..Default::default()
        };
        assert_eq!(
            route_agent(&cfg, Some(&multi)).as_deref(),
            Some("proofy"),
            "a comma is not one agent; fall through to the label"
        );
        let unlabeled = TincanTask {
            labels: "unrelated".into(),
            ..Default::default()
        };
        assert_eq!(
            route_agent(&cfg, Some(&unlabeled)).as_deref(),
            Some("app-team")
        );
    }

    #[test]
    fn message_has_fields_and_redacts_secrets() {
        let cfg = tincan_cfg("urgent = true");
        let task = TincanTask {
            key: "acme-12".into(),
            labels: "proof".into(),
            repo: Some("rimusz/agent-task-runner".into()),
            issue: Some(104),
            status: "failed".into(),
            result_pr_url: "https://github.com/rimusz/agent-task-runner/pull/9".into(),
            ..Default::default()
        };
        let msg = format_message(
            &cfg,
            Event::Failed,
            "failed acme-12 (task timeout) ghp_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            Some(&task),
        );
        assert!(msg.starts_with("atr failed acme-12\n"), "{msg}");
        assert!(msg.contains("task=acme-12"), "{msg}");
        assert!(msg.contains("event=failed"), "{msg}");
        assert!(msg.contains("status=failed"), "{msg}");
        assert!(msg.contains("label=proof"), "{msg}");
        assert!(msg.contains("repo=rimusz/agent-task-runner"), "{msg}");
        assert!(
            msg.contains("issue=https://github.com/rimusz/agent-task-runner/issues/104"),
            "{msg}"
        );
        assert!(
            msg.contains("pr=https://github.com/rimusz/agent-task-runner/pull/9"),
            "{msg}"
        );
        assert!(msg.contains("dashboard="), "{msg}");
        assert!(msg.contains("time="), "{msg}");
        assert!(!msg.contains("ghp_"), "{msg}");
    }

    #[test]
    fn message_includes_branch_and_sha() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path();
        let git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(wt)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(wt.join("f"), "x\n").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-q", "-m", "init"]);
        git(&["checkout", "-q", "-b", "feat-tincan"]);
        let cfg = tincan_cfg("");
        let task = TincanTask {
            key: "acme-1".into(),
            worktree: Some(wt.display().to_string()),
            status: "waiting".into(),
            ..Default::default()
        };
        let msg = format_message(&cfg, Event::Finished, "finished acme-1", Some(&task));
        assert!(msg.contains("branch=feat-tincan"), "{msg}");
        assert!(msg.contains("sha="), "{msg}");
    }

    #[test]
    fn ask_argv_notify_json_about_urgent() {
        let args = ask_args("app-team", "hello", Some("req-1"), true);
        assert_eq!(
            args,
            vec!["ask", "app-team", "hello", "--notify", "--json", "--about", "req-1", "--urgent",]
        );
        let quiet = ask_args("app-team", "hello", None, false);
        assert_eq!(
            quiet,
            vec!["ask", "app-team", "hello", "--notify", "--json"]
        );
    }

    #[cfg(target_os = "linux")]
    fn proc_state(pid: &str) -> Option<char> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = text.split_once(')').map(|(_, r)| r.trim_start())?;
        rest.chars().next()
    }

    #[cfg(target_os = "linux")]
    fn wait_dead(pid_file: &str) {
        let Ok(pid) = std::fs::read_to_string(pid_file) else {
            return;
        };
        let pid = pid.trim();
        if pid.is_empty() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match proc_state(pid) {
                None => return,
                Some(st) if Instant::now() >= deadline => {
                    panic!("pid {pid} still state {st} after timeout kill");
                }
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn wait_log(p: &Path, needle: &str, timeout: Duration) -> String {
        let t0 = Instant::now();
        loop {
            if let Ok(s) = std::fs::read_to_string(p) {
                if s.contains(needle) {
                    return s;
                }
            }
            if t0.elapsed() > timeout {
                return std::fs::read_to_string(p).unwrap_or_default();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn deliver_records_argv_and_scrubs_atr_env() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("tincan");
        crate::test_exec::copy_exec(fixture_bin(), &bin);
        std::env::set_var("ATR_TINCAN_SECRET", "nope");
        std::env::set_var("TINC_MARKER", "keep");
        let cfg = parse(&format!(
            r#"
[notify.tincan]
enabled = true
bin = "{}"
default_agent = "app-team"
urgent = true
"#,
            bin.display()
        ));
        let task = TincanTask {
            key: "t1".into(),
            status: "failed".into(),
            about: "req-9".into(),
            ..Default::default()
        };
        let ping = Ping {
            bin: cfg.notify.tincan.bin.clone(),
            agent: route_agent(&cfg, Some(&task)).unwrap(),
            about: Some(task.about.clone()),
            urgent: cfg.notify.tincan.urgent && urgent_event(Event::Failed),
            timeout: Duration::from_secs(5),
            message: format_message(&cfg, Event::Failed, "failed t1", Some(&task)),
            scrub: scrub_keys(&cfg),
        };
        assert!(scrub_keys(&cfg).iter().any(|k| k == "ATR_TINCAN_SECRET"));
        deliver(&ping).unwrap();
        let recorded = std::fs::read_to_string(format!("{}.log", bin.display())).unwrap();
        assert!(recorded.contains("ask\napp-team\n"), "{recorded}");
        assert!(recorded.contains("--notify"), "{recorded}");
        assert!(recorded.contains("--json"), "{recorded}");
        assert!(recorded.contains("--about\nreq-9"), "{recorded}");
        assert!(recorded.contains("--urgent"), "{recorded}");
        assert!(recorded.contains("atr failed t1"), "{recorded}");
        assert!(recorded.contains("NO_ATR_TINCAN_SECRET"), "{recorded}");
        assert!(recorded.contains("HAS_TINC_MARKER"), "{recorded}");
        std::env::remove_var("ATR_TINCAN_SECRET");
        std::env::remove_var("TINC_MARKER");
    }

    #[test]
    fn timeout_and_failure_do_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("tincan");
        crate::test_exec::copy_exec(fixture_bin(), &bin);
        std::fs::write(format!("{}.sleep", bin.display()), "5\n").unwrap();
        let t0 = Instant::now();
        let err = run_tincan(
            bin.to_str().unwrap(),
            &ask_args("app-team", "x", None, false),
            Duration::from_millis(200),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        assert!(err.contains("timed out"), "{err}");
        // The shell and the `sleep` it spawned must both be gone (not zombies).
        #[cfg(target_os = "linux")]
        {
            wait_dead(&format!("{}.pid", bin.display()));
            wait_dead(&format!("{}.sleeppid", bin.display()));
        }
        let _ = std::fs::remove_file(format!("{}.sleep", bin.display()));
        std::fs::write(format!("{}.fail", bin.display()), "").unwrap();
        let err = run_tincan(
            bin.to_str().unwrap(),
            &ping_args("app-team"),
            Duration::from_secs(2),
            &[],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("exited"), "{err}");
    }

    #[test]
    fn notify_ctx_returns_before_slow_child() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("tincan");
        crate::test_exec::copy_exec(fixture_bin(), &bin);
        std::fs::write(format!("{}.sleep", bin.display()), "3\n").unwrap();
        let mut cfg = parse(&format!(
            r#"
[notify.tincan]
enabled = true
bin = "{}"
default_agent = "app-team"
timeout = "2s"
"#,
            bin.display()
        ));
        cfg.notify.tincan.timeout = Duration::from_secs(2);
        let t0 = Instant::now();
        notify_ctx(&cfg, Event::Failed, "failed t", false, None);
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "{:?}",
            t0.elapsed()
        );
        let log = wait_log(
            &PathBuf::from(format!("{}.log", bin.display())),
            "ask",
            Duration::from_secs(2),
        );
        assert!(log.contains("ask\napp-team\n"), "{log}");
    }

    fn skip_cfg(bin: &Path, extra: &str) -> Config {
        parse(&format!(
            r#"
[notify.tincan]
enabled = true
bin = "{}"
default_agent = "app-team"
{extra}
"#,
            bin.display()
        ))
    }

    fn copy_bin() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("tincan");
        crate::test_exec::copy_exec(fixture_bin(), &bin);
        (dir, bin)
    }

    fn log_of(bin: &Path) -> PathBuf {
        PathBuf::from(format!("{}.log", bin.display()))
    }

    #[test]
    fn skip_shadow_disabled_and_no_agent() {
        let (_dir, bin) = copy_bin();
        let cfg = skip_cfg(&bin, "");
        notify_ctx(&cfg, Event::Failed, "failed t", true, None);
        assert!(
            !log_of(&bin).exists(),
            "shadow must not spawn tincan: {}",
            std::fs::read_to_string(log_of(&bin)).unwrap_or_default()
        );

        let mut off = skip_cfg(&bin, "");
        off.notify.tincan.enabled = false;
        notify_ctx(&off, Event::Failed, "failed t", false, None);
        assert!(!log_of(&bin).exists(), "disabled must not spawn");

        let mut none = skip_cfg(&bin, "");
        none.notify.tincan.default_agent.clear();
        notify_ctx(&none, Event::Failed, "failed t", false, None);
        assert!(!log_of(&bin).exists(), "no agent must not spawn");
    }

    #[test]
    fn from_task_has_no_about_or_direct_owner() {
        let t = Task {
            key: "k".into(),
            labels: "proof".into(),
            status: "failed".into(),
            ..Default::default()
        };
        let ctx = TincanTask::from_task(&t);
        assert!(ctx.notify_agent.is_empty());
        assert!(ctx.about.is_empty());
        assert_eq!(ctx.status, "failed");
        assert_eq!(ctx.key, "k");
    }

    #[test]
    fn ping_args_with_wait_formats_go_durations() {
        assert_eq!(
            ping_args_with_wait("app-team", Duration::from_secs(20)),
            vec!["ping", "app-team", "--wait", "20s"]
        );
        assert_eq!(
            ping_args_with_wait("app-team", Duration::from_secs(60)),
            vec!["ping", "app-team", "--wait", "60s"]
        );
        assert_eq!(
            ping_args_with_wait("app-team", Duration::from_millis(200)),
            vec!["ping", "app-team", "--wait", "200ms"]
        );
        assert_eq!(
            ping_args_with_wait("app-team", Duration::from_millis(50)),
            vec!["ping", "app-team", "--wait", "100ms"]
        );
        assert_eq!(
            ping_args_with_wait("app-team", Duration::from_secs(86400)),
            vec!["ping", "app-team", "--wait", "86400s"]
        );
    }

    #[test]
    fn classify_ping_failure_splits_queued_slow_from_errors() {
        let queued = classify_ping_failure(
            r#"tincan: ping app-team (request 900722e81e91cdc4b714): Get "http://100.64.0.20:8080/v1/requests/900722e81e91cdc4b714?wait=20": context deadline exceeded"#,
            false,
            "tincan exited exit status: 1".into(),
        );
        assert_eq!(
            queued,
            PingOutcome::Slow {
                request_id: Some("900722e81e91cdc4b714".into()),
                detail: r#"tincan: ping app-team (request 900722e81e91cdc4b714): Get "http://100.64.0.20:8080/v1/requests/900722e81e91cdc4b714?wait=20": context deadline exceeded"#.into(),
            }
        );

        let atr_timeout = classify_ping_failure(
            "request queued for app-team\n",
            true,
            "tincan timed out after 200ms".into(),
        );
        assert!(matches!(
            atr_timeout,
            PingOutcome::Slow {
                request_id: None,
                ..
            }
        ));

        let unknown = classify_ping_failure(
            "tincan: relay: no such agent: ghost (HTTP 404)\n",
            false,
            "tincan exited exit status: 1".into(),
        );
        assert!(matches!(unknown, PingOutcome::Failed { .. }), "{unknown:?}");

        let refused = classify_ping_failure(
            r#"tincan: Post "http://100.64.0.20:8080/v1/send": dial tcp 100.64.0.20:8080: connect: connection refused"#,
            false,
            "tincan exited exit status: 1".into(),
        );
        assert!(matches!(refused, PingOutcome::Failed { .. }), "{refused:?}");

        let send_timeout = classify_ping_failure(
            r#"tincan: Post "http://100.64.0.20:8080/v1/send": context deadline exceeded"#,
            false,
            "tincan exited exit status: 1".into(),
        );
        assert!(
            matches!(send_timeout, PingOutcome::Failed { .. }),
            "{send_timeout:?}"
        );

        let hard_after_accept = classify_ping_failure(
            "tincan: ping app-team (request req_abc): relay HTTP 500 peer refused",
            false,
            "tincan exited exit status: 1".into(),
        );
        assert!(
            matches!(hard_after_accept, PingOutcome::Failed { .. }),
            "{hard_after_accept:?}"
        );

        let silent = classify_ping_failure("", true, "tincan timed out after 20s".into());
        assert_eq!(
            silent,
            PingOutcome::Failed {
                detail: "tincan timed out after 20s".into(),
            }
        );

        let redacted = classify_ping_failure(
            "tincan: failed ghp_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            false,
            "tincan exited exit status: 1".into(),
        );
        match redacted {
            PingOutcome::Failed { detail } => {
                assert!(!detail.contains("ghp_"), "{detail}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }
}
