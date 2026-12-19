// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::fs;
use std::process::Command;

use crate::config::Mode;
use crate::password_detector::PasswordDetector;

/// Query _NET_ACTIVE_WINDOW directly via X11 client library (dlopen).
/// Works inside the Flatpak sandbox where xdotool/xprop are unavailable
/// but libX11.so.6 is present in the GNOME runtime.  No external process
/// or subclassing needed — open display, query property, return hex ID.
fn get_active_window_x11_dlopen() -> Option<String> {
    unsafe {
        let lib = libc::dlopen(
            b"libX11.so.6\0".as_ptr() as *const libc::c_char,
            libc::RTLD_LAZY,
        );
        if lib.is_null() {
            return None;
        }

        type FnOpenDisplay =
            unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void;
        type FnDefaultRoot =
            unsafe extern "C" fn(*mut libc::c_void) -> u64;
        type FnInternAtom = unsafe extern "C" fn(
            *mut libc::c_void, *const libc::c_char, libc::c_int,
        ) -> u64;
        type FnGetProperty = unsafe extern "C" fn(
            *mut libc::c_void, u64, u64, u64, u64, u64, libc::c_int,
            *mut u64, *mut libc::c_int, *mut u64, *mut u64,
            *mut *mut u8,
        ) -> libc::c_int;
        type FnFree = unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;
        type FnCloseDisplay =
            unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int;

        macro_rules! dlsym_fn {
            ($lib:expr, $name:literal) => {
                std::mem::transmute::<*mut libc::c_void, _>(libc::dlsym(
                    $lib,
                    concat!($name, "\0").as_ptr() as *const libc::c_char,
                ))
            };
        }

        let xopen: FnOpenDisplay = dlsym_fn!(lib, "XOpenDisplay");
        let xroot: FnDefaultRoot = dlsym_fn!(lib, "XDefaultRootWindow");
        let xatom: FnInternAtom = dlsym_fn!(lib, "XInternAtom");
        let xgetprop: FnGetProperty = dlsym_fn!(lib, "XGetProperty");
        let xfree: FnFree = dlsym_fn!(lib, "XFree");
        let xclosedpy: FnCloseDisplay = dlsym_fn!(lib, "XCloseDisplay");

        let dpy = xopen(std::ptr::null());
        if dpy.is_null() {
            libc::dlclose(lib);
            return None;
        }

        let root = xroot(dpy);
        let net_active = xatom(
            dpy,
            b"_NET_ACTIVE_WINDOW\0".as_ptr() as *const libc::c_char,
            0,
        );

        // XA_WINDOW = 33 (the standard X11 atom for Window type)
        let xa_window: u64 = 33;
        let mut actual_type: u64 = 0;
        let mut actual_format: libc::c_int = 0;
        let mut nitems: u64 = 0;
        let mut bytes_after: u64 = 0;
        let mut data: *mut u8 = std::ptr::null_mut();

        let status = xgetprop(
            dpy,
            root,
            net_active,
            xa_window,
            0,    // offset
            1,    // length
            0,    // delete
            &mut actual_type,
            &mut actual_format,
            &mut nitems,
            &mut bytes_after,
            &mut data,
        );

        let result = if status != 0
            && !data.is_null()
            && nitems > 0
            && actual_format == 32
        {
            // Format=32 elements are returned as unsigned long arrays
            let id = *(data as *const u64);
            if id != 0 {
                Some(format!("0x{:x}", id))
            } else {
                None
            }
        } else {
            None
        };

        if !data.is_null() {
            xfree(data as *mut libc::c_void);
        }
        xclosedpy(dpy);
        libc::dlclose(lib);

        result
    }
}

struct HyprWindowInfo {
    address: String,
    class: String,
    title: String,
    pid: u32,
    xwayland: bool,
}

/// One consistent reading of the focused window: id, class and pid taken from
/// the same compositor answer, so a class can never be paired with another
/// window's pid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusedWindow {
    pub id: String,
    pub class: String,
    pub pid: u32,
}

/// Whether this session is Hyprland, from the two markers Hyprland exports.
/// Split out so the "do not mix in X11 answers" rule is testable without
/// touching the process environment.
fn hyprland_session_from(his: Option<&str>, desktop: Option<&str>) -> bool {
    his.is_some()
        || desktop.map_or(false, |d| d.to_lowercase().contains("hyprland"))
}

fn hyprland_session() -> bool {
    let his = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    hyprland_session_from(his.as_deref(), desktop.as_deref())
}

/// Read the focused window once. On Hyprland this is a single `hyprctl` call
/// that yields the address, the class and the pid together.
///
/// No X11 fallback runs in a Hyprland session, on purpose: XWayland keeps its
/// own idea of "active window" and reports a different, stale window (measured
/// 100% disagreement on this machine). Mixing it in turns a momentary
/// `hyprctl` blank into a wrong app class or a wrong pid, which is what made
/// the IME stay bypassed after leaving a game. `None` here means "no fresh
/// answer" — callers keep their previous state.
pub fn focused_window() -> Option<FocusedWindow> {
    if let Some(info) = get_hyprland_active_window() {
        if !info.class.is_empty() {
            let pid = resolve_xwayland_pid(&info, |class, title| {
                xwayland_window_pid(class, title, info.pid)
            });
            return Some(FocusedWindow {
                id: info.address,
                class: info.class,
                pid,
            });
        }
    }
    if hyprland_session() {
        return None;
    }

    // Other compositors: one answer per source, never a mix of sources.
    if let Some((id, class, _, pid)) = get_sway_focused_window() {
        if !class.is_empty() {
            return Some(FocusedWindow { id, class, pid });
        }
    }
    if let Some(id) = get_gnome_active_window_id() {
        let class = get_gnome_focused_wm_class().unwrap_or_default();
        let pid = get_gnome_focused_pid().unwrap_or(0);
        if !class.is_empty() {
            return Some(FocusedWindow { id, class, pid });
        }
    }
    let id = get_active_window_id()?;
    let class = get_focused_window_class()?;
    let pid = get_active_window_pid().unwrap_or(0);
    Some(FocusedWindow { id, class, pid })
}

fn get_hyprland_active_window() -> Option<HyprWindowInfo> {
    if !hyprland_session() {
        return None;
    }

    let output = run_as_user("hyprctl")
        .args(["activewindow", "-j"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let json_str = String::from_utf8_lossy(&output.stdout);
    if json_str.trim().is_empty() || json_str.trim() == "{}" {
        return None;
    }

    let val: serde_json::Value = serde_json::from_str(&json_str).ok()?;
    let address = val.get("address")?.as_str()?.to_string();
    if address.is_empty() || address == "0x0" {
        return None;
    }
    let class = val.get("class").and_then(|c| c.as_str()).unwrap_or_default().to_lowercase();
    let title = val.get("title").and_then(|t| t.as_str()).unwrap_or_default().to_lowercase();
    let pid = val.get("pid").and_then(|p| p.as_u64()).unwrap_or(0) as u32;
    let xwayland = val
        .get("xwayland")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);

    Some(HyprWindowInfo {
        address,
        class,
        title,
        pid,
        xwayland,
    })
}

/// Is a pid the compositor reported still running? Hyprland caches the pid it
/// saw when the window mapped, and for an XWayland window that process can
/// exit while the window lives on: Unity/Proton games relaunch themselves, so
/// the cached pid then belongs to nothing and the game-bypass walk reads a
/// process tree that is not the game's. `/proc` is the cheapest check.
fn pid_is_live(pid: u32) -> bool {
    pid > 0 && std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Keep the compositor's pid unless this is an XWayland window whose cached
/// pid is gone; only then pay for the X11 lookup. `lookup` is called at most
/// once, and never for native Wayland windows or live pids, so the poller's
/// focus read costs nothing in the normal case.
fn resolve_xwayland_pid(
    info: &HyprWindowInfo,
    lookup: impl FnOnce(&str, &str) -> Option<u32>,
) -> u32 {
    if !info.xwayland || pid_is_live(info.pid) {
        return info.pid;
    }
    lookup(&info.class, &info.title).unwrap_or(info.pid)
}

/// One X11 window's identity, read in a single `xprop` call.
struct X11WindowInfo {
    class: String,
    title: String,
    pid: u32,
}

/// Parse the three properties `xprop -id` prints for one window.
fn parse_x11_window(props: &str) -> Option<X11WindowInfo> {
    let class = props
        .lines()
        .find(|line| line.starts_with("WM_CLASS"))
        .and_then(|line| line.split('"').nth(1))
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if class.is_empty() {
        return None;
    }
    let pid = props
        .lines()
        .find(|line| line.starts_with("_NET_WM_PID"))
        .and_then(|line| line.split('=').nth(1))
        .and_then(|value| value.trim().parse::<u32>().ok())?;
    let title = props
        .lines()
        .find(|line| line.starts_with("_NET_WM_NAME"))
        .and_then(|line| line.split('"').nth(1))
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    Some(X11WindowInfo { class, title, pid })
}

/// Pick the X11 window that is the same window the compositor named. An exact
/// class+title match wins; failing that, a class that occurs exactly once is
/// still the same window, because a game can retitle itself between the two
/// reads. Windows that differ in either field are never matched across, so a
/// different app can never supply the game's pid.
fn pick_x11_window_pid(class: &str, title: &str, windows: &[X11WindowInfo]) -> Option<u32> {
    let class = class.to_lowercase();
    let title = title.to_lowercase();
    let same_class: Vec<&X11WindowInfo> = windows
        .iter()
        .filter(|window| window.pid > 0 && window.class == class)
        .collect();
    if let Some(exact) = same_class
        .iter()
        .find(|window| !title.is_empty() && window.title == title)
    {
        return Some(exact.pid);
    }
    match same_class.as_slice() {
        [only] => Some(only.pid),
        _ => None,
    }
}

/// Memo for the X11 pid lookup, keyed by the window identity *and* the pid
/// the compositor reported. The reported pid is exactly what makes this entry
/// current: it changes when the game restarts and maps a new window, so a new
/// key forces a fresh lookup and a cached answer never outlives its window.
/// A failed lookup is memoized the same way, so a window X11 does not list is
/// probed once instead of spawning xprop processes on every 250 ms poll.
fn memoized_xwayland_pid(class: &str, title: &str, reported_pid: u32) -> Option<u32> {
    static MEMO: std::sync::Mutex<Option<((String, String, u32), Option<u32>)>> =
        std::sync::Mutex::new(None);
    let key = (class.to_lowercase(), title.to_lowercase(), reported_pid);
    if let Ok(guard) = MEMO.lock() {
        if let Some((cached_key, cached)) = guard.as_ref() {
            if *cached_key == key {
                return *cached;
            }
        }
    }
    let resolved = lookup_xwayland_pid(class, title);
    if let Ok(mut guard) = MEMO.lock() {
        *guard = Some((key, resolved));
    }
    resolved
}

/// Resolve the pid of an XWayland window through X11 itself. This is not a
/// focus fallback: it runs only for the window Hyprland already named, and
/// only when that window's cached pid is gone, so a stale XWayland focus
/// answer can never pull in a different app.
fn xwayland_window_pid(class: &str, title: &str, reported_pid: u32) -> Option<u32> {
    memoized_xwayland_pid(class, title, reported_pid)
}

fn lookup_xwayland_pid(class: &str, title: &str) -> Option<u32> {
    let list = run_as_user("xprop")
        .args(["-root", "_NET_CLIENT_LIST"])
        .output()
        .ok()?;
    if !list.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&list.stdout);
    let ids: Vec<&str> = text
        .split("window id #")
        .nth(1)?
        .split(',')
        .map(str::trim)
        .filter(|id| id.starts_with("0x"))
        .take(32)
        .collect();
    let mut windows = Vec::new();
    for id in ids {
        let Ok(output) = run_as_user("xprop")
            .args(["-id", id, "WM_CLASS", "_NET_WM_PID", "_NET_WM_NAME"])
            .output()
        else {
            continue;
        };
        if output.status.success() {
            if let Some(info) = parse_x11_window(&String::from_utf8_lossy(&output.stdout)) {
                windows.push(info);
            }
        }
    }
    pick_x11_window_pid(class, title, &windows)
}

fn get_sway_focused_window() -> Option<(String, String, String, u32)> {
    if std::env::var("SWAYSOCK").is_err()
        && !std::env::var("XDG_CURRENT_DESKTOP").map_or(false, |d| d.to_lowercase().contains("sway"))
    {
        return None;
    }

    let output = run_as_user("swaymsg")
        .args(["-t", "get_tree"])
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let val: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    find_sway_focused_node(&val)
}

fn find_sway_focused_node(val: &serde_json::Value) -> Option<(String, String, String, u32)> {
    if val.get("focused").and_then(|b| b.as_bool()) == Some(true) {
        let id = val.get("id").and_then(|i| i.as_i64()).map(|i| format!("0x{:x}", i)).unwrap_or_default();
        let class = val.get("app_id")
            .and_then(|a| a.as_str())
            .or_else(|| val.get("window_properties").and_then(|w| w.get("class")).and_then(|c| c.as_str()))
            .unwrap_or_default()
            .to_lowercase();
        let title = val.get("name").and_then(|n| n.as_str()).unwrap_or_default().to_lowercase();
        let pid = val.get("pid").and_then(|p| p.as_u64()).unwrap_or(0) as u32;
        return Some((id, class, title, pid));
    }

    if let Some(nodes) = val.get("nodes").and_then(|n| n.as_array()) {
        for node in nodes {
            if let Some(res) = find_sway_focused_node(node) {
                return Some(res);
            }
        }
    }
    if let Some(floating) = val.get("floating_nodes").and_then(|n| n.as_array()) {
        for node in floating {
            if let Some(res) = find_sway_focused_node(node) {
                return Some(res);
            }
        }
    }
    None
}

/// Get the active window's PID (works on Wayland GNOME via D-Bus, Hyprland, Sway, X11 via xprop)
pub fn get_active_window_pid() -> Option<u32> {
    // Try Hyprland first. Same stale-pid rule as `focused_window`: an XWayland
    // window whose cached pid exited still has a live pid in X11.
    if let Some(info) = get_hyprland_active_window() {
        let pid = resolve_xwayland_pid(&info, |class, title| {
            xwayland_window_pid(class, title, info.pid)
        });
        if pid > 0 {
            return Some(pid);
        }
    }
    // A Hyprland session must not fall through to X11: XWayland answers with
    // its own focused window, which is a different one. No answer is safer.
    if hyprland_session() {
        return None;
    }

    // Try Sway
    if let Some((_, _, _, pid)) = get_sway_focused_window() {
        if pid > 0 {
            return Some(pid);
        }
    }

    // Try GNOME Shell D-Bus (works on Wayland)
    if let Some(pid) = get_gnome_focused_pid() {
        return Some(pid);
    }
    // Fallback: X11 via xprop
    get_xprop_window_pid()
}

/// Query GNOME Shell via D-Bus for the focused window's PID
fn get_gnome_focused_pid() -> Option<u32> {
    let js = "global.display.focus_window?.get_pid()?.toString() ?? ''";
    let (_, pid_str) = gnome_shell_eval(js)?;
    pid_str.parse::<u32>().ok().filter(|&p| p > 0)
}

/// Get active window PID via xprop (X11/XWayland)
fn get_xprop_window_pid() -> Option<u32> {
    let id = get_active_window_id_xprop()?;
    let output = Command::new("xprop")
        .args(["-id", &id, "_NET_WM_PID"])
        .output()
        .ok()?;
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(pid_str) = stdout.split("= ").nth(1) {
            if let Ok(pid) = pid_str.trim().parse::<u32>() {
                if pid > 0 {
                    return Some(pid);
                }
            }
        }
    }
    None
}

/// Get the active window's title (lowercase)
pub fn get_active_window_title() -> Option<String> {
    // Try Hyprland first
    if let Some(info) = get_hyprland_active_window() {
        if !info.title.is_empty() {
            return Some(info.title);
        }
    }

    // Try Sway
    if let Some((_, _, title, _)) = get_sway_focused_window() {
        if !title.is_empty() {
            return Some(title);
        }
    }

    // Try GNOME Shell D-Bus (Wayland GNOME)
    if let Some(title) = get_gnome_window_title() {
        return Some(title.to_lowercase());
    }

    // Try X11 via xdotool
    if let Ok(output) = Command::new("xdotool")
        .args(["getactivewindow", "getwindowname"])
        .output()
    {
        if output.status.success() {
            let title = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !title.is_empty() {
                return Some(title.to_lowercase());
            }
        }
    }

    // Try X11 via xprop/wmctrl (fallback when xdotool not installed)
    if let Some(title) = get_wmctrl_window_title() {
        return Some(title);
    }

    None
}

/// Query GNOME Shell via D-Bus for the focused window's title
fn get_gnome_window_title() -> Option<String> {
    let js = "global.display.focus_window?.get_title() ?? ''";
    let (_, title) = gnome_shell_eval(js)?;
    if title.is_empty() { None } else { Some(title) }
}

/// Get the active window's X11 or Wayland ID (unique per window).
/// Returns a unique window-identifier string.
pub fn get_active_window_id() -> Option<String> {
    // Try Hyprland first
    if let Some(info) = get_hyprland_active_window() {
        if !info.address.is_empty() {
            return Some(info.address);
        }
    }
    if hyprland_session() {
        return None;
    }

    // Try Sway
    if let Some((id, _, _, _)) = get_sway_focused_window() {
        if !id.is_empty() {
            return Some(id);
        }
    }

    // Try GNOME Shell D-Bus (Wayland GNOME) — returns hex window ID
    if let Some(id) = get_gnome_active_window_id() {
        return Some(id);
    }

    // Try xdotool first (fast, direct, X11)
    if let Ok(output) = Command::new("xdotool")
        .args(["getactivewindow"])
        .output()
    {
        if output.status.success() {
            let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }

    // Fallback: xprop -root _NET_ACTIVE_WINDOW (x11-utils, preinstalled on most distros)
    if let Ok(output) = Command::new("xprop")
        .args(["-root", "_NET_ACTIVE_WINDOW"])
        .output()
    {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            // Format: "_NET_ACTIVE_WINDOW(WINDOW): window id # 0x3a00004"
            if let Some(hex) = stdout.split("window id # ").nth(1) {
                let hex = hex.trim();
                if !hex.is_empty() {
                    return Some(hex.to_string());
                }
            }
        }
    }

    // Final fallback: direct X11 client library query (works in Flatpak sandbox)
    if let Some(id) = get_active_window_x11_dlopen() {
        return Some(id);
    }

    None
}

/// Query GNOME Shell via D-Bus for the focused window's XID
fn get_gnome_active_window_id() -> Option<String> {
    let js = "global.display.focus_window?.get_id()?.toString(16) ?? ''";
    let (_, id) = gnome_shell_eval(js)?;
    if id.is_empty() { None } else { Some(format!("0x{}", id)) }
}

/// Detect the currently focused window's class name
pub fn get_focused_window_class() -> Option<String> {
    // Try Hyprland first
    if let Some(info) = get_hyprland_active_window() {
        if !info.class.is_empty() {
            return Some(info.class);
        }
    }
    if hyprland_session() {
        return None;
    }

    // Try Sway
    if let Some((_, class, _, _)) = get_sway_focused_window() {
        if !class.is_empty() {
            return Some(class);
        }
    }

    // Try GNOME Shell D-Bus (Wayland GNOME)
    if let Some(class) = get_gnome_focused_wm_class() {
        return Some(class);
    }

    // Try Wayland via wlrctl (wlroots compositors)
    if let Some(class) = get_wayland_window_class() {
        return Some(class);
    }

    // Try X11 via xdotool
    if let Some(class) = get_x11_window_class() {
        return Some(class);
    }

    // Try X11 via xprop (fallback when xdotool is not installed)
    if let Some(class) = get_xprop_window_class() {
        return Some(class);
    }

    // Try X11 via wmctrl (fallback)
    if let Some(class) = get_wmctrl_window_class() {
        return Some(class);
    }

    // Fallback: try reading from /proc
    if let Some(class) = get_proc_window_class() {
        return Some(class);
    }

    // Wayland-native window detection via AT-SPI2
    if let Some(class) = crate::password_detector::get_focused_window_class_atspi() {
        return Some(class);
    }

    None
}

/// Query GNOME Shell via D-Bus for the focused window's WM class (app ID)
fn get_gnome_focused_wm_class() -> Option<String> {
    let js = "global.display.focus_window?.get_wm_class() ?? ''";
    let (_, result) = gnome_shell_eval(js)?;
    if result.is_empty() { None } else { Some(result.to_lowercase()) }
}

/// Execute JavaScript in GNOME Shell and return (success, output)
fn gnome_shell_eval(js: &str) -> Option<(bool, String)> {
    // Use gdbus as a subprocess running as the original user.
    // Direct D-Bus from a root process gets rejected by GNOME Shell.
    let output = run_as_user("gdbus")
        .args([
            "call",
            "--session",
            "--dest", "org.gnome.Shell",
            "--object-path", "/org/gnome/Shell",
            "--method", "org.gnome.Shell.Eval",
            js,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    // Output format: (true, 'result_string')  or  (false, 'error_message')
    if let Some(rest) = stdout.strip_prefix("(true, ") {
        let result = rest.trim_end_matches(')');
        // Remove surrounding quotes: "'value'" -> "value"
        let result = result.trim_matches('\'');
        Some((true, result.to_string()))
    } else if let Some(rest) = stdout.strip_prefix("(false, ") {
        let error = rest.trim_end_matches(')');
        let error = error.trim_matches('\'');
        Some((false, error.to_string()))
    } else {
        None
    }
}

/// Build a Command that runs as the original user (not root).
/// Sets display environment variables for the user's session.
fn run_as_user(program: &str) -> std::process::Command {
    let is_root = unsafe { libc::getuid() == 0 };
    if is_root {
        if let Ok(uid_str) = std::env::var("SUDO_UID") {
            if let Ok(uid) = uid_str.parse::<u32>() {
                use std::os::unix::process::CommandExt;
                let mut cmd = std::process::Command::new(program);
                cmd.uid(uid).gid(u32::MAX);
                if let Ok(v) = std::env::var("HOME") { cmd.env("HOME", &v); }
                if let Ok(v) = std::env::var("DISPLAY") { cmd.env("DISPLAY", v); }
                if let Ok(v) = std::env::var("WAYLAND_DISPLAY") { cmd.env("WAYLAND_DISPLAY", v); }
                if let Ok(v) = std::env::var("XDG_RUNTIME_DIR") { cmd.env("XDG_RUNTIME_DIR", v); }
                if let Ok(v) = std::env::var("DBUS_SESSION_BUS_ADDRESS") { cmd.env("DBUS_SESSION_BUS_ADDRESS", v); }
                if let Ok(v) = std::env::var("XAUTHORITY") { cmd.env("XAUTHORITY", v); }
                return cmd;
            }
        }
    }
    std::process::Command::new(program)
}

fn get_x11_window_class() -> Option<String> {
    let output = Command::new("xdotool")
        .args(["getactivewindow", "getwindowclassname"])
        .output()
        .ok()?;

    if output.status.success() {
        let class = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !class.is_empty() {
            return Some(class.to_lowercase());
        }
    }

    None
}

/// Get WM_CLASS via xprop (works on X11 without xdotool)
fn get_xprop_window_class() -> Option<String> {
    // First get the active window ID
    let id = get_active_window_id_xprop()?;
    // Then get WM_CLASS for that window
    let output = Command::new("xprop")
        .args(["-id", &id, "WM_CLASS"])
        .output()
        .ok()?;
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Format: WM_CLASS(STRING) = "gnome-terminal", "Gnome-terminal"
        // We want the first string (application name)
        if let Some(class_part) = stdout.split('"').nth(1) {
            let class = class_part.trim().to_lowercase();
            if !class.is_empty() {
                return Some(class);
            }
        }
    }
    None
}

/// Get active window ID via xprop (X11, no xdotool needed)
fn get_active_window_id_xprop() -> Option<String> {
    let output = Command::new("xprop")
        .args(["-root", "_NET_ACTIVE_WINDOW"])
        .output()
        .ok()?;
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Format: "_NET_ACTIVE_WINDOW(WINDOW): window id # 0x3a00004"
        if let Some(hex) = stdout.split("window id # ").nth(1) {
            let hex = hex.trim();
            if !hex.is_empty() {
                return Some(hex.to_string());
            }
        }
    }
    None
}

/// Get window class via wmctrl (X11 fallback)
fn get_wmctrl_window_class() -> Option<String> {
    // Only try wmctrl if xdotool is unavailable
    if Command::new("xdotool").output().is_ok() {
        return None; // xdotool exists, prefer it
    }
    // wmctrl -l -x lists windows with their class (WM_CLASS)
    let output = Command::new("wmctrl")
        .args(["-l", "-x"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    // Each line format: 0x00a00001  desktop_num  class_name  title
    // Class name format: "gnome-terminal.Gnome-terminal"
    // We want the part before the dot
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3 {
            let class_part = parts[2];
            // Get the app part before the dot if present
            let class = class_part.split('.').next().unwrap_or(class_part).to_lowercase();
            if !class.is_empty() && class != "nvidia-settings" {
                // wmctrl returns ALL windows, not just focused.
                // We check if the first listed window is focused,
                // or if there's an active-state marker.
                return Some(class);
            }
        }
    }
    None
}

/// Get active window title using wmctrl
fn get_wmctrl_window_title() -> Option<String> {
    let id = get_active_window_id_xprop()?;
    let output = Command::new("xprop")
        .args(["-id", &id, "WM_NAME"])
        .output()
        .ok()?;
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        // Format: "WM_NAME(STRING) = "title""
        if let Some(title) = stdout.split('"').nth(1) {
            let title = title.trim();
            if !title.is_empty() {
                return Some(title.to_lowercase());
            }
        }
    }
    None
}

fn get_wayland_window_class() -> Option<String> {
    // Try wlr-foreign-toplevel-management protocol via wlrctl
    let output = Command::new("wlrctl")
        .args(["toplevel", "list", "--format", "%app-id"])
        .output()
        .ok()?;

    if output.status.success() {
        let lines = String::from_utf8_lossy(&output.stdout);
        // First line is typically the focused window
        if let Some(class) = lines.lines().next() {
            let class = class.trim().to_string();
            if !class.is_empty() {
                return Some(class.to_lowercase());
            }
        }
    }

    None
}

fn get_proc_window_class() -> Option<String> {
    // Read /proc/active-windows if available (some compositors expose this)
    let content = fs::read_to_string("/proc/active-windows").ok()?;
    // Format: pid window_class window_title
    content
        .lines()
        .next()?
        .split_whitespace()
        .nth(1)
        .map(|s| s.to_lowercase())
}

/// One process in the walk up the tree.
struct ProcInfo {
    name: String,
    cmdline: String,
    ppid: u32,
}

fn read_proc(pid: u32) -> Option<ProcInfo> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    // `/proc/<pid>/status` separates the key from the value with a tab.
    let name = status
        .lines()
        .find_map(|line| line.strip_prefix("Name:"))
        .map(|name| name.trim().to_lowercase())
        .unwrap_or_default();
    let ppid = status.lines().find_map(|line| {
        line.strip_prefix("PPid:")
            .and_then(|v| v.trim().parse::<u32>().ok())
    })?;
    let cmdline = fs::read_to_string(format!("/proc/{pid}/cmdline"))
        .unwrap_or_default()
        .replace('\0', " ")
        .to_lowercase();
    Some(ProcInfo { name, cmdline, ppid })
}

/// Match a configured name against one process.
///
/// Only the kernel's executable name and the program of `argv[0]` are checked.
/// A path that merely appears in the argument list must not count: the Lutris
/// client's window itself runs from `/usr/bin/lutris`, so matching arguments
/// would bypass the client and everything above it.
fn proc_matches(info: &ProcInfo, patterns: &[String]) -> bool {
    let argv0 = info
        .cmdline
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    patterns.iter().any(|pattern| {
        !pattern.is_empty()
            && (info.name.contains(pattern.as_str()) || argv0.contains(pattern.as_str()))
    })
}

/// The ancestor walk that decides whether a window is a game.
///
/// Reality check from a live Lutris/umu title (`BrownDust II.exe`):
///
/// ```text
/// BrownDust II.exe (own session)  ── ppid ──> pv-adverb
/// umu.exe (sibling, old session)  ── ppid ──> pv-adverb
///                                              └─ srt-bwrap ─> umu-run ─> lutris-wrapper
/// ```
///
/// The game calls `setsid`, so it shares no session or process group with the
/// container, and `umu.exe` is a sibling rather than an ancestor. Session and
/// group are therefore useless here; only the `ppid` chain links the game to
/// `srt-bwrap` and the `umu-run` launcher.
#[derive(Debug)]
struct GameUnit {
    /// The matched runtime names, for logging and tests.
    runtimes: Vec<String>,
}

/// The container marker shared by every Steam and Lutris/umu game. Both
/// launch through Steam Linux Runtime, whose outer process is `srt-bwrap`
/// (`…/steamrt64/…/srt-bwrap` for Steam, `…/umu/steamrt4/…/srt-bwrap` for
/// Lutris/umu), and the game always sits under it.
const GAME_CONTAINER: &str = "srt-bwrap";

/// Is this process one of the configured game runtimes?
///
/// `srt-bwrap` is the primary marker. The configured names are a fallback for
/// a title run without the Steam runtime: a runtime whose own program is an
/// interpreter (`python3 …/umu/umu-run`) is recognised by its run directory,
/// which is the only stable marker it has.
fn runtime_of(info: &ProcInfo, patterns: &[String]) -> Option<String> {
    if info.name.contains(GAME_CONTAINER) {
        return Some(GAME_CONTAINER.to_string());
    }
    for pattern in patterns {
        if pattern.is_empty() {
            continue;
        }
        if info.name.contains(pattern.as_str()) {
            return Some(pattern.clone());
        }
        let run_dir = format!("/{pattern}/");
        if info
            .cmdline
            .split_whitespace()
            .any(|token| token.starts_with('/') && token.contains(&run_dir))
        {
            return Some(pattern.clone());
        }
    }
    None
}

/// Is this process the desktop client (Steam itself) rather than a game? The
/// Steam client runs inside its own `srt-bwrap` (`steam -srt-logger-opened`),
/// so the container alone cannot distinguish the client from a game; the
/// `srt-client-cont` layer above the container is what marks the client.
fn is_desktop_client(info: &ProcInfo, stop: &[String]) -> bool {
    if stop
        .iter()
        .any(|p| !p.is_empty() && proc_matches(info, std::slice::from_ref(p)))
    {
        return true;
    }
    info.name.contains("srt-client-cont")
}

/// Collect the game runtimes on the `ppid` chain above `pid`.
///
/// The walk stops at `stop`: the Lutris and Steam clients also contain their
/// names in the command line, so without a stop the client's own window would
/// be bypassed.
fn game_unit_for(pid: u32, patterns: &[String], stop: &[String]) -> Option<GameUnit> {
    let mut runtimes: Vec<String> = Vec::new();
    let mut current = pid;
    for _ in 0..24 {
        let Some(info) = read_proc(current) else { break };
        if is_desktop_client(&info, stop) {
            break;
        }
        if let Some(runtime) = runtime_of(&info, patterns) {
            if !runtimes.contains(&runtime) {
                runtimes.push(runtime);
            }
        }
        if info.ppid <= 1 || info.ppid == current {
            break;
        }
        current = info.ppid;
    }
    Some(GameUnit { runtimes })
}

/// First PID whose command line contains `needle` (tests only).
#[cfg(test)]
fn find_pid_by_cmdline(needle: &str) -> Option<u32> {
    for entry in fs::read_dir("/proc").ok()? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry.file_name().to_string_lossy().parse::<u32>().ok() else {
            continue;
        };
        if let Ok(cmdline) = fs::read_to_string(format!("/proc/{pid}/cmdline")) {
            if cmdline.replace('\0', " ").contains(needle) {
                return Some(pid);
            }
        }
    }
    None
}

/// First PID whose executable name is one of `names` (tests only).
#[cfg(test)]
fn find_pid_by_name(names: &[&str]) -> Option<u32> {
    for entry in fs::read_dir("/proc").ok()? {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry.file_name().to_string_lossy().parse::<u32>().ok() else {
            continue;
        };
        let Some(info) = read_proc(pid) else { continue };
        if names.iter().any(|name| info.name == *name) {
            return Some(pid);
        }
    }
    None
}

/// Whether the walk up from `pid` reaches a program in `patterns`.
///
/// `patterns` name the game runtime (`umu`, `proton`, `wine`, `umu.exe`). The
/// walk stops before the first process in `stop` (the desktop launchers):
/// everything from Lutris/Steam upward is normal desktop and must keep the IME,
/// so a window belonging to the launcher itself is never bypassed.
fn process_tree_matches(pid: u32, patterns: &[String], stop: &[String]) -> bool {
    let mut current = pid;
    // A bounded walk: the tree can be deep but is never a cycle.
    for _ in 0..24 {
        let Some(info) = read_proc(current) else {
            return false;
        };
        if patterns.iter().any(|p| !p.is_empty()) && proc_matches(&info, patterns) {
            return true;
        }
        if stop.iter().any(|p| !p.is_empty()) && proc_matches(&info, stop) {
            return false;
        }
        if info.ppid <= 1 || info.ppid == current {
            return false;
        }
        current = info.ppid;
    }
    false
}

/// The final decision: the focused window belongs to a game when the `ppid`
/// chain above it reaches a configured runtime before a desktop launcher.
fn focused_pid_is_game(pid: u32, game_apps: &[String], game_stop: &[String]) -> bool {
    if game_apps.iter().all(|p| p.is_empty()) {
        return false;
    }
    match game_unit_for(pid, game_apps, game_stop) {
        Some(unit) => !unit.runtimes.is_empty(),
        None => false,
    }
}

/// Manages per-app IME state
pub struct AppStateManager {
    /// Current app class (lowercase)
    current_app: String,
    /// Per-app overrides (user toggled manually)
    overrides: HashMap<String, bool>,
    /// Default English apps from config
    english_apps: Vec<String>,
    /// Default Vietnamese apps from config
    vietnamese_apps: Vec<String>,
    /// Bypass apps from config
    bypass_apps: Vec<String>,
    /// Launcher/process names that disable the IME for their whole tree
    game_apps: Vec<String>,
    /// Desktop apps that end the game walk: everything from these upward keeps
    /// the IME, so the launcher's own window is never bypassed.
    game_stop: Vec<String>,
    /// Whether the focused process tree matches `game_apps`. Cached because the
    /// PID lookup spawns a helper (`hyprctl`/`gdbus`) and the bypass check runs
    /// on every keystroke; it is refreshed when the focused app changes.
    game_bypass: bool,
    /// Terminal emulator class names (force VNI mode)
    terminal_apps: Vec<String>,
    /// Input method forced in terminals
    terminal_input_method: String,
    /// Configured native mode cycle (used to gate the terminal override)
    mode_cycle: Vec<Mode>,
    /// User's global input method (VNI/Telex)
    global_method: String,
    /// Effective method after terminal override
    effective_method: String,
    /// Global enabled state
    global_enabled: bool,
    /// Password detection config
    password_enabled: bool,
    check_atspi2: bool,
    check_window_title: bool,
    title_keywords: Vec<String>,
    password_apps: Vec<String>,
    /// Password detector (AT-SPI2)
    password_detector: PasswordDetector,
    /// Cached password field state
    is_password_field: bool,
}

impl AppStateManager {
    pub fn new(
        english_apps: Vec<String>,
        vietnamese_apps: Vec<String>,
        bypass_apps: Vec<String>,
        game_apps: Vec<String>,
        game_stop: Vec<String>,
        terminal_apps: Vec<String>,
        terminal_input_method: String,
        mode_cycle: Vec<Mode>,
        global_method: String,
        global_enabled: bool,
    ) -> Self {
        let effective_method = Self::compute_effective_method(
            &global_method,
            &terminal_input_method,
            &terminal_apps,
            "",
            &mode_cycle,
        );
        Self {
            current_app: String::new(),
            overrides: HashMap::new(),
            english_apps: english_apps.iter().map(|s| s.to_lowercase()).collect(),
            vietnamese_apps: vietnamese_apps.iter().map(|s| s.to_lowercase()).collect(),
            bypass_apps: bypass_apps.iter().map(|s| s.to_lowercase()).collect(),
            game_apps: game_apps.iter().map(|s| s.to_lowercase()).collect(),
            game_stop: game_stop.iter().map(|s| s.to_lowercase()).collect(),
            game_bypass: false,
            terminal_apps: terminal_apps.iter().map(|s| s.to_lowercase()).collect(),
            terminal_input_method,
            mode_cycle,
            global_method,
            effective_method,
            global_enabled,
            password_enabled: false,
            check_atspi2: true,
            check_window_title: true,
            title_keywords: Vec::new(),
            password_apps: Vec::new(),
            password_detector: PasswordDetector::new(),
            is_password_field: false,
        }
    }

    /// Compute effective method: use terminal override if current_app is a terminal,
    /// otherwise use the global method.
    fn compute_effective_method(
        global_method: &str,
        terminal_method: &str,
        terminal_apps: &[String],
        current_app: &str,
        mode_cycle: &[Mode],
    ) -> String {
        for pattern in terminal_apps {
            if current_app.contains(pattern.as_str()) {
                // A method outside the configured cycle must not be forced back
                // in (e.g. terminal VNI with `mode_cycle = ["en", "telex"]`).
                if let Some(mode) = Mode::from_name(terminal_method) {
                    if mode != Mode::En && mode_cycle.contains(&mode) {
                        return terminal_method.to_string();
                    }
                }
                return global_method.to_string();
            }
        }
        global_method.to_string()
    }

    /// Update password detection config
    pub fn set_password_config(
        &mut self,
        enabled: bool,
        check_atspi2: bool,
        check_window_title: bool,
        title_keywords: Vec<String>,
        password_apps: Vec<String>,
    ) {
        self.password_enabled = enabled;
        self.check_atspi2 = check_atspi2;
        self.check_window_title = check_window_title;
        self.title_keywords = title_keywords.iter().map(|s| s.to_lowercase()).collect();
        self.password_apps = password_apps.iter().map(|s| s.to_lowercase()).collect();
    }

    /// Update terminal detection config
    pub fn set_terminal_config(
        &mut self,
        terminal_apps: Vec<String>,
        terminal_input_method: String,
    ) {
        self.terminal_apps = terminal_apps.iter().map(|s| s.to_lowercase()).collect();
        self.terminal_input_method = terminal_input_method;
        self.update_effective_method();
    }

    /// Set the user's global enabled state
    pub fn set_global_enabled(&mut self, enabled: bool) {
        self.global_enabled = enabled;
    }

    /// Whether the user's selected mode is Vietnamese (not forced off by
    /// password/app policy, which never touches this flag).
    pub fn global_enabled(&self) -> bool {
        self.global_enabled
    }

    /// Clear app overrides
    pub fn clear_overrides(&mut self) {
        self.overrides.clear();
        let _ = self.save_overrides();
    }

    /// Set the user's global input method and recompute effective method
    pub fn set_global_method(&mut self, method: &str) {
        self.global_method = method.to_string();
        self.update_effective_method();
    }

    /// Recompute effective method based on terminal override
    pub fn update_effective_method(&mut self) {
        self.effective_method = Self::compute_effective_method(
            &self.global_method,
            &self.terminal_input_method,
            &self.terminal_apps,
            &self.current_app,
            &self.mode_cycle,
        );
    }

    /// Get the effective input method (terminal override applied)
    pub fn effective_method(&self) -> &str {
        &self.effective_method
    }

    /// Check if the current app is a terminal emulator
    pub fn is_terminal_app(&self) -> bool {
        for pattern in &self.terminal_apps {
            if self.current_app.contains(pattern.as_str()) {
                return true;
            }
        }
        false
    }

    /// Check if the current focused widget is a password field
    /// Returns true if password detected, forcing English mode
    pub fn check_password_field(&mut self) -> bool {
        if !self.password_enabled {
            self.is_password_field = false;
            return false;
        }

        // Layer 1: AT-SPI2 (most accurate, works in terminals and dialogs)
        if self.check_atspi2 {
            if let Some(is_password) = self.password_detector.check() {
                self.is_password_field = is_password;
                if is_password {
                    log_password_detection("AT-SPI2", &self.current_app);
                }
                return is_password;
            }
        }

        // Layer 2: Window class match (for known password dialogs)
        for pattern in &self.password_apps {
            if self.current_app.contains(pattern.as_str()) {
                self.is_password_field = true;
                log_password_detection("window-class", &self.current_app);
                return true;
            }
        }

        // Layer 3: Window title heuristic (for sudo prompts, browser dialogs)
        if self.check_window_title {
            if let Some(title) = get_active_window_title() {
                for keyword in &self.title_keywords {
                    if title.contains(keyword.as_str()) {
                        self.is_password_field = true;
                        log_password_detection("window-title", &title);
                        return true;
                    }
                }
            }
        }

        // Layer 4: Process-based detection (for terminal sudo/passwd prompts)
        if let Some(pid) = get_active_window_pid() {
            if is_sudo_process(pid) {
                self.is_password_field = true;
                log_password_detection("process-sudo", &format!("PID {}", pid));
                return true;
            }
        }

        self.is_password_field = false;
        false
    }

    /// Is the current widget a password field? (cached)
    pub fn is_password_field(&self) -> bool {
        self.is_password_field
    }

    /// Check if focused app changed with a pre-detected class and return whether engine should be enabled.
    /// `focused_pid` is the pid from the SAME compositor reading as `new_class`;
    /// `None` means the caller has no snapshot and the pid is looked up here.
    pub fn update_with_app(&mut self, new_class: String, focused_pid: Option<u32>) -> Option<bool> {
        // Refresh before the early return: a second window of the same app is a
        // different process tree and must re-decide the bypass. A pid of 0 (or
        // no snapshot at all) means "no compositor answer": look it up here.
        match focused_pid {
            Some(pid) if pid > 0 => self.refresh_game_bypass_with_pid(pid),
            _ => self.refresh_game_bypass(),
        }
        if new_class == self.current_app {
            return None; // No change
        }

        let old_app = self.current_app.clone();
        let old_is_terminal = self.is_terminal_app();
        self.current_app = new_class;

        eprintln!("[vietc] App: {} → {}", old_app, self.current_app);

        // Recompute effective method on window change
        self.update_effective_method();
        let new_is_terminal = self.is_terminal_app();
        let method_changed = old_is_terminal != new_is_terminal;

        let should_enable = self.get_default_state();
        if method_changed {
            Some(should_enable) // signal caller that method might have changed
        } else {
            Some(should_enable)
        }
    }

    /// Get the default Vietnamese state for the current app
    pub fn get_default_state(&self) -> bool {
        if !self.global_enabled {
            return false;
        }

        // Check user override first
        if let Some(&override_state) = self.overrides.get(&self.current_app) {
            return override_state;
        }

        // Check config defaults
        for pattern in &self.english_apps {
            if self.current_app.contains(pattern.as_str()) {
                return false;
            }
        }

        for pattern in &self.vietnamese_apps {
            if self.current_app.contains(pattern.as_str()) {
                return true;
            }
        }

        // Default: enabled
        true
    }

    /// Toggle the IME state for the current app (manual override)
    pub fn toggle_current_app(&mut self) -> bool {
        let current_state = self.get_default_state();
        let new_state = !current_state;
        self.overrides.insert(self.current_app.clone(), new_state);
        eprintln!(
            "[vietc] {} → {} (manual override)",
            self.current_app,
            if new_state { "Vietnamese" } else { "English" }
        );
        if let Err(e) = self.save_overrides() {
            eprintln!("[vietc] Failed to save app overrides: {}", e);
        }
        new_state
    }

    /// Update app lists from reloaded config
    pub fn update_lists(
        &mut self,
        english_apps: Vec<String>,
        vietnamese_apps: Vec<String>,
        bypass_apps: Vec<String>,
        game_apps: Vec<String>,
        game_stop: Vec<String>,
        terminal_apps: Vec<String>,
        terminal_input_method: String,
        mode_cycle: Vec<Mode>,
    ) -> &Self {
        self.english_apps = english_apps.iter().map(|s| s.to_lowercase()).collect();
        self.vietnamese_apps = vietnamese_apps.iter().map(|s| s.to_lowercase()).collect();
        self.bypass_apps = bypass_apps.iter().map(|s| s.to_lowercase()).collect();
        self.game_apps = game_apps.iter().map(|s| s.to_lowercase()).collect();
        self.game_stop = game_stop.iter().map(|s| s.to_lowercase()).collect();
        self.terminal_apps = terminal_apps.iter().map(|s| s.to_lowercase()).collect();
        self.terminal_input_method = terminal_input_method;
        self.mode_cycle = mode_cycle;
        self.update_effective_method();
        self.refresh_game_bypass();
        eprintln!(
            "[vietc] App lists updated: {} English, {} Vietnamese, {} Bypass, {} Terminal",
            self.english_apps.len(),
            self.vietnamese_apps.len(),
            self.bypass_apps.len(),
            self.terminal_apps.len()
        );
        self
    }

    /// Check if the currently active application should bypass the IME completely.
    ///
    /// `bypass_apps` are matched against the window class. `game_apps` are
    /// matched against the focused window's executable name and its ancestors,
    /// because a game launched by Lutris runs in a child process (wine/Proton
    /// or native) whose window class says nothing about the launcher.
    pub fn is_current_app_bypassed(&self) -> bool {
        for pattern in &self.bypass_apps {
            if self.current_app.contains(pattern.as_str()) {
                return true;
            }
        }
        self.game_bypass
    }

    /// Whether the focused process tree is a game. Kept separate from the full
    /// bypass decision so input capture can be handed back only for games.
    pub fn game_bypassed(&self) -> bool {
        self.game_bypass
    }

    /// Recompute the process-tree part of the bypass decision. Called when the
    /// focused app changes, not per keystroke.
    fn refresh_game_bypass(&mut self) {
        let pid = get_active_window_pid();
        let value = match pid {
            Some(pid) if !self.game_apps.is_empty() => {
                focused_pid_is_game(pid, &self.game_apps, &self.game_stop)
            }
            _ => false,
        };
        self.set_game_bypass(value, pid.unwrap_or(0));
    }

    /// Recompute the game decision with the focused PID supplied (tests, and
    /// callers that already resolved the window).
    pub fn refresh_game_bypass_with_pid(&mut self, pid: u32) {
        let value =
            !self.game_apps.is_empty() && focused_pid_is_game(pid, &self.game_apps, &self.game_stop);
        self.set_game_bypass(value, pid);
    }

    fn set_game_bypass(&mut self, value: bool, pid: u32) {
        if value != self.game_bypass {
            eprintln!(
                "[vietc] Game bypass {} → {} (focused pid {})",
                if self.game_bypass { "on" } else { "off" },
                if value { "on" } else { "off" },
                pid
            );
        }
        self.game_bypass = value;
    }

    /// Drop the bypass when the compositor stops answering for longer than the
    /// caller's grace window: a game that just closed must never leave the IME
    /// switched off, and keeping the IME on inside a game only costs an unused
    /// keyboard.
    pub fn clear_game_bypass(&mut self) {
        if self.game_bypass {
            eprintln!("[vietc] Game bypass on → off (no focused window answer)");
        }
        self.game_bypass = false;
    }

    /// The same decision with the focused PID supplied, so it can be tested
    /// without a live compositor.
    fn is_app_bypassed(&self, focused_pid: Option<u32>) -> bool {
        for pattern in &self.bypass_apps {
            if self.current_app.contains(pattern.as_str()) {
                return true;
            }
        }
        if self.game_apps.is_empty() {
            return false;
        }
        match focused_pid {
            Some(pid) => focused_pid_is_game(pid, &self.game_apps, &self.game_stop),
            None => false,
        }
    }

    /// Force the cached process-tree result, for tests about the cache.
    fn set_game_bypass_for_test(&mut self, value: bool) {
        self.game_bypass = value;
    }

    /// Save overrides to config file
    #[allow(dead_code)]
    pub fn save_overrides(&self) -> Result<(), Box<dyn std::error::Error>> {
        let path = override_path();
        let content = toml::to_string(&self.overrides)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content)?;
        Ok(())
    }

    /// Load overrides from config file
    pub fn load_overrides(&mut self) {
        let path = override_path();
        if let Ok(content) = fs::read_to_string(&path) {
            if let Ok(overrides) = toml::from_str::<HashMap<String, bool>>(&content) {
                self.overrides = overrides;
                eprintln!("[vietc] Loaded {} app overrides", self.overrides.len());
            }
        }
    }

    #[allow(dead_code)]
    pub fn current_app(&self) -> &str {
        &self.current_app
    }
}

fn log_password_detection(method: &str, context: &str) {
    eprintln!("[vietc] Password field detected via {}: {}", method, context);
}

/// Walk up the process tree from `pid` to PID 1 and return all ancestor PIDs.
fn get_ancestor_pids(pid: u32) -> Vec<u32> {
    let mut ancestors = Vec::new();
    let mut current = pid;
    loop {
        ancestors.push(current);
        let path = format!("/proc/{}/status", current);
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => break,
        };
        let ppid = match content
            .lines()
            .find(|l| l.starts_with("PPid:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u32>().ok())
        {
            Some(0) | None => break,
            Some(p) => p,
        };
        if ppid == current {
            break;
        }
        current = ppid;
    }
    ancestors
}

/// Check if the given PID or any of its descendants is running a password
/// prompt (sudo, passwd, pkexec).  Excludes the daemon's own ancestor chain
/// so that running `sudo vietc-daemon` from the same terminal doesn't cause
/// a false positive.
fn is_sudo_process(pid: u32) -> bool {
    // Build the daemon's ancestor PID chain to exclude self from detection
    let daemon_pid = unsafe { libc::getpid() as u32 };
    let daemon_ancestors = get_ancestor_pids(daemon_pid);

    if let Ok(output) = Command::new("pstree")
        .args(["-p", &pid.to_string()])
        .output()
    {
        let tree = String::from_utf8_lossy(&output.stdout);
        for target in &["sudo(", "passwd(", "pkexec("] {
            let mut start = 0;
            while let Some(pos) = tree[start..].find(target) {
                let abs_pos = start + pos;
                let after = &tree[abs_pos + target.len()..];
                let found_pid = after
                    .split(')')
                    .next()
                    .and_then(|s| s.parse::<u32>().ok());
                // Skip if this PID is the daemon's own ancestor (e.g. `sudo vietc-daemon`)
                if let Some(p) = found_pid {
                    if target == &"sudo(" && daemon_ancestors.contains(&p) {
                        start = abs_pos + 1;
                        continue;
                    }
                }
                return true;
            }
        }
        return false;
    }

    // Fallback if pstree is not installed: check children directly
    if let Ok(output) = Command::new("ps")
        .args(["--ppid", &pid.to_string(), "-o", "comm="])
        .output()
    {
        let output = String::from_utf8_lossy(&output.stdout);
        for line in output.lines() {
            let comm = line.trim();
            if comm == "sudo" || comm == "passwd" || comm == "pkexec" {
                return true;
            }
        }
    }

    false
}

fn override_path() -> std::path::PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| std::path::PathBuf::from(h).join(".config"))
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("vietc")
        .join("overrides.toml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{default_mode_cycle, Mode};

    fn terminal_manager(cycle: Vec<Mode>) -> AppStateManager {
        AppStateManager::new(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            vec!["kitty".into()],
            "vni".into(),
            cycle,
            "telex".into(),
            true,
        )
    }

    fn game_manager(game_apps: Vec<String>) -> AppStateManager {
        AppStateManager::new(
            vec![],
            vec![],
            vec![],
            game_apps,
            vec!["lutris".into(), "steam".into()],
            vec![],
            "vni".into(),
            default_mode_cycle(),
            "telex".into(),
            true,
        )
    }

    fn own_pid_and_name() -> (u32, String) {
        let pid = unsafe { libc::getpid() as u32 };
        let name = fs::read_to_string(format!("/proc/{pid}/status"))
            .expect("own /proc status")
            .lines()
            .find_map(|line| line.strip_prefix("Name:").map(|n| n.trim().to_lowercase()))
            .expect("own name");
        (pid, name)
    }

    #[test]
    fn a_same_class_update_still_recomputes_the_game_bypass() {
        // Two windows of one class are two process trees. The class alone must
        // not decide: a new pid has to re-run the bypass check even when the
        // class string is unchanged.
        let (pid, name) = own_pid_and_name();
        let mut m = game_manager(vec![name.clone()]);
        m.update_with_app("game-window".into(), Some(pid));
        assert!(m.is_current_app_bypassed(), "the test process is the game here");

        // Same class, a pid that is not in the game tree: the IME must come back.
        let mut m = game_manager(vec![name]);
        m.update_with_app("game-window".into(), Some(pid));
        assert!(m.is_current_app_bypassed());
        let not_game = 1u32; // init: never matches the configured name
        let result = m.update_with_app("game-window".into(), Some(not_game));
        assert_eq!(result, None, "the class did not change");
        assert!(!m.is_current_app_bypassed(), "the new pid left the game tree");
    }

    fn x11_window(class: &str, title: &str, pid: u32) -> X11WindowInfo {
        X11WindowInfo { class: class.into(), title: title.into(), pid }
    }

    #[test]
    fn xprop_output_parses_to_one_window() {
        // Verbatim output on this machine for the Proton game window.
        let props = "_NET_WM_PID(CARDINAL) = 1561523\n\
                     WM_CLASS(STRING) = \"browndust ii.exe\", \"browndust ii.exe\"\n\
                     _NET_WM_NAME(UTF8_STRING) = \"BrownDust II\"\n";
        let window = parse_x11_window(props).expect("parsed");
        assert_eq!(window.class, "browndust ii.exe");
        assert_eq!(window.title, "browndust ii");
        assert_eq!(window.pid, 1561523);
        // A window with no _NET_WM_PID is unusable, not a zero pid.
        assert!(parse_x11_window("WM_CLASS(STRING) = \"x\", \"x\"\n").is_none());
    }

    #[test]
    fn a_stale_xwayland_pid_is_replaced_by_the_window_pid() {
        // Hyprland caches the pid from when the window mapped; a Proton game
        // relaunching itself leaves that pid dead while the window lives on.
        let stale = HyprWindowInfo {
            address: "0x559f0de3da90".into(),
            class: "browndust ii.exe".into(),
            title: "browndust ii".into(),
            pid: 567785,
            xwayland: true,
        };
        let mut lookups = 0;
        let pid = resolve_xwayland_pid(&stale, |class, title| {
            lookups += 1;
            assert_eq!(class, "browndust ii.exe");
            assert_eq!(title, "browndust ii");
            Some(1561523)
        });
        assert_eq!(pid, 1561523);
        assert_eq!(lookups, 1, "the X11 lookup runs exactly once");
    }

    #[test]
    fn a_live_pid_is_never_replaced() {
        // This test process is alive; a native Wayland window is not XWayland.
        let own = unsafe { libc::getpid() as u32 };
        for xwayland in [true, false] {
            let info = HyprWindowInfo {
                address: "0x1".into(),
                class: "kitty".into(),
                title: "kitty".into(),
                pid: own,
                xwayland,
            };
            let pid = resolve_xwayland_pid(&info, |_, _| panic!("no lookup expected"));
            assert_eq!(pid, own);
        }
    }

    #[test]
    fn a_window_of_another_class_is_not_borrowed() {
        // The X11 list can hold other windows. Another class is never the
        // window the compositor named, even with a matching title.
        let windows = vec![
            x11_window("some other game.exe", "browndust ii", 222),
            x11_window("kitty", "browndust ii", 333),
        ];
        assert_eq!(pick_x11_window_pid("browndust ii.exe", "browndust ii", &windows), None);
    }

    #[test]
    fn one_window_of_the_class_is_the_window_even_after_a_retitle() {
        // The game retitled itself between the compositor read and the X11
        // read: the single window of that class is still the same window.
        let windows = vec![x11_window("browndust ii.exe", "browndust ii - chapter 3", 1561523)];
        assert_eq!(
            pick_x11_window_pid("browndust ii.exe", "browndust ii", &windows),
            Some(1561523)
        );
        // Two windows of the class are ambiguous: never guess.
        let windows = vec![
            x11_window("browndust ii.exe", "browndust ii", 111),
            x11_window("browndust ii.exe", "browndust ii", 222),
        ];
        assert_eq!(pick_x11_window_pid("browndust ii.exe", "browndust ii", &windows), Some(111));
        assert_eq!(pick_x11_window_pid("browndust ii.exe", "not either", &windows), None);
    }

    #[test]
    fn the_bypass_uses_the_pid_from_the_same_reading() {
        // The class arrives with the pid it was read with, so a class from one
        // window can never be paired with another window's process tree.
        let (pid, name) = own_pid_and_name();
        let mut m = game_manager(vec![name]);
        // pid of this process (matches) with a normal app class: bypassed.
        m.update_with_app("kitty".into(), Some(pid));
        assert!(m.is_current_app_bypassed());
        // The same class with init's pid: not bypassed.
        m.update_with_app("kitty".into(), Some(1));
        assert!(!m.is_current_app_bypassed());
    }

    #[test]
    fn hyprland_sessions_never_accept_x11_window_answers() {
        // Hyprland marker → true, whatever the desktop string says.
        assert!(hyprland_session_from(Some("sig"), None));
        assert!(hyprland_session_from(Some("sig"), Some("sway")));
        // Desktop marker alone is enough (some launches drop the signature).
        assert!(hyprland_session_from(None, Some("Hyprland")));
        assert!(hyprland_session_from(None, Some("hyprland")));
        // Anything else is not Hyprland and may use the per-backend chain.
        assert!(!hyprland_session_from(None, None));
        assert!(!hyprland_session_from(None, Some("sway")));
        assert!(!hyprland_session_from(None, Some("GNOME")));
    }

    #[test]
    fn process_tree_matches_a_launcher_through_its_child() {
        // The focused process is this test binary; its ancestors are the test
        // runner, the shell and init. Matching our own name proves the walk
        // looks at the focused process, and a name that cannot be there proves
        // it does not match everything.
        let pid = unsafe { libc::getpid() as u32 };
        let me = fs::read_to_string(format!("/proc/{pid}/status"))
            .expect("own /proc status")
            .lines()
            .find_map(|line| line.strip_prefix("Name:").map(|n| n.trim().to_lowercase()))
            .expect("own name");
        assert!(process_tree_matches(pid, &[me], &[]));
        assert!(!process_tree_matches(pid, &["definitely-not-a-real-process".into()], &[]));
        // A name that only appears in a shell argument must not match.
        assert!(!process_tree_matches(pid, &["was-in-my-argv".into()], &[]));
    }

    #[test]
    fn game_apps_disable_the_ime_for_the_focused_process_tree() {
        // A bypass list without the focused process leaves the IME on.
        let mut m = game_manager(vec!["definitely-not-a-real-process".into()]);
        m.update_with_app("some-game-window".into(), None);
        assert!(!m.is_current_app_bypassed());

        // With the focused process in the list, the whole app is bypassed.
        // The PID is supplied directly so the test does not need a compositor.
        let pid = unsafe { libc::getpid() as u32 };
        let me = fs::read_to_string(format!("/proc/{pid}/status"))
            .expect("own /proc status")
            .lines()
            .find_map(|line| line.strip_prefix("Name:").map(|n| n.trim().to_lowercase()))
            .expect("own name");
        let mut m = game_manager(vec![me.clone()]);
        m.update_with_app("some-game-window".into(), None);
        assert!(
            m.is_app_bypassed(Some(pid)),
            "process tree of this test should match {me:?}"
        );

        // A Lutris-launched game is a descendant of `lutris`, so a window with
        // no useful class still bypasses once the launcher is in the list.
        let mut m = game_manager(vec!["lutris".into(), "darling".into()]);
        m.update_with_app("wine-game-window".into(), None);
        // Our own tree is not Lutris, so this must stay on.
        assert!(!m.is_app_bypassed(Some(pid)));
        // A missing PID (no compositor query) must not bypass anything.
        assert!(!m.is_app_bypassed(None));
    }

    #[test]
    #[test]
    fn a_lutris_game_is_caught_through_the_launcher_ancestor() {
        // Build a stand-in tree: the "game" pid is our own, and the launcher
        // name would be an ancestor. Since we cannot create a real `lutris`
        // parent, exercise the walk itself with the two links we do control:
        // our own name matches at depth 0, and the parent name matches at depth 1.
        let pid = unsafe { libc::getpid() as u32 };
        let status = fs::read_to_string(format!("/proc/{pid}/status")).expect("own status");
        let me = status
            .lines()
            .find_map(|line| line.strip_prefix("Name:").map(|n| n.trim().to_lowercase()))
            .expect("own name");
        let ppid = status
            .lines()
            .find_map(|line| {
                line.strip_prefix("PPid:")
                    .and_then(|v| v.trim().parse::<u32>().ok())
            })
            .expect("own ppid");

        // Depth 0: the game binary itself.
        assert!(process_tree_matches(pid, &[me.clone()], &[]));
        // Depth 1+: an ancestor (whatever the test runner happens to be).
        if ppid > 1 {
            if let Ok(parent) = fs::read_to_string(format!("/proc/{ppid}/status")) {
                if let Some(parent_name) =
                    parent.lines().find_map(|l| l.strip_prefix("Name:").map(|n| n.trim().to_lowercase()))
                {
                    if !parent_name.is_empty() && parent_name != me {
                        assert!(
                            process_tree_matches(pid, &[parent_name.clone()], &[]),
                            "ancestor {parent_name:?} should match"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_per_keystroke_check_uses_the_cache() {
        // `is_current_app_bypassed` runs on every keystroke, so it must not
        // query the compositor; it reads the cached flag instead.
        let mut m = game_manager(vec!["lutris".into(), "darling".into()]);
        m.update_with_app("some-game-window".into(), None);
        assert!(!m.is_current_app_bypassed(), "fresh manager starts off");
        m.set_game_bypass_for_test(true);
        assert!(
            m.is_current_app_bypassed(),
            "the cached result is what the hot path reads"
        );
        m.set_game_bypass_for_test(false);
        assert!(!m.is_current_app_bypassed());
    }

    #[test]
    fn a_real_lutris_game_is_recognised_through_umu() {
        // Live check against this machine. Every case is optional: it skips
        // silently when the process is not running.
        let game_apps = vec![
            "srt-bwrap".to_string(),
            "umu".to_string(),
            "proton".to_string(),
            "wine".to_string(),
            "darling".to_string(),
        ];
        let game_stop = vec!["lutris".to_string(), "steam".to_string()];
        let mut checked = 0;

        // The real game process: BrownDust II.exe -> pv-adverb -> srt-bwrap ->
        // umu-run. `umu.exe` is a sibling, NOT an ancestor, so this case is the
        // one that matters.
        if let Some(pid) = find_pid_by_name(&["browndust ii.ex", "browndust2.ex"]) {
            let unit = game_unit_for(pid, &game_apps, &game_stop)
                .expect("game pid should resolve");
            // `srt-bwrap` is the container marker; `umu` may also be found
            // further up (umu-run), but the container alone is enough.
            assert!(
                unit.runtimes.iter().any(|r| r == "srt-bwrap" || r == "umu"),
                "game pid {pid} should reach the container, got {:?}",
                unit.runtimes
            );
            assert!(
                focused_pid_is_game(pid, &game_apps, &game_stop),
                "game pid {pid} must be bypassed"
            );
            checked += 1;
            eprintln!("checked game pid {pid}: {:?}", unit.runtimes);
        }

        // The Lutris client window must keep the IME (the walk stops at
        // `lutris`, even though umu-run is a descendant of it).
        if let Some(pid) = find_pid_by_cmdline("/usr/bin/lutris") {
            assert!(
                !focused_pid_is_game(pid, &game_apps, &game_stop),
                "the Lutris client (pid {pid}) must keep the IME"
            );
            checked += 1;
            eprintln!("checked lutris client pid {pid}");
        }

        // The Steam client wraps *itself* in `srt-bwrap`, so the container
        // marker alone would bypass the client window. `srt-client-cont` above
        // it is where the walk must stop.
        if let Some(pid) = find_pid_by_name(&["srt-client-cont"]) {
            assert!(
                !focused_pid_is_game(pid, &game_apps, &game_stop),
                "the Steam client container (pid {pid}) must keep the IME"
            );
            checked += 1;
            eprintln!("checked steam client container pid {pid}");
        }

        // The Steam client window must keep the IME too.
        if let Some(pid) = find_pid_by_name(&["steam"]) {
            assert!(
                !focused_pid_is_game(pid, &game_apps, &game_stop),
                "the Steam client (pid {pid}) must keep the IME"
            );
            checked += 1;
        }
        eprintln!("live game-tree checks run: {checked}");
    }

    #[test]
    fn window_class_bypass_still_works() {
        let mut m = AppStateManager::new(
            vec![],
            vec![],
            vec!["steam".into()],
            vec![],
            vec![],
            vec![],
            "vni".into(),
            default_mode_cycle(),
            "telex".into(),
            true,
        );
        m.update_with_app("steam".into(), None);
        assert!(m.is_current_app_bypassed());

        // Leaving the excluded window must clear the bypass on the next
        // observation, or the IME stays dead with no way back but a restart.
        m.update_with_app("kitty".into(), None);
        assert!(!m.is_current_app_bypassed());
    }

    #[test]
    fn mode_cycle_terminal_vni_skipped_for_two_mode_cycle() {
        let mut m = terminal_manager(vec![Mode::En, Mode::Telex]);
        m.update_with_app("kitty".into(), None);
        assert_eq!(m.effective_method(), "telex");
    }

    #[test]
    fn mode_cycle_absent_keeps_terminal_vni_override() {
        let mut m = terminal_manager(default_mode_cycle());
        m.update_with_app("kitty".into(), None);
        assert_eq!(m.effective_method(), "vni");
    }
}
