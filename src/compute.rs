//! Compute-aware admission helpers (#185).
//!
//! * External heavy jobs: outside tools (another agent CLI running
//!   `cargo test`, a CI runner) drop a marker file into
//!   `[host] external_jobs_dir`. The first token of the file is a pid; a dead
//!   pid does not count. A marker without a readable pid counts until it is
//!   `[host] external_job_ttl` old.
//! * Heavy-run cap: `[host] max_heavy` holds a further heavy start (a coding
//!   run, or a proof lane that boots a simulator or emulator) while atr's
//!   heavy runs plus live external markers fill it. Proof lanes also keep
//!   their own `max_testing`.
//! * Build parallelism: on a busy host, agent and verify children get
//!   `CARGO_BUILD_JOBS` / `RUST_TEST_THREADS` so one cargo cannot take every core.
//! * `nice`: optional lower priority for agent and verify children so
//!   `atr serve` (HTTP, dashboard, scheduler) stays responsive.
//! * Extra `/status` compute metrics the hub reads for placement.

use crate::config::HostConfig;
use crate::host::HostSnapshot;
use crate::slots::TaskSlot;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Live external heavy jobs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalJobs {
    pub count: u32,
    /// Marker file names that counted (no paths).
    pub names: Vec<String>,
}

/// Count live markers in `[host] external_jobs_dir`. Off (0) when unset.
pub fn external_jobs(host: &HostConfig) -> ExternalJobs {
    if host.external_jobs_dir.as_os_str().is_empty() {
        return ExternalJobs::default();
    }
    count_markers(
        &host.external_jobs_dir,
        host.external_job_ttl,
        SystemTime::now(),
        crate::db::pid_alive,
    )
}

/// Count marker files in `dir`. Hidden files and directories are skipped.
/// A marker whose first token is a pid counts while `alive(pid)`; one without
/// a pid counts while its mtime is younger than `ttl`. Never deletes anything.
pub fn count_markers(
    dir: &Path,
    ttl: Duration,
    now: SystemTime,
    alive: impl Fn(i64) -> bool,
) -> ExternalJobs {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return ExternalJobs::default();
    };
    let mut out = ExternalJobs::default();
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = e.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let pid = read_head(&e.path()).and_then(|head| {
            head.split_whitespace()
                .next()
                .and_then(|t| t.parse::<i64>().ok())
        });
        let live = match pid {
            Some(pid) => alive(pid),
            None => meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok().or(Some(Duration::ZERO)))
                .is_some_and(|age| age < ttl),
        };
        if live {
            out.count += 1;
            out.names.push(name);
        }
    }
    out
}

fn read_head(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 128];
    let n = f.read(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).to_string())
}

/// `None` = may start. Only a heavy start (`heavy`: a coding run or a lane
/// that boots a simulator or emulator) uses the heavy cap. `atr_heavy` is
/// atr's live heavy runs, coding plus device lanes.
pub fn heavy_wait_reason(
    host: &HostConfig,
    heavy: bool,
    atr_heavy: u32,
    external: u32,
) -> Option<String> {
    if host.max_heavy == 0 || !heavy {
        return None;
    }
    let used = atr_heavy.saturating_add(external);
    (used >= host.max_heavy).then(|| {
        format!(
            "heavy runs full ({used}/{}: {atr_heavy} atr, {external} external)",
            host.max_heavy
        )
    })
}

/// Build/test parallelism for a child on this host right now. `None` = leave
/// the child's defaults alone (host gating off, cap off, or host not busy).
/// `heavy` counts heavy runs including the one being started.
pub fn build_jobs_for(host: &HostConfig, snap: &HostSnapshot, heavy: u32) -> Option<u32> {
    if !host.enabled || host.build_jobs_load <= 0.0 {
        return None;
    }
    let cores = snap.cores.max(1);
    if snap.load / (cores as f64) < host.build_jobs_load {
        return None;
    }
    if host.build_jobs > 0 {
        return Some(host.build_jobs);
    }
    Some((cores / (2 * heavy.max(1))).max(2))
}

/// `CARGO_BUILD_JOBS` / `RUST_TEST_THREADS` pairs for a child. A variable the
/// operator already set (in atr's own env or `already`) is left alone.
pub fn build_env(
    host: &HostConfig,
    snap: &HostSnapshot,
    heavy: u32,
    already: &[(String, String)],
) -> Vec<(String, String)> {
    let Some(jobs) = build_jobs_for(host, snap, heavy) else {
        return Vec::new();
    };
    ["CARGO_BUILD_JOBS", "RUST_TEST_THREADS"]
        .into_iter()
        .filter(|k| std::env::var_os(k).is_none() && !already.iter().any(|(a, _)| a == k))
        .map(|k| (k.to_string(), jobs.to_string()))
        .collect()
}

/// Lower the priority of a child about to `exec` by `increment` nice levels.
/// Async-signal-safe syscalls only; called from `pre_exec`. `0` does nothing.
pub fn nice_in_child(increment: i32) {
    if increment > 0 {
        // SAFETY: getpriority and setpriority are plain syscalls; failure leaves the default.
        unsafe {
            let cur = libc::getpriority(libc::PRIO_PROCESS, 0);
            let target = cur.saturating_add(increment).min(19);
            libc::setpriority(libc::PRIO_PROCESS, 0, target);
        }
    }
}

/// Register [`nice_in_child`] on a child command.
pub fn apply_nice(cmd: &mut tokio::process::Command, increment: i32) {
    if increment <= 0 {
        return;
    }
    // SAFETY: the closure only makes one async-signal-safe syscall.
    unsafe {
        cmd.pre_exec(move || {
            nice_in_child(increment);
            Ok(())
        });
    }
}

/// Extra compute facts for `/status` (cheap; no subprocess on the hot path).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Extras {
    pub load5: f64,
    pub total_memory_mb: Option<u64>,
    pub free_disk_mb: Option<u64>,
    /// `ac` / `battery`; `None` on desktops or when unknown.
    pub power: Option<&'static str>,
}

pub fn sample_extras(disk_path: &Path) -> Extras {
    Extras {
        load5: sysinfo::System::load_average()
            .map(|l| l.five)
            .unwrap_or(0.0),
        total_memory_mb: total_memory_mb(),
        free_disk_mb: free_disk_mb(disk_path),
        power: power_source(),
    }
}

pub(crate) fn total_memory_mb() -> Option<u64> {
    static TOTAL: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *TOTAL.get_or_init(|| {
        let mut sys = sysinfo::System::new().ok()?;
        sys.refresh_memory();
        Some(sys.total_memory() / (1024 * 1024)).filter(|mb| *mb > 0)
    })
}

/// Free space for unprivileged users on the filesystem holding `path`.
pub fn free_disk_mb(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let mut p = path;
    while !p.exists() {
        p = p.parent()?;
    }
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed POD struct filled by statvfs for a NUL-terminated path.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    let bytes = (st.f_bavail as u64).saturating_mul(st.f_frsize as u64);
    Some(bytes / (1024 * 1024))
}

/// AC or battery. Linux reads `/sys/class/power_supply`; macOS asks `pmset`
/// at most once a minute (cached) so `/status` never waits on it twice.
fn power_source() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        use std::sync::Mutex;
        use std::time::Instant;
        static CACHE: Mutex<Option<(Instant, Option<&'static str>)>> = Mutex::new(None);
        let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = *g {
            if at.elapsed() < Duration::from_secs(60) {
                return v;
            }
        }
        let v = crate::util::output_within(
            std::process::Command::new("pmset")
                .args(["-g", "batt"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
            crate::util::LOCAL_CMD_TIMEOUT,
        )
        .ok()
        .and_then(|o| parse_pmset(&String::from_utf8_lossy(&o.stdout)));
        *g = Some((Instant::now(), v));
        v
    }
    #[cfg(not(target_os = "macos"))]
    {
        let rd = std::fs::read_dir("/sys/class/power_supply").ok()?;
        let mut saw_battery = false;
        for e in rd.flatten() {
            let p = e.path();
            let kind = std::fs::read_to_string(p.join("type")).unwrap_or_default();
            match kind.trim() {
                "Mains" => {
                    if std::fs::read_to_string(p.join("online")).is_ok_and(|s| s.trim() == "1") {
                        return Some("ac");
                    }
                }
                "Battery" => saw_battery = true,
                _ => {}
            }
        }
        saw_battery.then_some("battery")
    }
}

/// `pmset -g batt` first line: `Now drawing from 'AC Power'` / `'Battery Power'`.
/// A desktop without a battery reports AC with no battery line: `None`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn parse_pmset(text: &str) -> Option<&'static str> {
    let has_battery = text.contains("InternalBattery");
    if !has_battery {
        return None;
    }
    if text.contains("'Battery Power'") {
        Some("battery")
    } else if text.contains("'AC Power'") {
        Some("ac")
    } else {
        None
    }
}

/// Inputs for the `/status` `host` object.
pub struct HostStatusIn<'a> {
    pub cfg: &'a crate::config::Config,
    pub db: &'a crate::db::Db,
    pub inflight_keys: Vec<&'a str>,
    pub tripped_at: Option<std::time::Instant>,
    pub disk_path: &'a Path,
}

/// The full `/status` / dashboard `host` object: the gate (`waiting`),
/// task-type `slots`, `heavy` runs (atr + external), live `compute` metrics,
/// and the `limits` the hub projects placement against.
pub fn host_status(input: HostStatusIn<'_>) -> (serde_json::Value, crate::slots::SlotHolders, u32) {
    let cfg = input.cfg;
    let snap = crate::host::sample();
    let now = std::time::Instant::now();
    let holders = crate::slots::view_holders(cfg, input.db, input.inflight_keys);
    let counts = holders.counts();
    let external = external_jobs(&cfg.host);
    let extras = sample_extras(input.disk_path);
    let mut host = crate::host::status_value(&cfg.host, &snap, input.tripped_at, now);
    let adaptive = crate::host::adaptive_total(&cfg.host, &snap);
    let caps = crate::slots::effective_host(&cfg.host, adaptive.as_ref());
    host["slots"] = counts.to_json(&caps);
    if let Some(a) = &adaptive {
        host["slots"]["total"]["fixed_max"] = serde_json::json!(cfg.host.max_total);
        host["adaptive"] = serde_json::json!({
            "open": a.open,
            "limit": a.limit,
            "max_total": cfg.host.max_total,
            "max_total_adaptive": cfg.host.max_total_adaptive,
            "why": a.why,
        });
    }
    host["heavy"] = serde_json::json!({
        "atr": holders.heavy(),
        "device": holders.device.len(),
        "testing": counts.testing,
        "external": external.count,
        "external_names": external.names,
        "max": cfg.host.max_heavy,
    });
    let total = extras.total_memory_mb;
    host["compute"] = serde_json::json!({
        "cores": snap.cores,
        "load1": snap.load,
        "load5": extras.load5,
        "load_per_core": snap.load / snap.cores.max(1) as f64,
        "available_memory_mb": (snap.available_memory_mb != crate::host::MEMORY_UNKNOWN)
            .then_some(snap.available_memory_mb),
        "total_memory_mb": total,
        "memory_available_pct": snap.memory_available_pct,
        // Older hubs read this name; it is the same available figure.
        "memory_free_pct": snap.memory_available_pct,
        "free_disk_mb": extras.free_disk_mb,
        "power": extras.power,
        "build_jobs": build_jobs_for(&cfg.host, &snap, holders.heavy().max(1)),
    });
    host["limits"] = serde_json::json!({
        "enabled": cfg.host.enabled,
        "max_load": cfg.host.max_load,
        "min_memory_mb": cfg.host.min_memory_mb,
        "min_memory_free_pct": cfg.host.min_memory_free_pct,
        "max_heavy": cfg.host.max_heavy,
        "max_testing": cfg.host.max_testing,
        "max_coding": cfg.host.max_coding,
        "max_total": caps.max_total,
        "adaptive": crate::host::adaptive_on(&cfg.host),
    });
    let mut extra_line = Vec::new();
    if let Some(suffix) = counts.status_suffix(&caps, adaptive.as_ref()) {
        extra_line.push(suffix);
    }
    if cfg.host.max_heavy > 0 || external.count > 0 {
        let heavy = holders.heavy() + external.count;
        let max = if cfg.host.max_heavy > 0 {
            format!("/{}", cfg.host.max_heavy)
        } else {
            String::new()
        };
        extra_line.push(format!("heavy {heavy}{max} ({} external)", external.count));
    }
    if !extra_line.is_empty() {
        if let Some(line) = host.get("line").and_then(|v| v.as_str()) {
            host["line"] = serde_json::json!(format!("{line} · {}", extra_line.join(" · ")));
        }
    }
    (host, holders, external.count)
}

/// The `[host]` caps a `/status` `host` object says apply now: the config
/// with `max_total` set to `slots.total.max`, which [`host_status`] fills
/// with the `[host] adaptive` limit (#508). The config as it is otherwise.
pub fn caps_from_status(host: &HostConfig, status_host: &serde_json::Value) -> HostConfig {
    let mut caps = host.clone();
    if crate::host::adaptive_on(host) {
        if let Some(max) = status_host
            .pointer("/slots/total/max")
            .and_then(serde_json::Value::as_u64)
        {
            caps.max_total = max as u32;
        }
    }
    caps
}

/// Why a queued task would wait right now: the host gate or the heavy cap as
/// `waiting: …`, a full slot as `waiting for a testing slot: 1 of 1 in use by
/// <task>`. `host_wait` is the gate reason already computed for this view;
/// `caps` the slot caps that apply now ([`caps_from_status`]: the adaptive
/// total, as dispatch uses); `last_start` the last host start, for the
/// adaptive settle gap.
pub fn queued_wait_reason(
    cfg: &crate::config::Config,
    task: &crate::db::Task,
    host_wait: Option<&str>,
    holders: &crate::slots::SlotHolders,
    external: u32,
    caps: &HostConfig,
    last_start: Option<std::time::Instant>,
) -> Option<String> {
    let slot = crate::slots::classify(cfg, task);
    if slot == TaskSlot::Exempt {
        return None;
    }
    if let Some(r) = host_wait {
        return Some(format!("waiting: {r}"));
    }
    if let Some(w) = crate::slots::slot_wait(caps, slot, holders) {
        return Some(w.reason());
    }
    if matches!(slot, TaskSlot::Testing | TaskSlot::Coding) {
        if let Some(w) = crate::host::adaptive_settle_wait(
            &cfg.host,
            holders.counts().total(),
            last_start,
            std::time::Instant::now(),
        ) {
            return Some(format!("waiting: {}", w.reason));
        }
    }
    let heavy = slot == TaskSlot::Coding || crate::slots::boots_device(cfg, task);
    heavy_wait_reason(&cfg.host, heavy, holders.heavy(), external).map(|r| format!("waiting: {r}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> HostConfig {
        HostConfig::default()
    }

    fn snap(load: f64, cores: u32) -> HostSnapshot {
        HostSnapshot {
            load,
            cores,
            available_memory_mb: 32_000,
            memory_pressure: crate::host::MemoryPressure::Unknown,
            memory_available_pct: None,
            swap_used_mb: None,
            total_memory_mb: None,
        }
    }

    #[test]
    fn markers_count_live_pids_and_fresh_pidless_files_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("grok-1"), "100\n").unwrap();
        std::fs::write(dir.path().join("grok-2"), "200 cargo test\n").unwrap();
        std::fs::write(dir.path().join("ci.lock"), "busy\n").unwrap();
        std::fs::write(dir.path().join(".hidden"), "100\n").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let alive = |pid: i64| pid == 100;
        let now = SystemTime::now();
        let got = count_markers(dir.path(), Duration::from_secs(3600), now, alive);
        assert_eq!(got.count, 2, "{got:?}");
        assert_eq!(got.names, vec!["ci.lock".to_string(), "grok-1".to_string()]);
        // A pid-less marker past its ttl stops counting.
        let later = now + Duration::from_secs(7200);
        let got = count_markers(dir.path(), Duration::from_secs(3600), later, alive);
        assert_eq!(got.names, vec!["grok-1".to_string()]);
        // Missing dir: nothing.
        let none = count_markers(&dir.path().join("nope"), Duration::from_secs(1), now, alive);
        assert_eq!(none.count, 0);
    }

    #[test]
    fn external_jobs_off_when_dir_unset_and_reads_real_pids() {
        assert_eq!(external_jobs(&host()).count, 0);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("me"), format!("{}\n", std::process::id())).unwrap();
        // Far beyond any live pid on a test host.
        std::fs::write(dir.path().join("dead"), "2147483000\n").unwrap();
        let mut h = host();
        h.external_jobs_dir = dir.path().to_path_buf();
        let got = external_jobs(&h);
        assert_eq!(got.names, vec!["me".to_string()]);
    }

    #[test]
    fn heavy_cap_counts_external_markers_and_spares_research_and_proof() {
        let mut h = host();
        assert_eq!(heavy_wait_reason(&h, true, 9, 9), None);
        h.max_heavy = 3;
        assert_eq!(heavy_wait_reason(&h, true, 1, 1), None);
        let r = heavy_wait_reason(&h, true, 1, 2).unwrap();
        assert!(r.contains("heavy runs full (3/3"), "{r}");
        assert!(r.contains("2 external"), "{r}");
        // Research and a testing task that boots no device are not heavy.
        assert_eq!(heavy_wait_reason(&h, false, 5, 5), None);
    }

    /// #508 review: a queued task's why uses the caps that apply now, so
    /// with the adaptive total open it does not name the fixed `max_total`.
    #[test]
    fn queued_why_uses_the_adaptive_total() {
        let mut cfg = crate::config::parse_config_toml(
            "repo_path = \"/tmp\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
        )
        .unwrap();
        cfg.host.max_total = 3;
        cfg.host.adaptive = true;
        cfg.host.max_total_adaptive = 6;
        let task = crate::db::Task {
            key: "code-9".into(),
            output_kind: "pr".into(),
            workspace_kind: "git".into(),
            ..crate::db::Task::default()
        };
        let holders = crate::slots::SlotHolders {
            coding: vec!["c1".into(), "c2".into(), "c3".into()],
            ..Default::default()
        };
        // The fixed caps: the total is full.
        let why = queued_wait_reason(&cfg, &task, None, &holders, 0, &cfg.host, None).unwrap();
        assert!(why.contains("3 of 3 in use"), "{why}");
        // The status says the adaptive total 6 applies: no slot reason.
        let status_host = serde_json::json!({"slots": {"total": {"max": 6}}});
        let caps = caps_from_status(&cfg.host, &status_host);
        assert_eq!(caps.max_total, 6);
        assert_eq!(
            queued_wait_reason(&cfg, &task, None, &holders, 0, &caps, None),
            None
        );
        // Right after a start, above max_total: the settle gap is the why.
        let why = queued_wait_reason(
            &cfg,
            &task,
            None,
            &holders,
            0,
            &caps,
            Some(std::time::Instant::now()),
        )
        .unwrap();
        assert!(
            why.starts_with("waiting: adaptive start above max_total 3"),
            "{why}"
        );
        // Adaptive off: the status max is not trusted over the config.
        cfg.host.adaptive = false;
        assert_eq!(caps_from_status(&cfg.host, &status_host).max_total, 3);
    }

    #[test]
    fn build_jobs_cap_only_when_busy() {
        let h = host();
        assert_eq!(build_jobs_for(&h, &snap(2.0, 14), 1), None);
        // 0.8 per core >= 0.7 default: auto = 14 / (2 * 2) = 3.
        assert_eq!(build_jobs_for(&h, &snap(11.2, 14), 2), Some(3));
        // Many heavy runs never go below 2.
        assert_eq!(build_jobs_for(&h, &snap(31.0, 14), 6), Some(2));
        let mut fixed = h.clone();
        fixed.build_jobs = 4;
        assert_eq!(build_jobs_for(&fixed, &snap(31.0, 14), 6), Some(4));
        let mut off = h.clone();
        off.build_jobs_load = 0.0;
        assert_eq!(build_jobs_for(&off, &snap(31.0, 14), 6), None);
        off.build_jobs_load = 0.7;
        off.enabled = false;
        assert_eq!(build_jobs_for(&off, &snap(31.0, 14), 6), None);
    }

    #[test]
    fn build_env_skips_variables_already_set() {
        let h = host();
        let busy = snap(31.0, 14);
        let pre = vec![("CARGO_BUILD_JOBS".to_string(), "1".to_string())];
        let env = build_env(&h, &busy, 1, &pre);
        assert!(env.iter().all(|(k, _)| k != "CARGO_BUILD_JOBS"), "{env:?}");
        if std::env::var_os("RUST_TEST_THREADS").is_none() {
            assert!(env
                .iter()
                .any(|(k, v)| k == "RUST_TEST_THREADS" && v == "7"));
        }
        assert!(build_env(&h, &snap(0.1, 14), 1, &[]).is_empty());
    }

    #[test]
    fn pmset_power_source() {
        let ac = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t100%; charged;";
        let batt = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t80%;";
        assert_eq!(parse_pmset(ac), Some("ac"));
        assert_eq!(parse_pmset(batt), Some("battery"));
        assert_eq!(parse_pmset("Now drawing from 'AC Power'\n"), None);
    }

    #[test]
    fn free_disk_reads_a_real_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_disk_mb(&dir.path().join("missing/deeper")).is_some());
    }

    #[test]
    fn nice_child_runs_at_lower_priority() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c").arg("ps -o nice= -p $$");
            apply_nice(&mut cmd, 7);
            let out = cmd.output().await.unwrap();
            let got: i32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
            let base = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
            assert_eq!(got, (base + 7).min(19));
        });
    }
}
