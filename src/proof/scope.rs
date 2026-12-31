//! The app team proof-lane scope.
//!
//! One pass of the Dev Client suite (or of the scope file's `first_pass`
//! subset, #657), then [`DEFAULT_LOOP_COUNT`] loops of only the flows the
//! pull request touches. The suite and path map live in
//! `config/proof-scope.toml` (or a repo-local override). Coding tasks are
//! unchanged. A non-proof task that passes an explicit list stores it and
//! records [`NOTE_IGNORED`].

use crate::config::Config;
use crate::db::Task;
use serde::Deserialize;
use std::path::Path;
use std::sync::OnceLock;

/// Loops of the touched set after the single full-suite pass.
pub const DEFAULT_LOOP_COUNT: u32 = 5;

pub const NOTE_IGNORED: &str = "loop-flows ignored: not an app proof lane";
pub const NOTE_EXPLICIT: &str = "loop-flows explicit";
pub const NOTE_BODY: &str = "loop-flows from brief";
pub const NOTE_DERIVED_PREFIX: &str = "loop-flows derived from PR files: ";
pub const NOTE_FALLBACK_NO_PR: &str =
    "loop-flows fallback: all suite flows (no PR, no changed files)";
pub const NOTE_FALLBACK_NO_HIT: &str = "loop-flows fallback: all suite flows (no mapping hit)";
pub const NOTE_FALLBACK_UNKNOWN: &str = "loop-flows fallback: all suite flows (unknown repo)";
pub const NOTE_FALLBACK_GH: &str = "loop-flows fallback: all suite flows (could not list PR files)";
pub const NOTE_FALLBACK_EMPTY_DIFF: &str =
    "loop-flows fallback: all suite flows (no changed files)";
/// A diff of config or startup paths only (#504): the loops run the repo's
/// `[proof.repo.<name>] config_only_loop_flows`.
pub const NOTE_CONFIG_ONLY_PREFIX: &str = "loop-flows config-only diff: smoke subset ";
/// Added after [`NOTE_FALLBACK_NO_HIT`] when the scope file's
/// `fallback_loop_flows` replaces the whole suite (#657).
pub const NOTE_FALLBACK_LIST_PREFIX: &str = "; fallback_loop_flows used instead: ";
/// Added to the note when the task asks for a whole-suite first pass (#657):
/// a `proof-scope: full` brief line or the [`LABEL_FULL`] label.
pub const NOTE_FIRST_PASS_FULL: &str = "; first pass: whole suite (requested)";
/// The task label that asks for a whole-suite first pass.
pub const LABEL_FULL: &str = "proof-scope:full";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub loop_count: u32,
    pub suite: Vec<String>,
    pub repos: Vec<String>,
    pub rules: Vec<Rule>,
    /// First pass of a standard proof (#657). Empty = the whole suite.
    pub first_pass: Vec<String>,
    /// Loops of a diff that maps to no flow (#657). Empty = the whole suite.
    pub fallback_loop_flows: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub flow: String,
    pub globs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(test)]
pub struct Phase {
    pub name: String,
    pub flows: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub flows: String,
    pub note: String,
}

/// Changed-file input for [`resolve`]. Production fetch stays outside this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileList {
    /// No list and no pull request to list.
    Missing,
    /// Caller-supplied list, including an empty diff.
    Known(Vec<String>),
    /// A pull request was identified but its files could not be listed.
    Unreadable,
}

#[derive(Debug, Deserialize)]
struct RawScope {
    #[serde(default)]
    loop_count: u32,
    #[serde(default)]
    suite: Vec<String>,
    #[serde(default)]
    repos: Vec<String>,
    #[serde(default)]
    rule: Vec<RawRule>,
    #[serde(default)]
    first_pass: Vec<String>,
    #[serde(default)]
    fallback_loop_flows: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawRule {
    #[serde(default)]
    flow: String,
    #[serde(default)]
    globs: Vec<String>,
}

pub fn embedded_scope() -> Scope {
    static CELL: OnceLock<Scope> = OnceLock::new();
    CELL.get_or_init(|| {
        parse_scope(include_str!("../../config/proof-scope.toml"))
            .expect("built-in config/proof-scope.toml")
    })
    .clone()
}

pub fn parse_scope(text: &str) -> Result<Scope, String> {
    let raw: RawScope = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut suite = Vec::new();
    for id in raw.suite {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        if suite.iter().any(|s: &String| s.eq_ignore_ascii_case(id)) {
            continue;
        }
        suite.push(id.to_string());
    }
    let rules = raw
        .rule
        .into_iter()
        .filter_map(|r| {
            let flow = suite
                .iter()
                .find(|s| s.eq_ignore_ascii_case(r.flow.trim()))?
                .clone();
            let globs: Vec<String> = r
                .globs
                .into_iter()
                .map(|g| g.trim().to_string())
                .filter(|g| !g.is_empty())
                .collect();
            if globs.is_empty() {
                return None;
            }
            Some(Rule { flow, globs })
        })
        .collect();
    let repos = raw
        .repos
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let loop_count = if raw.loop_count == 0 {
        DEFAULT_LOOP_COUNT
    } else {
        raw.loop_count
    };
    let first_pass = suite_subset("first_pass", &raw.first_pass, &suite);
    let fallback_loop_flows = suite_subset("fallback_loop_flows", &raw.fallback_loop_flows, &suite);
    Ok(Scope {
        loop_count,
        suite,
        repos,
        rules,
        first_pass,
        fallback_loop_flows,
    })
}

/// The ids of `list` that are in `suite`, with the suite's spelling, in the
/// list's order and without duplicates. Unknown ids are logged and dropped,
/// so a list of only unknown ids is unset.
fn suite_subset(key: &str, list: &[String], suite: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in list {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        match suite.iter().find(|s| s.eq_ignore_ascii_case(token)) {
            Some(id) if !out.contains(id) => out.push(id.clone()),
            Some(_) => {}
            None => tracing::info!("proof scope {key}: {token} is not in the suite; ignored"),
        }
    }
    out
}

/// Repo-local override, else the built-in file. An unreadable or empty
/// override is logged and ignored.
/// The scope a repo without its own file uses: `[proof] scope_file` when it
/// parses with a non-empty suite, else the built-in example.
pub fn fallback_scope(scope_file: Option<&Path>) -> Scope {
    let Some(path) = scope_file else {
        return embedded_scope();
    };
    match std::fs::read_to_string(path) {
        Ok(text) => match parse_scope(&text) {
            Ok(scope) if !scope.suite.is_empty() => return scope,
            Ok(_) => {
                tracing::info!(path = %path.display(), "[proof] scope_file has an empty suite; using the built-in example")
            }
            Err(e) => tracing::info!(path = %path.display(), "[proof] scope_file ignored: {e}"),
        },
        Err(e) => tracing::info!(path = %path.display(), "[proof] scope_file unreadable: {e}"),
    }
    embedded_scope()
}

pub fn load_scope(repo: Option<&str>, scope_file: Option<&Path>) -> Scope {
    let embedded = fallback_scope(scope_file);
    let Some(repo) = repo.map(str::trim).filter(|s| !s.is_empty()) else {
        return embedded;
    };
    let root = Path::new(repo);
    if !root.is_dir() {
        return embedded;
    }
    for rel in [".atr/proof-scope.toml", "qa/e2e/proof-scope.toml"] {
        let path = root.join(rel);
        if !path.is_file() {
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => match parse_scope(&text) {
                Ok(scope) if !scope.suite.is_empty() => {
                    tracing::info!(path = %path.display(), "proof scope override");
                    return scope;
                }
                Ok(_) => {
                    tracing::info!(
                        path = %path.display(),
                        "proof scope override has an empty suite; using [proof] scope_file or the built-in map"
                    );
                }
                Err(e) => {
                    tracing::info!(path = %path.display(), "proof scope override ignored: {e}");
                }
            },
            Err(e) => {
                tracing::info!(path = %path.display(), "proof scope override unreadable: {e}");
            }
        }
    }
    embedded
}

#[cfg(test)]
pub fn phase_plan(suite: &[String], loop_flows: &[String], loop_count: u32) -> Vec<Phase> {
    let n = if loop_count == 0 {
        DEFAULT_LOOP_COUNT
    } else {
        loop_count
    };
    let mut out = vec![Phase {
        name: "full".into(),
        flows: suite.to_vec(),
    }];
    for i in 1..=n {
        out.push(Phase {
            name: format!("loop{i}"),
            flows: loop_flows.to_vec(),
        });
    }
    out
}

/// How many loops of the selected flows a proof lane runs (#504): `fast`
/// when one loop takes `minutes` minutes or less, else `slow`. `minutes == 0`
/// (or `slow >= fast`) is a fixed count of `fast`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopRule {
    pub fast: u32,
    pub slow: u32,
    pub minutes: u32,
}

impl LoopRule {
    /// `[proof] loop_count_fast` (else the scope's `loop_count`),
    /// `loop_count_slow` and `loop_minutes_threshold`.
    pub fn new(cfg: &crate::config::ProofConfig, scope: &Scope) -> LoopRule {
        let fast = if cfg.loop_count_fast > 0 {
            cfg.loop_count_fast
        } else if scope.loop_count > 0 {
            scope.loop_count
        } else {
            DEFAULT_LOOP_COUNT
        };
        let slow = if cfg.loop_count_slow == 0 {
            fast
        } else {
            cfg.loop_count_slow.min(fast)
        };
        LoopRule {
            fast,
            slow,
            minutes: cfg.loop_minutes_threshold,
        }
    }

    /// Always `n` loops.
    pub fn fixed(n: u32) -> LoopRule {
        let n = n.max(1);
        LoopRule {
            fast: n,
            slow: n,
            minutes: 0,
        }
    }

    /// The count does not depend on how long a loop takes.
    pub fn is_fixed(&self) -> bool {
        self.minutes == 0 || self.slow >= self.fast
    }

    /// The loop count for one loop that took `loop_minutes`.
    pub fn count_for(&self, loop_minutes: f64) -> u32 {
        if self.is_fixed() || loop_minutes <= f64::from(self.minutes) {
            self.fast
        } else {
            self.slow
        }
    }

    /// Whether `n` is a count this rule can give.
    pub fn allows(&self, n: u32) -> bool {
        n == self.fast || (!self.is_fixed() && n == self.slow)
    }
}

/// The flows of the first pass (#657): the scope's `first_pass`, or the
/// whole suite when it is unset or the task asked for the whole suite.
pub fn first_pass_flows(scope: &Scope, full_requested: bool) -> Vec<String> {
    if full_requested || scope.first_pass.is_empty() {
        scope.suite.clone()
    } else {
        scope.first_pass.clone()
    }
}

/// `## Proof scope`: one pass of `first_pass` (phase `full`), then the loops
/// of `loop_flows_csv`. A `first_pass` that is the whole suite (or empty) is
/// the whole-suite wording; a subset says which flows the verdict needs.
pub fn prompt_block(
    scope: &Scope,
    first_pass: &[String],
    loop_flows_csv: &str,
    rule: LoopRule,
) -> String {
    let suite = scope.suite.join(", ");
    // Every suite flow, in any order, is the whole suite.
    let subset = !first_pass.is_empty()
        && !scope
            .suite
            .iter()
            .all(|s| first_pass.iter().any(|f| f.eq_ignore_ascii_case(s)));
    let (first, phase_full, untouched) = if subset {
        let first = first_pass.join(", ");
        let phase_full = format!(
            "Phase full is one pass of the first-pass flows ({first}), not the whole suite ({suite}). \
             Do not run the other suite flows in it.\n"
        );
        (
            first,
            phase_full,
            "Untouched first-pass flows must pass the single first pass. \
             Suite flows outside the first pass and the loops are not required.\n",
        )
    } else {
        (
            suite.clone(),
            format!("Phase full is one pass of the whole suite ({suite}).\n"),
            "Untouched flows must pass the single full-suite run.\n",
        )
    };
    if rule.is_fixed() {
        let n = rule.fast;
        let flaky_hi = n.saturating_sub(1);
        return format!(
            "## Proof scope\n\
             Run these phases on this platform, in order. Do not rewrite the brief above.\n\
             - full: {first}\n\
             - loop1..loop{n}: {loop_flows_csv} each\n\
             {phase_full}\
             PASS only if loop1..loop{n} are {n}/{n} pass. 1–{flaky_hi}/{n} is FLAKY (not PASS). 0/{n} is FAIL.\n\
             {untouched}\
             Do not rerun the whole suite on each loop.\n\
             ATR_LOOP_FLOWS={loop_flows_csv}\n"
        );
    }
    let LoopRule {
        fast,
        slow,
        minutes,
    } = rule;
    format!(
        "## Proof scope\n\
         Run these phases on this platform, in order. Do not rewrite the brief above.\n\
         - full: {first}\n\
         - loop1..loopN: {loop_flows_csv} each, N = {fast} or {slow} (below)\n\
         {phase_full}\
         Loop count: take how long one loop of {loop_flows_csv} takes, from the time those flows took in phase full or from loop1. \
         {minutes} minutes or less: N = {fast}. More: N = {slow}. Decide before loop2 and keep N. \
         Say it in your final message as `LOOPS: N (one loop M min)`.\n\
         PASS only if loop1..loopN are N/N pass. Fewer passes but not 0 is FLAKY (not PASS). 0/N is FAIL.\n\
         {untouched}\
         Do not rerun the whole suite on each loop.\n\
         ATR_LOOP_FLOWS={loop_flows_csv}\n\
         ATR_LOOP_COUNT_FAST={fast} ATR_LOOP_COUNT_SLOW={slow} ATR_LOOP_MINUTES={minutes}\n"
    )
}

/// Trim, drop empty entries, keep order, drop duplicates (case-insensitive).
/// An explicit list that is empty after that, or that names an id outside
/// `suite`, is an error. Known ids are stored with the suite's spelling.
pub fn parse_loop_flows(raw: &str, suite: &[String]) -> Result<Vec<String>, String> {
    let mut unknown = Vec::new();
    let mut flows = Vec::new();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if let Some(id) = suite.iter().find(|s| s.eq_ignore_ascii_case(token)) {
            if !flows.iter().any(|f: &String| f == id) {
                flows.push(id.clone());
            }
        } else if !unknown
            .iter()
            .any(|u: &String| u.eq_ignore_ascii_case(token))
        {
            unknown.push(token.to_string());
        }
    }
    if !unknown.is_empty() {
        return Err(format!(
            "unknown loop-flows: {} (known: {})",
            unknown.join(","),
            suite.join(",")
        ));
    }
    if flows.is_empty() {
        return Err("loop-flows is empty".into());
    }
    Ok(flows)
}

/// First `loop-flows:` line (or the same key inside frontmatter). `Some("")`
/// means the field is present and empty.
pub fn body_loop_flows(body: &str) -> Option<String> {
    body_field(body, "loop-flows")
}

fn body_field(body: &str, key: &str) -> Option<String> {
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .unwrap_or(line)
            .trim();
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case(key) {
            continue;
        }
        let mut value = v.trim().to_string();
        if value.len() >= 2 {
            let bytes = value.as_bytes();
            let quote = bytes[0];
            if (quote == b'"' || quote == b'\'') && bytes[value.len() - 1] == quote {
                value = value[1..value.len() - 1].trim().to_string();
            }
        }
        return Some(value);
    }
    None
}

pub fn pr_from_labels(labels: &str) -> Option<u64> {
    for label in labels.split([',', ' ']) {
        let label = label.trim();
        if label.is_empty() {
            continue;
        }
        let Some(rest) = strip_prefix_ci(label, "pr-").or_else(|| strip_prefix_ci(label, "pr:"))
        else {
            continue;
        };
        if let Some(n) = parse_positive(rest) {
            return Some(n);
        }
    }
    None
}

pub fn pr_from_body(body: &str) -> Option<u64> {
    if let Some(v) = body_field(body, "pr") {
        if let Some(n) = parse_positive(v.trim().trim_start_matches('#')) {
            return Some(n);
        }
    }
    let bytes = body.as_bytes();
    let needle = b"/pull/";
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let start = i + needle.len();
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > start {
                if let Some(n) = std::str::from_utf8(&bytes[start..end])
                    .ok()
                    .and_then(parse_positive)
                {
                    return Some(n);
                }
            }
        }
        i += 1;
    }
    None
}

fn parse_positive(raw: &str) -> Option<u64> {
    let n: u64 = raw.trim().parse().ok()?;
    (n > 0).then_some(n)
}

/// `text` after `prefix`, ignoring ASCII case. `get`, not slicing: a label
/// such as `🐛` has no char boundary at the prefix length and is simply not
/// a match.
fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

pub fn repo_basename(repo: &str) -> String {
    let trimmed = repo.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return String::new();
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed)
        .to_string()
}

fn has_label(labels: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    labels
        .split(',')
        .any(|l| l.trim().eq_ignore_ascii_case(name))
}

fn has_proof_label(labels: &str, proof_class: &str) -> bool {
    has_label(labels, "proof")
        || has_label(labels, "atr:test")
        || has_label(labels, proof_class.trim())
}

fn has_coding_label(labels: &str, coding_class: &str) -> bool {
    has_label(labels, "atr:code") || has_label(labels, coding_class.trim())
}

/// App proof lane: a repo in `[proof] app_repos` (`app_repo`), a proof label,
/// and no coding class label. A `proof` label on any other repo is not this
/// lane.
pub fn app_proof_lane(app_repo: bool, labels: &str, proof_class: &str, coding_class: &str) -> bool {
    app_repo && has_proof_label(labels, proof_class) && !has_coding_label(labels, coding_class)
}

/// First matching glob wins per path. The union follows suite order.
/// Paths that match nothing are ignored.
pub fn derive(scope: &Scope, files: &[String]) -> Vec<String> {
    let mut hit = Vec::new();
    for file in files {
        let path = file.trim();
        if path.is_empty() {
            continue;
        }
        for rule in &scope.rules {
            if rule.globs.iter().any(|g| glob_match(g, path)) {
                if !hit.iter().any(|f: &String| f == &rule.flow) {
                    hit.push(rule.flow.clone());
                }
                break;
            }
        }
    }
    scope
        .suite
        .iter()
        .filter(|id| hit.iter().any(|h| h == *id))
        .cloned()
        .collect()
}

/// `[proof.repo.<name>]` `config_only_globs` and `config_only_loop_flows`.
#[derive(Debug, Clone, Copy)]
pub struct ConfigOnly<'a> {
    pub globs: &'a [String],
    pub flows: &'a [String],
}

/// Whether every changed path is a config or startup path: each one matches
/// a `globs` entry and no flow rule of `scope`. An empty list, or no globs,
/// is not config-only.
pub fn is_config_only(scope: &Scope, globs: &[String], files: &[String]) -> bool {
    let files: Vec<&str> = files
        .iter()
        .map(|f| f.trim())
        .filter(|f| !f.is_empty())
        .collect();
    if files.is_empty() || globs.iter().all(|g| g.trim().is_empty()) {
        return false;
    }
    files.iter().all(|path| {
        globs
            .iter()
            .any(|g| !g.trim().is_empty() && glob_match(g, path))
            && !scope
                .rules
                .iter()
                .any(|r| r.globs.iter().any(|g| glob_match(g, path)))
    })
}

/// The smoke subset for a config-only diff, `None` when `config_only` is
/// unset, the diff touches anything else, or the subset names a flow outside
/// the suite (logged).
fn config_only_flows(
    scope: &Scope,
    config_only: Option<ConfigOnly<'_>>,
    files: &[String],
) -> Option<Vec<String>> {
    let c = config_only?;
    if c.flows.is_empty() || !is_config_only(scope, c.globs, files) {
        return None;
    }
    match parse_loop_flows(&c.flows.join(","), &scope.suite) {
        Ok(flows) => Some(flows),
        Err(e) => {
            tracing::info!("[proof.repo] config_only_loop_flows ignored: {e}");
            None
        }
    }
}

pub struct ResolveIn<'a> {
    pub repo: &'a str,
    /// Other names of the checkout at `repo` (the GitHub slug and name of
    /// its `[[repo]]` entry), matched against the scope's `repos` like
    /// `[proof] app_repos` (#657).
    pub repo_names: &'a [String],
    /// Whether `repo` is in `[proof] app_repos`.
    pub app_repo: bool,
    pub labels: &'a str,
    pub body: &'a str,
    pub explicit: Option<&'a str>,
    pub files: FileList,
    pub proof_class_label: &'a str,
    pub coding_class_label: &'a str,
    pub scope: &'a Scope,
    /// The repo's config-only paths and smoke subset; `None` = unset.
    pub config_only: Option<ConfigOnly<'a>>,
}

pub fn resolve(input: ResolveIn<'_>) -> Result<Decision, String> {
    let suite = &input.scope.suite;
    let body_raw = if input.explicit.is_some() {
        None
    } else {
        body_loop_flows(input.body)
    };
    let provided = if let Some(raw) = input.explicit {
        Some(parse_loop_flows(raw, suite)?)
    } else if let Some(raw) = body_raw.as_deref() {
        Some(parse_loop_flows(raw, suite)?)
    } else {
        None
    };
    let lane = app_proof_lane(
        input.app_repo,
        input.labels,
        input.proof_class_label,
        input.coding_class_label,
    );
    if !lane {
        return Ok(match provided {
            Some(flows) => Decision {
                flows: flows.join(","),
                note: NOTE_IGNORED.into(),
            },
            None => Decision {
                flows: String::new(),
                note: String::new(),
            },
        });
    }
    let mut decision = lane_decision(&input, provided);
    if full_requested(input.labels, input.body) {
        decision.note.push_str(NOTE_FIRST_PASS_FULL);
    }
    Ok(decision)
}

/// Whether a task asks for a whole-suite first pass: the [`LABEL_FULL`]
/// label or a `proof-scope: full` line in its brief. The brief is the
/// trusted task text; pull request comments never reach it.
pub fn full_requested(labels: &str, body: &str) -> bool {
    has_label(labels, LABEL_FULL)
        || body_field(body, "proof-scope").is_some_and(|v| v.eq_ignore_ascii_case("full"))
}

/// Carry a whole-suite first-pass request from a task's previous note to a
/// new lane decision (a later `--loop-flows` replaces the note, #657).
pub fn keep_full_request(previous_note: &str, d: &mut Decision) {
    if previous_note.ends_with(NOTE_FIRST_PASS_FULL)
        && !d.note.is_empty()
        && d.note != NOTE_IGNORED
        && !d.note.ends_with(NOTE_FIRST_PASS_FULL)
    {
        d.note.push_str(NOTE_FIRST_PASS_FULL);
    }
}

/// Whether `repo` (a path, a GitHub slug or a name) is in `list`, ignoring
/// case: the match `[proof] app_repos` uses. An `owner/name` entry matches
/// only that GitHub slug; any other entry matches by the last part.
pub fn name_listed(list: &[String], repo: &str) -> bool {
    let name = repo_basename(repo);
    !name.is_empty()
        && list.iter().any(|r| {
            let r = r.trim();
            if is_slug(r) {
                repo.trim().eq_ignore_ascii_case(r)
            } else {
                repo_basename(r).eq_ignore_ascii_case(&name)
            }
        })
}

/// `owner/name`: one `/`, not a path.
fn is_slug(s: &str) -> bool {
    s.matches('/').count() == 1
        && !s.starts_with(['/', '.', '~'])
        && !s.ends_with('/')
        && !s.contains('\\')
}

fn lane_decision(input: &ResolveIn<'_>, provided: Option<Vec<String>>) -> Decision {
    if let Some(flows) = provided {
        let note = if input.explicit.is_some() {
            NOTE_EXPLICIT
        } else {
            NOTE_BODY
        };
        return Decision {
            flows: flows.join(","),
            note: note.into(),
        };
    }
    let repos = &input.scope.repos;
    let unknown = !repos.is_empty()
        && !std::iter::once(input.repo)
            .chain(input.repo_names.iter().map(String::as_str))
            .any(|r| name_listed(repos, r));
    if unknown {
        return fallback_all(input.scope, NOTE_FALLBACK_UNKNOWN);
    }
    match &input.files {
        FileList::Unreadable => fallback_all(input.scope, NOTE_FALLBACK_GH),
        FileList::Missing => fallback_all(input.scope, NOTE_FALLBACK_NO_PR),
        FileList::Known(files) if files.iter().all(|f| f.trim().is_empty()) => {
            fallback_all(input.scope, NOTE_FALLBACK_EMPTY_DIFF)
        }
        FileList::Known(files) => {
            if let Some(flows) = config_only_flows(input.scope, input.config_only, files) {
                return Decision {
                    flows: flows.join(","),
                    note: format!("{NOTE_CONFIG_ONLY_PREFIX}{}", flows.join(",")),
                };
            }
            let derived = derive(input.scope, files);
            if !derived.is_empty() {
                Decision {
                    flows: derived.join(","),
                    note: format!("{NOTE_DERIVED_PREFIX}{}", derived.join(",")),
                }
            } else if input.scope.fallback_loop_flows.is_empty() {
                fallback_all(input.scope, NOTE_FALLBACK_NO_HIT)
            } else {
                let flows = input.scope.fallback_loop_flows.join(",");
                Decision {
                    note: format!("{NOTE_FALLBACK_NO_HIT}{NOTE_FALLBACK_LIST_PREFIX}{flows}"),
                    flows,
                }
            }
        }
    }
}

fn fallback_all(scope: &Scope, note: &str) -> Decision {
    Decision {
        flows: scope.suite.join(","),
        note: note.into(),
    }
}

pub struct PrepareOpts<'a> {
    /// Task key, for the log lines only.
    pub key: &'a str,
    pub repo: &'a str,
    pub labels: &'a str,
    pub body: &'a str,
    pub issue: Option<i64>,
    pub explicit: Option<&'a str>,
    pub pr: Option<u64>,
    pub changed_files: Option<Vec<String>>,
    pub cfg: &'a Config,
    pub config_path: &'a Path,
}

/// Decide the stored list. Does not call `gh` when `changed_files` is `Some`,
/// when an explicit flag or brief field is present, or when the task is not a
/// app proof lane.
pub fn prepare(opts: PrepareOpts<'_>) -> Result<Decision, String> {
    let scope = load_scope(Some(opts.repo), opts.cfg.proof.scope_file.as_deref());
    let body_present = opts.explicit.is_none() && body_loop_flows(opts.body).is_some();
    let app_repo = opts.cfg.is_app_checkout(opts.repo);
    let lane = app_proof_lane(
        app_repo,
        opts.labels,
        &opts.cfg.hub.proof_class_label,
        &opts.cfg.hub.coding_class_label,
    );
    let files = if !lane || opts.explicit.is_some() || body_present {
        FileList::Missing
    } else if let Some(list) = opts.changed_files {
        FileList::Known(list)
    } else {
        match resolve_pr(opts.pr, opts.labels, opts.body, opts.issue) {
            None => FileList::Missing,
            Some(pr) => match github_slug(opts.cfg, opts.repo) {
                None => FileList::Unreadable,
                Some(slug) => match fetch_pr_files(opts.cfg, opts.config_path, &slug, pr) {
                    Ok(list) => FileList::Known(list),
                    Err(e) => {
                        tracing::info!(task = %opts.key, "loop-flows could not list PR files: {e}");
                        FileList::Unreadable
                    }
                },
            },
        }
    };
    let settings = opts.cfg.proof_repo_for(opts.repo);
    let names = opts.cfg.checkout_names(opts.repo);
    let decision = resolve(ResolveIn {
        repo: opts.repo,
        repo_names: &names,
        app_repo,
        labels: opts.labels,
        body: opts.body,
        explicit: opts.explicit,
        files,
        proof_class_label: &opts.cfg.hub.proof_class_label,
        coding_class_label: &opts.cfg.hub.coding_class_label,
        scope: &scope,
        config_only: settings.as_ref().map(|r| ConfigOnly {
            globs: &r.config_only_globs,
            flows: &r.config_only_loop_flows,
        }),
    })?;
    if !decision.note.is_empty() {
        tracing::info!(task = %opts.key, "{}", decision.note);
    }
    Ok(decision)
}

fn resolve_pr(pr: Option<u64>, labels: &str, body: &str, issue: Option<i64>) -> Option<u64> {
    if let Some(n) = pr.filter(|n| *n > 0) {
        return Some(n);
    }
    if let Some(n) = pr_from_labels(labels) {
        return Some(n);
    }
    if let Some(n) = pr_from_body(body) {
        return Some(n);
    }
    issue.filter(|n| *n > 0).map(|n| n as u64)
}

pub(crate) fn github_slug(cfg: &Config, repo: &str) -> Option<String> {
    let repo = repo.trim();
    if repo.is_empty() {
        return None;
    }
    let looks_slug = !repo.starts_with('/')
        && !repo.starts_with('.')
        && !repo.contains('\\')
        && repo.matches('/').count() == 1
        && !Path::new(repo).exists();
    if looks_slug {
        return Some(repo.to_string());
    }
    let task = Task {
        repo: Some(repo.to_string()),
        ..Task::default()
    };
    if let Some(entry) = cfg.repo_for_task(&task) {
        let github = entry.github.trim();
        if !github.is_empty() {
            return Some(github.to_string());
        }
    }
    if crate::config::paths_eq(&cfg.repo_path, Path::new(repo)) {
        let github = cfg.github.repo.trim();
        if !github.is_empty() {
            return Some(github.to_string());
        }
    }
    if let Some(entry) = cfg.resolve_repo_filter(repo) {
        let github = entry.github.trim();
        if !github.is_empty() {
            return Some(github.to_string());
        }
    }
    None
}

pub fn fetch_pr_files(
    cfg: &Config,
    config_path: &Path,
    slug: &str,
    pr: u64,
) -> Result<Vec<String>, String> {
    let cli = if cfg.github.cli.trim().is_empty() {
        "gh"
    } else {
        cfg.github.cli.trim()
    };
    let mut cmd = std::process::Command::new(cli);
    crate::gh_token::apply_std(&mut cmd, cfg, Some(config_path), Some(slug));
    let api = format!("repos/{slug}/pulls/{pr}/files");
    cmd.args(["api", &api, "--paginate", "--jq", ".[].filename"])
        .stdin(std::process::Stdio::null());
    let out = crate::util::output_within(&mut cmd, crate::util::GH_TIMEOUT)
        .map_err(|e| scrub(&e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(scrub(&err));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect())
}

fn scrub(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        let lower = word.to_ascii_lowercase();
        if lower.contains("ghp_") || lower.contains("github_pat_") || lower.contains("gho_") {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.len() >= 180 {
            out.truncate(180);
            break;
        }
    }
    if out.is_empty() {
        "could not list PR files".into()
    } else {
        out
    }
}

fn scope_active(task: &Task) -> bool {
    !task.loop_flows.trim().is_empty() && !task.loop_flows_note.starts_with("loop-flows ignored")
}

/// The `## Proof scope` block of an app proof lane. `fixed_loops` is a loop
/// count already decided for this head (a carried-over run, #504).
pub fn injection_for_task(cfg: &Config, task: &Task, fixed_loops: Option<u32>) -> Option<String> {
    if !scope_active(task) {
        return None;
    }
    let scope = load_scope(task.repo.as_deref(), cfg.proof.scope_file.as_deref());
    let rule = fixed_loops
        .map(LoopRule::fixed)
        .unwrap_or_else(|| LoopRule::new(&cfg.proof, &scope));
    let first = first_pass_flows(&scope, task_wants_full(task));
    Some(prompt_block(&scope, &first, task.loop_flows.trim(), rule))
}

/// A whole-suite first pass was asked for when the task was created (the
/// note records it) or the task carries the [`LABEL_FULL`] label.
fn task_wants_full(task: &Task) -> bool {
    task.loop_flows_note.ends_with(NOTE_FIRST_PASS_FULL) || has_label(&task.labels, LABEL_FULL)
}

/// Whether `task` is an app proof lane with a stored loop-flows list.
pub fn is_scoped(task: &Task) -> bool {
    scope_active(task)
}

/// `ATR_LOOP_FLOWS`, and the loop rule as `ATR_LOOP_COUNT_FAST`,
/// `ATR_LOOP_COUNT_SLOW` and `ATR_LOOP_MINUTES` when the count depends on a
/// loop's cost or was fixed by a carried-over run (`fixed_loops`), for an
/// app proof lane's CLI. Empty for any other task.
pub fn env_vars(
    cfg: &Config,
    task: &Task,
    fixed_loops: Option<u32>,
) -> Vec<(&'static str, String)> {
    if !scope_active(task) {
        return Vec::new();
    }
    let mut out = vec![("ATR_LOOP_FLOWS", task.loop_flows.trim().to_string())];
    let scope = load_scope(task.repo.as_deref(), cfg.proof.scope_file.as_deref());
    let rule = LoopRule::new(&cfg.proof, &scope);
    if let Some(n) = fixed_loops {
        out.push(("ATR_LOOP_COUNT_FAST", n.to_string()));
        out.push(("ATR_LOOP_COUNT_SLOW", n.to_string()));
        out.push(("ATR_LOOP_MINUTES", "0".into()));
    } else if !rule.is_fixed() {
        out.push(("ATR_LOOP_COUNT_FAST", rule.fast.to_string()));
        out.push(("ATR_LOOP_COUNT_SLOW", rule.slow.to_string()));
        out.push(("ATR_LOOP_MINUTES", rule.minutes.to_string()));
    }
    out
}

fn glob_match(pattern: &str, path: &str) -> bool {
    let pattern = normalize_path(pattern);
    let path = normalize_path(path);
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let text: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    segs(&pat, 0, &text, 0)
}

fn normalize_path(raw: &str) -> String {
    let raw = raw.replace('\\', "/");
    let raw = raw.trim().trim_start_matches("./");
    raw.to_ascii_lowercase()
}

fn segs(pat: &[&str], pi: usize, text: &[&str], ti: usize) -> bool {
    if pi == pat.len() {
        return ti == text.len();
    }
    if pat[pi] == "**" {
        if pi + 1 == pat.len() {
            return true;
        }
        let mut k = ti;
        loop {
            if segs(pat, pi + 1, text, k) {
                return true;
            }
            if k == text.len() {
                return false;
            }
            k += 1;
        }
    }
    if ti == text.len() {
        return false;
    }
    seg_match(pat[pi], text[ti]) && segs(pat, pi + 1, text, ti + 1)
}

fn seg_match(pat: &str, text: &str) -> bool {
    rec_seg(pat.as_bytes(), 0, text.as_bytes(), 0)
}

fn rec_seg(pat: &[u8], pi: usize, text: &[u8], ti: usize) -> bool {
    if pi == pat.len() {
        return ti == text.len();
    }
    if pat[pi] == b'*' {
        if rec_seg(pat, pi + 1, text, ti) {
            return true;
        }
        let mut k = ti;
        while k < text.len() {
            k += 1;
            if rec_seg(pat, pi + 1, text, k) {
                return true;
            }
        }
        return false;
    }
    if ti == text.len() {
        return false;
    }
    if pat[pi] == b'?' || pat[pi] == text[ti] {
        return rec_seg(pat, pi + 1, text, ti + 1);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn embedded() -> Scope {
        embedded_scope()
    }

    fn plain_cfg() -> Config {
        crate::config::parse_config_toml(
            "[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
        )
        .unwrap()
    }

    fn decide(
        repo: &str,
        labels: &str,
        body: &str,
        explicit: Option<&str>,
        files: FileList,
        custom: Option<&Scope>,
    ) -> Result<Decision, String> {
        let fallback;
        let scope = match custom {
            Some(s) => s,
            None => {
                fallback = embedded();
                &fallback
            }
        };
        resolve(ResolveIn {
            repo,
            repo_names: &[],
            app_repo: repo_basename(repo).eq_ignore_ascii_case("app-repo"),
            labels,
            body,
            explicit,
            files,
            proof_class_label: "",
            coding_class_label: "",
            scope,
            config_only: None,
        })
    }

    #[test]
    fn built_in_suite_is_data_not_a_hardcoded_length() {
        let s = embedded();
        assert!(s.suite.len() >= 2, "{}", s.suite.len());
        assert_eq!(s.loop_count, DEFAULT_LOOP_COUNT);
        assert_eq!(DEFAULT_LOOP_COUNT, 5);
        assert!(s.suite.iter().any(|id| id == "customer.smoke"));
        assert!(s.suite.iter().any(|id| id == "provider.smoke"));
        assert!(s.suite.iter().any(|id| id == "negative.mobile"));
        assert!(s.repos.is_empty(), "{:?}", s.repos);
    }

    #[test]
    fn flag_parse_trims_dedupes_and_rejects() {
        let suite = embedded().suite;
        assert_eq!(
            parse_loop_flows(" customer.smoke, customer.smoke , provider.smoke ", &suite).unwrap(),
            vec!["customer.smoke".to_string(), "provider.smoke".to_string()]
        );
        assert_eq!(
            parse_loop_flows("customer.smoke,, provider.smoke,", &suite).unwrap(),
            vec!["customer.smoke".to_string(), "provider.smoke".to_string()]
        );
        assert_eq!(
            parse_loop_flows("Provider.Smoke, customer.smoke", &suite).unwrap(),
            vec!["provider.smoke".to_string(), "customer.smoke".to_string()]
        );
        let empty = parse_loop_flows(" , , ", &suite).unwrap_err();
        assert_eq!(empty, "loop-flows is empty");
        let unknown = parse_loop_flows("customer.smoke,nope", &suite).unwrap_err();
        assert!(
            unknown.starts_with("unknown loop-flows: nope (known: "),
            "{unknown}"
        );
        assert!(unknown.contains("customer.smoke"));
    }

    #[test]
    fn body_field_and_flag_wins() {
        let body = "---\nloop-flows: \"provider.smoke\"\n---\n\nDo the thing\n";
        assert_eq!(body_loop_flows(body).as_deref(), Some("provider.smoke"));
        let plain = "Title\n\nloop-flows: customer.smoke, provider.smoke\n";
        assert_eq!(
            body_loop_flows(plain).as_deref(),
            Some("customer.smoke, provider.smoke")
        );
        assert_eq!(body_loop_flows("loop-flows:\n").as_deref(), Some(""));
        assert!(body_loop_flows("no field here").is_none());

        let flag = decide(
            "/src/app-repo",
            "proof",
            plain,
            Some("customer.smoke"),
            FileList::Known(vec!["mobile/src/components/provider/ProviderHome.js".into()]),
            None,
        )
        .unwrap();
        assert_eq!(flag.flows, "customer.smoke");
        assert_eq!(flag.note, NOTE_EXPLICIT);

        let from_body = decide(
            "/src/app-repo",
            "atr:test",
            plain,
            None,
            FileList::Known(vec!["mobile/src/components/provider/ProviderHome.js".into()]),
            None,
        )
        .unwrap();
        assert_eq!(from_body.flows, "customer.smoke,provider.smoke");
        assert_eq!(from_body.note, NOTE_BODY);
    }

    #[test]
    fn derivation_uses_suite_order_and_first_glob() {
        let files = vec![
            "mobile/src/components/provider/screens/ProviderHome.js".into(),
            "mobile/src/components/customer/CustomerHomePresentation.js".into(),
            "mobile/src/components/customer/CreateRequestFieldModal.js".into(),
            "mobile/src/components/customer/CustomerRequestForm.js".into(),
            "README.md".into(),
            "mobile/App.js".into(),
        ];
        let got = derive(&embedded(), &files);
        assert_eq!(
            got,
            vec![
                "customer.smoke".to_string(),
                "customer.create-request".to_string(),
                "customer.create-request-empty-field".to_string(),
                "provider.smoke".to_string(),
            ]
        );
        let decision = decide(
            "/src/app-repo",
            "proof",
            "prove it",
            None,
            FileList::Known(files),
            None,
        )
        .unwrap();
        assert_eq!(decision.flows, got.join(","));
        assert_eq!(
            decision.note,
            format!("{NOTE_DERIVED_PREFIX}{}", got.join(","))
        );
        let only_location = derive(
            &embedded(),
            &["mobile/src/components/customer/CreateRequestFieldModal.js".into()],
        );
        assert_eq!(
            only_location,
            vec!["customer.create-request-empty-field".to_string()]
        );
        // A path named after the flow stays off `customer.create-request`.
        for path in [
            "mobile/src/screens/create-request-empty-field.tsx",
            "mobile/src/components/customer/CreateRequestEmptyField.js",
            "qa/e2e/maestro/flows/customer/create-request-empty-field.yaml",
        ] {
            assert_eq!(
                derive(&embedded(), &[path.into()]),
                vec!["customer.create-request-empty-field".to_string()],
                "{path}"
            );
        }
        // Another customer flow file with `field` in its name is not claimed.
        assert!(derive(
            &embedded(),
            &["qa/e2e/maestro/flows/customer/account-fields.yaml".into()]
        )
        .iter()
        .all(|f| f != "customer.create-request-empty-field"));
    }

    #[test]
    fn explicit_list_is_not_overlaid_with_derivation() {
        let d = decide(
            "/src/app-repo",
            "proof",
            "loop-flows: provider.smoke\n",
            Some("customer.smoke"),
            FileList::Known(vec![
                "mobile/src/components/provider/ProviderHome.js".into(),
                "qa/e2e/maestro/flows/negative/recovery.yaml".into(),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(d.flows, "customer.smoke");
        assert_eq!(d.note, NOTE_EXPLICIT);
    }

    #[test]
    fn empty_derivation_falls_back_and_logs_a_reason() {
        let no_hit = decide(
            "/src/app-repo",
            "proof",
            "prove",
            None,
            FileList::Known(vec!["README.md".into(), "mobile/App.js".into()]),
            None,
        )
        .unwrap();
        assert_eq!(no_hit.note, NOTE_FALLBACK_NO_HIT);
        assert_eq!(no_hit.flows, embedded().suite.join(","));

        let no_pr = decide(
            "/src/app-repo",
            "proof",
            "prove",
            None,
            FileList::Missing,
            None,
        )
        .unwrap();
        assert_eq!(no_pr.note, NOTE_FALLBACK_NO_PR);
        assert_eq!(no_pr.flows, no_hit.flows);

        let empty_diff = decide(
            "/src/app-repo",
            "proof",
            "prove",
            None,
            FileList::Known(vec![]),
            None,
        )
        .unwrap();
        assert_eq!(empty_diff.note, NOTE_FALLBACK_EMPTY_DIFF);

        let gh = decide(
            "/src/app-repo",
            "proof",
            "prove",
            None,
            FileList::Unreadable,
            None,
        )
        .unwrap();
        assert_eq!(gh.note, NOTE_FALLBACK_GH);

        let mut custom = embedded();
        custom.repos = vec!["other-app".into()];
        custom.suite = vec!["customer.smoke".into(), "provider.smoke".into()];
        let unknown = decide(
            "/src/app-repo",
            "proof",
            "prove",
            None,
            FileList::Known(vec!["mobile/src/components/provider/ProviderHome.js".into()]),
            Some(&custom),
        )
        .unwrap();
        assert_eq!(unknown.note, NOTE_FALLBACK_UNKNOWN);
        assert_eq!(unknown.flows, "customer.smoke,provider.smoke");
    }

    #[test]
    fn non_proof_stores_and_ignores_and_coding_is_not_a_lane() {
        let stored = decide(
            "/src/acme",
            "proof",
            "loop-flows: provider.smoke\n",
            Some("customer.smoke,provider.smoke"),
            FileList::Missing,
            None,
        )
        .unwrap();
        assert_eq!(stored.flows, "customer.smoke,provider.smoke");
        assert_eq!(stored.note, NOTE_IGNORED);

        let absent = decide("/src/acme", "", "hello", None, FileList::Missing, None).unwrap();
        assert!(absent.flows.is_empty());
        assert!(absent.note.is_empty());

        let coding = decide(
            "/src/app-repo",
            "atr:code,proof",
            "",
            Some("customer.smoke"),
            FileList::Missing,
            None,
        )
        .unwrap();
        assert_eq!(coding.note, NOTE_IGNORED);

        let bad = decide(
            "/src/acme",
            "",
            "",
            Some("not-a-flow"),
            FileList::Missing,
            None,
        )
        .unwrap_err();
        assert!(bad.contains("unknown loop-flows"), "{bad}");

        let task = Task {
            loop_flows: stored.flows.clone(),
            loop_flows_note: stored.note.clone(),
            ..Task::default()
        };
        assert!(injection_for_task(&plain_cfg(), &task, None).is_none());
        assert!(env_vars(&plain_cfg(), &task, None).is_empty());
    }

    #[test]
    fn phase_plan_is_one_full_pass_plus_five_touched_loops() {
        let suite = vec!["a".into(), "b".into(), "c".into()];
        let touched = vec!["b".into()];
        let phases = phase_plan(&suite, &touched, DEFAULT_LOOP_COUNT);
        assert_eq!(phases.len(), 6);
        assert_eq!(phases[0].name, "full");
        assert_eq!(phases[0].flows, suite);
        for (i, phase) in phases.iter().enumerate().skip(1) {
            assert_eq!(phase.name, format!("loop{i}"));
            assert_eq!(phase.flows, touched);
        }
        let custom = phase_plan(&suite, &touched, 0);
        assert_eq!(custom.len(), 1 + DEFAULT_LOOP_COUNT as usize);
        let block = prompt_block(
            &embedded(),
            &embedded().suite,
            "customer.smoke,provider.smoke",
            LoopRule::fixed(5),
        );
        assert!(block.contains("## Proof scope"));
        assert!(block.contains("1–4/5 is FLAKY (not PASS)"));
        assert!(block.contains("ATR_LOOP_FLOWS=customer.smoke,provider.smoke"));
        assert!(block.contains("Do not rewrite the brief above."));
        let active = Task {
            repo: Some("/src/app-repo".into()),
            loop_flows: "customer.smoke".into(),
            loop_flows_note: NOTE_EXPLICIT.into(),
            ..Task::default()
        };
        // The loop count by cost is on by default (#504): 5 or 3 loops.
        let injected = injection_for_task(&plain_cfg(), &active, None).unwrap();
        assert!(
            injected.contains("loop1..loopN: customer.smoke each, N = 5 or 3"),
            "{injected}"
        );
        assert!(injected.contains("10 minutes or less: N = 5. More: N = 3."));
        assert!(injected.contains("PASS only if loop1..loopN are N/N pass."));
        assert_eq!(
            env_vars(&plain_cfg(), &active, None),
            vec![
                ("ATR_LOOP_FLOWS", "customer.smoke".to_string()),
                ("ATR_LOOP_COUNT_FAST", "5".to_string()),
                ("ATR_LOOP_COUNT_SLOW", "3".to_string()),
                ("ATR_LOOP_MINUTES", "10".to_string()),
            ]
        );
        // A count fixed by a carried-over run is the old wording.
        let fixed = injection_for_task(&plain_cfg(), &active, Some(3)).unwrap();
        assert!(
            fixed.contains("loop1..loop3: customer.smoke each"),
            "{fixed}"
        );
        assert!(fixed.contains("1–2/3 is FLAKY (not PASS)"));
        assert_eq!(
            env_vars(&plain_cfg(), &active, Some(3))[1..],
            [
                ("ATR_LOOP_COUNT_FAST", "3".to_string()),
                ("ATR_LOOP_COUNT_SLOW", "3".to_string()),
                ("ATR_LOOP_MINUTES", "0".to_string()),
            ]
        );
        // Threshold 0 turns the rule off: the old prompt and no extra env.
        let off = crate::config::parse_config_toml(
            "[proof]\nloop_minutes_threshold = 0\n[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
        )
        .unwrap();
        let block = injection_for_task(&off, &active, None).unwrap();
        assert!(
            block.contains("loop1..loop5: customer.smoke each"),
            "{block}"
        );
        assert_eq!(env_vars(&off, &active, None).len(), 1);
    }

    #[test]
    fn loop_count_follows_the_cost_of_one_loop() {
        let cfg = plain_cfg();
        let rule = LoopRule::new(&cfg.proof, &embedded());
        assert_eq!(
            rule,
            LoopRule {
                fast: 5,
                slow: 3,
                minutes: 10
            }
        );
        assert!(!rule.is_fixed());
        assert_eq!(rule.count_for(4.0), 5);
        assert_eq!(rule.count_for(10.0), 5);
        assert_eq!(rule.count_for(10.5), 3);
        assert_eq!(rule.count_for(43.0), 3);
        assert!(rule.allows(5) && rule.allows(3) && !rule.allows(4));
        // The scope file's loop_count is the fast count unless the key is set.
        let scope = Scope {
            loop_count: 7,
            ..embedded()
        };
        assert_eq!(LoopRule::new(&cfg.proof, &scope).fast, 7);
        let mut proof = cfg.proof.clone();
        proof.loop_count_fast = 4;
        proof.loop_count_slow = 6;
        proof.loop_minutes_threshold = 20;
        // A slow count above the fast one is cut to it: a fixed count.
        let r = LoopRule::new(&proof, &scope);
        assert_eq!((r.fast, r.slow, r.minutes), (4, 4, 20));
        assert!(r.is_fixed());
        assert_eq!(r.count_for(99.0), 4);
        proof.loop_count_slow = 0;
        assert_eq!(LoopRule::new(&proof, &scope).slow, 4);
        // Threshold 0: always fast.
        proof.loop_count_slow = 2;
        proof.loop_minutes_threshold = 0;
        let r = LoopRule::new(&proof, &scope);
        assert!(r.is_fixed());
        assert_eq!(r.count_for(99.0), 4);
        assert!(!r.allows(2));
        assert_eq!(LoopRule::fixed(0).fast, 1);
    }

    fn config_globs() -> Vec<String> {
        vec![
            "mobile/App.js".into(),
            "mobile/app.config.*".into(),
            "mobile/src/config/**".into(),
            "**/.env*".into(),
        ]
    }

    #[test]
    fn config_only_diff_is_classified_by_globs_and_flow_rules() {
        let scope = embedded();
        let globs = config_globs();
        let yes = |files: &[&str]| {
            let files: Vec<String> = files.iter().map(|s| s.to_string()).collect();
            is_config_only(&scope, &globs, &files)
        };
        assert!(yes(&["mobile/App.js"]));
        assert!(yes(&[
            "mobile/App.js",
            "mobile/src/config/api.js",
            "mobile/.env.example"
        ]));
        assert!(yes(&["Mobile/App.JS"]));
        // A screen or flow file next to it: not config-only.
        assert!(!yes(&[
            "mobile/App.js",
            "mobile/src/components/provider/Home.js"
        ]));
        assert!(!yes(&[
            "mobile/App.js",
            "qa/e2e/maestro/flows/customer/smoke.yaml"
        ]));
        // A config path that a flow rule also maps: the flow wins.
        assert!(!yes(&["mobile/src/config/dashboard.js"]));
        // Nothing changed, or no globs: never config-only.
        assert!(!yes(&[]));
        assert!(!yes(&["  "]));
        assert!(!is_config_only(&scope, &[], &["mobile/App.js".into()]));
        assert!(!is_config_only(
            &scope,
            &["".into()],
            &["mobile/App.js".into()]
        ));
    }

    #[test]
    fn config_only_diff_loops_the_smoke_subset() {
        let scope = embedded();
        let globs = config_globs();
        let smoke = vec!["Customer.Smoke".to_string()];
        let run = |files: &[&str], flows: &[String], globs: &[String]| {
            resolve(ResolveIn {
                repo: "/src/app-repo",
                repo_names: &[],
                app_repo: true,
                labels: "proof",
                body: "",
                explicit: None,
                files: FileList::Known(files.iter().map(|s| s.to_string()).collect()),
                proof_class_label: "",
                coding_class_label: "",
                scope: &scope,
                config_only: Some(ConfigOnly { globs, flows }),
            })
            .unwrap()
        };
        let d = run(
            &["mobile/App.js", "mobile/src/config/env.js"],
            &smoke,
            &globs,
        );
        assert_eq!(d.flows, "customer.smoke");
        assert_eq!(
            d.note,
            "loop-flows config-only diff: smoke subset customer.smoke"
        );
        // Not config-only: the usual derivation (App.js alone has no rule,
        // the provider screen maps to provider.smoke).
        let d = run(
            &["mobile/App.js", "mobile/src/components/provider/Home.js"],
            &smoke,
            &globs,
        );
        assert_eq!(d.flows, "provider.smoke");
        assert!(d.note.starts_with(NOTE_DERIVED_PREFIX));
        // No smoke subset, or no globs: today's behaviour (App.js falls back
        // to the whole suite).
        let d = run(&["mobile/App.js"], &[], &globs);
        assert_eq!(d.note, NOTE_FALLBACK_NO_HIT);
        let d = run(&["mobile/App.js"], &smoke, &[]);
        assert_eq!(d.note, NOTE_FALLBACK_NO_HIT);
        // A subset that names an unknown flow is ignored.
        let d = run(&["mobile/App.js"], &["nope.flow".to_string()], &globs);
        assert_eq!(d.note, NOTE_FALLBACK_NO_HIT);
        // An explicit list still wins over a config-only diff.
        let d = resolve(ResolveIn {
            repo: "/src/app-repo",
            repo_names: &[],
            app_repo: true,
            labels: "proof",
            body: "",
            explicit: Some("provider.smoke"),
            files: FileList::Known(vec!["mobile/App.js".into()]),
            proof_class_label: "",
            coding_class_label: "",
            scope: &scope,
            config_only: Some(ConfigOnly {
                globs: &globs,
                flows: &smoke,
            }),
        })
        .unwrap();
        assert_eq!(
            (d.flows.as_str(), d.note.as_str()),
            ("provider.smoke", NOTE_EXPLICIT)
        );
    }

    #[test]
    fn prepare_reads_the_repo_table_for_a_config_only_diff() {
        let cfg = crate::config::parse_config_toml(
            "[proof]\napp_repos = [\"app-repo\"]\n\
             [proof.repo.app-repo]\nconfig_only_globs = [\"mobile/App.js\"]\nconfig_only_loop_flows = [\"customer.smoke\"]\n\
             [[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
        )
        .unwrap();
        let d = prepare(PrepareOpts {
            key: "app-repo-12-ios",
            repo: "/src/app-repo",
            labels: "proof",
            body: "",
            issue: None,
            explicit: None,
            pr: None,
            changed_files: Some(vec!["mobile/App.js".into()]),
            cfg: &cfg,
            config_path: Path::new("/nonexistent/config.toml"),
        })
        .unwrap();
        assert_eq!(d.flows, "customer.smoke");
        assert!(d.note.starts_with(NOTE_CONFIG_ONLY_PREFIX));
        // Another app repo without a table: unchanged behaviour.
        let d = prepare(PrepareOpts {
            key: "other-1-ios",
            repo: "/src/other-repo",
            labels: "proof",
            body: "",
            issue: None,
            explicit: None,
            pr: None,
            changed_files: Some(vec!["mobile/App.js".into()]),
            cfg: &crate::config::parse_config_toml(
                "[proof]\napp_repos = [\"other-repo\"]\n[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
            )
            .unwrap(),
            config_path: Path::new("/nonexistent/config.toml"),
        })
        .unwrap();
        assert_eq!(d.note, NOTE_FALLBACK_NO_HIT);
    }

    #[test]
    fn pr_identity_precedence_helpers() {
        assert_eq!(pr_from_labels("for:atr, pr-347, proof"), Some(347));
        assert_eq!(pr_from_labels("PR:12"), Some(12));
        // A label with no char boundary at the prefix length is not a match
        // (it panicked before).
        assert_eq!(pr_from_labels("🐛, aaé, pr-9"), Some(9));
        assert_eq!(pr_from_labels("🐛"), None);
        assert_eq!(pr_from_body("pr: 88\n"), Some(88));
        assert_eq!(
            pr_from_body("see https://github.com/acme/app-repo/pull/15/files"),
            Some(15)
        );
        assert!(pr_from_body("Source: GitHub acme/app-repo#15").is_none());
    }

    #[test]
    fn repo_basename_matches_app_repos_only() {
        let cfg = crate::config::ProofConfig {
            app_repos: vec!["app-repo".into()],
            ..Default::default()
        };
        assert!(cfg.is_app_repo("/home/src/app-repo"));
        assert!(cfg.is_app_repo("acme/app-repo"));
        assert!(cfg.is_app_repo("App-Repo"));
        assert!(!cfg.is_app_repo("app-repo-ios"));
        assert!(!cfg.is_app_repo(""));
        assert!(!cfg.is_app_repo("/tmp/acme-lane-test"));
        assert!(!crate::config::ProofConfig::default().is_app_repo("app-repo"));
    }

    #[test]
    fn override_file_replaces_the_built_in_suite() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app-repo");
        std::fs::create_dir_all(root.join(".atr")).unwrap();
        std::fs::write(
            root.join(".atr/proof-scope.toml"),
            "loop_count = 5\nrepos = [\"app-repo\"]\nsuite = [\"customer.smoke\", \"provider.smoke\"]\n[[rule]]\nflow = \"customer.smoke\"\nglobs = [\"**/*home*\"]\n",
        )
        .unwrap();
        let loaded = load_scope(Some(root.to_str().unwrap()), None);
        assert_eq!(loaded.suite.len(), 2);
        let bad = root.join("qa/e2e");
        std::fs::remove_dir_all(root.join(".atr")).unwrap();
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("proof-scope.toml"), "this is not toml [[[").unwrap();
        let fell = load_scope(Some(root.to_str().unwrap()), None);
        assert_eq!(fell.suite, embedded().suite);
    }

    #[test]
    fn scrub_drops_token_shapes_and_caps_length() {
        let raw = format!("ghp_{} boom {}", "A".repeat(20), "x".repeat(400));
        let got = scrub(&raw);
        assert!(!got.contains("ghp_"));
        assert!(got.len() <= 180);
        assert!(got.starts_with("boom"));
    }

    fn temp_cfg(dir: &Path) -> (crate::config::Config, PathBuf) {
        temp_cfg_for(dir, "app-repo")
    }

    /// A config whose repo checkout is `<dir>/<name>` and whose
    /// `[proof] app_repos` is `[name]`.
    fn temp_cfg_for(dir: &Path, name: &str) -> (crate::config::Config, PathBuf) {
        temp_cfg_in(dir, name, name)
    }

    /// Like [`temp_cfg_for`], with the checkout in `<dir>/<folder>`.
    fn temp_cfg_in(dir: &Path, folder: &str, name: &str) -> (crate::config::Config, PathBuf) {
        let cfg_path = dir.join("config.toml");
        let prompt = dir.join("p.md");
        std::fs::write(&prompt, "p\n").unwrap();
        let repo = dir.join(folder);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{repo}"
system_prompt_file = "{prompt}"
display_timezone = "UTC"
[github]
cli = "/no/such/gh-proof-scope"
repo = "acme/{name}"
[proof]
app_repos = ["{name}"]
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
                db = dir.join("s.db").display(),
                root = dir.display(),
                repo = repo.display(),
                prompt = prompt.display(),
                name = name,
            ),
        )
        .unwrap();
        let cfg = crate::config::load_config(&cfg_path).unwrap();
        (cfg, cfg_path)
    }

    #[test]
    fn any_app_repos_name_derives_flows_from_the_built_in_map() {
        // The built-in map has no repo allow-list: `[proof] app_repos`
        // already decided the lane, so `my-app` gets path-based flows.
        assert!(embedded().repos.is_empty());
        let dir = tempfile::tempdir().unwrap();
        let (cfg, cfg_path) = temp_cfg_for(dir.path(), "my-app");
        let repo = cfg.repo_path.display().to_string();
        let got = prepare(PrepareOpts {
            key: "acme-8-ios",
            repo: &repo,
            labels: "proof",
            body: "prove",
            issue: Some(8),
            explicit: None,
            pr: Some(8),
            changed_files: Some(vec!["mobile/src/browse-list.tsx".into()]),
            cfg: &cfg,
            config_path: &cfg_path,
        })
        .unwrap();
        assert_eq!(got.flows, "customer.browse-list", "{}", got.note);
        assert!(got.note.starts_with(NOTE_DERIVED_PREFIX), "{}", got.note);
    }

    #[test]
    fn a_checkout_folder_named_differently_still_counts_through_its_github_slug() {
        // `/…/mobile` checks out `acme/my-app`; `app_repos = ["my-app"]`.
        let dir = tempfile::tempdir().unwrap();
        let (cfg, cfg_path) = temp_cfg_in(dir.path(), "mobile", "my-app");
        let repo = cfg.repo_path.display().to_string();
        assert!(!cfg.proof.is_app_repo(&repo));
        assert!(cfg.is_app_checkout(&repo));
        let got = prepare(PrepareOpts {
            key: "acme-9-ios",
            repo: &repo,
            labels: "proof",
            body: "prove",
            issue: Some(9),
            explicit: None,
            pr: Some(9),
            changed_files: Some(vec!["mobile/src/browse-list.tsx".into()]),
            cfg: &cfg,
            config_path: &cfg_path,
        })
        .unwrap();
        assert_eq!(got.flows, "customer.browse-list", "{}", got.note);
        // Another checkout that is not a configured repo is not an app repo.
        assert!(!cfg.is_app_checkout(&dir.path().join("other").display().to_string()));
    }

    #[test]
    fn scope_file_replaces_the_built_in_map_and_a_repo_file_wins_over_both() {
        let dir = tempfile::tempdir().unwrap();
        let scope_file = dir.path().join("scope.toml");
        std::fs::write(
            &scope_file,
            "suite = [\"a.smoke\", \"b.smoke\", \"c.smoke\"]\n",
        )
        .unwrap();
        assert_eq!(
            fallback_scope(Some(&scope_file)).suite,
            ["a.smoke", "b.smoke", "c.smoke"]
        );
        let repo = dir.path().join("my-app");
        std::fs::create_dir_all(&repo).unwrap();
        let r = repo.to_str().unwrap();
        assert_eq!(load_scope(Some(r), Some(&scope_file)).suite.len(), 3);
        std::fs::create_dir_all(repo.join(".atr")).unwrap();
        std::fs::write(
            repo.join(".atr/proof-scope.toml"),
            "suite = [\"own.smoke\"]\n",
        )
        .unwrap();
        assert_eq!(load_scope(Some(r), Some(&scope_file)).suite, ["own.smoke"]);
        // A broken or empty scope_file falls back to the built-in map.
        std::fs::write(&scope_file, "suite = []\n").unwrap();
        assert_eq!(fallback_scope(Some(&scope_file)).suite, embedded().suite);
        std::fs::write(&scope_file, "not toml [[[").unwrap();
        assert_eq!(fallback_scope(Some(&scope_file)).suite, embedded().suite);
    }

    #[test]
    fn prepare_uses_a_supplied_file_list_and_does_not_spawn_gh() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, cfg_path) = temp_cfg(dir.path());
        let repo = cfg.repo_path.display().to_string();
        let hit = prepare(PrepareOpts {
            key: "acme-7-ios",
            repo: &repo,
            labels: "proof",
            body: "prove",
            issue: Some(12),
            explicit: None,
            pr: Some(12),
            changed_files: Some(vec!["README.md".into()]),
            cfg: &cfg,
            config_path: &cfg_path,
        })
        .unwrap();
        assert_eq!(hit.note, NOTE_FALLBACK_NO_HIT);

        let no_pr = prepare(PrepareOpts {
            key: "acme-7-ios",
            repo: &repo,
            labels: "atr:test",
            body: "prove",
            issue: None,
            explicit: None,
            pr: None,
            changed_files: None,
            cfg: &cfg,
            config_path: &cfg_path,
        })
        .unwrap();
        assert_eq!(no_pr.note, NOTE_FALLBACK_NO_PR);

        let gh = prepare(PrepareOpts {
            key: "acme-7-ios",
            repo: &repo,
            labels: "proof",
            body: "prove",
            issue: None,
            explicit: None,
            pr: Some(9),
            changed_files: None,
            cfg: &cfg,
            config_path: &cfg_path,
        })
        .unwrap();
        assert_eq!(gh.note, NOTE_FALLBACK_GH);

        let ignored = prepare(PrepareOpts {
            key: "acme-7-ios",
            repo: "/tmp/acme",
            labels: "proof",
            body: "",
            issue: None,
            explicit: Some("customer.smoke"),
            pr: None,
            changed_files: None,
            cfg: &cfg,
            config_path: &cfg_path,
        })
        .unwrap();
        assert_eq!(ignored.note, NOTE_IGNORED);
        assert_eq!(ignored.flows, "customer.smoke");
    }

    #[test]
    fn migration_persists_loop_flows_on_the_task() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let db = crate::db::Db::open(&path).unwrap();
        db.upsert_task("k", "/src/app-repo", Some(3)).unwrap();
        let fresh = db.get_task("k").unwrap().unwrap();
        assert!(fresh.loop_flows.is_empty());
        assert!(fresh.loop_flows_note.is_empty());
        db.set_loop_flows("k", "customer.smoke,provider.smoke", NOTE_EXPLICIT)
            .unwrap();
        let t = db.get_task("k").unwrap().unwrap();
        assert_eq!(t.loop_flows, "customer.smoke,provider.smoke");
        assert_eq!(t.loop_flows_note, NOTE_EXPLICIT);
        let view = crate::output::with_task_model(serde_json::json!({"key": "k"}), &t);
        assert_eq!(view["loop_flows"], "customer.smoke,provider.smoke");
        assert_eq!(view["loop_flows_note"], NOTE_EXPLICIT);
    }

    fn scope_with(extra: &str) -> Scope {
        parse_scope(&format!(
            "suite = [\"customer.smoke\", \"customer.browse-list\", \"provider.smoke\", \"negative.mobile\"]\n{extra}\n\
             [[rule]]\nflow = \"customer.browse-list\"\nglobs = [\"**/*browse-list*\"]\n"
        ))
        .unwrap()
    }

    #[test]
    fn unset_first_pass_and_fallback_keep_todays_block_and_loops() {
        let scope = scope_with("");
        assert!(scope.first_pass.is_empty() && scope.fallback_loop_flows.is_empty());
        assert!(embedded().first_pass.is_empty() && embedded().fallback_loop_flows.is_empty());
        let first = first_pass_flows(&scope, false);
        assert_eq!(first, scope.suite);
        let block = prompt_block(&scope, &first, "provider.smoke", LoopRule::fixed(5));
        assert_eq!(
            block,
            "## Proof scope\n\
             Run these phases on this platform, in order. Do not rewrite the brief above.\n\
             - full: customer.smoke, customer.browse-list, provider.smoke, negative.mobile\n\
             - loop1..loop5: provider.smoke each\n\
             Phase full is one pass of the whole suite (customer.smoke, customer.browse-list, provider.smoke, negative.mobile).\n\
             PASS only if loop1..loop5 are 5/5 pass. 1–4/5 is FLAKY (not PASS). 0/5 is FAIL.\n\
             Untouched flows must pass the single full-suite run.\n\
             Do not rerun the whole suite on each loop.\n\
             ATR_LOOP_FLOWS=provider.smoke\n"
        );
        // Every suite flow in another order is the whole suite too.
        let reordered: Vec<String> = scope.suite.iter().rev().cloned().collect();
        assert_eq!(
            prompt_block(&scope, &reordered, "provider.smoke", LoopRule::fixed(5)),
            block
        );
        // An empty first pass is the whole suite too.
        assert_eq!(
            prompt_block(&scope, &[], "provider.smoke", LoopRule::fixed(5)),
            block
        );
        let d = decide(
            "/src/app-repo",
            "proof",
            "",
            None,
            FileList::Known(vec!["mobile/App.js".into()]),
            Some(&scope),
        )
        .unwrap();
        assert_eq!(d.flows, scope.suite.join(","));
        assert_eq!(d.note, NOTE_FALLBACK_NO_HIT);
    }

    #[test]
    fn first_pass_lists_the_subset_and_loops_the_touched_flows() {
        let scope = scope_with(
            "first_pass = [\"Provider.Smoke\", \"customer.smoke\", \"nope\", \"provider.smoke\"]",
        );
        // Suite spelling, list order, unknown and repeated ids dropped.
        assert_eq!(scope.first_pass, ["provider.smoke", "customer.smoke"]);
        let d = decide(
            "/src/app-repo",
            "proof",
            "",
            None,
            FileList::Known(vec!["mobile/src/browse-list.tsx".into()]),
            Some(&scope),
        )
        .unwrap();
        assert_eq!(d.flows, "customer.browse-list");
        assert!(d.note.starts_with(NOTE_DERIVED_PREFIX), "{}", d.note);
        let first = first_pass_flows(&scope, false);
        for rule in [
            LoopRule::fixed(5),
            LoopRule {
                fast: 5,
                slow: 3,
                minutes: 10,
            },
        ] {
            let block = prompt_block(&scope, &first, &d.flows, rule);
            assert!(
                block.contains("- full: provider.smoke, customer.smoke\n"),
                "{block}"
            );
            assert!(
                block.contains(
                    "first-pass flows (provider.smoke, customer.smoke), not the whole suite"
                ),
                "{block}"
            );
            assert!(block.contains("Untouched first-pass flows must pass the single first pass."));
            assert!(!block.contains("single full-suite run"), "{block}");
            assert!(block.contains("ATR_LOOP_FLOWS=customer.browse-list\n"));
        }
        // Only unknown ids: unset.
        assert!(scope_with("first_pass = [\"nope\"]").first_pass.is_empty());
    }

    #[test]
    fn an_explicit_full_suite_request_keeps_the_whole_suite_first_pass() {
        let scope = scope_with("first_pass = [\"customer.smoke\"]");
        assert_eq!(first_pass_flows(&scope, true), scope.suite);
        let files = || FileList::Known(vec!["mobile/src/browse-list.tsx".into()]);
        // A brief line.
        let d = decide(
            "/src/app-repo",
            "proof",
            "Prove it\nproof-scope: full\n",
            None,
            files(),
            Some(&scope),
        )
        .unwrap();
        assert_eq!(d.flows, "customer.browse-list");
        assert!(d.note.starts_with(NOTE_DERIVED_PREFIX), "{}", d.note);
        assert!(d.note.ends_with(NOTE_FIRST_PASS_FULL), "{}", d.note);
        // A task label.
        let d = decide(
            "/src/app-repo",
            "proof, proof-scope:full",
            "",
            None,
            files(),
            Some(&scope),
        )
        .unwrap();
        assert!(d.note.ends_with(NOTE_FIRST_PASS_FULL), "{}", d.note);
        // Anything else is not a request, and a non-proof task records nothing.
        for (labels, body) in [
            ("proof", "proof-scope: smoke"),
            ("proof", "proof scope full"),
            ("", "proof-scope: full"),
        ] {
            let d = decide("/src/app-repo", labels, body, None, files(), Some(&scope)).unwrap();
            assert!(
                !d.note.ends_with(NOTE_FIRST_PASS_FULL),
                "{labels} {body}: {}",
                d.note
            );
        }
        assert!(full_requested("", "- Proof-Scope: \"FULL\""));
        // A later loop list on the same lane keeps the request; an ignored
        // (non-lane) decision does not get it.
        let mut later = Decision {
            flows: "provider.smoke".into(),
            note: NOTE_EXPLICIT.into(),
        };
        keep_full_request(
            &format!("{NOTE_DERIVED_PREFIX}x{NOTE_FIRST_PASS_FULL}"),
            &mut later,
        );
        assert_eq!(later.note, format!("{NOTE_EXPLICIT}{NOTE_FIRST_PASS_FULL}"));
        keep_full_request(
            &format!("{NOTE_DERIVED_PREFIX}x{NOTE_FIRST_PASS_FULL}"),
            &mut later,
        );
        assert_eq!(later.note, format!("{NOTE_EXPLICIT}{NOTE_FIRST_PASS_FULL}"));
        let mut plain = Decision {
            flows: "provider.smoke".into(),
            note: NOTE_EXPLICIT.into(),
        };
        keep_full_request(NOTE_EXPLICIT, &mut plain);
        assert_eq!(plain.note, NOTE_EXPLICIT);
        let mut ignored = Decision {
            flows: "provider.smoke".into(),
            note: NOTE_IGNORED.into(),
        };
        keep_full_request(NOTE_FIRST_PASS_FULL, &mut ignored);
        assert_eq!(ignored.note, NOTE_IGNORED);
        assert!(!full_requested("proof", ""));

        // The injected block follows the stored note or the label.
        let dir = tempfile::tempdir().unwrap();
        let scope_file = dir.path().join("scope.toml");
        std::fs::write(
            &scope_file,
            "suite = [\"a.smoke\", \"b.smoke\", \"c.smoke\"]\nfirst_pass = [\"a.smoke\"]\n",
        )
        .unwrap();
        let cfg = crate::config::parse_config_toml(&format!(
            "[proof]\nscope_file = \"{}\"\n[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
            scope_file.display()
        ))
        .unwrap();
        let mut task = Task {
            repo: Some("/src/app-repo".into()),
            loop_flows: "b.smoke".into(),
            loop_flows_note: format!("{NOTE_DERIVED_PREFIX}b.smoke"),
            ..Task::default()
        };
        let block = injection_for_task(&cfg, &task, Some(5)).unwrap();
        assert!(block.contains("- full: a.smoke\n"), "{block}");
        task.loop_flows_note.push_str(NOTE_FIRST_PASS_FULL);
        let block = injection_for_task(&cfg, &task, Some(5)).unwrap();
        assert!(
            block.contains("- full: a.smoke, b.smoke, c.smoke\n"),
            "{block}"
        );
        assert!(block.contains("Untouched flows must pass the single full-suite run."));
        task.loop_flows_note = format!("{NOTE_DERIVED_PREFIX}b.smoke");
        task.labels = "proof,proof-scope:full".into();
        let block = injection_for_task(&cfg, &task, Some(5)).unwrap();
        assert!(
            block.contains("- full: a.smoke, b.smoke, c.smoke\n"),
            "{block}"
        );
    }

    #[test]
    fn fallback_loop_flows_replace_the_whole_suite_for_an_unmapped_diff() {
        let scope =
            scope_with("fallback_loop_flows = [\"customer.smoke\", \"provider.smoke\", \"nope\"]");
        assert_eq!(
            scope.fallback_loop_flows,
            ["customer.smoke", "provider.smoke"]
        );
        let run = |files: Vec<String>| {
            decide(
                "/src/app-repo",
                "proof",
                "",
                None,
                FileList::Known(files),
                Some(&scope),
            )
            .unwrap()
        };
        let d = run(vec!["mobile/App.js".into()]);
        assert_eq!(d.flows, "customer.smoke,provider.smoke");
        assert_eq!(
            d.note,
            "loop-flows fallback: all suite flows (no mapping hit); fallback_loop_flows used instead: customer.smoke,provider.smoke"
        );
        assert!(d.note.starts_with(NOTE_FALLBACK_NO_HIT));
        // A mapped diff still derives; the other fallbacks keep the whole suite.
        assert_eq!(
            run(vec!["mobile/src/browse-list.tsx".into()]).flows,
            "customer.browse-list"
        );
        let d = run(vec![]);
        assert_eq!(
            (d.flows, d.note),
            (scope.suite.join(","), NOTE_FALLBACK_EMPTY_DIFF.to_string())
        );
        let d = decide(
            "/src/app-repo",
            "proof",
            "",
            None,
            FileList::Missing,
            Some(&scope),
        )
        .unwrap();
        assert_eq!(d.note, NOTE_FALLBACK_NO_PR);
        assert_eq!(d.flows, scope.suite.join(","));
    }

    #[test]
    fn scope_repos_match_the_checkout_like_app_repos() {
        // `/…/my-app-atr` checks out `acme/my-app`; the repo's own scope file
        // lists `repos = ["my-app"]`.
        let dir = tempfile::tempdir().unwrap();
        let (cfg, cfg_path) = temp_cfg_in(dir.path(), "my-app-atr", "my-app");
        let repo = cfg.repo_path.display().to_string();
        let names = cfg.checkout_names(&repo);
        assert_eq!(names[..2], [repo.clone(), "acme/my-app".to_string()]);
        let write_scope = |repos: &str| {
            std::fs::create_dir_all(cfg.repo_path.join(".atr")).unwrap();
            std::fs::write(
                cfg.repo_path.join(".atr/proof-scope.toml"),
                format!(
                    "repos = [{repos}]\nsuite = [\"customer.smoke\", \"customer.browse-list\"]\n\
                     [[rule]]\nflow = \"customer.browse-list\"\nglobs = [\"**/*browse-list*\"]\n"
                ),
            )
            .unwrap();
        };
        let run = || {
            prepare(PrepareOpts {
                key: "acme-10-ios",
                repo: &repo,
                labels: "proof",
                body: "prove",
                issue: Some(10),
                explicit: None,
                pr: Some(10),
                changed_files: Some(vec!["mobile/src/browse-list.tsx".into()]),
                cfg: &cfg,
                config_path: &cfg_path,
            })
            .unwrap()
        };
        for listed in ["\"my-app\"", "\"Acme/My-App\"", "\"my-app-atr\""] {
            write_scope(listed);
            let d = run();
            assert_eq!(d.flows, "customer.browse-list", "{listed}: {}", d.note);
            assert!(
                d.note.starts_with(NOTE_DERIVED_PREFIX),
                "{listed}: {}",
                d.note
            );
        }
        // Another repo, or the same name under another owner: unknown.
        for listed in ["\"other-app\"", "\"other/my-app\""] {
            write_scope(listed);
            assert_eq!(run().note, NOTE_FALLBACK_UNKNOWN, "{listed}");
        }
        // Plain resolve: the extra names count, a bare mismatch does not.
        let scope = Scope {
            repos: vec!["my-app".into()],
            ..scope_with("")
        };
        let resolve_with = |names: &[String]| {
            resolve(ResolveIn {
                repo: "/src/my-app-atr",
                repo_names: names,
                app_repo: true,
                labels: "proof",
                body: "",
                explicit: None,
                files: FileList::Known(vec!["mobile/src/browse-list.tsx".into()]),
                proof_class_label: "",
                coding_class_label: "",
                scope: &scope,
                config_only: None,
            })
            .unwrap()
            .note
        };
        assert_eq!(resolve_with(&[]), NOTE_FALLBACK_UNKNOWN);
        assert!(resolve_with(&["my-app".into()]).starts_with(NOTE_DERIVED_PREFIX));
    }
}
