//! Workers follow the hub's atr version (#418), opt-in with
//! `[upgrade] follow_hub = true` on a worker that reports to a hub over HTTP
//! (`[hub_report] hub_url`). Off by default: with it off nothing here runs
//! and the worker never asks the hub for anything new.
//!
//! The worker learns the hub's version from the answer to its report
//! (`Link::hub_version`). When the hub runs a newer release and the worker
//! is idle (the gate `atr upgrade` uses: no running, queued or open-session
//! work), the worker asks the hub for the one upgrade slot (`upgrade_to` in
//! its report). With the slot it starts `atr upgrade <version> --follow-hub`
//! as a process of its own, outside the service (the upgrade restarts the
//! service, and the upgrade must outlive that). That process
//! ([`run_upgrade`]) checks the release notes for a hold, swaps the binary,
//! restarts the services, and waits for the new worker to answer `/health`
//! with the new version. If it does not, it rolls back (`atr rollback`) and
//! the worker backs off for [`FAIL_BACKOFF`].
//!
//! Never "latest", never a downgrade, never past the hub: the target is the
//! hub's exact `major.minor.patch`, and only when it is newer than this atr.
//!
//! The state lives in the state db's `meta` table (no schema change), so the
//! worker that comes back after the restart, `atr status` and `atr doctor`
//! read the same record. The worker emits `upgrade_done` / `upgrade_failed`
//! once per finished upgrade, from the service, so the event does not depend
//! on the short-lived upgrade process.

use crate::app::Shared;
use crate::config::Config;
use crate::db::Db;
use crate::hub::dash::{version_skew, Skew};
use crate::hub_report::Link;
use anyhow::{bail, Context, Result};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
mod tests;

/// `meta` key of the [`State`].
const META: &str = "follow_hub_state";
/// How long a worker waits after a failed upgrade before it tries again.
pub const FAIL_BACKOFF: Duration = Duration::from_secs(6 * 3600);
/// First wait after a check found the worker busy; doubles per busy check.
const BUSY_FIRST: Duration = Duration::from_secs(60);
/// Longest wait between two checks while the worker stays busy.
const BUSY_MAX: Duration = Duration::from_secs(30 * 60);
/// Wait after an upgrade that could not start for a passing reason (the
/// release notes could not be read, work arrived in the meantime).
const DEFER: Duration = Duration::from_secs(30 * 60);
/// An upgrade still marked running after this long is over: its process is
/// gone without a word.
const RUN_LIMIT: Duration = Duration::from_secs(20 * 60);
/// How long the new worker has to answer `/health` with the new version.
const HEALTH_WAIT: Duration = Duration::from_secs(180);
/// How often the service looks.
const TICK: Duration = Duration::from_secs(30);
/// Words in a release's notes that keep it from being followed by itself.
pub const HOLD_MARKERS: [&str; 2] = ["LOCKSTEP", "WORKERS-FIRST"];

/// How the last upgrade the worker started ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// `done`, `failed`, `held` or `deferred`.
    pub kind: String,
    /// The version the worker ran before.
    #[serde(default)]
    pub from: String,
    /// The version it went for.
    pub version: String,
    /// RFC 3339.
    pub at: String,
    /// One line: what failed, why it is held or deferred, or how it went.
    #[serde(default)]
    pub line: String,
}

/// What the worker keeps between checks, in `meta` (see the module doc).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// The version the next report asks the upgrade slot for; empty = none.
    #[serde(default)]
    pub ask: String,
    /// Checks in a row that found the worker busy.
    #[serde(default)]
    pub busy_tries: u32,
    /// RFC 3339: no check before then (busy back-off, deferred). Empty = now.
    #[serde(default)]
    pub next_try: String,
    /// The version an upgrade process works on now; empty = none.
    #[serde(default)]
    pub running: String,
    #[serde(default)]
    pub running_since: String,
    /// RFC 3339: after a failed upgrade, no new one before then.
    #[serde(default)]
    pub backoff_until: String,
    /// A version whose release notes hold it, and the reason.
    #[serde(default)]
    pub held_version: String,
    #[serde(default)]
    pub held_reason: String,
    /// The last upgrade that ended (or could not start).
    #[serde(default)]
    pub last: Option<Outcome>,
    /// True once `last` went out as an event (only `done` and `failed` do).
    #[serde(default)]
    pub reported: bool,
    /// What the last check decided, in words, for `atr status`.
    #[serde(default)]
    pub note: String,
    /// RFC 3339 of the hub answer that first gave this worker the slot. The
    /// worker goes only when a later answer gives it again: a remembered
    /// grant is never enough (the hub's lease lives in its memory).
    #[serde(default)]
    pub slot_seen: String,
}

pub fn load(db: &Db) -> State {
    db.meta_get(META)
        .ok()
        .flatten()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Change the stored [`State`] in one transaction: `f` sees what is stored
/// now (the upgrade process writes the same row), and the row is written
/// only when `f` changed it. Returns what `f` returned; `None` when the db
/// could not be read or written.
fn update<R>(db: &Db, f: impl FnOnce(&mut State) -> R) -> Option<R> {
    let mut out = None;
    let res = db.meta_update(META, |old| {
        let mut st: State = old
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or_default();
        let before = st.clone();
        out = Some(f(&mut st));
        (st != before)
            .then(|| serde_json::to_string(&st).ok())
            .flatten()
    });
    if let Err(e) = res {
        tracing::warn!("follow hub: state not saved: {e:#}");
        return None;
    }
    out
}

#[cfg(test)]
fn save(db: &Db, st: &State) {
    let st = st.clone();
    update(db, move |s| *s = st);
}

/// The version the next hub report asks the upgrade slot for (empty: none).
/// Read by the reporter in `hub_report`.
pub fn asking(db: &Db) -> String {
    load(db).ask
}

/// `0.1.82` from `0.1.82 (abc1234)` or `v0.1.82`.
pub fn release(v: &str) -> String {
    v.split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches(['v', 'V'])
        .to_string()
}

fn after(at: &str, now: Timestamp) -> bool {
    crate::rfc3339::parse(at).is_some_and(|t| t > now)
}

fn stamp(t: Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn plus(now: Timestamp, d: Duration) -> Timestamp {
    now.checked_add(SignedDuration::from_secs(d.as_secs() as i64))
        .unwrap_or(now)
}

/// Busy back-off: 1m, 2m, 4m, ... up to [`BUSY_MAX`].
pub fn busy_wait(tries: u32) -> Duration {
    let shift = tries.saturating_sub(1).min(16);
    BUSY_FIRST.saturating_mul(1u32 << shift).min(BUSY_MAX)
}

/// What one check sees.
pub struct Input<'a> {
    pub follow: bool,
    /// This worker reports to a hub over HTTP (`[hub_report] hub_url`).
    pub remote_hub: bool,
    /// The hub's answers may be acted on (#555, `hub_report::hub_trusted`):
    /// false for plain http to another host without `trust_plain_http`.
    pub trusted_hub: bool,
    /// This atr's version.
    pub own: &'a str,
    pub link: Option<&'a Link>,
    /// `None` = idle; else what keeps the worker busy.
    pub busy: Option<String>,
    pub now: Timestamp,
    /// `atr --version` of the installed binary; looked up only while an
    /// upgrade is marked running (the watchdog needs it).
    pub on_disk: Option<String>,
}

/// What one check decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Following is off, or not possible here; the words say why.
    Off(String),
    /// Nothing to do now; the words say why.
    Wait(String),
    /// Ask the hub for the upgrade slot for this version.
    Ask(String),
    /// The slot is ours and the worker is idle: upgrade to this version now.
    Go(String),
}

impl Step {
    pub fn text(&self) -> String {
        match self {
            Step::Off(t) | Step::Wait(t) => t.clone(),
            Step::Ask(v) => format!("hub runs {v}: waiting for the upgrade slot"),
            Step::Go(v) => format!("upgrading to {v}"),
        }
    }
}

/// The decision, pure: from what the worker sees and its stored state to a
/// [`Step`] and the state to store.
pub fn decide(i: &Input, st: &State) -> (Step, State) {
    let mut st = st.clone();
    let step = decide_inner(i, &mut st);
    st.ask = match &step {
        Step::Ask(v) | Step::Go(v) => v.clone(),
        // While an upgrade runs the worker keeps the slot.
        Step::Wait(_) if !st.running.is_empty() => st.running.clone(),
        _ => String::new(),
    };
    st.note = step.text();
    (step, st)
}

fn decide_inner(i: &Input, st: &mut State) -> Step {
    if !i.follow {
        return Step::Off("off ([upgrade] follow_hub = false)".into());
    }
    if !i.remote_hub {
        return Step::Off(
            "on, but this host reports to no hub over HTTP ([hub_report] hub_url)".into(),
        );
    }
    if !i.trusted_hub {
        // #555: a version (and an upgrade slot) read over plain http from
        // another host could have been changed on the way.
        return Step::Off(
            "on, but [hub_report] hub_url is plain http to another host: use https, or set [hub_report] trust_plain_http = true".into(),
        );
    }
    let own = release(i.own);
    if !st.running.is_empty() {
        let since = crate::rfc3339::parse(&st.running_since);
        let over = since.is_none_or(|t| plus(t, RUN_LIMIT) <= i.now);
        if !over {
            return Step::Wait(format!("upgrading to {}", st.running));
        }
        let version = std::mem::take(&mut st.running);
        st.running_since.clear();
        if version_skew(i.own, &version).is_none() {
            // This build is the target: the upgrade worked and only its own
            // record is missing. Not a failure, and no 6 hour back-off.
            st.last = Some(Outcome {
                kind: "done".into(),
                from: String::new(),
                version: version.clone(),
                at: stamp(i.now),
                line: "this worker runs it (the upgrade left no record of its own)".into(),
            });
            st.reported = false;
        } else {
            let mut line = format!(
                "the upgrade to {version} did not finish within {} min",
                RUN_LIMIT.as_secs() / 60
            );
            // The process died after the swap: the next service start would
            // run a build nobody checked. Say so; atr does not swap it back
            // from inside the running service.
            if let Some(disk) = i
                .on_disk
                .as_deref()
                .map(release)
                .filter(|d| !d.is_empty() && *d != own)
            {
                line.push_str(&format!(
                    "; the installed binary is {disk}, not the running {own}: run `atr rollback` on this host before the service restarts"
                ));
            }
            fail(st, &own, &version, &line, i.now);
        }
    }
    let Some(link) = i.link else {
        return Step::Off("on, but this host reports to no hub".into());
    };
    let hub = release(&link.hub_version);
    if hub.is_empty() {
        return Step::Wait("the hub has not said its version yet".into());
    }
    // A hold is for one release: once the hub runs another one, or this
    // worker runs it (upgraded by hand), it is over.
    if !st.held_version.is_empty()
        && (st.held_version != hub || version_skew(i.own, &st.held_version) != Some(Skew::Behind))
    {
        st.held_version.clear();
        st.held_reason.clear();
    }
    // A failed try at a version this atr now runs (or is past) is over: its
    // back-off must not hold the next release (#508).
    if st.last.as_ref().is_some_and(|o| failure_is_over(o, i.own)) {
        st.backoff_until.clear();
    }
    match version_skew(i.own, &link.hub_version) {
        None => {
            st.busy_tries = 0;
            st.next_try.clear();
            return Step::Wait(format!("on the hub's version {hub}"));
        }
        Some(Skew::Ahead) => {
            return Step::Wait(format!(
                "the hub runs {hub}, older than this atr {own}: never a downgrade"
            ));
        }
        Some(Skew::Behind) => {}
    }
    match link.upgrade_hold {
        None => {
            return Step::Wait(format!(
                "hub runs {hub}, but it hands out no upgrade slot (upgrade the hub's atr)"
            ))
        }
        Some(true) => {
            return Step::Wait(format!(
                "hub runs {hub}, upgrades are held on the hub ([hub] upgrade_hold)"
            ))
        }
        Some(false) => {}
    }
    if st.held_version == hub {
        return Step::Wait(format!(
            "hub runs {hub}, held: {} (upgrade by hand)",
            st.held_reason
        ));
    }
    if after(&st.backoff_until, i.now) {
        return Step::Wait(format!(
            "hub runs {hub}; the last upgrade failed, next try after {}",
            st.backoff_until
        ));
    }
    if after(&st.next_try, i.now) {
        return Step::Wait(format!("hub runs {hub}; next check after {}", st.next_try));
    }
    if let Some(busy) = &i.busy {
        st.busy_tries = st.busy_tries.saturating_add(1);
        let wait = busy_wait(st.busy_tries);
        st.next_try = stamp(plus(i.now, wait));
        return Step::Wait(format!(
            "hub runs {hub}; busy ({busy}), next check in {} min",
            wait.as_secs().div_ceil(60)
        ));
    }
    st.busy_tries = 0;
    st.next_try.clear();
    if release(&link.upgrade_slot) != hub {
        st.slot_seen.clear();
        return Step::Ask(hub);
    }
    // The grant must be live: the last report got through and its answer is
    // younger than the hub's lease. A grant remembered across failed
    // reports (the hub may have restarted, or the lease run out and gone
    // to another worker) is no grant.
    let answered = crate::rfc3339::parse(&link.last_ok);
    let live = link.failures == 0
        && answered.is_some_and(|t| plus(t, crate::hub_report::UPGRADE_LEASE) > i.now);
    let Some(answered) = answered.filter(|_| live) else {
        // Not live: a later answer has to give it twice again.
        st.slot_seen.clear();
        return Step::Ask(hub);
    };
    // And confirmed: a second answer after the first grant still gives it,
    // so a hub that restarted in between (empty lease) has had its say.
    match crate::rfc3339::parse(&st.slot_seen) {
        Some(first) if first < answered => {
            st.slot_seen.clear();
            st.running = hub.clone();
            st.running_since = stamp(i.now);
            Step::Go(hub)
        }
        Some(_) => Step::Ask(hub),
        None => {
            st.slot_seen = link.last_ok.clone();
            Step::Ask(hub)
        }
    }
}

fn fail(st: &mut State, from: &str, version: &str, line: &str, now: Timestamp) {
    st.backoff_until = stamp(plus(now, FAIL_BACKOFF));
    st.last = Some(Outcome {
        kind: "failed".into(),
        from: from.to_string(),
        version: version.to_string(),
        at: stamp(now),
        line: line.to_string(),
    });
    st.reported = false;
}

/// Store how an upgrade ended. `failed` starts the [`FAIL_BACKOFF`], `held`
/// keeps that version from being followed again, `deferred` waits [`DEFER`].
pub fn record(db: &Db, from: &str, version: &str, kind: &str, line: &str, now: Timestamp) {
    update(db, |st| record_in(st, from, version, kind, line, now));
}

fn record_in(st: &mut State, from: &str, version: &str, kind: &str, line: &str, now: Timestamp) {
    st.running.clear();
    st.running_since.clear();
    st.slot_seen.clear();
    match kind {
        "failed" => fail(st, from, version, line, now),
        _ => {
            if kind == "done" {
                // A success ends any back-off from an earlier failure.
                st.backoff_until.clear();
            }
            if kind == "held" {
                st.held_version = version.to_string();
                st.held_reason = line.to_string();
            }
            if kind == "deferred" {
                st.next_try = stamp(plus(now, DEFER));
            }
            st.last = Some(Outcome {
                kind: kind.to_string(),
                from: from.to_string(),
                version: version.to_string(),
                at: stamp(now),
                line: line.to_string(),
            });
            st.reported = false;
        }
    }
}

/// The event an unreported outcome sends: `upgrade_done` or `upgrade_failed`
/// and its text. `None` for `held` and `deferred` (they are in `atr status`
/// and doctor), and once it went out.
pub fn event_of(st: &State, host: &str) -> Option<(crate::notify::Event, String)> {
    let o = st.last.as_ref().filter(|_| !st.reported)?;
    match o.kind.as_str() {
        "done" => Some((
            crate::notify::Event::UpgradeDone,
            format!(
                "atr upgrade done on {host}: {} -> {} (following the hub)",
                o.from, o.version
            ),
        )),
        "failed" => Some((
            crate::notify::Event::UpgradeFailed,
            format!(
                "atr upgrade failed on {host}: target {}, still on {}: {}. Next try after {}",
                o.version,
                if o.from.is_empty() { "?" } else { &o.from },
                o.line,
                st.backoff_until
            ),
        )),
        _ => None,
    }
}

/// One check in the service. Returns the step it took.
pub fn tick(shared: &Shared, cfg: &Config, now: Timestamp) -> Step {
    let link = crate::hub_report::delivery(cfg, &shared.db);
    let remote_hub = matches!(
        crate::hub_report::target(cfg),
        Some(crate::hub_report::Target::Http { .. })
    );
    // An outcome another process recorded (the upgrade, or the old binary
    // before a rollback) goes out once, from here: marked sent in the same
    // transaction that reads it.
    let name = if cfg.hub_report.worker.is_empty() {
        "this worker"
    } else {
        cfg.hub_report.worker.as_str()
    };
    let sent = update(&shared.db, |st| {
        let e = event_of(st, name);
        if e.is_some() {
            st.reported = true;
        }
        e.map(|e| (e, st.last.clone().unwrap_or_default()))
    })
    .flatten();
    if let Some(((event, body), outcome)) = sent {
        tracing::info!(event = event.as_str(), "{body}");
        crate::notify::emit(cfg, event, &body, false, None);
        // The `[notify] command` hook, like the other operator alerts.
        crate::gh_token::run_hook(
            &cfg.notify,
            event.as_str(),
            &body,
            &[
                ("ATR_UPGRADE_VERSION", outcome.version.clone()),
                ("ATR_UPGRADE_FROM", outcome.from.clone()),
                ("ATR_WORKER", name.to_string()),
            ],
        );
    }
    let busy = if cfg.upgrade.follow_hub && remote_hub && crate::hub_report::hub_trusted(cfg) {
        match crate::idle::busy_of(&shared.db, true) {
            Ok(b) if b.is_idle() => None,
            Ok(b) => Some(b.text()),
            Err(e) => Some(format!("work in flight unknown: {e:#}")),
        }
    } else {
        None
    };
    let on_disk = (!load(&shared.db).running.is_empty())
        .then(installed_version)
        .flatten();
    let input = Input {
        follow: cfg.upgrade.follow_hub,
        remote_hub,
        trusted_hub: crate::hub_report::hub_trusted(cfg),
        own: crate::VERSION,
        link: link.as_ref(),
        busy,
        now,
        on_disk,
    };
    // Decided on what is stored at this moment, in one transaction with the
    // write: an outcome the upgrade process records is never overwritten.
    let Some(step) = update(&shared.db, |st| {
        let (step, next) = decide(&input, st);
        if next.note != st.note {
            tracing::info!("follow hub: {}", next.note);
        }
        *st = next;
        step
    }) else {
        return Step::Wait("the state db could not be read".into());
    };
    if let Step::Go(version) = &step {
        if let Err(e) = spawn_upgrade(&shared.config_path, cfg, version) {
            tracing::warn!("follow hub: could not start the upgrade: {e:#}");
            record(
                &shared.db,
                &release(crate::VERSION),
                version,
                "failed",
                &format!("could not start the upgrade: {e:#}"),
                now,
            );
        }
    }
    step
}

/// The service's loop. Looks every [`TICK`]; does nothing with
/// `[upgrade] follow_hub` off (and leaves no state behind).
pub async fn follow_loop(shared: Arc<Shared>) {
    loop {
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        let off_and_clean =
            !cfg.upgrade.follow_hub && shared.db.meta_get(META).ok().flatten().is_none();
        if !off_and_clean {
            let s = shared.clone();
            let _ = tokio::task::spawn_blocking(move || tick(&s, &cfg, Timestamp::now())).await;
        }
        tokio::time::sleep(TICK).await;
    }
}

/// Start `atr upgrade <version> --follow-hub` outside this service: the
/// upgrade restarts the service, and must not die with it. On Linux under a
/// systemd user service a child is in the service's cgroup whatever its
/// session, so it goes through `systemd-run --user`; otherwise a new session
/// (`setsid`) is enough. Output goes to `follow-hub-upgrade.log` beside the
/// state db.
fn spawn_upgrade(config_path: &Path, cfg: &Config, version: &str) -> Result<()> {
    use std::process::{Command, Stdio};
    let bin = crate::util::current_bin();
    let log_path = cfg
        .state_db
        .parent()
        .unwrap_or(Path::new("."))
        .join("follow-hub-upgrade.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;
    let args: Vec<std::ffi::OsString> = vec![
        "--config".into(),
        config_path.as_os_str().to_owned(),
        "upgrade".into(),
        version.into(),
        "--follow-hub".into(),
    ];
    let systemd =
        cfg!(target_os = "linux") && crate::service::service_file_path_for(config_path).exists();
    if systemd && !which("systemd-run") {
        // `setsid` does not leave the service's cgroup: the upgrade would die
        // with the service it restarts, after the swap.
        bail!("systemd-run not found: a systemd user service cannot start an upgrade that outlives its own restart");
    }
    let mut cmd = if systemd {
        let mut c = Command::new("systemd-run");
        // The transient unit does not get this process's fds, and a path in
        // a unit property cannot hold spaces: `sh` appends to the log,
        // whose path comes in through the environment.
        c.args(["--user", "--collect", "--quiet"])
            .arg(format!("--unit=atr-follow-hub-{}", std::process::id()))
            .arg(format!(
                "--setenv=ATR_FOLLOW_HUB_LOG={}",
                log_path.display()
            ))
            .args([
                "/bin/sh",
                "-c",
                "exec \"$0\" \"$@\" >>\"$ATR_FOLLOW_HUB_LOG\" 2>&1",
            ])
            .arg(&bin)
            .args(&args);
        c
    } else {
        let mut c = Command::new(&bin);
        c.args(&args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                c.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        c
    };
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let child = crate::util::retry_exec_busy(|| cmd.spawn()).context("spawn atr upgrade")?;
    tracing::info!(
        pid = child.id(),
        version,
        log = %log_path.display(),
        "follow hub: upgrade started"
    );
    // Reaped by a thread of its own, so an upgrade that ends before the
    // service restarts (held, not idle, a failed swap) leaves no zombie. Its
    // own session keeps it alive through the service stop either way.
    let mut child = child;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// `atr --version` of the installed binary (the path this process runs).
fn installed_version() -> Option<String> {
    let out = crate::util::output_with_timeout(
        std::process::Command::new(crate::util::current_bin()).arg("--version"),
        Duration::from_secs(10),
    )
    .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(str::to_string)
}

fn which(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

// ------------------------------------------------- the upgrade process

/// What [`run_upgrade`] needs from the outside, so a test can stand in for
/// the network, the swap, the restart and the rollback.
pub struct Upgrader<'a> {
    /// The release notes of `v<version>`.
    pub notes: &'a dyn Fn(&str) -> Result<String>,
    /// Work in flight on this worker; `None` = idle.
    pub busy: &'a dyn Fn() -> Result<Option<String>>,
    /// Download, check and swap the binary (with the backup `atr rollback`
    /// reads).
    pub swap: &'a dyn Fn(&str) -> Result<String>,
    /// Restart the services.
    pub restart: &'a dyn Fn() -> Result<String>,
    /// The version the restarted worker answers `/health` with, once it
    /// answers; an error when it does not within the wait.
    pub health: &'a dyn Fn(&str) -> Result<String>,
    /// Put the backup back (binary, configs, state dbs) and restart: for a
    /// build that failed its health check.
    pub rollback: &'a dyn Fn() -> Result<String>,
    /// Put only the saved binary back, no db, no restart: for a swap whose
    /// restart never happened (the running service is still the old one).
    pub restore_binary: &'a dyn Fn() -> Result<String>,
    /// Open the state db again. A rollback renames the saved db over the
    /// live file: a connection opened before it still writes to the old
    /// file, so the outcome after a rollback goes through a new one.
    pub reopen: &'a dyn Fn() -> Result<Db>,
}

/// The marker that holds a release, if any: a line of the notes that starts
/// with `LOCKSTEP` or `WORKERS-FIRST` (after list, quote, heading and
/// emphasis marks). A note that only mentions the word in a sentence does
/// not hold it.
pub fn hold_in(notes: &str) -> Option<&'static str> {
    notes.lines().find_map(|line| {
        let t = line.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, '-' | '*' | '+' | '>' | '#' | '_' | '`')
        });
        HOLD_MARKERS.into_iter().find(|m| {
            t.strip_prefix(m)
                .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '-'))
        })
    })
}

/// The upgrade itself, run by `atr upgrade <version> --follow-hub`. Records
/// its outcome in the state db and returns it as text. Never leaves a build
/// that failed its health check installed (a full rollback), never touches
/// the state dbs or restarts when the restart was refused (only the binary
/// goes back), and stops before the swap and before the restart when the
/// service has given the upgrade up (see [`touch`]).
pub fn run_upgrade(
    db: &Db,
    own: &str,
    version: &str,
    u: &Upgrader,
    now: &dyn Fn() -> Timestamp,
) -> String {
    let from = release(own);
    let end = |kind: &str, line: &str| {
        record(db, &from, version, kind, line, now());
        format!("follow hub: {kind}: {version}: {line}")
    };
    // After a full rollback: the db file was replaced, write to the new one.
    let end_restored = |kind: &str, line: &str| {
        match (u.reopen)() {
            Ok(fresh) => record(&fresh, &from, version, kind, line, now()),
            Err(e) => {
                tracing::warn!("follow hub: state db not reopened after the rollback: {e:#}");
                record(db, &from, version, kind, line, now());
            }
        }
        format!("follow hub: {kind}: {version}: {line}")
    };
    let ours = || touch(db, version, now());
    let given_up = |after: &str| {
        let line = format!("the worker gave this upgrade up (no step for 20 min); stopped {after}");
        tracing::warn!("follow hub: {line}");
        format!("follow hub: stopped: {version}: {line}")
    };
    if version_skew(own, version) != Some(Skew::Behind) {
        return end(
            "deferred",
            &format!("{version} is not newer than this atr {from}"),
        );
    }
    match (u.notes)(version) {
        Ok(notes) => {
            if let Some(m) = hold_in(&notes) {
                return end(
                    "held",
                    &format!("its release notes say {m}: roll it out by hand"),
                );
            }
        }
        Err(e) => return end("deferred", &format!("release notes not readable: {e:#}")),
    }
    match (u.busy)() {
        Ok(None) => {}
        Ok(Some(b)) => return end("deferred", &format!("not idle: {b}")),
        Err(e) => return end("deferred", &format!("work in flight unknown: {e:#}")),
    }
    if !ours() {
        return given_up("before the swap; nothing changed");
    }
    if let Err(e) = (u.swap)(version) {
        // Its idle gate (before the download) refusing: work arrived since
        // the check above. Nothing changed; try again soon.
        let kind = if crate::service::is_not_idle(&e) {
            "deferred"
        } else {
            "failed"
        };
        return end(kind, &format!("upgrade: {}", one_line(&format!("{e:#}"))));
    }
    if !ours() {
        let back = (u.restore_binary)().map_err(|e| format!("{e:#}"));
        return given_up(&match back {
            Ok(_) => format!("before the restart; the binary is back to {from}"),
            Err(e) => format!(
                "before the restart; putting the binary back failed ({}): run `atr rollback` on this host",
                one_line(&e)
            ),
        });
    }
    let broken = match (u.restart)() {
        Err(e) if crate::service::is_not_idle(&e) => {
            // Work arrived after the swap: nothing restarted, the service
            // still runs the old binary on its own dbs. Only the file goes
            // back; the work is not interrupted.
            let line = format!("restart: {}", one_line(&format!("{e:#}")));
            return match (u.restore_binary)() {
                Ok(_) => end(
                    "deferred",
                    &format!("{line}; the binary is back to {from}, next try in 30 min"),
                ),
                Err(b) => end(
                    "failed",
                    &format!(
                        "{line}; putting the binary back failed ({}): run `atr rollback` on this host when it is idle",
                        one_line(&format!("{b:#}"))
                    ),
                ),
            };
        }
        Err(e) => Some(format!("restart: {}", one_line(&format!("{e:#}")))),
        Ok(_) => {
            ours();
            match (u.health)(version) {
                Ok(v) if release(&v) == release(version) => None,
                Ok(v) => Some(format!(
                    "health check: the worker answers with {}, not {version}",
                    release(&v)
                )),
                Err(e) => Some(format!("health check: {}", one_line(&format!("{e:#}")))),
            }
        }
    };
    let Some(line) = broken else {
        return end("done", "the new worker answers /health");
    };
    // A build that failed its health check goes, whatever else happened.
    match (u.rollback)() {
        Ok(_) => end_restored("failed", &format!("{line}; rolled back to {from}")),
        Err(e) => end_restored(
            "failed",
            &format!(
                "{line}; rollback failed too ({}): run `atr rollback` on this host",
                one_line(&format!("{e:#}"))
            ),
        ),
    }
}

/// The fence between this upgrade process and the service's watchdog: true
/// while the stored record still says this version is being upgraded, and
/// then moves the watchdog's start to now. False once the service gave the
/// upgrade up (and the hub slot with it): the process must not go on.
fn touch(db: &Db, version: &str, now: Timestamp) -> bool {
    update(db, |st| {
        let ours = st.running == version;
        if ours {
            st.running_since = stamp(now);
        }
        ours
    })
    .unwrap_or(false)
}

fn one_line(s: &str) -> String {
    let line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    crate::util::truncate_utf8(line, 300).to_string()
}

/// `atr upgrade <version> --follow-hub` with the real network, swap, restart
/// and rollback.
pub fn upgrade_cmd(config_path: &Path, version: &str) -> Result<String> {
    let version = release(version);
    crate::upgrade::validate_release_version(&version)?;
    let cfg = crate::config::load_config(config_path)?;
    let db = Db::open(&cfg.state_db)
        .with_context(|| format!("open state db {}", cfg.state_db.display()))?;
    let repo = cfg.update.github_repo.clone();
    crate::upgrade::validate_repo_slug(&repo)?;
    let listen = cfg.listen.clone();
    let notes = |v: &str| release_notes(&repo, v);
    let busy = || {
        let b = crate::idle::check(config_path)?;
        Ok((!b.is_idle()).then(|| b.text()))
    };
    let swap = |v: &str| crate::upgrade::swap_for_follow(v, config_path);
    let restart = || crate::service::restart_for(config_path);
    let health = |v: &str| wait_health(&listen, v, HEALTH_WAIT);
    // Not `atr rollback`: its idle check would keep a build that failed
    // its health check installed when a task arrived meanwhile.
    let rollback = || crate::upgrade::rollback_failed_follow(config_path);
    let restore_binary = crate::upgrade::restore_binary_only;
    let state_db = cfg.state_db.clone();
    let reopen = || Db::open(&state_db);
    let u = Upgrader {
        notes: &notes,
        busy: &busy,
        swap: &swap,
        restart: &restart,
        health: &health,
        rollback: &rollback,
        restore_binary: &restore_binary,
        reopen: &reopen,
    };
    let text = run_upgrade(&db, crate::VERSION, &version, &u, &Timestamp::now);
    if text.contains(": failed: ") {
        bail!("{text}");
    }
    Ok(text)
}

/// The body of the GitHub release `v<version>`. GitHub only, no redirects.
fn release_notes(repo: &str, version: &str) -> Result<String> {
    let url = format!("https://api.github.com/repos/{repo}/releases/tags/v{version}");
    let resp = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(15))
        .redirects(0)
        .build()
        .get(&url)
        .set("Accept", "application/vnd.github+json")
        .set("User-Agent", "atr")
        .call()
        .with_context(|| format!("GET {url}"))?;
    let v: Value = crate::util::read_json(resp).context("release JSON")?;
    Ok(v.get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

/// Wait until the worker on `listen` answers `/health` with `version`, at
/// most `limit`. Returns the version it answered with last.
pub fn wait_health(listen: &str, version: &str, limit: Duration) -> Result<String> {
    let base = match listen.trim().strip_prefix("0.0.0.0:") {
        Some(port) => format!("127.0.0.1:{port}"),
        None => listen.trim().to_string(),
    };
    let url = format!("http://{base}/health");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .redirects(0)
        .build();
    let start = std::time::Instant::now();
    let mut last = String::new();
    loop {
        if let Ok(r) = agent.get(&url).call() {
            let v: Value = crate::util::read_json(r).unwrap_or(Value::Null);
            last = v
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if release(&last) == release(version) {
                return Ok(last);
            }
        }
        if start.elapsed() >= limit {
            if last.is_empty() {
                bail!(
                    "the worker did not answer {url} within {}s",
                    limit.as_secs()
                );
            }
            return Ok(last);
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

// ------------------------------------------------- status and doctor

/// A failed upgrade that no longer matters (#508): this atr already runs
/// that version or a later one (upgraded by hand, or a later try worked).
fn failure_is_over(o: &Outcome, own: &str) -> bool {
    o.kind == "failed"
        && !o.version.is_empty()
        && (release(own) == release(&o.version)
            || version_skew(own, &o.version) == Some(Skew::Ahead))
}

/// The stored outcome as `atr status` and doctor show it: a failure this
/// atr is already past is history, not news.
fn shown_last<'a>(st: &'a State, own: &str) -> Option<&'a Outcome> {
    st.last.as_ref().filter(|o| !failure_is_over(o, own))
}

/// The stored state note as `atr status` and doctor show it. The note the
/// last tick wrote can still name a failure that is over until the next
/// tick (the back-off wait); that one is not repeated.
fn shown_note<'a>(st: &'a State, own: &str) -> &'a str {
    let stale_fail = st.last.as_ref().is_some_and(|o| failure_is_over(o, own));
    if stale_fail && st.note.contains("the last upgrade failed") {
        "waiting for the next check"
    } else {
        st.note.as_str()
    }
}

/// `/status` `follow_hub`: `null` while following is off and nothing was
/// ever recorded.
pub fn status_json(cfg: &Config, db: &Db) -> Value {
    let st = load(db);
    if !cfg.upgrade.follow_hub && st == State::default() {
        return Value::Null;
    }
    status_json_of(cfg.upgrade.follow_hub, &st, crate::VERSION)
}

fn status_json_of(enabled: bool, st: &State, own: &str) -> Value {
    let last = shown_last(st, own);
    // A back-off from a failure that is over is not a wait either.
    let stale_fail = st.last.as_ref().is_some_and(|o| failure_is_over(o, own));
    json!({
        "enabled": enabled,
        "state": shown_note(st, own),
        "asking": st.ask,
        "running": st.running,
        "backoff_until": if stale_fail { "" } else { st.backoff_until.as_str() },
        "held_version": st.held_version,
        "held_reason": st.held_reason,
        "last": last,
    })
}

/// The `atr status` line.
pub fn status_line(v: &Value) -> Option<String> {
    let f = v.get("follow_hub").filter(|f| f.is_object())?;
    let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("");
    let mut line = format!("follow hub: {}", s("state"));
    if let Some(last) = f.get("last").filter(|l| l.is_object()) {
        let l = |k: &str| last.get(k).and_then(Value::as_str).unwrap_or("");
        line.push_str(&format!(
            "; last upgrade {} {} at {}",
            l("kind"),
            l("version"),
            l("at")
        ));
    }
    Some(line)
}

/// A stored hold that still matters: the release is the hub's version now
/// and this worker is still behind it. Older holds are history.
fn held_now(st: &State, link: Option<&Link>, own: &str) -> bool {
    !st.held_version.is_empty()
        && link.is_some_and(|l| release(&l.hub_version) == st.held_version)
        && version_skew(own, &st.held_version) == Some(Skew::Behind)
}

/// The `atr doctor` line: `(ok, detail, hint)`, `None` while off and
/// nothing was recorded. A failed upgrade inside its back-off warns.
pub fn doctor_line(
    cfg: &Config,
    db: &Db,
    now: Timestamp,
) -> Option<(bool, String, Option<String>)> {
    doctor_line_of(cfg, db, now, crate::VERSION)
}

fn doctor_line_of(
    cfg: &Config,
    db: &Db,
    now: Timestamp,
    own: &str,
) -> Option<(bool, String, Option<String>)> {
    let st = load(db);
    if !cfg.upgrade.follow_hub && st == State::default() {
        return None;
    }
    if !cfg.upgrade.follow_hub {
        return Some((true, "off ([upgrade] follow_hub = false)".into(), None));
    }
    if !matches!(
        crate::hub_report::target(cfg),
        Some(crate::hub_report::Target::Http { .. })
    ) {
        return Some((
            false,
            "on, but this host reports to no hub over HTTP: nothing to follow".into(),
            Some("set [hub_report] hub_url and worker, or turn [upgrade] follow_hub off".into()),
        ));
    }
    if let Some(o) = shown_last(&st, own).filter(|o| o.kind == "failed") {
        if after(&st.backoff_until, now) {
            return Some((
                false,
                format!("the upgrade to {} failed at {}: {}", o.version, o.at, o.line),
                Some(format!(
                    "the worker tries again after {}; to go now: fix the cause, then `atr upgrade {}` here when it is idle",
                    st.backoff_until, o.version
                )),
            ));
        }
    }
    if held_now(&st, crate::hub_report::delivery(cfg, db).as_ref(), own) {
        return Some((
            false,
            format!("{} held: {}", st.held_version, st.held_reason),
            Some(format!(
                "roll it out by hand as its notes say; `atr upgrade {}` on this host when it is its turn",
                st.held_version
            )),
        ));
    }
    let note = match shown_note(&st, own) {
        "" => "on; no check yet".to_string(),
        n => n.to_string(),
    };
    Some((true, note, None))
}
