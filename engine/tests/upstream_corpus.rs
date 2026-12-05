//! Upstream bamboo-core corpus (MIT, © 2018 Luong Thanh Lam).
//!
//! The tables in `tests/testdata/bamboo/` are copied from the upstream engine
//! vietc's composition core is derived from; see `SOURCES.md` there for the
//! provenance and the licence. Cases where vietc deliberately differs from
//! upstream are listed in `deviations.tsv` with a reason, and stay asserted
//! against the vietc value so the difference cannot rot silently.
//!
//! Rows flagged `auto_restore = true` are asserted the way the user sees them
//! after the word is committed: vietc decides auto-restore on the separator, so
//! the row is typed with a trailing space and the expected word gets one too.

use std::collections::HashMap;
use vietc_engine::{Engine, EngineEvent, InputMethod, W2uMode};

fn data(file: &str) -> String {
    let path = format!("{}/tests/testdata/bamboo/{file}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

/// Rows of a TSV table, header skipped.
fn rows(file: &str) -> Vec<Vec<String>> {
    data(file)
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.split('\t').map(|c| c.to_string()).collect())
        .collect()
}

fn method(name: &str) -> InputMethod {
    match name {
        "telex" => InputMethod::Telex,
        "vni" => InputMethod::Vni,
        other => panic!("unknown method {other:?}"),
    }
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
fn typed(method: InputMethod, keys: &str, auto_restore: bool, w2u: W2uMode) -> String {
    let mut engine = Engine::new(method);
    engine.set_enabled(true);
    engine.set_auto_restore(auto_restore);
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

/// What vietc puts on screen for a corpus row, and whether the row was typed
/// with a trailing space to exercise the commit-time auto-restore decision.
fn row_output(m: &str, keys: &str, auto_restore: bool, w2u: W2uMode) -> (String, bool) {
    let commit = auto_restore && !keys.chars().last().map(is_flush_char).unwrap_or(false);
    let typed_keys = if commit { format!("{keys} ") } else { keys.to_string() };
    (typed(method(m), &typed_keys, auto_restore, w2u), commit)
}

fn with_space(text: &str, space: bool) -> String {
    if space {
        format!("{text} ")
    } else {
        text.to_string()
    }
}

/// (method, keys, w2u) -> (upstream, vietc, reason)
fn deviations() -> HashMap<(String, String, String), (String, String, String)> {
    rows("deviations.tsv")
        .into_iter()
        .map(|r| {
            (
                (r[0].clone(), r[1].clone(), r[2].clone()),
                (r[3].clone(), r[4].clone(), r[5].clone()),
            )
        })
        .collect()
}

/// (method, keys, w2u) -> auto_restore flag of the corpus row
fn case_flags() -> HashMap<(String, String, String), bool> {
    rows("cases.tsv")
        .into_iter()
        .map(|r| ((r[0].clone(), r[1].clone(), r[4].clone()), r[3] == "true"))
        .collect()
}

#[test]
fn upstream_cases_match_or_are_recorded_deviations() {
    let deviations = deviations();
    let all = rows("cases.tsv");
    let mut fails = Vec::new();
    for row in &all {
        let (m, keys, expected, auto_restore, w2u, source) =
            (&row[0], &row[1], &row[2], &row[3], &row[4], &row[5]);
        let (got, space) = row_output(m, keys, auto_restore == "true", W2uMode::from_name(w2u));
        let want = deviations
            .get(&(m.clone(), keys.clone(), w2u.clone()))
            .map(|d| d.1.clone())
            .unwrap_or_else(|| expected.clone());
        let want = with_space(&want, space);
        if got != want {
            fails.push(format!(
                "{m:>5} {keys:>28} -> {got:>22}  want {want:>22}  [{source}]"
            ));
        }
    }
    assert!(
        fails.is_empty(),
        "{} of {} upstream cases mismatch:\n{}",
        fails.len(),
        all.len(),
        fails.join("\n")
    );
}

#[test]
fn recorded_deviations_still_hold() {
    let flags = case_flags();
    let mut fails = Vec::new();
    for row in rows("deviations.tsv") {
        let (m, keys, w2u, upstream, vietc, reason) =
            (&row[0], &row[1], &row[2], &row[3], &row[4], &row[5]);
        let auto_restore = *flags
            .get(&(m.clone(), keys.clone(), w2u.clone()))
            .unwrap_or(&false);
        let (got, space) = row_output(m, keys, auto_restore, W2uMode::from_name(w2u));
        let (upstream, vietc) = (with_space(upstream, space), with_space(vietc, space));
        if got == upstream {
            fails.push(format!(
                "{m} {keys}: deviation is stale, vietc now matches upstream {upstream:?} — drop the row ({reason})"
            ));
        } else if got != vietc {
            fails.push(format!(
                "{m} {keys}: deviation says {vietc:?} but vietc now gives {got:?} ({reason})"
            ));
        }
    }
    assert!(fails.is_empty(), "deviation table out of date:\n{}", fails.join("\n"));
}

#[test]
fn upstream_keystroke_steps_match() {
    let mut fails = Vec::new();
    for row in rows("steps.tsv") {
        let (m, keys, expected_steps, source) = (&row[0], &row[1], &row[2], &row[3]);
        let mut engine = Engine::new(method(m));
        engine.set_enabled(true);
        let wants: Vec<&str> = expected_steps.split('|').collect();
        let keys: Vec<char> = keys.chars().collect();
        if keys.len() != wants.len() {
            fails.push(format!(
                "{m} {keys:?}: {} keys vs {} steps [{source}]",
                keys.len(),
                wants.len()
            ));
            continue;
        }
        for (i, ch) in keys.iter().enumerate() {
            engine.process_key(*ch);
            let got = engine.buffer();
            if got != wants[i] {
                fails.push(format!(
                    "{m} {keys:?} step {i} ({ch:?}) -> {got:?}  want {:?}  [{source}]",
                    wants[i]
                ));
            }
        }
    }
    assert!(fails.is_empty(), "keystroke step mismatches:\n{}", fails.join("\n"));
}

#[test]
fn every_case_names_its_upstream_source() {
    for row in rows("cases.tsv") {
        assert_eq!(row.len(), 6, "malformed row {row:?}");
        assert!(!row[5].is_empty(), "row without source: {row:?}");
    }
    for row in rows("excluded.tsv") {
        assert_eq!(row.len(), 5, "malformed row {row:?}");
        assert!(!row[4].is_empty(), "excluded row without reason: {row:?}");
    }
    for row in rows("deviations.tsv") {
        assert_eq!(row.len(), 6, "malformed row {row:?}");
        assert!(!row[5].is_empty(), "deviation row without reason: {row:?}");
    }
}

/// A deviation that no longer has a case row would stop being checked against
/// the corpus, so the two tables must stay in step.
#[test]
fn every_deviation_belongs_to_a_case() {
    let flags = case_flags();
    let mut orphan = Vec::new();
    for row in rows("deviations.tsv") {
        assert_eq!(row.len(), 6, "malformed deviation row {row:?}");
        if !flags.contains_key(&(row[0].clone(), row[1].clone(), row[2].clone())) {
            orphan.push(format!("{} {} {}", row[0], row[1], row[2]));
        }
    }
    assert!(orphan.is_empty(), "deviations without a case row: {orphan:?}");
}
