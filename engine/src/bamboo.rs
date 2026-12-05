// SPDX-License-Identifier: MIT
use crate::input_method::{get_rules, InputMethod, InputMethodRules, UndoBehavior};
use std::collections::HashMap;

#[derive(Debug, Clone)]
struct Transformation {
    base_char: char,
    mark_applied: Option<char>,
    tone_applied: Option<char>,
    is_upper: bool,
    /// Number of raw keystrokes this composition unit consumed, so deleting
    /// the unit also drops its raw keys (Telex "aa" → "â" consumes both).
    raw_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Vietnamese,
    English,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelexUndo {
    AppendTrigger,
    ConsumeTrigger,
}

/// When a typed `w` that marks no vowel turns into `ư`. Only a `w` the engine
/// would otherwise insert as a plain letter is affected, so `uw` still gives
/// `ư`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum W2uMode {
    /// `w` stays `w` (`nhw` → `nhw`).
    Disabled,
    /// `w` becomes `ư` except at the start of a word, so English words that
    /// start with `w` survive (`nhw` → `như`, `wow` → `wơ`).
    #[default]
    NonStart,
    /// `w` always becomes `ư` (`w` → `ư`).
    Everywhere,
}

impl W2uMode {
    /// Parse the config value; unknown names fall back to `Disabled`.
    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "non_start" | "nonstart" => W2uMode::NonStart,
            "everywhere" | "always" | "on" | "true" => W2uMode::Everywhere,
            "disabled" | "off" | "false" | "none" => W2uMode::Disabled,
            _ => W2uMode::Disabled,
        }
    }
}

impl Mode {
    fn is_vn(self) -> bool { matches!(self, Mode::Vietnamese) }
}

pub struct BambooEngine {
    composition: Vec<Transformation>,
    rules: InputMethodRules,
    mode: Mode,
    macros: HashMap<String, String>,
    macro_buf: String,
    w2u: W2uMode,
    /// Once a Telex transform is cancelled by repeating its key, the rest of
    /// the word is typed literally until a separator, reset, or full delete.
    literal_mode: bool,
}

impl BambooEngine {
    pub fn new(method: InputMethod) -> Self {
        Self {
            composition: Vec::new(),
            rules: get_rules(method),
            mode: Mode::Vietnamese,
            macros: HashMap::new(),
            macro_buf: String::new(),
            w2u: W2uMode::Disabled,
            literal_mode: false,
        }
    }

    pub fn set_w2u_mode(&mut self, mode: W2uMode) {
        self.w2u = mode;
    }

    pub fn w2u_mode(&self) -> W2uMode {
        self.w2u
    }

    /// Whether a plain `w` types `ư` in the current word.
    fn w2u_applies(&self) -> bool {
        match self.w2u {
            W2uMode::Disabled => false,
            W2uMode::NonStart => !self.composition.is_empty(),
            W2uMode::Everywhere => true,
        }
    }

    pub fn set_method(&mut self, method: InputMethod) {
        self.rules = get_rules(method);
        self.reset();
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.mode = if enabled { Mode::Vietnamese } else { Mode::English };
        if !enabled { self.reset(); }
    }

    pub fn is_enabled(&self) -> bool {
        self.mode.is_vn()
    }

    pub fn add_macro(&mut self, shortcut: String, expansion: String) {
        self.macros.insert(shortcut, expansion);
    }

    pub fn clear_macros(&mut self) {
        self.macros.clear();
    }

    pub fn reset(&mut self) {
        self.composition.clear();
        self.macro_buf.clear();
        self.literal_mode = false;
    }

    pub fn process_key(&mut self, ch: char) -> Option<String> {
        if !self.mode.is_vn() {
            return Some(ch.to_string());
        }

        if self.literal_mode {
            self.append_char(ch);
            return Some(self.flatten());
        }

        let lower = ch.to_ascii_lowercase();

        // Check macros
        self.macro_buf.push(lower);
        for (shortcut, expansion) in &self.macros.clone() {
            if self.macro_buf.ends_with(shortcut) {
                self.macro_buf.clear();
                self.reset();
                return Some(expansion.clone());
            }
        }
        if self.macro_buf.len() > 50 {
            self.macro_buf.clear();
        }

        // Check tone keys — only apply if composition has a vowel, else treat as normal char
        if let Some(&(tone_char, _tone_name)) = self.rules.tone_keys.get(&lower) {
            let has_vowel = self.composition.iter().any(|t| {
                is_vowel(t.mark_applied.unwrap_or(t.base_char))
            });
            if has_vowel {
                return self.apply_tone(tone_char);
            }
            // Fall through: append as normal character
        }

        // A horned or circumflexed pair swaps back when the matching key
        // follows: "ươ"/"uơ" + o → "uô" (ruowo → ruô) and "uô" + w/7 → "ươ"
        // (muoonsw → mướn). Checked before the composition rules below so the
        // swap wins over re-marking a single letter.
        let horn_key = (self.rules.method == InputMethod::Telex && lower == 'w')
            || (self.rules.method == InputMethod::Vni && lower == '7');
        let circumflex_key = (self.rules.method == InputMethod::Telex && lower == 'o')
            || (self.rules.method == InputMethod::Vni && lower == '6');
        if horn_key && self.swap_pair(('u', 'ô'), ('ư', 'ơ')) {
            self.retone_last_syllable(None);
            return Some(self.flatten());
        }
        if circumflex_key
            && (self.swap_pair(('ư', 'ơ'), ('u', 'ô'))
                || self.swap_pair(('u', 'ơ'), ('u', 'ô'))
                || self.swap_pair(('ư', 'o'), ('u', 'ô')))
        {
            self.retone_last_syllable(None);
            return Some(self.flatten());
        }

        // Smart "uo" → "ươ" shortcut with flexible backtrack":
        // Scan backward for the nearest "o" that sits right after a "u", past
        // any letters in between ("thuoi" + w → "thươi").
        if horn_key {
            if self.composition.len() >= 2 {
                for offset in 0..5usize.min(self.composition.len() - 1) {
                    let o_idx = self.composition.len() - 1 - offset;
                    let o_ch = self.composition[o_idx].base_char.to_ascii_lowercase();
                    if o_ch == 'o' && o_idx > 0 {
                        let u_ch = self.composition[o_idx - 1].base_char.to_ascii_lowercase();
                        if u_ch == 'u' {
                            // Found the "uo" pair. The rime "uơ" only ends real
                            // words after h/kh/qu/th (thuở, huơ, khuơ), so those
                            // onsets get one horn; every other onset gets both.
                            let u_idx = o_idx - 1;
                            let single_horn = self.onset_allows_single_horn(u_idx);
                            let old_tone = self.composition[u_idx]
                                .tone_applied
                                .or(self.composition[o_idx].tone_applied);
                            let was_upper = self.composition[u_idx].is_upper;
                            let was_upper_o = self.composition[o_idx].is_upper;
                            let (u_raw, o_raw) = if self.rules.method == InputMethod::Telex {
                                (
                                    self.composition[u_idx].raw_len,
                                    self.composition[o_idx].raw_len + 1,
                                )
                            } else {
                                (1, 1)
                            };
                            if single_horn {
                                self.composition[o_idx].base_char = 'ơ';
                                self.composition[o_idx].mark_applied = Some('ơ');
                                self.composition[o_idx].raw_len = o_raw;
                                self.spread_horned_pair();
                                self.retone_last_syllable(None);
                                return Some(self.flatten());
                            }
                            self.composition.drain(u_idx..=o_idx);
                            self.composition.insert(u_idx, Transformation { base_char: 'ư', mark_applied: Some('ư'), tone_applied: old_tone, is_upper: was_upper, raw_len: u_raw });
                            self.composition.insert(u_idx + 1, Transformation { base_char: 'ơ', mark_applied: Some('ơ'), tone_applied: None, is_upper: was_upper_o, raw_len: o_raw });
                            self.spread_horned_pair();
                            self.retone_last_syllable(None);
                            return Some(self.flatten());
                        }
                    }
                }
            }

            // Smart "ua" → "ưa": the horn goes on the u (xưa, chưa, mưa, lửa),
            // not the breve on the a ("xuă" is not a valid syllable). Skip the
            // "qu" glide case, where the u belongs to the initial consonant and
            // the a takes the breve instead (quă → quăng).
            if self.composition.len() >= 2 {
                let a_idx = self.composition.len() - 1;
                let u_idx = a_idx - 1;
                let a_ch = self.composition[a_idx].base_char.to_ascii_lowercase();
                let u_ch = self.composition[u_idx].base_char.to_ascii_lowercase();
                let preceded_by_q = u_idx > 0
                    && self.composition[u_idx - 1]
                        .base_char
                        .eq_ignore_ascii_case(&'q');
                if a_ch == 'a'
                    && u_ch == 'u'
                    && self.composition[u_idx].mark_applied.is_none()
                    && !preceded_by_q
                {
                    self.composition[u_idx].base_char = 'ư';
                    self.composition[u_idx].mark_applied = Some('ư');
                    if self.rules.method == InputMethod::Telex {
                        self.composition[u_idx].raw_len += 1;
                    }
                    self.retone_last_syllable(None);
                    return Some(self.flatten());
                }
            }
        }

        // Try mark rules with flexible backtrack" (scan up to 3 chars backward)
        let mark_match = self.find_mark_backtrack(lower);

        if let Some((idx, pattern, result)) = mark_match {
            self.apply_mark_at(idx, &pattern, &result);
            self.spread_horned_pair();
            self.retone_last_syllable(None);
            return Some(self.flatten());
        }

        // A plain `w` that marked no vowel types `ư` when w2u is on. It is kept
        // as a marked "u", so the undo path can find and cancel it.
        if lower == 'w'
            && self.rules.method == InputMethod::Telex
            && self.w2u_applies()
        {
            self.composition.push(Transformation {
                base_char: if ch.is_uppercase() { 'U' } else { 'u' },
                mark_applied: Some(if ch.is_uppercase() { 'Ư' } else { 'ư' }),
                tone_applied: None,
                is_upper: ch.is_uppercase(),
                raw_len: 1,
            });
            self.macro_buf.clear();
            self.spread_horned_pair();
            if self.composition.iter().any(|t| t.tone_applied.is_some()) {
                self.retone_last_syllable(None);
            }
            return Some(self.flatten());
        }

        // Normal character — append
        self.append_char(ch);
        self.macro_buf.clear();
        self.spread_horned_pair();
        // A tone typed before the vowel cluster was complete follows the
        // cluster (e.g. "tos" + "a" → "toá").
        if self.composition.iter().any(|t| t.tone_applied.is_some()) {
            self.retone_last_syllable(None);
        }
        Some(self.flatten())
    }

    fn find_mark_backtrack(&self, lower: char) -> Option<(usize, String, String)> {
        let scan_limit = 5usize.min(self.composition.len());
        // Several letters can pair with the key ("w" → ă/ơ/ư). Prefer the
        // target that keeps the syllable spellable: "luu" + w must horn the
        // first u ("lưu"), not the last one ("luư"). When no target yields a
        // valid syllable, keep the nearest one so unfinished words still
        // compose ("abdo" + w → "abdơ").
        let mut nearest = None;
        for offset in 0..scan_limit {
            let idx = self.composition.len() - 1 - offset;
            for ch in self.mark_source_chars(idx) {
                let seq = format!("{}{}", ch, lower);
                if let Some(rule) = self.rules.mark_rules.iter().find(|rule| seq == rule.pattern) {
                    // The vowels o and a only double the letter right before
                    // them. Reaching back over another vowel turns an English
                    // word into an invalid one ("ngoa" + o must stay "ngoao",
                    // not become "ngôa"). Other doubled keys keep the flexible
                    // reach they always had ("têl" from "tele").
                    let doubled_vowel = matches!(lower, 'o' | 'a');
                    // (only the same-letter pair is restricted, not a different
                    // letter that also maps to this key)
                    if doubled_vowel && ch == lower && offset > 0 {
                        break;
                    }
                    let candidate = (idx, rule.pattern.clone(), rule.result.clone());
                    if self.marked_syllable_is_valid(idx, &rule.result) {
                        return Some(candidate);
                    }
                    nearest.get_or_insert(candidate);
                    break;
                }
            }
        }
        nearest
    }

    /// The letters a mark key may pair with at `idx`: the letter as it stands,
    /// and the unmarked letter behind an applied mark, so a second mark key can
    /// re-mark the same letter ("toowi" → "tơi", VNI "a68" → "ă").
    fn mark_source_chars(&self, idx: usize) -> Vec<char> {
        let transformation = &self.composition[idx];
        let mut chars = vec![transformation.base_char.to_ascii_lowercase()];
        if let Some(mark) = transformation.mark_applied {
            let unmarked = strip_mark(mark);
            if !chars.contains(&unmarked) {
                chars.push(unmarked);
            }
        }
        chars
    }

    /// Whether the key would pair with a letter as it stands, ignoring the
    /// unmarked letter behind an applied mark. Mirrors `find_mark_backtrack`:
    /// a reachable pair counts, an unspellable one only when it is adjacent.
    fn would_compose_mark(&self, lower: char) -> bool {
        let scan_limit = 5usize.min(self.composition.len());
        (0..scan_limit).any(|offset| {
            let idx = self.composition.len() - 1 - offset;
            let ch = self.composition[idx].base_char.to_ascii_lowercase();
            let seq = format!("{}{}", ch, lower);
            self.rules.mark_rules.iter().any(|rule| seq == rule.pattern)
        })
    }

    /// Replace the first adjacent vowel pair `from` with `to`, keeping case and
    /// raw-key accounting. Returns whether a pair was rewritten.
    fn swap_pair(&mut self, from: (char, char), to: (char, char)) -> bool {
        for idx in 0..self.composition.len().saturating_sub(1) {
            let first = self.composition[idx]
                .mark_applied
                .unwrap_or(self.composition[idx].base_char)
                .to_ascii_lowercase();
            let second = self.composition[idx + 1]
                .mark_applied
                .unwrap_or(self.composition[idx + 1].base_char)
                .to_ascii_lowercase();
            if (first, second) != from {
                continue;
            }
            for (offset, ch) in [to.0, to.1].into_iter().enumerate() {
                let transformation = &mut self.composition[idx + offset];
                transformation.base_char = ch;
                transformation.mark_applied = Some(ch);
            }
            return true;
        }
        false
    }

    /// The rime "uơ" only ends real words after the onsets h, kh, qu and th
    /// (thuở, huơ, khuơ); every other onset needs both horns ("cươ", "dươ").
    fn onset_allows_single_horn(&self, u_idx: usize) -> bool {
        let mut onset = String::new();
        for transformation in &self.composition[..u_idx] {
            let ch = transformation
                .mark_applied
                .unwrap_or(transformation.base_char)
                .to_ascii_lowercase();
            if is_vowel(ch) {
                onset.clear();
                continue;
            }
            onset.push(ch);
        }
        if onset.ends_with('q') {
            onset.push('u');
        }
        matches!(onset.as_str(), "h" | "kh" | "qu" | "th")
    }

    /// "uơ"/"ưo" resolve to "ươ" as soon as another letter follows
    /// (thuowng → thương, dduwocj → được). A pair at the very end of the word
    /// stays as typed.
    fn spread_horned_pair(&mut self) -> bool {
        // The pair must have at least one letter after it, so it can only start
        // at index len - 3 or earlier.
        let mut idx = self.composition.len().saturating_sub(2);
        while idx > 0 {
            idx -= 1;
            let first = self.composition[idx]
                .mark_applied
                .unwrap_or(self.composition[idx].base_char)
                .to_ascii_lowercase();
            let second = self.composition[idx + 1]
                .mark_applied
                .unwrap_or(self.composition[idx + 1].base_char)
                .to_ascii_lowercase();
            if (first, second) != ('u', 'ơ') && (first, second) != ('ư', 'o') {
                continue;
            }
            for (offset, ch) in ['ư', 'ơ'].into_iter().enumerate() {
                let transformation = &mut self.composition[idx + offset];
                transformation.base_char = ch;
                transformation.mark_applied = Some(ch);
            }
            return true;
        }
        false
    }

    /// The word as it would read with `result` applied at `idx`, tones aside.
    fn marked_syllable_is_valid(&self, idx: usize, result: &str) -> bool {
        let mut word = String::new();
        for (i, t) in self.composition.iter().enumerate() {
            if i == idx {
                word.extend(result.chars());
            } else {
                word.push(t.mark_applied.unwrap_or(t.base_char));
            }
        }
        crate::spelling::is_valid_vietnamese_syllable(&word)
    }

    fn apply_mark_at(&mut self, idx: usize, _pattern: &str, result: &str) {
        let result_chars: Vec<char> = result.chars().collect();
        let was_upper = self.composition[idx].is_upper;
        let old_tone = self.composition[idx].tone_applied;
        let consumed = if self.rules.method == InputMethod::Telex {
            self.composition[idx].raw_len + 1
        } else {
            1
        };

        // Replace the char at idx with result chars
        self.composition.remove(idx);
        for (i, &ch) in result_chars.iter().enumerate() {
            self.composition.insert(idx + i, Transformation {
                base_char: ch,
                mark_applied: Some(ch),
                tone_applied: old_tone,
                is_upper: was_upper && i == 0,
                raw_len: if i + 1 == result_chars.len() { consumed } else { 1 },
            });
        }
    }

    #[allow(dead_code)]
    pub fn debug_composition(&self) -> Vec<(char, Option<char>, Option<char>)> {
        self.composition.iter().map(|t| (t.base_char, t.mark_applied, t.tone_applied)).collect()
    }

    pub fn get_output(&self) -> String {
        self.flatten()
    }

    pub fn pop_last(&mut self) -> Option<(String, usize)> {
        let popped = self.composition.pop()?;
        // Deleting the whole word also ends the literal lock.
        if self.composition.is_empty() {
            self.literal_mode = false;
        }
        Some((self.flatten(), popped.raw_len))
    }

    pub fn is_literal(&self) -> bool {
        self.literal_mode
    }

    pub fn undo_telex_transform(&mut self, trigger: char, raw: &str) -> Option<TelexUndo> {
        let trigger = trigger.to_ascii_lowercase();
        let raw_lower = raw.to_ascii_lowercase();
        let repeated = raw_lower.chars().last() == Some(trigger);

        // Repeating the same tone key removes the tone it applied, in VNI as
        // well as Telex ("o55" → "o5"). This must be decided before the "would
        // this key compose a new mark?" check below: a repeated trigger cancels
        // the mark it already applied even when an earlier syllable also has a
        // matching pair ("abdo|w" then w must undo ơ, not compose ă onto the
        // first a).
        if repeated {
            for transformation in self.composition.iter_mut().rev() {
                if transformation.tone_applied == Some(trigger) {
                    transformation.tone_applied = None;
                    self.literal_mode = true;
                    return Some(TelexUndo::AppendTrigger);
                }
            }
        }

        if self.rules.method != InputMethod::Telex {
            return None;
        }

        if repeated {
            for transformation in self.composition.iter_mut().rev() {
                if transformation.tone_applied == Some(trigger) {
                    transformation.tone_applied = None;
                    self.literal_mode = true;
                    return Some(TelexUndo::AppendTrigger);
                }
            }

            for transformation in self.composition.iter_mut().rev() {
                if transformation.tone_applied.is_some() {
                    continue;
                }
                let Some(mark) = transformation
                    .mark_applied
                    .map(|ch| ch.to_ascii_lowercase())
                else {
                    continue;
                };
                if let Some(rule) = self.rules.mark_rules.iter().find(|rule| {
                    rule.undo_behavior.is_some()
                        && rule.pattern.ends_with(trigger)
                        && rule
                            .result
                            .chars()
                            .next()
                            .map(|ch| ch.to_ascii_lowercase())
                            == Some(mark)
                }) {
                    let base_char = rule.pattern.chars().next()?;
                    let undo_behavior = rule.undo_behavior.unwrap();
                    transformation.base_char = if transformation.is_upper {
                        base_char.to_ascii_uppercase()
                    } else {
                        base_char
                    };
                    transformation.mark_applied = None;
                    self.literal_mode = true;
                    return Some(match undo_behavior {
                        UndoBehavior::AppendTrigger => TelexUndo::AppendTrigger,
                        UndoBehavior::ConsumeTrigger => TelexUndo::ConsumeTrigger,
                    });
                }
            }
        }

        // If this key would apply a new mark (e.g. the "w" of "uo" → "ươ"),
        // it is composing, not cancelling an earlier mark. Only a mark on the
        // letter as it stands counts here: re-marking through an applied mark
        // ("toowi" → "tơi") must not block the cancel that follows consonants
        // ("têl" + e → "tele").
        if self.would_compose_mark(trigger) {
            return None;
        }

        // Cancel the active mark produced by repeating this source key, even
        // when consonants were typed between the marked letter and the repeat
        // (têl + e → tele). The rest of the word becomes literal. Walk the
        // composition from the end and cancel the most recent transformation
        // whose mark came from a rule ending in this trigger. Several rules can
        // share a trigger ("w" → ă/ơ/ư); the end-first walk picks the one the
        // repeated key actually produced.
        let mut found: Option<(usize, usize)> = None;
        for (idx, transformation) in self.composition.iter().enumerate().rev() {
            if transformation.tone_applied.is_some() {
                continue;
            }
            let Some(mark) = transformation
                .mark_applied
                .map(|ch| ch.to_ascii_lowercase())
            else {
                continue;
            };
            if let Some((rule_idx, _)) =
                self.rules
                    .mark_rules
                    .iter()
                    .enumerate()
                    .find(|(_, rule)| {
                        rule.undo_behavior.is_some()
                            && rule.pattern.ends_with(trigger)
                            && rule
                                .result
                                .chars()
                                .next()
                                .map(|ch| ch.to_ascii_lowercase())
                                == Some(mark)
                    })
            {
                found = Some((idx, rule_idx));
                break;
            }
        }

        let Some((idx, rule_idx)) = found else {
            return None;
        };
        let rule = &self.rules.mark_rules[rule_idx];
        let undo_behavior = rule.undo_behavior.unwrap();
        let base_char = rule.pattern.chars().next()?;
        let transformation = &mut self.composition[idx];
        transformation.base_char = if transformation.is_upper {
            base_char.to_ascii_uppercase()
        } else {
            base_char
        };
        transformation.mark_applied = None;
        self.literal_mode = true;
        Some(match undo_behavior {
            UndoBehavior::AppendTrigger => TelexUndo::AppendTrigger,
            UndoBehavior::ConsumeTrigger => TelexUndo::ConsumeTrigger,
        })
    }

    pub fn append_literal(&mut self, ch: char) {
        self.append_char(ch);
    }

    fn append_char(&mut self, ch: char) {
        self.composition.push(Transformation {
            base_char: ch,
            mark_applied: None,
            tone_applied: None,
            is_upper: ch.is_uppercase(),
            raw_len: 1,
        });
    }

    fn apply_tone(&mut self, tone_char: char) -> Option<String> {
        if self.composition.is_empty() {
            return Some(tone_char.to_string());
        }

        self.retone_last_syllable(Some(tone_char));
        Some(self.flatten())
    }

    /// Keep exactly one tone in the last syllable and put it on the current
    /// tone target. The vowel cluster can grow or change shape after the tone
    /// was typed ("tiés" + "e" → "tiếng"), so the existing tone must follow it.
    /// A freshly typed `incoming` tone replaces the old one.
    fn retone_last_syllable(&mut self, incoming: Option<char>) {
        let range = self.last_syllable_range();
        let mut tone = incoming;
        for i in range.clone() {
            if let Some(existing) = self.composition[i].tone_applied.take() {
                tone.get_or_insert(existing);
            }
        }
        if let Some(tone) = tone {
            let pos = self.find_tone_position(range);
            self.composition[pos].tone_applied = Some(tone);
        }
    }

    fn last_syllable_range(&self) -> std::ops::Range<usize> {
        let mut start = 0usize;
        for (i, t) in self.composition.iter().enumerate().rev() {
            let ch = t.mark_applied.unwrap_or(t.base_char);
            if ch.is_whitespace() || ch == '.' || ch == ',' || ch == '!' || ch == '?' || ch == ';' || ch == ':' {
                start = i + 1;
                break;
            }
        }
        start..self.composition.len()
    }

    fn find_tone_position(&self, range: std::ops::Range<usize>) -> usize {
        let start = range.start;
        let mut vowels: Vec<usize> = Vec::new();

        for i in range {
            let ch = self.composition[i].mark_applied.unwrap_or(self.composition[i].base_char);
            if is_vowel(ch) {
                vowels.push(i);
            }
        }

        if vowels.is_empty() {
            return self.composition.len().saturating_sub(1);
        }

        // Exclude onset glides: in "qu…" the u and in "gi…" the i belong to the
        // initial consonant, not the vowel nucleus — so they must never carry the
        // tone (e.g. "quả" not "qủa", "giờ" not "gìơ"). Only strip the glide when
        // another vowel follows it; bare "gì"/"qu" keep the letter as the nucleus.
        if vowels.len() >= 2 && vowels[0] == start + 1 {
            let onset = self.composition[start].base_char.to_ascii_lowercase();
            let glide = self.composition[start + 1].base_char.to_ascii_lowercase();
            if (onset == 'q' && glide == 'u') || (onset == 'g' && glide == 'i') {
                vowels.remove(0);
            }
        }

        if vowels.len() == 1 {
            return vowels[0];
        }

        // Check the last two vowels with their actual characters (including marks applied)
        let cv1 = self.composition[vowels[vowels.len()-2]].mark_applied
            .unwrap_or(self.composition[vowels[vowels.len()-2]].base_char)
            .to_ascii_lowercase();
        let cv2 = self.composition[vowels[vowels.len()-1]].mark_applied
            .unwrap_or(self.composition[vowels[vowels.len()-1]].base_char)
            .to_ascii_lowercase();

        // Clusters where tone goes on the SECOND vowel:
        // oa/oe: hoá, khoẻ
        // uy: tuý
        // iê/yê: tiếng, biết, nguyễn
        // uô: muốn, buồn
        // ươ: tướng, đường
        // The marked forms count too: oă (hoặc, ngoằng) and uă (huằng) keep
        // the tone on the second vowel just like oa and ua do. `io` is not a
        // tone-on-second pair: "kimso" keeps the tone on the i ("kímo"), and
        // "giò" only looks like `io` because `gi` is an onset.
        let tone_on_second = matches!((cv1, cv2),
            ('o', 'a') | ('o', 'ă') | ('o', 'e') | ('u', 'y') |
            ('i', 'ê') | ('y', 'ê') | ('u', 'ô') | ('ư', 'ơ') |
            ('u', 'â') | ('u', 'ê') | ('u', 'ơ') | ('u', 'ă')
        );

        let has_coda = syllable_has_coda(&self.composition, *vowels.last().unwrap_or(&start));

        if tone_on_second {
            return vowels[vowels.len()-1];
        }

        // With a closed syllable the tone lands on the second vowel of a pair
        // ("xuans" → "xuán", not "xúan"); open syllables keep it on the first
        // ("hòa", "túy").
        if vowels.len() == 2 && has_coda {
            return vowels[1];
        }

        // Three+ vowels: tone on the middle one
        if vowels.len() >= 3 {
            return vowels[1];
        }

        // Default: tone on first vowel
        vowels[0]
    }

    fn flatten(&self) -> String {
        let mut output = String::new();

        for t in &self.composition {
            let base = t.mark_applied.unwrap_or(t.base_char);
            let mut ch = if let Some(tone) = t.tone_applied {
                apply_tone_to_char(base, tone)
            } else {
                base
            };

            if t.is_upper {
                // Unicode uppercase, not ASCII: composed Vietnamese letters
                // (â → Â) are outside the ASCII range.
                ch = ch.to_uppercase().next().unwrap_or(ch);
            }

            output.push(ch);
        }

        output
    }
}

fn is_vowel(ch: char) -> bool {
    matches!(ch.to_ascii_lowercase(),
        'a' | 'e' | 'i' | 'o' | 'u' | 'y' |
        'ă' | 'â' | 'ê' | 'ô' | 'ơ' | 'ư'
    )
}

/// Whether any letter follows the last vowel of a syllable, i.e. the syllable
/// has a coda.
fn syllable_has_coda(composition: &[Transformation], last_vowel: usize) -> bool {
    composition
        .iter()
        .skip(last_vowel + 1)
        .any(|t| !t.mark_applied.unwrap_or(t.base_char).is_whitespace())
}

/// The plain letter a mark was applied to ("ô" came from "o").
fn strip_mark(ch: char) -> char {
    match ch.to_ascii_lowercase() {
        'ă' | 'â' => 'a',
        'ê' => 'e',
        'ô' | 'ơ' => 'o',
        'ư' => 'u',
        'đ' => 'd',
        other => other,
    }
}

fn apply_tone_to_char(ch: char, tone: char) -> char {
    match (ch.to_ascii_lowercase(), tone) {
        // sắc
        ('a', 's') | ('a', '1') => 'á',
        ('ă', 's') | ('ă', '1') => 'ắ',
        ('â', 's') | ('â', '1') => 'ấ',
        ('e', 's') | ('e', '1') => 'é',
        ('ê', 's') | ('ê', '1') => 'ế',
        ('i', 's') | ('i', '1') => 'í',
        ('o', 's') | ('o', '1') => 'ó',
        ('ô', 's') | ('ô', '1') => 'ố',
        ('ơ', 's') | ('ơ', '1') => 'ớ',
        ('u', 's') | ('u', '1') => 'ú',
        ('ư', 's') | ('ư', '1') => 'ứ',
        ('y', 's') | ('y', '1') => 'ý',

        // huyền
        ('a', 'f') | ('a', '2') => 'à',
        ('ă', 'f') | ('ă', '2') => 'ằ',
        ('â', 'f') | ('â', '2') => 'ầ',
        ('e', 'f') | ('e', '2') => 'è',
        ('ê', 'f') | ('ê', '2') => 'ề',
        ('i', 'f') | ('i', '2') => 'ì',
        ('o', 'f') | ('o', '2') => 'ò',
        ('ô', 'f') | ('ô', '2') => 'ồ',
        ('ơ', 'f') | ('ơ', '2') => 'ờ',
        ('u', 'f') | ('u', '2') => 'ù',
        ('ư', 'f') | ('ư', '2') => 'ừ',
        ('y', 'f') | ('y', '2') => 'ỳ',

        // hỏi
        ('a', 'r') | ('a', '3') => 'ả',
        ('ă', 'r') | ('ă', '3') => 'ẳ',
        ('â', 'r') | ('â', '3') => 'ẩ',
        ('e', 'r') | ('e', '3') => 'ẻ',
        ('ê', 'r') | ('ê', '3') => 'ể',
        ('i', 'r') | ('i', '3') => 'ỉ',
        ('o', 'r') | ('o', '3') => 'ỏ',
        ('ô', 'r') | ('ô', '3') => 'ổ',
        ('ơ', 'r') | ('ơ', '3') => 'ở',
        ('u', 'r') | ('u', '3') => 'ủ',
        ('ư', 'r') | ('ư', '3') => 'ử',
        ('y', 'r') | ('y', '3') => 'ỷ',

        // ngã
        ('a', 'x') | ('a', '4') => 'ã',
        ('ă', 'x') | ('ă', '4') => 'ẵ',
        ('â', 'x') | ('â', '4') => 'ẫ',
        ('e', 'x') | ('e', '4') => 'ẽ',
        ('ê', 'x') | ('ê', '4') => 'ễ',
        ('i', 'x') | ('i', '4') => 'ĩ',
        ('o', 'x') | ('o', '4') => 'õ',
        ('ô', 'x') | ('ô', '4') => 'ỗ',
        ('ơ', 'x') | ('ơ', '4') => 'ỡ',
        ('u', 'x') | ('u', '4') => 'ũ',
        ('ư', 'x') | ('ư', '4') => 'ữ',
        ('y', 'x') | ('y', '4') => 'ỹ',

        // nặng
        ('a', 'j') | ('a', '5') => 'ạ',
        ('ă', 'j') | ('ă', '5') => 'ặ',
        ('â', 'j') | ('â', '5') => 'ậ',
        ('e', 'j') | ('e', '5') => 'ẹ',
        ('ê', 'j') | ('ê', '5') => 'ệ',
        ('i', 'j') | ('i', '5') => 'ị',
        ('o', 'j') | ('o', '5') => 'ọ',
        ('ô', 'j') | ('ô', '5') => 'ộ',
        ('ơ', 'j') | ('ơ', '5') => 'ợ',
        ('u', 'j') | ('u', '5') => 'ụ',
        ('ư', 'j') | ('ư', '5') => 'ự',
        ('y', 'j') | ('y', '5') => 'ỵ',

        // unknown — return unchanged
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(method: InputMethod, input: &str) -> String {
        let mut engine = BambooEngine::new(method);
        let mut output = String::new();
        for ch in input.chars() {
            if let Some(o) = engine.process_key(ch) {
                output = o;
            }
        }
        output
    }

    #[test]
    fn test_telex_tone() {
        assert_eq!(process(InputMethod::Telex, "tieengs"), "tiếng");
        assert_eq!(process(InputMethod::Telex, "dduwowngf"), "đường");
        assert_eq!(process(InputMethod::Telex, "thuw"), "thư");
    }

    #[test]
    fn test_telex_marks() {
        assert_eq!(process(InputMethod::Telex, "aa"), "â");
        assert_eq!(process(InputMethod::Telex, "ee"), "ê");
        assert_eq!(process(InputMethod::Telex, "oo"), "ô");
        assert_eq!(process(InputMethod::Telex, "aw"), "ă");
        assert_eq!(process(InputMethod::Telex, "ow"), "ơ");
        assert_eq!(process(InputMethod::Telex, "uw"), "ư");
        assert_eq!(process(InputMethod::Telex, "dd"), "đ");
    }

    #[test]
    fn test_vni_tone() {
        assert_eq!(process(InputMethod::Vni, "d9"), "đ");
        assert_eq!(process(InputMethod::Vni, "u7"), "ư");
        assert_eq!(process(InputMethod::Vni, "o7"), "ơ");
        assert_eq!(process(InputMethod::Vni, "d9u7o7ng2"), "đường");
        assert_eq!(process(InputMethod::Vni, "tie6ng1"), "tiếng");
        assert_eq!(process(InputMethod::Vni, "thu3"), "thủ");
        assert_eq!(process(InputMethod::Vni, "xa4"), "xã");
        assert_eq!(process(InputMethod::Vni, "na85ng5"), "nặng");
    }

    #[test]
    fn test_vni_marks() {
        assert_eq!(process(InputMethod::Vni, "a6"), "â");
        assert_eq!(process(InputMethod::Vni, "e6"), "ê");
        assert_eq!(process(InputMethod::Vni, "o6"), "ô");
        assert_eq!(process(InputMethod::Vni, "o7"), "ơ");
        assert_eq!(process(InputMethod::Vni, "u7"), "ư");
        assert_eq!(process(InputMethod::Vni, "a8"), "ă");
        assert_eq!(process(InputMethod::Vni, "d9"), "đ");
    }

    #[test]
    fn test_tone_placement() {
        // oa cluster: tone on second vowel → hoá (standard Vietnamese IME convention)
        assert_eq!(process(InputMethod::Telex, "hoas"), "hoá");
        // thuố = th + uô + sắc → tone on ô (uô cluster → tone on second)
        assert_eq!(process(InputMethod::Telex, "thuoos"), "thuố");
    }

    #[test]
    fn test_reset() {
        let mut engine = BambooEngine::new(InputMethod::Telex);
        engine.process_key('t');
        engine.reset();
        assert!(engine.get_output().is_empty());
    }

    #[test]
    fn test_uppercase_preservation() {
        let mut engine = BambooEngine::new(InputMethod::Telex);
        engine.process_key('T');
        engine.process_key('i');
        engine.process_key('e');
        engine.process_key('e');
        engine.process_key('n');
        engine.process_key('g');
        engine.process_key('s');
        assert_eq!(engine.get_output(), "Tiếng");
    }

    #[test]
    fn test_simple_words() {
        assert_eq!(process(InputMethod::Telex, "chafo"), "chào");
        assert_eq!(process(InputMethod::Vni, "chao2"), "chào");
    }

#[test]
fn test_telex_tuaan() {
    let mut e = crate::bamboo::BambooEngine::new(crate::input_method::InputMethod::Telex);
    let mut out = String::new();
    for ch in "Tuaans".chars() {
        if let Some(o) = e.process_key(ch) { out = o; }
    }
    assert_eq!(out, "Tuấn", "Expected Tuấn, got {}", out);
}

#[test]
fn test_telex_nguyeenx() {
    let mut e = crate::bamboo::BambooEngine::new(crate::input_method::InputMethod::Telex);
    let mut out = String::new();
    for ch in "nguyeenx".chars() {
        if let Some(o) = e.process_key(ch) { out = o; }
    }
    assert_eq!(out, "nguyễn", "Expected nguyễn, got {}", out);
}

#[test]
fn test_telex_gios() {
    let mut e = crate::bamboo::BambooEngine::new(crate::input_method::InputMethod::Telex);
    let mut out = String::new();
    for ch in "gios".chars() {
        if let Some(o) = e.process_key(ch) { out = o; }
    }
    assert_eq!(out, "gió", "Expected gió, got {}", out);
}



    #[test]
    fn test_telex_ua_horn() {
        // "w" after a "ua" cluster puts the horn on the u (ưa), it must not
        // put the breve on the a ("xuă" is not a valid Vietnamese syllable).
        assert_eq!(process(InputMethod::Telex, "xuaw"), "xưa");
        assert_eq!(process(InputMethod::Telex, "chuaw"), "chưa");
        assert_eq!(process(InputMethod::Telex, "muaw"), "mưa");
        assert_eq!(process(InputMethod::Telex, "Xuaw"), "Xưa");
        // With a following tone the horn target still carries the tone.
        assert_eq!(process(InputMethod::Telex, "luawr"), "lửa");
        // "qu" glide exception: the u belongs to the initial, a takes the breve.
        assert_eq!(process(InputMethod::Telex, "quawng"), "quăng");
        // VNI parity.
        assert_eq!(process(InputMethod::Vni, "xua7"), "xưa");
        assert_eq!(process(InputMethod::Vni, "qua8ng"), "quăng");
    }

    #[test]
    fn test_telex_r_as_normal_char() {
        let mut e = BambooEngine::new(InputMethod::Telex);
        let mut out = String::new();
        for ch in "tr".chars() {
            if let Some(o) = e.process_key(ch) { out = o; }
        }
        assert_eq!(out, "tr");
        out.clear(); e.reset();
        for ch in "traf".chars() {
            if let Some(o) = e.process_key(ch) { out = o; }
        }
        assert_eq!(out, "trà");
        out.clear(); e.reset();
        for ch in "tar".chars() {
            if let Some(o) = e.process_key(ch) { out = o; }
        }
        assert_eq!(out, "tả");
        out.clear(); e.reset();
        for ch in "tramr".chars() {
            if let Some(o) = e.process_key(ch) { out = o; }
        }
        assert_eq!(out, "trảm");
    }


}
