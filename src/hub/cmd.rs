//! `atr hub cycles | reset`: inspect open hub cycles and close stuck ones.

use crate::config::Config;
use crate::db::{Db, HubLane};
use crate::util::ResultLogExt;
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
    for r in crate::hub::pr_watch::load_records(db) {
        if r.repo
            .rsplit('/')
            .next()
            .is_some_and(|n| n.eq_ignore_ascii_case(repo_part))
            && !matches.contains(&r.repo)
        {
            matches.push(r.repo);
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

fn pr_watch_json(rec: &crate::hub::pr_watch::PrWatchRecord, max_tries: u32) -> Value {
    json!({
        "item_kind": rec.item_kind,
        "head_branch": rec.head_branch,
        "head_sha": rec.head_sha,
        "last_result": rec.last_result,
        "last_detail": rec.last_detail,
        "tries_used": rec.tries_used,
        "max_tries": max_tries,
        "unresolved_threads": rec.unresolved_threads,
        "failing_checks": rec.failing_checks,
        "next_action": rec.next_action,
        "sent_back": rec.sent_back,
        "sent_back_to": rec.sent_back_to,
        "last_checked_at": rec.last_checked_at,
    })
}

/// Group `hub_lanes` by `(repo, issue)` into cycle snapshots, enriched with
/// any per-PR watch state (#511).
/// Returns open cycles only unless `include_all` is true.
pub fn cycles(db: &Db, include_all: bool) -> Result<Vec<Value>> {
    cycles_with_max_tries(db, include_all, 2)
}

/// Same as [`cycles`] with the configured `pr_watch_max_tries` for display.
pub fn cycles_with_max_tries(db: &Db, include_all: bool, max_tries: u32) -> Result<Vec<Value>> {
    let lanes = db.hub_all_lanes()?;
    let pr_records = crate::hub::pr_watch::load_records(db);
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
    let mut seen_pr: std::collections::HashSet<(String, i64)> = std::collections::HashSet::new();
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
        let mut row = json!({
            "repo": repo,
            "issue": issue,
            "open": open,
            "verdict": v,
            "created": created,
            "age_secs": age_secs,
            "head_sha": head_sha,
            "labels_sig": labels_sig,
            "lanes": lane_rows,
        });
        if let Some(rec) = pr_records
            .iter()
            .find(|r| r.repo == repo && r.number == issue)
        {
            seen_pr.insert((repo.clone(), issue));
            row["pr_watch"] = pr_watch_json(rec, max_tries);
        }
        out.push(row);
    }
    for rec in &pr_records {
        if seen_pr.contains(&(rec.repo.clone(), rec.number)) {
            continue;
        }
        // PR watch rows are observation/retry state, not open hub cycles (#511):
        // keep `"open": false` so `split::open_cycles` and `atr service install`
        // do not treat them as blocking open cycles.
        out.push(json!({
            "kind": "pr_watch",
            "repo": rec.repo,
            "issue": rec.number,
            "open": false,
            "verdict": Value::Null,
            "head_sha": rec.head_sha,
            "lanes": [],
            "pr_watch": pr_watch_json(rec, max_tries),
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
    let has_cycle = rows
        .iter()
        .any(|r| r.get("kind").and_then(|v| v.as_str()) != Some("pr_watch"));
    if rows.is_empty() {
        return if include_all {
            "no hub cycles recorded\n".to_string()
        } else {
            "no open hub cycles\n".to_string()
        };
    }
    let mut out = String::new();
    if !has_cycle {
        out.push_str(if include_all {
            "no hub cycles recorded\n"
        } else {
            "no open hub cycles\n"
        });
    }
    for r in rows {
        let repo = r.get("repo").and_then(|v| v.as_str()).unwrap_or("");
        let issue = r.get("issue").and_then(|v| v.as_i64()).unwrap_or(0);
        let sha = r
            .get("head_sha")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| format!(" sha={}", crate::hub::pr_watch::short_sha(s)))
            .unwrap_or_default();
        if r.get("kind").and_then(|v| v.as_str()) == Some("pr_watch") {
            if let Some(pw) = r.get("pr_watch") {
                let res = pw
                    .get("last_result")
                    .and_then(|v| v.as_str())
                    .unwrap_or("watched");
                let tries = pw.get("tries_used").and_then(|v| v.as_u64()).unwrap_or(0);
                let max = pw.get("max_tries").and_then(|v| v.as_u64()).unwrap_or(2);
                let next = pw
                    .get("next_action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("none");
                let detail = pw
                    .get("last_detail")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "{repo}#{issue} [pr-watch: {res}]{sha} tries={tries}/{max} next={next}{detail}\n"
                ));
            }
            continue;
        }
        let status = r.get("verdict").and_then(|v| v.as_str()).unwrap_or("open");
        let age = r
            .get("age_secs")
            .and_then(|v| v.as_u64())
            .map(|s| format!(" age={}", fmt_age(s)))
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
        if let Some(pw) = r.get("pr_watch") {
            let res = pw
                .get("last_result")
                .and_then(|v| v.as_str())
                .unwrap_or("watched");
            let tries = pw.get("tries_used").and_then(|v| v.as_u64()).unwrap_or(0);
            let max = pw.get("max_tries").and_then(|v| v.as_u64()).unwrap_or(2);
            let next = pw
                .get("next_action")
                .and_then(|v| v.as_str())
                .unwrap_or("none");
            let detail = pw
                .get("last_detail")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  pr-watch: {res} tries={tries}/{max} next={next}{detail}\n"
            ));
        }
    }
    out
}

/// Close a hub cycle by dropping its `hub_lanes` / `hub_wakes` rows (and any
/// stored per-PR watch record for that repo/number, except the lock of a fix
/// task still in flight) and recording a `cycle_reset` event in `hub_events`.
pub fn reset(
    cfg: &Config,
    db: &Db,
    target: &str,
    issue_arg: Option<i64>,
    reason: Option<&str>,
) -> Result<String> {
    use crate::hub::pr_watch::WatchReset;
    let (repo, issue) = parse_target(cfg, db, target, issue_arg)?;
    let n = db.hub_reset_issue(&repo, issue)?;
    let watch = crate::hub::pr_watch::reset_record(db, &repo, issue)?;
    let had_watch = watch != WatchReset::None;
    if n == 0 && !had_watch {
        return Ok(format!("{repo}#{issue}: no hub cycle found\n"));
    }
    let why = reason
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("manual reset");
    db.hub_record_event(&repo, issue, "", "cycle_reset", why)
        .or_log("db.hub_record_event");
    let kept = match &watch {
        WatchReset::KeptLock(key) => {
            format!("; kept the lock on fix {key} until the worker says it finished")
        }
        _ => String::new(),
    };
    if n == 0 {
        Ok(format!(
            "cleared PR watch record for {repo}#{issue}{kept}\n"
        ))
    } else if had_watch {
        Ok(format!(
            "closed hub cycle {repo}#{issue} (dropped {n} lane row(s) and cleared PR watch record{kept})\n"
        ))
    } else {
        Ok(format!(
            "closed hub cycle {repo}#{issue} (dropped {n} lane row(s))\n"
        ))
    }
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
name = "app-repo"
path = "{}"
github = "ExampleOrg/app-repo"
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
            parse_target(&cfg, &db, "ExampleOrg/app-repo#350", None).unwrap(),
            ("ExampleOrg/app-repo".into(), 350)
        );
        assert_eq!(
            parse_target(&cfg, &db, "app-repo#350", None).unwrap(),
            ("ExampleOrg/app-repo".into(), 350)
        );
        assert_eq!(
            parse_target(&cfg, &db, "ExampleOrg/app-repo", Some(350)).unwrap(),
            ("ExampleOrg/app-repo".into(), 350)
        );
        assert_eq!(
            parse_target(&cfg, &db, "app-repo", Some(350)).unwrap(),
            ("ExampleOrg/app-repo".into(), 350)
        );
        assert!(parse_target(&cfg, &db, "app-repo#350", Some(350)).is_err());
        assert!(parse_target(&cfg, &db, "unknown#350", None).is_err());
        assert!(parse_target(&cfg, &db, "app-repo#0", None).is_err());
        assert!(parse_target(&cfg, &db, "app-repo", None).is_err());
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
            repo: "ExampleOrg/app-repo".into(),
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
            repo: "ExampleOrg/app-repo".into(),
            issue: 349,
            lane: String::new(),
            intake: "atr:code".into(),
            kind: "coding".into(),
            worker: "mhost".into(),
            label: "atr:mhost".into(),
            state: "passed".into(),
            ..HubLane::default()
        };
        db.hub_replace_issue("ExampleOrg/app-repo", 350, &[open_lane])
            .unwrap();
        db.hub_replace_issue("ExampleOrg/app-repo", 349, &[done_lane])
            .unwrap();

        let open = cycles(&db, false).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["issue"], 350);
        assert_eq!(open[0]["open"], true);
        let text = cycles_text(&open, false);
        assert!(text.contains("ExampleOrg/app-repo#350 [open]"), "{text}");
        assert!(text.contains("sha=abcdef1"), "{text}");
        assert!(text.contains("ios -> m1: assigned"), "{text}");
        assert!(!text.contains("#349"), "{text}");

        let all = cycles(&db, true).unwrap();
        assert_eq!(all.len(), 2);

        let out = reset(&cfg, &db, "app-repo#350", None, Some("stuck on m1")).unwrap();
        assert!(
            out.contains("closed hub cycle ExampleOrg/app-repo#350"),
            "{out}"
        );
        assert!(cycles(&db, false).unwrap().is_empty());
        let events = db.hub_events_for("ExampleOrg/app-repo", 350).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "cycle_reset");
        assert_eq!(events[0].detail, "stuck on m1");

        let again = reset(&cfg, &db, "ExampleOrg/app-repo#350", None, None).unwrap();
        assert!(again.contains("no hub cycle found"), "{again}");
    }

    #[test]
    fn cycles_shows_pr_watch_state_tries_and_next_action() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_cfg(dir.path());
        let db = Db::open(&dir.path().join("s.db")).unwrap();

        crate::hub::pr_watch::save_record(
            &db,
            &crate::hub::pr_watch::PrWatchRecord {
                repo: "ExampleOrg/app-repo".into(),
                number: 42,
                item_kind: "pr".into(),
                head_branch: "feat/fix".into(),
                base_branch: "main".into(),
                head_sha: "abcdef123456".into(),
                last_result: "red_check".into(),
                last_detail: "red checks: linux".into(),
                tries_used: 1,
                next_action: "fix queued (app-repo-pr-42-fix-1)".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let rows = cycles_with_max_tries(&db, false, 2).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["kind"], "pr_watch");
        assert_eq!(rows[0]["open"], false);
        assert_eq!(rows[0]["pr_watch"]["last_result"], "red_check");
        assert_eq!(rows[0]["pr_watch"]["tries_used"], 1);
        assert_eq!(rows[0]["pr_watch"]["max_tries"], 2);
        let text = cycles_text(&rows, false);
        assert!(text.contains("no open hub cycles"), "{text}");
        assert!(text.contains("ExampleOrg/app-repo#42"), "{text}");
        assert!(text.contains("[pr-watch: red_check]"), "{text}");
        assert!(text.contains("tries=1/2"), "{text}");
        assert!(
            text.contains("next=fix queued (app-repo-pr-42-fix-1)"),
            "{text}"
        );
        assert!(text.contains("red checks: linux"), "{text}");

        // `atr hub reset` clears the stored PR watch record too.
        let cleared = reset(&cfg, &db, "app-repo#42", None, Some("clear watch")).unwrap();
        assert!(
            cleared.contains("cleared PR watch record for ExampleOrg/app-repo#42"),
            "{cleared}"
        );
        assert!(crate::hub::pr_watch::load_record(&db, "ExampleOrg/app-repo", 42).is_none());
        assert_eq!(
            cycles_text(&cycles_with_max_tries(&db, false, 2).unwrap(), false),
            "no open hub cycles\n"
        );
    }
}
