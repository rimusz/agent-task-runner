use crate::app::{ConfigHandle, IntakeState, Shared};
use crate::util::ResultLogExt;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

#[derive(Debug, Deserialize)]
pub(crate) struct Label {
    pub(crate) name: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Issue {
    pub(crate) number: i64,
    pub(crate) title: String,
    pub(crate) body: Option<String>,
    #[serde(default)]
    pub(crate) labels: Vec<Label>,
    /// Head commit of a pull request (`gh pr list`); empty for an issue.
    #[serde(default, rename = "headRefOid")]
    pub(crate) head: String,
    /// Head branch of a pull request (`gh pr list`); empty for an issue (#512).
    #[serde(default, rename = "headRefName")]
    pub(crate) head_branch: String,
    /// True when a pull request comes from a fork (`gh pr list`, #512).
    #[serde(default, rename = "isCrossRepository")]
    pub(crate) is_cross_repository: bool,
    /// Pull request URL (`gh pr list`); empty for an issue (#512).
    #[serde(default)]
    pub(crate) url: String,
    /// True when this item came from `gh pr list` (#512).
    #[serde(skip)]
    pub(crate) is_pr: bool,
}

#[derive(Debug, Deserialize)]
pub struct Comment {
    pub(crate) id: i64,
    pub(crate) body: Option<String>,
    pub(crate) user: Option<User>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct User {
    pub(crate) login: Option<String>,
    #[serde(rename = "type")]
    pub(crate) kind: Option<String>,
}

/// Whether the `[github]` label poller is picking up issues, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Poller {
    /// `on`, `off` (config) or `paused` (`atr pause`).
    pub state: &'static str,
    /// The setting or command that decides it, in plain words.
    pub reason: String,
}

impl Poller {
    pub fn is_on(&self) -> bool {
        self.state == "on"
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({"state": self.state, "reason": self.reason})
    }
}

/// The poller's state for this config and pause flag. `off` wins over
/// `paused`: with GitHub intake off, `atr resume` would start nothing.
pub fn poller_state(cfg: &crate::config::Config, paused: bool) -> Poller {
    let on = cfg.intake_allows(crate::task::SourceKind::Github);
    // An explicit `[[source]]` for GitHub wins over `[github] enabled`.
    let setting = if cfg
        .sources
        .iter()
        .any(|s| s.kind == crate::task::SourceKind::Github)
    {
        format!("[[source]] kind = \"github\" enabled = {on}")
    } else {
        format!("[github] enabled = {on}")
    };
    if !on {
        return Poller {
            state: "off",
            reason: setting,
        };
    }
    if paused {
        return Poller {
            state: "paused",
            reason: "intake is paused (atr resume starts it again)".into(),
        };
    }
    let repos = cfg
        .enabled_watch_repos()
        .into_iter()
        .filter(|r| !r.github.is_empty() && !r.label.is_empty())
        .filter(|r| !crate::shadow::owns_repo(cfg, r))
        .count();
    let watching = match repos {
        0 => "no [[repo]] has a github slug and a label, so nothing is polled".to_string(),
        n => format!(
            "watching {n} repo(s) every {}",
            crate::duration::format_duration(cfg.github_poll_interval.max(MIN_POLL))
        ),
    };
    Poller {
        state: "on",
        reason: format!("{setting}; {watching}"),
    }
}

/// The one log line for a poller that started or stopped. `None` when the
/// state is the one already logged. `prev` is `None` at process start.
pub fn poller_change_line(prev: Option<&Poller>, now: &Poller) -> Option<String> {
    if prev.map(|p| p.state) == Some(now.state) {
        return None;
    }
    let reason = match (prev.map(|p| p.state), now.state) {
        (Some("paused"), "on") => format!("intake resumed; {}", now.reason),
        _ => now.reason.clone(),
    };
    let verb = match (prev, now.state) {
        (_, "on") => "started",
        (None, _) => "not started",
        (Some(_), _) => "stopped",
    };
    Some(format!("github poller {verb}: {reason}"))
}

/// The shortest gap between two polls, whatever `poll_interval` says.
const MIN_POLL: Duration = Duration::from_secs(5);

fn poller_now(config: &ConfigHandle, intake: &IntakeState) -> Poller {
    let cfg = config.read();
    poller_state(&cfg, intake.paused.load(Ordering::Relaxed))
}

/// Log the poller's state when it differs from the one logged last.
/// Returns true when it just turned on.
fn note_poller(config: &ConfigHandle, intake: &IntakeState, seen: &mut Option<Poller>) -> bool {
    let now = poller_now(config, intake);
    let Some(line) = poller_change_line(seen.as_ref(), &now) else {
        return false;
    };
    tracing::info!("{line}");
    let started = seen.is_some() && now.is_on();
    *seen = Some(now);
    started
}

pub async fn poll_loop(shared: Arc<Shared>) {
    let mut seen: Option<Poller> = None;
    loop {
        note_poller(&shared.config, &shared.intake, &mut seen);
        let (enabled, interval) = {
            let cfg = shared.config.read();
            (
                cfg.intake_allows(crate::task::SourceKind::Github),
                cfg.github_poll_interval,
            )
        };
        let (probe, cfg) = {
            let cfg = shared.config.snapshot();
            (enabled || cfg.shadow.enabled, cfg)
        };
        if probe {
            crate::gh_token::maybe_probe(&cfg, &shared.config.path).await;
        }
        if enabled {
            if let Err(e) = poll_once(&shared).await {
                tracing::warn!("github poll failed: {e:#}");
            }
        }
        // Sleep the interval, but look at once when the config was reloaded
        // or intake was paused or resumed: the start/stop line is logged
        // then, and a poller that just turned on polls without waiting.
        let wake = tokio::time::Instant::now() + interval.max(MIN_POLL);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(wake) => break,
                _ = shared.intake.wake.notified() => {
                    if note_poller(&shared.config, &shared.intake, &mut seen) {
                        break;
                    }
                }
            }
        }
    }
}

pub async fn poll_once(shared: &Shared) -> Result<()> {
    if shared.intake.paused.load(Ordering::Relaxed) {
        tracing::debug!("intake paused; skip github poll");
        return Ok(());
    }
    let cfg = shared.config.snapshot();
    if !cfg.intake_allows(crate::task::SourceKind::Github) {
        return Ok(());
    }
    let (owned, targets): (Vec<_>, Vec<_>) = cfg
        .enabled_watch_repos()
        .into_iter()
        .filter(|r| !r.github.is_empty() && !r.label.is_empty())
        .partition(|r| crate::shadow::owns_repo(&cfg, r));
    for r in &owned {
        tracing::info!(
            "github poll: skipping {}, owned by [shadow] (labels {})",
            r.github,
            r.label
        );
    }
    if targets.is_empty() {
        return Ok(());
    }
    let gh = crate::shadow::resolve_github_cli(&cfg.github.cli)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| cfg.github.cli.clone());
    for repo in targets {
        if let Err(e) = poll_repo(shared, &cfg, &gh, &repo).await {
            tracing::warn!(repo = %repo.github, "github poll failed: {e:#}");
        }
    }
    Ok(())
}

async fn poll_repo(
    shared: &Shared,
    cfg: &crate::config::Config,
    gh: &str,
    repo: &crate::config::RepoEntry,
) -> Result<()> {
    let github = repo.github.as_str();
    let repo_path = repo.path.display().to_string();

    // One list per label: gh ANDs repeated --label, and the label set means any.
    // A failed label does not hold back what the others found.
    let mut issues: Vec<Issue> = Vec::new();
    let mut failed = None;
    // On a hub the intake labels of a hub-routed repo are the hub's alone.
    let watched = cfg.poll_labels(repo);
    if watched.len() < repo.labels().len() {
        tracing::debug!(
            repo = %github,
            "github poll: hub intake labels in [[repo]] label are left to the hub"
        );
    }
    for label in &watched {
        match list_issues(&shared.config, cfg, gh, github, label).await {
            Ok(found) => issues = merge_issues(issues, found),
            Err(e) => failed = Some(e),
        }
    }
    for issue in issues {
        let base = cfg.issue_task_key(repo, issue.number);
        let labels: Vec<&str> = issue.labels.iter().map(|l| l.name.as_str()).collect();
        // `atr:<worker>:ios|android` labels give a lane-scoped task per lane;
        // anything else is the single task under the plain key, as before.
        for lane in crate::hub_config::lanes_for_issue(&watched, &labels) {
            let key = crate::hub_config::lane_task_key(&base, lane);
            // A review lane (#356) carries its own label first, so
            // `[labels."atr:review-cli"]` / `[labels."atr:review-agy"]` picks
            // its provider. The pull request's own class labels and
            // `provider:` / `model:` labels are left off: they choose the
            // proof's or the coding's agent, not the reviewer, and a second
            // class label would park the task.
            let lane_label = lane
                .filter(|l| crate::hub_config::is_review_lane(l))
                .map(crate::hub_config::review_lane_task_label);
            let labels: Vec<&str> = match lane_label.as_deref() {
                Some(own) => std::iter::once(own)
                    .chain(labels.iter().copied().filter(|l| {
                        let low = l.trim().to_ascii_lowercase();
                        !cfg.is_class_list_label(l)
                            && !low.starts_with("provider:")
                            && !low.starts_with("model:")
                    }))
                    .collect(),
                None => labels.clone(),
            };
            let output_kind = intake_output_kind(cfg, &labels, lane);
            let pr_target = pr_target_for_issue(github, &issue, output_kind, lane);
            let existing = shared.db.get_task(&key)?;
            let existed = existing.is_some();
            if !existed {
                let mut body = format!(
                    "# {}\n\n{}\n\nSource: GitHub {github}#{}",
                    issue.title,
                    issue.body.clone().unwrap_or_default(),
                    issue.number
                );
                if let Some(l) = lane {
                    body.push_str("\n\n");
                    body.push_str(&crate::hub_config::lane_prompt(l));
                }
                let needs = crate::task::needs_from_labels(&labels);
                let (provider_hint, model) =
                    crate::task::label_overrides(cfg, &key, &labels, &needs);
                if let Err(e) = shared.submit_with_model(
                    &key,
                    &body,
                    "github",
                    Some(&repo_path),
                    Some(issue.number),
                    false,
                    false,
                    crate::app::SubmitOpts {
                        workspace_kind: Some("git".into()),
                        output_kind: Some(output_kind.into()),
                        output_spec: None,
                        source_kind: Some("github".into()),
                        title: Some(issue.title.clone()),
                        allow_empty_repo: false,
                        provider_hint,
                        needs,
                        after: Vec::new(),
                        agent: None,
                        check_only: false,
                        labels: labels.join(","),
                        target_branch: pr_target.clone(),
                        ..Default::default()
                    },
                    model.as_deref(),
                ) {
                    let msg = e.to_string();
                    if msg.contains("loop-flows") {
                        tracing::warn!(issue = issue.number, "{msg}");
                        continue;
                    }
                    return Err(e);
                }
            } else if let Some(existing_task) = existing.as_ref() {
                if let Some((hint, model)) = changed_pin(cfg, &key, existing_task, &labels) {
                    apply_changed_pin(shared, existing_task, &hint, model.as_deref());
                }
            }
            if let (Some(existing_task), Some(t), true) =
                (existing.as_ref(), pr_target.as_ref(), existed)
            {
                // Backfill the PR target only for an unstarted `pr`/`branch`
                // task created before #512: still queued, never run, no
                // worktree and no stored target (never a `reply` task, and
                // never a finished task whose tree gc cleared, #528).
                if matches!(existing_task.output_kind.as_str(), "pr" | "branch")
                    && existing_task.status == "queued"
                    && shared
                        .db
                        .list_runs(Some(&key))
                        .is_ok_and(|runs| runs.is_empty())
                    && existing_task
                        .worktree
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .is_empty()
                    && crate::target_branch::get(&shared.db, &key).is_none()
                {
                    crate::target_branch::set(&shared.db, &key, t).or_log("target_branch.set");
                }
            }
            if lane_label.is_some() {
                rerun_review_on_new_head(shared, &key, issue.number, &issue.head, existed)?;
            }
            if !labels.is_empty() {
                shared
                    .db
                    .set_task_labels(&key, &labels.join(","))
                    .or_log("db.set_task_labels");
            }
            if let Err(e) = ingest_comments(shared, cfg, gh, github, &key, issue.number).await {
                tracing::debug!(task = %key, "comment poll: {e:#}");
            }
        }
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The `provider:` (and `model:`) pin the labels name when it differs from the
/// task's stored pin. Validated against the task's stored needs plus the
/// labels', as at creation; an incapable or unknown pin is dropped.
fn changed_pin(
    cfg: &crate::config::Config,
    key: &str,
    task: &crate::db::Task,
    labels: &[&str],
) -> Option<(String, Option<String>)> {
    let needs = crate::task::task_needs(&task.needs, &labels.join(","));
    match crate::task::label_overrides(cfg, key, labels, &needs) {
        (Some(p), m) if p != task.provider_hint => Some((p, m)),
        _ => None,
    }
}

/// A `provider:` label that now names another provider than the task's pin
/// (the hub re-pinned the issue). Without this a task that already ran (or sat
/// idle) on the old provider is never started again and the hub ends the lane
/// as "not run in this cycle". The pin and its model are stored together, the
/// old provider's failover history and session are dropped, and a task at rest
/// is queued again. A queued or cancelled task only gets the pin (its status
/// stays). A running task is left alone; the next poll applies the pin once it
/// has left `running`.
fn apply_changed_pin(shared: &Shared, task: &crate::db::Task, hint: &str, model: Option<&str>) {
    let key = task.key.as_str();
    let live = || crate::util::lock_or_recover(&shared.run.inflight).contains_key(key);
    if task.status == "running" || live() {
        return;
    }
    let stored = |pinned: Result<bool>| match pinned {
        Ok(done) => done,
        Err(e) => {
            tracing::warn!(task = %key, "provider pin change not stored: {e:#}");
            false
        }
    };
    // The pin and the reset of the old provider's state come first and in one
    // write that refuses a running task; only then is the task queued, so a
    // run the scheduler picks up next already sees the new pin.
    if !stored(shared.db.set_provider_pin(key, hint, model)) {
        return;
    }
    // The status may have changed since the task was read (a hold set by a
    // dependency, a cancel): decide on what it is now.
    let status = match shared.db.get_task(key) {
        Ok(Some(t)) => t.status,
        _ => return,
    };
    match status.as_str() {
        // The task keeps its status (and a held task its dependencies).
        "queued" | "cancelled" | "held" => {
            shared.db.clear_retry(key).or_log("db.clear_retry");
        }
        _ => {
            tracing::info!(task = %key, provider = %hint, "provider pin changed: running the task again");
            // The scheduler's claim is conditional on the pin it picked from,
            // so a run picked before the pin write is refused and picked again.
            if let Err(e) = shared.retry(key) {
                // Running already means the scheduler took the new pin. Any
                // other failure leaves the task unqueued with the pin stored,
                // and the next poll would see no change: put the old pin back
                // so that poll applies the change and queues the task again.
                let running = matches!(
                    shared.db.get_task(key),
                    Ok(Some(ref t)) if t.status == "running"
                );
                if !running {
                    tracing::warn!(task = %key, "provider pin set, task not queued; the next poll tries again: {e:#}");
                    let old_model =
                        (!task.model_override.is_empty()).then_some(task.model_override.as_str());
                    shared
                        .db
                        .set_provider_pin(key, &task.provider_hint, old_model)
                        .or_log("db.set_provider_pin");
                }
            }
        }
    }
}

/// Output for a GitHub intake task (#183).
///
/// A lane-scoped proof task (`atr:<worker>:ios|android`) always replies. A
/// review lane (`atr:<worker>:review-cli|review-agy`, #356) is `text`: the
/// agent posts nothing, and atr posts its verdict as the review comment.
/// Otherwise the first `[labels.<name>] output` on the issue wins; then a
/// proof label (`[hub] proof_labels` / `proof_class_label`) keeps `reply`;
/// then a coding label (`[github] coding_labels`, `[hub] coding_labels`,
/// `[hub] coding_class_label`) gets `[github] coding_output` (default `pr`),
/// so a green coding run commits, pushes, and opens a PR instead of going
/// idle. Everything else replies, as before.
pub(crate) fn intake_output_kind(
    cfg: &crate::config::Config,
    labels: &[&str],
    lane: Option<&str>,
) -> &'static str {
    const REPLY: &str = "reply";
    if lane.is_some_and(crate::hub_config::is_review_lane) {
        return "text";
    }
    if lane.is_some() {
        return REPLY;
    }
    let norm = |raw: &str| {
        crate::task::OutputKind::parse(raw)
            .map(|k| k.as_str())
            .unwrap_or(REPLY)
    };
    if let Some(out) = cfg.label_policy(&labels.join(",")).output {
        return norm(&out);
    }
    let has = |l: &str| {
        let l = l.trim();
        !l.is_empty() && labels.iter().any(|x| x.trim().eq_ignore_ascii_case(l))
    };
    let hub = &cfg.hub;
    if hub.proof_labels.iter().any(|l| has(l)) || has(&hub.proof_class_label) {
        return REPLY;
    }
    let coding = cfg.github.coding_labels.iter().any(|l| has(l))
        || hub.coding_labels.iter().any(|l| has(l))
        || has(&hub.coding_class_label);
    if coding {
        norm(&cfg.github.coding_output)
    } else {
        REPLY
    }
}

/// The output [`intake_output_kind`] gives a GitHub task's stored labels,
/// when that output is not `reply` (#301). `None` for a task that did not
/// come from a GitHub issue, a lane-scoped proof task (`<key>-ios` with an
/// `atr:<worker>:ios` label), and a task whose labels give `reply`.
pub(crate) fn labelled_output(
    cfg: &crate::config::Config,
    task: &crate::db::Task,
) -> Option<&'static str> {
    if task.source_kind != "github" || task.issue.is_none() || task.shadow {
        return None;
    }
    let labels: Vec<&str> = task
        .labels
        .split(',')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if labels.is_empty() {
        return None;
    }
    let lane = crate::hub_config::LANES
        .iter()
        .chain(crate::hub_config::REVIEW_LANES.iter())
        .copied()
        .find(|lane| {
            task.key.ends_with(&format!("-{lane}"))
                && labels
                    .iter()
                    .any(|l| crate::hub_config::lane_of_label(l) == Some(*lane))
        });
    Some(intake_output_kind(cfg, &labels, lane)).filter(|out| *out != "reply")
}

/// GitHub tasks still open (not `done` or `cancelled`) whose labels say
/// coding (`[github] coding_output`, default `pr`) while their stored output
/// is `reply` (#301): tasks created before #299, when a comment follow-up
/// reset the output. Such a task leaves its edits in the worktree. Each item
/// is the task key and the output its labels give, sorted by key.
pub fn coding_tasks_stored_as_reply(
    cfg: &crate::config::Config,
    tasks: &[crate::db::Task],
) -> Vec<(String, &'static str)> {
    let mut found: Vec<(String, &'static str)> = tasks
        .iter()
        .filter(|t| t.output_kind == "reply" && !t.check_only)
        .filter(|t| !matches!(t.status.as_str(), "done" | "cancelled"))
        .filter_map(|t| labelled_output(cfg, t).map(|out| (t.key.clone(), out)))
        .collect();
    // By key: the order of `list_tasks` follows `updated`, which ties.
    found.sort();
    found
}

/// Target branch for a coding task created from a label on an existing PR
/// (#512). A proof or review lane, a plain issue, or a non-pushing output gets
/// `None`. A pull request with `pr` or `branch` output targets the PR's own
/// head branch (with an empty `base`, so atr updates the PR in place and never
/// opens a duplicate one).
fn pr_target_for_issue(
    github: &str,
    issue: &Issue,
    output_kind: &str,
    lane: Option<&str>,
) -> Option<crate::target_branch::Target> {
    if lane.is_some() || !issue.is_pr || !matches!(output_kind, "pr" | "branch") {
        return None;
    }
    let url = if !issue.url.trim().is_empty() {
        issue.url.trim().to_string()
    } else if !github.trim().is_empty() {
        format!("https://github.com/{}/pull/{}", github.trim(), issue.number)
    } else {
        String::new()
    };
    Some(crate::target_branch::Target::for_pr(
        issue.number,
        &issue.head_branch,
        &url,
        issue.is_cross_repository,
    ))
}

/// `gh issue list` and `gh pr list` share these flags. `gh issue list` does
/// not return pull requests (gh 2.103+), so worker polling asks both and merges.
fn gh_labelled_list_args(kind: &str, repo: &str, label: &str) -> Vec<String> {
    // Pull request fields: head commit for review-lane reruns (#356), head
    // branch / fork flag / url for `atr:code` updates in place (#512).
    let fields = if kind == "pr" {
        "number,title,body,labels,headRefOid,headRefName,isCrossRepository,url"
    } else {
        "number,title,body,labels"
    };
    [
        kind, "list", "--repo", repo, "--label", label, "--state", "open", "--limit", "50",
        "--json", fields,
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

/// `meta` key prefix: the pull request head a review lane task was last
/// asked to review.
const REVIEW_HEAD_META: &str = "review_head:";

/// A review lane (#356) reviews one head. While its label is on the pull
/// request (the hub takes it off when the review is done), a new head gets
/// one follow-up that reviews it again; the run resets the tree to that
/// head. A new task, or one from before this note existed, only notes the
/// head it starts at.
fn rerun_review_on_new_head(
    shared: &Shared,
    key: &str,
    number: i64,
    head: &str,
    existed: bool,
) -> Result<()> {
    let head = head.trim();
    if head.is_empty() {
        return Ok(());
    }
    let meta = format!("{REVIEW_HEAD_META}{key}");
    let last = shared.db.meta_get(&meta)?;
    if last.as_deref() == Some(head) {
        return Ok(());
    }
    if existed && last.is_some() {
        let short: String = head.chars().take(12).collect();
        shared.submit(
            key,
            &format!(
                "The pull request has a new head commit {short}. Your tree is reset to it. \
                 Review the pull request again at that commit, from scratch, and end with the \
                 VERDICT line as before."
            ),
            "github",
            None,
            Some(number),
            false,
            false,
        )?;
        tracing::info!(task = %key, head = %short, "review lane: new pull request head, reviewing again");
    }
    shared.db.meta_set(&meta, head)?;
    Ok(())
}

/// Issues first, then PRs. Same number (shared GitHub number space) keeps
/// the first title, fills an empty body, and takes the union of labels.
fn merge_issues(issues: Vec<Issue>, prs: Vec<Issue>) -> Vec<Issue> {
    let mut out = issues;
    for pr in prs {
        if let Some(existing) = out.iter_mut().find(|i| i.number == pr.number) {
            for label in pr.labels {
                if !existing.labels.iter().any(|l| l.name == label.name) {
                    existing.labels.push(label);
                }
            }
            if existing.body.as_deref().unwrap_or("").is_empty()
                && pr.body.as_deref().is_some_and(|b| !b.is_empty())
            {
                existing.body = pr.body;
            }
            if existing.head.is_empty() {
                existing.head = pr.head;
            }
            if existing.head_branch.is_empty() {
                existing.head_branch = pr.head_branch;
            }
            if existing.url.is_empty() {
                existing.url = pr.url;
            }
            existing.is_cross_repository |= pr.is_cross_repository;
            existing.is_pr |= pr.is_pr;
        } else {
            out.push(pr);
        }
    }
    out.sort_by_key(|i| i.number);
    out
}

async fn list_kind(
    config: &ConfigHandle,
    cfg: &crate::config::Config,
    gh: &str,
    github: &str,
    kind: &str,
    label: &str,
) -> Result<Vec<Issue>> {
    let mut cmd = Command::new(gh);
    crate::gh_token::apply(&mut cmd, cfg, Some(&config.path), Some(github));
    cmd.args(gh_labelled_list_args(kind, github, label));
    let out = crate::util::output_retry_busy_timeout(&mut cmd, std::time::Duration::from_secs(60))
        .await?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    crate::gh_token::observe_gh(
        cfg,
        Some(&config.path),
        Some(github),
        out.status.success(),
        &stderr,
        &format!("{kind} list {github}"),
    );
    if !out.status.success() {
        anyhow::bail!(
            "gh {kind} list failed: {}",
            crate::github_auth::redact_secrets(stderr.trim())
        );
    }
    let mut items: Vec<Issue> =
        serde_json::from_slice(&out.stdout).with_context(|| format!("parse gh {kind} list"))?;
    if kind == "pr" {
        for item in &mut items {
            item.is_pr = true;
        }
    }
    Ok(items)
}

async fn list_issues(
    config: &ConfigHandle,
    cfg: &crate::config::Config,
    gh: &str,
    github: &str,
    label: &str,
) -> Result<Vec<Issue>> {
    let issues = list_kind(config, cfg, gh, github, "issue", label).await?;
    let prs = list_kind(config, cfg, gh, github, "pr", label).await?;
    Ok(merge_issues(issues, prs))
}

pub fn parse_slurped_comments(bytes: &[u8]) -> Result<Vec<Comment>> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Vec::new());
    }
    if let Ok(pages) = serde_json::from_slice::<Vec<Vec<Comment>>>(bytes) {
        return Ok(pages.into_iter().flatten().collect());
    }
    Ok(serde_json::from_slice::<Vec<Comment>>(bytes)?)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn ingest_parsed_comments(
    shared: &Shared,
    key: &str,
    number: i64,
    comments: Vec<Comment>,
    source: &str,
    repo_path: Option<&str>,
    is_shadow: bool,
    skip_atr_hub: bool,
) -> Result<()> {
    let cursor = shared
        .db
        .comment_cursor(key)?
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let mut max_id = cursor;
    for c in comments {
        if c.id <= cursor {
            continue;
        }
        max_id = max_id.max(c.id);
        if c.user
            .as_ref()
            .and_then(|u| u.kind.as_deref())
            .is_some_and(|t| t.eq_ignore_ascii_case("bot"))
        {
            continue;
        }
        let login = c
            .user
            .as_ref()
            .and_then(|u| u.login.clone())
            .unwrap_or_else(|| "unknown".into());
        let body = c.body.unwrap_or_default();
        if body.trim().is_empty() {
            continue;
        }
        // The hub's audit line and atr's own review/code verdict comments
        // (#356, #512) are for people, not a follow-up for the agent.
        if skip_atr_hub
            && (body.trim_start().starts_with("atr-hub:")
                || body
                    .trim_start()
                    .starts_with(crate::review_lane::COMMENT_PREFIX)
                || body
                    .trim_start()
                    .starts_with(crate::output::CODE_COMMENT_PREFIX))
        {
            continue;
        }
        let text = format!("GitHub comment by {login}:\n{body}");
        shared.submit(
            key,
            &text,
            source,
            repo_path,
            Some(number),
            is_shadow,
            false,
        )?;
    }
    if max_id > cursor {
        shared.db.set_comment_cursor(key, &max_id.to_string())?;
    }
    Ok(())
}

async fn ingest_comments(
    shared: &Shared,
    cfg: &crate::config::Config,
    gh: &str,
    repo: &str,
    key: &str,
    number: i64,
) -> Result<()> {
    let path = format!("repos/{repo}/issues/{number}/comments");
    let mut cmd = Command::new(gh);
    crate::gh_token::apply(&mut cmd, cfg, Some(&shared.config.path), Some(repo));
    cmd.args(["api", &path, "--paginate", "--slurp"]);
    let out = crate::util::output_retry_busy_timeout(&mut cmd, std::time::Duration::from_secs(60))
        .await?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    crate::gh_token::observe_gh(
        cfg,
        Some(&shared.config.path),
        Some(repo),
        out.status.success(),
        &stderr,
        "gh api comments",
    );
    if !out.status.success() {
        tracing::warn!(
            repo,
            number,
            "gh api comments failed: {}",
            crate::github_auth::redact_secrets(stderr.trim())
        );
        return Ok(());
    }
    let comments = parse_slurped_comments(&out.stdout)?;
    ingest_parsed_comments(
        shared,
        key,
        number,
        comments,
        "github-comment",
        None,
        false,
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;
    use crate::db::Db;
    use std::sync::Arc;

    fn shared(dir: &std::path::Path, extra: &str) -> Arc<Shared> {
        let src =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-gh.sh");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(dir.join("fake")).unwrap();
        let gh = bin.join("gh");
        crate::test_exec::copy_exec(&src, &gh);
        let cfg_path = dir.join("config.toml");
        let prompt = dir.join("p.md");
        std::fs::write(&prompt, "p\n").unwrap();
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}/repo"
system_prompt_file = "{prompt}"
display_timezone = "UTC"
[github]
enabled = true
cli = "{gh}"
repo = "owner/acme"
label = "for:atr"
poll_interval = "60s"
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
                db = dir.join("s.db").display(),
                root = dir.display(),
                prompt = prompt.display(),
                gh = gh.display(),
            ),
        )
        .unwrap();
        let cfg = load_config(&cfg_path).unwrap();
        Shared::from_config(cfg_path, cfg).unwrap()
    }

    #[tokio::test]
    async fn label_poll_creates_task_and_comment_follow_up() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-issues.json"),
            r#"[{"number":12,"title":"Fix login","body":"do the work","labels":[{"name":"for:atr"},{"name":"needs:browser"}]}]"#,
        )
        .unwrap();
        std::fs::write(
            fake.join("gh-comments.json"),
            r#"[{"id":99,"body":"also tests","user":{"login":"alice","type":"User"}}]"#,
        )
        .unwrap();
        let s = shared(dir.path(), "");
        poll_once(&s).await.unwrap();
        let t = s.db.get_task("task-12").unwrap().expect("labelled issue");
        assert_eq!(t.issue, Some(12));
        assert_eq!(t.source_kind, "github");
        assert_eq!(t.workspace_kind, "git");
        assert_eq!(t.output_kind, "reply");
        assert_eq!(t.needs, "browser");
        let msgs = s.db.pending_messages("task-12").unwrap();
        assert!(msgs.iter().any(|m| m.source == "github"));
        assert!(
            msgs.iter().any(|m| m.source == "github-comment"),
            "{msgs:?}"
        );
    }

    /// The done row of `key` in the `atr status` text.
    fn done_row(s: &Shared, key: &str) -> String {
        let text = crate::app::format_status_table(s, None);
        text.lines()
            .skip_while(|l| !l.starts_with("done ("))
            .find(|l| l.split_whitespace().next() == Some(key))
            .unwrap_or_else(|| panic!("no done row for {key} in\n{text}"))
            .to_string()
    }

    /// The task's row in `/status` `tasks[]`.
    fn status_task(s: &Shared, key: &str) -> serde_json::Value {
        s.status_json()["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == key)
            .cloned()
            .unwrap_or_else(|| panic!("no {key} in /status"))
    }

    // #246: the worker label stays on the issue after the task finished, so
    // every poll lists it again. The poll rewrote the task's `updated` each
    // time, and `atr status` showed that as when the task finished: every
    // finished task read as finished in the current minute.
    #[tokio::test]
    async fn a_finished_task_keeps_its_times_across_polls() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        let issue = |labels: &str| {
            std::fs::write(
                fake.join("gh-issues.json"),
                format!(
                    r#"[{{"number":12,"title":"Fix login","body":"do the work","labels":[{labels}]}}]"#
                ),
            )
            .unwrap();
        };
        issue(r#"{"name":"for:atr"}"#);
        let s = shared(dir.path(), "");
        poll_once(&s).await.unwrap();
        // The run: claimed, then parked after a good turn.
        assert!(s.db.claim_task("task-12").unwrap());
        assert_eq!(s.db.get_task("task-12").unwrap().unwrap().finished_at, "");
        s.db.set_status("task-12", "waiting").unwrap();
        // It finished yesterday at 10:00.
        let then = "2026-12-03T10:00:00.000Z";
        s.db.set_timestamps("task-12", then, then).unwrap();
        let before = s.db.get_task("task-12").unwrap().unwrap();
        assert_eq!(
            (before.updated.as_str(), before.finished_at.as_str()),
            (then, then)
        );
        let row = done_row(&s, "task-12");
        assert!(row.ends_with("2026-12-03 10:00 UTC"), "{row}");

        for _ in 0..3 {
            poll_once(&s).await.unwrap();
        }
        let after = s.db.get_task("task-12").unwrap().unwrap();
        assert_eq!(after.updated, then, "a poll with nothing new wrote the row");
        assert_eq!(after.finished_at, then);
        assert_eq!(after.status, "waiting");
        assert_eq!(done_row(&s, "task-12"), row);
        let st = status_task(&s, "task-12");
        assert_eq!(
            (st["updated"].as_str(), st["finished_at"].as_str()),
            (Some(then), Some(then))
        );

        // A label added on the issue is a change: the row is written, but
        // the task did not finish again.
        issue(r#"{"name":"for:atr"},{"name":"priority:high"}"#);
        poll_once(&s).await.unwrap();
        let relabelled = s.db.get_task("task-12").unwrap().unwrap();
        assert_eq!(relabelled.labels, "for:atr,priority:high");
        assert_ne!(relabelled.updated, then);
        assert_eq!(relabelled.finished_at, then);
        assert_eq!(done_row(&s, "task-12"), row);
        let moved = relabelled.updated.clone();
        poll_once(&s).await.unwrap();
        assert_eq!(s.db.get_task("task-12").unwrap().unwrap().updated, moved);

        // A comment is new work: queued again, no finish time until it ends.
        std::fs::write(
            fake.join("gh-comments.json"),
            r#"[{"id":99,"body":"also tests","user":{"login":"alice","type":"User"}}]"#,
        )
        .unwrap();
        poll_once(&s).await.unwrap();
        let again = s.db.get_task("task-12").unwrap().unwrap();
        assert_eq!(
            (again.status.as_str(), again.finished_at.as_str()),
            ("queued", "")
        );
        assert!(status_task(&s, "task-12")["finished_at"].is_null());
        assert!(s.db.claim_task("task-12").unwrap());
        s.db.set_status("task-12", "waiting").unwrap();
        let second = s.db.get_task("task-12").unwrap().unwrap().finished_at;
        assert!(second.as_str() > then, "{second}");
        for _ in 0..2 {
            poll_once(&s).await.unwrap();
        }
        assert_eq!(
            s.db.get_task("task-12").unwrap().unwrap().finished_at,
            second
        );
    }

    const LANE_EXTRA: &str = r#"
[[repo]]
name = "acme"
path = "/tmp/acme-lane-test"
github = "owner/acme"
label = "atr:m1,atr:m1:ios,atr:m1:android"
"#;

    fn lane_issue(dir: &std::path::Path, labels: &str) {
        let fake = dir.join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-issues.json"),
            format!(r#"[{{"number":5,"title":"Proof","body":"run it","labels":[{labels}]}}]"#),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn plain_worker_label_keeps_todays_task_key_and_prompt() {
        let dir = tempfile::tempdir().unwrap();
        lane_issue(dir.path(), r#"{"name":"atr:m1"}"#);
        let s = shared(dir.path(), LANE_EXTRA);
        poll_once(&s).await.unwrap();
        let t = s.db.get_task("acme-5").unwrap().expect("plain key");
        assert!(s.db.get_task("acme-5-ios").unwrap().is_none());
        let msgs = s.db.pending_messages("acme-5").unwrap();
        assert!(msgs.iter().all(|m| !m.body.contains("Lane:")), "{msgs:?}");
        assert_eq!(t.issue, Some(5));
    }

    #[tokio::test]
    async fn lane_label_makes_a_lane_scoped_task_with_a_lane_prompt() {
        let dir = tempfile::tempdir().unwrap();
        lane_issue(dir.path(), r#"{"name":"atr:m1:android"}"#);
        let s = shared(dir.path(), LANE_EXTRA);
        poll_once(&s).await.unwrap();
        assert!(s.db.get_task("acme-5").unwrap().is_none());
        assert!(s.db.get_task("acme-5-ios").unwrap().is_none());
        let t = s.db.get_task("acme-5-android").unwrap().expect("lane key");
        assert_eq!(t.issue, Some(5));
        let msgs = s.db.pending_messages("acme-5-android").unwrap();
        let body = &msgs[0].body;
        assert!(body.contains("only the android proof lane"), "{body}");
        assert!(body.contains("Source: GitHub owner/acme#5"), "{body}");
    }

    #[tokio::test]
    async fn a_class_label_on_the_issue_is_kept_on_both_lane_tasks() {
        let dir = tempfile::tempdir().unwrap();
        lane_issue(
            dir.path(),
            r#"{"name":"atr:m1:ios"},{"name":"atr:m1:android"},{"name":"atr:test"}"#,
        );
        let s = shared(dir.path(), LANE_EXTRA);
        poll_once(&s).await.unwrap();
        for key in ["acme-5-ios", "acme-5-android"] {
            let t = s.db.get_task(key).unwrap().expect(key);
            let labels: Vec<&str> = t.labels.split(',').map(str::trim).collect();
            assert!(
                labels.contains(&"atr:test"),
                "{key} labels {labels:?} should keep the class label"
            );
            assert!(labels.iter().any(|l| l.starts_with("atr:m1:")));
        }
    }

    #[tokio::test]
    async fn both_lane_labels_give_two_tasks_for_one_issue_on_one_worker() {
        let dir = tempfile::tempdir().unwrap();
        lane_issue(
            dir.path(),
            r#"{"name":"atr:m1:ios"},{"name":"atr:m1:android"}"#,
        );
        let s = shared(dir.path(), LANE_EXTRA);
        poll_once(&s).await.unwrap();
        assert!(s.db.get_task("acme-5-ios").unwrap().is_some());
        assert!(s.db.get_task("acme-5-android").unwrap().is_some());
        // A second poll adds nothing.
        poll_once(&s).await.unwrap();
        let n = s.db.list_tasks().unwrap().len();
        assert_eq!(n, 2);
    }

    #[tokio::test]
    async fn review_lane_labels_make_read_only_text_tasks_with_their_own_label() {
        let dir = tempfile::tempdir().unwrap();
        lane_issue(
            dir.path(),
            r#"{"name":"atr:m1:review-cli"},{"name":"atr:m1:review-agy"},{"name":"atr:test"},{"name":"provider:claude"},{"name":"bug"}"#,
        );
        let extra = LANE_EXTRA.replace(
            "atr:m1:android\"",
            "atr:m1:android,atr:m1:review-cli,atr:m1:review-agy\"",
        ) + "[labels.\"atr:test\"]\nproviders = [\"claude\"]\n[labels.\"atr:review-cli\"]\nproviders = [\"claude\"]\n";
        let s = shared(dir.path(), &extra);
        poll_once(&s).await.unwrap();
        assert!(s.db.get_task("acme-5").unwrap().is_none());
        for (key, own) in [
            ("acme-5-review-cli", "atr:review-cli"),
            ("acme-5-review-agy", "atr:review-agy"),
        ] {
            let t = s.db.get_task(key).unwrap().expect(key);
            assert_eq!(t.output_kind, "text", "{key}");
            let labels: Vec<&str> = t.labels.split(',').map(str::trim).collect();
            assert_eq!(labels[0], own, "{key} {labels:?}: lane label first");
            assert!(labels.contains(&"bug"), "{labels:?}");
            // The proof's class label and a provider pin are not the reviewer's.
            assert!(!labels.contains(&"atr:test"), "{labels:?}");
            assert!(!labels.contains(&"provider:claude"), "{labels:?}");
            let cfg = s.config.snapshot();
            assert!(cfg.class_labels_of(&t.labels).len() <= 1, "{labels:?}");
            assert!(crate::slots::is_review_lane(&t), "{key}");
            assert!(!crate::slots::is_proof_lane(&cfg, &t), "{key}");
            assert_eq!(
                crate::slots::classify(&cfg, &t),
                crate::slots::TaskSlot::Research
            );
            let msgs = s.db.pending_messages(key).unwrap();
            assert!(msgs[0].body.contains("VERDICT: PASS"), "{}", msgs[0].body);
            assert!(msgs[0].body.contains("read-only"), "{}", msgs[0].body);
        }
        // A second poll keeps the lane label on the task.
        poll_once(&s).await.unwrap();
        let t = s.db.get_task("acme-5-review-agy").unwrap().unwrap();
        assert!(t.labels.starts_with("atr:review-agy"), "{}", t.labels);
    }

    #[tokio::test]
    async fn a_review_lane_reviews_a_new_pull_request_head_once() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        let pr = |head: &str| {
            std::fs::write(
                fake.join("gh-prs.json"),
                format!(
                    r#"[{{"number":7,"title":"Fix","body":"b","headRefOid":"{head}","labels":[{{"name":"atr:m1:review-cli"}}]}}]"#
                ),
            )
            .unwrap();
        };
        pr("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let extra = LANE_EXTRA.replace("atr:m1:android\"", "atr:m1:android,atr:m1:review-cli\"");
        let s = shared_with_pr_gh(dir.path(), &extra);
        let key = "acme-7-review-cli";
        let reruns = |s: &Shared| {
            s.db.pending_messages(key)
                .unwrap()
                .iter()
                .filter(|m| m.body.contains("new head commit"))
                .count()
        };
        poll_once(&s).await.unwrap();
        assert!(s.db.get_task(key).unwrap().is_some());
        poll_once(&s).await.unwrap();
        assert_eq!(reruns(&s), 0, "same head: no rerun");
        pr("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        poll_once(&s).await.unwrap();
        poll_once(&s).await.unwrap();
        assert_eq!(reruns(&s), 1, "one rerun per new head");
        let msgs = s.db.pending_messages(key).unwrap();
        assert!(
            msgs.iter().any(|m| m.body.contains("bbbbbbbbbbbb")),
            "{msgs:?}"
        );
    }

    #[tokio::test]
    async fn hub_audit_comments_are_not_ingested_as_follow_ups() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-issues.json"),
            r#"[{"number":12,"title":"Fix","body":"b","labels":[{"name":"for:atr"}]}]"#,
        )
        .unwrap();
        std::fs::write(
            fake.join("gh-comments.json"),
            r#"[{"id":98,"body":"atr-hub: assigned ios -> mhost","user":{"login":"rimusz","type":"User"}},
                {"id":97,"body":"atr review (cli) abc: PASS\n\nNo findings.","user":{"login":"rimusz","type":"User"}},
                {"id":99,"body":"real follow-up","user":{"login":"alice","type":"User"}}]"#,
        )
        .unwrap();
        let s = shared(dir.path(), "");
        poll_once(&s).await.unwrap();
        let msgs = s.db.pending_messages("task-12").unwrap();
        assert!(msgs.iter().any(|m| m.body.contains("real follow-up")));
        assert!(
            !msgs.iter().any(|m| m.body.contains("atr-hub:")),
            "{msgs:?}"
        );
        assert!(
            !msgs.iter().any(|m| m.body.contains("atr review (")),
            "a review verdict is not a follow-up: {msgs:?}"
        );
    }

    #[tokio::test]
    async fn disabled_github_source_skips_poll() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-issues.json"),
            r#"[{"number":12,"title":"Fix login","body":"do the work","labels":[{"name":"for:atr"}]}]"#,
        )
        .unwrap();
        let s = shared(
            dir.path(),
            r#"
[[source]]
kind = "github"
enabled = false
"#,
        );
        poll_once(&s).await.unwrap();
        assert!(s.db.get_task("task-12").unwrap().is_none());
    }

    const CODEX: &str = r#"
[[provider]]
name = "codex"
kind = "codex"
cli = "/bin/true"
"#;

    async fn poll_labels(dir: &std::path::Path, labels: &str, extra: &str) -> crate::db::Task {
        let fake = dir.join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-issues.json"),
            format!(
                r#"[{{"number":12,"title":"Fix login","body":"do the work","labels":[{labels}]}}]"#
            ),
        )
        .unwrap();
        let s = shared(dir, extra);
        poll_once(&s).await.unwrap();
        s.db.get_task("task-12").unwrap().expect("labelled issue")
    }

    #[tokio::test]
    async fn labels_set_provider_and_model_override() {
        let dir = tempfile::tempdir().unwrap();
        let t = poll_labels(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:codex"},{"name":"model:gpt-5.6-sol"}"#,
            CODEX,
        )
        .await;
        assert_eq!(t.provider_hint, "codex");
        assert_eq!(t.model_override, "gpt-5.6-sol");
    }

    #[tokio::test]
    async fn unknown_provider_label_is_ignored_without_failing_the_poll() {
        let dir = tempfile::tempdir().unwrap();
        let t = poll_labels(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:nope"},{"name":"model:gpt-5.6-sol"}"#,
            CODEX,
        )
        .await;
        assert_eq!(t.status, "queued");
        assert_eq!(t.provider_hint, "");
        assert_eq!(t.model_override, "");
    }

    #[tokio::test]
    async fn incapable_provider_label_is_dropped_and_needs_kept() {
        let dir = tempfile::tempdir().unwrap();
        let t = poll_labels(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"needs:browser"},{"name":"provider:codex"},{"name":"model:gpt-5.6-sol"}"#,
            CODEX,
        )
        .await;
        assert_eq!(t.needs, "browser");
        assert_eq!(t.provider_hint, "");
        assert_eq!(t.model_override, "");
    }

    async fn repoll(dir: &std::path::Path, labels: &str, s: &Shared) {
        std::fs::write(
            dir.join("fake/gh-issues.json"),
            format!(
                r#"[{{"number":12,"title":"Fix login","body":"do the work","labels":[{labels}]}}]"#
            ),
        )
        .unwrap();
        poll_once(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_changed_provider_pin_runs_an_idle_task_again() {
        let dir = tempfile::tempdir().unwrap();
        let extra = CODEX;
        let t = poll_labels(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:codex"}"#,
            extra,
        )
        .await;
        assert_eq!(t.provider_hint, "codex");
        // Reopen the same state: the task ran on codex and now rests.
        let s = shared(dir.path(), extra);
        s.db.set_status("task-12", "waiting").unwrap();
        s.db.set_provider_session("task-12", Some("codex"), Some("sid"))
            .unwrap();
        repoll(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:claude"}"#,
            &s,
        )
        .await;
        let t = s.db.get_task("task-12").unwrap().unwrap();
        assert_eq!(t.provider_hint, "claude");
        assert_eq!(t.status, "queued", "the new pin must run again");
        // The same pin on the next poll does not queue it again.
        s.db.set_status("task-12", "waiting").unwrap();
        repoll(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:claude"}"#,
            &s,
        )
        .await;
        assert_eq!(s.db.get_task("task-12").unwrap().unwrap().status, "waiting");
    }

    #[tokio::test]
    async fn a_changed_pin_on_a_queued_task_drops_the_old_failover_state() {
        let dir = tempfile::tempdir().unwrap();
        let t = poll_labels(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:codex"}"#,
            CODEX,
        )
        .await;
        assert_eq!(t.status, "queued");
        let s = shared(dir.path(), CODEX);
        s.db.set_provider_session("task-12", Some("codex"), Some("sid"))
            .unwrap();
        s.db.set_tried("task-12", Some("claude")).unwrap();
        s.db.set_stall_retries("task-12", 2).unwrap();
        repoll(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:claude"},{"name":"model:claude-opus-5-5"}"#,
            &s,
        )
        .await;
        let t = s.db.get_task("task-12").unwrap().unwrap();
        assert_eq!(t.status, "queued", "a queued task stays queued");
        assert_eq!(t.provider_hint, "claude");
        assert_eq!(t.model_override, "claude-opus-5-5");
        assert_eq!(t.provider, None, "the old provider's pointer is dropped");
        assert!(t.tried.as_deref().unwrap_or("").is_empty());
        assert_eq!(t.stall_retries, 0);
    }

    #[tokio::test]
    async fn a_changed_pin_waits_for_a_running_task() {
        let dir = tempfile::tempdir().unwrap();
        poll_labels(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:codex"}"#,
            CODEX,
        )
        .await;
        let s = shared(dir.path(), CODEX);
        s.db.set_status("task-12", "running").unwrap();
        repoll(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:claude"}"#,
            &s,
        )
        .await;
        let t = s.db.get_task("task-12").unwrap().unwrap();
        assert_eq!(t.provider_hint, "codex");
        s.db.set_status("task-12", "waiting").unwrap();
        repoll(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:claude"}"#,
            &s,
        )
        .await;
        let t = s.db.get_task("task-12").unwrap().unwrap();
        assert_eq!(
            (t.provider_hint.as_str(), t.status.as_str()),
            ("claude", "queued")
        );
    }

    #[tokio::test]
    async fn a_changed_pin_on_a_held_task_keeps_its_status_and_drops_the_old_runner() {
        let dir = tempfile::tempdir().unwrap();
        poll_labels(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:codex"}"#,
            CODEX,
        )
        .await;
        let s = shared(dir.path(), CODEX);
        s.db.set_status("task-12", "held").unwrap();
        s.db.set_task_deps("task-12", "other").unwrap();
        s.db.set_provider_session("task-12", Some("codex"), Some("sid"))
            .unwrap();
        repoll(
            dir.path(),
            r#"{"name":"for:atr"},{"name":"provider:claude"}"#,
            &s,
        )
        .await;
        let t = s.db.get_task("task-12").unwrap().unwrap();
        assert_eq!(
            (t.provider_hint.as_str(), t.status.as_str()),
            ("claude", "held")
        );
        assert_eq!(t.provider, None);
        assert_eq!(t.deps, "other");
    }

    fn label_answer(dir: &std::path::Path, label: &str, issue: &str) {
        let by = dir.join("fake/gh-issues-by-label");
        std::fs::create_dir_all(&by).unwrap();
        std::fs::write(by.join(format!("{label}.json")), issue).unwrap();
    }

    fn issue_json(number: i64, labels: &[&str]) -> String {
        let names: Vec<String> = labels
            .iter()
            .map(|l| format!(r#"{{"name":"{l}"}}"#))
            .collect();
        format!(
            r#"[{{"number":{number},"title":"Fix login","body":"x","labels":[{}]}}]"#,
            names.join(",")
        )
    }

    fn repo_block(name: &str, github: &str, label: &str) -> String {
        format!(
            "[[repo]]\nname = \"{name}\"\npath = \"/tmp/{name}\"\ngithub = \"{github}\"\nlabel = \"{label}\"\n"
        )
    }

    fn task_keys(db: &Db) -> Vec<String> {
        db.list_tasks()
            .unwrap()
            .into_iter()
            .map(|t| t.key)
            .collect()
    }

    fn gh_log(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("fake/gh-invocations.log")).unwrap_or_default()
    }

    #[tokio::test]
    async fn issue_with_both_labels_becomes_one_task() {
        let dir = tempfile::tempdir().unwrap();
        let both = issue_json(12, &["for:atr", "for:agnt"]);
        label_answer(dir.path(), "for:atr", &both);
        label_answer(dir.path(), "for:agnt", &both);
        let s = shared(
            dir.path(),
            &repo_block("demo", "owner/demo", "for:atr, for:agnt"),
        );
        poll_once(&s).await.unwrap();
        assert_eq!(task_keys(&s.db), vec!["demo-12"]);
        let msgs = s.db.pending_messages("demo-12").unwrap();
        assert_eq!(msgs.iter().filter(|m| m.source == "github").count(), 1);
        // One list per label: gh would AND them on one call.
        let log = gh_log(dir.path());
        assert!(log.contains("--label for:atr --state"), "{log}");
        assert!(log.contains("--label for:agnt --state"), "{log}");
        assert!(!log.contains("for:atr,for:agnt"), "{log}");
    }

    #[tokio::test]
    async fn issue_with_only_the_second_label_is_picked_up() {
        let dir = tempfile::tempdir().unwrap();
        label_answer(dir.path(), "for:agnt", &issue_json(7, &["for:agnt"]));
        let s = shared(
            dir.path(),
            &repo_block("demo", "owner/demo", "for:atr,for:agnt"),
        );
        poll_once(&s).await.unwrap();
        assert_eq!(task_keys(&s.db), vec!["demo-7"]);
    }

    #[tokio::test]
    async fn single_label_ignores_an_issue_with_another_label() {
        let dir = tempfile::tempdir().unwrap();
        label_answer(dir.path(), "for:agnt", &issue_json(7, &["for:agnt"]));
        let s = shared(dir.path(), &repo_block("demo", "owner/demo", "for:atr"));
        poll_once(&s).await.unwrap();
        assert!(task_keys(&s.db).is_empty());
        let log = gh_log(dir.path());
        assert_eq!(log.matches("issue list").count(), 1, "{log}");
    }

    #[tokio::test]
    async fn shorthand_github_label_list_polls_each_label() {
        let dir = tempfile::tempdir().unwrap();
        label_answer(dir.path(), "for:agnt", &issue_json(7, &["for:agnt"]));
        let s = shared(dir.path(), "");
        s.config.write().github.label = "for:atr, for:agnt".into();
        poll_once(&s).await.unwrap();
        assert_eq!(task_keys(&s.db), vec!["task-7"]);
    }

    #[tokio::test]
    async fn failed_label_keeps_what_the_others_found_and_reports_the_error() {
        let dir = tempfile::tempdir().unwrap();
        label_answer(dir.path(), "for:agnt", &issue_json(7, &["for:agnt"]));
        std::fs::write(dir.path().join("fake/gh-issues-by-label/for:atr.fail"), "").unwrap();
        let s = shared(
            dir.path(),
            &repo_block("demo", "owner/demo", "for:atr,for:agnt"),
        );
        let cfg = s.config.snapshot();
        let gh = cfg.github.cli.clone();
        let repo = cfg.enabled_watch_repos().remove(0);
        let err = poll_repo(&s, &cfg, &gh, &repo).await.unwrap_err();
        assert!(err.to_string().contains("gh issue list failed"), "{err}");
        assert_eq!(task_keys(&s.db), vec!["demo-7"]);
    }

    fn shadow_block(enabled: bool, repo: &str) -> String {
        format!("[shadow]\nenabled = {enabled}\nrepo = \"{repo}\"\n")
    }

    fn write_issue(dir: &std::path::Path, number: i64) {
        let fake = dir.join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-issues.json"),
            issue_json(number, &["for:atr"]),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn poller_skips_the_repo_shadow_owns_and_not_the_others() {
        let dir = tempfile::tempdir().unwrap();
        write_issue(dir.path(), 12);
        let extra = format!(
            "{}{}{}",
            shadow_block(true, "owner/demo"),
            repo_block("demo", "OWNER/Demo", "for:atr"),
            repo_block("other", "owner/other", "for:atr"),
        );
        let s = shared(dir.path(), &extra);
        poll_once(&s).await.unwrap();
        assert_eq!(task_keys(&s.db), vec!["other-12"]);
        let log = gh_log(dir.path());
        assert!(!log.to_ascii_lowercase().contains("owner/demo"), "{log}");
    }

    #[tokio::test]
    async fn poller_polls_the_repo_when_shadow_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        write_issue(dir.path(), 12);
        let extra = format!(
            "{}{}",
            shadow_block(false, "owner/demo"),
            repo_block("demo", "owner/demo", "for:atr"),
        );
        let s = shared(dir.path(), &extra);
        poll_once(&s).await.unwrap();
        assert_eq!(task_keys(&s.db), vec!["demo-12"]);
    }

    #[tokio::test]
    async fn poller_with_only_the_shadow_repo_creates_no_task() {
        let dir = tempfile::tempdir().unwrap();
        write_issue(dir.path(), 12);
        let extra = format!(
            "{}{}",
            shadow_block(true, "owner/demo"),
            repo_block("demo", "owner/demo", "for:atr"),
        );
        let s = shared(dir.path(), &extra);
        poll_once(&s).await.unwrap();
        assert!(task_keys(&s.db).is_empty());
    }

    #[tokio::test]
    async fn poller_keeps_the_shorthand_repo_when_shadow_is_on() {
        let dir = tempfile::tempdir().unwrap();
        write_issue(dir.path(), 12);
        let s = shared(dir.path(), &shadow_block(true, "owner/acme"));
        poll_once(&s).await.unwrap();
        assert_eq!(task_keys(&s.db), vec!["task-12"]);
    }

    #[test]
    fn parse_slurped_comments_flattens_pages_and_single_array() {
        let multi = br#"[{"id":1,"body":"a"},{"id":2,"body":"b"}]"#;
        let single = parse_slurped_comments(multi).unwrap();
        assert_eq!(single.len(), 2);

        let slurped = br#"[[{"id":1,"body":"a"}],[{"id":2,"body":"b"},{"id":3,"body":"c"}]]"#;
        let flat = parse_slurped_comments(slurped).unwrap();
        assert_eq!(flat.len(), 3);
        assert_eq!(flat[2].id, 3);
    }

    fn issue(dir: &std::path::Path, number: i64, labels: &str) {
        let fake = dir.join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-issues.json"),
            format!(r#"[{{"number":{number},"title":"T","body":"b","labels":[{labels}]}}]"#),
        )
        .unwrap();
    }

    const CODE_EXTRA: &str = r#"
[[repo]]
name = "acme"
path = "/tmp/acme-output-test"
github = "owner/acme"
label = "atr:go,atr:code,atr:test,atr:m1:ios"
"#;

    #[tokio::test]
    async fn coding_label_issue_gets_pr_output_not_reply() {
        let dir = tempfile::tempdir().unwrap();
        issue(dir.path(), 7, r#"{"name":"atr:code"}"#);
        let s = shared(dir.path(), CODE_EXTRA);
        poll_once(&s).await.unwrap();
        let t = s.db.get_task("acme-7").unwrap().expect("coding task");
        assert_eq!(t.output_kind, "pr", "atr:code must deliver a PR (#183)");
        assert_eq!(t.workspace_kind, "git");
    }

    // #299: the poll that creates the task reads the issue's comments in the
    // same pass. Each comment is a follow-up with no output of its own, and
    // it used to turn the stored `pr` into `reply`: the run then ended green
    // with its edits uncommitted and no pull request.
    #[tokio::test]
    async fn a_comment_follow_up_keeps_the_pr_output_of_a_coding_task() {
        let dir = tempfile::tempdir().unwrap();
        issue(dir.path(), 7, r#"{"name":"atr:code"}"#);
        let comments = |list: &str| {
            std::fs::write(dir.path().join("fake/gh-comments.json"), list).unwrap();
        };
        comments(
            r#"[{"id":1,"body":"first","user":{"login":"alice","type":"User"}},
                {"id":2,"body":"second","user":{"login":"bob","type":"User"}}]"#,
        );
        let s = shared(dir.path(), CODE_EXTRA);
        poll_once(&s).await.unwrap();
        let t = s.db.get_task("acme-7").unwrap().expect("coding task");
        let msgs = s.db.pending_messages("acme-7").unwrap();
        assert_eq!(
            msgs.iter().filter(|m| m.source == "github-comment").count(),
            2,
            "both comments are follow-ups: {msgs:?}"
        );
        assert_eq!(t.output_kind, "pr", "a comment must not change the output");
        assert_eq!(t.source_kind, "github");
        assert_eq!(t.workspace_kind, "git");
        assert_eq!(status_task(&s, "acme-7")["output"], "pr");

        // A comment that arrives on a later poll, after a turn has ended.
        assert!(s.db.claim_task("acme-7").unwrap());
        s.db.set_status("acme-7", "waiting").unwrap();
        comments(r#"[{"id":3,"body":"third","user":{"login":"alice","type":"User"}}]"#);
        poll_once(&s).await.unwrap();
        let t = s.db.get_task("acme-7").unwrap().unwrap();
        assert_eq!(t.status, "queued", "the comment queues the task again");
        assert_eq!(t.output_kind, "pr");

        // An output the caller names is still applied to an existing task.
        s.submit_with(
            "acme-7",
            "push only",
            "cli",
            None,
            None,
            false,
            false,
            crate::app::SubmitOpts {
                output_kind: Some("branch".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let t = s.db.get_task("acme-7").unwrap().unwrap();
        assert_eq!(t.output_kind, "branch");
        assert_eq!(t.source_kind, "github", "no source named: it stays");
    }

    #[tokio::test]
    async fn coding_output_branch_is_honoured() {
        let dir = tempfile::tempdir().unwrap();
        issue(dir.path(), 8, r#"{"name":"atr:code"}"#);
        let extra = format!("coding_output = \"branch\"\n{CODE_EXTRA}");
        let s = shared(dir.path(), &extra);
        poll_once(&s).await.unwrap();
        let t = s.db.get_task("acme-8").unwrap().expect("coding task");
        assert_eq!(t.output_kind, "branch");
    }

    #[tokio::test]
    async fn proof_labels_keep_reply_output() {
        for (n, labels, key) in [
            (9, r#"{"name":"atr:go"}"#, "acme-9"),
            (10, r#"{"name":"atr:test"}"#, "acme-10"),
            (
                11,
                r#"{"name":"atr:m1:ios"},{"name":"atr:code"}"#,
                "acme-11-ios",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            issue(dir.path(), n, labels);
            let s = shared(dir.path(), CODE_EXTRA);
            poll_once(&s).await.unwrap();
            let t = s.db.get_task(key).unwrap().expect(key);
            assert_eq!(t.output_kind, "reply", "{key} must not open a PR");
        }
    }

    fn cfg_with(extra: &str) -> crate::config::Config {
        crate::config::parse_config_toml(&format!(
            r#"
repo_path = "/tmp/r"
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#
        ))
        .unwrap()
    }

    #[test]
    fn intake_output_kind_picks_by_label_class() {
        let cfg = cfg_with("");
        assert_eq!(intake_output_kind(&cfg, &["atr:code"], None), "pr");
        assert_eq!(intake_output_kind(&cfg, &["ATR:Code"], None), "pr");
        assert_eq!(intake_output_kind(&cfg, &["atr:go"], None), "reply");
        assert_eq!(intake_output_kind(&cfg, &["atr:test"], None), "reply");
        assert_eq!(intake_output_kind(&cfg, &[], None), "reply");
        // A proof lane never opens a PR, even with a coding label.
        assert_eq!(
            intake_output_kind(&cfg, &["atr:code", "atr:m1:ios"], Some("ios")),
            "reply"
        );
    }

    #[test]
    fn intake_output_kind_reads_hub_and_label_config() {
        let cfg = cfg_with(
            r#"
[github]
coding_labels = ["feature"]
coding_output = "branch"
[hub]
intake_labels = ["atr:go", "atr:build", "atr:proof"]
coding_labels = ["atr:build"]
proof_labels = ["atr:proof"]
coding_class_label = "class:code"
[labels."atr:test"]
output = "reply"
[labels."needs:pr"]
output = "pull-request"
"#,
        );
        assert_eq!(intake_output_kind(&cfg, &["feature"], None), "branch");
        assert_eq!(intake_output_kind(&cfg, &["atr:code"], None), "reply");
        assert_eq!(intake_output_kind(&cfg, &["atr:build"], None), "branch");
        assert_eq!(intake_output_kind(&cfg, &["class:code"], None), "branch");
        // A proof label wins over a coding label.
        assert_eq!(
            intake_output_kind(&cfg, &["atr:build", "atr:proof"], None),
            "reply"
        );
        // An explicit `[labels.<name>] output` wins over the class.
        assert_eq!(
            intake_output_kind(&cfg, &["feature", "atr:test"], None),
            "reply"
        );
        assert_eq!(intake_output_kind(&cfg, &["needs:pr"], None), "pr");
        assert_eq!(
            intake_output_kind(&cfg, &["atr:go", "needs:pr"], None),
            "pr"
        );
    }

    #[test]
    fn bad_intake_output_config_is_rejected() {
        for extra in [
            "[github]\ncoding_output = \"webhook\"\n",
            "[github]\ncoding_output = \"nope\"\n",
            "[labels.x]\noutput = \"triage\"\n",
        ] {
            let err = crate::config::parse_config_toml(&format!(
                "repo_path = \"/tmp/r\"\n{extra}[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n"
            ));
            assert!(err.is_err(), "{extra} should fail");
        }
    }

    fn make_issue(number: i64, title: &str, body: Option<&str>, labels: &[&str]) -> Issue {
        Issue {
            number,
            title: title.into(),
            body: body.map(Into::into),
            labels: labels
                .iter()
                .map(|name| Label {
                    name: (*name).into(),
                })
                .collect(),
            head: String::new(),
            head_branch: String::new(),
            is_cross_repository: false,
            url: String::new(),
            is_pr: false,
        }
    }

    #[test]
    fn merge_issues_unions_labels_keeps_first_title_and_sorts_by_number() {
        let issues = vec![
            make_issue(20, "issue 20", Some("ibody"), &["a", "b"]),
            make_issue(10, "issue 10", None, &["x"]),
        ];
        let prs = vec![
            make_issue(10, "pr 10", Some("pbody"), &["x", "y"]),
            make_issue(15, "pr 15", Some("pr15"), &["z"]),
        ];
        let merged = merge_issues(issues, prs);
        assert_eq!(
            merged.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![10, 15, 20]
        );
        assert_eq!(merged[0].title, "issue 10");
        assert_eq!(merged[0].body.as_deref(), Some("pbody"));
        let labels: Vec<&str> = merged[0].labels.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(labels, vec!["x", "y"]);

        let issue_args = gh_labelled_list_args("issue", "o/r", "atr:m1:ios");
        let pr_args = gh_labelled_list_args("pr", "o/r", "atr:m1:ios");
        assert!(issue_args.starts_with(&["issue".into(), "list".into()]));
        assert!(pr_args.starts_with(&["pr".into(), "list".into()]));
        for (args, fields) in [
            (&issue_args, "number,title,body,labels"),
            (
                &pr_args,
                "number,title,body,labels,headRefOid,headRefName,isCrossRepository,url",
            ),
        ] {
            assert_eq!(
                &args[2..],
                &[
                    "--repo",
                    "o/r",
                    "--label",
                    "atr:m1:ios",
                    "--state",
                    "open",
                    "--limit",
                    "50",
                    "--json",
                    fields,
                ]
            );
        }
    }

    fn shared_with_pr_gh(dir: &std::path::Path, extra: &str) -> Arc<Shared> {
        let s = shared(dir, extra);
        let gh = dir.join("bin/gh");
        let fake = dir.join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        let fake_s = fake.display().to_string().replace('\'', "'\\''");
        crate::test_exec::write_exec(
            &gh,
            format!(
                r#"#!/bin/sh
set -eu
DIR='{fake}'
printf '%s\n' "$*" >> "$DIR/gh-invocations.log"
cmd="${{1:-}}"
sub="${{2:-}}"
if [ "$cmd" = "issue" ] && [ "$sub" = "list" ]; then
  if [ -f "$DIR/gh-issues.json" ]; then cat "$DIR/gh-issues.json"; else echo '[]'; fi
  exit 0
fi
if [ "$cmd" = "pr" ] && [ "$sub" = "list" ]; then
  if [ -d "$DIR/gh-prs-by-label" ]; then
    label=""
    prev=""
    for a in "$@"; do
      if [ "$prev" = "--label" ]; then label="$a"; fi
      prev="$a"
    done
    if [ -f "$DIR/gh-prs-by-label/$label.fail" ]; then
      if [ -s "$DIR/gh-prs-by-label/$label.fail" ]; then
        cat "$DIR/gh-prs-by-label/$label.fail" >&2
      else
        echo "fake-gh: pr list failed for $label" >&2
      fi
      exit 1
    fi
    if [ -f "$DIR/gh-prs-by-label/$label.json" ]; then
      cat "$DIR/gh-prs-by-label/$label.json"
    else
      echo '[]'
    fi
    exit 0
  fi
  if [ -f "$DIR/gh-prs.json" ]; then cat "$DIR/gh-prs.json"; else echo '[]'; fi
  exit 0
fi
if [ "$cmd" = "api" ]; then
  if [ -f "$DIR/gh-comments.json" ]; then cat "$DIR/gh-comments.json"; else echo '[]'; fi
  exit 0
fi
echo '[]'
"#,
                fake = fake_s
            ),
        );
        s
    }

    #[tokio::test]
    async fn pr_lane_labels_create_lane_tasks_and_ingest_comments_when_issue_list_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(fake.join("gh-issues.json"), "[]").unwrap();
        std::fs::write(
            fake.join("gh-prs.json"),
            r#"[{"number":347,"title":"Add proof PR","body":"pr body","labels":[{"name":"atr:m1:ios"},{"name":"atr:m1:android"},{"name":"atr:test"}]}]"#,
        )
        .unwrap();
        std::fs::write(
            fake.join("gh-comments.json"),
            r#"[{"id":101,"body":"check dark mode","user":{"login":"alice","type":"User"}}]"#,
        )
        .unwrap();
        let s = shared_with_pr_gh(dir.path(), LANE_EXTRA);
        poll_once(&s).await.unwrap();

        for (key, expected_lane) in [("acme-347-ios", "ios"), ("acme-347-android", "android")] {
            let t = s.db.get_task(key).unwrap().expect(key);
            assert_eq!(t.issue, Some(347));
            let labels: Vec<&str> = t.labels.split(',').map(str::trim).collect();
            assert!(labels.contains(&"atr:test"), "{key}: {labels:?}");
            let msgs = s.db.pending_messages(key).unwrap();
            assert!(
                msgs[0]
                    .body
                    .contains(&format!("only the {expected_lane} proof lane")),
                "{key}: {:?}",
                msgs[0].body
            );
            assert!(
                msgs.iter()
                    .any(|m| m.source == "github-comment" && m.body.contains("check dark mode")),
                "{key}: {msgs:?}"
            );
        }

        let log = gh_log(dir.path());
        assert!(log.contains("issue list"), "{log}");
        assert!(log.contains("pr list"), "{log}");
        assert!(
            log.contains("api repos/owner/acme/issues/347/comments"),
            "{log}"
        );

        poll_once(&s).await.unwrap();
        assert_eq!(s.db.list_tasks().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn issues_and_prs_merge_without_duplicates_and_preserve_labels() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-issues.json"),
            r#"[
                {"number":10,"title":"Issue 10","body":"ibody","labels":[{"name":"atr:m1:ios"},{"name":"atr:test"}]},
                {"number":20,"title":"Issue 20","body":"i20","labels":[{"name":"atr:m1"}]}
            ]"#,
        )
        .unwrap();
        std::fs::write(
            fake.join("gh-prs.json"),
            r#"[
                {"number":10,"title":"PR 10","body":"pbody","labels":[{"name":"atr:m1:ios"},{"name":"atr:m1:android"}]},
                {"number":15,"title":"PR 15","body":"p15","labels":[{"name":"atr:m1:ios"}]}
            ]"#,
        )
        .unwrap();
        let s = shared_with_pr_gh(dir.path(), LANE_EXTRA);
        poll_once(&s).await.unwrap();

        let mut keys = task_keys(&s.db);
        keys.sort();
        assert_eq!(
            keys,
            vec!["acme-10-android", "acme-10-ios", "acme-15-ios", "acme-20"]
        );
        for key in ["acme-10-ios", "acme-10-android"] {
            let t = s.db.get_task(key).unwrap().expect(key);
            assert_eq!(t.title, "Issue 10");
            let labels: Vec<&str> = t.labels.split(',').map(str::trim).collect();
            assert_eq!(
                labels.iter().filter(|l| **l == "atr:m1:ios").count(),
                1,
                "{key}: {labels:?}"
            );
            assert!(labels.contains(&"atr:test"), "{key}: {labels:?}");
            assert!(labels.contains(&"atr:m1:android"), "{key}: {labels:?}");
        }
    }

    #[tokio::test]
    async fn pr_list_failure_keeps_other_labels_and_redacts_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let by = dir.path().join("fake/gh-prs-by-label");
        std::fs::create_dir_all(&by).unwrap();
        std::fs::write(by.join("for:agnt.json"), issue_json(7, &["for:agnt"])).unwrap();
        let fake_token = format!("{}{}", "ghp_", "1234567890abcdef1234567890abcdef1234");
        std::fs::write(by.join("for:atr.fail"), format!("bad token {fake_token}\n")).unwrap();

        let s = shared_with_pr_gh(
            dir.path(),
            &repo_block("demo", "owner/demo", "for:atr,for:agnt"),
        );
        let cfg = s.config.snapshot();
        let gh = cfg.github.cli.clone();
        let repo = cfg.enabled_watch_repos().remove(0);
        let err = poll_repo(&s, &cfg, &gh, &repo).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("gh pr list failed"), "{msg}");
        assert!(!msg.contains(&fake_token), "{msg}");
        assert_eq!(task_keys(&s.db), vec!["demo-7"]);
    }

    fn capture_info(f: impl FnOnce()) -> String {
        use std::io::Write;
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Buf(buf.clone()))
            .with_max_level(tracing::Level::INFO)
            .with_target(false)
            .with_ansi(false)
            .compact()
            .finish();
        crate::test_trace::with_default(subscriber, f);
        let bytes = buf.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn poller_state_names_the_setting_that_decides() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let mut cfg = s.config.snapshot();
        let on = poller_state(&cfg, false);
        assert_eq!(on.state, "on");
        assert_eq!(
            on.reason,
            "[github] enabled = true; watching 1 repo(s) every 1m"
        );
        assert_eq!(
            on.json(),
            serde_json::json!({"state": "on", "reason": on.reason})
        );

        let paused = poller_state(&cfg, true);
        assert_eq!(paused.state, "paused");
        assert_eq!(
            paused.reason,
            "intake is paused (atr resume starts it again)"
        );

        cfg.github.enabled = false;
        let off = poller_state(&cfg, false);
        assert_eq!(
            (off.state, off.reason.as_str()),
            ("off", "[github] enabled = false")
        );
        // Off is a config fact: paused or not, resume would start nothing.
        assert_eq!(poller_state(&cfg, true), off);

        // An explicit [[source]] wins both ways.
        let dir2 = tempfile::tempdir().unwrap();
        let s2 = shared(
            dir2.path(),
            "[[source]]\nkind = \"github\"\nenabled = false\n",
        );
        let cfg2 = s2.config.snapshot();
        assert!(cfg2.github.enabled);
        assert_eq!(
            poller_state(&cfg2, false).reason,
            "[[source]] kind = \"github\" enabled = false"
        );

        // On with nothing to poll says so.
        let dir3 = tempfile::tempdir().unwrap();
        let s3 = shared(dir3.path(), "");
        let mut cfg3 = s3.config.snapshot();
        cfg3.github.label.clear();
        assert_eq!(
            poller_state(&cfg3, false).reason,
            "[github] enabled = true; no [[repo]] has a github slug and a label, so nothing is polled"
        );
    }

    #[test]
    fn poller_change_line_is_one_line_per_start_or_stop() {
        let p = |state: &'static str, reason: &str| Poller {
            state,
            reason: reason.into(),
        };
        let on = p("on", "[github] enabled = true; watching 1 repo(s) every 1m");
        let off = p("off", "[github] enabled = false");
        let paused = p("paused", "intake is paused (atr resume starts it again)");
        let line = |prev: Option<&Poller>, now: &Poller| poller_change_line(prev, now);

        // Process start.
        assert_eq!(
            line(None, &on).unwrap(),
            "github poller started: [github] enabled = true; watching 1 repo(s) every 1m"
        );
        assert_eq!(
            line(None, &off).unwrap(),
            "github poller not started: [github] enabled = false"
        );
        // A reload that turns it off, and on again.
        assert_eq!(
            line(Some(&on), &off).unwrap(),
            "github poller stopped: [github] enabled = false"
        );
        assert_eq!(
            line(Some(&off), &on).unwrap(),
            "github poller started: [github] enabled = true; watching 1 repo(s) every 1m"
        );
        // Pause and resume.
        assert_eq!(
            line(Some(&on), &paused).unwrap(),
            "github poller stopped: intake is paused (atr resume starts it again)"
        );
        assert_eq!(
            line(Some(&paused), &on).unwrap(),
            "github poller started: intake resumed; [github] enabled = true; watching 1 repo(s) every 1m"
        );
        // Nothing changed: nothing logged, also when only the reason differs
        // (another repo, another interval).
        assert_eq!(line(Some(&on), &on), None);
        assert_eq!(line(Some(&off), &off), None);
        assert_eq!(line(Some(&on), &p("on", "other words")), None);
    }

    #[test]
    fn a_reload_that_turns_github_off_logs_one_stop_and_one_start_line() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let cfg_path = dir.path().join("config.toml");
        let text = std::fs::read_to_string(&cfg_path).unwrap();
        let flip = |on: bool| {
            let (from, to) = if on {
                ("[github]\nenabled = false", "[github]\nenabled = true")
            } else {
                ("[github]\nenabled = true", "[github]\nenabled = false")
            };
            let now = std::fs::read_to_string(&cfg_path).unwrap();
            assert!(now.contains(from), "{now}");
            std::fs::write(&cfg_path, now.replace(from, to)).unwrap();
        };
        assert!(text.contains("[github]\nenabled = true"), "{text}");

        let log = capture_info(|| {
            let mut seen = None;
            // Start, then two looks with nothing changed.
            assert!(
                !note_poller(&s.config, &s.intake, &mut seen),
                "a start at boot polls anyway"
            );
            assert!(!note_poller(&s.config, &s.intake, &mut seen));
            // SIGHUP after `[github] enabled = false`.
            flip(false);
            s.reload().unwrap();
            assert!(!note_poller(&s.config, &s.intake, &mut seen));
            assert!(!note_poller(&s.config, &s.intake, &mut seen));
            // And back on: the loop is told to poll at once.
            flip(true);
            s.reload().unwrap();
            assert!(note_poller(&s.config, &s.intake, &mut seen));
            // Pause and resume.
            s.set_intake_paused(true);
            assert!(!note_poller(&s.config, &s.intake, &mut seen));
            s.set_intake_paused(false);
            assert!(note_poller(&s.config, &s.intake, &mut seen));
        });
        let lines: Vec<&str> = log
            .lines()
            .filter_map(|l| l.find("github poller").map(|i| &l[i..]))
            .collect();
        assert_eq!(
            lines,
            vec![
                "github poller started: [github] enabled = true; watching 1 repo(s) every 1m",
                "github poller stopped: [github] enabled = false",
                "github poller started: [github] enabled = true; watching 1 repo(s) every 1m",
                "github poller stopped: intake is paused (atr resume starts it again)",
                "github poller started: intake resumed; [github] enabled = true; watching 1 repo(s) every 1m",
            ],
            "{log}"
        );
        assert!(
            log.lines()
                .all(|l| !l.contains("github poller") || l.contains("INFO")),
            "{log}"
        );
    }

    #[tokio::test]
    async fn pr_with_atr_code_sets_target_branch_to_pr_head_and_empty_base() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-pr-list.json"),
            r#"[{"number":42,"title":"Fix parser","body":"merge fix","headRefOid":"abc1234567890","headRefName":"feature/x","baseRefName":"main","isCrossRepository":false,"url":"https://github.com/owner/acme/pull/42","labels":[{"name":"atr:code"}]}]"#,
        )
        .unwrap();
        let s = shared(dir.path(), "");
        poll_once(&s).await.unwrap();
        let t = s.db.get_task("task-42").unwrap().expect("PR task created");
        assert_eq!(t.output_kind, "pr");
        let target = crate::target_branch::get(&s.db, "task-42").expect("PR target stored");
        assert_eq!(target.branch, "feature/x");
        assert_eq!(target.base, "", "must never open a duplicate PR");
        assert_eq!(target.pr_number, Some(42));
        assert_eq!(target.pr_url, "https://github.com/owner/acme/pull/42");
        assert!(!target.cross_repo);
    }

    #[tokio::test]
    async fn fork_pr_with_atr_code_records_cross_repo_target_and_plain_issue_has_none() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(
            fake.join("gh-issues.json"),
            r#"[{"number":50,"title":"Plain issue","body":"new work","labels":[{"name":"atr:code"}]}]"#,
        )
        .unwrap();
        std::fs::write(
            fake.join("gh-pr-list.json"),
            r#"[{"number":51,"title":"Fork PR","body":"from fork","headRefOid":"def1234567890","headRefName":"main","baseRefName":"main","isCrossRepository":true,"url":"https://github.com/owner/acme/pull/51","labels":[{"name":"atr:code"}]}]"#,
        )
        .unwrap();
        let s = shared(dir.path(), "");
        poll_once(&s).await.unwrap();
        assert_eq!(
            crate::target_branch::get(&s.db, "task-50"),
            None,
            "plain issue gets its own task branch and opens a new PR"
        );
        let fork = crate::target_branch::get(&s.db, "task-51").expect("fork target stored");
        assert!(fork.is_existing_pr());
        assert!(fork.cross_repo);
        assert_eq!(fork.pr_number, Some(51));
    }

    #[test]
    fn atr_code_comment_is_skipped_when_ingesting_comments() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let body = crate::output::code_pr_comment_body(
            "task-42",
            &crate::output::CodeEnding::Delivered {
                branch: "feature/x".into(),
                head_sha: Some("1234567890abcdef".into()),
                model_text: "VERDICT: PASS".into(),
            },
        );
        let comments = vec![
            Comment {
                id: 10,
                body: Some(body),
                user: Some(User {
                    login: Some("maintainer".into()),
                    kind: Some("User".into()),
                }),
            },
            Comment {
                id: 11,
                body: Some("please also update docs".into()),
                user: Some(User {
                    login: Some("reviewer".into()),
                    kind: Some("User".into()),
                }),
            },
        ];
        ingest_parsed_comments(
            &s,
            "task-42",
            42,
            comments,
            "github-comment",
            None,
            false,
            true,
        )
        .unwrap();
        let msgs = s.db.pending_messages("task-42").unwrap();
        assert_eq!(msgs.len(), 1, "atr code comment must be skipped: {msgs:?}");
        assert!(msgs[0].body.contains("please also update docs"));
    }
}
