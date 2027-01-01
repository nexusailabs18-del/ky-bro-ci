//! KYVELIX-WKA148 — a placeholder LINE is not a placeholder SLOT.
//!
//! WKA117's P0-2 arm scanned every rendered-text line for a placeholder phrase,
//! so real documentation TITLES inside long documents escalated a sufficient
//! page into ~870 ms of gain-0 work (WKA144: docs.python.org 0.77 → 0.58 p/s,
//! `5.4. Loading`, `Text Processing Services`, `select — Waiting for I/O
//! completion`, `Loading of .netrc files.`, `Fetching internet resources with
//! urllib`).
//!
//! The fix is gate-side only ([`nf::placeholder_slot_in_text`]): a slot is a
//! BARE field line, or any placeholder line in a document of ≤ 8 content lines
//! (WKA117's 54-char one-field calibration). P0-1 field evidence and P0-3's
//! settle window keep the phrase-wide predicate on purpose.

use cdp::native_fastpath as nf;

/// A document that is clearly NOT one field: 20 prose lines.
fn long_doc(extra: &str) -> String {
    let mut s = String::new();
    for i in 0..20 {
        s.push_str(&format!("Paragraph {i} about tools and clocks.\n"));
    }
    s.push_str(extra);
    s
}

fn signals(text: &str, scripts: usize) -> nf::Tier0Signals {
    nf::Tier0Signals {
        text_len: text.chars().count(),
        html_len: text.len() * 2,
        nodes: 200,
        elements: 200,
        links: 12,
        script_count: scripts,
        payload_hint: false,
        title_len: 20,
    }
}

fn gate(text: &str, scripts: usize) -> nf::GateVerdict {
    let sig = signals(text, scripts);
    nf::tier0_gate_with_unresolved(&sig, text, 0, None, true)
}

/// WKA144's five measured false positives, each a real title in a long doc.
const TITLES: &[&str] = &[
    "5.4. Loading",
    "Text Processing Services",
    "select — Waiting for I/O completion",
    "Loading of .netrc files.",
    "Fetching internet resources with urllib",
];

#[test]
fn wka148_doc_titles_do_not_escalate_a_long_document() {
    for title in TITLES {
        let text = long_doc(title);
        assert!(
            nf::placeholder_in_text(&text).is_some(),
            "the phrase is still present (P0-1/P0-3 keep the wide predicate): {title}"
        );
        assert!(
            !nf::has_placeholder_slot(&text),
            "a title is not a pending field: {title}"
        );
        assert_eq!(
            gate(&text, 1),
            nf::GateVerdict::Sufficient,
            "a documentation title must keep the fast path: {title}"
        );
    }
}

#[test]
fn wka148_bare_field_line_still_escalates() {
    // A real pending slot in an otherwise long document: the whole line IS the
    // placeholder (a `<p id="slot">Loading</p>` block emits its own line).
    for bare in [
        "Loading",
        "  loading…  ",
        "Please wait",
        "Please wait:",
        "Fetching...",
        "Just a moment!",
        "Processing",
    ] {
        let text = long_doc(bare);
        assert_eq!(
            gate(&text, 1),
            nf::GateVerdict::UnresolvedPlaceholder,
            "a bare placeholder field must escalate: {bare:?}"
        );
    }
}

#[test]
fn wka148_one_field_document_keeps_wka117_calibration() {
    // WKA117's own fixture: 54 chars of stale SSR text is the whole page.
    const STALE: &str = "Previous listing, price 99.00, waiting for a new update";
    // The aggregate CHAR floor runs before the placeholder arm, so a 54-char
    // document is `ThinChars` (it escalates anyway — a different reason), and
    // the one-field shape has to be pinned above the floor: 4 × 54 = 218 chars
    // in 4 content lines.
    assert_eq!(gate(STALE, 1), nf::GateVerdict::ThinChars);
    let four_lines = format!("{STALE}\n{STALE}\n{STALE}\n{STALE}");
    assert_eq!(
        gate(&four_lines, 1),
        nf::GateVerdict::UnresolvedPlaceholder,
        "≤8 content lines means the document is ONE field"
    );
    // 9 content lines is no longer one field.
    let nine_lines = format!("{four_lines}\n{STALE}\n{STALE}\n{STALE}\n{STALE}\n{STALE}");
    assert_eq!(gate(&nine_lines, 1), nf::GateVerdict::Sufficient);
    // The sweep's boilerplate + slot shape (19.4 k on one line + "Loading"):
    // a long document that STILL escalates, through the bare-line arm.
    let boiler = "Ordinary user guide paragraph about tools and clocks. ".repeat(360);
    let sweep = format!("{boiler}\nLoading");
    assert_eq!(gate(&sweep, 1), nf::GateVerdict::UnresolvedPlaceholder);
    // The same document with the slot as a TITLE (many lines) is sufficient.
    let titled = long_doc("Loading of .netrc files.");
    assert_eq!(gate(&titled, 1), nf::GateVerdict::Sufficient);
    // No script ⇒ nothing can resolve it ⇒ still a skip.
    assert_eq!(gate(&sweep, 0), nf::GateVerdict::Sufficient);
}

#[test]
fn wka148_slot_line_is_bare_only() {
    assert_eq!(nf::placeholder_slot_line("Loading"), Some("loading"));
    assert_eq!(nf::placeholder_slot_line("  loading…  "), Some("loading"));
    assert_eq!(nf::placeholder_slot_line("Fetching:"), Some("fetching"));
    assert_eq!(
        nf::placeholder_slot_line("Please wait."),
        Some("please wait")
    );
    // Prefixes, suffixes and trailing prose are headings/prose, not fields.
    for not_slot in TITLES {
        assert_eq!(nf::placeholder_slot_line(not_slot), None, "{not_slot}");
    }
    assert_eq!(
        nf::placeholder_slot_line("Loading the truck takes twenty minutes."),
        None
    );
    assert_eq!(nf::placeholder_slot_line("Unloading the truck"), None);
    assert_eq!(nf::placeholder_slot_line(""), None);
    assert_eq!(nf::placeholder_slot_line("   "), None);
}

#[test]
fn wka148_wide_predicate_is_unchanged_for_p01_and_p03() {
    // P0-1 (frozen vs live placeholder evidence) and P0-3 (settle window) must
    // still see phrase-wide placeholders; only the gate arm narrowed.
    let title_doc = long_doc("Text Processing Services");
    assert!(nf::has_placeholder(&title_doc));
    assert!(!nf::has_placeholder_slot(&title_doc));
    let ev = nf::text_evidence("Text Processing Services", "FRESHITEM 72.00", false);
    assert!(ev.frozen_placeholder);
    assert!(nf::wants_ready_settle("Text Processing Services", 8));
}

#[test]
fn wka148_switch_off_and_marker_arms_are_untouched() {
    let text = long_doc("Loading");
    let sig = signals(&text, 1);
    // `KYVELIX_TIER0_UNRESOLVED=0` still restores the pure size gate.
    assert_eq!(
        nf::tier0_gate_with_unresolved(&sig, &text, 0, None, false),
        nf::GateVerdict::Sufficient
    );
    // The required-marker arm is independent of the slot shape.
    let plain = long_doc("Article body without the needle.");
    let sig2 = signals(&plain, 1);
    assert_eq!(
        nf::tier0_gate_with_unresolved(&sig2, &plain, 0, Some("FRESHITEM"), true),
        nf::GateVerdict::UnresolvedMarker
    );
}
