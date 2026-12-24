//! KYVELIX-W772A — the Tier-2 lazy-name table must spell real identifiers.
//!
//! The prelude installs one-shot getters for ~150 standard globals from a
//! source-level name table (`__KY_T2_A` + `__KY_T2_B`). The table is split
//! into `'a|b|c'` chunks and every name carries a `~` so no single source
//! line spells an assignable global name (the jsrt lazy-splitter's
//! conservative reference check rejects a deferred helper that mentions such
//! a name even inside a string literal).
//!
//! W763A's `globals-no-leak` gate found the defect that split introduced:
//! **32 chunk boundaries had lost their `|`**, so `NodeIt~erator` + `Nod~eList`
//! concatenated into one token and `replace('~','')` (which removes only the
//! FIRST tilde) published a global literally named `NodeIteratorNod~eList` —
//! plus 30 siblings — on every arm. A name with a `~` in it is a one-line
//! engine tell; the same merge also silently *dropped* 32 real globals
//! (`NodeList`, `Observable`, `OffscreenCanvas`, `Attr`, `AudioContext`,
//! `atob`, `btoa`, `location`, `postMessage`, `URL`, …).
//!
//! The engine-side invariant ("never publish a non-identifier global") now
//! lives in jsrt's `engine_extras` guard (W767A), and
//! `crates/jsrt/tests/w767a_global_names.rs` asserts the count of names it
//! had to refuse is 0 or the known 31. This test is the cdp-owned half: the
//! table itself must never produce a token that is not an identifier.
//!
//! Source-level only (no engine), so it runs in every cdp test job.

const PRELUDE: &str = include_str!("../src/prelude.js");

/// The table's chunks, in source order, exactly as the runtime concatenates
/// them: `__KY_T2_A`'s chunks joined with nothing, then `__KY_T2_B`'s.
fn table_chunks() -> Vec<String> {
    let start = PRELUDE
        .find("    const __KY_T2_A = '")
        .expect("__KY_T2_A table present");
    let end_mark = "|win~dow';";
    let end = PRELUDE[start..]
        .find(end_mark)
        .map(|i| start + i + end_mark.len())
        .expect("__KY_T2_B table terminator present");
    let region = &PRELUDE[start..end];

    let mut chunks = Vec::new();
    let mut rest = region;
    while let Some(q) = rest.find('\'') {
        let after = &rest[q + 1..];
        let close = after.find('\'').expect("unterminated table chunk");
        chunks.push(after[..close].to_string());
        rest = &after[close + 1..];
    }
    assert!(chunks.len() > 30, "expected the full table, got {} chunks", chunks.len());
    chunks
}

/// The runtime join: `__KY_T2_A + '|' + __KY_T2_B`, then `.split('|')`.
fn table_tokens() -> Vec<String> {
    let chunks = table_chunks();
    let b = chunks
        .iter()
        .position(|c| c.starts_with("Readabl~eStream"))
        .expect("__KY_T2_B's first chunk");
    let a_join = chunks[..b].join("");
    let b_join = chunks[b..].join("");
    (a_join + "|" + &b_join)
        .split('|')
        .map(|s| s.to_string())
        .collect()
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

#[test]
fn w772a_every_chunk_boundary_keeps_its_separator() {
    let chunks = table_chunks();
    let b = chunks
        .iter()
        .position(|c| c.starts_with("Readabl~eStream"))
        .expect("__KY_T2_B's first chunk");
    for i in 1..chunks.len() {
        // The A→B boundary is joined explicitly at run time (`+ '|' +`).
        if i == b {
            continue;
        }
        assert!(
            chunks[i - 1].ends_with('|') || chunks[i].starts_with('|'),
            "chunk boundary {i} lost its `|` separator: …{:?} + {:?}… \
             (this is the W763A `NodeIteratorNod~eList` defect)",
            &chunks[i - 1][chunks[i - 1].len().saturating_sub(16)..],
            &chunks[i][..chunks[i].len().min(16)]
        );
    }
}

#[test]
fn w772a_no_table_token_carries_a_leftover_tilde() {
    let tokens = table_tokens();
    let mut bad = Vec::new();
    for t in &tokens {
        assert!(!t.is_empty(), "empty table token (a boundary doubled its `|`)");
        let n = t.replacen('~', "", 1);
        if n.contains('~') || !is_identifier(&n) {
            bad.push(format!("{t} -> {n}"));
        }
    }
    assert!(
        bad.is_empty(),
        "the Tier-2 table publishes names that are not JS identifiers \
         (a global with a `~` in it is a one-line engine tell): {bad:?}"
    );
}

#[test]
fn w772a_table_is_complete_and_unique() {
    let names: Vec<String> = table_tokens()
        .iter()
        .map(|t| t.replacen('~', "", 1))
        .collect();
    assert_eq!(names.len(), 150, "the table must spell all 150 names");
    let mut seen = std::collections::BTreeSet::new();
    for n in &names {
        assert!(seen.insert(n.clone()), "duplicate table name: {n}");
    }
    // The 32 names the missing separators used to swallow must be back.
    for must in [
        "NodeList",
        "Observable",
        "OffscreenCanvas",
        "NodeIterator",
        "Attr",
        "AudioContext",
        "URL",
        "Element",
        "Event",
        "EventTarget",
        "location",
        "postMessage",
        "atob",
        "btoa",
        "createImageBitmap",
        "scrollTo",
        "scrollBy",
        "frames",
    ] {
        assert!(seen.contains(must), "table lost `{must}` (chunk-boundary merge)");
    }
    // …and a merged pair is always longer than any single real name here.
    for n in &names {
        assert!(
            n.len() <= 40,
            "`{n}` is long enough to be two merged names (chunk-boundary defect)"
        );
    }
}

#[test]
fn w772a_table_skips_private_names_at_run_time() {
    // The install loop must keep skipping `__ky*` entries (they are swept into
    // the symbol registry, never published) and must skip an empty token.
    let loop_at = PRELUDE
        .find("(function __kyTier2Once() {")
        .expect("the tier-2 install loop present");
    let loop_src = &PRELUDE[loop_at..];
    let loop_end = loop_src
        .find("})();")
        .expect("the tier-2 install loop is closed");
    let loop_src = &loop_src[..loop_end];
    assert!(
        loop_src.contains("if (__n.indexOf('__ky') === 0) continue;"),
        "private names must not get a public lazy getter"
    );
    assert!(
        loop_src.contains("if (!__n || __n.indexOf('~') >= 0) continue;"),
        "an empty or `~`-bearing token must never become a global"
    );
}
