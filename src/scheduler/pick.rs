use super::*;

/// Why `pick_provider` returned nothing, when a strict class list is the cause.
pub(super) struct Pick {
    pub(super) provider: Option<Provider>,
    /// Set only for a strict class list. Visible on a waiting task and on
    /// the failover failure line.
    pub(super) strict_reason: Option<String>,
    /// Every name on the strict list has been tried, or none of them can run.
    pub(super) strict_exhausted: bool,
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

pub(super) fn pick_detail(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Result<Pick> {
    let tried = task
        .tried
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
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
            None => Pick::use_provider(p.clone()),
            Some(_) => Pick::none(),
        });
    }

    // Telegram assistant with `[telegram.assistant] providers`: the first
    // listed provider that is usable right now; wait while a listed one is
    // only busy/cooling; fall through when none of them can ever run.
    // A per-chat `/assistant` pin or `@provider` hint wins over the list.
    // This list is unchanged by class labels.
    if crate::telegram::is_assistant_key(&task.key)
        && task.provider_hint.is_empty()
        && !cfg.telegram.assistant.providers.is_empty()
    {
        match list_pick(
            cfg,
            db,
            inflight,
            &tried,
            clock,
            &cfg.telegram.assistant.providers,
            |_| true,
        )? {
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
                return Ok(Pick::use_provider(p.clone()));
            }
        }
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
        }
    }

    fn use_provider(provider: Provider) -> Self {
        Self {
            provider: Some(provider),
            strict_reason: None,
            strict_exhausted: false,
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
    }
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
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let inflight = crate::util::lock_or_recover(&shared.inflight).clone();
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
/// else `None` (first available, decided at dispatch).
pub fn assistant_provider_now(shared: &Shared) -> Option<String> {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let ast = &cfg.telegram.assistant;
    if !ast.providers.is_empty() {
        return listed_provider_now(shared, &ast.providers);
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
    if existing {
        return Ok(None);
    }
    let (cooling, degraded) = db.provider_blocked(&p.name)?;
    if cooling || crate::quota::limit_reset_active(db, &p.name, clock)? {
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
