// SPDX-License-Identifier: MIT
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;
use vietc_protocol::inject::OutputMethod;

/// One position in the native mode cycle. `En` is the engine-off state; `Vni`
/// and `Telex` are the Vietnamese input methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    En,
    Vni,
    Telex,
}

impl Mode {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "en" => Some(Self::En),
            "vni" => Some(Self::Vni),
            "telex" => Some(Self::Telex),
            _ => None,
        }
    }

    /// Map `input_method`/`terminal_input_method` the way the daemon always
    /// has: only `vni` is VNI, everything else is Telex.
    pub fn from_input_method(method: &str) -> Self {
        match method {
            "vni" => Self::Vni,
            _ => Self::Telex,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Vni => "vni",
            Self::Telex => "telex",
        }
    }
}

/// Advance one step in `cycle`. A mode missing from the cycle (e.g. VNI in a
/// two-mode EN/Telex cycle) falls back to the first entry.
pub fn next_mode(current: Mode, cycle: &[Mode]) -> Mode {
    match cycle.iter().position(|mode| *mode == current) {
        Some(index) => cycle[(index + 1) % cycle.len()],
        None => cycle.first().copied().unwrap_or(Mode::En),
    }
}

pub fn default_mode_cycle() -> Vec<Mode> {
    vec![Mode::En, Mode::Vni, Mode::Telex]
}

fn deserialize_mode_cycle<'de, D>(deserializer: D) -> Result<Vec<Mode>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let names = Vec::<String>::deserialize(deserializer)?;
    if names.is_empty() {
        return Err(D::Error::custom("mode_cycle must not be empty"));
    }
    let mut cycle = Vec::with_capacity(names.len());
    for name in names {
        let mode = Mode::from_name(&name)
            .ok_or_else(|| D::Error::custom(format!("unknown mode_cycle entry: {}", name)))?;
        if cycle.contains(&mode) {
            return Err(D::Error::custom(format!(
                "duplicate mode_cycle entry: {}",
                name
            )));
        }
        cycle.push(mode);
    }
    Ok(cycle)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputOverride {
    /// Normalised (trimmed, lowercased) app id/class to match exactly.
    pub app_id: String,
    pub method: OutputMethod,
}

fn deserialize_output_overrides<'de, D>(deserializer: D) -> Result<Vec<OutputOverride>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;

    #[derive(Deserialize)]
    struct Raw {
        app_id: String,
        method: String,
    }

    let raws = Vec::<Raw>::deserialize(deserializer)?;
    let mut out = Vec::with_capacity(raws.len());
    let mut seen = HashSet::new();
    for raw in raws {
        let app_id = raw.app_id.trim().to_lowercase();
        if app_id.is_empty() {
            return Err(D::Error::custom(
                "output_overrides: app_id must not be empty",
            ));
        }
        if !seen.insert(app_id.clone()) {
            return Err(D::Error::custom(format!(
                "output_overrides: duplicate app_id: {}",
                app_id
            )));
        }
        let method = OutputMethod::from_name(&raw.method).ok_or_else(|| {
            D::Error::custom(format!("output_overrides: unknown method: {}", raw.method))
        })?;
        out.push(OutputOverride { app_id, method });
    }
    Ok(out)
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct Config {
    #[serde(default = "default_input_method")]
    pub input_method: String,

    /// When a plain `w` that marks no vowel types `ư` instead (Telex only).
    /// Accepts `true`/`false` or a mode name: `non_start` (default: keep a `w`
    /// that starts a word, so English words survive), `everywhere` (upstream
    /// "Telex W") or `disabled`/`false` (turn the rule off).
    #[serde(default = "default_w2u", deserialize_with = "deserialize_w2u")]
    pub w2u: String,

    /// Order the native toggle walks through. Names are lowercase: `en`,
    /// `vni`, `telex`. Omitted keeps `["en", "vni", "telex"]`.
    #[serde(
        default = "default_mode_cycle",
        deserialize_with = "deserialize_mode_cycle"
    )]
    pub mode_cycle: Vec<Mode>,

    #[serde(default = "default_toggle_key")]
    pub toggle_key: String,

    #[serde(default = "default_toggle_method_key")]
    pub toggle_method_key: String,

    #[serde(default = "default_start_enabled")]
    pub start_enabled: bool,

    #[serde(default)]
    pub auto_restore: AutoRestoreConfig,

    #[serde(default)]
    pub password_detection: PasswordDetectionConfig,

    #[serde(default)]
    pub app_state: AppStateConfig,

    #[serde(default)]
    pub macros: HashMap<String, String>,

    #[serde(default = "default_true")]
    pub grab: bool,

    #[serde(default = "default_false")]
    pub debug: bool,

    /// Run vietc as a native IBus engine (compositor-approved input method that
    /// covers X11/XWayland *and* native-Wayland GNOME apps). Requires an
    /// ibus-daemon to be available/running on the session bus.
    #[serde(default = "default_false")]
    pub ibus_engine: bool,

    /// Aux controller mode: Bamboo (or any external IBus engine) performs the
    /// Vietnamese composition, and vietc only switches the active IBus engine
    /// per focused app and password field (app-aware on/off + password
    /// detection). vietc registers no IBus component in this mode.
    #[serde(default = "default_false")]
    pub controller_mode: bool,

    /// Workaround for a stuck/auto-repeating keyboard that emits every keystroke
    /// twice. When enabled, a keystroke that repeats the previous one within
    /// `deduplicate_window_ms` is dropped before it reaches the engine. Safe for
    /// Vietnamese typing because the language has no words with consecutive
    /// identical letters (digraphs use distinct letters).
    #[serde(default = "default_false")]
    pub deduplicate_keys: bool,

    /// When `deduplicate_keys` is on, also drop a key equal to the one two
    /// positions back (e.g. an IBus double-delivery that arrives as
    /// `k h k h o h o a a`). This collapses replayed input but also legitimate
    /// `a-b-a` words ("dad", "tat", "mom", "book", "kayak"), so it is opt-in on
    /// top of `deduplicate_keys`.
    #[serde(default = "default_false")]
    pub deduplicate_two_back: bool,

    #[serde(default = "default_dedup_window_ms")]
    pub deduplicate_window_ms: u64,

    /// Auto-enable IBus engine on Ubuntu GNOME Wayland where zwp_input_method_v2
    /// is unavailable (Mutter). When true (default), vietc will prefer the IBus
    /// path on GNOME Wayland even if `ibus_engine` is not explicitly set. This
    /// mirrors Funput's strategy on Ubuntu: be an IBus engine, don't fight it.
    /// Set to `false` to force the legacy X11/evdev path.
    #[serde(default = "default_true")]
    pub auto_ibus: bool,

    /// Per-app output-method overrides (e.g. use the `smooth` Unicode path in
    /// Chromium's omnibox). `app_id` is matched exactly (case-insensitive)
    /// against the focused window's class/app-id; absent rules default to
    /// `OutputMethod::Default`.
    #[serde(
        default,
        deserialize_with = "deserialize_output_overrides"
    )]
    pub output_overrides: Vec<OutputOverride>,
}

fn default_dedup_window_ms() -> u64 {
    120
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct PasswordDetectionConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde(default = "default_true")]
    pub check_atspi2: bool,

    #[serde(default = "default_true")]
    pub check_window_title: bool,

    #[serde(default = "default_title_keywords")]
    pub title_keywords: Vec<String>,

    #[serde(default = "default_password_apps")]
    pub password_apps: Vec<String>,
}

impl Default for PasswordDetectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            check_atspi2: true,
            check_window_title: true,
            title_keywords: default_title_keywords(),
            password_apps: default_password_apps(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct AutoRestoreConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde(default = "default_restore_keys")]
    pub trigger_keys: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct AppStateConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde(default)]
    pub english_apps: Vec<String>,

    #[serde(default)]
    pub vietnamese_apps: Vec<String>,

    #[serde(default = "default_bypass_apps")]
    pub bypass_apps: Vec<String>,

    /// Programs whose process tree disables the IME entirely, matched against
    /// the focused window's executable name and its ancestors. Games launched
    /// by a launcher are covered even when their window has no useful class:
    /// `lutris` catches every Lutris-launched game (wine/Proton or native) and
    /// `darling` catches the Darling LoL client.
    #[serde(default = "default_game_apps")]
    pub game_apps: Vec<String>,

    /// Desktop apps that end the game walk. A window belonging to these (or to
    /// anything above them in the process tree) keeps the IME — so the Lutris
    /// or Steam client window is never bypassed, even though it launches games.
    #[serde(default = "default_game_stop")]
    pub game_stop: Vec<String>,

    #[serde(default = "default_terminal_apps")]
    pub terminal_apps: Vec<String>,

    #[serde(default = "default_terminal_method")]
    pub terminal_input_method: String,
}

impl Default for AutoRestoreConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            trigger_keys: default_restore_keys(),
        }
    }
}

impl Default for AppStateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            english_apps: default_english_apps(),
            vietnamese_apps: default_vietnamese_apps(),
            bypass_apps: default_bypass_apps(),
            game_apps: default_game_apps(),
            game_stop: default_game_stop(),
            terminal_apps: default_terminal_apps(),
            terminal_input_method: default_terminal_method(),
        }
    }
}

fn default_input_method() -> String {
    "vni".into()
}
fn default_w2u() -> String {
    "non_start".into()
}

/// `w2u` takes a mode name or a bare boolean, so `w2u = false` turns the rule
/// off instead of failing to parse (a daemon that cannot parse its config does
/// not start). Unknown names keep the engine's fallback (`disabled`).
fn deserialize_w2u<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Value {
        Bool(bool),
        Name(String),
    }

    Ok(match Value::deserialize(deserializer)? {
        Value::Bool(true) => "everywhere".into(),
        Value::Bool(false) => "disabled".into(),
        Value::Name(name) if name.trim().is_empty() => default_w2u(),
        Value::Name(name) => name,
    })
}
fn default_toggle_key() -> String {
    "space".into()
}
fn default_toggle_method_key() -> String {
    "space".into()
}
fn default_start_enabled() -> bool {
    false
}
fn default_true() -> bool {
    true
}
fn default_false() -> bool {
    false
}
fn default_restore_keys() -> Vec<String> {
    vec!["space".into(), "escape".into()]
}
fn default_title_keywords() -> Vec<String> {
    vec![
        "password".into(),
        "passphrase".into(),
        "secret".into(),
        "mật khẩu".into(),
        "mk".into(),
        "sudo".into(),
    ]
}
fn default_password_apps() -> Vec<String> {
    vec![
        "pinentry".into(),
        "pinentry-gtk-2".into(),
        "pinentry-qt".into(),
        "lxqt-sudo".into(),
        "kdesudo".into(),
        "gksudo".into(),
        "polkit-gnome-authentication-agent-1".into(),
        "kwallet".into(),
        "gnome-keyring".into(),
        "ssh-askpass".into(),
    ]
}

fn default_english_apps() -> Vec<String> {
    vec![
        "code".into(),
        "jetbrains".into(),
        "intellij".into(),
        "pycharm".into(),
        "webstorm".into(),
        "vim".into(),
        "nvim".into(),
    ]
}

fn default_bypass_apps() -> Vec<String> {
    vec![
        "steam".into(),
        "dota".into(),
        "csgo".into(),
        "minecraft".into(),
        "factorio".into(),
    ]
}

/// Launchers whose games must never see the IME. Matched against the process
/// tree, so they cover wine/Proton titles that a window-class rule would miss:
/// `lutris` every Lutris game, `steam` every Steam game (the game runs as a
/// child of the Steam client), `darling` the Darling LoL client.
fn default_game_apps() -> Vec<String> {
    vec![
        "umu".into(),
        "proton".into(),
        "wine".into(),
        "steamapps".into(),
        "darling".into(),
    ]
}

/// The desktop launchers. The walk up from a game stops here, so their own
/// windows keep the IME; only the game runtime below them is bypassed.
fn default_game_stop() -> Vec<String> {
    vec!["lutris".into(), "steam".into()]
}

fn default_terminal_apps() -> Vec<String> {
    vec![
        "terminal".into(),
        "kitty".into(),
        "alacritty".into(),
        "foot".into(),
        "wezterm".into(),
        "konsole".into(),
        "gnome-terminal".into(),
        "gnome-terminal-server".into(),
        "ptyxis".into(),
        "kgx".into(),
        "st".into(),
        "urxvt".into(),
        "xterm".into(),
        "termite".into(),
        "terminator".into(),
        "tilix".into(),
        "deepin-terminal".into(),
        "pantheon-terminal".into(),
        "blackbox".into(),
        "contour".into(),
        "cool-retro-term".into(),
    ]
}

fn default_terminal_method() -> String {
    "vni".into()
}

fn default_vietnamese_apps() -> Vec<String> {
    vec![
        "telegram".into(),
        "discord".into(),
        "slack".into(),
        "zalo".into(),
        "olaz".into(),
        "firefox".into(),
        "chromium".into(),
        "thunderbird".into(),
        "gedit".into(),
        "gnome-text-editor".into(),
        "org.gnome.TextEditor".into(),
    ]
}

impl Config {
    /// Resolve the output method for the focused app id/class. Matching is
    /// exact and case-insensitive; an empty or unknown app id/class always
    /// falls back to `OutputMethod::Default`. `google-chrome-dev` and `kitty`
    /// never match a `google-chrome` rule because the whole string must equal.
    pub fn output_method_for(&self, app_id: &str) -> OutputMethod {
        let norm = app_id.trim().to_lowercase();
        if norm.is_empty() {
            return OutputMethod::Default;
        }
        self.output_overrides
            .iter()
            .find(|o| o.app_id == norm)
            .map(|o| o.method)
            .unwrap_or(OutputMethod::Default)
    }

    pub fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let paths = [
            dirs().map(|d| d.join("vietc").join("config.toml")),
            Some(PathBuf::from("vietc.toml")),
            // AppImage bundled config: <exe dir>/../../etc/vietc/config.toml
            std::env::current_exe().ok().and_then(|exe| {
                exe.parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.parent())
                    .map(|p| p.join("etc").join("vietc").join("config.toml"))
            }),
        ];

        for path in paths.into_iter().flatten() {
            if path.exists() {
                let content = fs::read_to_string(&path)?;
                let config: Config = toml::from_str(&content)?;
                eprintln!("[vietc] Loaded config from: {}", path.display());
                return Ok(config);
            }
        }

        eprintln!("[vietc] Using default config");
        Ok(Self::default())
    }

    pub fn load_from(path: &std::path::Path) -> Result<Self, Box<dyn std::error::Error>> {
        let content = fs::read_to_string(path)?;
        let config: Config = toml::from_str(&content)?;
        Ok(config)
    }
}

impl Default for Config {
    fn default() -> Self {
        let mut macros = HashMap::new();
        macros.insert("ko".into(), "không".into());
        macros.insert("kc".into(), "không có".into());
        macros.insert("ko dc".into(), "không được".into());
        macros.insert("dc".into(), "được".into());
        macros.insert("ng".into(), "người".into());
        macros.insert("nk".into(), "như".into());
        macros.insert("vs".into(), "với".into());
        macros.insert("lm".into(), "làm".into());
        macros.insert("rd".into(), "rất".into());
        macros.insert("bt".into(), "biết".into());

        Self {
            input_method: default_input_method(),
            w2u: default_w2u(),
            mode_cycle: default_mode_cycle(),
            toggle_key: default_toggle_key(),
            toggle_method_key: default_toggle_method_key(),
            start_enabled: default_start_enabled(),
            auto_restore: AutoRestoreConfig::default(),
            password_detection: PasswordDetectionConfig::default(),
            app_state: AppStateConfig::default(),
            macros,
            grab: true,
            debug: false,
            ibus_engine: false,
            controller_mode: false,
            deduplicate_keys: false,
            deduplicate_two_back: false,
            deduplicate_window_ms: default_dedup_window_ms(),
            auto_ibus: true,
            output_overrides: Vec::new(),
        }
    }
}

fn dirs() -> Option<PathBuf> {
    std::env::var("XDG_CONFIG_HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config"))
        })
}

pub fn find_config_path() -> PathBuf {
    let paths = [
        dirs().map(|d| d.join("vietc").join("config.toml")),
        Some(PathBuf::from("vietc.toml")),
        std::env::current_exe().ok().and_then(|exe| {
            exe.parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.parent())
                .map(|p| p.join("etc").join("vietc").join("config.toml"))
        }),
    ];

    for path in paths.into_iter().flatten() {
        if path.exists() {
            return path;
        }
    }

    // Default to user config path
    dirs()
        .map(|d| d.join("vietc").join("config.toml"))
        .unwrap_or_else(|| PathBuf::from("vietc.toml"))
}

/// Heuristic: should vietc prefer the native IBus engine on this session?
/// This is the Ubuntu/GNOME Wayland fix: Mutter does NOT expose
/// `zwp_input_method_v2`, so the Wayland IM path can never work. The
/// compositor-approved replacement is IBus (which GNOME already runs).
/// We mirror Funput's Linux strategy: on GNOME Wayland, be an IBus engine.
pub fn should_use_ibus_engine(config: &Config) -> bool {
    if config.controller_mode {
        return false;
    }
    if config.ibus_engine {
        return true;
    }
    if !config.auto_ibus {
        return false;
    }
    // Respect explicit env override for testing / debugging.
    if let Ok(v) = std::env::var("VIETC_FORCE_IBUS") {
        match v.to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => return true,
            "0" | "false" | "no" | "off" => return false,
            _ => {}
        }
    }
    is_gnome_wayland_session() || is_ubuntu_wayland_session()
}

fn is_gnome_wayland_session() -> bool {
    // Check WAYLAND_DISPLAY + GNOME markers (Ubuntu default)
    let is_wayland = std::env::var("WAYLAND_DISPLAY").is_ok()
        || std::env::var("XDG_SESSION_TYPE")
            .map(|v| v.to_lowercase().contains("wayland"))
            .unwrap_or(false);
    if !is_wayland {
        return false;
    }
    if std::env::var("XDG_CURRENT_DESKTOP")
        .map(|v| v.to_lowercase().contains("gnome"))
        .unwrap_or(false)
    {
        return true;
    }
    // Fallback: gnome-shell running implies GNOME session
    if std::process::Command::new("pgrep")
        .args(["-x", "gnome-shell"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return true;
    }
    false
}

fn is_ubuntu_wayland_session() -> bool {
    let is_wayland = std::env::var("WAYLAND_DISPLAY").is_ok()
        || std::env::var("XDG_SESSION_TYPE")
            .map(|v| v.to_lowercase().contains("wayland"))
            .unwrap_or(false);
    if !is_wayland {
        return false;
    }
    if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
        let lower = content.to_lowercase();
        if lower.contains("id=ubuntu") || lower.contains("id=debian") || lower.contains("id=linuxmint") {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use vietc_engine::W2uMode;

    #[test]
    fn w2u_defaults_to_non_start_and_accepts_names_or_booleans() {
        let default: Config = toml::from_str("").expect("empty config");
        // Word-initial `w` must survive by default, or common English words
        // break: `was` → `ứa`, `own` → `ơn`, `cow` → `cơ`.
        assert_eq!(default.w2u, "non_start");

        let disabled: Config = toml::from_str("w2u = \"disabled\"").expect("disabled");
        assert_eq!(disabled.w2u, "disabled");

        let non_start: Config = toml::from_str("w2u = \"non_start\"").expect("non_start");
        assert_eq!(non_start.w2u, "non_start");

        let everywhere: Config =
            toml::from_str("w2u = \"everywhere\"").expect("everywhere");
        assert_eq!(everywhere.w2u, "everywhere");

        // A bare boolean turns the rule off / on without a mode name.
        let off: Config = toml::from_str("w2u = false").expect("w2u = false");
        assert_eq!(off.w2u, "disabled");
        assert_eq!(W2uMode::from_name(&off.w2u), W2uMode::Disabled);

        let on: Config = toml::from_str("w2u = true").expect("w2u = true");
        assert_eq!(on.w2u, "everywhere");

        // Every spelling of "off" must actually disable the engine rule.
        for off_text in ["w2u = false", "w2u = \"disabled\"", "w2u = \"off\""] {
            let config: Config = toml::from_str(off_text).expect(off_text);
            assert_eq!(
                W2uMode::from_name(&config.w2u),
                W2uMode::Disabled,
                "{off_text}"
            );
        }
        // And every spelling of "on" must enable it, so the flag cannot silently
        // fall back to the default.
        for on_text in ["w2u = true", "w2u = \"everywhere\"", "w2u = \"on\""] {
            let config: Config = toml::from_str(on_text).expect(on_text);
            assert_eq!(
                W2uMode::from_name(&config.w2u),
                W2uMode::Everywhere,
                "{on_text}"
            );
        }
    }

    #[test]
    fn parse_full_config() {
        let toml = r#"
input_method = "vni"
toggle_key = "shift"
start_enabled = false

[auto_restore]
enabled = false

[app_state]
enabled = true
english_apps = ["code", "vim"]
vietnamese_apps = ["telegram", "discord"]

[macros]
ko = "không"
dc = "được"
vs = "với"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.input_method, "vni");
        assert_eq!(config.toggle_key, "shift");
        assert!(!config.start_enabled); // explicitly set to false in test toml
        assert!(!config.auto_restore.enabled);
        assert!(config.app_state.enabled);
        assert_eq!(config.app_state.english_apps, vec!["code", "vim"]);
        assert_eq!(
            config.app_state.vietnamese_apps,
            vec!["telegram", "discord"]
        );
        assert_eq!(config.macros.get("ko").unwrap(), "không");
        assert_eq!(config.macros.get("dc").unwrap(), "được");
        assert_eq!(config.macros.get("vs").unwrap(), "với");
    }

    #[test]
    fn parse_empty_config_uses_defaults() {
        let toml = "";
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.input_method, "vni");
        assert_eq!(config.toggle_key, "space");
        assert!(!config.start_enabled); // default is false (EN typing first)
        assert!(!config.auto_restore.enabled);
        assert!(config.app_state.enabled);
        assert!(!config.app_state.english_apps.is_empty());
        assert!(!config.app_state.vietnamese_apps.is_empty());
    }

    #[test]
    fn parse_partial_config() {
        let toml = r#"
input_method = "vni"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.input_method, "vni");
        assert_eq!(config.toggle_key, "space"); // default
        assert!(!config.start_enabled); // default is false (EN typing first)
    }

    #[test]
    fn parse_macros_only() {
        let toml = r#"
[macros]
hello = "world"
foo = "bar"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.macros.len(), 2);
        assert_eq!(config.macros.get("hello").unwrap(), "world");
        assert_eq!(config.macros.get("foo").unwrap(), "bar");
    }

    #[test]
    fn parse_empty_macros() {
        let toml = r#"
[macros]
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(config.macros.is_empty());
    }

    #[test]
    fn parse_app_lists() {
        let toml = r#"
[app_state]
english_apps = ["vim", "neovim"]
vietnamese_apps = ["zalo", "messenger"]
bypass_apps = ["steam"]
terminal_apps = ["kitty"]
terminal_input_method = "telex"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.app_state.english_apps, vec!["vim", "neovim"]);
        assert_eq!(config.app_state.vietnamese_apps, vec!["zalo", "messenger"]);
        assert_eq!(config.app_state.bypass_apps, vec!["steam"]);
        assert_eq!(config.app_state.terminal_apps, vec!["kitty"]);
        assert_eq!(config.app_state.terminal_input_method, "telex");
    }

    #[test]
    fn default_config_has_macros() {
        let config = Config::default();
        assert!(config.macros.contains_key("ko"));
        assert!(config.macros.contains_key("dc"));
        assert!(config.macros.contains_key("vs"));
        assert!(config.macros.contains_key("lm"));
    }

    #[test]
    fn default_config_english_apps() {
        let config = Config::default();
        assert!(config.app_state.english_apps.contains(&"code".to_string()));
        assert!(config.app_state.english_apps.contains(&"vim".to_string()));
    }

    #[test]
    fn game_apps_default_and_parsing() {
        let default: Config = toml::from_str("").expect("empty config");
        assert_eq!(
            default.app_state.game_apps,
            vec!["umu", "proton", "wine", "steamapps", "darling"]
        );
        assert_eq!(default.app_state.game_stop, vec!["lutris", "steam"]);

        let parsed: Config = toml::from_str(
            "[app_state]\ngame_apps = [\"lutris\", \"darling\", \"bottles\"]\n",
        )
        .expect("game_apps parses");
        assert_eq!(
            parsed.app_state.game_apps,
            vec!["lutris", "darling", "bottles"]
        );

        // An empty list turns the process-tree bypass off without touching
        // `bypass_apps`.
        let empty: Config = toml::from_str("[app_state]\ngame_apps = []\n").expect("empty list");
        assert!(empty.app_state.game_apps.is_empty());
    }

    #[test]
    fn default_config_bypass_apps() {
        let config = Config::default();
        assert!(config.app_state.bypass_apps.contains(&"steam".to_string()));
        assert!(!config
            .app_state
            .bypass_apps
            .contains(&"kitty".to_string()));
    }

    #[test]
    fn default_config_terminal_apps() {
        let config = Config::default();
        assert!(config.app_state.terminal_apps.contains(&"kitty".to_string()));
        assert!(config.app_state.terminal_apps.contains(&"gnome-terminal".to_string()));
        assert_eq!(config.app_state.terminal_input_method, "vni");
    }

    #[test]
    fn parse_terminal_config() {
        let toml = r#"
[app_state]
terminal_apps = ["foot", "alacritty"]
terminal_input_method = "telex"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.app_state.terminal_apps, vec!["foot", "alacritty"]);
        assert_eq!(config.app_state.terminal_input_method, "telex");
    }

    #[test]
    fn default_config_vietnamese_apps() {
        let config = Config::default();
        assert!(config
            .app_state
            .vietnamese_apps
            .contains(&"telegram".to_string()));
        assert!(config
            .app_state
            .vietnamese_apps
            .contains(&"firefox".to_string()));
    }

    #[test]
    fn parse_auto_restore_config() {
        let toml = r#"
[auto_restore]
enabled = false
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(!config.auto_restore.enabled);
    }

    #[test]
    fn parse_invalid_toml_fails() {
        let toml = "this is not valid toml {{{";
        let result = toml::from_str::<Config>(toml);
        assert!(result.is_err());
    }

    #[test]
    fn parse_unknown_fields_ignored() {
        let toml = r#"
input_method = "telex"
unknown_field = "value"
"#;
        // serde's default deny_unknown_fields is not set, so this should work
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.input_method, "telex");
    }

    #[test]
    fn parse_password_detection() {
        let toml = r#"
[password_detection]
enabled = true
check_atspi2 = true
check_window_title = true
title_keywords = ["password", "passphrase"]
password_apps = ["pinentry", "kwallet"]
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert!(config.password_detection.enabled);
        assert!(config.password_detection.check_atspi2);
        assert_eq!(config.password_detection.title_keywords, vec!["password", "passphrase"]);
        assert_eq!(config.password_detection.password_apps, vec!["pinentry", "kwallet"]);
    }

    #[test]
    fn parse_toggle_method_key() {
        let toml = r#"
toggle_method_key = "shift"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.toggle_method_key, "shift");
    }

    #[test]
    fn mode_cycle_rejects_invalid_lists() {
        for toml in [
            r#"mode_cycle = []"#,
            r#"mode_cycle = ["en", "en"]"#,
            r#"mode_cycle = ["en", "unknown"]"#,
        ] {
            assert!(
                toml::from_str::<Config>(toml).is_err(),
                "should reject {toml}"
            );
        }
    }

    #[test]
    fn mode_cycle_default_keeps_legacy_order() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.mode_cycle, vec![Mode::En, Mode::Vni, Mode::Telex]);

        let mut mode = Mode::En;
        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(mode);
            mode = next_mode(mode, &config.mode_cycle);
        }
        assert_eq!(seen, vec![Mode::En, Mode::Vni, Mode::Telex, Mode::En]);
    }

    #[test]
    fn mode_cycle_custom_two_modes_alternates() {
        let config: Config = toml::from_str(r#"mode_cycle = ["en", "telex"]"#).unwrap();
        assert_eq!(config.mode_cycle, vec![Mode::En, Mode::Telex]);
        assert_eq!(next_mode(Mode::En, &config.mode_cycle), Mode::Telex);
        assert_eq!(next_mode(Mode::Telex, &config.mode_cycle), Mode::En);
    }

    #[test]
    fn mode_cycle_explicit_vni_outside_cycle_goes_to_en() {
        assert_eq!(next_mode(Mode::Vni, &[Mode::En, Mode::Telex]), Mode::En);
    }

    #[test]
    fn mode_cycle_loops_repeat() {
        let cycle = [Mode::En, Mode::Telex];
        let mut mode = Mode::En;
        for _ in 0..5 {
            mode = next_mode(mode, &cycle);
        }
        assert_eq!(mode, Mode::Telex);
    }

    #[test]
    fn default_grab_and_dedup_settings() {
        let def = Config::default();
        assert!(def.grab);
        assert!(!def.deduplicate_keys);

        let parsed: Config = toml::from_str("").unwrap();
        assert!(parsed.grab);
        assert!(!parsed.deduplicate_keys);
    }

    #[test]
    fn output_overrides_valid_parse() {
        let toml = r#"
[[output_overrides]]
app_id = "google-chrome"
method = "smooth"

[[output_overrides]]
app_id = "firefox"
method = "default"
"#;
        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.output_overrides.len(), 2);
        assert_eq!(config.output_overrides[0].app_id, "google-chrome");
        assert_eq!(
            config.output_overrides[0].method,
            OutputMethod::Smooth
        );
        assert_eq!(config.output_overrides[1].app_id, "firefox");
        assert_eq!(config.output_overrides[1].method, OutputMethod::Default);
    }

    #[test]
    fn output_overrides_unknown_method_is_load_error() {
        let toml = r#"
[[output_overrides]]
app_id = "google-chrome"
method = "clipboard"
"#;
        let result = toml::from_str::<Config>(toml);
        let err = result.unwrap_err().to_string();
        assert!(err.contains("unknown method"), "got: {err}");
    }

    #[test]
    fn output_overrides_duplicate_app_id_is_load_error() {
        // Duplicates after lowercase normalisation, even with different casing.
        let toml = r#"
[[output_overrides]]
app_id = "google-chrome"
method = "smooth"

[[output_overrides]]
app_id = "Google-Chrome"
method = "default"
"#;
        let result = toml::from_str::<Config>(toml);
        let err = result.unwrap_err().to_string();
        assert!(err.contains("duplicate app_id"), "got: {err}");
    }

    #[test]
    fn output_overrides_empty_app_id_is_load_error() {
        let toml = r#"
[[output_overrides]]
app_id = ""
method = "smooth"
"#;
        let result = toml::from_str::<Config>(toml);
        let err = result.unwrap_err().to_string();
        assert!(err.contains("app_id must not be empty"), "got: {err}");
    }

    #[test]
    fn output_overrides_absent_means_default() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.output_overrides.is_empty());
        assert_eq!(config.output_method_for("google-chrome"), OutputMethod::Default);
        assert_eq!(config.output_method_for(""), OutputMethod::Default);
        assert_eq!(config.output_method_for("kitty"), OutputMethod::Default);

        let def = Config::default();
        assert!(def.output_overrides.is_empty());
        assert_eq!(def.output_method_for("google-chrome"), OutputMethod::Default);
    }

    #[test]
    fn output_method_matcher_exact_case_insensitive() {
        let config: Config = toml::from_str(
            r#"
[[output_overrides]]
app_id = "google-chrome"
method = "smooth"
"#,
        )
        .unwrap();

        // Exact hit, case-insensitive.
        assert_eq!(
            config.output_method_for("google-chrome"),
            OutputMethod::Smooth
        );
        assert_eq!(
            config.output_method_for("Google-Chrome"),
            OutputMethod::Smooth
        );
        assert_eq!(
            config.output_method_for("GOOGLE-CHROME"),
            OutputMethod::Smooth
        );
        // Near misses must NOT match (exact, no substring).
        assert_eq!(
            config.output_method_for("google-chrome-dev"),
            OutputMethod::Default
        );
        assert_eq!(
            config.output_method_for("chrome"),
            OutputMethod::Default
        );
        assert_eq!(
            config.output_method_for("kitty"),
            OutputMethod::Default
        );
        // Empty app class → default.
        assert_eq!(config.output_method_for(""), OutputMethod::Default);
        assert_eq!(config.output_method_for("   "), OutputMethod::Default);
    }
}
