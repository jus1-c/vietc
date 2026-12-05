//! Tests for smart English auto-restore: when Vietnamese mode is on, words that
//! are clearly English / not valid Vietnamese revert to the raw keystrokes the
//! user typed, while genuine Vietnamese is kept.

use std::collections::HashMap;
use vietc_engine::{Engine, EngineEvent, EventStore, InputEvent, InputMethod};

fn telex(keys: &str) -> String {
    Engine::replay_keystrokes(InputMethod::Telex, &HashMap::new(), &keys.chars().collect::<Vec<_>>()).0
}

/// Resolve what would actually be committed for a Telex keystroke sequence,
/// applying the auto-restore decision the daemon makes on word commit.
fn committed(keys: &str) -> String {
    let composed = telex(keys);
    let raw: String = keys.chars().collect();
    if Engine::should_restore_word(&composed, &raw) {
        raw
    } else {
        composed
    }
}

#[test]
fn english_words_are_restored() {
    // (telex keystrokes, expected committed word)
    let cases = [
        ("fix", "fix"),       // foreign letter f
        ("cargo", "cargo"),   // invalid onset/coda
        ("status", "status"), // invalid cluster
        ("world", "world"),   // invalid coda
        ("english", "english"),
        ("sweet", "sweet"), // invalid onset "sw"
    ];
    for (keys, want) in cases {
        assert_eq!(committed(keys), want, "expected {keys} to restore to {want}");
    }
}

#[test]
fn vietnamese_words_are_kept() {
    let cases = [
        ("tieengs", "tiếng"),
        ("vieejt", "việt"),
        ("quar", "quả"),
        ("gif", "gì"),
        ("khoong", "không"),
        ("tooi", "tôi"),
        ("banhf", "bành"),
        ("ddi", "đi"),
    ];
    for (keys, want) in cases {
        assert_eq!(committed(keys), want, "expected {keys} to stay {want}");
    }
}

#[test]
fn untransformed_english_passes_through() {
    // Words with no tone/mark letters never transform, so nothing to restore.
    for keys in ["type", "code", "hello", "the", "and"] {
        assert_eq!(committed(keys), keys);
        assert!(!Engine::should_restore_word(&telex(keys), keys));
    }
}

#[test]
fn process_key_restores_on_flush() {
    // Drive the per-keystroke engine API and confirm the flush commits English.
    let mut engine = Engine::new(InputMethod::Telex);
    engine.set_enabled(true);
    for ch in "cargo".chars() {
        engine.process_key(ch);
    }
    // Mid-word the buffer is the Vietnamese composition.
    assert_eq!(engine.buffer(), "cảgo");
    // On flush the engine should emit a Replace back to the raw English word.
    let event = engine.process_key(' ');
    match event {
        Some(vietc_engine::EngineEvent::Replace { insert, .. }) => {
            assert_eq!(insert, "cargo");
        }
        other => panic!("expected Replace to 'cargo', got {other:?}"),
    }
}

#[test]
fn auto_restore_can_be_disabled() {
    let mut engine = Engine::new(InputMethod::Telex);
    engine.set_enabled(true);
    engine.set_auto_restore(false);
    for ch in "cargo".chars() {
        engine.process_key(ch);
    }
    // With auto-restore off the Vietnamese composition is kept on screen
    // (no restore back to the raw English keystrokes).
    assert_eq!(engine.buffer(), "cảgo");
    // The composed word is already correct on screen, so flushing emits no
    // Replace — re-typing it would race with the forwarded flush char and eat
    // the spacing. (Contrast with auto-restore on, which emits Replace→"cargo".)
    let event = engine.process_key(' ');
    assert!(
        event.is_none(),
        "with auto-restore off the composed VN word stays untouched on flush, got {event:?}"
    );
}

fn is_flush_char(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '\t' | '\n' | '\r' | '.' | ',' | '!' | '?' | ';' | ':' | '/' | '\\'
            | '-' | '_' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '=' | '+'
            | '*' | '&' | '%' | '$' | '#' | '@' | '~' | '`' | '"' | '\'' | '|' | '^'
    )
}

/// Drive the per-keystroke API against a simulated screen, applying Replace
/// events and forwarding each flush separator exactly once like the daemon.
fn typed(keys: &str, auto_restore: bool) -> String {
    let mut engine = Engine::new(InputMethod::Telex);
    engine.set_enabled(true);
    engine.set_auto_restore(auto_restore);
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
            Some(EngineEvent::UndoTones {
                backspaces,
                restored,
            }) => {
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
fn telex_cancel_is_literal_until_separator() {
    for auto_restore in [true, false] {
        let label = if auto_restore { "on" } else { "off" };
        assert_eq!(typed("tele", auto_restore), "têl", "auto-restore {label}");
        assert_eq!(typed("telee", auto_restore), "tele", "auto-restore {label}");
        assert_eq!(typed("teleex", auto_restore), "telex", "auto-restore {label}");
        assert_eq!(
            typed("Teleex aas ", auto_restore),
            "Telex ấ ",
            "auto-restore {label}"
        );
        assert_eq!(typed("teele.", auto_restore), "tele.", "auto-restore {label}");
        assert_eq!(typed("fixx ", auto_restore), "fix ", "auto-restore {label}");
        assert_eq!(typed("aww ", auto_restore), "aw ", "auto-restore {label}");
        assert_eq!(typed("addd ", auto_restore), "add ", "auto-restore {label}");
    }
    // A word that was not cancelled manually still auto-restores.
    assert_eq!(typed("cargo ", true), "cargo ");
}

#[test]
fn telex_cancel_targets_the_repeated_mark() {
    // "aw" → ă, then "ow" → ơ. The final "w" repeats the key that produced ơ,
    // so it cancels ơ and keeps the earlier ă (instead of cancelling the first
    // matching mark in the word, ă).
    assert_eq!(typed("awoww ", true), "ăow ");
}

#[test]
fn telex_repeat_cancels_a_mark_within_one_syllable_cluster() {
    // "abdo w" gives "abdơ": the w turned the o into ơ, and the a is a
    // separate syllable (a | bdo). A second w repeats the key that just made
    // ơ, so it must cancel that mark instead of backtracking into the earlier
    // syllable and applying ă there.
    for auto_restore in [true, false] {
        let label = if auto_restore { "on" } else { "off" };
        assert_eq!(typed("abdow", auto_restore), "abdơ", "auto-restore {label}");
        assert_eq!(
            typed("abdoww", auto_restore),
            "abdow",
            "auto-restore {label}: second w cancels ơ"
        );
        assert_eq!(
            typed("abdowww", auto_restore),
            "abdoww",
            "auto-restore {label}: word stays literal"
        );
        assert_eq!(
            typed("abdoww ", auto_restore),
            "abdow ",
            "auto-restore {label}: separator keeps the literal word"
        );
    }
}

#[test]
fn telex_repeat_still_cancels_the_last_mark_in_a_cluster() {
    // Within one syllable the repeat cancels the mark that key produced, not
    // an earlier one: "đươ" then w → the ơ is cancelled, not the ư.
    assert_eq!(typed("dduwoww ", true), "đưow ");
    // A repeat that would compose a new mark keeps composing ("uo" + w).
    assert_eq!(typed("dduwowngf ", true), "đường ");
}

#[test]
fn replay_word_to_commit_tracks_pasted_raw_text() {
    let mut events = EventStore::new();
    events.push(InputEvent::Paste("cargo".into()));
    let commit =
        Engine::replay_word_to_commit(InputMethod::Telex, &HashMap::new(), &events, true);
    assert_eq!(commit, "cargo");
}

#[test]
fn telex_cancel_lock_does_not_survive_reset() {
    let mut engine = Engine::new(InputMethod::Telex);
    engine.set_enabled(true);
    for ch in "telee".chars() {
        engine.process_key(ch);
    }
    // A mode / focus change resets the composing word and its literal lock.
    engine.reset();
    for ch in "aas".chars() {
        engine.process_key(ch);
    }
    assert_eq!(engine.buffer(), "ấ");
}
