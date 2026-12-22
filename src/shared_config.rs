//! Hub-owned shared config (#210): one versioned copy of the provider class
//! lists and the repo list, published by the hub and followed by workers.
//!
//! - **Hub** (`[shared_config] serve = true`): `GET /shared-config` returns
//!   the class lists (`[labels.<name>]` with `providers`), the hub-routed repo
//!   list and each worker's label, all read from the hub's own config, plus a
//!   content version. Read-only; no paths, tokens or other secrets.
//! - **Worker** (`[shared_config] hub_url = "..."`): pulls that document on
//!   start and every `poll_interval`, keeps the last good copy next to its
//!   state db, and overlays it on its config at every load. Slots, platforms,
//!   paths and tokens are never in the document and stay local.
//! - **Drift**: a worker reports the version it applied in `/status`; the hub
//!   compares it with its own (`atr worker list`, dashboard, `/config shared`).

use crate::config::{Config, LabelPolicy};
use crate::config_edit::Change;
use crate::db::Db;
use crate::util::ResultLogExt;
use anyhow::{bail, Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Document format. A worker refuses a schema it does not know and keeps its
/// last good copy (the hub then shows it as drifted until it is upgraded).
pub const SCHEMA: u32 = 1;
pub const ROUTE: &str = "/shared-config";
const MAX_BODY: u64 = 256 * 1024;
const MAX_ITEMS: usize = 200;
const MIN_POLL: Duration = Duration::from_secs(1);

fn default_poll() -> String {
    "60s".into()
}

/// `[shared_config]`.
#[derive(Debug, Clone, Deserialize)]
pub struct RawSharedConfig {
    /// Hub: publish this config's class lists and repo list at `/shared-config`.
    #[serde(default)]
    pub serve: bool,
    /// Worker: base URL of the hub's atr (`https://hub.example.ts.net`). Empty = off.
    #[serde(default)]
    pub hub_url: String,
    /// Worker: this host's `[[worker]] name` on the hub. When set, the worker's
    /// labels (`atr:<name>`, `:ios`, `:android`) come from the hub too.
    #[serde(default)]
    pub worker: String,
    /// Worker: how often to ask the hub. Default `60s`.
    #[serde(default = "default_poll")]
    pub poll_interval: String,
}

impl Default for RawSharedConfig {
    fn default() -> Self {
        Self {
            serve: false,
            hub_url: String::new(),
            worker: String::new(),
            poll_interval: default_poll(),
        }
    }
}

/// Parsed `[shared_config]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub serve: bool,
    /// No trailing slash, no `/shared-config` suffix.
    pub hub_url: String,
    pub worker: String,
    pub poll_interval: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            serve: false,
            hub_url: String::new(),
            worker: String::new(),
            poll_interval: Duration::from_secs(60),
        }
    }
}

impl Settings {
    /// True on a worker that takes its lists from a hub.
    pub fn follows(&self) -> bool {
        !self.serve && !self.hub_url.is_empty()
    }

    pub fn endpoint(&self) -> String {
        format!("{}{ROUTE}", self.hub_url)
    }
}

pub fn parse_settings(raw: RawSharedConfig) -> Result<Settings> {
    let mut url = raw.hub_url.trim().trim_end_matches('/').to_string();
    if let Some(base) = url.strip_suffix(ROUTE) {
        url = base.trim_end_matches('/').to_string();
    }
    if !url.is_empty() {
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .with_context(|| {
                format!("[shared_config] hub_url {url:?} must start with http:// or https://")
            })?;
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty()
            || authority.contains('@')
            || url.contains(char::is_whitespace)
            || url.contains('?')
            || url.contains('#')
        {
            bail!(
                "[shared_config] hub_url {url:?} must be a plain base URL (no user, query or fragment)"
            );
        }
    }
    if raw.serve && !url.is_empty() {
        bail!(
            "[shared_config] sets both serve (hub) and hub_url (worker); a host is one or the other"
        );
    }
    let worker = raw.worker.trim().to_string();
    if !worker.is_empty() && !crate::config::valid_repo_name(&worker) {
        bail!("[shared_config] worker {worker:?} must be letters, digits, '-' or '_'");
    }
    let poll_interval = crate::duration::parse_duration(if raw.poll_interval.trim().is_empty() {
        "60s"
    } else {
        &raw.poll_interval
    })
    .context("[shared_config] poll_interval")?;
    if poll_interval < MIN_POLL {
        bail!("[shared_config] poll_interval must be at least 1s");
    }
    Ok(Settings {
        serve: raw.serve,
        hub_url: url,
        worker,
        poll_interval,
    })
}

// ------------------------------------------------------------ the document

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedClass {
    pub name: String,
    pub providers: Vec<String>,
    #[serde(default)]
    pub strict: bool,
    #[serde(default)]
    pub priority: i32,
}

impl SharedClass {
    pub fn line(&self) -> String {
        crate::config::ClassList {
            name: self.name.clone(),
            providers: self.providers.clone(),
            strict: self.strict,
            priority: self.priority,
        }
        .line()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedRepo {
    pub name: String,
    pub github: String,
    #[serde(default)]
    pub notify_agent: String,
    /// `[hub.allowed_workers]` for this repo. Empty = every worker may take
    /// it. A worker outside the list is not expected to have a checkout.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedWorker {
    pub name: String,
    /// `atr:<name>`; lane labels are `<label>:ios` and `<label>:android`.
    pub label: String,
}

/// What the hub publishes at `/shared-config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Published {
    pub schema: u32,
    /// Content hash of the lists below (12 hex). Equal lists, equal version.
    pub version: String,
    /// Counts up on the hub each time `version` changes. 0 = not known.
    #[serde(default)]
    pub revision: u64,
    /// RFC 3339 time of that change. Empty = not known.
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub classes: Vec<SharedClass>,
    #[serde(default)]
    pub repos: Vec<SharedRepo>,
    #[serde(default)]
    pub workers: Vec<SharedWorker>,
}

fn version_of(classes: &[SharedClass], repos: &[SharedRepo], workers: &[SharedWorker]) -> String {
    let canon = json!({
        "schema": SCHEMA,
        "classes": classes,
        "repos": repos,
        "workers": workers,
    });
    crate::util::sha256_hex(canon.to_string().as_bytes())
        .chars()
        .take(12)
        .collect()
}

/// The repos the hub shares: enabled `[[repo]]` entries with a GitHub slug,
/// narrowed to `[hub] repos` when that list is set.
fn published_repos(cfg: &Config) -> Vec<SharedRepo> {
    let mut out: Vec<SharedRepo> = cfg
        .enabled_watch_repos()
        .into_iter()
        .filter(|r| !r.github.trim().is_empty())
        .filter(|r| cfg.hub.repos.is_empty() || cfg.hub.repos.contains(&r.name))
        .map(|r| SharedRepo {
            workers: cfg
                .hub
                .allowed_workers
                .get(&r.github.trim().to_ascii_lowercase())
                .cloned()
                .unwrap_or_default(),
            name: r.name,
            github: r.github.trim().to_string(),
            notify_agent: r.notify_agent,
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

impl Published {
    /// The document for this config. Pure: the same config always gives the
    /// same version. `revision` and `updated` are filled by [`stamp`].
    pub fn from_config(cfg: &Config) -> Self {
        let mut classes: Vec<SharedClass> = cfg
            .class_lists()
            .into_iter()
            .map(|c| SharedClass {
                name: c.name,
                providers: c.providers,
                strict: c.strict,
                priority: c.priority,
            })
            .collect();
        classes.sort_by_key(|a| a.name.to_ascii_lowercase());
        let repos = published_repos(cfg);
        let mut workers: Vec<SharedWorker> = cfg
            .workers
            .iter()
            .map(|w| SharedWorker {
                name: w.name.clone(),
                label: w.label.clone(),
            })
            .collect();
        workers.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            schema: SCHEMA,
            version: version_of(&classes, &repos, &workers),
            revision: 0,
            updated: String::new(),
            classes,
            repos,
            workers,
        }
    }

    /// Checks a document a worker fetched before it is cached or applied.
    pub fn validate(&self) -> Result<()> {
        if self.schema != SCHEMA {
            bail!(
                "shared config schema {} is not supported (this atr reads {SCHEMA}); upgrade this atr",
                self.schema
            );
        }
        if self.version.len() < 6
            || self.version.len() > 64
            || !self.version.chars().all(|c| c.is_ascii_alphanumeric())
        {
            bail!("shared config version {:?} is not valid", self.version);
        }
        if self.classes.len() > MAX_ITEMS
            || self.repos.len() > MAX_ITEMS
            || self.workers.len() > MAX_ITEMS
        {
            bail!("shared config has more than {MAX_ITEMS} entries in one list");
        }
        let word = |what: &str, s: &str, max: usize| -> Result<()> {
            if s.is_empty()
                || s.len() > max
                || s.chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == ',')
            {
                bail!("shared config {what} {s:?} is not valid");
            }
            Ok(())
        };
        let mut seen: Vec<String> = Vec::new();
        for c in &self.classes {
            word("class label", &c.name, 100)?;
            let key = c.name.to_ascii_lowercase();
            if seen.contains(&key) {
                bail!("shared config lists class {} twice", c.name);
            }
            seen.push(key);
            if c.providers.is_empty() || c.providers.len() > MAX_ITEMS {
                bail!("shared config class {} has no provider list", c.name);
            }
            for p in &c.providers {
                word("provider name", p, 64)?;
            }
        }
        let mut names: Vec<&str> = Vec::new();
        let mut slugs: Vec<String> = Vec::new();
        for r in &self.repos {
            if !crate::config::valid_repo_name(&r.name) {
                bail!("shared config repo name {:?} is not valid", r.name);
            }
            if crate::config::parse_github_slug(&r.github).ok().as_deref() != Some(&r.github) {
                bail!(
                    "shared config repo {} github {:?} must be owner/name",
                    r.name,
                    r.github
                );
            }
            let slug = r.github.to_ascii_lowercase();
            if names.contains(&r.name.as_str()) || slugs.contains(&slug) {
                bail!("shared config lists repo {} twice", r.name);
            }
            names.push(&r.name);
            slugs.push(slug);
            let agent =
                crate::tincan::validate_agent("shared config notify_agent", &r.notify_agent)?;
            if agent != r.notify_agent {
                bail!("shared config repo {} notify_agent is not valid", r.name);
            }
            if r.workers.len() > MAX_ITEMS
                || r.workers.iter().any(|w| !crate::config::valid_repo_name(w))
            {
                bail!(
                    "shared config repo {} has a worker list that is not valid",
                    r.name
                );
            }
        }
        for w in &self.workers {
            if !crate::config::valid_repo_name(&w.name) {
                bail!("shared config worker name {:?} is not valid", w.name);
            }
            word("worker label", &w.label, 100)?;
        }
        Ok(())
    }

    /// `rev 7 a1b2c3d4e5f6`, or just the version when the revision is not known.
    pub fn label(&self) -> String {
        version_label(&self.version, self.revision)
    }
}

pub fn version_label(version: &str, revision: u64) -> String {
    if revision > 0 {
        format!("rev {revision} {version}")
    } else {
        version.to_string()
    }
}

static STAMP_LOCK: Mutex<()> = Mutex::new(());

/// Fill `revision` and `updated` from the hub's state db. With `record`
/// (the serving process only) a new version counts the revision up; a
/// read-only caller (CLI) leaves the db alone and shows 0 for a version the
/// service has not published yet.
pub fn stamp(db: &Db, p: &mut Published, record: bool) {
    let _guard = crate::util::lock_or_recover(&STAMP_LOCK);
    let get = |k: &str| db.meta_get(k).ok().flatten().unwrap_or_default();
    let known = get("shared_config_version");
    let mut revision: u64 = get("shared_config_revision").parse().unwrap_or(0);
    let mut updated = get("shared_config_updated");
    if known != p.version {
        if !record {
            return;
        }
        revision += 1;
        updated = crate::rfc3339::secs(Timestamp::now());
        db.meta_set("shared_config_version", &p.version)
            .or_log("db.meta_set");
        db.meta_set("shared_config_revision", &revision.to_string())
            .or_log("db.meta_set");
        db.meta_set("shared_config_updated", &updated)
            .or_log("db.meta_set");
    }
    p.revision = revision;
    p.updated = updated;
}

// ------------------------------------------------------------ worker: pull

pub fn parse_payload(body: &[u8]) -> Result<Published> {
    let p: Published = serde_json::from_slice(body).context("shared config is not valid JSON")?;
    p.validate()?;
    Ok(p)
}

/// GET the hub's document. Blocking. No redirects, capped body.
pub fn fetch(settings: &Settings, timeout: Duration) -> Result<Published> {
    let url = settings.endpoint();
    let resp = ureq::AgentBuilder::new()
        .timeout(timeout)
        .redirects(0)
        .build()
        .get(&url)
        .call();
    let resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => bail!(
            "GET {url}: 404 (is `[shared_config] serve = true` set on the hub, and is its atr new enough?)"
        ),
        Err(e) => bail!("GET {url}: {e}"),
    };
    if resp.status() != 200 {
        bail!("GET {url}: unexpected status {}", resp.status());
    }
    let mut body = Vec::new();
    resp.into_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut body)
        .with_context(|| format!("read {url}"))?;
    if body.len() as u64 > MAX_BODY {
        bail!("GET {url}: body is larger than {MAX_BODY} bytes");
    }
    parse_payload(&body)
}

/// The last good document, kept next to the state db so a restart applies it
/// before (and without) reaching the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cache {
    pub hub_url: String,
    /// RFC 3339 time of the last successful pull.
    pub fetched: String,
    pub config: Published,
}

/// `<state db stem>.shared-config.json` beside the state db, so two atr
/// instances that share a directory (hub and worker) never share the file.
pub fn cache_path(cfg: &Config) -> PathBuf {
    let stem = cfg
        .state_db
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("state");
    cfg.state_db
        .with_file_name(format!("{stem}.shared-config.json"))
}

pub fn read_cache(path: &Path) -> Option<Cache> {
    let text = std::fs::read_to_string(path).ok()?;
    let cache: Cache = match serde_json::from_str(&text) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(path = %path.display(), "ignoring unreadable shared config cache: {e}");
            return None;
        }
    };
    if let Err(e) = cache.config.validate() {
        tracing::warn!(path = %path.display(), "ignoring shared config cache: {e:#}");
        return None;
    }
    Some(cache)
}

pub fn write_cache(path: &Path, cache: &Cache) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    crate::config_edit::write_atomic(path, &serde_json::to_string_pretty(cache)?)
}

/// The cached document of the hub this config follows, if any.
pub fn cached_for(cfg: &Config) -> Option<Cache> {
    if !cfg.shared_config.follows() {
        return None;
    }
    read_cache(&cache_path(cfg)).filter(|c| c.hub_url == cfg.shared_config.hub_url)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pulled {
    Unchanged(String),
    Updated { from: Option<String>, to: String },
}

/// Fetch once and store the document. `Updated` when its version is not the
/// one `cfg` has applied (the caller then reloads the config). Blocking.
pub fn pull(cfg: &Config) -> Result<Pulled> {
    if cfg.shared_config.serve {
        bail!("this host serves the shared config ([shared_config] serve = true); nothing to pull");
    }
    if !cfg.shared_config.follows() {
        bail!("[shared_config] hub_url is not set; this host keeps its own lists");
    }
    let doc = fetch(&cfg.shared_config, Duration::from_secs(10))?;
    let to = doc.version.clone();
    write_cache(
        &cache_path(cfg),
        &Cache {
            hub_url: cfg.shared_config.hub_url.clone(),
            fetched: crate::rfc3339::secs(Timestamp::now()),
            config: doc,
        },
    )?;
    let from = cfg.shared_applied.as_ref().map(|a| a.version.clone());
    Ok(if from.as_deref() == Some(to.as_str()) {
        Pulled::Unchanged(to)
    } else {
        Pulled::Updated { from, to }
    })
}

// --------------------------------------------------------- worker: overlay

/// What the overlay did to this host's config, and where the host cannot
/// follow the shared lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub version: String,
    pub revision: u64,
    /// RFC 3339 time the applied document was last pulled.
    pub fetched: String,
    pub classes: usize,
    pub repos: usize,
    /// Providers a shared class list names that this host has no `[[provider]]` for.
    pub missing_providers: Vec<String>,
    /// Local `[labels.<name>]` lists that differed and were replaced.
    pub overridden_classes: Vec<String>,
    /// Local class lists the hub does not have (kept as they are).
    pub local_only_classes: Vec<String>,
    /// Shared repos with no enabled `[[repo]]` (checkout path) on this host.
    pub missing_repos: Vec<String>,
    /// Local GitHub repos the hub does not list (kept as they are).
    pub local_only_repos: Vec<String>,
    /// Same GitHub repo under another `[[repo]] name` here.
    pub renamed_repos: Vec<String>,
    pub notes: Vec<String>,
}

impl Applied {
    /// One line per thing an operator should look at. Empty = follows fully.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut list = |what: &str, v: &[String]| {
            if !v.is_empty() {
                out.push(format!("{what}: {}", v.join(", ")));
            }
        };
        list("no [[provider]] here for", &self.missing_providers);
        list("no [[repo]] checkout here for", &self.missing_repos);
        list("local-only class list", &self.local_only_classes);
        list("local-only repo", &self.local_only_repos);
        list("repo name differs", &self.renamed_repos);
        out.extend(self.notes.iter().cloned());
        out
    }
}

fn label_family(label: &str) -> String {
    let mut v = vec![label.to_string()];
    v.extend(
        crate::hub_config::LANES
            .iter()
            .map(|l| format!("{label}:{l}")),
    );
    v.join(",")
}

/// Lay the hub's lists over `cfg`. Sets only: class `providers` / `strict` /
/// `priority`, and on a `[[repo]]` matched by GitHub slug its `notify_agent`
/// and (when `[shared_config] worker` names this host) its label list.
/// Never touches paths, slots, providers themselves, tokens or names.
pub fn overlay(cfg: &mut Config, doc: &Published, fetched: &str) -> Applied {
    let mut a = Applied {
        version: doc.version.clone(),
        revision: doc.revision,
        fetched: fetched.to_string(),
        classes: doc.classes.len(),
        repos: doc.repos.len(),
        ..Applied::default()
    };
    for c in &doc.classes {
        for n in &c.providers {
            if cfg.provider(n).is_none() && !a.missing_providers.contains(n) {
                a.missing_providers.push(n.clone());
            }
        }
        let key = cfg
            .labels
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&c.name))
            .cloned();
        match key.and_then(|k| cfg.labels.get_mut(&k).map(|p| (k, p))) {
            Some((k, pol)) => {
                let had = pol.providers.as_ref().is_some_and(|v| !v.is_empty());
                let same = pol.providers.as_deref() == Some(c.providers.as_slice())
                    && pol.strict.unwrap_or(false) == c.strict
                    && pol.priority.unwrap_or(0) == c.priority;
                if had && !same {
                    a.overridden_classes.push(k);
                }
                pol.providers = Some(c.providers.clone());
                pol.strict = Some(c.strict);
                pol.priority = Some(c.priority);
            }
            None => {
                cfg.labels.insert(
                    c.name.clone(),
                    LabelPolicy {
                        providers: Some(c.providers.clone()),
                        strict: Some(c.strict),
                        priority: Some(c.priority),
                        ..LabelPolicy::default()
                    },
                );
            }
        }
    }
    for (name, pol) in &cfg.labels {
        let listed = pol.providers.as_ref().is_some_and(|v| !v.is_empty());
        if listed
            && !doc
                .classes
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(name))
        {
            a.local_only_classes.push(name.clone());
        }
    }

    let me = cfg.shared_config.worker.clone();
    let my_labels = doc
        .workers
        .iter()
        .find(|w| !me.is_empty() && w.name == me)
        .map(|w| label_family(&w.label));
    if !me.is_empty() && my_labels.is_none() {
        a.notes.push(format!(
            "[shared_config] worker {me:?} is not a [[worker]] on the hub; repo labels stay local"
        ));
    }
    let local = cfg.effective_repos();
    for r in &doc.repos {
        let same_repo = |g: &str| g.trim().eq_ignore_ascii_case(&r.github);
        if let Some(l) = cfg.repos.iter_mut().find(|l| same_repo(&l.github)) {
            if l.name != r.name {
                a.renamed_repos.push(format!(
                    "{} is {} here, {} on the hub",
                    r.github, l.name, r.name
                ));
            }
            l.notify_agent = r.notify_agent.clone();
            if let Some(labels) = &my_labels {
                l.label = labels.clone();
            }
            if !l.enabled {
                a.missing_repos
                    .push(format!("{} ({}, disabled here)", r.name, r.github));
            }
        } else if !local.iter().any(|l| l.shorthand && same_repo(&l.github)) {
            // The hub keeps this repo on other workers: no checkout expected here.
            let not_for_me = !me.is_empty() && !r.workers.is_empty() && !r.workers.contains(&me);
            if !not_for_me {
                a.missing_repos.push(format!("{} ({})", r.name, r.github));
            }
        }
    }
    for l in &local {
        let slug = l.github.trim();
        if !slug.is_empty()
            && !doc
                .repos
                .iter()
                .any(|r| r.github.eq_ignore_ascii_case(slug))
        {
            a.local_only_repos.push(l.name.clone());
        }
    }
    a
}

/// Called by `load_config`: apply the cached document of the hub this config
/// follows. No cache yet (first start, hub never reached) leaves the local
/// lists in place until the first pull.
pub fn apply_cached(cfg: &mut Config) {
    cfg.shared_applied = None;
    let Some(cache) = cached_for(cfg) else {
        return;
    };
    let applied = overlay(cfg, &cache.config, &cache.fetched);
    cfg.shared_applied = Some(applied);
}

// ---------------------------------------------------------- hub: drift

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftState {
    /// The hub's own process: always the shared lists.
    Local,
    InSync,
    /// Follows the hub but has another version (or none yet).
    Drift,
    /// Reachable, but keeps its own lists (no `[shared_config] hub_url`, or an older atr).
    NotFollowing,
    Unreachable,
    NotChecked,
}

impl DriftState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::InSync => "in sync",
            Self::Drift => "drift",
            Self::NotFollowing => "not following",
            Self::Unreachable => "unreachable",
            Self::NotChecked => "not checked",
        }
    }

    /// True when the worker's lists differ, or may differ, from the hub's.
    pub fn flagged(self) -> bool {
        matches!(self, Self::Drift | Self::NotFollowing)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drift {
    pub state: DriftState,
    /// The version the worker reports, if any.
    pub version: Option<String>,
    pub notes: Vec<String>,
}

impl Drift {
    fn plain(state: DriftState) -> Self {
        Self {
            state,
            version: None,
            notes: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state.as_str(),
            "flagged": self.state.flagged(),
            "version": self.version,
            "notes": self.notes,
        })
    }

    /// `in sync`, `DRIFT: has 1a2b3c4d5e6f (hub a1b2…); …`, `NOT FOLLOWING: …`.
    pub fn text(&self, hub_version: &str) -> String {
        let notes = if self.notes.is_empty() {
            String::new()
        } else {
            format!("; {}", self.notes.join("; "))
        };
        match self.state {
            DriftState::Drift => format!(
                "DRIFT: has {} (hub {hub_version}){notes}",
                self.version.as_deref().unwrap_or("nothing yet")
            ),
            DriftState::NotFollowing => {
                format!("NOT FOLLOWING: keeps its own lists{notes}")
            }
            s => format!("{}{notes}", s.as_str()),
        }
    }
}

/// Compare a worker's `/status` with the hub's version.
pub fn drift_of(hub_version: &str, status: Option<&Value>) -> Drift {
    let Some(status) = status else {
        return Drift::plain(DriftState::NotChecked);
    };
    let Some(block) = status.get("shared_config").filter(|b| b.is_object()) else {
        return Drift::plain(DriftState::NotFollowing);
    };
    let version = block
        .get("version")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let mut notes: Vec<String> = Vec::new();
    if block.get("mode").and_then(|m| m.as_str()) == Some("hub")
        && version.as_deref() != Some(hub_version)
    {
        notes.push("it serves its own shared config".into());
    }
    if let Some(e) = block
        .get("error")
        .and_then(|e| e.as_str())
        .filter(|e| !e.is_empty())
    {
        notes.push(format!("last pull failed: {e}"));
    }
    if let Some(list) = block.get("problems").and_then(|p| p.as_array()) {
        notes.extend(list.iter().filter_map(|p| p.as_str()).map(str::to_string));
    }
    let state = if version.as_deref() == Some(hub_version) {
        DriftState::InSync
    } else {
        DriftState::Drift
    };
    Drift {
        state,
        version,
        notes,
    }
}

// ------------------------------------------------------- per-process state

#[derive(Debug, Clone, Default)]
pub struct PullState {
    /// Last successful pull.
    pub ok: Option<Timestamp>,
    /// Why the last pull failed. Cleared by the next good one.
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
struct Seen {
    at: Timestamp,
    /// `None` = the worker did not answer.
    status: Option<Value>,
}

/// Lives in [`crate::app::Shared`]: the worker's pull result and what the hub
/// last saw on each worker's `/status`.
#[derive(Debug, Default)]
pub struct Runtime {
    pull: Mutex<PullState>,
    seen: Mutex<BTreeMap<String, Seen>>,
}

impl Runtime {
    pub fn pull_state(&self) -> PullState {
        crate::util::lock_or_recover(&self.pull).clone()
    }

    pub fn record_pull(&self, result: &Result<Pulled>) {
        let mut s = crate::util::lock_or_recover(&self.pull);
        match result {
            Ok(_) => {
                s.ok = Some(Timestamp::now());
                s.error = None;
            }
            Err(e) => s.error = Some(format!("{e:#}")),
        }
    }

    /// The hub read (or failed to read) a remote worker's `/status`. Only the
    /// `shared_config` block is kept.
    pub fn observe(&self, worker: &str, status: Option<&Value>) {
        let status = status.map(
            |s| json!({ "shared_config": s.get("shared_config").cloned().unwrap_or(Value::Null) }),
        );
        crate::util::lock_or_recover(&self.seen).insert(
            worker.to_string(),
            Seen {
                at: Timestamp::now(),
                status,
            },
        );
    }

    fn seen(&self, worker: &str) -> Option<Seen> {
        crate::util::lock_or_recover(&self.seen)
            .get(worker)
            .cloned()
    }
}

// ----------------------------------------------------------------- views

/// The `shared_config` field of `/status` and `dashboard.json`.
/// `null` on a host that neither serves nor follows. `serving` is true in the
/// process that answers HTTP: only that one counts a new version as a new
/// revision (a CLI read of an edited, not yet reloaded file must not).
pub fn status_json(cfg: &Config, db: &Db, rt: &Runtime, serving: bool) -> Value {
    if cfg.shared_config.serve {
        let mut doc = Published::from_config(cfg);
        stamp(db, &mut doc, serving);
        let workers: Vec<Value> = cfg
            .workers
            .iter()
            .filter(|w| w.enabled)
            .map(|w| {
                let (drift, seen) = if w.local {
                    (Drift::plain(DriftState::Local), None)
                } else {
                    match rt.seen(&w.name) {
                        None => (Drift::plain(DriftState::NotChecked), None),
                        Some(s) => (
                            match &s.status {
                                None => Drift::plain(DriftState::Unreachable),
                                Some(st) => drift_of(&doc.version, Some(st)),
                            },
                            Some(crate::rfc3339::secs(s.at)),
                        ),
                    }
                };
                let mut v = drift.to_json();
                v["name"] = json!(w.name);
                v["seen"] = json!(seen);
                v["line"] = json!(drift.text(&doc.version));
                v
            })
            .collect();
        let flagged = workers
            .iter()
            .filter(|w| w["flagged"].as_bool() == Some(true))
            .count();
        return json!({
            "mode": "hub",
            "version": doc.version,
            "revision": doc.revision,
            "updated": doc.updated,
            "label": doc.label(),
            "classes": doc.classes.iter().map(|c| json!({
                "name": c.name, "providers": c.providers, "strict": c.strict,
                "priority": c.priority, "line": c.line(),
            })).collect::<Vec<_>>(),
            "repos": doc.repos,
            "workers": workers,
            "flagged": flagged,
        });
    }
    if cfg.shared_config.follows() {
        let pull = rt.pull_state();
        let a = cfg.shared_applied.as_ref();
        return json!({
            "mode": "worker",
            "hub_url": cfg.shared_config.hub_url,
            "worker": cfg.shared_config.worker,
            "version": a.map(|a| a.version.clone()),
            "revision": a.map(|a| a.revision).unwrap_or(0),
            "label": a.map(|a| version_label(&a.version, a.revision)),
            "pulled": pull.ok.map(crate::rfc3339::secs).or_else(|| a.map(|a| a.fetched.clone())),
            "error": pull.error,
            "problems": a.map(|a| a.problems()).unwrap_or_default(),
        });
    }
    Value::Null
}

/// One line for `atr status` and the dashboard header. `None` when the
/// `shared_config` field is null.
pub fn status_line(v: &Value) -> Option<String> {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    match s("mode") {
        "hub" => {
            let flagged = v.get("flagged").and_then(|f| f.as_u64()).unwrap_or(0);
            let workers = v.get("workers").and_then(|w| w.as_array());
            let total = workers.map(|w| w.len()).unwrap_or(0);
            let names = |pred: &dyn Fn(&Value) -> bool| -> Vec<&str> {
                workers
                    .into_iter()
                    .flatten()
                    .filter(|w| pred(w))
                    .filter_map(|w| w["name"].as_str())
                    .collect()
            };
            let unchecked = names(&|w| w["state"] == "not checked").len();
            Some(format!(
                "shared config: {} (hub; {})",
                s("label"),
                if flagged > 0 {
                    format!(
                        "{flagged} of {total} worker(s) differ: {}",
                        names(&|w| w["flagged"].as_bool() == Some(true)).join(", ")
                    )
                } else if unchecked > 0 {
                    // The CLI, or the service before its first worker poll.
                    format!("{total} worker(s), not checked here; see `atr worker list`")
                } else {
                    format!("{total} worker(s), none differ")
                }
            ))
        }
        "worker" => {
            let mut line = match v.get("label").and_then(|l| l.as_str()) {
                Some(l) => format!("shared config: {l} from {}", s("hub_url")),
                None => format!("shared config: nothing pulled yet from {}", s("hub_url")),
            };
            if !s("error").is_empty() {
                line.push_str(&format!(" (last pull failed: {})", s("error")));
            }
            let problems = v.get("problems").and_then(|p| p.as_array());
            if let Some(n) = problems.map(|p| p.len()).filter(|n| *n > 0) {
                line.push_str(&format!("; {n} thing(s) to fix, see `atr config shared`"));
            }
            Some(line)
        }
        _ => None,
    }
}

fn lists_text(out: &mut String, doc: &Published) {
    out.push_str("class lists:\n");
    if doc.classes.is_empty() {
        out.push_str("  (none)\n");
    }
    for c in &doc.classes {
        out.push_str(&format!("  {}\n", c.line()));
    }
    out.push_str("repos:\n");
    if doc.repos.is_empty() {
        out.push_str("  (none)\n");
    }
    for r in &doc.repos {
        out.push_str(&format!(
            "  {}  {}{}{}\n",
            r.name,
            r.github,
            if r.notify_agent.is_empty() {
                String::new()
            } else {
                format!("  notify {}", r.notify_agent)
            },
            if r.workers.is_empty() {
                String::new()
            } else {
                format!("  workers {}", r.workers.join(","))
            }
        ));
    }
}

/// `atr config shared` and Telegram `/config shared`. `drifts` is one entry
/// per enabled `[[worker]]` on a hub (name, drift); ignored elsewhere.
pub fn text(cfg: &Config, db: Option<&Db>, drifts: &[(String, Drift)]) -> String {
    let tz = &cfg.display_timezone;
    if cfg.shared_config.serve {
        let mut doc = Published::from_config(cfg);
        if let Some(db) = db {
            stamp(db, &mut doc, false);
        }
        let mut out = format!("shared config {} (this host is the hub)\n", doc.label());
        if !doc.updated.is_empty() {
            out.push_str(&format!("changed: {}\n", tz.format_str(&doc.updated)));
        }
        if !cfg.hub.enabled {
            out.push_str("note: [hub] is off; workers can still pull these lists\n");
        }
        lists_text(&mut out, &doc);
        out.push_str("workers:\n");
        if drifts.is_empty() {
            out.push_str("  (no enabled [[worker]])\n");
        }
        for (name, d) in drifts {
            out.push_str(&format!("  {name}  {}\n", d.text(&doc.version)));
        }
        out.push_str(
            "edit: change [labels.<name>] providers or [[repo]] in this host's config \
             (`atr config class set|remove`, `atr repos add|rm`); workers pull the new version\n",
        );
        return out;
    }
    if cfg.shared_config.follows() {
        let hub = &cfg.shared_config.hub_url;
        let Some(cache) = cached_for(cfg) else {
            return format!(
                "shared config: nothing pulled yet from {hub}\nthis host still uses its own lists; run `atr config pull` to see why\n"
            );
        };
        let mut out = format!(
            "shared config {} from {hub}\npulled: {}\n",
            cache.config.label(),
            tz.format_str(&cache.fetched)
        );
        lists_text(&mut out, &cache.config);
        let problems = cfg
            .shared_applied
            .as_ref()
            .map(|a| a.problems())
            .unwrap_or_default();
        if problems.is_empty() {
            out.push_str("this host: follows all of it\n");
        } else {
            out.push_str("this host:\n");
            for p in problems {
                out.push_str(&format!("  {p}\n"));
            }
        }
        out.push_str("these lists are owned by the hub: edit them there, not here\n");
        return out;
    }
    "shared config: off (this host keeps its own class lists and repo list)\n\
     hub: set `[shared_config] serve = true`; worker: set `[shared_config] hub_url`\n"
        .to_string()
}

/// `atr config shared --json`.
pub fn cli_json(cfg: &Config, db: Option<&Db>, drifts: &[(String, Drift)]) -> Value {
    if cfg.shared_config.serve {
        let mut doc = Published::from_config(cfg);
        if let Some(db) = db {
            stamp(db, &mut doc, false);
        }
        let workers: Vec<Value> = drifts
            .iter()
            .map(|(name, d)| {
                let mut v = d.to_json();
                v["name"] = json!(name);
                v
            })
            .collect();
        let mut v = serde_json::to_value(&doc).unwrap_or(Value::Null);
        v["mode"] = json!("hub");
        v["workers"] = json!(workers);
        return v;
    }
    if cfg.shared_config.follows() {
        let cache = cached_for(cfg);
        return json!({
            "mode": "worker",
            "hub_url": cfg.shared_config.hub_url,
            "worker": cfg.shared_config.worker,
            "pulled": cache.as_ref().map(|c| c.fetched.clone()),
            "config": cache.map(|c| c.config),
            "problems": cfg.shared_applied.as_ref().map(|a| a.problems()).unwrap_or_default(),
        });
    }
    json!({"mode": "off"})
}

/// `atr config pull`: fetch now, store, and SIGHUP the service so it applies
/// a new version at once.
pub fn pull_cli(path: &Path) -> Result<String> {
    let cfg = crate::config::load_config(path)?;
    let mut out = match pull(&cfg)? {
        Pulled::Unchanged(v) => return Ok(format!("shared config {v}: already applied\n")),
        Pulled::Updated { from, to } => format!(
            "shared config {to} pulled from {} (was {})\n",
            cfg.shared_config.hub_url,
            from.as_deref().unwrap_or("nothing")
        ),
    };
    match crate::util::sighup_daemon_for(&cfg, path) {
        Ok(()) => out.push_str("sent SIGHUP to atr serve; the new lists are active\n"),
        Err(e) => out.push_str(&format!(
            "atr serve was not signalled ({e}); it applies the lists at its next start or poll\n"
        )),
    }
    Ok(out)
}

// ----------------------------------------------------------------- edits

fn refuse_on_follower(path: &Path) -> Result<Config> {
    let cfg = crate::config::load_config(path)?;
    if cfg.shared_config.follows() {
        bail!(
            "this host follows the hub's shared config ({}); edit the lists on the hub",
            cfg.shared_config.hub_url
        );
    }
    Ok(cfg)
}

fn class_text(t: Option<&toml_edit::Table>) -> String {
    let Some(t) = t else {
        return "(unset)".into();
    };
    let Some(list) = t.get("providers").and_then(|p| p.as_array()) else {
        return "(unset)".into();
    };
    let names: Vec<&str> = list.iter().filter_map(|v| v.as_str()).collect();
    if names.is_empty() {
        return "(unset)".into();
    }
    let strict = t.get("strict").and_then(|s| s.as_bool()).unwrap_or(false);
    format!(
        "{}{}",
        names.join(" > "),
        if strict { " (strict)" } else { "" }
    )
}

fn label_key(doc: &toml_edit::DocumentMut, name: &str) -> Option<String> {
    doc.get("labels")?
        .as_table()?
        .iter()
        .map(|(k, _)| k.to_string())
        .find(|k| k.eq_ignore_ascii_case(name))
}

/// The edited config text and the change, without writing. `providers`
/// empty = remove the class list (other `[labels.<name>]` keys stay).
fn edit_class(
    path: &Path,
    name: &str,
    providers: &[String],
    strict: Option<bool>,
) -> Result<(String, Change)> {
    refuse_on_follower(path)?;
    let name = name.trim();
    if name.is_empty() || name.contains(char::is_whitespace) || name.contains(',') {
        bail!("class label {name:?} must be one label name");
    }
    let mut doc = crate::config_edit::read_doc(path)?;
    let key = label_key(&doc, name).unwrap_or_else(|| name.to_string());
    let table = |doc: &toml_edit::DocumentMut| -> Option<toml_edit::Table> {
        doc.get("labels")?
            .as_table()?
            .get(&key)?
            .as_table()
            .cloned()
    };
    let old = class_text(table(&doc).as_ref());
    if providers.is_empty() {
        if old == "(unset)" {
            bail!("no class list for {name}");
        }
        if let Some(t) = doc["labels"][&key].as_table_mut() {
            for k in ["providers", "strict", "priority"] {
                t.remove(k);
            }
            if t.is_empty() {
                if let Some(labels) = doc["labels"].as_table_mut() {
                    labels.remove(&key);
                }
            }
        }
    } else {
        if doc.get("labels").and_then(|l| l.as_table()).is_none() {
            doc["labels"] = toml_edit::table();
            if let Some(t) = doc["labels"].as_table_mut() {
                t.set_implicit(true);
            }
        }
        if doc["labels"].get(&key).and_then(|l| l.as_table()).is_none() {
            doc["labels"][&key] = toml_edit::table();
        }
        let mut list = toml_edit::Array::new();
        for p in providers {
            list.push(p.trim());
        }
        doc["labels"][&key]["providers"] = toml_edit::value(list);
        if let Some(s) = strict {
            doc["labels"][&key]["strict"] = toml_edit::value(s);
        }
    }
    let text = doc.to_string();
    // Same validation the service applies: every name must be a [[provider]].
    crate::config::parse_config_toml(&text)?;
    let new = class_text(table(&doc).as_ref());
    Ok((
        text,
        Change {
            key: format!("class {key}"),
            old,
            new,
        },
    ))
}

pub fn preview_class(
    path: &Path,
    name: &str,
    providers: &[String],
    strict: Option<bool>,
) -> Result<Change> {
    edit_class(path, name, providers, strict).map(|(_, c)| c)
}

/// Set (or with no providers, remove) one class list in this host's config:
/// comments kept, `.bak` written, service SIGHUPed.
pub fn set_class(
    path: &Path,
    name: &str,
    providers: &[String],
    strict: Option<bool>,
) -> Result<Change> {
    let change = crate::config_edit::locked(path, || {
        let (text, change) = edit_class(path, name, providers, strict)?;
        crate::config_edit::backup_config(path)?;
        crate::config_edit::write_atomic(path, &text)?;
        Ok(change)
    })?;
    crate::config_edit::sighup_ok(path);
    Ok(change)
}

/// `claude,grok`, `claude > grok` or separate words, to a name list.
pub fn parse_provider_list(words: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in words {
        for n in w.split([',', '>']) {
            let n = n.trim();
            if !n.is_empty() && !out.iter().any(|x| x == n) {
                out.push(n.to_string());
            }
        }
    }
    out
}

/// Refuse a repo-list edit on a host that follows a hub.
pub fn ensure_editable(path: &Path) -> Result<()> {
    refuse_on_follower(path).map(|_| ())
}

// ------------------------------------------------------------- the loop

/// Worker side: pull on start, then every `poll_interval`; reload the config
/// when the hub's version is not the applied one. Idle on other hosts.
pub async fn pull_loop(shared: Arc<crate::app::Shared>) {
    loop {
        // Cheap idle check, so turning `hub_url` on with a SIGHUP is picked up soon.
        if !crate::util::read_or_recover(&shared.config)
            .shared_config
            .follows()
        {
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        let wait = cfg.shared_config.poll_interval;
        let result = tokio::task::spawn_blocking(move || pull(&cfg))
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("pull task failed: {e}")));
        shared.fleet.shared_cfg.record_pull(&result);
        match &result {
            Ok(Pulled::Unchanged(_)) => {}
            Ok(Pulled::Updated { from, to }) => match shared.reload() {
                Ok(_) => tracing::info!(
                    from = from.as_deref().unwrap_or("none"),
                    to = %to,
                    "shared config: applied the hub's new version"
                ),
                Err(e) => tracing::error!("shared config: reload failed: {e:#}"),
            },
            Err(e) => tracing::warn!("shared config: pull failed (keeping the last copy): {e:#}"),
        }
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests;
