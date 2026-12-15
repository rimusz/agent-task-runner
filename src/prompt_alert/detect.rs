//! macOS prompt detection (process list + window metadata + console user).
//!
//! No screen capture code exists here. We never read window titles
//! (`kCGWindowName`), never rely on window owner names (`kCGWindowOwnerName`),
//! and never use the Accessibility API or request Screen Recording permission.
//! Window owning PIDs (`kCGWindowOwnerPID`) are matched against the process
//! list, and if `CGWindowListCopyWindowInfo` returns `NULL` (for example
//! outside a GUI security session), detection falls back to the process list.

use super::PromptKind;
use std::collections::{HashMap, HashSet};

// ------------------------------------------------ centralized process lists

/// Processes that show macOS password / authorization dialogs (also draws
/// keychain prompts; `SecurityAgent` runs only while a dialog is on screen).
pub const AUTH_PROMPT_PROCESSES: &[&str] = &["SecurityAgent"];

/// Dedicated keychain prompt helper processes (distinct from `SecurityAgent`,
/// which is reported as `auth_prompt` because window titles are not read).
pub const KEYCHAIN_PROMPT_PROCESSES: &[&str] = &["Keychain Circle Notification"];

/// Processes that draw macOS TCC ("would like to access") permission dialogs.
/// `UserNotificationCenter` can also display other background-app dialogs; we
/// confirm with visible on-screen window metadata when available.
pub const PERMISSION_PROMPT_PROCESSES: &[&str] = &["UserNotificationCenter"];

/// Processes that draw macOS software-update or restart popups.
pub const UPDATE_PROMPT_PROCESSES: &[&str] = &[
    "SoftwareUpdateNotificationManager",
    "SoftwareUpdateLauncher",
    "InstallAssistant",
];

/// `/dev/console` owners indicating nobody is logged in at the desktop.
pub const LOGINWINDOW_USERS: &[&str] = &["root", "loginwindow"];

/// Minimum visible window size (points) to distinguish an interactive dialog
/// from invisible 0x0 or 1x1 helper windows.
const MIN_DIALOG_EXTENT: f64 = 50.0;

// ------------------------------------------------------------------ traits

/// One running process from the host's process list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub exe: String,
}

/// On-screen window metadata. Never includes window titles (`kCGWindowName`)
/// or relies on `kCGWindowOwnerName`.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub owner_pid: u32,
    pub layer: i32,
    pub width: f64,
    pub height: f64,
}

/// Source of macOS desktop state. Production reads processes (`ps` / `sysctl`),
/// on-screen window metadata (`CGWindowListCopyWindowInfo`), and `/dev/console`
/// owner (`stat`). Tests inject a fake source.
pub trait DesktopSource: Send + Sync {
    fn processes(&self) -> Vec<ProcessInfo>;
    /// On-screen windows, or `None` when the window list cannot be read
    /// (e.g. `CGWindowListCopyWindowInfo` returned `NULL`).
    fn windows(&self) -> Option<Vec<WindowInfo>>;
    /// Current console user (e.g. `"alice"`, `"root"`, `"loginwindow"`), or
    /// `None` if unreadable.
    fn console_user(&self) -> Option<String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectResult {
    pub active: Vec<PromptKind>,
    pub windows_unavailable: bool,
}

// -------------------------------------------------------------- detection

/// Evaluate the current desktop state from `source`.
pub fn detect_prompts(source: &dyn DesktopSource) -> DetectResult {
    let procs = source.processes();
    let windows = source.windows();
    let console_user = source.console_user();

    let windows_unavailable = windows.is_none();

    // Map PID -> canonical process basename (from `name` or `exe` basename).
    let mut pid_names: HashMap<u32, Vec<String>> = HashMap::new();
    for p in &procs {
        let mut names = Vec::new();
        let n = p.name.trim();
        if !n.is_empty() {
            names.push(n.to_string());
        }
        if let Some(base) = exe_basename(&p.exe) {
            if !names.iter().any(|existing| existing == base) {
                names.push(base.to_string());
            }
        }
        pid_names.insert(p.pid, names);
    }

    // PIDs that currently own at least one visible dialog-sized window.
    let visible_pids: Option<HashSet<u32>> = windows.as_ref().map(|ws| {
        ws.iter()
            .filter(|w| is_visible_dialog_window(w))
            .map(|w| w.owner_pid)
            .collect()
    });

    let mut active = Vec::new();

    // 1. auth_prompt: SecurityAgent runs only while an authorization / password
    //    (or keychain) dialog is open. Match from the process list directly so
    //    even a secure-layer dialog or unavailable window list is detected.
    if any_process_matches(&pid_names, AUTH_PROMPT_PROCESSES) {
        active.push(PromptKind::AuthPrompt);
    }

    // 2. keychain_prompt: dedicated keychain helper process, confirmed by a
    //    visible dialog window. When the window list is unavailable (NULL
    //    outside a GUI session), do not count long-lived background processes
    //    as open prompts.
    if matches_with_visible_window(&pid_names, KEYCHAIN_PROMPT_PROCESSES, visible_pids.as_ref()) {
        active.push(PromptKind::KeychainPrompt);
    }

    // 3. permission_prompt: UserNotificationCenter confirmed by a visible
    //    dialog window (reduces false positives when the process idles with no
    //    window or when the window list is unavailable outside a GUI session).
    if matches_with_visible_window(
        &pid_names,
        PERMISSION_PROMPT_PROCESSES,
        visible_pids.as_ref(),
    ) {
        active.push(PromptKind::PermissionPrompt);
    }

    // 4. update_prompt: SoftwareUpdateNotificationManager / update UI processes
    //    confirmed by a visible dialog window (not counted when the window
    //    list is unavailable outside a GUI session).
    if matches_with_visible_window(&pid_names, UPDATE_PROMPT_PROCESSES, visible_pids.as_ref()) {
        active.push(PromptKind::UpdatePrompt);
    }

    // 5. loginwindow: /dev/console owned by root or reported as loginwindow.
    if let Some(user) = console_user.as_deref().map(str::trim) {
        if !user.is_empty() && LOGINWINDOW_USERS.contains(&user) {
            active.push(PromptKind::Loginwindow);
        }
    }

    active.sort();
    active.dedup();
    DetectResult {
        active,
        windows_unavailable,
    }
}

fn exe_basename(exe: &str) -> Option<&str> {
    let t = exe.trim();
    if t.is_empty() {
        return None;
    }
    let base = t.rsplit('/').next().unwrap_or(t);
    (!base.is_empty()).then_some(base)
}

fn is_visible_dialog_window(w: &WindowInfo) -> bool {
    w.layer >= 0 && w.width >= MIN_DIALOG_EXTENT && w.height >= MIN_DIALOG_EXTENT
}

fn process_matches(names: &[String], targets: &[&str]) -> bool {
    names.iter().any(|n| targets.contains(&n.as_str()))
}

fn any_process_matches(pid_names: &HashMap<u32, Vec<String>>, targets: &[&str]) -> bool {
    pid_names
        .values()
        .any(|names| process_matches(names, targets))
}

fn matches_with_visible_window(
    pid_names: &HashMap<u32, Vec<String>>,
    targets: &[&str],
    visible_pids: Option<&HashSet<u32>>,
) -> bool {
    let Some(vis) = visible_pids else {
        // Window list unavailable (e.g. CGWindowListCopyWindowInfo returned
        // NULL outside a GUI session): do not count long-lived helper
        // processes as open prompts.
        return false;
    };
    pid_names
        .iter()
        .any(|(pid, names)| process_matches(names, targets) && vis.contains(pid))
}

/// Parse `ps -axo pid=,comm=` output into [`ProcessInfo`] rows.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_ps_output(output: &str) -> Vec<ProcessInfo> {
    let mut out = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((pid_str, comm)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.trim().parse::<u32>() else {
            continue;
        };
        let exe = comm.trim();
        if exe.is_empty() {
            continue;
        }
        let name = exe_basename(exe).unwrap_or(exe).to_string();
        out.push(ProcessInfo {
            pid,
            name,
            exe: exe.to_string(),
        });
    }
    out
}

// ------------------------------------------------------ real macOS source

/// Real macOS desktop source. On non-macOS targets, methods return empty/`None`
/// (and `WorkerController` ignores `enabled = true` on non-macOS).
pub struct MacosDesktopSource;

impl DesktopSource for MacosDesktopSource {
    fn processes(&self) -> Vec<ProcessInfo> {
        #[cfg(target_os = "macos")]
        {
            let mut cmd = std::process::Command::new("/bin/ps");
            cmd.args(["-axo", "pid=,comm="])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            match crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(5)) {
                Ok(out) if out.status.success() => {
                    parse_ps_output(&String::from_utf8_lossy(&out.stdout))
                }
                _ => Vec::new(),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }

    fn windows(&self) -> Option<Vec<WindowInfo>> {
        #[cfg(target_os = "macos")]
        {
            macos_cg::list_on_screen_windows()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn console_user(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            let mut cmd = std::process::Command::new("/usr/bin/stat");
            cmd.args(["-f", "%Su", "/dev/console"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let out = crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(5))
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!s.is_empty()).then_some(s)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }
}

/// CoreGraphics window-metadata reader (macOS only).
///
/// Reads ONLY `kCGWindowOwnerPID`, `kCGWindowLayer`, and `kCGWindowBounds`
/// (`Width`, `Height`) via `CGWindowListCopyWindowInfo`. Never reads window
/// titles (`kCGWindowName`), never relies on `kCGWindowOwnerName`, and
/// contains zero screen-capture calls.
#[cfg(target_os = "macos")]
mod macos_cg {
    use super::WindowInfo;
    use std::ffi::c_void;

    type CFTypeRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFTypeID = usize;

    const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
    const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
    const K_CG_NULL_WINDOW_ID: u32 = 0;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        static kCGWindowOwnerPID: CFStringRef;
        static kCGWindowLayer: CFStringRef;
        static kCGWindowBounds: CFStringRef;

        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
        fn CFArrayGetTypeID() -> CFTypeID;
        fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;
        fn CFDictionaryGetTypeID() -> CFTypeID;
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFNumberGetTypeID() -> CFTypeID;
        fn CFNumberGetValue(number: CFNumberRef, the_type: isize, value_ptr: *mut c_void) -> u8;
        fn CFStringCreateWithBytes(
            alloc: *const c_void,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
    }

    struct CfOwned(CFTypeRef);
    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn cf_string(s: &str) -> Option<CfOwned> {
        let ptr = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                s.as_ptr(),
                s.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        (!ptr.is_null()).then_some(CfOwned(ptr))
    }

    unsafe fn dict_i64(dict: CFDictionaryRef, key: CFStringRef) -> Option<i64> {
        let val = CFDictionaryGetValue(dict, key);
        if val.is_null() || CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: i64 = 0;
        if CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&mut out as *mut i64).cast()) != 0 {
            Some(out)
        } else {
            None
        }
    }

    unsafe fn dict_i32(dict: CFDictionaryRef, key: CFStringRef) -> Option<i32> {
        let val = CFDictionaryGetValue(dict, key);
        if val.is_null() || CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: i32 = 0;
        if CFNumberGetValue(val, K_CF_NUMBER_SINT32_TYPE, (&mut out as *mut i32).cast()) != 0 {
            Some(out)
        } else {
            None
        }
    }

    unsafe fn dict_f64(dict: CFDictionaryRef, key: CFStringRef) -> Option<f64> {
        let val = CFDictionaryGetValue(dict, key);
        if val.is_null() || CFGetTypeID(val) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: f64 = 0.0;
        if CFNumberGetValue(val, K_CF_NUMBER_FLOAT64_TYPE, (&mut out as *mut f64).cast()) != 0 {
            Some(out)
        } else {
            None
        }
    }

    pub(super) fn list_on_screen_windows() -> Option<Vec<WindowInfo>> {
        let arr_ptr = unsafe {
            CGWindowListCopyWindowInfo(
                K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
                K_CG_NULL_WINDOW_ID,
            )
        };
        if arr_ptr.is_null() {
            return None;
        }
        let _arr = CfOwned(arr_ptr);
        unsafe {
            if CFGetTypeID(arr_ptr) != CFArrayGetTypeID() {
                return None;
            }
            let width_key = cf_string("Width")?;
            let height_key = cf_string("Height")?;
            let count = CFArrayGetCount(arr_ptr);
            let mut out = Vec::with_capacity(count.max(0) as usize);
            let dict_type = CFDictionaryGetTypeID();
            for i in 0..count {
                let item = CFArrayGetValueAtIndex(arr_ptr, i);
                if item.is_null() || CFGetTypeID(item) != dict_type {
                    continue;
                }
                let Some(pid) =
                    dict_i64(item, kCGWindowOwnerPID).and_then(|p| u32::try_from(p).ok())
                else {
                    continue;
                };
                let layer = dict_i32(item, kCGWindowLayer).unwrap_or(0);
                let bounds_val = CFDictionaryGetValue(item, kCGWindowBounds);
                let (width, height) =
                    if !bounds_val.is_null() && CFGetTypeID(bounds_val) == dict_type {
                        (
                            dict_f64(bounds_val, width_key.0).unwrap_or(0.0),
                            dict_f64(bounds_val, height_key.0).unwrap_or(0.0),
                        )
                    } else {
                        (0.0, 0.0)
                    };
                out.push(WindowInfo {
                    owner_pid: pid,
                    layer,
                    width,
                    height,
                });
            }
            Some(out)
        }
    }
}
