//! Driver planner: split a large issue into linked child tasks.

use crate::config::{Config, PlannerMode, Provider};
use crate::db::{Db, Task};
use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;

pub const PLAN_SCHEMA: &str = r#"{"type":"object","properties":{"subtasks":{"type":"array","items":{"type":"object","properties":{"title":{"type":"string"},"prompt":{"type":"string"},"provider_hint":{"type":"string"},"deps":{"type":"array","items":{"type":"string"}}},"required":["title","prompt"]}}},"required":["subtasks"]}"#;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Subtask {
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub provider_hint: String,
    #[serde(default)]
    pub deps: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Plan {
    #[serde(default)]
    pub subtasks: Vec<Subtask>,
}

pub fn should_plan(cfg: &Config, body: &str) -> bool {
    match cfg.planner.mode {
        PlannerMode::Off => false,
        PlannerMode::Always => true,
        PlannerMode::Auto => body.chars().count() >= cfg.planner.auto_chars,
    }
}

pub fn is_driver_role(role: &str) -> bool {
    matches!(role, "plan" | "review")
}

/// Planner instructions. Static text: the same for every plan run.
pub fn planner_instructions() -> String {
    format!(
        "## Planner\n\
         You are a read-only planner. Do not edit files, run writes, or commit.\n\
         Read the issue and the repository. Split the work only if it needs\n\
         more than one independent change.\n\
         Return JSON matching this schema:\n{PLAN_SCHEMA}\n\
         deps is a list of earlier subtask titles this one must wait for.\n\
         provider_hint is an optional atr provider name (claude, grok, …).\n\
         Keep at most a handful of subtasks. If the issue is one change,\n\
         return a single subtask.\n"
    )
}

/// The plan run's prompt. When `rendered` carries atr's stable prefix and the
/// variable marker, the planner text goes after the marker (before the
/// messages), so a plan run and a normal run share the cached prefix bytes
/// (#629). A prompt without the marker gets the planner text first.
pub fn plan_prompt(rendered: &str) -> String {
    if rendered.contains(crate::prompt::VARIABLE_MARKER) {
        crate::task::insert_before_messages(rendered, &planner_instructions())
    } else {
        format!("{}\n---\n\n{rendered}", planner_instructions())
    }
}

/// The run's stable prefix, then the plan args for a plan run. The prefix is
/// built from the provider as configured, before `apply_plan_args` changes
/// grok's `permission_mode`, so the provider contract line (and the prefix
/// hash) is the same for a plan run and a normal run (#629).
pub fn stable_prefix_for_role(
    cfg: &Config,
    p: &mut Provider,
    role: &str,
    repo: &std::path::Path,
    prompt_file: Option<&std::path::Path>,
) -> String {
    let prefix = crate::prompt::assemble_stable_with(cfg, p, repo, prompt_file);
    if role == "plan" {
        apply_plan_args(p, cfg.planner.max_turns);
    }
    prefix
}

pub fn apply_plan_args(p: &mut Provider, max_turns: u32) {
    strip_output_format(&mut p.args);
    if p.kind == "grok" {
        p.permission_mode = "plan".into();
        p.plugin = false;
    }
    p.extra_args.extend([
        "--max-turns".into(),
        max_turns.max(1).to_string(),
        "--output-format".into(),
        "json".into(),
        "--json-schema".into(),
        PLAN_SCHEMA.into(),
    ]);
}

fn strip_output_format(args: &mut Vec<String>) {
    let mut out = Vec::with_capacity(args.len());
    let mut skip = false;
    for a in args.drain(..) {
        if skip {
            skip = false;
            continue;
        }
        if a == "--output-format" {
            skip = true;
            continue;
        }
        out.push(a);
    }
    *args = out;
}

pub fn parse_plan(text: &str) -> Result<Plan> {
    if let Some(p) = parse_plan_value(&first_json_value(text)?) {
        return Ok(trim_plan(p));
    }
    anyhow::bail!("planner result was not a subtask list")
}

fn parse_plan_value(v: &Value) -> Option<Plan> {
    if let Ok(p) = serde_json::from_value::<Plan>(v.clone()) {
        if !p.subtasks.is_empty() || v.get("subtasks").is_some() {
            return Some(p);
        }
    }
    for key in ["structuredOutput", "structured_output", "result"] {
        if let Some(inner) = v.get(key) {
            if let Some(p) = parse_plan_value(inner) {
                return Some(p);
            }
            if let Some(s) = inner.as_str() {
                if let Ok(p) = parse_plan(s) {
                    return Some(p);
                }
            }
        }
    }
    None
}

pub fn first_json_value(text: &str) -> Result<Value> {
    let t = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return Ok(v);
    }
    if let Some(block) = fenced_json(t) {
        if let Ok(v) = serde_json::from_str::<Value>(block) {
            return Ok(v);
        }
    }
    if let Some((start, end)) = find_object(t) {
        if let Ok(v) = serde_json::from_str::<Value>(&t[start..end]) {
            return Ok(v);
        }
    }
    anyhow::bail!("no JSON object in planner output")
}

pub fn fenced_json(text: &str) -> Option<&str> {
    let after = text.split_once("```")?;
    let rest = after.1.trim_start();
    let rest = rest
        .strip_prefix("json")
        .or_else(|| rest.strip_prefix("JSON"))
        .unwrap_or(rest)
        .trim_start_matches(['\r', '\n']);
    let (body, _) = rest.split_once("```")?;
    Some(body.trim())
}

fn find_object(text: &str) -> Option<(usize, usize)> {
    let start = text.find('{')?;
    let mut depth = 0i32;
    for (i, c) in text[start..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((start, start + i + 1));
                }
            }
            _ => {}
        }
    }
    None
}

fn trim_plan(mut plan: Plan) -> Plan {
    plan.subtasks
        .retain(|s| !s.title.trim().is_empty() && !s.prompt.trim().is_empty());
    plan
}

/// Turn a successful plan into child tasks. Returns child keys.
pub fn apply_plan(db: &Db, parent: &Task, plan: &Plan, max_subtasks: u32) -> Result<Vec<String>> {
    let cap = max_subtasks.max(1) as usize;
    let subs: Vec<_> = plan.subtasks.iter().take(cap).collect();
    if subs.is_empty() {
        db.set_task_role(&parent.key, "worker")?;
        return Ok(Vec::new());
    }
    if subs.len() == 1 {
        db.set_task_role(&parent.key, "worker")?;
        if !subs[0].provider_hint.is_empty() {
            db.set_provider_hint(&parent.key, &subs[0].provider_hint)?;
        }
        if !subs[0].title.is_empty() {
            db.set_task_title(&parent.key, &subs[0].title)?;
        }
        db.enqueue_message(&parent.key, &subs[0].prompt, "planner")?;
        return Ok(vec![parent.key.clone()]);
    }

    db.set_task_role(&parent.key, "parent")?;
    db.set_status(&parent.key, "waiting")?;
    // The parent's limits as stored now: a follow-up may have changed them
    // while it planned.
    let limits = db
        .get_task(&parent.key)?
        .map_or(parent.kill_switch, |t| t.kill_switch);
    let mut keys = Vec::new();
    let mut title_to_key = Vec::new();
    for (i, sub) in subs.iter().enumerate() {
        let key = format!("{}-s{}", parent.key, i + 1);
        db.upsert_task(&key, parent.repo.as_deref().unwrap_or(""), parent.issue)?;
        db.set_parent_key(&key, &parent.key)?;
        db.set_task_role(&key, "worker")?;
        db.set_task_title(&key, &sub.title)?;
        if !sub.provider_hint.is_empty() {
            db.set_provider_hint(&key, &sub.provider_hint)?;
        }
        if parent.shadow {
            db.mark_shadow(&key)?;
        }
        if parent.check_only {
            db.set_check_only(&key, true)?;
        }
        // #667: a limit set on the planning task caps its subtasks too,
        // unless a subtask already sets that key itself.
        if !limits.is_off() {
            db.inherit_task_kill_switch(&key, &limits)?;
        }
        keys.push(key.clone());
        title_to_key.push((sub.title.to_ascii_lowercase(), key));
    }
    for (i, sub) in subs.iter().enumerate() {
        let child = &keys[i];
        let deps = resolve_deps(&sub.deps, &title_to_key, &keys);
        if !deps.is_empty() {
            if let Err(e) = crate::deps::set_after(db, child, &deps) {
                tracing::warn!(task = %child, "plan after rejected: {e:#}");
            }
        }
        db.enqueue_message(child, &sub.prompt, "planner")?;
        db.set_status(child, "queued")?;
    }
    Ok(keys)
}

fn resolve_deps(deps: &[String], titles: &[(String, String)], keys: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for d in deps {
        let t = d.trim();
        if t.is_empty() {
            continue;
        }
        if keys.iter().any(|k| k == t) {
            out.push(t.to_string());
            continue;
        }
        let low = t.to_ascii_lowercase();
        if let Some((_, key)) = titles.iter().find(|(title, _)| title == &low) {
            out.push(key.clone());
            continue;
        }
        if let Some(n) = t
            .strip_prefix('s')
            .or_else(|| t.strip_prefix('S'))
            .and_then(|s| s.parse::<usize>().ok())
            .or_else(|| t.parse::<usize>().ok())
        {
            if n > 0 && n <= keys.len() {
                out.push(keys[n - 1].clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grok_cfg(dir: &std::path::Path) -> Config {
        let sys = dir.join("sys.md");
        std::fs::write(&sys, "STABLE SYSTEM\n").unwrap();
        let cfg_txt = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{sys}"
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
permission_mode = "bypassPermissions"
"#,
            db = dir.join("s.db").display(),
            root = dir.display(),
            sys = sys.display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&cfg_txt).unwrap();
        Config::from_raw(raw).unwrap()
    }

    #[test]
    fn plan_run_and_normal_run_share_the_stable_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = grok_cfg(dir.path());
        let mut normal = cfg.provider("grok").unwrap().clone();
        let mut plan = normal.clone();
        let a = stable_prefix_for_role(&cfg, &mut normal, "code", dir.path(), None);
        let b = stable_prefix_for_role(&cfg, &mut plan, "plan", dir.path(), None);
        assert_eq!(
            crate::prompt::hash_prefix(&a),
            crate::prompt::hash_prefix(&b)
        );
        assert!(b.contains("permission_mode=bypassPermissions"), "{b}");
        // The plan args still apply to the run itself.
        assert_eq!(plan.permission_mode, "plan");
        assert!(plan.extra_args.iter().any(|x| x == "--json-schema"));
        assert_eq!(normal.permission_mode, "bypassPermissions");

        // Planner text goes after the variable marker, so the rendered plan
        // prompt starts with the same prefix bytes as a normal one.
        let rendered = crate::prompt::render(
            &b,
            "acme-1",
            std::path::Path::new("/tmp/wt"),
            "o/r",
            Some(1),
            "15m",
            None,
            &["the issue body".into()],
            false,
            false,
            None,
        );
        let planned = plan_prompt(&rendered);
        let (head, tail) = crate::prompt::split_variable(&planned).unwrap();
        let (normal_head, _) = crate::prompt::split_variable(&rendered).unwrap();
        assert_eq!(head, normal_head);
        assert!(planned.starts_with(&a));
        let at = tail.find("You are a read-only planner").unwrap();
        assert!(at < tail.find("## Messages").unwrap());
        assert!(tail.contains(PLAN_SCHEMA) && tail.contains("the issue body"));
    }

    #[test]
    fn plan_prompt_without_marker_leads_with_planner_text() {
        let p = plan_prompt("the issue body");
        assert!(p.starts_with("## Planner\nYou are a read-only planner"));
        assert!(p.ends_with("the issue body"));
    }

    #[test]
    fn parses_structured_and_fenced() {
        let raw = r#"{"structuredOutput":{"subtasks":[{"title":"A","prompt":"do a","deps":[]}]}}"#;
        let p = parse_plan(raw).unwrap();
        assert_eq!(p.subtasks[0].title, "A");

        let fenced = "here\n```json\n{\"subtasks\":[{\"title\":\"B\",\"prompt\":\"do b\"}]}\n```\n";
        let p = parse_plan(fenced).unwrap();
        assert_eq!(p.subtasks[0].title, "B");
    }

    #[test]
    fn auto_only_splits_large() {
        let raw: crate::config::RawConfig = toml::from_str(
            r#"
repo_path = "/tmp"
[[provider]]
name = "grok"
kind = "grok"
"#,
        )
        .unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        assert!(!should_plan(&cfg, "short"));
        assert!(should_plan(&cfg, &"x".repeat(cfg.planner.auto_chars)));
    }

    #[test]
    fn resolve_titles_and_indexes() {
        let titles = vec![("one".into(), "p-s1".into()), ("two".into(), "p-s2".into())];
        let keys = vec!["p-s1".into(), "p-s2".into()];
        assert_eq!(
            resolve_deps(&["One".into(), "1".into()], &titles, &keys),
            vec!["p-s1", "p-s1"]
        );
    }

    #[test]
    fn apply_plan_children_inherit_check_only() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("p", "/tmp/r", None).unwrap();
        db.set_check_only("p", true).unwrap();
        db.set_task_role("p", "plan").unwrap();
        let parent = db.get_task("p").unwrap().unwrap();
        let plan = Plan {
            subtasks: vec![
                Subtask {
                    title: "A".into(),
                    prompt: "do a".into(),
                    provider_hint: String::new(),
                    deps: vec![],
                },
                Subtask {
                    title: "B".into(),
                    prompt: "do b".into(),
                    provider_hint: String::new(),
                    deps: vec![],
                },
            ],
        };
        let kids = apply_plan(&db, &parent, &plan, 8).unwrap();
        assert_eq!(kids, vec!["p-s1", "p-s2"]);
        assert!(db.get_task("p-s1").unwrap().unwrap().check_only);
        assert!(db.get_task("p-s2").unwrap().unwrap().check_only);
        assert!(db.get_task("p").unwrap().unwrap().check_only);
        assert_eq!(db.get_task("p").unwrap().unwrap().role, "parent");
    }

    #[test]
    fn apply_plan_children_inherit_the_kill_switch_unless_they_set_their_own() {
        use crate::kill_switch::Limits;
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("p", "/tmp/r", None).unwrap();
        db.set_task_role("p", "plan").unwrap();
        db.set_task_kill_switch(
            "p",
            &Limits {
                max_tokens: Some(5000),
                max_turns_total: Some(20),
                ..Limits::default()
            },
        )
        .unwrap();
        // A subtask that already sets its own token limit keeps it.
        db.upsert_task("p-s2", "/tmp/r", None).unwrap();
        db.set_task_kill_switch(
            "p-s2",
            &Limits {
                max_tokens: Some(900),
                ..Limits::default()
            },
        )
        .unwrap();
        // The snapshot predates the limits: the stored ones count.
        let mut parent = db.get_task("p").unwrap().unwrap();
        parent.kill_switch = Limits::default();
        let stored = db.get_task("p").unwrap().unwrap().kill_switch;
        let sub = |t: &str| Subtask {
            title: t.into(),
            prompt: format!("do {t}"),
            provider_hint: String::new(),
            deps: vec![],
        };
        let plan = Plan {
            subtasks: vec![sub("A"), sub("B")],
        };
        let kids = apply_plan(&db, &parent, &plan, 8).unwrap();
        assert_eq!(kids, vec!["p-s1", "p-s2"]);
        let s1 = db.get_task("p-s1").unwrap().unwrap().kill_switch;
        assert_eq!(s1, stored);
        let s2 = db.get_task("p-s2").unwrap().unwrap().kill_switch;
        assert_eq!(s2.max_tokens, Some(900), "its own key stays");
        assert_eq!(s2.max_turns_total, Some(20), "the rest is inherited");
    }

    #[test]
    fn apply_plan_single_keeps_check_only_on_worker() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("p", "/tmp/r", None).unwrap();
        db.set_check_only("p", true).unwrap();
        db.set_task_role("p", "plan").unwrap();
        let parent = db.get_task("p").unwrap().unwrap();
        let plan = Plan {
            subtasks: vec![Subtask {
                title: "Only".into(),
                prompt: "do it".into(),
                provider_hint: String::new(),
                deps: vec![],
            }],
        };
        let kids = apply_plan(&db, &parent, &plan, 8).unwrap();
        assert_eq!(kids, vec!["p"]);
        let t = db.get_task("p").unwrap().unwrap();
        assert_eq!(t.role, "worker");
        assert!(t.check_only);
    }
}
