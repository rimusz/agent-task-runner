//! `[hub]` and `[[worker]]` config: opt-in hub mode (see `docs/HUB.md`).
//!
//! With `[hub]` absent or `enabled = false` nothing here is read at runtime.

use crate::duration::parse_duration;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::Duration;

pub const LANES: [&str; 2] = ["ios", "android"];
/// Task classes; also the non-repo keys of `[hub.allowed_workers]`.
pub const CLASSES: [&str; 4] = ["coding", "proof", "research", "review"];
/// The two lanes of a review cycle (#356): a read-only CLI review and a
/// read-only agy review of the same pull request head.
pub const REVIEW_LANES: [&str; 2] = ["review-cli", "review-agy"];
pub const DEFAULT_INTAKE_LABEL: &str = "atr:go";
const DEFAULT_WINDOW: &str = "08:00-20:00";

fn default_true() -> bool {
    true
}

fn default_intake_labels() -> Vec<String> {
    vec![DEFAULT_INTAKE_LABEL.to_string()]
}

fn default_poll() -> String {
    "60s".into()
}

fn default_status_poll() -> String {
    "2m".into()
}

/// No default agent: a hub without `notify_agent` sends no end-wake (and
/// `atr doctor` says so).
fn default_notify_agent() -> String {
    String::new()
}

fn default_review_status_prefix() -> String {
    "atr".into()
}

/// `[hub]`.
#[derive(Debug, Clone, Deserialize)]
pub struct RawHub {
    #[serde(default)]
    pub enabled: bool,
    /// Labels the app team sets to ask for work. Default `["atr:go"]`.
    #[serde(default = "default_intake_labels")]
    pub intake_labels: Vec<String>,
    /// Intake labels whose issues are split into iOS/Android lanes.
    /// An intake label in neither list is a proof label.
    #[serde(default)]
    pub proof_labels: Vec<String>,
    /// Intake labels whose issues go whole to exactly one worker.
    #[serde(default)]
    pub coding_labels: Vec<String>,
    /// Intake labels that need a free research slot (light; not part of total).
    #[serde(default)]
    pub research_labels: Vec<String>,
    /// Added on a proof claim (same `gh issue edit`). Empty = do not add one.
    /// May also be an intake label; the claim keeps it, and the end of the
    /// cycle removes it.
    #[serde(default)]
    pub proof_class_label: String,
    /// Added on a coding claim (same `gh issue edit`). Empty = do not add one.
    /// May also be an intake label; the claim keeps it, and the end of the
    /// cycle removes it.
    #[serde(default)]
    pub coding_class_label: String,
    /// Added on a research claim. Empty = do not add one.
    #[serde(default)]
    pub research_class_label: String,
    /// Intake labels whose pull requests get a read-only CLI review and a
    /// read-only agy review (#356). Empty (the default) = no review kind.
    #[serde(default)]
    pub review_labels: Vec<String>,
    /// Added on a review claim. Empty = do not add one.
    #[serde(default)]
    pub review_class_label: String,
    /// GitHub login of a pull request author -> the Tincan agent that gets
    /// the end-wake of a review cycle on that author's pull request (#356).
    /// An author not listed gets `notify_agent`.
    #[serde(default)]
    pub author_agents: BTreeMap<String, String>,
    /// `[[repo]]` names the hub watches for intake. Empty = every enabled
    /// `[[repo]]` that has a GitHub slug.
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default = "default_poll")]
    pub poll_interval: String,
    #[serde(default = "default_status_poll")]
    pub status_poll_interval: String,
    /// Retry (local worker) or move (remote worker) a failed lane once.
    #[serde(default = "default_true")]
    pub retry_once: bool,
    /// The Tincan agent that gets the one end-wake per issue. Empty = no
    /// end-wake.
    #[serde(default = "default_notify_agent")]
    pub notify_agent: String,
    /// Owner part of the review lanes' commit status contexts:
    /// `<prefix>/review-cli`, `<prefix>/review-agy`. Default `atr`.
    #[serde(default = "default_review_status_prefix")]
    pub review_status_prefix: String,
    /// Reserved and unused. Workers push their reports over HTTP
    /// (`[hub_report]`, `src/hub/report.rs`), not over Tincan.
    #[serde(default)]
    pub listen_agent: String,
    /// Post a one-line `atr-hub: assigned ...` comment on the issue.
    #[serde(default)]
    pub audit_comment: bool,
    /// A remote worker must show a task for a claimed lane within this long,
    /// else the hub moves the lane to another worker. Default `3m`; `0` = off.
    #[serde(default = "default_ack_timeout")]
    pub ack_timeout: String,
    /// Max age of an open cycle before it closes as `expired`. Default `6h`; `0` = off.
    #[serde(default = "default_cycle_max_age")]
    pub cycle_max_age: String,
    /// Compute-aware placement: project each worker's load and memory after
    /// the task's estimated cost and skip workers that would go over their
    /// limits. Default on; workers that do not report compute are not checked.
    #[serde(default = "default_true")]
    pub placement: bool,
    /// Load per core a worker may reach after placement when its `/status`
    /// does not report its own `[host] max_load`. Default `0.85`.
    #[serde(default = "default_placement_max_load")]
    pub placement_max_load: f64,
    /// Worker names allowed per repo (GitHub slug `owner/repo`, or the
    /// `[[repo]]` name) or per class (`coding`, `proof`, `research`). A key
    /// that is absent allows every worker.
    #[serde(default)]
    pub allowed_workers: BTreeMap<String, Vec<String>>,
    /// Estimated cost of one task per class: `coding`, `proof`, `research`.
    #[serde(default)]
    pub cost: BTreeMap<String, RawCost>,
    /// Smart router inside the hub (#197): difficulty tier, multi-window quota,
    /// and host load.
    #[serde(default)]
    pub router: RawHubRouter,
    /// Hold workers that follow the hub's version (`[upgrade] follow_hub`):
    /// while true the hub hands out no upgrade slot (#418). For a release
    /// that must be rolled out by hand.
    #[serde(default)]
    pub upgrade_hold: bool,
    /// File with the key a worker's chat bot sends to `POST /hub/command`
    /// (`/drain`, `/undrain`, `/hosts` from a bot in another process).
    /// Empty = that route is off.
    #[serde(default)]
    pub command_token_file: String,
    /// Where the hub's chat bot runs the assistant, `/watch`'s diagnoses and
    /// the agent (#447 part 3): a `[[worker]]` name, `hub-host` for the
    /// worker on the hub's own host (a loopback `status_url`), or empty for
    /// one the hub picks and keeps.
    #[serde(default)]
    pub assistant_worker: String,
    /// Where chat turns go, in order (#525): `hub` (the worker on the hub's
    /// own host), `least_loaded`, or a `[[worker]]` name. Empty = today's
    /// behaviour (`assistant_worker`, else one worker the hub picks and keeps).
    #[serde(default)]
    pub assistant_hosts: Vec<String>,
    /// With `assistant_hosts` set: a turn still queued on a busy worker after
    /// this long moves to another one (`0` = never). Default `60s`.
    #[serde(default = "default_assistant_move_after")]
    pub assistant_move_after: String,
    /// Opt-in per-PR watch on the hub (#511): checks open pull requests for
    /// merge conflicts, red required checks and unresolved review threads,
    /// queues at most one same-branch coding fix per head SHA, and pings the
    /// repo owner when a labelled PR or issue goes quiet. Default off.
    #[serde(default)]
    pub pr_watch: bool,
    /// How often the hub runs the per-PR watch pass. Default `5m`.
    #[serde(default = "default_pr_watch_interval")]
    pub pr_watch_interval: String,
    /// How long an open, labelled PR or issue may sit without activity before
    /// one quiet ping goes to the repo owner. Default `120m`; `0` = off.
    #[serde(default = "default_pr_watch_quiet_after")]
    pub pr_watch_quiet_after: String,
    /// Maximum automatic same-branch fix tries per pull request before sending
    /// it back to the repo owner. Default `2`.
    #[serde(default = "default_pr_watch_max_tries")]
    pub pr_watch_max_tries: u32,
}

/// `[hub.router]`.
#[derive(Debug, Clone, Deserialize)]
pub struct RawHubRouter {
    /// `None` = follow `[hub] enabled` (on in hub mode, off otherwise).
    /// Explicit `true` enables smart routing even on a single host; `false`
    /// disables it in hub mode.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Provider name for the free Spark DeepSeek first tier (`easy` / monitoring).
    /// Default `"spark"`.
    #[serde(default = "default_spark_provider")]
    pub spark_provider: String,
    /// Default per-window quota threshold (`0.0..=1.0`) when a provider does
    /// not specify its own `skip_at`. Default `0.90`.
    #[serde(default = "default_router_quota_threshold")]
    pub quota_threshold: f64,
    /// Optional tier -> preferred provider order table. The router ONLY
    /// reorders within what the task's class list allows.
    #[serde(default)]
    pub tiers: RawTierTable,
    /// Extra issue/task labels classified as `easy` (added to built-in hints).
    #[serde(default)]
    pub easy_labels: Vec<String>,
    /// Extra issue/task labels classified as `normal`.
    #[serde(default)]
    pub normal_labels: Vec<String>,
    /// Extra issue/task labels classified as `hard`.
    #[serde(default)]
    pub hard_labels: Vec<String>,
}

/// `[hub.router.tiers]`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawTierTable {
    #[serde(default)]
    pub easy: Vec<String>,
    #[serde(default)]
    pub normal: Vec<String>,
    #[serde(default)]
    pub hard: Vec<String>,
}

fn default_spark_provider() -> String {
    "spark".into()
}

fn default_router_quota_threshold() -> f64 {
    0.90
}

impl Default for RawHubRouter {
    fn default() -> Self {
        Self {
            enabled: None,
            spark_provider: default_spark_provider(),
            quota_threshold: default_router_quota_threshold(),
            tiers: RawTierTable::default(),
            easy_labels: Vec::new(),
            normal_labels: Vec::new(),
            hard_labels: Vec::new(),
        }
    }
}

/// Parsed `[hub.router.tiers]` table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TierTable {
    pub easy: Vec<String>,
    pub normal: Vec<String>,
    pub hard: Vec<String>,
}

/// Parsed `[hub.router]` config.
#[derive(Debug, Clone, PartialEq)]
pub struct HubRouterConfig {
    pub enabled: Option<bool>,
    pub spark_provider: String,
    pub quota_threshold: f64,
    pub tiers: TierTable,
    pub easy_labels: Vec<String>,
    pub normal_labels: Vec<String>,
    pub hard_labels: Vec<String>,
}

impl Default for HubRouterConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            spark_provider: default_spark_provider(),
            quota_threshold: default_router_quota_threshold(),
            tiers: TierTable::default(),
            easy_labels: Vec::new(),
            normal_labels: Vec::new(),
            hard_labels: Vec::new(),
        }
    }
}

/// `[hub.cost.<class>]`.
#[derive(Debug, Clone, Deserialize)]
pub struct RawCost {
    /// Cores of 1-minute load one task adds.
    #[serde(default)]
    pub cores: Option<f64>,
    /// MiB of RAM one task uses.
    #[serde(default)]
    pub memory_mb: Option<u64>,
}

fn default_placement_max_load() -> f64 {
    0.85
}

/// Estimated resource cost of one task.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaskCost {
    pub cores: f64,
    pub memory_mb: u64,
}

/// Per-class costs. Defaults: coding 4 cores / 4096 MiB (cargo build plus an
/// agent CLI), proof 3 cores / 6144 MiB (simulator or emulator), research
/// 0.5 core / 512 MiB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaskCosts {
    pub coding: TaskCost,
    pub proof: TaskCost,
    pub research: TaskCost,
}

impl Default for TaskCosts {
    fn default() -> Self {
        Self {
            coding: TaskCost {
                cores: 4.0,
                memory_mb: 4096,
            },
            proof: TaskCost {
                cores: 3.0,
                memory_mb: 6144,
            },
            research: TaskCost {
                cores: 0.5,
                memory_mb: 512,
            },
        }
    }
}

impl TaskCosts {
    pub fn for_kind(&self, kind: &IntakeKind) -> TaskCost {
        match kind {
            IntakeKind::Coding => self.coding,
            IntakeKind::Proof => self.proof,
            // A review is a read-only agent turn: as light as research.
            IntakeKind::Research | IntakeKind::Review => self.research,
        }
    }

    /// Cost of a hub lane kind string (`coding`, `proof`, `research`,
    /// `review`).
    pub fn for_lane_kind(&self, kind: &str) -> TaskCost {
        match kind {
            "proof" => self.proof,
            "research" | "review" => self.research,
            _ => self.coding,
        }
    }
}

fn default_pr_watch_interval() -> String {
    "5m".into()
}

fn default_pr_watch_quiet_after() -> String {
    "120m".into()
}

fn default_pr_watch_max_tries() -> u32 {
    2
}

fn default_ack_timeout() -> String {
    "3m".into()
}

fn default_assistant_move_after() -> String {
    "60s".into()
}

fn default_cycle_max_age() -> String {
    "6h".into()
}

impl Default for RawHub {
    fn default() -> Self {
        Self {
            enabled: false,
            intake_labels: default_intake_labels(),
            proof_labels: Vec::new(),
            coding_labels: Vec::new(),
            research_labels: Vec::new(),
            proof_class_label: String::new(),
            coding_class_label: String::new(),
            research_class_label: String::new(),
            review_labels: Vec::new(),
            review_class_label: String::new(),
            author_agents: BTreeMap::new(),
            repos: Vec::new(),
            poll_interval: default_poll(),
            status_poll_interval: default_status_poll(),
            retry_once: true,
            notify_agent: default_notify_agent(),
            review_status_prefix: default_review_status_prefix(),
            listen_agent: String::new(),
            audit_comment: false,
            ack_timeout: default_ack_timeout(),
            cycle_max_age: default_cycle_max_age(),
            placement: true,
            placement_max_load: default_placement_max_load(),
            allowed_workers: BTreeMap::new(),
            cost: BTreeMap::new(),
            router: RawHubRouter::default(),
            upgrade_hold: false,
            command_token_file: String::new(),
            assistant_worker: String::new(),
            assistant_hosts: Vec::new(),
            assistant_move_after: default_assistant_move_after(),
            pr_watch: false,
            pr_watch_interval: default_pr_watch_interval(),
            pr_watch_quiet_after: default_pr_watch_quiet_after(),
            pr_watch_max_tries: default_pr_watch_max_tries(),
        }
    }
}

/// `[[worker]]`.
#[derive(Debug, Clone, Deserialize)]
pub struct RawWorker {
    pub name: String,
    /// `atr:<name>`; lane labels are `<label>:ios` and `<label>:android`.
    #[serde(default)]
    pub label: String,
    /// Tailnet `/status` URL (no token). Ignored for the local worker.
    #[serde(default)]
    pub status_url: String,
    /// This worker runs in the hub's own process (exactly one when the hub is on).
    #[serde(default)]
    pub local: bool,
    /// Subset of `["ios", "android"]`. Empty = both.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Soft preference (#663): a subset of the effective `capabilities`. A
    /// free worker that lists a platform here is ranked first for that
    /// platform's proof lane; when it is busy or offline any other eligible
    /// worker still takes the lane. Empty = no preference.
    #[serde(default)]
    pub preferred_capabilities: Vec<String>,
    /// False: a coding-only worker. It takes no `ios` or `android` proof
    /// lane, not even as a move target; coding, research and review are as
    /// before. `capabilities` must then be empty (#466).
    #[serde(default = "default_true")]
    pub proof: bool,
    #[serde(default)]
    pub daytime_only: bool,
    /// `HH:MM-HH:MM` in the display timezone. Empty = 08:00-20:00.
    #[serde(default)]
    pub window: String,
    /// Honour this worker's `runner_lock` from its `/status` (busy while held).
    #[serde(default)]
    pub runner_lock: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Take no new lanes, but keep polling `/status` so in-flight lanes finish.
    #[serde(default)]
    pub drain: bool,
    /// Operator hold. Same as `drain` for placement, and a daytime window or
    /// weekend rule does not clear it. Only `atr worker undrain` (or the chat
    /// command) does.
    #[serde(default)]
    pub hold: bool,
    /// Other names for this worker (`macbook` for the laptop). Unique.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// IANA zone for `window`. Empty = the hub's `display_timezone`.
    #[serde(default)]
    pub timezone: String,
    /// When false, Saturday and Sunday in UTC take no new lanes.
    #[serde(default = "default_true")]
    pub weekends: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntakeKind {
    Proof,
    Coding,
    Research,
    /// A pull request review: one read-only CLI lane and one read-only agy
    /// lane (`REVIEW_LANES`), light slots (#356).
    Review,
}

#[derive(Debug, Clone)]
pub struct HubConfig {
    pub enabled: bool,
    pub intake_labels: Vec<String>,
    pub proof_labels: Vec<String>,
    pub coding_labels: Vec<String>,
    pub research_labels: Vec<String>,
    /// Class label added when claiming a proof issue. Empty = off.
    /// May equal an intake label.
    pub proof_class_label: String,
    /// Class label added when claiming a coding issue. Empty = off.
    /// May equal an intake label.
    pub coding_class_label: String,
    /// Class label added when claiming a research issue. Empty = off.
    pub research_class_label: String,
    /// Intake labels of the review kind (#356). Empty = off.
    pub review_labels: Vec<String>,
    /// Class label added when claiming a review. Empty = off.
    pub review_class_label: String,
    /// `<prefix>/review-cli` and `<prefix>/review-agy` status contexts.
    pub review_status_prefix: String,
    /// Lowercase GitHub login -> Tincan agent for a review's end-wake.
    pub author_agents: BTreeMap<String, String>,
    pub repos: Vec<String>,
    pub poll_interval: Duration,
    pub status_poll_interval: Duration,
    pub retry_once: bool,
    pub notify_agent: String,
    pub listen_agent: String,
    pub audit_comment: bool,
    /// Zero = no ack deadline.
    pub ack_timeout: Duration,
    /// Zero = no max age for open cycles.
    pub cycle_max_age: Duration,
    /// Compute-aware placement on/off.
    pub placement: bool,
    /// Fallback per-core load limit for projection.
    pub placement_max_load: f64,
    /// Allowed worker names per repo slug or class name (lowercase keys). A
    /// key written as a `[[repo]]` name is re-keyed to that repo's slug at
    /// load ([`HubConfig::resolve_allowed_repo_names`]).
    pub allowed_workers: BTreeMap<String, Vec<String>>,
    pub costs: TaskCosts,
    /// Smart router config (`[hub.router]`).
    pub router: HubRouterConfig,
    /// `[hub] upgrade_hold`: no upgrade slot for following workers (#418).
    pub upgrade_hold: bool,
    /// `[hub] command_token_file`: key for `POST /hub/command`. `None` = off.
    pub command_token_file: Option<std::path::PathBuf>,
    /// `[hub] assistant_worker` (#447 part 3), trimmed. Empty = the hub picks.
    pub assistant_worker: String,
    /// `[hub] assistant_hosts` (#525): chat placement order, trimmed and
    /// checked. Empty = `assistant_worker` / the hub's kept pick.
    pub assistant_hosts: Vec<String>,
    /// `[hub] assistant_move_after` (#525). Zero = never move a queued turn.
    pub assistant_move_after: Duration,
    /// `[hub] pr_watch` (#511): default off. Per-repo `[[repo]] pr_watch`
    /// overrides this for individual repos.
    pub pr_watch: bool,
    /// `[hub] pr_watch_interval` (#511): default 5m.
    pub pr_watch_interval: Duration,
    /// `[hub] pr_watch_quiet_after` (#511): default 120m; zero = quiet ping off.
    pub pr_watch_quiet_after: Duration,
    /// `[hub] pr_watch_max_tries` (#511): default 2.
    pub pr_watch_max_tries: u32,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            intake_labels: default_intake_labels(),
            proof_labels: Vec::new(),
            coding_labels: Vec::new(),
            research_labels: Vec::new(),
            proof_class_label: String::new(),
            coding_class_label: String::new(),
            research_class_label: String::new(),
            review_labels: Vec::new(),
            review_class_label: String::new(),
            author_agents: BTreeMap::new(),
            repos: Vec::new(),
            poll_interval: Duration::from_secs(60),
            status_poll_interval: Duration::from_secs(120),
            retry_once: true,
            notify_agent: default_notify_agent(),
            review_status_prefix: default_review_status_prefix(),
            listen_agent: String::new(),
            audit_comment: false,
            ack_timeout: Duration::from_secs(180),
            cycle_max_age: Duration::from_secs(6 * 3600),
            placement: true,
            placement_max_load: default_placement_max_load(),
            allowed_workers: BTreeMap::new(),
            costs: TaskCosts::default(),
            router: HubRouterConfig::default(),
            upgrade_hold: false,
            command_token_file: None,
            assistant_worker: String::new(),
            assistant_hosts: Vec::new(),
            assistant_move_after: Duration::from_secs(60),
            pr_watch: false,
            pr_watch_interval: Duration::from_secs(5 * 60),
            pr_watch_quiet_after: Duration::from_secs(120 * 60),
            pr_watch_max_tries: default_pr_watch_max_tries(),
        }
    }
}

impl HubConfig {
    /// Review, research, then coding, when the label is listed there. Every
    /// other intake label is proof.
    pub fn kind_of(&self, label: &str) -> IntakeKind {
        if self.review_labels.iter().any(|l| l == label) {
            IntakeKind::Review
        } else if self.research_labels.iter().any(|l| l == label) {
            IntakeKind::Research
        } else if self.coding_labels.iter().any(|l| l == label) {
            IntakeKind::Coding
        } else {
            IntakeKind::Proof
        }
    }

    /// True when the smart router should run (explicit `[hub.router] enabled`,
    /// otherwise follows `[hub] enabled`).
    pub fn router_active(&self) -> bool {
        self.router.enabled.unwrap_or(self.enabled)
    }

    /// Worker names allowed for `repo` (GitHub slug) and class `kind`
    /// (`coding`/`proof`/`research`/`review`). `None` = every worker. A worker must be
    /// in both lists when both are set.
    pub fn allowed_for(&self, repo: &str, kind: &str) -> Option<Vec<String>> {
        let by_repo = self.allowed_workers.get(&repo.trim().to_ascii_lowercase());
        let by_kind = self.allowed_workers.get(&kind.to_ascii_lowercase());
        match (by_repo, by_kind) {
            (None, None) => None,
            (Some(a), None) | (None, Some(a)) => Some(a.clone()),
            (Some(a), Some(b)) => Some(a.iter().filter(|w| b.contains(w)).cloned().collect()),
        }
    }

    /// Re-key `[hub.allowed_workers]` entries written with a `[[repo]]` name
    /// to that repo's GitHub slug, which is what [`Self::allowed_for`] looks
    /// up. `repos` is `(name, slug)`. A class name is never read as a repo
    /// name. A name key and a slug key for the same repo combine the way repo
    /// and class lists do: a worker must be in both.
    pub fn resolve_allowed_repo_names(&mut self, repos: &[(String, String)]) {
        let names: Vec<String> = self
            .allowed_workers
            .keys()
            .filter(|k| !k.contains('/') && !CLASSES.contains(&k.as_str()))
            .cloned()
            .collect();
        for key in names {
            let Some(slug) = repos
                .iter()
                .find(|(name, slug)| name.eq_ignore_ascii_case(&key) && !slug.trim().is_empty())
                .map(|(_, slug)| slug.trim().to_ascii_lowercase())
            else {
                continue;
            };
            let Some(list) = self.allowed_workers.remove(&key) else {
                continue;
            };
            match self.allowed_workers.get_mut(&slug) {
                Some(have) => have.retain(|w| list.contains(w)),
                None => {
                    self.allowed_workers.insert(slug, list);
                }
            }
        }
    }
}

impl crate::config::Config {
    /// True when the hub routes this repo: the hub is on, the repo has a
    /// GitHub slug, and `[hub] repos` is empty or names it.
    pub fn hub_watches(&self, r: &crate::config::RepoEntry) -> bool {
        self.hub.enabled
            && !r.github.trim().is_empty()
            && (self.hub.repos.is_empty() || self.hub.repos.contains(&r.name))
    }

    /// True when the hub's per-PR watch (#511) is active on `r`: the hub
    /// watches `r` and `[[repo]] pr_watch` (or `[hub] pr_watch` when omitted)
    /// is true.
    pub fn hub_pr_watches(&self, r: &crate::config::RepoEntry) -> bool {
        self.hub_watches(r) && r.pr_watch.unwrap_or(self.hub.pr_watch)
    }

    /// True when at least one enabled hub repo has per-PR watch on (#511).
    pub fn hub_pr_watch_any(&self) -> bool {
        self.hub.enabled
            && self
                .enabled_watch_repos()
                .iter()
                .any(|r| self.hub_pr_watches(r))
    }

    /// The labels this host's own GitHub poller watches on `r`: its
    /// `[[repo]] label` list, minus the hub's intake labels when the hub
    /// routes that repo. Intake belongs to the hub there; the poller taking
    /// the same label would start the task on this host whatever the hub
    /// decided (and a kept class label would start it a second time).
    pub fn poll_labels(&self, r: &crate::config::RepoEntry) -> Vec<String> {
        let mut labels = r.labels();
        if self.hub_watches(r) {
            labels.retain(|l| {
                !self
                    .hub
                    .intake_labels
                    .iter()
                    .any(|i| i.eq_ignore_ascii_case(l))
            });
        }
        labels
    }

    /// `[hub.allowed_workers]` as `(key, workers)` for display: repo keys show
    /// the slug as `[[repo]] github` spells it, class keys as they are.
    pub fn hub_allowed_lines(&self) -> Vec<(String, Vec<String>)> {
        let repos = self.effective_repos();
        self.hub
            .allowed_workers
            .iter()
            .map(|(k, v)| {
                let shown = repos
                    .iter()
                    .find(|r| r.github.eq_ignore_ascii_case(k))
                    .map(|r| r.github.clone())
                    .unwrap_or_else(|| k.clone());
                (shown, v.clone())
            })
            .collect()
    }

    /// What in `[hub.allowed_workers]` cannot work as written, one line each.
    /// Empty when the hub is off. A wrong key or name is not a load error (the
    /// service still starts), but it either leaves a repo open to every worker
    /// or makes its issues wait for ever, so `atr doctor` and `atr worker
    /// list` show these lines.
    pub fn hub_allowed_problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.hub.enabled {
            return out;
        }
        let repos = self.enabled_watch_repos();
        for (key, list) in &self.hub.allowed_workers {
            if !CLASSES.contains(&key.as_str()) {
                match repos.iter().find(|r| r.github.eq_ignore_ascii_case(key)) {
                    None => {
                        out.push(format!(
                            "{key:?} is no enabled [[repo]] name or GitHub slug, and no class ({}); the list is ignored",
                            CLASSES.join(", ")
                        ));
                        continue;
                    }
                    Some(r) if !self.hub_watches(r) => out.push(format!(
                        "{} is not in [hub] repos, so the hub does not route it and the list has no effect",
                        r.github
                    )),
                    Some(_) => {}
                }
            }
            for w in list {
                if !self.workers.iter().any(|x| &x.name == w) {
                    out.push(format!("{key}: {w:?} is not a [[worker]] name"));
                }
            }
            if !list
                .iter()
                .any(|w| self.workers.iter().any(|x| &x.name == w && x.enabled))
            {
                out.push(format!(
                    "{key}: no enabled worker in the list, so its issues wait until one is added"
                ));
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerEntry {
    pub name: String,
    pub label: String,
    pub status_url: String,
    pub local: bool,
    /// Normalised (`ios`, `android`). Empty only when `proof` is false.
    pub capabilities: Vec<String>,
    /// Normalised soft preference, a subset of `capabilities` (#663).
    pub preferred_capabilities: Vec<String>,
    /// False: takes no proof lane (`[[worker]] proof = false`, #466).
    pub proof: bool,
    pub daytime_only: bool,
    /// Minutes since local midnight, `[start, end)`. Wraps past midnight when start > end.
    pub window: Option<(u32, u32)>,
    pub window_raw: String,
    pub runner_lock: bool,
    pub enabled: bool,
    /// Drained: no new lanes; in-flight lanes are still followed.
    pub drain: bool,
    /// Operator hold. Not cleared by the daytime window or the weekend rule.
    pub hold: bool,
    pub aliases: Vec<String>,
    /// IANA name. Empty = the hub display timezone.
    pub timezone: String,
    /// False: no new lanes on Saturday or Sunday (UTC).
    pub weekends: bool,
}

impl WorkerEntry {
    /// #555: a remote worker whose `status_url` is plain `http://` to
    /// another host. The hub still reads it (a tailnet already encrypts),
    /// but warns: anyone on the path can change what the worker reports.
    pub fn plain_http_status(&self) -> bool {
        !self.local
            && !self.status_url.is_empty()
            && !crate::hub_command::safe_url(&self.status_url)
    }

    pub fn lane_label(&self, lane: &str) -> String {
        format!("{}:{lane}", self.label)
    }

    /// Every label this worker's poller watches.
    pub fn all_labels(&self) -> Vec<String> {
        let mut v = vec![self.label.clone()];
        v.extend(LANES.iter().map(|l| self.lane_label(l)));
        v
    }

    pub fn can(&self, lane: &str) -> bool {
        self.capabilities.iter().any(|c| c == lane)
    }

    /// The worker lists `lane` in `preferred_capabilities` (#663).
    pub fn prefers(&self, lane: &str) -> bool {
        self.preferred_capabilities.iter().any(|c| c == lane)
    }

    /// True when `drain` or the operator `hold` is set. A window does not
    /// clear a hold.
    pub fn held(&self) -> bool {
        self.drain || self.hold
    }

    /// Hour and minute of `now` in this worker's zone, or the hub display
    /// zone when `timezone` is empty.
    pub fn zone_hm(&self, now: jiff::Timestamp, display: &crate::tz::DisplayTz) -> (u32, u32) {
        if self.timezone.is_empty() {
            return display.hm(now);
        }
        match crate::tz::DisplayTz::parse(&self.timezone) {
            Ok(tz) => tz.hm(now),
            Err(_) => display.hm(now),
        }
    }

    /// Saturday and Sunday in UTC, when `weekends` is false.
    pub fn weekend_off(&self, now: jiff::Timestamp) -> bool {
        if self.weekends {
            return false;
        }
        let day = now.to_zoned_datetime(jiff::tz::TimeZone::UTC).weekday();
        matches!(
            day,
            jiff::civil::Weekday::Saturday | jiff::civil::Weekday::Sunday
        )
    }

    /// False outside the window of a `daytime_only` worker. `hm` is the
    /// current (hour, minute) in the worker's zone (the display timezone
    /// when `timezone` is empty).
    pub fn in_window(&self, hm: (u32, u32)) -> bool {
        if !self.daytime_only {
            return true;
        }
        let Some((start, end)) = self.window else {
            return true;
        };
        let now = hm.0 * 60 + hm.1;
        if start <= end {
            now >= start && now < end
        } else {
            now >= start || now < end
        }
    }
}

/// The worker `name` names, by its `name` or one alias. Case does not matter.
pub fn find_worker<'a>(workers: &'a [WorkerEntry], name: &str) -> Result<&'a WorkerEntry> {
    let n = name.trim();
    if n.is_empty() {
        bail!("worker name is empty");
    }
    let hits: Vec<_> = workers
        .iter()
        .filter(|w| {
            w.name.eq_ignore_ascii_case(n) || w.aliases.iter().any(|a| a.eq_ignore_ascii_case(n))
        })
        .collect();
    match hits.as_slice() {
        [w] => Ok(*w),
        [] => bail!("unknown worker {n}"),
        _ => bail!("{n} matches more than one worker"),
    }
}

/// `HH:MM-HH:MM` to minutes since midnight.
pub fn parse_window(raw: &str) -> Result<(u32, u32)> {
    let (a, b) = raw
        .trim()
        .split_once('-')
        .with_context(|| format!("window {raw:?} must look like 08:00-20:00"))?;
    let one = |s: &str| -> Result<u32> {
        let (h, m) = s
            .trim()
            .split_once(':')
            .with_context(|| format!("window time {s:?} must be HH:MM"))?;
        let h: u32 = h.parse().with_context(|| format!("window hour {h:?}"))?;
        let m: u32 = m.parse().with_context(|| format!("window minute {m:?}"))?;
        if h > 23 || m > 59 {
            bail!("window time {s:?} is out of range");
        }
        Ok(h * 60 + m)
    };
    let (s, e) = (one(a)?, one(b)?);
    if s == e {
        bail!("window {raw:?} is empty");
    }
    Ok((s, e))
}

/// `atr:<name>:ios` / `atr:<name>:android` (and the review lanes
/// `atr:<name>:review-cli` / `atr:<name>:review-agy`, #356) -> the lane.
/// Anything else (a plain `atr:<name>`, or a label outside the `atr:` scheme)
/// is not a lane label.
pub fn lane_of_label(label: &str) -> Option<&'static str> {
    let l = label.trim().to_ascii_lowercase();
    let rest = l.strip_prefix("atr:")?;
    let (name, lane) = rest.split_once(':')?;
    if name.is_empty() {
        return None;
    }
    LANES
        .iter()
        .chain(REVIEW_LANES.iter())
        .copied()
        .find(|x| *x == lane)
}

/// True for `review-cli` / `review-agy`.
pub fn is_review_lane(lane: &str) -> bool {
    REVIEW_LANES.contains(&lane)
}

/// The review lane a task key ends with (`app-repo-5-review-cli`).
pub fn review_lane_of_key(key: &str) -> Option<&'static str> {
    REVIEW_LANES
        .iter()
        .copied()
        .find(|l| key.len() > l.len() + 1 && key.ends_with(&format!("-{l}")))
}

/// The review lane of a worker task (#356): its key ends with the lane and
/// it carries that lane's [`review_lane_task_label`]. Only a task the worker
/// made from an `atr:<worker>:review-cli|review-agy` label has both.
pub fn review_lane_of_task(key: &str, labels: &str) -> Option<&'static str> {
    let lane = review_lane_of_key(key)?;
    let want = review_lane_task_label(lane);
    labels
        .split(',')
        .any(|l| l.trim().eq_ignore_ascii_case(&want))
        .then_some(lane)
}

/// The short name of a review lane in comments and statuses: `cli`, `agy`.
pub fn review_lane_short(lane: &str) -> &str {
    lane.strip_prefix("review-").unwrap_or(lane)
}

/// The label a review lane task carries on the worker beside the issue's own
/// labels, so `[labels."atr:review-cli"]` / `[labels."atr:review-agy"]` pick
/// each lane's provider (#356). It is never put on GitHub.
pub fn review_lane_task_label(lane: &str) -> String {
    format!("atr:{lane}")
}

/// Task key for one lane of an issue: `<base>-ios` / `<base>-android`.
pub fn lane_task_key(base: &str, lane: Option<&str>) -> String {
    match lane {
        Some(l) => format!("{base}-{l}"),
        None => base.to_string(),
    }
}

/// The lanes an issue asks of this worker. `watched` is the repo's label list,
/// `issue_labels` what the issue carries. Plain `atr:<worker>` (or any non-lane
/// label) gives `[None]`, exactly today's single task; lane labels give one
/// entry per lane (plus `None` when a plain label is there too).
pub fn lanes_for_issue(watched: &[String], issue_labels: &[&str]) -> Vec<Option<&'static str>> {
    let hit = |w: &String| issue_labels.iter().any(|l| l.eq_ignore_ascii_case(w));
    let mut plain = false;
    let mut lanes: Vec<&'static str> = Vec::new();
    for w in watched.iter().filter(|w| hit(w)) {
        match lane_of_label(w) {
            Some(l) => {
                if !lanes.contains(&l) {
                    lanes.push(l);
                }
            }
            None => plain = true,
        }
    }
    let mut out: Vec<Option<&'static str>> = Vec::new();
    if plain || lanes.is_empty() {
        out.push(None);
    }
    out.extend(lanes.into_iter().map(Some));
    out
}

/// The one prompt line a lane task gets. A review lane gets the read-only
/// review brief instead.
pub fn lane_prompt(lane: &str) -> String {
    if is_review_lane(lane) {
        return review_lane_prompt(lane);
    }
    format!(
        "Lane: run only the {lane} proof lane for this issue. Another worker may be running the other lane; do not run it."
    )
}

/// The first line a review lane's answer must start with.
pub const REVIEW_VERDICT_PREFIX: &str = "VERDICT:";

/// The brief of a review lane (#356): read-only, one verdict line, findings.
pub fn review_lane_prompt(lane: &str) -> String {
    let short = review_lane_short(lane);
    format!(
        "Lane: review only ({short} review lane). This worktree is checked out at the pull request head. \
         Review the pull request's changes against its base branch for correctness bugs, regressions and missing tests. \
         This lane is read-only: do not edit files, commit, push, create branches, open or edit pull requests, \
         change labels, or post comments; atr posts your answer as the review comment.\n\
         Start your answer with exactly one line `{REVIEW_VERDICT_PREFIX} PASS` (nothing that must change) or \
         `{REVIEW_VERDICT_PREFIX} CHANGES` (something must change), then list the findings, one per line, \
         each with the file and line it is about."
    )
}

/// A label worth putting on a GitHub issue: `atr:` prefix, no spaces or commas.
fn valid_label(l: &str) -> bool {
    l.len() > "atr:".len()
        && l.starts_with("atr:")
        && !l.contains(char::is_whitespace)
        && !l.contains(',')
}

fn norm_labels(raw: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in raw {
        let l = l.trim().to_string();
        if !l.is_empty() && !out.contains(&l) {
            out.push(l);
        }
    }
    out
}

pub fn parse_hub(raw: RawHub) -> Result<HubConfig> {
    let intake = norm_labels(&raw.intake_labels);
    if intake.is_empty() {
        bail!("[hub] intake_labels must not be empty");
    }
    for l in &intake {
        if !valid_label(l) {
            bail!("[hub] intake label {l:?} must start with `atr:` and have no spaces or commas");
        }
    }
    let proof = norm_labels(&raw.proof_labels);
    let coding = norm_labels(&raw.coding_labels);
    let research = norm_labels(&raw.research_labels);
    let review = norm_labels(&raw.review_labels);
    for l in proof.iter().chain(&coding).chain(&research).chain(&review) {
        if !intake.contains(l) {
            bail!(
                "[hub] {l:?} is in proof_labels/coding_labels/research_labels/review_labels but not in intake_labels"
            );
        }
    }
    if let Some(l) = review
        .iter()
        .find(|l| coding.contains(l) || proof.contains(l) || research.contains(l))
    {
        bail!("[hub] {l:?} is in review_labels and also a proof, coding or research label");
    }
    if let Some(l) = proof.iter().find(|l| coding.contains(l)) {
        bail!("[hub] {l:?} is both a proof label and a coding label");
    }
    if let Some(l) = research
        .iter()
        .find(|l| coding.contains(l) || proof.contains(l))
    {
        bail!("[hub] {l:?} is in research_labels and also a proof or coding label");
    }
    let proof_class = raw.proof_class_label.trim().to_string();
    let coding_class = raw.coding_class_label.trim().to_string();
    let research_class = raw.research_class_label.trim().to_string();
    let review_class = raw.review_class_label.trim().to_string();
    let review_status_prefix = match raw.review_status_prefix.trim() {
        "" => default_review_status_prefix(),
        p if p
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) =>
        {
            p.to_string()
        }
        p => bail!(
            "[hub] review_status_prefix {p:?} may hold only letters, digits, '.', '_' and '-'"
        ),
    };
    let mut author_agents = BTreeMap::new();
    for (login, agent) in &raw.author_agents {
        let login = login.trim().to_ascii_lowercase();
        if login.is_empty() {
            bail!("[hub] author_agents has an empty GitHub login");
        }
        let agent = crate::tincan::validate_agent(&format!("hub.author_agents.{login}"), agent)?;
        author_agents.insert(login, agent);
    }
    let poll = parse_duration(if raw.poll_interval.trim().is_empty() {
        "60s"
    } else {
        &raw.poll_interval
    })
    .context("[hub] poll_interval")?;
    let status_poll = parse_duration(if raw.status_poll_interval.trim().is_empty() {
        "2m"
    } else {
        &raw.status_poll_interval
    })
    .context("[hub] status_poll_interval")?;
    if poll < Duration::from_secs(5) || status_poll < Duration::from_secs(5) {
        bail!("[hub] poll_interval and status_poll_interval must be at least 5s");
    }
    let notify_agent = if raw.notify_agent.trim().is_empty() {
        default_notify_agent()
    } else {
        crate::tincan::validate_agent("hub.notify_agent", &raw.notify_agent)?
    };
    let listen_agent = if raw.listen_agent.trim().is_empty() {
        String::new()
    } else {
        crate::tincan::validate_agent("hub.listen_agent", &raw.listen_agent)?
    };
    let ack_raw = raw.ack_timeout.trim();
    let ack_timeout = if ack_raw.is_empty() {
        Duration::from_secs(180)
    } else if ack_raw == "0" {
        Duration::ZERO
    } else {
        parse_duration(ack_raw).context("[hub] ack_timeout")?
    };
    let assistant_hosts = parse_assistant_hosts(&raw.assistant_hosts)?;
    let move_raw = raw.assistant_move_after.trim();
    let assistant_move_after = if move_raw.is_empty() {
        Duration::from_secs(60)
    } else if move_raw == "0" {
        Duration::ZERO
    } else {
        parse_duration(move_raw).context("[hub] assistant_move_after")?
    };
    if !raw.placement_max_load.is_finite() || raw.placement_max_load < 0.0 {
        bail!(
            "[hub] placement_max_load {} must be a finite number >= 0",
            raw.placement_max_load
        );
    }
    let costs = parse_costs(&raw.cost)?;
    let router = parse_router(&raw.router)?;
    let allowed_workers: BTreeMap<String, Vec<String>> = raw
        .allowed_workers
        .iter()
        .map(|(k, v)| {
            (
                k.trim().to_ascii_lowercase(),
                v.iter()
                    .map(|w| w.trim().to_string())
                    .filter(|w| !w.is_empty())
                    .collect(),
            )
        })
        .collect();
    let cycle_max_raw = raw.cycle_max_age.trim();
    let cycle_max_age = if cycle_max_raw.is_empty() {
        Duration::from_secs(6 * 3600)
    } else if cycle_max_raw == "0" {
        Duration::ZERO
    } else {
        parse_duration(cycle_max_raw).context("[hub] cycle_max_age")?
    };
    let pr_watch_interval = parse_duration(if raw.pr_watch_interval.trim().is_empty() {
        "5m"
    } else {
        &raw.pr_watch_interval
    })
    .context("[hub] pr_watch_interval")?;
    if pr_watch_interval < Duration::from_secs(5) {
        bail!("[hub] pr_watch_interval must be at least 5s");
    }
    let quiet_raw = raw.pr_watch_quiet_after.trim();
    let pr_watch_quiet_after = if quiet_raw.is_empty() {
        Duration::from_secs(120 * 60)
    } else if quiet_raw == "0" {
        Duration::ZERO
    } else {
        parse_duration(quiet_raw).context("[hub] pr_watch_quiet_after")?
    };
    let pr_watch_max_tries = if raw.pr_watch_max_tries == 0 {
        bail!("[hub] pr_watch_max_tries must be at least 1");
    } else {
        raw.pr_watch_max_tries
    };
    Ok(HubConfig {
        enabled: raw.enabled,
        intake_labels: intake,
        proof_labels: proof,
        coding_labels: coding,
        research_labels: research,
        proof_class_label: proof_class,
        coding_class_label: coding_class,
        research_class_label: research_class,
        review_labels: review,
        review_class_label: review_class,
        review_status_prefix,
        author_agents,
        repos: raw
            .repos
            .iter()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .collect(),
        poll_interval: poll,
        status_poll_interval: status_poll,
        retry_once: raw.retry_once,
        notify_agent,
        listen_agent,
        audit_comment: raw.audit_comment,
        ack_timeout,
        cycle_max_age,
        placement: raw.placement,
        placement_max_load: raw.placement_max_load,
        allowed_workers,
        costs,
        router,
        upgrade_hold: raw.upgrade_hold,
        command_token_file: crate::hub_report::token_path(&raw.command_token_file),
        assistant_worker: raw.assistant_worker.trim().to_string(),
        assistant_hosts,
        assistant_move_after,
        pr_watch: raw.pr_watch,
        pr_watch_interval,
        pr_watch_quiet_after,
        pr_watch_max_tries,
    })
}

/// `[hub] assistant_hosts` entries (#525): `hub` (or `hub-host`),
/// `least_loaded` (or `least-loaded`), or a worker name; trimmed, the two
/// words in their one spelling, no empty entry and none twice.
fn parse_assistant_hosts(raw: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for e in raw {
        let e = e.trim();
        if e.is_empty() {
            bail!("[hub] assistant_hosts has an empty entry");
        }
        let e = match e.to_ascii_lowercase().as_str() {
            "hub" | "hub-host" | "hub_host" => crate::hub_chat::placement::HUB.to_string(),
            "least_loaded" | "least-loaded" => crate::hub_chat::placement::LEAST_LOADED.to_string(),
            _ => e.to_string(),
        };
        if out.contains(&e) {
            bail!("[hub] assistant_hosts lists {e:?} twice");
        }
        out.push(e);
    }
    Ok(out)
}

fn parse_router(raw: &RawHubRouter) -> Result<HubRouterConfig> {
    if !raw.quota_threshold.is_finite() || raw.quota_threshold <= 0.0 || raw.quota_threshold > 1.0 {
        bail!(
            "[hub.router] quota_threshold {} must be a finite number in (0, 1]",
            raw.quota_threshold
        );
    }
    let clean = |v: &[String]| -> Vec<String> {
        let mut out = Vec::new();
        for s in v {
            let s = s.trim().to_string();
            if !s.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&s)) {
                out.push(s);
            }
        }
        out
    };
    let spark_provider = raw.spark_provider.trim().to_string();
    Ok(HubRouterConfig {
        enabled: raw.enabled,
        spark_provider: if spark_provider.is_empty() {
            default_spark_provider()
        } else {
            spark_provider
        },
        quota_threshold: raw.quota_threshold,
        tiers: TierTable {
            easy: clean(&raw.tiers.easy),
            normal: clean(&raw.tiers.normal),
            hard: clean(&raw.tiers.hard),
        },
        easy_labels: clean(&raw.easy_labels),
        normal_labels: clean(&raw.normal_labels),
        hard_labels: clean(&raw.hard_labels),
    })
}

fn parse_costs(raw: &BTreeMap<String, RawCost>) -> Result<TaskCosts> {
    let mut costs = TaskCosts::default();
    for (k, c) in raw {
        let slot = match k.trim().to_ascii_lowercase().as_str() {
            "coding" => &mut costs.coding,
            "proof" => &mut costs.proof,
            "research" => &mut costs.research,
            other => bail!("[hub.cost] {other:?} must be coding, proof, or research"),
        };
        if let Some(cores) = c.cores {
            if !cores.is_finite() || cores < 0.0 {
                bail!("[hub.cost.{k}] cores {cores} must be a finite number >= 0");
            }
            slot.cores = cores;
        }
        if let Some(mb) = c.memory_mb {
            slot.memory_mb = mb;
        }
    }
    Ok(costs)
}

pub fn parse_workers(raw: Vec<RawWorker>, hub: &HubConfig) -> Result<Vec<WorkerEntry>> {
    let mut out: Vec<WorkerEntry> = Vec::new();
    for w in raw {
        let name = w.name.trim().to_string();
        if !crate::config::valid_repo_name(&name) {
            bail!("[[worker]] name {name:?} must be letters, digits, '-' or '_'");
        }
        if out.iter().any(|o| o.name == name) {
            bail!("duplicate [[worker]] name {name}");
        }
        let label = if w.label.trim().is_empty() {
            format!("atr:{name}")
        } else {
            w.label.trim().to_string()
        };
        if !valid_label(&label) {
            bail!("[[worker]] {name}: label {label:?} must start with `atr:` and have no spaces or commas");
        }
        let tail = label.trim_start_matches("atr:");
        if tail.contains(':') {
            bail!("[[worker]] {name}: label {label:?} must be `atr:<name>` (lane suffixes are added by the hub)");
        }
        if hub.intake_labels.contains(&label) {
            bail!("[[worker]] {name}: label {label:?} is a hub intake label; workers never watch intake");
        }
        if let Some(o) = out.iter().find(|o| o.label == label) {
            bail!(
                "[[worker]] {name}: label {label} is already used by worker {}",
                o.name
            );
        }
        let mut caps: Vec<String> = Vec::new();
        for c in &w.capabilities {
            let c = c.trim().to_ascii_lowercase();
            if c.is_empty() {
                continue;
            }
            if !LANES.contains(&c.as_str()) {
                bail!("[[worker]] {name}: capability {c:?} must be ios or android");
            }
            if !caps.contains(&c) {
                caps.push(c);
            }
        }
        if !w.proof {
            if !caps.is_empty() {
                bail!(
                    "[[worker]] {name}: proof = false takes no proof lanes, so leave capabilities out (it has {})",
                    caps.join(", ")
                );
            }
        } else if caps.is_empty() {
            caps = LANES.iter().map(|s| s.to_string()).collect();
        }
        let mut preferred: Vec<String> = Vec::new();
        for c in &w.preferred_capabilities {
            let c = c.trim().to_ascii_lowercase();
            if c.is_empty() {
                continue;
            }
            if !LANES.contains(&c.as_str()) {
                bail!("[[worker]] {name}: preferred capability {c:?} must be ios or android");
            }
            if !caps.contains(&c) {
                if caps.is_empty() {
                    bail!(
                        "[[worker]] {name}: preferred capability {c} needs a proof lane, but proof = false takes none"
                    );
                }
                bail!(
                    "[[worker]] {name}: preferred capability {c} is not in its capabilities ({})",
                    caps.join(", ")
                );
            }
            if !preferred.contains(&c) {
                preferred.push(c);
            }
        }
        let mut aliases = Vec::new();
        for a in &w.aliases {
            let a = a.trim().to_string();
            if a.is_empty() {
                continue;
            }
            if !crate::config::valid_repo_name(&a) {
                bail!("[[worker]] {name}: alias {a:?} must be letters, digits, '-' or '_'");
            }
            if a.eq_ignore_ascii_case(&name) {
                bail!("[[worker]] {name}: alias {a:?} is the worker's own name");
            }
            if aliases.iter().any(|e: &String| e.eq_ignore_ascii_case(&a)) {
                bail!("[[worker]] {name}: duplicate alias {a}");
            }
            if let Some(o) = out.iter().find(|o| {
                o.name.eq_ignore_ascii_case(&a)
                    || o.aliases.iter().any(|e| e.eq_ignore_ascii_case(&a))
            }) {
                bail!(
                    "[[worker]] {name}: alias {a} is already used by worker {}",
                    o.name
                );
            }
            aliases.push(a);
        }
        for o in &out {
            if aliases.iter().any(|a| a.eq_ignore_ascii_case(&o.name)) {
                bail!(
                    "[[worker]] {name}: alias {} is the name of worker {}",
                    aliases
                        .iter()
                        .find(|a| a.eq_ignore_ascii_case(&o.name))
                        .map(|s| s.as_str())
                        .unwrap_or(""),
                    o.name
                );
            }
        }
        let timezone = w.timezone.trim().to_string();
        if !timezone.is_empty() {
            crate::tz::DisplayTz::parse(&timezone)
                .with_context(|| format!("[[worker]] {name} timezone"))?;
        }
        let window_raw = w.window.trim().to_string();
        let window = if window_raw.is_empty() {
            if w.daytime_only {
                Some(parse_window(DEFAULT_WINDOW)?)
            } else {
                None
            }
        } else {
            Some(parse_window(&window_raw).with_context(|| format!("[[worker]] {name} window"))?)
        };
        let status_url = w.status_url.trim().to_string();
        if !status_url.is_empty()
            && !(status_url.starts_with("http://") || status_url.starts_with("https://"))
        {
            bail!("[[worker]] {name}: status_url must be http(s)://...");
        }
        out.push(WorkerEntry {
            name,
            label,
            status_url,
            local: w.local,
            capabilities: caps,
            preferred_capabilities: preferred,
            proof: w.proof,
            daytime_only: w.daytime_only,
            window,
            window_raw,
            runner_lock: w.runner_lock,
            enabled: w.enabled,
            drain: w.drain,
            hold: w.hold,
            aliases,
            timezone,
            weekends: w.weekends,
        });
    }
    for w in &out {
        for a in &w.aliases {
            if let Some(o) = out
                .iter()
                .find(|o| o.name != w.name && o.name.eq_ignore_ascii_case(a))
            {
                bail!(
                    "[[worker]] {}: alias {a} is the name of worker {}",
                    w.name,
                    o.name
                );
            }
            if let Some(o) = out
                .iter()
                .find(|o| o.name != w.name && o.aliases.iter().any(|e| e.eq_ignore_ascii_case(a)))
            {
                bail!(
                    "[[worker]] {}: alias {a} is already used by worker {}",
                    w.name,
                    o.name
                );
            }
        }
    }
    if hub.enabled {
        let active: Vec<&WorkerEntry> = out.iter().filter(|w| w.enabled).collect();
        let locals = active.iter().filter(|w| w.local).count();
        // A hub-only service (`atr serve --role hub`) runs no tasks itself, so
        // every worker is remote (zero local). Never more than one local.
        if locals > 1 || active.is_empty() {
            bail!(
                "[hub] enabled needs at least one enabled [[worker]] and at most one with local = true (found {} workers, {locals} local)",
                active.len()
            );
        }
        for w in &active {
            if !w.local && w.status_url.is_empty() {
                bail!(
                    "[[worker]] {}: status_url is required for a remote worker",
                    w.name
                );
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(text: &str) -> Result<crate::config::Config> {
        crate::config::parse_config_toml(text)
    }

    const BASE: &str = r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#;

    #[test]
    fn a_plain_http_status_url_to_another_host_is_flagged() {
        // #555: plain http to another host can be changed on the way.
        let c = cfg(&format!(
            "{BASE}[hub]\nenabled = true\n[[worker]]\nname = \"a\"\nstatus_url = \"http://10.0.0.2:7420/status\"\n[[worker]]\nname = \"b\"\nstatus_url = \"https://b.example/status\"\n[[worker]]\nname = \"c\"\nstatus_url = \"http://127.0.0.1:7420/status\"\n"
        ))
        .unwrap();
        let flagged: Vec<&str> = c
            .workers
            .iter()
            .filter(|w| w.plain_http_status())
            .map(|w| w.name.as_str())
            .collect();
        assert_eq!(flagged, vec!["a"]);
    }

    #[test]
    fn review_lane_labels_are_lanes_and_their_tasks_are_known_by_key_and_label() {
        assert_eq!(lane_of_label("atr:m1:review-cli"), Some("review-cli"));
        assert_eq!(lane_of_label("atr:m1:Review-AGY"), Some("review-agy"));
        assert_eq!(lane_of_label("atr:review-cli"), None);
        assert_eq!(
            review_lane_of_key("app-repo-5-review-agy"),
            Some("review-agy")
        );
        assert_eq!(review_lane_of_key("review-agy"), None);
        assert_eq!(
            review_lane_of_task("app-repo-5-review-cli", "atr:review-cli,atr:test"),
            Some("review-cli")
        );
        // The key alone is not enough: the worker put the lane label on it.
        assert_eq!(
            review_lane_of_task("app-repo-5-review-cli", "atr:test"),
            None
        );
        assert_eq!(review_lane_short("review-cli"), "cli");
        assert!(lane_prompt("review-agy").contains("agy review lane"));
        assert!(lane_prompt("ios").contains("ios proof lane"));
        assert_eq!(
            lanes_for_issue(
                &["atr:m1:review-cli".into(), "atr:m1:review-agy".into()],
                &["atr:m1:review-agy", "atr:m1:review-cli"]
            ),
            vec![Some("review-cli"), Some("review-agy")]
        );
    }

    #[test]
    fn lane_labels_give_lane_keys_and_plain_labels_keep_todays_key() {
        assert_eq!(lane_of_label("atr:m1:ios"), Some("ios"));
        assert_eq!(lane_of_label("atr:m1:Android"), Some("android"));
        assert_eq!(lane_of_label("atr:m1"), None);
        assert_eq!(lane_of_label("atr:m1:other"), None);
        assert_eq!(lane_of_label("for:atr"), None);
        assert_eq!(lane_of_label("foo:m1:ios"), None);
        assert_eq!(
            lane_task_key("app-team-337", Some("ios")),
            "app-team-337-ios"
        );
        assert_eq!(lane_task_key("app-team-337", None), "app-team-337");
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let watched = w(&["atr:m1", "atr:m1:ios", "atr:m1:android"]);
        assert_eq!(lanes_for_issue(&watched, &["atr:m1"]), vec![None]);
        assert_eq!(lanes_for_issue(&watched, &["bug"]), vec![None]);
        assert_eq!(
            lanes_for_issue(&watched, &["atr:m1:android"]),
            vec![Some("android")]
        );
        assert_eq!(
            lanes_for_issue(&watched, &["atr:m1:ios", "atr:m1:android"]),
            vec![Some("ios"), Some("android")]
        );
        assert_eq!(
            lanes_for_issue(&watched, &["atr:m1", "atr:m1:ios"]),
            vec![None, Some("ios")]
        );
        // Another worker's lane label is not watched here.
        assert_eq!(
            lanes_for_issue(&w(&["atr:m1"]), &["atr:mhost:ios"]),
            vec![None]
        );
        assert!(lane_prompt("ios").contains("only the ios proof lane"));
    }

    #[test]
    fn hub_absent_is_off_with_defaults() {
        let c = cfg(BASE).unwrap();
        assert!(!c.hub.enabled);
        assert_eq!(c.hub.intake_labels, vec!["atr:go"]);
        assert!(c.workers.is_empty());
        assert_eq!(c.hub.poll_interval, Duration::from_secs(60));
        assert_eq!(c.hub.status_poll_interval, Duration::from_secs(120));
        assert!(c.hub.retry_once);
        assert_eq!(c.hub.notify_agent, "");
        assert_eq!(c.hub.review_status_prefix, "atr");
        assert!(c.host.runner_lock_path.as_os_str().is_empty());
        assert_eq!(c.hub.kind_of("atr:go"), IntakeKind::Proof);
    }

    #[test]
    fn hub_and_workers_parse() {
        let c = cfg(&format!(
            r#"{BASE}
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
status_poll_interval = "90s"
audit_comment = true
[host]
runner_lock_path = "/tmp/x.lock"
[[worker]]
name = "mhost"
label = "atr:mhost"
local = true
[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
capabilities = ["android"]
runner_lock = true
daytime_only = true
window = "22:00-06:00"
"#
        ))
        .unwrap();
        assert!(c.hub.enabled && c.hub.audit_comment);
        assert_eq!(c.hub.kind_of("atr:code"), IntakeKind::Coding);
        assert_eq!(c.hub.kind_of("atr:go"), IntakeKind::Proof);
        assert_eq!(c.hub.status_poll_interval, Duration::from_secs(90));
        assert_eq!(c.workers.len(), 2);
        let m1 = &c.workers[1];
        assert_eq!(m1.label, "atr:m1", "label defaults to atr:<name>");
        assert_eq!(m1.capabilities, vec!["android"]);
        assert_eq!(m1.lane_label("android"), "atr:m1:android");
        assert_eq!(
            m1.all_labels(),
            vec!["atr:m1", "atr:m1:ios", "atr:m1:android"]
        );
        // Overnight window wraps midnight.
        assert!(m1.in_window((23, 0)));
        assert!(m1.in_window((5, 59)));
        assert!(!m1.in_window((12, 0)));
        assert_eq!(c.workers[0].capabilities, vec!["ios", "android"]);
        assert!(
            c.workers[0].in_window((3, 0)),
            "always in window unless daytime_only"
        );
        assert_eq!(c.host.runner_lock_path.to_str(), Some("/tmp/x.lock"));
    }

    /// #466: omitted and explicit empty `capabilities` both mean ios and
    /// android (unchanged); `proof = false` is the only coding-only switch.
    #[test]
    fn proof_lanes_per_worker_capabilities_and_opt_out() {
        let c = cfg(&format!(
            r#"{BASE}
[[worker]]
name = "omitted"
[[worker]]
name = "empty"
capabilities = []
[[worker]]
name = "ios-only"
capabilities = ["iOS"]
[[worker]]
name = "both"
capabilities = ["android", "ios", "android"]
[[worker]]
name = "coder"
proof = false
"#
        ))
        .unwrap();
        let caps = |i: usize| {
            let w = &c.workers[i];
            (w.proof, w.can("ios"), w.can("android"))
        };
        assert_eq!(caps(0), (true, true, true), "omitted = both");
        assert_eq!(caps(1), (true, true, true), "explicit empty = both");
        assert_eq!(caps(2), (true, true, false));
        assert_eq!(caps(3), (true, true, true));
        assert_eq!(c.workers[3].capabilities, vec!["android", "ios"]);
        assert_eq!(caps(4), (false, false, false), "proof = false");
        assert!(c.workers[4].capabilities.is_empty());

        let bad = |extra: &str| cfg(&format!("{BASE}\n{extra}")).unwrap_err().to_string();
        let e = bad("[[worker]]\nname = \"a\"\nproof = false\ncapabilities = [\"ios\"]\n");
        assert!(e.contains("proof = false") && e.contains("ios"), "{e}");
        assert!(bad("[[worker]]\nname = \"a\"\ncapabilities = [\"code\"]\n").contains("capability"));
        assert!(
            bad("[[worker]]\nname = \"a\"\nproof = false\ncapabilities = [\"code\"]\n")
                .contains("capability"),
            "an unknown value is still rejected first"
        );
    }

    /// #663: `preferred_capabilities` is optional, normalised like
    /// `capabilities`, and must be a known platform the worker can take.
    #[test]
    fn preferred_capabilities_parse_and_validate() {
        let c = cfg(&format!(
            r#"{BASE}
[[worker]]
name = "a"
preferred_capabilities = [" iOS ", "ios"]
[[worker]]
name = "b"
capabilities = ["ios", "android"]
preferred_capabilities = ["android"]
[[worker]]
name = "c"
"#
        ))
        .unwrap();
        assert_eq!(c.workers[0].preferred_capabilities, vec!["ios"]);
        assert!(c.workers[0].prefers("ios") && !c.workers[0].prefers("android"));
        assert_eq!(c.workers[1].preferred_capabilities, vec!["android"]);
        assert!(
            c.workers[2].preferred_capabilities.is_empty(),
            "unset = none"
        );

        let bad = |extra: &str| cfg(&format!("{BASE}\n{extra}")).unwrap_err().to_string();
        let e = bad("[[worker]]\nname = \"a\"\npreferred_capabilities = [\"mac\"]\n");
        assert!(
            e.contains("preferred capability") && e.contains("ios or android"),
            "{e}"
        );
        let e = bad(
            "[[worker]]\nname = \"a\"\ncapabilities = [\"android\"]\npreferred_capabilities = [\"ios\"]\n",
        );
        assert!(
            e.contains("not in its capabilities") && e.contains("android"),
            "{e}"
        );
        let e =
            bad("[[worker]]\nname = \"a\"\nproof = false\npreferred_capabilities = [\"ios\"]\n");
        assert!(e.contains("proof = false"), "{e}");
    }

    #[test]
    fn daytime_only_defaults_to_08_20() {
        let c = cfg(&format!(
            r#"{BASE}
[[worker]]
name = "rhost"
daytime_only = true
"#
        ))
        .unwrap();
        let w = &c.workers[0];
        assert!(w.in_window((9, 0)));
        assert!(!w.in_window((21, 0)));
        assert!(!w.in_window((7, 59)));
    }

    #[test]
    fn validation_rejects_bad_hub_and_worker_config() {
        let bad = |extra: &str| cfg(&format!("{BASE}\n{extra}")).unwrap_err().to_string();
        assert!(bad("[[worker]]\nname = \"a\"\n[[worker]]\nname = \"a\"\n").contains("duplicate"));
        assert!(
            bad("[[worker]]\nname = \"a\"\nlabel = \"atr:x\"\n[[worker]]\nname = \"b\"\nlabel = \"atr:x\"\n")
                .contains("already used")
        );
        assert!(bad("[[worker]]\nname = \"a\"\nlabel = \"go\"\n").contains("atr:"));
        assert!(bad("[[worker]]\nname = \"a\"\nlabel = \"atr:a:ios\"\n").contains("lane suffixes"));
        assert!(bad("[[worker]]\nname = \"a\"\nlabel = \"atr:go\"\n").contains("intake"));
        assert!(bad("[[worker]]\nname = \"a\"\ncapabilities = [\"mac\"]\n").contains("capability"));
        assert!(
            bad("[[worker]]\nname = \"a\"\ndaytime_only = true\nwindow = \"9-5\"\n")
                .contains("window")
        );
        assert!(bad("[[worker]]\nname = \"a\"\ntimezone = \"Not/AZone\"\n").contains("timezone"));
        assert!(
            bad("[[worker]]\nname = \"a\"\naliases = [\"b\"]\n[[worker]]\nname = \"b\"\n")
                .contains("alias")
        );
        assert!(bad("[hub]\nintake_labels = [\"go\"]\n").contains("atr:"));
        assert!(bad("[hub]\ncoding_labels = [\"atr:x\"]\n").contains("intake_labels"));
        // A class label may be an intake label. The claim keeps it, and the
        // end of the cycle removes it, so the load does not refuse the overlap.
        let overlap = cfg(&format!("{BASE}\n[hub]\nproof_class_label = \"atr:go\"\n")).unwrap();
        assert_eq!(overlap.hub.proof_class_label, "atr:go");
        let trimmed = cfg(&format!(
            "{BASE}\n[hub]\ncoding_class_label = \" ATR:GO \"\n"
        ))
        .unwrap();
        assert_eq!(trimmed.hub.coding_class_label, "ATR:GO");
        assert!(bad("[hub]\nenabled = true\n").contains("at least one enabled"));
        // Hub-only: every worker remote is fine.
        let hub_only = cfg(&format!(
            "{BASE}\n[hub]\nenabled = true\n[[worker]]\nname = \"a\"\nstatus_url = \"https://a/status\"\n"
        ))
        .unwrap();
        assert!(hub_only.workers.iter().all(|w| !w.local));
        assert!(
            bad("[hub]\nenabled = true\n[[worker]]\nname = \"a\"\nlocal = true\n[[worker]]\nname = \"b\"\nlocal = true\nstatus_url = \"https://b/status\"\n")
                .contains("at most one")
        );
        assert!(
            bad("[hub]\nenabled = true\n[[worker]]\nname = \"a\"\nlocal = true\n[[worker]]\nname = \"b\"\n")
                .contains("status_url")
        );
    }

    #[test]
    fn workers_are_not_validated_as_hub_when_hub_is_off() {
        // Hub off: a worker list without a local worker still loads.
        let c = cfg(&format!(
            "{BASE}\n[[worker]]\nname = \"a\"\nstatus_url = \"https://a/status\"\n"
        ))
        .unwrap();
        assert_eq!(c.workers.len(), 1);
    }

    const FLEET: &str = r#"
[[repo]]
name = "app-repo"
path = "/tmp/app-repo"
github = "ExampleOrg/app-repo"
label = "atr:mhost,atr:mhost:ios,atr:mhost:android,atr:go"
[[repo]]
name = "atr"
path = "/tmp/atr"
github = "rimusz/agent-task-runner"
label = "atr:code"
[[repo]]
name = "notes"
path = "/tmp/notes"
github = "rimusz/notes"
label = "atr:code"
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
[[worker]]
name = "rhost"
status_url = "https://rhost.example.ts.net/status"
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
"#;

    #[test]
    fn allowed_workers_take_repo_names_and_slugs() {
        let c = cfg(&format!(
            "{BASE}{FLEET}repos = [\"app-repo\", \"atr\"]\n[hub.allowed_workers]\natr = [\"rhost\"]\n\"ExampleOrg/app-repo\" = [\"mhost\", \"m1\"]\ncoding = [\"rhost\", \"m1\"]\n"
        ))
        .unwrap();
        // The `[[repo]]` name is re-keyed to the slug the hub looks up.
        assert_eq!(
            c.hub.allowed_for("rimusz/agent-task-runner", "coding"),
            Some(vec!["rhost".to_string()])
        );
        assert_eq!(
            c.hub.allowed_for("ExampleOrg/app-repo", "proof"),
            Some(vec!["mhost".to_string(), "m1".to_string()])
        );
        // Repo and class lists combine: both must allow.
        assert_eq!(
            c.hub.allowed_for("exampleorg/app-repo", "coding"),
            Some(vec!["m1".to_string()])
        );
        assert!(c.hub_allowed_problems().is_empty());
        assert_eq!(
            c.hub_allowed_lines(),
            vec![
                (
                    "coding".to_string(),
                    vec!["rhost".to_string(), "m1".to_string()]
                ),
                (
                    "ExampleOrg/app-repo".to_string(),
                    vec!["mhost".to_string(), "m1".to_string()]
                ),
                (
                    "rimusz/agent-task-runner".to_string(),
                    vec!["rhost".to_string()]
                ),
            ]
        );
        // A name key and a slug key for one repo: a worker must be in both.
        let both = cfg(&format!(
            "{BASE}{FLEET}[hub.allowed_workers]\natr = [\"rhost\", \"m1\"]\n\"rimusz/agent-task-runner\" = [\"rhost\"]\n"
        ))
        .unwrap();
        assert_eq!(
            both.hub.allowed_for("rimusz/agent-task-runner", "coding"),
            Some(vec!["rhost".to_string()])
        );
    }

    #[test]
    fn allowed_workers_problems_name_what_cannot_work() {
        let c = cfg(&format!(
            "{BASE}{FLEET}repos = [\"app-repo\"]\n[hub.allowed_workers]\natr = [\"rhost\"]\napprepo = [\"mhost\"]\napp-repo = [\"mhost\", \"m2\"]\nresearch = []\n"
        ))
        .unwrap();
        let p = c.hub_allowed_problems();
        // A typo in the key still loads, but is reported: it leaves the repo open.
        assert!(
            p.iter()
                .any(|l| l.contains("\"apprepo\"") && l.contains("ignored")),
            "{p:?}"
        );
        // The #216 live state: a list for a repo the hub does not route.
        assert!(
            p.iter()
                .any(|l| l.contains("rimusz/agent-task-runner is not in [hub] repos")),
            "{p:?}"
        );
        assert!(
            p.iter()
                .any(|l| l.contains("\"m2\" is not a [[worker]] name")),
            "{p:?}"
        );
        assert!(
            p.iter()
                .any(|l| l.starts_with("research: no enabled worker")),
            "{p:?}"
        );
        assert_eq!(p.len(), 4, "{p:?}");
        // Hub off: nothing to report.
        let mut off = c.clone();
        off.hub.enabled = false;
        assert!(off.hub_allowed_problems().is_empty());
    }

    #[test]
    fn the_local_poller_leaves_hub_intake_labels_of_a_hub_routed_repo_alone() {
        let c = cfg(&format!("{BASE}{FLEET}repos = [\"app-repo\", \"atr\"]\n")).unwrap();
        let repo = |n: &str| c.repo_by_name(n).unwrap();
        // Hub-routed: only this host's worker labels are polled.
        assert_eq!(
            c.poll_labels(&repo("app-repo")),
            vec!["atr:mhost", "atr:mhost:ios", "atr:mhost:android"]
        );
        // The hub host's direct `atr:code` poll of the atr repo is off once the
        // hub routes that repo.
        assert!(c.poll_labels(&repo("atr")).is_empty());
        // Not in [hub] repos: polled as before.
        assert!(!c.hub_watches(&repo("notes")));
        assert_eq!(c.poll_labels(&repo("notes")), vec!["atr:code"]);
        // Hub off: the label list is used as written.
        let mut off = c.clone();
        off.hub.enabled = false;
        assert_eq!(off.poll_labels(&repo("atr")), vec!["atr:code"]);
        assert_eq!(off.poll_labels(&repo("app-repo")).len(), 4);
    }

    #[test]
    fn cycle_max_age_defaults_parses_zero_and_rejects_invalid() {
        let def = cfg(BASE).unwrap();
        assert_eq!(def.hub.cycle_max_age, Duration::from_secs(6 * 3600));
        let custom = cfg(&format!("{BASE}\n[hub]\ncycle_max_age = \"30m\"\n")).unwrap();
        assert_eq!(custom.hub.cycle_max_age, Duration::from_secs(1800));
        let off = cfg(&format!("{BASE}\n[hub]\ncycle_max_age = \"0\"\n")).unwrap();
        assert_eq!(off.hub.cycle_max_age, Duration::ZERO);
        let err = cfg(&format!("{BASE}\n[hub]\ncycle_max_age = \"nope\"\n"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cycle_max_age"), "{err}");
    }

    #[test]
    fn router_config_defaults_parses_tiers_and_validates_threshold() {
        let def = cfg(BASE).unwrap();
        assert!(!def.hub.router_active());
        assert_eq!(def.hub.router.spark_provider, "spark");
        assert!((def.hub.router.quota_threshold - 0.90).abs() < 1e-9);
        assert!(def.hub.router.tiers.easy.is_empty());

        let custom = cfg(&format!(
            r#"{BASE}
[hub]
enabled = true
[hub.router]
spark_provider = "spark"
quota_threshold = 0.85
easy_labels = ["digest", "status-check"]
[hub.router.tiers]
easy = ["spark", "grok"]
normal = ["claude", "grok", "agy", "spark"]
hard = ["claude", "agy", "grok", "spark"]
[[worker]]
name = "mhost"
local = true
"#
        ))
        .unwrap();
        assert!(custom.hub.router_active());
        assert!((custom.hub.router.quota_threshold - 0.85).abs() < 1e-9);
        assert_eq!(custom.hub.router.tiers.easy, vec!["spark", "grok"]);
        assert_eq!(
            custom.hub.router.easy_labels,
            vec!["digest", "status-check"]
        );

        let off = cfg(&format!(
            r#"{BASE}
[hub]
enabled = true
[hub.router]
enabled = false
[[worker]]
name = "mhost"
local = true
"#
        ))
        .unwrap();
        assert!(!off.hub.router_active());

        let bad = cfg(&format!("{BASE}\n[hub.router]\nquota_threshold = 1.5\n"))
            .unwrap_err()
            .to_string();
        assert!(bad.contains("quota_threshold"), "{bad}");
    }
}
