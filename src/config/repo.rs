use super::*;

#[derive(Debug, Clone)]
pub struct SourceEntry {
    pub kind: crate::task::SourceKind,
    pub enabled: bool,
    pub dir: PathBuf,
    pub poll_interval: Duration,
    pub max_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct RepoEntry {
    pub name: String,
    pub path: PathBuf,
    pub github: String,
    pub label: String,
    pub enabled: bool,
    pub branch_prefix: String,
    pub base: String,
    pub system_prompt_file: PathBuf,
    pub max_parallel: u32,
    /// `[[repo]] lessons`; `None` = follow `[lessons] enabled`.
    pub lessons: Option<bool>,
    /// `[[repo]] notify_agent`: hub end-wake agent; empty = `[hub] notify_agent`.
    pub notify_agent: String,
    /// `[[repo]] owner`: agent that gets this repo's needs-attention tasks
    /// (#424). Empty = route as before (`[labels.*]` / `default_agent`).
    pub owner: String,
    /// `[[repo]] pr_watch` (#511); `None` = follow `[hub] pr_watch`.
    pub pr_watch: Option<bool>,
    /// True when synthesized from top-level `repo_path` + `[github]` (no `[[repo]]`).
    pub shorthand: bool,
}

impl RepoEntry {
    /// Labels that put an issue on this repo's intake (any of them).
    pub fn labels(&self) -> Vec<String> {
        parse_labels(&self.label)
    }
}

#[derive(Debug, Clone)]
pub struct Preset {
    pub name: String,
    pub kind: String,
    pub model: String,
    pub cli: String,
}

/// `atr status` / intake error when a task carries two class lists.
pub fn one_class_label_reason(names: &[String]) -> String {
    format!(
        "more than one class label: {} (one allowed)",
        names.join(", ")
    )
}

/// Unset fields on `[labels.<name>]` (and the matching task columns).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelPolicy {
    pub run_timeout: Option<Duration>,
    pub stall_resumes: Option<u32>,
    pub overflow_on_cap: Option<bool>,
    pub notify_agent: Option<String>,
    pub liveness_paths: Option<Vec<PathBuf>>,
    /// Ordered class list. `None` = this label does not name providers.
    pub providers: Option<Vec<String>>,
    /// `None` = this label did not set `strict`.
    pub strict: Option<bool>,
    /// `None` = this label did not set `priority` (callers treat that as 0).
    pub priority: Option<i32>,
    /// Config key of the label that supplied `providers`.
    pub providers_from: Option<String>,
    /// GitHub intake output (`pr`, `branch`, `reply`). `None` = not set.
    pub output: Option<String>,
    /// Kill-switch limits (#665); each unset key falls through.
    pub kill_switch: crate::kill_switch::Limits,
}

/// One `[labels.<name>]` that names a provider list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassList {
    pub name: String,
    pub providers: Vec<String>,
    pub strict: bool,
    pub priority: i32,
}

impl ClassList {
    /// `class atr:test: claude > grok` or `class atr:code (strict): claude > agy`.
    pub fn line(&self) -> String {
        let strict = if self.strict { " (strict)" } else { "" };
        format!(
            "class {}{}: {}",
            self.name,
            strict,
            self.providers.join(" > ")
        )
    }
}

impl LabelPolicy {
    /// Merged class line, when some label named a provider list.
    pub fn list_line(&self) -> Option<String> {
        let names = self.providers.as_ref().filter(|n| !n.is_empty())?;
        let name = self.providers_from.as_deref().unwrap_or("label");
        Some(
            ClassList {
                name: name.to_string(),
                providers: names.clone(),
                strict: self.strict.unwrap_or(false),
                priority: self.priority.unwrap_or(0),
            }
            .line(),
        )
    }

    /// True when this policy must not leave its provider list.
    pub fn is_strict_list(&self) -> bool {
        self.strict.unwrap_or(false) && self.providers.as_ref().is_some_and(|p| !p.is_empty())
    }

    pub fn priority_or_zero(&self) -> i32 {
        self.priority.unwrap_or(0)
    }
}

pub fn valid_repo_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn parse_github_slug(raw: &str) -> Result<String> {
    let s = raw.trim();
    let s = s.trim_end_matches('/');
    let s = s.trim_end_matches(".git");
    let s = s.strip_prefix("https://github.com/").unwrap_or(s);
    let s = s.strip_prefix("http://github.com/").unwrap_or(s);
    let s = s.strip_prefix("git@github.com:").unwrap_or(s);
    let s = s.strip_prefix("ssh://git@github.com/").unwrap_or(s);
    let s = s.trim_start_matches('/');
    let parts: Vec<_> = s.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() != 2
        || parts
            .iter()
            .any(|p| p.chars().any(|c| c.is_whitespace() || c == ':'))
    {
        bail!("github repo must be owner/name, got {raw:?}");
    }
    Ok(format!("{}/{}", parts[0], parts[1]))
}

pub fn repo_short_name(github: &str) -> String {
    github
        .rsplit('/')
        .next()
        .unwrap_or(github)
        .trim()
        .to_string()
}

pub fn short_repo_name(repo: Option<&str>) -> String {
    let Some(r) = repo.filter(|s| !s.is_empty()) else {
        return "-".into();
    };
    Path::new(r)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(r)
        .to_string()
}

pub fn paths_eq(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a.as_os_str() == b.as_os_str(),
    }
}
impl Config {
    pub fn preset(&self, name: &str) -> Option<&Preset> {
        self.presets.iter().find(|p| p.name == name)
    }

    pub fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// First matching `[labels.<name>]` fills each unset field (task label
    /// order). Lookup is case-insensitive.
    pub fn label_policy(&self, labels: &str) -> LabelPolicy {
        let mut out = LabelPolicy::default();
        for name in labels.split(',') {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let Some((key, p)) = self
                .labels
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            if out.run_timeout.is_none() {
                out.run_timeout = p.run_timeout;
            }
            if out.stall_resumes.is_none() {
                out.stall_resumes = p.stall_resumes;
            }
            if out.overflow_on_cap.is_none() {
                out.overflow_on_cap = p.overflow_on_cap;
            }
            if out.notify_agent.is_none() {
                out.notify_agent = p.notify_agent.clone();
            }
            if out.liveness_paths.is_none() {
                out.liveness_paths = p.liveness_paths.clone();
            }
            if out.providers.is_none() {
                if let Some(list) = &p.providers {
                    if !list.is_empty() {
                        out.providers = Some(list.clone());
                        out.providers_from = Some(key.clone());
                    }
                }
            }
            if out.strict.is_none() {
                out.strict = p.strict;
            }
            if out.priority.is_none() {
                out.priority = p.priority;
            }
            if out.output.is_none() {
                out.output = p.output.clone();
            }
            out.kill_switch = out.kill_switch.or(p.kill_switch);
        }
        out
    }

    /// Class labels on a task: `[labels.<name>]` with a non-empty `providers`
    /// list. Config keys, in the order they appear in `labels`, deduped.
    pub fn class_labels_of(&self, labels: &str) -> Vec<String> {
        let mut out = Vec::new();
        for raw in labels.split(',') {
            let name = raw.trim();
            if name.is_empty() {
                continue;
            }
            let Some((key, p)) = self
                .labels
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            if !p.providers.as_ref().is_some_and(|v| !v.is_empty()) {
                continue;
            }
            if out.iter().any(|o: &String| o.eq_ignore_ascii_case(key)) {
                continue;
            }
            out.push(key.clone());
        }
        out
    }

    /// Refuse a task that names more than one class list.
    pub fn ensure_one_class_label(&self, labels: &str) -> Result<()> {
        let names = self.class_labels_of(labels);
        if names.len() > 1 {
            bail!(one_class_label_reason(&names));
        }
        Ok(())
    }

    /// True when `name` is a `[labels.<name>]` with a non-empty provider list.
    pub fn is_class_list_label(&self, name: &str) -> bool {
        self.labels.iter().any(|(k, p)| {
            k.eq_ignore_ascii_case(name) && p.providers.as_ref().is_some_and(|v| !v.is_empty())
        })
    }

    /// Labels that name a provider list, in config-key order.
    pub fn class_lists(&self) -> Vec<ClassList> {
        self.labels
            .iter()
            .filter_map(|(name, p)| {
                let providers = p.providers.clone().filter(|n| !n.is_empty())?;
                Some(ClassList {
                    name: name.clone(),
                    providers,
                    strict: p.strict.unwrap_or(false),
                    priority: p.priority.unwrap_or(0),
                })
            })
            .collect()
    }

    /// Read-only `class_lists` array for status and the dashboard.
    pub fn class_lists_value(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.class_lists()
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "name": c.name,
                        "providers": c.providers,
                        "strict": c.strict,
                        "priority": c.priority,
                        "line": c.line(),
                    })
                })
                .collect(),
        )
    }

    /// Extra liveness directories for `task` (task > label > global).
    /// Empty when nothing is configured.
    pub fn liveness_paths_for(&self, task: &crate::db::Task) -> Vec<PathBuf> {
        if let Some(paths) = &task.liveness_paths {
            return expand_paths(paths);
        }
        if let Some(paths) = self.label_policy(&task.labels).liveness_paths {
            return paths;
        }
        self.liveness_paths.clone()
    }

    /// Task > label > global / provider default.
    /// `overflow_on_cap` omit = overflow only when the task did not pin a provider.
    pub fn cap_policy(&self, task: &crate::db::Task, provider: &Provider) -> CapPolicy {
        let from_labels = self.label_policy(&task.labels);
        let run_timeout = {
            let raw = task.run_timeout.trim();
            if raw.is_empty() {
                from_labels.run_timeout
            } else {
                parse_duration(raw).ok().or(from_labels.run_timeout)
            }
        }
        .unwrap_or(provider.run_timeout);
        let stall_resumes = task
            .stall_resumes
            .or(from_labels.stall_resumes)
            .unwrap_or(provider.health.stall_resumes);
        let overflow_on_cap = task
            .overflow_on_cap
            .or(from_labels.overflow_on_cap)
            .or(self.overflow_on_cap)
            .unwrap_or_else(|| !crate::task::pinned_provider(task));
        CapPolicy {
            run_timeout,
            stall_resumes,
            overflow_on_cap,
        }
    }

    /// Kill-switch limits for `task` on `provider` (#665), key by key:
    /// task > `[labels.<name>]` > `[[provider]]`. All unset = off.
    pub fn kill_switch(
        &self,
        task: &crate::db::Task,
        provider: &Provider,
    ) -> crate::kill_switch::Limits {
        task.kill_switch
            .or(self.label_policy(&task.labels).kill_switch)
            .or(provider.kill_switch)
            .normalized()
    }

    /// Configured driver name, or grok when enabled, else the first enabled
    /// provider. Empty when nothing is enabled.
    pub fn driver_name(&self) -> Option<String> {
        let want = self.driver.trim();
        if !want.is_empty() {
            return Some(want.to_string());
        }
        if self.provider("grok").is_some_and(|p| p.enabled) {
            return Some("grok".into());
        }
        self.providers
            .iter()
            .find(|p| p.enabled)
            .map(|p| p.name.clone())
    }

    pub fn driver(&self) -> Option<&Provider> {
        self.driver_name().and_then(|n| self.provider(&n))
    }

    pub fn worker_max_turns(provider: &Provider) -> u32 {
        if provider.max_turns > 0 {
            provider.max_turns
        } else {
            30
        }
    }

    pub fn has_explicit_repos(&self) -> bool {
        !self.repos.is_empty()
    }

    /// Watch targets: explicit `[[repo]]` when present, otherwise one entry
    /// synthesized from `repo_path` + `[github].repo` / `label`.
    pub fn effective_repos(&self) -> Vec<RepoEntry> {
        if !self.repos.is_empty() {
            return self.repos.clone();
        }
        vec![self.shorthand_repo()]
    }

    pub fn shorthand_repo(&self) -> RepoEntry {
        RepoEntry {
            name: self.task_key_prefix.clone(),
            path: self.repo_path.clone(),
            github: self.github.repo.clone(),
            label: parse_labels(&self.github.label).join(","),
            enabled: true,
            branch_prefix: String::new(),
            base: String::new(),
            system_prompt_file: PathBuf::new(),
            max_parallel: 0,
            lessons: None,
            notify_agent: String::new(),
            owner: String::new(),
            pr_watch: None,
            shorthand: true,
        }
    }

    pub fn enabled_watch_repos(&self) -> Vec<RepoEntry> {
        self.effective_repos()
            .into_iter()
            .filter(|r| r.enabled)
            .collect()
    }

    /// Hub end-wake agent for the repo with GitHub slug (or `[[repo]]` name)
    /// `repo`: its `[[repo]] notify_agent`, else `[hub] notify_agent`.
    pub fn hub_notify_agent(&self, repo: &str) -> String {
        self.effective_repos()
            .into_iter()
            .find(|r| r.github == repo || r.name == repo)
            .map(|r| r.notify_agent)
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| self.hub.notify_agent.clone())
    }

    /// `[[repo]] owner` for `repo`: a GitHub slug, a `[[repo]] name` or a
    /// checkout path (what a task row stores). `None` when unset.
    pub fn repo_owner(&self, repo: &str) -> Option<String> {
        self.repo_owner_for(Some(repo), "")
    }

    /// `[[repo]] owner` of a task: its stored repo (path, slug or name), else
    /// the `[[repo]] name` its key starts with (`<name>-…`, as
    /// [`Self::repo_for_task`]). `None` when the repo has no owner.
    pub fn repo_owner_for(&self, repo: Option<&str>, key: &str) -> Option<String> {
        let repos = self.effective_repos();
        let repo = repo.map(str::trim).filter(|r| !r.is_empty());
        let by_repo = repo.and_then(|repo| {
            repos
                .iter()
                .find(|r| r.github == repo || r.name == repo)
                .or_else(|| repos.iter().find(|r| paths_eq(&r.path, Path::new(repo))))
        });
        let by_key = || {
            let key = key.trim();
            (!key.is_empty())
                .then(|| {
                    // The longest name wins: `app-web-3` is `app-web`, not `app`.
                    repos
                        .iter()
                        .filter(|r| key == r.name || key.starts_with(&format!("{}-", r.name)))
                        .max_by_key(|r| r.name.len())
                })
                .flatten()
        };
        by_repo
            .or_else(by_key)
            .map(|r| r.owner.clone())
            .filter(|a| !a.is_empty())
    }

    /// `[[repo]] owner` of the repo a task belongs to (by path, else key).
    pub fn task_owner(&self, task: &crate::db::Task) -> Option<String> {
        self.repo_owner_for(task.repo.as_deref(), &task.key)
    }

    pub fn repo_by_name(&self, name: &str) -> Option<RepoEntry> {
        self.effective_repos().into_iter().find(|r| r.name == name)
    }

    pub fn resolve_repo_filter(&self, filter: &str) -> Option<RepoEntry> {
        let f = filter.trim();
        if f.is_empty() {
            return None;
        }
        self.effective_repos().into_iter().find(|r| {
            r.name == f
                || r.github == f
                || r.path.as_os_str() == std::ffi::OsStr::new(f)
                || r.path.to_string_lossy() == f
                || r.path.file_name().and_then(|n| n.to_str()) == Some(f)
                || r.github.rsplit('/').next() == Some(f)
        })
    }

    /// Whether a checkout is an app repo for proof lanes: its folder name, or
    /// the GitHub slug or name of the `[[repo]]` at that path, is in
    /// `[proof] app_repos`. A checkout folder named differently from the repo
    /// (`/srv/mobile` for `acme/my-app`) still counts through its entry.
    pub fn is_app_checkout(&self, path: &str) -> bool {
        self.checkout_names(path)
            .iter()
            .any(|n| self.proof.is_app_repo(n))
    }

    /// The names a checkout answers to for proof lanes: the path itself
    /// (its folder name), then the GitHub slug and name of the `[[repo]]`
    /// at that path. `[proof] app_repos` and the proof scope's `repos` list
    /// are both matched against these.
    pub fn checkout_names(&self, path: &str) -> Vec<String> {
        let mut names = vec![path.to_string()];
        if let Some(e) = self.repo_for_path(Path::new(path)) {
            names.extend(
                [e.github, e.name]
                    .into_iter()
                    .filter(|s| !s.trim().is_empty()),
            );
        }
        names
    }

    /// The `[proof.repo.<name>]` table of a checkout path (or slug), by its
    /// own name or the GitHub slug or name of the `[[repo]]` at that path.
    pub fn proof_repo_for(&self, path: &str) -> Option<ProofRepo> {
        if let Some(r) = self.proof.repo_settings(path) {
            return Some(r.clone());
        }
        let e = self.repo_for_path(Path::new(path))?;
        self.proof
            .repo_settings(&e.github)
            .or_else(|| self.proof.repo_settings(&e.name))
            .cloned()
    }

    pub fn repo_for_path(&self, path: &Path) -> Option<RepoEntry> {
        self.effective_repos()
            .into_iter()
            .find(|r| paths_eq(&r.path, path))
    }

    pub fn repo_for_task(&self, task: &crate::db::Task) -> Option<RepoEntry> {
        let repos = self.effective_repos();
        if let Some(path) = task.repo.as_deref() {
            if let Some(r) = repos.iter().find(|r| paths_eq(&r.path, Path::new(path))) {
                return Some(r.clone());
            }
        }
        // The longest name wins (`app-web-3` is `app-web`, not `app`), the
        // same rule as `repo_owner_for`.
        if let Some(r) = repos
            .iter()
            .filter(|r| task.key == r.name || task.key.starts_with(&format!("{}-", r.name)))
            .max_by_key(|r| r.name.len())
        {
            return Some(r.clone());
        }
        None
    }

    pub fn task_repo_name(&self, task: &crate::db::Task) -> String {
        if let Some(r) = self.repo_for_task(task) {
            return r.name;
        }
        short_repo_name(task.repo.as_deref())
    }

    /// Whether lessons apply to this task's repo: `[[repo]] lessons` wins,
    /// else `[lessons] enabled`. Never for tasks outside a known repo.
    pub fn lessons_enabled_for(&self, task: &crate::db::Task) -> bool {
        match self.repo_for_task(task) {
            Some(r) => r.lessons.unwrap_or(self.lessons.enabled),
            None => false,
        }
    }

    pub fn task_matches_repo(&self, task: &crate::db::Task, filter: &str) -> bool {
        let f = filter.trim();
        if f.is_empty() {
            return true;
        }
        if let Some(r) = self.resolve_repo_filter(f) {
            if let Some(p) = task.repo.as_deref() {
                if paths_eq(Path::new(p), &r.path) {
                    return true;
                }
            }
            return self.task_repo_name(task) == r.name
                || task.key.starts_with(&format!("{}-", r.name));
        }
        task.repo
            .as_deref()
            .map(|p| p == f || Path::new(p).file_name().and_then(|n| n.to_str()) == Some(f))
            .unwrap_or(false)
            || self.task_repo_name(task) == f
    }

    pub fn issue_task_key(&self, repo: &RepoEntry, issue: i64) -> String {
        if repo.shorthand {
            format!("{}-{}", self.task_key_prefix, issue)
        } else {
            format!("{}-{}", repo.name, issue)
        }
    }

    /// Whether intake of this kind is on. An explicit `[[source]]` for that
    /// kind wins. Otherwise: GitHub follows `[github].enabled`, Telegram
    /// follows `[telegram].enabled`, inbox is off, MCP/CLI/HTTP are on.
    pub fn intake_allows(&self, kind: crate::task::SourceKind) -> bool {
        if let Some(s) = self.sources.iter().find(|s| s.kind == kind) {
            return s.enabled;
        }
        match kind {
            crate::task::SourceKind::Github => self.github.enabled,
            // #447 part 2: a worker whose chat bot runs in the hub service
            // takes chat tasks the hub hands it (with the hub's key).
            crate::task::SourceKind::Telegram => self.telegram.enabled || self.chat_from_hub(),
            crate::task::SourceKind::Slack => self.slack.enabled || self.chat_from_hub(),
            crate::task::SourceKind::Inbox => false,
            crate::task::SourceKind::Mcp
            | crate::task::SourceKind::Cli
            | crate::task::SourceKind::Http => true,
        }
    }

    /// This worker takes task commands from the chat bot in its hub's
    /// service (#447 part 2): it reports to a hub and holds the key the hub
    /// sends them with (`[hub_report] hub_url` and `command_token_file`).
    pub fn chat_from_hub(&self) -> bool {
        !self.hub_report.hub_url.trim().is_empty() && self.hub_report.command_token_file.is_some()
    }

    pub fn inbox_sources(&self) -> Vec<&SourceEntry> {
        self.sources
            .iter()
            .filter(|s| s.kind == crate::task::SourceKind::Inbox && s.enabled)
            .collect()
    }
}
