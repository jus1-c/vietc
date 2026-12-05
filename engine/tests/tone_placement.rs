//! Regression tests for tone placement on syllables whose onset contains a
//! glide letter ("qu", "gi") and on the "uê"/"uơ" vowel clusters.

use std::collections::HashMap;
use vietc_engine::{Engine, InputMethod};

fn telex(keys: &str) -> String {
    Engine::replay_keystrokes(InputMethod::Telex, &HashMap::new(), &keys.chars().collect::<Vec<_>>()).0
}

fn vni(keys: &str) -> String {
    Engine::replay_keystrokes(InputMethod::Vni, &HashMap::new(), &keys.chars().collect::<Vec<_>>()).0
}

/// The word visible after Space commits it (the engine must not rewrite it).
fn committed(method: InputMethod, keys: &str) -> String {
    let mut engine = Engine::new(method);
    for ch in keys.chars() {
        engine.process_key(ch);
    }
    let word = engine.word_to_commit();
    assert!(
        engine.process_key(' ').is_none(),
        "Space rewrote the committed word {word:?}"
    );
    word
}

/// (telex keystrokes, vni keystrokes, expected word)
const CASES: &[(&str, &str, &str)] = &[
    // "qu" onset: the u is part of the consonant, tone stays on the nucleus.
    ("quar", "qua3", "quả"),
    ("quaf", "qua2", "quà"),
    ("quas", "qua1", "quá"),
    ("quaj", "qua5", "quạ"),
    // "gi" onset: the i is part of the consonant, tone stays on the nucleus.
    ("gias", "gia1", "giá"),
    ("giof", "gio2", "giò"),
    ("giowf", "gio72", "giờ"),
    ("giups", "giu1p", "giúp"),
    ("gieets", "gie61t", "giết"),
    ("giuwowngf", "giuo7ng2", "giường"),
    // "uê"/"uơ" clusters: tone belongs on the second vowel.
    ("thuees", "thue61", "thuế"),
    ("hueej", "hue65", "huệ"),
    // Controls that must keep working: bare "gì", "uy", "uâ", "uô".
    ("gif", "gi2", "gì"),
    ("quys", "quy1", "quý"),
    ("quaanf", "qua62n", "quần"),
    ("muoons", "muo61n", "muốn"),
];

/// A tone typed before the vowel cluster is complete must follow the cluster
/// when it later grows or changes shape, both while composing and after the
/// word is committed by Space.
#[test]
fn tone_follows_the_vowel_cluster() {
    let mut fails = Vec::new();
    let mut check = |label: &str, got: String, want: &str| {
        if got != want {
            fails.push(format!("{label:>14} -> {got:>8}  want {want}"));
        }
    };

    // Both key orders, before and after Space.
    for keys in ["tieseng", "tieengs"] {
        check(keys, telex(keys), "tiếng");
        check(keys, committed(InputMethod::Telex, keys), "tiếng");
    }
    for keys in ["muoson", "muoons"] {
        check(keys, telex(keys), "muốn");
        check(keys, committed(InputMethod::Telex, keys), "muốn");
    }
    for keys in ["chuofwng", "chuowngf"] {
        check(keys, telex(keys), "chường");
        check(keys, committed(InputMethod::Telex, keys), "chường");
    }
    // VNI parity: the tone key before and after the "ê" mark.
    for keys in ["tie16ng", "tie6ng1"] {
        check(keys, vni(keys), "tiếng");
        check(keys, committed(InputMethod::Vni, keys), "tiếng");
    }

    // Controls: tone placement that must not move.
    for (keys, want) in [
        ("quar", "quả"),
        ("gif", "gì"),
        ("giowf", "giờ"),
        ("dduwowngf", "đường"),
        ("hoaf", "hoà"),
        ("quawng", "quăng"),
    ] {
        check(keys, telex(keys), want);
        check(keys, committed(InputMethod::Telex, keys), want);
    }

    assert!(fails.is_empty(), "tone-follow mismatches:\n{}", fails.join("\n"));
}

#[test]
fn onset_glide_and_cluster_tone_placement() {
    let mut fails = Vec::new();
    for &(tk, vk, want) in CASES {
        let gt = telex(tk);
        if gt != want {
            fails.push(format!("TELEX {tk:>10} -> {gt:>8}  want {want}"));
        }
        let gv = vni(vk);
        if gv != want {
            fails.push(format!("VNI   {vk:>10} -> {gv:>8}  want {want}"));
        }
    }
    assert!(fails.is_empty(), "tone placement mismatches:\n{}", fails.join("\n"));
}

/// Regression: the horn must land on the letter that keeps the syllable
/// spellable. "luu" + w horns the first u ("lưu"), not the last one ("luư"),
/// and the tone then follows the horned vowel.
#[test]
fn horn_lands_on_the_letter_that_keeps_the_syllable_valid() {
    for (keys, want) in [
        ("luuw", "lưu"),
        ("luuwf", "lừu"),
        ("luuws", "lứu"),
        ("luuwj", "lựu"),
        ("huuw", "hưu"),
        ("cuuwf", "cừu"),
        ("uuw", "ưu"),
    ] {
        assert_eq!(telex(keys), want, "{keys}");
        assert_eq!(committed(InputMethod::Telex, keys), want, "{keys} committed");
    }
    assert_eq!(vni("luu7"), "lưu");
}

/// Regression: a second vowel that already carries a mark still takes the tone
/// (oă, uă), like the unmarked oa does.
#[test]
fn tone_lands_on_a_marked_second_vowel() {
    for (keys, want) in [
        ("ngoawngf", "ngoằng"),
        ("hoacwj", "hoặc"),
        ("hoawcs", "hoắc"),
        ("quawfng", "quằng"),
    ] {
        assert_eq!(telex(keys), want, "{keys}");
        assert_eq!(committed(InputMethod::Telex, keys), want, "{keys} committed");
    }
    for (keys, want) in [
        ("ngoa8ng2", "ngoằng"),
        ("hoa8c5", "hoặc"),
    ] {
        assert_eq!(vni(keys), want, "{keys}");
        assert_eq!(committed(InputMethod::Vni, keys), want, "{keys} committed");
    }
    // VNI can build the uă rime (`hua8ng2`), which vietc's spelling table does
    // not know — like upstream's — so only the composing text is asserted here:
    // the tone still belongs on the second vowel.
    assert_eq!(vni("hua8ng2"), "huằng");
}

/// Regression: a repeated mark key typed after the coda still reaches its
/// letter, so the tone key can follow. "khongo"/"khonog" must give "không"
/// like "khoong" does — the doubled `o` is not always a typo.
#[test]
fn a_doubled_mark_key_after_the_coda_still_marks_the_vowel() {
    for keys in ["khoong", "khongo", "khonog"] {
        assert_eq!(telex(keys), "không", "{keys}");
        assert_eq!(committed(InputMethod::Telex, keys), "không", "{keys} committed");
    }
    // The three spellings agree for a tone too.
    for keys in ["khoongf", "khongof", "khonogf"] {
        assert_eq!(telex(keys), "khồng", "{keys}");
    }
    for keys in ["khoongs", "khongos", "khonogs"] {
        assert_eq!(telex(keys), "khống", "{keys}");
    }
    // A two-letter coda is where the doubled key stops reaching: with `ng` in
    // between the extra o can no longer tell which syllable it belongs to
    // ("toonog" -> "tonog"), so only the words that really work are pinned here.
    assert_eq!(telex("toong"), "tông");
    // The doubled vowel across another vowel stays literal when it cannot form
    // a syllable: an English word keeps its keys instead of turning into "ngôa".
    assert_eq!(telex("ngoao"), "ngoao");
    assert_eq!(telex("ngoawngf"), "ngoằng");
}
