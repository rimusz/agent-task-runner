//! `atr hub cycles | reset`: inspect open hub cycles and close stuck ones.

use crate::config::Config;
use crate::db::{Db, HubLane};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

/// Parse `<owner/repo>#<n>`, `<repo>#<n>`, `<owner/repo> <n>`, or `<repo> <n>`.
pub fn parse_target(
    cfg: &Config,
    db: &Db,
    target: &str,
    issue_arg: Option<i64>,
) -> Result<(String, i64)> {
    let target = target.trim();
    if target.is_empty() {
        bail!("expected <repo>#<issue> or <repo> <issue>");
    }
    let (repo_part, issue) = if let Some((r, n_str)) = target.split_once('#') {
        if issue_arg.is_some() {
            bail!("pass the issue number either after `#` or as a second argument, not both");
        }
        let n: i64 = n_str
            .trim()
            .parse()
            .with_context(|| format!("invalid issue number in {target:?}"))?;
        (r.trim(), n)
    } else if let Some(n) = issue_arg {
        (target, n)
    } else {
        bail!("expected <repo>#<issue> or <repo> <issue>");
    };
    if issue <= 0 {
        bail!("issue number must be positive (got {issue})");
    }
    let repo = resolve_repo_slug(cfg, db, repo_part)?;
    Ok((repo, issue))
}

fn resolve_repo_slug(cfg: &Config, db: &Db, repo_part: &str) -> Result<String> {
    if repo_part.is_empty() {
        bail!("missing repo before `#`");
    }
    if repo_part.contains('/') {
        let mut parts = repo_part.split('/');
        let owner = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        if owner.is_empty() || name.is_empty() || parts.next().is_some() {
            bail!("repo {repo_part:?} must look like owner/repo");
        }
        return Ok(repo_part.to_string());
    }
    if let Some(entry) = cfg.resolve_repo_filter(repo_part) {
        if !entry.github.is_empty() {
            return Ok(entry.github);
        }
    }
    let mut matches: Vec<String> = Vec::new();
    for l in db.hub_all_lanes()? {
        if l.repo
            .rsplit('/')
            .next()
            .is_some_and(|n| n.eq_ignore_ascii_case(repo_part))
            && !matches.contains(&l.repo)
        {
            matches.push(l.repo);
        }
    }
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => bail!("unknown repo {repo_part:?}; pass <owner/repo>#<issue>"),
        _ => bail!(
            "ambiguous repo {repo_part:?} (matches {}); pass <owner/repo>#<issue>",
            matches.join(", ")
        ),
    }
}

/// Group `hub_lanes` by `(repo, issue)` into cycle snapshots.
/// Returns open cycles only unless `include_all` is true.
pub fn cycles(db: &Db, include_all: bool) -> Result<Vec<Value>> {
    let lanes = db.hub_all_lanes()?;
    let now = jiff::Timestamp::now();
    let mut groups: Vec<((String, i64), Vec<HubLane>)> = Vec::new();
    for l in lanes {
        if let Some((_, list)) = groups
            .iter_mut()
            .find(|((r, i), _)| r == &l.repo && *i == l.issue)
        {
            list.push(l);
        } else {
            groups.push(((l.repo.clone(), l.issue), vec![l]));
        }
    }
    let mut out = Vec::new();
    for ((repo, issue), list) in groups {
        let v = crate::hub::verdict(&list);
        let open = v.is_none();
        if !include_all && !open {
            continue;
        }
        let age_secs = crate::hub::cycle_age(&list, now).map(|d| d.as_secs());
        let created = list
            .iter()
            .map(|l| l.created.as_str())
            .filter(|s| !s.is_empty())
            .min()
            .unwrap_or("")
            .to_string();
        let head_sha = list
            .iter()
            .find_map(|l| (!l.head_sha.is_empty()).then(|| l.head_sha.clone()))
            .unwrap_or_default();
        let labels_sig = list
            .iter()
            .find_map(|l| (!l.labels_sig.is_empty()).then(|| l.labels_sig.clone()))
            .unwrap_or_default();
        let lane_rows: Vec<Value> = list
            .iter()
            .map(|l| {
                json!({
                    "lane": if l.lane.is_empty() { "whole" } else { l.lane.as_str() },
                    "worker": l.worker,
                    "label": l.label,
                    "state": l.state,
                    "tries": l.tries,
                    "misses": l.misses,
                    "task_key": l.task_key,
                    "detail": l.detail,
                    "route_reason": l.route_reason,
                    "created": l.created,
                })
            })
            .collect();
        out.push(json!({
            "repo": repo,
            "issue": issue,
            "open": open,
            "verdict": v,
            "created": created,
            "age_secs": age_secs,
            "head_sha": head_sha,
            "labels_sig": labels_sig,
            "lanes": lane_rows,
        }));
    }
    Ok(out)
}

fn fmt_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    }
}

pub fn cycles_text(rows: &[Value], include_all: bool) -> String {
    if rows.is_empty() {
        return if include_all {
            "no hub cycles recorded\n".to_string()
        } else {
            "no open hub cycles\n".to_string()
        };
    }
    let mut out = String::new();
    for r in rows {
        let repo = r.get("repo").and_then(|v| v.as_str()).unwrap_or("");
        let issue = r.get("issue").and_then(|v| v.as_i64()).unwrap_or(0);
        let status = r.get("verdict").and_then(|v| v.as_str()).unwrap_or("open");
        let age = r
            .get("age_secs")
            .and_then(|v| v.as_u64())
            .map(|s| format!(" age={}", fmt_age(s)))
            .unwrap_or_default();
        let sha = r
            .get("head_sha")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| format!(" sha={}", &s[..s.len().min(7)]))
            .unwrap_or_default();
        out.push_str(&format!("{repo}#{issue} [{status}]{age}{sha}\n"));
        if let Some(lanes) = r.get("lanes").and_then(|v| v.as_array()) {
            for l in lanes {
                let g = |k: &str| l.get(k).and_then(|v| v.as_str()).unwrap_or("");
                let tries = l.get("tries").and_then(|v| v.as_i64()).unwrap_or(0);
                let key = match g("task_key") {
                    "" => String::new(),
                    k => format!(" ({k})"),
                };
                let moved = if tries > 0 { " (moved/retried)" } else { "" };
                let detail = match g("detail") {
                    "" => String::new(),
                    d => format!(" — {d}"),
                };
                let route = match g("route_reason") {
                    "" => String::new(),
                    r => format!(" [{r}]"),
                };
                out.push_str(&format!(
                    "  {} -> {}: {}{key}{moved}{detail}{route}\n",
                    g("lane"),
                    g("worker"),
                    g("state")
                ));
            }
        }
    }
    out
}

/// Close a hub cycle by dropping its `hub_lanes` / `hub_wakes` rows and
/// recording a `cycle_reset` event in `hub_events`.
pub fn reset(
    cfg: &Config,
    db: &Db,
    target: &str,
    issue_arg: Option<i64>,
    reason: Option<&str>,
) -> Result<String> {
    let (repo, issue) = parse_target(cfg, db, target, issue_arg)?;
    let n = db.hub_reset_issue(&repo, issue)?;
    if n == 0 {
        return Ok(format!("{repo}#{issue}: no hub cycle found\n"));
    }
    let why = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("manual reset");
    let _ = db.hub_record_event(&repo, issue, "", "cycle_reset", why);
    Ok(format!(
        "closed hub cycle {repo}#{issue} (dropped {n} lane row(s))\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg(dir: &std::path::Path) -> Config {
        crate::config::parse_config_toml(&format!(
            r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "nixer-app"
path = "{}"
github = "NixerTechnologies/nixer-app"
"#,
            dir.display()
        ))
        .unwrap()
    }

    #[test]
    fn parse_target_supports_slug_and_short_repo_forms() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_cfg(dir.path());
        let db = Db::open(&dir.path().join("s.db")).unwrap();

        assert_eq!(
            parse_target(&cfg, &db, "NixerTechnologies/nixer-app#350", None).unwrap(),
            ("NixerTechnologies/nixer-app".into(), 350)
        );
        assert_eq!(
            parse_target(&cfg, &db, "nixer-app#350", None).unwrap(),
            ("NixerTechnologies/nixer-app".into(), 350)
        );
        assert_eq!(
            parse_target(&cfg, &db, "NixerTechnologies/nixer-app", Some(350)).unwrap(),
            ("NixerTechnologies/nixer-app".into(), 350)
        );
        assert_eq!(
            parse_target(&cfg, &db, "nixer-app", Some(350)).unwrap(),
            ("NixerTechnologies/nixer-app".into(), 350)
        );
        assert!(parse_target(&cfg, &db, "nixer-app#350", Some(350)).is_err());
        assert!(parse_target(&cfg, &db, "unknown#350", None).is_err());
        assert!(parse_target(&cfg, &db, "nixer-app#0", None).is_err());
        assert!(parse_target(&cfg, &db, "nixer-app", None).is_err());
    }

    #[test]
    fn cycles_lists_open_by_default_and_reset_closes_and_logs_event() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_cfg(dir.path());
        let db = Db::open(&dir.path().join("s.db")).unwrap();

        assert_eq!(
            cycles_text(&cycles(&db, false).unwrap(), false),
            "no open hub cycles\n"
        );

        let open_lane = HubLane {
            repo: "NixerTechnologies/nixer-app".into(),
            issue: 350,
            lane: "ios".into(),
            intake: "atr:test".into(),
            kind: "proof".into(),
            worker: "m1".into(),
            label: "atr:m1:ios".into(),
            state: "assigned".into(),
            head_sha: "abcdef1234567890".into(),
            labels_sig: "atr:m1:ios,atr:test".into(),
            ..HubLane::default()
        };
        let done_lane = HubLane {
            repo: "NixerTechnologies/nixer-app".into(),
            issue: 349,
            lane: String::new(),
            intake: "atr:code".into(),
            kind: "coding".into(),
            worker: "mini".into(),
            label: "atr:mini".into(),
            state: "passed".into(),
            ..HubLane::default()
        };
        db.hub_replace_issue("NixerTechnologies/nixer-app", 350, &[open_lane])
            .unwrap();
        db.hub_replace_issue("NixerTechnologies/nixer-app", 349, &[done_lane])
            .unwrap();

        let open = cycles(&db, false).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["issue"], 350);
        assert_eq!(open[0]["open"], true);
        let text = cycles_text(&open, false);
        assert!(
            text.contains("NixerTechnologies/nixer-app#350 [open]"),
            "{text}"
        );
        assert!(text.contains("sha=abcdef1"), "{text}");
        assert!(text.contains("ios -> m1: assigned"), "{text}");
        assert!(!text.contains("#349"), "{text}");

        let all = cycles(&db, true).unwrap();
        assert_eq!(all.len(), 2);

        let out = reset(&cfg, &db, "nixer-app#350", None, Some("stuck on m1")).unwrap();
        assert!(
            out.contains("closed hub cycle NixerTechnologies/nixer-app#350"),
            "{out}"
        );
        assert!(cycles(&db, false).unwrap().is_empty());
        let events = db
            .hub_events_for("NixerTechnologies/nixer-app", 350)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "cycle_reset");
        assert_eq!(events[0].detail, "stuck on m1");

        let again = reset(&cfg, &db, "NixerTechnologies/nixer-app#350", None, None).unwrap();
        assert!(again.contains("no hub cycle found"), "{again}");
    }
}
