//! Confirm-gated `gh issue edit --add-label` for hub intake labels.
//! Off unless `[telegram.agent] allow_issue_labels` and `[hub] enabled`.

use crate::config::{Config, RepoEntry};
use crate::github_auth::redact_secrets;
use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use std::process::Command;

pub fn hub_repo(cfg: &Config, name: &str) -> Option<RepoEntry> {
    if !cfg.hub.enabled {
        return None;
    }
    cfg.enabled_watch_repos()
        .into_iter()
        .filter(|r| !r.github.is_empty())
        .filter(|r| cfg.hub.repos.is_empty() || cfg.hub.repos.iter().any(|n| n == &r.name))
        .find(|r| r.name.eq_ignore_ascii_case(name) || r.github.eq_ignore_ascii_case(name))
}

fn is_class_or_intake(cfg: &Config, label: &str) -> bool {
    let hub = &cfg.hub;
    hub.intake_labels
        .iter()
        .any(|l| l.eq_ignore_ascii_case(label))
        || (!hub.proof_class_label.is_empty() && hub.proof_class_label.eq_ignore_ascii_case(label))
        || (!hub.coding_class_label.is_empty()
            && hub.coding_class_label.eq_ignore_ascii_case(label))
        || cfg.is_class_list_label(label)
}

fn intake_label(cfg: &Config, label: &str) -> bool {
    cfg.hub
        .intake_labels
        .iter()
        .any(|l| l.eq_ignore_ascii_case(label))
}

/// Plain-language refusal, or the Confirm summary.
pub fn proposal(cfg: &Config, repo: &str, issue: i64, label: &str) -> Result<String, String> {
    let entry = gate(cfg, repo, label)?;
    Ok(format!(
        "Add intake label {label} to {}#{issue}?\nclass list: this label is hub intake (the hub picks the host).",
        entry.github
    ))
}

fn gate(cfg: &Config, repo: &str, label: &str) -> Result<RepoEntry, String> {
    if !cfg.telegram.agent.enabled {
        return Err("telegram agent is off".into());
    }
    if !cfg.telegram.agent.allow_issue_labels {
        return Err("issue labels are off (telegram.agent.allow_issue_labels)".into());
    }
    if !cfg.hub.enabled {
        return Err(crate::hub_command::not_hub_here(cfg));
    }
    let Some(entry) = hub_repo(cfg, repo) else {
        return Err(format!("{repo} is not a hub repo"));
    };
    if !intake_label(cfg, label) {
        return Err(format!("{label} is not a hub intake label"));
    }
    Ok(entry)
}

fn gh(
    cfg: &Config,
    config_path: &Path,
    repo: &str,
    args: &[String],
) -> Result<std::process::Output, String> {
    let cli = if cfg.github.cli.trim().is_empty() {
        "gh".to_string()
    } else {
        cfg.github.cli.clone()
    };
    let bin = crate::shadow::resolve_github_cli(&cli)
        .map(|p| p.display().to_string())
        .unwrap_or(cli);
    let mut cmd = Command::new(&bin);
    crate::gh_token::apply_std(&mut cmd, cfg, Some(config_path), Some(repo));
    cmd.args(args).stdin(std::process::Stdio::null());
    crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(30))
        .map_err(|e| format!("gh failed to start: {e}"))
}

fn label_names(raw: &[u8]) -> Result<Vec<String>, String> {
    let v: Value =
        serde_json::from_slice(raw).map_err(|_| "could not read issue labels".to_string())?;
    let Some(arr) = v.get("labels").and_then(|x| x.as_array()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in arr {
        if let Some(name) = item.as_str() {
            out.push(name.to_string());
        } else if let Some(name) = item.get("name").and_then(|n| n.as_str()) {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

/// One `gh issue view` (read) then at most one `gh issue edit --add-label`.
pub fn apply(
    cfg: &Config,
    config_path: &Path,
    repo: &str,
    issue: i64,
    label: &str,
) -> Result<String, String> {
    let entry = gate(cfg, repo, label)?;
    let slug = entry.github.clone();
    let view = gh(
        cfg,
        config_path,
        &slug,
        &[
            "issue".into(),
            "view".into(),
            issue.to_string(),
            "--repo".into(),
            slug.clone(),
            "--json".into(),
            "labels".into(),
        ],
    )?;
    if !view.status.success() {
        return Err(format!(
            "could not read issue: {}",
            redact_secrets(&String::from_utf8_lossy(&view.stderr))
        ));
    }
    let names = label_names(&view.stdout)?;
    let others: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| is_class_or_intake(cfg, n) && !n.eq_ignore_ascii_case(label))
        .collect();
    if !others.is_empty() {
        return Err(format!(
            "not labelled: issue already has {} (one class label)",
            others.join(", ")
        ));
    }
    if names.iter().any(|n| n.eq_ignore_ascii_case(label)) {
        return Ok(format!("{slug}#{issue} already has {label}"));
    }
    let edit = gh(
        cfg,
        config_path,
        &slug,
        &[
            "issue".into(),
            "edit".into(),
            issue.to_string(),
            "--repo".into(),
            slug.clone(),
            "--add-label".into(),
            label.to_string(),
        ],
    )?;
    if !edit.status.success() {
        return Err(format!(
            "label failed: {}",
            redact_secrets(&String::from_utf8_lossy(&edit.stderr))
        ));
    }
    Ok(format!("labelled {slug}#{issue} with {label}"))
}
