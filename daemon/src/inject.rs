use vietc_protocol::inject::{InjectResult, OutputMethod};
use vietc_protocol::KeyInjector;

use crate::commands::OutputCommand;
use crate::config::Config;
use crate::display;
use crate::log::log_info;

use std::sync::atomic::{AtomicBool, Ordering};

/// Logs the "smooth requested but unsupported backend" warning only once per
/// daemon lifetime so the event is surfaced without spamming the log.
static SMOOTH_UNSUPPORTED_LOGGED: AtomicBool = AtomicBool::new(false);

/// Resolve the output method for `app_id` from `config` and install it on the
/// injector before a replacement is executed. Returns the method that is
/// actually in effect.
///
/// If `smooth` is requested but the backend cannot provide it (no uinput, or
/// not a Wayland session), the problem is logged once and the injector falls
/// back to `Default`, so typing keeps working.
pub fn apply_output_method(
    injector: &dyn KeyInjector,
    config: &Config,
    app_id: &str,
) -> OutputMethod {
    let method = config.output_method_for(app_id);
    let result = injector.set_output_method(method);
    if method == OutputMethod::Smooth && result != InjectResult::Success {
        if !SMOOTH_UNSUPPORTED_LOGGED.swap(true, Ordering::Relaxed) {
            log_info(&format!(
                "[vietc] smooth output requested for '{}' but this backend does not support it — using default",
                app_id
            ));
        }
        injector.set_output_method(OutputMethod::Default);
        return OutputMethod::Default;
    }
    method
}

pub fn execute_commands(
    injector: &dyn KeyInjector,
    commands: &[OutputCommand],
) {
    let mut pending_backspaces: usize = 0;
    let mut pending_text = String::new();

    for cmd in commands {
        match cmd {
            OutputCommand::Backspace(count) => {
                pending_backspaces += count;
            }
            OutputCommand::Type(text) => {
                pending_text.push_str(text);
            }
        }
    }

    if pending_backspaces > 0 || !pending_text.is_empty() {
        let _ = injector.inject_replacement(pending_backspaces, &pending_text);
    } else if !commands.is_empty() {
        let _ = injector.inject_replacement(pending_backspaces, &pending_text);
    }

    injector.flush();
}

pub fn create_injector(
    display: display::DisplayServer,
) -> Result<Box<dyn KeyInjector>, Box<dyn std::error::Error>> {
    match vietc_protocol::uinput_monitor::UinputInjector::new("vietc") {
        Ok(injector) => {
            log_info("[vietc] Using uinput injection");
            return Ok(Box::new(injector));
        }
        Err(e) => {
            log_info(&format!("[vietc] uinput not available: {}", e));
        }
    }

    if vietc_protocol::uinput_client::UinputClient::is_available() {
        log_info("[vietc] Using uinputd socket injection");
        return Ok(Box::new(vietc_protocol::uinput_client::UinputClient));
    }

    #[cfg(feature = "x11")]
    if std::env::var("DISPLAY").is_ok() {
        // On Wayland-with-XWayland, XTEST injection is rootless (like ibus-x11).
        match vietc_protocol::x11_inject::X11Injector::new() {
            Ok(injector) => {
                log_info("[vietc] Using X11 injection (fallback)");
                return Ok(Box::new(injector));
            }
            Err(e) => {
                log_info(&format!("[vietc] X11 not available: {}", e));
            }
        }
    }

    Err("No injection backend available".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Recording fake injector: implements `KeyInjector` and records every
    /// call, so tests never touch real wtype/uinput/clipboard.
    #[derive(Default)]
    struct RecordingFakeInjector {
        calls: RefCell<Vec<String>>,
        smooth_supported: bool,
    }

    impl RecordingFakeInjector {
        fn new(smooth_supported: bool) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                smooth_supported,
            }
        }

        fn recorded(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
    }

    impl KeyInjector for RecordingFakeInjector {
        fn send_backspace(&self) -> InjectResult {
            self.calls.borrow_mut().push("backspace".into());
            InjectResult::Success
        }

        fn send_char(&self, ch: char) -> InjectResult {
            self.calls.borrow_mut().push(format!("char:{ch}"));
            InjectResult::Success
        }

        fn send_string(&self, s: &str) -> InjectResult {
            self.calls.borrow_mut().push(format!("string:{s}"));
            InjectResult::Success
        }

        fn flush(&self) -> InjectResult {
            self.calls.borrow_mut().push("flush".into());
            InjectResult::Success
        }

        fn set_output_method(&self, method: OutputMethod) -> InjectResult {
            self.calls.borrow_mut().push(format!("set_method:{}", method.as_str()));
            if method == OutputMethod::Smooth && !self.smooth_supported {
                return InjectResult::NotSupported;
            }
            InjectResult::Success
        }
    }

    fn config_with_override(app_id: &str, method: &str) -> Config {
        let toml = format!(
            "[[output_overrides]]\napp_id = \"{app_id}\"\nmethod = \"{method}\"\n"
        );
        toml::from_str(&toml).unwrap()
    }

    #[test]
    fn apply_output_method_selects_smooth_for_matching_app() {
        let config = config_with_override("google-chrome", "smooth");
        let injector = RecordingFakeInjector::new(true);
        assert_eq!(
            apply_output_method(&injector, &config, "Google-Chrome"),
            OutputMethod::Smooth
        );
        assert_eq!(injector.recorded(), vec!["set_method:smooth"]);
    }

    #[test]
    fn apply_output_method_keeps_default_for_non_matching_app() {
        let config = config_with_override("google-chrome", "smooth");
        let injector = RecordingFakeInjector::new(true);
        assert_eq!(
            apply_output_method(&injector, &config, "kitty"),
            OutputMethod::Default
        );
        assert_eq!(injector.recorded(), vec!["set_method:default"]);
    }

    #[test]
    fn apply_output_method_unsupported_smooth_falls_back_to_default() {
        let config = config_with_override("google-chrome", "smooth");
        let injector = RecordingFakeInjector::new(false);
        assert_eq!(
            apply_output_method(&injector, &config, "google-chrome"),
            OutputMethod::Default
        );
        assert_eq!(
            injector.recorded(),
            vec!["set_method:smooth", "set_method:default"]
        );
    }

    #[test]
    fn execute_commands_uses_default_replacement_unchanged() {
        let injector = RecordingFakeInjector::new(true);
        let commands = [
            OutputCommand::Backspace(3),
            OutputCommand::Type("rùa".to_string()),
        ];
        execute_commands(&injector, &commands);
        assert_eq!(
            injector.recorded(),
            vec![
                "backspace".to_string(),
                "backspace".to_string(),
                "backspace".to_string(),
                "string:rùa".to_string(),
                "flush".to_string(),
            ]
        );
    }
}
