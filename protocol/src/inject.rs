// SPDX-License-Identifier: MIT
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    Press,
    Release,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: u32,
    pub value: char,
    pub action: KeyAction,
}

impl KeyEvent {
    pub fn press(code: u32, value: char) -> Self {
        Self {
            code,
            value,
            action: KeyAction::Press,
        }
    }

    pub fn release(code: u32, value: char) -> Self {
        Self {
            code,
            value,
            action: KeyAction::Release,
        }
    }

    pub fn is_press(&self) -> bool {
        self.action == KeyAction::Press
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectResult {
    Success,
    Failed,
    NotSupported,
}

impl InjectResult {
    pub fn is_ok(&self) -> bool {
        *self == InjectResult::Success
    }
}

/// How a replacement is injected into the focused application.
///
/// - `Default`: the historical path (backspaces + text; wtype for Unicode on
///   Wayland, clipboard as a last resort).
/// - `Smooth`: fcitx5-lotus style "Uinput (Smooth)" — commit an anchor
///   character (`U+202F`) on the same Wayland text channel as the replacement,
///   delete `backspaces + 1` via uinput, then type the replacement. Opt-in per
///   app via `[[output_overrides]]` to work around Chromium omnibox character
///   duplication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMethod {
    Default,
    Smooth,
}

impl OutputMethod {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "default" => Some(Self::Default),
            "smooth" => Some(Self::Smooth),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Smooth => "smooth",
        }
    }
}

impl Default for OutputMethod {
    fn default() -> Self {
        Self::Default
    }
}

/// The anchor character committed through the text channel at the start of a
/// smooth replacement (NARROW NO-BREAK SPACE, U+202F). It is deleted along with
/// the composed text by the following backspaces.
pub const SMOOTH_ANCHOR: &str = "\u{202F}";

/// Execute a `Smooth` replacement (fcitx5-lotus "Uinput (Smooth)" style):
///
/// 1. commit `SMOOTH_ANCHOR` through the text channel (`send_string`);
/// 2. send `backspaces + 1` key events through the keyboard channel — the
///    anchor is deleted too;
/// 3. send the replacement text through the same text channel.
///
/// Never falls back to a clipboard after the deletion has been issued. If any
/// step fails, stop immediately: do not replay the deletion and do not paste
/// into whatever field now has focus.
pub fn run_smooth_replacement(
    injector: &dyn KeyInjector,
    backspaces: usize,
    text: &str,
) -> InjectResult {
    if text.is_empty() {
        // Pure deletion — nothing to anchor or type.
        return injector.send_backspaces(backspaces);
    }

    // Step 1: commit the anchor through the text channel.
    if injector.send_string(SMOOTH_ANCHOR) != InjectResult::Success {
        eprintln!(
            "[vietc] smooth: failed to commit anchor — aborting, no deletion issued"
        );
        return InjectResult::Failed;
    }

    // Step 2: delete the composed characters plus the anchor via key events.
    if injector.send_backspaces(backspaces + 1) != InjectResult::Success {
        eprintln!(
            "[vietc] smooth: deletion failed mid-way — stopping, no text sent"
        );
        return InjectResult::Failed;
    }

    // Step 3: type the replacement on the text channel. Never the clipboard
    // after the deletion has begun.
    if injector.send_string(text) != InjectResult::Success {
        eprintln!(
            "[vietc] smooth: sending text failed after deletion — stopping, no clipboard fallback"
        );
        return InjectResult::Failed;
    }

    InjectResult::Success
}

pub trait KeyInjector {
    fn send_backspace(&self) -> InjectResult;
    fn send_char(&self, ch: char) -> InjectResult;
    fn send_string(&self, s: &str) -> InjectResult;
    fn send_key_event(&self, _keycode: u16, _value: i32) -> InjectResult {
        InjectResult::NotSupported
    }
    fn set_active_window(&self, _window_class: &str) -> InjectResult {
        InjectResult::Success
    }
    /// Select how replacements are injected (`OutputMethod::Default` unless a
    /// backend supports `OutputMethod::Smooth`). Backends that cannot honour the
    /// requested method return `InjectResult::NotSupported` and keep their
    /// current method, so callers can fall back to `Default`.
    fn set_output_method(&self, _method: OutputMethod) -> InjectResult {
        InjectResult::NotSupported
    }
    /// Confirmed CapsLock lock state on the keyboard device that carries
    /// injected keys, when the backend can report it. `None` means the backend
    /// cannot confirm the compositor's lock state.
    fn caps_lock_state(&self) -> Option<bool> {
        None
    }
    /// Release every key this backend still holds down on the injection
    /// device. Called before giving the physical keyboards back to the
    /// compositor so a forwarded key can never stay stuck on the virtual one.
    fn release_held_keys(&self) -> InjectResult {
        InjectResult::Success
    }
    fn flush(&self) -> InjectResult;

    fn send_backspaces(&self, count: usize) -> InjectResult {
        for _ in 0..count {
            if self.send_backspace() != InjectResult::Success {
                return InjectResult::Failed;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        InjectResult::Success
    }

    fn inject_replacement(&self, backspaces: usize, text: &str) -> InjectResult {
        if self.send_backspaces(backspaces) != InjectResult::Success {
            return InjectResult::Failed;
        }
        self.send_string(text)
    }

    /// Record that Unicode text was pasted via clipboard (for future delete/backspace support)
    fn update_pasted_text(&self, _text: &str) -> InjectResult {
        // Stub implementation - actual text tracking happens in engine via OutputCommand::Type
        InjectResult::Success
    }
}

impl fmt::Display for InjectResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InjectResult::Success => write!(f, "Success"),
            InjectResult::Failed => write!(f, "Failed"),
            InjectResult::NotSupported => write!(f, "NotSupported"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_method_from_name() {
        assert_eq!(OutputMethod::from_name("default"), Some(OutputMethod::Default));
        assert_eq!(OutputMethod::from_name("smooth"), Some(OutputMethod::Smooth));
        // Case-insensitive.
        assert_eq!(OutputMethod::from_name("Smooth"), Some(OutputMethod::Smooth));
        assert_eq!(OutputMethod::from_name("DEFAULT"), Some(OutputMethod::Default));
        // Unknown names are rejected, not silently defaulted.
        assert_eq!(OutputMethod::from_name("clipboard"), None);
        assert_eq!(OutputMethod::from_name(""), None);
    }

    #[test]
    fn output_method_default_is_default() {
        assert_eq!(OutputMethod::default(), OutputMethod::Default);
        assert_eq!(OutputMethod::Default.as_str(), "default");
        assert_eq!(OutputMethod::Smooth.as_str(), "smooth");
    }

    /// Recording fake injector used to pin the *default* replacement path:
    /// it inherits the trait's `inject_replacement` and records every call.
    #[derive(Debug, Default)]
    struct RecordingInjector {
        calls: std::cell::RefCell<Vec<String>>,
    }

    impl RecordingInjector {
        fn record(&self, event: impl Into<String>) {
            self.calls.borrow_mut().push(event.into());
        }
    }

    impl KeyInjector for RecordingInjector {
        fn send_backspace(&self) -> InjectResult {
            self.record("backspace");
            InjectResult::Success
        }

        fn send_char(&self, ch: char) -> InjectResult {
            self.record(format!("char:{ch}"));
            InjectResult::Success
        }

        fn send_string(&self, s: &str) -> InjectResult {
            self.record(format!("string:{s}"));
            InjectResult::Success
        }

        fn flush(&self) -> InjectResult {
            self.record("flush");
            InjectResult::Success
        }
    }

    #[test]
    fn default_inject_replacement_is_backspaces_then_string() {
        let injector = RecordingInjector::default();
        let result = injector.inject_replacement(3, "rùa");
        assert_eq!(result, InjectResult::Success);
        assert_eq!(
            *injector.calls.borrow(),
            vec![
                "backspace".to_string(),
                "backspace".to_string(),
                "backspace".to_string(),
                "string:rùa".to_string(),
            ]
        );
    }

    #[test]
    fn default_inject_replacement_empty_text_only_backspaces() {
        let injector = RecordingInjector::default();
        assert_eq!(injector.inject_replacement(2, ""), InjectResult::Success);
        // Historical trait behaviour: backspaces, then send_string("") — the
        // empty string is delivered through the text channel as-is.
        assert_eq!(
            *injector.calls.borrow(),
            vec![
                "backspace".to_string(),
                "backspace".to_string(),
                "string:".to_string(),
            ]
        );
    }

    #[test]
    fn default_set_output_method_returns_not_supported() {
        // Every implementor that does not override `set_output_method` keeps
        // the default (no-op) behaviour: NotSupported, nothing recorded.
        let injector = RecordingInjector::default();
        assert_eq!(
            injector.set_output_method(OutputMethod::Smooth),
            InjectResult::NotSupported
        );
        assert!(injector.calls.borrow().is_empty());
    }

    /// Fake injector that fails a chosen call once, to exercise the smooth
    /// failure paths without any real devices.
    #[derive(Default)]
    struct FailOnceInjector {
        calls: std::cell::RefCell<Vec<String>>,
        fail_anchor: bool,
        fail_backspace_after: Option<usize>,
        fail_text: bool,
        backspaces_sent: std::cell::Cell<usize>,
    }

    impl FailOnceInjector {
        fn with_anchor_failure() -> Self {
            Self { fail_anchor: true, ..Self::default() }
        }

        fn with_backspace_failure_after(n: usize) -> Self {
            Self { fail_backspace_after: Some(n), ..Self::default() }
        }

        fn with_text_failure() -> Self {
            Self { fail_text: true, ..Self::default() }
        }
    }

    impl KeyInjector for FailOnceInjector {
        fn send_backspace(&self) -> InjectResult {
            let n = self.backspaces_sent.get();
            self.backspaces_sent.set(n + 1);
            self.calls.borrow_mut().push("backspace".into());
            if self.fail_backspace_after == Some(n + 1) {
                return InjectResult::Failed;
            }
            InjectResult::Success
        }

        fn send_char(&self, ch: char) -> InjectResult {
            self.calls.borrow_mut().push(format!("char:{ch}"));
            InjectResult::Success
        }

        fn send_string(&self, s: &str) -> InjectResult {
            self.calls.borrow_mut().push(format!("string:{s}"));
            if self.fail_anchor && s == SMOOTH_ANCHOR {
                return InjectResult::Failed;
            }
            if self.fail_text && s != SMOOTH_ANCHOR {
                return InjectResult::Failed;
            }
            InjectResult::Success
        }

        fn flush(&self) -> InjectResult {
            self.calls.borrow_mut().push("flush".into());
            InjectResult::Success
        }
    }

    #[test]
    fn smooth_replacement_sequence_is_anchor_backspaces_then_text() {
        let injector = FailOnceInjector::default();
        let result = run_smooth_replacement(&injector, 3, "rùa");
        assert_eq!(result, InjectResult::Success);
        assert_eq!(
            *injector.calls.borrow(),
            vec![
                format!("string:{SMOOTH_ANCHOR}"),
                "backspace".to_string(),
                "backspace".to_string(),
                "backspace".to_string(),
                "backspace".to_string(), // backspaces + 1 (anchor deleted too)
                "string:rùa".to_string(),
            ]
        );
        assert_eq!(injector.backspaces_sent.get(), 4);
    }

    #[test]
    fn smooth_replacement_anchor_failure_issues_no_deletion_and_no_text() {
        let injector = FailOnceInjector::with_anchor_failure();
        let result = run_smooth_replacement(&injector, 3, "rùa");
        assert_eq!(result, InjectResult::Failed);
        assert_eq!(
            *injector.calls.borrow(),
            vec![format!("string:{SMOOTH_ANCHOR}")]
        );
        assert_eq!(injector.backspaces_sent.get(), 0);
    }

    #[test]
    fn smooth_replacement_delete_failure_midway_issues_no_text() {
        let injector = FailOnceInjector::with_backspace_failure_after(2);
        let result = run_smooth_replacement(&injector, 3, "rùa");
        assert_eq!(result, InjectResult::Failed);
        let calls = injector.calls.borrow();
        // Anchor, then the deletion attempt; text must never be sent.
        assert_eq!(calls[0], format!("string:{SMOOTH_ANCHOR}"));
        assert_eq!(calls[1], "backspace");
        assert_eq!(calls[2], "backspace");
        assert!(!calls.iter().any(|c| c == "string:rùa"));
        assert!(!calls.iter().any(|c| c.contains("clipboard")));
        assert_eq!(injector.backspaces_sent.get(), 2);
    }

    #[test]
    fn smooth_replacement_text_failure_stops_without_clipboard() {
        let injector = FailOnceInjector::with_text_failure();
        let result = run_smooth_replacement(&injector, 1, "â");
        assert_eq!(result, InjectResult::Failed);
        let calls = injector.calls.borrow();
        assert_eq!(calls[0], format!("string:{SMOOTH_ANCHOR}"));
        assert_eq!(calls[1], "backspace");
        assert_eq!(calls[2], "backspace");
        assert_eq!(calls[3], "string:â");
        assert!(!calls.iter().any(|c| c.contains("clipboard")));
    }

    #[test]
    fn smooth_replacement_empty_text_only_deletes() {
        let injector = FailOnceInjector::default();
        let result = run_smooth_replacement(&injector, 2, "");
        assert_eq!(result, InjectResult::Success);
        assert_eq!(
            *injector.calls.borrow(),
            vec!["backspace".to_string(), "backspace".to_string()]
        );
    }
}
