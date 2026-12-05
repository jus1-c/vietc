# Upstream bamboo-core corpus

Test data in this directory is copied from the **bamboo-core** Vietnamese input
method engine, which is the engine `engine/src/bamboo.rs` is derived from.

| Source | Commit | Licence |
|---|---|---|
| [bamboo-vi/bamboo-core](https://github.com/bamboo-vi/bamboo-core) | `ad3ee164ac53c25a902312d8f280af5859cd1c14` | MIT |
| [BambooEngine/bamboo-core](https://github.com/BambooEngine/bamboo-core) | `b2e49a2b48c7d3772a3673142a7747eccd9d5f79` | MIT |

Copyright (C) 2018 Luong Thanh Lam <ltlam93@gmail.com> and (C) 2024 nguien
<nguyen10t2lhp@gmail.com>. The upstream licence text is in `LICENSE` next to
this file, as MIT requires for copies.

## Files

| File | Rows | Meaning |
|---|---|---|
| `cases.tsv` | 400 | `method`, `keys`, `expected`, `auto_restore`, `w2u`, `source` — asserted by `engine/tests/upstream_corpus.rs` |
| `steps.tsv` | 10 | `method`, `keys`, `expected_steps` (`|`-joined per-keystroke output), `source` |
| `excluded.tsv` | 116 | upstream cases kept for reference but not asserted, with the reason |
| `deviations.tsv` | 9 | `method`, `keys`, `w2u`, `upstream`, `vietc`, `reason` — cases where vietc still differs from upstream |

391 of the 400 asserted cases produce exactly what upstream expects; the other 9
are pinned to the vietc output recorded in `deviations.tsv`, so a change in either
direction shows up as a test failure.

## Upstream files used

- `bamboo-vi/bamboo-core/tests/horn_placement.rs`
- `bamboo-vi/bamboo-core/tests/vi_uvie_comprehensive_suite.rs`
- `bamboo-vi/bamboo-core/tests/skey_comparison_suite.rs`
- `bamboo-vi/bamboo-core/tests/hoa_style_tone_open_pair.rs`
- `bamboo-vi/bamboo-core/tests/keystroke_verification.rs`
- `bamboo-vi/bamboo-core/tests/extended_onsets.rs` (excluded only)
- `bamboo-vi/bamboo-core/tests/extended_finals.rs` (excluded only)
- `BambooEngine/bamboo-core/bamboo_test.go`

## How rows are asserted

- A row is typed key by key through `Engine::process_key` against a simulated
  screen, so the expected text is what the user actually sees.
- Rows flagged `auto_restore = true` are typed with a trailing space, because
  vietc decides auto-restore when the word is committed, not while composing.
- The `w2u` column is the `w` → `ư` mode the row needs: `everywhere` for the rows
  upstream generated with its `Telex W` / `Telex 2` presets (and for every Go
  suite row, which is built with `Telex 2`), `disabled` for plain Telex. The
  runner sets the matching `W2uMode` per row. vietc's own default is `non_start`.
- The plain `replay_*` helpers still default to `disabled`; the daemon uses the
  `*_with_w2u` variants so the X11/keymap replay path matches the live engine.
- A key can appear twice in `cases.tsv` when two upstream files assert it; each
  row keeps its own `source`. A key can also appear in `excluded.tsv` under a
  different input method or scenario. `deviations.tsv` is keyed by
  `(method, keys, w2u)`, and `every_deviation_belongs_to_a_case` keeps the two
  tables in step.

## What was excluded, and why

vietc has no equivalent for these upstream features, so asserting them would only
measure a missing feature: `extended_onsets`, `extended_finals`,
`TelexBracketUO`, bracket transform keys (`[`, `]`, `{`, `}`), z-processing,
`ToneStyle::Modern`, the Microsoft layout, `EnglishMode` output, mixed
English/Vietnamese steps, backspace and restore-last-word suites, and `IsValid`
assertions.
