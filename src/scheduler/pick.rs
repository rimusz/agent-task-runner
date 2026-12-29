use super::*;

/// Why `pick_provider` returned nothing, when a strict class list is the cause.
pub(super) struct Pick {
    pub(super) provider: Option<Provider>,
    /// Set only for a strict class list. Visible on a waiting task and on
    /// the failover failure line.
    pub(super) strict_reason: Option<String>,
    /// Every name on the strict list has been tried, or none of them can run.
    pub(super) strict_exhausted: bool,
    /// One-line smart-router decision reason (when `[hub.router]` is active).
    pub(super) route_reason: Option<String>,
    /// Specific model picked by the smart router (e.g. `agy` Claude fallback
    /// when Gemini quota is over threshold).
    pub(super) routed_model: Option<String>,
}

pub fn pick_provider(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Result<Option<Provider>> {
    Ok(pick_detail(cfg, db, inflight, task, clock)?.provider)
}

/// Short reason when a strict class list is why this task has no provider.
/// Empty when a provider is available, or when the wait is for something else.
pub fn strict_wait_reason(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Option<String> {
    if !cfg.label_policy(&task.labels).is_strict_list() {
        return None;
    }
    let pick = pick_detail(cfg, db, inflight, task, clock).ok()?;
    if pick.provider.is_some() {
        return None;
    }
    pick.strict_reason
}

/// Why a queued task has no provider when some of the providers it may use
/// are cooling down or past a stated quota (#361): `providers cooling: agy
/// until Dec 8 17:09 UTC, grok until Dec 8 16:55 UTC`. `None` when a provider can take
/// it now or none of its providers is cooling.
pub fn cooldown_wait_reason(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Option<String> {
    if task.status != "queued" {
        return None;
    }
    let pick = pick_detail(cfg, db, inflight, task, clock).ok()?;
    if pick.provider.is_some() {
        return None;
    }
    let class = cfg.label_policy(&task.labels);
    let names: Vec<String> = match class.providers.as_ref().filter(|n| !n.is_empty()) {
        Some(names) => names.clone(),
        None => cfg.providers.iter().map(|p| p.name.clone()).collect(),
    };
    let now = clock.now();
    let mut cooling = Vec::new();
    for name in &names {
        let Some(p) = cfg.provider(name) else {
            continue;
        };
        let enabled = db
            .enabled_override(&p.name)
            .ok()
            .flatten()
            .unwrap_or(p.enabled);
        if !enabled || !p.cli.exists() {
            continue;
        }
        let until = [
            db.cooldown_until(&p.name).ok().flatten(),
            db.quota_reset_at(&p.name).ok().flatten(),
        ]
        .into_iter()
        .flatten()
        .filter_map(|s| crate::rfc3339::parse(&s))
        .filter(|t| *t > now)
        .max();
        if let Some(t) = until {
            cooling.push(format!(
                "{} until {}",
                p.name,
                cfg.display_timezone.format_short(t)
            ));
        }
    }
    (!cooling.is_empty()).then(|| format!("providers cooling: {}", cooling.join(", ")))
}

/// A provider pick that also knows about worktree pool slots (#212).
pub(super) struct SlotPick {
    pub(super) pick: Pick,
    /// Set when the task has no provider only because the pool slots of the
    /// one it would run on are all owned by other tasks.
    pub(super) blocked: Option<crate::poolslots::SlotBlock>,
    /// Providers passed over because finished tasks hold their slots.
    pub(super) passed: Vec<String>,
}

/// [`pick_detail`], then make sure the chosen provider has a free worktree
/// pool slot for this task. When finished tasks with undelivered work hold
/// every slot, that provider is passed over and the next one the normal
/// rules allow is tried (a class list stays inside its list; a strict pin
/// never moves). Slots owned only by live tasks free themselves: wait.
pub(super) fn pick_with_slots(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Result<SlotPick> {
    let keys: Vec<String> = inflight.keys().cloned().collect();
    let mut pick = pick_detail(cfg, db, inflight, task, clock)?;
    let mut blocked = None;
    let mut passed: Vec<String> = Vec::new();
    while let Some(p) = pick.provider.as_ref() {
        let Some(block) =
            crate::util::blocking_here(|| crate::poolslots::pool_block(cfg, db, task, p, &keys))?
        else {
            break;
        };
        let name = p.name.clone();
        let held = block.held();
        blocked.get_or_insert(block);
        pick.provider = None;
        if !held || strictly_pinned(task) {
            break;
        }
        passed.push(name);
        let next = pick_detail_excluding(cfg, db, inflight, task, clock, &passed)?;
        match next.provider.as_ref() {
            Some(n) if !passed.contains(&n.name) => pick = next,
            _ => break,
        }
    }
    if pick.provider.is_some() {
        blocked = None;
    } else {
        passed.clear();
    }
    Ok(SlotPick {
        pick,
        blocked,
        passed,
    })
}

/// `waiting for a worktree slot: held by <task> (<reason>)` when that is why
/// a queued task is not starting (`atr status`, `atr tasks`, dashboard).
pub fn slot_wait_reason(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Option<String> {
    if task.status != "queued" || task.role == "parent" || task.role == "compare" {
        return None;
    }
    let sp = pick_with_slots(cfg, db, inflight, task, clock).ok()?;
    sp.blocked.map(|b| b.reason())
}

pub(super) fn pick_detail(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Result<Pick> {
    pick_detail_excluding(cfg, db, inflight, task, clock, &[])
}

/// [`pick_detail`] that also skips `exclude`, exactly like providers the
/// task already tried, without counting them as retries.
pub(super) fn pick_detail_excluding(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
    exclude: &[String],
) -> Result<Pick> {
    let tried = task
        .tried
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .chain(exclude.iter().map(String::as_str))
        .collect::<Vec<_>>();

    let needs = crate::task::task_needs(&task.needs, &task.labels);
    if waiting_for_desktop(cfg, &needs) {
        tracing::debug!(task = %task.key, "desktop task waiting for an unlocked graphical session");
        return Ok(Pick::none());
    }
    let capable = |p: &Provider| provider_has(p, &needs);
    let class = cfg.label_policy(&task.labels);

    // Strict pin (compare arm, or a task that set a model): only that provider,
    // ever. Busy, cooling, degraded or over quota means wait; disabled/missing
    // is failed by the dispatcher. An explicit model pin wins over a class list,
    // even when that provider is outside the list.
    if strictly_pinned(task) {
        let Some(name) = strict_provider(task) else {
            return Ok(Pick::none());
        };
        // A model pin never fails over, so `tried` can only be a leftover from
        // soft runs before the model was set.
        if task.pin_strict && tried.contains(&name) {
            return Ok(Pick::none());
        }
        let Some(p) = cfg.provider(name).filter(|p| capable(p)) else {
            return Ok(Pick::none());
        };
        // A stall retry resumes on the same provider despite the degraded
        // mark it just set, exactly like a soft-pinned task.
        let resuming = task.stall_retries > 0 || (task.pin_strict && task.session_id.is_some());
        return Ok(match unavailable(cfg, p, db, inflight, resuming, clock)? {
            None => {
                let mut pick = Pick::use_provider(p.clone());
                if cfg.hub.router_active() {
                    let model =
                        (!task.model_override.is_empty()).then_some(task.model_override.as_str());
                    pick.route_reason = Some(strict_pin_reason(cfg, &p.name, model));
                }
                pick
            }
            Some(_) => Pick::none(),
        });
    }

    // Telegram assistant with `[telegram.assistant] providers` (or, with
    // neither `providers` nor `provider` set, every provider with Grok Build
    // first, #400): the first listed provider that is usable right now; wait
    // while a listed one is only busy/cooling; fall through when none of
    // them can ever run. A per-chat `/assistant` pin or `@provider` hint
    // wins over the list. This list is unchanged by class labels.
    let assistant_order =
        if crate::telegram::is_assistant_key(&task.key) && task.provider_hint.is_empty() {
            cfg.assistant_pick_order(&task.key)
        } else {
            Vec::new()
        };
    if !assistant_order.is_empty() {
        match list_pick(cfg, db, inflight, &tried, clock, &assistant_order, |_| true)? {
            ListPick::Use(p) => return Ok(Pick::use_provider(*p)),
            ListPick::Wait => return Ok(Pick::none()),
            ListPick::NoneUsable => {}
        }
    }

    let mut prefers = Vec::new();
    if crate::plan::is_driver_role(&task.role) {
        if let Some(d) = cfg.driver_name() {
            prefers.push(d);
        }
    }
    if let Some(pref) = task.provider.as_deref() {
        if !prefers.iter().any(|p| p == pref) {
            prefers.push(pref.to_string());
        }
    }
    if !task.provider_hint.is_empty() && !prefers.iter().any(|p| p == &task.provider_hint) {
        prefers.push(task.provider_hint.clone());
    }
    // A soft hint or driver role outside a strict class list would leave the
    // list, so it is skipped. One inside the list may still win. A strict
    // model pin was already handled above and always wins.
    if class.is_strict_list() {
        if let Some(names) = &class.providers {
            prefers.retain(|p| names.iter().any(|n| n == p));
        }
    }

    // TUI session list is a fallback after the class list, before the
    // global `[[provider]]` order.
    let tui_list = crate::tui::is_tui_key(&task.key) && !cfg.tui.providers.is_empty();

    for pref in &prefers {
        if tried.contains(&pref.as_str()) {
            continue;
        }
        if let Some(p) = cfg.provider(pref).filter(|p| capable(p)) {
            let is_existing = task.provider.as_deref() == Some(p.name.as_str());
            if let Some(reason) = unavailable(cfg, p, db, inflight, is_existing, clock)? {
                if reason == "full" {
                    // The preferred provider is at max_parallel. A strict class
                    // list still must not fall through to an unlisted provider.
                    if class.is_strict_list() {
                        return Ok(class_block(&class, false));
                    }
                    return Ok(Pick::none());
                }
            } else {
                let mut pick = Pick::use_provider(p.clone());
                if cfg.hub.router_active()
                    && !task.provider_hint.is_empty()
                    && pref == &task.provider_hint
                {
                    pick.route_reason = Some(strict_pin_reason(cfg, &p.name, None));
                }
                return Ok(pick);
            }
        }
    }

    // Smart router (#197): when active, reorder within the class list (or
    // provider pool) by difficulty tier, check every quota window (5h, 7d,
    // weekly, agy Gemini -> Claude), and record the one-line decision reason.
    if cfg.hub.router_active()
        && !crate::telegram::is_assistant_key(&task.key)
        && !crate::tui::is_tui_key(&task.key)
    {
        return router_pick(cfg, db, inflight, task, &tried, &needs, &class, clock);
    }

    if let Some(names) = class.providers.as_ref().filter(|n| !n.is_empty()) {
        match list_pick(cfg, db, inflight, &tried, clock, names, |p| capable(p))? {
            ListPick::Use(p) => return Ok(Pick::use_provider(*p)),
            ListPick::Wait if class.is_strict_list() => {
                return Ok(class_block(&class, false));
            }
            ListPick::Wait => return Ok(Pick::none()),
            ListPick::NoneUsable if class.is_strict_list() => {
                return Ok(class_block(&class, true));
            }
            ListPick::NoneUsable => {}
        }
    }

    if tui_list {
        match list_pick(cfg, db, inflight, &tried, clock, &cfg.tui.providers, |_| {
            true
        })? {
            ListPick::Use(p) => return Ok(Pick::use_provider(*p)),
            ListPick::Wait => return Ok(Pick::none()),
            ListPick::NoneUsable => {}
        }
    }

    for p in &cfg.providers {
        if tried.contains(&p.name.as_str()) || !capable(p) {
            continue;
        }
        if unavailable(cfg, p, db, inflight, false, clock)?.is_some() {
            continue;
        }
        return Ok(Pick::use_provider(p.clone()));
    }
    Ok(Pick::none())
}

impl Pick {
    fn none() -> Self {
        Self {
            provider: None,
            strict_reason: None,
            strict_exhausted: false,
            route_reason: None,
            routed_model: None,
        }
    }

    fn use_provider(provider: Provider) -> Self {
        Self {
            provider: Some(provider),
            strict_reason: None,
            strict_exhausted: false,
            route_reason: None,
            routed_model: None,
        }
    }
}

pub(super) fn class_block(class: &crate::config::LabelPolicy, exhausted: bool) -> Pick {
    let line = class
        .list_line()
        .unwrap_or_else(|| "class list".to_string());
    let strict_reason = Some(if exhausted {
        format!("no provider left in {line}")
    } else {
        format!("waiting on {line}")
    });
    Pick {
        provider: None,
        strict_reason,
        strict_exhausted: exhausted,
        route_reason: None,
        routed_model: None,
    }
}

fn strict_pin_reason(cfg: &Config, provider: &str, model: Option<&str>) -> String {
    let host = crate::hub::router::HostSummary::from_local(cfg);
    let pin = crate::hub::router::StrictPin {
        provider: provider.to_string(),
        model: model.map(str::to_string),
    };
    let tier = crate::hub::router::TierResult {
        base: crate::hub::router::DifficultyTier::Normal,
        effective: crate::hub::router::DifficultyTier::Normal,
        retries: 0,
    };
    crate::hub::router::route(
        tier,
        &[],
        &[],
        &cfg.hub.router,
        Some(&pin),
        &host,
        jiff::Timestamp::now(),
    )
    .reason
}

fn task_intake_kind(cfg: &Config, labels: &[&str]) -> Option<crate::hub_config::IntakeKind> {
    let has =
        |needle: &str| !needle.is_empty() && labels.iter().any(|l| l.eq_ignore_ascii_case(needle));
    if cfg.hub.research_labels.iter().any(|l| has(l)) || has(&cfg.hub.research_class_label) {
        Some(crate::hub_config::IntakeKind::Research)
    } else if cfg.hub.coding_labels.iter().any(|l| has(l))
        || has(&cfg.hub.coding_class_label)
        || cfg.github.coding_labels.iter().any(|l| has(l))
    {
        Some(crate::hub_config::IntakeKind::Coding)
    } else if cfg.hub.proof_labels.iter().any(|l| has(l)) || has(&cfg.hub.proof_class_label) {
        Some(crate::hub_config::IntakeKind::Proof)
    } else {
        None
    }
}

fn task_retry_count(db: &Db, task: &crate::db::Task, tried: &[&str]) -> u32 {
    let failed_runs = db
        .list_runs(Some(&task.key))
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.ended.is_some())
        // A proof verdict other than PASS (#685) is not a failed run.
        .filter(|r| {
            r.outcome.as_deref().is_none_or(|o| {
                o != "success" && crate::lane_verdict::Verdict::from_outcome(o).is_none()
            })
        })
        .count() as u32;
    let counters =
        (task.retry_attempt.max(0) + task.stall_retries.max(0) + task.verify_retries.max(0)) as u32;
    failed_runs.max(counters).max(tried.len() as u32)
}

#[allow(clippy::too_many_arguments)]
fn router_pick(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    tried: &[&str],
    needs: &[String],
    class: &crate::config::LabelPolicy,
    clock: &Clock,
) -> Result<Pick> {
    let labels: Vec<&str> = task
        .labels
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let kind = task_intake_kind(cfg, &labels);
    // `tried` may also carry providers passed over for held worktree slots;
    // only the task's own list counts as retries.
    let own_tried: Vec<&str> = task
        .tried
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .collect();
    let retries = task_retry_count(db, task, &own_tried);
    let tier = crate::hub::router::classify_tier(&labels, kind.as_ref(), &cfg.hub.router, retries);
    let class_list: Vec<String> = class
        .providers
        .as_ref()
        .filter(|n| !n.is_empty())
        .cloned()
        .unwrap_or_else(|| cfg.providers.iter().map(|p| p.name.clone()).collect());
    let plan_rows = crate::plan_usage::cached_rows();
    let mut states = crate::hub::router::states_from_local(cfg, db, &plan_rows, clock);
    let mut can_wait = false;
    for st in &mut states {
        if tried.contains(&st.name.as_str()) {
            st.available = false;
            st.unavailable_reason = Some("tried".into());
            continue;
        }
        let Some(p) = cfg.provider(&st.name) else {
            continue;
        };
        if !provider_has(p, needs) {
            st.available = false;
            st.unavailable_reason = Some("missing capability".into());
            continue;
        }
        if let Some(why) = unavailable(cfg, p, db, inflight, false, clock)? {
            // Let `router::route` evaluate `agy` plan_usage itself so the
            // routing reason names the exact exhausted family and windows.
            if !(p.kind == "agy"
                && why == "quota"
                && crate::quota::agy_plan_usage_over(db, p, clock)
                && !crate::reported::reported_over(db, p, clock).unwrap_or(false))
            {
                st.available = false;
                st.unavailable_reason = Some(why.into());
            }
            if why != "disabled" && why != "missing-cli" {
                can_wait = true;
            }
        }
    }
    let host = crate::hub::router::HostSummary::from_local(cfg);
    let decision = crate::hub::router::route(
        tier,
        &class_list,
        &states,
        &cfg.hub.router,
        None,
        &host,
        clock.now(),
    );
    if let Some(name) = decision.provider.as_deref() {
        if let Some(p) = cfg.provider(name) {
            let mut pick = Pick::use_provider(p.clone());
            pick.route_reason = Some(decision.reason);
            if decision.agy_fallback {
                pick.routed_model = decision.model;
            }
            return Ok(pick);
        }
    }
    if class.is_strict_list() {
        let mut blk = class_block(class, !can_wait && decision.skipped.is_empty());
        blk.route_reason = Some(decision.reason);
        return Ok(blk);
    }
    let mut none = Pick::none();
    none.route_reason = Some(decision.reason);
    Ok(none)
}

pub(super) enum ListPick {
    Use(Box<Provider>),
    Wait,
    NoneUsable,
}

/// Walk an ordered provider list, skipping `tried` ones.
/// `capable` filters the class list (`needs:`). Assistant and TUI lists pass
/// a filter that accepts every provider, which is today's behaviour.
pub(super) fn list_pick<F>(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    tried: &[&str],
    clock: &Clock,
    names: &[String],
    capable: F,
) -> Result<ListPick>
where
    F: Fn(&Provider) -> bool,
{
    let mut can_wait = false;
    for name in names {
        if tried.contains(&name.as_str()) {
            continue;
        }
        let Some(p) = cfg.provider(name) else {
            continue;
        };
        if !capable(p) {
            continue;
        }
        match unavailable(cfg, p, db, inflight, false, clock)? {
            None => return Ok(ListPick::Use(Box::new(p.clone()))),
            Some("disabled") | Some("missing-cli") => {}
            Some(reason) => {
                tracing::debug!(provider = %p.name, reason, "listed provider skipped");
                can_wait = true;
            }
        }
    }
    Ok(if can_wait {
        ListPick::Wait
    } else {
        ListPick::NoneUsable
    })
}

/// First name in `names` that is usable now, or the first still-enabled one
/// when every listed provider is only busy/cooling.
pub fn listed_provider_now(shared: &Shared, names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let cfg = shared.config.snapshot();
    let inflight = crate::util::lock_or_recover(&shared.run.inflight).clone();
    match list_pick(
        &cfg,
        &shared.db,
        &inflight,
        &[],
        &Clock::system(),
        names,
        |_| true,
    ) {
        Ok(ListPick::Use(p)) => Some(p.name),
        Ok(ListPick::Wait) => names
            .iter()
            .find(|n| {
                cfg.provider(n).is_some_and(|p| {
                    shared
                        .db
                        .enabled_override(&p.name)
                        .ok()
                        .flatten()
                        .unwrap_or(p.enabled)
                })
            })
            .cloned(),
        _ => None,
    }
}

/// The provider a new Telegram assistant turn would use right now (for the
/// "working…" message): `providers` list, else the single `provider` pin,
/// else the default order (Grok Build first, #400).
///
/// `key` is the chat's session key: a roster bot (#673) uses its own provider.
pub fn assistant_provider_now(shared: &Shared, key: &str) -> Option<String> {
    let cfg = shared.config.snapshot().with_bot_for_key(key);
    let ast = &cfg.telegram.assistant;
    let order = cfg.assistant_order();
    if !order.is_empty() {
        return listed_provider_now(shared, &order);
    }
    let pin = ast.provider.trim();
    (!pin.is_empty()).then(|| pin.to_string())
}

/// Provider lists every capability the task needs.
pub fn provider_has(p: &Provider, needs: &[String]) -> bool {
    needs.iter().all(|n| p.capabilities.iter().any(|c| c == n))
}

/// A `desktop` task must wait while no logged-in, unlocked graphical session
/// is available.
pub(super) fn waiting_for_desktop(cfg: &Config, needs: &[String]) -> bool {
    needs.iter().any(|n| n == "desktop") && !crate::desktop::session_ready(&cfg.desktop_check)
}

pub(super) fn log_skips(
    shared: &Shared,
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    chosen: &Provider,
    clock: &Clock,
) {
    if task.provider.as_deref() == Some(chosen.name.as_str()) {
        return;
    }
    for p in &cfg.providers {
        if p.name == chosen.name {
            break;
        }
        let reason = match unavailable(cfg, p, db, inflight, false, clock) {
            Ok(Some(r)) => r,
            _ => continue,
        };
        if reason == "quota" || reason == "limit" || reason == "cooldown" {
            tracing::info!(
                provider = %p.name,
                reason,
                task = %task.key,
                overflow = %chosen.name,
                "skipping provider"
            );
            if reason == "quota" {
                notify_run(
                    shared,
                    cfg,
                    notify::Event::QuotaSkip,
                    &format!(
                        "quota skip {} task={} overflow={}",
                        p.name, task.key, chosen.name
                    ),
                    task,
                );
            }
        }
    }
}

/// Why `p` cannot take a new task right now (`full`, `disabled`, …).
pub fn provider_skip_reason(
    cfg: &Config,
    p: &Provider,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    existing: bool,
    clock: &Clock,
) -> Result<Option<&'static str>> {
    unavailable(cfg, p, db, inflight, existing, clock)
}

pub(super) fn unavailable(
    cfg: &Config,
    p: &Provider,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    existing: bool,
    clock: &Clock,
) -> Result<Option<&'static str>> {
    let enabled = db
        .enabled_override(&p.name)
        .ok()
        .flatten()
        .unwrap_or(p.enabled);
    if !enabled {
        return Ok(Some("disabled"));
    }
    if !p.cli.exists() {
        return Ok(Some("missing-cli"));
    }
    let n = live_provider_count(db, inflight, &p.name);
    // `max_parallel = 0` defers to host task-type slots.
    if p.max_parallel > 0 && n >= p.max_parallel {
        return Ok(Some("full"));
    }
    if p.is_ollama() {
        let same_model = live_ollama_same_model(cfg, db, inflight, &p.model);
        if same_model >= 1 {
            return Ok(Some("full"));
        }
    }
    // A quota reset the CLI stated holds even the task whose session is on
    // this provider: resuming it (`--conversation <id>`) would only hit the
    // same quota again (#361). A plain cooldown or a degraded mark does not.
    let stated_reset = crate::quota::limit_reset_active(db, &p.name, clock)?;
    if existing && !stated_reset {
        return Ok(None);
    }
    let (cooling, degraded) = db.provider_blocked(&p.name)?;
    if cooling || stated_reset {
        return Ok(Some("limit"));
    }
    if degraded {
        return Ok(Some("degraded"));
    }
    if crate::quota::over_quota(db, p, clock)? {
        return Ok(Some("quota"));
    }
    Ok(None)
}

/// Use the task's model override on the provider it named. The pin keeps the
/// task there; the name check guards the id against any other provider.
/// State db meta key of a task's soft model (#402).
pub fn soft_model_key(key: &str) -> String {
    format!("task.soft_model.{key}")
}

/// A task's soft model (`/model`, `/task_model`, `/add --prefer`, #402):
/// applied only when no strict model is set and the run is on the task's
/// hinted provider. It never pins the task, so a limited or cooling
/// provider still falls back to the next one, which runs its own model.
/// Returns whether it was applied.
pub fn apply_soft_model(
    provider: &mut Provider,
    task: &crate::db::Task,
    db: &crate::db::Db,
) -> bool {
    if !task.model_override.is_empty() || provider.name != task.provider_hint {
        return false;
    }
    let Some(model) = db
        .meta_get(&soft_model_key(&task.key))
        .ok()
        .flatten()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
    else {
        return false;
    };
    if !crate::task::model_allowed(&provider.kind, &model) {
        tracing::warn!(task = %task.key, provider = %provider.name, %model, "ignoring unusable soft model");
        return false;
    }
    // A soft model that hit its limit is cooling: leave the pick to the
    // provider's own model chain (or its default) instead of retrying it.
    if db
        .cooled_models(&provider.name)
        .is_ok_and(|c| c.iter().any(|m| m == &model))
    {
        tracing::info!(task = %task.key, provider = %provider.name, %model, "soft model is cooling; using the provider's own choice");
        return false;
    }
    provider.model = model;
    true
}

pub fn apply_task_model(provider: &mut Provider, task: &crate::db::Task) {
    let model = task.model_override.as_str();
    if model.is_empty() {
        return;
    }
    if provider.name != task.provider_hint {
        tracing::info!(
            task = %task.key,
            provider = %provider.name,
            wanted = %task.provider_hint,
            "model override not applied; task is on another provider"
        );
        return;
    }
    if !crate::task::model_allowed(&provider.kind, model) {
        tracing::warn!(task = %task.key, provider = %provider.name, %model, "ignoring unusable model override");
        return;
    }
    provider.model = model.to_string();
}

pub(super) fn apply_task_agent(provider: &mut Provider, agent: &str) {
    let agent = agent.trim();
    if agent.is_empty() || !crate::deny::agent_supported(&provider.kind) {
        return;
    }
    if provider
        .extra_args
        .windows(2)
        .any(|w| w[0] == "--agent" && w[1] == agent)
    {
        return;
    }
    provider.extra_args.push("--agent".into());
    provider.extra_args.push(agent.to_string());
}

pub(crate) fn pick_driver_fallback(cfg: &Config, db: &Db) -> Option<Provider> {
    let empty = HashMap::new();
    let dummy = crate::db::Task {
        role: "review".into(),
        ..Default::default()
    };
    pick_provider(cfg, db, &empty, &dummy, &Clock::system())
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #685: a proof verdict is an answer, not a failed run the router
    /// should count.
    #[test]
    fn a_proof_verdict_is_not_a_retry() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("demo-1-ios", "/r", Some(1)).unwrap();
        let retries = |outcome: &str| {
            let run = db.start_run("demo-1-ios", "claude", "m").unwrap();
            db.finish_run(run, outcome, Some(0)).unwrap();
            let task = db.get_task("demo-1-ios").unwrap().unwrap();
            task_retry_count(&db, &task, &[])
        };
        for o in ["success", "proof_failed", "proof_flaky", "not_proven"] {
            assert_eq!(retries(o), 0, "{o}");
        }
        assert_eq!(retries("failed"), 1);
    }
}
