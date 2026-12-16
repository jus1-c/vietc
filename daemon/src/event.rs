use std::collections::HashSet;

/// Characters that flush the current word and start a new one.
pub fn is_flush_char(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '\n' | '\r' | '.' | ',' | '!' | '?' | ';' | ':' | '/' | '\\'
            | '-' | '_' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '=' | '+'
            | '*' | '&' | '%' | '$' | '#' | '@' | '~' | '`' | '"' | '\'' | '|' | '^'
    )
}

pub fn is_vn_control_key(method: &str, ch: char) -> bool {
    match method {
        "telex" => matches!(ch.to_ascii_lowercase(), 'f' | 's' | 'r' | 'x' | 'j' | 'w'),
        "vni" => matches!(ch, '1' | '2' | '3' | '4' | '5' | '6' | '7' | '8' | '9' | '0'),
        _ => false,
    }
}

pub fn is_modifier_pressed(key_state: &evdev::AttributeSet<evdev::Key>) -> bool {
    key_state.contains(evdev::Key::KEY_LEFTCTRL)
        || key_state.contains(evdev::Key::KEY_RIGHTCTRL)
        || key_state.contains(evdev::Key::KEY_LEFTALT)
        || key_state.contains(evdev::Key::KEY_RIGHTALT)
        || key_state.contains(evdev::Key::KEY_LEFTMETA)
        || key_state.contains(evdev::Key::KEY_RIGHTMETA)
}

pub fn is_modifier_key(key: evdev::Key) -> bool {
    matches!(
        key,
        evdev::Key::KEY_LEFTCTRL
            | evdev::Key::KEY_RIGHTCTRL
            | evdev::Key::KEY_LEFTALT
            | evdev::Key::KEY_RIGHTALT
            | evdev::Key::KEY_LEFTMETA
            | evdev::Key::KEY_RIGHTMETA
            | evdev::Key::KEY_LEFTSHIFT
            | evdev::Key::KEY_RIGHTSHIFT
    )
}

pub fn is_navigation_key(key: evdev::Key) -> bool {
    matches!(
        key,
        evdev::Key::KEY_LEFT
            | evdev::Key::KEY_RIGHT
            | evdev::Key::KEY_UP
            | evdev::Key::KEY_DOWN
            | evdev::Key::KEY_HOME
            | evdev::Key::KEY_END
            | evdev::Key::KEY_PAGEUP
            | evdev::Key::KEY_PAGEDOWN
            | evdev::Key::KEY_DELETE
            | evdev::Key::KEY_INSERT
            | evdev::Key::KEY_TAB
            | evdev::Key::KEY_ESC
    )
}

pub fn is_repeatable_navigation_key(key: evdev::Key) -> bool {
    matches!(
        key,
        evdev::Key::KEY_LEFT
            | evdev::Key::KEY_RIGHT
            | evdev::Key::KEY_UP
            | evdev::Key::KEY_DOWN
            | evdev::Key::KEY_PAGEUP
            | evdev::Key::KEY_PAGEDOWN
            | evdev::Key::KEY_DELETE
            | evdev::Key::KEY_TAB
    )
}

pub fn is_modifier_held_shift(key_state: &evdev::AttributeSet<evdev::Key>) -> bool {
    key_state.contains(evdev::Key::KEY_LEFTSHIFT) || key_state.contains(evdev::Key::KEY_RIGHTSHIFT)
}

/// Uppercase an ASCII letter the way the compositor would: Shift and CapsLock
/// cancel each other out. Only ASCII letters are affected; Vietnamese letters
/// no longer reach this point as raw keysyms.
pub fn apply_case(ch: char, shift: bool, caps: bool) -> char {
    if ch.is_ascii_alphabetic() && (shift ^ caps) {
        ch.to_ascii_uppercase()
    } else {
        ch
    }
}

pub fn is_caps_lock_on(device: &evdev::Device) -> bool {
    if let Ok(leds) = device.get_led_state() {
        leds.contains(evdev::LedType::LED_CAPSL)
    } else {
        false
    }
}


pub fn is_toggle_key(key: evdev::Key, key_name: &str) -> bool {
    if key == evdev::Key::KEY_LEFTCTRL || key == evdev::Key::KEY_RIGHTCTRL {
        return true;
    }
    let target = match key_name.to_lowercase().as_str() {
        "space" => evdev::Key::KEY_SPACE,
        "shift" => return key == evdev::Key::KEY_LEFTSHIFT || key == evdev::Key::KEY_RIGHTSHIFT,
        "capslock" => evdev::Key::KEY_CAPSLOCK,
        "ctrl" => return key == evdev::Key::KEY_LEFTCTRL || key == evdev::Key::KEY_RIGHTCTRL,
        "alt" => return key == evdev::Key::KEY_LEFTALT || key == evdev::Key::KEY_RIGHTALT,
        _ => return false,
    };
    key == target
}

pub fn is_toggle_combination_state(key_state: &evdev::AttributeSet<evdev::Key>, key: &str) -> bool {
    let ctrl_pressed = key_state.contains(evdev::Key::KEY_LEFTCTRL)
        || key_state.contains(evdev::Key::KEY_RIGHTCTRL);

    if !ctrl_pressed {
        return false;
    }

    let target = match key.to_lowercase().as_str() {
        "space" => evdev::Key::KEY_SPACE,
        "shift" => {
            return key_state.contains(evdev::Key::KEY_LEFTSHIFT)
                || key_state.contains(evdev::Key::KEY_RIGHTSHIFT);
        }
        "capslock" => evdev::Key::KEY_CAPSLOCK,
        "ctrl" => return true,
        "alt" => {
            return key_state.contains(evdev::Key::KEY_LEFTALT)
                || key_state.contains(evdev::Key::KEY_RIGHTALT);
        }
        _ => return false,
    };

    key_state.contains(target)
}

/// Modifier-chord kinds supported by `ModifierToggle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModifierChordKind {
    /// `toggle_key = "ctrl"`: a bare Ctrl press/release toggles.
    Ctrl,
    /// `toggle_key = "shift"`: Ctrl+Shift chord.
    CtrlShift,
    /// `toggle_key = "alt"`: Ctrl+Alt chord.
    CtrlAlt,
}

/// Watches the modifier-only hotkey used by `toggle_key = "shift" | "alt" |
/// "ctrl"`. The chord keys are always forwarded to the compositor by the
/// caller; this only decides *when* the mode toggle fires:
///
/// - The candidate arms when every chord key is held (Ctrl+Shift, Ctrl+Alt,
///   or bare Ctrl).
/// - Any other key pressed while the chord is held — a letter, a navigation
///   key, or a third modifier — cancels the candidate.
/// - If nothing cancelled it, the toggle fires exactly once, on the first
///   release of a chord key, and re-arms only after every chord key is
///   released (so bounce re-presses never double-toggle).
///
/// `observe` returns `true` only to request one `Daemon::toggle_method()`
/// call; it never decides whether a key event is consumed or forwarded.
#[derive(Debug, Default)]
pub struct ModifierToggle {
    kind: Option<ModifierChordKind>,
    /// Chord classes currently held (0 = class A, 1 = class B).
    held_classes: [bool; 2],
    /// Non-chord keys currently held on any observed device.
    other_held: HashSet<u16>,
    /// True once every chord class has been held in the current cycle.
    formed: bool,
    /// Set by an outside key press; never cleared until the chord clears.
    cancelled: bool,
    /// Set once the toggle fired in this cycle (one fire per cycle).
    fired: bool,
}

impl ModifierToggle {
    pub fn new(toggle_key: &str) -> Self {
        let kind = match toggle_key.to_lowercase().as_str() {
            "ctrl" => Some(ModifierChordKind::Ctrl),
            "shift" => Some(ModifierChordKind::CtrlShift),
            "alt" => Some(ModifierChordKind::CtrlAlt),
            _ => None,
        };
        Self {
            kind,
            ..Self::default()
        }
    }

    /// Clear all transient chord state (used on config reload / device loss).
    pub fn reset(&mut self) {
        self.held_classes = [false; 2];
        self.other_held.clear();
        self.formed = false;
        self.cancelled = false;
        self.fired = false;
    }

    /// Whether this observer is active for the configured `toggle_key`
    /// (i.e. one of `shift`/`ctrl`/`alt`).
    pub fn enabled(&self) -> bool {
        self.kind.is_some()
    }

    /// Observe one raw key event. Returns `true` when the mode toggle should
    /// fire (exactly once, on the first release of the chord keys).
    pub fn observe(&mut self, key: evdev::Key, value: i32) -> bool {
        let Some(kind) = self.kind else {
            return false;
        };
        match value {
            1 => {
                self.on_press(key, kind);
                false
            }
            0 => self.on_release(key, kind),
            _ => false, // autorepeat: never affects chord state
        }
    }

    /// Keep chord bookkeeping current while IME processing is bypassed
    /// (games and excluded windows). Never fires: a chord that touches a
    /// bypassed window is not a hotkey. Releases still have to be recorded,
    /// otherwise a key pressed before entering the window stays "held" for
    /// the rest of the session and every later chord is refused.
    pub fn track(&mut self, key: evdev::Key, value: i32) {
        let Some(kind) = self.kind else {
            return;
        };
        match value {
            1 => {
                self.on_press(key, kind);
                if self.held_classes[0] || self.held_classes[1] {
                    self.cancelled = true;
                }
            }
            0 => {
                self.on_release(key, kind);
            }
            _ => {}
        }
    }

    fn on_press(&mut self, key: evdev::Key, kind: ModifierChordKind) {
        match modifier_chord_class(key, kind) {
            Some(class) => {
                // A press with no chord key down starts a fresh cycle.
                if !self.held_classes[0] && !self.held_classes[1] {
                    self.formed = false;
                    self.cancelled = false;
                    self.fired = false;
                }
                self.held_classes[class] = true;
                // The candidate forms when every chord class is held. If any
                // other key was already down (e.g. T before Ctrl+Shift), this
                // is not a clean modifier-only hotkey — cancel it.
                if !self.formed && self.chord_complete(kind) {
                    self.formed = true;
                    if !self.other_held.is_empty() {
                        self.cancelled = true;
                    }
                }
            }
            None => {
                self.other_held.insert(key.code());
                // Any extra key pressed while a chord is held cancels the
                // candidate — but never after the toggle already fired.
                if (self.held_classes[0] || self.held_classes[1]) && !self.fired {
                    self.cancelled = true;
                }
            }
        }
    }

    fn on_release(&mut self, key: evdev::Key, kind: ModifierChordKind) -> bool {
        let mut fire = false;
        match modifier_chord_class(key, kind) {
            Some(class) => {
                self.held_classes[class] = false;
                // First release of a chord key fires the toggle exactly once —
                // only if the candidate fully formed and nothing intervened.
                if self.formed && !self.cancelled && !self.fired {
                    self.fired = true;
                    fire = true;
                }
                // Every chord key released: the cycle ends and a fresh chord
                // may be armed again.
                if !self.held_classes[0] && !self.held_classes[1] {
                    self.formed = false;
                    self.cancelled = false;
                    self.fired = false;
                }
            }
            None => {
                self.other_held.remove(&key.code());
            }
        }
        fire
    }

    fn chord_complete(&self, kind: ModifierChordKind) -> bool {
        match kind {
            ModifierChordKind::Ctrl => self.held_classes[0],
            ModifierChordKind::CtrlShift | ModifierChordKind::CtrlAlt => {
                self.held_classes[0] && self.held_classes[1]
            }
        }
    }
}

/// Map a key to its chord class index for the given chord kind. Class 0 is
/// Ctrl, class 1 is Shift (CtrlShift) or Alt (CtrlAlt); any other key —
/// including Meta and any modifier outside the chord — maps to `None`.
fn modifier_chord_class(key: evdev::Key, kind: ModifierChordKind) -> Option<usize> {
    let is_ctrl =
        key == evdev::Key::KEY_LEFTCTRL || key == evdev::Key::KEY_RIGHTCTRL;
    let is_shift =
        key == evdev::Key::KEY_LEFTSHIFT || key == evdev::Key::KEY_RIGHTSHIFT;
    let is_alt = key == evdev::Key::KEY_LEFTALT || key == evdev::Key::KEY_RIGHTALT;
    match kind {
        ModifierChordKind::Ctrl => is_ctrl.then_some(0),
        ModifierChordKind::CtrlShift => {
            if is_ctrl {
                Some(0)
            } else if is_shift {
                Some(1)
            } else {
                None
            }
        }
        ModifierChordKind::CtrlAlt => {
            if is_ctrl {
                Some(0)
            } else if is_alt {
                Some(1)
            } else {
                None
            }
        }
    }
}

pub fn key_to_char(key: evdev::Key) -> Option<char> {
    match key {
        evdev::Key::KEY_A => Some('a'),
        evdev::Key::KEY_B => Some('b'),
        evdev::Key::KEY_C => Some('c'),
        evdev::Key::KEY_D => Some('d'),
        evdev::Key::KEY_E => Some('e'),
        evdev::Key::KEY_F => Some('f'),
        evdev::Key::KEY_G => Some('g'),
        evdev::Key::KEY_H => Some('h'),
        evdev::Key::KEY_I => Some('i'),
        evdev::Key::KEY_J => Some('j'),
        evdev::Key::KEY_K => Some('k'),
        evdev::Key::KEY_L => Some('l'),
        evdev::Key::KEY_M => Some('m'),
        evdev::Key::KEY_N => Some('n'),
        evdev::Key::KEY_O => Some('o'),
        evdev::Key::KEY_P => Some('p'),
        evdev::Key::KEY_Q => Some('q'),
        evdev::Key::KEY_R => Some('r'),
        evdev::Key::KEY_S => Some('s'),
        evdev::Key::KEY_T => Some('t'),
        evdev::Key::KEY_U => Some('u'),
        evdev::Key::KEY_V => Some('v'),
        evdev::Key::KEY_W => Some('w'),
        evdev::Key::KEY_X => Some('x'),
        evdev::Key::KEY_Y => Some('y'),
        evdev::Key::KEY_Z => Some('z'),
        evdev::Key::KEY_0 => Some('0'),
        evdev::Key::KEY_1 => Some('1'),
        evdev::Key::KEY_2 => Some('2'),
        evdev::Key::KEY_3 => Some('3'),
        evdev::Key::KEY_4 => Some('4'),
        evdev::Key::KEY_5 => Some('5'),
        evdev::Key::KEY_6 => Some('6'),
        evdev::Key::KEY_7 => Some('7'),
        evdev::Key::KEY_8 => Some('8'),
        evdev::Key::KEY_9 => Some('9'),
        evdev::Key::KEY_SPACE => Some(' '),
        evdev::Key::KEY_DOT => Some('.'),
        evdev::Key::KEY_COMMA => Some(','),
        evdev::Key::KEY_MINUS => Some('-'),
        evdev::Key::KEY_EQUAL => Some('='),
        evdev::Key::KEY_SEMICOLON => Some(';'),
        evdev::Key::KEY_APOSTROPHE => Some('\''),
        evdev::Key::KEY_SLASH => Some('/'),
        evdev::Key::KEY_BACKSPACE => Some('\x08'),
        evdev::Key::KEY_ENTER => Some('\n'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::OutputCommand;
    use vietc_engine::{Engine, EngineEvent, InputMethod};

    fn event_to_commands(event: Option<EngineEvent>) -> Vec<OutputCommand> {
        let mut commands = Vec::new();
        if let Some(event) = event {
            match event {
                EngineEvent::Flush(text) | EngineEvent::Insert(text) | EngineEvent::Paste(text) => {
                    commands.push(OutputCommand::Type(text));
                }
                EngineEvent::AutoRestore(word) => {
                    commands.push(OutputCommand::Backspace(word.chars().count()));
                    commands.push(OutputCommand::Type(word));
                }
                EngineEvent::Replace { backspaces, insert } => {
                    commands.push(OutputCommand::Backspace(backspaces));
                    commands.push(OutputCommand::Type(insert));
                }
                EngineEvent::UndoTones { backspaces, restored } => {
                    commands.push(OutputCommand::Backspace(backspaces));
                    commands.push(OutputCommand::Type(restored));
                }
            }
        }
        commands
    }

    fn render(method_str: &str, keys: &str) -> String {
        let method = match method_str {
            "vni" => InputMethod::Vni,
            _ => InputMethod::Telex,
        };
        let mut engine = Engine::new(method);
        engine.set_enabled(true);
        engine.set_auto_restore(true);

        let mut screen: Vec<char> = Vec::new();
        for ch in keys.chars() {
            let buf_before = engine.buffer().chars().count();
            let commands = event_to_commands(engine.process_key(ch));
            if !commands.is_empty() {
                for cmd in &commands {
                    match cmd {
                        OutputCommand::Backspace(n) => {
                            for _ in 0..*n {
                                screen.pop();
                            }
                        }
                        OutputCommand::Type(text) => screen.extend(text.chars()),
                    }
                }
                if is_flush_char(ch) {
                    screen.push(ch);
                }
            } else if is_vn_control_key(method_str, ch)
                && engine.buffer().chars().count() <= buf_before
            {
            } else {
                screen.push(ch);
            }
        }
        screen.into_iter().collect()
    }

    #[test]
    fn leading_control_letters_are_kept() {
        assert_eq!(render("telex", "xuaw"), "xưa");
        assert_eq!(render("telex", "trong"), "trong");
        assert_eq!(render("telex", "ruwngf"), "rừng");
    }

    #[test]
    fn spaces_between_words_are_preserved() {
        assert_eq!(render("telex", "Ngayf xuaw"), "Ngày xưa");
        assert_eq!(render("telex", "khu ruwngf raamj"), "khu rừng rậm");
        assert_eq!(render("telex", "con Voi raats"), "con Voi rất");
    }

    #[test]
    fn full_sentence_renders_correctly() {
        let keys = "Ngayf xuaw, trong mootj khu ruwngf raamj cos mootj con Voi raats hung duwx.";
        let expected = "Ngày xưa, trong một khu rừng rậm có một con Voi rất hung dữ.";
        assert_eq!(render("telex", keys), expected);
    }


    #[test]
    fn test_toggle_key_filtering() {
        assert!(is_toggle_key(evdev::Key::KEY_SPACE, "space"));
        assert!(is_toggle_key(evdev::Key::KEY_LEFTCTRL, "space"));
        assert!(!is_toggle_key(evdev::Key::KEY_T, "space"));
        assert!(is_toggle_key(evdev::Key::KEY_LEFTSHIFT, "shift"));
        assert!(is_toggle_key(evdev::Key::KEY_RIGHTSHIFT, "shift"));
    }

    #[test]
    fn case_follows_shift_and_caps_lock() {
        // Plain typing stays lowercase.
        assert_eq!(apply_case('a', false, false), 'a');
        // Shift alone uppercases.
        assert_eq!(apply_case('a', true, false), 'A');
        // CapsLock alone uppercases.
        assert_eq!(apply_case('a', false, true), 'A');
        // Shift cancels CapsLock, as on any other keyboard.
        assert_eq!(apply_case('a', true, true), 'a');
        // Non-letters are untouched in every combination.
        for &(shift, caps) in &[(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(apply_case('1', shift, caps), '1');
            assert_eq!(apply_case(' ', shift, caps), ' ');
        }
        // Already-uppercase input never double-converts.
        assert_eq!(apply_case('A', true, false), 'A');
        assert_eq!(apply_case('A', true, true), 'A');
    }
}
