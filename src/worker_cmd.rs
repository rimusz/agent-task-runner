//! `atr worker list | add | remove`: edit the hub's `[[worker]]` list.
//!
//! `add` checks the worker before it can be given tasks: `/status` reachable,
//! GitHub auth ok on that worker, and the iOS/Android capabilities. A failed
//! check refuses (non-zero exit) unless `--disabled` writes the entry off.

use crate::config::Config;
use crate::hub_config::{parse_window, WorkerEntry, LANES};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::Path;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, Value as TomlValue};

pub struct AddOpts<'a> {
    pub name: &'a str,
    pub label: Option<&'a str>,
    pub status_url: Option<&'a str>,
    pub local: bool,
    pub daytime_only: bool,
    pub window: Option<&'a str>,
    /// Requested capabilities. Empty = take what the worker reports.
    pub capabilities: &'a [String],
    pub disabled: bool,
    pub runner_lock: bool,
}

/// What is wrong with a worker's `/status` for hub use. Empty = good.
pub fn check_status(status: &Value, wanted: &[String]) -> Vec<String> {
    let mut bad = Vec::new();
    let level = status
        .pointer("/github_auth/level")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if level != "ok" {
        bad.push(format!(
            "github_auth is {} (need ok)",
            if level.is_empty() { "missing" } else { level }
        ));
    }
    match status.get("capabilities") {
        None => bad.push("/status has no capabilities field (worker atr too old?)".into()),
        Some(c) => {
            let have = |lane: &str| c.get(lane).and_then(|v| v.as_bool()).unwrap_or(false);
            if wanted.is_empty() {
                if !LANES.iter().any(|l| have(l)) {
                    bad.push("worker reports neither ios nor android capability".into());
                }
            } else {
                for lane in wanted {
                    if !have(lane) {
                        bad.push(format!("worker does not report {lane} capability"));
                    }
                }
            }
        }
    }
    bad
}

fn detected_capabilities(status: &Value) -> Vec<String> {
    LANES
        .iter()
        .filter(|l| {
            status
                .pointer(&format!("/capabilities/{l}"))
                .and_then(|v| v.as_bool())
                == Some(true)
        })
        .map(|l| l.to_string())
        .collect()
}

fn read_doc(path: &Path) -> Result<DocumentMut> {
    std::fs::read_to_string(path)
        .with_context(|| format!("read {}", path.display()))?
        .parse()
        .with_context(|| format!("parse {}", path.display()))
}

fn sighup(path: &Path) {
    if let Ok(cfg) = crate::config::load_config(path) {
        match crate::util::sighup_daemon_for(&cfg, path) {
            Ok(()) => eprintln!("sent SIGHUP to atr serve"),
            Err(e) => eprintln!("config saved; SIGHUP skipped ({e})"),
        }
    }
}

/// `fetch` reads a worker's `/status` from its URL (injected for tests).
pub fn add(
    config_path: &Path,
    o: AddOpts<'_>,
    fetch: &dyn Fn(&str) -> Result<Value>,
) -> Result<String> {
    let name = o.name.trim();
    if !crate::config::valid_repo_name(name) {
        bail!("worker name {name:?} must be letters, digits, '-' or '_'");
    }
    let label = o
        .label
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| format!("atr:{name}"));
    let url = o.status_url.map(str::trim).unwrap_or("");
    if o.local && !url.is_empty() {
        bail!("--local workers run in the hub process; drop --status-url");
    }
    if !o.local && url.is_empty() {
        bail!("--status-url is required for a remote worker (or pass --local)");
    }
    if let Some(w) = o.window {
        parse_window(w)?;
    }
    if o.window.is_some() && !o.daytime_only {
        bail!("--window needs --daytime-only");
    }
    for c in o.capabilities {
        if !LANES.contains(&c.as_str()) {
            bail!("capability {c:?} must be ios or android");
        }
    }

    // Health check before the worker can get a task.
    let mut caps: Vec<String> = o.capabilities.to_vec();
    let mut problems: Vec<String> = Vec::new();
    if o.local {
        if caps.is_empty() {
            caps = LANES.iter().map(|s| s.to_string()).collect();
        }
    } else {
        match fetch(url) {
            Err(e) => problems.push(format!("{url} not reachable: {e:#}")),
            Ok(st) => {
                problems.extend(check_status(&st, o.capabilities));
                if caps.is_empty() {
                    caps = detected_capabilities(&st);
                }
            }
        }
    }
    if !problems.is_empty() && !o.disabled {
        bail!(
            "worker {name} failed its check, not added:\n  - {}\n(re-run with --disabled to write it off and fix it later)",
            problems.join("\n  - ")
        );
    }

    crate::config_edit::locked(config_path, || {
        add_entry(config_path, name, &label, url, &caps, &problems, &o)
    })?;

    let mut msg = format!("added worker {name} (label {label})\n");
    if problems.is_empty() {
        msg.push_str("check passed: /status reachable, github_auth ok, capabilities match\n");
    } else {
        msg.push_str("written with enabled = false; failed check:\n");
        for p in &problems {
            msg.push_str(&format!("  - {p}\n"));
        }
    }
    msg.push_str(&format!(
        "make sure the repo has the labels {label}, {label}:ios and {label}:android; and the worker's [[repo]] label lists them\n"
    ));
    Ok(msg)
}

/// The `[[worker]]` entry [`add`] writes, under the config lock (#555).
fn add_entry(
    config_path: &Path,
    name: &str,
    label: &str,
    url: &str,
    caps: &[String],
    problems: &[String],
    o: &AddOpts<'_>,
) -> Result<()> {
    let mut doc = read_doc(config_path)?;
    if !doc.contains_key("worker") {
        doc["worker"] = Item::ArrayOfTables(ArrayOfTables::new());
    }
    let arr = doc["worker"]
        .as_array_of_tables_mut()
        .ok_or_else(|| anyhow::anyhow!("[[worker]] is not an array of tables"))?;
    let mut t = Table::new();
    t["name"] = Item::Value(TomlValue::from(name));
    t["label"] = Item::Value(TomlValue::from(label));
    if o.local {
        t["local"] = Item::Value(TomlValue::from(true));
    } else {
        t["status_url"] = Item::Value(TomlValue::from(url));
    }
    if !caps.is_empty() {
        let mut a = Array::new();
        for c in caps {
            a.push(c.as_str());
        }
        t["capabilities"] = Item::Value(TomlValue::Array(a));
    }
    if o.daytime_only {
        t["daytime_only"] = Item::Value(TomlValue::from(true));
        if let Some(w) = o.window {
            t["window"] = Item::Value(TomlValue::from(w.trim()));
        }
    }
    if o.runner_lock {
        t["runner_lock"] = Item::Value(TomlValue::from(true));
    }
    if !problems.is_empty() || o.disabled {
        t["enabled"] = Item::Value(TomlValue::from(false));
    }
    arr.push(t);
    let text = doc.to_string();
    // Same validation the daemon applies (unique name/label, one local, ...).
    crate::config::parse_config_toml(&text).context("the new [[worker]] entry is not valid")?;
    crate::config_edit::backup_config(config_path)?;
    crate::config_edit::write_atomic(config_path, &text)?;
    sighup(config_path);
    Ok(())
}

pub fn remove(config_path: &Path, name: &str) -> Result<String> {
    crate::config_edit::locked(config_path, || remove_unlocked(config_path, name))
}

fn remove_unlocked(config_path: &Path, name: &str) -> Result<String> {
    let mut doc = read_doc(config_path)?;
    let arr = doc
        .get_mut("worker")
        .and_then(|i| i.as_array_of_tables_mut())
        .ok_or_else(|| anyhow::anyhow!("unknown worker {name}"))?;
    let idx = arr
        .iter()
        .position(|t| t.get("name").and_then(|v| v.as_str()) == Some(name))
        .ok_or_else(|| anyhow::anyhow!("unknown worker {name}"))?;
    arr.remove(idx);
    if arr.is_empty() {
        doc.remove("worker");
    }
    let text = doc.to_string();
    crate::config::parse_config_toml(&text).context(
        "removing this worker would leave the config invalid (is it the hub's only local worker?)",
    )?;
    crate::config_edit::backup_config(config_path)?;
    crate::config_edit::write_atomic(config_path, &text)?;
    sighup(config_path);
    Ok(format!(
        "removed worker {name}; its host's token and tasks are untouched, and issues already labelled for it keep that label\n"
    ))
}

/// `atr worker drain|undrain`: set `drain` and `hold` on a worker.
///
/// `hold` is the operator hold. A `daytime_only` window or `weekends = false`
/// does not clear it; only undrain does. `drain` stays in step so a config
/// that only reads `drain` still sees the worker as drained.
pub fn set_drain(config_path: &Path, name: &str, drain: bool) -> Result<String> {
    crate::config_edit::locked(config_path, || set_drain_unlocked(config_path, name, drain))
}

fn set_drain_unlocked(config_path: &Path, name: &str, drain: bool) -> Result<String> {
    let cfg = crate::config::load_config(config_path)?;
    let worker = crate::hub_config::find_worker(&cfg.workers, name)?;
    let canonical = worker.name.clone();
    let mut doc = read_doc(config_path)?;
    let arr = doc
        .get_mut("worker")
        .and_then(|i| i.as_array_of_tables_mut())
        .ok_or_else(|| anyhow::anyhow!("unknown worker {name}"))?;
    let t = arr
        .iter_mut()
        .find(|t| t.get("name").and_then(|v| v.as_str()) == Some(canonical.as_str()))
        .ok_or_else(|| anyhow::anyhow!("unknown worker {name}"))?;
    if drain {
        t["drain"] = toml_edit::value(true);
        t["hold"] = toml_edit::value(true);
    } else {
        t.remove("drain");
        t.remove("hold");
    }
    let text = doc.to_string();
    crate::config::parse_config_toml(&text).context("config would be invalid after this edit")?;
    crate::config_edit::backup_config(config_path)?;
    crate::config_edit::write_atomic(config_path, &text)?;
    sighup(config_path);
    let shown = if canonical == name.trim() {
        canonical.clone()
    } else {
        format!("{canonical} (from {})", name.trim())
    };
    Ok(if drain {
        format!("draining {shown}: no new lanes; in-flight lanes finish. This hold stays until `atr worker undrain --name {canonical}`\n")
    } else {
        format!("{shown} takes new lanes again\n")
    })
}

/// One row of `atr worker list`.
pub fn row(w: &WorkerEntry, status: Option<&Value>, err: Option<&str>) -> Value {
    let s = |p: &str| status.and_then(|v| v.pointer(p)).cloned();
    let compute = status.and_then(crate::hub::placement::compute_from_status);
    json!({
        "name": w.name,
        "label": w.label,
        "local": w.local,
        "enabled": w.enabled,
        "drain": w.drain || w.hold,
        "hold": w.hold,
        "aliases": w.aliases,
        "status_url": w.status_url,
        "capabilities": w.capabilities,
        "proof": w.proof,
        "daytime_only": w.daytime_only,
        "window": w.window_raw,
        "runner_lock": w.runner_lock,
        "reachable": status.is_some(),
        "error": err,
        "running": status.and_then(|v| v.get("running")).and_then(|r| r.as_array()).map(|a| a.len()),
        "github_auth": s("/github_auth/level"),
        "lock_held": s("/runner_lock/held"),
        "live_capabilities": status.and_then(|v| v.get("capabilities")).cloned(),
        "version": status.and_then(|v| v.get("version")).cloned(),
        "slots": status.and_then(|v| v.pointer("/host/slots")).cloned(),
        // #484: available and installed RAM; the total is null from a worker
        // that does not report it.
        "available_memory_mb": compute.and_then(|c| c.available_mb),
        "total_memory_mb": compute.and_then(|c| c.total_mb),
    })
}

pub fn list(
    cfg: &Config,
    fetch: &dyn Fn(&WorkerEntry) -> Result<Value>,
    check: bool,
) -> Vec<Value> {
    // On a hub that serves the shared config: which version each worker applied.
    let shared = cfg
        .shared_config
        .serve
        .then(|| crate::shared_config::Published::from_config(cfg).version);
    cfg.workers
        .iter()
        .map(|w| {
            if !check || !w.enabled {
                return row(w, None, None);
            }
            let (mut r, status) = match fetch(w) {
                Ok(st) => (row(w, Some(&st), None), Some(st)),
                Err(e) => (row(w, None, Some(&format!("{e:#}"))), None),
            };
            if let Some(version) = &shared {
                r["shared_config"] = shared_drift(w, status.as_ref(), version).to_json();
            }
            r
        })
        .collect()
}

/// A worker's shared-config state against the hub's `version`.
pub fn shared_drift(
    w: &WorkerEntry,
    status: Option<&Value>,
    version: &str,
) -> crate::shared_config::Drift {
    use crate::shared_config::{drift_of, Drift, DriftState};
    let plain = |state| Drift {
        state,
        version: None,
        notes: Vec::new(),
    };
    if w.local {
        return plain(DriftState::Local);
    }
    match status {
        None => plain(DriftState::Unreachable),
        Some(st) => drift_of(version, Some(st)),
    }
}

/// Every enabled worker's shared-config state, from a live `/status` read
/// (`fetch` is not called for the local worker). With `check` off nobody is
/// contacted and remote workers are `not checked`.
pub fn shared_drifts(
    cfg: &Config,
    fetch: &dyn Fn(&WorkerEntry) -> Result<Value>,
    check: bool,
) -> Vec<(String, crate::shared_config::Drift)> {
    let version = crate::shared_config::Published::from_config(cfg).version;
    cfg.workers
        .iter()
        .filter(|w| w.enabled)
        .map(|w| {
            if !check && !w.local {
                return (
                    w.name.clone(),
                    crate::shared_config::drift_of(&version, None),
                );
            }
            let status = if w.local { None } else { fetch(w).ok() };
            (w.name.clone(), shared_drift(w, status.as_ref(), &version))
        })
        .collect()
}

/// `config in sync` / `config DRIFT: …` for one `atr worker list` row.
fn shared_cell(r: &Value, hub_version: &str) -> String {
    let Some(sc) = r.get("shared_config") else {
        return String::new();
    };
    let state = sc.get("state").and_then(|s| s.as_str()).unwrap_or("");
    let notes: Vec<&str> = sc
        .get("notes")
        .and_then(|n| n.as_array())
        .map(|a| a.iter().filter_map(|n| n.as_str()).collect())
        .unwrap_or_default();
    let tail = if notes.is_empty() {
        String::new()
    } else {
        format!("; {}", notes.join("; "))
    };
    match state {
        "drift" => format!(
            " config DRIFT: has {} (hub {hub_version}){tail}",
            sc.get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("nothing yet")
        ),
        "not following" => format!(" config NOT FOLLOWING: keeps its own lists{tail}"),
        "unreachable" | "" => String::new(),
        other => format!(" config {other}{tail}"),
    }
}

/// Add each worker's last pushed heartbeat to its `atr worker list` row:
/// `heartbeat` is the object from [`crate::hub_report::heartbeats`], or null
/// for a worker that has never reported. Rows without the key (the hub is
/// off, or the state db could not be read) print no heartbeat text.
pub fn add_heartbeats(rows: &mut [Value], beats: &[Value]) {
    for r in rows.iter_mut() {
        let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let hb = beats
            .iter()
            .find(|h| h.get("worker").and_then(|v| v.as_str()) == Some(name))
            .cloned()
            .unwrap_or(Value::Null);
        r["heartbeat"] = hb;
    }
}

/// [`list`] plus the heartbeats stored in the hub's state db.
pub fn list_with_heartbeats(
    cfg: &Config,
    db: Option<&crate::db::Db>,
    fetch: &dyn Fn(&WorkerEntry) -> Result<Value>,
    check: bool,
) -> Vec<Value> {
    let mut rows = list(cfg, fetch, check);
    if let Some(db) = db.filter(|_| cfg.hub.enabled) {
        let beats = crate::hub_report::heartbeats(cfg, db, jiff::Timestamp::now());
        add_heartbeats(&mut rows, &beats);
    }
    rows
}

pub fn list_text(cfg: &Config, rows: &[Value]) -> String {
    let mut out = format!(
        "hub: {}\n",
        if cfg.hub.enabled {
            format!(
                "enabled (intake {}; notify {})",
                cfg.hub.intake_labels.join(","),
                cfg.hub.notify_agent
            )
        } else {
            "off".to_string()
        }
    );
    for (key, workers) in cfg.hub_allowed_lines() {
        out.push_str(&format!(
            "allowed: {key} -> {}\n",
            if workers.is_empty() {
                "(nobody)".to_string()
            } else {
                workers.join(", ")
            }
        ));
    }
    for p in cfg.hub_allowed_problems() {
        out.push_str(&format!("allowed: warning: {p}\n"));
    }
    if rows.is_empty() {
        out.push_str("no [[worker]] entries; add one with `atr worker add`\n");
        return out;
    }
    let shared_version = if cfg.shared_config.serve {
        crate::shared_config::Published::from_config(cfg).version
    } else {
        String::new()
    };
    for r in rows {
        let g = |k: &str| r.get(k).and_then(|v| v.as_str()).unwrap_or("");
        let b = |k: &str| r.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
        // `drain` is `drain || hold`; a hold stays until an undrain.
        let drain = if b("hold") {
            " [draining, hold]"
        } else if b("drain") {
            " [draining]"
        } else {
            ""
        };
        let aliases = r
            .get("aliases")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty())
            .map(|s| format!(" aliases: {s}"))
            .unwrap_or_default();
        let state = if !b("enabled") {
            "disabled".to_string()
        } else if r.get("reachable").and_then(|v| v.as_bool()) == Some(true) {
            let lock = match r.get("lock_held").and_then(|v| v.as_bool()) {
                Some(true) => ", lock held",
                _ => "",
            };
            // #418: the worker's atr release, and how it stands to the hub's.
            let atr = match g("version").split_whitespace().next() {
                None | Some("") => String::new(),
                Some(v) => match crate::hub::dash::version_skew(g("version"), crate::VERSION) {
                    Some(k) => format!(", atr {v} ({})", k.of_hub()),
                    None => format!(", atr {v}"),
                },
            };
            let memory = match r.get("available_memory_mb").and_then(|v| v.as_u64()) {
                Some(avail) => format!(
                    ", {}",
                    crate::host::memory_free_text(
                        avail,
                        r.get("total_memory_mb").and_then(|v| v.as_u64())
                    )
                ),
                None => String::new(),
            };
            format!(
                "up, running {}, auth {}{lock}{memory}{atr}",
                r.get("running").and_then(|v| v.as_u64()).unwrap_or(0),
                match g("github_auth") {
                    "" => "?",
                    a => a,
                }
            )
        } else if let Some(e) = r.get("error").and_then(|v| v.as_str()) {
            format!("unreachable ({e})")
        } else {
            "not checked".to_string()
        };
        // #466: a worker with `proof = false` takes no proof lane.
        let caps = if r.get("proof").and_then(|v| v.as_bool()) == Some(false) {
            "coding-only".to_string()
        } else {
            r.get("capabilities")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|c| c.as_str())
                        .collect::<Vec<_>>()
                        .join("+")
                })
                .unwrap_or_default()
        };
        let day = if b("daytime_only") {
            format!(
                ", daytime {}",
                match g("window") {
                    "" => "08:00-20:00",
                    w => w,
                }
            )
        } else {
            String::new()
        };
        // A reachable worker that reports slots but has every cap at 0 says
        // so, instead of printing nothing.
        let slots = match r.get("slots").filter(|v| !v.is_null()) {
            Some(v) => crate::slots::format_status_slots(v)
                .map(|s| format!(" {s}"))
                .unwrap_or_else(|| " slots: no caps set".into()),
            None => String::new(),
        };
        let shared = shared_cell(r, &shared_version);
        // Shown only when the caller looked the heartbeats up (`heartbeat` key).
        let beat = match r.get("heartbeat") {
            Some(hb) if b("enabled") => {
                format!(" · {}", crate::hub_report::heartbeat_text(Some(hb)))
            }
            _ => String::new(),
        };
        out.push_str(&format!(
            "{:<10} {:<12} {} {}{day} [{state}]{drain}{aliases}{slots}{shared}{beat}\n",
            g("name"),
            g("label"),
            if b("local") { "local " } else { "remote" },
            caps,
        ));
    }
    if cfg.shared_config.serve {
        let checked = rows.iter().any(|r| r.get("shared_config").is_some());
        let flagged: Vec<&str> = rows
            .iter()
            .filter(|r| {
                r.pointer("/shared_config/flagged")
                    .and_then(|f| f.as_bool())
                    == Some(true)
            })
            .filter_map(|r| r.get("name").and_then(|n| n.as_str()))
            .collect();
        out.push_str(&format!(
            "shared config {shared_version}: {}\n",
            if !checked {
                "workers not checked".to_string()
            } else if flagged.is_empty() {
                "no worker differs".to_string()
            } else {
                format!(
                    "{} worker(s) differ ({}); see `atr config shared`",
                    flagged.len(),
                    flagged.join(", ")
                )
            }
        ));
    }
    out
}

/// After an undrain (`atr worker undrain`, `/worker undrain`, `/undrain`):
/// drop what a `/drain <worker> --cancel` left on the hub, the move mark on
/// that worker's lanes and the cancels not yet sent to it, so the worker
/// takes its lanes back. A run it already stopped stays stopped. Returns
/// lines for the reply; empty when there was nothing to drop.
pub fn undrain_cleanup(cfg: &Config, db: &crate::db::Db, name: &str) -> String {
    let Ok(w) = crate::hub_config::find_worker(&cfg.workers, name) else {
        return String::new();
    };
    let mut out = String::new();
    match db.hub_clear_reassign_worker(&w.name) {
        Ok(0) => {}
        Ok(n) => out.push_str(&format!("{n} lane(s) no longer waiting to move\n")),
        Err(e) => out.push_str(&format!("clear reassign: {e:#}\n")),
    }
    let dropped = crate::hub_report::clear_worker_cancels(db, &w.name);
    if dropped > 0 {
        out.push_str(&format!(
            "{dropped} queued cancel(s) dropped; a run the worker already stopped stays stopped\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_sets_and_clears_the_flag_and_keeps_comments() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, format!("{BASE}\n[[worker]]\nname = \"m1\"\nstatus_url = \"https://m1.example.ts.net/status\"\n")).unwrap();
        let msg = set_drain(&p, "m1", true).unwrap();
        assert!(msg.contains("draining m1"), "{msg}");
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("# my config") && text.contains("drain = true"));
        let cfg = crate::config::parse_config_toml(&text).unwrap();
        assert!(cfg.workers.iter().find(|w| w.name == "m1").unwrap().drain);
        set_drain(&p, "m1", false).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("drain"), "{text}");
        assert!(set_drain(&p, "nope", true).is_err());
    }

    /// `atr worker undrain` on the hub drops what `/drain --cancel` left:
    /// the move mark and the unsent cancels. A `/hub reassign` mark stays.
    #[test]
    fn undrain_cleanup_drops_the_cancel_mark_and_queued_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::parse_config_toml(&format!(
            "{BASE}\n[[worker]]\nname = \"m1\"\naliases = [\"macbook\"]\nstatus_url = \"https://m1.example.ts.net/status\"\n"
        ))
        .unwrap();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        let lane = |issue: i64| crate::db::HubLane {
            repo: "acme/app".into(),
            issue,
            intake: "atr:code".into(),
            kind: "coding".into(),
            worker: "m1".into(),
            label: "atr:m1".into(),
            state: "assigned".into(),
            ..crate::db::HubLane::default()
        };
        for i in [1, 2] {
            db.hub_replace_issue("acme/app", i, &[lane(i)]).unwrap();
        }
        assert_eq!(db.hub_mark_reassign_worker("m1").unwrap(), 2);
        db.hub_request_reassign("acme/app", 2).unwrap();
        crate::hub_report::queue_worker_cancels(&db, "m1", &["atr-1".into()]);
        let out = undrain_cleanup(&cfg, &db, "macbook");
        assert!(out.contains("1 lane(s) no longer waiting"), "{out}");
        assert!(out.contains("1 queued cancel(s) dropped"), "{out}");
        let detail = |i: i64| db.hub_lanes_for("acme/app", i).unwrap().remove(0).detail;
        assert_eq!(detail(1), "");
        assert_eq!(detail(2), crate::db::HUB_REASSIGN_MARK);
        assert!(crate::hub_report::pending_worker_cancels(&db, "m1").is_empty());
        assert_eq!(undrain_cleanup(&cfg, &db, "m1"), "", "nothing left");
        assert_eq!(undrain_cleanup(&cfg, &db, "nope"), "");
    }

    #[test]
    fn list_text_says_hold_apart_from_a_plain_drain() {
        let cfg = crate::config::parse_config_toml(BASE).unwrap();
        let row = |name: &str, drain: bool, hold: bool| serde_json::json!({"name": name, "enabled": true, "drain": drain, "hold": hold});
        let text = list_text(
            &cfg,
            &[
                row("a", true, true),
                row("b", true, false),
                row("c", false, false),
            ],
        );
        let line = |n: &str| {
            text.lines()
                .find(|l| l.contains(&format!("{n} ")) || l.ends_with(n))
                .unwrap_or_default()
                .to_string()
        };
        assert!(line("a").contains("[draining, hold]"), "{text}");
        assert!(
            line("b").contains("[draining]") && !line("b").contains("hold"),
            "{text}"
        );
        assert!(!line("c").contains("draining"), "{text}");
    }

    /// #466: `atr worker list` says a `proof = false` worker is coding-only,
    /// in its text and in `--json` (`proof`, empty `capabilities`).
    #[test]
    fn list_shows_a_coding_only_worker() {
        let cfg = crate::config::parse_config_toml(&format!(
            "{BASE}\n[[worker]]\nname = \"host-a\"\nstatus_url = \"https://host-a.example/status\"\n[[worker]]\nname = \"host-b\"\nstatus_url = \"https://host-b.example/status\"\nproof = false\n"
        ))
        .unwrap();
        let rows = list(&cfg, &|_| anyhow::bail!("not asked"), false);
        // BASE has `mhost` first.
        assert_eq!(rows[1]["proof"], true);
        assert_eq!(
            rows[1]["capabilities"],
            serde_json::json!(["ios", "android"])
        );
        assert_eq!(rows[2]["proof"], false);
        assert_eq!(rows[2]["capabilities"], serde_json::json!([]));
        let text = list_text(&cfg, &rows);
        let line = |n: &str| text.lines().find(|l| l.starts_with(n)).unwrap_or_default();
        assert!(line("host-a ").contains("ios+android"), "{text}");
        assert!(line("host-b ").contains("coding-only"), "{text}");
    }

    #[test]
    fn drain_by_alias_sets_hold_and_undrain_clears_both() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            format!("{BASE}\n[[worker]]\nname = \"m1\"\naliases = [\"macbook\"]\nstatus_url = \"https://m1.example.ts.net/status\"\n"),
        )
        .unwrap();
        let msg = set_drain(&p, "macbook", true).unwrap();
        assert!(msg.contains("m1"), "{msg}");
        let cfg = crate::config::load_config(&p).unwrap();
        let w = cfg.workers.iter().find(|w| w.name == "m1").unwrap();
        assert!(w.drain && w.hold);
        set_drain(&p, "m1", false).unwrap();
        let cfg = crate::config::load_config(&p).unwrap();
        let w = cfg.workers.iter().find(|w| w.name == "m1").unwrap();
        assert!(!w.drain && !w.hold);
    }

    const BASE: &str = r#"# my config
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"

[hub]
enabled = true # keep me

[[worker]]
name = "mhost"
local = true
"#;

    fn cfg_file(text: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config.toml");
        std::fs::write(&p, text).unwrap();
        (d, p)
    }

    fn good() -> Value {
        json!({"github_auth": {"level": "ok"}, "capabilities": {"ios": true, "android": true}})
    }

    fn opts<'a>(name: &'a str, url: &'a str) -> AddOpts<'a> {
        AddOpts {
            name,
            label: None,
            status_url: Some(url),
            local: false,
            daytime_only: false,
            window: None,
            capabilities: &[],
            disabled: false,
            runner_lock: false,
        }
    }

    #[test]
    fn add_passes_the_check_keeps_comments_and_takes_detected_capabilities() {
        let (d, p) = cfg_file(BASE);
        let msg = add(&p, opts("m1", "https://m1.example.ts.net/status"), &|_| {
            Ok(good())
        })
        .unwrap();
        assert!(msg.contains("check passed"), "{msg}");
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("# my config") && text.contains("# keep me"));
        assert!(d.path().join("config.toml.bak").exists(), "backup written");
        let c = crate::config::parse_config_toml(&text).unwrap();
        let w = c.workers.iter().find(|w| w.name == "m1").unwrap();
        assert!(w.enabled);
        assert_eq!(w.label, "atr:m1");
        assert_eq!(w.capabilities, vec!["ios", "android"]);
        assert_eq!(w.status_url, "https://m1.example.ts.net/status");
    }

    #[test]
    fn add_refuses_when_the_check_fails_and_writes_nothing() {
        let (_d, p) = cfg_file(BASE);
        for (st, needle) in [
            (Err(anyhow::anyhow!("connection refused")), "not reachable"),
            (
                Ok(
                    json!({"github_auth": {"level": "fail"}, "capabilities": {"ios": true, "android": true}}),
                ),
                "github_auth is fail",
            ),
            (
                Ok(
                    json!({"github_auth": {"level": "ok"}, "capabilities": {"ios": false, "android": true}}),
                ),
                "does not report ios",
            ),
            (
                Ok(json!({"github_auth": {"level": "ok"}})),
                "no capabilities",
            ),
        ] {
            let caps = ["ios".to_string()];
            let mut o = opts("m1", "https://m1/status");
            if needle == "does not report ios" {
                o.capabilities = &caps;
            }
            let st = std::cell::RefCell::new(Some(st));
            let err = add(&p, o, &|_| st.borrow_mut().take().unwrap())
                .unwrap_err()
                .to_string();
            assert!(err.contains(needle), "{err}");
            assert!(err.contains("--disabled"), "{err}");
        }
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            BASE,
            "config untouched"
        );
    }

    #[test]
    fn add_disabled_writes_the_entry_off_even_when_the_check_fails() {
        let (_d, p) = cfg_file(BASE);
        let mut o = opts("m1", "https://m1/status");
        o.disabled = true;
        let msg = add(&p, o, &|_| Err(anyhow::anyhow!("down"))).unwrap();
        assert!(msg.contains("enabled = false"), "{msg}");
        let c = crate::config::load_config(&p).unwrap();
        assert!(!c.workers.iter().find(|w| w.name == "m1").unwrap().enabled);
    }

    #[test]
    fn add_validates_names_labels_windows_and_duplicates() {
        let (_d, p) = cfg_file(BASE);
        let ok = |_: &str| Ok(good());
        assert!(add(&p, opts("bad name", "https://x/s"), &ok).is_err());
        let mut o = opts("a", "https://x/s");
        o.label = Some("nope");
        assert!(add(&p, o, &ok)
            .unwrap_err()
            .to_string()
            .contains("not valid"));
        let mut o = opts("a", "https://x/s");
        o.window = Some("08:00-20:00");
        assert!(add(&p, o, &ok)
            .unwrap_err()
            .to_string()
            .contains("--daytime-only"));
        let mut o = opts("a", "https://x/s");
        o.daytime_only = true;
        o.window = Some("8-5");
        assert!(add(&p, o, &ok).is_err());
        assert!(format!(
            "{:#}",
            add(&p, opts("mhost", "https://x/s"), &ok).unwrap_err()
        )
        .contains("duplicate"));
        let mut o = opts("a", "");
        o.status_url = None;
        assert!(add(&p, o, &ok)
            .unwrap_err()
            .to_string()
            .contains("--status-url"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), BASE);
    }

    #[test]
    fn list_shows_the_allowed_worker_lists_and_what_is_wrong_with_them() {
        let cfg = crate::config::parse_config_toml(&format!(
            "{BASE}\n[[repo]]\nname = \"atr\"\npath = \"/tmp/atr\"\ngithub = \"rimusz/agent-task-runner\"\nlabel = \"atr:mhost\"\n[hub.allowed_workers]\natr = [\"rhost\"]\n"
        ))
        .unwrap();
        let text = list_text(&cfg, &list(&cfg, &|_| panic!("not checked"), false));
        assert!(
            text.contains("allowed: rimusz/agent-task-runner -> rhost\n"),
            "{text}"
        );
        // rhost is not a [[worker]] here: the list would hold the repo for ever.
        assert!(
            text.contains(
                "allowed: warning: rimusz/agent-task-runner: \"rhost\" is not a [[worker]] name"
            ),
            "{text}"
        );
        // No lists: no extra lines.
        let plain = crate::config::parse_config_toml(BASE).unwrap();
        assert!(!list_text(&plain, &[]).contains("allowed:"));
    }

    #[test]
    fn add_daytime_window_and_remove_round_trip() {
        let (_d, p) = cfg_file(BASE);
        let mut o = opts("rhost", "https://rs/status");
        o.daytime_only = true;
        o.window = Some("09:00-18:00");
        o.runner_lock = true;
        add(&p, o, &|_| Ok(good())).unwrap();
        let c = crate::config::load_config(&p).unwrap();
        let w = c.workers.iter().find(|w| w.name == "rhost").unwrap();
        assert!(w.daytime_only && w.runner_lock && w.in_window((10, 0)) && !w.in_window((19, 0)));
        let msg = remove(&p, "rhost").unwrap();
        assert!(msg.contains("removed worker rhost"));
        let c = crate::config::load_config(&p).unwrap();
        assert_eq!(c.workers.len(), 1);
        assert!(std::fs::read_to_string(&p).unwrap().contains("# keep me"));
        assert!(remove(&p, "rhost")
            .unwrap_err()
            .to_string()
            .contains("unknown worker"));
        // The hub's only local worker cannot be removed while the hub is on.
        assert!(remove(&p, "mhost").is_err());
    }

    #[test]
    fn local_add_needs_no_status_and_list_reports_state() {
        let (_d, p) =
            cfg_file("[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n");
        let mut o = opts("mhost", "");
        o.status_url = None;
        o.local = true;
        add(&p, o, &|_| panic!("local worker is not fetched")).unwrap();
        let c = crate::config::load_config(&p).unwrap();
        assert!(c.workers[0].local);
        let rows = list(
            &c,
            &|_| {
                Ok(
                    json!({"running": ["a"], "github_auth": {"level": "ok"}, "runner_lock": {"held": true}}),
                )
            },
            true,
        );
        let t = list_text(&c, &rows);
        assert!(t.contains("hub: off"), "{t}");
        assert!(
            t.contains("mhost") && t.contains("up, running 1, auth ok, lock held"),
            "{t}"
        );
        // That status had no `host.slots`: nothing is claimed about caps.
        assert!(!t.contains("slots"), "{t}");
        let rows = list(&c, &|_| Err(anyhow::anyhow!("nope")), true);
        assert!(list_text(&c, &rows).contains("unreachable (nope)"));
        assert!(!list_text(&c, &rows).contains("slots"));
        let rows = list(&c, &|_| unreachable!(), false);
        assert!(list_text(&c, &rows).contains("not checked"));
        // #418: the worker's atr release, and the skew against this hub.
        let own = crate::VERSION.split_whitespace().next().unwrap();
        for (version, said) in [
            (
                "0.0.1 (abc1234)".to_string(),
                ", atr 0.0.1 (behind the hub)]".to_string(),
            ),
            (format!("{own} (fff0000)"), format!(", atr {own}]")),
        ] {
            let rows = list(
                &c,
                &|_| Ok(json!({"running": [], "github_auth": {"level": "ok"}, "version": version})),
                true,
            );
            let t = list_text(&c, &rows);
            assert!(t.contains(&said), "{t}");
        }
    }

    #[test]
    fn list_shows_slot_caps_or_says_none_are_set() {
        let (_d, p) =
            cfg_file("[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n");
        let mut o = opts("mhost", "");
        o.status_url = None;
        o.local = true;
        add(&p, o, &|_| panic!("local worker is not fetched")).unwrap();
        let c = crate::config::load_config(&p).unwrap();
        let status = |max: u64| {
            json!({"running": [], "github_auth": {"level": "ok"}, "host": {"slots": {
                "testing": {"inflight": 0, "max": max.min(1)},
                "coding": {"inflight": 2, "max": max},
                "research": {"inflight": 0, "max": max},
                "total": {"inflight": 2, "max": max},
            }}})
        };
        let t = list_text(&c, &list(&c, &|_| Ok(status(0)), true));
        assert!(
            t.contains("[up, running 0, auth ok] slots: no caps set"),
            "{t}"
        );
        let t = list_text(&c, &list(&c, &|_| Ok(status(3)), true));
        assert!(
            t.contains("slots testing 0/1, coding 2/3, research 0/3, total 2/3"),
            "{t}"
        );
        assert!(!t.contains("no caps set"), "{t}");
    }

    /// #484: a reachable worker's memory, with its installed RAM when it
    /// reports it and the short form when it does not.
    #[test]
    fn list_shows_free_of_total_memory_or_the_short_form() {
        let (_d, p) =
            cfg_file("[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n");
        let mut o = opts("host-a", "");
        o.status_url = None;
        o.local = true;
        add(&p, o, &|_| panic!("local worker is not fetched")).unwrap();
        let c = crate::config::load_config(&p).unwrap();
        let status = |total: Option<u64>| {
            json!({"running": [], "github_auth": {"level": "ok"}, "host": {
                "load": 1.0, "cores": 8,
                "compute": {"cores": 8, "load1": 1.0,
                            "available_memory_mb": 13414, "total_memory_mb": total},
            }})
        };
        let rows = list(&c, &|_| Ok(status(Some(49_152))), true);
        assert_eq!(rows[0]["available_memory_mb"], 13414);
        assert_eq!(rows[0]["total_memory_mb"], 49152);
        let t = list_text(&c, &rows);
        assert!(
            t.contains("[up, running 0, auth ok, 13.1 of 48 GB available (27%)"),
            "{t}"
        );
        let rows = list(&c, &|_| Ok(status(None)), true);
        assert!(rows[0]["total_memory_mb"].is_null());
        let t = list_text(&c, &rows);
        assert!(
            t.contains("[up, running 0, auth ok, 13.1 GB available"),
            "{t}"
        );
        assert!(!t.contains(" of "), "{t}");
    }

    #[test]
    fn list_flags_workers_whose_shared_config_differs() {
        let text = format!(
            "{BASE}\n[shared_config]\nserve = true\n[labels.\"atr:code\"]\nproviders = [\"claude\"]\n{}",
            ["m1", "m2", "m3", "m4"]
                .map(|n| format!(
                    "[[worker]]\nname = \"{n}\"\nstatus_url = \"https://{n}.example.ts.net/status\"\n"
                ))
                .join("")
        );
        let cfg = crate::config::parse_config_toml(&text).unwrap();
        let version = crate::shared_config::Published::from_config(&cfg).version;
        let up = |sc: Value| {
            let mut v = good();
            v["shared_config"] = sc;
            v
        };
        let rows = list(
            &cfg,
            &|w| match w.name.as_str() {
                "mhost" => Ok(good()),
                "m1" => Ok(up(json!({"mode": "worker", "version": version}))),
                "m2" => Ok(up(json!({"mode": "worker", "version": "0123456789ab",
                    "error": "GET https://hub/shared-config: timed out"}))),
                "m3" => Ok(good()),
                _ => anyhow::bail!("refused"),
            },
            true,
        );
        let state = |i: usize| {
            rows[i]["shared_config"]["state"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            (0..5).map(state).collect::<Vec<_>>(),
            vec!["local", "in sync", "drift", "not following", "unreachable"]
        );
        let t = list_text(&cfg, &rows);
        let line = |name: &str| {
            t.lines()
                .find(|l| l.starts_with(name))
                .unwrap_or_else(|| panic!("no {name} line in {t}"))
                .to_string()
        };
        assert!(line("mhost").ends_with(" config local"), "{t}");
        assert!(line("m1").ends_with(" config in sync"), "{t}");
        assert!(
            line("m2").ends_with(&format!(
                " config DRIFT: has 0123456789ab (hub {version}); last pull failed: GET https://hub/shared-config: timed out"
            )),
            "{t}"
        );
        assert!(
            line("m3").ends_with(" config NOT FOLLOWING: keeps its own lists"),
            "{t}"
        );
        // An unreachable worker is already shown as such; no config claim about it.
        assert!(
            line("m4").contains("unreachable (refused)") && !line("m4").contains("config"),
            "{t}"
        );
        assert!(
            t.ends_with(&format!(
                "shared config {version}: 2 worker(s) differ (m2, m3); see `atr config shared`\n"
            )),
            "{t}"
        );

        // Not checked: no per-worker claim, and the footer says so.
        let rows = list(&cfg, &|_| unreachable!(), false);
        assert!(rows[1].get("shared_config").is_none());
        let t = list_text(&cfg, &rows);
        assert!(
            t.ends_with(&format!("shared config {version}: workers not checked\n")),
            "{t}"
        );
        let drifts = shared_drifts(&cfg, &|_| unreachable!(), false);
        assert_eq!(drifts[0].1.state, crate::shared_config::DriftState::Local);
        assert_eq!(
            drifts[1].1.state,
            crate::shared_config::DriftState::NotChecked
        );

        // A hub that does not serve the shared config: nothing about it at all.
        let plain = crate::config::parse_config_toml(BASE).unwrap();
        let rows = list(&plain, &|_| Ok(good()), true);
        assert!(rows[0].get("shared_config").is_none());
        assert!(!list_text(&plain, &rows).contains("config"));
    }
}
