//! KYVELIX-WKA117 — the four P0 content-integrity decision rules.
//!
//! The 2026-12-26 weakness sweep found four ways the text scraper returned the
//! WRONG text while looking successful. Each one is a DECISION, so the decision
//! is a pure function in `cdp::native_fastpath` and this file pins it against
//! the sweep's own fixture strings:
//!
//! * P0-1 `serve_live` — a shorter VALID replacement ("Previous listing, price
//!   99.00, waiting for a new update" → "FRESHITEM 72.00") must beat the stale
//!   frozen tier-0 text, while a hydration WIPE (live text empty / a
//!   placeholder shell) and a mid-flight truncation must still fall back to it.
//! * P0-2 `tier0_gate_for_text_unresolved` — a document that is sufficient by
//!   aggregate size but carries an unresolved placeholder line (or misses a
//!   configured required marker) escalates instead of skipping; the long STATIC
//!   control stays on the tier-0 fast path.
//! * P0-3 `wants_ready_settle` — only placeholder/empty documents open the
//!   bounded post-ready mutation window (a fresh 16-char page pays nothing).
//! * P0-8 `vis_reapply` — the tier-0 visibility plan is rebuilt against a
//!   CURRENT snapshot, so class-hidden content is excluded after page JS ran and
//!   a dynamically REVEALED element (inline `display`) stays visible.
//!
//! Env is process-global; the workspace rule is `--test-threads=1`, and every
//! env-touching test restores what it changed.

use cdp::native_fastpath as nf;
use serde_json::json;

const STALE: &str = "Previous listing, price 99.00, waiting for a new update";
const FRESH: &str = "FRESHITEM 72.00";
const BOILER: &str = "Ordinary user guide paragraph about tools and clocks. ";

fn long_boiler() -> String {
    BOILER.repeat(360)
}

// ---------------------------------------------------------------------------
// P0-1 — replacement evidence
// ---------------------------------------------------------------------------

#[test]
fn wka117_p01_short_valid_replacement_beats_stale_longer_text() {
    // The sweep's fixture: 54 chars of stale SSR text, 16 chars of fresh text.
    assert!(
        nf::serve_live(STALE, FRESH, false),
        "a shorter replacement must win when new content appears and the old value is gone"
    );
    // The mirror image (a longer live text) still wins, exactly as before.
    assert!(nf::serve_live(FRESH, STALE, false));
    let ev = nf::text_evidence(STALE, FRESH, false);
    assert!(ev.novel_words >= 1, "FRESHITEM/72.00 are new: {ev:?}");
    assert!(ev.lost_words >= 1, "the stale listing words are gone: {ev:?}");
    assert!(ev.frozen_placeholder, "stale shape carries 'waiting for'");
    assert!(!ev.live_placeholder);
    assert!(ev.replacement);
}

#[test]
fn wka117_p01_long_article_with_stale_loading_field_serves_fresh() {
    // 19,448 chars where only one field is stale: the long article keeps almost
    // all of its content, so the retention floor is met and the resolved field
    // wins even though the live text is a hair shorter.
    // NOTE the newline: the rendered-text contract emits block line breaks, so
    // a pending `<p id="slot">Loading</p>` is its OWN line (a 19.4 k single line
    // is not a placeholder — that is the whole point of the 64-char bound).
    let frozen = format!("{}\n{}", long_boiler(), "Loading");
    let live = format!("{}\n{}", long_boiler(), FRESH);
    assert!(nf::serve_live(&frozen, &live, false));
    let ev = nf::text_evidence(&frozen, &live, false);
    assert!(ev.retained_ratio > 0.99, "retention {ev:?}");
    assert!(ev.frozen_placeholder && !ev.live_placeholder);
}

#[test]
fn wka117_p01_hydration_wipe_keeps_useful_ssr() {
    // react.dev/bbc/sephora class: page JS deletes the server-rendered text.
    let frozen = format!("{}{}", long_boiler(), "Server rendered article body.");
    assert!(!nf::serve_live(&frozen, "", false), "empty live text is a wipe");
    assert!(!nf::serve_live(&frozen, "   \n  ", false));
    // A wipe that repaints a generic cookie shell introduces novel words but
    // drops essentially everything: retention fails, so the SSR text is kept.
    assert!(!nf::serve_live(
        &frozen,
        "We use cookies. Accept all.",
        false
    ));
    // A wipe that leaves a "Loading" shell behind is not fresh content either.
    assert!(!nf::serve_live(&frozen, "Loading…", false));
}

#[test]
fn wka117_p01_partial_hydration_truncation_keeps_tier0_floor() {
    // WKA53's asos case: the W723A deadline cut hydration mid-flight, so the
    // live text is a slightly shorter rewrite of the same content. With no
    // placeholder and a partial hydration, the frozen text stays authoritative.
    let frozen = format!("{}{}", long_boiler(), "Price 41.00 in stock.");
    let live = format!("{}{}", long_boiler(), "Price 41.00 in");
    assert!(
        !nf::serve_live(&frozen, &live, true),
        "a partial hydration must not shrink the reply"
    );
    // A pure TRUNCATION is not a replacement even with a completed hydration:
    // nothing is new, so the frozen floor stays (the length rule alone would
    // have thrown 6 chars of real content away).
    assert!(!nf::serve_live(&frozen, &live, false));
    // A completed hydration that really SWAPPED a field does win: the new value
    // is present and the old one is gone.
    let swapped = format!("{}\nPrice 39.00 in stock.", long_boiler());
    assert!(nf::serve_live(&frozen, &swapped, false));
    let ev = nf::text_evidence(&frozen, &swapped, false);
    assert!(ev.novel_words >= 1 && ev.lost_words >= 1, "{ev:?}");
}

#[test]
fn wka117_p01_identical_and_growing_texts_are_unchanged() {
    assert!(nf::serve_live(STALE, STALE, false));
    assert!(nf::serve_live(STALE, &format!("{STALE} plus more"), false));
    // Empty frozen text: nothing to protect.
    assert!(nf::serve_live("", FRESH, false));
    assert!(!nf::serve_live("", "", false));
}

// ---------------------------------------------------------------------------
// P0-2 — unresolved placeholder / required marker escalation
// ---------------------------------------------------------------------------

fn signals(text: &str, html: &str, scripts: usize) -> nf::Tier0Signals {
    nf::Tier0Signals {
        text_len: text.chars().count(),
        html_len: html.len(),
        nodes: 10,
        elements: 10,
        links: 0,
        script_count: scripts,
        payload_hint: false,
        title_len: 4,
    }
}

#[test]
fn wka117_p02_placeholder_slot_escalates_instead_of_skipping() {
    // 19.4 k boilerplate + an unresolved "Loading" slot + the script that can
    // fill it: sufficient by size, NOT sufficient as a product.
    let text = format!("{}{}{}", long_boiler(), "\n", "Loading");
    let sig = signals(&text, &format!("<html><body>{text}</body></html>"), 1);
    let v = nf::tier0_gate_with_unresolved(&sig, &text, 0, None, true);
    assert_eq!(v, nf::GateVerdict::UnresolvedPlaceholder);
    assert!(!v.sufficient(), "an unresolved slot must never skip");
    assert_eq!(v.reason(), "unresolved:placeholder");
    // The sweep's stale shape (54 chars, "waiting for") is a placeholder line.
    let stale_text = format!("{}\n{}", long_boiler(), STALE);
    let sig2 = signals(&stale_text, "<html><body>x</body></html>", 1);
    assert_eq!(
        nf::tier0_gate_with_unresolved(&sig2, &stale_text, 0, None, true),
        nf::GateVerdict::UnresolvedPlaceholder
    );
}

#[test]
fn wka117_p02_long_static_control_stays_on_the_fast_path() {
    let text = format!("{}\nStatic listing, price 41.00, final.", long_boiler());
    let sig = signals(&text, &format!("<html><body>{text}</body></html>"), 0);
    let v = nf::tier0_gate_with_unresolved(&sig, &text, 0, None, true);
    assert_eq!(v, nf::GateVerdict::Sufficient);
    assert!(v.sufficient());
    // A placeholder with NO script cannot be resolved by running JS, so it
    // stays a skip (a static page that literally says "Loading" is not ours).
    let text2 = format!("{}\nLoading", long_boiler());
    let sig2 = signals(&text2, "<html><body>x</body></html>", 0);
    assert_eq!(
        nf::tier0_gate_with_unresolved(&sig2, &text2, 0, None, true),
        nf::GateVerdict::Sufficient
    );
    // The switch off restores the size-only gate exactly.
    assert_eq!(
        nf::tier0_gate_with_unresolved(&sig2, &text2, 0, None, false),
        nf::GateVerdict::Sufficient
    );
}

#[test]
fn wka117_p02_required_marker_and_selector_escalate() {
    let text = format!("{}\nArticle body without the needle.", long_boiler());
    let sig = signals(&text, "<html><body>x</body></html>", 1);
    assert_eq!(
        nf::tier0_gate_with_unresolved(&sig, &text, 0, Some("FRESHITEM"), true),
        nf::GateVerdict::UnresolvedMarker
    );
    // Present marker ⇒ no downgrade.
    assert_eq!(
        nf::tier0_gate_with_unresolved(&sig, &text, 0, Some("Article body"), true),
        nf::GateVerdict::Sufficient
    );
    assert_eq!(
        nf::GateVerdict::UnresolvedSelector.reason(),
        "unresolved:selector"
    );
}

#[test]
fn wka117_p02_placeholder_lines_are_narrow() {
    assert_eq!(nf::placeholder_line("Loading"), Some("loading"));
    assert_eq!(nf::placeholder_line("  loading…  "), Some("loading"));
    assert_eq!(nf::placeholder_line(STALE), Some("waiting for"));
    // Word boundaries: a longer word that merely contains the phrase is not a
    // pending field, and neither is a full sentence/paragraph line.
    assert_eq!(nf::placeholder_line("Unloading the truck"), None);
    assert_eq!(nf::placeholder_line("Please wait for the results table"), Some("please wait"));
    assert_eq!(nf::placeholder_line(&BOILER.repeat(2)), None);
    assert_eq!(
        nf::placeholder_line(
            "Loading the truck takes about twenty minutes every single morning, honestly."
        ),
        None
    );
}

// ---------------------------------------------------------------------------
// P0-3 — the post-ready window's shape gate
// ---------------------------------------------------------------------------

#[test]
fn wka117_p03_settle_window_only_for_placeholder_or_empty_documents() {
    // A shell waiting for its data pays the window.
    assert!(nf::wants_ready_settle("Loading", 8));
    assert!(nf::wants_ready_settle(STALE, 8));
    assert!(nf::wants_ready_settle("", 8));
    assert!(nf::wants_ready_settle("  \n\t ", 8));
    // A page that already shows its final text pays nothing — including the
    // sweep's immediate-replacement page (16 chars of fresh text).
    assert!(!nf::wants_ready_settle(FRESH, 8));
    assert!(!nf::wants_ready_settle(&long_boiler(), 8));
    // Knobs: the budget can be switched off entirely, and the "empty" ceiling
    // is configurable.
    let saved = std::env::var_os(nf::READY_SETTLE_MS_ENV);
    std::env::set_var(nf::READY_SETTLE_MS_ENV, "0");
    assert_eq!(nf::ready_settle_ms(), 0);
    match saved {
        Some(v) => std::env::set_var(nf::READY_SETTLE_MS_ENV, v),
        None => std::env::remove_var(nf::READY_SETTLE_MS_ENV),
    }
    assert_eq!(nf::ready_settle_ms(), nf::DEFAULT_READY_SETTLE_MS);
    assert_eq!(
        nf::ready_settle_thin_chars(),
        nf::DEFAULT_READY_SETTLE_THIN_CHARS
    );
}

// ---------------------------------------------------------------------------
// P0-8 — visibility plan rebuilt on a current snapshot
// ---------------------------------------------------------------------------

#[test]
fn wka117_p08_visibility_plan_is_rebuilt_on_the_current_snapshot() {
    // The sweep's short fixture: a head stylesheet hides `p.nav`.
    let html = "<html><head><style>.nav{display:none}</style></head><body>\
                <p id=\"intro\">Intro paragraph, long enough to matter.</p>\
                <p class=\"nav\">HIDDENITEM</p></body></html>";
    let mut doc = dom::parse_html(html);
    let cache = nf::VisSheetCache {
        base_url: "http://127.0.0.1/".to_string(),
        inline_count: 1,
        screen_links: 0,
        external: Vec::new(),
        applied: true,
    };
    let opts = dom::NativeExtractOptions::default();
    let before = dom::extract_document_compact(&doc, &opts).unwrap();
    assert!(
        before.text.contains("HIDDENITEM"),
        "control: the pristine arena leaks it: {:?}",
        before.text
    );
    let applied = nf::vis_reapply(&mut doc, "http://127.0.0.1/", &cache)
        .expect("the cached sheet set must rebuild");
    assert!(applied.applied);
    let filtered = dom::extract_document_compact(&doc, &opts).unwrap();
    assert!(
        !filtered.text.contains("HIDDENITEM"),
        "the plan must prune class-hidden text: {:?}",
        filtered.text
    );
    assert!(filtered.text.contains("Intro paragraph"));
    applied.restore(&mut doc);
    // Byte-exact restore: the arena is pristine again.
    let after = dom::extract_document_compact(&doc, &opts).unwrap();
    assert_eq!(after.text, before.text);

    // A dynamically REVEALED element: page JS set an inline `display`, which
    // beats the author rule, so the rebuilt plan must keep it visible.
    let html2 = "<html><head><style>.nav{display:none}</style></head><body>\
                 <p id=\"intro\">Intro paragraph, long enough to matter.</p>\
                 <p class=\"nav\" style=\"display:block\">REVEALEDITEM</p></body></html>";
    let mut doc2 = dom::parse_html(html2);
    let applied2 = nf::vis_reapply(&mut doc2, "http://127.0.0.1/", &cache).unwrap();
    let revealed = dom::extract_document_compact(&doc2, &opts).unwrap();
    applied2.restore(&mut doc2);
    assert!(
        revealed.text.contains("REVEALEDITEM"),
        "an inline display must win over the author rule: {:?}",
        revealed.text
    );

    // The inline `display:none` control needs no plan at all (dom's own reader).
    let html3 = "<html><body><p style=\"display:none\">HIDDENITEM-inline</p>\
                 <p>Visible body text.</p></body></html>";
    let doc3 = dom::parse_html(html3);
    let inline = dom::extract_document_compact(&doc3, &opts).unwrap();
    assert!(!inline.text.contains("HIDDENITEM-inline"));
    assert!(inline.text.contains("Visible body text"));
}

#[test]
fn wka117_p08_stale_sheet_set_is_refused() {
    let html = "<html><head><style>.nav{display:none}</style></head><body>\
                <p class=\"nav\">HIDDENITEM</p></body></html>";
    let doc = dom::parse_html(html);
    // A stylesheet structure that no longer matches the cache (a script added a
    // `<link>`, or the inline count changed) must rebuild NOTHING — an
    // incomplete cascade is the measured mdn/nextjs precision failure.
    let cache = nf::VisSheetCache {
        base_url: "http://127.0.0.1/".to_string(),
        inline_count: 2,
        screen_links: 0,
        external: Vec::new(),
        applied: true,
    };
    assert!(nf::vis_rebuild_sheets(&doc, "http://127.0.0.1/", &cache).is_none());
    let mut doc_mut = doc;
    assert!(nf::vis_reapply(&mut doc_mut, "http://127.0.0.1/", &cache).is_none());
    // A cache that never applied is inert.
    let inert = nf::VisSheetCache::default();
    assert!(!inert.is_usable());
    assert!(nf::vis_rebuild_sheets(&doc_mut, "http://127.0.0.1/", &inert).is_none());
}

#[test]
fn wka117_text_first_stats_publish_the_deadline_flag() {
    // P0-1's `partial_hydration` input reaches the record the extract lane
    // reads, so the statistic is part of the contract.
    let sig = signals("hello", "<html></html>", 1);
    let st = nf::TextFirstStats::from_signals("http://x/", &sig, nf::GateVerdict::Sufficient);
    let j = st.to_json();
    assert_eq!(j["nav_deadline_hit"], json!(false));
    assert_eq!(j["skipped"], json!(false));
}
