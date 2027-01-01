use super::format::nonempty;
use crate::config::Config;
use crate::db::{Db, RunRow, Task, VerifyCheck};
use crate::notify::Event;
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertCard {
    pub task_key: String,
    pub state_key: String,
    pub chain_key: String,
    pub text: String,
    pub is_terminal_failure: bool,
}

#[derive(Debug, Clone)]
pub struct AlertContext {
    pub task_key: String,
    pub chain_key: String,
    pub title: String,
    pub issue: Option<i64>,
    pub issue_url: Option<String>,
    pub pr_url: Option<String>,
    pub event: Event,
    pub raw_body: String,
    pub result_text: String,
    pub hold_reason: String,
    pub is_git_repo: bool,
    pub has_git_diff: bool,
    pub has_worktree: bool,
    pub host: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub duration: Option<Duration>,
    pub attempt: Option<usize>,
    pub max_attempts: Option<usize>,
    pub tests_changed: Vec<(String, Option<(u64, u64)>)>,
    pub failed_check: Option<(String, i64, Option<String>)>,
    pub last_exit_code: Option<i64>,
    /// `[[repo]] owner` this needs_attention went back to (#424); `None` =
    /// no owner or a human class, and the card reads as before.
    pub owner: Option<String>,
}

pub fn short_hostname() -> String {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| {
        crate::util::output_within(
            &mut std::process::Command::new("hostname"),
            crate::util::LOCAL_CMD_TIMEOUT,
        )
        .ok()
        .and_then(|o| {
            let raw = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let short = raw.split('.').next().unwrap_or("").trim().to_string();
            (!short.is_empty()).then_some(short)
        })
        .unwrap_or_else(|| "host".into())
    })
    .clone()
}

pub fn issue_url_for_task(cfg: &Config, task: &Task) -> Option<String> {
    let n = task.issue?;
    if n <= 0 {
        return None;
    }
    let slug = cfg
        .repo_for_task(task)
        .map(|r| r.github)
        .filter(|s| !s.trim().is_empty())?;
    Some(format!("https://github.com/{}/issues/{n}", slug.trim()))
}

pub fn pr_number_from_url(url: &str) -> Option<u64> {
    let trimmed = url.trim().trim_end_matches('/');
    let (_, num) = trimmed.rsplit_once("/pull/")?;
    let digits = num.split(['/', '?', '#']).next()?;
    digits.parse::<u64>().ok()
}

pub fn exit_code_meaning(code: i64) -> Option<&'static str> {
    match code {
        0 => None,
        1 => Some("exit 1: general error"),
        2 => Some("exit 2: invalid usage or blocked check"),
        124 => Some("exit 124: timed out"),
        126 => Some("exit 126: permission denied"),
        127 => Some("exit 127: command not found"),
        130 => Some("exit 130: interrupted (SIGINT)"),
        137 => Some("exit 137: killed (SIGKILL / out of memory)"),
        143 => Some("exit 143: terminated (SIGTERM)"),
        c if c < 0 => Some("terminated before exit"),
        _ => None,
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let clean = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        clean
    } else {
        format!(
            "{}…",
            clean
                .chars()
                .take(max.saturating_sub(1))
                .collect::<String>()
        )
    }
}

fn run_duration(run: &RunRow) -> Option<Duration> {
    let start = crate::rfc3339::parse(&run.started)?;
    let end = run
        .ended
        .as_deref()
        .and_then(crate::rfc3339::parse)
        .unwrap_or_else(jiff::Timestamp::now);
    let secs = (end - start).as_secs().max(0) as u64;
    Some(Duration::from_secs(secs))
}

fn last_nonempty_line(text: &str) -> Option<String> {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("…[truncated"))
        .map(|l| truncate_chars(l, 110))
}

fn first_nonempty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| truncate_chars(l, 110))
}

fn extract_parens_reason(raw: &str) -> Option<String> {
    let start = raw.rfind('(')?;
    let end = raw.rfind(')')?;
    (end > start + 1).then(|| raw[start + 1..end].trim().to_string())
}

fn extract_protect_tests(checks: &[VerifyCheck]) -> Vec<(String, Option<(u64, u64)>)> {
    for c in checks {
        if c.command == "(protect_tests)" || c.output.contains("reason=tests_modified") {
            let parsed = crate::verify::parse_protect_tests_files(&c.output);
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }
    Vec::new()
}

fn extract_failed_check(checks: &[VerifyCheck]) -> Option<(String, i64, Option<String>)> {
    let c = checks
        .iter()
        .find(|c| !c.passed && c.command != "(protect_tests)")?;
    Some((
        c.command.clone(),
        c.exit_code.into(),
        last_nonempty_line(&c.output),
    ))
}

pub fn build_task_alert(
    db: &Db,
    cfg: &Config,
    event: Event,
    raw_body: &str,
    task: &Task,
) -> AlertCard {
    let runs = db.list_runs(Some(&task.key)).unwrap_or_default();
    let last_run = runs.last();
    let checks = last_run
        .and_then(|r| db.verify_checks_for_run(r.id).ok())
        .unwrap_or_default();
    let tests_changed = extract_protect_tests(&checks);
    let failed_check = extract_failed_check(&checks);
    let provider = last_run
        .map(|r| r.provider.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| task.provider.clone().filter(|s| !s.is_empty()));
    let model = last_run
        .and_then(|r| r.model.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| nonempty(&task.model_override).map(str::to_string))
        .or_else(|| {
            provider
                .as_deref()
                .and_then(|p| cfg.provider(p))
                .map(|p| p.model.clone())
                .filter(|s| !s.is_empty())
        });
    let max_attempts = if event == Event::CapReached {
        provider
            .as_deref()
            .and_then(|p| cfg.provider(p))
            .map(|p| cfg.cap_policy(task, p).stall_resumes as usize)
    } else if cfg.retry.enabled && cfg.retry.max_attempts > 0 {
        Some(cfg.retry.max_attempts as usize)
    } else {
        None
    };
    let attempt = if event == Event::CapReached {
        let n = usize::try_from(task.stall_retries.max(0)).unwrap_or(0);
        if raw_body.contains("resuming same session") {
            Some(n.max(1))
        } else {
            Some(n)
        }
    } else if !runs.is_empty() {
        Some(runs.len())
    } else if task.retry_attempt > 0 {
        Some(usize::try_from(task.retry_attempt).unwrap_or(1))
    } else {
        None
    };
    let chain_key = task
        .parent_key
        .as_deref()
        .and_then(nonempty)
        .unwrap_or(&task.key)
        .to_string();
    let owner = crate::notify::task_needs_attention_owner(cfg, event, raw_body, task);
    let ctx = AlertContext {
        owner,
        task_key: task.key.clone(),
        chain_key,
        title: task.title.clone(),
        issue: task.issue,
        issue_url: issue_url_for_task(cfg, task),
        pr_url: nonempty(&task.result_pr_url)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .map(str::to_string),
        event,
        raw_body: raw_body.to_string(),
        result_text: task.result_text.clone(),
        hold_reason: task.hold_reason.clone(),
        is_git_repo: task.workspace_kind == "git",
        has_git_diff: crate::output::has_stored_diff(&task.result_diff),
        has_worktree: task
            .worktree
            .as_deref()
            .is_some_and(|w| !w.trim().is_empty()),
        host: short_hostname(),
        provider,
        model,
        duration: last_run.and_then(run_duration),
        attempt,
        max_attempts,
        tests_changed,
        failed_check,
        last_exit_code: last_run.and_then(|r| r.exit_code),
    };
    render_card(&ctx)
}

fn is_tests_modified(ctx: &AlertContext) -> bool {
    // A source edit wins over a test edit (#701): the card must not offer
    // `/approve` for tests when the run cannot pass.
    if crate::notify::needs_attention_class(&ctx.raw_body) == "source_modified" {
        return false;
    }
    ctx.event == Event::NeedsAttention
        && (ctx.raw_body.contains("tests_modified") || !ctx.tests_changed.is_empty())
}

fn is_cap_exhausted(ctx: &AlertContext) -> bool {
    (ctx.event == Event::CapReached && !ctx.raw_body.contains("resuming same session"))
        || (ctx.event == Event::NeedsAttention
            && ctx.result_text.contains("run wall-clock cap exceeded"))
}

/// `<key> sent back to <owner>: <what happened> (try N/M)` (#424): no ✋ and
/// no "your attention" for a task its repo owner handles.
fn sent_back_header(key: &str, owner: &str, ctx: &AlertContext) -> String {
    let what = match crate::notify::needs_attention_class(&ctx.raw_body) {
        "tests_modified" => "the agent changed existing tests",
        "source_modified" => "the proof lane edited source files",
        "cap_exhausted" => "hit the run time cap",
        "verify_failed" => "checks failed",
        "review" => "review hit the round limit",
        "no_op" => "no changes made",
        "check_only_modified" => "check-only run modified files",
        "nothing_delivered" => "nothing delivered",
        _ => "needs a decision",
    };
    let tries = match (ctx.attempt, ctx.max_attempts) {
        (Some(n), Some(m)) if m > 0 => format!(" (try {n}/{m})"),
        _ => String::new(),
    };
    format!("↩️ {key} sent back to {owner}: {what}{tries}")
}

pub fn render_card(ctx: &AlertContext) -> AlertCard {
    let key = &ctx.task_key;
    let tests_mod = is_tests_modified(ctx);
    let cap_exhausted = is_cap_exhausted(ctx);
    let is_terminal_failure = matches!(
        ctx.event,
        Event::Failed | Event::NeedsAttention | Event::Held
    ) || cap_exhausted;

    let (state_key, header) = match ctx.event {
        Event::NeedsAttention if ctx.owner.is_some() => (
            "needs_attention".to_string(),
            sent_back_header(key, ctx.owner.as_deref().unwrap_or_default(), ctx),
        ),
        Event::NeedsAttention if tests_mod => (
            "needs_attention:tests_modified".to_string(),
            format!("✋ {key}: Waiting for your OK: the agent changed existing tests"),
        ),
        Event::NeedsAttention if ctx.raw_body.contains("(source_modified)") => (
            "needs_attention:source_modified".to_string(),
            format!("✋ {key}: Needs your attention: the proof lane edited source files"),
        ),
        Event::NeedsAttention if cap_exhausted => (
            "needs_attention:cap_exhausted".to_string(),
            format!("✋ {key}: Hit the run time cap (no resumes left)"),
        ),
        Event::NeedsAttention if ctx.raw_body.contains("verify failed") => (
            "needs_attention:verify_failed".to_string(),
            format!("✋ {key}: Needs your attention: checks failed"),
        ),
        Event::NeedsAttention if ctx.raw_body.contains("(review)") => (
            "needs_attention:review".to_string(),
            format!("✋ {key}: Needs your attention: review hit the round limit"),
        ),
        Event::NeedsAttention if ctx.raw_body.starts_with("NO-OP") => (
            "needs_attention:no_op".to_string(),
            format!("✋ {key}: Needs your attention: agent made no changes"),
        ),
        Event::NeedsAttention if ctx.raw_body.contains("check-only") => (
            "needs_attention:check_only_modified".to_string(),
            format!("✋ {key}: Needs your attention: check-only run modified files"),
        ),
        Event::NeedsAttention => (
            "needs_attention".to_string(),
            format!("✋ {key}: Needs your attention"),
        ),
        Event::Failed => {
            let tries = ctx.attempt.unwrap_or(0);
            let msg = if tries > 1 {
                format!("❌ {key}: Failed after {tries} tries")
            } else {
                format!("❌ {key}: Failed")
            };
            ("failed".to_string(), msg)
        }
        Event::Held => ("held".to_string(), format!("⏸ {key}: Held")),
        Event::Stalled => (
            "stalled".to_string(),
            format!("⏱ {key}: Stalled (no output from agent)"),
        ),
        // #424: a cap park its repo owner has (the owner is set only then).
        Event::CapReached if ctx.owner.is_some() => (
            "cap_reached:exhausted".to_string(),
            sent_back_header(key, ctx.owner.as_deref().unwrap_or_default(), ctx),
        ),
        Event::CapReached if cap_exhausted => (
            "cap_reached:exhausted".to_string(),
            format!("⏳ {key}: Hit the run time cap (no resumes left)"),
        ),
        Event::CapReached => (
            "cap_reached:resume".to_string(),
            format!("⏳ {key}: Hit the run time cap; resuming same session"),
        ),
        Event::Cancelled => ("cancelled".to_string(), format!("🚫 {key}: Cancelled")),
        Event::VerifyRetry => (
            "verify_retry".to_string(),
            format!("🔁 {key}: Checks failed; retrying"),
        ),
        Event::Fallback => (
            "fallback".to_string(),
            format!("↪️ {key}: Switching provider"),
        ),
        Event::Retry => (
            "retry".to_string(),
            format!("🔁 {key}: Retrying after temporary error"),
        ),
        // #685: a proof lane that ended without a PASS is not a ✅.
        Event::Finished => (
            "finished".to_string(),
            match crate::lane_verdict::noted_in(&ctx.raw_body) {
                Some(v) => format!("⚠️ {key}: Finished: proof {}", v.as_str()),
                None => format!("✅ {key}: Finished"),
            },
        ),
        Event::Start => ("start".to_string(), format!("▶️ {key}: Started")),
        Event::Planned => (
            "planned".to_string(),
            format!("📋 {key}: Split into subtasks"),
        ),
        Event::Review => (
            "review".to_string(),
            format!("🔍 {key}: Review requested changes"),
        ),
        Event::QuotaSkip => (
            "quota_skip".to_string(),
            format!("⏸ {key}: Skipped (provider quota or cooldown)"),
        ),
        Event::Compare => ("compare".to_string(), format!("⚖️ {key}: Compare finished")),
        Event::Hook => ("hook".to_string(), format!("🔔 {key}: Event")),
        Event::UpgradeDone => ("upgrade_done".to_string(), "⬆️ atr upgraded".to_string()),
        Event::UpgradeFailed => (
            "upgrade_failed".to_string(),
            "⚠️ atr upgrade failed".to_string(),
        ),
        Event::WaitingForInput => (
            "waiting_for_input".to_string(),
            format!("✋ {key}: Waiting for input"),
        ),
        Event::CacheMiss => (
            "cache_miss".to_string(),
            format!("🧊 {key}: Avoidable prompt-cache miss"),
        ),
        Event::HumanPrompt => (
            "human_prompt".to_string(),
            "🖐 Worker waiting on a human".to_string(),
        ),
        Event::LoginHealth => (
            "login_health".to_string(),
            "🔑 Worker CLI login".to_string(),
        ),
    };

    let mut lines = vec![header];

    let mut ctx_parts = Vec::new();
    if let Some(title) = nonempty(&ctx.title) {
        ctx_parts.push(truncate_chars(title, 70));
    }
    if let Some(n) = ctx.issue {
        match ctx.issue_url.as_deref() {
            Some(url) => ctx_parts.push(format!("issue #{n} {url}")),
            None => ctx_parts.push(format!("issue #{n}")),
        }
    }
    if let Some(pr) = ctx.pr_url.as_deref() {
        match pr_number_from_url(pr) {
            Some(n) => ctx_parts.push(format!("PR #{n} {pr}")),
            None => ctx_parts.push(format!("PR {pr}")),
        }
    }
    if !ctx_parts.is_empty() {
        lines.push(ctx_parts.join(" · "));
    }

    if let Some(why) = render_why(ctx, tests_mod, cap_exhausted) {
        lines.push(format!("Why: {why}"));
    }

    if tests_mod && !ctx.tests_changed.is_empty() {
        let mut shown: Vec<String> = ctx
            .tests_changed
            .iter()
            .take(5)
            .map(|(path, stats)| match stats {
                Some((a, d)) => format!("{path} +{a}/-{d}"),
                None => path.clone(),
            })
            .collect();
        if ctx.tests_changed.len() > 5 {
            shown.push(format!("+{} more", ctx.tests_changed.len() - 5));
        }
        lines.push(format!("Tests changed: {}", shown.join(", ")));
    }

    let meta = render_meta(ctx);
    if !meta.is_empty() {
        lines.push(meta);
    }

    let next = render_next(ctx, tests_mod, cap_exhausted);
    lines.push(format!("Next: {next}"));

    AlertCard {
        task_key: ctx.task_key.clone(),
        state_key,
        chain_key: ctx.chain_key.clone(),
        text: lines.join("\n"),
        is_terminal_failure,
    }
}

fn render_why(ctx: &AlertContext, tests_mod: bool, cap_exhausted: bool) -> Option<String> {
    if tests_mod {
        return Some(
            "Checks pass only with the agent's edits to existing tests (protect_tests).".into(),
        );
    }
    match ctx.event {
        Event::Finished | Event::Start => return None,
        Event::CapReached => {
            return Some(if cap_exhausted {
                "Reached the run time cap with no same-session resumes left.".into()
            } else {
                "Reached the run time cap; continuing the same session.".into()
            });
        }
        Event::Stalled => {
            return Some("Agent stopped producing output (heartbeat timed out).".into());
        }
        Event::Held => {
            let reason = nonempty(&ctx.hold_reason)
                .map(str::to_string)
                .or_else(|| extract_parens_reason(&ctx.raw_body));
            return Some(reason.unwrap_or_else(|| "Waiting on an upstream dependency.".into()));
        }
        Event::NeedsAttention => {
            if cap_exhausted {
                return Some("Reached the run time cap with no same-session resumes left.".into());
            }
            if ctx.raw_body.contains("verify failed") {
                if let Some((cmd, code, err)) = &ctx.failed_check {
                    let exit_part = exit_code_meaning(*code)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("exit {code}"));
                    return Some(match err {
                        Some(e) => format!("`{cmd}` failed ({exit_part}) — {e}"),
                        None => format!("`{cmd}` failed ({exit_part})"),
                    });
                }
                return Some("Verify checks failed after exhausting retries.".into());
            }
            if ctx.raw_body.contains("(review)") {
                return Some("Reviewer requested changes past the max review rounds.".into());
            }
            if let Some(line) =
                first_nonempty_line(&ctx.result_text).or_else(|| first_nonempty_line(&ctx.raw_body))
            {
                return Some(line);
            }
        }
        Event::Failed => {
            if let Some((cmd, code, err)) = &ctx.failed_check {
                let exit_part = exit_code_meaning(*code)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("exit {code}"));
                return Some(match err {
                    Some(e) => format!("`{cmd}` failed ({exit_part}) — {e}"),
                    None => format!("`{cmd}` failed ({exit_part})"),
                });
            }
            let base = first_nonempty_line(&ctx.result_text)
                .or_else(|| extract_parens_reason(&ctx.raw_body));
            let exit_note = ctx.last_exit_code.and_then(exit_code_meaning);
            return match (base, exit_note) {
                (Some(b), Some(ex)) if !b.contains("exit ") => Some(format!("{b} ({ex})")),
                (Some(b), _) => Some(b),
                (None, Some(ex)) => Some(format!("Provider CLI exited ({ex}).")),
                (None, None) => Some("Agent run ended with an error.".into()),
            };
        }
        Event::VerifyRetry => {
            if let Some((cmd, code, err)) = &ctx.failed_check {
                return Some(match err {
                    Some(e) => format!("`{cmd}` exited {code} — {e}"),
                    None => format!("`{cmd}` exited {code}"),
                });
            }
            return Some("Verify check failed; asking the agent to fix it.".into());
        }
        Event::Fallback => {
            return extract_parens_reason(&ctx.raw_body)
                .or_else(|| first_nonempty_line(&ctx.raw_body));
        }
        Event::Retry => {
            return Some(truncate_chars(&ctx.raw_body, 110));
        }
        Event::Cancelled => return Some("Stopped by cancel request.".into()),
        Event::Review
        | Event::Planned
        | Event::QuotaSkip
        | Event::Compare
        | Event::Hook
        | Event::WaitingForInput
        | Event::CacheMiss
        | Event::UpgradeDone
        | Event::UpgradeFailed
        | Event::HumanPrompt
        | Event::LoginHealth => {
            return first_nonempty_line(&ctx.raw_body);
        }
    }
    None
}

fn render_meta(ctx: &AlertContext) -> String {
    let mut parts = Vec::new();
    if !ctx.host.is_empty() {
        parts.push(ctx.host.clone());
    }
    match (
        ctx.provider.as_deref().and_then(nonempty),
        ctx.model.as_deref().and_then(nonempty),
    ) {
        (Some(p), Some(m)) => parts.push(format!("{p}/{m}")),
        (Some(p), None) => parts.push(p.to_string()),
        (None, _) => {}
    }
    if let Some(d) = ctx.duration {
        parts.push(format!("ran {}", crate::duration::format_duration(d)));
    }
    if let Some(n) = ctx.attempt {
        match ctx.max_attempts {
            Some(m) if m > 0 => parts.push(format!("try {n}/{m}")),
            _ if n > 1 || ctx.event == Event::Failed => parts.push(format!("try {n}")),
            _ => {}
        }
    }
    parts.join(" · ")
}

fn render_next(ctx: &AlertContext, tests_mod: bool, cap_exhausted: bool) -> String {
    let key = &ctx.task_key;
    if tests_mod {
        return format!("/approve {key} (keep test edits) · /diff {key} · /cancel {key}");
    }
    match ctx.event {
        Event::NeedsAttention => {
            if ctx.is_git_repo && (ctx.has_git_diff || ctx.has_worktree) {
                format!("/task {key} · /diff {key} · /retry {key} · /cancel {key}")
            } else {
                format!("/task {key} · /retry {key} · /cancel {key}")
            }
        }
        Event::Failed | Event::Held => {
            format!("/retry {key} · /task {key} · /cancel {key}")
        }
        Event::CapReached if cap_exhausted => {
            format!("/retry {key} · /task {key} · /cancel {key}")
        }
        Event::Finished => {
            if ctx.is_git_repo && ctx.pr_url.is_none() && ctx.has_git_diff {
                format!("/task {key} · /pr {key}")
            } else {
                format!("/task {key}")
            }
        }
        Event::Cancelled | Event::Compare | Event::QuotaSkip | Event::Hook | Event::CacheMiss => {
            format!("/task {key}")
        }
        Event::UpgradeDone | Event::UpgradeFailed | Event::HumanPrompt | Event::LoginHealth => {
            "/status".to_string()
        }
        Event::Stalled
        | Event::CapReached
        | Event::VerifyRetry
        | Event::Fallback
        | Event::Retry
        | Event::Start
        | Event::Planned
        | Event::WaitingForInput
        | Event::Review => format!("/task {key} · /cancel {key}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_ctx(event: Event) -> AlertContext {
        AlertContext {
            owner: None,
            task_key: "ops-fix-170".into(),
            chain_key: "ops-fix-170".into(),
            title: "Fix flaky login test".into(),
            issue: Some(170),
            issue_url: Some("https://github.com/acme/app/issues/170".into()),
            pr_url: None,
            event,
            raw_body: String::new(),
            result_text: String::new(),
            hold_reason: String::new(),
            is_git_repo: true,
            has_git_diff: true,
            has_worktree: true,
            host: "m1".into(),
            provider: Some("claude".into()),
            model: Some("opus".into()),
            duration: Some(Duration::from_secs(12 * 60)),
            attempt: Some(1),
            max_attempts: None,
            tests_changed: Vec::new(),
            failed_check: None,
            last_exit_code: None,
        }
    }

    #[test]
    fn a_card_sent_back_to_the_repo_owner_does_not_address_the_reader() {
        let mut ctx = base_ctx(Event::NeedsAttention);
        ctx.raw_body = "NO-OP app-7: no file changes in the worktree".into();
        ctx.owner = Some("app-bot".into());
        ctx.attempt = Some(2);
        ctx.max_attempts = Some(4);
        let card = render_card(&ctx);
        assert_eq!(card.state_key, "needs_attention");
        assert!(
            card.text
                .contains("sent back to app-bot: no changes made (try 2/4)"),
            "{}",
            card.text
        );
        assert!(!card.text.contains('✋'), "{}", card.text);
        assert!(!card.text.contains("your attention"), "{}", card.text);
        // Without an owner the card is as before.
        ctx.owner = None;
        assert!(render_card(&ctx).text.contains("Needs your attention"));
    }

    /// #424: a wall-clock cap park its repo owner has reads the same way.
    #[test]
    fn a_cap_park_sent_back_to_the_repo_owner_has_no_hourglass_alarm() {
        let mut ctx = base_ctx(Event::CapReached);
        ctx.raw_body = crate::scheduler::cap_exhausted_text(
            "ops-fix-170",
            2,
            2,
            "not overflowing; marking needs_attention",
        );
        ctx.owner = Some("app-bot".into());
        let card = render_card(&ctx);
        assert_eq!(card.state_key, "cap_reached:exhausted");
        assert!(
            card.text
                .contains("sent back to app-bot: hit the run time cap"),
            "{}",
            card.text
        );
        ctx.owner = None;
        assert!(render_card(&ctx)
            .text
            .contains("Hit the run time cap (no resumes left)"));
    }

    #[test]
    fn tests_modified_card_lists_files_and_approve_command() {
        let mut ctx = base_ctx(Event::NeedsAttention);
        ctx.raw_body = "needs_attention ops-fix-170 (tests_modified)".into();
        ctx.tests_changed = vec![
            ("tests/login.rs".into(), Some((3, 1))),
            ("tests/util.rs".into(), Some((0, 2))),
        ];
        let card = render_card(&ctx);
        assert_eq!(card.state_key, "needs_attention:tests_modified");
        assert!(card.is_terminal_failure);
        assert!(card
            .text
            .contains("Waiting for your OK: the agent changed existing tests"));
        assert!(card
            .text
            .contains("Fix flaky login test · issue #170 https://github.com/acme/app/issues/170"));
        assert!(card.text.contains("protect_tests"));
        assert!(card
            .text
            .contains("Tests changed: tests/login.rs +3/-1, tests/util.rs +0/-2"));
        assert!(card.text.contains("m1 · claude/opus · ran 12m"));
        assert!(card
            .text
            .contains("Next: /approve ops-fix-170 (keep test edits) · /diff ops-fix-170 · /cancel ops-fix-170"));
        assert!(
            (3..=6).contains(&card.text.lines().count()),
            "{}",
            card.text
        );
    }

    #[test]
    fn failed_card_shows_tries_exit_meaning_and_retry() {
        let mut ctx = base_ctx(Event::Failed);
        ctx.task_key = "acme-42".into();
        ctx.chain_key = "acme-42".into();
        ctx.pr_url = Some("https://github.com/acme/app/pull/88".into());
        ctx.attempt = Some(2);
        ctx.max_attempts = Some(3);
        ctx.last_exit_code = Some(137);
        ctx.failed_check = Some((
            "cargo test".into(),
            137,
            Some("test auth::login ... FAILED".into()),
        ));
        let card = render_card(&ctx);
        assert_eq!(card.state_key, "failed");
        assert!(card.is_terminal_failure);
        assert!(card.text.contains("acme-42: Failed after 2 tries"));
        assert!(card
            .text
            .contains("PR #88 https://github.com/acme/app/pull/88"));
        assert!(card.text.contains("SIGKILL / out of memory"));
        assert!(card.text.contains("try 2/3"));
        assert!(card.text.contains("/retry acme-42"));
        assert!(
            (3..=6).contains(&card.text.lines().count()),
            "{}",
            card.text
        );
    }

    #[test]
    fn cap_reached_never_mentions_stalled() {
        let mut ctx = base_ctx(Event::CapReached);
        ctx.raw_body =
            "cap reached ops-fix-170 provider=claude after 90m, resuming same session (1/2)".into();
        ctx.max_attempts = Some(2);
        let resume = render_card(&ctx);
        assert!(!resume.is_terminal_failure);
        assert_eq!(resume.state_key, "cap_reached:resume");
        assert!(!resume.text.to_ascii_lowercase().contains("stalled"));
        assert!(!resume.text.to_ascii_lowercase().contains("hang"));

        ctx.raw_body =
            "cap reached ops-fix-170, same-session retries exhausted (2/2), marking needs_attention"
                .into();
        ctx.attempt = Some(2);
        let exhausted = render_card(&ctx);
        assert!(exhausted.is_terminal_failure);
        assert_eq!(exhausted.state_key, "cap_reached:exhausted");
        assert!(exhausted.text.contains("/retry ops-fix-170"));
    }

    #[test]
    fn held_stalled_verify_failed_and_finished_cards_render_plain_words() {
        let mut held = base_ctx(Event::Held);
        held.hold_reason = "waiting for acme-10".into();
        let h_card = render_card(&held);
        assert!(h_card.is_terminal_failure);
        assert!(h_card.text.contains("Held"));
        assert!(h_card.text.contains("Why: waiting for acme-10"));
        assert!(h_card.text.contains("/retry ops-fix-170"));

        let stalled = render_card(&base_ctx(Event::Stalled));
        assert!(!stalled.is_terminal_failure);
        assert!(stalled.text.contains("Stalled (no output from agent)"));

        let mut vf = base_ctx(Event::NeedsAttention);
        vf.raw_body = "needs_attention ops-fix-170 (verify failed)".into();
        vf.failed_check = Some(("npm test".into(), 1, Some("AssertionError: 1 != 2".into())));
        let vf_card = render_card(&vf);
        assert!(vf_card.text.contains("checks failed"));
        assert!(vf_card.text.contains("AssertionError: 1 != 2"));

        let mut fin = base_ctx(Event::Finished);
        fin.pr_url = Some("https://github.com/acme/app/pull/99".into());
        let fin_card = render_card(&fin);
        assert!(!fin_card.is_terminal_failure);
        assert!(fin_card.text.contains("Finished"));
        assert!(fin_card
            .text
            .contains("PR #99 https://github.com/acme/app/pull/99"));
        assert!((3..=6).contains(&fin_card.text.lines().count()));
    }
}
