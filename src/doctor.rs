use crate::config::Config;
use crate::github_auth::Login;
use crate::providers::check_version;
use jiff::Timestamp;
use serde::Serialize;
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub checks: Vec<Check>,
    pub problems: usize,
}

impl Report {
    pub fn problems(&self) -> usize {
        self.problems
    }

    pub fn ok(&self) -> bool {
        !self.checks.iter().any(|c| c.status == Status::Fail)
    }

    pub fn format(&self) -> String {
        let mut out = String::new();
        let needs: Vec<&Check> = self
            .checks
            .iter()
            .filter(|c| c.status != Status::Ok)
            .collect();
        if !needs.is_empty() {
            out.push_str("Needs you:\n");
            for c in &needs {
                let tag = if c.status == Status::Fail {
                    "FAIL"
                } else {
                    "warn"
                };
                out.push_str(&format!("  {tag}  {}  {}\n", c.name, c.detail));
            }
            out.push('\n');
        }
        for c in &self.checks {
            let tag = match c.status {
                Status::Ok => "ok  ",
                Status::Warn => "warn",
                Status::Fail => "FAIL",
            };
            out.push_str(&format!("{tag}  {:<22} {}\n", c.name, c.detail));
            if c.status != Status::Ok {
                if let Some(h) = &c.hint {
                    out.push_str(&format!("      fix: {h}\n"));
                }
            }
        }
        out.push_str(&format!(
            "{} problem{}\n",
            self.problems,
            if self.problems == 1 { "" } else { "s" }
        ));
        out
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into())
    }

    /// FAIL lines about providers or auth, for the first-run bridge.
    pub fn provider_auth_fail_callout(&self) -> Option<String> {
        let fails: Vec<&Check> = self
            .checks
            .iter()
            .filter(|c| c.status == Status::Fail && is_provider_or_auth_check(&c.name))
            .collect();
        if fails.is_empty() {
            return None;
        }
        let mut out = String::from("Doctor FAIL (providers/auth) before continuing:\n");
        for c in fails {
            out.push_str(&format!("  {} — {}\n", c.name, c.detail));
            if let Some(h) = &c.hint {
                out.push_str(&format!("    fix: {h}\n"));
            }
        }
        Some(out)
    }
}

fn is_provider_or_auth_check(name: &str) -> bool {
    name.starts_with("cli ")
        || name.starts_with("auth ")
        || name.starts_with("gh ")
        || name.contains("provider")
}

/// With lessons on, the reflect provider must exist and be enabled.
/// `[telegram.assistant] providers` wins over `provider`; say so when both
/// are set so the single pin isn't silently ignored.
fn assistant_providers_check(checks: &mut Vec<Check>, cfg: &Config) {
    let ast = &cfg.telegram.assistant;
    if !ast.enabled {
        return;
    }
    if ast.both_set() {
        push(
            checks,
            "telegram assistant",
            Status::Warn,
            format!(
                "both provider = {:?} and providers = [{}] are set; providers wins",
                ast.provider.trim(),
                ast.providers.join(", ")
            ),
            Some("remove telegram.assistant.provider (or empty providers)".into()),
        );
    } else {
        push(
            checks,
            "telegram assistant",
            Status::Ok,
            format!("provider {}", ast.display()),
            None,
        );
    }
}

/// #549: `[hub] assistant_worker = "local"`: the hub service runs the chat
/// assistant with this config's `[telegram.assistant]` and providers. Says
/// the order it uses and warns about what would keep a turn from running.
/// `worker_root`: the `worktree_root` of the worker's `config.toml` beside
/// this file, when there is one.
fn hub_assistant_check(checks: &mut Vec<Check>, cfg: &Config, worker_root: Option<&Path>) {
    if !cfg.hub.enabled || !crate::hub_chat::assistant::local_mode(cfg) {
        return;
    }
    let name = "hub assistant";
    let mut warns: Vec<String> = Vec::new();
    let mut hints: Vec<String> = Vec::new();
    if !cfg.telegram.enabled && !cfg.slack.enabled {
        warns.push("neither [telegram] nor [slack] is on in this config".into());
        hints.push("turn the bot on here (`atr service move-bot hub`)".into());
    }
    if !cfg.telegram.assistant.enabled && !(cfg.slack.enabled && cfg.telegram.agent.enabled) {
        warns.push(
            "[telegram.assistant] enabled = false, so chat gets the \"assistant is off\" answer"
                .into(),
        );
        hints.push("set [telegram.assistant] enabled = true in this config".into());
    }
    let pin = cfg.telegram.assistant.provider.trim();
    let mut wanted = cfg.assistant_order();
    if wanted.is_empty() && !pin.is_empty() {
        wanted.push(pin.to_string());
    }
    let missing: Vec<&str> = wanted
        .iter()
        .filter(|n| cfg.provider(n).is_none_or(|p| !p.enabled))
        .map(String::as_str)
        .collect();
    if !wanted.is_empty() && missing.len() == wanted.len() {
        warns.push(format!(
            "no assistant provider is an enabled [[provider]] here ({})",
            missing.join(", ")
        ));
        hints.push("add the provider to this config, or name one it has".into());
    } else if !missing.is_empty() {
        warns.push(format!(
            "not an enabled [[provider]] here: {}",
            missing.join(", ")
        ));
    }
    if !cfg.hub.assistant_hosts.is_empty() {
        warns.push("[hub] assistant_hosts is ignored while the hub runs the assistant".into());
    }
    if worker_root.is_some_and(|w| crate::config::paths_eq(w, &cfg.worktree_root)) {
        warns.push(format!(
            "worktree_root {} is the worker's too; the assistant's workspace and session trees would be shared",
            cfg.worktree_root.display()
        ));
        hints.push(
            "give the hub its own worktree_root (for example a folder beside its state db)".into(),
        );
    }
    let order = format!(
        "runs in the hub service ([hub] assistant_worker = {:?}); {}",
        cfg.hub.assistant_worker.trim(),
        crate::telegram::chat_providers_line(cfg)
    );
    if warns.is_empty() {
        push(checks, name, Status::Ok, order, None);
    } else {
        push(
            checks,
            name,
            Status::Warn,
            format!("{order}; {}", warns.join("; ")),
            (!hints.is_empty()).then(|| hints.join("; ")),
        );
    }
}

/// The `worktree_root` of the worker's `config.toml` beside `config_path`
/// (the hub's `hub.toml`), when that file is another one and loads.
fn worker_root_beside(config_path: &Path) -> Option<std::path::PathBuf> {
    let beside = config_path.parent()?.join("config.toml");
    if beside == config_path || !beside.is_file() {
        return None;
    }
    crate::config::load_config(&beside)
        .ok()
        .map(|c| c.worktree_root)
}

/// Class lists (`[labels.<name>] providers`). A disabled name is a warning.
/// The check does not fail the doctor run.
fn class_list_checks(checks: &mut Vec<Check>, cfg: &Config) {
    for list in cfg.class_lists() {
        let disabled: Vec<&str> = list
            .providers
            .iter()
            .filter(|n| cfg.provider(n).is_some_and(|p| !p.enabled))
            .map(|s| s.as_str())
            .collect();
        if disabled.is_empty() {
            push(checks, "class list", Status::Ok, list.line(), None);
        } else {
            push(
                checks,
                "class list",
                Status::Warn,
                format!("{} (disabled: {})", list.line(), disabled.join(", ")),
                Some("enable that provider or remove it from the class list".into()),
            );
        }
    }
}

/// Compare judges on verify; without verify commands it can't pick a
/// winner, and `atr add --compare` refuses that repo.
fn compare_check(checks: &mut Vec<Check>, cfg: &Config) {
    if !cfg.verify.enabled {
        push(
            checks,
            "compare",
            Status::Ok,
            "off: [verify] is disabled, so `atr add --compare` refuses (compare can't judge)"
                .into(),
            None,
        );
        return;
    }
    let repos = cfg.effective_repos();
    let missing: Vec<String> = repos
        .iter()
        .filter(|r| crate::verify::commands_for(cfg, &r.path, &r.path).is_empty())
        .map(|r| r.name.clone())
        .collect();
    if missing.is_empty() {
        push(
            checks,
            "compare",
            Status::Ok,
            "verify commands set; compare can judge".into(),
            None,
        );
    } else {
        push(
            checks,
            "compare",
            Status::Warn,
            format!(
                "no verify commands for {}: compare can't judge there (`atr add --compare` refuses)",
                missing.join(", ")
            ),
            Some("set [verify] commands or a [[verify.repo]] entry with commands".into()),
        );
    }
}

fn lessons_check(checks: &mut Vec<Check>, cfg: &Config) {
    let on = cfg.lessons.enabled
        || cfg
            .effective_repos()
            .iter()
            .any(|r| r.lessons == Some(true));
    if !on {
        return;
    }
    let want = if cfg.lessons.provider.is_empty() {
        cfg.driver_name()
    } else {
        Some(cfg.lessons.provider.clone())
    };
    match want.as_deref().and_then(|n| cfg.provider(n)) {
        Some(p) if p.enabled => push(
            checks,
            "lessons",
            Status::Ok,
            format!("on; reflect provider {}", p.name),
            None,
        ),
        _ => push(
            checks,
            "lessons",
            Status::Warn,
            format!(
                "on, but reflect provider {} is missing or disabled; only manual lessons will be added",
                want.as_deref().unwrap_or("(none)")
            ),
            Some("set [lessons] provider to an enabled provider, or enable the driver".into()),
        ),
    }
}

fn swarm_awareness_check(checks: &mut Vec<Check>, cfg: &Config) {
    if !cfg.swarm_awareness.enabled {
        push(
            checks,
            "swarm awareness",
            Status::Ok,
            "disabled".into(),
            None,
        );
        return;
    }
    let mut supported = Vec::new();
    let mut unsupported = Vec::new();
    for p in cfg.providers.iter().filter(|p| p.enabled) {
        if crate::swarm::read_path_support(p).is_supported() {
            supported.push(p.name.clone());
        } else {
            unsupported.push(format!("{} ({})", p.name, p.kind));
        }
    }
    if supported.is_empty() && unsupported.is_empty() {
        push(
            checks,
            "swarm awareness",
            Status::Warn,
            "enabled, but no enabled providers".into(),
            Some("enable a provider with read-path stream events (claude, grok, agy, opencode, gemini)".into()),
        );
    } else if supported.is_empty() {
        push(
            checks,
            "swarm awareness",
            Status::Warn,
            format!(
                "enabled; read-path events unsupported on all enabled providers ({})",
                unsupported.join(", ")
            ),
            Some("overlap notes require a provider with read-path stream events (claude, grok, agy, opencode, gemini)".into()),
        );
    } else if !unsupported.is_empty() {
        push(
            checks,
            "swarm awareness",
            Status::Ok,
            format!(
                "enabled; read-path events supported ({}); unsupported ({})",
                supported.join(", "),
                unsupported.join(", ")
            ),
            None,
        );
    } else {
        push(
            checks,
            "swarm awareness",
            Status::Ok,
            format!(
                "enabled; read-path events supported ({})",
                supported.join(", ")
            ),
            None,
        );
    }
}

fn timezone_check(checks: &mut Vec<Check>, cfg: &Config) {
    match &cfg.timezone_error {
        Some(err) => push(
            checks,
            "timezone",
            Status::Warn,
            err.clone(),
            Some(
                "set [ui] timezone (or display_timezone) to an IANA name such as Asia/Dubai, or local"
                    .into(),
            ),
        ),
        None => push(
            checks,
            "timezone",
            Status::Ok,
            cfg.display_timezone.label.clone(),
            None,
        ),
    }
}

/// Unknown keys are ignored on load (so rollbacks work); surface them here.
fn unknown_keys_check(checks: &mut Vec<Check>, cfg: &Config) {
    if cfg.unknown_keys.is_empty() {
        return;
    }
    let list: Vec<String> = cfg.unknown_keys.iter().map(|k| k.to_string()).collect();
    push(
        checks,
        "config keys",
        Status::Warn,
        format!("ignored unknown key(s): {}", list.join(", ")),
        Some(
            "fix the typo, remove the key, or upgrade atr if it belongs to a newer version".into(),
        ),
    );
}

/// A configured `model` atr drops before spawning (a bare alias such as
/// `opus`): the CLI then runs on its own default, which is easy to miss.
fn provider_model_checks(checks: &mut Vec<Check>, cfg: &Config) {
    for p in cfg.providers.iter().filter(|p| p.enabled) {
        let Some(why) = crate::tui::unusable_model_reason(&p.kind, &p.model) else {
            continue;
        };
        push(
            checks,
            &format!("model {}", p.name),
            Status::Warn,
            format!("{why}; no --model is passed, so the CLI picks its default"),
            Some(format!("atr providers model {} <full model id>", p.name)),
        );
    }
}

/// Queued tasks that cannot start because finished tasks with undelivered
/// work hold every worktree pool slot they could use (#212).
fn held_slots_check(checks: &mut Vec<Check>, cfg: &Config) {
    if !cfg.cache.worktree_pool || !cfg.state_db.exists() {
        return;
    }
    let Ok(db) = crate::db::Db::open(&cfg.state_db) else {
        return;
    };
    held_slots_check_with_db(checks, cfg, &db);
    held_slot_age_check_with_db(checks, cfg, &db, jiff::Timestamp::now());
}

/// Slots finished tasks have held too long (#364): with `[worktree]
/// held_slot_release_after` off, any held past its 24h default; with it on,
/// any already due (atr serve releases those within a minute, so one that
/// stays means serve is not running or the release keeps failing).
pub(crate) fn held_slot_age_check_with_db(
    checks: &mut Vec<Check>,
    cfg: &Config,
    db: &crate::db::Db,
    now: jiff::Timestamp,
) {
    let Ok(held) = crate::poolslots::held(cfg, db, now) else {
        return;
    };
    let task_limit = cfg
        .worktree
        .held_slot_release_after
        .unwrap_or(crate::config::HELD_SLOT_RELEASE_AFTER_DEFAULT);
    // A session's slot ages by its own opt-in key; with that off it is never
    // released and never warned about here.
    let limit_of = |h: &crate::poolslots::HeldSlot| {
        if crate::poolslots::is_session_key(&h.holder.task) {
            cfg.worktree.held_slot_idle_release
        } else {
            Some(task_limit)
        }
    };
    // Only the rows that pass the filter are warned about, and the hint
    // follows those rows.
    let warned: Vec<&crate::poolslots::HeldSlot> = held
        .iter()
        .filter(|h| match h.release {
            crate::poolslots::AutoRelease::Off => {
                limit_of(h).is_some_and(|l| h.held_for(now).is_some_and(|d| d > l))
            }
            // atr serve releases a due slot within a minute: only one left
            // well past its time is news.
            crate::poolslots::AutoRelease::Due => limit_of(h).is_some_and(|l| {
                h.held_for(now)
                    .is_some_and(|d| d > l + std::time::Duration::from_secs(600))
            }),
            _ => false,
        })
        .collect();
    if warned.is_empty() {
        return;
    }
    let over: Vec<String> = warned
        .iter()
        .map(|h| {
            format!(
                "{} ({}) held by {} for {}",
                h.name,
                h.repo,
                h.holder.task,
                h.held_for(now)
                    .map(crate::poolslots::human_age)
                    .unwrap_or_else(|| "?".into())
            )
        })
        .collect();
    let session =
        |h: &&&crate::poolslots::HeldSlot| crate::poolslots::is_session_key(&h.holder.task);
    let stuck = "if it stays, look for `held slot auto-release skipped` in the serve log, or free it with `atr slots release <task>`";
    let mut hints: Vec<String> = Vec::new();
    if warned
        .iter()
        .any(|h| !session(&h) && matches!(h.release, crate::poolslots::AutoRelease::Off))
    {
        hints.push("auto-release is off: set `[worktree] held_slot_release_after` (`atr config set worktree.held_slot_release_after 24h`), or free one with `atr slots release <task>` (the work is saved under refs/atr/leftover/...)".into());
    }
    if warned
        .iter()
        .any(|h| !session(&h) && matches!(h.release, crate::poolslots::AutoRelease::Due))
    {
        hints.push(format!("past `[worktree] held_slot_release_after`: a running `atr serve` releases it within a minute; {stuck}"));
    }
    if warned.iter().any(|h| session(&h)) {
        hints.push(format!("a session slot is past `[worktree] held_slot_idle_release`: a running `atr serve` releases it within a minute; {stuck}"));
    }
    let hint = hints.join(" ");
    push(
        checks,
        "held slot age",
        Status::Warn,
        over.join("; "),
        Some(hint),
    );
}

pub(crate) fn held_slots_check_with_db(checks: &mut Vec<Check>, cfg: &Config, db: &crate::db::Db) {
    let inflight = std::collections::HashMap::new();
    let clock = crate::clock::Clock::system();
    let blocked: Vec<String> = db
        .list_tasks()
        .unwrap_or_default()
        .iter()
        .filter(|t| t.status == "queued")
        .filter_map(|t| {
            crate::scheduler::slot_wait_reason(cfg, db, &inflight, t, &clock)
                .map(|why| format!("{} {why}", t.key))
        })
        .collect();
    if blocked.is_empty() {
        return;
    }
    push(
        checks,
        "worktree slots",
        Status::Warn,
        blocked.join("; "),
        Some(
            "deliver the holder's work (follow up so it opens the PR, or push its branch), or free the slot with `atr slots release <task>` (the work is saved under refs/atr/leftover/...)"
                .into(),
        ),
    );
}

/// `[proof]`: a host that runs proof lanes but names no app repo gives no
/// lane the loop-flow scope or the standing approval note. Said once, so an
/// upgrade from a build that had them built in is visible.
fn proof_app_check(checks: &mut Vec<Check>, cfg: &Config) {
    let proof_lanes = !cfg.hub.proof_labels.is_empty()
        || !cfg.hub.proof_class_label.is_empty()
        || cfg.enabled_watch_repos().iter().any(|r| {
            r.labels().iter().any(|l| {
                let l = l.to_ascii_lowercase();
                l == "proof" || l == "atr:test" || l.ends_with(":ios") || l.ends_with(":android")
            })
        });
    if cfg.proof.app_repos.is_empty() {
        if proof_lanes {
            push(
                checks,
                "proof scope",
                Status::Warn,
                "[proof] app_repos is not set: no proof lane gets the loop-flow scope or a standing approval note".into(),
                Some("set [proof] app_repos (and standing_approval, scope_file) for the app repo whose proof lanes need them".into()),
            );
        }
        return;
    }
    let mut detail = format!("app repos {}", cfg.proof.app_repos.join(","));
    if cfg.proof.standing_approval.is_empty() {
        detail.push_str("; no standing_approval note");
    }
    match &cfg.proof.scope_file {
        Some(p) if !p.is_file() => {
            push(
                checks,
                "proof scope",
                Status::Warn,
                format!(
                    "{detail}; scope_file {} not found, the built-in example is used",
                    p.display()
                ),
                Some("point [proof] scope_file at the app's proof-scope.toml".into()),
            );
        }
        Some(p) => push(
            checks,
            "proof scope",
            Status::Ok,
            format!("{detail}; scope_file {}", p.display()),
            None,
        ),
        None => push(
            checks,
            "proof scope",
            Status::Ok,
            format!("{detail}; built-in scope"),
            None,
        ),
    }
}

/// `[proof.repo.<name>]` tables (#504): a table for a repo outside
/// `app_repos` loses its scope keys, and carry-over needs a Dev Client id to
/// tell builds apart. Nothing when there is no table.
fn proof_repo_check(checks: &mut Vec<Check>, cfg: &Config) {
    if cfg.proof.repos.is_empty() {
        return;
    }
    let mut problems = Vec::new();
    for r in &cfg.proof.repos {
        let scoped = r.carry_over || !r.config_only_globs.is_empty();
        if scoped && !cfg.proof.is_app_repo(&r.name) {
            problems.push(format!(
                "[proof.repo.{}] is not in [proof] app_repos: config_only_* and carry_over do nothing there",
                r.name
            ));
        }
        if r.carry_over && r.ios_bundle_id.is_empty() && r.android_package.is_empty() {
            problems.push(format!(
                "[proof.repo.{}] carry_over needs ios_bundle_id or android_package to tell Dev Client builds apart",
                r.name
            ));
        }
        if r.config_only_globs.is_empty() != r.config_only_loop_flows.is_empty() {
            problems.push(format!(
                "[proof.repo.{}] config_only_globs and config_only_loop_flows work only together",
                r.name
            ));
        }
    }
    let names: Vec<&str> = cfg.proof.repos.iter().map(|r| r.name.as_str()).collect();
    if problems.is_empty() {
        push(
            checks,
            "proof repos",
            Status::Ok,
            format!("proof lane settings for {}", names.join(",")),
            None,
        );
    } else {
        push(
            checks,
            "proof repos",
            Status::Warn,
            problems.join("; "),
            Some("see docs/CONFIG.md, [proof.repo.<name>]".into()),
        );
    }
}

/// GitHub tasks whose labels say coding but whose stored output is `reply`
/// (#301): created before #299, when a comment follow-up reset the output.
fn coding_output_check(checks: &mut Vec<Check>, cfg: &Config) {
    if !cfg.state_db.exists() {
        return;
    }
    let Ok(db) = crate::db::Db::open(&cfg.state_db) else {
        return;
    };
    coding_output_check_with_db(checks, cfg, &db);
}

pub(crate) fn coding_output_check_with_db(
    checks: &mut Vec<Check>,
    cfg: &Config,
    db: &crate::db::Db,
) {
    let tasks = db.list_tasks().unwrap_or_default();
    let found = crate::github::coding_tasks_stored_as_reply(cfg, &tasks);
    if found.is_empty() {
        return;
    }
    let keys: Vec<String> = found
        .iter()
        .map(|(key, out)| format!("{key} (labels give {out})"))
        .collect();
    let first = &found[0].0;
    push(
        checks,
        "coding output",
        Status::Warn,
        format!(
            "stored output is reply for a coding-labelled task: {}; a reply task leaves its edits in the worktree and opens no pull request",
            keys.join(", ")
        ),
        Some(format!(
            "atr repair output {first} (once per task): stores the output its labels give and queues a turn that delivers the work"
        )),
    );
}

/// `gc` (when automatic gc runs) and `worktrees` (what `worktree_root`
/// holds) (#282).
fn gc_checks(checks: &mut Vec<Check>, cfg: &Config) {
    let db = cfg
        .state_db
        .exists()
        .then(|| crate::db::Db::open(&cfg.state_db).ok())
        .flatten();
    let last = db
        .as_ref()
        .and_then(|db| db.meta_get("gc_daily").ok().flatten());
    gc_schedule_check(checks, cfg, last.as_deref());
    if let Some(db) = &db {
        let usage = crate::gc::usage(cfg, db);
        worktrees_check(checks, cfg, &usage, crate::gc::free_mb(cfg));
    }
    broken_worktrees_check(checks, cfg);
}

pub(crate) fn broken_worktrees_check(checks: &mut Vec<Check>, cfg: &Config) {
    let entries = crate::worktree::broken_quarantine_entries(&cfg.worktree_root);
    if entries.is_empty() {
        return;
    }
    let n = entries.len();
    let sample: Vec<String> = entries
        .iter()
        .take(3)
        .map(|(p, _)| {
            p.strip_prefix(&cfg.worktree_root)
                .unwrap_or(p)
                .display()
                .to_string()
        })
        .collect();
    let more = if n > 3 {
        format!(", +{} more", n - 3)
    } else {
        String::new()
    };
    push(
        checks,
        "broken worktrees",
        Status::Warn,
        format!(
            "{n} quarantined broken worktree{} under {} ({}{more})",
            if n == 1 { "" } else { "s" },
            cfg.worktree_root.display(),
            sample.join(", "),
        ),
        Some(
            "inspect for uncommitted work or remove; `atr gc` deletes quarantines older than worktree_retention"
                .into(),
        ),
    );
}

pub(crate) fn gc_schedule_check(checks: &mut Vec<Check>, cfg: &Config, last_day: Option<&str>) {
    let low = if cfg.gc.min_free_gb > 0 {
        format!(
            "; also at once when free space is below {} GB",
            cfg.gc.min_free_gb
        )
    } else {
        String::new()
    };
    if cfg.gc.daily_off() {
        push(
            checks,
            "gc",
            Status::Ok,
            format!(
                "off ([gc] daily is empty): only `atr gc` removes old worktrees and history{low}"
            ),
            None,
        );
        return;
    }
    match cfg.gc.daily_time() {
        Some((h, m)) => push(
            checks,
            "gc",
            Status::Ok,
            format!(
                "daily at {h:02}:{m:02} {}; last ran {}{low}",
                cfg.display_timezone.label,
                last_day.unwrap_or("never")
            ),
            None,
        ),
        None => push(
            checks,
            "gc",
            Status::Warn,
            format!(
                "[gc] daily = {:?} is not \"HH:MM\"; no automatic gc runs",
                cfg.gc.daily.trim()
            ),
            Some("atr config set gc.daily \"03:00\" (or \"off\")".into()),
        ),
    }
}

/// What `worktree_root` holds. Warns above `[gc] warn_size_gb`, and when
/// free space is below `[gc] min_free_gb`.
pub(crate) fn worktrees_check(
    checks: &mut Vec<Check>,
    cfg: &Config,
    usage: &crate::gc::Usage,
    free_mb: Option<u64>,
) {
    let at_least = if usage.partial { "at least " } else { "" };
    let plural = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut detail = format!(
        "{at_least}{} in {}: {} {}, {} {}",
        crate::gc::human(usage.total_bytes),
        cfg.worktree_root.display(),
        plural(usage.pool_slots, "pool slot", "pool slots"),
        crate::gc::human(usage.pool_bytes),
        plural(usage.task_trees, "task worktree", "task worktrees"),
        crate::gc::human(usage.task_bytes),
    );
    detail.push_str(&format!(
        "; leftovers: {} of finished tasks, {}",
        plural(usage.leftover_trees, "worktree", "worktrees"),
        plural(usage.leftover_refs, "saved ref", "saved refs"),
    ));
    if let Some(free) = free_mb {
        detail.push_str(&format!(
            "; {} free",
            crate::gc::human(free.saturating_mul(1024 * 1024))
        ));
    }
    let gb = 1024 * 1024 * 1024;
    let too_big = cfg.gc.warn_size_gb > 0 && usage.total_bytes > cfg.gc.warn_size_gb * gb;
    let low = crate::gc::below_min(cfg, free_mb).is_some();
    if !too_big && !low {
        push(checks, "worktrees", Status::Ok, detail, None);
        return;
    }
    let mut why = Vec::new();
    if too_big {
        why.push(format!("over [gc] warn_size_gb={}", cfg.gc.warn_size_gb));
    }
    if low {
        why.push(format!(
            "free space below [gc] min_free_gb={}",
            cfg.gc.min_free_gb
        ));
    }
    push(
        checks,
        "worktrees",
        Status::Warn,
        format!("{detail} ({})", why.join(", ")),
        Some(
            "`atr gc --dry-run` lists what gc would remove and what it keeps, with the reason; `atr slots` shows held pool slots (`atr slots release <task>` saves the work and frees one); saved refs: `git for-each-ref refs/atr/leftover`"
                .into(),
        ),
    );
}

fn push(checks: &mut Vec<Check>, name: &str, status: Status, detail: String, hint: Option<String>) {
    checks.push(Check {
        name: name.to_string(),
        status,
        detail: crate::github_auth::redact_secrets(&detail),
        hint: hint.map(|h| crate::github_auth::redact_secrets(&h)),
    });
}

/// Shorten the GitHub probe limit of this process. For tests.
#[doc(hidden)]
pub fn set_github_probe_limit(limit: std::time::Duration) {
    crate::github_auth::set_probe_limit(limit);
}

/// How [`listen_check`] treats `cfg.listen`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenCheck {
    /// CLI `atr doctor`: HTTP `/health`, then try to bind.
    Probe,
    /// Caller already holds the serve socket. Do not self-request HTTP or bind.
    Held,
}

impl ListenCheck {
    /// In-process serve already bound `cfg.listen`.
    pub fn held_if(bound: bool) -> Self {
        if bound {
            Self::Held
        } else {
            Self::Probe
        }
    }
}

pub async fn run(cfg: &Config, config_path: &Path, cache: bool) -> Report {
    run_with_listen(cfg, config_path, cache, None, ListenCheck::Probe).await
}

/// `run`, plus the opt-in live provider round trip (`--probe`).
pub async fn run_with_probe(
    cfg: &Config,
    config_path: &Path,
    cache: bool,
    probe: Option<&crate::probe::ProbeOpts>,
) -> Report {
    run_with_listen(cfg, config_path, cache, probe, ListenCheck::Probe).await
}

/// Same as [`run_with_probe`], with an explicit listen check.
pub async fn run_with_listen(
    cfg: &Config,
    config_path: &Path,
    cache: bool,
    probe: Option<&crate::probe::ProbeOpts>,
    listen: ListenCheck,
) -> Report {
    // Every group that reads files or runs a command goes to the blocking
    // pool: `atr serve` awaits this next to its health endpoint, pollers and
    // hub reports, and a check that blocks here blocks them all (#692).
    let mut checks = Vec::new();
    off_runtime(&mut checks, "config", cfg, config_path, config_checks).await;
    github_checks(&mut checks, cfg, config_path).await;
    off_runtime(&mut checks, "local", cfg, config_path, move |c, cfg, _| {
        local_checks(c, cfg, listen);
    })
    .await;
    chat_checks(&mut checks, cfg, config_path).await;
    off_runtime(&mut checks, "host", cfg, config_path, host_checks).await;
    hub_checks(&mut checks, cfg, config_path).await;
    off_runtime(
        &mut checks,
        "system_prompt",
        cfg,
        config_path,
        |c, cfg, _| {
            system_prompt_check(c, cfg);
        },
    )
    .await;
    for p in &cfg.providers {
        provider_cli_checks(&mut checks, p, config_path).await;
    }
    auth_probe_checks(&mut checks, cfg).await;
    legacy_version_check(&mut checks, cfg);
    off_runtime(&mut checks, "cache", cfg, config_path, move |c, cfg, _| {
        if cache {
            cache_prefix_check(c, cfg);
        }
        cache_miss_checks(c, cfg);
    })
    .await;

    if let Some(opts) = probe {
        for c in crate::probe::run(cfg, opts).await {
            push(&mut checks, &c.name, c.status, c.detail, c.hint);
        }
    }

    let problems = checks.iter().filter(|c| c.status != Status::Ok).count();
    Report { checks, problems }
}

/// Run `f` on the blocking pool and add what it found. A check task that
/// panicked becomes one warn line named `name`.
async fn blocking_checks<F>(checks: &mut Vec<Check>, name: &str, f: F)
where
    F: FnOnce() -> Vec<Check> + Send + 'static,
{
    #[cfg(test)]
    let f = with_test_overrides(f);
    match crate::util::spawn_blocking_in_span(f).await {
        Ok(extra) => checks.extend(extra),
        Err(_) => push(checks, name, Status::Warn, "check task failed".into(), None),
    }
}

/// Tests set their detect and opencode overrides per thread: take those of
/// the calling thread along to the blocking one, for the length of `f`.
#[cfg(test)]
fn with_test_overrides<T>(f: impl FnOnce() -> T) -> impl FnOnce() -> T {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            crate::detect::set_test_env(None);
            crate::detect::set_test_gemini_key(None);
            crate::opencode_cfg::set_test_path(None);
        }
    }
    let (env, key) = crate::detect::test_overrides();
    let opencode = crate::opencode_cfg::test_path();
    move || {
        let _clear = Clear;
        crate::detect::set_test_env(env);
        crate::detect::set_test_gemini_key(key);
        crate::opencode_cfg::set_test_path(opencode);
        f()
    }
}

/// [`blocking_checks`] for a group of checks that needs the config.
async fn off_runtime<F>(checks: &mut Vec<Check>, name: &str, cfg: &Config, config_path: &Path, f: F)
where
    F: FnOnce(&mut Vec<Check>, &Config, &Path) + Send + 'static,
{
    let (cfg, path) = (cfg.clone(), config_path.to_path_buf());
    blocking_checks(checks, name, move || {
        let mut out = Vec::new();
        f(&mut out, &cfg, &path);
        out
    })
    .await;
}

/// The config file itself and what its keys say.
fn config_checks(checks: &mut Vec<Check>, cfg: &Config, config_path: &Path) {
    push(
        checks,
        "config",
        Status::Ok,
        config_path.display().to_string(),
        None,
    );
    unknown_keys_check(checks, cfg);
    timezone_check(checks, cfg);
    lessons_check(checks, cfg);
    swarm_awareness_check(checks, cfg);
    compare_check(checks, cfg);
    assistant_providers_check(checks, cfg);
    hub_assistant_check(checks, cfg, worker_root_beside(config_path).as_deref());
    class_list_checks(checks, cfg);
}

/// GitHub intake, auth, tokens, repo paths and intake labels.
async fn github_checks(checks: &mut Vec<Check>, cfg: &Config, config_path: &Path) {
    off_runtime(checks, "github auth", cfg, config_path, |c, cfg, path| {
        github_intake_check(c, cfg);
        github_auth_checks(c, cfg, path);
    })
    .await;
    github_token_api_check(checks, cfg, config_path).await;
    off_runtime(checks, "github repos", cfg, config_path, |c, cfg, path| {
        repo_path_check(c, cfg);
        intake_labels_check(c, cfg, &|repo| real_repo_labels(cfg, path, repo));
    })
    .await;
}

/// This process's own settings and state: listen, providers, slots,
/// outputs, proof, gc and skip_at.
fn local_checks(checks: &mut Vec<Check>, cfg: &Config, listen: ListenCheck) {
    shadow_overlap_check(checks, cfg);
    listen_check(checks, cfg, listen);
    reported_usage_check(checks, cfg);
    provider_model_checks(checks, cfg);
    held_slots_check(checks, cfg);
    coding_output_check(checks, cfg);
    proof_app_check(checks, cfg);
    proof_repo_check(checks, cfg);
    gc_checks(checks, cfg);
    skip_at_check(checks, cfg);
}

/// Telegram, chat features, the telegram agent, Slack and Tincan.
async fn chat_checks(checks: &mut Vec<Check>, cfg: &Config, config_path: &Path) {
    off_runtime(checks, "telegram", cfg, config_path, |c, cfg, path| {
        telegram_check(c, cfg, path);
        // #400: the optional chat features, on or off (off = atr as before).
        c.push(crate::telegram::features::doctor_check(cfg));
        // telegram agent: one check only while the agent is on.
        if let Some(found) = crate::tgagent::doctor_check(cfg) {
            c.push(found);
        }
    })
    .await;
    if cfg.slack.enabled {
        let slack_cfg = cfg.clone();
        let slack_path = config_path.to_path_buf();
        blocking_checks(checks, "slack", move || {
            vec![crate::slack::doctor_check(&slack_cfg, &slack_path)]
        })
        .await;
    } else {
        checks.push(crate::slack::doctor_check(cfg, config_path));
    }
    // Pings block for up to a few seconds. Self-heal, MCP, and `/doctor`
    // await this function on the runtime; keep that wait off the worker.
    let tincan_cfg = cfg.clone();
    blocking_checks(checks, "tincan", move || {
        let mut extra = Vec::new();
        tincan_check(&mut extra, &tincan_cfg);
        extra
    })
    .await;
}

/// MCP, PATH, host capacity and the installed services of this host.
fn host_checks(checks: &mut Vec<Check>, cfg: &Config, config_path: &Path) {
    mcp_check(checks, cfg);
    path_check(checks);
    host_slots_check(
        checks,
        cfg,
        crate::host::sample().cores,
        crate::compute::total_memory_mb(),
    );
    shared_config_check(checks, cfg);
    services_check(checks, &crate::service::Pair::for_config(config_path));
    chat_bot_check(checks, &crate::service::Pair::for_config(config_path));
    launchd_keys_check(checks, &crate::service::Pair::for_config(config_path));
    boot_log_check(checks, &crate::service::Pair::for_config(config_path));
    state_db_schema_check(
        checks,
        config_path,
        cfg,
        &crate::service::Pair::for_config(config_path),
    );
    desktop_login_check(
        checks,
        &crate::service::Pair::for_config(config_path),
        crate::service::auto_login,
        crate::service::user_name().as_deref(),
    );
    android_check(
        checks,
        cfg,
        &crate::service::Pair::for_config(config_path),
        &crate::hostcaps::android_probe(),
    );
}

/// The hub and its workers, commit statuses, and hub reports.
async fn hub_checks(checks: &mut Vec<Check>, cfg: &Config, config_path: &Path) {
    if cfg.hub.enabled || !cfg.workers.is_empty() {
        let hub_cfg = cfg.clone();
        let hub_path = config_path.to_path_buf();
        // Workers are read over HTTP; keep that wait off the runtime worker.
        blocking_checks(checks, "hub", move || {
            let mut extra = Vec::new();
            hub_check(&mut extra, &hub_cfg, &|w| {
                crate::hub::http_status(&w.status_url, std::time::Duration::from_secs(6))
            });
            hub_worker_labels_check(&mut extra, &hub_cfg, &|repo| {
                real_repo_labels(&hub_cfg, &hub_path, repo)
            });
            extra
        })
        .await;
    }

    // Commit statuses (#356): the hub's token must be allowed to write them.
    if cfg.hub.enabled && !cfg.hub.review_labels.is_empty() {
        let (c2, p2) = (cfg.clone(), config_path.to_path_buf());
        blocking_checks(checks, "hub commit statuses", move || {
            let mut extra = Vec::new();
            hub_status_check(&mut extra, &c2, &|repo| {
                crate::hub::statuses::probe_status_write(&c2, &p2, repo)
            });
            extra
        })
        .await;
    }

    off_runtime(checks, "hub report", cfg, config_path, |c, cfg, _| {
        push_hub_report_checks(c, cfg);
    })
    .await;
}

fn system_prompt_check(checks: &mut Vec<Check>, cfg: &Config) {
    if !cfg.system_prompt_file.exists() {
        push(
            checks,
            "system_prompt",
            Status::Fail,
            format!("{} missing", cfg.system_prompt_file.display()),
            Some("run atr init, or copy config/system-prompt.md".into()),
        );
    } else {
        push(
            checks,
            "system_prompt",
            Status::Ok,
            cfg.system_prompt_file.display().to_string(),
            None,
        );
    }
}

/// One provider's CLI: present, version readable, plus the checks its kind needs.
async fn provider_cli_checks(
    checks: &mut Vec<Check>,
    p: &crate::config::Provider,
    config_path: &Path,
) {
    let v = check_version(p).await;
    if !v.ok_path {
        push(
            checks,
            &format!("cli {}", p.name),
            Status::Fail,
            format!("{} missing", p.cli.display()),
            Some("install the CLI or set [[provider]] cli".into()),
        );
    } else if v.keychain_locked {
        let (st, detail, hint) = locked_version_verdict(
            &p.cli.display().to_string(),
            crate::providers::recorded_version(config_path, &p.name),
        );
        push(checks, &format!("cli {}", p.name), st, detail, hint);
    } else if let Some(err) = v.error.as_deref() {
        let hint = if looks_like_auth_fail(err) {
            crate::presets::auth_login_hint(&p.kind).to_string()
        } else {
            format!("check that `{} --version` runs", p.cli.display())
        };
        push(
            checks,
            &format!("cli {}", p.name),
            Status::Warn,
            format!("{} version unreadable: {err}", p.cli.display()),
            Some(hint),
        );
    } else {
        push(
            checks,
            &format!("cli {}", p.name),
            Status::Ok,
            format!(
                "{} {}",
                p.cli.display(),
                v.version_text.as_deref().unwrap_or("-")
            ),
            None,
        );
    }
    if p.kind == "grok" && v.ok_path {
        grok_min_version_check(checks, p, &v);
    }
    let (p, path) = (p.clone(), config_path.to_path_buf());
    let name = format!("auth {}", p.name);
    blocking_checks(checks, &name, move || {
        let mut out = Vec::new();
        match p.kind.as_str() {
            "opencode" => opencode_preset_probe(&mut out, &p, &path),
            "gemini" => gemini_auth_check(&mut out, &p, &path),
            "agy" => agy_auth_check(&mut out, &p, &path),
            _ => {}
        }
        out
    })
    .await;
}

/// The opt-in auth probe of every provider (`crate::auth_probe`).
async fn auth_probe_checks(checks: &mut Vec<Check>, cfg: &Config) {
    if !crate::auth_probe::enabled() {
        return;
    }
    let provs = cfg.providers.clone();
    let notes = tokio::task::spawn_blocking(move || crate::auth_probe::probe_providers(&provs))
        .await
        .unwrap_or_default();
    for note in notes {
        let st = match note.status {
            crate::auth_probe::Status::Ok => Status::Ok,
            crate::auth_probe::Status::Warn => Status::Warn,
            crate::auth_probe::Status::Fail => Status::Fail,
        };
        push(
            checks,
            &format!("auth {}", note.provider),
            st,
            note.detail,
            Some(
                "checked from this process; cursor uses the login keychain of this session".into(),
            ),
        );
    }
}

/// `expected_version` left in a `[[provider]]`: ignored, safe to delete.
fn legacy_version_check(checks: &mut Vec<Check>, cfg: &Config) {
    let legacy: Vec<&str> = cfg
        .providers
        .iter()
        .filter(|p| p.legacy_expected_version)
        .map(|p| p.name.as_str())
        .collect();
    if !legacy.is_empty() {
        push(
            checks,
            "expected_version",
            Status::Ok,
            format!(
                "ignored (CLI version pins were removed); safe to delete from [[provider]] {}",
                legacy.join(", ")
            ),
            None,
        );
    }
}

/// `atr doctor --cache`: the cached prompt prefix stays byte-stable.
fn cache_prefix_check(checks: &mut Vec<Check>, cfg: &Config) {
    let (ok, text) = crate::app::doctor_cache(cfg);
    if ok {
        push(
            checks,
            "cache prefix",
            Status::Ok,
            format!(
                "stable; prefix in: {}",
                cfg.providers
                    .iter()
                    .map(|p| format!("{} {}", p.name, crate::app::prefix_place(p)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            None,
        );
    } else {
        push(
            checks,
            "cache prefix",
            Status::Fail,
            text.replace('\n', " "),
            Some("keep the system prompt and tool preamble byte-stable".into()),
        );
    }
}

/// Warn when the running `atr` binary's directory is not on `PATH`.
fn path_check(checks: &mut Vec<Check>) {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    else {
        return;
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    if dir_on_path(&dir, &path) {
        push(
            checks,
            "atr on PATH",
            Status::Ok,
            dir.display().to_string(),
            None,
        );
    } else {
        push(
            checks,
            "atr on PATH",
            Status::Warn,
            format!("{} not on PATH", dir.display()),
            Some(format!(
                "add `export PATH=\"{}:$PATH\"` to ~/.zshenv (zsh) or ~/.bashrc (bash)",
                dir.display()
            )),
        );
    }
}

fn dir_on_path(dir: &std::path::Path, path: &std::ffi::OsStr) -> bool {
    let want = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    std::env::split_paths(path).any(|p| std::fs::canonicalize(&p).unwrap_or(p) == want)
}

fn mcp_check(checks: &mut Vec<Check>, cfg: &Config) {
    if crate::mcp::read_token(&cfg.mcp).is_some() {
        push(
            checks,
            "http write auth",
            Status::Ok,
            "POST /tasks, /messages, /cancel, /hooks need the bearer token".into(),
            None,
        );
    } else {
        push(
            checks,
            "http write auth",
            Status::Warn,
            "no token: HTTP write routes refuse (503); serve creates one at start".into(),
            Some(crate::mcp::token_missing_hint(&cfg.mcp)),
        );
    }
    if !cfg.mcp.enabled {
        push(
            checks,
            "mcp http",
            Status::Ok,
            "disabled (atr mcp stdio still works)".into(),
            None,
        );
        return;
    }
    let have = crate::mcp::read_token(&cfg.mcp).is_some();
    let from_env = std::env::var(&cfg.mcp.token_env)
        .ok()
        .is_some_and(|s| !s.trim().is_empty());
    let file_ok = cfg.mcp.token_file.is_file();
    if have {
        let where_ = if from_env {
            format!("{} set", cfg.mcp.token_env)
        } else if file_ok {
            format!("token file {} (0600)", cfg.mcp.token_file.display())
        } else {
            "configured".into()
        };
        push(checks, "mcp token", Status::Ok, where_, None);
    } else {
        push(
            checks,
            "mcp token",
            Status::Warn,
            "HTTP /mcp enabled, no token".into(),
            Some(crate::mcp::token_missing_hint(&cfg.mcp)),
        );
    }
}

fn grok_min_version_check(
    checks: &mut Vec<Check>,
    p: &crate::config::Provider,
    v: &crate::providers::VersionCheck,
) {
    let found = v.version_text.as_deref().unwrap_or("");
    let min = crate::detect::GROK_MIN_VERSION;
    let min_s = format!("{}.{}.{}", min.0, min.1, min.2);
    if found.is_empty() {
        push(
            checks,
            "grok version",
            Status::Warn,
            format!("{} version unknown (need >= {min_s})", p.name),
            Some("planner JSON, plugin stdio, and grok usage need 1.0.52+".into()),
        );
        return;
    }
    if crate::detect::grok_meets_min(found) {
        push(
            checks,
            "grok version",
            Status::Ok,
            format!("{found} (>= {min_s})"),
            None,
        );
    } else {
        push(
            checks,
            "grok version",
            Status::Fail,
            format!("{found} < {min_s}"),
            Some("upgrade grok (planner JSON / plugin / usage)".into()),
        );
    }
}

/// GEMINI_API_KEY as set/unset only (never the value). OAuth files: present/absent,
/// contents are not read. https://google-gemini.github.io/gemini-cli/docs/get-started/authentication.html
fn gemini_auth_check(checks: &mut Vec<Check>, p: &crate::config::Provider, config_path: &Path) {
    let shadow = crate::telegram_setup::shadow_env_path(config_path);
    let from_env = crate::detect::gemini_api_key_set();
    let from_shadow =
        crate::telegram_setup::read_shadow_env_var(&shadow, "GEMINI_API_KEY").is_some();
    let key_set = from_env || from_shadow;
    let key_detail = if from_env {
        "GEMINI_API_KEY set"
    } else if from_shadow {
        "GEMINI_API_KEY in shadow.env"
    } else {
        "GEMINI_API_KEY unset"
    };
    push(
        checks,
        &format!("key {}", p.name),
        if key_set { Status::Ok } else { Status::Warn },
        key_detail.into(),
        (!key_set).then(|| "set GEMINI_API_KEY or run gemini (Login with Google)".into()),
    );
    let home = crate::detect::current_env().home;
    let oauth = home.join(".gemini/oauth_creds.json");
    let accounts = home.join(".gemini/google_accounts.json");
    let files_present = [&oauth, &accounts]
        .iter()
        .any(|p| p.is_file() && p.metadata().map(|m| m.len() > 2).unwrap_or(false));
    if files_present {
        push(
            checks,
            &format!("auth {}", p.name),
            Status::Ok,
            "oauth creds present".into(),
            None,
        );
    } else if key_set {
        push(
            checks,
            &format!("auth {}", p.name),
            Status::Ok,
            "API key auth".into(),
            None,
        );
    } else {
        push(
            checks,
            &format!("auth {}", p.name),
            Status::Warn,
            "not signed in".into(),
            Some(crate::presets::auth_login_hint("gemini").into()),
        );
    }
}

/// Antigravity auth without starting `agy` (that prints a Google sign-in URL).
/// API-key mode is `modelProvider: gemini` plus `GEMINI_API_KEY` (set/unset only).
/// ADC is `AGY_ADC_AUTH=true`. Account tokens stay in the OS keyring.
/// https://antigravity.google/docs/cli/install/
/// https://antigravity.google/docs/install
fn agy_auth_check(checks: &mut Vec<Check>, p: &crate::config::Provider, config_path: &Path) {
    agy_auth_check_with(checks, p, config_path, &agy_keyring_item_present);
}

/// macOS only: is the `gemini` / `antigravity` login-keychain item there?
/// Presence check only: no `-w` / `-g`, so the secret is never read or printed.
/// `None`: `security` gave no answer in time.
fn agy_keyring_item_present() -> Option<bool> {
    if !cfg!(target_os = "macos") {
        return Some(false);
    }
    let out = crate::util::output_within(
        std::process::Command::new("security")
            .args(["find-generic-password", "-s", "gemini", "-a", "antigravity"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null()),
        crate::util::LOCAL_CMD_TIMEOUT,
    );
    match out {
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => None,
        other => Some(other.is_ok_and(|o| o.status.success())),
    }
}

/// `keyring_present` is injected so tests never touch a real keyring.
fn agy_auth_check_with(
    checks: &mut Vec<Check>,
    p: &crate::config::Provider,
    config_path: &Path,
    keyring_present: &dyn Fn() -> Option<bool>,
) {
    let shadow = crate::telegram_setup::shadow_env_path(config_path);
    let key_set = crate::detect::gemini_api_key_set()
        || crate::telegram_setup::read_shadow_env_var(&shadow, "GEMINI_API_KEY").is_some();
    let adc = agy_flag_set("AGY_ADC_AUTH")
        || crate::telegram_setup::read_shadow_env_var(&shadow, "AGY_ADC_AUTH")
            .is_some_and(|v| agy_truthy(&v));
    let home = crate::detect::current_env().home;
    let settings = home.join(".gemini/antigravity-cli/settings.json");
    let model_provider = agy_model_provider(&settings);
    if model_provider.as_deref() == Some("gemini") && key_set {
        push(
            checks,
            &format!("auth {}", p.name),
            Status::Ok,
            "Gemini API key mode".into(),
            None,
        );
        return;
    }
    if model_provider.as_deref() == Some("gemini") && !key_set {
        push(
            checks,
            &format!("auth {}", p.name),
            Status::Warn,
            "modelProvider is gemini but GEMINI_API_KEY is unset".into(),
            Some("export GEMINI_API_KEY or remove modelProvider".into()),
        );
        return;
    }
    if adc {
        push(
            checks,
            &format!("auth {}", p.name),
            Status::Ok,
            "ADC (AGY_ADC_AUTH)".into(),
            None,
        );
        return;
    }
    let present = keyring_present();
    if present.is_none() {
        push(
            checks,
            &format!("auth {}", p.name),
            Status::Warn,
            "unknown: the login keychain gave no answer in time".into(),
            Some("not a failed login: unlock the login keychain, then run atr doctor again".into()),
        );
        return;
    }
    if present == Some(true) {
        push(
            checks,
            &format!("auth {}", p.name),
            Status::Ok,
            "Google sign-in keyring item present (secret not read)".into(),
            None,
        );
        return;
    }
    push(
        checks,
        &format!("auth {}", p.name),
        Status::Warn,
        "Google sign-in not verified (keyring is not read)".into(),
        Some(crate::presets::auth_login_hint("agy").into()),
    );
}

fn agy_flag_set(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| agy_truthy(&v))
}

fn agy_truthy(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

/// `modelProvider` only. The rest of settings.json is not logged.
fn agy_model_provider(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let p = v.get("modelProvider")?.as_str()?.trim().to_string();
    if p.is_empty() {
        None
    } else {
        Some(p)
    }
}

fn looks_like_auth_fail(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("unauthorized")
        || t.contains("not logged in")
        || t.contains("not authenticated")
        || t.contains("api key")
        || t.contains("auth login")
        || t.contains("authentication")
}

fn opencode_preset_probe(checks: &mut Vec<Check>, p: &crate::config::Provider, config_path: &Path) {
    let preset_name = if !p.preset.is_empty() {
        p.preset.as_str()
    } else {
        p.name.as_str()
    };
    let bp = crate::presets::builtin(preset_name);
    let mut have_key = false;
    if let Some(bp) = bp {
        if let Some(env_name) = bp.env_key {
            let shadow = crate::telegram_setup::shadow_env_path(config_path);
            let from_env = std::env::var(env_name)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let from_shadow = crate::telegram_setup::read_shadow_env_var(&shadow, env_name);
            have_key = from_env.is_some() || from_shadow.is_some();
            if have_key {
                let detail = if from_env.is_some() {
                    format!("{env_name} set")
                } else {
                    format!("{env_name} in shadow.env")
                };
                push(checks, &format!("key {}", p.name), Status::Ok, detail, None);
            } else {
                push(
                    checks,
                    &format!("key {}", p.name),
                    Status::Warn,
                    format!("{env_name} unset"),
                    Some(format!(
                        "atr providers add {}  (key goes in shadow.env, never config)",
                        p.name
                    )),
                );
            }
        }
        if bp.needs_url {
            let oc = crate::opencode_cfg::config_path();
            if crate::opencode_cfg::provider_base_url(&oc, bp.oc_provider).is_some() {
                push(
                    checks,
                    &format!("url {}", p.name),
                    Status::Ok,
                    format!("{} in opencode.json", bp.oc_provider),
                    None,
                );
            } else {
                push(
                    checks,
                    &format!("url {}", p.name),
                    Status::Warn,
                    "base URL not in opencode.json".into(),
                    Some(format!("atr providers add {}", p.name)),
                );
            }
        }
    }
    if have_key || bp.is_some_and(|b| b.env_key.is_none()) {
        return;
    }
    opencode_auth_probe(checks, p);
}

/// How long doctor waits for `opencode auth list`.
const AUTH_LIST_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

fn opencode_auth_probe(checks: &mut Vec<Check>, p: &crate::config::Provider) {
    let mut cmd = Command::new(&p.cli);
    cmd.args(["auth", "list"])
        .stdin(std::process::Stdio::null());
    match crate::util::output_within(&mut cmd, AUTH_LIST_LIMIT) {
        Ok(out) if out.status.success() => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let low = text.to_ascii_lowercase();
            if text.trim().is_empty() || low.contains("no provider") || low.contains("not logged") {
                push(
                    checks,
                    &format!("auth {}", p.name),
                    Status::Warn,
                    "no providers logged in".into(),
                    Some(crate::presets::auth_login_hint("opencode").into()),
                );
            } else {
                push(
                    checks,
                    &format!("auth {}", p.name),
                    Status::Ok,
                    "opencode auth list ok".into(),
                    None,
                );
            }
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let detail = err.lines().next().unwrap_or("auth list failed").trim();
            push(
                checks,
                &format!("auth {}", p.name),
                Status::Warn,
                detail.to_string(),
                Some(crate::presets::auth_login_hint("opencode").into()),
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => push(
            checks,
            &format!("auth {}", p.name),
            Status::Warn,
            format!("unknown: opencode auth list gave no answer within {AUTH_LIST_LIMIT:?}"),
            Some("run `opencode auth list` by hand".into()),
        ),
        Err(_) => {}
    }
}

/// Whether the `[github]` label poller picks up issues, in the words
/// `atr status` and the serve log use (#245). Off and paused are choices,
/// not faults, so the line is always `ok`.
fn github_intake_check(checks: &mut Vec<Check>, cfg: &Config) {
    let paused = cfg.state_db.exists()
        && crate::db::Db::open(&cfg.state_db)
            .ok()
            .and_then(|db| db.meta_get("intake_paused").ok().flatten())
            .as_deref()
            == Some("1");
    let p = crate::github::poller_state(cfg, paused);
    push(
        checks,
        "github intake",
        Status::Ok,
        format!("{}: {}", p.state, p.reason),
        None,
    );
}

fn github_auth_checks(checks: &mut Vec<Check>, cfg: &Config, config_path: &Path) {
    // GitHub intake off: skip gh auth/token/ssh like each other. Shadow still
    // checks its own token without requiring `gh auth status`.
    let need = cfg.intake_allows(crate::task::SourceKind::Github);
    let opts = crate::github_auth::probe_opts_from_config(cfg, config_path);
    let snap = if need {
        crate::github_auth::probe(opts)
    } else {
        crate::github_auth::probe_local(opts)
    };
    push_github_auth_checks(
        checks,
        &snap,
        cfg.intake_allows(crate::task::SourceKind::Github),
        cfg.shadow.enabled,
    );
}

/// Keychain locked (doctor over SSH): show the version `atr serve` saw in
/// its own session; if none, skip instead of warning.
fn locked_version_verdict(
    cli: &str,
    recorded: Option<(String, String)>,
) -> (Status, String, Option<String>) {
    match recorded {
        Some((ver, at)) if !ver.is_empty() => (
            Status::Ok,
            format!("{cli} {ver} (seen by service at {at})"),
            None,
        ),
        _ => (
            Status::Ok,
            format!(
                "{cli} version skipped over SSH (keychain locked); service session records it at start"
            ),
            None,
        ),
    }
}

/// Live check of the shared atr GitHub token (the one the poller and shadow
/// use): present, valid (GET /user), repo access, days to expiry.
async fn github_token_api_check(checks: &mut Vec<Check>, cfg: &Config, config_path: &Path) {
    let need = cfg.intake_allows(crate::task::SourceKind::Github) || cfg.shadow.enabled;
    if !need {
        push(
            checks,
            "github token api",
            Status::Ok,
            "skipped (github/shadow off)".into(),
            None,
        );
        return;
    }
    for tu in crate::gh_token::tokens_in_use(cfg, Some(config_path)) {
        let name = match &tu.owner {
            Some(o) => format!("github token api {o}"),
            None => "github token api".to_string(),
        };
        let label = crate::gh_token::token_label(&tu.key, tu.owner.as_deref());
        let Some(tok) = tu.value.clone() else {
            let tried = if tu.owner.is_some() {
                format!("{} (then default chain)", tu.key)
            } else {
                crate::gh_token::token_keys(cfg).join(" / ")
            };
            push(
                checks,
                &name,
                Status::Fail,
                format!("no token in {tried}"),
                Some(format!(
                    "put {}=<fine-grained PAT> in ~/.config/atr/shadow.env (0600); see docs/GITHUB.md",
                    tu.key
                )),
            );
            continue;
        };
        let repos = tu.repos.clone();
        let res = tokio::task::spawn_blocking(move || {
            let user = crate::gh_token::get(&tok, "user");
            let repo_res: Vec<(String, u16)> = repos
                .iter()
                .map(|r| {
                    (
                        r.clone(),
                        crate::gh_token::get(&tok, &format!("repos/{r}")).status,
                    )
                })
                .collect();
            (user, repo_res)
        })
        .await;
        let Ok((user, repo_res)) = res else {
            push(checks, &name, Status::Warn, "probe panicked".into(), None);
            continue;
        };
        let (st, detail, hint) = token_api_verdict(&label, &user, &repo_res, Timestamp::now());
        push(checks, &name, st, detail, hint);
    }
}

fn token_api_verdict(
    key: &str,
    user: &crate::gh_token::Probe,
    repos: &[(String, u16)],
    now: Timestamp,
) -> (Status, String, Option<String>) {
    let rotate = Some(format!(
        "create a new fine-grained PAT and set {key} in ~/.config/atr/shadow.env, then restart atr"
    ));
    match user.status {
        0 => {
            return (
                Status::Warn,
                format!(
                    "{key} set; api.github.com unreachable ({})",
                    user.error.clone().unwrap_or_default()
                ),
                None,
            )
        }
        401 => {
            return (
                Status::Fail,
                format!("{key} rejected: 401 (revoked/expired)"),
                rotate,
            )
        }
        200..=299 => {}
        s => return (Status::Fail, format!("{key}: GET /user -> {s}"), rotate),
    }
    let mut detail = format!("{key} ok, login={}", user.login.as_deref().unwrap_or("?"));
    let mut status = Status::Ok;
    let mut hint = None;
    match user.expires_at {
        Some(exp) => {
            let d = crate::gh_token::days_left(exp, now);
            detail.push_str(&format!("; expires in {d}d"));
            if d < crate::gh_token::EXPIRY_WARN_DAYS {
                status = Status::Warn;
                hint = rotate.clone();
            }
        }
        None => detail.push_str("; no expiry"),
    }
    let bad: Vec<String> = repos
        .iter()
        .filter(|(_, s)| !(200..300).contains(s))
        .map(|(r, s)| format!("{r}={s}"))
        .collect();
    if !repos.is_empty() {
        if bad.is_empty() {
            detail.push_str(&format!("; repo access {}/{}", repos.len(), repos.len()));
        } else {
            detail.push_str(&format!("; no access: {}", bad.join(", ")));
            status = Status::Fail;
            hint = Some(
                "grant the PAT these repos (Contents/Issues/Pull requests RW, Metadata R)".into(),
            );
        }
    }
    (status, detail, hint)
}

/// The worker -> hub checks: the transport (#555), the last report and
/// heartbeats (#211) and `[upgrade] follow_hub` (#418).
fn push_hub_report_checks(checks: &mut Vec<Check>, cfg: &Config) {
    // #555: plain http to a hub on another host.
    if let Some((detail, hint)) = crate::hub_report::transport_finding(cfg) {
        push(
            checks,
            "hub report transport",
            Status::Warn,
            detail,
            Some(hint),
        );
    }
    // Worker -> hub reports (#211): this worker's last delivery, and on a
    // hub each worker's last heartbeat. Both read from the state db.
    // Nothing is opened (or created) unless this host is a hub or reports to one.
    if (cfg.hub.enabled || !cfg.hub_report.hub_url.is_empty()) && cfg.state_db.exists() {
        if let Ok(db) = crate::db::Db::open(&cfg.state_db) {
            for (name, ok, detail, hint) in
                crate::hub_report::doctor_findings(cfg, &db, jiff::Timestamp::now())
            {
                let status = if ok { Status::Ok } else { Status::Warn };
                push(checks, &name, status, detail, hint);
            }
        }
    }
    // #418: `[upgrade] follow_hub` on this worker, also when no hub is set
    // (the line then says following cannot work here).
    if cfg.upgrade.follow_hub && cfg.state_db.exists() {
        if let Ok(db) = crate::db::Db::open(&cfg.state_db) {
            if let Some((ok, detail, hint)) =
                crate::follow_hub::doctor_line(cfg, &db, jiff::Timestamp::now())
            {
                let status = if ok { Status::Ok } else { Status::Warn };
                push(checks, "follow hub", status, detail, hint);
            }
        }
    }
}

fn push_github_auth_checks(
    checks: &mut Vec<Check>,
    snap: &crate::github_auth::Snapshot,
    github_enabled: bool,
    shadow_enabled: bool,
) {
    if !github_enabled {
        let why = if shadow_enabled {
            "skipped (github off)"
        } else {
            "skipped (github/shadow off)"
        };
        push(checks, "gh auth", Status::Ok, why.into(), None);
        push(checks, "gh token", Status::Ok, why.into(), None);
        push(
            checks,
            "ssh github",
            Status::Ok,
            "skipped (github off)".into(),
            None,
        );
        push_shadow_token(checks, snap, shadow_enabled);
        push_env_mode(checks, snap);
        return;
    }

    if snap.gh == Login::Ok {
        push(checks, "gh auth", Status::Ok, snap.gh_detail.clone(), None);
    } else if snap.gh == Login::Unknown {
        push(
            checks,
            "gh auth",
            Status::Warn,
            snap.gh_detail.clone(),
            snap.gh_hint.clone(),
        );
    } else if snap.token == crate::github_auth::Presence::ShadowEnv
        && !crate::github_auth::token_in_process_env()
    {
        push(
            checks,
            "gh auth",
            Status::Warn,
            "gh auth status failed in this shell; GH_TOKEN is in shadow.env for serve".into(),
            Some("restart atr serve after editing shadow.env; or gh auth login".into()),
        );
    } else {
        push(
            checks,
            "gh auth",
            Status::Fail,
            snap.gh_detail.clone(),
            snap.gh_hint.clone(),
        );
    }

    push_token_check(checks, snap);
    if snap.ssh == Login::Ok {
        push(
            checks,
            "ssh github",
            Status::Ok,
            snap.ssh_detail.clone(),
            None,
        );
    } else {
        push(
            checks,
            "ssh github",
            Status::Warn,
            snap.ssh_detail.clone(),
            Some(match snap.ssh {
                Login::Unknown => {
                    "not a failed login: check the network, then run `ssh -T git@github.com` by hand; only needed for SSH remotes".into()
                }
                _ => "only needed for SSH remotes: ssh-keygen; add the key; ssh -T git@github.com"
                    .into(),
            }),
        );
    }

    push_shadow_token(checks, snap, shadow_enabled);
    push_env_mode(checks, snap);
}

fn push_token_check(checks: &mut Vec<Check>, snap: &crate::github_auth::Snapshot) {
    let mut detail = snap.token.detail(&snap.token_key);
    if let Some(s) = &snap.scopes {
        detail.push_str(&format!(
            "; scopes={} ({})",
            s,
            snap.scopes_kind.as_deref().unwrap_or("unknown")
        ));
    }
    if snap.scopes_unknown && (snap.token.is_set() || snap.gh == Login::Ok) {
        push(
            checks,
            "gh token",
            Status::Warn,
            format!("unknown: {detail}; gh gave no answer about its scopes in time"),
            Some("check the network, then run `gh api -i /user` by hand".into()),
        );
    } else if snap.token.is_set() {
        if snap.missing_perms.is_empty() {
            push(checks, "gh token", Status::Ok, detail, None);
        } else {
            push(
                checks,
                "gh token",
                Status::Warn,
                format!("{detail}; missing {}", snap.missing_perms.join(", ")),
                Some(
                    "fine-grained: Contents RW, Issues RW, Pull requests RW, Metadata R. Classic: repo"
                        .into(),
                ),
            );
        }
    } else if snap.gh == Login::Ok {
        let extra = snap
            .scopes
            .as_deref()
            .map(|s| format!("; scopes={s}"))
            .unwrap_or_default();
        push(
            checks,
            "gh token",
            Status::Ok,
            format!("unset (using gh auth login){extra}"),
            None,
        );
    } else if snap.gh == Login::Unknown {
        push(
            checks,
            "gh token",
            Status::Warn,
            format!("unknown: {detail} and the gh login could not be checked"),
            snap.gh_hint.clone(),
        );
    } else {
        push(
            checks,
            "gh token",
            Status::Fail,
            detail,
            Some("put GH_TOKEN in ~/.config/atr/shadow.env (mode 0600), never in config".into()),
        );
    }
}

fn push_shadow_token(checks: &mut Vec<Check>, snap: &crate::github_auth::Snapshot, enabled: bool) {
    let key = snap.shadow_key.as_str();
    if enabled {
        if snap.shadow.is_set() {
            push(
                checks,
                "shadow token",
                Status::Ok,
                snap.shadow.detail(key),
                None,
            );
        } else {
            push(
                checks,
                "shadow token",
                Status::Fail,
                snap.shadow.detail(key),
                Some("put a read-only token in ~/.config/atr/shadow.env as this env name".into()),
            );
        }
    } else {
        push(
            checks,
            "shadow token",
            Status::Ok,
            format!("{} (shadow off)", snap.shadow.detail(key)),
            None,
        );
    }
}

fn push_env_mode(checks: &mut Vec<Check>, snap: &crate::github_auth::Snapshot) {
    let Some(mode) = snap.shadow_env_mode else {
        return;
    };
    if mode & 0o077 != 0 {
        push(
            checks,
            "shadow.env mode",
            Status::Warn,
            format!("0o{mode:o} (expected 0600)"),
            Some("chmod 600 ~/.config/atr/shadow.env".into()),
        );
    }
}

/// Reads the labels defined in a GitHub repo (`owner/name`). Injected so
/// tests run without `gh`.
type RepoLabels<'a> = &'a dyn Fn(&str) -> anyhow::Result<Vec<String>>;

/// How long doctor waits for one `gh label list`.
const LABEL_LIST_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

/// `gh label list` through the same `gh` and token the hub and poller use.
fn real_repo_labels(cfg: &Config, config_path: &Path, repo: &str) -> anyhow::Result<Vec<String>> {
    let gh = crate::shadow::resolve_github_cli(&cfg.github.cli)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| cfg.github.cli.clone());
    crate::hub::RealGh {
        cfg,
        config_path,
        gh,
    }
    .repo_labels(repo, LABEL_LIST_LIMIT)
}

/// The command that creates `label` in `repo`. atr never runs it itself.
pub fn gh_label_create_cmd(repo: &str, label: &str) -> String {
    let plain = label
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.' | '/'));
    let label = if plain {
        label.to_string()
    } else {
        format!("'{}'", label.replace('\'', "'\\''"))
    };
    format!("gh label create {label} --repo {repo}")
}

/// `want` minus the labels `have` (GitHub label names ignore case).
fn missing_labels(want: &[String], have: &[String]) -> Vec<String> {
    want.iter()
        .filter(|w| !have.iter().any(|h| h.trim().eq_ignore_ascii_case(w.trim())))
        .cloned()
        .collect()
}

/// The hint for labels missing in `repo`: one `gh label create` each.
fn label_create_hint(repo: &str, missing: &[String]) -> String {
    let cmds: Vec<String> = missing
        .iter()
        .map(|l| gh_label_create_cmd(repo, l))
        .collect();
    format!("create them (atr never does): {}", cmds.join(" && "))
}

/// The label set each watched repo takes issues from (any of them), looked
/// up in the GitHub repo (#369): a label that does not exist there can never
/// be put on an issue, so nothing reaches this host through it.
fn intake_labels_check(checks: &mut Vec<Check>, cfg: &Config, list: RepoLabels) {
    if !cfg.intake_allows(crate::task::SourceKind::Github) {
        return;
    }
    for r in cfg.enabled_watch_repos() {
        if r.github.is_empty() || r.label.is_empty() {
            continue;
        }
        let want = r.labels();
        let name = format!("labels {}", r.name);
        match list(&r.github) {
            Ok(have) => {
                let missing = missing_labels(&want, &have);
                if missing.is_empty() {
                    push(
                        checks,
                        &name,
                        Status::Ok,
                        format!("{}: {}", r.github, want.join(", ")),
                        None,
                    );
                } else {
                    push(
                        checks,
                        &name,
                        Status::Warn,
                        format!(
                            "{}: {} not in the GitHub repo (configured: {}); no issue can carry it, so nothing reaches this host through it",
                            r.github,
                            missing.join(", "),
                            want.join(", ")
                        ),
                        Some(label_create_hint(&r.github, &missing)),
                    );
                }
            }
            Err(e) => push(
                checks,
                &name,
                Status::Ok,
                format!(
                    "{}: {} (not looked up: {})",
                    r.github,
                    want.join(", "),
                    format!("{e:#}").lines().next().unwrap_or("")
                ),
                None,
            ),
        }
    }
}

/// Hub: every `[[worker]]` hand-over label of each hub repo must exist in
/// the GitHub repo (#369). The hub skips a worker whose label is missing
/// there, so such a worker never gets a lane of that repo.
fn hub_worker_labels_check(checks: &mut Vec<Check>, cfg: &Config, list: RepoLabels) {
    if !cfg.hub.enabled {
        return;
    }
    for r in cfg.enabled_watch_repos() {
        if !cfg.hub_watches(&r) {
            continue;
        }
        let allowed = cfg.hub.allowed_for(&r.github, "");
        let mut want: Vec<(String, String)> = Vec::new();
        for w in cfg.workers.iter().filter(|w| w.enabled) {
            if allowed.as_ref().is_some_and(|a| !a.contains(&w.name)) {
                continue;
            }
            want.push((w.name.clone(), w.label.clone()));
            for lane in crate::hub_config::LANES {
                if w.can(lane) {
                    want.push((w.name.clone(), w.lane_label(lane)));
                }
            }
        }
        if want.is_empty() {
            continue;
        }
        let name = format!("hub labels {}", r.name);
        let have = match list(&r.github) {
            Ok(h) => h,
            Err(e) => {
                push(
                    checks,
                    &name,
                    Status::Ok,
                    format!(
                        "{}: worker labels not looked up: {}",
                        r.github,
                        format!("{e:#}").lines().next().unwrap_or("")
                    ),
                    None,
                );
                continue;
            }
        };
        let labels: Vec<String> = want.iter().map(|(_, l)| l.clone()).collect();
        let missing = missing_labels(&labels, &have);
        if missing.is_empty() {
            push(
                checks,
                &name,
                Status::Ok,
                format!("{}: {} worker label(s) exist", r.github, labels.len()),
                None,
            );
            continue;
        }
        let mut by_worker: Vec<(String, Vec<String>)> = Vec::new();
        for (w, l) in want.iter().filter(|(_, l)| missing.contains(l)) {
            match by_worker.iter_mut().find(|(n, _)| n == w) {
                Some((_, ls)) => ls.push(l.clone()),
                None => by_worker.push((w.clone(), vec![l.clone()])),
            }
        }
        let detail = by_worker
            .iter()
            .map(|(w, ls)| format!("worker {w}: {}", ls.join(", ")))
            .collect::<Vec<_>>()
            .join("; ");
        push(
            checks,
            &name,
            Status::Warn,
            format!(
                "{}: not in the GitHub repo: {detail}; the hub gives no work that needs a missing label to that worker",
                r.github
            ),
            Some(label_create_hint(&r.github, &missing)),
        );
    }
}

/// A `[[repo]]` that `[shadow]` also polls is skipped by the label poller.
fn shadow_overlap_check(checks: &mut Vec<Check>, cfg: &Config) {
    if !cfg.intake_allows(crate::task::SourceKind::Github) {
        return;
    }
    for r in cfg.enabled_watch_repos() {
        if crate::shadow::owns_repo(cfg, &r) {
            push(
                checks,
                &format!("shadow overlap {}", r.name),
                Status::Warn,
                format!(
                    "{} is owned by [shadow]; the label poller skips it",
                    r.github
                ),
                Some("disable [shadow], or point it at another repo, to poll it normally".into()),
            );
        }
    }
}

fn repo_path_check(checks: &mut Vec<Check>, cfg: &Config) {
    let repos = cfg.effective_repos();
    let empty = repos.is_empty()
        || (repos.len() == 1 && repos[0].shorthand && repos[0].path.as_os_str().is_empty());
    if empty {
        if cfg.intake_allows(crate::task::SourceKind::Github) {
            push(
                checks,
                "repo_path",
                Status::Fail,
                "empty".into(),
                Some("set repo_path or [[repo]] in config.toml (atr init / atr repos add)".into()),
            );
        } else {
            push(
                checks,
                "repo_path",
                Status::Warn,
                "empty (no default git repo)".into(),
                Some("optional for answer-only / --dir tasks; set repo_path or [[repo]] for git work".into()),
            );
        }
        return;
    }
    for r in &repos {
        let name = if r.shorthand {
            "repo_path".into()
        } else {
            format!("repo.{}", r.name)
        };
        if r.path.as_os_str().is_empty() {
            push(
                checks,
                &name,
                Status::Fail,
                "empty".into(),
                Some("set path on this [[repo]]".into()),
            );
            continue;
        }
        if !r.path.exists() {
            push(
                checks,
                &name,
                Status::Fail,
                format!("{} does not exist", r.path.display()),
                Some("create the repo or atr repos add owner/name --path <dir>".into()),
            );
            continue;
        }
        if r.path.join(".git").exists() || r.path.join(".git").is_file() {
            push(
                checks,
                &name,
                Status::Ok,
                format!("{} (git)", r.path.display()),
                None,
            );
        } else {
            push(
                checks,
                &name,
                Status::Fail,
                format!("{} is not a git repo", r.path.display()),
                Some(format!("git -C {} init", r.path.display())),
            );
        }
    }
}

fn listen_check(checks: &mut Vec<Check>, cfg: &Config, mode: ListenCheck) {
    if cfg.listen.trim().is_empty() {
        push(
            checks,
            "listen",
            Status::Fail,
            "empty".into(),
            Some("set listen = \"127.0.0.1:7420\"".into()),
        );
        return;
    }
    if mode == ListenCheck::Held {
        push(
            checks,
            "listen",
            Status::Ok,
            format!("{} this process", cfg.listen),
            None,
        );
        return;
    }
    if ureq::get(&format!("http://{}/health", cfg.listen))
        .timeout(std::time::Duration::from_secs(1))
        .call()
        .is_ok()
    {
        push(
            checks,
            "listen",
            Status::Ok,
            format!("{} daemon running", cfg.listen),
            None,
        );
        return;
    }
    match TcpListener::bind(&cfg.listen) {
        Ok(_) => push(
            checks,
            "listen",
            Status::Warn,
            format!("{} free (daemon not running)", cfg.listen),
            Some("atr serve  or  atr service install".into()),
        ),
        Err(e) => push(
            checks,
            "listen",
            Status::Fail,
            format!("{} in use ({e})", cfg.listen),
            Some("stop the other process or change listen".into()),
        ),
    }
}

fn reported_usage_check(checks: &mut Vec<Check>, cfg: &Config) {
    let mut bad = Vec::new();
    for p in &cfg.providers {
        let expect = match p.kind.as_str() {
            "claude" => "claude_stream",
            "grok" => "grok_billing",
            _ => "none",
        };
        if p.reported_usage != expect {
            bad.push(format!(
                "{}={} (kind {} wants {expect})",
                p.name, p.reported_usage, p.kind
            ));
        }
    }
    if bad.is_empty() {
        push(
            checks,
            "reported_usage",
            Status::Ok,
            "matches kind".into(),
            None,
        );
    } else {
        push(
            checks,
            "reported_usage",
            Status::Warn,
            bad.join("; "),
            Some("set reported_usage to the kind default or none".into()),
        );
    }
}

fn skip_at_check(checks: &mut Vec<Check>, cfg: &Config) {
    let mut bad = Vec::new();
    for p in &cfg.providers {
        if !(0.0..=1.0).contains(&p.skip_at) {
            bad.push(format!("{}={}", p.name, p.skip_at));
        }
    }
    if bad.is_empty() {
        push(checks, "skip_at", Status::Ok, "all in 0..1".into(), None);
    } else {
        push(
            checks,
            "skip_at",
            Status::Fail,
            bad.join(", "),
            Some("set skip_at between 0 and 1".into()),
        );
    }
}

/// 24 h per-provider avoidable prompt-cache miss rate.
/// Warns when a provider's avoidable-miss rate exceeds `[cache] avoidable_miss_warn_rate`.
/// Providers that report no cache numbers show `unknown` (ok, never a miss).
fn cache_miss_checks(checks: &mut Vec<Check>, cfg: &Config) {
    if !cfg.state_db.exists() {
        return;
    }
    let Ok(db) = crate::db::Db::open(&cfg.state_db) else {
        return;
    };
    cache_miss_checks_with_db(checks, cfg, &db, Timestamp::now());
}

pub(crate) fn cache_miss_checks_with_db(
    checks: &mut Vec<Check>,
    cfg: &Config,
    db: &crate::db::Db,
    now: Timestamp,
) {
    let since = crate::rfc3339::secs(now - jiff::SignedDuration::from_hours(24));
    let Ok(rows) = db.cache_miss_runs_since(&since) else {
        return;
    };
    if rows.is_empty() {
        return;
    }
    let summary = crate::cache_miss::summarize_runs(&rows);
    let threshold = cfg.cache.avoidable_miss_warn_rate;
    for p in &summary.by_provider {
        let name = format!("cache {}", p.provider);
        let classified = p.hit + p.expected_cold + p.avoidable;
        if classified == 0 {
            let plural = if p.unknown == 1 { "" } else { "s" };
            push(
                checks,
                &name,
                Status::Ok,
                format!(
                    "unknown ({} run{plural} in 24h; no cache numbers reported)",
                    p.unknown
                ),
                None,
            );
            continue;
        }
        let rate = p.avoidable as f64 / classified as f64;
        if rate > threshold {
            let mut causes = Vec::new();
            if p.avoidable_idle > 0 {
                let gap = match (p.min_idle_secs, p.max_idle_secs) {
                    (Some(lo), Some(hi)) if lo != hi => format!(
                        " {}..{}",
                        crate::cache_miss::format_duration_short(std::time::Duration::from_secs(
                            lo as u64
                        )),
                        crate::cache_miss::format_duration_short(std::time::Duration::from_secs(
                            hi as u64
                        ))
                    ),
                    (Some(lo), _) => format!(
                        " {}",
                        crate::cache_miss::format_duration_short(std::time::Duration::from_secs(
                            lo as u64
                        ))
                    ),
                    _ => String::new(),
                };
                causes.push(format!("idle {}{}", p.avoidable_idle, gap));
            }
            if p.avoidable_prefix > 0 {
                causes.push(format!("prefix changed {}", p.avoidable_prefix));
            }
            if p.avoidable_other > 0 {
                causes.push(format!("other {}", p.avoidable_other));
            }
            let cause_text = if causes.is_empty() {
                String::new()
            } else {
                format!("; {}", causes.join(", "))
            };
            let hint = if p.avoidable_idle >= p.avoidable_prefix && p.avoidable_idle > 0 {
                "enable [[provider]] keepwarm or shorten idle gaps between resumes"
            } else if p.avoidable_prefix > 0 {
                "keep system prompt, --mcp-config, model, and extra_args stable across resumes"
            } else {
                "inspect `atr tasks <key>` and `atr usage` for cache-miss reasons"
            };
            push(
                checks,
                &name,
                Status::Warn,
                format!(
                    "{:.0}% avoidable misses in 24h ({}/{classified}, threshold {:.0}%{cause_text})",
                    rate * 100.0,
                    p.avoidable,
                    threshold * 100.0
                ),
                Some(hint.into()),
            );
        } else {
            push(
                checks,
                &name,
                Status::Ok,
                format!(
                    "{:.0}% avoidable in 24h ({}/{classified}; {} hit, {} cold)",
                    rate * 100.0,
                    p.avoidable,
                    p.hit,
                    p.expected_cold
                ),
                None,
            );
        }
    }
}

/// `8 cores, 32 GiB` for a slot-cap line. Empty when neither is known.
fn host_size(cores: Option<u64>, total_memory_mb: Option<u64>) -> String {
    let mut parts = Vec::new();
    if let Some(c) = cores.filter(|c| *c > 0) {
        parts.push(format!("{c} cores"));
    }
    if let Some(mb) = total_memory_mb.filter(|mb| *mb > 0) {
        parts.push(format!("{} GiB", (mb + 512) / 1024));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

const SLOT_CAPS_HINT: &str = "atr config set host.max_coding <n> (also host.max_testing, host.max_total, host.max_research, host.max_heavy); see docs/CONFIG.md, Host resource gate";

/// This host's `[host]` task caps. They default to `0` (off), so a host can
/// run with only the load/memory gate and nothing says so. On a hub that
/// also runs tasks here (a `local = true` worker) that is a warning: the hub
/// places work by the free slots a worker reports. A hub-only config runs no
/// tasks, and its remote workers each get a `hub slots <worker>` line.
fn host_slots_check(
    checks: &mut Vec<Check>,
    cfg: &Config,
    cores: u32,
    total_memory_mb: Option<u64>,
) {
    let caps = crate::slots::Caps::of(&cfg.host);
    let h = &cfg.host;
    if h.adaptive && !crate::host::adaptive_on(h) {
        // On, but with nothing to raise: say so rather than look active.
        push(
            checks,
            "host slots",
            Status::Warn,
            format!(
                "{}; [host] adaptive is on but does nothing: it needs max_total > 0 and max_total_adaptive above it (now {} and {})",
                if caps.none_set() { "no caps set".to_string() } else { caps.summary() },
                h.max_total,
                h.max_total_adaptive
            ),
            Some("atr config set host.max_total_adaptive <n> (above host.max_total), or turn host.adaptive off".into()),
        );
        return;
    }
    if !caps.none_set() {
        let mut detail = caps.summary();
        if crate::host::adaptive_on(h) {
            let mut when = Vec::new();
            if h.adaptive_max_load > 0.0 {
                when.push(format!("load < {:.2}/core", h.adaptive_max_load));
            }
            if h.adaptive_min_available_pct > 0 {
                when.push(format!(
                    ">= {}% memory available",
                    h.adaptive_min_available_pct
                ));
            }
            when.push("memory pressure not warn/critical".into());
            detail.push_str(&format!(
                "; adaptive total up to {} while {}",
                h.max_total_adaptive,
                when.join(" and ")
            ));
        }
        push(checks, "host slots", Status::Ok, detail, None);
        return;
    }
    let hub_runs_tasks_here = cfg.hub.enabled && cfg.workers.iter().any(|w| w.enabled && w.local);
    let status = if hub_runs_tasks_here {
        Status::Warn
    } else {
        Status::Ok
    };
    push(
        checks,
        "host slots",
        status,
        format!(
            "no caps set{}; only the load/memory gate limits how many tasks run at once",
            host_size(Some(cores as u64), total_memory_mb)
        ),
        Some(SLOT_CAPS_HINT.into()),
    );
}

/// The first release whose worker checks that a `pr` or `branch` task
/// delivered its work before it says `waiting` (#299, in v0.1.77).
pub(crate) const MIN_DELIVERY_CHECK_VERSION: &str = "0.1.77";

/// A `hub version <worker>` warning when a remote worker does not run the
/// hub's atr release (#418: older or newer; the git sha is not compared), or,
/// worded for what it breaks, an atr older than [`MIN_DELIVERY_CHECK_VERSION`]
/// (#301): such a worker still shows a `pr` task whose push or `gh pr create`
/// failed as `waiting`, and the hub passes it. Quiet when the worker reports
/// no version it can read, or the same release as the hub.
fn hub_worker_version_check(
    checks: &mut Vec<Check>,
    worker: &str,
    status: &serde_json::Value,
    hub_version: &str,
) {
    let version = status
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let behind = |v: &str| crate::hub::dash::version_behind(v, MIN_DELIVERY_CHECK_VERSION);
    if version.is_empty() {
        return;
    }
    if !behind(version) || behind(hub_version) {
        if let Some(k) = crate::hub::dash::version_skew(version, hub_version) {
            let release = |v: &str| v.split_whitespace().next().unwrap_or("").to_string();
            push(
                checks,
                &format!("hub version {worker}"),
                Status::Warn,
                format!(
                    "worker runs atr {}, {} (atr {})",
                    release(version),
                    k.of_hub(),
                    release(hub_version)
                ),
                Some("run one atr release on the hub and every worker (`atr upgrade <version>` on the host that differs)".into()),
            );
        }
        return;
    }
    push(
        checks,
        &format!("hub version {worker}"),
        Status::Warn,
        format!(
            "worker runs atr {version}, older than {MIN_DELIVERY_CHECK_VERSION}: a pr task whose push or gh pr create failed still shows waiting there, and the hub passes it"
        ),
        Some("upgrade workers with the hub (`atr upgrade` on that host)".into()),
    );
}

/// One `hub slots <worker>` line from a remote worker's `/status`: the caps
/// that worker enforces, or a warning when it reports none.
fn hub_worker_slots_check(checks: &mut Vec<Check>, worker: &str, status: &serde_json::Value) {
    let name = format!("hub slots {worker}");
    let host = status.get("host");
    let Some(caps) = host.and_then(crate::slots::Caps::from_status_host) else {
        push(
            checks,
            &name,
            Status::Warn,
            "its /status has no host.slots, so the hub treats every slot there as free".into(),
            Some("upgrade atr on that host".into()),
        );
        return;
    };
    if !caps.none_set() {
        push(checks, &name, Status::Ok, caps.summary(), None);
        return;
    }
    let size = host_size(
        host.and_then(|h| h.pointer("/compute/cores"))
            .and_then(|v| v.as_u64()),
        host.and_then(|h| h.pointer("/compute/total_memory_mb"))
            .and_then(|v| v.as_u64()),
    );
    push(
        checks,
        &name,
        Status::Warn,
        format!(
            "no caps set on that host{size}; the hub places work there by load and memory only"
        ),
        Some(format!("on that host: {SLOT_CAPS_HINT}")),
    );
}

/// Which user services are installed and in what role (#231). Silent when
/// none is. Reads the service files only; never asks launchd or systemd.
fn services_check(checks: &mut Vec<Check>, pair: &crate::service::Pair) {
    use crate::service::Kind;
    let role = |k: Kind| {
        pair.installed(k)
            .map(|i| i.role.unwrap_or_else(|| "both, no ATR_ROLE".into()))
    };
    let (worker, hub) = (role(Kind::Worker), role(Kind::Hub));
    let part = |k: Kind, r: &str| format!("{} ({r})", pair.name(k));
    match (worker, hub) {
        (None, None) => {}
        (Some(w), Some(h)) => {
            let detail = format!("{} + {}", part(Kind::Worker, &w), part(Kind::Hub, &h));
            if w == "worker" && h == "hub" {
                push(checks, "services", Status::Ok, detail, None);
            } else {
                push(
                    checks,
                    "services",
                    Status::Warn,
                    format!("{detail}: expected a worker and a hub"),
                    Some(
                        "`atr service install` rewrites both (it waits for an idle worker)".into(),
                    ),
                );
            }
        }
        (Some(w), None) => {
            let hint = (w != "worker").then(|| {
                "one process; `atr service install --dry-run` shows the move to a hub and a worker"
                    .to_string()
            });
            push(checks, "services", Status::Ok, part(Kind::Worker, &w), hint);
        }
        (None, Some(h)) => push(checks, "services", Status::Ok, part(Kind::Hub, &h), None),
    }
}

/// Where the chat bot runs on a host with a hub service (#447): one bot
/// token on in both `config.toml` and `hub.toml` fails; a bot in the hub
/// service without the key it hands work to the workers with warns. Silent
/// without a `hub.toml`.
fn chat_bot_check(checks: &mut Vec<Check>, pair: &crate::service::Pair) {
    if let Some((ok, detail, hint)) = crate::bot_move::doctor_line(pair) {
        let status = if ok { Status::Ok } else { Status::Fail };
        push(checks, "chat bot", status, detail, hint);
    }
    if let Some((detail, hint)) = crate::bot_move::key_line(pair) {
        push(checks, "chat bot key", Status::Warn, detail, Some(hint));
    }
}

/// `ExitTimeOut` and `ThrottleInterval` of each installed LaunchAgent (#288).
/// A plist an older atr wrote has neither: launchd then ends a stopping
/// service after its own, shorter time. One line per installed plist, a
/// warning when a key is missing; a value the operator set is shown as it
/// is, and an `ExitTimeOut` over what launchd applies
/// ([`crate::service::LAUNCHD_EXIT_TIMEOUT_CAP_SECS`]) says so without being
/// a warning. Silent for a systemd unit and without a service file. Reads
/// the plist only; never asks launchd.
fn launchd_keys_check(checks: &mut Vec<Check>, pair: &crate::service::Pair) {
    use crate::service::{
        Kind, EXIT_TIMEOUT_SECS, LAUNCHD_EXIT_TIMEOUT_CAP_SECS, THROTTLE_INTERVAL_SECS,
    };
    for kind in [Kind::Worker, Kind::Hub] {
        let Some(installed) = pair.installed(kind).filter(|i| i.launchd) else {
            continue;
        };
        let name = match kind {
            Kind::Worker => "launchd keys",
            Kind::Hub => "launchd keys (hub)",
        };
        let file = pair.file(kind);
        let missing = installed.missing_launchd_keys();
        if missing.is_empty() {
            let secs = |v: Option<u32>| v.map(|n| format!("{n}s")).unwrap_or_default();
            // The plist may ask for more than launchd gives.
            let capped = installed
                .exit_timeout
                .filter(|n| *n > LAUNCHD_EXIT_TIMEOUT_CAP_SECS)
                .map(|_| format!(" (launchd applies {LAUNCHD_EXIT_TIMEOUT_CAP_SECS}s at most)"))
                .unwrap_or_default();
            push(
                checks,
                name,
                Status::Ok,
                format!(
                    "{}: ExitTimeOut {}{capped}, ThrottleInterval {}",
                    pair.name(kind),
                    secs(installed.exit_timeout),
                    secs(installed.throttle_interval)
                ),
                None,
            );
            continue;
        }
        let mut why = Vec::new();
        if missing.contains(&"ExitTimeOut") {
            why.push(format!(
                "without ExitTimeOut launchd kills a stopping service after its own, shorter time (5s on macOS 27; atr writes {EXIT_TIMEOUT_SECS}s)"
            ));
        }
        if missing.contains(&"ThrottleInterval") {
            why.push(format!(
                "without ThrottleInterval a service that keeps exiting is started again at launchd's own pace (atr writes {THROTTLE_INTERVAL_SECS}s)"
            ));
        }
        push(
            checks,
            name,
            Status::Warn,
            format!(
                "{} has no {}: {}",
                file.display(),
                missing.join(" and no "),
                why.join("; ")
            ),
            Some(format!(
                "`atr service install` writes the plist again and reloads the service (the worker only when it is idle; the old file is kept as {}.bak)",
                file.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            )),
        );
    }
}

/// The schema of every state db of this host (#283): the db of the config
/// doctor was run with and the db of the other config of the pair (the hub's
/// `hub-state.db` on a host with two services). A db newer than this atr is
/// a failure: this binary refuses to open it, and so does the service. A db
/// that is older says that the next start migrates it and where the copy
/// goes. Reads `PRAGMA user_version` through a read-only connection: no db
/// is created or migrated by the check.
fn state_db_schema_check(
    checks: &mut Vec<Check>,
    config_path: &Path,
    cfg: &Config,
    pair: &crate::service::Pair,
) {
    use crate::db::schema::{migration_backup_path, schema_version_of, CURRENT_SCHEMA_VERSION};
    let other = if crate::service::is_hub_config_path(config_path) {
        &pair.worker_cfg
    } else {
        &pair.hub_cfg
    };
    let mut dbs = vec![("state db", cfg.state_db.clone())];
    if other.exists() {
        if let Ok(other_cfg) = crate::config::load_config(other) {
            if !crate::config::paths_eq(&other_cfg.state_db, &cfg.state_db) {
                let name = if crate::service::is_hub_config_path(other) {
                    "state db (hub)"
                } else {
                    "state db (worker)"
                };
                dbs.push((name, other_cfg.state_db));
            }
        }
    }
    for (name, db) in dbs {
        let version = match schema_version_of(&db) {
            Ok(Some(v)) => v,
            // No db yet: the first start creates it.
            Ok(None) => continue,
            Err(e) => {
                push(
                    checks,
                    name,
                    Status::Warn,
                    format!("{}: cannot read the schema ({e:#})", db.display()),
                    None,
                );
                continue;
            }
        };
        if version > CURRENT_SCHEMA_VERSION {
            let too_new = crate::db::SchemaTooNew::new(&db, version, CURRENT_SCHEMA_VERSION);
            push(
                checks,
                name,
                Status::Fail,
                format!(
                    "{} is schema {version}, atr {} needs schema {CURRENT_SCHEMA_VERSION}: a newer atr wrote it, and this one refuses to open it",
                    db.display(),
                    env!("ATR_VERSION")
                ),
                Some(too_new.fix()),
            );
        } else if version < CURRENT_SCHEMA_VERSION {
            push(
                checks,
                name,
                Status::Ok,
                format!(
                    "{} schema {version}; the next start of atr {} migrates it to {CURRENT_SCHEMA_VERSION} and keeps a copy in {}",
                    db.display(),
                    env!("ATR_VERSION"),
                    migration_backup_path(&db, version).display()
                ),
                None,
            );
        } else {
            push(
                checks,
                name,
                Status::Ok,
                format!("{} schema {version}", db.display()),
                None,
            );
        }
    }
}

/// The file each installed LaunchAgent sends its stderr to (#263): its size,
/// and a warning when it is over [`crate::bootlog::WARN_BYTES`], which a
/// running `atr serve` never lets it reach. Silent without a service file or
/// without such a file (systemd logs to the journal). Reads sizes only.
fn boot_log_check(checks: &mut Vec<Check>, pair: &crate::service::Pair) {
    use crate::bootlog::{human, kept_path, MAX_BYTES, WARN_BYTES};
    use crate::service::Kind;
    for kind in [Kind::Worker, Kind::Hub] {
        let Some(path) = pair.installed(kind).and_then(|i| i.stderr) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = match kind {
            Kind::Worker => "boot log",
            Kind::Hub => "boot log (hub)",
        };
        let size = meta.len();
        if size > WARN_BYTES {
            push(
                checks,
                name,
                Status::Warn,
                format!(
                    "{} is {}; a running atr keeps it under {}",
                    path.display(),
                    human(size),
                    human(MAX_BYTES)
                ),
                Some(format!(
                    "`atr service restart` (an atr from before this limit is still running, or the service is stopped); atr then keeps the last {} in {}",
                    human(MAX_BYTES),
                    kept_path(&path).display()
                )),
            );
        } else {
            push(
                checks,
                name,
                Status::Ok,
                format!(
                    "{} {} (cut at {}, the last part kept in {})",
                    path.display(),
                    human(size),
                    human(MAX_BYTES),
                    kept_path(&path)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                None,
            );
        }
    }
}

/// A Mac that nobody logs in to (#289). The LaunchAgents atr installs are
/// limited to the desktop session (`LimitLoadToSessionType` `Aqua`), so after
/// a reboot they start when the user logs in at the desktop and not before.
/// With automatic login that happens by itself; without it atr stays down
/// until someone logs in. One line when an installed plist is Aqua-only: a
/// warning when automatic login is off, is set for another user, or cannot
/// be read. Silent for a systemd unit, without a service file, and for a
/// plist that is not limited to Aqua. `auto_login` is asked only then; it
/// reads a preference and never asks launchd.
fn desktop_login_check(
    checks: &mut Vec<Check>,
    pair: &crate::service::Pair,
    auto_login: impl FnOnce() -> crate::service::AutoLogin,
    user: Option<&str>,
) {
    use crate::service::{AutoLogin, Kind, AUTO_LOGIN_CHECK};
    if !pair.is_macos() {
        return;
    }
    let names: Vec<String> = [Kind::Worker, Kind::Hub]
        .into_iter()
        .filter(|k| pair.aqua_only(*k))
        .map(|k| pair.name(k))
        .collect();
    if names.is_empty() {
        return;
    }
    let (services, load, start) = if names.len() == 1 {
        (names[0].clone(), "loads", "starts")
    } else {
        (names.join(" and "), "load", "start")
    };
    // No name on record for this user: any automatic login is taken as theirs.
    let known = user.is_some();
    let user = user.unwrap_or("this user");
    let hint = || {
        Some(format!(
            "on a Mac nobody logs in to, turn on automatic login for {user} (System Settings, Users & Groups; macOS does not offer it with FileVault on), then check: `{AUTO_LOGIN_CHECK}` prints {user}. On a Mac you log in to yourself nothing needs fixing. See docs/INSTALL.md, Headless Mac"
        ))
    };
    match auto_login() {
        AutoLogin::User(name) if name == user || !known => push(
            checks,
            "desktop login",
            Status::Ok,
            format!("automatic login is on for {name}: {services} {start} after a reboot by {}", if names.len() == 1 { "itself" } else { "themselves" }),
            None,
        ),
        AutoLogin::User(name) => push(
            checks,
            "desktop login",
            Status::Warn,
            format!(
                "automatic login is on for {name}, not for {user}: {services} {load} only in the desktop (Aqua) session of {user}, so after a reboot nothing of atr runs until {user} logs in at the desktop"
            ),
            hint(),
        ),
        AutoLogin::Off => push(
            checks,
            "desktop login",
            Status::Warn,
            format!(
                "{services} {load} only in the desktop (Aqua) session and automatic login is off: after a reboot nothing of atr runs until {user} logs in at the desktop (an SSH login does not count)"
            ),
            hint(),
        ),
        AutoLogin::Unknown(why) => push(
            checks,
            "desktop login",
            Status::Warn,
            format!(
                "{services} {load} only in the desktop (Aqua) session, and whether automatic login is on could not be read ({why}): without it nothing of atr runs after a reboot until {user} logs in at the desktop"
            ),
            hint(),
        ),
    }
}

/// The Android probe as the installed worker service would run it (#307):
/// the `PATH` and the SDK variables of its service file, with what the
/// launcher adds from `shadow.env`, and the home folder of the pair. `None`
/// without a worker service file, and when `shadow.env` sets `PATH` (its
/// value can refer to other variables, so the file alone does not say).
fn service_android_probe(
    pair: &crate::service::Pair,
) -> Option<(String, crate::hostcaps::AndroidProbe)> {
    use crate::service::Kind;
    use crate::telegram_setup::read_shadow_env_var;
    let installed = pair.installed(Kind::Worker)?;
    if installed.role.as_deref() == Some("hub") {
        return None;
    }
    let shadow = pair.home.join(".config/atr/shadow.env");
    // The launcher may set PATH or the SDK vars from either file; atr cannot
    // tell what the shell makes of serve-env.sh, so it does not guess.
    if read_shadow_env_var(&shadow, "PATH").is_some()
        || pair.home.join(".config/atr/serve-env.sh").exists()
    {
        return None;
    }
    let home = pair.home.display().to_string();
    let path = installed
        .path
        .clone()
        .unwrap_or_default()
        .replace("%h", &home);
    let mut vars = installed
        .sdk_vars
        .clone()
        .map(|v| v.map(|p| p.into_os_string()));
    for (slot, var) in vars.iter_mut().zip(crate::hostcaps::SDK_VARS) {
        if let Some(v) = read_shadow_env_var(&shadow, var) {
            *slot = Some(crate::config::expand_path(&v).into_os_string());
        }
    }
    let probe = crate::hostcaps::android_probe_in(
        std::ffi::OsStr::new(&path),
        vars,
        &pair.home,
        pair.is_macos(),
    );
    Some((pair.name(Kind::Worker), probe))
}

/// Android on this host (#307): the `adb` the capability probe finds, or
/// where it looked. A worker reports `capabilities.android` from the same
/// probe, and a hub gives a worker without it no Android lane.
///
/// `here` is the probe of the process that runs doctor. A service started by
/// launchd or systemd has another environment (no shell profile), so the
/// installed worker service is probed with its own ([`service_android_probe`])
/// and gets a line of its own when the two differ: `adb` that only a
/// terminal finds is the case that makes a worker say `android: false` on a
/// host where `adb` works.
///
/// Missing `adb` is a warning only on a host that is set up for Android
/// work: an enabled `[[repo]]` watches an `…:android` lane label.
fn android_check(
    checks: &mut Vec<Check>,
    cfg: &Config,
    pair: &crate::service::Pair,
    here: &crate::hostcaps::AndroidProbe,
) {
    let mut wanted: Vec<String> = Vec::new();
    for r in cfg.enabled_watch_repos() {
        for l in r.labels() {
            if crate::hub_config::lane_of_label(&l) == Some("android") && !wanted.contains(&l) {
                wanted.push(l);
            }
        }
    }
    let service = service_android_probe(pair);
    let service_finds = service.as_ref().is_some_and(|(_, p)| p.adb.is_some());
    let default_sdk = crate::hostcaps::default_sdk_dir(&pair.home, pair.is_macos());
    let missing = here.adb.is_none() && !service_finds;
    let detail = if wanted.is_empty() || !missing {
        here.describe()
    } else {
        format!(
            "{}; this host watches {}, and without adb the worker reports android: false, so a hub gives it no Android lane",
            here.describe(),
            wanted.join(", ")
        )
    };
    push(
        checks,
        "android",
        if missing && !wanted.is_empty() {
            Status::Warn
        } else {
            Status::Ok
        },
        detail,
        Some(format!(
            "install the Android SDK platform-tools (Android Studio puts the SDK at {}), or set ANDROID_HOME where atr runs",
            default_sdk.display()
        )),
    );
    let Some((name, svc)) = service else {
        return;
    };
    match (&here.adb, &svc.adb) {
        (Some(adb), None) => push(
            checks,
            "android (service)",
            Status::Warn,
            format!(
                "{name} does not find the adb this terminal finds ({}): with its own PATH and variables there is {}, so the worker reports android: false",
                adb.display(),
                svc.describe()
            ),
            Some(format!(
                "a service does not read your shell profile. `atr service upgrade` writes ANDROID_HOME into {} when the SDK is at {}; for an SDK somewhere else add ANDROID_HOME to that file's environment by hand, then `atr service install` (it keeps the key and loads the file again)",
                pair.file(crate::service::Kind::Worker).display(),
                default_sdk.display()
            )),
        ),
        (None, Some(_)) => push(
            checks,
            "android (service)",
            Status::Ok,
            format!("{name}: {}", svc.describe()),
            None,
        ),
        _ => {}
    }
}

/// `[shared_config]`: what the hub publishes, or what this worker applied.
/// Silent when the feature is off. Reads the config and the cache file only.
fn shared_config_check(checks: &mut Vec<Check>, cfg: &Config) {
    let sc = &cfg.shared_config;
    if sc.serve {
        let doc = crate::shared_config::Published::from_config(cfg);
        push(
            checks,
            "shared config",
            Status::Ok,
            format!(
                "hub: version {} ({} class list(s), {} repo(s)) served at {}",
                doc.version,
                doc.classes.len(),
                doc.repos.len(),
                crate::shared_config::ROUTE
            ),
            Some("`atr worker list` shows which workers differ".into()),
        );
        if !cfg.hub.enabled {
            push(
                checks,
                "shared config hub",
                Status::Warn,
                "[shared_config] serve is on but [hub] is off, so nothing tracks worker drift"
                    .into(),
                Some("set hub.enabled = true, or drop [shared_config] serve".into()),
            );
        }
        return;
    }
    if !sc.follows() {
        return;
    }
    let Some(a) = &cfg.shared_applied else {
        push(
            checks,
            "shared config",
            Status::Warn,
            format!(
                "nothing pulled yet from {}; this host still uses its own lists",
                sc.hub_url
            ),
            Some("run `atr config pull` to see why".into()),
        );
        return;
    };
    let age = crate::rfc3339::parse(&a.fetched)
        .map(|t| jiff::Timestamp::now().duration_since(t).as_secs().max(0) as u64);
    let stale = age.is_some_and(|s| s > sc.poll_interval.as_secs().saturating_mul(10).max(600));
    push(
        checks,
        "shared config",
        if stale { Status::Warn } else { Status::Ok },
        format!(
            "{} from {} ({} class list(s), {} repo(s)); pulled {}",
            crate::shared_config::version_label(&a.version, a.revision),
            sc.hub_url,
            a.classes,
            a.repos,
            match age {
                Some(s) => format!(
                    "{} ago",
                    crate::duration::format_duration(std::time::Duration::from_secs(s))
                ),
                None => "at an unknown time".into(),
            }
        ),
        stale.then(|| "the hub has not answered for a while; run `atr config pull`".into()),
    );
    if !a.overridden_classes.is_empty() {
        push(
            checks,
            "shared config lists",
            Status::Ok,
            format!(
                "the hub's list replaces this file's [labels.<name>] providers for: {}",
                a.overridden_classes.join(", ")
            ),
            None,
        );
    }
    for p in a.problems() {
        push(
            checks,
            "shared config drift",
            Status::Warn,
            p,
            Some("see docs/hub-and-workers.md, Shared config".into()),
        );
    }
}

/// `[hub]` / `[[worker]]` health. Remote workers are read from their
/// `/status` through `fetch` (injected for tests). A `daytime_only` worker
/// that is off outside its window is a warning, never a failure.
/// With `[hub] review_labels` set, the hub writes commit statuses on each
/// repo it watches (#356). One line per repo: a token that GitHub refuses
/// is a failure, no answer is a warning.
fn hub_status_check(
    checks: &mut Vec<Check>,
    cfg: &Config,
    probe: &dyn Fn(&str) -> crate::hub::statuses::StatusWrite,
) {
    use crate::hub::statuses::StatusWrite;
    if !cfg.hub.enabled || cfg.hub.review_labels.is_empty() {
        return;
    }
    let repos: Vec<String> = cfg
        .enabled_watch_repos()
        .into_iter()
        .filter(|r| cfg.hub_watches(r))
        .map(|r| r.github.trim().to_string())
        .collect();
    for repo in repos {
        let name = format!("hub commit statuses {repo}");
        match probe(&repo) {
            StatusWrite::Yes => push(
                checks,
                &name,
                Status::Ok,
                "token can write commit statuses".into(),
                None,
            ),
            StatusWrite::No(why) => push(
                checks,
                &name,
                Status::Fail,
                format!("token cannot write commit statuses: {why}"),
                Some(
                    "give the hub's GitHub token Commit statuses: Read and write on this repo (fine-grained PAT), or repo:status (classic)".into(),
                ),
            ),
            StatusWrite::Unknown(why) => push(
                checks,
                &name,
                Status::Warn,
                format!("could not check: {why}"),
                None,
            ),
        }
    }
}

fn hub_check(
    checks: &mut Vec<Check>,
    cfg: &Config,
    fetch: &dyn Fn(&crate::hub_config::WorkerEntry) -> anyhow::Result<serde_json::Value>,
) {
    if !cfg.hub.enabled {
        push(
            checks,
            "hub",
            Status::Ok,
            format!("off ({} [[worker]] entries configured)", cfg.workers.len()),
            None,
        );
        return;
    }
    let active = cfg.workers.iter().filter(|w| w.enabled).count();
    push(
        checks,
        "hub",
        Status::Ok,
        format!(
            "enabled; {active} worker(s); intake {}; wake {}",
            cfg.hub.intake_labels.join(","),
            if cfg.hub.notify_agent.is_empty() {
                "(none)"
            } else {
                cfg.hub.notify_agent.as_str()
            }
        ),
        None,
    );
    if cfg.hub.notify_agent.is_empty() {
        push(
            checks,
            "hub notify agent",
            Status::Warn,
            "[hub] notify_agent is not set, so the hub sends no end-wake (a repo's own notify_agent still does)".into(),
            Some("set [hub] notify_agent to the agent that gets the end-wake".into()),
        );
    }
    if !cfg.notify.tincan.enabled {
        push(
            checks,
            "hub end-wake",
            Status::Warn,
            "[notify.tincan] is disabled, so the hub cannot send its end-wake".into(),
            Some("set notify.tincan.enabled = true".into()),
        );
    }
    // Intake of a hub-routed repo is the hub's: the local poller leaves the
    // intake labels alone, so one in the [[repo]] label list does nothing.
    for r in cfg.enabled_watch_repos() {
        if cfg.poll_labels(&r).len() < r.labels().len() {
            push(
                checks,
                &format!("hub repo {}", r.name),
                Status::Warn,
                format!(
                    "[[repo]] label {:?} contains a hub intake label; the hub routes this repo, so the local poller ignores that label",
                    r.label
                ),
                Some("the [[repo]] label list should hold only this worker's atr:<name> labels".into()),
            );
        }
    }
    let problems = cfg.hub_allowed_problems();
    if !problems.is_empty() {
        push(
            checks,
            "hub allowed_workers",
            Status::Warn,
            problems.join("; "),
            Some("fix [hub.allowed_workers]: keys are a [[repo]] name, its GitHub slug, or coding/proof/research/review; values are [[worker]] names".into()),
        );
    }
    let now = jiff::Timestamp::now();
    for w in cfg.workers.iter().filter(|w| w.enabled) {
        let name = format!("hub worker {}", w.name);
        // #663: every `hub worker` line names the soft preference, so an
        // operator sees why this worker gets that platform first.
        let prefers = if w.preferred_capabilities.is_empty() {
            String::new()
        } else {
            format!("; prefers {}", w.preferred_capabilities.join(","))
        };
        if w.local {
            push(
                checks,
                &name,
                Status::Ok,
                format!("local (this process){prefers}"),
                None,
            );
            continue;
        }
        let first = checks.len();
        if w.plain_http_status() {
            push(
                checks,
                &format!("{name} transport"),
                Status::Warn,
                format!(
                    "status_url {} is plain http to another host: anyone on the path can change what it reports",
                    w.status_url
                ),
                Some("serve the worker over https (for example Tailscale Serve) and use that URL".into()),
            );
        }
        match fetch(w) {
            Ok(st) => {
                let level = st
                    .pointer("/github_auth/level")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let live = |lane: &str| {
                    st.pointer(&format!("/capabilities/{lane}"))
                        .and_then(|v| v.as_bool())
                };
                let missing: Vec<&str> = crate::hub_config::LANES
                    .iter()
                    .copied()
                    .filter(|l| w.can(l) && live(l) == Some(false))
                    .collect();
                if level == "fail" {
                    push(
                        checks,
                        &name,
                        Status::Fail,
                        "reachable, but its GitHub auth is failing".into(),
                        Some("fix the token on that host".into()),
                    );
                } else if !missing.is_empty() {
                    push(
                        checks,
                        &name,
                        Status::Warn,
                        format!(
                            "reachable; configured capability not reported live: {}",
                            missing.join(",")
                        ),
                        None,
                    );
                } else {
                    push(
                        checks,
                        &name,
                        Status::Ok,
                        format!("reachable; github auth {level}"),
                        None,
                    );
                }
                hub_worker_slots_check(checks, &w.name, &st);
                hub_worker_version_check(checks, &w.name, &st, crate::VERSION);
            }
            Err(e)
                if w.weekend_off(now)
                    || (w.daytime_only && !w.in_window(w.zone_hm(now, &cfg.display_timezone))) =>
            {
                push(
                    checks,
                    &name,
                    Status::Warn,
                    if w.weekend_off(now) {
                        format!("unreachable on its weekend off ({e:#})")
                    } else {
                        format!("unreachable outside its daytime window ({e:#})")
                    },
                    None,
                )
            }
            Err(e) => push(
                checks,
                &name,
                Status::Fail,
                format!("{} unreachable: {e:#}", w.status_url),
                Some("check Tailscale Serve on that host (`atr worker list`)".into()),
            ),
        }
        if let Some(c) = checks[first..].iter_mut().find(|c| c.name == name) {
            c.detail.push_str(&prefers);
        }
    }
}

fn tincan_check(checks: &mut Vec<Check>, cfg: &Config) {
    let tc = &cfg.notify.tincan;
    if !tc.enabled {
        push(checks, "tincan", Status::Ok, "disabled".into(), None);
        return;
    }
    let Some(bin) = crate::tincan::resolve_bin(&tc.bin) else {
        push(
            checks,
            "tincan",
            Status::Fail,
            format!("{} not found", tc.bin),
            Some("install Agent Tincan and put `tincan` on PATH, or set notify.tincan.bin".into()),
        );
        return;
    };
    push(
        checks,
        "tincan",
        Status::Ok,
        bin.display().to_string(),
        None,
    );
    let agents = crate::tincan::configured_agents(cfg);
    if agents.is_empty() {
        push(
            checks,
            "tincan agent",
            Status::Fail,
            "no default_agent or labels.*.notify_agent".into(),
            Some("set notify.tincan.default_agent (e.g. app-team)".into()),
        );
        return;
    }
    // Real mesh pongs take about 10–12s. `notify.tincan.timeout` (default
    // 10s) is the fire-and-forget budget for `tincan ask`, and the old 5s
    // cap made doctor warn on a healthy relay. Wait at least 20s, or the
    // configured timeout when it is longer.
    let timeout = doctor_tincan_ping_timeout(tc.timeout);
    let scrub = crate::tincan::scrub_keys(cfg);
    let bin = bin.to_string_lossy().into_owned();
    for agent in agents {
        push_tincan_ping(checks, &bin, &agent, timeout, &scrub);
    }
}

/// Doctor ping budget. Never shorter than 20s. A longer
/// `notify.tincan.timeout` is honored so an operator who already raised the
/// notify budget is not capped below it.
fn doctor_tincan_ping_timeout(configured: std::time::Duration) -> std::time::Duration {
    configured.max(std::time::Duration::from_secs(20))
}

fn format_ping_waited(timeout: std::time::Duration) -> String {
    if timeout < std::time::Duration::from_secs(1) {
        format!("{}ms", timeout.as_millis())
    } else {
        crate::duration::format_duration(timeout)
    }
}

fn push_tincan_ping(
    checks: &mut Vec<Check>,
    bin: &str,
    agent: &str,
    timeout: std::time::Duration,
    scrub: &[String],
) {
    let name = format!("tincan ping {agent}");
    match crate::tincan::ping_peer(bin, agent, timeout, scrub) {
        crate::tincan::PingOutcome::Reachable => {
            push(checks, &name, Status::Ok, "reachable".into(), None);
        }
        crate::tincan::PingOutcome::Slow { request_id, .. } => {
            let waited = format_ping_waited(timeout);
            let detail = match request_id {
                Some(id) => format!("slow (request {id} queued; no pong within {waited})"),
                None => format!("slow (accepted/queued; no pong within {waited})"),
            };
            push(checks, &name, Status::Ok, detail, None);
        }
        crate::tincan::PingOutcome::Failed { detail } => {
            push(
                checks,
                &name,
                Status::Warn,
                format!("failed: {detail}"),
                Some(format!(
                    "tincan ping {agent} failed; check Agent Tincan login and that this host can reach {agent}"
                )),
            );
        }
    }
}

fn telegram_check(checks: &mut Vec<Check>, cfg: &Config, config_path: &Path) {
    if !cfg.telegram.enabled {
        push(checks, "telegram", Status::Ok, "disabled".into(), None);
        return;
    }
    let h = crate::telegram_health::status_json(cfg, config_path, Timestamp::now());
    let (st, hint) = match h["level"].as_str().unwrap_or("unknown") {
        "fail" => (
            Status::Fail,
            Some("check this host's network/DNS/proxy to api.telegram.org; see docs/TROUBLESHOOTING.md#6-telegram".to_string()),
        ),
        "warn" => (Status::Warn, Some("transient network trouble to api.telegram.org; watch atr logs".to_string())),
        _ => (Status::Ok, None),
    };
    push(
        checks,
        "telegram reachability",
        st,
        h["message"].as_str().unwrap_or("").to_string(),
        hint,
    );
    let shadow = crate::telegram_setup::shadow_env_path(config_path);
    let key = cfg.telegram.bot_token_env.as_str();
    let from_env = std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let from_shadow = crate::telegram_setup::read_shadow_env_var(&shadow, key);
    let from_file = crate::telegram::bot_token(&cfg.telegram).filter(|_| from_env.is_none());
    if from_env.is_some() || from_shadow.is_some() || from_file.is_some() {
        let detail = if from_env.is_some() {
            format!("{key} set")
        } else if from_shadow.is_some() {
            format!("{key} in shadow.env")
        } else {
            "token_file set".into()
        };
        push(checks, "telegram token", Status::Ok, detail, None);
    } else {
        push(
            checks,
            "telegram token",
            Status::Fail,
            format!("{key} unset"),
            Some("atr telegram setup  (token goes in shadow.env, not config)".into()),
        );
    }
    if cfg.telegram.allowed_chat_ids.is_empty() {
        push(
            checks,
            "telegram chat",
            Status::Fail,
            "allowed_chat_ids empty".into(),
            Some("atr telegram setup".into()),
        );
    } else {
        let ids: Vec<String> = cfg
            .telegram
            .allowed_chat_ids
            .iter()
            .map(|i| i.to_string())
            .collect();
        push(
            checks,
            "telegram chat",
            Status::Ok,
            format!("allowed_chat_ids=[{}]", ids.join(", ")),
            None,
        );
    }
    telegram_alerts_check(checks, cfg);
    let last_sent = (cfg.state_db.exists())
        .then(|| crate::db::Db::open(&cfg.state_db).ok())
        .flatten()
        .and_then(|db| db.meta_get("telegram_daily").ok().flatten());
    telegram_digest_check(checks, cfg, last_sent.as_deref());
}

/// Which task events reach Telegram. `[telegram] events` and `alerts` both
/// apply, so a name missing from `events` is dropped even when
/// `alerts = "failures"` would keep it. The line names what gets through.
fn telegram_alerts_check(checks: &mut Vec<Check>, cfg: &Config) {
    use crate::config::TelegramAlerts;
    use crate::notify::{alerts_allow, names_allow, Event};
    let tg = &cfg.telegram;
    let name = |e: Event| match (tg.alerts, e) {
        (TelegramAlerts::Failures, Event::CapReached) => "cap_reached (no resumes left)",
        _ => e.as_str(),
    };
    let delivered: Vec<&str> = Event::ALL
        .iter()
        .copied()
        .filter(|e| names_allow(&tg.events, *e) && alerts_allow(tg.alerts, *e, true))
        .map(name)
        .collect();
    // Failure events that `alerts = "failures"` keeps but `events` drops.
    let dropped: Vec<&str> = Event::ALL
        .iter()
        .copied()
        .filter(|e| {
            tg.alerts == TelegramAlerts::Failures
                && alerts_allow(tg.alerts, *e, true)
                && !names_allow(&tg.events, *e)
        })
        .map(|e| e.as_str())
        .collect();
    if delivered.is_empty() {
        push(
            checks,
            "telegram alerts",
            Status::Warn,
            format!(
                "no task alert can be sent: alerts = \"failures\" and events = [{}] have nothing in common",
                tg.events.join(", ")
            ),
            Some(
                "add failed, needs_attention and held to telegram.events, or empty the list".into(),
            ),
        );
        return;
    }
    let detail = match (tg.alerts, tg.events.is_empty()) {
        (TelegramAlerts::All, true) => {
            "all: every task event, success pings included (alerts = \"all\", events empty)".into()
        }
        (TelegramAlerts::All, false) => format!(
            "alerts = \"all\", events filter keeps: {}",
            delivered.join(", ")
        ),
        (TelegramAlerts::Failures, _) if dropped.is_empty() => {
            format!("failures only: {}", delivered.join(", "))
        }
        (TelegramAlerts::Failures, _) => format!(
            "failures only: {}; the events filter drops: {}",
            delivered.join(", "),
            dropped.join(", ")
        ),
    };
    push(checks, "telegram alerts", Status::Ok, detail, None);
}

/// The morning digest (`[telegram] daily_summary`). An entry that does not
/// parse sends nothing and logs nothing, so it is a warning here.
/// `last_sent` is the day stored when the last digest went out.
fn telegram_digest_check(checks: &mut Vec<Check>, cfg: &Config, last_sent: Option<&str>) {
    let spec = cfg.telegram.daily_summary.trim();
    if spec.is_empty() {
        push(
            checks,
            "telegram digest",
            Status::Ok,
            "off (daily_summary is empty)".into(),
            None,
        );
        return;
    }
    match crate::telegram::parse_daily_spec(spec, &cfg.display_timezone) {
        Some((h, m, tz)) => push(
            checks,
            "telegram digest",
            Status::Ok,
            format!(
                "daily at {h:02}:{m:02} {}; last sent {}",
                tz.label,
                last_sent.unwrap_or("never")
            ),
            None,
        ),
        None => push(
            checks,
            "telegram digest",
            Status::Warn,
            format!(
                "daily_summary = {spec:?} is not \"HH:MM\" or \"HH:MM <timezone>\"; no digest is sent"
            ),
            Some("atr config set telegram.daily_summary \"04:00 UTC\"".into()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_lists_what_needs_you_before_the_full_report() {
        let report = Report {
            checks: vec![
                Check {
                    name: "config".into(),
                    status: Status::Ok,
                    detail: "present".into(),
                    hint: None,
                },
                Check {
                    name: "service".into(),
                    status: Status::Fail,
                    detail: "not loaded".into(),
                    hint: Some("atr service install".into()),
                },
            ],
            problems: 1,
        };
        let text = report.format();
        let needs = text.find("Needs you:").unwrap();
        let full = text.find("ok    config").unwrap();
        assert!(needs < full, "{text}");
        assert!(text.contains("FAIL  service  not loaded"), "{text}");
        assert!(text.contains("1 problem\n"), "{text}");
    }

    #[test]
    fn format_keeps_a_warn_hint_on_the_report_not_the_summary() {
        let report = Report {
            checks: vec![Check {
                name: "desktop login".into(),
                status: Status::Warn,
                detail: "automatic login is off".into(),
                hint: Some("turn on automatic login".into()),
            }],
            problems: 0,
        };
        let text = report.format();
        let lines: Vec<&str> = text.lines().collect();
        let summary = lines
            .iter()
            .position(|l| l.starts_with("  warn") && l.contains("desktop login"))
            .unwrap();
        assert!(
            !lines[summary + 1].contains("fix:"),
            "summary row has no hint under it: {lines:?}"
        );
        let report_at = lines
            .iter()
            .position(|l| l.starts_with("warn") && l.contains("desktop login"))
            .unwrap();
        assert!(
            lines[report_at + 1]
                .trim_start()
                .starts_with("fix: turn on automatic login"),
            "{lines:?}"
        );
    }

    #[test]
    fn proof_repo_check_names_tables_that_cannot_work() {
        let base = "[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";
        let mut checks = Vec::new();
        super::proof_repo_check(
            &mut checks,
            &crate::config::parse_config_toml(base).unwrap(),
        );
        assert!(checks.is_empty());
        let good = crate::config::parse_config_toml(&format!(
            "{base}[proof]\napp_repos = [\"app-repo\"]\n[proof.repo.app-repo]\ncarry_over = true\nios_bundle_id = \"com.example.app\"\n"
        ))
        .unwrap();
        super::proof_repo_check(&mut checks, &good);
        assert_eq!(checks[0].status, super::Status::Ok);
        let bad = crate::config::parse_config_toml(&format!(
            "{base}[proof.repo.other]\ncarry_over = true\nconfig_only_globs = [\"a\"]\n"
        ))
        .unwrap();
        let mut checks = Vec::new();
        super::proof_repo_check(&mut checks, &bad);
        assert_eq!(checks[0].status, super::Status::Warn);
        let d = &checks[0].detail;
        assert!(d.contains("not in [proof] app_repos"), "{d}");
        assert!(d.contains("needs ios_bundle_id or android_package"), "{d}");
        assert!(d.contains("work only together"), "{d}");
    }

    #[test]
    fn proof_app_check_warns_only_when_proof_lanes_have_no_app_repo() {
        let base = "[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";
        let quiet = crate::config::parse_config_toml(base).unwrap();
        let mut checks = Vec::new();
        super::proof_app_check(&mut checks, &quiet);
        assert!(checks.is_empty());
        let lanes = crate::config::parse_config_toml(&format!(
            "{base}[hub]\nproof_labels = [\"atr:go\"]\n"
        ))
        .unwrap();
        super::proof_app_check(&mut checks, &lanes);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, super::Status::Warn);
        assert!(
            checks[0].detail.contains("app_repos"),
            "{}",
            checks[0].detail
        );
        let set = crate::config::parse_config_toml(&format!(
            "{base}[proof]\napp_repos = [\"app-repo\"]\nscope_file = \"/no/such/scope.toml\"\n"
        ))
        .unwrap();
        let mut checks = Vec::new();
        super::proof_app_check(&mut checks, &set);
        assert_eq!(checks[0].status, super::Status::Warn);
        assert!(
            checks[0].detail.contains("not found"),
            "{}",
            checks[0].detail
        );
    }

    use jiff::SignedDuration;

    /// #307: what `atr doctor` says about Android. Each case is a host under
    /// a temp home: nothing here reads the real home or the real PATH.
    #[test]
    fn android_line_names_the_adb_it_found_or_where_it_looked() {
        use crate::hostcaps::{android_probe_in, default_sdk_dir};
        use crate::service::{render_for, with_android_home, Kind, Pair};
        use std::ffi::OsStr;
        // A PATH like the one launchd gives the service: no adb in it.
        const BARE: &str = "/nonexistent/bin";
        for macos in [true, false] {
            let home = tempfile::tempdir().unwrap();
            let cfg_path = home.path().join(".config/atr/config.toml");
            let pair = Pair::at(home.path(), &cfg_path, &cfg_path).on_macos(macos);
            let cfg_of = |label: &str| {
                crate::config::parse_config_toml(&format!(
                    "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n[[repo]]\nname=\"app\"\npath=\"{}\"\ngithub=\"acme/app\"\nlabel=\"{label}\"\n",
                    home.path().display()
                ))
                .unwrap()
            };
            let plain = cfg_of("atr:mhost");
            let mobile = cfg_of("atr:mhost,atr:mhost:ios,atr:mhost:android");
            let probe = |path: &str, sdk: Option<&Path>| {
                android_probe_in(
                    OsStr::new(path),
                    [sdk.map(|p| p.as_os_str().to_os_string()), None],
                    home.path(),
                    macos,
                )
            };
            let lines = |cfg: &Config, here: &crate::hostcaps::AndroidProbe| {
                let mut checks = Vec::new();
                android_check(&mut checks, cfg, &pair, here);
                checks
            };
            let sdk = default_sdk_dir(home.path(), macos);
            let tools = sdk.join("platform-tools");

            // No SDK and no Android work: one ok line that says where it looked.
            let c = lines(&plain, &probe(BARE, None));
            assert_eq!(c.len(), 1, "{c:?}");
            assert_eq!((c[0].name.as_str(), c[0].status), ("android", Status::Ok));
            assert_eq!(
                c[0].detail,
                format!(
                    "no adb on PATH or in {} (the default SDK location; ANDROID_HOME and ANDROID_SDK_ROOT are not set)",
                    tools.display()
                )
            );
            // The host watches an Android lane label: now it is a problem.
            let c = lines(&mobile, &probe(BARE, None));
            assert_eq!(c.len(), 1, "{c:?}");
            assert_eq!(c[0].status, Status::Warn);
            assert!(
                c[0].detail.starts_with("no adb on PATH or in ")
                    && c[0].detail.contains("this host watches atr:mhost:android")
                    && c[0].detail.contains("android: false"),
                "{}",
                c[0].detail
            );
            assert!(
                c[0].hint
                    .as_deref()
                    .unwrap()
                    .contains(&sdk.display().to_string()),
                "{:?}",
                c[0].hint
            );

            // The SDK where Android Studio puts it, nothing set: found.
            std::fs::create_dir_all(&tools).unwrap();
            std::fs::write(tools.join("adb"), "").unwrap();
            let c = lines(&mobile, &probe(BARE, None));
            assert_eq!(c.len(), 1, "{c:?}");
            assert_eq!(c[0].status, Status::Ok);
            assert_eq!(
                c[0].detail,
                format!(
                    "adb at {} (the default SDK location; ANDROID_HOME and ANDROID_SDK_ROOT are not set)",
                    tools.join("adb").display()
                )
            );

            // A worker service installed now names that SDK and agrees with
            // the terminal: still one line.
            let file = pair.file(Kind::Worker);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let text = render_for(&pair, Kind::Worker, "worker", Path::new("/opt/atr"));
            std::fs::write(&file, &text).unwrap();
            assert_eq!(lines(&mobile, &probe(BARE, None)).len(), 1);

            // The SDK is somewhere else and only the terminal knows
            // (ANDROID_HOME in a shell profile): the terminal finds adb, the
            // service would not, and doctor says so.
            std::fs::remove_dir_all(&sdk).unwrap();
            std::fs::remove_file(&file).unwrap();
            let own = home.path().join("own-sdk");
            std::fs::create_dir_all(own.join("platform-tools")).unwrap();
            std::fs::write(own.join("platform-tools/adb"), "").unwrap();
            let bare_service = render_for(&pair, Kind::Worker, "worker", Path::new("/opt/atr"));
            assert_eq!(
                crate::service::parse_installed(&bare_service).sdk_vars,
                [None, None],
                "{bare_service}"
            );
            std::fs::write(&file, &bare_service).unwrap();
            let c = lines(&mobile, &probe(BARE, Some(&own)));
            assert_eq!(c.len(), 2, "{c:?}");
            assert_eq!(c[0].status, Status::Ok);
            assert!(c[0].detail.ends_with("(ANDROID_HOME)"), "{}", c[0].detail);
            assert_eq!(
                (c[1].name.as_str(), c[1].status),
                ("android (service)", Status::Warn)
            );
            assert!(
                c[1].detail.starts_with(&pair.name(Kind::Worker))
                    && c[1]
                        .detail
                        .contains(&own.join("platform-tools/adb").display().to_string())
                    && c[1].detail.contains("no adb on PATH or in ")
                    && c[1].detail.contains("android: false"),
                "{}",
                c[1].detail
            );
            let hint = c[1].hint.as_deref().unwrap();
            assert!(
                hint.contains("atr service upgrade") && hint.contains("atr service install"),
                "{hint}"
            );

            // ANDROID_HOME set in the service file by hand: the service
            // finds adb. Run from a session without the variable (SSH), the
            // terminal does not, and that is not a problem of this host.
            std::fs::write(&file, with_android_home(&bare_service, macos, &own)).unwrap();
            assert_eq!(lines(&mobile, &probe(BARE, Some(&own))).len(), 1);
            let c = lines(&mobile, &probe(BARE, None));
            assert_eq!(c.len(), 2, "{c:?}");
            assert_eq!(c[0].status, Status::Ok, "{}", c[0].detail);
            assert!(c[0].detail.starts_with("no adb on PATH or in "));
            assert_eq!(
                (c[1].name.as_str(), c[1].status),
                ("android (service)", Status::Ok)
            );
            assert_eq!(
                c[1].detail,
                format!(
                    "{}: adb at {} (ANDROID_HOME)",
                    pair.name(Kind::Worker),
                    own.join("platform-tools/adb").display()
                )
            );

            // The launcher reads shadow.env before it starts atr: a variable
            // set there counts for the service.
            std::fs::write(&file, &bare_service).unwrap();
            let shadow = home.path().join(".config/atr/shadow.env");
            std::fs::create_dir_all(shadow.parent().unwrap()).unwrap();
            std::fs::write(&shadow, format!("ANDROID_SDK_ROOT={}\n", own.display())).unwrap();
            let c = lines(&mobile, &probe(BARE, None));
            assert_eq!(c.len(), 2, "{c:?}");
            assert!(
                c[1].detail.ends_with("(ANDROID_SDK_ROOT)"),
                "{}",
                c[1].detail
            );
            // A PATH set there may refer to other variables: nothing is
            // said about the service then.
            std::fs::write(&shadow, "PATH=\"$HOME/tools:$PATH\"\n").unwrap();
            assert_eq!(lines(&mobile, &probe(BARE, Some(&own))).len(), 1);
            std::fs::remove_file(&shadow).unwrap();
            // The same for the launcher's host file serve-env.sh.
            let host_env = home.path().join(".config/atr/serve-env.sh");
            std::fs::write(&host_env, "PATH=\"$HOME/tools:$PATH\"\n").unwrap();
            assert_eq!(lines(&mobile, &probe(BARE, Some(&own))).len(), 1);
            std::fs::remove_file(&host_env).unwrap();
            assert_eq!(lines(&mobile, &probe(BARE, Some(&own))).len(), 2);

            // A hub runs no tasks: its service file is not looked at.
            std::fs::remove_file(&file).unwrap();
            let hub = pair.file(Kind::Hub);
            std::fs::write(
                &hub,
                render_for(&pair, Kind::Hub, "hub", Path::new("/opt/atr")),
            )
            .unwrap();
            assert_eq!(lines(&mobile, &probe(BARE, Some(&own))).len(), 1);
        }
    }

    #[test]
    fn services_line_names_each_installed_service_and_its_role() {
        use crate::service::{render_plist_role, Kind, Pair};
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/atr/config.toml");
        let pair = Pair::at(home.path(), &cfg, &cfg).on_macos(true);
        let write = |kind: Kind, role: &str| {
            let f = pair.file(kind);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            let text = render_plist_role(
                home.path(),
                Path::new("/opt/atr"),
                &pair.name(kind),
                pair.config(kind),
                kind,
                role,
            );
            std::fs::write(f, text).unwrap();
        };
        let line = |pair: &Pair| {
            let mut checks = Vec::new();
            services_check(&mut checks, pair);
            checks
        };
        assert!(line(&pair).is_empty(), "no service, no line");

        write(Kind::Worker, "both");
        let c = line(&pair);
        assert_eq!(c[0].status, Status::Ok);
        assert_eq!(c[0].detail, "dev.atr.serve (both)");
        assert!(c[0].hint.as_deref().unwrap().contains("--dry-run"));

        write(Kind::Worker, "worker");
        write(Kind::Hub, "hub");
        let c = line(&pair);
        assert_eq!(c[0].status, Status::Ok);
        assert_eq!(c[0].detail, "dev.atr.serve (worker) + dev.atr.hub (hub)");

        // A hub service beside a process that is still hub and worker.
        write(Kind::Worker, "both");
        let c = line(&pair);
        assert_eq!(c[0].status, Status::Warn);
        assert!(c[0].detail.contains("expected a worker and a hub"));
    }

    /// #447: one bot token on in both config.toml and hub.toml fails; the
    /// bot in one file is an ok line that says where; no hub.toml, no line.
    #[test]
    fn chat_bot_line_fails_a_token_on_in_both_files() {
        use crate::service::testing::pair_in;
        let home = tempfile::tempdir().unwrap();
        let tg = |on: bool| {
            format!("[telegram]\nenabled = {on}\nbot_token_env = \"ATR_TEST_DOCTOR_BOT_TG\"\n")
        };
        let pair = pair_in(home.path(), "127.0.0.1:7420", &tg(true));
        let line = |pair: &crate::service::Pair| {
            let mut checks = Vec::new();
            chat_bot_check(&mut checks, pair);
            checks
        };
        assert!(line(&pair).is_empty(), "one process, one file: no line");

        let hub = |on: bool| {
            let worker = std::fs::read_to_string(&pair.worker_cfg).unwrap();
            let text = worker
                .replace("127.0.0.1:7420", "127.0.0.1:7421")
                .replace("data/state.db", "data/hub/hub-state.db")
                .replace(&tg(true), &format!("{}\n[hub]\nenabled = true\n\n[[worker]]\nname = \"host-a\"\nstatus_url = \"http://127.0.0.1:7420/status\"\n", tg(on)));
            std::fs::write(&pair.hub_cfg, text).unwrap();
        };
        hub(true);
        let c = line(&pair);
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!(c[0].name, "chat bot");
        // The bot is on in hub.toml, which has no key for the workers.
        assert_eq!(c[1].name, "chat bot key");
        assert_eq!(c[1].status, Status::Warn);
        assert_eq!(c[0].status, Status::Fail);
        assert!(
            c[0].detail
                .contains("telegram on in both config.toml and hub.toml"),
            "{}",
            c[0].detail
        );
        assert!(c[0].hint.as_deref().unwrap().contains("move-bot"));

        hub(false);
        let c = line(&pair);
        assert_eq!(c[0].status, Status::Ok);
        assert_eq!(
            c[0].detail,
            "telegram in the worker service (config.toml), slack off"
        );
    }

    /// #288: a plist without `ExitTimeOut` or `ThrottleInterval` (an older
    /// atr wrote it) is a warning that says how to get the keys.
    #[test]
    fn launchd_keys_line_warns_when_an_installed_plist_lacks_them() {
        use crate::service::{render_plist_role, Kind, Pair};
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/atr/config.toml");
        let pair = Pair::at(home.path(), &cfg, &cfg).on_macos(true);
        let text = |kind: Kind, role: &str| {
            render_plist_role(
                home.path(),
                Path::new("/opt/atr"),
                &pair.name(kind),
                pair.config(kind),
                kind,
                role,
            )
        };
        let put = |kind: Kind, text: &str| {
            let f = pair.file(kind);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
        };
        // The plist as atr wrote it before #288: neither key.
        let without = |text: &str, key: &str| -> String {
            let at = text.find(&format!("<key>{key}</key>")).unwrap();
            let end = at + text[at..].find("</integer>").unwrap() + "</integer>".len();
            format!("{}{}", &text[..at], &text[end..])
        };
        let lines = |pair: &Pair| {
            let mut checks = Vec::new();
            launchd_keys_check(&mut checks, pair);
            checks
        };
        assert!(lines(&pair).is_empty(), "no service, no line");

        // What this atr writes: fine, with the values.
        put(Kind::Worker, &text(Kind::Worker, "worker"));
        let c = lines(&pair);
        assert_eq!(c.len(), 1);
        assert_eq!(
            (c[0].name.as_str(), c[0].status),
            ("launchd keys", Status::Ok)
        );
        assert_eq!(
            c[0].detail,
            "dev.atr.serve: ExitTimeOut 60s, ThrottleInterval 10s"
        );

        // An older plist: one warning that names both keys and the fix.
        let old = without(
            &without(&text(Kind::Worker, "worker"), "ExitTimeOut"),
            "ThrottleInterval",
        );
        put(Kind::Worker, &old);
        let c = lines(&pair);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].status, Status::Warn);
        assert!(
            c[0].detail
                .contains("dev.atr.serve.plist has no ExitTimeOut and no ThrottleInterval"),
            "{}",
            c[0].detail
        );
        assert!(c[0].detail.contains("atr writes 60s"), "{}", c[0].detail);
        assert!(c[0].detail.contains("5s on macOS 27"), "{}", c[0].detail);
        assert!(c[0].detail.contains("atr writes 10s"), "{}", c[0].detail);
        let hint = c[0].hint.as_deref().unwrap();
        assert!(hint.contains("atr service install"), "{hint}");
        assert!(hint.contains("dev.atr.serve.plist.bak"), "{hint}");

        // Only one key missing: only that one is named.
        put(
            Kind::Worker,
            &without(&text(Kind::Worker, "worker"), "ThrottleInterval"),
        );
        let c = lines(&pair);
        assert_eq!(c[0].status, Status::Warn);
        assert!(
            c[0].detail.contains("has no ThrottleInterval:"),
            "{}",
            c[0].detail
        );
        assert!(!c[0].detail.contains("ExitTimeOut"), "{}", c[0].detail);

        // The hub's plist has its own line. An operator's own value is
        // shown; one over what launchd applies says so and is no warning
        // (a plist with 90 or 120 gets 60 seconds, which is what atr writes).
        put(Kind::Worker, &text(Kind::Worker, "worker"));
        for (set, shown) in [
            (30, "ExitTimeOut 30s, ThrottleInterval 10s"),
            (60, "ExitTimeOut 60s, ThrottleInterval 10s"),
            (
                90,
                "ExitTimeOut 90s (launchd applies 60s at most), ThrottleInterval 10s",
            ),
            (
                120,
                "ExitTimeOut 120s (launchd applies 60s at most), ThrottleInterval 10s",
            ),
        ] {
            put(
                Kind::Hub,
                &text(Kind::Hub, "hub").replace(
                    "<integer>60</integer>",
                    &format!("<integer>{set}</integer>"),
                ),
            );
            let c = lines(&pair);
            assert_eq!(c.len(), 2);
            assert_eq!(
                (c[1].name.as_str(), c[1].status),
                ("launchd keys (hub)", Status::Ok),
                "{set}"
            );
            assert_eq!(c[1].detail, format!("dev.atr.hub: {shown}"));
        }
        put(Kind::Hub, &without(&text(Kind::Hub, "hub"), "ExitTimeOut"));
        let c = lines(&pair);
        assert_eq!(c[1].status, Status::Warn);
        assert!(c[1].detail.contains("dev.atr.hub.plist"), "{}", c[1].detail);
        assert_eq!(c[0].status, Status::Ok, "the worker's plist is fine");

        // A systemd unit has no such keys: no line.
        let linux = Pair::at(home.path(), &cfg, &cfg).on_macos(false);
        let f = linux.file(Kind::Worker);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(
            f,
            crate::service::render_unit(linux.config(Kind::Worker), Kind::Worker, "worker"),
        )
        .unwrap();
        assert!(lines(&linux).is_empty());
    }

    /// #283: one line per state db of the host. A db a newer atr wrote is a
    /// failure with the way out; the check itself never creates or migrates.
    #[test]
    fn state_db_line_fails_on_a_newer_schema_and_covers_the_hub_db() {
        use crate::db::schema::{migration_backup_path, schema_version_of, CURRENT_SCHEMA_VERSION};
        use crate::db::{Db, Newer};
        use crate::service::Pair;
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::write(d.join("p.md"), "p\n").unwrap();
        let body = |db: &str| {
            format!(
                "listen = \"127.0.0.1:0\"\nstate_db = \"{d}/{db}\"\nworktree_root = \"{d}/wt\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/p.md\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
                d = d.display()
            )
        };
        let (worker_cfg, hub_cfg) = (d.join("config.toml"), d.join("hub.toml"));
        std::fs::write(&worker_cfg, body("state.db")).unwrap();
        let cfg = crate::config::load_config(&worker_cfg).unwrap();
        let pair = Pair::at(d, &worker_cfg, &worker_cfg);
        let lines = |config: &Path, cfg: &Config| {
            let mut checks = Vec::new();
            state_db_schema_check(&mut checks, config, cfg, &pair);
            checks
        };

        // No db yet: no line, and the check does not make one.
        assert!(lines(&worker_cfg, &cfg).is_empty());
        assert!(!cfg.state_db.exists());

        drop(Db::open(&cfg.state_db).unwrap());
        let c = lines(&worker_cfg, &cfg);
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].name.as_str(), c[0].status), ("state db", Status::Ok));
        assert_eq!(
            c[0].detail,
            format!("{} schema {CURRENT_SCHEMA_VERSION}", cfg.state_db.display())
        );

        // The hub's db, left at an older schema by the atr before this one:
        // the next start migrates it; this check does not.
        std::fs::write(&hub_cfg, body("hub/hub-state.db")).unwrap();
        let hub = crate::config::load_config(&hub_cfg).unwrap();
        let older = CURRENT_SCHEMA_VERSION - 1;
        drop(Db::open_as_schema(&hub.state_db, older, Newer::Refuse).unwrap());
        let c = lines(&worker_cfg, &cfg);
        assert_eq!(c.len(), 2);
        assert_eq!(
            (c[1].name.as_str(), c[1].status),
            ("state db (hub)", Status::Ok)
        );
        assert!(
            c[1].detail
                .contains(&format!("schema {older}; the next start"))
                && c[1].detail.contains(
                    &migration_backup_path(&hub.state_db, older)
                        .display()
                        .to_string()
                ),
            "{}",
            c[1].detail
        );
        assert_eq!(schema_version_of(&hub.state_db).unwrap(), Some(older));

        // The worker's db written by a newer atr. Doctor run with the hub's
        // config names it as the worker's.
        let newer = CURRENT_SCHEMA_VERSION + 1;
        rusqlite::Connection::open(&cfg.state_db)
            .unwrap()
            .pragma_update(None, "user_version", newer)
            .unwrap();
        let c = lines(&hub_cfg, &hub);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].name, "state db");
        assert_eq!(
            (c[1].name.as_str(), c[1].status),
            ("state db (worker)", Status::Fail)
        );
        assert!(
            c[1].detail.contains(&format!(
                "{} is schema {newer}, atr {} needs schema {CURRENT_SCHEMA_VERSION}",
                cfg.state_db.display(),
                env!("ATR_VERSION")
            )),
            "{}",
            c[1].detail
        );
        let hint = c[1].hint.as_deref().unwrap();
        assert!(
            hint.contains("atr upgrade")
                && hint.contains("restore the backup")
                && hint.contains("--allow-newer-db"),
            "{hint}"
        );
        assert_eq!(schema_version_of(&cfg.state_db).unwrap(), Some(newer));
    }

    /// #263: one line per installed LaunchAgent's stderr file, a warning
    /// when it is larger than a running atr would leave it.
    #[test]
    fn boot_log_line_shows_the_size_and_warns_over_the_limit() {
        use crate::service::{render_plist_role, Kind, Pair};
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".config/atr/config.toml");
        let pair = Pair::at(home.path(), &cfg, &cfg).on_macos(true);
        let install = |kind: Kind, role: &str| {
            let f = pair.file(kind);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            let text = render_plist_role(
                home.path(),
                Path::new("/opt/atr"),
                &pair.name(kind),
                pair.config(kind),
                kind,
                role,
            );
            std::fs::write(f, text).unwrap();
        };
        let logs = home.path().join("Library/Logs");
        std::fs::create_dir_all(&logs).unwrap();
        let fill = |name: &str, bytes: u64| {
            let f = std::fs::File::create(logs.join(name)).unwrap();
            f.set_len(bytes).unwrap();
        };
        let lines = |pair: &Pair| {
            let mut checks = Vec::new();
            boot_log_check(&mut checks, pair);
            checks
        };
        // A file with no service installed is not this check's business.
        fill("atr.boot.err", 10 * 1024 * 1024);
        assert!(lines(&pair).is_empty());

        // Installed, file missing (the service never started): silent.
        install(Kind::Worker, "worker");
        std::fs::remove_file(logs.join("atr.boot.err")).unwrap();
        assert!(lines(&pair).is_empty());

        fill("atr.boot.err", 300 * 1024);
        let c = lines(&pair);
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].name.as_str(), c[0].status), ("boot log", Status::Ok));
        assert!(
            c[0].detail.contains("atr.boot.err 300 KiB"),
            "{}",
            c[0].detail
        );
        assert!(c[0].detail.contains("cut at 1 MiB"), "{}", c[0].detail);
        assert!(c[0].detail.contains("atr.boot.err.1"), "{}", c[0].detail);

        // At the warning size it is still fine; one byte more warns.
        fill("atr.boot.err", crate::bootlog::WARN_BYTES);
        assert_eq!(lines(&pair)[0].status, Status::Ok);
        fill("atr.boot.err", 4_838_238);
        let c = lines(&pair);
        assert_eq!(c[0].status, Status::Warn);
        assert!(c[0].detail.contains("is 4.6 MiB"), "{}", c[0].detail);
        assert!(
            c[0].hint
                .as_deref()
                .unwrap()
                .contains("atr service restart"),
            "{:?}",
            c[0].hint
        );

        // The hub service has its own file and its own line.
        install(Kind::Hub, "hub");
        fill("atr.hub.boot.err", 2048);
        let c = lines(&pair);
        assert_eq!(c.len(), 2);
        assert_eq!(
            (c[1].name.as_str(), c[1].status),
            ("boot log (hub)", Status::Ok)
        );
        assert!(
            c[1].detail.contains("atr.hub.boot.err 2 KiB"),
            "{}",
            c[1].detail
        );

        // A systemd unit has no such file: no line.
        let linux = Pair::at(home.path(), &cfg, &cfg).on_macos(false);
        let f = linux.file(Kind::Worker);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(
            f,
            crate::service::render_unit(linux.config(Kind::Worker), Kind::Worker, "worker"),
        )
        .unwrap();
        assert!(lines(&linux).is_empty());
    }

    /// A Mac for the `desktop login` tests (#289): a temp home with the
    /// LaunchAgents atr writes, and stand-ins for `/usr/bin/defaults`.
    ///
    /// The real `defaults` answers for the host the tests run on, where
    /// automatic login is whatever it is (off on the CI hosts and on the
    /// staging MacBook). So each answer comes from a script that is run in
    /// its place: it refuses any other arguments than the ones of
    /// `AUTO_LOGIN_CHECK`, and prints and exits as `defaults` does for that
    /// case. The check itself is the real one: spawn, read, decide.
    struct LoginMac {
        home: tempfile::TempDir,
        pair: crate::service::Pair,
    }

    impl LoginMac {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let cfg = home.path().join(".config/atr/config.toml");
            let pair = crate::service::Pair::at(home.path(), &cfg, &cfg).on_macos(true);
            LoginMac { home, pair }
        }

        /// The plist atr writes for `kind`.
        fn text(&self, kind: crate::service::Kind, role: &str) -> String {
            crate::service::render_plist_role(
                self.home.path(),
                Path::new("/opt/atr"),
                &self.pair.name(kind),
                self.pair.config(kind),
                kind,
                role,
            )
        }

        fn put(&self, kind: crate::service::Kind, text: &str) {
            let f = self.pair.file(kind);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
        }

        /// The worker service installed, as atr writes it.
        fn with_worker() -> Self {
            let mac = Self::new();
            mac.put(
                crate::service::Kind::Worker,
                &mac.text(crate::service::Kind::Worker, "worker"),
            );
            assert!(mac.pair.aqua_only(crate::service::Kind::Worker));
            mac
        }

        /// A stand-in for `defaults`: `answer` is what it does once it has
        /// seen the arguments of `AUTO_LOGIN_CHECK`.
        fn defaults(&self, name: &str, answer: &str) -> std::path::PathBuf {
            let body = format!(
                "#!/bin/sh\nif [ \"$*\" != \"read /Library/Preferences/com.apple.loginwindow autoLoginUser\" ]; then\n  echo \"unexpected arguments: $*\" >&2\n  exit 64\nfi\necho asked >> \"$0.asked\"\n{answer}\n"
            );
            std::path::PathBuf::from(write_exec_script(self.home.path(), name, &body))
        }

        /// The `desktop login` lines of doctor with `defaults` as the
        /// program, for the user `alice`.
        fn lines(&self, defaults: &Path) -> Vec<Check> {
            self.lines_for(defaults, Some("alice"))
        }

        fn lines_for(&self, defaults: &Path, user: Option<&str>) -> Vec<Check> {
            let mut checks = Vec::new();
            desktop_login_check(
                &mut checks,
                &self.pair,
                || crate::service::auto_login_with(defaults),
                user,
            );
            checks
        }
    }

    /// How often a stand-in of [`LoginMac::defaults`] was run.
    fn asked(defaults: &Path) -> usize {
        let mut f = defaults.as_os_str().to_os_string();
        f.push(".asked");
        std::fs::read_to_string(f)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    /// What `defaults read` prints for a key that is not set, on macOS 27
    /// (seen on the staging MacBook) and before it.
    const DEFAULTS_NO_KEY_27: &str = "echo \"Error: Could not find key 'autoLoginUser' in domain 'com.apple.loginwindow'.\" >&2\nexit 1";
    const DEFAULTS_NO_KEY_OLD: &str = "echo '2026-12-04 10:00:00.000 defaults[123:456] ' >&2\necho 'The domain/default pair of (/Library/Preferences/com.apple.loginwindow, autoLoginUser) does not exist' >&2\nexit 1";

    /// #289, answer 1: automatic login is on for this user. `ok`, no fix.
    #[test]
    fn desktop_login_is_ok_when_automatic_login_is_on_for_this_user() {
        use crate::service::Kind;
        let mac = LoginMac::with_worker();
        let on = mac.defaults("defaults-on", "echo alice");
        let c = mac.lines(&on);
        assert_eq!(asked(&on), 1);
        assert_eq!(c.len(), 1);
        assert_eq!(
            (c[0].name.as_str(), c[0].status),
            ("desktop login", Status::Ok)
        );
        assert_eq!(
            c[0].detail,
            "automatic login is on for alice: dev.atr.serve starts after a reboot by itself"
        );
        assert_eq!(c[0].hint, None);

        // Both services: one line that names both.
        mac.put(Kind::Hub, &mac.text(Kind::Hub, "hub"));
        let c = mac.lines(&on);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].status, Status::Ok);
        assert_eq!(
            c[0].detail,
            "automatic login is on for alice: dev.atr.serve and dev.atr.hub start after a reboot by themselves"
        );

        // This user's own name is not on record: an automatic login is not
        // called somebody else's.
        let c = mac.lines_for(&on, None);
        assert_eq!(c[0].status, Status::Ok);
    }

    /// #289, answer 2: automatic login is on, for another user. This user's
    /// services still wait for a desktop login: a warning that names both.
    #[test]
    fn desktop_login_warns_when_automatic_login_is_on_for_another_user() {
        use crate::service::AUTO_LOGIN_CHECK;
        let mac = LoginMac::with_worker();
        let other = mac.defaults("defaults-other", "echo bob");
        let c = mac.lines(&other);
        assert_eq!(asked(&other), 1);
        assert_eq!(c.len(), 1);
        assert_eq!(
            (c[0].name.as_str(), c[0].status),
            ("desktop login", Status::Warn)
        );
        assert_eq!(
            c[0].detail,
            "automatic login is on for bob, not for alice: dev.atr.serve loads only in the desktop (Aqua) session of alice, so after a reboot nothing of atr runs until alice logs in at the desktop"
        );
        let hint = c[0].hint.as_deref().unwrap();
        assert!(hint.contains("automatic login for alice"), "{hint}");
        assert!(hint.contains(AUTO_LOGIN_CHECK), "{hint}");
    }

    /// #289, answer 3: automatic login is off (`defaults` has no such key,
    /// in the words of macOS 27 and of the versions before it). A warning
    /// with the exact check to run.
    #[test]
    fn desktop_login_warns_when_automatic_login_is_off() {
        use crate::service::{Kind, AUTO_LOGIN_CHECK};
        let mac = LoginMac::with_worker();
        for (name, answer) in [
            ("defaults-off-27", DEFAULTS_NO_KEY_27),
            ("defaults-off-old", DEFAULTS_NO_KEY_OLD),
        ] {
            let off = mac.defaults(name, answer);
            let c = mac.lines(&off);
            assert_eq!(asked(&off), 1, "{name}");
            assert_eq!(c.len(), 1, "{name}");
            assert_eq!(
                (c[0].name.as_str(), c[0].status),
                ("desktop login", Status::Warn),
                "{name}"
            );
            assert_eq!(
                c[0].detail,
                "dev.atr.serve loads only in the desktop (Aqua) session and automatic login is off: after a reboot nothing of atr runs until alice logs in at the desktop (an SSH login does not count)",
                "{name}"
            );
            let hint = c[0].hint.as_deref().unwrap();
            assert!(hint.contains(AUTO_LOGIN_CHECK), "{hint}");
            assert!(
                hint.contains(
                    "defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser"
                ),
                "{hint}"
            );
            assert!(hint.contains("automatic login for alice"), "{hint}");
            assert!(hint.contains("docs/INSTALL.md, Headless Mac"), "{hint}");
        }

        // Both services: one line that names both.
        mac.put(Kind::Hub, &mac.text(Kind::Hub, "hub"));
        let off = mac.defaults("defaults-off-both", DEFAULTS_NO_KEY_27);
        let c = mac.lines(&off);
        assert_eq!(c.len(), 1);
        assert!(
            c[0].detail
                .starts_with("dev.atr.serve and dev.atr.hub load only in the desktop"),
            "{}",
            c[0].detail
        );
    }

    /// #289, answer 4: the answer cannot be read (`defaults` fails with
    /// something else, prints nothing, or is not there). A warning that says
    /// so, with the check to run by hand; it is not taken as on or as off.
    #[test]
    fn desktop_login_warns_when_automatic_login_cannot_be_read() {
        use crate::service::AUTO_LOGIN_CHECK;
        let mac = LoginMac::with_worker();
        let denied = mac.defaults(
            "defaults-denied",
            "echo 'defaults: permission denied' >&2\nexit 1",
        );
        let c = mac.lines(&denied);
        assert_eq!(asked(&denied), 1);
        assert_eq!(c.len(), 1);
        assert_eq!(
            (c[0].name.as_str(), c[0].status),
            ("desktop login", Status::Warn)
        );
        assert_eq!(
            c[0].detail,
            "dev.atr.serve loads only in the desktop (Aqua) session, and whether automatic login is on could not be read (defaults: permission denied): without it nothing of atr runs after a reboot until alice logs in at the desktop"
        );
        assert!(c[0].hint.as_deref().unwrap().contains(AUTO_LOGIN_CHECK));

        // Exit 0 with no name is no automatic login: the same warning as
        // for a key that is not set, never "on".
        let empty = mac.defaults("defaults-empty", "exit 0");
        let c = mac.lines(&empty);
        assert_eq!(c[0].status, Status::Warn);
        assert!(
            c[0].detail.contains("automatic login is off"),
            "{}",
            c[0].detail
        );

        // No such program.
        let c = mac.lines(&mac.home.path().join("no-such-defaults"));
        assert_eq!(c[0].status, Status::Warn);
        assert!(
            c[0].detail
                .contains("could not be read (cannot run `defaults`"),
            "{}",
            c[0].detail
        );

        // A stand-in that is asked for anything else says so: the tests
        // above saw the arguments of AUTO_LOGIN_CHECK and no others.
        let out = std::process::Command::new(&denied)
            .args(["write", "x", "y"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(64));
        assert_eq!(
            AUTO_LOGIN_CHECK,
            "defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser"
        );
    }

    /// #289: no `desktop login` line, and `defaults` is not even run,
    /// without a service, for a plist that is not limited to the Aqua
    /// session, and for a systemd unit.
    #[test]
    fn desktop_login_is_silent_and_asks_nothing_without_an_aqua_only_plist() {
        use crate::service::{Kind, Pair};
        // No service installed.
        let mac = LoginMac::new();
        let on = mac.defaults("defaults-on", "echo alice");
        assert!(mac.lines(&on).is_empty());

        // A plist without the limit loads without a desktop login.
        let any_session = mac.text(Kind::Worker, "worker").replace(
            "<key>LimitLoadToSessionType</key>\n    <array>\n        <string>Aqua</string>\n    </array>\n",
            "",
        );
        assert!(!any_session.contains("Aqua"), "{any_session}");
        mac.put(Kind::Worker, &any_session);
        assert!(!mac.pair.aqua_only(Kind::Worker));
        assert!(mac.lines(&on).is_empty());
        // So does one that also loads in the Background session.
        let both_types = mac.text(Kind::Worker, "worker").replace(
            "<string>Aqua</string>",
            "<string>Aqua</string>\n        <string>Background</string>",
        );
        mac.put(Kind::Worker, &both_types);
        assert!(mac.lines(&on).is_empty());

        // systemd has no desktop session to wait for.
        let cfg = mac.home.path().join(".config/atr/config.toml");
        let linux = Pair::at(mac.home.path(), &cfg, &cfg).on_macos(false);
        let f = linux.file(Kind::Worker);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(
            f,
            crate::service::render_unit(linux.config(Kind::Worker), Kind::Worker, "worker"),
        )
        .unwrap();
        let mut checks = Vec::new();
        desktop_login_check(
            &mut checks,
            &linux,
            || crate::service::auto_login_with(&on),
            Some("alice"),
        );
        assert!(checks.is_empty());
        assert_eq!(asked(&on), 0, "`defaults` was run for nothing");
    }

    #[test]
    fn format_one_line_per_check_and_problem_count() {
        let report = Report {
            checks: vec![
                Check {
                    name: "config".into(),
                    status: Status::Ok,
                    detail: "/tmp/c.toml".into(),
                    hint: None,
                },
                Check {
                    name: "repo_path".into(),
                    status: Status::Fail,
                    detail: "empty".into(),
                    hint: Some("set repo_path in config.toml (atr init)".into()),
                },
                Check {
                    name: "listen".into(),
                    status: Status::Warn,
                    detail: "free".into(),
                    hint: Some("atr serve".into()),
                },
            ],
            problems: 2,
        };
        let text = report.format();
        assert!(text.contains("ok    config"), "{text}");
        assert!(text.contains("FAIL  repo_path"), "{text}");
        assert!(text.contains("warn  listen"), "{text}");
        assert!(text.contains("fix: set repo_path"), "{text}");
        assert!(text.contains("2 problems"), "{text}");
        assert!(!report.ok());
        assert!(
            report.provider_auth_fail_callout().is_none(),
            "repo_path FAIL is not a provider/auth callout"
        );
    }

    #[test]
    fn provider_auth_fail_callout_lists_cli_and_hint() {
        let report = Report {
            checks: vec![
                Check {
                    name: "cli claude".into(),
                    status: Status::Fail,
                    detail: "/bin/claude missing".into(),
                    hint: Some("install the CLI".into()),
                },
                Check {
                    name: "listen".into(),
                    status: Status::Fail,
                    detail: "in use".into(),
                    hint: None,
                },
            ],
            problems: 2,
        };
        let text = report.provider_auth_fail_callout().unwrap();
        assert!(text.contains("cli claude"), "{text}");
        assert!(text.contains("install the CLI"), "{text}");
        assert!(!text.contains("listen"), "{text}");
    }

    fn mini_cfg(telegram: &str) -> (tempfile::TempDir, crate::config::Config, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(dir.path().join("system-prompt.md"), "p\n").unwrap();
        let text = format!(
            r#"
listen = "127.0.0.1:0"
repo_path = "{repo}"
system_prompt_file = "{prompt}"
[mcp]
token_env = "ATR_MCP_DOCTOR_TEST_UNSET"
token_file = "{token}"
{telegram}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            repo = repo.display(),
            prompt = dir.path().join("system-prompt.md").display(),
            token = dir.path().join("missing.mcp.token").display(),
        );
        std::fs::write(&path, &text).unwrap();
        let mut cfg = crate::config::parse_config_toml(&text).unwrap();
        // Not the real name: `atr serve` exports it to its verify children and
        // a developer's shell may have it.
        cfg.shadow.gh_token_env = "ATR_SHADOW_GH_TOKEN_DOCTOR_TEST_UNSET".into();
        (dir, cfg, path)
    }

    #[test]
    fn swarm_awareness_doctor_line() {
        let (_dir, cfg, _path) = mini_cfg("");
        let mut checks = Vec::new();
        swarm_awareness_check(&mut checks, &cfg);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "swarm awareness");
        assert_eq!(checks[0].status, Status::Ok);
        assert_eq!(checks[0].detail, "disabled");

        let (_dir, cfg, _path) = mini_cfg("[swarm_awareness]\nenabled = true\n");
        let mut checks = Vec::new();
        swarm_awareness_check(&mut checks, &cfg);
        assert_eq!(checks[0].status, Status::Ok, "{:?}", checks[0]);
        assert!(
            checks[0].detail.contains("supported"),
            "{}",
            checks[0].detail
        );
        assert!(checks[0].detail.contains("claude"), "{}", checks[0].detail);

        let (_dir, cfg, _path) = mini_cfg(
            "[swarm_awareness]\nenabled = true\n[[provider]]\nname = \"codex\"\nkind = \"codex\"\ncli = \"/bin/true\"\n",
        );
        let mut checks = Vec::new();
        swarm_awareness_check(&mut checks, &cfg);
        assert!(
            checks[0].detail.contains("unsupported"),
            "{}",
            checks[0].detail
        );
    }

    #[test]
    fn lessons_doctor_line() {
        let (_dir, cfg, _path) = mini_cfg("");
        let mut checks = Vec::new();
        lessons_check(&mut checks, &cfg);
        assert!(checks.is_empty(), "off by default");
        let (_dir, cfg, _path) = mini_cfg("[lessons]\nenabled = true\n");
        let mut checks = Vec::new();
        lessons_check(&mut checks, &cfg);
        assert_eq!(checks[0].status, Status::Ok, "{:?}", checks[0]);
        assert!(checks[0].detail.contains("claude"));
        let (_dir, cfg, _path) = mini_cfg("[lessons]\nenabled = true\nprovider = \"nope\"\n");
        let mut checks = Vec::new();
        lessons_check(&mut checks, &cfg);
        assert_eq!(checks[0].status, Status::Warn);
    }

    #[test]
    fn unknown_config_keys_warn_in_doctor() {
        let (_dir, cfg, _path) =
            mini_cfg("[future_table]\nenabled = true\n[telegram]\nenabeld = false\n");
        let mut checks = Vec::new();
        unknown_keys_check(&mut checks, &cfg);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "config keys");
        assert_eq!(checks[0].status, Status::Warn);
        assert!(
            checks[0].detail.contains("`future_table`"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0]
                .detail
                .contains("`telegram.enabeld` (did you mean `enabled`?)"),
            "{}",
            checks[0].detail
        );

        let (_dir, cfg, _path) = mini_cfg("");
        let mut checks = Vec::new();
        unknown_keys_check(&mut checks, &cfg);
        assert!(checks.is_empty());
    }

    #[test]
    fn agy_keyring_item_present_is_ok_and_absent_keeps_the_warning() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let mut p = crate::config::Provider::test_stub("agy");
        p.kind = "agy".into();
        let mut checks = Vec::new();
        agy_auth_check_with(&mut checks, &p, &cfg_path, &|| Some(true));
        let last = checks.last().unwrap();
        // An ambient AGY_ADC_AUTH / API-key mode answers first; only assert
        // the keyring branch when none applies.
        if last.detail.contains("keyring item present") {
            assert_eq!(last.status, Status::Ok);
            assert!(last.detail.contains("secret not read"), "{}", last.detail);
        }
        let mut checks = Vec::new();
        agy_auth_check_with(&mut checks, &p, &cfg_path, &|| None);
        let unread = checks.pop().unwrap();
        assert_eq!(unread.status, Status::Warn);
        assert!(unread.detail.starts_with("unknown: "), "{unread:?}");
        agy_auth_check_with(&mut checks, &p, &cfg_path, &|| Some(false));
        let last = checks.last().unwrap();
        assert!(
            !last.detail.contains("keyring item present"),
            "{}",
            last.detail
        );
    }

    fn hub_cfg(extra: &str) -> Config {
        crate::config::parse_config_toml(&format!(
            r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "/tmp/app-repo"
github = "acme/app-repo"
label = "atr:mhost"
[hub]
enabled = true
{extra}
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "https://m1.example/status"
[[worker]]
name = "rhost"
status_url = "https://rs.example/status"
daytime_only = true
window = "00:00-00:01"
"#
        ))
        .unwrap()
    }

    #[test]
    fn hub_status_check_fails_a_token_that_cannot_write_statuses() {
        use crate::hub::statuses::StatusWrite;
        let cfg = hub_cfg("");
        let mut checks = Vec::new();
        hub_status_check(&mut checks, &cfg, &|_| panic!("review off: no probe"));
        assert!(checks.is_empty());
        let mut cfg = cfg;
        cfg.hub.review_labels = vec!["atr:review".into()];
        let mut checks = Vec::new();
        hub_status_check(&mut checks, &cfg, &|_| {
            StatusWrite::No("Resource not accessible by personal access token (HTTP 403)".into())
        });
        assert!(!checks.is_empty());
        assert!(
            checks.iter().all(|c| matches!(c.status, Status::Fail)),
            "{checks:?}"
        );
        assert!(checks[0].name.starts_with("hub commit statuses "));
        let mut checks = Vec::new();
        hub_status_check(&mut checks, &cfg, &|_| StatusWrite::Yes);
        assert!(checks.iter().all(|c| matches!(c.status, Status::Ok)));
    }

    #[test]
    fn hub_check_reports_workers_and_warns_for_a_daytime_worker_that_is_off() {
        let cfg = hub_cfg("");
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|w| {
            if w.name == "m1" {
                Ok(serde_json::json!({"github_auth": {"level": "ok"},
                    "capabilities": {"ios": true, "android": true}}))
            } else {
                anyhow::bail!("timed out")
            }
        });
        let get = |n: &str| checks.iter().find(|c| c.name == n).unwrap();
        assert_eq!(get("hub").status, Status::Ok);
        assert_eq!(get("hub worker mhost").status, Status::Ok);
        assert_eq!(get("hub worker m1").status, Status::Ok);
        // The window is a minute at midnight, so this worker is "off" now
        // (unless the suite runs in that minute).
        let rs = get("hub worker rhost");
        assert!(matches!(rs.status, Status::Warn | Status::Fail), "{rs:?}");
        // Tincan is off in this config: the end-wake warns.
        assert_eq!(get("hub end-wake").status, Status::Warn);
    }

    #[test]
    fn host_slots_names_the_caps_and_warns_only_on_a_hub_with_none() {
        let line = |cfg: &Config| {
            let mut checks = Vec::new();
            host_slots_check(&mut checks, cfg, 14, Some(49152));
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].name, "host slots");
            checks.remove(0)
        };
        // Standalone host, defaults: informational, not a problem.
        let (_dir, plain, _path) = mini_cfg("");
        let c = line(&plain);
        assert_eq!(c.status, Status::Ok);
        assert_eq!(
            c.detail,
            "no caps set (14 cores, 48 GiB); only the load/memory gate limits how many tasks run at once"
        );
        // A hub-only config (every worker remote) runs no tasks here: the
        // same informational line. Its workers get `hub slots <name>`.
        let mut hub_only = hub_cfg("");
        hub_only.workers.retain(|w| !w.local);
        assert_eq!(line(&hub_only).status, Status::Ok);
        // A hub that also runs tasks here (a local worker) with no caps: a
        // warning with the keys to set.
        let hub = hub_cfg("");
        let c = line(&hub);
        assert_eq!(c.status, Status::Warn);
        assert!(c.detail.starts_with("no caps set (14 cores, 48 GiB)"));
        let hint = c.hint.as_deref().unwrap_or("");
        for key in [
            "host.max_coding",
            "host.max_testing",
            "host.max_total",
            "host.max_research",
            "host.max_heavy",
        ] {
            assert!(hint.contains(key), "{hint}");
        }
        // #508: adaptive on names its ceiling and thresholds; on but with
        // nothing to raise is a warning.
        let mut adaptive = hub_cfg("");
        adaptive.host.max_total = 3;
        adaptive.host.adaptive = true;
        adaptive.host.max_total_adaptive = 6;
        let c = line(&adaptive);
        assert_eq!(c.status, Status::Ok);
        assert!(
            c.detail.ends_with(
                "; adaptive total up to 6 while load < 0.50/core and >= 30% memory available and memory pressure not warn/critical"
            ),
            "{}",
            c.detail
        );
        adaptive.host.adaptive_max_load = 0.0;
        let c = line(&adaptive);
        assert!(!c.detail.contains("load <"), "{}", c.detail);
        adaptive.host.max_total_adaptive = 3;
        let c = line(&adaptive);
        assert_eq!(c.status, Status::Warn);
        assert!(
            c.detail.contains("adaptive is on but does nothing"),
            "{}",
            c.detail
        );
        // Caps set: ok on both, and the line names each cap.
        let mut capped = hub_cfg("");
        capped.host.max_testing = 1;
        capped.host.max_coding = 3;
        capped.host.max_total = 3;
        capped.host.max_research = 3;
        let c = line(&capped);
        assert_eq!(c.status, Status::Ok);
        assert_eq!(
            c.detail,
            "testing 1, coding 3, research 3, total 3, heavy off"
        );
    }

    /// #663: a worker with `preferred_capabilities` names them on its line.
    #[test]
    fn hub_check_names_a_workers_preferred_capabilities() {
        let mut cfg = hub_cfg("");
        cfg.workers[1].preferred_capabilities = vec!["ios".into()];
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|_| {
            Ok(serde_json::json!({"github_auth": {"level": "ok"},
                "capabilities": {"ios": true, "android": true}}))
        });
        let line = |n: &str| checks.iter().find(|c| c.name == n).unwrap();
        assert_eq!(line("hub worker m1").status, Status::Ok);
        assert_eq!(
            line("hub worker m1").detail,
            "reachable; github auth ok; prefers ios"
        );
        assert_eq!(
            line("hub worker rhost").detail,
            "reachable; github auth ok",
            "no preference, no suffix"
        );

        // The local worker, a failing worker and an unreachable one name it too.
        cfg.workers[0].preferred_capabilities = vec!["android".into()];
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|_| anyhow::bail!("timed out"));
        let line = |n: &str| checks.iter().find(|c| c.name == n).unwrap();
        assert_eq!(
            line("hub worker mhost").detail,
            "local (this process); prefers android"
        );
        assert_eq!(line("hub worker m1").status, Status::Fail);
        assert!(
            line("hub worker m1").detail.ends_with("; prefers ios"),
            "{}",
            line("hub worker m1").detail
        );
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|_| {
            Ok(serde_json::json!({"github_auth": {"level": "fail"}}))
        });
        let m1 = checks.iter().find(|c| c.name == "hub worker m1").unwrap();
        assert_eq!(m1.status, Status::Fail);
        assert!(m1.detail.ends_with("; prefers ios"), "{}", m1.detail);
    }

    #[test]
    fn hub_check_adds_a_slots_line_per_remote_worker() {
        let cfg = hub_cfg("");
        let slots = |max: u64| {
            serde_json::json!({
                "testing": {"inflight": 0, "max": max.min(1)},
                "coding": {"inflight": 1, "max": max},
                "research": {"inflight": 0, "max": max},
                "total": {"inflight": 1, "max": max},
            })
        };
        let run = |host: serde_json::Value| {
            let mut checks = Vec::new();
            hub_check(&mut checks, &cfg, &|w| {
                if w.name == "m1" {
                    Ok(serde_json::json!({"github_auth": {"level": "ok"},
                        "capabilities": {"ios": true, "android": true},
                        "host": host.clone()}))
                } else {
                    anyhow::bail!("timed out")
                }
            });
            checks
        };
        // No caps on the worker: a warning that names its size.
        let checks = run(serde_json::json!({
            "slots": slots(0),
            "heavy": {"atr": 1, "external": 0, "max": 0},
            "compute": {"cores": 8, "total_memory_mb": 32768},
        }));
        let m1 = checks.iter().find(|c| c.name == "hub slots m1").unwrap();
        assert_eq!(m1.status, Status::Warn);
        assert_eq!(
            m1.detail,
            "no caps set on that host (8 cores, 32 GiB); the hub places work there by load and memory only"
        );
        assert!(m1
            .hint
            .as_deref()
            .unwrap_or("")
            .starts_with("on that host: atr config set host.max_coding"));
        // The worker line itself is unchanged.
        assert_eq!(
            checks
                .iter()
                .find(|c| c.name == "hub worker m1")
                .unwrap()
                .status,
            Status::Ok
        );
        // The hub's own (local) worker and an unreachable worker get no slots line.
        assert!(checks.iter().all(|c| c.name != "hub slots mhost"));
        assert!(checks.iter().all(|c| c.name != "hub slots rhost"));

        // Caps set on the worker: ok, with the caps.
        let checks = run(serde_json::json!({
            "slots": slots(3),
            "heavy": {"atr": 1, "external": 0, "max": 3},
        }));
        let m1 = checks.iter().find(|c| c.name == "hub slots m1").unwrap();
        assert_eq!(m1.status, Status::Ok);
        assert_eq!(
            m1.detail,
            "testing 1, coding 3, research 3, total 3, heavy 3"
        );

        // An old worker with no `host.slots`: unknown is a warning too.
        let checks = run(serde_json::json!({"waiting": false}));
        let m1 = checks.iter().find(|c| c.name == "hub slots m1").unwrap();
        assert_eq!(m1.status, Status::Warn);
        assert!(m1.detail.contains("no host.slots"), "{}", m1.detail);
    }

    #[test]
    fn hub_check_warns_when_no_notify_agent_is_set() {
        let warn = |cfg: &Config| {
            let mut checks = Vec::new();
            hub_check(&mut checks, cfg, &|_| anyhow::bail!("refused"));
            checks
                .iter()
                .find(|c| c.name == "hub notify agent")
                .map(|c| c.status)
        };
        assert_eq!(warn(&hub_cfg("")), Some(Status::Warn));
        assert_eq!(warn(&hub_cfg("notify_agent = \"ops\"")), None);
    }

    #[test]
    fn hub_check_fails_an_always_on_worker_that_is_down_or_unauthenticated() {
        let cfg = hub_cfg("");
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|w| {
            if w.name == "m1" {
                Ok(serde_json::json!({"github_auth": {"level": "fail"}}))
            } else {
                anyhow::bail!("refused")
            }
        });
        let m1 = checks.iter().find(|c| c.name == "hub worker m1").unwrap();
        assert_eq!(m1.status, Status::Fail);
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|_| anyhow::bail!("refused"));
        assert_eq!(
            checks
                .iter()
                .find(|c| c.name == "hub worker m1")
                .unwrap()
                .status,
            Status::Fail
        );
    }

    #[test]
    fn hub_check_warns_about_a_worker_older_than_the_delivery_check() {
        let line = |worker: serde_json::Value, hub: &str| {
            let mut checks = Vec::new();
            hub_worker_version_check(&mut checks, "m1", &worker, hub);
            checks
        };
        let old = line(
            serde_json::json!({"version": "0.1.76 (abc1234)"}),
            "0.1.78 (def5678)",
        );
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].name, "hub version m1");
        assert_eq!(old[0].status, Status::Warn);
        assert!(old[0].detail.contains("0.1.76"), "{}", old[0].detail);
        assert!(old[0].detail.contains(MIN_DELIVERY_CHECK_VERSION));
        assert!(old[0]
            .hint
            .as_deref()
            .unwrap_or("")
            .contains("upgrade workers with the hub"));
        // The hub's release (another build of it), no version, a version
        // that does not parse: quiet.
        for (worker, hub) in [
            (
                serde_json::json!({"version": "0.1.78 (abc1234)"}),
                "0.1.78 (def5678)",
            ),
            (serde_json::json!({"waiting": false}), "0.1.78"),
            (serde_json::json!({"version": "garbage"}), "0.1.78"),
        ] {
            assert!(
                line(worker.clone(), hub).is_empty(),
                "{worker} on hub {hub}"
            );
        }
        // #418: any other release is a mismatch, older or newer; a worker
        // past the delivery check gets the plain mismatch wording, and so
        // does one behind a dev-build hub (Cargo.toml version).
        for (worker, hub, word) in [
            ("0.1.77 (abc1234)", "0.1.78", "behind the hub"),
            ("0.2.0", "0.1.78", "ahead of the hub"),
            ("0.1.70", "0.1.1 (abc1234)", "ahead of the hub"),
        ] {
            let got = line(serde_json::json!({ "version": worker }), hub);
            assert_eq!(got.len(), 1, "{worker} on hub {hub}");
            assert_eq!(got[0].name, "hub version m1");
            assert_eq!(got[0].status, Status::Warn);
            assert!(got[0].detail.contains(word), "{}", got[0].detail);
            assert!(!got[0].detail.contains("gh pr create"), "{}", got[0].detail);
        }
    }

    #[test]
    fn coding_output_warns_about_a_coding_task_stored_as_reply() {
        let (dir, cfg, _path) = mini_cfg("");
        let db = crate::db::Db::open(&dir.path().join("state.db")).unwrap();
        let task = |key: &str, labels: &str, output: &str, status: &str, source: &str| {
            db.upsert_task_spec(
                key,
                "/r",
                Some(381),
                Some("git"),
                Some(output),
                None,
                Some(source),
            )
            .unwrap();
            db.set_task_labels(key, labels).unwrap();
            db.set_status(key, status).unwrap();
        };
        let run = |db: &crate::db::Db| {
            let mut checks = Vec::new();
            coding_output_check_with_db(&mut checks, &cfg, db);
            checks
        };
        // Nothing to say: no line.
        task("ok-1", "atr:code", "pr", "waiting", "github");
        task("ok-2", "for:atr", "reply", "waiting", "github");
        task("ok-3", "atr:code", "reply", "done", "github");
        task("ok-4", "atr:code", "reply", "waiting", "cli");
        task(
            "ok-5-ios",
            "atr:code,atr:m1:ios",
            "reply",
            "waiting",
            "github",
        );
        assert!(run(&db).is_empty());
        // The #381 state: an atr:code issue whose task replies.
        task("stage-381", "atr:code", "reply", "waiting", "github");
        task(
            "stage-382",
            "atr:code",
            "reply",
            "needs_attention",
            "github",
        );
        let checks = run(&db);
        assert_eq!(checks.len(), 1);
        let c = &checks[0];
        assert_eq!(c.name, "coding output");
        assert_eq!(c.status, Status::Warn);
        assert!(
            c.detail.contains("stage-381 (labels give pr)"),
            "{}",
            c.detail
        );
        assert!(
            c.detail.contains("stage-382 (labels give pr)"),
            "{}",
            c.detail
        );
        assert!(!c.detail.contains("ok-"), "{}", c.detail);
        assert!(
            c.hint
                .as_deref()
                .unwrap_or("")
                .starts_with("atr repair output stage-381"),
            "{:?}",
            c.hint
        );
        // `coding_output = "reply"` (the pre-release rehearsal): reply is right.
        let mut rehearsal = cfg.clone();
        rehearsal.github.coding_output = "reply".into();
        let mut checks = Vec::new();
        coding_output_check_with_db(&mut checks, &rehearsal, &db);
        assert!(checks.is_empty(), "{checks:?}");
    }

    #[test]
    fn hub_check_warns_when_the_repo_label_holds_an_intake_label_and_is_quiet_when_off() {
        let mut cfg = hub_cfg("");
        cfg.repos[0].label = "atr:mhost,atr:go".into();
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|_| anyhow::bail!("x"));
        assert!(checks
            .iter()
            .any(|c| c.name == "hub repo app-repo" && c.status == Status::Warn));
        cfg.hub.enabled = false;
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|_| panic!("hub off: no fetch"));
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Ok);
    }

    #[test]
    fn hub_check_warns_on_an_allowed_workers_list_that_cannot_work() {
        let mut cfg = hub_cfg("");
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|_| anyhow::bail!("x"));
        assert!(checks.iter().all(|c| c.name != "hub allowed_workers"));
        cfg.hub
            .allowed_workers
            .insert("nope/missing".into(), vec!["ghost".into()]);
        let mut checks = Vec::new();
        hub_check(&mut checks, &cfg, &|_| anyhow::bail!("x"));
        let c = checks
            .iter()
            .find(|c| c.name == "hub allowed_workers")
            .expect("a warn line");
        assert_eq!(c.status, Status::Warn);
        assert!(c.detail.contains("nope/missing"), "{}", c.detail);
    }

    #[test]
    fn invalid_timezone_warns_in_doctor() {
        let (_dir, cfg, _path) = mini_cfg("[ui]\ntimezone = \"Nope/Zone\"\n");
        let mut checks = Vec::new();
        timezone_check(&mut checks, &cfg);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "timezone");
        assert_eq!(checks[0].status, Status::Warn);
        assert!(
            checks[0].detail.contains("Nope/Zone"),
            "{}",
            checks[0].detail
        );
    }

    #[test]
    fn valid_timezone_is_ok_in_doctor() {
        let (_dir, cfg, _path) = mini_cfg("[ui]\ntimezone = \"Asia/Dubai\"\n");
        let mut checks = Vec::new();
        timezone_check(&mut checks, &cfg);
        assert_eq!(checks[0].status, Status::Ok);
        assert_eq!(checks[0].detail, "Asia/Dubai");
    }

    #[tokio::test]
    async fn telegram_disabled_is_ok() {
        let (_dir, cfg, path) = mini_cfg(
            r#"
[telegram]
enabled = false
allowed_chat_ids = []
"#,
        );
        let report = run(&cfg, &path, false).await;
        let tg = report.checks.iter().find(|c| c.name == "telegram").unwrap();
        assert_eq!(tg.status, Status::Ok);
        assert_eq!(tg.detail, "disabled");
        assert!(report.checks.iter().all(|c| c.name != "telegram token"));
        let tc = report.checks.iter().find(|c| c.name == "tincan").unwrap();
        assert_eq!(tc.status, Status::Ok);
        assert_eq!(tc.detail, "disabled");
    }

    #[tokio::test]
    async fn tincan_disabled_is_ok() {
        let (_dir, cfg, path) = mini_cfg("");
        let report = run(&cfg, &path, false).await;
        let tc = report.checks.iter().find(|c| c.name == "tincan").unwrap();
        assert_eq!(tc.status, Status::Ok);
        assert_eq!(tc.detail, "disabled");
    }

    #[tokio::test]
    async fn tincan_enabled_missing_bin_fails() {
        let (_dir, cfg, path) = mini_cfg(
            r#"
[notify.tincan]
enabled = true
bin = "/no/such/tincan-bin"
default_agent = "app-team"
"#,
        );
        let report = run(&cfg, &path, false).await;
        let tc = report.checks.iter().find(|c| c.name == "tincan").unwrap();
        assert_eq!(tc.status, Status::Fail);
        assert!(tc.detail.contains("not found"), "{}", tc.detail);
    }

    #[tokio::test]
    async fn tincan_enabled_pings_fake_bin() {
        let src = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-tincan.sh");
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("tincan");
        crate::test_exec::copy_exec(&src, &bin);
        let (_dir, cfg, path) = mini_cfg(&format!(
            r#"
[notify.tincan]
enabled = true
bin = "{}"
default_agent = "app-team"
"#,
            bin.display()
        ));
        let report = run(&cfg, &path, false).await;
        let tc = report.checks.iter().find(|c| c.name == "tincan").unwrap();
        assert_eq!(tc.status, Status::Ok, "{}", tc.detail);
        let ping = report
            .checks
            .iter()
            .find(|c| c.name == "tincan ping app-team")
            .unwrap();
        assert_eq!(ping.status, Status::Ok, "{}", ping.detail);
    }

    fn copy_fake_tincan() -> (tempfile::TempDir, std::path::PathBuf) {
        let src = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/fake-tincan.sh");
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("tincan");
        crate::test_exec::copy_exec(&src, &bin);
        (tmp, bin)
    }

    #[tokio::test]
    async fn tincan_enabled_no_agent_fails() {
        let (_bin_dir, bin) = copy_fake_tincan();
        let (_dir, cfg, path) = mini_cfg(&format!(
            r#"
[notify.tincan]
enabled = true
bin = "{}"
"#,
            bin.display()
        ));
        let report = run(&cfg, &path, false).await;
        let tc = report
            .checks
            .iter()
            .find(|c| c.name == "tincan agent")
            .unwrap();
        assert_eq!(tc.status, Status::Fail, "{}", tc.detail);
        assert!(tc.detail.contains("no default_agent"), "{}", tc.detail);
    }

    #[tokio::test]
    async fn tincan_enabled_ping_failure_is_warn() {
        let (_bin_dir, bin) = copy_fake_tincan();
        std::fs::write(format!("{}.fail", bin.display()), "").unwrap();
        let (_dir, cfg, path) = mini_cfg(&format!(
            r#"
[notify.tincan]
enabled = true
bin = "{}"
default_agent = "app-team"
"#,
            bin.display()
        ));
        let report = run(&cfg, &path, false).await;
        let ping = report
            .checks
            .iter()
            .find(|c| c.name == "tincan ping app-team")
            .unwrap();
        assert_eq!(ping.status, Status::Warn, "{}", ping.detail);
        assert!(ping.detail.starts_with("failed:"), "{}", ping.detail);
        assert!(
            ping.hint
                .as_deref()
                .unwrap_or("")
                .contains("Agent Tincan login"),
            "{:?}",
            ping.hint
        );
    }

    #[test]
    fn doctor_tincan_ping_budget_is_at_least_20s() {
        use std::time::Duration;
        assert_eq!(
            doctor_tincan_ping_timeout(Duration::from_secs(10)),
            Duration::from_secs(20)
        );
        assert_eq!(
            doctor_tincan_ping_timeout(Duration::from_millis(100)),
            Duration::from_secs(20)
        );
        assert_eq!(
            doctor_tincan_ping_timeout(Duration::from_secs(30)),
            Duration::from_secs(30)
        );
    }

    fn write_exec_script(dir: &std::path::Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        crate::test_exec::write_exec(&p, body);
        p.display().to_string()
    }

    #[test]
    fn tincan_ping_queued_slow_is_ok_and_refused_or_unknown_warns() {
        let tmp = tempfile::tempdir().unwrap();
        // A script that exits by itself gets the real doctor budget. It costs
        // nothing when the script answers at once, and a slow first exec
        // cannot turn its answer into a timeout (#230).
        let exits_itself = std::time::Duration::from_secs(20);

        // 1. Accepted/queued timeout matching real `tincan 0.31.0` stderr.
        let queued_slow = write_exec_script(
            tmp.path(),
            "queued-slow",
            r#"#!/bin/sh
echo 'tincan: ping app-team (request 900722e81e91cdc4b714): Get "http://100.64.0.20:8080/v1/requests/900722e81e91cdc4b714?wait=20": context deadline exceeded' >&2
exit 1
"#,
        );
        let mut checks = Vec::new();
        push_tincan_ping(&mut checks, &queued_slow, "app-team", exits_itself, &[]);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].status, Status::Ok, "{:?}", checks[0]);
        assert!(checks[0].detail.starts_with("slow"), "{}", checks[0].detail);
        assert!(
            checks[0].detail.contains("900722e81e91cdc4b714"),
            "{}",
            checks[0].detail
        );
        assert!(checks[0].hint.is_none(), "{:?}", checks[0].hint);
        let report = Report {
            problems: checks.iter().filter(|c| c.status != Status::Ok).count(),
            checks,
        };
        assert_eq!(report.problems(), 0);

        // 2. Accepted/queued message printed before outer kill timeout.
        //
        // The kill is on a wall clock from spawn, and on a loaded host the
        // first exec of a freshly written script can take longer than a
        // short budget. So the script leaves a marker once its line is
        // written, and only a run that got that far is judged. A run killed
        // before the marker is repeated with twice the budget (#230).
        let printed = tmp.path().join("slow-killed.printed");
        let slow_killed = write_exec_script(
            tmp.path(),
            "slow-killed",
            &format!(
                "#!/bin/sh\necho 'request queued' >&2\n: > '{}'\nsleep 30\nexit 0\n",
                printed.display()
            ),
        );
        let started = std::time::Instant::now();
        let mut budget = std::time::Duration::from_millis(200);
        let checks = loop {
            let _ = std::fs::remove_file(&printed);
            let mut checks = Vec::new();
            push_tincan_ping(&mut checks, &slow_killed, "app-team", budget, &[]);
            if printed.exists() {
                break checks;
            }
            assert!(
                started.elapsed() < std::time::Duration::from_secs(120),
                "the script never printed before the kill (last budget {budget:?}): {:?}",
                checks[0]
            );
            budget *= 2;
        };
        assert_eq!(checks[0].status, Status::Ok, "{:?}", checks[0]);
        assert!(checks[0].detail.starts_with("slow"), "{}", checks[0].detail);
        assert!(checks[0].hint.is_none(), "{:?}", checks[0].hint);

        // 3. Unknown peer still warns.
        let unknown = write_exec_script(
            tmp.path(),
            "unknown-peer",
            "#!/bin/sh\necho 'tincan: relay: no such agent: app-team (HTTP 404)' >&2\nexit 1\n",
        );
        let mut checks = Vec::new();
        push_tincan_ping(&mut checks, &unknown, "app-team", exits_itself, &[]);
        assert_eq!(checks[0].status, Status::Warn);
        assert!(
            checks[0].detail.starts_with("failed:"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0].detail.contains("no such agent"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0]
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("Agent Tincan login"),
            "{:?}",
            checks[0].hint
        );

        // 4. Connection refused still warns.
        let refused = write_exec_script(
            tmp.path(),
            "refused-tincan",
            r#"#!/bin/sh
echo 'tincan: Post "http://100.64.0.20:8080/v1/send": dial tcp 100.64.0.20:8080: connect: connection refused' >&2
exit 1
"#,
        );
        let mut checks = Vec::new();
        push_tincan_ping(&mut checks, &refused, "app-team", exits_itself, &[]);
        assert_eq!(checks[0].status, Status::Warn);
        assert!(
            checks[0].detail.starts_with("failed:"),
            "{}",
            checks[0].detail
        );

        // 5. Relay `/v1/send` timeout (never queued) still warns.
        let send_timeout = write_exec_script(
            tmp.path(),
            "send-timeout",
            r#"#!/bin/sh
echo 'tincan: Post "http://100.64.0.20:8080/v1/send": context deadline exceeded' >&2
exit 1
"#,
        );
        let mut checks = Vec::new();
        push_tincan_ping(&mut checks, &send_timeout, "app-team", exits_itself, &[]);
        assert_eq!(checks[0].status, Status::Warn);
        assert!(
            checks[0].detail.starts_with("failed:"),
            "{}",
            checks[0].detail
        );

        // 6. Silent hang still warns.
        let silent_hang =
            write_exec_script(tmp.path(), "silent-hang", "#!/bin/sh\nsleep 30\nexit 0\n");
        let mut checks = Vec::new();
        push_tincan_ping(
            &mut checks,
            &silent_hang,
            "app-team",
            std::time::Duration::from_millis(200),
            &[],
        );
        assert_eq!(checks[0].status, Status::Warn);
        assert!(
            checks[0].detail.starts_with("failed:"),
            "{}",
            checks[0].detail
        );

        // 7. Plain non-zero exit still warns.
        let bad = write_exec_script(tmp.path(), "bad-tincan", "#!/bin/sh\nexit 2\n");
        let mut checks = Vec::new();
        push_tincan_ping(&mut checks, &bad, "app-team", exits_itself, &[]);
        assert_eq!(checks[0].status, Status::Warn);
        assert!(
            checks[0].detail.starts_with("failed:"),
            "{}",
            checks[0].detail
        );
        assert!(
            checks[0]
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("Agent Tincan login"),
            "{:?}",
            checks[0].hint
        );

        // 8. Legacy `tincan` without `--wait` falls back to `tincan ping <agent>`.
        let legacy = write_exec_script(
            tmp.path(),
            "legacy-tincan",
            r#"#!/bin/sh
for arg in "$@"; do
    if [ "$arg" = "--wait" ]; then
        echo "Error: unknown flag: --wait" >&2
        exit 1
    fi
done
exit 0
"#,
        );
        let mut checks = Vec::new();
        push_tincan_ping(&mut checks, &legacy, "app-team", exits_itself, &[]);
        assert_eq!(checks[0].status, Status::Ok, "{:?}", checks[0]);
        assert_eq!(checks[0].detail, "reachable");
    }

    #[tokio::test]
    async fn telegram_enabled_requires_token_and_chat() {
        let (_dir, cfg, path) = mini_cfg(
            r#"
[telegram]
enabled = true
bot_token_env = "ATR_DOCTOR_TG_MISSING"
allowed_chat_ids = []
"#,
        );
        let report = run(&cfg, &path, false).await;
        let tok = report
            .checks
            .iter()
            .find(|c| c.name == "telegram token")
            .unwrap();
        let chat = report
            .checks
            .iter()
            .find(|c| c.name == "telegram chat")
            .unwrap();
        assert_eq!(tok.status, Status::Fail);
        assert_eq!(chat.status, Status::Fail);
        assert!(tok.hint.as_deref().unwrap_or("").contains("telegram setup"));
    }

    fn tg_lines(telegram: &str, last_sent: Option<&str>) -> (Check, Check) {
        let (_dir, cfg, _path) = mini_cfg(telegram);
        let mut checks = Vec::new();
        telegram_alerts_check(&mut checks, &cfg);
        telegram_digest_check(&mut checks, &cfg, last_sent);
        assert_eq!(checks.len(), 2, "{checks:?}");
        assert_eq!(checks[0].name, "telegram alerts");
        assert_eq!(checks[1].name, "telegram digest");
        (checks[0].clone(), checks[1].clone())
    }

    #[test]
    fn telegram_default_is_all_events_and_no_digest() {
        let (alerts, digest) = tg_lines("[telegram]\nenabled = true\n", None);
        assert_eq!(alerts.status, Status::Ok);
        assert!(alerts.detail.starts_with("all: every task event"));
        assert!(alerts.detail.contains("success pings included"));
        assert_eq!(digest.status, Status::Ok);
        assert_eq!(digest.detail, "off (daily_summary is empty)");
    }

    #[test]
    fn telegram_failures_mode_and_digest_time_are_named() {
        let (alerts, digest) = tg_lines(
            "[telegram]\nenabled = true\nalerts = \"failures\"\ndaily_summary = \"04:00 UTC\"\n",
            Some("2026-12-03"),
        );
        assert_eq!(alerts.status, Status::Ok);
        assert_eq!(
            alerts.detail,
            "failures only: failed, needs_attention, held, cap_reached (no resumes left), waiting_for_input, upgrade_failed, human_prompt, login_health"
        );
        assert_eq!(digest.status, Status::Ok);
        assert_eq!(digest.detail, "daily at 04:00 UTC; last sent 2026-12-03");
    }

    /// A live host's filter: `events` has no `held`, so failure mode loses it.
    #[test]
    fn telegram_failures_mode_names_what_the_events_filter_drops() {
        let (alerts, digest) = tg_lines(
            r#"[telegram]
enabled = true
alerts = "failures"
events = ["failed", "needs_attention", "stalled"]
daily_summary = "04:00 UTC"
"#,
            None,
        );
        assert_eq!(alerts.status, Status::Ok);
        assert_eq!(
            alerts.detail,
            "failures only: failed, needs_attention, cap_reached (no resumes left); the events filter drops: held, waiting_for_input, upgrade_failed, human_prompt, login_health"
        );
        assert_eq!(digest.detail, "daily at 04:00 UTC; last sent never");
    }

    #[test]
    fn telegram_events_filter_without_failures_mode_lists_what_it_keeps() {
        let (alerts, _) = tg_lines(
            "[telegram]\nenabled = true\nevents = [\"failed\", \"needs_attention\", \"stalled\"]\n",
            None,
        );
        assert_eq!(alerts.status, Status::Ok);
        assert_eq!(
            alerts.detail,
            "alerts = \"all\", events filter keeps: failed, needs_attention, stalled, cap_reached"
        );
    }

    #[test]
    fn telegram_filters_with_nothing_in_common_warn() {
        let (alerts, _) = tg_lines(
            "[telegram]\nenabled = true\nalerts = \"failures\"\nevents = [\"finished\"]\n",
            None,
        );
        assert_eq!(alerts.status, Status::Warn);
        assert!(alerts.detail.contains("no task alert can be sent"));
        assert!(alerts.hint.as_deref().unwrap_or("").contains("held"));
    }

    #[test]
    fn telegram_digest_that_does_not_parse_warns() {
        for bad in ["4am", "25:00", "04:00 Nope/Zone", "04:00 UTC extra"] {
            let (_, digest) = tg_lines(
                &format!("[telegram]\nenabled = true\ndaily_summary = \"{bad}\"\n"),
                None,
            );
            assert_eq!(digest.status, Status::Warn, "{bad}");
            assert!(digest.detail.contains("no digest is sent"), "{bad}");
            assert!(digest
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("telegram.daily_summary"));
        }
    }

    fn gc_line(gc: &str, last: Option<&str>) -> Check {
        let (_dir, mut cfg, _path) = mini_cfg(&format!("[gc]\n{gc}\n"));
        cfg.display_timezone = crate::tz::DisplayTz::parse("UTC").unwrap();
        let mut checks = Vec::new();
        gc_schedule_check(&mut checks, &cfg, last);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].name, "gc");
        checks.remove(0)
    }

    /// #282: the `gc` line says when automatic gc runs, or that it does not.
    #[test]
    fn gc_line_shows_the_daily_time_off_and_a_value_that_does_not_parse() {
        let on = gc_line("", Some("2026-12-03"));
        assert_eq!(on.status, Status::Ok);
        assert_eq!(on.detail, "daily at 03:00 UTC; last ran 2026-12-03");
        assert_eq!(
            gc_line("daily = \"04:30\"\nmin_free_gb = 15", None).detail,
            "daily at 04:30 UTC; last ran never; also at once when free space is below 15 GB"
        );
        for off in ["daily = \"\"", "daily = \"off\""] {
            let line = gc_line(off, None);
            assert_eq!(line.status, Status::Ok, "{off}");
            assert!(
                line.detail.starts_with("off ([gc] daily is empty)"),
                "{off}"
            );
        }
        let bad = gc_line("daily = \"3am\"", None);
        assert_eq!(bad.status, Status::Warn);
        assert!(
            bad.detail.contains("no automatic gc runs"),
            "{}",
            bad.detail
        );
        assert!(bad.hint.unwrap().contains("gc.daily"));
    }

    /// #282: the `worktrees` line warns above `warn_size_gb` and when free
    /// space is below `min_free_gb`, and names the leftovers.
    #[test]
    fn worktrees_line_warns_on_size_and_low_disk_and_counts_leftovers() {
        const GB: u64 = 1024 * 1024 * 1024;
        let line = |gc: &str, total_gb: u64, free_mb: Option<u64>| {
            let (_dir, mut cfg, _path) = mini_cfg(&format!("[gc]\n{gc}\n"));
            cfg.worktree_root = std::path::PathBuf::from("/data/atr-work");
            let usage = crate::gc::Usage {
                at: "2026-12-04T03:00:00.000Z".into(),
                total_bytes: total_gb * GB,
                pool_slots: 5,
                pool_bytes: (total_gb - 2) * GB,
                task_trees: 7,
                task_bytes: 2 * GB,
                leftover_trees: 4,
                leftover_refs: 9,
                partial: false,
            };
            let mut checks = Vec::new();
            worktrees_check(&mut checks, &cfg, &usage, free_mb);
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].name, "worktrees");
            checks.remove(0)
        };
        let ok = line("", 12, Some(80 * 1024));
        assert_eq!(ok.status, Status::Ok);
        assert_eq!(
            ok.detail,
            "12.0 GB in /data/atr-work: 5 pool slots 10.0 GB, 7 task worktrees 2.0 GB; leftovers: 4 worktrees of finished tasks, 9 saved refs; 80.0 GB free"
        );
        assert!(ok.hint.is_none());

        // The default limit is 20 GB.
        let big = line("", 37, Some(80 * 1024));
        assert_eq!(big.status, Status::Warn);
        assert!(
            big.detail.ends_with("(over [gc] warn_size_gb=20)"),
            "{}",
            big.detail
        );
        let hint = big.hint.unwrap();
        assert!(
            hint.contains("atr gc --dry-run") && hint.contains("atr slots"),
            "{hint}"
        );
        assert_eq!(line("warn_size_gb = 0", 37, None).status, Status::Ok);
        assert_eq!(line("warn_size_gb = 50", 37, None).status, Status::Ok);

        let low = line("min_free_gb = 10", 12, Some(4 * 1024));
        assert_eq!(low.status, Status::Warn);
        assert!(
            low.detail
                .ends_with("(free space below [gc] min_free_gb=10)"),
            "{}",
            low.detail
        );
        assert_eq!(line("min_free_gb = 10", 12, None).status, Status::Ok);
    }

    /// #282: the full doctor run has both lines once a state db exists.
    #[tokio::test]
    async fn doctor_has_gc_and_worktrees_lines() {
        let (dir, mut cfg, path) = mini_cfg("");
        cfg.state_db = dir.path().join("state.db");
        cfg.worktree_root = dir.path().join("work");
        let db = crate::db::Db::open(&cfg.state_db).unwrap();
        db.meta_set("gc_daily", "2026-12-03").unwrap();
        drop(db);
        let report = run(&cfg, &path, false).await;
        let find = |n: &str| report.checks.iter().find(|c| c.name == n).cloned();
        let gc = find("gc").expect("gc line");
        assert_eq!(gc.status, Status::Ok);
        assert!(gc.detail.starts_with("daily at 03:00"), "{}", gc.detail);
        assert!(gc.detail.contains("last ran 2026-12-03"), "{}", gc.detail);
        let trees = find("worktrees").expect("worktrees line");
        assert_eq!(trees.status, Status::Ok);
        assert!(
            trees.detail.contains("0 pool slots") && trees.detail.contains("0 task worktrees"),
            "{}",
            trees.detail
        );
    }

    #[test]
    fn telegram_digest_without_a_zone_uses_the_display_timezone() {
        let (_, digest) = tg_lines(
            "[ui]\ntimezone = \"Asia/Dubai\"\n[telegram]\nenabled = true\ndaily_summary = \"08:00\"\n",
            None,
        );
        assert_eq!(digest.status, Status::Ok);
        assert_eq!(digest.detail, "daily at 08:00 Asia/Dubai; last sent never");
    }

    #[tokio::test]
    async fn telegram_enabled_doctor_has_alerts_and_digest_lines() {
        let (dir, mut cfg, path) = mini_cfg(
            "[telegram]\nenabled = true\nbot_token_env = \"ATR_DOCTOR_TG_MISSING\"\nallowed_chat_ids = [42]\nalerts = \"failures\"\ndaily_summary = \"04:00 UTC\"\n",
        );
        // Own state DB: the last-sent day is read from it.
        cfg.state_db = dir.path().join("state.db");
        let db = crate::db::Db::open(&cfg.state_db).unwrap();
        db.meta_set("telegram_daily", "2026-12-03").unwrap();
        drop(db);
        let report = run(&cfg, &path, false).await;
        let find = |n: &str| report.checks.iter().find(|c| c.name == n).cloned();
        assert!(find("telegram alerts")
            .unwrap()
            .detail
            .starts_with("failures only"));
        assert_eq!(
            find("telegram digest").unwrap().detail,
            "daily at 04:00 UTC; last sent 2026-12-03"
        );
        // Off: neither line.
        let (_dir, cfg, path) = mini_cfg("[telegram]\nenabled = false\n");
        let report = run(&cfg, &path, false).await;
        assert!(report
            .checks
            .iter()
            .all(|c| c.name != "telegram alerts" && c.name != "telegram digest"));
    }

    #[tokio::test]
    async fn telegram_enabled_ok_from_shadow_env() {
        let (dir, cfg, path) = mini_cfg(
            r#"
[telegram]
enabled = true
bot_token_env = "ATR_DOCTOR_TG_FILE"
allowed_chat_ids = [42]
"#,
        );
        let shadow = dir.path().join("shadow.env");
        std::fs::write(&shadow, "ATR_DOCTOR_TG_FILE=from-file\n").unwrap();
        let report = run(&cfg, &path, false).await;
        let tok = report
            .checks
            .iter()
            .find(|c| c.name == "telegram token")
            .unwrap();
        let chat = report
            .checks
            .iter()
            .find(|c| c.name == "telegram chat")
            .unwrap();
        assert_eq!(tok.status, Status::Ok, "{:?}", tok);
        assert!(tok.detail.contains("shadow.env"), "{}", tok.detail);
        assert_eq!(chat.status, Status::Ok);
        assert!(chat.detail.contains("42"), "{}", chat.detail);
    }

    #[tokio::test]
    async fn opencode_preset_key_from_shadow_env() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(dir.path().join("system-prompt.md"), "p\n").unwrap();
        crate::opencode_cfg::set_test_path(Some(dir.path().join("opencode.json")));
        let text = format!(
            r#"
listen = "127.0.0.1:0"
repo_path = "{repo}"
system_prompt_file = "{prompt}"
[[provider]]
name = "kimi"
kind = "opencode"
preset = "kimi"
cli = "/bin/true"
"#,
            repo = repo.display(),
            prompt = dir.path().join("system-prompt.md").display(),
        );
        std::fs::write(&path, &text).unwrap();
        let cfg = crate::config::parse_config_toml(&text).unwrap();
        let report = run(&cfg, &path, false).await;
        let key = report
            .checks
            .iter()
            .find(|c| c.name == "key kimi")
            .unwrap_or_else(|| panic!("missing key kimi\n{}", report.format()));
        assert_eq!(key.status, Status::Warn, "{:?}", key);
        std::fs::write(dir.path().join("shadow.env"), "MOONSHOT_API_KEY=sk-test\n").unwrap();
        let report = run(&cfg, &path, false).await;
        let key = report
            .checks
            .iter()
            .find(|c| c.name == "key kimi")
            .unwrap_or_else(|| panic!("missing key kimi\n{}", report.format()));
        assert_eq!(key.status, Status::Ok, "{:?}", key);
        assert!(key.detail.contains("shadow.env"), "{}", key.detail);
        assert!(
            !report.checks.iter().any(|c| c.name == "auth kimi"),
            "skip opencode auth login when key is present: {}",
            report.format()
        );
        crate::opencode_cfg::set_test_path(None);
    }

    #[tokio::test]
    async fn gemini_key_is_set_or_unset_never_the_value() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        let path = dir.path().join("config.toml");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(dir.path().join("system-prompt.md"), "p\n").unwrap();
        let text = format!(
            r#"
listen = "127.0.0.1:0"
repo_path = "{repo}"
system_prompt_file = "{prompt}"
[[provider]]
name = "gemini"
kind = "gemini"
cli = "/bin/true"
"#,
            repo = repo.display(),
            prompt = dir.path().join("system-prompt.md").display(),
        );
        std::fs::write(&path, &text).unwrap();
        let cfg = crate::config::parse_config_toml(&text).unwrap();
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                crate::detect::set_test_env(None);
                crate::detect::set_test_gemini_key(None);
            }
        }
        let _clear = Clear;
        crate::detect::set_test_env(Some(crate::detect::DetectEnv {
            path: "/nonexistent".into(),
            home: home.clone(),
            search_system: false,
        }));
        crate::detect::set_test_gemini_key(Some(false));
        let report = run(&cfg, &path, false).await;
        let key = report
            .checks
            .iter()
            .find(|c| c.name == "key gemini")
            .unwrap_or_else(|| panic!("missing key gemini\n{}", report.format()));
        assert_eq!(key.status, Status::Warn, "{:?}", key);
        assert_eq!(key.detail, "GEMINI_API_KEY unset");
        assert!(
            !report.format().contains("sk-secret"),
            "{}",
            report.format()
        );
        std::fs::write(
            dir.path().join("shadow.env"),
            "GEMINI_API_KEY=sk-secret-value\n",
        )
        .unwrap();
        let report = run(&cfg, &path, false).await;
        let key = report
            .checks
            .iter()
            .find(|c| c.name == "key gemini")
            .unwrap();
        assert_eq!(key.status, Status::Ok, "{:?}", key);
        assert_eq!(key.detail, "GEMINI_API_KEY in shadow.env");
        let text = report.format();
        assert!(!text.contains("sk-secret-value"), "{text}");
        assert!(!text.contains("sk-secret"), "{text}");
        std::fs::write(dir.path().join("shadow.env"), "").unwrap();
        std::fs::write(home.join(".gemini/oauth_creds.json"), "{\"ok\":true}\n").unwrap();
        let report = run(&cfg, &path, false).await;
        let auth = report
            .checks
            .iter()
            .find(|c| c.name == "auth gemini")
            .unwrap();
        assert_eq!(auth.status, Status::Ok, "{:?}", auth);
        assert_eq!(auth.detail, "oauth creds present");
        assert!(
            !report.format().contains("sk-secret"),
            "{}",
            report.format()
        );
    }

    /// #692: no answer about the scopes is a warn, whichever login is used;
    /// an answer without scopes stays ok.
    #[test]
    fn token_scopes_without_an_answer_are_unknown() {
        use crate::github_auth::{Presence, Snapshot};
        for (token, scopes_unknown, want) in [
            (Presence::Env, true, Status::Warn),
            (Presence::Unset, true, Status::Warn),
            (Presence::Env, false, Status::Ok),
            (Presence::Unset, false, Status::Ok),
        ] {
            let snap = Snapshot {
                gh: Login::Ok,
                gh_detail: String::new(),
                gh_hint: None,
                token_key: "GH_TOKEN".into(),
                token,
                scopes: None,
                scopes_kind: None,
                missing_perms: Vec::new(),
                scopes_unknown,
                ssh: Login::Ok,
                ssh_detail: String::new(),
                shadow: Presence::Unset,
                shadow_key: String::new(),
                shadow_env_mode: None,
            };
            let mut checks = Vec::new();
            super::push_token_check(&mut checks, &snap);
            assert_eq!(checks[0].status, want, "{checks:?}");
            assert_eq!(checks[0].detail.starts_with("unknown: "), scopes_unknown);
        }
    }

    #[tokio::test]
    async fn github_off_skips_auth_token_and_ssh() {
        let (_dir, cfg, path) = mini_cfg("");
        let report = run(&cfg, &path, false).await;
        for name in ["gh auth", "gh token", "ssh github"] {
            let c = report
                .checks
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("missing {name}\n{}", report.format()));
            assert_eq!(c.status, Status::Ok, "{:?}", c);
            assert!(c.detail.contains("skipped"), "{} {}", name, c.detail);
        }
        let sh = report
            .checks
            .iter()
            .find(|c| c.name == "shadow token")
            .unwrap();
        assert_eq!(sh.status, Status::Ok);
        assert!(sh.detail.contains("unset (shadow off)"), "{}", sh.detail);
    }

    #[tokio::test]
    async fn github_off_shadow_on_skips_gh_auth() {
        let (_dir, mut cfg, path) = mini_cfg("");
        cfg.shadow.enabled = true;
        let report = run(&cfg, &path, false).await;
        for name in ["gh auth", "gh token", "ssh github"] {
            let c = report
                .checks
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("missing {name}\n{}", report.format()));
            assert_eq!(c.status, Status::Ok, "{:?}", c);
            assert!(
                c.detail.contains("skipped") && c.detail.contains("github off"),
                "{} {}",
                name,
                c.detail
            );
        }
        let sh = report
            .checks
            .iter()
            .find(|c| c.name == "shadow token")
            .unwrap();
        assert_eq!(sh.status, Status::Fail, "{:?}", sh);
    }

    #[tokio::test]
    async fn doctor_never_prints_github_token_value() {
        let (dir, mut cfg, path) = mini_cfg("");
        cfg.github.enabled = true;
        cfg.github.repo = "owner/repo".into();
        let secret = "ghp_DOCTORLEAKTEST_abcdefghijklmnopqrstuv";
        std::fs::write(
            dir.path().join("shadow.env"),
            format!("GH_TOKEN={secret}\n"),
        )
        .unwrap();
        let report = run(&cfg, &path, false).await;
        let blob = report.format();
        let json = report.to_json();
        assert!(
            !blob.contains(secret) && !json.contains(secret),
            "token leaked:\n{blob}\n{json}"
        );
        assert!(!crate::github_auth::looks_like_secret(&blob), "{blob}");
        let tok = report
            .checks
            .iter()
            .find(|c| c.name == "gh token")
            .unwrap_or_else(|| panic!("{}", report.format()));
        assert!(
            tok.detail.contains("GH_TOKEN in shadow.env") || tok.detail.contains("GH_TOKEN set"),
            "{}",
            tok.detail
        );
        assert!(report.checks.iter().any(|c| c.name == "ssh github"));
        assert!(report.checks.iter().any(|c| c.name == "gh auth"));
    }

    #[tokio::test]
    async fn mcp_token_warns_when_http_enabled_without_token() {
        let (_dir, cfg, path) = mini_cfg("");
        let report = run(&cfg, &path, false).await;
        let mcp = report
            .checks
            .iter()
            .find(|c| c.name == "mcp token")
            .unwrap_or_else(|| panic!("{}", report.format()));
        assert_eq!(mcp.status, Status::Warn, "{:?}", mcp);
        let text = report.format();
        assert!(text.contains("fix:"), "{text}");
        assert!(text.contains("atr init"), "{text}");
        assert!(
            text.contains("token file") || text.contains("mcp.token"),
            "{text}"
        );
        assert!(!crate::mcp::read_token(&cfg.mcp).is_some_and(|t| text.contains(&t)));
    }

    #[test]
    fn dir_on_path_matches_entries() {
        let d = tempfile::tempdir().unwrap();
        let p = std::env::join_paths([std::path::Path::new("/usr/bin"), d.path()]).unwrap();
        assert!(dir_on_path(d.path(), &p));
        assert!(!dir_on_path(d.path(), std::ffi::OsStr::new("/usr/bin")));
    }

    #[tokio::test]
    async fn http_write_auth_check() {
        let (dir, mut cfg, path) = mini_cfg("");
        cfg.mcp.token_env = "ATR_WRITE_DOCTOR_TEST_UNSET".into();
        cfg.mcp.token_file = dir.path().join("none.token");
        let report = run(&cfg, &path, false).await;
        let c = report
            .checks
            .iter()
            .find(|c| c.name == "http write auth")
            .unwrap();
        assert_eq!(c.status, Status::Warn, "{c:?}");
        crate::mcp::write_token_file(&cfg.mcp.token_file, "doctor-write-tok").unwrap();
        let report = run(&cfg, &path, false).await;
        let c = report
            .checks
            .iter()
            .find(|c| c.name == "http write auth")
            .unwrap();
        assert_eq!(c.status, Status::Ok, "{c:?}");
        assert!(!report.format().contains("doctor-write-tok"));
    }

    #[tokio::test]
    async fn mcp_token_ok_from_0600_file() {
        let (dir, mut cfg, path) = mini_cfg("");
        let token_path = dir.path().join("mcp.token");
        crate::mcp::write_token_file(&token_path, "doctor-mcp-file-token").unwrap();
        cfg.mcp.token_env = "ATR_MCP_DOCTOR_TEST_UNSET".into();
        cfg.mcp.token_file = token_path;
        let report = run(&cfg, &path, false).await;
        let mcp = report
            .checks
            .iter()
            .find(|c| c.name == "mcp token")
            .unwrap_or_else(|| panic!("{}", report.format()));
        assert_eq!(mcp.status, Status::Ok, "{:?}", mcp);
        assert!(mcp.detail.contains("token file"), "{}", mcp.detail);
        assert!(!report.format().contains("doctor-mcp-file-token"));
        assert!(!report.to_json().contains("doctor-mcp-file-token"));
    }

    fn probe(status: u16, days: Option<i64>) -> crate::gh_token::Probe {
        crate::gh_token::Probe {
            status,
            login: Some("me".into()),
            expires_at: days.map(|d| {
                Timestamp::now()
                    + SignedDuration::from_hours(24 * d)
                    + SignedDuration::from_hours(1)
            }),
            error: None,
        }
    }

    #[test]
    fn token_api_verdicts() {
        let now = Timestamp::now();
        let ok = vec![("o/r".to_string(), 200)];
        assert_eq!(
            token_api_verdict("ATR_GH_TOKEN", &probe(200, Some(60)), &ok, now).0,
            Status::Ok
        );
        let (s, d, _) = token_api_verdict("ATR_GH_TOKEN", &probe(200, Some(5)), &ok, now);
        assert_eq!(s, Status::Warn);
        assert!(d.contains("expires in 5d"), "{d}");
        assert_eq!(
            token_api_verdict("ATR_GH_TOKEN", &probe(401, None), &ok, now).0,
            Status::Fail
        );
        let bad = vec![("o/r".to_string(), 404)];
        assert_eq!(
            token_api_verdict("ATR_GH_TOKEN", &probe(200, None), &bad, now).0,
            Status::Fail
        );
        assert_eq!(
            token_api_verdict("ATR_GH_TOKEN", &probe(0, None), &ok, now).0,
            Status::Warn
        );
    }

    #[test]
    fn locked_shows_service_version_or_skips() {
        let (s, d, h) = locked_version_verdict("/c", Some(("2.0".into(), "t".into())));
        assert_eq!(s, Status::Ok);
        assert!(
            d.contains("/c 2.0 (seen by service at t)") && h.is_none(),
            "{d}"
        );
        let (s, d, _) = locked_version_verdict("/c", None);
        assert_eq!(s, Status::Ok);
        assert!(d.contains("skipped over SSH"), "{d}");
        assert!(!d.contains("pin"));
    }

    #[test]
    fn recorded_version_reads_new_then_legacy_file() {
        let dir = tempfile::tempdir().unwrap();
        let cp = dir.path().join("config.toml");
        std::fs::write(
            dir.path().join("cli-pins.json"),
            r#"{"cursor":{"pin":"ok","version":"v1","checked_at":"t"}}"#,
        )
        .unwrap();
        assert_eq!(
            crate::providers::recorded_version(&cp, "cursor").unwrap().0,
            "v1"
        );
        std::fs::write(
            crate::providers::versions_path(&cp),
            r#"{"cursor":{"version":"v2","checked_at":"t2"}}"#,
        )
        .unwrap();
        assert_eq!(
            crate::providers::recorded_version(&cp, "cursor").unwrap().0,
            "v2"
        );
        assert!(crate::providers::recorded_version(&cp, "x").is_none());
        assert!(crate::providers::versions_path(&cp).ends_with("cli-versions.json"));
    }

    #[test]
    fn legacy_expected_version_is_accepted_and_flagged() {
        let cfg = crate::config::parse_config_toml(
            "[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\nexpected_version = \"1.2.3\"\n",
        )
        .unwrap();
        assert!(cfg.provider("claude").unwrap().legacy_expected_version);
    }

    #[test]
    fn doctor_lists_each_repo_label_set() {
        let (dir, _, _) = mini_cfg("");
        let cfg = crate::config::Config::from_raw(
            toml::from_str(&format!(
                "repo_path = \"{}\"\n[github]\nenabled = true\n[[repo]]\nname = \"a\"\npath = \"/tmp/a\"\ngithub = \"o/a\"\nlabel = \"for:atr, for:agnt\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
                dir.path().display()
            ))
            .unwrap(),
        )
        .unwrap();
        let mut checks = Vec::new();
        intake_labels_check(&mut checks, &cfg, &|_| {
            Ok(vec!["For:Atr".into(), "for:agnt".into(), "bug".into()])
        });
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "labels a");
        assert_eq!(checks[0].detail, "o/a: for:atr, for:agnt");
        assert_eq!(checks[0].status, Status::Ok);

        // #369: a configured label the GitHub repo does not have is a warning
        // with the command that creates it.
        let mut checks = Vec::new();
        intake_labels_check(&mut checks, &cfg, &|_| Ok(vec!["for:atr".into()]));
        assert_eq!(checks[0].status, Status::Warn, "{:?}", checks[0]);
        assert!(
            checks[0]
                .detail
                .starts_with("o/a: for:agnt not in the GitHub repo"),
            "{}",
            checks[0].detail
        );
        assert_eq!(
            checks[0].hint.as_deref(),
            Some("create them (atr never does): gh label create for:agnt --repo o/a")
        );

        // A lookup that fails is not a finding: the labels are listed as before.
        let mut checks = Vec::new();
        intake_labels_check(&mut checks, &cfg, &|_| anyhow::bail!("gh: offline"));
        assert_eq!(checks[0].status, Status::Ok);
        assert!(checks[0].detail.contains("not looked up: gh: offline"));
    }

    #[test]
    fn hub_doctor_warns_about_worker_labels_missing_in_the_repo() {
        let (dir, _, _) = mini_cfg("");
        let cfg = crate::config::Config::from_raw(
            toml::from_str(&format!(
                r#"repo_path = "{}"
[github]
enabled = true
[hub]
enabled = true
[[repo]]
name = "app-repo"
path = "/tmp/a"
github = "o/app-repo"
label = "atr:mhost"
[[worker]]
name = "mhost"
local = true
capabilities = ["ios", "android"]
[[worker]]
name = "rhost"
status_url = "http://127.0.0.1:9/status"
capabilities = ["ios"]
[[provider]]
name = "claude"
kind = "claude"
"#,
                dir.path().display()
            ))
            .unwrap(),
        )
        .unwrap();
        let have = |_: &str| -> anyhow::Result<Vec<String>> {
            Ok([
                "atr:mhost",
                "atr:mhost:ios",
                "atr:mhost:android",
                "atr:rhost",
            ]
            .map(String::from)
            .to_vec())
        };
        let mut checks = Vec::new();
        hub_worker_labels_check(&mut checks, &cfg, &have);
        assert_eq!(checks.len(), 1, "{checks:?}");
        let c = &checks[0];
        assert_eq!(c.name, "hub labels app-repo");
        assert_eq!(c.status, Status::Warn);
        assert!(
            c.detail
                .contains("not in the GitHub repo: worker rhost: atr:rhost:ios;"),
            "{}",
            c.detail
        );
        assert_eq!(
            c.hint.as_deref(),
            Some("create them (atr never does): gh label create atr:rhost:ios --repo o/app-repo")
        );

        let all = |_: &str| -> anyhow::Result<Vec<String>> {
            Ok([
                "atr:mhost",
                "atr:mhost:ios",
                "atr:mhost:android",
                "atr:rhost",
                "atr:rhost:ios",
            ]
            .map(String::from)
            .to_vec())
        };
        let mut checks = Vec::new();
        hub_worker_labels_check(&mut checks, &cfg, &all);
        assert_eq!(checks[0].status, Status::Ok, "{checks:?}");
        assert_eq!(checks[0].detail, "o/app-repo: 5 worker label(s) exist");
    }

    #[test]
    fn gh_label_create_cmd_quotes_only_when_needed() {
        assert_eq!(
            gh_label_create_cmd("o/r", "atr:rhost"),
            "gh label create atr:rhost --repo o/r"
        );
        assert_eq!(
            gh_label_create_cmd("o/r", "needs review"),
            "gh label create 'needs review' --repo o/r"
        );
    }

    /// #245: doctor names the poller state in the words `atr status` uses.
    #[test]
    fn doctor_says_whether_github_intake_is_on_off_or_paused() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        let cfg_for = |github: &str| {
            crate::config::parse_config_toml(&format!(
                "state_db = \"{}\"\nrepo_path = \"{}\"\n{github}\n[[repo]]\nname = \"a\"\npath = \"/tmp/a\"\ngithub = \"o/a\"\nlabel = \"for:atr\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
                db.display(),
                dir.path().display()
            ))
            .unwrap()
        };
        let line = |cfg: &Config| {
            let mut checks = Vec::new();
            github_intake_check(&mut checks, cfg);
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].name, "github intake");
            assert_eq!(checks[0].status, Status::Ok, "off and paused are choices");
            checks.remove(0).detail
        };
        let on = cfg_for("[github]\nenabled = true");
        // No state db yet: not paused, and the check does not create one.
        assert_eq!(
            line(&on),
            "on: [github] enabled = true; watching 1 repo(s) every 1m"
        );
        assert!(!db.exists());
        assert_eq!(
            line(&cfg_for("[github]\nenabled = false")),
            "off: [github] enabled = false"
        );
        assert_eq!(line(&cfg_for("")), "off: [github] enabled = false");

        let state = crate::db::Db::open(&db).unwrap();
        state.meta_set("intake_paused", "1").unwrap();
        assert_eq!(
            line(&on),
            "paused: intake is paused (atr resume starts it again)"
        );
        state.meta_set("intake_paused", "0").unwrap();
        assert!(line(&on).starts_with("on: "));
    }

    fn overlap_checks(shadow_enabled: bool, shadow_repo: &str) -> Vec<Check> {
        let cfg = crate::config::Config::from_raw(
            toml::from_str(&format!(
                "repo_path = \"/tmp/r\"\n[github]\nenabled = true\n[shadow]\nenabled = {shadow_enabled}\nrepo = \"{shadow_repo}\"\n[[repo]]\nname = \"a\"\npath = \"/tmp/a\"\ngithub = \"o/a\"\n[[repo]]\nname = \"b\"\npath = \"/tmp/b\"\ngithub = \"o/b\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
            ))
            .unwrap(),
        )
        .unwrap();
        let mut checks = Vec::new();
        shadow_overlap_check(&mut checks, &cfg);
        checks
    }

    #[test]
    fn doctor_warns_once_about_a_repo_shadow_owns() {
        let checks = overlap_checks(true, "O/A");
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "shadow overlap a");
        assert_eq!(checks[0].status, Status::Warn);
        assert!(overlap_checks(false, "o/a").is_empty());
        assert!(overlap_checks(true, "o/other").is_empty());
    }

    #[test]
    fn listen_held_by_this_process_is_ok_while_probe_sees_in_use() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_dir, mut cfg, _path) = mini_cfg("");
        cfg.listen = addr.to_string();
        let mut held = Vec::new();
        listen_check(&mut held, &cfg, ListenCheck::Held);
        assert_eq!(held[0].status, Status::Ok, "{:?}", held[0]);
        assert!(
            held[0].detail.contains("this process"),
            "{}",
            held[0].detail
        );
        let mut probe = Vec::new();
        listen_check(&mut probe, &cfg, ListenCheck::Probe);
        assert_eq!(probe[0].status, Status::Fail, "{:?}", probe[0]);
        assert!(probe[0].detail.contains("in use"), "{}", probe[0].detail);
        drop(listener);
    }

    #[test]
    fn assistant_warns_when_both_provider_and_providers_are_set() {
        let mut cfg = crate::config::parse_config_toml(
            r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#,
        )
        .unwrap();
        cfg.telegram.assistant.enabled = true;
        let mut checks = Vec::new();
        assistant_providers_check(&mut checks, &cfg);
        assert!(matches!(checks[0].status, Status::Ok));
        assert!(checks[0].detail.contains("first available"));
        cfg.telegram.assistant.providers = vec!["grok".into(), "claude".into()];
        cfg.telegram.assistant.provider = "claude".into();
        let mut checks = Vec::new();
        assistant_providers_check(&mut checks, &cfg);
        assert!(matches!(checks[0].status, Status::Warn));
        assert!(
            checks[0].detail.contains("providers wins"),
            "{}",
            checks[0].detail
        );
    }

    /// #549: a hub that runs the assistant itself names its own order and
    /// warns about what keeps a turn from running there.
    #[test]
    fn hub_assistant_line_for_a_hub_that_runs_the_assistant_itself() {
        let mut cfg = crate::config::parse_config_toml(
            r#"
worktree_root = "/home/user/atr-hub-work"
[telegram]
enabled = true
[telegram.assistant]
enabled = true
providers = ["grok", "claude"]
[hub]
enabled = true
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:7420/status"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#,
        )
        .unwrap();
        let line = |cfg: &Config, root: Option<&Path>| {
            let mut checks = Vec::new();
            hub_assistant_check(&mut checks, cfg, root);
            checks
        };
        // Forwarded to a worker (the default): no line.
        assert!(line(&cfg, None).is_empty());
        cfg.hub.assistant_worker = "local".into();
        let c = line(&cfg, None);
        assert_eq!(c[0].name, "hub assistant");
        assert!(matches!(c[0].status, Status::Ok), "{}", c[0].detail);
        assert!(
            c[0].detail.contains("Chat: grok > claude"),
            "{}",
            c[0].detail
        );
        // The worker beside uses another folder: still fine.
        assert!(matches!(
            line(&cfg, Some(Path::new("/home/user/atr-work")))[0].status,
            Status::Ok
        ));
        // The same folder as the worker's.
        let c = line(&cfg, Some(Path::new("/home/user/atr-hub-work")));
        assert!(matches!(c[0].status, Status::Warn));
        assert!(c[0].detail.contains("worktree_root"), "{}", c[0].detail);
        // A provider the hub does not have.
        cfg.telegram.assistant.providers = vec!["agy".into(), "claude".into()];
        let c = line(&cfg, None);
        assert!(matches!(c[0].status, Status::Warn));
        assert!(c[0]
            .detail
            .contains("not an enabled [[provider]] here: agy"));
        // The assistant off.
        cfg.telegram.assistant.providers.clear();
        cfg.telegram.assistant.enabled = false;
        let c = line(&cfg, None);
        assert!(matches!(c[0].status, Status::Warn));
        assert!(c[0].detail.contains("enabled = false"), "{}", c[0].detail);
        // No hub here: no line.
        cfg.hub.enabled = false;
        assert!(line(&cfg, None).is_empty());
    }

    #[test]
    fn warns_when_a_class_list_names_a_disabled_provider() {
        let cfg = crate::config::parse_config_toml(
            r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
enabled = false
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
[labels."atr:test"]
providers = ["claude", "grok"]
[labels."atr:code"]
providers = ["grok"]
strict = true
priority = 10
"#,
        )
        .unwrap();
        let mut checks = Vec::new();
        class_list_checks(&mut checks, &cfg);
        assert_eq!(checks.len(), 2);
        assert!(checks.iter().all(|c| c.name == "class list"));
        let test = checks
            .iter()
            .find(|c| c.detail.contains("atr:test"))
            .unwrap();
        assert!(matches!(test.status, Status::Warn), "{}", test.detail);
        assert!(test.detail.contains("disabled: claude"), "{}", test.detail);
        let code = checks
            .iter()
            .find(|c| c.detail.contains("atr:code"))
            .unwrap();
        assert!(matches!(code.status, Status::Ok), "{}", code.detail);
        assert!(code.detail.contains("(strict)"), "{}", code.detail);
    }

    /// #212: a bare alias in `model` is dropped before spawn; doctor says so.
    #[test]
    fn warns_when_a_provider_model_is_an_alias() {
        let cfg = crate::config::parse_config_toml(
            r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
model = "opus"
[[provider]]
name = "claude-full"
kind = "claude"
cli = "/bin/true"
model = "claude-opus-5-5"
[[provider]]
name = "claude-off"
kind = "claude"
cli = "/bin/true"
model = "sonnet"
enabled = false
"#,
        )
        .unwrap();
        let mut checks = Vec::new();
        provider_model_checks(&mut checks, &cfg);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].name, "model claude");
        assert!(matches!(checks[0].status, Status::Warn));
        assert!(
            checks[0].detail.contains("`opus` is a Claude alias")
                && checks[0].detail.contains("the CLI picks its default"),
            "{}",
            checks[0].detail
        );
        assert_eq!(
            checks[0].hint.as_deref(),
            Some("atr providers model claude <full model id>")
        );
    }

    #[test]
    fn cache_miss_doctor_warns_above_threshold_ok_below_and_unknown_without_cache_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("s.db");
        let cfg = crate::config::parse_config_toml(&format!(
            r#"
state_db = "{}"
[cache]
avoidable_miss_warn_rate = 0.25
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
[[provider]]
name = "cursor"
kind = "cursor"
"#,
            db_path.display()
        ))
        .unwrap();
        let db = crate::db::Db::open(&db_path).unwrap();
        db.upsert_task("doc-cache", "/repo", None).unwrap();
        let now = crate::clock::utc(2026, 12, 3, 12, 0, 0);
        let recent = crate::rfc3339::secs(now - jiff::SignedDuration::from_hours(1));
        let old = crate::rfc3339::secs(now - jiff::SignedDuration::from_hours(30));

        // claude: 2 avoidable + 2 hit in 24h -> 50% > 25% -> Warn
        for (class, reason, idle) in [
            ("hit", "hit 95%", Some(120)),
            ("hit", "hit 90%", Some(240)),
            ("avoidable", "idle 1h10m > 1h", Some(4200)),
            ("avoidable", "idle 1h30m > 1h", Some(5400)),
        ] {
            let r = db
                .start_run("doc-cache", "claude", "claude-opus-5-5")
                .unwrap();
            db.set_run_times(r, &recent, &recent).unwrap();
            db.set_run_cache_classification(r, class, reason, idle)
                .unwrap();
        }
        // grok: 1 avoidable + 4 hit in 24h -> 20% <= 25% -> Ok
        // plus 5 avoidable runs older than 24h (must be ignored)
        for (class, reason, ts) in [
            ("hit", "hit 90%", &recent),
            ("hit", "hit 90%", &recent),
            ("hit", "hit 90%", &recent),
            ("hit", "hit 90%", &recent),
            ("avoidable", "prefix changed (model)", &recent),
            ("avoidable", "idle 2h > 1h", &old),
            ("avoidable", "idle 2h > 1h", &old),
            ("avoidable", "idle 2h > 1h", &old),
        ] {
            let r = db.start_run("doc-cache", "grok", "grok-4").unwrap();
            db.set_run_times(r, ts, ts).unwrap();
            db.set_run_cache_classification(r, class, reason, None)
                .unwrap();
        }
        // cursor: 2 unknown runs (no cache numbers reported) -> Ok, detail says "unknown"
        for _ in 0..2 {
            let r = db.start_run("doc-cache", "cursor", "composer").unwrap();
            db.set_run_times(r, &recent, &recent).unwrap();
            db.set_run_cache_classification(r, "unknown", "no cache numbers reported", None)
                .unwrap();
        }

        let mut checks = Vec::new();
        cache_miss_checks_with_db(&mut checks, &cfg, &db, now);

        let claude = checks.iter().find(|c| c.name == "cache claude").unwrap();
        assert_eq!(claude.status, Status::Warn, "{}", claude.detail);
        assert!(claude.detail.contains("50% avoidable"), "{}", claude.detail);
        assert!(claude.hint.as_deref().unwrap_or("").contains("keepwarm"));

        let grok = checks.iter().find(|c| c.name == "cache grok").unwrap();
        assert_eq!(grok.status, Status::Ok, "{}", grok.detail);
        assert!(grok.detail.contains("20% avoidable"), "{}", grok.detail);

        let cursor = checks.iter().find(|c| c.name == "cache cursor").unwrap();
        assert_eq!(cursor.status, Status::Ok, "{}", cursor.detail);
        assert!(cursor.detail.contains("unknown"), "{}", cursor.detail);
        assert!(!cursor.detail.contains("avoidable"), "{}", cursor.detail);
    }

    #[test]
    fn shared_config_check_is_silent_off_and_warns_until_a_worker_follows() {
        const P: &str = "[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";
        let cfg = |body: &str| crate::config::parse_config_toml(&format!("{P}{body}")).unwrap();
        let run = |c: &Config| {
            let mut checks = Vec::new();
            shared_config_check(&mut checks, c);
            checks
        };
        assert!(run(&cfg("")).is_empty(), "off: no line at all");

        // Hub: one line; a second, warning one when [hub] is off.
        let checks = run(&cfg(
            "[shared_config]\nserve = true\n[labels.x]\nproviders = [\"claude\"]\n",
        ));
        assert_eq!(checks[0].status, Status::Ok);
        assert!(
            checks[0]
                .detail
                .contains("(1 class list(s), 0 repo(s)) served at /shared-config"),
            "{}",
            checks[0].detail
        );
        assert_eq!(checks[1].status, Status::Warn);
        assert!(checks[1].detail.contains("[hub] is off"));
        let on = run(&cfg(
            "[shared_config]\nserve = true\n[hub]\nenabled = true\n[[worker]]\nname = \"mhost\"\nlocal = true\n",
        ));
        assert_eq!(on.len(), 1);

        // Worker: nothing pulled yet is a warning, not a failure.
        let mut w = cfg("[shared_config]\nhub_url = \"http://127.0.0.1:9\"\n[labels.x]\nproviders = [\"claude\"]\n");
        let checks = run(&w);
        assert_eq!(checks[0].status, Status::Warn);
        assert!(checks[0]
            .detail
            .contains("nothing pulled yet from http://127.0.0.1:9"));

        // Applied a moment ago, with one thing this host cannot follow.
        w.shared_applied = Some(crate::shared_config::Applied {
            version: "a1b2c3d4e5f6".into(),
            revision: 3,
            fetched: crate::rfc3339::secs(jiff::Timestamp::now()),
            classes: 2,
            repos: 1,
            missing_providers: vec!["spark".into()],
            overridden_classes: vec!["x".into()],
            ..Default::default()
        });
        let checks = run(&w);
        assert_eq!(checks[0].status, Status::Ok);
        assert!(
            checks[0].detail.starts_with(
                "rev 3 a1b2c3d4e5f6 from http://127.0.0.1:9 (2 class list(s), 1 repo(s)); pulled "
            ),
            "{}",
            checks[0].detail
        );
        assert!(checks[1]
            .detail
            .contains("replaces this file's [labels.<name>] providers for: x"));
        assert_eq!(checks[2].status, Status::Warn);
        assert_eq!(checks[2].detail, "no [[provider]] here for: spark");

        // The hub has not answered for a long time: the copy is stale.
        w.shared_applied.as_mut().unwrap().fetched = "2026-01-01T00:00:00Z".into();
        let checks = run(&w);
        assert_eq!(checks[0].status, Status::Warn);
        assert!(checks[0]
            .hint
            .as_deref()
            .unwrap()
            .contains("atr config pull"));
    }
}
