use super::*;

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
}

// ------------------------------------------------------------ real world

pub struct RealGh<'a> {
    pub cfg: &'a Config,
    pub config_path: &'a std::path::Path,
    pub gh: String,
}

impl RealGh<'_> {
    fn run(&self, repo: &str, args: &[String]) -> Result<Vec<u8>> {
        let mut cmd = std::process::Command::new(&self.gh);
        crate::gh_token::apply_std(&mut cmd, self.cfg, Some(self.config_path), Some(repo));
        cmd.args(args).stdin(std::process::Stdio::null());
        let out = crate::util::output_with_timeout(&mut cmd, Duration::from_secs(60))
            .context("run gh")?;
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
    [
        kind,
        "list",
        "--repo",
        repo,
        "--label",
        label,
        "--state",
        "open",
        "--limit",
        "50",
        "--json",
        "number,title,labels",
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
        })
        .collect())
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
        } else {
            out.push(pr);
        }
    }
    out.sort_by_key(|i| i.number);
    out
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

    fn comment(&self, repo: &str, issue: i64, body: &str) -> Result<()> {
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
}

pub struct RealStatus {
    pub shared: Arc<crate::app::Shared>,
}

/// GET a worker's `/status` (no token; tailnet only). Blocking.
pub fn http_status(url: &str, timeout: Duration) -> Result<Value> {
    let resp = ureq::AgentBuilder::new()
        .timeout(timeout)
        .build()
        .get(url)
        .call()
        .map_err(|e| anyhow::anyhow!("GET {url}: {e}"))?;
    Ok(resp.into_json()?)
}

impl StatusApi for RealStatus {
    fn fetch(&self, w: &WorkerEntry) -> Result<Value> {
        if w.local {
            return Ok(self.shared.status_json());
        }
        http_status(&w.status_url, Duration::from_secs(10))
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
        crate::tincan::send_message(&self.cfg, agent, message, urgent)
    }

    fn now_hm(&self) -> (u32, u32) {
        self.cfg.display_timezone.now_local_hm()
    }
}
