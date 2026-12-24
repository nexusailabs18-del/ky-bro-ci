//! KYVELIX-WKA20 — the canvas PNG encoder (`canvas.toDataURL()`).
//!
//! Chrome 131's `toDataURL('image/png')` byte length is a function of the
//! canvas CONTENT (240×60: 634 blank / 642 white / 646 solid / 738 four
//! quadrants / 4,010 text / 64,646 `putImageData` noise). The engine used to
//! emit stored (uncompressed) deflate blocks from cdp's registry encoder, so
//! every one of those answered exactly 76,994 base64 chars — one
//! `toDataURL().length` measurement away from "this is not a browser".
//!
//! The fix lives in `crates/fp`: §6d of the prelude now owns the single real
//! encoder (adaptive None/Sub/Up/Average/Paeth row filters + fixed-Huffman
//! deflate with greedy LZ77 matches + zlib 0x78 0x9C + Adler-32 + real
//! IHDR/IDAT/IEND), and the 7b fallback, the 7c behaviour patch and cdp's
//! call-time registry seam (`__kyInt.__kyC2Png` / `__kyC2PngB64`, which
//! `HTMLCanvasElement.toDataURL`/`toBlob` and `OffscreenCanvas.convertToBlob`
//! read) all route through it.
//!
//! These tests are the ship gate for that claim:
//!   * static: one shared encoder, wired to the registry, no stored-block
//!     encoder anywhere in the prelude;
//!   * `probe-engine` (CI runs `-p fp --features probe-engine,backend-jsc`):
//!     the prelude's encoder is executed in a real engine over five synthetic
//!     canvases, every emitted PNG is decoded back with an in-test
//!     fixed-Huffman inflater + the five unfilters, and the pixels must match
//!     the input byte for byte.

use fp::persona::{Persona, PersonaProfile};
use fp::prelude::fingerprint_prelude;

const PROBE_JS: &str = include_str!("assets/wka20_png_probe.js");

/// Chrome for Testing 131.0.6778.204, same page / same calls as the probe
/// (240×60, `toDataURL('image/png')` total URL length).
const CHROME_BLANK: f64 = 634.0;
const CHROME_WHITE: f64 = 642.0;
const CHROME_SOLID: f64 = 646.0;
const CHROME_QUAD: f64 = 738.0;

fn prelude() -> String {
    fingerprint_prelude(&Persona::from_profile(PersonaProfile::Chrome131Win11, 0x1A20_0020))
}

#[test]
fn wka20_single_shared_png_encoder_in_prelude() {
    let p = prelude();
    // Exactly one deflate implementation, and it is the moved/hoisted one.
    assert_eq!(p.matches("function __kyDeflate(raw) {").count(), 1, "one deflate");
    // Real zlib header (level-6 FLEVEL like Chrome's zlib) + Adler-32.
    assert!(p.contains("z[0] = 0x78; z[1] = 0x9C;"), "zlib header");
    // Adaptive filtering: all five PNG filters are scored, with the flat-row
    // early-out that keeps a blank readback at one scan per row.
    assert!(p.contains("function __kyPngEncode(rgba, w, h) {"), "encoder");
    assert!(p.contains("bestCost === 0) break;"), "flat-row early-out");
    assert!(p.contains("(pa <= pb && pa <= pc) ? l : (pb <= pc ? u : ul)"), "paeth");
    // Real chunk layout.
    assert!(p.contains("__kyPngChunk('IHDR', ihdr)"), "IHDR");
    assert!(p.contains("__kyPngChunk('IDAT', z)"), "IDAT");
    assert!(p.contains("__kyPngChunk('IEND', new Uint8Array(0))"), "IEND");
    // Both software-canvas lanes delegate to the one encoder.
    assert_eq!(
        p.matches("__kyPng = (rgba, w, h) => __kyPngEncode(rgba, w, h);").count(),
        2,
        "7b + 7c delegate"
    );
    // The old stored-block encoder is gone from BOTH lanes.
    assert!(!p.contains("blk[0] = (off + n >= raw.length) ? 1 : 0;"), "stored blocks gone");
}

#[test]
fn wka20_registry_seam_installs_the_real_encoder() {
    let p = prelude();
    assert!(p.contains("function __kyInstallPngEncoder() {"), "installer");
    assert!(p.contains("__kyInt.__kyC2Png = __kyPngEncode;"), "raw-bytes seam");
    assert!(p.contains("__kyInt.__kyC2PngB64 = __kyPngBytesB64;"), "data-url seam");
    // The emitted prelude is compacted (`compact_prelude` strips leading
    // indentation and full-line comments), so the call site is unindented.
    assert!(p.contains("\n__kyInstallPngEncoder();"), "installed at world setup");
    // It must run unconditionally (cdp reads the registry at CALL time and the
    // W109A repair only restores prototype methods, so a lazy install would
    // miss the live lane entirely).
    let at = p.find("__kyInstallPngEncoder();\n").expect("call site");
    assert!(at > p.find("function __kyPngEncode").unwrap(), "call after definition");
}

#[cfg(feature = "probe-engine")]
mod engine_probe {
    use super::*;
    use jsrt::engine::JsContextHandle;

    fn run_in(ctx: &mut dyn JsContextHandle, engine: &'static str) -> Vec<serde_json::Value> {
        let prelude = prelude();
        ctx.eval_and_run_jobs(&prelude, "fp-prelude.js")
            .unwrap_or_else(|e| panic!("{engine}: prelude eval: {e}"));
        let raw = ctx
            .eval_and_run_jobs(PROBE_JS, "wka20_png_probe.js")
            .unwrap_or_else(|e| panic!("{engine}: probe: {e}"))
            .to_json()
            .as_str()
            .unwrap_or_default()
            .to_string();
        serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("{engine}: probe json: {e}: {raw}"))
    }

    fn check(engine: &'static str, rows: &[serde_json::Value]) {
        let get = |name: &str| -> &serde_json::Value {
            rows.iter()
                .find(|r| r.get("name").and_then(|v| v.as_str()) == Some(name))
                .unwrap_or_else(|| panic!("{engine}: missing case {name}"))
        };
        for r in rows {
            let name = r.get("name").and_then(|v| v.as_str()).unwrap_or("?");
            assert_eq!(r.get("signature").and_then(|v| v.as_bool()), Some(true), "{engine}/{name}: PNG signature");
            assert_eq!(
                r.get("chunkTypes").and_then(|v| v.as_str()),
                Some("IHDR,IDAT,IEND"),
                "{engine}/{name}: chunk layout"
            );
            assert_eq!(
                r.get("ihdr").and_then(|v| v.as_array()).map(|a| a.iter().map(|x| x.as_i64().unwrap_or(-1)).collect::<Vec<_>>()),
                Some(vec![240, 60, 8, 6]),
                "{engine}/{name}: IHDR 240x60 8-bit RGBA"
            );
            assert_eq!(r.get("adlerOk").and_then(|v| v.as_bool()), Some(true), "{engine}/{name}: Adler-32");
            assert_eq!(r.get("inflateErr").and_then(|v| v.as_str()), None, "{engine}/{name}: inflate");
            assert_eq!(
                r.get("pixelsEqual").and_then(|v| v.as_bool()),
                Some(true),
                "{engine}/{name}: decoded pixels must equal the canvas"
            );
            assert_eq!(
                r.get("checkedBytes").and_then(|v| v.as_i64()),
                Some(240 * 60 * 4),
                "{engine}/{name}: whole bitmap compared"
            );
            assert_eq!(r.get("deterministic").and_then(|v| v.as_bool()), Some(true), "{engine}/{name}: determinism");
            // The W757A/W770A constant is dead.
            assert_ne!(r.get("urlLen").and_then(|v| v.as_i64()), Some(76_994), "{engine}/{name}: old constant");
        }
        let len = |name: &str| get(name).get("urlLen").and_then(|v| v.as_f64()).unwrap_or(-1.0);
        // Content-dependent length, within ~1.5x of Chrome 131 for the four
        // flat/simple cases the rasterizers agree on.
        for (name, chrome) in [
            ("blank", CHROME_BLANK),
            ("fillWhite", CHROME_WHITE),
            ("fillSolid", CHROME_SOLID),
            ("fillQuad", CHROME_QUAD),
        ] {
            let got = len(name);
            assert!(
                got >= chrome * 0.5 && got <= chrome * 1.5,
                "{engine}/{name}: toDataURL length {got} vs Chrome {chrome} (ratio {:.2})",
                got / chrome
            );
        }
        assert!(len("blank") < len("text"), "{engine}: text must cost more than blank");
        assert!(len("fillQuad") > len("fillSolid"), "{engine}: more colours, more bytes");
    }

    #[test]
    fn wka20_encoder_round_trips_in_quickjs() {
        use jsrt::backends::quickjs::QuickJsEngine;
        use jsrt::engine::{JsEngine, RuntimeOptions};
        let mut ctx = QuickJsEngine
            .new_runtime(RuntimeOptions::default())
            .expect("quickjs runtime")
            .new_context()
            .expect("quickjs context");
        let rows = run_in(&mut *ctx, "quickjs");
        assert_eq!(rows.len(), 5, "five cases");
        check("quickjs", &rows);
    }

    #[cfg(feature = "backend-jsc")]
    #[test]
    fn wka20_encoder_round_trips_in_jsc() {
        use jsrt::backends::jsc::{JscEngine, JscRuntime};
        let _engine = JscEngine::new().expect("jsc engine");
        let mut ctx = JscRuntime::new().new_context_concrete().expect("jsc context");
        let rows = run_in(&mut ctx, "jsc");
        assert_eq!(rows.len(), 5, "five cases");
        check("jsc", &rows);
    }
}
