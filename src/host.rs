//! Host CPU/memory gating before a new task starts.
//!
//! Decisions take a [`HostSnapshot`] so tests inject load and memory.
//! Production sampling uses `sysinfo` for load (macOS and Linux) and for
//! memory on Linux. On macOS memory comes from `host_statistics64` directly:
//! sysinfo 0.33 subtracts compressed pages from free+inactive+purgeable and
//! clamps to 0 when the compressor is large, which held every queued task.

use crate::config::{HostConfig, MemoryPressureCap};
use std::time::{Duration, Instant};

/// Kernel memory-pressure tier. `Unknown` fails open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryPressure {
    Normal,
    Warn,
    Critical,
    #[default]
    Unknown,
}

impl MemoryPressure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warn => "warn",
            Self::Critical => "critical",
            Self::Unknown => "unknown",
        }
    }

    // Used by the macOS sampler. Linux clippy builds the lib without that call.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn from_kern_level(level: i32) -> Self {
        // XNU: 1 = normal, 2 = warn, 4 = critical.
        match level {
            1 => Self::Normal,
            2 => Self::Warn,
            4 => Self::Critical,
            _ => Self::Unknown,
        }
    }
}

/// Which memory floor `decide_for` applies. Coding (and the default path) uses
/// `min_memory_mb`. Testing uses `min_testing_memory_mb` when that is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmitClass {
    Coding,
    Testing,
}

/// One sample of host pressure.
#[derive(Debug, Clone, PartialEq)]
pub struct HostSnapshot {
    /// 1-minute load average.
    pub load: f64,
    pub cores: u32,
    /// Available RAM in MiB.
    pub available_memory_mb: u64,
    pub memory_pressure: MemoryPressure,
    /// System free percent (`0..=100`). `None` when the host did not report it.
    pub memory_free_pct: Option<u8>,
    /// Swap used, MiB. `None` when swap could not be read.
    pub swap_used_mb: Option<u64>,
    /// Installed RAM in MiB. `None` when it could not be read.
    pub total_memory_mb: Option<u64>,
}

impl HostSnapshot {
    fn unknown_rest(load: f64, cores: u32, available_memory_mb: u64) -> Self {
        Self {
            load,
            cores,
            available_memory_mb,
            memory_pressure: MemoryPressure::Unknown,
            memory_free_pct: None,
            swap_used_mb: None,
            total_memory_mb: None,
        }
    }
}

/// Why a start should wait, for a log / status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateWait {
    pub reason: String,
}

/// `None` = may start. `Some` = keep the task queued.
/// Uses the coding memory floor. See [`decide_for`] for a testing start.
pub fn decide(cfg: &HostConfig, snap: &HostSnapshot) -> Option<GateWait> {
    decide_for(cfg, snap, AdmitClass::Coding)
}

/// Same as [`decide`], with the testing memory floor when `class` is testing.
pub fn decide_for(cfg: &HostConfig, snap: &HostSnapshot, class: AdmitClass) -> Option<GateWait> {
    if !cfg.enabled {
        return None;
    }
    let cores = snap.cores.max(1) as f64;
    if cfg.max_load > 0.0 {
        let per_core = snap.load / cores;
        if per_core > cfg.max_load {
            return Some(GateWait {
                reason: format!(
                    "CPU load {:.2} on {} cores > {:.2} per core",
                    snap.load, snap.cores, cfg.max_load
                ),
            });
        }
    }
    let floor = memory_floor_mb(cfg, class);
    if floor > 0 && snap.available_memory_mb < floor && snap.available_memory_mb != MEMORY_UNKNOWN {
        let testing = matches!(class, AdmitClass::Testing) && cfg.min_testing_memory_mb > 0;
        return Some(GateWait {
            reason: if testing {
                format!(
                    "available memory {} MiB < {} MiB (testing)",
                    snap.available_memory_mb, floor
                )
            } else {
                format!(
                    "available memory {} MiB < {} MiB",
                    snap.available_memory_mb, floor
                )
            },
        });
    }
    if pressure_blocks(cfg.max_memory_pressure, snap.memory_pressure) {
        return Some(GateWait {
            reason: format!("host memory pressure {}", snap.memory_pressure.as_str()),
        });
    }
    if cfg.min_memory_free_pct > 0 {
        if let Some(pct) = snap.memory_free_pct {
            if pct < cfg.min_memory_free_pct {
                return Some(GateWait {
                    reason: format!("memory free {pct}% < {}%", cfg.min_memory_free_pct),
                });
            }
        }
    }
    if cfg.max_swap_used_mb > 0 {
        if let Some(used) = snap.swap_used_mb {
            if used > cfg.max_swap_used_mb {
                return Some(GateWait {
                    reason: format!("swap used {used} MiB > {} MiB", cfg.max_swap_used_mb),
                });
            }
        }
    }
    None
}

fn memory_floor_mb(cfg: &HostConfig, class: AdmitClass) -> u64 {
    match class {
        AdmitClass::Testing if cfg.min_testing_memory_mb > 0 => cfg.min_testing_memory_mb,
        _ => cfg.min_memory_mb,
    }
}

fn pressure_blocks(cap: MemoryPressureCap, level: MemoryPressure) -> bool {
    match (cap, level) {
        (MemoryPressureCap::Off, _)
        | (_, MemoryPressure::Unknown)
        | (_, MemoryPressure::Normal) => false,
        (MemoryPressureCap::Normal, MemoryPressure::Warn | MemoryPressure::Critical) => true,
        (MemoryPressureCap::Warn, MemoryPressure::Critical) => true,
        (MemoryPressureCap::Warn, MemoryPressure::Warn) => false,
    }
}

/// Metric gate plus hysteresis. `tripped_at` is the last time [`decide`] blocked.
/// A zero `gate_cooldown` (the default) adds no wait. Unknown samples never trip
/// the new pressure, free-percent, or swap checks.
pub fn gate(
    cfg: &HostConfig,
    snap: &HostSnapshot,
    tripped_at: Option<Instant>,
    now: Instant,
) -> Option<GateWait> {
    if let Some(wait) = decide(cfg, snap) {
        return Some(wait);
    }
    cooldown_wait(cfg, tripped_at, now)
}

fn cooldown_wait(cfg: &HostConfig, tripped_at: Option<Instant>, now: Instant) -> Option<GateWait> {
    if !cfg.enabled || cfg.gate_cooldown.is_zero() {
        return None;
    }
    let t = tripped_at?;
    let elapsed = now.saturating_duration_since(t);
    if elapsed >= cfg.gate_cooldown {
        return None;
    }
    let left = cfg.gate_cooldown.saturating_sub(elapsed);
    Some(GateWait {
        reason: format!("host gate cooldown ({}s remaining)", left.as_secs().max(1)),
    })
}

/// While gating is on, start at most one task per settle window.
pub fn settle_ready(cfg: &HostConfig, last_start: Option<Instant>, now: Instant) -> bool {
    if !cfg.enabled {
        return true;
    }
    match last_start {
        None => true,
        Some(t) => now.duration_since(t) >= cfg.settle,
    }
}

/// Live sample. Fail-open (no limits hit) if the host cannot be read, so a
/// probe failure does not stall the scheduler.
pub fn sample() -> HostSnapshot {
    sample_with(read_sysinfo)
}

/// `available_memory_mb` value meaning "unknown"; never trips the memory gate.
pub const MEMORY_UNKNOWN: u64 = u64::MAX;

fn read_sysinfo() -> Option<HostSnapshot> {
    let load = sysinfo::System::load_average();
    // sysinfo's cpu list is empty without a cpu refresh, so this was always
    // available_parallelism() or 1.
    let cores = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
        .max(1);
    #[cfg(target_os = "macos")]
    let (available_memory_mb, memory_pressure, memory_free_pct, swap_used_mb) = {
        let available_memory_mb = macos::read_vm_pages().and_then(|p| macos_available_mb(&p));
        let memory_pressure = MemoryPressure::from_kern_level(
            macos::sysctl_i32("kern.memorystatus_vm_pressure_level").unwrap_or(0),
        );
        let memory_free_pct = macos::sysctl_i32("kern.memorystatus_level").and_then(pct_from_i32);
        let swap_used_mb = macos::read_swap_used_mb();
        (
            available_memory_mb,
            memory_pressure,
            memory_free_pct,
            swap_used_mb,
        )
    };
    #[cfg(not(target_os = "macos"))]
    let (available_memory_mb, memory_pressure, memory_free_pct, swap_used_mb) = {
        // Pressure is a macOS kernel tier. Linux reports free % and swap from
        // meminfo and leaves pressure unknown so that check fails open.
        match std::fs::read_to_string("/proc/meminfo") {
            Ok(text) => {
                let parsed = parse_meminfo(&text);
                (
                    parsed.available_mb,
                    MemoryPressure::Unknown,
                    parsed.free_pct,
                    parsed.swap_used_mb,
                )
            }
            Err(_) => {
                let mut sys = sysinfo::System::new();
                sys.refresh_memory();
                (
                    Some(sys.available_memory() / (1024 * 1024)).filter(|&mb| mb > 0),
                    MemoryPressure::Unknown,
                    None,
                    None,
                )
            }
        }
    };
    let available_memory_mb = available_memory_mb.unwrap_or_else(|| {
        tracing::debug!("host: available memory unreadable or 0; memory gate fails open");
        MEMORY_UNKNOWN
    });
    Some(HostSnapshot {
        load: load.one,
        cores,
        available_memory_mb,
        memory_pressure,
        memory_free_pct,
        swap_used_mb,
        total_memory_mb: crate::compute::total_memory_mb(),
    })
}

fn pct_from_i32(v: i32) -> Option<u8> {
    u8::try_from(v).ok().filter(|p| *p <= 100)
}

/// Linux `/proc/meminfo` fields the gate understands. Missing keys stay unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MeminfoSample {
    pub available_mb: Option<u64>,
    pub free_pct: Option<u8>,
    pub swap_used_mb: Option<u64>,
}

pub fn parse_meminfo(text: &str) -> MeminfoSample {
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    let mut swap_total_kb: Option<u64> = None;
    let mut swap_free_kb: Option<u64> = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next().unwrap_or("");
        let val: Option<u64> = parts.next().and_then(|s| s.parse().ok());
        match key {
            "MemTotal:" => total_kb = val,
            "MemAvailable:" => avail_kb = val,
            "SwapTotal:" => swap_total_kb = val,
            "SwapFree:" => swap_free_kb = val,
            _ => {}
        }
    }
    let available_mb = avail_kb.map(|kb| kb / 1024).filter(|&mb| mb > 0);
    let free_pct = match (avail_kb, total_kb) {
        (Some(a), Some(t)) if t > 0 => pct_from_i32(((a.saturating_mul(100)) / t) as i32),
        _ => None,
    };
    let swap_used_mb = match (swap_total_kb, swap_free_kb) {
        (Some(total), Some(free)) => Some(total.saturating_sub(free) / 1024),
        _ => None,
    };
    MeminfoSample {
        available_mb,
        free_pct,
        swap_used_mb,
    }
}

/// Page counts from macOS `host_statistics64(HOST_VM_INFO64)` plus the page size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VmPages {
    pub free: u64,
    pub speculative: u64,
    pub inactive: u64,
    pub purgeable: u64,
    /// Pages held by the compressor. Not subtracted: they are not part of
    /// free/inactive/purgeable, so subtracting them double-counts.
    pub compressor: u64,
    pub page_size: u64,
}

/// macOS available memory in MiB: `(free - speculative) + inactive + purgeable`
/// pages times the page size (the same pages `vm_stat` shows as free,
/// inactive and purgeable). `None` when the sample adds up to 0, which a live
/// host never reports, so callers treat it as unknown and fail open.
pub fn macos_available_mb(p: &VmPages) -> Option<u64> {
    let pages = p
        .free
        .saturating_sub(p.speculative)
        .saturating_add(p.inactive)
        .saturating_add(p.purgeable);
    let mb = pages.saturating_mul(p.page_size) / (1024 * 1024);
    (mb > 0).then_some(mb)
}

#[cfg(target_os = "macos")]
mod macos {
    use super::VmPages;
    use std::sync::OnceLock;

    /// `mach_host_self` adds a send-right reference on every call; take it once.
    fn host_port() -> libc::mach_port_t {
        static PORT: OnceLock<libc::mach_port_t> = OnceLock::new();
        // SAFETY: no arguments; returns the host name port of this task.
        #[allow(deprecated)]
        *PORT.get_or_init(|| unsafe { libc::mach_host_self() })
    }

    pub(super) fn read_vm_pages() -> Option<VmPages> {
        let host = host_port();
        if host == 0 {
            return None;
        }
        // SAFETY: zeroed POD struct passed with its own size in integer_t units,
        // as host_statistics64(HOST_VM_INFO64) expects.
        let mut stat: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let rc = unsafe {
            libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                &mut stat as *mut libc::vm_statistics64 as libc::host_info64_t,
                &mut count,
            )
        };
        if rc != libc::KERN_SUCCESS {
            tracing::debug!("host: host_statistics64 failed: kern_return {rc}");
            return None;
        }
        // SAFETY: vm_page_size is a read-only global set by libSystem at startup.
        let page_size = unsafe { libc::vm_page_size } as u64;
        Some(VmPages {
            free: stat.free_count as u64,
            speculative: stat.speculative_count as u64,
            inactive: stat.inactive_count as u64,
            purgeable: stat.purgeable_count as u64,
            compressor: stat.compressor_page_count as u64,
            page_size,
        })
    }

    pub(super) fn sysctl_i32(name: &str) -> Option<i32> {
        let c = std::ffi::CString::new(name).ok()?;
        let mut val: i32 = 0;
        let mut len = std::mem::size_of::<i32>();
        // SAFETY: name is a NUL-terminated C string; val is a writable i32 of `len` bytes.
        let rc = unsafe {
            libc::sysctlbyname(
                c.as_ptr(),
                &mut val as *mut i32 as *mut libc::c_void,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (rc == 0 && len == std::mem::size_of::<i32>()).then_some(val)
    }

    /// `vm.swapusage` → used bytes, as MiB. `None` if the sysctl fails.
    pub(super) fn read_swap_used_mb() -> Option<u64> {
        #[repr(C)]
        struct XswUsage {
            total: u64,
            avail: u64,
            used: u64,
            pagesize: u32,
            encrypted: i32,
        }
        let c = std::ffi::CString::new("vm.swapusage").ok()?;
        let mut usage = XswUsage {
            total: 0,
            avail: 0,
            used: 0,
            pagesize: 0,
            encrypted: 0,
        };
        let mut len = std::mem::size_of::<XswUsage>();
        // SAFETY: buffer matches the xsw_usage layout (3×u64, u32, boolean_t).
        let rc = unsafe {
            libc::sysctlbyname(
                c.as_ptr(),
                &mut usage as *mut XswUsage as *mut libc::c_void,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len < 24 {
            tracing::debug!("host: vm.swapusage unreadable; swap gate fails open");
            return None;
        }
        Some(usage.used / (1024 * 1024))
    }
}

pub fn sample_with(take: impl FnOnce() -> Option<HostSnapshot>) -> HostSnapshot {
    take().unwrap_or_else(|| HostSnapshot::unknown_rest(0.0, 1, MEMORY_UNKNOWN))
}

/// Available memory as people read it (#484): `13.1 of 48 GB free` when the
/// installed RAM is known, else `13.1 GB free` (an older worker that does not
/// report it). "Free" is available memory: free plus easily reclaimable.
pub fn memory_free_text(available_mb: u64, total_mb: Option<u64>) -> String {
    let avail = available_mb as f64 / 1024.0;
    match total_mb.filter(|t| *t > 0) {
        Some(total) => format!("{avail:.1} of {:.0} GB free", total as f64 / 1024.0),
        None => format!("{avail:.1} GB free"),
    }
}

pub fn format_line(cfg: &HostConfig, snap: &HostSnapshot) -> String {
    format_line_at(cfg, snap, None, Instant::now())
}

pub fn format_line_at(
    cfg: &HostConfig,
    snap: &HostSnapshot,
    tripped_at: Option<Instant>,
    now: Instant,
) -> String {
    let wait = gate(cfg, snap, tripped_at, now);
    let mem = if snap.available_memory_mb == MEMORY_UNKNOWN {
        "memory unknown".to_string()
    } else {
        memory_free_text(snap.available_memory_mb, snap.total_memory_mb)
    };
    let mut s = format!("host: load {:.2} on {} cores, {mem}", snap.load, snap.cores);
    s.push_str(&format!(", pressure {}", snap.memory_pressure.as_str()));
    if let Some(pct) = snap.memory_free_pct {
        s.push_str(&format!(", {pct}% memory free"));
    }
    if let Some(swap) = snap.swap_used_mb {
        s.push_str(&format!(", swap {swap} MiB"));
    }
    if !cfg.enabled {
        s.push_str(" (gating off)");
    } else if let Some(w) = wait {
        s.push_str(&format!(" — waiting: {}", w.reason));
    }
    s
}

/// `/status` `host` object. `waiting` includes cooldown when `tripped_at` is set.
pub fn status_value(
    cfg: &HostConfig,
    snap: &HostSnapshot,
    tripped_at: Option<Instant>,
    now: Instant,
) -> serde_json::Value {
    let waiting = gate(cfg, snap, tripped_at, now).map(|w| w.reason);
    serde_json::json!({
        "enabled": cfg.enabled,
        "load": snap.load,
        "cores": snap.cores,
        "available_memory_mb": snap.available_memory_mb,
        "total_memory_mb": snap.total_memory_mb,
        "memory_pressure": snap.memory_pressure.as_str(),
        "memory_free_pct": snap.memory_free_pct,
        "swap_used_mb": snap.swap_used_mb,
        "waiting": waiting,
        "line": format_line_at(cfg, snap, tripped_at, now),
    })
}

pub fn settle_remaining(cfg: &HostConfig, last_start: Option<Instant>, now: Instant) -> Duration {
    if !cfg.enabled {
        return Duration::ZERO;
    }
    let Some(t) = last_start else {
        return Duration::ZERO;
    };
    cfg.settle.saturating_sub(now.duration_since(t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn cfg() -> HostConfig {
        HostConfig {
            enabled: true,
            max_load: 0.85,
            min_memory_mb: 512,
            min_testing_memory_mb: 0,
            max_memory_pressure: crate::config::MemoryPressureCap::Off,
            min_memory_free_pct: 0,
            max_swap_used_mb: 0,
            settle: Duration::from_secs(30),
            gate_cooldown: Duration::ZERO,
            runner_lock_path: Default::default(),
            max_total: 0,
            max_testing: 0,
            max_coding: 0,
            max_research: 0,
            ..HostConfig::default()
        }
    }

    fn snap(load: f64, cores: u32, available_memory_mb: u64) -> HostSnapshot {
        HostSnapshot::unknown_rest(load, cores, available_memory_mb)
    }

    #[test]
    fn under_limits_starts() {
        assert_eq!(decide(&cfg(), &snap(1.0, 8, 2048)), None);
    }

    #[test]
    fn over_cpu_waits() {
        let w = decide(&cfg(), &snap(10.0, 8, 4096)).expect("cpu");
        assert!(w.reason.contains("CPU load"), "{}", w.reason);
    }

    #[test]
    fn low_memory_waits() {
        let w = decide(&cfg(), &snap(0.1, 8, 128)).expect("mem");
        assert!(w.reason.contains("available memory"), "{}", w.reason);
    }

    #[test]
    fn disabled_or_zero_thresholds_never_block() {
        let snap = snap(99.0, 1, 1);
        let mut c = cfg();
        c.enabled = false;
        assert_eq!(decide(&c, &snap), None);
        c.enabled = true;
        c.max_load = 0.0;
        c.min_memory_mb = 0;
        assert_eq!(decide(&c, &snap), None);
    }

    #[test]
    fn settle_gap_is_one_at_a_time() {
        let c = cfg();
        let t0 = Instant::now();
        assert!(settle_ready(&c, None, t0));
        assert!(!settle_ready(&c, Some(t0), t0 + Duration::from_secs(5)));
        assert!(settle_ready(&c, Some(t0), t0 + Duration::from_secs(30)));
        let mut off = c;
        off.enabled = false;
        assert!(settle_ready(&off, Some(t0), t0));
    }

    #[test]
    fn inject_fake_sample() {
        let snap = sample_with(|| Some(snap(3.2, 4, 900)));
        assert_eq!(snap.cores, 4);
        assert_eq!(snap.available_memory_mb, 900);
    }

    const PAGE: u64 = 16384;

    fn pages(
        free: u64,
        speculative: u64,
        inactive: u64,
        purgeable: u64,
        compressor: u64,
    ) -> VmPages {
        VmPages {
            free,
            speculative,
            inactive,
            purgeable,
            compressor,
            page_size: PAGE,
        }
    }

    #[test]
    fn macos_available_is_free_minus_speculative_plus_inactive_purgeable() {
        // 1000 - 200 + 3000 + 296 = 4096 pages * 16 KiB = 64 MiB
        let p = pages(1000, 200, 3000, 296, 0);
        assert_eq!(macos_available_mb(&p), Some(64));
    }

    #[test]
    fn macos_large_compressor_does_not_clamp_to_zero() {
        // The sysinfo 0.33 bug: compressor pages > free+inactive+purgeable
        // made (free+inactive+purgeable) - compressor saturate to 0 MiB.
        let p = pages(20_000, 1_000, 40_000, 1_000, 500_000);
        let old_sysinfo = (p.free + p.inactive + p.purgeable).saturating_sub(p.compressor);
        assert_eq!(old_sysinfo, 0);
        let mb = macos_available_mb(&p).expect("non-zero");
        assert_eq!(mb, (60_000 * PAGE) / (1024 * 1024));
        assert!(decide(&cfg(), &snap(0.1, 8, mb)).is_none());
    }

    #[test]
    fn macos_zero_or_bad_sample_is_unknown() {
        assert_eq!(macos_available_mb(&VmPages::default()), None);
        assert_eq!(macos_available_mb(&pages(0, 0, 0, 0, 9_999)), None);
        // speculative larger than free does not underflow
        assert_eq!(macos_available_mb(&pages(10, 50, 0, 0, 0)), None);
        let mut p = pages(1000, 0, 1000, 0, 0);
        p.page_size = 0;
        assert_eq!(macos_available_mb(&p), None);
    }

    #[test]
    fn unknown_memory_fails_open() {
        let snap = sample_with(|| None);
        assert_eq!(snap.available_memory_mb, MEMORY_UNKNOWN);
        assert_eq!(decide(&cfg(), &snap), None);
        let line = format_line(&cfg(), &snap);
        assert!(line.contains("memory unknown"), "{line}");
        assert!(!line.contains("waiting"), "{line}");
    }

    #[test]
    fn live_sample_reads_nonzero_memory() {
        // A live host always has some free/inactive memory; 0 was the bug.
        let snap = sample();
        assert!(snap.available_memory_mb > 0);
    }

    fn pressured(level: MemoryPressure, pct: Option<u8>, swap: Option<u64>) -> HostSnapshot {
        HostSnapshot {
            memory_pressure: level,
            memory_free_pct: pct,
            swap_used_mb: swap,
            ..snap(0.2, 8, 20_000)
        }
    }

    #[test]
    fn pressure_normal_holds_on_warn_and_critical_not_unknown() {
        let mut c = cfg();
        c.max_memory_pressure = crate::config::MemoryPressureCap::Normal;
        assert!(decide(&c, &pressured(MemoryPressure::Normal, Some(80), Some(0))).is_none());
        let warn = decide(&c, &pressured(MemoryPressure::Warn, Some(40), Some(0))).unwrap();
        assert!(
            warn.reason.contains("memory pressure warn"),
            "{}",
            warn.reason
        );
        let crit = decide(&c, &pressured(MemoryPressure::Critical, Some(5), Some(0))).unwrap();
        assert!(crit.reason.contains("critical"), "{}", crit.reason);
        assert!(decide(&c, &pressured(MemoryPressure::Unknown, None, None)).is_none());
    }

    #[test]
    fn pressure_warn_holds_only_critical() {
        let mut c = cfg();
        c.max_memory_pressure = crate::config::MemoryPressureCap::Warn;
        assert!(decide(&c, &pressured(MemoryPressure::Warn, Some(30), Some(100))).is_none());
        assert!(decide(&c, &pressured(MemoryPressure::Critical, Some(5), Some(100))).is_some());
    }

    #[test]
    fn pressure_off_is_the_default_and_does_not_hold() {
        let c = cfg();
        assert_eq!(c.max_memory_pressure, crate::config::MemoryPressureCap::Off);
        assert!(decide(
            &c,
            &pressured(MemoryPressure::Critical, Some(1), Some(99_999))
        )
        .is_none());
    }

    #[test]
    fn free_pct_holds_only_when_known_and_below_floor() {
        let mut c = cfg();
        c.min_memory_free_pct = 20;
        let low = decide(&c, &pressured(MemoryPressure::Normal, Some(19), Some(0))).unwrap();
        assert!(low.reason.contains("19%"), "{}", low.reason);
        assert!(decide(&c, &pressured(MemoryPressure::Normal, Some(20), Some(0))).is_none());
        assert!(decide(&c, &pressured(MemoryPressure::Normal, None, Some(0))).is_none());
        c.min_memory_free_pct = 0;
        assert!(decide(&c, &pressured(MemoryPressure::Normal, Some(1), Some(0))).is_none());
    }

    #[test]
    fn testing_floor_is_stricter_than_coding_floor() {
        let mut c = cfg();
        c.min_memory_mb = 6144;
        c.min_testing_memory_mb = 14336;
        let mid = pressured(MemoryPressure::Normal, Some(50), Some(0));
        let mut mid = mid;
        mid.available_memory_mb = 9200;
        assert!(decide_for(&c, &mid, AdmitClass::Coding).is_none());
        let w = decide_for(&c, &mid, AdmitClass::Testing).unwrap();
        assert!(w.reason.contains("14336"), "{}", w.reason);
        assert!(w.reason.contains("testing"), "{}", w.reason);
        c.min_testing_memory_mb = 0;
        assert!(decide_for(&c, &mid, AdmitClass::Testing).is_none());
    }

    #[test]
    fn swap_holds_when_over_cap_and_fails_open_when_unknown() {
        let mut c = cfg();
        c.max_swap_used_mb = 4096;
        let over = decide(&c, &pressured(MemoryPressure::Normal, Some(40), Some(5000))).unwrap();
        assert!(over.reason.contains("swap used"), "{}", over.reason);
        assert!(decide(&c, &pressured(MemoryPressure::Normal, Some(40), Some(4096))).is_none());
        assert!(decide(&c, &pressured(MemoryPressure::Normal, Some(40), None)).is_none());
        c.max_swap_used_mb = 0;
        assert!(decide(
            &c,
            &pressured(MemoryPressure::Normal, Some(40), Some(99_000))
        )
        .is_none());
    }

    #[test]
    fn gate_cooldown_waits_after_a_block_then_admits() {
        let mut c = cfg();
        c.gate_cooldown = Duration::from_secs(15);
        c.max_memory_pressure = crate::config::MemoryPressureCap::Normal;
        let bad = pressured(MemoryPressure::Warn, Some(80), Some(0));
        let good = pressured(MemoryPressure::Normal, Some(80), Some(0));
        let t0 = Instant::now();
        assert!(decide(&c, &bad).is_some());
        assert!(gate(&c, &good, Some(t0), t0 + Duration::from_secs(5))
            .unwrap()
            .reason
            .contains("cooldown"));
        assert!(gate(&c, &good, Some(t0), t0 + Duration::from_secs(15)).is_none());
        assert!(gate(&c, &bad, Some(t0), t0 + Duration::from_secs(15))
            .unwrap()
            .reason
            .contains("pressure"));
        c.gate_cooldown = Duration::ZERO;
        assert!(gate(&c, &good, Some(t0), t0).is_none());
    }

    #[test]
    fn kern_pressure_levels_map_and_unknown_fails_open() {
        assert_eq!(MemoryPressure::from_kern_level(1), MemoryPressure::Normal);
        assert_eq!(MemoryPressure::from_kern_level(2), MemoryPressure::Warn);
        assert_eq!(MemoryPressure::from_kern_level(4), MemoryPressure::Critical);
        assert_eq!(MemoryPressure::from_kern_level(0), MemoryPressure::Unknown);
        assert_eq!(MemoryPressure::from_kern_level(3), MemoryPressure::Unknown);
    }

    #[test]
    fn linux_meminfo_parses_available_pct_and_swap() {
        let text = "\
MemTotal:       8388608 kB
MemFree:         1048576 kB
MemAvailable:   4194304 kB
SwapTotal:      2097152 kB
SwapFree:       1048576 kB
";
        let s = parse_meminfo(text);
        assert_eq!(s.available_mb, Some(4096));
        assert_eq!(s.free_pct, Some(50));
        assert_eq!(s.swap_used_mb, Some(1024));
        let missing = parse_meminfo("MemFree: 100 kB\n");
        assert_eq!(missing.available_mb, None);
        assert_eq!(missing.free_pct, None);
        assert_eq!(missing.swap_used_mb, None);
    }

    #[test]
    fn status_value_names_pressure_and_free_pct() {
        let snap = pressured(MemoryPressure::Warn, Some(86), Some(2526));
        let v = status_value(&cfg(), &snap, None, Instant::now());
        assert_eq!(v["memory_pressure"], "warn");
        assert_eq!(v["memory_free_pct"], 86);
        assert_eq!(v["swap_used_mb"], 2526);
        assert!(v["waiting"].is_null());
        let mut c = cfg();
        c.max_memory_pressure = crate::config::MemoryPressureCap::Normal;
        let held = status_value(&c, &snap, None, Instant::now());
        let waiting = held["waiting"].as_str().unwrap();
        assert!(waiting.contains("memory pressure warn"), "{waiting}");
        assert!(held["line"].as_str().unwrap().contains(waiting));
    }

    /// #484: the line and `/status` carry the installed RAM next to the
    /// available amount; without it the line keeps the short form.
    #[test]
    fn line_shows_free_of_total_and_the_short_form_without_a_total() {
        assert_eq!(memory_free_text(13_414, Some(49_152)), "13.1 of 48 GB free");
        assert_eq!(memory_free_text(13_414, None), "13.1 GB free");
        assert_eq!(memory_free_text(13_414, Some(0)), "13.1 GB free");
        let known = HostSnapshot {
            total_memory_mb: Some(49_152),
            ..snap(0.2, 8, 13_414)
        };
        let line = format_line(&cfg(), &known);
        assert!(line.contains(", 13.1 of 48 GB free,"), "{line}");
        let v = status_value(&cfg(), &known, None, Instant::now());
        assert_eq!(v["total_memory_mb"], 49_152);
        assert_eq!(v["available_memory_mb"], 13_414);
        let old = snap(0.2, 8, 13_414);
        let line = format_line(&cfg(), &old);
        assert!(line.contains(", 13.1 GB free,"), "{line}");
        assert!(!line.contains(" of "), "{line}");
        assert!(status_value(&cfg(), &old, None, Instant::now())["total_memory_mb"].is_null());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn live_macos_reads_pressure_free_pct_and_swap() {
        let snap = sample();
        assert_ne!(snap.memory_pressure, MemoryPressure::Unknown);
        assert!(snap.memory_free_pct.is_some(), "{snap:?}");
        assert!(snap.swap_used_mb.is_some(), "{snap:?}");
    }

    #[test]
    fn live_sample_has_cores_on_this_os() {
        // sysinfo load/memory paths differ on macOS vs Linux; fail-open
        // still returns at least one core so the gate never divides by zero.
        let snap = sample();
        assert!(snap.cores >= 1);
    }
}
