use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::io::AsRawFd;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vietc_protocol::KeyInjector;

use crate::daemon::Daemon;
use crate::display;
#[cfg(feature = "x11")]
use crate::display::DisplayServer;
use crate::event::{
    apply_case, is_caps_lock_on, is_flush_char, is_modifier_held_shift, is_modifier_key,
    is_modifier_pressed, is_navigation_key, is_repeatable_navigation_key,
    is_toggle_combination_state, is_toggle_key, is_vn_control_key, key_to_char,
    ModifierToggle,
};
use crate::inject::{apply_output_method, create_injector, execute_commands};
use crate::log::log_info;
use crate::signal::SIGNAL_EXIT;
use crate::commands::OutputCommand;

const CHORD_BOUNCE_WINDOW: Duration = Duration::from_millis(220);
const CHORD_RELEASE_BOUNCE_WINDOW: Duration = Duration::from_millis(80);
const CHORD_HOLD_REPEAT_DELAY: Duration = Duration::from_millis(650);
const CHORD_HOLD_REPEAT_INTERVAL: Duration = Duration::from_millis(120);
const NAV_PRESS_BOUNCE_WINDOW: Duration = Duration::from_millis(85);
const NAV_RELEASE_BOUNCE_WINDOW: Duration = Duration::from_millis(40);
const NAV_HOLD_REPEAT_DELAY: Duration = Duration::from_millis(400);
const NAV_HOLD_REPEAT_INTERVAL: Duration = Duration::from_millis(65);
const CROSS_INTERFACE_DEDUP_WINDOW: Duration = Duration::from_millis(50);
const TOGGLE_DEBOUNCE_WINDOW: Duration = Duration::from_millis(180);
/// How long after forwarding CapsLock the compositor's LED may still show the
/// previous lock state. Matches the injector's confirmation window.
const CAPS_CONFIRM_GRACE: Duration = Duration::from_millis(150);
/// Idle poll timeout. Focus events wake the watcher immediately; this bounds
/// how long the event loop can take to notice the new shared focus snapshot.
const POLL_TIMEOUT_MS: i32 = 25;
/// Rescanning every keyboard node on every idle pass is wasteful at the shorter
/// poll timeout. One scan per 250ms still attaches a hotplugged keyboard fast.
const HOTPLUG_SCAN_INTERVAL: Duration = Duration::from_millis(250);
/// How long a game bypass survives without any focused-window answer before it
/// is dropped. Long enough to ride out a focus transition, short enough that a
/// closed game never leaves the IME dead.
const STALE_BYPASS_GRACE: Duration = Duration::from_millis(700);

struct DeviceState {
    key_state: evdev::AttributeSet<evdev::Key>,
    caps: bool,
    consumed_keys: HashSet<u16>,
    path: String,
    phys_id: Option<String>,
}

/// Compute aggregate held keys across sibling HID interfaces belonging to the
/// same physical keyboard (e.g. `input0` boot + modifiers and `input1` NKRO
/// bitmap without modifier bits on USB gaming keyboards).
fn effective_key_state(states: &[DeviceState], idx: usize) -> evdev::AttributeSet<evdev::Key> {
    let mut out = states[idx].key_state.clone();
    if let Some(ref pid) = states[idx].phys_id {
        for (j, st) in states.iter().enumerate() {
            if j != idx && st.phys_id.as_ref() == Some(pid) {
                for k in st.key_state.iter() {
                    out.insert(k);
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ChordAction {
    ForwardRaw(u16, i32),
    AtomicTap(u16),
    Drop,
}

#[derive(Debug, Default)]
struct ChordGuard {
    last_chord: Option<(u16, Instant)>,
    last_chord_release: Option<(u16, Instant)>,
    last_chord_repeat: Option<Instant>,
}

impl ChordGuard {
    fn handle_modifier_chord(
        &mut self,
        key: evdev::Key,
        value: i32,
        consumed_keys: &mut HashSet<u16>,
        now: Instant,
    ) -> (ChordAction, bool) {
        let keycode = key.code();
        if is_modifier_key(key) {
            return if value == 1 || value == 0 {
                (ChordAction::ForwardRaw(keycode, value), false)
            } else {
                (ChordAction::Drop, false)
            };
        }

        if value == 1 {
            if let Some((prev_code, prev_t)) = self.last_chord {
                if prev_code == keycode
                    && now.saturating_duration_since(prev_t) < CHORD_BOUNCE_WINDOW
                {
                    consumed_keys.insert(keycode);
                    return (ChordAction::Drop, false);
                }
            }
            if let Some((rel_code, rel_t)) = self.last_chord_release {
                if rel_code == keycode
                    && now.saturating_duration_since(rel_t) < CHORD_RELEASE_BOUNCE_WINDOW
                {
                    consumed_keys.insert(keycode);
                    return (ChordAction::Drop, false);
                }
            }
            self.last_chord = Some((keycode, now));
            self.last_chord_repeat = None;
            if key_to_char(key).is_some() {
                consumed_keys.insert(keycode);
                return (ChordAction::AtomicTap(keycode), true);
            }
            return (ChordAction::ForwardRaw(keycode, 1), true);
        }

        if value == 2 {
            if key_to_char(key).is_some() {
                // Never autorepeat one-shot clipboard/selection/save/window chords (1 press = 1 action)
                if matches!(
                    key,
                    evdev::Key::KEY_C
                        | evdev::Key::KEY_V
                        | evdev::Key::KEY_X
                        | evdev::Key::KEY_A
                        | evdev::Key::KEY_S
                        | evdev::Key::KEY_T
                        | evdev::Key::KEY_N
                        | evdev::Key::KEY_W
                        | evdev::Key::KEY_Q
                        | evdev::Key::KEY_P
                        | evdev::Key::KEY_F
                        | evdev::Key::KEY_R
                ) {
                    return (ChordAction::Drop, false);
                }
                if let Some((prev_code, prev_t)) = self.last_chord {
                    if prev_code == keycode
                        && now.saturating_duration_since(prev_t) >= CHORD_HOLD_REPEAT_DELAY
                    {
                        let can_repeat = self
                            .last_chord_repeat
                            .map(|rt| now.saturating_duration_since(rt) >= CHORD_HOLD_REPEAT_INTERVAL)
                            .unwrap_or(true);
                        if can_repeat {
                            self.last_chord_repeat = Some(now);
                            return (ChordAction::AtomicTap(keycode), false);
                        }
                    }
                }
                return (ChordAction::Drop, false);
            }
            if consumed_keys.contains(&keycode) {
                return (ChordAction::Drop, false);
            }
            return (ChordAction::ForwardRaw(keycode, 2), false);
        }

        let was_consumed = consumed_keys.remove(&keycode);
        if key_to_char(key).is_some() {
            self.last_chord_release = Some((keycode, now));
        }
        if was_consumed {
            (ChordAction::Drop, false)
        } else {
            (ChordAction::ForwardRaw(keycode, 0), false)
        }
    }

    fn is_post_chord_bounce(&self, keycode: u16, now: Instant) -> bool {
        let within_press = self
            .last_chord
            .map(|(c, t)| c == keycode && now.saturating_duration_since(t) < CHORD_BOUNCE_WINDOW)
            .unwrap_or(false);
        let within_release = self
            .last_chord_release
            .map(|(c, t)| {
                c == keycode && now.saturating_duration_since(t) < CHORD_RELEASE_BOUNCE_WINDOW
            })
            .unwrap_or(false);
        within_press || within_release
    }
}

/// Ensures arrow and navigation keys move strictly one character/step per press
/// without mechanical switch chatter or Wayland/compositor `250ms`/`40Hz` double-repeat.
#[derive(Debug, Default)]
struct NavGuard {
    active_hold: Option<(usize, u16, Instant)>,
    last_accepted_press: Option<(u16, Instant)>,
    last_release: Option<(u16, Instant)>,
    last_repeat: Option<Instant>,
}

impl NavGuard {
    fn handle_nav_key(
        &mut self,
        dev_idx: usize,
        key: evdev::Key,
        value: i32,
        consumed_keys: &mut HashSet<u16>,
        now: Instant,
    ) -> (ChordAction, bool) {
        let keycode = key.code();
        if value == 1 {
            if let Some((prev_code, prev_t)) = self.last_accepted_press {
                if prev_code == keycode
                    && now.saturating_duration_since(prev_t) < NAV_PRESS_BOUNCE_WINDOW
                {
                    consumed_keys.insert(keycode);
                    return (ChordAction::Drop, false);
                }
            }
            if let Some((rel_code, rel_t)) = self.last_release {
                if rel_code == keycode
                    && now.saturating_duration_since(rel_t) < NAV_RELEASE_BOUNCE_WINDOW
                {
                    consumed_keys.insert(keycode);
                    return (ChordAction::Drop, false);
                }
            }
            self.active_hold = Some((dev_idx, keycode, now));
            self.last_accepted_press = Some((keycode, now));
            self.last_repeat = None;
            consumed_keys.insert(keycode);
            return (ChordAction::AtomicTap(keycode), true);
        }

        if value == 2 {
            if !is_repeatable_navigation_key(key) {
                return (ChordAction::Drop, false);
            }
            if let Some((hold_dev, hold_code, press_t)) = self.active_hold {
                if hold_dev == dev_idx
                    && hold_code == keycode
                    && now.saturating_duration_since(press_t) >= NAV_HOLD_REPEAT_DELAY
                {
                    let can_repeat = self
                        .last_repeat
                        .map(|rt| now.saturating_duration_since(rt) >= NAV_HOLD_REPEAT_INTERVAL)
                        .unwrap_or(true);
                    if can_repeat {
                        self.last_repeat = Some(now);
                        return (ChordAction::AtomicTap(keycode), false);
                    }
                }
            }
            return (ChordAction::Drop, false);
        }

        let was_consumed = consumed_keys.remove(&keycode);
        if self
            .active_hold
            .map(|(d, c, _)| d == dev_idx && c == keycode)
            .unwrap_or(false)
        {
            self.active_hold = None;
            self.last_repeat = None;
            self.last_release = Some((keycode, now));
        } else if self
            .last_release
            .map(|(c, t)| c == keycode && now.saturating_duration_since(t) < Duration::from_millis(120))
            .unwrap_or(false)
        {
            self.last_release = Some((keycode, now));
        }

        if was_consumed {
            (ChordAction::Drop, false)
        } else {
            (ChordAction::ForwardRaw(keycode, 0), false)
        }
    }
}

#[derive(Debug, Default)]
struct CrossInterfaceDedup {
    recent_press: HashMap<(String, u16), (String, Instant)>,
}

impl CrossInterfaceDedup {
    fn should_drop(
        &mut self,
        phys_id: Option<&str>,
        dev_path: &str,
        keycode: u16,
        now: Instant,
    ) -> bool {
        let Some(pid) = phys_id else {
            return false;
        };
        let key = (pid.to_string(), keycode);
        if let Some((prev_path, prev_t)) = self.recent_press.get(&key) {
            if prev_path != dev_path
                && now.saturating_duration_since(*prev_t) < CROSS_INTERFACE_DEDUP_WINDOW
            {
                return true;
            }
        }
        self.recent_press.insert(key, (dev_path.to_string(), now));
        false
    }
}

/// Pick the lock state the daemon should start in. In grabbed mode the
/// compositor only sees the injection keyboard, whose fresh uinput state is
/// authoritative; the physical keyboard LEDs can hold a stale pre-grab state.
fn initial_caps_lock(grabbed: bool, injector_caps: Option<bool>, physical_caps: bool) -> bool {
    if grabbed {
        injector_caps.unwrap_or(false)
    } else {
        physical_caps
    }
}

/// Return the newly confirmed lock state when it differs from the mirrored one.
fn reconcile_caps_lock(current: bool, confirmed: Option<bool>) -> Option<bool> {
    confirmed.filter(|c| *c != current)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureAction {
    None,
    Detach,
    Attach,
}

/// Decide whether the physical keyboards should leave or rejoin Vietc's grab.
/// Only games hand the keyboards back; other bypassed apps keep the old path.
fn capture_action(grab_configured: bool, game_bypassed: bool, detached: bool) -> CaptureAction {
    if !grab_configured {
        CaptureAction::None
    } else if game_bypassed && !detached {
        CaptureAction::Detach
    } else if !game_bypassed && detached {
        CaptureAction::Attach
    } else {
        CaptureAction::None
    }
}

/// Give the physical keyboards back to the compositor for native game input.
/// Keys Vietc forwarded and still holds on uinput are released first so the
/// virtual keyboard cannot keep a movement or modifier key stuck.
fn detach_keyboards(
    devices: &mut Vec<(evdev::Device, String)>,
    device_states: &mut Vec<DeviceState>,
    known_paths: &mut HashSet<String>,
    injector: &dyn KeyInjector,
) {
    let _ = injector.release_held_keys();
    for (mut dev, _) in devices.drain(..) {
        let _ = dev.ungrab();
    }
    device_states.clear();
    // Re-discover from scratch when the game ends: devices may have been
    // plugged or unplugged while the compositor owned them.
    known_paths.clear();
}

/// Take the physical keyboards back after a game. Returns the confirmed
/// CapsLock state, or `None` when a key is still held or nothing could be
/// grabbed and the caller should retry.
fn attach_keyboards(
    devices: &mut Vec<(evdev::Device, String)>,
    device_states: &mut Vec<DeviceState>,
    known_paths: &mut HashSet<String>,
    injector: &dyn KeyInjector,
    caps_lock: bool,
) -> Option<bool> {
    let new_devs = discover_new_keyboards(&HashSet::new());
    if new_devs.is_empty() {
        return None;
    }

    // Check before grabbing: a key held across the game boundary must be
    // released before the app sees it, otherwise the release arrives without a
    // matching press. Checking first avoids repeatedly grabbing and dropping
    // the devices while the user still holds a key.
    let key_held = |dev: &evdev::Device| {
        dev.get_key_state()
            .map(|keys| keys.iter().next().is_some())
            .unwrap_or(false)
    };
    if new_devs.iter().any(|(dev, _)| key_held(dev)) {
        return None;
    }

    let desired_caps = new_devs.iter().any(|(dev, _)| is_caps_lock_on(dev));
    let mut grabbed = Vec::new();
    let mut any_key_held = false;

    for (mut dev, name) in new_devs {
        if dev.grab().is_err() {
            continue;
        }
        // Re-check after grabbing to close the race with a key pressed during
        // the handoff.
        if key_held(&dev) {
            any_key_held = true;
            let _ = dev.ungrab();
            continue;
        }
        let path = dev_path_of(&name);
        known_paths.insert(path.clone());
        let phys_id = crate::device::get_device_phys_id(std::path::Path::new(&path));
        grabbed.push((dev, name, path, phys_id));
    }

    if any_key_held || grabbed.is_empty() {
        for (mut dev, _, _, _) in grabbed {
            let _ = dev.ungrab();
        }
        known_paths.clear();
        return None;
    }

    // The compositor may have changed its per-keyboard lock while the game had
    // the physical keyboards. The uinput device did not follow those presses,
    // so move its own lock to the physical state before typing resumes.
    if desired_caps != caps_lock {
        injector.send_key_event(58, 1);
        injector.send_key_event(58, 0);
    }

    for (dev, name, path, phys_id) in grabbed {
        log_info(&format!("[vietc] Re-grabbed keyboard: {}", name));
        devices.push((dev, name));
        device_states.push(DeviceState {
            key_state: evdev::AttributeSet::new(),
            caps: desired_caps,
            consumed_keys: HashSet::new(),
            path,
            phys_id,
        });
    }
    Some(desired_caps)
}

pub fn run_with_evdev(
    devices: &mut Vec<(evdev::Device, String)>,
    daemon: &mut Daemon,
    shared_active_window: Arc<Mutex<String>>,
    shared_window_class: Arc<Mutex<String>>,
    shared_window_pid: Arc<Mutex<u32>>,
    config_changed: Arc<std::sync::atomic::AtomicBool>,
    status_changed: Arc<std::sync::atomic::AtomicBool>,
    _engine_enabled: Arc<std::sync::atomic::AtomicBool>,
    display: display::DisplayServer,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut injector = create_injector(display)?;

    // Resolve the per-app output method once per focus. `apply_output_method`
    // logs a single "smooth unsupported" warning when needed and falls back to
    // `Default`, so typing keeps working.
    {
        let class = shared_window_class.lock().unwrap().clone();
        apply_output_method(&*injector, &daemon.config, &class);
    }

    let mut any_grabbed = false;
    if daemon.grab_enabled && !devices.is_empty() {
        for (idx, (dev, _name)) in devices.iter_mut().enumerate() {
            match dev.grab() {
                Ok(()) => {
                    any_grabbed = true;
                    log_info(&format!("[vietc] Grabbed keyboard device #{}", idx));
                }
                Err(e) => {
                    log_info(&format!(
                        "[vietc] Could not grab keyboard #{}: {} (run as root for grab)",
                        idx, e
                    ));
                }
            }
        }
        if any_grabbed {
            log_info("[vietc] All available keyboards grabbed — race condition eliminated");
        } else {
            log_info("[vietc] Falling back to non-grabbing mode (may have race)");
        }
    } else if !daemon.grab_enabled {
        log_info("[vietc] Keyboard grab disabled (config grab = false)");
        log_info("[vietc] Set grab = true in vietc.toml to enable (needs root)");
    }
    let grab_configured = any_grabbed;
    let mut grabbed = any_grabbed;

    // Track currently opened device paths so newly connected keyboards can be hotplugged without duplicates
    let mut known_paths: HashSet<String> = HashSet::new();
    for (_, n) in devices.iter() {
        known_paths.insert(dev_path_of(n));
    }

    if !grabbed {
        if unsafe { libc::geteuid() } != 0 {
            log_info("[vietc] WARNING: not running as root — keyboard grab unavailable");
            log_info("[vietc] WARNING: non-grabbed mode has race conditions with fast typing");
            log_info("[vietc] WARNING: run with sudo, or setcap cap_sys_admin+ep on the binary");
        }
        #[cfg(feature = "x11")]
        if display != DisplayServer::Wayland {
            if let Ok(x11_inj) = vietc_protocol::x11_inject::X11Injector::new() {
                injector = Box::new(x11_inj);
                log_info("[vietc] Non-grabbed: using X11 injection (faster than uinput)");
            }
        }
    }

    let physical_caps = devices
        .iter()
        .any(|(d, _)| is_caps_lock_on(d));
    let mut caps_lock =
        initial_caps_lock(grabbed, injector.caps_lock_state(), physical_caps);
    let mut device_states: Vec<DeviceState> = devices
        .iter()
        .map(|(d, n)| {
            let path = dev_path_of(n);
            let phys_id = crate::device::get_device_phys_id(std::path::Path::new(&path));
            DeviceState {
                key_state: evdev::AttributeSet::new(),
                caps: if grabbed { caps_lock } else { is_caps_lock_on(d) },
                consumed_keys: HashSet::new(),
                path,
                phys_id,
            }
        })
        .collect();

    let mut dedup = crate::key_dedup::DedupState::new();
    let mut chord_guard = ChordGuard::default();
    let mut nav_guard = NavGuard::default();
    let mut cross_dedup = CrossInterfaceDedup::default();
    let mut modifier_toggle = ModifierToggle::new(&daemon.config.toggle_key);
    let mut last_caps_press: Option<Instant> = None;
    let mut game_detached = false;
    let mut next_attach_retry = Instant::now();
    let mut last_toggle_time: Option<Instant> = None;
    let mut last_active_window = String::new();
    let mut last_window_class = String::new();
    let mut password_check_counter: u32 = 0;
    let mut last_key_time = Instant::now();
    let mut last_hotplug_scan = Instant::now();
    let mut stale_bypass_since: Option<Instant> = None;

    log_info("[vietc] Event loop started");

    // Cache debug flag to avoid reloading config every keystroke
    let mut debug_logging = daemon.config.debug;

    loop {
        if SIGNAL_EXIT.load(Ordering::SeqCst) {
            let _ = injector.release_held_keys();
            if grabbed && !devices.is_empty() {
                for (dev, _name) in devices.iter_mut() {
                    let _ = dev.ungrab();
                }
                log_info("[vietc] Signal received — keyboard grab released");
            }
            log_info("[vietc] Exiting on signal");
            return Ok(());
        }

        // Poll ALL devices simultaneously
        let mut pfds: Vec<libc::pollfd> = devices
            .iter()
            .map(|(d, _)| libc::pollfd {
                fd: d.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();

        let poll_ret = unsafe {
            libc::poll(
                pfds.as_mut_ptr(),
                pfds.len() as libc::nfds_t,
                POLL_TIMEOUT_MS,
            )
        };
        if poll_ret < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            log_info(&format!(
                "[vietc] poll error on evdev fd: {:?} — exiting",
                err
            ));
            return Err(err.into());
        }

        // Read the focused window on every pass, not only on an idle timeout.
        // The bypass check that follows every keystroke reads a cached app, so
        // when this only ran on timeouts, a stream of keys kept the old class
        // alive: leaving a game or an excluded window left the IME bypassed
        // until the user stopped typing.
        {
            let class = shared_window_class.lock().unwrap().clone();
            let id = shared_active_window.lock().unwrap().clone();
            let pid = *shared_window_pid.lock().unwrap();
            let id_changed = !id.is_empty() && id != last_active_window;
            let class_changed = !class.is_empty() && class != last_window_class;
            if id_changed || class_changed {
                if id_changed {
                    last_active_window = id;
                }
                if !class.is_empty() {
                    last_window_class = class.clone();
                }
                // A window switch must never carry a half-typed word into the
                // next app; the keystroke path resets for the same reason.
                daemon.engine.reset();
                daemon.replay_reset();
                if daemon.config.app_state.enabled && !class.is_empty() {
                    let pid = (pid > 0).then_some(pid);
                    daemon.check_app_change_with_pid(class, pid);
                }
            }

            // A blank compositor answer (focus in transition, layer shell) must
            // not pin a game bypass forever: that is the IME staying dead after
            // leaving a game. Bounded grace, then trust "no window".
            if pid == 0 && daemon.is_current_app_bypassed() {
                let now = Instant::now();
                let since = *stale_bypass_since.get_or_insert(now);
                if now.saturating_duration_since(since) > STALE_BYPASS_GRACE {
                    daemon.app_state.clear_game_bypass();
                    stale_bypass_since = None;
                }
            } else {
                stale_bypass_since = None;
            }
        }

        // Check for status changes instantly. This now runs on idle passes too:
        // a tray toggle or config edit must apply even while the daemon is
        // detached from the keyboards during a game.
        if status_changed.load(Ordering::SeqCst) {
            daemon.sync_status_file();
            status_changed.store(false, Ordering::SeqCst);
        }

        // Check for config reload instantly
        if config_changed.load(Ordering::SeqCst) {
            daemon.reload_config();
            config_changed.store(false, Ordering::SeqCst);
            debug_logging = daemon.config.debug;
            // A reload may change toggle_key; start observing from scratch so a
            // half-pressed chord from before the reload never fires.
            modifier_toggle = ModifierToggle::new(&daemon.config.toggle_key);
        }

        // Game focus hands the physical keyboards back to the compositor, so
        // game key events no longer pass through this daemon or uinput at all.
        match capture_action(grab_configured, daemon.is_game_bypassed(), game_detached) {
            CaptureAction::Detach => {
                detach_keyboards(devices, &mut device_states, &mut known_paths, &*injector);
                grabbed = false;
                game_detached = true;
                daemon.engine.reset();
                daemon.replay_reset();
                log_info("[vietc] Game focused — keyboards detached for native input");
                continue;
            }
            CaptureAction::Attach => {
                let now = Instant::now();
                if now >= next_attach_retry {
                    match attach_keyboards(
                        devices,
                        &mut device_states,
                        &mut known_paths,
                        &*injector,
                        caps_lock,
                    ) {
                        Some(confirmed) => {
                            if confirmed != caps_lock {
                                last_caps_press = Some(now);
                            }
                            caps_lock = confirmed;
                            grabbed = true;
                            game_detached = false;
                            daemon.engine.reset();
                            daemon.replay_reset();
                            dedup.reset();
                            chord_guard = ChordGuard::default();
                            nav_guard = NavGuard::default();
                            cross_dedup = CrossInterfaceDedup::default();
                            modifier_toggle = ModifierToggle::new(&daemon.config.toggle_key);
                            last_key_time = Instant::now();
                            log_info("[vietc] Game ended — keyboards re-grabbed");
                        }
                        None => {
                            // A key held across the game boundary must be
                            // released before the app sees a matching press.
                            next_attach_retry = now + Duration::from_millis(100);
                        }
                    }
                }
                continue;
            }
            CaptureAction::None => {}
        }

        if poll_ret == 0 {
            // Hotplug: dynamically attach keyboards connected after startup.
            // While detached the compositor owns every keyboard; discovery
            // runs again on reattach.
            let now = Instant::now();
            if !game_detached
                && now.saturating_duration_since(last_hotplug_scan) >= HOTPLUG_SCAN_INTERVAL
            {
                last_hotplug_scan = now;
                let new_devs = discover_new_keyboards(&known_paths);
                for (mut dev, name) in new_devs {
                    let path = dev_path_of(&name);
                    known_paths.insert(path.clone());
                    if daemon.grab_enabled {
                        if dev.grab().is_ok() {
                            log_info(&format!("[vietc] Hotplug grabbed keyboard: {}", name));
                        }
                    }
                    let caps = if grabbed {
                        caps_lock
                    } else {
                        is_caps_lock_on(&dev)
                    };
                    let phys_id = crate::device::get_device_phys_id(std::path::Path::new(&path));
                    log_info(&format!("[vietc] Hotplug connected keyboard: {}", name));
                    devices.push((dev, name.clone()));
                    device_states.push(DeviceState {
                        key_state: evdev::AttributeSet::new(),
                        caps,
                        consumed_keys: HashSet::new(),
                        path,
                        phys_id,
                    });
                }
            }
            continue;
        }

        // Process events from whichever device(s) have data ready
        let mut dead: Vec<usize> = Vec::new();
        for (i, pfd) in pfds.iter().enumerate() {
            if fd_is_gone(pfd.revents) {
                // An unplugged keyboard keeps its fd, and poll reports it hung
                // up on every pass from then on: left in the set it makes poll
                // return immediately, which burns a core and starves the idle
                // branch (no hotplug, no focus refresh, IME stuck bypassed).
                dead.push(i);
                continue;
            }
            if (pfd.revents & libc::POLLIN) == 0 {
                continue;
            }

            let (ref mut device, ref _name) = devices[i];

            let event_list = match device.fetch_events() {
                Ok(events) => events.collect::<Vec<_>>(),
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    log_info(&format!(
                        "[vietc] fetch_events error on device {}: {:?} — removing device",
                        i, e
                    ));
                    dead.push(i);
                    continue;
                }
            };

            for event in event_list {
                if event.event_type() != evdev::EventType::KEY {
                    continue;
                }
                let keycode = event.code();
                let value = event.value();
                let key = evdev::Key(keycode);
                let now = Instant::now();

                // Update key state dynamically on this HID endpoint
                if value == 1 {
                    device_states[i].key_state.insert(key);
                } else if value == 0 {
                    device_states[i].key_state.remove(key);
                }

                // Drop duplicate key press echoed across a sibling HID interface of the same physical keyboard
                if value == 1
                    && cross_dedup.should_drop(
                        device_states[i].phys_id.as_deref(),
                        &device_states[i].path,
                        keycode,
                        now,
                    )
                {
                    if debug_logging {
                        log_info(&format!(
                            "[vietc] cross-interface dedup dropped keycode {} on {}",
                            keycode, device_states[i].path
                        ));
                    }
                    device_states[i].consumed_keys.insert(keycode);
                    continue;
                }

                // Reconcile with the lock state the compositor confirmed on our
                // injection keyboard's LED. Skipped right after a CapsLock
                // press we forwarded because the compositor may not have
                // processed it yet.
                if grabbed
                    && last_caps_press
                        .map_or(true, |t| now.saturating_duration_since(t) > CAPS_CONFIRM_GRACE)
                {
                    if let Some(confirmed) =
                        reconcile_caps_lock(caps_lock, injector.caps_lock_state())
                    {
                        caps_lock = confirmed;
                        for state in device_states.iter_mut() {
                            state.caps = caps_lock;
                        }
                        log_info(&format!(
                            "[vietc] CapsLock state synced → {}",
                            if confirmed { "on" } else { "off" }
                        ));
                    }
                }

                // CapsLock is a lock key. The compositor only ever sees our
                // injected copy, and wlroots keeps that lock per keyboard
                // device, so the copy locks the injection device while this
                // daemon's own case state must follow too — otherwise a letter
                // gets its case flipped twice. Mirror the toggle here; the
                // injector compensates for the device lock separately.
                //
                // When CapsLock is itself the IME toggle key the press is
                // swallowed below and never forwarded, so nothing locks: do not
                // mirror it there.
                if value == 1
                    && key == evdev::Key::KEY_CAPSLOCK
                    && !daemon.config.toggle_key.eq_ignore_ascii_case("capslock")
                {
                    if grabbed {
                        caps_lock = !caps_lock;
                        last_caps_press = Some(now);
                        for state in device_states.iter_mut() {
                            state.caps = caps_lock;
                        }
                    } else {
                        for state in device_states.iter_mut() {
                            state.caps = !state.caps;
                        }
                    }
                    log_info(&format!(
                        "[vietc] CapsLock toggled → {}",
                        if device_states[i].caps { "on" } else { "off" }
                    ));
                }

                let eff_key_state = effective_key_state(&device_states, i);

                // Completely bypass all IME processing for terminal emulators, IDE terminals, and games
                if daemon.is_current_app_bypassed() {
                    // Chord bookkeeping has to survive the bypass: the user can
                    // press a key before focusing a game and release it inside,
                    // and a missed release would keep every later Ctrl+Shift
                    // cancelled. A chord that straddles the boundary never fires.
                    chord_hotkey(&mut modifier_toggle, key, value, true);
                    if grabbed {
                        if value == 0 && device_states[i].consumed_keys.remove(&keycode) {
                            continue;
                        }
                        injector.send_key_event(keycode, value);
                    }
                    continue;
                }

                // Modifier-only chord hotkeys (toggle_key = shift|ctrl|alt):
                // observe every key — the toggle fires on the first release of
                // the chord keys, only when no other key was pressed while they
                // were held. The chord keys themselves are never consumed here:
                // they flow through the normal modifier/navigation paths below,
                // so Ctrl+Shift+… shortcuts keep reaching the compositor.
                if chord_hotkey(&mut modifier_toggle, key, value, false) {
                    daemon.toggle_method();
                }

                if !modifier_toggle.enabled() {
                    // Space/CapsLock toggle: only the non-modifier completing key
                    // may trigger/consume; Ctrl arriving after Space/CapsLock is
                    // forwarded untouched (e.g. Ctrl+Space with Space first).
                    if value == 1
                        && !is_modifier_key(key)
                        && is_toggle_key(key, &daemon.config.toggle_key)
                        && is_toggle_combination_state(&eff_key_state, &daemon.config.toggle_key)
                    {
                        device_states[i].consumed_keys.insert(keycode);
                        let debounced = last_toggle_time
                            .map(|t| now.saturating_duration_since(t) < TOGGLE_DEBOUNCE_WINDOW)
                            .unwrap_or(false);
                        if !debounced {
                            last_toggle_time = Some(now);
                            daemon.toggle_method();
                        }
                        continue;
                    }
                }

                if value == 1 && daemon.config.deduplicate_keys {
                    let dedupable = keycode < 256 && !is_modifier_key(key);
                    if dedup.observe(
                        keycode as u32,
                        dedupable,
                        keycode == 57,
                        daemon.config.deduplicate_two_back,
                        daemon.config.deduplicate_window_ms,
                        now,
                    ) {
                        if debug_logging {
                            log_info(&format!(
                                "[vietc] dedup dropped keycode {} (window {}ms)",
                                keycode, daemon.config.deduplicate_window_ms
                            ));
                        }
                        device_states[i].consumed_keys.insert(keycode);
                        continue;
                    }
                }

                if !grabbed {
                    if value != 1 {
                        continue;
                    }
                    if is_modifier_pressed(&eff_key_state) || is_navigation_key(key) {
                        daemon.engine.reset();
                        daemon.replay_reset();
                        continue;
                    }
                    if !daemon.engine.is_enabled() {
                        continue;
                    }
                    if let Some(ch) = key_to_char(key) {
                        // Same case rule as the grabbed path: in a non-grabbed
                        // session the app already sees the physical keystroke
                        // with its own lock, so the engine buffer has to match
                        // the screen or a replacement would flip the case.
                        let shift = is_modifier_held_shift(&eff_key_state);
                        let ch = apply_case(ch, shift, device_states[i].caps);
                        let buf_before = daemon.engine.buffer();
                        let mut commands = daemon.process_key(ch);
                        if commands.is_empty()
                            && daemon.engine.is_enabled()
                            && is_vn_control_key(daemon.app_state.effective_method(), ch)
                        {
                            let buf_after = daemon.engine.buffer();
                            if buf_after != buf_before && !buf_before.is_empty() {
                                let len = buf_before.chars().count();
                                commands.push(OutputCommand::Backspace(len + 1));
                                commands.push(OutputCommand::Type(buf_after));
                            }
                        }
                        // Non-grabbed fix: the VNI/Telex control key character reached
                        // the app directly. Add 1 extra backspace to remove it.
                        if !commands.is_empty()
                            && is_vn_control_key(daemon.app_state.effective_method(), ch)
                        {
                            for cmd in &mut commands {
                                if let OutputCommand::Backspace(ref mut n) = cmd {
                                    *n += 1;
                                }
                            }
                            log_info(&format!(
                                "[vietc] non-grabbed: ch='{}' adjusted backspace+1",
                                ch.escape_default()
                            ));
                        }
                        if !commands.is_empty() {
                            log_info(&format!(
                                "[vietc] non-grabbed inject: ch='{}' cmds={:?}",
                                ch.escape_default(),
                                commands
                            ));
                            // Resolve the output method once per replacement from the
                            // app captured before injecting, then execute.
                            let active_window_class = shared_window_class.lock().unwrap().clone();
                            apply_output_method(&*injector, &daemon.config, &active_window_class);
                            execute_commands(&*injector, &commands);
                        }
                    }
                } else {
                    if is_navigation_key(key) {
                        let (action, reset_engine) = nav_guard.handle_nav_key(
                            i,
                            key,
                            value,
                            &mut device_states[i].consumed_keys,
                            now,
                        );
                        if reset_engine {
                            daemon.engine.reset();
                            daemon.replay_reset();
                            dedup.reset();
                        }
                        match action {
                            ChordAction::ForwardRaw(code, val) => {
                                injector.send_key_event(code, val);
                            }
                            ChordAction::AtomicTap(code) => {
                                injector.send_key_event(code, 1);
                                injector.send_key_event(code, 0);
                            }
                            ChordAction::Drop => {}
                        }
                        continue;
                    }

                    if is_modifier_pressed(&eff_key_state) {
                        let (action, reset_engine) = chord_guard.handle_modifier_chord(
                            key,
                            value,
                            &mut device_states[i].consumed_keys,
                            now,
                        );
                        if reset_engine {
                            daemon.engine.reset();
                            daemon.replay_reset();
                            dedup.reset();
                        }
                        match action {
                            ChordAction::ForwardRaw(code, val) => {
                                injector.send_key_event(code, val);
                            }
                            ChordAction::AtomicTap(code) => {
                                injector.send_key_event(code, 1);
                                injector.send_key_event(code, 0);
                            }
                            ChordAction::Drop => {}
                        }
                        continue;
                    }

                    // Guard against switch bounce on key-up right after a modifier chord
                    // (e.g. releasing Ctrl slightly before C/V in Ctrl+C / Ctrl+V)
                    if value == 1 && chord_guard.is_post_chord_bounce(keycode, now) {
                        if debug_logging {
                            log_info(&format!(
                                "[vietc] dropped post-chord bounce keycode {}",
                                keycode
                            ));
                        }
                        device_states[i].consumed_keys.insert(keycode);
                        continue;
                    }

                    // Engine disabled in grabbed mode: forward printable keys as
                    // atomic taps so no key can ever stick down in the compositor
                    if !daemon.engine.is_enabled() {
                        if key_to_char(key).is_some() {
                            if value == 1 || value == 2 {
                                device_states[i].consumed_keys.insert(keycode);
                                injector.send_key_event(keycode, 1);
                                injector.send_key_event(keycode, 0);
                            } else if value == 0 {
                                device_states[i].consumed_keys.remove(&keycode);
                            }
                        } else if (value == 0 || value == 2)
                            && device_states[i].consumed_keys.contains(&keycode)
                        {
                            if value == 0 {
                                device_states[i].consumed_keys.remove(&keycode);
                            }
                        } else {
                            injector.send_key_event(keycode, value);
                        }
                        continue;
                    }

                    if key == evdev::Key::KEY_BACKSPACE {
                        if value == 1 || value == 2 {
                            daemon.engine.process_key('\x08');
                            injector.send_key_event(14, 1);
                            injector.send_key_event(14, 0);
                        }
                        device_states[i].consumed_keys.insert(keycode);
                        continue;
                    }

                    if value == 1 {
                        if debug_logging {
                            log_info(&format!(
                                "[vietc] grabbed key: code={} ch='{}' buf='{}' enabled={}",
                                keycode,
                                key_to_char(key).map(|c| c.escape_default().to_string()).unwrap_or_default(),
                                daemon.engine.buffer().escape_default(),
                                daemon.engine.is_enabled(),
                            ));
                        }
                        device_states[i].consumed_keys.remove(&keycode);
                        if let Some(mut ch) = key_to_char(key) {
                            let gap = last_key_time.elapsed();
                            last_key_time = now;

                            let active_window_id = shared_active_window.lock().unwrap().clone();
                            let active_window_class = shared_window_class.lock().unwrap().clone();
                            let mut new_window = None;

                            if !active_window_id.is_empty() && active_window_id != last_active_window {
                                new_window = Some(active_window_id.clone());
                            } else if !active_window_class.is_empty()
                                && active_window_class != last_window_class
                            {
                                new_window = Some(active_window_class.clone());
                            }

                            if let Some(id) = new_window {
                                log_info(&format!(
                                    "[vietc] Window changed: '{}' -> '{}' (gap={:?})",
                                    last_active_window, id, gap
                                ));
                                last_active_window = id.clone();
                                if !active_window_class.is_empty() {
                                    last_window_class = active_window_class.clone();
                                }
                                daemon.engine.reset();
                                daemon.replay_reset();

                                if daemon.config.app_state.enabled {
                                    let class = shared_window_class.lock().unwrap().clone();
                                    let class = if class.is_empty() {
                                        crate::app_state::get_focused_window_class().unwrap_or_default()
                                    } else {
                                        class
                                    };
                                    injector.set_active_window(&class);
                                    let pid = *shared_window_pid.lock().unwrap();
                                    let pid = (pid > 0).then_some(pid);
                                    daemon.check_app_change_with_pid(class, pid);
                                }

                                if daemon.config.password_detection.enabled {
                                    let is_pw = daemon.app_state.check_password_field();
                                    if is_pw && daemon.engine.is_enabled() {
                                        daemon.engine.set_enabled(false);
                                        daemon.engine.reset();
                                        daemon.replay_reset();
                                        daemon.write_status();
                                    }
                                }
                            } else if daemon.config.app_state.enabled {
                                let class = shared_window_class.lock().unwrap().clone();
                                if !class.is_empty() {
                                    injector.set_active_window(&class);
                                }
                            }

                            if daemon.config.password_detection.enabled {
                                password_check_counter += 1;
                                if password_check_counter >= 30 {
                                    password_check_counter = 0;
                                    let is_pw = daemon.app_state.check_password_field();
                                    let currently_enabled = daemon.engine.is_enabled();
                                    if is_pw && currently_enabled {
                                        daemon.engine.set_enabled(false);
                                        daemon.engine.reset();
                                        daemon.replay_reset();
                                        daemon.write_status();
                                        log_info("[vietc] Password field detected (periodic) — engine disabled");
                                    } else if !is_pw && !currently_enabled {
                                        if daemon.app_state.get_default_state() {
                                            daemon.engine.set_enabled(true);
                                            daemon.engine.reset();
                                            daemon.replay_reset();
                                            daemon.write_status();
                                        }
                                    }
                                }
                            }

                            // Read CapsLock live: a CapsLock press may have been
                            // handled earlier in this same event batch.
                            let shift = is_modifier_held_shift(&eff_key_state);
                            ch = apply_case(ch, shift, device_states[i].caps);
                            let buf_before = daemon.engine.buffer().chars().count();
                            let commands = daemon.process_key(ch);
                            if !commands.is_empty() {
                                if debug_logging {
                                    log_info(&format!(
                                        "[vietc] grabbed inject: ch='{}' cmds={:?}",
                                        ch.escape_default(),
                                        commands,
                                    ));
                                }
                                device_states[i].consumed_keys.insert(keycode);
                                // Temporarily release Shift on uinput during Backspace + Unicode replacement
                                // so Shift+BackSpace or shifted wtype keymap never corrupts output.
                                let lshift = eff_key_state.contains(evdev::Key::KEY_LEFTSHIFT);
                                let rshift = eff_key_state.contains(evdev::Key::KEY_RIGHTSHIFT);
                                if lshift {
                                    injector.send_key_event(42, 0);
                                }
                                if rshift {
                                    injector.send_key_event(54, 0);
                                }
                                // Resolve the output method once per replacement from
                                // the app captured before injecting, then execute.
                                apply_output_method(
                                    &*injector,
                                    &daemon.config,
                                    &active_window_class,
                                );
                                execute_commands(&*injector, &commands);
                                if lshift {
                                    injector.send_key_event(42, 1);
                                }
                                if rshift {
                                    injector.send_key_event(54, 1);
                                }
                                if is_flush_char(ch) && daemon.engine.is_enabled() {
                                    injector.send_key_event(keycode, 1);
                                    injector.send_key_event(keycode, 0);
                                }
                            } else if daemon.engine.is_enabled()
                                && is_vn_control_key(daemon.app_state.effective_method(), ch)
                                && daemon.engine.buffer().chars().count() <= buf_before
                            {
                                if debug_logging {
                                    log_info(&format!(
                                        "[vietc] grabbed consumed: ch='{}' (control key, no screen change)",
                                        ch.escape_default(),
                                    ));
                                }
                                device_states[i].consumed_keys.insert(keycode);
                            } else {
                                if debug_logging {
                                    log_info(&format!(
                                        "[vietc] grabbed forward: ch='{}' (no commands)",
                                        ch.escape_default(),
                                    ));
                                }
                                // Send atomic tap (down + up) so printable keys are never left
                                // held down on uinput during fast rollover or Wayland key-repeat
                                device_states[i].consumed_keys.insert(keycode);
                                injector.send_key_event(keycode, 1);
                                injector.send_key_event(keycode, 0);
                            }
                        } else {
                            injector.send_key_event(keycode, 1);
                        }
                    } else if value == 2 {
                        if let Some(ch) = key_to_char(key) {
                            // Allow intentional key-hold repeat for flush/navigation chars (Space, Enter, '-', '=', '.')
                            if is_flush_char(ch) {
                                daemon.engine.reset();
                                injector.send_key_event(keycode, 1);
                                injector.send_key_event(keycode, 0);
                            }
                            continue;
                        }
                        if device_states[i].consumed_keys.contains(&keycode) {
                            continue;
                        }
                        injector.send_key_event(keycode, 2);
                    } else if value == 0 {
                        if device_states[i].consumed_keys.remove(&keycode) {
                            continue;
                        }
                        injector.send_key_event(keycode, 0);
                    }
                }
            }
        }

        // Remove any devices that errored out (e.g. a uinput virtual keyboard
        // like vietc-vk was closed) so we don't crash the whole daemon.
        if !dead.is_empty() {
            dead.sort_unstable();
            dead.dedup();
            for &d in dead.iter().rev() {
                let name = devices[d].1.clone();
                devices.remove(d);
                device_states.remove(d);
                let path = dev_path_of(&name);
                known_paths.remove(&path);
                log_info(&format!("[vietc] Device disconnected/removed: {}", name));
            }
            // The device that held a modifier chord is gone; its releases will
            // never arrive, so clear the candidate to avoid a stuck toggle.
            modifier_toggle.reset();
        }
    }
}

/// Feed one key event to the chord hotkey. In a bypassed window (game or
/// excluded app) the event is recorded but never fires a toggle: a chord that
/// touches the bypassed window did not happen in the app the user is typing
/// in. Recording still matters — a key pressed before the switch and released
/// after it would otherwise stay held for the rest of the session, and every
/// later chord would be refused.
fn chord_hotkey(
    toggle: &mut ModifierToggle,
    key: evdev::Key,
    value: i32,
    bypassed: bool,
) -> bool {
    if bypassed {
        if value == 1 || value == 0 {
            toggle.track(key, value);
        }
        return false;
    }
    toggle.observe(key, value)
}

/// True when poll reports the fd as gone: the device behind it was unplugged
/// (or the fd closed elsewhere) and no data is waiting. Such a fd must leave the
/// poll set — polling it again returns at once for ever.
fn fd_is_gone(revents: i16) -> bool {
    revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
        && revents & libc::POLLIN == 0
}

/// Extract the device path (the part before " (") from a device label of the
/// form `"<path> (<name>)"` produced by `open_keyboard_devices`.
fn dev_path_of(label: &str) -> String {
    label.split(" (").next().unwrap_or(label).to_string()
}

/// Discover keyboard devices present in /dev/input that are not already known.
/// Used for hotplug so newly connected keyboards (USB/wireless/virtual) are attached dynamically.
fn discover_new_keyboards(existing_paths: &HashSet<String>) -> Vec<(evdev::Device, String)> {
    let mut out = Vec::new();
    let mut added_paths = HashSet::new();

    // 1. Scan /dev/input/by-path/*-event-kbd
    let by_path = std::path::Path::new("/dev/input/by-path");
    if by_path.exists() {
        if let Ok(rd) = fs::read_dir(by_path) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with("-event-kbd") {
                    if let Ok(real_path) = fs::canonicalize(entry.path()) {
                        let p = real_path.to_string_lossy().to_string();
                        if existing_paths.contains(&p) || !added_paths.insert(p) {
                            continue;
                        }
                        if let Ok(device) = evdev::Device::open(&real_path) {
                            let dev_name = device.name().unwrap_or("unknown").to_string();
                            if crate::device::is_valid_keyboard(&device) {
                                out.push((device, format!("{} ({})", real_path.display(), dev_name)));
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Scan /dev/input/by-id/*-event-kbd
    let by_id = std::path::Path::new("/dev/input/by-id");
    if by_id.exists() {
        if let Ok(rd) = fs::read_dir(by_id) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.ends_with("-event-kbd") {
                    if let Ok(real_path) = fs::canonicalize(entry.path()) {
                        let p = real_path.to_string_lossy().to_string();
                        if existing_paths.contains(&p) || !added_paths.insert(p) {
                            continue;
                        }
                        if let Ok(device) = evdev::Device::open(&real_path) {
                            let dev_name = device.name().unwrap_or("unknown").to_string();
                            if crate::device::is_valid_keyboard(&device) {
                                out.push((device, format!("{} ({})", real_path.display(), dev_name)));
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Scan /dev/input/event* for Bluetooth, NKRO secondary interfaces, & direct devices
    let dir = std::path::Path::new("/dev/input");
    if dir.exists() {
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                let name_str = entry.file_name().to_string_lossy().to_string();
                if name_str.starts_with("event") {
                    if let Ok(real_path) = fs::canonicalize(entry.path()) {
                        let p = real_path.to_string_lossy().to_string();
                        if existing_paths.contains(&p) || !added_paths.insert(p) {
                            continue;
                        }
                        if let Ok(device) = evdev::Device::open(&real_path) {
                            let dev_name = device.name().unwrap_or("unknown").to_string();
                            if crate::device::is_valid_keyboard(&device) {
                                out.push((device, format!("{} ({})", real_path.display(), dev_name)));
                            }
                        }
                    }
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grabbed_mode_ignores_stale_physical_led_and_uses_uinput_lock() {
        // Physical CapsLock on but the fresh injection keyboard is unlocked:
        // engine and injector must both start unlocked, not mixed.
        assert!(!initial_caps_lock(true, Some(false), true));
        assert!(initial_caps_lock(true, Some(true), false));
        // Non-grabbed mode leaves the lock on the physical keyboard.
        assert!(initial_caps_lock(false, Some(false), true));
    }

    #[test]
    fn reconciliation_adopts_only_a_confirmed_change() {
        // Compositor reports a different confirmed state (e.g. after its
        // keyboard state was reset): the mirror follows it.
        assert_eq!(reconcile_caps_lock(true, Some(false)), Some(false));
        assert_eq!(reconcile_caps_lock(false, Some(true)), Some(true));
        // Matching or unavailable LED leaves the mirror alone.
        assert_eq!(reconcile_caps_lock(true, Some(true)), None);
        assert_eq!(reconcile_caps_lock(true, None), None);
    }

    #[test]
    fn only_games_detach_and_the_grab_comes_back_afterwards() {
        // A game switches the grab off; leaving it switches the grab back on.
        assert_eq!(capture_action(true, true, false), CaptureAction::Detach);
        assert_eq!(capture_action(true, false, true), CaptureAction::Attach);
        // Other bypassed apps never detach, and a game already detached stays
        // detached until its process tree changes.
        assert_eq!(capture_action(true, false, false), CaptureAction::None);
        assert_eq!(capture_action(true, true, true), CaptureAction::None);
        // Without a configured grab (non-grabbed fallback) nothing changes.
        assert_eq!(capture_action(false, true, false), CaptureAction::None);
        assert_eq!(capture_action(false, false, true), CaptureAction::None);
    }

    #[test]
    fn ctrl_c_and_ctrl_v_emit_single_atomic_tap_and_drop_bounce() {
        let mut guard = ChordGuard::default();
        let mut consumed = HashSet::new();
        let t0 = Instant::now();

        // Ctrl down forwards raw
        assert_eq!(
            guard.handle_modifier_chord(evdev::Key::KEY_LEFTCTRL, 1, &mut consumed, t0),
            (ChordAction::ForwardRaw(evdev::Key::KEY_LEFTCTRL.code(), 1), false)
        );

        // First C press -> single AtomicTap + reset engine
        assert_eq!(
            guard.handle_modifier_chord(
                evdev::Key::KEY_C,
                1,
                &mut consumed,
                t0 + Duration::from_millis(20)
            ),
            (ChordAction::AtomicTap(evdev::Key::KEY_C.code()), true)
        );

        // Switch bounce on C 15ms later while Ctrl still held -> dropped!
        assert_eq!(
            guard.handle_modifier_chord(
                evdev::Key::KEY_C,
                0,
                &mut consumed,
                t0 + Duration::from_millis(30)
            ),
            (ChordAction::Drop, false)
        );
        assert_eq!(
            guard.handle_modifier_chord(
                evdev::Key::KEY_C,
                1,
                &mut consumed,
                t0 + Duration::from_millis(38)
            ),
            (ChordAction::Drop, false)
        );

        // Holding Ctrl+C past 250ms repeat_delay never repeats Copy
        assert_eq!(
            guard.handle_modifier_chord(
                evdev::Key::KEY_C,
                2,
                &mut consumed,
                t0 + Duration::from_millis(300)
            ),
            (ChordAction::Drop, false)
        );
        assert_eq!(
            guard.handle_modifier_chord(
                evdev::Key::KEY_C,
                0,
                &mut consumed,
                t0 + Duration::from_millis(310)
            ),
            (ChordAction::Drop, false)
        );

        // Ctrl+V -> single AtomicTap, no double paste at 250ms, post-chord bounce after Ctrl up is dropped
        let tv = t0 + Duration::from_millis(500);
        assert_eq!(
            guard.handle_modifier_chord(evdev::Key::KEY_V, 1, &mut consumed, tv),
            (ChordAction::AtomicTap(evdev::Key::KEY_V.code()), true)
        );
        // Repeat at 260ms AND 900ms is dropped (Ctrl+V never autorepeats multiple copies)
        assert_eq!(
            guard.handle_modifier_chord(
                evdev::Key::KEY_V,
                2,
                &mut consumed,
                tv + Duration::from_millis(260)
            ),
            (ChordAction::Drop, false)
        );
        assert_eq!(
            guard.handle_modifier_chord(
                evdev::Key::KEY_V,
                2,
                &mut consumed,
                tv + Duration::from_millis(900)
            ),
            (ChordAction::Drop, false)
        );
        // Release V at +920ms, then mechanical break-bounce on V at +940ms -> dropped!
        assert_eq!(
            guard.handle_modifier_chord(
                evdev::Key::KEY_V,
                0,
                &mut consumed,
                tv + Duration::from_millis(920)
            ),
            (ChordAction::Drop, false)
        );
        assert_eq!(
            guard.handle_modifier_chord(
                evdev::Key::KEY_V,
                1,
                &mut consumed,
                tv + Duration::from_millis(940)
            ),
            (ChordAction::Drop, false)
        );
        // User lifts Ctrl at +70ms, then V bounces at +95ms -> post-chord guard drops trailing 'v'
        let tv2 = tv + Duration::from_millis(1000);
        assert_eq!(
            guard.handle_modifier_chord(evdev::Key::KEY_V, 1, &mut consumed, tv2),
            (ChordAction::AtomicTap(evdev::Key::KEY_V.code()), true)
        );
        assert!(guard.is_post_chord_bounce(
            evdev::Key::KEY_V.code(),
            tv2 + Duration::from_millis(60)
        ));
        assert!(!guard.is_post_chord_bounce(
            evdev::Key::KEY_V.code(),
            tv2 + Duration::from_millis(250)
        ));
    }

    #[test]
    fn cross_interface_dedup_drops_sibling_echo_but_keeps_same_device_double_tap() {
        let mut dedup = CrossInterfaceDedup::default();
        let t0 = Instant::now();

        // Rapid Telex double-tap 'e' + 'e' on the SAME interface (/dev/input/event7) is NOT dropped
        assert!(!dedup.should_drop(Some("phys:usb-1"), "/dev/input/event7", 18, t0));
        assert!(!dedup.should_drop(
            Some("phys:usb-1"),
            "/dev/input/event7",
            18,
            t0 + Duration::from_millis(10)
        ));

        // Simultaneous echo on sibling NKRO interface (/dev/input/event10) within 50ms IS dropped
        assert!(dedup.should_drop(
            Some("phys:usb-1"),
            "/dev/input/event10",
            18,
            t0 + Duration::from_millis(14)
        ));

        // Different physical keyboard is NOT dropped
        assert!(!dedup.should_drop(
            Some("phys:usb-2"),
            "/dev/input/event6",
            18,
            t0 + Duration::from_millis(15)
        ));
    }

    #[test]
    fn nav_guard_steps_arrow_keys_one_by_one_and_drops_switch_bounce() {
        let mut nav = NavGuard::default();
        let mut consumed = HashSet::new();
        let t0 = Instant::now();
        let left = evdev::Key::KEY_LEFT;

        // 1. Initial press -> single AtomicTap + resets engine
        assert_eq!(
            nav.handle_nav_key(0, left, 1, &mut consumed, t0),
            (ChordAction::AtomicTap(left.code()), true)
        );

        // 2. Make-bounce within 85ms -> dropped
        assert_eq!(
            nav.handle_nav_key(0, left, 0, &mut consumed, t0 + Duration::from_millis(10)),
            (ChordAction::Drop, false)
        );
        assert_eq!(
            nav.handle_nav_key(0, left, 1, &mut consumed, t0 + Duration::from_millis(22)),
            (ChordAction::Drop, false)
        );
        assert_eq!(
            nav.handle_nav_key(0, left, 0, &mut consumed, t0 + Duration::from_millis(30)),
            (ChordAction::Drop, false)
        );

        // 3. Brisk intentional second tap (+140ms, >40ms after release) -> steps cleanly 1 char
        let t1 = t0 + Duration::from_millis(140);
        assert_eq!(
            nav.handle_nav_key(0, left, 1, &mut consumed, t1),
            (ChordAction::AtomicTap(left.code()), true)
        );

        // 4. Casual 320ms press crosses kernel 250ms repeat_delay -> still moves ONLY 1 char!
        assert_eq!(
            nav.handle_nav_key(0, left, 2, &mut consumed, t1 + Duration::from_millis(250)),
            (ChordAction::Drop, false)
        );
        assert_eq!(
            nav.handle_nav_key(0, left, 2, &mut consumed, t1 + Duration::from_millis(320)),
            (ChordAction::Drop, false)
        );
        assert_eq!(
            nav.handle_nav_key(0, left, 0, &mut consumed, t1 + Duration::from_millis(330)),
            (ChordAction::Drop, false)
        );

        // 5. Break-bounce 15ms after release -> dropped!
        assert_eq!(
            nav.handle_nav_key(0, left, 1, &mut consumed, t1 + Duration::from_millis(345)),
            (ChordAction::Drop, false)
        );
        assert_eq!(
            nav.handle_nav_key(0, left, 0, &mut consumed, t1 + Duration::from_millis(352)),
            (ChordAction::Drop, false)
        );

        // 6. Different arrow key (KEY_DOWN) 10ms later -> accepted immediately with zero lag
        let down = evdev::Key::KEY_DOWN;
        assert_eq!(
            nav.handle_nav_key(0, down, 1, &mut consumed, t1 + Duration::from_millis(362)),
            (ChordAction::AtomicTap(down.code()), true)
        );
        assert_eq!(
            nav.handle_nav_key(0, down, 0, &mut consumed, t1 + Duration::from_millis(400)),
            (ChordAction::Drop, false)
        );
    }

    #[test]
    fn nav_guard_repeats_smoothly_on_long_hold_and_never_repeats_home() {
        let mut nav = NavGuard::default();
        let mut consumed = HashSet::new();
        let t0 = Instant::now();
        let right = evdev::Key::KEY_RIGHT;

        assert_eq!(
            nav.handle_nav_key(0, right, 1, &mut consumed, t0),
            (ChordAction::AtomicTap(right.code()), true)
        );
        // At 410ms (>= 400ms hold delay): first smooth repeat fires
        assert_eq!(
            nav.handle_nav_key(0, right, 2, &mut consumed, t0 + Duration::from_millis(410)),
            (ChordAction::AtomicTap(right.code()), false)
        );
        // Next kernel tick 33ms later (443ms, < 65ms interval): throttled
        assert_eq!(
            nav.handle_nav_key(0, right, 2, &mut consumed, t0 + Duration::from_millis(443)),
            (ChordAction::Drop, false)
        );
        // Next kernel tick at 476ms (66ms >= 65ms interval): second smooth repeat fires
        assert_eq!(
            nav.handle_nav_key(0, right, 2, &mut consumed, t0 + Duration::from_millis(476)),
            (ChordAction::AtomicTap(right.code()), false)
        );
        assert_eq!(
            nav.handle_nav_key(0, right, 0, &mut consumed, t0 + Duration::from_millis(500)),
            (ChordAction::Drop, false)
        );

        // One-shot navigation keys (Home, Esc) never autorepeat on hold
        let t2 = t0 + Duration::from_millis(700);
        let home = evdev::Key::KEY_HOME;
        assert_eq!(
            nav.handle_nav_key(0, home, 1, &mut consumed, t2),
            (ChordAction::AtomicTap(home.code()), true)
        );
        assert_eq!(
            nav.handle_nav_key(0, home, 2, &mut consumed, t2 + Duration::from_millis(600)),
            (ChordAction::Drop, false)
        );
    }

    // ---------------------------------------------------------------------
    // ModifierToggle: Ctrl+Shift / Ctrl+Alt / Ctrl hotkeys never steal the
    // chord from the compositor. Toggle fires exactly once, on the first
    // release of the chord keys, only if no other key was pressed while the
    // chord was held. All modifier down/up events are forwarded to the app.
    // ---------------------------------------------------------------------

    #[test]
    fn modifier_toggle_only_fires_once_on_release() {
        // All four press/release orders toggle exactly once, on the first
        // release of a chord key, and never again during the same chord.
        let orders: [Vec<(u16, i32)>; 4] = [
            vec![(29, 1), (42, 1), (42, 0), (29, 0)],
            vec![(29, 1), (42, 1), (29, 0), (42, 0)],
            vec![(42, 1), (29, 1), (42, 0), (29, 0)],
            vec![(42, 1), (29, 1), (29, 0), (42, 0)],
        ];
        for order in orders {
            let mut toggle = ModifierToggle::new("shift");
            let mut fires = Vec::new();
            for (code, value) in &order {
                fires.push(toggle.observe(evdev::Key(*code), *value));
            }
            // Exactly one fire, on the first release (index 2).
            assert_eq!(
                fires.iter().filter(|f| **f).count(),
                1,
                "order {order:?}"
            );
            assert_eq!(fires[2], true, "order {order:?}");
            assert_eq!(fires[3], false, "order {order:?}");
        }
    }

    #[test]
    fn modifier_toggle_cancels_on_third_key() {
        let mut toggle = ModifierToggle::new("shift");
        let k = |k| evdev::Key(k);

        // Ctrl down, Shift down -> armed. Letter T down cancels.
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(20), 1), false); // KEY_T
        assert_eq!(toggle.observe(k(42), 0), false); // release: no toggle
        assert_eq!(toggle.observe(k(29), 0), false);
        assert_eq!(toggle.observe(k(20), 0), false); // T released
        // Fresh chord now still works normally.
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(42), 0), true);
        assert_eq!(toggle.observe(k(29), 0), false);

        // Navigation key (KEY_LEFT) cancels too.
        let mut toggle = ModifierToggle::new("shift");
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(105), 1), false); // KEY_LEFT
        assert_eq!(toggle.observe(k(29), 0), false);
        assert_eq!(toggle.observe(k(42), 0), false);

        // A third modifier (Alt) cancels the candidate.
        let mut toggle = ModifierToggle::new("shift");
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(56), 1), false); // KEY_LEFTALT
        assert_eq!(toggle.observe(k(42), 0), false);
        assert_eq!(toggle.observe(k(29), 0), false);
    }

    #[test]
    fn modifier_toggle_cancels_if_key_already_held_at_chord_formation() {
        let mut toggle = ModifierToggle::new("shift");
        let k = |k| evdev::Key(k);

        // T already held; then Ctrl down, Shift down, releases -> no toggle.
        assert_eq!(toggle.observe(k(20), 1), false); // KEY_T held first
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(29), 0), false);
        assert_eq!(toggle.observe(k(42), 0), false);
        assert_eq!(toggle.observe(k(20), 0), false);
    }

    #[test]
    fn modifier_toggle_requires_both_chord_keys_for_alt() {
        let mut toggle = ModifierToggle::new("alt");
        let k = |k| evdev::Key(k);

        // Ctrl alone does nothing for alt config.
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(29), 0), false);

        // Ctrl+Alt chord.
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(56), 1), false);
        assert_eq!(toggle.observe(k(56), 0), true);
        assert_eq!(toggle.observe(k(29), 0), false);

        // Ctrl+Shift is not the alt chord.
        let mut toggle = ModifierToggle::new("alt");
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(42), 0), false);
        assert_eq!(toggle.observe(k(29), 0), false);
    }

    #[test]
    fn modifier_toggle_ctrl_value_uses_ctrl_alone() {
        let mut toggle = ModifierToggle::new("ctrl");
        let k = |k| evdev::Key(k);

        // Ctrl down then up toggles once; Shift does not.
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(29), 0), true);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(42), 0), false);

        // Third key while Ctrl held cancels.
        let mut toggle = ModifierToggle::new("ctrl");
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(20), 1), false);
        assert_eq!(toggle.observe(k(29), 0), false);
    }

    #[test]
    fn modifier_toggle_resets_on_reload() {
        let mut toggle = ModifierToggle::new("shift");
        let k = |k| evdev::Key(k);

        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);

        // Config reload (reload_config) recreates the observer from scratch.
        let mut toggle = ModifierToggle::new("shift");

        // A fresh observer must not remember the old chord.
        assert_eq!(toggle.observe(k(42), 0), false);
        assert_eq!(toggle.observe(k(29), 0), false);

        // And a fresh chord still works.
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(29), 0), true);
    }

    #[test]
    fn modifier_toggle_resets_on_device_reset() {
        let mut toggle = ModifierToggle::new("shift");
        let k = |k| evdev::Key(k);

        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);

        // Device reset (e.g. removed) clears candidate state.
        toggle.reset();

        assert_eq!(toggle.observe(k(42), 0), false);
        assert_eq!(toggle.observe(k(29), 0), false);
    }

    #[test]
    fn modifier_toggle_ignores_unknown_values() {
        let mut toggle = ModifierToggle::new("capslock");
        let k = |k| evdev::Key(k);
        // Never toggles; all events are forwarded/neutral.
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(42), 0), false);
        assert_eq!(toggle.observe(k(29), 0), false);
    }

    #[test]
    fn modifier_toggle_bounces_never_double_fire() {
        let mut toggle = ModifierToggle::new("shift");
        let k = |k| evdev::Key(k);

        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        // First release fires once.
        assert_eq!(toggle.observe(k(29), 0), true);
        // Bounce re-press before the other chord key lifts does not fire again.
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 0), false);
        assert_eq!(toggle.observe(k(29), 0), false);
        // Fresh chord fires normally after everything is released.
        assert_eq!(toggle.observe(k(29), 1), false);
        assert_eq!(toggle.observe(k(42), 1), false);
        assert_eq!(toggle.observe(k(42), 0), true);
        assert_eq!(toggle.observe(k(29), 0), false);
    }

    // Simulated grabbed-branch pipeline: mirrors the event loop's decisions
    // for the modifier-toggle paths — modifiers are always forwarded raw,
    // printable/navigation keys become atomic taps, and ModifierToggle
    // decides whether to request Daemon::toggle_method().
    struct GrabSim {
        toggle: ModifierToggle,
        forwarded: Vec<(u16, i32)>,
        toggles: usize,
    }

    impl GrabSim {
        fn new(toggle_key: &str) -> Self {
            GrabSim {
                toggle: ModifierToggle::new(toggle_key),
                forwarded: Vec::new(),
                toggles: 0,
            }
        }

        fn key(&mut self, code: u16, value: i32) {
            let key = evdev::Key(code);
            if is_modifier_key(key) && (value == 1 || value == 0) {
                // Modifier down/up events always reach the compositor.
                self.forwarded.push((code, value));
            } else if value == 1 && (key_to_char(key).is_some() || is_navigation_key(key)) {
                // Printable/navigation keys are delivered as atomic taps.
                self.forwarded.push((code, 1));
                self.forwarded.push((code, 0));
            } else if value == 0 && !key_to_char(key).is_some() && !is_navigation_key(key) {
                self.forwarded.push((code, 0));
            }
            // value == 2 (autorepeat) is dropped by the guards.
            if self.toggle.observe(key, value) {
                self.toggles += 1;
            }
        }
    }

    // A release that happens inside an excluded window must still reach the
    // chord bookkeeping. Before the fix the bypass branch skipped the event
    // entirely, so a key pressed in a normal window and released in a game or
    // an excluded app stayed "held" and every later Ctrl+Shift was refused.

    #[test]
    fn a_release_inside_a_bypassed_window_does_not_strand_the_chord() {
        let mut toggle = ModifierToggle::new("shift");
        let toggles = std::cell::Cell::new(0);
        let mut key = |code: u16, value: i32, bypassed: bool| {
            if chord_hotkey(&mut toggle, evdev::Key(code), value, bypassed) {
                toggles.set(toggles.get() + 1);
            }
        };

        // Key pressed in the normal window, released after switching away.
        key(20, 1, false); // KEY_T down
        key(20, 0, true);

        // Back in the normal window: a clean chord must toggle right away.
        key(29, 1, false);
        key(42, 1, false);
        key(42, 0, false);
        assert_eq!(toggles.get(), 1);
        key(29, 0, false);
        assert_eq!(toggles.get(), 1);

        // And it re-arms for the next chord.
        key(29, 1, false);
        key(42, 1, false);
        key(29, 0, false);
        key(42, 0, false);
        assert_eq!(toggles.get(), 2);
    }

    #[test]
    fn a_modifier_release_inside_a_bypassed_window_re_arms_the_chord() {
        let mut toggle = ModifierToggle::new("shift");
        let toggles = std::cell::Cell::new(0);
        let mut key = |code: u16, value: i32, bypassed: bool| {
            if chord_hotkey(&mut toggle, evdev::Key(code), value, bypassed) {
                toggles.set(toggles.get() + 1);
            }
        };

        // First chord toggles, then Ctrl is released in an excluded window.
        key(29, 1, false);
        key(42, 1, false);
        key(42, 0, false);
        assert_eq!(toggles.get(), 1);
        key(29, 0, true);

        // The next chord must toggle again; a missed release would leave the
        // observer thinking the chord had already fired for ever.
        key(29, 1, false);
        key(42, 1, false);
        key(42, 0, false);
        assert_eq!(toggles.get(), 2);
        key(29, 0, false);
    }

    #[test]
    fn a_chord_that_touches_a_bypassed_window_never_toggles() {
        let mut toggle = ModifierToggle::new("shift");
        let toggles = std::cell::Cell::new(0);
        let mut key = |code: u16, value: i32, bypassed: bool| {
            if chord_hotkey(&mut toggle, evdev::Key(code), value, bypassed) {
                toggles.set(toggles.get() + 1);
            }
        };

        // The whole chord happens inside the excluded window.
        key(29, 1, true);
        key(42, 1, true);
        key(42, 0, true);
        key(29, 0, true);
        assert_eq!(toggles.get(), 0);

        // Formed in the excluded window, released after leaving it.
        key(29, 1, true);
        key(42, 1, true);
        key(42, 0, false);
        key(29, 0, false);
        assert_eq!(toggles.get(), 0);

        // A chord entirely in the normal window still works.
        key(29, 1, false);
        key(42, 1, false);
        key(42, 0, false);
        key(29, 0, false);
        assert_eq!(toggles.get(), 1);
    }

    #[test]
    fn grabbed_pipeline_forward_all_ctrl_shift_down_up_orders() {
        // Order 1: Ctrl down, Shift down, Shift up, Ctrl up.
        let mut sim = GrabSim::new("shift");
        sim.key(29, 1);
        sim.key(42, 1);
        sim.key(42, 0);
        sim.key(29, 0);
        assert_eq!(sim.forwarded, vec![(29, 1), (42, 1), (42, 0), (29, 0)]);
        assert_eq!(sim.toggles, 1);

        // Order 2: Ctrl down, Shift down, Ctrl up, Shift up.
        let mut sim = GrabSim::new("shift");
        sim.key(29, 1);
        sim.key(42, 1);
        sim.key(29, 0);
        sim.key(42, 0);
        assert_eq!(sim.forwarded, vec![(29, 1), (42, 1), (29, 0), (42, 0)]);
        assert_eq!(sim.toggles, 1);

        // Order 3: Shift down, Ctrl down, Shift up, Ctrl up.
        let mut sim = GrabSim::new("shift");
        sim.key(42, 1);
        sim.key(29, 1);
        sim.key(42, 0);
        sim.key(29, 0);
        assert_eq!(sim.forwarded, vec![(42, 1), (29, 1), (42, 0), (29, 0)]);
        assert_eq!(sim.toggles, 1);

        // Order 4: Shift down, Ctrl down, Ctrl up, Shift up.
        let mut sim = GrabSim::new("shift");
        sim.key(42, 1);
        sim.key(29, 1);
        sim.key(29, 0);
        sim.key(42, 0);
        assert_eq!(sim.forwarded, vec![(42, 1), (29, 1), (29, 0), (42, 0)]);
        assert_eq!(sim.toggles, 1);
    }

    #[test]
    fn grabbed_pipeline_ctrl_shift_t_and_ctrl_shift_left_no_toggle() {
        // Ctrl+Shift+T: all keys forwarded, no toggle.
        let mut sim = GrabSim::new("shift");
        sim.key(29, 1);
        sim.key(42, 1);
        sim.key(20, 1); // T
        sim.key(20, 0);
        sim.key(42, 0);
        sim.key(29, 0);
        assert_eq!(sim.toggles, 0);
        assert_eq!(
            sim.forwarded,
            vec![(29, 1), (42, 1), (20, 1), (20, 0), (42, 0), (29, 0)]
        );

        // Ctrl+Shift+Left: navigation key forwarded as atomic tap, no toggle.
        let mut sim = GrabSim::new("shift");
        sim.key(29, 1);
        sim.key(42, 1);
        sim.key(105, 1); // Left
        sim.key(105, 0);
        sim.key(42, 0);
        sim.key(29, 0);
        assert_eq!(sim.toggles, 0);
        assert_eq!(
            sim.forwarded,
            vec![(29, 1), (42, 1), (105, 1), (105, 0), (42, 0), (29, 0)]
        );
    }

    #[test]
    fn grabbed_pipeline_ctrl_shift_third_modifier_no_toggle_and_all_forwarded() {
        let mut sim = GrabSim::new("shift");
        sim.key(29, 1);
        sim.key(42, 1);
        sim.key(56, 1); // Alt
        sim.key(56, 0);
        sim.key(42, 0);
        sim.key(29, 0);
        assert_eq!(sim.toggles, 0);
        assert_eq!(
            sim.forwarded,
            vec![(29, 1), (42, 1), (56, 1), (56, 0), (42, 0), (29, 0)]
        );
    }

    #[test]
    fn grabbed_pipeline_ctrl_shift_hold_and_autorepeat_no_toggle_until_release() {
        let mut sim = GrabSim::new("shift");
        sim.key(29, 1);
        sim.key(42, 1);
        // Long hold with autorepeat; no toggle while held, repeats dropped.
        sim.key(42, 2);
        sim.key(42, 2);
        sim.key(29, 2);
        assert_eq!(sim.toggles, 0);
        sim.key(29, 0);
        assert_eq!(sim.toggles, 1);
        sim.key(42, 0);
        assert_eq!(sim.toggles, 1);
        assert_eq!(sim.forwarded, vec![(29, 1), (42, 1), (29, 0), (42, 0)]);
    }

    #[test]
    fn grabbed_pipeline_ctrl_shift_key_already_held_cancels() {
        // T already held when the chord forms: no toggle, T still delivered.
        let mut sim = GrabSim::new("shift");
        sim.key(20, 1); // T held before chord
        sim.key(29, 1);
        sim.key(42, 1);
        sim.key(42, 0);
        sim.key(29, 0);
        sim.key(20, 0);
        assert_eq!(sim.toggles, 0);
        assert_eq!(
            sim.forwarded,
            vec![(20, 1), (20, 0), (29, 1), (42, 1), (42, 0), (29, 0)]
        );
    }

    #[test]
    fn grabbed_pipeline_ctrl_shift_fires_once_then_rearms_after_full_release() {
        let mut sim = GrabSim::new("shift");
        sim.key(29, 1);
        sim.key(42, 1);
        sim.key(42, 0);
        sim.key(29, 0);
        assert_eq!(sim.toggles, 1);

        // Re-arm after both released.
        sim.key(29, 1);
        sim.key(42, 1);
        sim.key(29, 0);
        sim.key(42, 0);
        assert_eq!(sim.toggles, 2);
    }

    #[test]
    fn a_hung_up_device_is_retired_instead_of_polled_for_ever() {
        // An unplugged evdev device keeps its fd and reports POLLHUP on every
        // poll. Pinning that: a pipe whose write end is closed reports exactly
        // that, and `fd_is_gone` must retire it, not re-poll it.
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);

        // A live fd with nothing to read is not gone.
        let mut pfd = libc::pollfd { fd: read_fd, events: libc::POLLIN, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0);
        assert!(!fd_is_gone(pfd.revents));

        // Data waiting is not gone either, even with the writer still open.
        assert_eq!(unsafe { libc::write(write_fd, b"x".as_ptr().cast(), 1) }, 1);
        pfd.revents = 0;
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 1);
        assert!(pfd.revents & libc::POLLIN != 0);
        assert!(!fd_is_gone(pfd.revents));

        // Drain it: a fd with data left is read first, retired only once empty.
        let mut buf = [0u8; 1];
        assert_eq!(unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), 1) }, 1);

        // Drop the writer: the reader is hung up, which is what a yanked USB
        // keyboard looks like to the daemon.
        unsafe { libc::close(write_fd) };
        pfd.revents = 0;
        let ready = unsafe { libc::poll(&mut pfd, 1, 100) };
        assert_eq!(ready, 1, "a hung-up fd must report ready");
        assert!(pfd.revents & libc::POLLHUP != 0, "revents={:#x}", pfd.revents);
        assert!(fd_is_gone(pfd.revents));

        unsafe { libc::close(read_fd) };
    }
}
