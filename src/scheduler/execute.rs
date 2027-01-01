use super::*;
use crate::app::RunState;
use crate::scheduler::metrics::Phase;
use crate::util::ResultLogExt;
use tracing::Instrument;

pub(super) async fn run_claimed(
    shared: Arc<Shared>,
    key: String,
    provider: Provider,
) -> Result<()> {
    run_claimed_with_proof_timings(
        shared,
        key,
        provider,
        crate::proof_evidence::DEFAULT_STOP_GRACE,
        crate::proof_evidence::DEFAULT_POLL_INTERVAL,
    )
    .await
}

pub(super) async fn run_claimed_with_proof_timings(
    shared: Arc<Shared>,
    key: String,
    provider: Provider,
    proof_stop_grace: Duration,
    proof_poll_interval: Duration,
) -> Result<()> {
    let span = run_span(&key, &provider.name);
    let mut counted = RunCount::start(shared.clone());
    let res = run_phases(shared, key, provider, proof_stop_grace, proof_poll_interval)
        .instrument(span)
        .await;
    counted.end(res.is_ok());
    res
}

/// The span every log line of a run is in: its task, provider and lane
/// (#557). The lane is recorded once the task is read. ERROR level, so a
/// level filter (`RUST_LOG=warn`) keeps it on and the run's warnings and
/// errors keep their context.
pub(super) fn run_span(key: &str, provider: &str) -> tracing::Span {
    tracing::error_span!(
        "run",
        task = %key,
        provider = %provider,
        lane = tracing::field::Empty,
    )
}

/// Counts a run in [`crate::scheduler::metrics::RunMetrics`]: started when
/// made, finished or failed by [`RunCount::end`]. A run task aborted by a
/// stop of `atr serve` never reaches `end`; it is counted as failed then,
/// so `in_progress` does not keep it.
struct RunCount {
    shared: Arc<Shared>,
    ended: bool,
}

impl RunCount {
    fn start(shared: Arc<Shared>) -> Self {
        shared.run.metrics.run_started();
        Self {
            shared,
            ended: false,
        }
    }

    fn end(&mut self, ok: bool) {
        if !self.ended {
            self.ended = true;
            self.shared.run.metrics.run_ended(ok);
        }
    }
}

impl Drop for RunCount {
    fn drop(&mut self) {
        self.end(false);
    }
}

async fn run_phases(
    shared: Arc<Shared>,
    key: String,
    provider: Provider,
    proof_stop_grace: Duration,
    proof_poll_interval: Duration,
) -> Result<()> {
    let metrics = &shared.run.metrics;
    let t = metrics.phase(Phase::Prepare);
    let Some(mut prep) = prepare_task_and_provider(&shared, &key, provider).await? else {
        return Ok(());
    };
    drop(t);
    let lane = crate::scheduler::metrics::lane_of(&prep.cfg, &prep.task);
    tracing::Span::current().record("lane", tracing::field::display(lane));
    metrics.run_lane(lane);
    let t = metrics.phase(Phase::Preflight);
    let Some(resolved) = resolve_target_and_preflight(&shared, &key, &prep).await? else {
        return Ok(());
    };
    drop(t);
    let t = metrics.phase(Phase::Worktree);
    // The tree work is git and disk, which can take a while: it must not
    // stall the runtime's other tasks (#556).
    let Some(acquired) = crate::util::blocking_here(|| {
        acquire_task_worktree(&shared.db, &shared.run, &key, &prep, &resolved)
    })?
    else {
        return Ok(());
    };
    drop(t);
    let t = metrics.phase(Phase::Workspace);
    // The E2E install (#697) runs once the worktree exists and before the
    // workspace is finalized and the agent starts; an install that changes
    // files the check-only guard counts is refused and put back.
    if !crate::util::blocking_here(|| {
        ensure_e2e_deps(&shared, &key, &prep, &resolved, &acquired.wt)
    })? {
        return Ok(());
    }
    let mut ws = crate::util::blocking_here(|| {
        finalize_workspace_setup(&shared.db, &key, &mut prep, &resolved, acquired)
    })?;
    // #701: a proof lane that already differs from the head under test must
    // not start. The pin is what the post-run diff uses, so a commit the
    // agent makes on top of that head still counts.
    if let Err(why) =
        crate::util::blocking_here(|| pin_proof_tree(&shared.db, &prep, &resolved, &mut ws))
    {
        refuse_dirty_proof(&shared, &prep.cfg, &key, &prep.task, &why)?;
        return Ok(());
    }
    drop(t);
    let t = metrics.phase(Phase::Session);
    let Some(sess) = start_run_session(&shared.db, &key, &mut prep, &resolved)? else {
        return Ok(());
    };
    drop(t);
    let t = metrics.phase(Phase::Prompt);
    let built = build_run_prompt(&shared, &key, &mut prep, &resolved, &ws, &sess).await?;
    drop(t);
    let t = metrics.phase(Phase::Cli);
    let exec = launch_and_run_cli(
        &shared,
        &key,
        &mut prep,
        &resolved,
        &ws,
        &sess,
        built,
        proof_stop_grace,
        proof_poll_interval,
    )
    .await?;
    let Some(mut result) = handle_early_run_end(
        &shared,
        &key,
        &prep,
        &ws,
        &sess,
        &exec.pid_slot,
        exec.result,
    )
    .await?
    else {
        return Ok(());
    };
    drop(t);
    refuse_restated_verdict(
        &shared.db,
        &prep,
        &ws,
        &sess,
        exec.credit_record.as_deref(),
        &mut result,
    );
    let t = metrics.phase(Phase::Usage);
    record_usage_and_cache(
        &shared,
        &key,
        &prep,
        &resolved,
        &sess,
        exec.resume_delta,
        &exec.prior,
        &mut result,
    )
    .await?;
    drop(t);
    let t = metrics.phase(Phase::Checks);
    let eval = evaluate_post_run_checks(
        &shared.db,
        &key,
        &prep,
        &resolved,
        &ws,
        &sess,
        &exec.main_guard,
        &exec.pre_run_tests,
        &result,
    )
    .await?;
    drop(t);
    metrics.outcome(&eval.final_outcome);
    let t = metrics.phase(Phase::Outcome);
    dispatch_outcome(
        &shared,
        &key,
        &prep,
        &resolved,
        &ws,
        &sess,
        exec.resume_delta,
        &result,
        &eval,
    )
    .await?;
    drop(t);
    let t = metrics.phase(Phase::Finalize);
    finalize_after_outcome(&shared, &key, &prep, &sess, &exec.pid_slot, &eval).await?;
    drop(t);
    drop(exec._own_entry);
    Ok(())
}

struct PreparedTask {
    cfg: Config,
    assistant: bool,
    stages: crate::telegram::turn::Stages,
    provider: Provider,
    task: crate::db::Task,
    pending: Vec<crate::db::Message>,
    soft_model: Option<String>,
}

struct ResolvedTarget {
    entry: Option<crate::config::RepoEntry>,
    ws_kind: crate::task::WorkspaceKind,
    output_kind: crate::task::OutputKind,
    repo: std::path::PathBuf,
    branch_prefix: String,
    base_branch: String,
    start_rev: String,
    pr_head: Option<String>,
    proof_settings: Option<crate::config::ProofRepo>,
    preflight_build: Option<String>,
    /// The host preflight ran for this lane (#504); the E2E dependency
    /// install after the worktree (#697) runs only then.
    preflight_ran: bool,
    target: Option<crate::target_branch::Target>,
    branch_tip: Option<String>,
}

struct AcquiredWorktree {
    wt: std::path::PathBuf,
    branch: String,
    fresh_tree: bool,
    kept_start: Option<worktree::KeptStart>,
}

struct PreparedWorkspace {
    wt: std::path::PathBuf,
    check_only_baseline: Option<crate::output::CheckOnlyBaseline>,
    hardened: bool,
    records_shadow: bool,
    /// Commit a proof lane is diffed against (#701), pinned before the agent
    /// runs so a commit it makes is still visible afterwards. `None` for any
    /// other task.
    proof_head: Option<String>,
}

struct StartedSession {
    /// A proof lane's current attempt (#686); `None` for another task.
    attempt: Option<crate::proof_attempt::Attempt>,
    prefix: String,
    assistant_fresh: bool,
    run_id: i64,
    turn_id: i64,
    session: Option<String>,
    new_session: bool,
    fork_from: Option<String>,
    cache_sig: crate::cache_miss::RequestSignature,
    session_idle: Option<std::time::Duration>,
    previous_sig: Option<crate::cache_miss::RequestSignature>,
}

struct BuiltPrompt {
    prior: Vec<crate::db::RunRow>,
    dir_workspace: bool,
    files_dir: std::path::PathBuf,
    resume_delta: bool,
    has_slot: bool,
    run_credit: Option<crate::proof_credit::RunCredit>,
    rendered: String,
    doctor_source: &'static str,
}

struct RunExecution {
    /// The credit record this run added to (`proof_credit`).
    credit_record: Option<String>,
    result: Result<runner::RunResult>,
    pid_slot: Arc<Mutex<Option<u32>>>,
    _own_entry: Option<InflightSlot>,
    main_guard: Option<String>,
    pre_run_tests: Option<crate::verify::PreRunTestSnapshot>,
    prior: Vec<crate::db::RunRow>,
    resume_delta: bool,
}

struct PostRunEval {
    noop: Option<String>,
    check_only_changes: crate::output::CheckOnlyChanges,
    verify: Option<crate::verify::VerifyRun>,
    /// Set when a proof lane changed tracked source (#701). The verdict must
    /// not be able to turn that run into a pass.
    source_report: Option<String>,
    final_outcome: String,
    match_on: String,
}

async fn prepare_task_and_provider(
    shared: &Arc<Shared>,
    key: &str,
    mut provider: Provider,
) -> Result<Option<PreparedTask>> {
    let key = key.to_string();
    let assistant = crate::telegram::is_assistant_key(&key);
    // #673: an assistant turn runs as its roster bot (persona, memory,
    // provider); unchanged for the default assistant and every other task.
    let cfg = if assistant {
        shared.config.snapshot().with_bot_for_key(&key)
    } else {
        shared.config.snapshot()
    };
    // #540: where an assistant turn's time goes before its CLI starts.
    let stages = crate::telegram::turn::Stages::start();
    if assistant {
        provider =
            crate::telegram::apply_assistant_timeout(&provider, cfg.telegram.assistant.timeout);
    }
    if crate::tui::is_tui_key(&key) {
        crate::tui::apply_session_model(&mut provider, &shared.db, &key);
    }
    crate::tui::sanitize_spawn_model(&mut provider);
    if crate::tui::is_tui_key(&key) {
        crate::tui::apply_session_knobs(&mut provider, &shared.db, &key);
    }
    if assistant {
        // #673: the row follows the chat's bot as the config says now
        // (workspace, sessions), whichever path queued the turn.
        crate::telegram::reconcile_bot(&shared.db, &cfg, &key)?;
        // (`false` only while another run of this row is open, which a
        // claimed turn never has.)
    }
    let mut task = shared
        .db
        .get_task(&key)?
        .ok_or_else(|| anyhow::anyhow!("task {key} vanished"))?;
    // A row queued for planning before #480 (or labelled a proof lane later):
    // a proof or review lane runs as one task, never a planner.
    if task.role == "plan" && crate::slots::never_plans(&cfg, &task) {
        tracing::info!("proof or review lane: no planning turn; running as one task");
        // An interrupted planning run left a read-only planner session:
        // the proof turn must not resume it.
        shared.db.clear_task_sessions(&key)?;
        shared.db.set_task_role(&key, "worker")?;
        task.role = "worker".into();
    }
    let pending = shared.db.pending_messages(&key)?;
    if pending.is_empty() {
        shared.db.set_status(&key, "waiting")?;
        return Ok(None);
    }
    apply_task_model(&mut provider, &task);
    let soft = apply_soft_model(&mut provider, &task, &shared.db);
    // The soft model this run uses (#402): a limit on it cools that model,
    // not the provider, and the provider retries on its own choice.
    let soft_model = soft.then(|| provider.model.clone());
    if task.model_override.is_empty() && !soft && crate::model_fallback::has_fallback(&provider) {
        match crate::model_fallback::select_model(&shared.db, &provider)? {
            Some(m) => {
                let previous = shared
                    .db
                    .latest_run_model(&key, &provider.name)?
                    .unwrap_or_default();
                if previous != m {
                    shared
                        .db
                        .set_provider_session(&key, Some(&provider.name), None)?;
                }
                provider.model = m;
            }
            None => {
                shared.db.set_cooldown(
                    &provider.name,
                    &cooldown_rfc3339(provider.cooldown_after_limit),
                )?;
                shared.db.set_status(&key, "queued")?;
                shared.run.kick.notify_waiters();
                return Ok(None);
            }
        }
    }
    if let Ok(agent) = shared.db.task_agent(&key) {
        apply_task_agent(&mut provider, &agent);
    }
    if !assistant {
        let policy = cfg.cap_policy(&task, &provider);
        provider.run_timeout = policy.run_timeout;
    }
    // #665: a task whose budget is used up, or that keeps failing the same
    // way, does not start again (resume, retry and failover included).
    // A spend or history that cannot be read stops it too (#667).
    if let Some(limits) = super::kill::limits_for(&cfg, &task, &provider) {
        let stop = super::kill::before_start(&shared.db, &key, &limits)
            .unwrap_or_else(|e| Some(super::kill::unreadable(&format!("{e:#}"))));
        if let Some(stop) = stop {
            super::kill::settle(shared, &cfg, &task, &provider.name, None, &stop)?;
            shared.run.kick.notify_waiters();
            return Ok(None);
        }
    }

    if assistant && provider.reported_usage == "grok_billing" {
        // A chat turn does not wait for the billing probe (up to 20 s when
        // due, #540): it runs beside the turn and the next one reads it.
        // One probe per provider at a time.
        if let Some(guard) = BillingProbe::start(&provider.name) {
            let (s, p) = (shared.clone(), provider.clone());
            tokio::spawn(
                async move {
                    let _guard = guard;
                    crate::reported::refresh_grok_billing(&s.db, &p, &Clock::system())
                        .await
                        .ok();
                }
                .in_current_span(),
            );
        }
    } else if !assistant {
        crate::reported::refresh_grok_billing(&shared.db, &provider, &Clock::system())
            .await
            .ok();
    }
    let already_on = shared.db.task_session(&key, &provider.name)?.is_some();
    if !already_on && crate::quota::over_quota(&shared.db, &provider, &Clock::system())? {
        shared.db.set_status(&key, "queued")?;
        shared.run.kick.notify_waiters();
        return Ok(None);
    }
    if assistant {
        let (s2, k2, p2) = (shared.clone(), key.clone(), provider.name.clone());
        let _ = crate::util::spawn_blocking_in_span(move || {
            crate::telegram::assistant_started(&s2.config, &s2.db, &k2, &p2)
        })
        .await;
    }

    Ok(Some(PreparedTask {
        cfg,
        assistant,
        stages,
        provider,
        task,
        pending,
        soft_model,
    }))
}

async fn resolve_target_and_preflight(
    shared: &Arc<Shared>,
    key: &str,
    prep: &PreparedTask,
) -> Result<Option<ResolvedTarget>> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let task = &prep.task;
    let entry = cfg.repo_for_task(task);
    let ws_kind = crate::task::WorkspaceKind::parse(&task.workspace_kind)
        .unwrap_or_else(|_| crate::task::infer_workspace_kind(task.repo.as_deref().unwrap_or("")));
    let output_kind =
        crate::task::OutputKind::parse(&task.output_kind).unwrap_or(crate::task::OutputKind::Reply);
    let repo = if task.shadow {
        shadow_source_repo(cfg, task).await?
    } else {
        task.repo
            .as_deref()
            .map(std::path::PathBuf::from)
            .or_else(|| entry.as_ref().map(|e| e.path.clone()))
            .unwrap_or_else(|| cfg.repo_path.clone())
    };
    let branch_prefix = entry
        .as_ref()
        .map(|e| {
            if e.branch_prefix.is_empty() {
                cfg.worktree_branch_prefix.clone()
            } else {
                e.branch_prefix.clone()
            }
        })
        .unwrap_or_else(|| cfg.worktree_branch_prefix.clone());
    let base_branch = crate::output::base_branch(cfg, task);
    // Proof lanes name the PR head in the task key. Reset to that commit so
    // the index and worktree are the tree under test, not a newer base branch.
    let mut start_rev =
        crate::util::blocking_here(|| worktree::start_rev(&repo, &task.key, &base_branch));
    // A proof lane on a pull request whose key names no sha: ask GitHub. A
    // merged or closed item is refused before any worktree is touched, and an
    // open pull request gives the head the tree is reset to (#235).
    let mut pr_head: Option<String> = None;
    if ws_kind == crate::task::WorkspaceKind::Git && !assistant && !cfg.dry_run {
        // A sha in the key that is in the repo is the baseline already.
        let key_sha = crate::hub::proof_lane_sha_token(&task.key)
            .and_then(|t| crate::util::blocking_here(|| worktree::resolve_commit(&repo, t)));
        match crate::proof_target::item_for(cfg, task) {
            None => {}
            Some(Err(why)) => {
                if key_sha.is_none() {
                    tracing::warn!(
                        "proof lane: cannot ask GitHub for the pull request head, starting at the base branch: {why}"
                    );
                }
            }
            Some(Ok((slug, number))) => {
                let (c2, p2, r2, k2) = (
                    cfg.clone(),
                    shared.config.path.clone(),
                    repo.clone(),
                    key.clone(),
                );
                let start = crate::util::spawn_blocking_in_span(move || {
                    crate::proof_target::decide(&c2, &p2, &r2, &k2, &slug, number)
                })
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(
                        "proof lane: the GitHub lookup did not finish, starting at the base branch: {e}"
                    );
                    crate::proof_target::Start::Base
                });
                match start {
                    crate::proof_target::Start::Refuse(why) => {
                        refuse_finished_proof(shared, cfg, &key, task, &why)?;
                        return Ok(None);
                    }
                    crate::proof_target::Start::At(head) => {
                        if key_sha.is_none() {
                            start_rev = head.clone();
                            pr_head = Some(head);
                        }
                    }
                    crate::proof_target::Start::Base => {}
                }
            }
        }
    }
    // Host preflight (#504): a proof lane on a repo with
    // `[proof.repo.<name>] preflight = true` does not start on a host that
    // lacks its simulator or emulator, env file or Dev Client.
    let proof_settings = cfg.proof_repo_for(&repo.display().to_string());
    let mut preflight_build: Option<String> = None;
    let mut preflight_ran = false;
    if let Some(settings) = proof_settings.as_ref().filter(|s| {
        s.preflight
            && !assistant
            && !task.shadow
            && !cfg.dry_run
            && crate::slots::is_proof_lane(cfg, task)
    }) {
        let plan =
            crate::proof_preflight::plan(settings, crate::proof_preflight::lane_for(task), &repo);
        let checked = crate::util::spawn_blocking_in_span(move || {
            crate::proof_preflight::run(&crate::proof_preflight::HostProbe, &plan)
        })
        .await
        .map_err(|e| anyhow::anyhow!("preflight task: {e}"))?;
        match checked {
            Ok(build) => {
                preflight_build = build;
                preflight_ran = true;
            }
            Err(failure) => {
                let why = failure.reason(&key, &crate::telegram::alert::short_hostname());
                preflight_failed(shared, cfg, &key, task, &why)?;
                return Ok(None);
            }
        }
    }
    // `atr add --branch` (#302) and `atr:code` on an existing PR (#512): the
    // tree starts at the tip of that branch on origin, and a branch that is
    // gone or from a fork never falls back to a new branch or duplicate PR.
    // A dry run leaves the named branch alone (no fetch, no ref moved).
    let mut target =
        (ws_kind == crate::task::WorkspaceKind::Git && !assistant && !task.shadow && !cfg.dry_run)
            .then(|| crate::target_branch::get(&shared.db, &key))
            .flatten();

    if let Some(t) = target.clone().filter(|t| t.is_existing_pr()) {
        let Some(resolved) =
            resolve_existing_pr_target(shared, &key, cfg, task, entry.as_ref(), t).await?
        else {
            return Ok(None);
        };
        target = Some(resolved);
    }
    let mut branch_tip: Option<String> = None;
    if let Some(t) = target.as_ref() {
        let (r2, b2, exp) = (
            repo.clone(),
            t.branch.clone(),
            (!t.expected_head.is_empty()).then(|| t.expected_head.clone()),
        );
        let tip = crate::util::spawn_blocking_in_span(move || {
            crate::target_branch::fetch_expected(&r2, &b2, exp.as_deref())
        })
        .await
        .map_err(|e| anyhow::anyhow!("fetch task: {e}"))??;
        start_rev = tip.clone();
        branch_tip = Some(tip);
    }

    Ok(Some(ResolvedTarget {
        entry,
        ws_kind,
        output_kind,
        repo,
        branch_prefix,
        base_branch,
        start_rev,
        pr_head,
        proof_settings,
        preflight_build,
        preflight_ran,
        target,
        branch_tip,
    }))
}

async fn resolve_existing_pr_target(
    shared: &Arc<Shared>,
    key: &str,
    cfg: &Config,
    task: &crate::db::Task,
    entry: Option<&crate::config::RepoEntry>,
    t: crate::target_branch::Target,
) -> Result<Option<crate::target_branch::Target>> {
    let key = key.to_string();
    let pr_num = t.pr_number.unwrap();
    let mut resolved = t;
    let slug = entry
        .as_ref()
        .map(|e| e.github.trim().to_string())
        .filter(|g| !g.is_empty());
    match slug {
        None if resolved.branch.is_empty() && !resolved.cross_repo => {
            let why = format!(
                    "pull request #{pr_num} has no head branch recorded and repo has no GitHub slug; not opening a duplicate pull request"
                );
            refuse_pr_code_target(shared, cfg, &key, task, &resolved.branch, &why, true)?;
            return Ok(None);
        }
        None => {}
        Some(slug) => {
            // Always verify live PR state before starting when GitHub is
            // configured, even when intake already recorded `headRefName`:
            // a PR that merged or closed while queued must be refused
            // instead of starting the agent or fast-forwarding a leftover
            // head branch.
            let (c2, p2, s2) = (cfg.clone(), shared.config.path.clone(), slug.clone());
            let looked = crate::util::spawn_blocking_in_span(move || {
                crate::target_branch::lookup_pr(&c2, &p2, &s2, pr_num)
            })
            .await
            .map_err(|e| anyhow::anyhow!("pr lookup task: {e}"))?;
            match looked {
                Ok(crate::target_branch::PrLookup::Gone { merged }) => {
                    let how = if merged { "merged" } else { "closed" };
                    let why =
                        format!("Not started: pull request {slug}#{pr_num} is already {how}.");
                    refuse_finished_proof(shared, cfg, &key, task, &why)?;
                    // #528: every PR code-lane ending comments its
                    // verdict, a finished PR too (the task is
                    // cancelled, so no needs-attention notify).
                    crate::output::maybe_post_code_pr_comment(
                        &shared.config,
                        &shared.db,
                        cfg,
                        &key,
                        &crate::output::CodeEnding::NotDelivered {
                            branch: resolved.branch.clone(),
                            reason: why,
                            model_text: String::new(),
                        },
                    );
                    return Ok(None);
                }
                Ok(crate::target_branch::PrLookup::Open {
                    branch,
                    url,
                    cross_repo,
                }) => {
                    let pr_url = if url.is_empty() {
                        resolved.pr_url.clone()
                    } else {
                        url
                    };
                    resolved =
                        crate::target_branch::Target::for_pr(pr_num, &branch, &pr_url, cross_repo);
                    crate::target_branch::set(&shared.db, &key, &resolved)
                        .or_log("target_branch.set");
                }
                Err(e) if resolved.branch.is_empty() && !resolved.cross_repo => {
                    let why = format!(
                            "could not resolve head branch for pull request #{pr_num}: {e:#}; not opening a duplicate pull request"
                        );
                    refuse_pr_code_target(shared, cfg, &key, task, &resolved.branch, &why, true)?;
                    return Ok(None);
                }
                Err(e) => {
                    tracing::warn!(
                        pr = pr_num,
                        branch = %resolved.branch,
                        "could not confirm pull request state before starting; continuing with recorded target: {e:#}"
                    );
                }
            }
        }
    }
    if resolved.cross_repo {
        let branch_note = if resolved.branch.trim().is_empty() {
            String::new()
        } else {
            format!(" (head branch `{}`)", resolved.branch.trim())
        };
        let why = format!(
                "pull request #{pr_num} is from a fork{branch_note}; atr cannot push to a fork branch and will not open a duplicate pull request"
            );
        refuse_pr_code_target(shared, cfg, &key, task, &resolved.branch, &why, true)?;
        return Ok(None);
    }
    if !crate::target_branch::is_valid_ref(&resolved.branch) {
        let why = format!(
                "pull request #{pr_num} head branch `{}` is not a valid git branch name; not opening a duplicate pull request",
                resolved.branch
            );
        refuse_pr_code_target(shared, cfg, &key, task, &resolved.branch, &why, true)?;
        return Ok(None);
    }
    Ok(Some(resolved))
}

/// Note in the state db that what a proof lane noted as passed
/// (`proof_credit`) is about another commit than this run starts at. Called
/// before the lane's tree is moved, so a run that stops in between still
/// drops it on the next try (#659). Nothing for any other task.
fn mark_progress_stale(db: &Db, cfg: &Config, task: &crate::db::Task, key: &str) -> Result<()> {
    if crate::slots::is_proof_lane(cfg, task) {
        crate::proof_credit::mark_stale(db, key)
            .map_err(|e| e.context("note that the lane's proof progress is stale"))?;
    }
    Ok(())
}

/// The checks of a proof lane's kept tree before a run (#404, #480, #659):
/// against the pull request head or the commit in the key, with a reset
/// when the tree does not hold it (`fresh_tree` is then set), and the
/// lane's stale progress dropped. Called with the tree gate held.
fn settle_kept_proof_tree(
    db: &Db,
    prep: &PreparedTask,
    resolved: &ResolvedTarget,
    key: &str,
    wt: &std::path::Path,
    branch: &str,
    fresh_tree: &mut bool,
) -> Result<Option<worktree::KeptStart>> {
    let (cfg, task) = (&prep.cfg, &prep.task);
    let (ws_kind, repo) = (resolved.ws_kind, &resolved.repo);
    let (base_branch, start_rev) = (&resolved.base_branch, &resolved.start_rev);
    let (pr_head, target, branch_tip) = (&resolved.pr_head, &resolved.target, &resolved.branch_tip);
    // A proof lane on a kept tree (its pool slot or own tree from an earlier
    // turn) is checked against the pull request head before it runs. A tree
    // that holds none of the pull request started at the base branch, e.g.
    // in a planning turn that was not a proof lane (#480): it is reset to
    // the head like a fresh tree, not tested as it is.
    let mut kept_start = None;
    if let (Some(head), None, false) = (pr_head.as_deref(), branch_tip.as_deref(), *fresh_tree) {
        // The note of the last start names another head: the pull request
        // moved on. That holds for a tree that is reset below, and for one
        // that already has the new head (the agent brought it in) and is
        // kept. Read before the note is moved.
        if worktree::proof_start(repo, key).is_some_and(|noted| noted != head) {
            mark_progress_stale(db, cfg, task, key)?;
        }
        match worktree::proof_start_on_kept_tree(repo, wt, key, head, base_branch) {
            worktree::KeptStart::Stale(why) => {
                anyhow::bail!("proof lane: the start commit cannot be recorded: {why}");
            }
            worktree::KeptStart::OffPr(why) => {
                tracing::warn!(head = %head, "proof lane: kept tree is not at the pull request head, resetting it to the head: {why}");
                mark_progress_stale(db, cfg, task, key)?;
                let saved = worktree::reset_kept_tree(repo, wt, key, branch, head, base_branch)
                    .map_err(|e| e.context("reset the kept tree to the pull request head"))?;
                if let Some(r) = saved {
                    tracing::warn!(leftover_ref = %r, "saved the kept tree's commits before the reset (git log {r})");
                }
                *fresh_tree = true;
            }
            other => kept_start = Some(other),
        }
    }
    // A proof lane whose key names the commit under test: a kept tree that
    // no longer holds that commit is reset to it (#659).
    if ws_kind == crate::task::WorkspaceKind::Git
        && !*fresh_tree
        && pr_head.is_none()
        && target.is_none()
        && start_rev != base_branch
        && crate::hub::proof_lane_sha_token(key).is_some()
        && worktree::is_git_repo(wt)
        && !worktree::kept_tree_holds(wt, start_rev)
    {
        tracing::warn!(head = %start_rev, "proof lane: kept tree does not hold the commit in the task key, resetting it to that commit");
        mark_progress_stale(db, cfg, task, key)?;
        let saved = worktree::reset_kept_tree(repo, wt, key, branch, start_rev, base_branch)
            .map_err(|e| e.context("reset the kept tree to the commit in the task key"))?;
        if let Some(r) = saved {
            tracing::warn!(leftover_ref = %r, "saved the kept tree's commits before the reset (git log {r})");
        }
        *fresh_tree = true;
    }
    // Stale progress is dropped before the run, also when an earlier try
    // marked it and stopped: the new commit gets credit only for what ran
    // on it. A lane whose progress cannot be dropped does not start.
    if crate::slots::is_proof_lane(cfg, task)
        && ws_kind == crate::task::WorkspaceKind::Git
        && crate::proof_credit::is_stale(db, key)
    {
        crate::proof_credit::forget_progress(db, key, &wt.join(".atr")).map_err(|e| {
            e.context("drop the proof progress noted on another commit; not starting the run")
        })?;
    }
    Ok(kept_start)
}

fn acquire_task_worktree(
    db: &Db,
    run_state: &RunState,
    key: &str,
    prep: &PreparedTask,
    resolved: &ResolvedTarget,
) -> Result<Option<AcquiredWorktree>> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let provider = &prep.provider;
    let task = &prep.task;
    let ws_kind = resolved.ws_kind;
    let repo = &resolved.repo;
    let branch_prefix = &resolved.branch_prefix;
    let base_branch = &resolved.base_branch;
    let start_rev = &resolved.start_rev;
    let pr_head = &resolved.pr_head;
    let target = &resolved.target;
    let branch_tip = &resolved.branch_tip;
    let branch = target
        .as_ref()
        .map(|t| t.branch.clone())
        .unwrap_or_else(|| worktree::branch_name(branch_prefix, &key));
    // True when the tree was created or reset for this run, false when the
    // task got its own earlier tree back as it was.
    let mut fresh_tree = false;
    // gc removes a tree only under the exclusive side of this gate, after it
    // read the task again (#282). This task is already `running`, so gc
    // leaves its tree alone from here on. No `.await` while it is held.
    // A task on a named branch holds the gate alone from its check of the
    // other trees on the branch until its own tree is on it: two tasks on
    // the same branch cannot both pass the check (#302).
    // The gate also locks a file beside the state db, so a separate `atr gc`
    // process waits here too (#554).
    // A finished task's own tree may still be on the branch: gc removes it
    // after the task's slot is released, a moment after this task could be
    // claimed. Let gc finish that first, so the check below sees the branch
    // as it will be (a tree that still holds undelivered work stays and
    // refuses the task, as before).
    if target.is_some() && ws_kind == crate::task::WorkspaceKind::Git {
        settle_branch_holders(db, cfg, repo, &key, &branch);
    }
    let tree_gate = if target.is_some() {
        worktree::tree_gate_exclusive(&cfg.state_db)
    } else {
        worktree::tree_gate_shared(&cfg.state_db)
    };
    let wt = match ws_kind {
        crate::task::WorkspaceKind::None => {
            worktree::ensure_none_workspace(&cfg.worktree_root, &key)?
        }
        crate::task::WorkspaceKind::Dir => {
            let path = if repo.as_os_str().is_empty() {
                anyhow::bail!("dir workspace for {key} has no path");
            } else {
                repo.clone()
            };
            worktree::ensure_dir_workspace(&path)?
        }
        crate::task::WorkspaceKind::Git => {
            if !worktree::is_git_repo(repo) && repo.as_os_str().is_empty() {
                anyhow::bail!("git workspace for {key} has no repo path");
            }
            // Compare arms get their own worktree (never a pool slot), and a
            // promoted compare parent keeps the winner's tree.
            // Never reuse an answer-only `_none` scratch path as a git tree.
            let own_tree = task.worktree.as_deref().filter(|w| {
                !task.compare_decision.is_empty()
                    && std::path::Path::new(w).exists()
                    && !worktree::is_none_workspace(std::path::Path::new(w))
            });
            if let Some(w) = own_tree {
                std::path::PathBuf::from(w)
            } else if task.role == crate::compare::ARM_ROLE {
                fresh_tree = !worktree::task_tree_exists(repo, &cfg.worktree_root, &key);
                worktree::ensure_worktree_on(repo, &cfg.worktree_root, &key, &branch, start_rev)?
            } else if cfg.cache.worktree_pool && target.is_none() {
                // A task on a named branch (#302) never takes a pool slot: the
                // branch is only ever checked out in that task's own tree.
                let existing_wt = task.worktree.as_deref().filter(|w| {
                    !w.is_empty() && !worktree::is_none_workspace(std::path::Path::new(w))
                });
                let inflight_keys: Vec<String> = crate::util::lock_or_recover(&run_state.inflight)
                    .keys()
                    .cloned()
                    .collect();
                let Some((slot, dest)) = prepare_pool_slot(
                    db,
                    &cfg.worktree_root,
                    repo,
                    &provider.name,
                    &key,
                    existing_wt.map(std::path::Path::new),
                    cfg.provider_pool_width(provider.max_parallel),
                    &inflight_keys,
                )?
                else {
                    // The dispatcher checks slots before the claim (#212), so
                    // this is a slot taken in between, or a shadow task. Same
                    // short pause before the next look.
                    tracing::info!("worktree slots full; waiting");
                    crate::util::lock_or_recover(&run_state.slot_wait).insert(
                        key.clone(),
                        crate::app::SlotWait {
                            next_check: std::time::Instant::now() + super::dispatch::SLOT_RECHECK,
                            reason: "worktree slots full".into(),
                        },
                    );
                    db.set_status(&key, "queued").or_log("db.set_status");
                    return Ok(None);
                };
                // Same task/session (stall retry, resume, fork, follow-up):
                // reuse the tree as-is, including detached HEAD. Reset only
                // when this slot is going to a different task.
                let mut keep = worktree::keep_pool_worktree_on(&dest, &branch, existing_wt);
                // The stored path only names the directory. Another task may
                // have been given the slot while this one rested, and reset
                // it for itself: the tree in it is then not this task's, and
                // it is reset like any slot that goes to a new task (#659).
                let taken = keep
                    .then(|| worktree::slot_taken_by_other(&dest, &key, &branch, branch_prefix))
                    .flatten();
                if let Some(other) = &taken {
                    tracing::warn!(
                        worktree = %dest.display(),
                        "worktree slot was reused since this task's last turn ({other}); resetting it for this task"
                    );
                    mark_progress_stale(db, cfg, task, &key)?;
                    // The reset saves uncommitted files. Commits left on
                    // HEAD and nowhere else get a ref too; a tree that
                    // cannot be read is not reset.
                    let saved = worktree::save_slot_head(&dest, other.key()).map_err(|e| {
                        e.context(format!(
                            "could not save what was left in {} ({other}); not resetting the slot",
                            dest.display()
                        ))
                    })?;
                    if let Some(r) = saved {
                        tracing::warn!(leftover_ref = %r, "saved the commits left in the slot before the reset (git log {r})");
                    }
                    keep = false;
                }
                // The task comes back to its own slot and gc removed the
                // idle tree meanwhile, or another task took the slot:
                // continue on the task's branch.
                let own_slot_gone = !keep
                    && (!dest.exists() || taken.is_some())
                    && existing_wt
                        .is_some_and(|w| crate::config::paths_eq(std::path::Path::new(w), &dest));
                let resume = own_slot_gone
                    .then(|| resume_branch(db, repo, branch_prefix, &key, start_rev, base_branch))
                    .flatten();
                fresh_tree = !keep && resume.is_none();
                worktree::acquire_pool_worktree_on(
                    repo,
                    &cfg.worktree_root,
                    &provider.name,
                    slot,
                    &key,
                    &branch,
                    resume.as_deref().unwrap_or(start_rev),
                    !keep,
                    false,
                )?
            } else {
                let exists = worktree::task_tree_exists(repo, &cfg.worktree_root, &key);
                // gc removes the tree of a finished task (#282). The branch
                // stays, and a follow-up continues there. A task on a named
                // branch starts again at that branch's tip on origin.
                let resume = (!exists && target.is_none())
                    .then(|| resume_branch(db, repo, branch_prefix, &key, start_rev, base_branch))
                    .flatten();
                fresh_tree = !exists && resume.is_none();
                if target.is_some() {
                    let own = worktree::task_tree_path(repo, &cfg.worktree_root, &key);
                    claim_named_branch(db, cfg, repo, &key, &branch, &own)?;
                }
                worktree::ensure_worktree_on(
                    repo,
                    &cfg.worktree_root,
                    &key,
                    &branch,
                    resume.as_deref().unwrap_or(start_rev),
                )?
            }
        }
    };
    if let Some(t) = target.as_ref() {
        // On record before the gate opens: the next task's check of the
        // branch must see this tree as a running task's, not an idle one.
        db.set_worktree(&key, &wt.display().to_string())?;
        worktree::record_task_branch(&wt, &key, &t.branch)?;
        // A kept tree may have been detached by another task on the branch,
        // or be behind what was pushed since: back on the branch at the tip.
        if let Some(tip) = branch_tip.as_deref() {
            if !fresh_tree && worktree::align_named_branch(&wt, &t.branch, tip)? {
                tracing::info!(branch = %t.branch, head = %tip, "kept tree moved to the tip of its branch on origin");
            }
            // Every run starts at the tip it fetched: what earlier turns
            // pushed is on origin and not this run's work (no-op, delivery,
            // protect_tests). Without the note they would count, so a
            // failure here fails the run.
            worktree::record_proof_start(repo, &key, tip)
                .map_err(|e| e.context("record the start commit of the named branch"))?;
        }
    }
    // A review lane (#356) got its kept tree back for a follow-up after a
    // new push: it reviews the new pull request head, not the old one.
    if let Some(head) = pr_head.as_deref() {
        if !fresh_tree
            && crate::slots::is_review_lane(task)
            && worktree::resolve_commit(&wt, "HEAD").as_deref() != Some(head)
        {
            worktree::reset_read_only_tree(&wt, head)
                .map_err(|e| e.context("reset the review tree to the pull request head"))?;
            fresh_tree = true;
            tracing::info!(head = %head, "review lane: kept tree reset to the new pull request head");
        }
    }
    let kept_start =
        settle_kept_proof_tree(db, prep, resolved, &key, &wt, &branch, &mut fresh_tree)?;
    drop(tree_gate);

    Ok(Some(AcquiredWorktree {
        wt,
        branch,
        fresh_tree,
        kept_start,
    }))
}

fn finalize_workspace_setup(
    db: &Db,
    key: &str,
    prep: &mut PreparedTask,
    resolved: &ResolvedTarget,
    acquired: AcquiredWorktree,
) -> Result<PreparedWorkspace> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let stages = &mut prep.stages;
    let provider = &prep.provider;
    let task = &prep.task;
    let ws_kind = resolved.ws_kind;
    let repo = &resolved.repo;
    let start_rev = &resolved.start_rev;
    let pr_head = &resolved.pr_head;
    let branch_tip = &resolved.branch_tip;
    let AcquiredWorktree {
        wt,
        branch,
        fresh_tree,
        kept_start,
    } = acquired;
    if ws_kind == crate::task::WorkspaceKind::Git {
        if fresh_tree {
            // `protect_tests` compares with the commit the tree started at.
            // For a pull request head that is not the base branch, so it is
            // written down; a tree reset to anything else drops the old note.
            // A task on a named branch starts at that branch's tip: the
            // same note, so verify and the no-op check see only its commits.
            // The named branch wins: its tip is where the tree was made.
            match branch_tip.as_deref().or(pr_head.as_deref()) {
                Some(head) => {
                    // A note an earlier start left would name another
                    // commit than the tree is at: verify must not compare
                    // with it, so a note that can be neither moved nor
                    // removed stops the run.
                    let noted = worktree::set_proof_start(repo, &key, head)
                        .map_err(|e| e.context("record the start commit; not starting the run"))?;
                    if !noted {
                        tracing::warn!(head = %head, "no start commit on record, protect_tests compares with the base branch");
                    }
                    if branch_tip.is_some() {
                        tracing::info!(branch = %branch, head = %head, "task starts at the tip of its branch on origin");
                    } else {
                        tracing::info!(head = %head, "proof lane starts at the pull request head");
                    }
                }
                None => worktree::clear_proof_start(repo, &key),
            }
        } else {
            // A kept tree (the task's pool slot or its own tree from an
            // earlier turn) is not reset, but it needs the note as much as a
            // fresh one: without it `protect_tests` diffs against the base
            // branch and blames the pull request's own test edits (#404).
            // A named branch wrote its note above.
            if let (Some(head), Some(start)) = (pr_head.as_deref(), kept_start) {
                match start {
                    worktree::KeptStart::Noted(_) => {}
                    worktree::KeptStart::Recorded(sha) => {
                        tracing::info!(head = %sha, "proof lane starts at the pull request head (kept tree)");
                    }
                    // Reset to the head above; a stale note stopped the run.
                    worktree::KeptStart::OffPr(_) | worktree::KeptStart::Stale(_) => {}
                    // The tree holds the pull request; only the note failed.
                    // It is not reset: that could drop its commits.
                    worktree::KeptStart::Base(why) => {
                        tracing::warn!(head = %head, "proof lane: kept tree has no start commit, protect_tests compares with the base branch: {why}");
                    }
                }
            }
            if worktree::refresh_stale_index(&wt) {
                tracing::info!(
                worktree = %wt.display(),
                "index only held stale blobs of files equal to HEAD; refreshed it"
                );
            }
        }
    }
    let check_only_baseline = if task.check_only
        && ws_kind == crate::task::WorkspaceKind::Git
        && crate::worktree::is_git_repo(&wt)
    {
        let check_start_rev = worktree::baseline_rev(&wt, &key, start_rev);
        Some(crate::output::CheckOnlyBaseline::capture(
            &wt,
            &check_start_rev,
        ))
    } else {
        None
    };
    // Compare arms are hardened like shadow runs (no push, gh wrapper), but
    // in their own worktree config: they share the user's repo. A hub review
    // lane (#356) is read-only: no push from its tree either.
    let hardened =
        task.shadow || task.role == crate::compare::ARM_ROLE || crate::slots::is_review_lane(task);
    // Shadow runs and compare arms are compared afterwards; a review lane is
    // not, so it leaves no `shadow_results` row.
    let records_shadow = task.shadow || task.role == crate::compare::ARM_ROLE;
    if task.shadow {
        worktree::ensure_shadow_no_push(&wt)?;
    } else if hardened {
        worktree::ensure_worktree_no_push(&wt)?;
    }
    db.set_worktree(&key, &wt.display().to_string())?;
    if spawn_workspace_changed(task.worktree.as_deref(), &wt) {
        db.set_provider_session(&key, Some(&provider.name), None)
            .or_log("db.set_provider_session");
    }
    crate::intake::materialize_attachments(&cfg.state_db, &key, &wt)?;
    stages.mark("setup");
    if assistant {
        // #400: atr docs and skills the chat reads with its file tools.
        if let Err(e) = crate::telegram::knowledge::sync(&wt) {
            tracing::warn!("assistant knowledge pack: {e:#}");
        }
        // #402: the operator's local skills (off: only an old copy is removed).
        if let Err(e) = crate::assistant_skills::sync(cfg, &wt) {
            tracing::warn!("assistant local skills: {e:#}");
        }
    }

    stages.mark("knowledge");

    Ok(PreparedWorkspace {
        wt,
        check_only_baseline,
        hardened,
        records_shadow,
        proof_head: None,
    })
}

fn start_run_session(
    db: &Db,
    key: &str,
    prep: &mut PreparedTask,
    resolved: &ResolvedTarget,
) -> Result<Option<StartedSession>> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let stages = &mut prep.stages;
    let provider = &mut prep.provider;
    let task = &prep.task;
    let pending = &prep.pending;
    let entry = &resolved.entry;
    let repo = &resolved.repo;
    let prompt_override = entry.as_ref().and_then(|e| {
        if e.system_prompt_file.as_os_str().is_empty() {
            None
        } else {
            Some(e.system_prompt_file.as_path())
        }
    });
    // The stable prefix is built from the provider as configured: plan args
    // (grok `permission_mode = "plan"`) come after, so a plan run and a
    // normal run share the same prefix hash (#629).
    let mut prefix =
        crate::plan::stable_prefix_for_role(cfg, provider, &task.role, repo, prompt_override);
    if assistant {
        // telegram agent: name and persona stay in the stable prefix (no-op when off).
        crate::telegram::extend_assistant_prefix(cfg, &mut prefix);
    }
    let prefix_hash = prompt::hash_prefix(&prefix);
    // #400: a chat session idle past `session_max_idle`, or one whose stable
    // prefix changed, is not resumed. The turn starts a fresh session and
    // gets a short summary of the chat (below) instead.
    let mut assistant_fresh = false;
    if assistant {
        if let Some(sid) = db.task_session(&key, &provider.name)? {
            let idle = crate::telegram::turn::session_idle(
                db,
                &key,
                &provider.name,
                &sid,
                jiff::Timestamp::now(),
            );
            let prev_prefix = db.last_prefix_hash(&sid, &provider.name, 0)?;
            // #402 `/model`: a session started on another model is not
            // resumed (only when both models are named; a CLI default that a
            // run reported is not a change).
            let prev_model = db
                .last_session_run(&sid, &provider.name, 0)?
                .and_then(|r| r.model)
                .unwrap_or_default();
            let model_changed = !provider.model.is_empty()
                && !prev_model.is_empty()
                && prev_model != provider.model;
            if let Some(why) = crate::telegram::turn::stale_reason(
                idle,
                crate::telegram::turn::resume_window(
                    cfg.telegram.assistant.session_max_idle,
                    crate::cache_miss::effective_cache_lifetime(provider),
                ),
                prev_prefix.as_deref(),
                &prefix_hash,
            )
            .or_else(|| {
                model_changed.then(|| format!("model changed ({prev_model} -> {})", provider.model))
            }) {
                tracing::info!(
                    session = %sid,
                    reason = %why,
                    "assistant session is stale; starting a fresh one with a short chat summary"
                );
                db.set_provider_session(&key, Some(&provider.name), None)?;
                assistant_fresh = true;
            }
        }
    }
    stages.mark("session");

    // #673: the reply of an assistant run belongs to the bot it runs as,
    // recorded with the run itself.
    let run_bot = if assistant {
        cfg.telegram.active_bot.as_str()
    } else {
        ""
    };
    let run_id = match db.try_start_run_as(
        &key,
        &provider.name,
        &provider.model,
        cfg.provider_run_cap(provider.max_parallel),
        run_bot,
    )? {
        Some(id) => id,
        None => {
            tracing::info!("provider at limit; waiting");
            db.release_pool_slots(&key).or_log("db.release_pool_slots");
            db.set_status(&key, "queued").or_log("db.set_status");
            return Ok(None);
        }
    };
    let turn_id = db.start_turn(run_id, &key)?;
    let tested = resolved.pr_head.as_deref().or_else(|| {
        crate::hub::proof_lane_sha_token(&key)
            .is_some_and(|_| resolved.start_rev != resolved.base_branch)
            .then_some(resolved.start_rev.as_str())
    });
    let attempt = crate::proof_attempt::on_start(db, cfg, task, &provider.name, tested, run_id)?;
    let (mut session, new_session) = ensure_session(db, &key, provider)?;
    let fork_from = grok_fork_from(db, &key, provider, new_session, pending, session.as_deref())?;
    if let Some(old) = &fork_from {
        let new_id = new_session_uuid();
        session = Some(new_id.clone());
        db.set_provider_session(&key, Some(&provider.name), Some(&new_id))?;
        tracing::info!(from = %old, to = %new_id, "forked grok session");
    }
    if let Some(sid) = &session {
        db.set_run_session(run_id, sid)?;
        db.set_provider_session(&key, Some(&provider.name), Some(sid))?;
    } else {
        db.set_provider_session(&key, Some(&provider.name), None)?;
    }
    let ids: Vec<i64> = pending.iter().map(|m| m.id).collect();
    db.mark_consumed(&ids, run_id)?;

    if let Some(sid) = session.as_deref() {
        if let Ok(Some(prev)) = db.last_prefix_hash(sid, &provider.name, run_id) {
            if prev != prefix_hash {
                tracing::warn!(
                    session = %sid,
                    old = %prev,
                    new = %prefix_hash,
                    "cache prefix hash changed for this session; prompt cache will miss"
                );
            }
        }
    }
    db.set_run_prefix_hash(run_id, &prefix_hash)
        .or_log("db.set_run_prefix_hash");
    let cache_sig = crate::cache_miss::RequestSignature::from_run(provider, &prefix_hash);
    db.set_run_cache_sig(run_id, &cache_sig.to_json_string())
        .or_log("db.set_run_cache_sig");
    let run_started_ts = db
        .run_by_id(run_id)
        .ok()
        .flatten()
        .and_then(|r| crate::rfc3339::parse(&r.started))
        .unwrap_or_else(jiff::Timestamp::now);
    let prior_session_run = session.as_deref().and_then(|sid| {
        db.last_session_run(sid, &provider.name, run_id)
            .ok()
            .flatten()
    });
    let prior_warm_ping = match (session.as_deref(), prior_session_run.as_ref()) {
        (Some(sid), Some(prev)) => db
            .last_warm_keepwarm_ping(&key, &provider.name, sid, &prev.ended)
            .ok()
            .flatten(),
        _ => None,
    };
    let session_idle = prior_session_run.as_ref().and_then(|prev| {
        let prev_ended = crate::rfc3339::parse(&prev.ended)?;
        let warm_at = prior_warm_ping
            .as_deref()
            .and_then(crate::rfc3339::parse)
            .map_or(prev_ended, |p| p.max(prev_ended));
        std::time::Duration::try_from(run_started_ts.duration_since(warm_at)).ok()
    });
    let previous_sig = prior_session_run.as_ref().and_then(|prev| {
        prev.cache_sig
            .as_deref()
            .and_then(crate::cache_miss::RequestSignature::from_json_str)
            .or_else(|| {
                crate::cache_miss::RequestSignature::fallback_from_legacy(
                    &cache_sig,
                    prev.model.as_deref(),
                    prev.prefix_hash.as_deref(),
                )
            })
    });

    Ok(Some(StartedSession {
        attempt,
        prefix,
        assistant_fresh,
        run_id,
        turn_id,
        session,
        new_session,
        fork_from,
        cache_sig,
        session_idle,
        previous_sig,
    }))
}

async fn build_run_prompt(
    shared: &Arc<Shared>,
    key: &str,
    prep: &mut PreparedTask,
    resolved: &ResolvedTarget,
    ws: &PreparedWorkspace,
    sess: &StartedSession,
) -> Result<BuiltPrompt> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let stages = &mut prep.stages;
    let provider = &prep.provider;
    let task = &prep.task;
    let pending = std::mem::take(&mut prep.pending);
    let entry = &resolved.entry;
    let ws_kind = resolved.ws_kind;
    let output_kind = resolved.output_kind;
    let repo = &resolved.repo;
    let pr_head = &resolved.pr_head;
    let proof_settings = &resolved.proof_settings;
    let preflight_build = &resolved.preflight_build;
    let target = &resolved.target;
    let wt = &ws.wt;
    let prefix = &sess.prefix;
    let assistant_fresh = sess.assistant_fresh;
    let run_id = sess.run_id;
    let session = &sess.session;
    let new_session = sess.new_session;
    // A GitHub comment goes in fenced and labelled untrusted (#310).
    let mut bodies: Vec<String> = pending
        .into_iter()
        .map(|m| prompt::message_body(&m.source, m.body))
        .collect();
    let prior: Vec<_> = shared
        .db
        .list_runs(Some(&key))?
        .into_iter()
        .filter(|r| r.id != run_id)
        .collect();
    if let Some(preamble) = prompt::turn_preamble(prior.last().and_then(|r| r.outcome.as_deref())) {
        bodies.insert(0, preamble.to_string());
    }
    let switching = prior
        .last()
        .map(|r| r.provider != provider.name)
        .unwrap_or(false);
    let cannot_resume = !prior.is_empty() && (new_session || session.is_none());
    // #686: a proof lane that starts over. A brief written for its earlier
    // attempt is not used, and neither are that attempt's notes.
    let starts_over = sess
        .attempt
        .as_ref()
        .filter(|a| a.is_rerun() && prior.last().is_some_and(|r| r.id <= a.after_run));
    let old_notes = sess.attempt.as_ref().is_some_and(|a| {
        a.notes_left
            && (ws_kind == crate::task::WorkspaceKind::Dir
                || crate::proof_attempt::set_notes_aside(&shared.db, &key, a, wt)
                    .inspect_err(|e| tracing::warn!("proof lane: old notes not moved: {e:#}"))
                    .is_err())
    });
    let pending_h = task
        .handoff
        .as_deref()
        .filter(|s| !s.is_empty() && starts_over.is_none());
    let handoff_text = if assistant {
        // A chat starting a fresh CLI session (stale session, provider
        // switch, lost session) gets a short summary of the chat, not a
        // worktree handoff brief (#400).
        if switching || cannot_resume || assistant_fresh {
            crate::telegram::turn::context_summary(&shared.db, &key, run_id)
        } else {
            None
        }
    } else if crate::handoff::needs_handoff(pending_h, switching, cannot_resume) {
        if let Some(existing) = pending_h {
            Some(existing.to_string())
        } else {
            let last = prior.last();
            crate::util::blocking_here(|| {
                crate::handoff::build_for_switch(
                    cfg,
                    &shared.db,
                    &key,
                    task,
                    wt,
                    last.map(|r| r.provider.as_str()).unwrap_or("unknown"),
                    last.and_then(|r| r.outcome.as_deref()).unwrap_or("unknown"),
                    None,
                    last.map(|r| r.id),
                )
                .ok()
            })
        }
    } else {
        None
    };
    stages.mark("summary");
    if let Some(h) = &handoff_text {
        shared
            .db
            .set_run_handoff(run_id, h)
            .or_log("db.set_run_handoff");
    }
    let dir_workspace = ws_kind == crate::task::WorkspaceKind::Dir;
    let files_dir = runner::runtime_files_dir(&cfg.state_db, &key, wt, dir_workspace);
    let checklist = if cfg.checklist.enabled && !dir_workspace && !old_notes {
        crate::checklist::load(wt, cfg.checklist.max_bytes)
    } else {
        None
    };
    let resume_delta = !new_session && session.is_some() && !switching && !cannot_resume;
    let repo_label = prompt::repo_label(entry.as_ref().map(|e| e.github.as_str()), repo, wt);
    // A plugin-mode Grok turn goes over `grok agent stdio`, which takes no
    // `--rules`: it gets the full prompt, prefix included (#625).
    let has_slot = crate::providers::has_system_prompt_slot(provider)
        && !runner::uses_grok_stdio(cfg, provider, new_session, sess.fork_from.as_deref());
    // #310: a proof/test lane runs under a standing approval. Its first
    // prompt says so, and so does a resumed turn that brings a comment.
    // Credit carry-over (#504): what earlier runs on this head and Dev
    // Client build already passed, and the file this run reports to.
    let run_credit = begin_run_proof_credit(
        &shared.db,
        &key,
        cfg,
        assistant,
        task,
        proof_settings.as_ref(),
        preflight_build.as_deref(),
        repo,
        wt,
        pr_head.as_deref(),
        &files_dir,
        resume_delta,
    )
    .await;
    let preauth = (!assistant && crate::slots::is_proof_lane(cfg, task)).then(|| {
        let app = cfg.is_app_checkout(&repo.display().to_string())
            || entry.as_ref().is_some_and(|e| {
                cfg.proof.is_app_repo(&e.github) || cfg.proof.is_app_repo(&e.name)
            });
        prompt::proof_preauth(app.then_some(cfg.proof.standing_approval.as_str()))
    });
    if resume_delta {
        let comment = bodies.iter().position(|b| prompt::is_untrusted_comment(b));
        if let (Some(note), Some(at)) = (&preauth, comment) {
            bodies.insert(at, note.clone());
        }
    }
    let mut rendered = if resume_delta {
        prompt::render_resume(&bodies, handoff_text.as_deref())
    } else if has_slot {
        prompt::render_variable(
            &key,
            wt,
            &repo_label,
            task.issue,
            &cfg.shell_command_timeout_raw,
            handoff_text.as_deref(),
            &bodies,
            task.shadow,
            cfg.checklist.enabled && !assistant,
            checklist.as_deref(),
        )
    } else {
        prompt::render(
            prefix,
            &key,
            wt,
            &repo_label,
            task.issue,
            &cfg.shell_command_timeout_raw,
            handoff_text.as_deref(),
            &bodies,
            task.shadow,
            cfg.checklist.enabled && !assistant,
            checklist.as_deref(),
        )
    };
    if !resume_delta {
        if let Some(note) =
            crate::task::workspace_note(ws_kind, &wt.display().to_string(), output_kind)
        {
            rendered = crate::task::insert_before_messages(&rendered, &note);
        }
        if !assistant {
            if let Some(t) = target.as_ref().filter(|t| t.is_existing_pr()) {
                if let Some(pr_num) = t.pr_number {
                    let note = prompt::code_pr_note(&t.branch, pr_num);
                    rendered = crate::task::insert_before_messages(&rendered, &note);
                }
            }
        }
        if task.check_only && task.role != "plan" {
            rendered =
                crate::task::insert_before_messages(&rendered, crate::task::check_only_note());
        }
        if let Some(block) = crate::proof_scope::injection_for_task(
            cfg,
            task,
            run_credit.as_ref().and_then(|c| c.fixed_loops()),
        ) {
            rendered = crate::task::insert_before_messages(&rendered, &block);
        }
        if let Some(rc) = &run_credit {
            let block = crate::proof_credit::prompt_block(&rc.file, rc.carried.as_ref());
            rendered = crate::task::insert_before_messages(&rendered, &block);
        }
        if let Some(note) = &preauth {
            rendered = crate::task::insert_before_messages(&rendered, note);
        }
        // Repo lessons go in the per-task tail (never the cached prefix), on
        // first runs only, and never for plan/review/reflect or the assistant.
        if let Some((block, ids)) = crate::lessons::block_for_task(
            cfg,
            &shared.db,
            task,
            assistant,
            ws_kind == crate::task::WorkspaceKind::Git,
        ) {
            rendered = crate::task::insert_before_messages(&rendered, &block);
            shared
                .db
                .record_lessons_injected(run_id, &ids)
                .or_log("db.record_lessons_injected");
        }
    }
    if assistant && !resume_delta {
        // #400: a fresh chat session pulls the shared brain (background).
        crate::tgagent::on_session_start(cfg);
    }
    // telegram agent: memory and live status go after VARIABLE_MARKER (no-op when off).
    if assistant && cfg.telegram.agent.enabled {
        let tail = crate::tgagent::variable_tail(shared, cfg, &key);
        if !tail.is_empty() {
            if resume_delta {
                if !rendered.ends_with('\n') {
                    rendered.push('\n');
                }
                rendered.push_str(&tail);
                rendered.push('\n');
            } else {
                rendered = crate::task::insert_before_messages(&rendered, &tail);
            }
        }
    }
    // Items (#402): the open items, after VARIABLE_MARKER, only while on.
    if assistant && cfg.telegram.items.enabled {
        let origin = crate::telegram::item_origin_of_session(&key).unwrap_or_default();
        let block = crate::items::prompt_block(&shared.db, &cfg.telegram.active_bot, &origin);
        if !block.is_empty() {
            if resume_delta {
                if !rendered.ends_with('\n') {
                    rendered.push('\n');
                }
                rendered.push_str(&block);
                rendered.push('\n');
            } else {
                rendered = crate::task::insert_before_messages(&rendered, &block);
            }
        }
    }
    stages.mark("prompt");
    let mut doctor_source = "";
    if assistant {
        let (snapshot, source) = crate::telegram::assistant_snapshot_timed(
            shared,
            Some((&key, session.as_deref().filter(|_| resume_delta))),
        )
        .await;
        doctor_source = source;
        rendered.push('\n');
        rendered.push_str(&snapshot);
    }
    stages.mark("snapshot");
    if task.role == "plan" {
        rendered = crate::plan::plan_prompt(&rendered);
    }
    shared.db.set_handoff(&key, None).or_log("db.set_handoff");

    Ok(BuiltPrompt {
        prior,
        dir_workspace,
        files_dir,
        resume_delta,
        has_slot,
        run_credit,
        rendered,
        doctor_source,
    })
}

#[allow(clippy::too_many_arguments)]
async fn begin_run_proof_credit(
    db: &Db,
    key: &str,
    cfg: &Config,
    assistant: bool,
    task: &crate::db::Task,
    proof_settings: Option<&crate::config::ProofRepo>,
    preflight_build: Option<&str>,
    repo: &std::path::Path,
    wt: &std::path::Path,
    pr_head: Option<&str>,
    files_dir: &std::path::Path,
    resume_delta: bool,
) -> Option<crate::proof_credit::RunCredit> {
    let settings = proof_settings.filter(|s| {
        s.carry_over
            && !assistant
            && !task.shadow
            && !cfg.dry_run
            && crate::proof_scope::is_scoped(task)
    })?;
    let lane = crate::proof_preflight::lane_for(task);
    let build = match (preflight_build, settings.dev_client_for(lane)) {
        (Some(b), _) => Some(b.to_string()),
        (None, Some(id)) => {
            let id = id.to_string();
            crate::util::spawn_blocking_in_span(move || {
                crate::proof_preflight::build(&crate::proof_preflight::HostProbe, lane, &id)
            })
            .await
            .unwrap_or(None)
        }
        (None, None) => None,
    };
    let head = crate::util::blocking_here(|| {
        crate::hub::proof_lane_sha_token(key)
            .and_then(|t| worktree::resolve_commit(wt, t))
            .or_else(|| worktree::proof_start(wt, key))
            .or_else(|| pr_head.map(str::to_string))
            .or_else(|| worktree::resolve_commit(wt, "HEAD"))
    });
    let repo_str = repo.display().to_string();
    let repo_id = crate::proof_scope::github_slug(cfg, &repo_str)
        .unwrap_or_else(|| crate::proof_scope::repo_basename(&repo_str));
    let scope =
        crate::proof_scope::load_scope(task.repo.as_deref(), cfg.proof.scope_file.as_deref());
    crate::proof_credit::begin(
        db,
        crate::proof_credit::BeginIn {
            task_key: key,
            repo_id: &repo_id,
            lane,
            head: head.as_deref(),
            build: build.as_deref(),
            files_dir,
            rule: crate::proof_scope::LoopRule::new(&cfg.proof, &scope),
            suite: scope.suite.clone(),
            resume: resume_delta,
        },
    )
}

#[allow(clippy::too_many_arguments)]
async fn launch_and_run_cli(
    shared: &Arc<Shared>,
    key: &str,
    prep: &mut PreparedTask,
    resolved: &ResolvedTarget,
    ws: &PreparedWorkspace,
    sess: &StartedSession,
    built: BuiltPrompt,
    proof_stop_grace: Duration,
    proof_poll_interval: Duration,
) -> Result<RunExecution> {
    let key = key.to_string();
    // #665: after the plan or review args are in, so their own
    // `--max-turns` is lowered too. A spend that cannot be read does not
    // start the CLI: the run ends `budget_exceeded` (#667).
    let limits = super::kill::limits_for(&prep.cfg, &prep.task, &prep.provider);
    let guard = match limits.as_ref() {
        Some(l) => super::kill::prepare_run(&shared.db, &key, l, &mut prep.provider)
            .map_err(|e| Box::new(super::kill::spend_unreadable(&format!("{e:#}")))),
        None => Ok(None),
    };
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let stages = &mut prep.stages;
    let provider = &prep.provider;
    let task = &prep.task;
    let ws_kind = resolved.ws_kind;
    let repo = &resolved.repo;
    let proof_settings = &resolved.proof_settings;
    let wt = &ws.wt;
    let hardened = ws.hardened;
    let prefix = &sess.prefix;
    let run_id = sess.run_id;
    let turn_id = sess.turn_id;
    let session = &sess.session;
    let new_session = sess.new_session;
    let fork_from = &sess.fork_from;
    let BuiltPrompt {
        prior,
        dir_workspace,
        files_dir,
        resume_delta,
        has_slot,
        run_credit,
        rendered,
        doctor_source,
    } = built;
    // The entry the dispatcher made for this claim keeps its `kill` cell:
    // that cell is how this run removes its own entry and only its own
    // (`Shared::release_inflight`, #486). A run started without one (tests
    // call `run_claimed` directly) owns the entry it makes here.
    let mut own_entry = None;
    let pid_slot = {
        let mut map = crate::util::lock_or_recover(&shared.run.inflight);
        if let Some(slot) = map.get_mut(&key) {
            slot.run_id = run_id;
            slot.provider = provider.name.clone();
            slot.shadow = task.shadow;
            slot.kill.clone()
        } else {
            let kill = Arc::new(Mutex::new(None));
            map.insert(
                key.clone(),
                InFlight {
                    provider: provider.name.clone(),
                    pid: 0,
                    run_id,
                    kill: kill.clone(),
                    shadow: task.shadow,
                },
            );
            own_entry = Some(InflightSlot {
                shared: shared.clone(),
                key: key.clone(),
                kill: kill.clone(),
            });
            kill
        }
    };
    // #667: a Grok run is charged its whole turn cap before it starts, so a
    // run that shutdown or a cancel cuts short still counts. A spend that
    // cannot be read, or a charge that cannot be stored, starts no CLI.
    let guard = guard.and_then(|g| {
        if let Some(l) = limits.as_ref() {
            let stdio = runner::uses_grok_stdio(cfg, provider, new_session, fork_from.as_deref());
            super::kill::charge_grok_turns(&shared.db, run_id, l, provider, stdio)
                .map_err(|e| Box::new(super::kill::charge_unstored(&format!("{e:#}"))))?;
        }
        Ok(g)
    });
    let guard = match guard {
        Ok(g) => g,
        Err(stopped) => {
            tracing::warn!(task = %key, run_id, "kill-switch: {}; the CLI is not started", stopped.snippet);
            return Ok(RunExecution {
                credit_record: None,
                result: Ok(*stopped),
                pid_slot,
                _own_entry: own_entry,
                main_guard: None,
                pre_run_tests: None,
                prior,
                resume_delta,
            });
        }
    };

    notify_run(
        shared,
        cfg,
        notify::Event::Start,
        &format!("start {key} provider={}", provider.name),
        task,
    );

    let path_prepend = {
        let wrapper = cfg.telegram.deny.wrapper && crate::deny::applies(cfg, task);
        if hardened || wrapper {
            let bin = if hardened {
                let bin = wt.join(".atr").join("bin");
                crate::shadow::write_gh_wrapper(&bin).ok();
                bin
            } else {
                crate::deny::wrapper_dir(&cfg.state_db)
            };
            if wrapper {
                crate::deny::write_wrappers(&bin, &cfg.telegram.deny.protected_branches)
                    .or_log("deny.write_wrappers");
            }
            Some(bin)
        } else {
            None
        }
    };
    // Grok Build keeps the first turn's `--rules` in the session's stored
    // system message and replays it on `-r`, and a `--fork-session` copies it
    // (#625, checked with a live two-turn run on Grok Build 1.0.116: the
    // rules were followed and the cached prefix held on resume; `--rules`
    // given again on `-r` is ignored). So a resumed or forked turn sends no
    // system prompt, like every other kind.
    let attach_system = !resume_delta && has_slot;
    // #628: OpenCode attaches from one path per provider and prefix
    // content, never from the pool slot or the task's folder.
    let sys_path = if attach_system {
        Some(runner::write_attach_prefix(
            &cfg.state_db,
            provider,
            &files_dir,
            prefix,
        )?)
    } else {
        None
    };
    // Snapshot the main checkout so a run that escapes its worktree is
    // caught, whatever the agent's own sandboxing did. A no-shell provider's
    // result is then withheld; a provider with a shell only gets a warning.
    let main_guard =
        if ws_kind == crate::task::WorkspaceKind::Git && !assistant && !task.shadow && repo != wt {
            crate::util::blocking_here(|| crate::output::main_checkout_snapshot(repo))
        } else {
            None
        };
    let liveness_paths = if assistant {
        Vec::new()
    } else {
        cfg.liveness_paths_for(task)
    };
    let pre_run_tests = if !assistant
        && !task.check_only
        && ws_kind == crate::task::WorkspaceKind::Git
        && is_cap_same_session_retry(resume_delta, &prior, &provider.name, session.as_deref())
    {
        let vrepo = crate::verify::workspace_repo(task, repo, wt);
        if cfg.verify.enabled
            && !cfg.dry_run
            && !crate::verify::commands_for(cfg, vrepo, wt).is_empty()
            && !crate::verify::skip_protect(&cfg.verify, task)
        {
            let globs = crate::verify::test_globs_for(cfg, vrepo, wt);
            Some(crate::util::blocking_here(|| {
                crate::verify::PreRunTestSnapshot::capture(wt, globs)
            }))
        } else {
            None
        }
    } else {
        None
    };
    if crate::swarm::eligible_for_swarm(cfg, task, ws_kind) {
        shared
            .caches
            .swarm
            .register_run(&shared.db, &key, repo, wt, run_id, provider);
    }
    // An iOS proof lane: note which simulators were up before it, so the
    // idle shutdown only takes down what this lane boots (`simidle`).
    let sim_lane = crate::simidle::lane_begin(shared, cfg, task).await;
    // An Android proof lane: the same for the emulators (`emuidle`).
    let emu_lane = crate::emuidle::lane_begin(shared, cfg, task).await;
    stages.mark("launch");
    if assistant {
        tracing::info!(
            run_id,
            fresh_session = !resume_delta,
            doctor = doctor_source,
            stages = %stages.line(),
            "assistant turn: prompt ready, starting the CLI"
        );
    }
    let cli_started = std::time::Instant::now();
    let result = runner::run_cli_with_options(
        &shared.db,
        cfg,
        provider,
        wt,
        &rendered,
        session.as_deref(),
        new_session,
        run_id,
        turn_id,
        &key,
        pid_slot.clone(),
        path_prepend.as_deref(),
        fork_from.as_deref(),
        sys_path.as_deref(),
        dir_workspace,
        &files_dir,
        &liveness_paths,
        Duration::from_secs(120),
        proof_stop_grace,
        proof_poll_interval,
        if crate::swarm::eligible_for_swarm(cfg, task, ws_kind) {
            Some(shared.caches.swarm.clone())
        } else {
            None
        },
        guard,
    )
    .await;
    if let (Some(_), Err(e)) = (limits.as_ref(), result.as_ref()) {
        super::kill::uncharge_unspawned(&shared.db, run_id, e);
    }
    if assistant {
        tracing::info!(
            run_id,
            cli_ms = cli_started.elapsed().as_millis() as u64,
            since_claim_ms = (stages.total() + cli_started.elapsed()).as_millis() as u64,
            "assistant turn: CLI ended"
        );
    }
    crate::simidle::lane_end(shared, sim_lane).await;
    crate::emuidle::lane_end(shared, emu_lane).await;
    let credit_record = run_credit.as_ref().map(|rc| rc.record_key.clone());
    if let Some(rc) = run_credit {
        // Whatever the outcome: a stalled or failed run keeps what passed.
        let lane = crate::proof_preflight::lane_for(task);
        let id = proof_settings
            .as_ref()
            .and_then(|s| s.dev_client_for(lane))
            .unwrap_or_default()
            .to_string();
        let (s2, k2) = (shared.clone(), key.clone());
        let _ = crate::util::spawn_blocking_in_span(move || {
            let build_now =
                crate::proof_preflight::build(&crate::proof_preflight::HostProbe, lane, &id);
            let passed = crate::lane_verdict::parse(&crate::output::last_text(&s2.db, &k2))
                .is_some_and(|(v, _)| v == crate::lane_verdict::Verdict::Pass);
            crate::proof_credit::finish(&s2.db, &rc, &k2, run_id, build_now.as_deref(), passed);
        })
        .await;
    }

    Ok(RunExecution {
        credit_record,
        result,
        pid_slot,
        _own_entry: own_entry,
        main_guard,
        pre_run_tests,
        prior,
        resume_delta,
    })
}

async fn handle_early_run_end(
    shared: &Arc<Shared>,
    key: &str,
    prep: &PreparedTask,
    ws: &PreparedWorkspace,
    sess: &StartedSession,
    pid_slot: &Arc<Mutex<Option<u32>>>,
    result: Result<runner::RunResult>,
) -> Result<Option<runner::RunResult>> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let provider = &prep.provider;
    let task = &prep.task;
    let wt = &ws.wt;
    let records_shadow = ws.records_shadow;
    let run_id = sess.run_id;
    let turn_id = sess.turn_id;
    let session = &sess.session;
    let new_session = sess.new_session;
    if shared.db.run_outcome(run_id)?.as_deref() == Some("restarted") {
        // `atr serve` is stopping. It ended this run and queued the task
        // again before it killed the CLI (`scheduler::stop_runs`, #292), so
        // the dead CLI is not a failed run: no failover, no cooldown, no
        // notify, and the task keeps the status the stop gave it.
        if let Some(sid) = result.as_ref().ok().and_then(|r| r.session_id.clone()) {
            shared
                .db
                .set_provider_session(&key, Some(&provider.name), Some(&sid))
                .or_log("db.set_provider_session");
        }
        shared
            .db
            .finish_turn(turn_id, "interrupted")
            .or_log("db.finish_turn");
        tracing::info!(
            run = run_id,
            "run ended by the stop of atr serve; the task is queued and resumes at the next start"
        );
        return Ok(None);
    }

    if shared.db.run_outcome(run_id)?.as_deref() == Some("interrupted") {
        let reported = result.as_ref().ok().and_then(|r| r.session_id.clone());
        if let Some(sid) = &reported {
            shared
                .db
                .set_provider_session(&key, Some(&provider.name), Some(sid))
                .or_log("db.set_provider_session");
        }
        let resumable =
            interrupted_session_resumable(reported.as_deref(), session.as_deref(), new_session);
        if !resumable {
            // Nothing to resume: forget the session and hand this run's
            // messages to the next (fresh) run together with the new ones.
            shared
                .db
                .set_provider_session(&key, Some(&provider.name), None)
                .or_log("db.set_provider_session");
            shared.db.unconsume_run(run_id)?;
        }
        shared
            .db
            .finish_turn(turn_id, "interrupted")
            .or_log("db.finish_turn");
        let next = if shared.db.pending_messages(&key)?.is_empty() {
            "waiting"
        } else {
            "queued"
        };
        shared.db.set_status(&key, next)?;
        tracing::info!(resumable, next, "run interrupted; no provider cooldown");
        shared.run.kick.notify_waiters();
        return Ok(None);
    }

    if shared.db.run_outcome(run_id)?.as_deref() == Some("cancelled") {
        shared
            .db
            .finish_turn(turn_id, "cancelled")
            .or_log("db.finish_turn");
        if let Ok(r) = &result {
            if let Some(sid) = &r.session_id {
                shared
                    .db
                    .set_provider_session(&key, Some(&provider.name), Some(sid))
                    .or_log("db.set_provider_session");
            }
        }
        tracing::info!("run was force-cancelled; no provider cooldown");
        if assistant {
            shared.release_inflight(&key, pid_slot);
            shared.run.kick.notify_waiters();
            let sh = Arc::clone(shared);
            let k = key.clone();
            let _ = crate::util::spawn_blocking_in_span(move || {
                crate::telegram::deliver_assistant_result(&sh, &k, run_id, "cancelled");
            })
            .await;
        }
        return Ok(None);
    }

    let result = match result {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("cli: {e:#}");
            shared.db.finish_run(run_id, "unavailable", None)?;
            shared.db.finish_turn(turn_id, "unavailable")?;
            shared.db.unconsume_run(run_id)?;
            shared.db.set_cooldown(
                &provider.name,
                &cooldown_rfc3339(provider.health.unhealthy_cooldown),
            )?;
            notify_run(
                shared,
                cfg,
                notify::Event::Fallback,
                &format!("fallback {key} {} (spawn)", provider.name),
                task,
            );
            if records_shadow {
                crate::util::blocking_here(|| {
                    crate::shadow::record_after_run(
                        cfg,
                        &shared.db,
                        &key,
                        wt,
                        &provider.name,
                        run_id,
                        "unavailable",
                        &crate::providers::UsageNumbers::default(),
                    )
                })
                .or_log("shadow.record_after_run");
            }
            let result = runner::RunResult {
                outcome: "unavailable".into(),
                exit_code: None,
                session_id: None,
                usage: crate::providers::UsageNumbers::default(),
                usage_raw: Vec::new(),
                snippet: format!("{e:#}"),
                classified: Some(ErrorClass::Unavailable),
                stderr: String::new(),
            };
            handle_failover(shared, cfg, &key, provider, &result, run_id, wt).await?;
            if assistant {
                let requeued = shared
                    .db
                    .get_task(&key)?
                    .is_some_and(|t| t.status == "queued");
                // See the end of this function: a requeued turn keeps its
                // in-flight entry until its slot drops.
                if !requeued {
                    shared.release_inflight(&key, pid_slot);
                }
                shared.run.kick.notify_waiters();
                let sh = Arc::clone(shared);
                let k = key.clone();
                let pname = provider.name.clone();
                let _ = crate::util::spawn_blocking_in_span(move || {
                    if requeued {
                        crate::telegram::assistant_retrying(&sh, &k, &pname, "unavailable");
                    } else {
                        crate::telegram::deliver_assistant_result(&sh, &k, run_id, "unavailable");
                    }
                })
                .await;
            }
            shared.run.kick.notify_waiters();
            return Ok(None);
        }
    };

    Ok(Some(result))
}

/// #686: a proof lane that was to run again and only repeated a verdict did
/// not succeed. The run ends `proof_not_rerun` with the reason as its text,
/// and carried credit is dropped, so the next try runs every flow.
fn refuse_restated_verdict(
    db: &Db,
    prep: &PreparedTask,
    ws: &PreparedWorkspace,
    sess: &StartedSession,
    credit_record: Option<&str>,
    result: &mut runner::RunResult,
) {
    let Some(attempt) = sess
        .attempt
        .as_ref()
        .filter(|_| result.outcome == "success")
    else {
        return;
    };
    let (cfg, task) = (&prep.cfg, &prep.task);
    let why = crate::util::blocking_here(|| {
        let text = crate::output::last_text(db, &task.key);
        crate::proof_attempt::missing_suite(db, cfg, task, attempt, &ws.wt, &text)
    });
    if let Some(why) = why {
        tracing::warn!(
            run = sess.run_id,
            "{}",
            crate::status::first_line(&why, 300)
        );
        if let Some(record) = credit_record {
            crate::proof_credit::drop_record(db, record);
        }
        crate::lane_result::forget(db, &task.key);
        result.outcome = crate::config::PROOF_NOT_RERUN_OUTCOME.into();
        result.snippet = why;
    }
}

#[allow(clippy::too_many_arguments)]
async fn record_usage_and_cache(
    shared: &Arc<Shared>,
    key: &str,
    prep: &PreparedTask,
    resolved: &ResolvedTarget,
    sess: &StartedSession,
    resume_delta: bool,
    prior: &[crate::db::RunRow],
    result: &mut runner::RunResult,
) -> Result<()> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let provider = &prep.provider;
    let task = &prep.task;
    let ws_kind = resolved.ws_kind;
    let repo = &resolved.repo;
    let run_id = sess.run_id;
    let turn_id = sess.turn_id;
    let session = &sess.session;
    let cache_sig = sess.cache_sig.clone();
    let previous_sig = sess.previous_sig.clone();
    let session_idle = sess.session_idle;
    // #400: a chat turn that exited cleanly with no answer text is not a
    // success (the chat once got the bare word "success").
    if assistant
        && result.outcome == "success"
        && !crate::telegram::turn::run_has_answer(
            &shared.db.events_for_run(run_id).unwrap_or_default(),
        )
    {
        tracing::warn!(
            run = run_id,
            resumed = resume_delta,
            "assistant run ended without an answer; not reporting it as success"
        );
        result.outcome = crate::telegram::turn::EMPTY_REPLY_OUTCOME.into();
    }

    if let Some(sid) = &result.session_id {
        shared
            .db
            .set_provider_session(&key, Some(&provider.name), Some(sid))?;
        if assistant {
            // #540: this session took the snapshot it was sent.
            crate::telegram::commit_snapshot_hash(&shared.db, &key, sid);
        }
    } else {
        let own = shared.db.task_session(&key, &provider.name)?;
        shared
            .db
            .set_provider_session(&key, Some(&provider.name), own.as_deref())?;
    }

    let recorded_usage = record_run_usage(
        &shared.db,
        run_id,
        Some(turn_id),
        provider,
        result,
        resume_delta,
        session.as_deref().is_some_and(|s| !s.is_empty()),
    )?;
    // #665: a run that used tokens but reported no turns is one turn.
    shared
        .db
        .ensure_run_turn(run_id)
        .or_log("db.ensure_run_turn");

    let stored_usage = recorded_usage.as_ref().map(|(u, _)| u.clone());
    let (usage_for_cache, reports_cache) = match recorded_usage {
        Some((u, raw)) => {
            let has = crate::cache_miss::usage_has_cache_numbers(&u, raw.as_ref());
            (u, has)
        }
        None => (crate::providers::UsageNumbers::default(), false),
    };
    let classification = crate::cache_miss::classify(&crate::cache_miss::ClassifyInput {
        kind: provider.kind.clone(),
        usage: usage_for_cache,
        reports_cache,
        is_resume: resume_delta,
        had_prior_runs: !prior.is_empty(),
        current: cache_sig,
        previous: previous_sig,
        idle: session_idle,
        cache_lifetime: crate::cache_miss::effective_cache_lifetime(provider),
        hit_threshold: cfg.cache_hit_warn_threshold,
    });
    shared
        .db
        .set_run_cache_classification(
            run_id,
            classification.class.as_str(),
            &classification.reason,
            classification.idle_secs,
        )
        .or_log("db.set_run_cache_classification");
    if classification.class == crate::cache_miss::CacheClass::Avoidable {
        tracing::warn!(
            run = run_id,
            reason = %classification.reason,
            "avoidable prompt-cache miss"
        );
        shared
            .db
            .insert_event(
                run_id,
                "cache_miss",
                &classification.event_json(&provider.name, &key, run_id),
            )
            .or_log("db.insert_event");
        notify_run(
            shared,
            cfg,
            notify::Event::CacheMiss,
            &format!(
                "cache_miss {key} provider={} {}",
                provider.name, classification.reason
            ),
            task,
        );
    }

    if should_warn_low_cache(&shared.db, &key, result.session_id.as_deref())? {
        if let Some(ratio) = low_cache_hit(
            &provider.kind,
            stored_usage.as_ref(),
            cfg.cache_hit_warn_threshold,
        ) {
            tracing::warn!(
                hit = format!("{:.1}%", ratio * 100.0),
                threshold = format!("{:.0}%", cfg.cache_hit_warn_threshold * 100.0),
                "cache-hit ratio below threshold"
            );
        }
    }

    shared
        .db
        .finish_run(run_id, &result.outcome, result.exit_code)?;
    shared.db.finish_turn(turn_id, &result.outcome)?;
    if cfg.swarm_awareness.enabled && ws_kind == crate::task::WorkspaceKind::Git {
        let _ = crate::swarm::check_overlaps_for_repo(shared, repo).await;
    }

    Ok(())
}

/// Diff a proof worktree against the commit pinned before the agent ran.
fn proof_source_report(
    cfg: &Config,
    repo: &std::path::Path,
    wt: &std::path::Path,
    key: &str,
    base: &str,
    pinned: Option<String>,
) -> Option<String> {
    let globs = crate::verify::test_globs_for(cfg, repo, wt).to_vec();
    let wt = wt.to_path_buf();
    let key = key.to_string();
    let base = base.to_string();
    crate::util::blocking_here(move || match pinned {
        Some(head) => crate::proof_tree::source_edit_against(&wt, &key, &head, &globs),
        None => crate::proof_tree::source_edit_report(&wt, &key, &base, &globs),
    })
}

/// Checks after a successful run. A verify error is a failed check, not a
/// skipped one.
#[allow(clippy::too_many_arguments)]
async fn verify_after_success(
    db: &Db,
    cfg: &Config,
    task: &crate::db::Task,
    repo: &std::path::Path,
    wt: &std::path::Path,
    key: &str,
    run_id: i64,
    assistant: bool,
    noop: bool,
    outcome: &str,
    pre_run_tests: Option<&crate::verify::PreRunTestSnapshot>,
) -> Result<Option<crate::verify::VerifyRun>> {
    if outcome != "success" || assistant || noop || task.check_only {
        return Ok(None);
    }
    let task_now = db.get_task(key)?.unwrap_or_else(|| task.clone());
    Ok(Some(
        crate::verify::run_with_pre_run(cfg, db, key, repo, wt, run_id, &task_now, pre_run_tests)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("verify: {e:#}");
                crate::verify::VerifyRun {
                    skipped: false,
                    passed: false,
                    checks: vec![crate::db::VerifyCheck {
                        command: "(verify)".into(),
                        passed: false,
                        exit_code: -1,
                        duration_ms: 0,
                        output: format!("{e:#}"),
                        recorded: crate::db::now_rfc3339(),
                    }],
                    tests_modified: Vec::new(),
                    reason: None,
                }
            }),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_post_run_checks(
    db: &Db,
    key: &str,
    prep: &PreparedTask,
    resolved: &ResolvedTarget,
    ws: &PreparedWorkspace,
    sess: &StartedSession,
    main_guard: &Option<String>,
    pre_run_tests: &Option<crate::verify::PreRunTestSnapshot>,
    result: &runner::RunResult,
) -> Result<PostRunEval> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let provider = &prep.provider;
    let task = &prep.task;
    let ws_kind = resolved.ws_kind;
    let repo = &resolved.repo;
    let start_rev = &resolved.start_rev;
    let wt = &ws.wt;
    let check_only_baseline = &ws.check_only_baseline;
    let records_shadow = ws.records_shadow;
    let run_id = sess.run_id;
    let turn_id = sess.turn_id;
    // Drop scratch files the agent left (test_*.py, run_tests.py, verify_*.md
    // at the root, …) and restore tracked docs it rewrote unasked (README.md
    // in sandbox PR #32) before the no-op check, verify, and commit, so they
    // never reach the PR or get collected by the verify command.
    // Only after a successful run: a stalled or failed run's files are what
    // the next provider's handoff describes. Shadow runs only measure.
    // Scoped by `[scratch] scope` (default: no-shell providers only).
    // A proof lane is testing only (#701). Cleanup would delete a new
    // `src/debug.py` or restore an unasked README before the source diff,
    // and the run could pass.
    if cfg.scratch.applies_to(Some(provider))
        && result.outcome == "success"
        && ws_kind == crate::task::WorkspaceKind::Git
        && !assistant
        && !task.shadow
        && !task.check_only
        && !crate::slots::is_proof_lane(cfg, task)
        && repo != wt
        && crate::util::blocking_here(|| crate::worktree::is_git_repo(wt))
    {
        let title = db
            .get_task(&key)
            .ok()
            .flatten()
            .map(|t| t.title)
            .unwrap_or_else(|| task.title.clone());
        let c = crate::util::blocking_here(|| {
            crate::scratch::clean_for_task(cfg, db, &key, &title, wt)
        });
        if !c.dropped.is_empty() {
            tracing::info!(
                run = run_id,
                "dropped {} scratch file(s) the task did not ask for: {}",
                c.dropped.len(),
                c.dropped.join(", ")
            );
        }
        if !c.reverted.is_empty() {
            tracing::info!(
                run = run_id,
                "reverted {} tracked docs file(s) the task did not ask for: {}",
                c.reverted.len(),
                c.reverted.join(", ")
            );
        }
    }

    // A worker run that "succeeded" but changed nothing (empty diff, no
    // usable suggestion, no answer) is a no-op, never reported as success.
    // check_only is the exception: no changes is `checked` (done). That
    // classification is for the worker only; a plan-role run must still
    // spawn the worker (which inherits check_only).
    let no_deliver: Option<String> = if result.outcome == "success"
        && !assistant
        && !task.shadow
        && task.role != "plan"
        && task.role != crate::compare::ARM_ROLE
    {
        let task_now = db.get_task(&key)?.unwrap_or_else(|| task.clone());
        let text = crate::output::last_text(db, &key);
        crate::util::blocking_here(|| crate::output::noop_reason(cfg, &task_now, &text))
            .map(|why| crate::output::noop_report(&task_now, &why, &text))
    } else {
        None
    };
    let escaped: Option<String> = main_guard.as_deref().and_then(|before| {
        let after = crate::util::blocking_here(|| crate::output::main_checkout_snapshot(repo))?;
        let changed = crate::output::main_checkout_changes(before, &after);
        if changed.is_empty() {
            None
        } else if provider.has_shell() {
            // Agents with a shell (claude, codex, cursor, grok, OpenCode with
            // allow_shell) are trusted as in v0.1.34: a human or another
            // tool may be editing the main checkout at the same time, so
            // only warn instead of withholding the result.
            tracing::warn!(
                run = run_id,
                "main checkout {} changed during the run (not blocking: provider {} has a shell): {}",
                repo.display(),
                provider.name,
                changed.join(", ")
            );
            None
        } else {
            let task_now = db
                .get_task(&key)
                .ok()
                .flatten()
                .unwrap_or_else(|| task.clone());
            Some(crate::output::main_checkout_report(
                &task_now, repo, &changed,
            ))
        }
    });
    // Both are "stop here, deliver nothing, needs attention"; an escape from
    // the worktree wins over a plain no-op. check_only + no file changes is
    // success (`checked`), not a no-op.
    let halt_outcome = if escaped.is_some() {
        "main_checkout_edit"
    } else {
        "no_op"
    };
    let check_only_ok = task.check_only
        && task.role != "plan"
        && result.outcome == "success"
        && escaped.is_none()
        && !assistant;
    let check_only_changes =
        if check_only_ok && crate::util::blocking_here(|| crate::worktree::is_git_repo(wt)) {
            let attachments = crate::intake::list_attachment_names(&cfg.state_db, &key);
            match &check_only_baseline {
                Some(baseline) => crate::util::blocking_here(|| {
                    crate::output::check_only_changes_with_baseline(wt, baseline, &attachments)
                }),
                None => crate::util::blocking_here(|| {
                    crate::output::check_only_changes_ignoring(wt, start_rev, &attachments)
                }),
            }
        } else {
            crate::output::CheckOnlyChanges::default()
        };
    let git_changed = !check_only_changes.is_empty();
    let noop = escaped.or(no_deliver);
    // #701: a proof lane's PASS cannot survive a tracked source edit. Test
    // paths are left to protect_tests. Computed before the outcome is stored
    // so the verdict rewrite below keeps `source_modified`. A missing `.git`
    // is not a skip: the comparison then fails closed.
    let check_source = result.outcome == "success"
        && noop.is_none()
        && !check_only_ok
        && !assistant
        && !task.shadow
        && !cfg.dry_run
        && ws_kind == crate::task::WorkspaceKind::Git
        && crate::slots::is_proof_lane(cfg, task);
    let mut source_report = if check_source {
        proof_source_report(
            cfg,
            repo,
            wt,
            &key,
            &resolved.base_branch,
            ws.proof_head.clone(),
        )
    } else {
        None
    };
    if noop.is_some() && !check_only_ok {
        db.set_run_outcome(run_id, halt_outcome)?;
        db.finish_turn(turn_id, halt_outcome)?;
    }

    let verify = verify_after_success(
        db,
        cfg,
        task,
        repo,
        wt,
        &key,
        run_id,
        assistant,
        noop.is_some(),
        &result.outcome,
        pre_run_tests.as_ref(),
    )
    .await?;
    // Verify runs in the worktree and can write source after the first look
    // (a test script, including one kept by `--tests-ok`).
    if check_source && source_report.is_none() {
        source_report = proof_source_report(
            cfg,
            repo,
            wt,
            &key,
            &resolved.base_branch,
            ws.proof_head.clone(),
        );
    }

    let mut final_outcome = result.outcome.clone();
    if check_only_ok && git_changed {
        final_outcome = "check_only_modified".into();
    } else if check_only_ok {
        final_outcome = "checked".into();
    } else if noop.is_some() {
        final_outcome = halt_outcome.into();
    } else if result.outcome == "success" {
        let v = verify.as_ref().cloned().unwrap_or_default();
        if source_report.is_some() {
            final_outcome = "source_modified".into();
            db.set_run_outcome(run_id, "source_modified")?;
            db.finish_turn(turn_id, "source_modified")?;
        } else if v.reason.as_deref() == Some("tests_modified") {
            final_outcome = "tests_modified".into();
            db.set_run_outcome(run_id, "tests_modified")?;
            db.finish_turn(turn_id, "tests_modified")?;
        } else if !v.skipped && !v.passed {
            final_outcome = "verify_failed".into();
            db.set_run_outcome(run_id, "verify_failed")?;
            db.finish_turn(turn_id, "verify_failed")?;
        }
    }
    // #685: a proof lane that ended cleanly is stored under what it proved,
    // read from the text `/status` and the hub read its verdict from. Set
    // before the task rests, so no reader sees `waiting` with `success`.
    // `match_on` stays: the run itself was green and is settled as such.
    if crate::slots::is_proof_lane(cfg, task) {
        let text = crate::output::last_text(db, &key);
        // #703: the verdict follows the lane's `FLOW:` attempts, not only
        // the word the agent wrote.
        if let (Some((written, _)), Some((enforced, line))) = (
            crate::lane_verdict::parse_written(&text),
            crate::lane_verdict::parse(&text),
        ) {
            if written != enforced {
                tracing::info!(task = %key, run = run_id, %line, "proof verdict overridden");
            }
        }
        let shown = crate::lane_verdict::lane_outcome(&final_outcome, &text).to_string();
        if shown != final_outcome {
            db.set_run_outcome(run_id, &shown)?;
            db.finish_turn(turn_id, &shown)?;
            final_outcome = shown;
        }
    }
    if cfg.checklist.enabled {
        if let Some(text) = crate::checklist::load(wt, cfg.checklist.max_bytes) {
            db.set_run_checklist(run_id, &text)
                .or_log("db.set_run_checklist");
        }
    }

    if result.outcome == "limit" {
        crate::quota::record_limit_for_run(db, &provider.name, result, &Clock::system())
            .or_log("quota.record_limit_for_run");
    }

    if records_shadow {
        crate::util::blocking_here(|| {
            crate::shadow::record_after_run(
                cfg,
                db,
                &key,
                wt,
                &provider.name,
                run_id,
                &final_outcome,
                &result.usage,
            )
        })
        .or_log("shadow.record_after_run");
    }

    let match_on = if check_only_ok && git_changed {
        "check_only_modified"
    } else if check_only_ok {
        "checked"
    } else if source_report.is_some() {
        "source_modified"
    } else if noop.is_some() {
        "no_op"
    } else {
        result.outcome.as_str()
    }
    .to_string();
    Ok(PostRunEval {
        noop,
        check_only_changes,
        verify,
        source_report,
        final_outcome,
        match_on,
    })
}

/// A proof lane edited tracked source (#701). The run cannot pass, and a
/// verdict already stored for this task is dropped.
#[allow(clippy::too_many_arguments)]
fn settle_source_modified(
    shared: &Arc<Shared>,
    cfg: &Config,
    task: &crate::db::Task,
    resolved: &ResolvedTarget,
    key: &str,
    run_id: i64,
    turn_id: i64,
    eval: &PostRunEval,
) -> Result<()> {
    shared.db.set_run_outcome(run_id, "source_modified")?;
    shared.db.finish_turn(turn_id, "source_modified")?;
    shared.db.set_stall_retries(key, 0)?;
    shared.db.clear_retry(key)?;
    shared.db.set_tried(key, None)?;
    let report = eval
        .source_report
        .clone()
        .unwrap_or_else(|| format!("needs_attention {key} (source_modified)"));
    shared.db.set_task_result(key, &report, "", None)?;
    shared.db.set_status(key, "needs_attention")?;
    // An earlier PASS on this task must not stay on the commit status.
    // Credit was dropped before the kill-switch check: that check can stop
    // the task and return without reaching this arm.
    crate::lane_result::forget(&shared.db, key);
    tracing::warn!("{report}");
    notify_run(shared, cfg, notify::Event::NeedsAttention, &report, task);
    let model_text = crate::output::last_text(&shared.db, key);
    crate::output::maybe_post_code_pr_comment(
        &shared.config,
        &shared.db,
        cfg,
        key,
        &crate::output::CodeEnding::NotDelivered {
            branch: resolved
                .target
                .as_ref()
                .map(|t| t.branch.clone())
                .unwrap_or_default(),
            reason: "proof lane edited tracked source files".into(),
            model_text,
        },
    );
    Ok(())
}

/// Credit recorded while a proof lane edited source cannot be reused (#701).
fn drop_tainted_proof_credit(
    shared: &Arc<Shared>,
    cfg: &Config,
    task: &crate::db::Task,
    resolved: &ResolvedTarget,
    key: &str,
) {
    let repo_str = resolved.repo.display().to_string();
    let repo_id = crate::proof_scope::github_slug(cfg, &repo_str)
        .unwrap_or_else(|| crate::proof_scope::repo_basename(&repo_str));
    let lane = crate::proof_preflight::lane_for(task);
    crate::proof_credit::drop_record(&shared.db, &crate::proof_credit::record_key(&repo_id, lane));
    // Leave a stale marker until the credit file is empty. forget_progress
    // clears the marker only after that write succeeds, and the next start
    // refuses to run while the marker remains.
    crate::proof_credit::mark_stale(&shared.db, key)
        .or_log("proof credit marked stale after a source edit");
    let Ok(Some(row)) = shared.db.get_task(key) else {
        return;
    };
    let Some(wt) = row.worktree.as_deref().filter(|w| !w.is_empty()) else {
        return;
    };
    let files =
        crate::runner::runtime_files_dir(&cfg.state_db, key, std::path::Path::new(wt), false);
    crate::proof_credit::forget_progress(&shared.db, key, &files)
        .or_log("proof credit dropped after a source edit");
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_outcome(
    shared: &Arc<Shared>,
    key: &str,
    prep: &PreparedTask,
    resolved: &ResolvedTarget,
    ws: &PreparedWorkspace,
    sess: &StartedSession,
    resume_delta: bool,
    result: &runner::RunResult,
    eval: &PostRunEval,
) -> Result<()> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let provider = &prep.provider;
    let task = &prep.task;
    let soft_model = &prep.soft_model;
    let output_kind = resolved.output_kind;
    let target = &resolved.target;
    let wt = &ws.wt;
    let run_id = sess.run_id;
    let turn_id = sess.turn_id;
    let noop = &eval.noop;
    let check_only_changes = &eval.check_only_changes;
    let match_on = eval.match_on.as_str();
    // #665: the kill-switch is settled before any resume, retry or failover
    // the outcome below would start.
    if kill_switch_stopped(shared, prep, resolved, ws, sess, result, eval)? {
        return Ok(());
    }
    match match_on {
        "checked" => {
            // `checked`, or what a proof lane's verdict made of it (#685).
            shared.db.set_run_outcome(run_id, &eval.final_outcome)?;
            shared.db.finish_turn(turn_id, &eval.final_outcome)?;
            shared.db.set_stall_retries(&key, 0)?;
            shared.db.clear_retry(&key)?;
            shared.db.set_tried(&key, None)?;
            shared
                .db
                .set_degraded_until(&provider.name, None)
                .or_log("db.set_degraded_until");
            let text = crate::output::last_text(&shared.db, &key);
            let diff = shared
                .db
                .get_task(&key)?
                .map(|t| t.result_diff)
                .unwrap_or_default();
            shared.db.set_task_result(&key, &text, &diff, None)?;
            crate::util::blocking_here(|| {
                finish_waiting(shared, cfg, &key, &provider.name, task.shadow)
            })?;
        }
        "check_only_modified" => {
            shared.db.set_run_outcome(run_id, "check_only_modified")?;
            shared.db.finish_turn(turn_id, "check_only_modified")?;
            shared.db.set_stall_retries(&key, 0)?;
            shared.db.clear_retry(&key)?;
            shared.db.set_tried(&key, None)?;
            let text = crate::output::last_text(&shared.db, &key);
            let report = crate::output::check_only_modified_report(check_only_changes, &text);
            let diff = shared
                .db
                .get_task(&key)?
                .map(|t| t.result_diff)
                .unwrap_or_default();
            shared.db.set_task_result(&key, &report, &diff, None)?;
            shared.db.set_status(&key, "needs_attention")?;
            tracing::warn!(
                paths = ?check_only_changes.paths,
                commits_ahead = check_only_changes.commits_ahead,
                start_rev = %check_only_changes.start_rev,
                "{report}"
            );
            notify_run(shared, cfg, notify::Event::NeedsAttention, &report, task);
        }
        "source_modified" => {
            settle_source_modified(shared, cfg, task, resolved, &key, run_id, turn_id, eval)?
        }
        "no_op" => {
            let report = noop.clone().unwrap_or_default();
            let model_text = crate::output::last_text(&shared.db, &key);
            shared.db.set_stall_retries(&key, 0)?;
            shared.db.clear_retry(&key)?;
            shared.db.set_tried(&key, None)?;
            let diff = shared
                .db
                .get_task(&key)?
                .map(|t| t.result_diff)
                .unwrap_or_default();
            shared.db.set_task_result(&key, &report, &diff, None)?;
            shared.db.set_status(&key, "needs_attention")?;
            tracing::warn!("{report}");
            notify_run(shared, cfg, notify::Event::NeedsAttention, &report, task);
            crate::output::maybe_post_code_pr_comment(
                &shared.config,
                &shared.db,
                cfg,
                &key,
                &crate::output::CodeEnding::NotDelivered {
                    branch: target
                        .as_ref()
                        .map(|t| t.branch.clone())
                        .unwrap_or_default(),
                    reason: report,
                    model_text,
                },
            );
        }
        "success" => {
            settle_success_outcome(
                shared,
                &key,
                cfg,
                assistant,
                provider,
                task,
                target.as_ref(),
                wt,
                run_id,
                result,
                eval.verify.clone(),
            )
            .await?;
        }
        "stalled" => {
            if record_stall(shared, cfg, &key, provider, run_id, assistant, task.shadow)?
                == StallFollowup::Failover
            {
                handle_failover(shared, cfg, &key, provider, result, run_id, wt).await?;
            }
        }
        "run_timeout" => {
            if record_cap_hit(shared, cfg, &key, provider, run_id, assistant, task.shadow)?
                == StallFollowup::Failover
            {
                tracing::info!(
                    reason = crate::config::WALL_CLOCK_CAP_REASON,
                    "skipping provider"
                );
                handle_failover(shared, cfg, &key, provider, result, run_id, wt).await?;
            }
        }
        "unavailable" => {
            shared.db.set_cooldown(
                &provider.name,
                &cooldown_rfc3339(provider.health.unhealthy_cooldown),
            )?;
            if !try_transient_retry(shared, cfg, &key, task, provider, result, run_id)? {
                shared.db.unconsume_run(run_id)?;
                notify_run(
                    shared,
                    cfg,
                    notify::Event::Fallback,
                    &format!("fallback {key} {} (unavailable)", provider.name),
                    task,
                );
                handle_failover(shared, cfg, &key, provider, result, run_id, wt).await?;
            }
        }
        "limit" | "auth"
            if result.outcome == "limit"
                && soft_model.is_some()
                && !crate::model_fallback::is_account_quota(&format!(
                    "{}\n{}",
                    result.snippet, result.stderr
                )) =>
        {
            // #402: a soft model hit its own quota. Cool that model (as a
            // `fallback_models` entry is cooled, also on a provider with no
            // chain) and queue the task again on the same provider: the
            // next run skips the cooled soft model and uses the provider's
            // configured model or chain. A limit there cools the provider.
            let soft = soft_model.as_deref().unwrap_or_default();
            let until = crate::quota::limit_cooldown_until(
                result,
                provider.cooldown_after_limit,
                &Clock::system(),
            );
            shared.db.set_model_cooldown(&provider.name, soft, &until)?;
            shared.db.clear_quota_reset(&provider.name)?;
            shared.db.unconsume_run(run_id)?;
            shared
                .db
                .set_provider_session(&key, Some(&provider.name), None)?;
            shared.db.set_status(&key, "queued")?;
            tracing::info!(
                model = %soft,
                "soft model limited; retrying on the provider's own model"
            );
            notify_run(
                shared,
                cfg,
                notify::Event::Fallback,
                &format!(
                    "model fallback {key} {} {soft} -> {}'s own model",
                    provider.name, provider.name
                ),
                task,
            );
            shared.run.kick.notify_waiters();
        }
        "limit" | "auth" => {
            settle_limit_or_auth_outcome(shared, &key, cfg, provider, task, wt, run_id, result)
                .await?;
        }
        "cancelled" => {
            shared.db.set_status(&key, "failed")?;
            notify_run(
                shared,
                cfg,
                notify::Event::Cancelled,
                &format!("cancelled {key}"),
                task,
            );
            notify_held_dependents(shared, cfg, &key, task.shadow);
            crate::output::maybe_post_code_pr_comment(
                &shared.config,
                &shared.db,
                cfg,
                &key,
                &crate::output::CodeEnding::NotDelivered {
                    branch: target
                        .as_ref()
                        .map(|t| t.branch.clone())
                        .unwrap_or_default(),
                    reason: "run was cancelled".into(),
                    model_text: crate::output::last_text(&shared.db, &key),
                },
            );
        }
        "needs_attention" => {
            shared.db.unconsume_run(run_id)?;
            notify_run(
                shared,
                cfg,
                notify::Event::Fallback,
                &format!("fallback {key} {} (blocked or unfinished)", provider.name),
                task,
            );
            handle_failover(shared, cfg, &key, provider, result, run_id, wt).await?;
        }
        o if o == crate::telegram::turn::EMPTY_REPLY_OUTCOME => {
            // Never resume the session that answered nothing.
            shared
                .db
                .set_provider_session(&key, Some(&provider.name), None)?;
            let task_now = shared.db.get_task(&key)?.unwrap_or_else(|| task.clone());
            if resume_delta {
                // A resumed session gave nothing: once more on a fresh
                // session of the same provider, with the chat summary.
                shared.db.unconsume_run(run_id)?;
                shared.db.set_status(&key, "queued")?;
                tracing::info!("assistant: retrying on a fresh session");
            } else if failover_has_next(&shared.db, &shared.run, cfg, &task_now, provider)? {
                shared.db.unconsume_run(run_id)?;
                tracing::info!("assistant: empty answer on a fresh session; failing over");
                handle_failover(shared, cfg, &key, provider, result, run_id, wt).await?;
            } else if assistant_other_provider_later(&shared.db, cfg, &task_now, provider) {
                // #400 review: the next provider is only busy, cooling or
                // limited. Keep the question, skip this provider, and wait
                // (no `settle_no_provider`: it would clear `tried`).
                shared.db.unconsume_run(run_id)?;
                let mut tried = task_now.tried.clone().unwrap_or_default();
                if !tried.split(',').any(|t| t.trim() == provider.name) {
                    if !tried.is_empty() {
                        tried.push(',');
                    }
                    tried.push_str(&provider.name);
                }
                shared.db.set_tried(&key, Some(&tried))?;
                shared.db.set_status(&key, "queued")?;
                tracing::info!("assistant: empty answer; waiting for the next provider");
            } else {
                shared.db.set_tried(&key, None)?;
                shared.db.set_status(&key, "failed")?;
            }
        }
        crate::config::PROOF_HARD_FAIL_OUTCOME | crate::config::PROOF_NOT_RERUN_OUTCOME => {
            settle_proof_hard_fail_outcome(shared, &key, cfg, provider, task, output_kind, result)?;
        }
        _ => {
            settle_other_outcome(
                shared,
                &key,
                cfg,
                provider,
                task,
                target.as_ref(),
                wt,
                run_id,
                result,
            )
            .await?;
        }
    }

    Ok(())
}

/// The kill-switch check after a run (#665): true when it stopped the task.
fn kill_switch_stopped(
    shared: &Arc<Shared>,
    prep: &PreparedTask,
    resolved: &ResolvedTarget,
    ws: &PreparedWorkspace,
    sess: &StartedSession,
    result: &runner::RunResult,
    eval: &PostRunEval,
) -> Result<bool> {
    // A source edit must not leave reusable proof credit, including when
    // this check stops the task before `settle_source_modified` (#701).
    if eval.final_outcome == "source_modified" {
        drop_tainted_proof_credit(shared, &prep.cfg, &prep.task, resolved, &prep.task.key);
        // The stop below replaces the outcome, so the source arm's forget
        // never runs. Drop an older PASS before that stop can quote it.
        crate::lane_result::forget(&shared.db, &prep.task.key);
    }
    if prep.assistant {
        return Ok(false);
    }
    let (cfg, task, provider) = (&prep.cfg, &prep.task, &prep.provider);
    let limits = super::kill::limits_for(cfg, task, provider);
    let ended = super::kill::Ended {
        run_id: sess.run_id,
        // The stored outcome: a `verify_failed` run counts as a failure.
        outcome: &eval.final_outcome,
        snippet: &result.snippet,
        stderr: &result.stderr,
        resumed: if sess.new_session {
            None
        } else {
            crate::kill_switch::session_identity(&provider.name, sess.session.as_deref())
        },
        worktree: (resolved.ws_kind == crate::task::WorkspaceKind::Git).then_some(ws.wt.as_path()),
    };
    let Some(stop) = super::kill::after_run(&shared.db, &task.key, limits.as_ref(), &ended)? else {
        return Ok(false);
    };
    super::kill::settle(shared, cfg, task, &provider.name, Some(sess.run_id), &stop)?;
    shared.run.kick.notify_waiters();
    Ok(true)
}

/// A proof lane that ends `failed` with the run's snippet as its report: a
/// hard flow failure, or a verdict with no suite run behind it (#686).
fn settle_proof_hard_fail_outcome(
    shared: &Arc<Shared>,
    key: &str,
    cfg: &Config,
    provider: &Provider,
    task: &crate::db::Task,
    output_kind: crate::task::OutputKind,
    result: &runner::RunResult,
) -> Result<()> {
    shared.db.set_stall_retries(key, 0)?;
    shared.db.clear_retry(key)?;
    shared.db.set_tried(key, None)?;
    let report = if result.snippet.trim().is_empty() {
        "proof hard flow failure recorded in evidence".to_string()
    } else {
        result.snippet.clone()
    };
    let deliver_report = matches!(
        output_kind,
        crate::task::OutputKind::Reply
            | crate::task::OutputKind::Text
            | crate::task::OutputKind::Webhook
            | crate::task::OutputKind::IssueComment
    );
    // Both paths read the worktree diff through git: off the async thread.
    crate::util::blocking_here(|| {
        if deliver_report {
            if let Err(e) = crate::output::finalize_with_text(shared, key, Some(&report)) {
                tracing::warn!("proof hard fail output delivery: {e:#}");
                crate::output::capture_with(&shared.config, &shared.db, key, Some(&report))
                    .or_log("output.capture_with");
            }
        } else {
            crate::output::capture_with(&shared.config, &shared.db, key, Some(&report))
                .or_log("output.capture_with");
        }
    });
    shared.db.set_status(key, "failed")?;
    let summary = crate::status::first_line(&report, 180);
    notify_run(
        shared,
        cfg,
        notify::Event::Failed,
        &format!("failed {key} provider={} ({summary})", provider.name),
        task,
    );
    notify_held_dependents(shared, cfg, key, task.shadow);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn settle_other_outcome(
    shared: &Arc<Shared>,
    key: &str,
    cfg: &Config,
    provider: &Provider,
    task: &crate::db::Task,
    target: Option<&crate::target_branch::Target>,
    wt: &std::path::Path,
    run_id: i64,
    result: &runner::RunResult,
) -> Result<()> {
    if try_transient_retry(shared, cfg, key, task, provider, result, run_id)? {
        if result.classified == Some(ErrorClass::Server)
            || result.classified == Some(ErrorClass::Unavailable)
        {
            shared.db.set_cooldown(
                &provider.name,
                &cooldown_rfc3339(provider.health.unhealthy_cooldown),
            )?;
        }
    } else if result.classified == Some(ErrorClass::Server)
        || result.classified == Some(ErrorClass::Unavailable)
    {
        shared.db.set_cooldown(
            &provider.name,
            &cooldown_rfc3339(provider.health.unhealthy_cooldown),
        )?;
        shared.db.unconsume_run(run_id)?;
        handle_failover(shared, cfg, key, provider, result, run_id, wt).await?;
    } else {
        shared.db.set_status(key, "failed")?;
        notify_run(
            shared,
            cfg,
            notify::Event::Failed,
            &format!("failed {key} provider={}", provider.name),
            task,
        );
        notify_held_dependents(shared, cfg, key, task.shadow);
        let why = if result.snippet.trim().is_empty() {
            format!("run ended with {}", result.outcome)
        } else {
            result.snippet.clone()
        };
        crate::output::maybe_post_code_pr_comment(
            &shared.config,
            &shared.db,
            cfg,
            key,
            &crate::output::CodeEnding::NotDelivered {
                branch: target
                    .as_ref()
                    .map(|t| t.branch.clone())
                    .unwrap_or_default(),
                reason: why,
                model_text: crate::output::last_text(&shared.db, key),
            },
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn settle_success_outcome(
    shared: &Arc<Shared>,
    key: &str,
    cfg: &Config,
    assistant: bool,
    provider: &Provider,
    task: &crate::db::Task,
    target: Option<&crate::target_branch::Target>,
    wt: &std::path::Path,
    run_id: i64,
    result: &runner::RunResult,
    verify: Option<crate::verify::VerifyRun>,
) -> Result<()> {
    let key = key.to_string();
    shared.db.set_stall_retries(&key, 0)?;
    shared.db.clear_retry(&key)?;
    shared.db.set_tried(&key, None)?;
    shared
        .db
        .set_degraded_until(&provider.name, None)
        .or_log("db.set_degraded_until");
    let v = verify.unwrap_or_default();
    if v.reason.as_deref() == Some("tests_modified") {
        let model_text = crate::output::last_text(&shared.db, &key);
        shared.db.set_status(&key, "needs_attention")?;
        notify_run(
            shared,
            cfg,
            notify::Event::NeedsAttention,
            &format!("needs_attention {key} (tests_modified)"),
            task,
        );
        crate::output::maybe_post_code_pr_comment(
            &shared.config,
            &shared.db,
            cfg,
            &key,
            &crate::output::CodeEnding::NotDelivered {
                branch: target
                    .as_ref()
                    .map(|t| t.branch.clone())
                    .unwrap_or_default(),
                reason: "protected test files were modified".into(),
                model_text,
            },
        );
    } else if !v.skipped && !v.passed {
        let retry = !task.shadow || cfg.shadow.verify_mode == ShadowVerifyMode::Retry;
        let used = shared
            .db
            .get_task(&key)?
            .map(|t| t.verify_retries)
            .unwrap_or(0);
        if retry && used < i64::from(cfg.verify.retries_for(provider)) {
            shared.db.set_verify_retries(&key, used + 1)?;
            let body = v.failure_followup(cfg.verify.max_output_bytes);
            shared.db.enqueue_message(&key, &body, "verify")?;
            shared.db.set_status(&key, "queued")?;
            notify_run(
                shared,
                cfg,
                notify::Event::VerifyRetry,
                &format!("verify retry {key} provider={}", provider.name),
                task,
            );
            shared.run.kick.notify_waiters();
        } else if retry {
            let model_text = crate::output::last_text(&shared.db, &key);
            shared.db.set_status(&key, "needs_attention")?;
            notify_run(
                shared,
                cfg,
                notify::Event::NeedsAttention,
                &format!("needs_attention {key} (verify failed)"),
                task,
            );
            crate::output::maybe_post_code_pr_comment(
                &shared.config,
                &shared.db,
                cfg,
                &key,
                &crate::output::CodeEnding::NotDelivered {
                    branch: target
                        .as_ref()
                        .map(|t| t.branch.clone())
                        .unwrap_or_default(),
                    reason: "verification failed".into(),
                    model_text,
                },
            );
        } else {
            shared.db.set_verify_retries(&key, 0)?;
            let more = !shared.db.pending_messages(&key)?.is_empty();
            shared
                .db
                .set_status(&key, if more { "queued" } else { "waiting" })?;
            notify_run(
                shared,
                cfg,
                notify::Event::Finished,
                &format!(
                    "finished {key} provider={} (verify recorded)",
                    provider.name
                ),
                task,
            );
            if more {
                shared.run.kick.notify_waiters();
            }
        }
    } else if task.role == "plan" {
        shared.db.set_verify_retries(&key, 0)?;
        finish_plan(shared, cfg, &key, task, result, run_id)?;
    } else {
        shared.db.set_verify_retries(&key, 0)?;
        match maybe_review(shared, cfg, &key, task, provider, wt, assistant).await? {
            ReviewAfter::Requeue => {
                shared.db.set_status(&key, "queued")?;
                shared.run.kick.notify_waiters();
            }
            ReviewAfter::Attention => {
                let model_text = crate::output::last_text(&shared.db, &key);
                shared.db.set_status(&key, "needs_attention")?;
                notify_run(
                    shared,
                    cfg,
                    notify::Event::NeedsAttention,
                    &format!("needs_attention {key} (review)"),
                    task,
                );
                crate::output::maybe_post_code_pr_comment(
                    &shared.config,
                    &shared.db,
                    cfg,
                    &key,
                    &crate::output::CodeEnding::NotDelivered {
                        branch: target
                            .as_ref()
                            .map(|t| t.branch.clone())
                            .unwrap_or_default(),
                        reason: "review needs attention".into(),
                        model_text,
                    },
                );
            }
            ReviewAfter::Skip | ReviewAfter::Done => {
                crate::util::blocking_here(|| {
                    finish_waiting(shared, cfg, &key, &provider.name, task.shadow)
                })?;
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn settle_limit_or_auth_outcome(
    shared: &Arc<Shared>,
    key: &str,
    cfg: &Config,
    provider: &Provider,
    task: &crate::db::Task,
    wt: &std::path::Path,
    run_id: i64,
    result: &runner::RunResult,
) -> Result<()> {
    let key = key.to_string();
    let quota_text = format!("{}\n{}", result.snippet, result.stderr);
    let switched = result.outcome == "limit"
        && task.model_override.is_empty()
        && !crate::model_fallback::is_account_quota(&quota_text)
        && crate::model_fallback::has_fallback(provider)
        && crate::model_fallback::is_family_quota(
            &provider.model,
            result.classified,
            &result.outcome,
            &quota_text,
        );
    if switched {
        // The model cools until the reset the CLI stated, else for
        // `cooldown_after_limit` (and so does the provider when the
        // chain is exhausted).
        let until = crate::quota::limit_cooldown_until(
            result,
            provider.cooldown_after_limit,
            &Clock::system(),
        );
        let next =
            crate::model_fallback::note_limit(&shared.db, provider, &provider.model, &until)?;
        if let Some(next) = next {
            // The limit was this model's: the provider-level reset
            // `record_limit_for_run` stored would hold the task back
            // from its next model (`unavailable`), so drop it.
            shared.db.clear_quota_reset(&provider.name)?;
            shared.db.unconsume_run(run_id)?;
            shared
                .db
                .set_provider_session(&key, Some(&provider.name), None)?;
            shared.db.set_status(&key, "queued")?;
            tracing::info!(
                from = %provider.model,
                next = %next,
                "agy model quota; retrying on the next model"
            );
            notify_run(
                shared,
                cfg,
                notify::Event::Fallback,
                &format!(
                    "model fallback {key} {} {} -> {next}",
                    provider.name, provider.model
                ),
                task,
            );
            shared.run.kick.notify_waiters();
        } else {
            shared.db.set_cooldown(&provider.name, &until)?;
            shared.db.unconsume_run(run_id)?;
            notify_run(
                shared,
                cfg,
                notify::Event::Fallback,
                &format!(
                    "fallback {key} {} ({}; models exhausted)",
                    provider.name, result.outcome
                ),
                task,
            );
            handle_failover(shared, cfg, &key, provider, result, run_id, wt).await?;
        }
    } else if result.outcome == "limit"
        && try_transient_retry(shared, cfg, &key, task, provider, result, run_id)?
    {
        shared.db.set_cooldown(
            &provider.name,
            &cooldown_rfc3339(provider.cooldown_after_limit),
        )?;
    } else {
        // A limit cools the provider until the reset the CLI stated
        // (#361: agy `Resets in 1h27m34s`), else for
        // `cooldown_after_limit`; then the task fails over.
        let until = if result.outcome == "limit" {
            crate::quota::limit_cooldown_until(
                result,
                provider.cooldown_after_limit,
                &Clock::system(),
            )
        } else {
            cooldown_rfc3339(provider.cooldown_after_limit)
        };
        tracing::info!(
            outcome = %result.outcome,
            until = %until,
            "provider cooling; failing the task over"
        );
        shared.db.set_cooldown(&provider.name, &until)?;
        shared.db.unconsume_run(run_id)?;
        notify_run(
            shared,
            cfg,
            notify::Event::Fallback,
            &format!("fallback {key} {} ({})", provider.name, result.outcome),
            task,
        );
        handle_failover(shared, cfg, &key, provider, result, run_id, wt).await?;
    }

    Ok(())
}

async fn finalize_after_outcome(
    shared: &Arc<Shared>,
    key: &str,
    prep: &PreparedTask,
    sess: &StartedSession,
    pid_slot: &Arc<Mutex<Option<u32>>>,
    eval: &PostRunEval,
) -> Result<()> {
    let key = key.to_string();
    let cfg = &prep.cfg;
    let assistant = prep.assistant;
    let provider = &prep.provider;
    let task = &prep.task;
    let run_id = sess.run_id;
    let noop = &eval.noop;
    let final_outcome = &eval.final_outcome;
    // A kill-switch stop (#665) already wrote its reason as the result.
    let kill_stop = matches!(
        shared.db.run_outcome(run_id).ok().flatten().as_deref(),
        Some(crate::kill_switch::BUDGET_OUTCOME | crate::kill_switch::LOOP_OUTCOME)
    );
    // A proof lane without a PASS (#685) was settled like a green run, which
    // stored its result already.
    let not_passed = crate::lane_verdict::Verdict::from_outcome(final_outcome).is_some();
    if final_outcome != "success"
        && !not_passed
        && final_outcome != crate::config::PROOF_HARD_FAIL_OUTCOME
        && final_outcome != crate::config::PROOF_NOT_RERUN_OUTCOME
        && final_outcome != "source_modified"
        && noop.is_none()
        && !task.check_only
        && !kill_stop
    {
        crate::util::blocking_here(|| crate::output::capture(&shared.config, &shared.db, &key))
            .or_log("output.capture");
    }
    if assistant {
        // #400 review: a chat turn that ended for good starts the next
        // question from the top of the provider order again.
        if shared
            .db
            .get_task(&key)?
            .is_some_and(|t| t.status == "failed")
        {
            shared.db.set_tried(&key, None)?;
        }
        // A turn that failed over or retries is queued again: say so and
        // keep the "thinking" message; the next run delivers the answer.
        let requeued = final_outcome != "success"
            && shared
                .db
                .get_task(&key)?
                .is_some_and(|t| t.status == "queued");
        // Free the chat for its next message at once, except when this
        // turn was queued again: its retry starts once this run's slot
        // drops. Either way only this run's own entry goes: the next turn
        // may hold the key before this slot drops, and losing its entry let
        // selfheal requeue that live turn and start a second CLI (#486).
        if !requeued {
            shared.release_inflight(&key, pid_slot);
        }
        shared.run.kick.notify_waiters();
        let sh = Arc::clone(shared);
        let k = key.clone();
        let out = final_outcome.clone();
        let pname = provider.name.clone();
        let _ = crate::util::spawn_blocking_in_span(move || {
            if requeued {
                crate::telegram::assistant_retrying(&sh, &k, &pname, &out);
            } else {
                crate::telegram::deliver_assistant_result(&sh, &k, run_id, &out);
            }
        })
        .await;
    }
    if !assistant && cfg.lessons_enabled_for(task) {
        let status_now = shared
            .db
            .get_task(&key)
            .ok()
            .flatten()
            .map(|t| t.status)
            .unwrap_or_default();
        if let Some(signal) = crate::lessons::signal_after_run(
            &status_now,
            final_outcome,
            task.verify_retries,
            task.review_rounds,
        ) {
            crate::lessons::spawn_reflect(shared.clone(), key.clone(), signal, Some(run_id));
        }
    }
    if task.role == crate::compare::ARM_ROLE {
        crate::util::blocking_here(|| crate::compare::after_arm(shared, &key));
    }
    shared.run.kick.notify_waiters();
    Ok(())
}

/// Settle (gc) every other task whose tree is on `branch`: a task that ended
/// and whose tree gc has not removed yet must not count as another tree.
fn settle_branch_holders(
    db: &crate::db::Db,
    cfg: &Config,
    repo: &std::path::Path,
    key: &str,
    branch: &str,
) {
    // Holders unknown (git failed or timed out): settle nothing; the caller's
    // checked claim then reports the failure.
    let Ok(holders) = worktree::trees_on_branch_checked(repo, branch) else {
        return;
    };
    for other in holders {
        if let Ok(Some(task)) = db.task_on_worktree(&other, key) {
            let _ = crate::gc::settle_ended(cfg, db, &task);
        }
    }
}

/// Close a proof lane whose GitHub issue or pull request is already merged or
/// closed (#235): no worktree, no run, no agent. The task ends `cancelled`
/// with `why` as its reason, its messages stay unread, and nobody is pinged
/// about work GitHub already closed. Tasks waiting on it are held as usual.
/// Before a task on a named branch (#302) makes or reuses its own tree
/// `own`: git lets a branch be checked out in one worktree only, and atr
/// never takes it from another one. Any other tree on the branch (a checkout
/// atr did not make, or another task's tree, whatever its state) fails the
/// task; nothing is detached or reset.
fn claim_named_branch(
    db: &crate::db::Db,
    cfg: &Config,
    repo: &std::path::Path,
    key: &str,
    branch: &str,
    own: &std::path::Path,
) -> Result<()> {
    let roots = [
        cfg.worktree_root.clone(),
        cfg.worktree_root
            .canonicalize()
            .unwrap_or_else(|_| cfg.worktree_root.clone()),
    ];
    for other in worktree::trees_on_branch_checked(repo, branch)? {
        if crate::config::paths_eq(&other, own) {
            continue;
        }
        let at = other.display();
        let real = other.canonicalize().unwrap_or_else(|_| other.clone());
        if !roots
            .iter()
            .any(|r| other.starts_with(r) || real.starts_with(r))
        {
            anyhow::bail!(
                "branch `{branch}` is checked out at {at}; atr does not take a branch from a checkout it did not make"
            );
        }
        let whose = db
            .task_on_worktree(&other, key)?
            .map(|k| format!(", the tree of task {k}"))
            .unwrap_or_default();
        anyhow::bail!(
            "branch `{branch}` is checked out at {at}{whose}; atr does not take a branch from another tree"
        );
    }
    Ok(())
}

/// A PR code-lane task that cannot start (fork PR or unresolvable head
/// branch, #512): park in `needs_attention`, never open a duplicate PR, and
/// post a PR comment carrying `VERDICT: NOT PROVEN`.
fn refuse_pr_code_target(
    shared: &Arc<Shared>,
    cfg: &Config,
    key: &str,
    task: &crate::db::Task,
    branch: &str,
    why: &str,
    push_refused: bool,
) -> Result<()> {
    tracing::warn!("code lane PR refused: {why}");
    let result = format!("VERDICT: NOT PROVEN — {why}");
    shared.db.set_task_result(key, &result, "", None)?;
    shared.db.set_status(key, "needs_attention")?;
    shared
        .db
        .release_pool_slots(key)
        .or_log("db.release_pool_slots");
    crate::runnerlock::release_for_task(cfg, key);
    notify_run(shared, cfg, notify::Event::NeedsAttention, &result, task);
    let ending = if push_refused {
        crate::output::CodeEnding::PushRefused {
            branch: branch.to_string(),
            reason: why.to_string(),
            model_text: String::new(),
        }
    } else {
        crate::output::CodeEnding::NotDelivered {
            branch: branch.to_string(),
            reason: why.to_string(),
            model_text: String::new(),
        }
    };
    crate::output::maybe_post_code_pr_comment(&shared.config, &shared.db, cfg, key, &ending);
    Ok(())
}

/// The last preflight step (#697), once the worktree exists: the E2E
/// package of `[proof.repo.<name>] e2e_dir` gets its dependencies from its
/// lockfile when they are missing or stale. `false` when that failed and
/// the lane was sent back like a failed host preflight.
fn ensure_e2e_deps(
    shared: &Arc<Shared>,
    key: &str,
    prep: &PreparedTask,
    resolved: &ResolvedTarget,
    wt: &std::path::Path,
) -> Result<bool> {
    let Some(dir) = resolved
        .proof_settings
        .as_ref()
        .filter(|_| resolved.preflight_ran)
        .and_then(|s| crate::proof_preflight::e2e_dir(s, wt))
    else {
        return Ok(true);
    };
    // A cancel or a stop that came before this step: spawn nothing.
    let running = |shared: &Shared| {
        !shared.run.is_stopping()
            && shared
                .db
                .get_task(key)
                .ok()
                .flatten()
                .is_some_and(|t| t.status == "running")
    };
    if !running(shared) {
        tracing::info!(%key, "e2e deps: the task was cancelled or atr is stopping; not installing");
        return Ok(false);
    }
    // The install can take minutes: its pid goes on the task's in-flight
    // kill cell, so a force-cancel or a stop of `atr serve` kills it like an
    // agent. A run started without a dispatcher entry (tests call
    // `run_claimed` directly) owns one until the install is over.
    let (kill, _own_entry) = {
        let mut map = crate::util::lock_or_recover(&shared.run.inflight);
        if let Some(slot) = map.get(key) {
            (slot.kill.clone(), None)
        } else {
            let kill = Arc::new(Mutex::new(None));
            map.insert(
                key.to_string(),
                InFlight {
                    provider: prep.provider.name.clone(),
                    pid: 0,
                    run_id: 0,
                    kill: kill.clone(),
                    shadow: prep.task.shadow,
                },
            );
            let own = InflightSlot {
                shared: shared.clone(),
                key: key.to_string(),
                kill: kill.clone(),
            };
            (kill, Some(own))
        }
    };
    // Checked again when the install's pid is published: a cancel that
    // came between the check above and the spawn kills it there.
    let stopper = shared.clone();
    let stop_key = key.to_string();
    let installer = crate::proof_preflight::HostInstaller {
        kill: Some(kill),
        stopped: Some(Box::new(move || {
            stopper.run.is_stopping()
                || !stopper
                    .db
                    .get_task(&stop_key)
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.status == "running")
        })),
    };
    // What the worktree holds uncommitted before the install: the install
    // must change nothing the check-only guard would count as the agent's.
    // The check runs before the note is written, and what the install
    // changed is put back, so a retry installs and checks again on a clean
    // tree. A workspace that is not a git tree has no such guard.
    let before = crate::worktree::is_git_repo(wt).then(|| crate::proof_preflight::tree_state(wt));
    // Paths an earlier install changed and could not put back: fail closed
    // while any of them is still dirty.
    let mut leftover = None;
    // Without a snapshot from before, nothing could be compared or put
    // back: install nothing and leave the tree as it is.
    if let Some(Err(e)) = &before {
        leftover = Some(crate::proof_preflight::Failure {
            check: "e2e deps",
            detail: format!(
                "cannot read git status before the install, so nothing was installed: {e}"
            ),
        });
    }
    if let Some(Ok(state)) = &before {
        let left = crate::proof_preflight::still_unrestored(wt, state);
        if left.is_empty() {
            crate::proof_preflight::note_unrestored(wt, &[]);
        } else {
            leftover = Some(crate::proof_preflight::Failure {
                check: "e2e deps",
                detail: format!(
                    "an earlier install changed files atr could not put back ({}); clean them in the worktree",
                    left.join(", ")
                ),
            });
        }
    }
    let accept = |command: &str| -> Result<(), String> {
        let Some(before) = &before else {
            return Ok(());
        };
        let before = before
            .as_ref()
            .map_err(|e| format!("cannot read git status before `{command}`: {e}"))?;
        let after = crate::proof_preflight::tree_state(wt)
            .map_err(|e| format!("cannot read git status after `{command}`: {e}"))?;
        let changed = crate::proof_preflight::new_changes(before, &after);
        if changed.is_empty() {
            return Ok(());
        }
        let left = crate::proof_preflight::restore_paths(wt, &changed);
        crate::proof_preflight::note_unrestored(wt, &left);
        let list = |v: &[String]| {
            let shown: Vec<&str> = v.iter().take(5).map(String::as_str).collect();
            format!(
                "{}{}",
                shown.join(", "),
                if v.len() > 5 { ", ..." } else { "" }
            )
        };
        Err(format!(
            "`{command}` changed files in the worktree ({}); the agent would be blamed for them. {}",
            list(&changed),
            if left.is_empty() {
                "They were put back.".to_string()
            } else {
                format!("Could not put back: {}.", list(&left))
            }
        ))
    };
    let checked = match leftover {
        Some(f) => Err(f),
        None => dir
            .and_then(|dir| crate::proof_preflight::ensure_e2e_deps(&installer, wt, &dir, accept)),
    };
    // A task cancelled meanwhile stays as the cancel left it (the cancel
    // marks the kill cell before it kills), and one that a stop of `atr
    // serve` interrupted is queued again by the stop: neither starts its
    // agent or is sent to needs_attention.
    let status = shared.db.get_task(key)?.map(|t| t.status);
    if installer.cancelled() || shared.run.is_stopping() || status.as_deref() != Some("running") {
        tracing::info!(%key, ?status, "e2e deps: the task was cancelled or atr is stopping; not starting it");
        return Ok(false);
    }
    match checked {
        Ok(Some(command)) => {
            tracing::info!(%key, "e2e deps: installed with `{command}`");
            Ok(true)
        }
        Ok(None) => Ok(true),
        Err(failure) => {
            let why = failure.reason(key, &crate::telegram::alert::short_hostname());
            preflight_failed(shared, &prep.cfg, key, &prep.task, &why)?;
            // The worktree exists now: record it for the task's next turn
            // and mark it released like a parked tree, so a pool slot
            // handed on does not stay named here.
            shared
                .db
                .set_worktree(key, &wt.display().to_string())
                .or_log("db.set_worktree");
            shared
                .db
                .release_parked_slot(key, wt)
                .or_log("db.release_parked_slot");
            Ok(false)
        }
    }
}

/// A proof lane whose host preflight failed (#504): not started, back to
/// the operator with the reason.
fn preflight_failed(
    shared: &Arc<Shared>,
    cfg: &Config,
    key: &str,
    task: &crate::db::Task,
    why: &str,
) -> Result<()> {
    tracing::warn!("{why}");
    shared.db.set_task_result(key, why, "", None)?;
    shared.db.set_status(key, "needs_attention")?;
    shared
        .db
        .release_pool_slots(key)
        .or_log("db.release_pool_slots");
    crate::runnerlock::release_for_task(cfg, key);
    notify_run(shared, cfg, notify::Event::NeedsAttention, why, task);
    Ok(())
}

/// Pin the commit a proof lane is diffed against, and refuse a tree that
/// already differs from it (#701). `Err` is the reason shown to the operator.
/// `Ok(())` with `proof_head` left unset means this is not a proof lane.
fn pin_proof_tree(
    db: &Db,
    prep: &PreparedTask,
    resolved: &ResolvedTarget,
    ws: &mut PreparedWorkspace,
) -> std::result::Result<(), String> {
    let (cfg, task) = (&prep.cfg, &prep.task);
    if prep.assistant || task.shadow || cfg.dry_run {
        return Ok(());
    }
    if resolved.ws_kind != crate::task::WorkspaceKind::Git {
        return Ok(());
    }
    if !crate::slots::is_proof_lane(cfg, task) || !worktree::is_git_repo(&ws.wt) {
        return Ok(());
    }
    let globs = crate::verify::test_globs_for(cfg, &resolved.repo, &ws.wt);
    // A failed read must not fall through to `HEAD`: that is how a commit the
    // agent already made becomes a clean tree on the next start (#701).
    let stored = db
        .meta_get(&crate::proof_tree::pin_meta_key(&task.key))
        .map_err(|e| format!("Not started: could not read the recorded head under test: {e:#}"))?;
    // A pin already stored stays put. `HEAD` is only the first start, so a
    // commit the agent made cannot become the head under test (#701).
    let head = crate::proof_tree::head_to_pin(
        &ws.wt,
        &task.key,
        &resolved.base_branch,
        resolved.pr_head.as_deref(),
        stored.as_deref(),
    )
    .map_err(|e| {
        format!("Not started: could not compare the worktree with the head under test: {e:#}")
    })?;
    if let Some(why) = crate::proof_tree::dirty_start_against(&ws.wt, &head, globs) {
        return Err(why);
    }
    db.meta_set(&crate::proof_tree::pin_meta_key(&task.key), &head)
        .map_err(|e| format!("Not started: could not record the head under test: {e:#}"))?;
    ws.proof_head = Some(head);
    Ok(())
}

fn refuse_dirty_proof(
    shared: &Arc<Shared>,
    cfg: &Config,
    key: &str,
    task: &crate::db::Task,
    why: &str,
) -> Result<()> {
    tracing::warn!("proof lane refused: {why}");
    shared.db.set_task_result(key, why, "", None)?;
    shared.db.set_status(key, "needs_attention")?;
    shared
        .db
        .release_pool_slots(key)
        .or_log("db.release_pool_slots");
    crate::runnerlock::release_for_task(cfg, key);
    notify_run(shared, cfg, notify::Event::NeedsAttention, why, task);
    Ok(())
}

fn refuse_finished_proof(
    shared: &Arc<Shared>,
    cfg: &Config,
    key: &str,
    task: &crate::db::Task,
    why: &str,
) -> Result<()> {
    tracing::info!("proof lane refused: {why}");
    shared.db.set_task_result(key, why, "", None)?;
    shared.db.set_status(key, "cancelled")?;
    shared
        .db
        .release_pool_slots(key)
        .or_log("db.release_pool_slots");
    crate::runnerlock::release_for_task(cfg, key);
    notify_held_dependents(shared, cfg, key, task.shadow);
    Ok(())
}

pub(super) async fn shadow_source_repo(
    cfg: &Config,
    task: &crate::db::Task,
) -> Result<std::path::PathBuf> {
    if let Some(r) = task.repo.as_deref().filter(|s| !s.is_empty()) {
        let p = std::path::PathBuf::from(r);
        if p.join(".git").exists() || p.join(".git").is_file() {
            return Ok(p);
        }
    }
    let cfg = cfg.clone();
    crate::util::spawn_blocking_in_span(move || crate::shadow::ensure_shadow_repo(&cfg))
        .await
        .map_err(|e| anyhow::anyhow!("ensure shadow repo task: {e}"))?
}

/// The working-tree diff for the review prompt. Bounded by the git timeout
/// and run on a blocking thread; a timeout, a spawn failure or a failing git
/// is "unavailable", never the empty-diff sentence.
pub(super) fn git_diff(wt: &std::path::Path) -> String {
    use crate::util::GitRun;
    let out = crate::util::blocking_here(|| {
        crate::util::git_capture()
            .args(["diff", "HEAD"])
            .current_dir(wt)
            .git_output()
    });
    match out {
        Ok(o) if o.status.success() => {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            if s.len() > 80_000 {
                crate::util::truncate_utf8_in_place(&mut s, 80_000);
                s.push_str("\n…truncated…\n");
            }
            if s.trim().is_empty() {
                "(no unstaged diff; review the branch)".into()
            } else {
                s
            }
        }
        _ => "(git diff unavailable)".into(),
    }
}

pub(super) fn grok_fork_from(
    db: &Db,
    key: &str,
    provider: &Provider,
    new_session: bool,
    pending: &[crate::db::Message],
    session: Option<&str>,
) -> Result<Option<String>> {
    if provider.kind != "grok" || new_session {
        return Ok(None);
    }
    let retry = pending
        .iter()
        .any(|m| m.source == "verify" || m.source == "review")
        || matches!(
            db.last_run_outcome(key)?.as_deref(),
            Some("stalled" | "verify_failed")
        );
    if retry {
        Ok(session.filter(|s| !s.is_empty()).map(|s| s.to_string()))
    } else {
        Ok(None)
    }
}

/// The task's own branch, for a task that ran before and comes back after gc
/// removed its tree (#282). `None` for a first run (a leftover branch of the
/// same name is reset, as before), when the branch has no commit the base
/// lacks, and when the start commit is pinned (a proof lane starts at the
/// pull request head, not where the task left off).
/// A chat turn could still run on another provider later: one that is not
/// `current`, not tried, enabled and has its CLI (it may be busy, cooling or
/// limited right now).
fn assistant_other_provider_later(
    db: &Db,
    cfg: &Config,
    task: &crate::db::Task,
    current: &Provider,
) -> bool {
    let tried: Vec<&str> = task
        .tried
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .collect();
    let order = cfg.assistant_order_for(&task.key);
    let names: Vec<&str> = if order.is_empty() {
        cfg.providers.iter().map(|p| p.name.as_str()).collect()
    } else {
        order.iter().map(String::as_str).collect()
    };
    names.into_iter().any(|n| {
        n != current.name
            && !tried.contains(&n)
            && cfg.provider(n).is_some_and(|p| {
                p.cli.exists()
                    && db
                        .enabled_override(&p.name)
                        .ok()
                        .flatten()
                        .unwrap_or(p.enabled)
            })
    })
}

pub(super) fn resume_branch(
    db: &Db,
    repo: &std::path::Path,
    branch_prefix: &str,
    key: &str,
    start_rev: &str,
    base_branch: &str,
) -> Option<String> {
    if start_rev != base_branch {
        return None;
    }
    let ran_before = db.list_runs(Some(key)).is_ok_and(|runs| !runs.is_empty());
    if !ran_before {
        return None;
    }
    let branch = worktree::task_branch(repo, branch_prefix, key)?;
    if worktree::is_merged_into(repo, &branch, start_rev) {
        // The task committed nothing of its own (or it was merged): a new
        // tree from the base branch is the same or newer.
        return None;
    }
    tracing::info!(branch = %branch, "worktree is gone; continuing on the task branch");
    Some(branch)
}

pub(super) fn spawn_workspace_changed(previous: Option<&str>, next: &std::path::Path) -> bool {
    match previous.map(str::trim).filter(|s| !s.is_empty()) {
        None => false,
        Some(prev) => !crate::config::paths_eq(std::path::Path::new(prev), next),
    }
}

/// After an interrupt: can the next run resume this run's session? Yes if
/// the CLI reported one, or if it was an existing session atr resumed. A
/// brand-new atr-chosen id (Grok `--session-id`) the CLI never confirmed
/// may not exist on disk yet, so start fresh instead of a failing resume.
pub(super) fn interrupted_session_resumable(
    reported: Option<&str>,
    session: Option<&str>,
    new_session: bool,
) -> bool {
    reported.is_some_and(|s| !s.is_empty())
        || (!new_session && session.is_some_and(|s| !s.is_empty()))
}

pub(super) fn ensure_session(
    db: &Db,
    key: &str,
    provider: &Provider,
) -> Result<(Option<String>, bool)> {
    // Never resume another provider's session. Sessions are stored per
    // (task, provider); the task-level session_id is only the current one.
    if let Some(s) = db.task_session(key, &provider.name)? {
        if !s.is_empty() {
            return Ok((Some(s), false));
        }
    }
    if provider.session_id_flag.is_empty() {
        return Ok((None, false));
    }
    let sid = new_session_uuid();
    db.set_provider_session(key, Some(&provider.name), Some(&sid))?;
    Ok((Some(sid), true))
}

/// Claim a pool slot, or `None` when the task must wait.
///
/// Ownership is a `pool_slots` row keyed by task id, taken in one transaction
/// (`Db::allocate_pool_slot`). A stored worktree path is only a preference:
/// it is never used while another live task owns that directory. `None` also
/// means the directory we would have checked out belongs to someone else; the
/// claim is dropped so the next pass can take a different slot.
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_pool_slot(
    db: &Db,
    root: &std::path::Path,
    repo: &std::path::Path,
    provider: &str,
    key: &str,
    existing: Option<&std::path::Path>,
    max_slots: u32,
    inflight: &[String],
) -> Result<Option<(u32, std::path::PathBuf)>> {
    let max_slots = max_slots.max(1);
    let paths: Vec<std::path::PathBuf> = (0..max_slots)
        .map(|slot| worktree::pool_slot_path(root, repo, provider, slot))
        .collect();
    let candidates: Vec<(u32, &std::path::Path)> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| (i as u32, path.as_path()))
        .collect();
    let Some(slot) = db.allocate_pool_slot(key, &candidates, existing, inflight)? else {
        return Ok(None);
    };
    let dest = paths
        .get(slot as usize)
        .cloned()
        .unwrap_or_else(|| worktree::pool_slot_path(root, repo, provider, slot));
    if let Some(other) = db.worktree_blocked_by(&dest, key, inflight)? {
        tracing::error!(
            other = %other,
            slot,
            worktree = %dest.display(),
            "refusing to check out a worktree another live task owns"
        );
        db.release_pool_slots(key)?;
        return Ok(None);
    }
    Ok(Some((slot, dest)))
}

pub(super) fn record_run_usage(
    db: &Db,
    run_id: i64,
    turn_id: Option<i64>,
    provider: &Provider,
    result: &runner::RunResult,
    is_resume: bool,
    sent_session: bool,
) -> Result<Option<(crate::providers::UsageNumbers, Option<serde_json::Value>)>> {
    let (u, raw_val, raw) = if provider.kind == "agy" {
        // agy (#524): the last raw is the stream-json `result`, whose usage
        // is the whole conversation's running total. This run's tokens are
        // the finished steps the runner added up into `result.usage`; with
        // no step, the total only when the conversation is this run. Whether
        // it is goes by `sent_session` (`--conversation` was passed), not
        // `is_resume`: a run back on agy after a failover continues its stored
        // conversation with `is_resume` false (#533).
        let Some((u, record)) =
            crate::providers::agy_run_usage(&result.usage, &result.usage_raw, sent_session)
        else {
            tracing::info!(
                run_id,
                "agy run has no step usage and its result total may hold earlier turns; usage unknown"
            );
            return Ok(None);
        };
        let raw = record.to_string();
        (u, Some(record), raw)
    } else if let Some(u) =
        crate::providers::events_run_usage(&provider.kind, &result.usage, &result.usage_raw)
    {
        // #670: opencode's step events are per step and are added up; the
        // other kinds repeat running totals, so their last event is the run.
        let record = crate::providers::events_usage_record(&provider.kind, &u, &result.usage_raw);
        let raw = record.to_string();
        (u, Some(record), raw)
    } else if result.usage.input
        + result.usage.output
        + result.usage.cache_read
        + result.usage.cache_write
        > 0
        || result.usage.cost_usd.is_some()
    {
        (result.usage.clone(), None, "{}".into())
    } else {
        return Ok(None);
    };
    db.insert_usage(
        run_id,
        turn_id,
        &provider.name,
        u.input,
        u.output,
        u.cache_read,
        u.cache_write,
        u.cost_usd,
        Some(usage_cost_kind(u.cost_usd)),
        &raw,
    )?;
    db.set_usage_resume(run_id, is_resume)?;
    Ok(Some((u, raw_val)))
}

/// True when this run is resuming the same provider session directly after
/// a `run_timeout` wall-clock cap hit.
pub(super) fn is_cap_same_session_retry(
    resume_delta: bool,
    prior: &[crate::db::RunRow],
    provider_name: &str,
    session: Option<&str>,
) -> bool {
    if !resume_delta {
        return false;
    }
    let Some(last) = prior.last() else {
        return false;
    };
    last.outcome.as_deref() == Some(crate::config::RUN_TIMEOUT_OUTCOME)
        && last.provider == provider_name
        && last
            .session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_none_or(|sid| Some(sid) == session)
}

/// The run's cache-hit ratio when it is below `threshold`, from the usage
/// stored for the run (#533), not the runner's sum: for agy the sum can be
/// empty (a one-turn total) or differ from the stored row. No stored usage
/// (an agy run whose tokens are unknown) means no ratio.
pub(super) fn low_cache_hit(
    kind: &str,
    stored: Option<&crate::providers::UsageNumbers>,
    threshold: f64,
) -> Option<f64> {
    cache_hit_ratio(kind, stored?).filter(|r| *r < threshold)
}

/// Low-cache warning is only meaningful after a session has had a successful
/// run. A stall (or a brand-new session) is a cold first run.
pub(super) fn should_warn_low_cache(db: &Db, key: &str, session: Option<&str>) -> Result<bool> {
    let Some(sid) = session.filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    Ok(db.successful_session_runs(key, sid)? > 0)
}

/// A background grok billing probe under way for one provider (#540);
/// dropping it (the probe ended, or its task was dropped) frees the name.
struct BillingProbe(String);

impl BillingProbe {
    fn running() -> &'static Mutex<std::collections::HashSet<String>> {
        static R: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
            std::sync::OnceLock::new();
        R.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
    }

    /// `None` while a probe for `provider` is under way.
    fn start(provider: &str) -> Option<Self> {
        crate::util::lock_or_recover(Self::running())
            .insert(provider.to_string())
            .then(|| BillingProbe(provider.to_string()))
    }
}

impl Drop for BillingProbe {
    fn drop(&mut self) {
        crate::util::lock_or_recover(Self::running()).remove(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn git_ok(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("spawn git");
        assert!(st.success(), "git {args:?} failed in {}", dir.display());
    }

    fn install_blocking_fsmonitor(dir: &Path, repo: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let entered = dir.join("fsmonitor-entered");
        let release = dir.join("fsmonitor-release");
        let exited = dir.join("fsmonitor-exited");
        let hook = dir.join("fsmonitor.sh");
        let script = format!(
            "#!/bin/sh\n\
             : > '{}'\n\
             i=0\n\
             while [ ! -f '{}' ] && [ \"$i\" -lt 200 ]; do\n\
                 sleep 0.05\n\
                 i=$((i + 1))\n\
             done\n\
             : > '{}'\n\
             exit 0\n",
            entered.display(),
            release.display(),
            exited.display()
        );
        crate::test_exec::write_exec(&hook, &script);
        git_ok(repo, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
        (entered, release, exited)
    }

    fn make_task_env(
        dir: &Path,
        key: &str,
        output: &str,
    ) -> (Arc<Shared>, Config, Provider, PathBuf) {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-q", "-b", "main"]);
        git_ok(&repo, &["config", "user.email", "t@example.com"]);
        git_ok(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("README.md"), "init\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-qm", "init"]);

        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        let cli = if Path::new("/usr/bin/true").exists() {
            "/usr/bin/true"
        } else {
            "/bin/true"
        };
        let toml_text = format!(
            "listen = \"127.0.0.1:0\"\n\
             state_db = \"{db}\"\n\
             worktree_root = \"{wt}\"\n\
             repo_path = \"{repo}\"\n\
             system_prompt_file = \"{prompt}\"\n\
             display_timezone = \"UTC\"\n\
             [verify]\n\
             enabled = false\n\
             [review]\n\
             enabled = false\n\
             [scratch]\n\
             enabled = false\n\
             [[provider]]\n\
             name = \"claude\"\n\
             kind = \"claude\"\n\
             cli = \"{cli}\"\n",
            db = dir.join("state.db").display(),
            wt = dir.join("wt").display(),
            repo = repo.display(),
            prompt = dir.join("p.md").display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&toml_text).unwrap();
        let cfg = Config::from_raw(raw).unwrap();
        let provider = cfg.providers[0].clone();
        let shared = Shared::from_config(dir.join("atr.toml"), cfg.clone()).unwrap();

        shared
            .db
            .upsert_task_spec(
                key,
                &repo.to_string_lossy(),
                None,
                Some("git"),
                Some(output),
                Some(""),
                Some("cli"),
            )
            .unwrap();
        shared
            .db
            .set_worktree(key, &repo.to_string_lossy())
            .unwrap();
        shared.db.set_status(key, "running").unwrap();
        (shared, cfg, provider, repo)
    }

    fn run_result_ok() -> runner::RunResult {
        runner::RunResult {
            outcome: "success".into(),
            exit_code: Some(0),
            session_id: None,
            usage: crate::providers::UsageNumbers::default(),
            usage_raw: Vec::new(),
            snippet: "done".into(),
            classified: None,
            stderr: String::new(),
        }
    }

    /// Spawn a sibling task on the same single-worker multi-thread runtime
    /// that must make async progress while git is actively hung inside the
    /// fsmonitor hook, then release the hook.
    fn spawn_progress_sibling(
        entered: PathBuf,
        release: PathBuf,
        exited: PathBuf,
    ) -> (Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
        let progressed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&progressed);
        let handle = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
            while !entered.exists() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            if entered.exists() && !exited.exists() {
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                if !exited.exists() {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            let _ = std::fs::write(&release, "go\n");
        });
        (progressed, handle)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn sibling_task_progresses_while_git_is_hung_in_noop_reason() {
        let dir = tempfile::tempdir().unwrap();
        let key = "mt-noop";
        let (shared, cfg, provider, repo) = make_task_env(dir.path(), key, "pr");
        let run_id = shared.db.start_run(key, &provider.name, "").unwrap();
        shared
            .db
            .insert_event(
                run_id,
                "result",
                &serde_json::json!({"type": "result", "subtype": "success", "result": "done"})
                    .to_string(),
            )
            .unwrap();
        let turn_id = shared.db.start_turn(run_id, key).unwrap();
        let task = shared.db.get_task(key).unwrap().unwrap();
        let (entered, release, exited) = install_blocking_fsmonitor(dir.path(), &repo);

        let (progressed, sibling) = spawn_progress_sibling(entered, release.clone(), exited);
        let prep = PreparedTask {
            cfg: cfg.clone(),
            assistant: false,
            stages: crate::telegram::turn::Stages::start(),
            provider: provider.clone(),
            task: task.clone(),
            pending: Vec::new(),
            soft_model: None,
        };
        let resolved = ResolvedTarget {
            entry: None,
            ws_kind: crate::task::WorkspaceKind::Git,
            output_kind: crate::task::OutputKind::PullRequest,
            repo: repo.clone(),
            branch_prefix: "atr".into(),
            base_branch: "main".into(),
            start_rev: "main".into(),
            pr_head: None,
            proof_settings: None,
            preflight_build: None,
            preflight_ran: false,
            target: None,
            branch_tip: None,
        };
        let ws = PreparedWorkspace {
            wt: repo.clone(),
            check_only_baseline: None,
            hardened: false,
            records_shadow: false,
            proof_head: None,
        };
        let sess = StartedSession {
            attempt: None,
            prefix: String::new(),
            assistant_fresh: false,
            run_id,
            turn_id,
            session: None,
            new_session: true,
            fork_from: None,
            cache_sig: crate::cache_miss::RequestSignature::from_run(&provider, ""),
            session_idle: None,
            previous_sig: None,
        };
        let res = run_result_ok();
        let eval = evaluate_post_run_checks(
            &shared.db, key, &prep, &resolved, &ws, &sess, &None, &None, &res,
        )
        .await;
        let _ = std::fs::write(&release, "go\n");
        sibling.await.unwrap();
        if let Err(e) = eval {
            panic!("evaluate_post_run_checks failed: {e:#}");
        }
        assert!(
            progressed.load(Ordering::SeqCst),
            "sibling task must run while noop_reason is blocked in git"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn sibling_task_progresses_while_git_is_hung_in_finalize() {
        let dir = tempfile::tempdir().unwrap();
        let key = "mt-finalize";
        let (shared, cfg, provider, repo) = make_task_env(dir.path(), key, "reply");
        let run_id = shared.db.start_run(key, &provider.name, "").unwrap();
        shared
            .db
            .insert_event(
                run_id,
                "result",
                &serde_json::json!({"type": "result", "subtype": "success", "result": "done"})
                    .to_string(),
            )
            .unwrap();
        shared.db.finish_run(run_id, "success", Some(0)).unwrap();
        let task = shared.db.get_task(key).unwrap().unwrap();
        let (entered, release, exited) = install_blocking_fsmonitor(dir.path(), &repo);

        let (progressed, sibling) = spawn_progress_sibling(entered, release.clone(), exited);
        let res = run_result_ok();
        let settled = settle_success_outcome(
            &shared, key, &cfg, false, &provider, &task, None, &repo, run_id, &res, None,
        )
        .await;
        let _ = std::fs::write(&release, "go\n");
        sibling.await.unwrap();
        assert!(settled.is_ok(), "{settled:?}");
        assert!(
            progressed.load(Ordering::SeqCst),
            "sibling task must run while finish_waiting/finalize is blocked in git"
        );
    }
}
