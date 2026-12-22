use super::*;
use crate::util::ResultLogExt;

// ---------------------------------------------------------------- GitHub

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub(super) struct LabelName {
    name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct RawIssue {
    number: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    labels: Vec<LabelName>,
    #[serde(default, rename = "headRefOid")]
    head_sha: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    author: Option<Author>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub(super) struct Author {
    #[serde(default)]
    login: String,
}

fn login(a: Option<Author>) -> String {
    a.map(|a| a.login).unwrap_or_default()
}

// ------------------------------------------------------------ real world

pub struct RealGh<'a> {
    pub cfg: &'a Config,
    pub config_path: &'a std::path::Path,
    pub gh: String,
}

impl RealGh<'_> {
    fn run(&self, repo: &str, args: &[String]) -> Result<Vec<u8>> {
        self.run_for(repo, args, Duration::from_secs(60))
    }

    fn run_for(&self, repo: &str, args: &[String], limit: Duration) -> Result<Vec<u8>> {
        let mut cmd = std::process::Command::new(&self.gh);
        crate::gh_token::apply_std(&mut cmd, self.cfg, Some(self.config_path), Some(repo));
        cmd.args(args).stdin(std::process::Stdio::null());
        let out = crate::util::output_with_timeout(&mut cmd, limit).context("run gh")?;
        crate::gh_token::observe_gh(
            self.cfg,
            Some(self.config_path),
            Some(repo),
            out.status.success(),
            &String::from_utf8_lossy(&out.stderr),
            &format!("hub gh {repo}"),
        );
        if !out.status.success() {
            anyhow::bail!(
                "gh failed: {}",
                crate::github_auth::redact_secrets(String::from_utf8_lossy(&out.stderr).trim())
            );
        }
        Ok(out.stdout)
    }
}

/// `gh issue list` and `gh pr list` share these flags. `gh issue list` does
/// not return pull requests (gh 2.103), so intake must ask both and union.
pub(super) fn gh_labelled_list_args(kind: &str, repo: &str, label: &str) -> Vec<String> {
    let fields = if kind == "pr" {
        "number,title,labels,headRefOid,author"
    } else {
        "number,title,labels"
    };
    [
        kind, "list", "--repo", repo, "--label", label, "--state", "open", "--limit", "50",
        "--json", fields,
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

pub(super) fn parse_hub_issues(raw: &[u8]) -> Result<Vec<HubIssue>> {
    let raw: Vec<RawIssue> = serde_json::from_slice(raw)?;
    Ok(raw
        .into_iter()
        .map(|r| HubIssue {
            number: r.number,
            title: r.title,
            labels: r.labels.into_iter().map(|l| l.name).collect(),
            head_sha: r.head_sha,
            author: login(r.author),
        })
        .collect())
}

pub(super) fn parse_hub_issue_view(raw: &[u8]) -> Result<Option<HubIssue>> {
    let r: RawIssue = serde_json::from_slice(raw)?;
    if matches!(
        r.state.trim().to_ascii_uppercase().as_str(),
        "CLOSED" | "MERGED"
    ) {
        return Ok(None);
    }
    Ok(Some(HubIssue {
        number: r.number,
        title: r.title,
        labels: r.labels.into_iter().map(|l| l.name).collect(),
        head_sha: r.head_sha,
        author: login(r.author),
    }))
}

/// `gh issue view --json number,state` answers for a pull request number
/// too (`MERGED` there), so one call tells all three states apart.
pub(super) fn gh_state_args(repo: &str, issue: i64) -> Vec<String> {
    let n = issue.to_string();
    [
        "issue",
        "view",
        &n,
        "--repo",
        repo,
        "--json",
        "number,state",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

pub(super) fn parse_gh_state(raw: &[u8]) -> Result<GhState> {
    let r: RawIssue = serde_json::from_slice(raw)?;
    match r.state.trim().to_ascii_uppercase().as_str() {
        "OPEN" => Ok(GhState::Open),
        "CLOSED" => Ok(GhState::Closed),
        "MERGED" => Ok(GhState::Merged),
        other => anyhow::bail!("unknown issue state {other:?}"),
    }
}

/// `gh label list` for every label of `repo` (GitHub's default page is 30).
pub(super) fn gh_label_list_args(repo: &str) -> Vec<String> {
    [
        "label", "list", "--repo", repo, "--limit", "1000", "--json", "name",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect()
}

pub(super) fn parse_label_names(raw: &[u8]) -> Result<Vec<String>> {
    let names: Vec<LabelName> = serde_json::from_slice(raw)?;
    Ok(names.into_iter().map(|l| l.name).collect())
}

/// Issues first, then PRs. Same number (shared GitHub number space) keeps
/// the first title and the union of labels.
pub(super) fn merge_hub_issues(issues: Vec<HubIssue>, prs: Vec<HubIssue>) -> Vec<HubIssue> {
    let mut out = issues;
    for pr in prs {
        if let Some(existing) = out.iter_mut().find(|i| i.number == pr.number) {
            for label in pr.labels {
                if !existing.labels.iter().any(|l| l == &label) {
                    existing.labels.push(label);
                }
            }
            if existing.head_sha.is_empty() && !pr.head_sha.is_empty() {
                existing.head_sha = pr.head_sha;
            }
        } else {
            out.push(pr);
        }
    }
    out.sort_by_key(|i| i.number);
    out
}

impl RealGh<'_> {
    /// Every label defined in `repo`, within `limit` (`atr doctor` uses a
    /// shorter one than the hub).
    pub fn repo_labels(&self, repo: &str, limit: Duration) -> Result<Vec<String>> {
        let out = self.run_for(repo, &gh_label_list_args(repo), limit)?;
        parse_label_names(&out).context("parse gh label list")
    }
}

impl GhApi for RealGh<'_> {
    fn list(&self, repo: &str, label: &str) -> Result<Vec<HubIssue>> {
        let issues =
            parse_hub_issues(&self.run(repo, &gh_labelled_list_args("issue", repo, label))?)
                .context("parse gh issue list")?;
        let prs = parse_hub_issues(&self.run(repo, &gh_labelled_list_args("pr", repo, label))?)
            .context("parse gh pr list")?;
        Ok(merge_hub_issues(issues, prs))
    }

    fn inspect(&self, repo: &str, issue: i64) -> Result<Option<HubIssue>> {
        let pr_args: Vec<String> = [
            "pr",
            "view",
            &issue.to_string(),
            "--repo",
            repo,
            "--json",
            "number,title,labels,headRefOid,state,author",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if let Ok(out) = self.run(repo, &pr_args) {
            return parse_hub_issue_view(&out).context("parse gh pr view");
        }
        let issue_args: Vec<String> = [
            "issue",
            "view",
            &issue.to_string(),
            "--repo",
            repo,
            "--json",
            "number,title,labels,state",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let out = self.run(repo, &issue_args)?;
        parse_hub_issue_view(&out).context("parse gh issue view")
    }

    fn state(&self, repo: &str, issue: i64) -> Result<GhState> {
        let out = self.run(repo, &gh_state_args(repo, issue))?;
        parse_gh_state(&out).context("parse gh issue view state")
    }

    fn edit(&self, repo: &str, issue: i64, add: &[String], remove: &[String]) -> Result<()> {
        let mut args: Vec<String> = vec![
            "issue".into(),
            "edit".into(),
            issue.to_string(),
            "--repo".into(),
            repo.into(),
        ];
        if !add.is_empty() {
            args.push("--add-label".into());
            args.push(add.join(","));
        }
        if !remove.is_empty() {
            args.push("--remove-label".into());
            args.push(remove.join(","));
        }
        self.run(repo, &args).map(|_| ())
    }

    fn labels(&self, repo: &str) -> Result<Vec<String>> {
        self.repo_labels(repo, Duration::from_secs(60))
    }

    fn comment(&self, repo: &str, issue: i64, body: &str) -> Result<()> {
        let body = &crate::public_text::scrub(body);
        let args: Vec<String> = [
            "issue",
            "comment",
            &issue.to_string(),
            "--repo",
            repo,
            "--body",
            body,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        self.run(repo, &args).map(|_| ())
    }

    fn set_status(
        &self,
        repo: &str,
        sha: &str,
        context: &str,
        state: &str,
        description: &str,
    ) -> Result<()> {
        self.run(
            repo,
            &gh_status_args(repo, sha, context, state, description),
        )
        .map(|_| ())
    }

    fn list_open_prs(&self, repo: &str) -> Result<Vec<pr_watch::PrListItem>> {
        let mut all: Vec<pr_watch::PrListItem> = Vec::new();
        for page in 1..=pr_watch::MAX_LIST_PAGES {
            let out = self.run(
                repo,
                &pr_watch::gh_open_prs_page_args(repo, pr_watch::LIST_PAGE_SIZE, page),
            )?;
            let batch =
                pr_watch::parse_rest_open_prs(&out).context("parse gh api pulls (pr_watch)")?;
            let raw_len = batch.len();
            for item in batch {
                if !all.iter().any(|x| x.number == item.number) {
                    all.push(item);
                }
            }
            if raw_len < pr_watch::LIST_PAGE_SIZE {
                break;
            }
        }
        Ok(all)
    }

    fn view_pr_watch(&self, repo: &str, number: i64) -> Result<Option<pr_watch::PrSnapshot>> {
        let args = pr_watch::gh_pr_graphql_args(repo, number)?;
        let out = self.run(repo, &args)?;
        pr_watch::parse_pr_graphql(&out).context("parse gh api graphql (pr_watch)")
    }

    fn list_open_issues_for_quiet(&self, repo: &str) -> Result<Vec<pr_watch::OpenIssueSnapshot>> {
        let mut all: Vec<pr_watch::OpenIssueSnapshot> = Vec::new();
        for page in 1..=pr_watch::MAX_LIST_PAGES {
            let out = self.run(
                repo,
                &pr_watch::gh_open_issues_page_args(repo, pr_watch::LIST_PAGE_SIZE, page),
            )?;
            let (batch, raw_len) =
                pr_watch::parse_rest_open_issues(&out).context("parse gh api issues (pr_watch)")?;
            for item in batch {
                if !all.iter().any(|x| x.number == item.number) {
                    all.push(item);
                }
            }
            if raw_len < pr_watch::LIST_PAGE_SIZE {
                break;
            }
        }
        Ok(all)
    }
}

/// `gh api repos/<repo>/statuses/<sha>` with the state, context and a
/// description scrubbed of internal details (#408) and cut to GitHub's 140
/// characters.
pub(super) fn gh_status_args(
    repo: &str,
    sha: &str,
    context: &str,
    state: &str,
    description: &str,
) -> Vec<String> {
    let description = crate::public_text::public_line(description, &[], 140);
    vec![
        "api".into(),
        "-X".into(),
        "POST".into(),
        format!("repos/{repo}/statuses/{sha}"),
        "-f".into(),
        format!("state={state}"),
        "-f".into(),
        format!("context={context}"),
        "-f".into(),
        format!("description={description}"),
    ]
}

pub struct RealStatus {
    pub shared: Arc<crate::app::Shared>,
}

/// GET a worker's `/status` (no token; tailnet only). Blocking. No
/// redirects (#555): a 3xx is a refusal whatever its body, as in
/// `hub_task::submit_to_worker`.
pub fn http_status(url: &str, timeout: Duration) -> Result<Value> {
    let resp = crate::hub_chat::worker_agent()
        .get(url)
        .timeout(timeout)
        .call()
        .map_err(|e| anyhow::anyhow!("GET {url}: {e}"))?;
    if (300..400).contains(&resp.status()) {
        anyhow::bail!("GET {url}: redirect ({}) not followed", resp.status());
    }
    Ok(crate::util::read_json(resp)?)
}

/// Read one worker's `/status` (the local worker: this process) and record the
/// result as that worker's last read for the hub dashboard. Blocking.
pub fn fetch_worker(
    shared: &crate::app::Shared,
    w: &WorkerEntry,
    timeout: Duration,
) -> Result<Value> {
    let started = std::time::Instant::now();
    let res = if w.local {
        Ok(shared.status_json())
    } else {
        let got = http_status(&w.status_url, timeout);
        // Which shared-config version this worker applied (drift on the dashboard).
        shared.fleet.shared_cfg.observe(&w.name, got.as_ref().ok());
        got
    };
    let noted = res.as_ref().map_err(|e| format!("{e:#}"));
    shared.fleet.hub_view.record(
        &w.name,
        noted.as_ref().map(|v| *v).map_err(String::as_str),
        jiff::Timestamp::now(),
        Some(started.elapsed()),
    );
    if let Ok(st) = &res {
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        super::quota_trend::record(&shared.db, &cfg, &w.name, st, jiff::Timestamp::now());
    }
    res
}

impl StatusApi for RealStatus {
    fn fetch(&self, w: &WorkerEntry) -> Result<Value> {
        let st = fetch_worker(&self.shared, w, Duration::from_secs(10))?;
        // Every status poll of the hub loop leaves one load/memory sample.
        if let Some(sample) = super::dash::worker_sample(&w.name, &st, jiff::Timestamp::now()) {
            self.shared
                .db
                .hub_record_worker_sample(&sample, super::dash::SAMPLE_KEEP)
                .or_log("db.hub_record_worker_sample");
        }
        Ok(st)
    }
}

pub struct RealActions {
    pub shared: Arc<crate::app::Shared>,
    pub cfg: Config,
}

impl Actions for RealActions {
    fn retry_local(&self, key: &str) -> Result<()> {
        self.shared.retry(key)
    }

    fn wake(&self, agent: &str, message: &str, urgent: bool) -> Result<()> {
        // An empty agent is an error here too (`no tincan agent to wake`).
        crate::tincan::send_message(&self.cfg, agent, message, urgent)
    }

    fn now_hm(&self) -> (u32, u32) {
        self.cfg.display_timezone.now_local_hm()
    }

    fn cancel_local(&self, key: &str) -> bool {
        crate::hub_report::cancel_for_hub(&self.shared, key)
    }

    fn queue_branch_fix(
        &self,
        worker: &WorkerEntry,
        req: &crate::hub_task::WorkerTaskRequest,
    ) -> Result<String> {
        crate::hub_task::submit_to_worker(&self.shared, &self.cfg, worker, req)
    }

    fn notify_owner(&self, id: &str, owner: &str, message: &str, urgent: bool) -> Result<()> {
        crate::hub_report::enqueue_owner_notice(
            &self.cfg,
            &self.shared.db,
            id,
            owner,
            message,
            urgent,
        )
    }
}
