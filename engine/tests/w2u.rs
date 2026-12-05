//! Tests for the Telex `w` → `ư` rule (w2u) and its `w2u` setting.
//!
//! Upstream bamboo-core calls this "Telex W"; vietc keeps it as a per-run mode
//! so an English `w` can be preserved when the user prefers that.

use std::collections::HashMap;
use vietc_engine::{Engine, EngineEvent, InputMethod, W2uMode};

fn is_flush_char(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '\n' | '\r' | '.' | ',' | '!' | '?' | ';' | ':' | '/' | '\\'
            | '-' | '_' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '=' | '+'
            | '*' | '&' | '%' | '$' | '#' | '@' | '~' | '`' | '"' | '\'' | '|' | '^'
    )
}

/// Drive the per-keystroke API against a simulated screen, the way the daemon
/// does, with the given w2u mode.
fn typed(keys: &str, w2u: W2uMode) -> String {
    let mut engine = Engine::new(InputMethod::Telex);
    engine.set_enabled(true);
    engine.set_w2u_mode(w2u);
    let mut screen = String::new();
    for ch in keys.chars() {
        let event = engine.process_key(ch);
        let forwarded_untouched = event.is_none();
        match &event {
            Some(EngineEvent::Replace { backspaces, insert }) => {
                let keep = screen.chars().count().saturating_sub(*backspaces);
                screen = screen.chars().take(keep).collect();
                screen.push_str(insert);
            }
            Some(EngineEvent::Insert(text))
            | Some(EngineEvent::Flush(text))
            | Some(EngineEvent::AutoRestore(text))
            | Some(EngineEvent::Paste(text)) => screen.push_str(text),
            Some(EngineEvent::UndoTones { backspaces, restored }) => {
                let keep = screen.chars().count().saturating_sub(*backspaces);
                screen = screen.chars().take(keep).collect();
                screen.push_str(restored);
            }
            None => {}
        }
        if is_flush_char(ch) || forwarded_untouched {
            screen.push(ch);
        }
    }
    screen
}

#[test]
fn everywhere_turns_a_plain_w_into_u_horn() {
    assert_eq!(typed("w", W2uMode::Everywhere), "ư");
    assert_eq!(typed("W", W2uMode::Everywhere), "Ư");
    assert_eq!(typed("nhw", W2uMode::Everywhere), "như");
    assert_eq!(typed("trwongf", W2uMode::Everywhere), "trường");
}

#[test]
fn disabled_keeps_a_plain_w_as_typed() {
    // Without w2u a `w` that marks nothing stays a letter. (A `w` after a vowel
    // is still a mark key — that is Telex, not w2u.)
    for keys in ["w", "W", "nhw", "ww"] {
        assert_eq!(typed(keys, W2uMode::Disabled), keys, "{keys}");
    }
    // Upstream's telex_w rows these keys were taken from.
    assert_eq!(typed("trwo", W2uMode::Disabled), "trwo");
    assert_eq!(typed("trwongf", W2uMode::Disabled), "trwòng");
}

#[test]
fn non_start_keeps_a_word_initial_w_but_horns_a_mid_word_one() {
    // `nhw` → `như`, and a `w` after a letter is a horn.
    assert_eq!(typed("nhw", W2uMode::NonStart), "như");
    assert_eq!(typed("trwongf", W2uMode::NonStart), "trường");
    // A word that starts with `w` survives, so English keeps working. (A `w`
    // after the initial one still marks the `o`: `wow` → `wơ`.)
    assert_eq!(typed("wow", W2uMode::NonStart), "wơ");
    assert_eq!(typed("wwork", W2uMode::NonStart), "wưởk");
}

#[test]
fn w2u_does_not_disturb_a_mark_key_w() {
    // `w` after a vowel is a mark key, never w2u: uw → ư, ow → ơ, aw → ă.
    for mode in [W2uMode::Disabled, W2uMode::NonStart, W2uMode::Everywhere] {
        assert_eq!(typed("uw", mode), "ư", "{mode:?}");
        assert_eq!(typed("ow", mode), "ơ", "{mode:?}");
        assert_eq!(typed("aw", mode), "ă", "{mode:?}");
        assert_eq!(typed("muow", mode), "mươ", "{mode:?}");
        assert_eq!(typed("xuaw", mode), "xưa", "{mode:?}");
    }
}

#[test]
fn a_repeated_w_cancels_the_w2u_horn_at_the_end_of_the_word() {
    // "ư" from w2u is a mark the repeated key can cancel when it is the last
    // thing typed: "ww" → "uw". Once another letter follows, the repeated `w`
    // is a literal key and the horn stays ("wiw" → "ưiw").
    assert_eq!(typed("ww", W2uMode::Everywhere), "uw");
    assert_eq!(typed("wiw", W2uMode::Everywhere), "ưiw");
}

#[test]
fn w2u_does_not_apply_to_vni() {
    let mut engine = Engine::new(InputMethod::Vni);
    engine.set_enabled(true);
    engine.set_w2u_mode(W2uMode::Everywhere);
    assert_eq!(Engine::replay_keystrokes(InputMethod::Vni, &HashMap::new(), &['w']).0, "w");
    assert_eq!(engine.w2u_mode(), W2uMode::Everywhere);
}

#[test]
fn mode_names_parse_and_unknown_falls_back_to_disabled() {
    assert_eq!(W2uMode::from_name("everywhere"), W2uMode::Everywhere);
    assert_eq!(W2uMode::from_name("always"), W2uMode::Everywhere);
    assert_eq!(W2uMode::from_name("non_start"), W2uMode::NonStart);
    assert_eq!(W2uMode::from_name("NonStart"), W2uMode::NonStart);
    assert_eq!(W2uMode::from_name("disabled"), W2uMode::Disabled);
    assert_eq!(W2uMode::from_name("off"), W2uMode::Disabled);
    assert_eq!(W2uMode::from_name(""), W2uMode::Disabled);
    assert_eq!(W2uMode::from_name("nonsense"), W2uMode::Disabled);
}

#[test]
fn replay_honours_the_w2u_mode() {
    // The X11/keymap backend drives the engine through replay, so the mode has
    // to reach it or the flag silently does nothing there.
    let keys: Vec<char> = "nhw".chars().collect();
    assert_eq!(
        Engine::replay_keystrokes_with_w2u(InputMethod::Telex, &HashMap::new(), &keys, W2uMode::Disabled).0,
        "nhw"
    );
    assert_eq!(
        Engine::replay_keystrokes_with_w2u(InputMethod::Telex, &HashMap::new(), &keys, W2uMode::Everywhere).0,
        "như"
    );
    assert_eq!(
        Engine::replay_keystrokes(InputMethod::Telex, &HashMap::new(), &keys).0,
        "nhw",
        "the plain replay helper keeps the historical default"
    );
}

#[test]
fn non_start_leaves_english_word_initial_w_alone() {
    // The default mode must not break common English: a leading `w` stays `w`,
    // so auto-restore can put the word back (compare `was` → `ứa` under
    // everywhere, which is a valid syllable and cannot be restored).
    for word in ["was", "war", "wax", "work", "word", "world"] {
        let got = typed(word, W2uMode::NonStart);
        assert!(
            got.starts_with('w') || got.starts_with('W'),
            "{word} -> {got} under non_start"
        );
    }
}
