//! `atr service install`, the hub and worker pair (#231).
//!
//! A host runs two services: a worker on `config.toml` and a hub on the
//! `hub.toml` beside it ([`crate::service::Pair`]). When `hub.toml` is there,
//! install only writes and loads the two service files. When it is not, the
//! host is still one process (or new), and install is the **migration**:
//!
//! 1. refuse while the worker has work in flight, or the single process still
//!    follows a hub cycle (the new hub starts on an empty state db and could
//!    not follow it);
//! 2. save the config, the service files and a snapshot of the state db;
//! 3. write `hub.toml` from the config (own `listen`, own state folder, the
//!    worker of this host as a `[[worker]]` with a loopback `status_url`), and
//!    turn the hub off in the worker's config;
//! 4. carry a stored `atr pause` into the hub's state db **before** the hub
//!    starts, so the new hub claims nothing;
//! 5. load the worker first, then the hub.
//!
//! A failure after step 2 puts the files back. `atr service unsplit` does the
//! same later, from the saved copy.

use crate::config::{load_config, parse_config_toml, Config};
use crate::db::Db;
use crate::service::{InstallOpts, Kind, Ops, Pair};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use toml_edit::{value, DocumentMut, Item};

/// Folder beside the worker's config that holds one folder per migration.
pub const BACKUP_DIR: &str = "split-backup";
const MANIFEST: &str = "manifest.json";
const ROLLED_BACK: &str = "rolled-back";
/// How long a freshly loaded service gets to answer on its port.
const UP_WAIT: Duration = Duration::from_secs(30);

/// What the migration will write. Nothing is changed until [`install`] applies it.
#[derive(Debug, Clone)]
pub struct Plan {
    /// This host's `[[worker]]` name in the hub's config.
    pub worker_name: String,
    pub worker_listen: String,
    pub hub_listen: String,
    pub hub_state_db: PathBuf,
    pub hub_text: String,
    pub worker_text: String,
    /// The single config as the plan read it: mutations refuse a file that
    /// changed since (#594).
    pub worker_raw: String,
    /// The config had `[hub] enabled = true`: the single process was a hub.
    pub hub_was_on: bool,
    /// Plain-word list of every edit, for the operator.
    pub notes: Vec<String>,
}

fn split_listen(listen: &str) -> Result<(String, u16)> {
    let (host, port) = listen
        .trim()
        .rsplit_once(':')
        .with_context(|| format!("listen {listen:?} is not host:port"))?;
    let port: u16 = port
        .parse()
        .with_context(|| format!("listen {listen:?} has no numeric port"))?;
    if port == 0 {
        bail!("listen {listen:?} has port 0; the hub needs a fixed worker port for status_url");
    }
    Ok((host.trim().to_string(), port))
}

/// The address the hub on this host reaches the worker at.
fn local_host(host: &str) -> String {
    let h = host.trim_matches(|c| c == '[' || c == ']');
    if h.is_empty() || h == "0.0.0.0" || h == "::" || h == "localhost" || h == "::1" {
        "127.0.0.1".into()
    } else {
        h.to_string()
    }
}

fn set(doc: &mut DocumentMut, table: &str, key: &str, v: impl Into<toml_edit::Value>) {
    let item = doc.entry(table).or_insert(toml_edit::table());
    if let Some(t) = item.as_table_like_mut() {
        t.insert(key, value(v));
    }
}

fn unset(doc: &mut DocumentMut, table: &str, key: &str) -> bool {
    doc.get_mut(table)
        .and_then(Item::as_table_like_mut)
        .is_some_and(|t| t.remove(key).is_some())
}

fn worker_name_for(cfg: &Config, status_url: &str) -> (String, bool) {
    if let Some(w) = cfg.workers.iter().find(|w| w.local) {
        return (w.name.clone(), true);
    }
    if let Some(w) = cfg
        .workers
        .iter()
        .find(|w| w.status_url.trim_end_matches('/') == status_url)
    {
        return (w.name.clone(), true);
    }
    let raw = crate::telegram::alert::short_hostname().to_ascii_lowercase();
    let mut name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name_trim = name.trim_matches('-').to_string();
    name = if name_trim.is_empty() {
        "local".into()
    } else {
        name_trim
    };
    let taken = |n: &str| {
        cfg.workers
            .iter()
            .any(|w| w.name == n || w.label == format!("atr:{n}"))
            || cfg
                .hub
                .intake_labels
                .iter()
                .any(|l| l == &format!("atr:{n}"))
    };
    if taken(&name) {
        name.push_str("-local");
    }
    let mut n = 2;
    let base = name.clone();
    while taken(&name) {
        name = format!("{base}{n}");
        n += 1;
    }
    (name, false)
}

/// Take the hub's intake labels off every `[[repo]] label` of a repo the hub
/// watches. A label left empty becomes the worker's own labels. Returns one
/// line per changed repo.
fn strip_intake_labels(doc: &mut DocumentMut, cfg: &Config, own: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let Some(aot) = doc.get_mut("repo").and_then(Item::as_array_of_tables_mut) else {
        return out;
    };
    if aot.len() != cfg.repos.len() {
        return out;
    }
    for (t, r) in aot.iter_mut().zip(cfg.repos.iter()) {
        let before = r.labels();
        let mut after = cfg.poll_labels(r);
        if after == before {
            continue;
        }
        if after.is_empty() {
            after = own.to_vec();
        }
        t.insert("label", value(after.join(",")));
        out.push(format!(
            "[[repo]] {} label {} -> {}",
            r.name,
            before.join(","),
            after.join(",")
        ));
    }
    out
}

fn hub_log_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("atr");
    let name = match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem}-hub.{ext}"),
        None => format!("{stem}-hub"),
    };
    path.with_file_name(name)
}

/// Work out both config files. `port_free` says whether a `host:port` can be
/// bound (the hub's port must not be taken).
pub fn plan(pair: &Pair, port_free: impl Fn(&str) -> bool) -> Result<Plan> {
    let text = fs::read_to_string(&pair.worker_cfg)
        .with_context(|| format!("read {}", pair.worker_cfg.display()))?;
    let cfg = load_config(&pair.worker_cfg)?;
    let (host, port) = split_listen(&cfg.listen)?;
    let status_url = format!("http://{}:{port}/status", local_host(&host));
    let hub_listen = (1..=20u16)
        .filter_map(|i| port.checked_add(i))
        .map(|p| format!("127.0.0.1:{p}"))
        .find(|l| port_free(l))
        .with_context(|| format!("no free port for the hub in the 20 after {port}"))?;
    let state_dir = cfg.state_db.parent().unwrap_or_else(|| Path::new("."));
    // Its own folder: everything atr keeps beside a state db (runner reap
    // files, caches) must never be shared between the two services.
    let hub_state_db = state_dir.join("hub").join("hub-state.db");
    let (worker_name, had_entry) = worker_name_for(&cfg, &status_url);
    let hub_was_on = cfg.hub.enabled;
    let mut notes = Vec::new();

    // The hub's config: the worker's, minus everything only a task runner or
    // a single bot may do.
    let mut hub: DocumentMut = text.parse().context("parse config for the hub copy")?;
    hub["listen"] = value(hub_listen.as_str());
    hub["state_db"] = value(hub_state_db.display().to_string());
    notes.push(format!(
        "hub: listen {hub_listen}, state db {}",
        hub_state_db.display()
    ));
    if !cfg.log.path.as_os_str().is_empty() {
        let p = hub_log_path(&cfg.log.path);
        set(&mut hub, "log", "path", p.display().to_string());
        notes.push(format!("hub: log {}", p.display()));
    }
    set(&mut hub, "hub", "enabled", true);
    if had_entry {
        let done = hub
            .get_mut("worker")
            .and_then(Item::as_array_of_tables_mut)
            .and_then(|aot| {
                aot.iter_mut().find(|t| {
                    t.get("name").and_then(Item::as_str).map(str::trim)
                        == Some(worker_name.as_str())
                })
            })
            .map(|t| {
                t.remove("local");
                t.insert("status_url", value(status_url.as_str()));
            })
            .is_some();
        if !done {
            bail!("could not rewrite [[worker]] {worker_name} for the hub; write {} by hand (docs/hub-and-workers.md#hub)", pair.hub_cfg.display());
        }
        notes.push(format!(
            "hub: [[worker]] {worker_name} is now reached at {status_url} (was the hub's own process)"
        ));
    } else {
        let mut t = toml_edit::Table::new();
        t.insert("name", value(worker_name.as_str()));
        t.insert("status_url", value(status_url.as_str()));
        match hub.get_mut("worker").and_then(Item::as_array_of_tables_mut) {
            Some(aot) => aot.push(t),
            None => {
                if hub.get("worker").is_some() {
                    bail!(
                        "`worker` in {} is not a [[worker]] list; write {} by hand",
                        pair.worker_cfg.display(),
                        pair.hub_cfg.display()
                    );
                }
                let mut aot = toml_edit::ArrayOfTables::new();
                aot.push(t);
                hub.insert("worker", Item::ArrayOfTables(aot));
            }
        }
        notes.push(format!(
            "hub: added [[worker]] {worker_name} at {status_url} (this host's worker)"
        ));
    }
    if cfg.telegram.enabled {
        set(&mut hub, "telegram", "enabled", false);
        notes.push("hub: [telegram] enabled = false (one bot token has one poller; it stays on the worker, where tasks and their cards are; `atr service move-bot hub` moves it later)".into());
    }
    if cfg.slack.enabled {
        set(&mut hub, "slack", "enabled", false);
        notes.push("hub: [slack] enabled = false (it stays on the worker)".into());
    }
    if cfg.selfheal.enabled {
        set(&mut hub, "selfheal", "enabled", false);
        notes.push(
            "hub: [selfheal] enabled = false (the worker keeps writing the one health file)".into(),
        );
    }
    if let Some(aot) = hub.get_mut("source").and_then(Item::as_array_of_tables_mut) {
        let mut n = 0;
        for t in aot.iter_mut() {
            t.insert("enabled", value(false));
            n += 1;
        }
        if n > 0 {
            notes.push(format!(
                "hub: {n} [[source]] turned off (the worker reads the inbox)"
            ));
        }
    }
    if hub.remove("hub_report").is_some() {
        notes.push("hub: [hub_report] removed (a hub does not report to itself)".into());
    }
    if unset(&mut hub, "host", "runner_lock_path") {
        notes.push("hub: [host] runner_lock_path removed (the lock is the worker's)".into());
    }

    // The worker's config.
    let mut worker: DocumentMut = text.parse().context("parse config")?;
    if hub_was_on {
        set(&mut worker, "hub", "enabled", false);
        notes.push(format!(
            "worker: [hub] enabled = false (the hub tables now live in {})",
            pair.hub_cfg.display()
        ));
        let own = cfg
            .workers
            .iter()
            .find(|w| w.name == worker_name)
            .map(|w| w.all_labels())
            .unwrap_or_else(|| {
                vec![
                    format!("atr:{worker_name}"),
                    format!("atr:{worker_name}:ios"),
                    format!("atr:{worker_name}:android"),
                ]
            });
        for line in strip_intake_labels(&mut worker, &cfg, &own) {
            notes.push(format!("worker: {line} (intake labels are the hub's)"));
        }
        // Same in the hub's copy, where the labels are not polled at all:
        // `atr doctor` on hub.toml would warn about a leftover intake label.
        strip_intake_labels(&mut hub, &cfg, &own);
    }
    // Nothing to write for the worker's page (#242): every worker serves its
    // own small page at `/`, on the machine itself only. The queue, usage and
    // logs are the hub's page from here on.
    // (A `listen` on one other address has no loopback side to serve it.)
    if cfg.dashboard.enabled && local_host(&host) == "127.0.0.1" {
        notes.push(format!(
            "worker: http://127.0.0.1:{port}/ is now this worker's own small page, on this machine only; the full dashboard is the hub's, http://{hub_listen}/"
        ));
    }
    let hub_url = format!("http://{hub_listen}");
    if cfg.hub_report.hub_url.trim().is_empty() {
        set(&mut worker, "hub_report", "hub_url", hub_url.as_str());
        set(&mut worker, "hub_report", "worker", worker_name.as_str());
        notes.push(format!(
            "worker: [hub_report] hub_url = {hub_url}, worker = {worker_name}"
        ));
    } else {
        notes.push(format!(
            "worker: [hub_report] kept as written (hub_url = {}); the new hub listens on {hub_url}",
            cfg.hub_report.hub_url
        ));
    }

    let hub_text = format!(
        "# Hub config for the hub service ({}), written by `atr service install`\n# from {}. The hub runs no tasks. Edit hub tables here\n# ([hub], [[worker]], [hub.allowed_workers]): ATR_CONFIG={} atr worker list\n\n{}",
        pair.name(Kind::Hub),
        pair.worker_cfg.display(),
        pair.hub_cfg.display(),
        hub
    );
    let worker_text = worker.to_string();

    // Never write a file atr would not load, or a pair that is not a pair.
    let h =
        parse_config_toml(&hub_text).context("the hub config this would write does not load")?;
    let w = parse_config_toml(&worker_text)
        .context("the worker config this would write does not load")?;
    let ok = h.hub.enabled
        && h.listen == hub_listen
        && h.listen != w.listen
        && h.state_db != w.state_db
        && h.state_db.parent() != w.state_db.parent()
        && !w.hub.enabled
        && h.workers
            .iter()
            .any(|x| x.name == worker_name && !x.local && x.status_url == status_url);
    if !ok {
        bail!(
            "could not derive a hub config from {}; write {} by hand (docs/hub-and-workers.md#hub)",
            pair.worker_cfg.display(),
            pair.hub_cfg.display()
        );
    }
    Ok(Plan {
        worker_name,
        worker_listen: cfg.listen.clone(),
        hub_listen,
        hub_state_db,
        hub_text,
        worker_text,
        worker_raw: text,
        hub_was_on,
        notes,
    })
}

/// Hub cycles the single process still follows, as `owner/repo#n` strings.
/// Ignores `pr_watch` rows (`kind == "pr_watch"`, `"open": false`), which are
/// observation state rather than open hub cycles (#511).
pub fn open_cycles(db: &Db) -> Result<Vec<String>> {
    Ok(crate::hub_cmd::cycles(db, false)?
        .iter()
        .filter(|r| {
            r.get("kind").and_then(|v| v.as_str()) != Some("pr_watch")
                && r.get("open").and_then(|v| v.as_bool()) != Some(false)
        })
        .map(|r| {
            format!(
                "{}#{}",
                r.get("repo").and_then(|v| v.as_str()).unwrap_or(""),
                r.get("issue").and_then(|v| v.as_i64()).unwrap_or(0)
            )
        })
        .collect())
}

/// What one migration saved, and what it created.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    pub version: u32,
    pub created: String,
    pub worker_cfg: PathBuf,
    pub hub_cfg: PathBuf,
    pub hub_state_db: PathBuf,
    pub worker_service: PathBuf,
    /// The worker's service file existed and a copy is in the backup.
    pub worker_service_saved: bool,
    pub hub_service: PathBuf,
    pub hub_service_saved: bool,
    pub state_db_saved: bool,
}

const SAVED_CFG: &str = "config.toml";
const SAVED_WORKER_SERVICE: &str = "worker-service";
const SAVED_HUB_SERVICE: &str = "hub-service";
const SAVED_STATE_DB: &str = "state.db";

pub fn backup_root(pair: &Pair) -> PathBuf {
    pair.worker_cfg
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(BACKUP_DIR)
}

fn write_like(path: &Path, text: &str, like: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    crate::config_edit::write_atomic(path, text)?;
    if let Ok(meta) = fs::metadata(like) {
        let _ = fs::set_permissions(path, meta.permissions());
    }
    Ok(())
}

/// [`write_like`] for a config file a plan read as `was`: refused when it
/// changed since, under the config lock (#594).
fn write_like_if_unchanged(path: &Path, was: &str, text: &str, like: &Path) -> Result<()> {
    crate::config_edit::locked(path, || {
        crate::config_edit::replace_if_unchanged(path, was, text)?;
        if let Ok(meta) = fs::metadata(like) {
            let _ = fs::set_permissions(path, meta.permissions());
        }
        Ok(())
    })
}

fn backup(pair: &Pair, cfg: &Config, plan: &Plan) -> Result<(PathBuf, Manifest)> {
    let root = backup_root(pair);
    let stamp = jiff::Timestamp::now()
        .strftime("%Y%m%dT%H%M%SZ")
        .to_string();
    let mut dir = root.join(&stamp);
    let mut n = 2;
    while dir.exists() {
        dir = root.join(format!("{stamp}-{n}"));
        n += 1;
    }
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    crate::util::copy_file(&pair.worker_cfg, &dir.join(SAVED_CFG))?;
    let _ = fs::set_permissions(
        dir.join(SAVED_CFG),
        fs::metadata(&pair.worker_cfg)?.permissions(),
    );
    let mut m = Manifest {
        version: 1,
        created: crate::db::now_rfc3339(),
        worker_cfg: pair.worker_cfg.clone(),
        hub_cfg: pair.hub_cfg.clone(),
        hub_state_db: plan.hub_state_db.clone(),
        worker_service: pair.file(Kind::Worker),
        worker_service_saved: false,
        hub_service: pair.file(Kind::Hub),
        hub_service_saved: false,
        state_db_saved: false,
    };
    if m.worker_service.exists() {
        crate::util::copy_file(&m.worker_service, &dir.join(SAVED_WORKER_SERVICE))?;
        m.worker_service_saved = true;
    }
    if m.hub_service.exists() {
        crate::util::copy_file(&m.hub_service, &dir.join(SAVED_HUB_SERVICE))?;
        m.hub_service_saved = true;
    }
    if cfg.state_db.exists() {
        crate::upgrade::snapshot_state_db(&cfg.state_db, &dir.join(SAVED_STATE_DB))?;
        m.state_db_saved = true;
    }
    fs::write(dir.join(MANIFEST), serde_json::to_string_pretty(&m)?)?;
    Ok((dir, m))
}

/// A hub state db left by an earlier, rolled-back migration: its lanes are
/// not the new hub's to resume. Keep it, out of the way, in the backup.
fn set_old_hub_db_aside(hub_state_db: &Path, dir: &Path) -> Result<()> {
    for suf in ["", "-wal", "-shm"] {
        let mut from = hub_state_db.to_path_buf().into_os_string();
        from.push(suf);
        let from = PathBuf::from(from);
        if from.exists() {
            fs::rename(&from, dir.join(format!("old-hub-state.db{suf}")))
                .with_context(|| format!("move {} aside", from.display()))?;
        }
    }
    Ok(())
}

/// Put back any hub state db files that [`set_old_hub_db_aside`] moved into
/// `dir`, replacing only the suffixes that were actually moved aside so a
/// partial set-aside never deletes an unmoved live `-wal` or `-shm` (#594).
fn restore_old_hub_db(hub_state_db: &Path, dir: &Path) -> Result<bool> {
    let saved: Vec<(&str, PathBuf)> = ["", "-wal", "-shm"]
        .into_iter()
        .map(|suf| (suf, dir.join(format!("old-hub-state.db{suf}"))))
        .filter(|(_, p)| p.exists())
        .collect();
    if saved.is_empty() {
        return Ok(false);
    }
    if let Some(parent) = hub_state_db.parent() {
        fs::create_dir_all(parent)?;
    }
    for (suf, from) in saved {
        let mut dest = hub_state_db.to_path_buf().into_os_string();
        dest.push(suf);
        let dest = PathBuf::from(dest);
        if dest.exists() {
            fs::remove_file(&dest)
                .with_context(|| format!("remove aborted hub db {}", dest.display()))?;
        }
        fs::rename(&from, &dest)
            .with_context(|| format!("restore {} -> {}", from.display(), dest.display()))?;
    }
    Ok(true)
}

/// The newest migration backup that has not been rolled back.
pub fn latest_backup(pair: &Pair) -> Option<(PathBuf, Manifest)> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(backup_root(pair))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(MANIFEST).is_file() && !p.join(ROLLED_BACK).exists())
        .collect();
    dirs.sort();
    let dir = dirs.pop()?;
    let m: Manifest = serde_json::from_str(&fs::read_to_string(dir.join(MANIFEST)).ok()?).ok()?;
    Some((dir, m))
}

/// Put the files of a migration back and reload the old worker service.
/// Returns what it did, line by line.
///
/// When `wrote_worker` is `Some` (undoing a failed [`install`]), the snapshot
/// is copied back over `m.worker_cfg` only while that file still holds the
/// snapshot or the exact text this install wrote; otherwise it is left alone
/// so an edit made in between survives (#594). When `restore_old_db` is true,
/// any hub state db moved aside by [`set_old_hub_db_aside`] is put back.
fn restore(
    pair: &Pair,
    dir: &Path,
    m: &Manifest,
    ops: &dyn Ops,
    wrote_worker: Option<&str>,
    restore_old_db: bool,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    ops.stop(&pair.name(Kind::Hub));
    if m.hub_service_saved {
        crate::util::copy_file(&dir.join(SAVED_HUB_SERVICE), &m.hub_service)?;
        out.push(format!("restored {} (not loaded)", m.hub_service.display()));
    } else if m.hub_service.exists() {
        fs::remove_file(&m.hub_service)?;
        out.push(format!("stopped and removed {}", pair.name(Kind::Hub)));
    }
    let saved_cfg = dir.join(SAVED_CFG);
    let saved_text =
        fs::read_to_string(&saved_cfg).with_context(|| format!("read {}", saved_cfg.display()))?;
    let worker_outcome = crate::config_edit::locked(&m.worker_cfg, || {
        let outcome = match wrote_worker {
            Some(wrote) => crate::config_edit::replace_if_one_of(
                &m.worker_cfg,
                &[saved_text.as_str(), wrote],
                &saved_text,
            )?,
            None => {
                crate::config_edit::write_atomic(&m.worker_cfg, &saved_text)?;
                crate::config_edit::ReplaceOutcome::Written
            }
        };
        if outcome == crate::config_edit::ReplaceOutcome::Written {
            if let Ok(meta) = fs::metadata(&saved_cfg) {
                let _ = fs::set_permissions(&m.worker_cfg, meta.permissions());
            }
        }
        Ok(outcome)
    })?;
    match worker_outcome {
        crate::config_edit::ReplaceOutcome::Written => {
            out.push(format!("restored {}", m.worker_cfg.display()));
        }
        crate::config_edit::ReplaceOutcome::Changed => {
            out.push(format!(
                "left {} as it is (changed during the install; snapshot is in {})",
                m.worker_cfg.display(),
                saved_cfg.display()
            ));
        }
    }
    if m.hub_cfg.exists() {
        let kept = dir.join("hub.toml.rolled-back");
        crate::config_edit::locked(&m.hub_cfg, || {
            fs::rename(&m.hub_cfg, &kept).or_else(|_| {
                crate::util::copy_file(&m.hub_cfg, &kept)
                    .and_then(|_| Ok(fs::remove_file(&m.hub_cfg)?))
            })?;
            Ok(())
        })?;
        out.push(format!(
            "moved {} to {}",
            m.hub_cfg.display(),
            kept.display()
        ));
    }
    if restore_old_db && restore_old_hub_db(&m.hub_state_db, dir)? {
        out.push(format!("restored {}", m.hub_state_db.display()));
    }
    if m.worker_service_saved {
        crate::util::copy_file(&dir.join(SAVED_WORKER_SERVICE), &m.worker_service)?;
        ops.load(&pair.name(Kind::Worker), &m.worker_service)?;
        out.push(format!(
            "restored and reloaded {} (one process again)",
            pair.name(Kind::Worker)
        ));
    } else {
        ops.stop(&pair.name(Kind::Worker));
        if m.worker_service.exists() {
            fs::remove_file(&m.worker_service)?;
        }
        out.push(format!(
            "removed {} (no service was installed before)",
            pair.name(Kind::Worker)
        ));
    }
    fs::write(dir.join(ROLLED_BACK), crate::db::now_rfc3339())?;
    Ok(out)
}

/// `atr service unsplit`: undo the last migration to the pair.
pub fn rollback(pair: &Pair, force: bool, ops: &dyn Ops) -> Result<String> {
    let Some((dir, m)) = latest_backup(pair) else {
        bail!(
            "no migration backup under {} (nothing to roll back)",
            backup_root(pair).display()
        );
    };
    crate::service::worker_gate(pair, ops, force, "rolling back", crate::service::FORCE_HINT)?;
    let mut out = vec![format!(
        "rolling back the hub and worker pair from {}",
        dir.display()
    )];
    let open = if m.hub_state_db.exists() {
        Db::open(&m.hub_state_db)
            .and_then(|db| open_cycles(&db))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if !open.is_empty() {
        out.push(format!(
            "note: the hub was still following {} ({}). Their GitHub labels stay as they are; the single process does not know these cycles. Re-apply the intake label to start them again.",
            if open.len() == 1 { "1 cycle".to_string() } else { format!("{} cycles", open.len()) },
            open.join(", ")
        ));
    }
    out.extend(restore(pair, &dir, &m, ops, None, false)?);
    out.push(format!(
        "kept {} and the worker's state db as they are; the backup stays in {}",
        m.hub_state_db.display(),
        dir.display()
    ));
    Ok(out.join("\n"))
}

fn service_lines(pair: &Pair) -> String {
    format!(
        "  {} (ATR_ROLE=worker, config {})\n  {} (ATR_ROLE=hub, config {})",
        pair.name(Kind::Worker),
        pair.worker_cfg.display(),
        pair.name(Kind::Hub),
        pair.hub_cfg.display()
    )
}

fn load_pair(
    pair: &Pair,
    bin: &Path,
    ops: &dyn Ops,
    worker_listen: &str,
    hub_listen: &str,
    reload_worker: bool,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    if reload_worker {
        let file = crate::service::write_service(pair, Kind::Worker, "worker", bin)?;
        ops.load(&pair.name(Kind::Worker), &file)?;
        if !ops.wait_up(worker_listen, UP_WAIT) {
            out.push(format!(
                "warning: the worker did not answer on {worker_listen} within {}s (`atr logs`)",
                UP_WAIT.as_secs()
            ));
        }
    }
    // The hub last: it finds its worker already up.
    let file = crate::service::write_service(pair, Kind::Hub, "hub", bin)?;
    ops.load(&pair.name(Kind::Hub), &file)?;
    if !ops.wait_up(hub_listen, UP_WAIT) {
        out.push(format!(
            "warning: the hub did not answer on {hub_listen} within {}s (see the hub's log and {})",
            UP_WAIT.as_secs(),
            if pair.is_macos() {
                "~/Library/Logs/atr.hub.boot.err"
            } else {
                "`journalctl --user -u atr-hub`"
            }
        ));
    }
    Ok(out)
}

/// `hub.toml` is there: the host is already a pair. Write and load the two
/// service files; change no config.
fn install_existing(pair: &Pair, opts: &InstallOpts, bin: &Path, ops: &dyn Ops) -> Result<String> {
    let w = load_config(&pair.worker_cfg)?;
    let h = load_config(&pair.hub_cfg)
        .with_context(|| format!("hub config {}", pair.hub_cfg.display()))?;
    if h.listen == w.listen {
        bail!(
            "{} and {} have the same listen ({}); the hub and the worker cannot share a port",
            pair.hub_cfg.display(),
            pair.worker_cfg.display(),
            h.listen
        );
    }
    if h.state_db == w.state_db {
        bail!(
            "{} and {} have the same state_db ({}); the hub and the worker cannot share one",
            pair.hub_cfg.display(),
            pair.worker_cfg.display(),
            h.state_db.display()
        );
    }
    let mut out = Vec::new();
    // A worker that already runs as `worker` is left alone: nothing for it
    // changes, so nothing is worth interrupting.
    let wanted = crate::service::render_for(pair, Kind::Worker, "worker", bin);
    let same = fs::read_to_string(pair.file(Kind::Worker)).is_ok_and(|t| t == wanted);
    let reload_worker = !(same && ops.up(&w.listen));
    if opts.dry_run {
        return Ok(format!(
            "dry run: {} exists, so no config is changed. Would write and load:\n{}\n{}",
            pair.hub_cfg.display(),
            service_lines(pair),
            if reload_worker {
                "The worker service changes, so it is reloaded (only when idle)."
            } else {
                "The worker service is unchanged and up: it is left running."
            }
        ));
    }
    if reload_worker {
        crate::service::worker_gate(
            pair,
            ops,
            opts.force,
            "reloading the worker service",
            crate::service::FORCE_HINT,
        )?;
    }
    crate::service::write_launcher_for(pair, bin)?;
    out.push("installed the hub and worker pair:".to_string());
    out.push(service_lines(pair));
    out.extend(load_pair(
        pair,
        bin,
        ops,
        &w.listen,
        &h.listen,
        reload_worker,
    )?);
    if !reload_worker {
        out.push(format!(
            "{} was already a worker and is up: left running",
            pair.name(Kind::Worker)
        ));
    }
    if h.state_db.parent() == w.state_db.parent() {
        out.push(format!(
            "note: the hub's state_db ({}) is in the same folder as the worker's. Give the hub its own folder (for example {}): atr keeps other files beside a state db.",
            h.state_db.display(),
            h.state_db.parent().unwrap_or_else(|| Path::new(".")).join("hub").join("hub-state.db").display()
        ));
    }
    if w.hub_report.hub_url.trim().is_empty() {
        out.push(format!(
            "note: {} has no [hub_report]; the hub follows this worker by polling only (docs/hub-and-workers.md)",
            pair.worker_cfg.display()
        ));
    }
    Ok(out.join("\n"))
}

/// `atr service install` for the pair. Migrates a single process when there
/// is no `hub.toml` yet.
pub fn install(pair: &Pair, opts: &InstallOpts, bin: &Path, ops: &dyn Ops) -> Result<String> {
    if pair.hub_cfg.exists() {
        return install_existing(pair, opts, bin, ops);
    }
    let cfg = load_config(&pair.worker_cfg)?;
    let plan = plan(pair, |l| !ops.up(l) && port_bindable(l))?;
    let mut paused = false;
    if cfg.state_db.exists() {
        let db = Db::open(&cfg.state_db)?;
        let open = open_cycles(&db)?;
        if !open.is_empty() {
            bail!(
                "the hub in this process still follows {}: {}. The new hub starts on an empty state db and could not follow them. Wait until `atr hub cycles` prints `no open hub cycles` (or close one with `atr hub reset <owner/repo>#<n>`), then run this again. Nothing was changed.",
                if open.len() == 1 { "1 open cycle".to_string() } else { format!("{} open cycles", open.len()) },
                open.join(", ")
            );
        }
        paused = db.meta_get("intake_paused")?.as_deref() == Some("1");
    }
    // A hub nobody asked for must not start claiming: a host that never ran
    // one gets it paused, and says how to resume.
    let fresh = !plan.hub_was_on;
    let start_paused = paused || fresh;
    let resume = format!("ATR_CONFIG={} atr resume", pair.hub_cfg.display());

    if opts.dry_run {
        let mut out = vec![format!(
            "dry run: would move {} to a hub and a worker. Nothing was changed.",
            pair.worker_cfg.display()
        )];
        out.push(format!("write {}", pair.hub_cfg.display()));
        out.extend(plan.notes.iter().map(|n| format!("  {n}")));
        out.push("install and load, worker first:".into());
        out.push(service_lines(pair));
        out.push(if paused {
            format!("intake is paused (`atr pause`): the hub starts paused too. Resume it with `{resume}`.")
        } else if fresh {
            format!("this host never ran a hub: the hub starts paused. Start it claiming with `{resume}`.")
        } else {
            "the hub starts claiming at once (intake is not paused)".into()
        });
        out.push(format!("backup: {}/<time>", backup_root(pair).display()));
        return Ok(out.join("\n"));
    }

    let gate = || {
        crate::service::worker_gate(
            pair,
            ops,
            opts.force,
            "splitting the service",
            crate::service::FORCE_HINT,
        )
    };
    gate()?;
    let (dir, manifest) = backup(pair, &cfg, &plan)?;
    // The state db snapshot can take a while on a big db. Ask again right
    // before anything is changed: a task that arrived meanwhile is not
    // interrupted, and a backup of a move that never happened is not kept
    // (`atr service unsplit` would offer it).
    if let Err(e) = gate() {
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    enum Stage {
        Changed(anyhow::Error),
        Wrote(Result<()>),
    }
    // Compare under the config lock before mutating anything (hub state db,
    // hub.toml, service files), and hold the lock through writing `worker_cfg`
    // so a locked concurrent edit cannot slip in between; an edit seen at the
    // compare removes the backup and stops without running `restore` (#594).
    let stage = match crate::config_edit::locked(&pair.worker_cfg, || {
        if let Err(e) = crate::config_edit::check_unchanged(&pair.worker_cfg, &plan.worker_raw) {
            return Ok(Stage::Changed(e));
        }
        let res = (|| -> Result<()> {
            set_old_hub_db_aside(&plan.hub_state_db, &dir)?;
            if let Some(d) = pair.hub_cfg.parent() {
                fs::create_dir_all(d)?;
            }
            crate::config_edit::locked(&pair.hub_cfg, || {
                write_like(&pair.hub_cfg, &plan.hub_text, &pair.worker_cfg)
            })?;
            // Before the hub starts: a new hub reads this at start and claims nothing.
            let hub_db = Db::open(&plan.hub_state_db)?;
            hub_db.meta_set("intake_paused", if start_paused { "1" } else { "0" })?;
            drop(hub_db);
            write_like_if_unchanged(
                &pair.worker_cfg,
                &plan.worker_raw,
                &plan.worker_text,
                &dir.join(SAVED_CFG),
            )?;
            Ok(())
        })();
        Ok(Stage::Wrote(res))
    }) {
        Ok(s) => s,
        Err(e) => {
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    let outcome = match stage {
        Stage::Changed(e) => {
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
        Stage::Wrote(Err(e)) => Err(e),
        Stage::Wrote(Ok(())) => (|| -> Result<Vec<String>> {
            crate::service::write_launcher_for(pair, bin)?;
            load_pair(pair, bin, ops, &plan.worker_listen, &plan.hub_listen, true)
        })(),
    };
    let warnings = match outcome {
        Ok(w) => w,
        Err(e) => {
            let undone = match restore(
                pair,
                &dir,
                &manifest,
                ops,
                Some(plan.worker_text.as_str()),
                true,
            ) {
                Ok(lines) => format!("Put back:\n  {}", lines.join("\n  ")),
                Err(e2) => format!(
                    "Putting it back also failed ({e2:#}); the saved files are in {}",
                    dir.display()
                ),
            };
            bail!("split failed: {e:#}\n{undone}");
        }
    };

    let mut out = vec![format!(
        "split {} into a hub and a worker:",
        pair.worker_cfg.display()
    )];
    out.push(service_lines(pair));
    out.push(format!("wrote {}", pair.hub_cfg.display()));
    out.extend(plan.notes.iter().map(|n| format!("  {n}")));
    out.extend(warnings);
    out.push(if paused {
        format!("intake was paused (`atr pause`), so the hub started paused and claims nothing. Resume the hub with `{resume}` and the worker with `atr resume`.")
    } else if fresh {
        format!("this host never ran a hub, so the hub started paused and claims nothing. Start it claiming with `{resume}`.")
    } else {
        "the hub claims intake labels from now on".into()
    });
    out.push(format!(
        "hub dashboard: http://{}/   hub commands: ATR_CONFIG={} atr worker list",
        plan.hub_listen,
        pair.hub_cfg.display()
    ));
    out.push(format!(
        "backup: {}   undo: atr service unsplit",
        dir.display()
    ));
    Ok(out.join("\n"))
}

fn port_bindable(listen: &str) -> bool {
    std::net::TcpListener::bind(listen).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::testing::{pair_in, RecOps};
    use crate::service::{install_with_ops, InstallRole};

    const BIN: &str = "/opt/atr/bin/atr";

    /// A single process that is hub and worker, the layout before the split.
    const BOTH: &str = r#"
[log]
path = "/tmp/atr-test-logs/atr.log"

[host]
runner_lock_path = "/tmp/atr-test-runner.lock"

[telegram]
enabled = true
allowed_chat_ids = [1]

[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]

[[worker]]
name = "mhost"
local = true

[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"

[[repo]]
name = "app"
path = "/tmp/atr-test-app"
github = "acme/app"
label = "atr:code,atr:mhost,atr:mhost:ios,atr:mhost:android"

[[repo]]
name = "only-intake"
path = "/tmp/atr-test-other"
github = "acme/other"
label = "atr:go"
"#;

    fn free(_: &str) -> bool {
        true
    }

    fn split_opts() -> InstallOpts {
        InstallOpts {
            role: Some(InstallRole::Split),
            ..Default::default()
        }
    }

    #[test]
    fn plan_moves_the_hub_out_of_a_single_process() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:7420", BOTH);
        let plan = plan(&pair, free).unwrap();
        assert_eq!(plan.worker_name, "mhost");
        assert_eq!(plan.hub_listen, "127.0.0.1:7421");
        assert!(plan.hub_was_on);

        let h = parse_config_toml(&plan.hub_text).unwrap();
        assert!(h.hub.enabled);
        assert_eq!(h.listen, "127.0.0.1:7421");
        assert_eq!(h.hub.intake_labels, vec!["atr:go", "atr:code"]);
        let mhost = h.workers.iter().find(|w| w.name == "mhost").unwrap();
        assert!(!mhost.local, "the hub runs no tasks: no worker is local");
        assert_eq!(mhost.status_url, "http://127.0.0.1:7420/status");
        assert_eq!(
            h.workers
                .iter()
                .find(|w| w.name == "m1")
                .unwrap()
                .status_url,
            "https://m1.example.ts.net/status"
        );
        // One bot, one runner lock, one log file each.
        assert!(!h.telegram.enabled);
        assert!(h.host.runner_lock_path.as_os_str().is_empty());
        assert_eq!(h.log.path, Path::new("/tmp/atr-test-logs/atr-hub.log"));
        assert!(h.hub_report.hub_url.is_empty());
        assert_eq!(
            h.repos[0].label,
            "atr:mhost,atr:mhost:ios,atr:mhost:android"
        );
        assert!(h.hub_allowed_problems().is_empty());

        let w = parse_config_toml(&plan.worker_text).unwrap();
        assert!(!w.hub.enabled);
        assert!(w.telegram.enabled, "the bot stays on the worker");
        assert_eq!(w.listen, "127.0.0.1:7420");
        assert_eq!(w.hub_report.hub_url, "http://127.0.0.1:7421");
        assert_eq!(w.hub_report.worker, "mhost");
        // Intake labels are the hub's; the worker keeps its own.
        assert_eq!(
            w.repos[0].label,
            "atr:mhost,atr:mhost:ios,atr:mhost:android"
        );
        assert_eq!(
            w.repos[1].label,
            "atr:mhost,atr:mhost:ios,atr:mhost:android"
        );

        // The two never share a state folder (runner reap files live there).
        assert_ne!(h.state_db.parent(), w.state_db.parent());
        assert!(h.state_db.ends_with("hub/hub-state.db"), "{:?}", h.state_db);
    }

    /// A single host that never ran a hub still gets the pair: the installer
    /// writes the local worker entry a hub needs.
    #[test]
    fn plan_for_a_host_without_a_hub_adds_the_local_worker() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "0.0.0.0:7420", "");
        let plan = plan(&pair, |l| l != "127.0.0.1:7421").unwrap();
        assert!(!plan.hub_was_on);
        assert_eq!(plan.hub_listen, "127.0.0.1:7422", "7421 was taken");
        let h = parse_config_toml(&plan.hub_text).unwrap();
        assert!(h.hub.enabled);
        assert_eq!(h.workers.len(), 1);
        assert_eq!(h.workers[0].name, plan.worker_name);
        assert_eq!(h.workers[0].status_url, "http://127.0.0.1:7420/status");
        assert!(crate::config::valid_repo_name(&plan.worker_name));
        let w = parse_config_toml(&plan.worker_text).unwrap();
        assert!(!w.hub.enabled);
        // #242: the worker's own small page needs no setting, and the full
        // page is the hub's, so the installer does not turn `worker_page` on.
        assert!(w.dashboard.enabled && !w.dashboard.worker_page);
        assert!(
            plan.notes.iter().any(|n| n.contains(
                "http://127.0.0.1:7420/ is now this worker's own small page, on this machine only"
            ) && n.contains("http://127.0.0.1:7422/")),
            "{:?}",
            plan.notes
        );
        assert_eq!(w.hub_report.worker, plan.worker_name);
        assert_eq!(w.hub_report.hub_url, "http://127.0.0.1:7422");
    }

    #[test]
    fn migrate_writes_both_services_worker_first_and_backs_up() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47520", BOTH);
        let before = fs::read_to_string(&pair.worker_cfg).unwrap();
        // The single service as it is today: no ATR_ROLE.
        let old_plist = "old single-process service file\n";
        fs::create_dir_all(pair.file(Kind::Worker).parent().unwrap()).unwrap();
        fs::write(pair.file(Kind::Worker), old_plist).unwrap();
        let ops = RecOps::default();

        let out = install_with_ops(&pair, &InstallOpts::default(), Path::new(BIN), &ops).unwrap();
        assert!(out.contains("split"), "{out}");
        assert!(out.contains("atr service unsplit"), "{out}");
        assert_eq!(
            ops.calls(),
            vec![
                format!("load {}", pair.name(Kind::Worker)),
                format!("load {}", pair.name(Kind::Hub))
            ],
            "worker first, hub last"
        );
        let w = pair.installed(Kind::Worker).unwrap();
        let h = pair.installed(Kind::Hub).unwrap();
        assert_eq!(w.role.as_deref(), Some("worker"));
        assert_eq!(h.role.as_deref(), Some("hub"));
        assert_eq!(h.config.as_deref(), Some(pair.hub_cfg.as_path()));
        assert!(load_config(&pair.hub_cfg).unwrap().hub.enabled);
        assert!(!load_config(&pair.worker_cfg).unwrap().hub.enabled);

        let (dir, m) = latest_backup(&pair).unwrap();
        assert_eq!(fs::read_to_string(dir.join(SAVED_CFG)).unwrap(), before);
        assert_eq!(
            fs::read_to_string(dir.join(SAVED_WORKER_SERVICE)).unwrap(),
            old_plist
        );
        assert!(m.worker_service_saved && !m.hub_service_saved);

        // Was a hub and not paused: the new hub is not paused either.
        let hub_db = Db::open(&m.hub_state_db).unwrap();
        assert_eq!(
            hub_db.meta_get("intake_paused").unwrap().as_deref(),
            Some("0")
        );

        // A second install finds the pair and changes no config.
        let cfg_now = fs::read_to_string(&pair.worker_cfg).unwrap();
        let hub_now = fs::read_to_string(&pair.hub_cfg).unwrap();
        install_with_ops(&pair, &InstallOpts::default(), Path::new(BIN), &ops).unwrap();
        assert_eq!(fs::read_to_string(&pair.worker_cfg).unwrap(), cfg_now);
        assert_eq!(fs::read_to_string(&pair.hub_cfg).unwrap(), hub_now);
    }

    /// A stored `atr pause` is in the hub's state db before the hub is loaded.
    #[test]
    fn a_stored_pause_is_set_before_the_hub_starts() {
        struct PauseAtLoad {
            inner: RecOps,
            hub_db: PathBuf,
            seen: std::sync::Mutex<Option<String>>,
        }
        impl Ops for PauseAtLoad {
            fn load(&self, name: &str, file: &Path) -> Result<()> {
                if name.contains("hub") {
                    let v = Db::open(&self.hub_db)
                        .unwrap()
                        .meta_get("intake_paused")
                        .unwrap();
                    *self.seen.lock().unwrap() = v;
                }
                self.inner.load(name, file)
            }
            fn stop(&self, name: &str) {
                self.inner.stop(name)
            }
            fn kick(&self, name: &str) -> Result<()> {
                self.inner.kick(name)
            }
            fn up(&self, listen: &str) -> bool {
                self.inner.up(listen)
            }
            fn wait_up(&self, _: &str, _: Duration) -> bool {
                true
            }
        }
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47521", BOTH);
        let cfg = load_config(&pair.worker_cfg).unwrap();
        Db::open(&cfg.state_db)
            .unwrap()
            .meta_set("intake_paused", "1")
            .unwrap();
        let ops = PauseAtLoad {
            inner: RecOps::default(),
            hub_db: cfg.state_db.parent().unwrap().join("hub/hub-state.db"),
            seen: Default::default(),
        };
        let out = install_with_ops(&pair, &InstallOpts::default(), Path::new(BIN), &ops).unwrap();
        assert_eq!(
            ops.seen.lock().unwrap().as_deref(),
            Some("1"),
            "pause must be stored before the hub service is loaded"
        );
        assert!(out.contains("started paused"), "{out}");
        assert!(out.contains("atr resume"), "{out}");
        // The worker's own stored pause is untouched.
        assert_eq!(
            Db::open(&cfg.state_db)
                .unwrap()
                .meta_get("intake_paused")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        // What `atr serve` reads at start.
        let shared = crate::app::Shared::open(pair.hub_cfg.clone()).unwrap();
        assert!(shared
            .intake
            .paused
            .load(std::sync::atomic::Ordering::Relaxed));
    }

    /// A hub nobody asked for claims nothing until it is resumed.
    #[test]
    fn a_new_hub_on_a_host_without_one_starts_paused() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47522", "");
        let ops = RecOps::default();
        let out = install_with_ops(&pair, &InstallOpts::default(), Path::new(BIN), &ops).unwrap();
        assert!(out.contains("never ran a hub"), "{out}");
        let (_, m) = latest_backup(&pair).unwrap();
        assert_eq!(
            Db::open(&m.hub_state_db)
                .unwrap()
                .meta_get("intake_paused")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        let h = load_config(&pair.hub_cfg).unwrap();
        assert!(h.hub.enabled && h.workers.len() == 1);
    }

    fn open_lane(db: &Db) {
        db.hub_replace_issue(
            "acme/app",
            7,
            &[crate::db::HubLane {
                repo: "acme/app".into(),
                issue: 7,
                lane: "ios".into(),
                intake: "atr:go".into(),
                kind: "proof".into(),
                worker: "mhost".into(),
                label: "atr:mhost:ios".into(),
                state: "assigned".into(),
                tries: 0,
                misses: 0,
                task_key: String::new(),
                detail: String::new(),
                created: crate::db::now_rfc3339(),
                head_sha: String::new(),
                labels_sig: String::new(),
                route_reason: String::new(),
                seen_detail: String::new(),
            }],
        )
        .unwrap();
    }

    /// In-flight hub lanes are not carried over: the migration refuses while
    /// any exist, and changes nothing.
    #[test]
    fn migrate_refuses_while_a_hub_cycle_is_open() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47523", BOTH);
        let before = fs::read_to_string(&pair.worker_cfg).unwrap();
        let cfg = load_config(&pair.worker_cfg).unwrap();
        open_lane(&Db::open(&cfg.state_db).unwrap());
        let ops = RecOps::default();
        for opts in [
            InstallOpts::default(),
            InstallOpts {
                force: true,
                ..Default::default()
            },
        ] {
            let err = install_with_ops(&pair, &opts, Path::new(BIN), &ops)
                .unwrap_err()
                .to_string();
            assert!(err.contains("acme/app#7"), "{err}");
            assert!(err.contains("Nothing was changed"), "{err}");
        }
        assert!(ops.calls().is_empty());
        assert!(!pair.hub_cfg.exists());
        assert!(!pair.file(Kind::Hub).exists());
        assert_eq!(fs::read_to_string(&pair.worker_cfg).unwrap(), before);
        assert!(latest_backup(&pair).is_none());
    }

    #[test]
    fn migrate_refuses_while_the_worker_has_work() {
        for status in ["running", "queued"] {
            let home = tempfile::tempdir().unwrap();
            let pair = pair_in(home.path(), "127.0.0.1:47524", BOTH);
            let before = fs::read_to_string(&pair.worker_cfg).unwrap();
            let cfg = load_config(&pair.worker_cfg).unwrap();
            let db = Db::open(&cfg.state_db).unwrap();
            db.upsert_task("app-9", "/repo", None).unwrap();
            db.set_status("app-9", status).unwrap();
            drop(db);
            let ops = RecOps::default();
            ops.set_up("127.0.0.1:47524");
            let err = install_with_ops(&pair, &InstallOpts::default(), Path::new(BIN), &ops)
                .unwrap_err()
                .to_string();
            assert!(err.contains("app-9") && err.contains(status), "{err}");
            assert!(!pair.hub_cfg.exists() && ops.calls().is_empty());
            assert_eq!(fs::read_to_string(&pair.worker_cfg).unwrap(), before);
        }
    }

    /// The snapshot takes time. Work that arrives while it is taken still
    /// holds the move, and no backup of a move that never happened is left.
    #[test]
    fn work_that_arrives_during_the_backup_still_holds_the_move() {
        struct BusyOnSecondLook {
            inner: RecOps,
            looks: std::sync::atomic::AtomicUsize,
            db: PathBuf,
        }
        impl Ops for BusyOnSecondLook {
            fn load(&self, name: &str, file: &Path) -> Result<()> {
                self.inner.load(name, file)
            }
            fn stop(&self, name: &str) {
                self.inner.stop(name)
            }
            fn kick(&self, name: &str) -> Result<()> {
                self.inner.kick(name)
            }
            fn up(&self, listen: &str) -> bool {
                if listen != "127.0.0.1:47532" {
                    return false;
                }
                // The gate asks once per look. The first look finds an idle
                // worker; a task arrives before the second.
                if self.looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                    let db = Db::open(&self.db).unwrap();
                    db.upsert_task("late-1", "/repo", None).unwrap();
                    db.set_status("late-1", "queued").unwrap();
                }
                true
            }
            fn wait_up(&self, _: &str, _: Duration) -> bool {
                true
            }
        }
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47532", BOTH);
        let before = fs::read_to_string(&pair.worker_cfg).unwrap();
        let cfg = load_config(&pair.worker_cfg).unwrap();
        drop(Db::open(&cfg.state_db).unwrap());
        let ops = BusyOnSecondLook {
            inner: RecOps::default(),
            looks: Default::default(),
            db: cfg.state_db.clone(),
        };
        // `plan` probes the hub's port through `up` too; only the worker's
        // listen address counts as a look.
        let err = install_with_ops(&pair, &InstallOpts::default(), Path::new(BIN), &ops)
            .unwrap_err()
            .to_string();
        assert!(err.contains("late-1"), "{err}");
        assert_eq!(
            ops.looks.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the gate looked before and after the backup"
        );
        assert!(ops.inner.calls().is_empty());
        assert!(!pair.hub_cfg.exists());
        assert_eq!(fs::read_to_string(&pair.worker_cfg).unwrap(), before);
        assert!(
            latest_backup(&pair).is_none(),
            "no backup of a move that never happened"
        );
    }

    #[test]
    fn dry_run_changes_nothing_and_says_what_it_would_do() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47525", BOTH);
        let before = fs::read_to_string(&pair.worker_cfg).unwrap();
        let ops = RecOps::default();
        let out = install_with_ops(
            &pair,
            &InstallOpts {
                dry_run: true,
                ..Default::default()
            },
            Path::new(BIN),
            &ops,
        )
        .unwrap();
        assert!(out.contains("dry run"), "{out}");
        assert!(
            out.contains("ATR_ROLE=hub") && out.contains("ATR_ROLE=worker"),
            "{out}"
        );
        assert!(out.contains("[[worker]] mhost"), "{out}");
        assert!(ops.calls().is_empty());
        assert!(!pair.hub_cfg.exists() && !pair.file(Kind::Worker).exists());
        assert!(!backup_root(&pair).exists());
        assert_eq!(fs::read_to_string(&pair.worker_cfg).unwrap(), before);
    }

    #[test]
    fn rollback_restores_the_single_process() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47526", BOTH);
        let before = fs::read_to_string(&pair.worker_cfg).unwrap();
        let old_plist = "old single-process service file\n";
        fs::create_dir_all(pair.file(Kind::Worker).parent().unwrap()).unwrap();
        fs::write(pair.file(Kind::Worker), old_plist).unwrap();
        let ops = RecOps::default();
        install_with_ops(&pair, &split_opts(), Path::new(BIN), &ops).unwrap();
        let (dir, m) = latest_backup(&pair).unwrap();
        assert!(pair.hub_cfg.exists());

        let ops = RecOps::default();
        let out = rollback(&pair, false, &ops).unwrap();
        assert_eq!(fs::read_to_string(&pair.worker_cfg).unwrap(), before);
        assert_eq!(
            fs::read_to_string(pair.file(Kind::Worker)).unwrap(),
            old_plist
        );
        assert!(!pair.file(Kind::Hub).exists(), "hub service file removed");
        assert!(!pair.hub_cfg.exists(), "hub.toml moved out of the way");
        assert!(dir.join("hub.toml.rolled-back").exists());
        assert!(m.hub_state_db.exists(), "the hub's state db is kept");
        assert_eq!(
            ops.calls(),
            vec![
                format!("stop {}", pair.name(Kind::Hub)),
                format!("load {}", pair.name(Kind::Worker))
            ]
        );
        assert!(out.contains("one process again"), "{out}");

        // Nothing left to roll back; a new migration can start clean.
        let err = rollback(&pair, false, &ops).unwrap_err().to_string();
        assert!(err.contains("nothing to roll back"), "{err}");
        open_lane(&Db::open(&m.hub_state_db).unwrap());
        install_with_ops(&pair, &split_opts(), Path::new(BIN), &RecOps::default()).unwrap();
        let fresh = Db::open(&m.hub_state_db).unwrap();
        assert!(
            open_cycles(&fresh).unwrap().is_empty(),
            "a rolled-back hub's lanes must not come back in a new hub"
        );
    }

    /// The undo is the emergency path: it goes ahead with a hub cycle open,
    /// and names it, because nothing rewinds the labels the hub wrote.
    #[test]
    fn rollback_names_the_cycles_the_hub_still_followed() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47531", BOTH);
        install_with_ops(&pair, &split_opts(), Path::new(BIN), &RecOps::default()).unwrap();
        let (_, m) = latest_backup(&pair).unwrap();
        open_lane(&Db::open(&m.hub_state_db).unwrap());
        let out = rollback(&pair, false, &RecOps::default()).unwrap();
        assert!(out.contains("1 cycle (acme/app#7)"), "{out}");
        assert!(out.contains("Re-apply the intake label"), "{out}");
        assert!(!pair.hub_cfg.exists());
    }

    #[test]
    fn rollback_refuses_while_the_worker_has_work_unless_forced() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47527", BOTH);
        let ops = RecOps::default();
        install_with_ops(&pair, &split_opts(), Path::new(BIN), &ops).unwrap();
        let cfg = load_config(&pair.worker_cfg).unwrap();
        let db = Db::open(&cfg.state_db).unwrap();
        db.upsert_task("app-3", "/repo", None).unwrap();
        db.set_status("app-3", "running").unwrap();
        drop(db);
        let ops = RecOps::default();
        ops.set_up("127.0.0.1:47527");
        let err = rollback(&pair, false, &ops).unwrap_err().to_string();
        assert!(err.contains("app-3"), "{err}");
        assert!(pair.hub_cfg.exists() && ops.calls().is_empty());
        rollback(&pair, true, &ops).unwrap();
        assert!(!pair.hub_cfg.exists());
    }

    /// A failure while loading the hub puts every file back.
    #[test]
    fn a_failed_split_is_undone() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47528", BOTH);
        let before = fs::read_to_string(&pair.worker_cfg).unwrap();
        let old_plist = "old single-process service file\n";
        fs::create_dir_all(pair.file(Kind::Worker).parent().unwrap()).unwrap();
        fs::write(pair.file(Kind::Worker), old_plist).unwrap();
        let ops = RecOps::default();
        *ops.fail.lock().unwrap() = Some("hub".into());
        let err = install_with_ops(&pair, &InstallOpts::default(), Path::new(BIN), &ops)
            .unwrap_err()
            .to_string();
        assert!(err.contains("split failed"), "{err}");
        assert!(err.contains("Put back"), "{err}");
        assert_eq!(fs::read_to_string(&pair.worker_cfg).unwrap(), before);
        assert_eq!(
            fs::read_to_string(pair.file(Kind::Worker)).unwrap(),
            old_plist
        );
        assert!(!pair.hub_cfg.exists() && !pair.file(Kind::Hub).exists());
        // The old worker was loaded again after the new one.
        let w = format!("load {}", pair.name(Kind::Worker));
        assert_eq!(ops.calls().iter().filter(|c| **c == w).count(), 2);
    }

    /// The pair is already there (hub.toml exists): install is quiet on a
    /// worker that already runs as a worker, and never edits a config.
    #[test]
    fn install_on_a_split_host_leaves_an_unchanged_worker_running() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47529", BOTH);
        let ops = RecOps::default();
        install_with_ops(&pair, &split_opts(), Path::new(BIN), &ops).unwrap();

        // Worker busy and up, file unchanged: only the hub is reloaded.
        let cfg = load_config(&pair.worker_cfg).unwrap();
        let db = Db::open(&cfg.state_db).unwrap();
        db.upsert_task("app-5", "/repo", None).unwrap();
        db.set_status("app-5", "running").unwrap();
        drop(db);
        let ops = RecOps::default();
        ops.set_up("127.0.0.1:47529");
        let out = install_with_ops(&pair, &InstallOpts::default(), Path::new(BIN), &ops).unwrap();
        assert_eq!(ops.calls(), vec![format!("load {}", pair.name(Kind::Hub))]);
        assert!(out.contains("left running"), "{out}");

        // A hand-made worker file (no ATR_ROLE) must be replaced, so the
        // busy worker holds the install.
        fs::write(pair.file(Kind::Worker), "hand made\n").unwrap();
        let ops = RecOps::default();
        ops.set_up("127.0.0.1:47529");
        let err = install_with_ops(&pair, &InstallOpts::default(), Path::new(BIN), &ops)
            .unwrap_err()
            .to_string();
        assert!(err.contains("app-5"), "{err}");
        assert!(ops.calls().is_empty());
        assert_eq!(
            fs::read_to_string(pair.file(Kind::Worker)).unwrap(),
            "hand made\n"
        );
    }

    #[test]
    fn a_pair_that_shares_a_port_or_a_state_db_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47530", "");
        fs::copy(&pair.worker_cfg, &pair.hub_cfg).unwrap();
        let err = install_with_ops(&pair, &split_opts(), Path::new(BIN), &RecOps::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("same listen"), "{err}");
    }

    #[test]
    fn pr_watch_records_do_not_count_as_open_cycles_or_block_install() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47531", BOTH);
        let cfg = load_config(&pair.worker_cfg).unwrap();
        let db = Db::open(&cfg.state_db).unwrap();
        // Clean PR, sent-back PR, and quiet issue watch records must not block split install.
        for rec in [
            crate::hub::pr_watch::PrWatchRecord {
                repo: "example/app-repo".into(),
                number: 10,
                item_kind: "pr".into(),
                last_result: "clean".into(),
                next_action: "none".into(),
                ..Default::default()
            },
            crate::hub::pr_watch::PrWatchRecord {
                repo: "example/app-repo".into(),
                number: 11,
                item_kind: "pr".into(),
                last_result: "red_check".into(),
                tries_used: 2,
                sent_back: true,
                sent_back_to: "app-owner".into(),
                next_action: "sent back to app-owner".into(),
                ..Default::default()
            },
            crate::hub::pr_watch::PrWatchRecord {
                repo: "example/app-repo".into(),
                number: 12,
                item_kind: "issue".into(),
                last_result: "labelled".into(),
                next_action: "none".into(),
                ..Default::default()
            },
        ] {
            crate::hub::pr_watch::save_record(&db, &rec).unwrap();
        }
        assert!(
            open_cycles(&db).unwrap().is_empty(),
            "pr_watch records must never appear in open_cycles"
        );
        drop(db);

        let ops = RecOps::default();
        install_with_ops(&pair, &split_opts(), Path::new(BIN), &ops)
            .expect("pr_watch records must not block split install");
    }

    /// #594: if the worker config changes after backup (before mutations),
    /// install refuses before touching hub.toml or moving the old hub state db
    /// aside, does not run restore, and keeps the new bytes and old hub db.
    #[test]
    fn worker_edit_after_backup_refuses_before_mutation_and_keeps_hub_db() {
        struct EditOnSecondGate {
            inner: RecOps,
            looks: std::sync::atomic::AtomicUsize,
            worker_cfg: PathBuf,
        }
        impl Ops for EditOnSecondGate {
            fn load(&self, name: &str, file: &Path) -> Result<()> {
                self.inner.load(name, file)
            }
            fn stop(&self, name: &str) {
                self.inner.stop(name)
            }
            fn kick(&self, name: &str) -> Result<()> {
                self.inner.kick(name)
            }
            fn up(&self, listen: &str) -> bool {
                if listen != "127.0.0.1:47533" {
                    return false;
                }
                if self.looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                    let mut text = fs::read_to_string(&self.worker_cfg).unwrap();
                    text.push_str("\n# concurrent edit after backup\n");
                    fs::write(&self.worker_cfg, text).unwrap();
                }
                true
            }
            fn wait_up(&self, _: &str, _: Duration) -> bool {
                true
            }
        }
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47533", BOTH);
        let cfg = load_config(&pair.worker_cfg).unwrap();
        drop(Db::open(&cfg.state_db).unwrap());
        let old_hub_db = cfg.state_db.parent().unwrap().join("hub/hub-state.db");
        fs::create_dir_all(old_hub_db.parent().unwrap()).unwrap();
        open_lane(&Db::open(&old_hub_db).unwrap());

        let ops = EditOnSecondGate {
            inner: RecOps::default(),
            looks: Default::default(),
            worker_cfg: pair.worker_cfg.clone(),
        };
        let err = install_with_ops(&pair, &split_opts(), Path::new(BIN), &ops)
            .unwrap_err()
            .to_string();
        assert_eq!(
            ops.looks.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the gate must have run before and after backup"
        );
        assert!(err.contains("changed since this plan was made"), "{err}");
        assert!(
            !err.contains("Put back"),
            "must not run restore before mutation: {err}"
        );
        assert!(ops.inner.calls().is_empty());
        assert!(!pair.hub_cfg.exists());
        assert!(latest_backup(&pair).is_none());
        assert!(
            fs::read_to_string(&pair.worker_cfg)
                .unwrap()
                .contains("# concurrent edit after backup"),
            "concurrent edit must survive"
        );
        // Existing hub state db is still intact in place.
        assert_eq!(
            open_cycles(&Db::open(&old_hub_db).unwrap()).unwrap(),
            vec!["acme/app#7"]
        );
    }

    /// #594: when `restore` runs after a later failure (here loading the hub
    /// fails), it leaves a concurrently edited worker config alone and says
    /// so, and puts a moved-aside hub state db back.
    #[test]
    fn failed_split_restore_keeps_concurrent_worker_edit_and_puts_hub_db_back() {
        struct EditAndFailHubLoad {
            inner: RecOps,
            worker_cfg: PathBuf,
        }
        impl Ops for EditAndFailHubLoad {
            fn load(&self, name: &str, file: &Path) -> Result<()> {
                if name.contains("hub") {
                    let mut text = fs::read_to_string(&self.worker_cfg).unwrap();
                    text.push_str("\n# concurrent edit during load\n");
                    fs::write(&self.worker_cfg, text).unwrap();
                    bail!("hub load failed");
                }
                self.inner.load(name, file)
            }
            fn stop(&self, name: &str) {
                self.inner.stop(name)
            }
            fn kick(&self, name: &str) -> Result<()> {
                self.inner.kick(name)
            }
            fn up(&self, listen: &str) -> bool {
                self.inner.up(listen)
            }
            fn wait_up(&self, _: &str, _: Duration) -> bool {
                true
            }
        }
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47534", BOTH);
        let cfg = load_config(&pair.worker_cfg).unwrap();
        let old_hub_db = cfg.state_db.parent().unwrap().join("hub/hub-state.db");
        fs::create_dir_all(old_hub_db.parent().unwrap()).unwrap();
        open_lane(&Db::open(&old_hub_db).unwrap());

        let ops = EditAndFailHubLoad {
            inner: RecOps::default(),
            worker_cfg: pair.worker_cfg.clone(),
        };
        let err = install_with_ops(&pair, &split_opts(), Path::new(BIN), &ops)
            .unwrap_err()
            .to_string();
        assert!(err.contains("split failed"), "{err}");
        assert!(err.contains("changed during the install"), "{err}");
        assert!(
            fs::read_to_string(&pair.worker_cfg)
                .unwrap()
                .contains("# concurrent edit during load"),
            "restore must not overwrite concurrent edit"
        );
        assert!(!pair.hub_cfg.exists());
        // The moved-aside hub state db is back with its original data.
        assert_eq!(
            open_cycles(&Db::open(&old_hub_db).unwrap()).unwrap(),
            vec!["acme/app#7"]
        );
    }

    /// #594: when `restore` runs after a later failure and the worker config
    /// is still what the install wrote, restore puts both the snapshot and a
    /// moved-aside hub state db back.
    #[test]
    fn failed_split_restore_puts_unchanged_worker_and_old_hub_db_back() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47535", BOTH);
        let before = fs::read_to_string(&pair.worker_cfg).unwrap();
        let cfg = load_config(&pair.worker_cfg).unwrap();
        let old_hub_db = cfg.state_db.parent().unwrap().join("hub/hub-state.db");
        fs::create_dir_all(old_hub_db.parent().unwrap()).unwrap();
        open_lane(&Db::open(&old_hub_db).unwrap());

        let ops = RecOps::default();
        *ops.fail.lock().unwrap() = Some("hub".into());
        let err = install_with_ops(&pair, &split_opts(), Path::new(BIN), &ops)
            .unwrap_err()
            .to_string();
        assert!(err.contains("split failed"), "{err}");
        assert_eq!(fs::read_to_string(&pair.worker_cfg).unwrap(), before);
        assert!(!pair.hub_cfg.exists());
        assert_eq!(
            open_cycles(&Db::open(&old_hub_db).unwrap()).unwrap(),
            vec!["acme/app#7"]
        );
    }

    /// #594: `restore_old_hub_db` replaces only suffixes that reached the backup
    /// dir, so a partial set-aside never removes an unmoved live `-wal` or `-shm`.
    #[test]
    fn restore_old_hub_db_keeps_unmoved_live_wal_and_shm() {
        let dir = tempfile::tempdir().unwrap();
        let hub_db = dir.path().join("hub/hub-state.db");
        let hub_wal = dir.path().join("hub/hub-state.db-wal");
        let hub_shm = dir.path().join("hub/hub-state.db-shm");
        let backup = dir.path().join("backup");
        fs::create_dir_all(hub_db.parent().unwrap()).unwrap();
        fs::create_dir_all(&backup).unwrap();

        // Partial set-aside: only the main db was moved aside; live -wal/-shm remain.
        fs::write(backup.join("old-hub-state.db"), b"saved-main").unwrap();
        fs::write(&hub_db, b"aborted-main").unwrap();
        fs::write(&hub_wal, b"live-wal-uncheckpointed").unwrap();
        fs::write(&hub_shm, b"live-shm-uncheckpointed").unwrap();

        assert!(restore_old_hub_db(&hub_db, &backup).unwrap());
        assert_eq!(fs::read(&hub_db).unwrap(), b"saved-main");
        assert!(!backup.join("old-hub-state.db").exists());
        assert_eq!(
            fs::read(&hub_wal).unwrap(),
            b"live-wal-uncheckpointed",
            "live -wal without a backup must not be deleted"
        );
        assert_eq!(
            fs::read(&hub_shm).unwrap(),
            b"live-shm-uncheckpointed",
            "live -shm without a backup must not be deleted"
        );

        // Full set-aside: all three suffixes are restored and overwrite live files.
        fs::write(backup.join("old-hub-state.db"), b"saved-main-2").unwrap();
        fs::write(backup.join("old-hub-state.db-wal"), b"saved-wal-2").unwrap();
        fs::write(backup.join("old-hub-state.db-shm"), b"saved-shm-2").unwrap();
        fs::write(&hub_db, b"aborted-main-2").unwrap();
        fs::write(&hub_wal, b"aborted-wal-2").unwrap();
        fs::write(&hub_shm, b"aborted-shm-2").unwrap();

        assert!(restore_old_hub_db(&hub_db, &backup).unwrap());
        assert_eq!(fs::read(&hub_db).unwrap(), b"saved-main-2");
        assert_eq!(fs::read(&hub_wal).unwrap(), b"saved-wal-2");
        assert_eq!(fs::read(&hub_shm).unwrap(), b"saved-shm-2");
    }

    /// #594: `install` keeps the worker-config lock held from `check_unchanged`
    /// through writing `worker_cfg`, so a locked concurrent edit cannot slip in
    /// between the compare and the write.
    #[test]
    fn install_holds_worker_config_lock_across_compare_and_write() {
        let home = tempfile::tempdir().unwrap();
        let pair = pair_in(home.path(), "127.0.0.1:47536", BOTH);
        let cfg = load_config(&pair.worker_cfg).unwrap();
        let old_hub_db = cfg.state_db.parent().unwrap().join("hub/hub-state.db");
        fs::create_dir_all(old_hub_db.parent().unwrap()).unwrap();
        open_lane(&Db::open(&old_hub_db).unwrap());

        // Hold the hub-config lock so `install` pauses after `set_old_hub_db_aside`
        // (strictly after `check_unchanged`) and before `write_like_if_unchanged`.
        let hub_lock_path = pair.hub_cfg.with_file_name(".hub.toml.lock");
        let hub_lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&hub_lock_path)
            .unwrap();
        hub_lock.lock().unwrap();

        let worker_lock_path = pair.worker_cfg.with_file_name(".config.toml.lock");
        let pair_clone = pair.clone();
        let handle = std::thread::spawn(move || {
            let ops = RecOps::default();
            install_with_ops(&pair_clone, &split_opts(), Path::new(BIN), &ops)
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while old_hub_db.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "install did not reach set_old_hub_db_aside"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let probe = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&worker_lock_path)
            .unwrap();
        assert!(
            matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "worker config lock must stay held between check_unchanged and worker write"
        );
        drop(probe);

        drop(hub_lock);
        handle.join().unwrap().unwrap();
    }
}
