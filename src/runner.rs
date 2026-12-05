use crate::config::{Config, Provider};
use crate::db::Db;
use crate::providers::{
    cache_hit_ratio, classify_error_value, parse_blob, parse_line, result_needs_attention,
    session_id, CommandSpec, ErrorClass, ParsedEvent, UsageNumbers,
};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::{sleep, Instant};

#[derive(Debug, Clone)]
pub struct RunResult {
    pub outcome: String,
    pub exit_code: Option<i32>,
    pub session_id: Option<String>,
    pub usage: UsageNumbers,
    pub usage_raw: Vec<serde_json::Value>,
    pub snippet: String,
    pub classified: Option<ErrorClass>,
    pub stderr: String,
}

pub fn kill_group(pid: u32, sig: i32) {
    unsafe {
        libc::kill(-(pid as i32), sig);
    }
}

/// Snapshot of `root` plus every descendant, walking `ps` parent links.
/// cursor-agent (and similar) put shell tools in their own process groups,
/// so `killpg` on the CLI session leaves those children behind.
pub fn descendant_pids(root: u32) -> Vec<u32> {
    let output = match std::process::Command::new("ps")
        .args(["-axo", "pid=,ppid="])
        .output()
    {
        Ok(o) if o.status.success() => o.stdout,
        _ => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&output);
    let mut pairs = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let Some(pid) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        pairs.push((pid, ppid));
    }
    let mut kids = Vec::new();
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    seen.insert(root);
    while let Some(cur) = stack.pop() {
        for (pid, ppid) in &pairs {
            if *ppid == cur && seen.insert(*pid) {
                kids.push(*pid);
                stack.push(*pid);
            }
        }
    }
    kids
}

/// CPU and IO counters for one process, used as a heartbeat liveness probe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ProcActivity {
    pub cpu_ticks: u64,
    pub io_bytes: u64,
}

/// Snapshot CPU/IO for `root` and every current descendant.
pub(crate) fn sample_tree_activity(root: u32) -> HashMap<u32, ProcActivity> {
    let mut map = HashMap::new();
    if root == 0 {
        return map;
    }
    if let Some(s) = sample_pid_activity(root) {
        map.insert(root, s);
    }
    for pid in descendant_pids(root) {
        if let Some(s) = sample_pid_activity(pid) {
            map.insert(pid, s);
        }
    }
    map
}

pub(crate) fn sample_pid_activity(pid: u32) -> Option<ProcActivity> {
    if pid == 0 {
        return None;
    }
    sample_proc(pid).or_else(|| sample_ps(pid))
}

fn sample_proc(pid: u32) -> Option<ProcActivity> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = text.rsplit_once(')')?.1;
    let mut fields = after.split_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    let mut io_bytes = 0u64;
    if let Ok(io) = std::fs::read_to_string(format!("/proc/{pid}/io")) {
        for line in io.lines() {
            if let Some(v) = line.strip_prefix("read_bytes: ") {
                io_bytes = io_bytes.saturating_add(v.trim().parse().unwrap_or(0));
            } else if let Some(v) = line.strip_prefix("write_bytes: ") {
                io_bytes = io_bytes.saturating_add(v.trim().parse().unwrap_or(0));
            }
        }
    }
    Some(ProcActivity {
        cpu_ticks: utime.saturating_add(stime),
        io_bytes,
    })
}

fn sample_ps(pid: u32) -> Option<ProcActivity> {
    let out = std::process::Command::new("ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let time = text.lines().next()?.trim();
    if time.is_empty() {
        return None;
    }
    Some(ProcActivity {
        cpu_ticks: parse_cputime(time)?,
        io_bytes: 0,
    })
}

fn parse_cputime(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let secs = match parts.as_slice() {
        [h, m, sec] => {
            h.parse::<u64>().ok()? * 3600 + m.parse::<u64>().ok()? * 60 + parse_whole_secs(sec)?
        }
        [m, sec] => m.parse::<u64>().ok()? * 60 + parse_whole_secs(sec)?,
        [sec] => parse_whole_secs(sec)?,
        _ => return None,
    };
    Some(days.saturating_mul(86400).saturating_add(secs))
}

fn parse_whole_secs(s: &str) -> Option<u64> {
    s.split('.').next()?.parse().ok()
}

/// CPU ticks (~10ms on Linux) a process must burn between samples to count
/// as live. A sleeping hang (the stall fixture) stays under this; a test
/// driver does not. New pids are only a baseline — they must grow next window.
const CPU_LIVE_TICKS: u64 = 5;
const IO_LIVE_BYTES: u64 = 4096;

/// True when a pid seen in both samples burned meaningful CPU or IO.
pub(crate) fn tree_activity_grew(
    prev: &HashMap<u32, ProcActivity>,
    next: &HashMap<u32, ProcActivity>,
) -> bool {
    next.iter().any(|(pid, now)| {
        prev.get(pid).is_some_and(|old| {
            now.cpu_ticks.saturating_sub(old.cpu_ticks) >= CPU_LIVE_TICKS
                || now.io_bytes.saturating_sub(old.io_bytes) >= IO_LIVE_BYTES
        })
    })
}

const WALK_ENTRY_BUDGET: u32 = 4000;
const WALK_MAX_DEPTH: u32 = 8;

/// True when a file in the worktree (not `.git/` or `.atr/`) is newer than `since`.
pub(crate) fn worktree_touched_since(worktree: &Path, since: SystemTime) -> bool {
    let mut left = WALK_ENTRY_BUDGET;
    files_touched_since(worktree, since, true, 0, &mut left)
}

/// True when any configured evidence directory has a file mtime at or after
/// `since`. One shared entry budget across every root. Symlinks are skipped.
pub(crate) fn paths_touched_since(roots: &[PathBuf], since: SystemTime) -> bool {
    let mut left = WALK_ENTRY_BUDGET;
    for root in roots {
        if files_touched_since(root, since, false, 0, &mut left) {
            return true;
        }
        if left == 0 {
            return false;
        }
    }
    false
}

fn files_touched_since(
    path: &Path,
    since: SystemTime,
    skip_meta: bool,
    depth: u32,
    left: &mut u32,
) -> bool {
    if *left == 0 || depth > WALK_MAX_DEPTH {
        return false;
    }
    let Ok(rd) = std::fs::read_dir(path) else {
        return false;
    };
    for ent in rd.flatten() {
        if *left == 0 {
            return false;
        }
        let name = ent.file_name();
        if skip_meta && depth == 0 && (name == ".git" || name == ".atr") {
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
            if let Ok(meta) = ent.metadata() {
                if meta.modified().is_ok_and(|m| m >= since) {
                    return true;
                }
            }
        } else if ft.is_dir() && files_touched_since(&ent.path(), since, skip_meta, depth + 1, left)
        {
            return true;
        }
    }
    false
}

/// After first CLI output, silence is not a stall while the tree, worktree,
/// an evidence dir, or a pending ScheduleWakeup is still live.
pub(crate) fn silence_is_live(
    saw_output: bool,
    descendant_activity: bool,
    worktree_activity: bool,
    evidence_activity: bool,
    wakeup_pending: bool,
) -> bool {
    saw_output && (descendant_activity || worktree_activity || evidence_activity || wakeup_pending)
}

/// How long after a ScheduleWakeup's delay atr still treats silence as live.
pub(crate) const WAKEUP_GRACE: Duration = Duration::from_secs(120);

/// What one stdout line does to a pending Claude Code `ScheduleWakeup`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WakeNote {
    Unchanged,
    Clear,
    Until(SystemTime),
}

/// Last tool event on this stream-json line. A `ScheduleWakeup` with a
/// positive `delaySeconds` holds liveness until that delay plus [`WAKEUP_GRACE`].
/// `stop: true`, a non-positive delay, or any other tool clears the hold.
/// Lines with no tool use leave the hold alone.
pub(crate) fn note_schedule_wakeup(line: &str, now: SystemTime) -> WakeNote {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return WakeNote::Unchanged;
    };
    let Some(tool) = last_tool_use(&v) else {
        return WakeNote::Unchanged;
    };
    let name = tool.get("name").and_then(|n| n.as_str()).unwrap_or("");
    if name != "ScheduleWakeup" {
        return WakeNote::Clear;
    }
    let input = tool
        .get("input")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if input.get("stop").and_then(|s| s.as_bool()) == Some(true) {
        return WakeNote::Clear;
    }
    match wakeup_delay(&input) {
        Some(delay) => WakeNote::Until(now + delay + WAKEUP_GRACE),
        None => WakeNote::Clear,
    }
}

fn last_tool_use(v: &serde_json::Value) -> Option<&serde_json::Value> {
    let from_message = v
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.iter().rev().find(|item| is_tool_use(item)));
    if from_message.is_some() {
        return from_message;
    }
    if let Some(found) = v
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.iter().rev().find(|item| is_tool_use(item)))
    {
        return Some(found);
    }
    if is_tool_use(v) {
        return Some(v);
    }
    None
}

fn is_tool_use(v: &serde_json::Value) -> bool {
    v.get("type").and_then(|t| t.as_str()) == Some("tool_use")
}

fn wakeup_delay(input: &serde_json::Value) -> Option<Duration> {
    let raw = input
        .get("delaySeconds")
        .or_else(|| input.get("delay_seconds"))
        .or_else(|| input.get("seconds"))?;
    let secs = if let Some(n) = raw.as_f64() {
        n
    } else {
        let s = raw.as_str()?.trim();
        if let Ok(d) = crate::duration::parse_duration(s) {
            return (!d.is_zero()).then_some(d);
        }
        s.parse::<f64>().ok()?
    };
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(secs))
}

/// Pending wakeup is live until `until` (delay + grace), and never past the
/// run wall-clock deadline.
pub(crate) fn wakeup_covers(until: SystemTime, run_deadline: SystemTime, now: SystemTime) -> bool {
    now < until.min(run_deadline)
}

fn apply_kill(root: u32, tree: &[u32], sig: i32) {
    for &pid in tree.iter().rev() {
        unsafe {
            libc::kill(-(pid as i32), sig);
            libc::kill(pid as i32, sig);
        }
    }
    kill_group(root, sig);
    unsafe {
        libc::kill(root as i32, sig);
    }
}

/// Kill the CLI session and every descendant, including those that called `setsid`.
pub fn kill_process_tree(root: u32, sig: i32) {
    if root == 0 {
        return;
    }
    let tree = descendant_pids(root);
    apply_kill(root, &tree, sig);
}

/// Force-cancel: TERM then KILL the snapshotted tree so orphans cannot reparent.
pub fn terminate_tree_now(root: u32) {
    if root == 0 {
        return;
    }
    let tree = descendant_pids(root);
    apply_kill(root, &tree, libc::SIGTERM);
    apply_kill(root, &tree, libc::SIGKILL);
}

/// Prompt/system files for a run. Dir workspaces keep these in the state
/// directory so atr does not create `.atr/` inside the user's folder.
pub fn runtime_files_dir(
    state_db: &Path,
    key: &str,
    worktree: &Path,
    dir_workspace: bool,
) -> std::path::PathBuf {
    if dir_workspace {
        let root = state_db.parent().unwrap_or_else(|| Path::new("."));
        root.join("prompts").join(key)
    } else {
        worktree.join(".atr")
    }
}

/// The agent child process: argv, cwd, piped stdio, and the spec's env.
///
/// `current_dir` alone does not update `$PWD`, and OpenCode 2.x takes its
/// project directory from `$PWD`; without the explicit `PWD` it runs (and
/// edits files) in whatever folder atr itself was started from, which can be
/// the main checkout or its parent.
pub(crate) fn agent_command(spec: &crate::providers::CommandSpec) -> Command {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .env("PWD", &spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    cmd
}

pub async fn run_cli(
    db: &Db,
    cfg: &Config,
    provider: &Provider,
    worktree: &Path,
    prompt: &str,
    session: Option<&str>,
    new_session: bool,
    run_id: i64,
    turn_id: i64,
    task_key: &str,
    inflight_pid: Arc<Mutex<Option<u32>>>,
    path_prepend: Option<&Path>,
    fork_from: Option<&str>,
    system_prompt: Option<&Path>,
    dir_workspace: bool,
    files_dir: &Path,
) -> Result<RunResult> {
    if provider.kind == "grok"
        && provider.plugin
        && new_session
        && fork_from.is_none()
        && !cfg.dry_run
    {
        let dir = crate::plugin::ensure_plugin(&cfg.state_db, &cfg.plugin.test_command)?;
        let hook = format!("http://{}/hooks", cfg.listen.trim());
        return crate::grok_stdio::run(
            db,
            provider,
            worktree,
            &dir,
            prompt,
            session,
            run_id,
            task_key,
            &hook,
            &crate::mcp::hook_env(&cfg.mcp),
            &cfg.plugin.test_command,
            inflight_pid,
            provider.run_timeout,
        )
        .await;
    }

    std::fs::create_dir_all(files_dir)?;
    let prompt_path = files_dir.join("prompt.md");
    std::fs::write(&prompt_path, prompt)?;

    let mut spec = crate::providers::build_command_opts(
        provider,
        worktree,
        &prompt_path,
        prompt,
        session,
        new_session,
        fork_from,
        system_prompt,
    )?;
    if dir_workspace {
        crate::providers::apply_dir_confinement(provider, &mut spec, worktree);
    }
    if let Ok(Some(task)) = db.get_task(task_key) {
        if crate::deny::applies(cfg, &task) {
            crate::deny::apply_to_spec(
                &provider.kind,
                &mut spec,
                &crate::deny::effective_rules(&cfg.telegram.deny),
            );
        }
    }
    tracing::info!(
        provider = %provider.name,
        program = %spec.program.display(),
        args = ?display_args(&spec),
        "starting CLI"
    );

    if cfg.dry_run {
        return Ok(RunResult {
            outcome: "success".into(),
            exit_code: Some(0),
            session_id: session.map(|s| s.to_string()),
            usage: UsageNumbers::default(),
            usage_raw: vec![],
            snippet: "dry-run".into(),
            classified: None,
            stderr: String::new(),
        });
    }

    let mut cmd = agent_command(&spec);
    cmd.env("ATR_PROVIDER", &provider.name);
    if let Some(extra) = path_prepend {
        let mut path = extra.display().to_string();
        if let Ok(old) = std::env::var("PATH") {
            path.push(':');
            path.push_str(&old);
        }
        cmd.env("PATH", path);
        cmd.env("ATR_SHADOW", "1");
        cmd.env(
            "ATR_SHADOW_GH_LOG",
            worktree.join(".atr").join("gh.log").display().to_string(),
        );
        cmd.env_remove("GH_TOKEN");
        cmd.env_remove("GITHUB_TOKEN");
        if !cfg.shadow.gh_token_env.is_empty() {
            cmd.env_remove(&cfg.shadow.gh_token_env);
        }
        if !cfg.github.cli.is_empty() {
            match crate::shadow::resolve_github_cli(&cfg.github.cli) {
                Ok(real) => {
                    cmd.env("ATR_SHADOW_GH_REAL", real.display().to_string());
                }
                Err(e) => {
                    tracing::error!("shadow gh resolve: {e:#}");
                    anyhow::bail!("{e:#}");
                }
            }
        }
    }
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = crate::util::retry_exec_busy(|| cmd.spawn())
        .with_context(|| format!("spawn {} ({})", spec.program.display(), provider.name))?;
    let pid = child.id().unwrap_or(0);
    let mut seen_descendants = HashSet::new();
    let mut last_activity = HashMap::new();
    let mut window_start = SystemTime::now();
    if pid > 0 {
        db.set_run_pid(run_id, pid)?;
        *inflight_pid.lock().unwrap() = Some(pid);
        note_descendants(pid, &mut seen_descendants);
        last_activity = sample_tree_activity(pid);
    }

    if let Some(text) = spec.stdin_text {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes()).await;
        }
    } else {
        drop(child.stdin.take());
    }

    let stdout = child.stdout.take().context("cli stdout")?;
    let stderr = child.stderr.take().context("cli stderr")?;
    let err_buf = Arc::new(Mutex::new(String::new()));
    let err_clone = err_buf.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(mut buf) = err_clone.lock() {
                buf.push_str(&line);
                buf.push('\n');
            }
        }
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut usage = UsageNumbers::default();
    let mut usage_raw = Vec::new();
    let mut session_id_found = session.map(|s| s.to_string());
    let mut snippet = String::new();
    let mut classified = None;
    let mut saw_error_event = false;
    let mut stdout_blob = String::new();

    let heartbeat = if provider.health.heartbeat_timeout > Duration::ZERO {
        provider.health.heartbeat_timeout
    } else {
        provider.heartbeat_timeout
    };
    let startup = if provider.health.startup_timeout > Duration::ZERO {
        provider.health.startup_timeout
    } else {
        heartbeat
    };
    let run_cap = provider.run_timeout;
    let started = Instant::now();
    let started_wall = SystemTime::now();
    let evidence_roots = db
        .get_task(task_key)
        .ok()
        .flatten()
        .map(|t| cfg.liveness_paths_for(&t))
        .unwrap_or_default();
    let mut wakeup_until: Option<SystemTime> = None;
    let mut saw_output = false;
    let mut next_beat = Instant::now() + startup;

    loop {
        let until_beat = next_beat.saturating_duration_since(Instant::now());
        let until_cap = run_cap.saturating_sub(started.elapsed());
        if until_cap.is_zero() {
            tracing::warn!(provider = %provider.name, run_id, "run wall-clock cap exceeded");
            note_descendants(pid, &mut seen_descendants);
            terminate(pid, cfg.kill_grace).await;
            let _ = child.wait().await;
            reap_leftovers(&seen_descendants, cfg.kill_grace);
            return Ok(finish(
                crate::config::RUN_TIMEOUT_OUTCOME,
                None,
                session_id_found,
                usage,
                usage_raw,
                snippet,
                Some(ErrorClass::Other),
                String::new(),
            ));
        }
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        saw_output = true;
                        next_beat = Instant::now() + heartbeat;
                        window_start = SystemTime::now();
                        last_activity = sample_tree_activity(pid);
                        let _ = db.touch_run(run_id);
                        note_descendants(pid, &mut seen_descendants);
                        stdout_blob.push_str(&line);
                        stdout_blob.push('\n');
                        let _ = crate::reported::store_claude_line(
                            db,
                            provider,
                            &line,
                            &crate::clock::Clock::system(),
                        );
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                            if crate::handoff::should_store_event(&v) {
                                let _ = db.insert_event(
                                    run_id,
                                    &crate::handoff::event_kind(&v),
                                    &line,
                                );
                            }
                            if let Some(id) = session_id(&v) {
                                session_id_found = Some(id.clone());
                                let _ = db.set_run_session(run_id, &id);
                                let _ = db.set_provider_session(
                                    task_key,
                                    Some(&provider.name),
                                    Some(&id),
                                );
                            }
                        }
                        match note_schedule_wakeup(&line, SystemTime::now()) {
                            WakeNote::Until(until) => wakeup_until = Some(until),
                            WakeNote::Clear => wakeup_until = None,
                            WakeNote::Unchanged => {}
                        }
                        if let Some(ev) = parse_line(&provider.kind, &line) {
                            apply_event(
                                &provider.kind,
                                ev,
                                &mut usage,
                                &mut usage_raw,
                                &mut session_id_found,
                                &mut snippet,
                                &mut classified,
                                &mut saw_error_event,
                                db,
                                run_id,
                                task_key,
                                &provider.name,
                            )?;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("stdout read: {e}");
                        break;
                    }
                }
            }
            _ = sleep(until_beat) => {
                note_descendants(pid, &mut seen_descendants);
                let now_act = sample_tree_activity(pid);
                let grew = tree_activity_grew(&last_activity, &now_act);
                let files = worktree_touched_since(worktree, window_start);
                let evidence = paths_touched_since(&evidence_roots, window_start);
                let run_deadline = started_wall.checked_add(run_cap).unwrap_or(started_wall);
                let wakeup = wakeup_until
                    .is_some_and(|until| wakeup_covers(until, run_deadline, SystemTime::now()));
                last_activity = now_act;
                if silence_is_live(saw_output, grew, files, evidence, wakeup) {
                    tracing::debug!(
                        provider = %provider.name,
                        run_id,
                        evidence,
                        wakeup,
                        "heartbeat silence; process tree, worktree, evidence, or wakeup still active"
                    );
                    let _ = db.touch_run(run_id);
                    next_beat = Instant::now() + heartbeat;
                    window_start = SystemTime::now();
                    continue;
                }
                let (outcome, class) = if !saw_output {
                    tracing::warn!(
                        provider = %provider.name,
                        run_id,
                        "startup timeout; no first output"
                    );
                    ("unavailable", ErrorClass::Unavailable)
                } else {
                    tracing::warn!(
                        provider = %provider.name,
                        run_id,
                        "heartbeat timeout; killing process group"
                    );
                    ("stalled", ErrorClass::Other)
                };
                note_descendants(pid, &mut seen_descendants);
                terminate(pid, cfg.kill_grace).await;
                let _ = child.wait().await;
                reap_leftovers(&seen_descendants, cfg.kill_grace);
                return Ok(finish(
                    outcome,
                    None,
                    session_id_found,
                    usage,
                    usage_raw,
                    snippet,
                    Some(class),
                    String::new(),
                ));
            }
        }
    }

    note_descendants(pid, &mut seen_descendants);
    let status = child.wait().await?;
    reap_leftovers(&seen_descendants, cfg.kill_grace);
    let code = status.code();
    let stderr_text = err_buf.lock().unwrap().clone();
    if usage.input == 0 && usage.output == 0 && usage.cache_read == 0 {
        for ev in parse_blob(&provider.kind, &stdout_blob) {
            apply_event(
                &provider.kind,
                ev,
                &mut usage,
                &mut usage_raw,
                &mut session_id_found,
                &mut snippet,
                &mut classified,
                &mut saw_error_event,
                db,
                run_id,
                task_key,
                &provider.name,
            )?;
        }
    }
    if db.events_for_run(run_id).unwrap_or_default().is_empty() && !stdout_blob.trim().is_empty() {
        let _ = db.insert_event(run_id, "stdout", stdout_blob.trim());
    }
    let _ = crate::reported::store_claude_transcript(
        db,
        provider,
        &stdout_blob,
        &crate::clock::Clock::system(),
    );
    // Limit/auth only from structured error events, and only when the CLI
    // failed or emitted an error/result event that says so.
    if !saw_error_event && status.success() {
        classified = None;
    }
    // Every usage/result event counts. A recovered permission denial on an
    // earlier event must not return true from result_needs_attention, or a
    // later PASS is still stored as needs_attention.
    let blocked = usage_raw.iter().any(result_needs_attention);
    let outcome = if blocked {
        "needs_attention"
    } else if status.success() && !saw_error_event {
        "success"
    } else {
        match classified {
            Some(ErrorClass::Limit) => "limit",
            Some(ErrorClass::Auth) => "auth",
            Some(ErrorClass::Unavailable) => "unavailable",
            _ => "failed",
        }
    };

    if outcome != "success" {
        tracing::warn!(
            provider = %provider.name,
            task = %task_key,
            exit = ?code,
            outcome,
            stderr = %truncate(&stderr_text, 2000),
            last_output = %last_lines(&stdout_blob, 12),
            "CLI run failed"
        );
    }

    if let Some(sid) = &session_id_found {
        let _ = db.set_run_session(run_id, sid);
        let _ = db.set_provider_session(task_key, Some(&provider.name), Some(sid));
        if provider.kind == "codex" && provider.model.trim().is_empty() {
            // `codex exec --json` never names the model; its rollout does.
            let home = codex_home();
            let sid_owned = sid.clone();
            if let Ok(Some(model)) =
                tokio::task::spawn_blocking(move || codex_model_from_rollout(&home?, &sid_owned))
                    .await
            {
                let _ = db.set_run_model(run_id, &model);
            }
        }
        if provider.kind == "grok" {
            if let Some(u) = read_grok_usage(&provider.cli, sid).await {
                usage = u.clone();
                usage_raw.push(serde_json::json!({
                    "source": "grok usage",
                    "sessionId": sid,
                    "usage": {
                        "inputTokens": u.input + u.cache_read,
                        "cachedReadTokens": u.cache_read,
                        "cacheCreationTokens": u.cache_write,
                        "outputTokens": u.output,
                        "cost_usd": u.cost_usd,
                    }
                }));
            }
        }
    }
    let _ = turn_id;

    Ok(finish(
        outcome,
        code,
        session_id_found,
        usage,
        usage_raw,
        snippet,
        classified,
        stderr_text,
    ))
}

fn codex_home() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("CODEX_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(h));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"))
}

/// Model from the first `turn_context` in Codex's rollout file for `sid`
/// (`<home>/sessions/YYYY/MM/DD/rollout-<ts>-<sid>.jsonl`). Newest dirs first.
pub fn codex_model_from_rollout(home: &Path, sid: &str) -> Option<String> {
    if sid.is_empty() || sid.contains('/') {
        return None;
    }
    let suffix = format!("-{sid}.jsonl");
    let file = find_newest(&home.join("sessions"), &suffix, 4)?;
    let text = std::fs::read_to_string(file).ok()?;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let model = match v.get("type").and_then(|t| t.as_str()) {
            Some("turn_context") => v.pointer("/payload/model"),
            Some("event_msg") => v.pointer("/payload/thread_settings/model"),
            _ => None,
        };
        if let Some(m) = model.and_then(|m| m.as_str()).filter(|m| !m.is_empty()) {
            return Some(m.to_string());
        }
    }
    None
}

fn find_newest(dir: &Path, suffix: &str, depth: u32) -> Option<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    entries.reverse();
    for p in entries {
        if p.is_dir() {
            if depth > 0 {
                if let Some(f) = find_newest(&p, suffix, depth - 1) {
                    return Some(f);
                }
            }
        } else if p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(suffix))
        {
            return Some(p);
        }
    }
    None
}

async fn read_grok_usage(cli: &Path, sid: &str) -> Option<UsageNumbers> {
    let out = tokio::process::Command::new(cli)
        .args(["usage", sid])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    crate::providers::parse_grok_usage_cli(&v)
}

fn apply_event(
    kind: &str,
    ev: ParsedEvent,
    usage: &mut UsageNumbers,
    usage_raw: &mut Vec<serde_json::Value>,
    session_id_found: &mut Option<String>,
    snippet: &mut String,
    classified: &mut Option<ErrorClass>,
    saw_error_event: &mut bool,
    db: &Db,
    run_id: i64,
    task_key: &str,
    provider: &str,
) -> Result<()> {
    match ev {
        ParsedEvent::Heartbeat => {}
        ParsedEvent::Session(id) => {
            *session_id_found = Some(id.clone());
            let _ = db.set_run_session(run_id, &id);
            let _ = db.set_provider_session(task_key, Some(provider), Some(&id));
        }
        ParsedEvent::Usage {
            usage: u,
            raw,
            result_text,
            is_error,
        } => {
            if let Some(id) = session_id(&raw) {
                *session_id_found = Some(id.clone());
                let _ = db.set_run_session(run_id, &id);
                let _ = db.set_provider_session(task_key, Some(provider), Some(&id));
            }
            if is_error {
                *saw_error_event = true;
                if classified.is_none() {
                    *classified = classify_error_value(&raw);
                }
            }
            usage.merge(&u);
            usage_raw.push(raw);
            if let Some(t) = result_text {
                *snippet = truncate(&t, 400);
            }
            if let Some(ratio) = cache_hit_ratio(kind, usage) {
                tracing::info!(
                    kind,
                    hit = format!("{:.1}%", ratio * 100.0),
                    "cache-hit ratio"
                );
            }
        }
        ParsedEvent::Failed(msg) => {
            *saw_error_event = true;
            *snippet = truncate(&msg, 400);
            if classified.is_none() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&format!(
                    r#"{{"type":"turn.failed","error":{{"message":{}}}}}"#,
                    serde_json::Value::String(msg.clone())
                )) {
                    *classified = classify_error_value(&v);
                }
            }
        }
    }
    Ok(())
}

fn finish(
    outcome: &str,
    exit_code: Option<i32>,
    session_id: Option<String>,
    usage: UsageNumbers,
    usage_raw: Vec<serde_json::Value>,
    snippet: String,
    classified: Option<ErrorClass>,
    stderr: String,
) -> RunResult {
    RunResult {
        outcome: outcome.into(),
        exit_code,
        session_id,
        usage,
        usage_raw,
        snippet,
        classified,
        stderr,
    }
}

async fn terminate(pid: u32, grace: Duration) {
    if pid == 0 {
        return;
    }
    let tree = descendant_pids(pid);
    apply_kill(pid, &tree, libc::SIGTERM);
    let start = Instant::now();
    while start.elapsed() < grace {
        if tree_dead(pid, &tree) {
            return;
        }
        sleep(Duration::from_millis(40)).await;
    }
    if !tree_dead(pid, &tree) {
        apply_kill(pid, &tree, libc::SIGKILL);
    }
}

fn tree_dead(root: u32, tree: &[u32]) -> bool {
    !crate::db::pid_alive(i64::from(root))
        && tree.iter().all(|p| !crate::db::pid_alive(i64::from(*p)))
}

fn note_descendants(root: u32, into: &mut HashSet<u32>) {
    if root == 0 {
        return;
    }
    for p in descendant_pids(root) {
        into.insert(p);
    }
}

fn reap_leftovers(pids: &HashSet<u32>, grace: Duration) {
    let alive: Vec<u32> = pids
        .iter()
        .copied()
        .filter(|&p| p > 0 && crate::db::pid_alive(i64::from(p)))
        .collect();
    if alive.is_empty() {
        return;
    }
    tracing::info!(n = alive.len(), "reaping leftover descendant processes");
    reap_leftovers_now(&alive, grace);
}

/// TERM then KILL leftover pids (and their groups) after the CLI has exited.
pub fn reap_leftovers_now(pids: &[u32], grace: Duration) {
    for &p in pids {
        if p == 0 || !crate::db::pid_alive(i64::from(p)) {
            continue;
        }
        unsafe {
            libc::kill(-(p as i32), libc::SIGTERM);
            libc::kill(p as i32, libc::SIGTERM);
        }
    }
    let start = std::time::Instant::now();
    while start.elapsed() < grace {
        if pids
            .iter()
            .all(|p| *p == 0 || !crate::db::pid_alive(i64::from(*p)))
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    for &p in pids {
        if p > 0 && crate::db::pid_alive(i64::from(p)) {
            unsafe {
                libc::kill(-(p as i32), libc::SIGKILL);
                libc::kill(p as i32, libc::SIGKILL);
            }
        }
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        format!("{}…", &s[..n])
    }
}

fn last_lines(s: &str, n: usize) -> String {
    let mut lines: Vec<&str> = s.lines().collect();
    if lines.len() > n {
        lines = lines.split_off(lines.len() - n);
    }
    lines.join("\n")
}

fn display_args(spec: &CommandSpec) -> Vec<String> {
    spec.args
        .iter()
        .map(|a| {
            if a.len() > 80 {
                format!("{}…", &a[..80])
            } else {
                a.clone()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command as StdCommand, Stdio as StdStdio};

    #[test]
    fn kill_process_tree_reaches_setsid_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let parent_file = dir.path().join("parent.pid");
        let orphan_file = dir.path().join("orphan.pid");
        let script = format!(
            r#"
import os, sys, time
open({parent:?}, "w").write(str(os.getpid()) + "\n")
pid = os.fork()
if pid == 0:
    os.setsid()
    open({orphan:?}, "w").write(str(os.getpid()) + "\n")
    time.sleep(600)
    os._exit(0)
time.sleep(600)
"#,
            parent = parent_file,
            orphan = orphan_file
        );
        let mut child = StdCommand::new("python3")
            .arg("-c")
            .arg(script)
            .stdin(StdStdio::null())
            .stdout(StdStdio::null())
            .stderr(StdStdio::null())
            .spawn()
            .expect("spawn python tree");
        let parent_pid = child.id();
        let start = std::time::Instant::now();
        let orphan = loop {
            if let Ok(text) = std::fs::read_to_string(&orphan_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    break pid;
                }
            }
            if start.elapsed() > Duration::from_secs(3) {
                let _ = child.kill();
                panic!("orphan pid file not written");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            crate::db::pid_alive(i64::from(orphan)),
            "setsid grandchild should be alive before kill"
        );
        terminate_tree_now(parent_pid);
        let _ = child.wait();
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !crate::db::pid_alive(i64::from(parent_pid)),
            "parent should be dead"
        );
        assert!(
            !crate::db::pid_alive(i64::from(orphan)),
            "setsid grandchild {orphan} must not be left under init"
        );
    }

    #[test]
    fn reap_leftovers_after_parent_exits() {
        let dir = tempfile::tempdir().unwrap();
        let orphan_file = dir.path().join("orphan.pid");
        let script = format!(
            r#"
import os, time
pid = os.fork()
if pid == 0:
    os.setsid()
    open({orphan:?}, "w").write(str(os.getpid()) + "\n")
    time.sleep(600)
    os._exit(0)
os._exit(0)
"#,
            orphan = orphan_file
        );
        let status = StdCommand::new("python3")
            .arg("-c")
            .arg(script)
            .stdin(StdStdio::null())
            .stdout(StdStdio::null())
            .stderr(StdStdio::null())
            .status()
            .expect("spawn python orphan");
        assert!(status.success(), "parent should exit 0");
        let start = std::time::Instant::now();
        let orphan = loop {
            if let Ok(text) = std::fs::read_to_string(&orphan_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    break pid;
                }
            }
            if start.elapsed() > Duration::from_secs(3) {
                panic!("orphan pid file not written");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            crate::db::pid_alive(i64::from(orphan)),
            "setsid child must survive a normal parent exit"
        );
        reap_leftovers_now(&[orphan], Duration::from_millis(200));
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !crate::db::pid_alive(i64::from(orphan)),
            "leftover {orphan} must be reaped after a normal run exit"
        );
    }

    #[test]
    fn dir_workspace_prompt_lives_in_state_dir() {
        let state = Path::new("/var/lib/atr/state.db");
        let wt = Path::new("/Users/me/notes");
        let dir = runtime_files_dir(state, "task-notes", wt, true);
        assert_eq!(dir, Path::new("/var/lib/atr/prompts/task-notes"));
        let git = runtime_files_dir(state, "task-git", wt, false);
        assert_eq!(git, Path::new("/Users/me/notes/.atr"));
    }

    #[test]
    fn silence_is_live_needs_output_and_activity() {
        assert!(
            !silence_is_live(false, true, true, true, true),
            "startup timeout is unchanged even if a child exists"
        );
        assert!(
            silence_is_live(true, true, false, false, false),
            "descendant CPU/IO extends the heartbeat"
        );
        assert!(
            silence_is_live(true, false, true, false, false),
            "worktree file activity extends the heartbeat"
        );
        assert!(
            silence_is_live(true, false, false, true, false),
            "evidence-dir writes extend the heartbeat"
        );
        assert!(
            silence_is_live(true, false, false, false, true),
            "a pending ScheduleWakeup extends the heartbeat"
        );
        assert!(
            !silence_is_live(true, false, false, false, false),
            "true CLI hang still stalls when nothing is configured and no wakeup is pending"
        );
    }

    #[test]
    fn tree_activity_grew_on_cpu_io_not_idle_or_new_pid() {
        let mut prev = HashMap::new();
        prev.insert(
            1,
            ProcActivity {
                cpu_ticks: 10,
                io_bytes: 4,
            },
        );
        let mut same = HashMap::new();
        same.insert(
            1,
            ProcActivity {
                cpu_ticks: 10,
                io_bytes: 4,
            },
        );
        assert!(!tree_activity_grew(&prev, &same));

        let mut noise = same.clone();
        noise.insert(
            1,
            ProcActivity {
                cpu_ticks: 11,
                io_bytes: 4,
            },
        );
        assert!(
            !tree_activity_grew(&prev, &noise),
            "a single scheduler tick on a sleeping process is not liveness"
        );

        let mut cpu = same.clone();
        cpu.insert(
            1,
            ProcActivity {
                cpu_ticks: 16,
                io_bytes: 4,
            },
        );
        assert!(tree_activity_grew(&prev, &cpu));

        let mut io = same.clone();
        io.insert(
            1,
            ProcActivity {
                cpu_ticks: 10,
                io_bytes: 5000,
            },
        );
        assert!(tree_activity_grew(&prev, &io));

        let mut child = same;
        child.insert(
            2,
            ProcActivity {
                cpu_ticks: 80,
                io_bytes: 0,
            },
        );
        assert!(
            !tree_activity_grew(&prev, &child),
            "a new pid is a baseline, not proof of work (stall fixture children)"
        );
    }

    #[test]
    fn worktree_touched_since_sees_new_file_and_skips_atr() {
        let dir = tempfile::tempdir().unwrap();
        let before = SystemTime::now() - Duration::from_secs(2);
        std::fs::write(dir.path().join("out.log"), "driver\n").unwrap();
        assert!(worktree_touched_since(dir.path(), before));

        let future = SystemTime::now() + Duration::from_secs(60);
        assert!(!worktree_touched_since(dir.path(), future));

        let atr = dir.path().join(".atr");
        std::fs::create_dir_all(&atr).unwrap();
        std::fs::write(atr.join("prompt.md"), "atr file\n").unwrap();
        assert!(
            !worktree_touched_since(dir.path(), future),
            ".atr/ writes are atr's own and must not look like agent work"
        );
    }

    #[test]
    fn evidence_dir_mtime_counts_and_missing_dir_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let before = SystemTime::now() - Duration::from_secs(2);
        let evidence = dir.path().join("lane");
        std::fs::create_dir_all(evidence.join("shots")).unwrap();
        std::fs::write(evidence.join("shots").join("log.txt"), "maestro\n").unwrap();
        let roots = [evidence.clone()];
        assert!(paths_touched_since(&roots, before));
        let future = SystemTime::now() + Duration::from_secs(60);
        assert!(!paths_touched_since(&roots, future));
        assert!(!paths_touched_since(&[dir.path().join("missing")], before));
    }

    #[test]
    fn schedule_wakeup_holds_until_delay_plus_grace_and_other_tools_clear() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let line = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"waiting"},{"type":"tool_use","name":"ScheduleWakeup","input":{"delaySeconds":1560}}]}}"#;
        match note_schedule_wakeup(line, now) {
            WakeNote::Until(until) => {
                assert_eq!(until, now + Duration::from_secs(1560) + WAKEUP_GRACE);
            }
            other => panic!("expected hold, got {other:?}"),
        }
        let snake = r#"{"type":"tool_use","name":"ScheduleWakeup","input":{"delay_seconds":90}}"#;
        assert!(matches!(
            note_schedule_wakeup(snake, now),
            WakeNote::Until(_)
        ));
        let stop = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"ScheduleWakeup","input":{"stop":true}}]}}"#;
        assert_eq!(note_schedule_wakeup(stop, now), WakeNote::Clear);
        let bash = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"true"}}]}}"#;
        assert_eq!(note_schedule_wakeup(bash, now), WakeNote::Clear);
        let text = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"still waiting"}]}}"#;
        assert_eq!(note_schedule_wakeup(text, now), WakeNote::Unchanged);
        assert_eq!(note_schedule_wakeup("not-json", now), WakeNote::Unchanged);

        let until = now + Duration::from_secs(1800);
        let deadline = now + Duration::from_secs(600);
        assert!(wakeup_covers(
            until,
            deadline,
            now + Duration::from_secs(100)
        ));
        assert!(
            !wakeup_covers(until, deadline, now + Duration::from_secs(600)),
            "the run wall-clock cap ends the hold"
        );
        let short = now + Duration::from_secs(30);
        let long_deadline = now + Duration::from_secs(3600);
        assert!(!wakeup_covers(
            short,
            long_deadline,
            now + Duration::from_secs(30)
        ));
    }

    #[test]
    fn parse_cputime_linux_and_macos() {
        assert_eq!(super::parse_cputime("00:00:01"), Some(1));
        assert_eq!(super::parse_cputime("1-00:00:02"), Some(86402));
        assert_eq!(super::parse_cputime("1:02.50"), Some(62));
        assert_eq!(super::parse_cputime(""), None);
    }
}

#[cfg(test)]
mod codex_model_tests {
    use super::*;

    #[test]
    fn codex_model_read_from_rollout_turn_context() {
        let home = tempfile::tempdir().unwrap();
        let day = home.path().join("sessions/2026/10/15");
        std::fs::create_dir_all(&day).unwrap();
        let sid = "01a13eb0-56b8-7781-8407-3b0cd30dfd82";
        std::fs::write(
            day.join(format!("rollout-2026-10-15T11-31-46-{sid}.jsonl")),
            concat!(
                r#"{"type":"session_meta","payload":{"id":"x"}}"#,
                "\n",
                r#"{"type":"turn_context","payload":{"turn_id":"t","model":"gpt-6.1-sol"}}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(day.join("rollout-other-zzz.jsonl"), "{}\n").unwrap();
        assert_eq!(
            codex_model_from_rollout(home.path(), sid).as_deref(),
            Some("gpt-6.1-sol")
        );
        assert_eq!(codex_model_from_rollout(home.path(), "missing"), None);
        assert_eq!(codex_model_from_rollout(home.path(), "../x"), None);
    }
    #[test]
    fn agent_command_sets_pwd_to_the_worktree() {
        let spec = crate::providers::CommandSpec {
            program: PathBuf::from("opencode"),
            args: vec!["run".into()],
            cwd: PathBuf::from("/wt/local-0"),
            stdin_text: None,
            env: vec![("OPENCODE_CONFIG_CONTENT".into(), "{}".into())],
        };
        let cmd = agent_command(&spec);
        let std = cmd.as_std();
        assert_eq!(std.get_current_dir(), Some(Path::new("/wt/local-0")));
        let envs: Vec<_> = std.get_envs().collect();
        assert!(
            envs.contains(&(
                std::ffi::OsStr::new("PWD"),
                Some(std::ffi::OsStr::new("/wt/local-0"))
            )),
            "{envs:?}"
        );
        assert!(envs
            .iter()
            .any(|(k, _)| *k == std::ffi::OsStr::new("OPENCODE_CONFIG_CONTENT")));
    }
}
