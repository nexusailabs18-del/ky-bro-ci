//! KYVELIX-W385A — lazy encoding/IDNA/entity tables + compatibility-tail trim.
//!
//! W377A's profile of the dom prelude (`crates/cdp/src/prelude.js`) found two
//! independent costs:
//!
//! * the WHATWG encoding / UTS-46 / named-character-reference tables are
//!   **545,510 B = 28 % of the serialized blob** but only ~0.5 ms of world
//!   execution — they inflate `JS_ReadObject` and every world's string heap;
//! * `__kyStubGlobals` + `__kyEnumPass` are **~29 ms of the 86 ms execute**
//!   because they create 617 classes and re-enumerate every global twice.
//!
//! This module rewrites the *source* before the QuickJS compile pass. The
//! rewrite is behaviour-neutral and fail-closed:
//!
//! 1. **Lazy table chunk.** Eight declarations
//!    (`__kyEncSingle`, `__kyEncDouble`, the five `__kyIdna*Str` tables,
//!    `NAMED_ENTITIES`) are lifted out of the main script verbatim into a
//!    self-contained chunk that publishes them on the internal registry
//!    (`globalThis[Symbol.for('kyvelix.internal')].__kyLazyTables`). Their
//!    few readers call a small top-level `__kyLazyTables()` helper, which
//!    invokes the `__kyvelix_load_lazy_tables` host fn on first use. jsrt
//!    registers that host fn at install time and compiles/installs the chunk
//!    through the process-wide bytecode cache — so a world that never parses
//!    HTML named entities / legacy URL encodings never compiles it.
//! 2. **Compatibility-tail trim.** `__kyEnumPass`'s two global enumerations
//!    become one (with a candidate list for the class-mask pass), and
//!    `__kyStubGlobals`' 617 `class … extends …` stubs become ordinary
//!    constructors with the same prototype chain/descriptors (class creation
//!    dominates that pass in QuickJS).
//!
//! Any shape mismatch (a marker missing, a declaration that no longer ends in
//! a plain expression, a usage site that moved) makes [`split`] return
//! `None`, and the caller compiles the untouched source. `PreludeKey` includes
//! the rewrite version/flags, so a blob produced with a different rewrite can
//! never be served from the memory or disk cache.

use std::sync::OnceLock;

/// Host function the transformed prelude calls once, on the first access to
/// any lifted table. Registered by [`crate::snapshot`] at install time.
pub const LAZY_TABLE_HOST: &str = "__kyvelix_load_lazy_tables";

const TABLE_NAMES: [&str; 8] = [
    "__kyEncSingle",
    "__kyEncDouble",
    "__kyIdnaMapStr",
    "__kyIdnaBidiStr",
    "__kyIdnaMarkStr",
    "__kyIdnaViramaStr",
    "__kyIdnaJoinStr",
    "NAMED_ENTITIES",
];

/// Which rewrites are enabled (part of the cache identity).
///
/// `KYVELIX_PRELUDE_LAZY_TABLES=0` keeps the tables in the main blob;
/// `KYVELIX_PRELUDE_TRIM_COMPAT=0` keeps the original compatibility tail.
/// Both are A/B switches and default on.
pub fn split_flags() -> u8 {
    static FLAGS: OnceLock<u8> = OnceLock::new();
    *FLAGS.get_or_init(|| {
        let tables = env_enabled("KYVELIX_PRELUDE_LAZY_TABLES");
        let compat = env_enabled("KYVELIX_PRELUDE_TRIM_COMPAT");
        let enum_pass = compat && env_enabled("KYVELIX_PRELUDE_TRIM_ENUM");
        let stubs = compat && env_enabled("KYVELIX_PRELUDE_TRIM_STUBS");
        (tables as u8) | ((enum_pass as u8) << 1) | ((stubs as u8) << 2)
    })
}

fn env_enabled(name: &str) -> bool {
    match std::env::var_os(name) {
        None => true,
        Some(value) => !matches!(value.to_string_lossy().as_ref(), "0" | "" | "false" | "off" | "no"),
    }
}

/// KYVELIX-W412A: extraction-mode fp-prelude trim.
///
/// QuickJS world init after W385A/W392A was dominated by the fp prelude's
/// full built-in surface fixup (`__kyShapeFixSurface`, 70-165 ms), forced
/// three ways:
///
/// 1. The dom prelude installs `navigator.sendBeacon` as a non-configurable
///    data property so fp's `return true` stub cannot replace it. In fp's
///    `__kyLazyProp`, a failed `defineProp` called `__kyEnsure(unit,
///    installer)` — forcing the whole navigator subsystem AND the surface
///    scan (~130-160 ms) during every world's fp install. An eager
///    installer cannot replace a non-configurable property either; keep the
///    property intact and the rest lazy.
/// 2. `__kyAfterInstall(targets, allowWrap)` always ran
///    `__kyEnsure('surface', __kyShapeFixSurface)`, so the first lazy
///    subsystem touch during document commit (navigator.languages,
///    performance.now) forced the full scan AFTER the DOM existed —
///    ~165-380 ms, worse than the eager 70-75 ms.
/// 3. `Function.prototype.toString`'s shim also forced the full scan on its
///    first call (engine lifecycle code calls it during DCL on scriptless
///    pages too).
///
/// KYVELIX-W420A: extraction mode keeps the lazy-install win but must not
/// change anything a JS probe can observe. Trigger 1 stays removed (no eager
/// navigator/scan at world init). Triggers 2 and 3 no longer force the
/// unbounded full walk; instead [`insert_fp_shape_fix_lite`] extracts the fp
/// prelude's own shape helpers + W396A incremental walker into a standalone
/// `__kyShapeFixLite`, and every subsystem install shapes exactly its own
/// roots. toString no longer needs the full scan because each lazily
/// materialized surface is already shaped/registered when it installs. This
/// is byte-identical to full_compat for the W396A identity probe (150+
/// props/descriptors/toString/shape checks) and the W413A scrape probe on
/// QuickJS and JSC.
///
/// Non-extraction builds compile the fp prelude byte-identically to before
/// (full fingerprint parity). The trim can be forced/disabled with
/// `KYVELIX_PRELUDE_TRIM_FP_LAZY=1|0` (default: on iff extraction mode).
///
/// Fail-closed: all exact one-time blocks plus the shape-fix anchors must be
/// present once; a drifted source is compiled unchanged. Not part of
/// `split_flags` (the W392A dom artifact's flag byte must stay 0x7); the
/// rewrite is included in `PreludeKey` via `fp_lazy_trim_flag` and the V3
/// cache-key version.
const FP_LAZY_PROP_FAIL_OLD: &str = "        if (!defineProp(obj, name, { get: getter, configurable: true, enumerable: en })) {\n            __kyEnsure(unit, installer);\n            return false;\n        }";
const FP_LAZY_PROP_FAIL_NEW: &str = "        if (!defineProp(obj, name, { get: getter, configurable: true, enumerable: en })) {\n            // KYVELIX-W412A (extraction): non-configurable host property — leave\n            // it intact; eager install cannot replace it and only forces the\n            // full built-in surface fixup.\n            return false;\n        }";
const FP_AFTER_INSTALL_OLD: &str = "    function __kyAfterInstall(targets, allowWrap) {\n        const wasDone = __kyIsDone('surface');\n        __kyEnsure('surface', __kyShapeFixSurface);\n        if (wasDone && __kyInt.__kyShapeFix) {\n            try { __kyInt.__kyShapeFix(targets, allowWrap === true); } catch (_) {}\n        }\n    }";
const FP_AFTER_INSTALL_NEW: &str = "    function __kyAfterInstall(targets, allowWrap) {\n        const wasDone = __kyIsDone('surface');\n        // KYVELIX-W420A (extraction): never force the full built-in surface\n        // scan (unbounded over the whole DOM surface). Shape only the\n        // subsystem roots that just installed, through the standalone\n        // incremental pass, so toString/shape/descriptor identity matches\n        // full_compat for every lazily materialized surface.\n        if (wasDone) {\n            if (__kyInt.__kyShapeFix) {\n                try { __kyInt.__kyShapeFix(targets, allowWrap === true); } catch (_) {}\n            }\n        } else {\n            try { __kyShapeFixLite(targets, allowWrap === true); } catch (_) {}\n        }\n    }";
const FP_TOSTRING_SURFACE_OLD: &str = "            __kyEnsure('surface', __kyShapeFixSurface);\n";
const FP_TOSTRING_SURFACE_NEW: &str = "            // KYVELIX-W420A (extraction): no full built-in surface scan.\n            // Every lazily installed subsystem is shape-fixed/registered by\n            // __kyShapeFixLite when it installs, so toString sees the same\n            // native names and shapes as full_compat.\n";

/// Whether the W412A extraction fp trim is active.
///
/// Explicit `KYVELIX_PRELUDE_TRIM_FP_LAZY=1|0` forces it on/off; unset means
/// "on iff KYVELIX_EXTRACTION_MODE is truthy". Cached once per process and
/// folded into `PreludeKey`, so extraction and normal caches never collide.
pub fn fp_lazy_trim_flag() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("KYVELIX_PRELUDE_TRIM_FP_LAZY") {
        Some(v) => {
            let s = v.to_string_lossy();
            matches!(s.as_ref(), "1" | "true" | "on" | "yes") as u8
        }
        None => crate::selector::extraction_mode_enabled() as u8,
    })
}

/// Pure rewrite used by `split_inner` (and unit tests). `None` = leave source
/// unchanged (fail closed on any shape drift).
fn trim_fp_extraction(src: &str) -> Option<String> {
    if src.matches(FP_LAZY_PROP_FAIL_OLD).count() != 1
        || src.matches(FP_AFTER_INSTALL_OLD).count() != 1
        || src.matches(FP_TOSTRING_SURFACE_OLD).count() != 1
    {
        return None;
    }
    let out = insert_fp_shape_fix_lite(src)?;
    if out.matches(FP_LAZY_PROP_FAIL_OLD).count() != 1
        || out.matches(FP_AFTER_INSTALL_OLD).count() != 1
        || out.matches(FP_TOSTRING_SURFACE_OLD).count() != 1
    {
        return None;
    }
    let out = out.replacen(FP_LAZY_PROP_FAIL_OLD, FP_LAZY_PROP_FAIL_NEW, 1);
    let out = out.replacen(FP_AFTER_INSTALL_OLD, FP_AFTER_INSTALL_NEW, 1);
    Some(out.replacen(FP_TOSTRING_SURFACE_OLD, FP_TOSTRING_SURFACE_NEW, 1))
}

const FP_SHAPE_SURFACE_HEAD: &str = "    function __kyShapeFixSurface() {\n";
const FP_SHAPE_SCAN_ANCHOR: &str = "        const seen = new Set();";
const FP_SHAPE_INCREMENTAL_ANCHOR: &str =
    "        __kyInt.__kyShapeFix = function(roots, allowWrapDefault) {";
const FP_SHAPE_INCREMENTAL_CLOSE: &str = "\n        };";

/// KYVELIX-W420A: build a standalone `__kyShapeFixLite` from the fp
/// prelude's own shape-fixup helpers (same wrapping/registration/naming as
/// the full pass) and its W396A incremental walker, so extraction mode can
/// shape each lazily installed subsystem without running the unbounded full
/// global scan. Fail closed (None) if the fp source shape drifted.
fn insert_fp_shape_fix_lite(src: &str) -> Option<String> {
    let head_at = src.find(FP_SHAPE_SURFACE_HEAD)?;
    let helpers_start = head_at + FP_SHAPE_SURFACE_HEAD.len();
    let scan_at = src[helpers_start..].find(FP_SHAPE_SCAN_ANCHOR)? + helpers_start;
    let helpers = &src[helpers_start..scan_at];
    if !helpers.contains("function __kyFixMember(") || !helpers.contains("function __kyRegister(") {
        return None;
    }
    let inc_at = src[scan_at..].find(FP_SHAPE_INCREMENTAL_ANCHOR)? + scan_at;
    let close_rel = src[inc_at..].find(FP_SHAPE_INCREMENTAL_CLOSE)?;
    let inc_end = inc_at + close_rel + FP_SHAPE_INCREMENTAL_CLOSE.len();
    let inc = &src[inc_at..inc_end];
    if !inc.contains("__kyInt.__kyShapeFix = function") || !inc.contains("function walk(") {
        return None;
    }
    let mut lite = String::with_capacity(helpers.len() + inc.len() + 320);
    lite.push_str("    // KYVELIX-W420A: standalone incremental surface fixup (no full scan).\n");
    lite.push_str("    function __kyShapeFixLite(targets, allowWrap) {\n");
    lite.push_str(helpers);
    lite.push_str(inc);
    lite.push_str("\n        const __roots = Array.isArray(targets) ? targets : [targets];\n");
    lite.push_str("        __kyInt.__kyShapeFix(__roots, allowWrap === true);\n");
    lite.push_str("    }\n\n");
    let mut out = String::with_capacity(src.len() + lite.len());
    out.push_str(&src[..head_at]);
    out.push_str(&lite);
    out.push_str(&src[head_at..]);
    Some(out)
}

fn trim_fp_lazy_prop(src: &str) -> Option<String> {
    if fp_lazy_trim_flag() == 0 {
        return None;
    }
    trim_fp_extraction(src)
}

/// KYVELIX-W432A: fp-prelude lazy-property failure branch, applied in EVERY
/// mode (full_compat and extraction) on every engine.
///
/// `__kyLazyProp` used to call `__kyEnsure(unit, installer)` when its
/// `defineProp` failed on a non-configurable host property (the dom prelude
/// installs `navigator.sendBeacon` non-configurably). The dom navigator
/// prepare loop registers lazy getters for the keys BEFORE `sendBeacon`
/// (`userAgent` .. `javaEnabled`), so the eager installer ran with the unit
/// still `running`, installed the remaining navigator data properties
/// (`vibrate`, `connection`, `pdfViewerEnabled`), and returned; the loop then
/// re-wrapped those already-installed data properties with lazy getters whose
/// unit was already `done`. Every subsequent read (`navigator.pdfViewerEnabled`
/// / `.vibrate` / `.connection` — standard bot probes) then threw
/// `TypeError: fingerprint prelude: lazy install did not resolve <name>`.
///
/// Extraction mode already dropped the eager ensure (W412A); this applies the
/// same one-block replacement to full_compat too (an eager installer cannot
/// replace a non-configurable property either — the branch was pure loss).
/// Fail-closed: only the exact anchor is rewritten, once; any other source
/// (the 4 MB dom prelude, arbitrary scripts) is returned as `None` untouched.
pub fn fix_fp_lazy_prop_source(src: &str) -> Option<String> {
    // The fp prelude is ~200 KB; the dom prelude (~4 MB) has no `__kyLazyProp`.
    // The length gate keeps the scan off the dom prelude's hot compile path.
    if src.len() > 2_000_000 {
        return None;
    }
    if src.matches(FP_LAZY_PROP_FAIL_OLD).count() != 1 {
        return None;
    }
    Some(src.replacen(FP_LAZY_PROP_FAIL_OLD, FP_LAZY_PROP_FAIL_NEW, 1))
}

/// KYVELIX-W634A: env gate for [`compat_trim`]
/// (`KYVELIX_JSC_TRIM_COMPAT=0` rolls the JSC prelude back to the untrimmed
/// source — byte-identical to every build before this wave).
#[allow(dead_code)]
pub fn compat_trim_enabled() -> bool {
    env_enabled("KYVELIX_JSC_TRIM_COMPAT")
}

/// KYVELIX-W634A: the **self-contained** compatibility-tail trim.
///
/// This is the same rewrite [`split_with_strip`] applies to the QuickJS dom
/// prelude (`__kyEnumPass`'s duplicate global enumeration + `__kyStubGlobals`'
/// redundant `prototype.constructor` redefinition), with the **table lift
/// disabled**: the returned source is one standalone script with the
/// encoding/IDNA/entity tables still inline, so a backend that has no
/// lazy-table host fn (JSC has no bytecode serializer and never installs
/// `__kyvelix_load_lazy_tables`) can compile and evaluate it unchanged.
///
/// Why this exists: the QuickJS path has run the trimmed prelude since
/// W385A/W392A, but `JscEngine::compile_prelude` compiled the raw 4.18 MB
/// source, so every JSC world — and every `<iframe>` realm — paid the
/// untrimmed compatibility tail (two full `globalThis` enumerations and 617
/// stub redefinitions). The rewrite is behaviour-neutral by construction and
/// fail-closed: any missing anchor returns `None` and the caller compiles the
/// source untouched.
///
/// `strip_source = false` on purpose: JSC keeps function source text visible
/// (`Function.prototype.toString`), so the class-mask **candidate** pass must
/// run; the strip variant of the rewrite (which deletes it) is QuickJS-only.
#[allow(dead_code)]
pub fn compat_trim(source: &str) -> Option<String> {
    if !compat_trim_enabled() {
        return None;
    }
    let flags = split_flags();
    let enum_enabled = flags & 2 != 0;
    let stubs_enabled = flags & 4 != 0;
    if !enum_enabled && !stubs_enabled {
        return None;
    }
    let mut out = source.to_string();
    if !trim_compat_tail(&mut out, enum_enabled, stubs_enabled, false) {
        return None;
    }
    Some(out)
}

/// The result of rewriting one prelude source.
#[derive(Debug)]
#[allow(dead_code)]
pub struct SplitPrelude {
    /// Main script compiled into the per-world blob.
    pub source: String,
    /// Table chunk source (`""` when the tables were not lifted).
    pub lazy_tables: String,
    /// Lifted table source bytes (diagnostics).
    pub table_bytes: usize,
    /// `true` when the compatibility tail was rewritten.
    pub compat_trimmed: bool,
    /// KYVELIX-W412A/W420A: `true` when the extraction fp trim (lazy-prop
    /// failure + standalone incremental shape fixup) was applied (fp prelude
    /// only; false for the dom prelude).
    pub fp_lazy_trimmed: bool,
}

/// Rewrite `source`. `None` means "compile the source unchanged".
#[allow(dead_code)]
pub fn split(source: &str) -> Option<SplitPrelude> {
    split_with_strip(source, false)
}

/// [`split`] with the caller's source-strip state: when the compiled blob
/// strips function source text (`JS_WRITE_OBJ_STRIP_SOURCE`), every prelude
/// function reports `[native code]` through `Function.prototype.toString`, so
/// `__kyEnumPass`'s class-source masking pass is a pure no-op and is dropped
/// from the source entirely.
pub fn split_with_strip(source: &str, strip_source: bool) -> Option<SplitPrelude> {
    split_inner(source, strip_source)
}

impl crate::snapshot::PreludeBytecode {
    /// KYVELIX-W392A: expose the W385A lazy-table chunk source for the
    /// checked-in split-bytecode artifact generator and drift guard.
    ///
    /// `prelude_split` is a crate-private module, so the cdp build-artifact
    /// tool cannot name [`split_with_strip`] directly; hanging the accessor
    /// off the already-public `PreludeBytecode` type keeps the splitter the
    /// single source of truth (the generator compiles this chunk with
    /// [`Self::compile`]). Runtime install paths do not call it.
    pub fn prelude_split_lazy_tables_source(source: &str) -> Option<String> {
        let split = split_with_strip(source, true)?;
        if split.lazy_tables.is_empty() {
            None
        } else {
            Some(split.lazy_tables)
        }
    }

    /// KYVELIX-W392A: the active W385A rewrite flags (`KYVELIX_PRELUDE_LAZY_
    /// TABLES` / `_TRIM_COMPAT` / `_TRIM_ENUM` / `_TRIM_STUBS`) for the
    /// split-bytecode artifact generator and its runtime compatibility gate.
    pub fn prelude_split_flags() -> u8 {
        split_flags()
    }
}

fn split_inner(source: &str, strip_source: bool) -> Option<SplitPrelude> {
    let flags = split_flags();
    if flags == 0 {
        // KYVELIX-W432A: even with every split/trim flag off, the fp-prelude
        // lazy-property failure fix still applies (it is a correctness fix,
        // not a trim). Fail-closed: untouched for any other source.
        return fix_fp_lazy_prop_source(source).map(|fixed| SplitPrelude {
            source: fixed,
            lazy_tables: String::new(),
            table_bytes: 0,
            compat_trimmed: false,
            fp_lazy_trimmed: true,
        });
    }
    // The real dom prelude carries all eight declarations. A source with only
    // some of them is not this shape; fail closed rather than half-rewrite.
    let present = TABLE_NAMES
        .iter()
        .filter(|name| source.contains(&format!("const {name} =")))
        .count();
    let tables_enabled = flags & 1 != 0;
    let enum_enabled = flags & 2 != 0;
    let stubs_enabled = flags & 4 != 0;

    let mut out = source.to_string();
    let mut lazy_tables = String::new();
    let mut table_bytes = 0usize;

    if tables_enabled && present > 0 {
        if present != TABLE_NAMES.len() {
            return None;
        }
        let mut chunk = String::with_capacity(700 * 1024);
        chunk.push_str(
            "(function () {\n\
             const __kyReg = globalThis[Symbol.for('kyvelix.internal')] || \
             (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));\n\
             __kyReg.__kyLazyTables = {\n",
        );
        let mut edits: Vec<(usize, usize, String)> = Vec::with_capacity(TABLE_NAMES.len());
        for name in TABLE_NAMES {
            let (start, end, expr) = declaration(&out, name)?;
            table_bytes += expr.len();
            chunk.push_str("  ");
            chunk.push_str(name);
            chunk.push_str(": ");
            chunk.push_str(expr.trim());
            chunk.push_str(",\n");
            edits.push((start, end, format!("let {name} = null;")));
        }
        chunk.push_str("};\n})();\n");
        for (start, end, replacement) in edits.into_iter().rev() {
            out.replace_range(start..end, &replacement);
        }
        lazy_tables = chunk;
        out = rewrite_table_readers(&out)?;
        out = insert_table_helper(&out)?;
    }

    let mut compat_trimmed = false;
    if enum_enabled || stubs_enabled {
        compat_trimmed = trim_compat_tail(&mut out, enum_enabled, stubs_enabled, strip_source);
    }

    // KYVELIX-W412A: fp prelude lazy-property failure branch (no-op on the
    // dom prelude, whose source has no `__kyLazyProp`).
    let mut fp_lazy_trimmed = false;
    if let Some(next) = trim_fp_lazy_prop(&out) {
        out = next;
        fp_lazy_trimmed = true;
    }
    // KYVELIX-W432A: full_compat (trim off) still gets the lazy-prop
    // failure-branch fix; extraction already applied it inside
    // trim_fp_extraction, so this is a no-op there (anchor gone).
    if let Some(next) = fix_fp_lazy_prop_source(&out) {
        out = next;
        fp_lazy_trimmed = true;
    }

    if lazy_tables.is_empty() && !compat_trimmed && !fp_lazy_trimmed {
        return None;
    }
    Some(SplitPrelude {
        source: out,
        lazy_tables,
        table_bytes,
        compat_trimmed,
        fp_lazy_trimmed,
    })
}

/// Locate `const NAME = EXPR;` and return `(start, end, EXPR)`.
fn declaration(src: &str, name: &str) -> Option<(usize, usize, String)> {
    let needle = format!("const {name} =");
    let start = src.find(&needle)?;
    let expr_start = start + needle.len();
    let semi = expression_end(src.as_bytes(), expr_start)?;
    // Only plain object/string literal expressions are lifted; anything else
    // (a call, a conditional, a comment-only body) would not be a table.
    let expr = src[expr_start..semi].trim();
    if expr.is_empty() || !(expr.starts_with('{') || expr.starts_with('\'')) {
        return None;
    }
    Some((start, semi + 1, expr.to_string()))
}

/// Find the `;` that ends the expression beginning at `from`, respecting
/// strings, templates, comments and bracket nesting.
fn expression_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        match c {
            b'\'' | b'"' | b'`' => {
                quote = Some(c);
                escaped = false;
            }
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => depth -= 1,
            b';' if depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Point the few table readers at the lazy registry.
fn rewrite_table_readers(src: &str) -> Option<String> {
    let mut out = src.to_string();
    let replacements = [
        (
            "const wide = Object.prototype.hasOwnProperty.call(__kyEncDouble, enc);",
            "const __kyT = __kyLazyTables();\n            const wide = Object.prototype.hasOwnProperty.call(__kyT.__kyEncDouble, enc);",
        ),
        (
            "const src = wide ? __kyEncDouble[enc] : __kyEncSingle[enc];",
            "const src = wide ? __kyT.__kyEncDouble[enc] : __kyT.__kyEncSingle[enc];",
        ),
        (
            "if (!__kyIdnaMapT) __kyIdnaMapT = __kyIdnaRanges(__kyIdnaMapStr);",
            "if (!__kyIdnaMapT) __kyIdnaMapT = __kyIdnaRanges(__kyLazyTables().__kyIdnaMapStr);",
        ),
        (
            "if (!__kyIdnaBidiT) __kyIdnaBidiT = __kyIdnaRanges(__kyIdnaBidiStr);",
            "if (!__kyIdnaBidiT) __kyIdnaBidiT = __kyIdnaRanges(__kyLazyTables().__kyIdnaBidiStr);",
        ),
        (
            "if (!__kyIdnaMarkT) __kyIdnaMarkT = __kyIdnaRanges(__kyIdnaMarkStr);",
            "if (!__kyIdnaMarkT) __kyIdnaMarkT = __kyIdnaRanges(__kyLazyTables().__kyIdnaMarkStr);",
        ),
        (
            "if (!__kyIdnaViramaT) __kyIdnaViramaT = __kyIdnaRanges(__kyIdnaViramaStr);",
            "if (!__kyIdnaViramaT) __kyIdnaViramaT = __kyIdnaRanges(__kyLazyTables().__kyIdnaViramaStr);",
        ),
        (
            "if (!__kyIdnaJoinT) __kyIdnaJoinT = __kyIdnaRanges(__kyIdnaJoinStr);",
            "if (!__kyIdnaJoinT) __kyIdnaJoinT = __kyIdnaRanges(__kyLazyTables().__kyIdnaJoinStr);",
        ),
        (
            "if (semi && has.call(NAMED_ENTITIES, body)) return NAMED_ENTITIES[body];",
            "if (semi) {\n                    const __kyNE = __kyLazyTables().NAMED_ENTITIES;\n                    if (has.call(__kyNE, body)) return __kyNE[body];\n                }",
        ),
    ];
    for (old, new) in replacements {
        if !out.contains(old) {
            return None;
        }
        out = out.replacen(old, new, 1);
    }
    Some(out)
}

/// Insert the tiny top-level accessor after the `'use strict';` directive.
fn insert_table_helper(src: &str) -> Option<String> {
    let directive = "'use strict';";
    let at = src.find(directive)? + directive.len();
    let helper = format!(
        "\n\
         // KYVELIX-W385A: lazy encoding/IDNA/entity table chunk accessor.\n\
         const __kyLazyTableCache = {{ t: null }};\n\
         // A lexical const, not a function declaration: a global function\n\
         // would become an own globalThis prop and the prelude's own\n\
         // __kySweep would move it into the registry under this name.\n\
         const __kyLazyTables = function () {{\n\
             if (__kyLazyTableCache.t === null) {{\n\
                 const __r = globalThis[Symbol.for('kyvelix.internal')] ||\n\
                     (globalThis[Symbol.for('kyvelix.internal')] = Object.create(null));\n\
                 if (!__r.__kyLazyTables) {{\n\
                     const __load = __r.{host} || globalThis.{host};\n\
                     if (typeof __load === 'function') __load();\n\
                 }}\n\
                 __kyLazyTableCache.t = __r.__kyLazyTables || {{}};\n\
             }}\n\
             return __kyLazyTableCache.t;\n\
         }};\n",
        host = LAZY_TABLE_HOST,
    );
    let mut out = String::with_capacity(src.len() + helper.len());
    out.push_str(&src[..at]);
    out.push_str(&helper);
    out.push_str(&src[at..]);
    Some(out)
}

/// Rewrite the compatibility tail. Best-effort: a shape mismatch leaves the
/// original text in place (the function returns `false` for that part).
fn trim_compat_tail(
    src: &mut String,
    enum_enabled: bool,
    stubs_enabled: bool,
    strip_source: bool,
) -> bool {
    let mut any = false;

    // __kyEnumPass: one enumeration, with a candidate list for the class mask.
    if enum_enabled {
        if let Some((start, end)) = iife_segment(src, "(function __kyEnumPass() {") {
            let mut seg = src[start..end].to_string();
            if let Some(next) = trim_enum_pass(&seg, strip_source) {
                seg = next;
                src.replace_range(start..end, &seg);
                any = true;
            }
        }
    }
    // Re-locate the stub segment after any earlier edit shifted offsets.
    if stubs_enabled {
        if let Some((start, end)) = iife_segment(src, "(function __kyStubGlobals() {") {
            let mut seg = src[start..end].to_string();
            if let Some(next) = trim_stub_globals(&seg) {
                seg = next;
                src.replace_range(start..end, &seg);
                any = true;
            }
        }
    }
    any
}

/// The half-open range of an IIFE starting at `marker` and ending at the
/// first `\n    })();` (the indentation the prelude uses for its top-level
/// IIFEs).
fn iife_segment(src: &str, marker: &str) -> Option<(usize, usize)> {
    let start = src.find(marker)?;
    let close = src[start..].find("\n    })();")?;
    Some((start, start + close + "\n    })();".len()))
}

fn trim_enum_pass(seg: &str, strip_source: bool) -> Option<String> {
    let mut out = seg.to_string();
    let ns_line = "const __ns = Object.getOwnPropertyNames(globalThis);";
    if !out.contains(ns_line) {
        return None;
    }
    let old_second = "        for (let i = 0; i < __ns.length; i++) {\n            const n = __ns[i];\n            try {\n                const d = Object.getOwnPropertyDescriptor(globalThis, n);\n                if (d && !d.get && !d.set && d.configurable && !d.enumerable && typeof d.value === 'function') {\n                    const src = Function.prototype.toString.call(d.value);\n                    if (src.indexOf('class ') === 0) __kyStubMask.add(d.value);\n                }\n            } catch (_) {}\n        }";
    if !out.contains(old_second) {
        return None;
    }
    if strip_source {
        // Bytecode with STRIP_SOURCE: every prelude function's toString is
        // already the native form, so the class-mask pass can never add
        // anything. Drop it and keep the first pass exactly as-is.
        out = out.replacen(old_second, "        // (W385A: source-stripped bytecode — class mask pass is a no-op.)", 1);
        return Some(out);
    }
    out = out.replacen(
        ns_line,
        "const __ns = Object.getOwnPropertyNames(globalThis);\n        const __kyMaskCand = [];",
        1,
    );
    let old_else = "} else if (!d.get && !d.set && d.enumerable) {\n                    Object.defineProperty(globalThis, n, { value: d.value, writable: d.writable, enumerable: false, configurable: true });\n                }";
    let new_else = "} else if (!d.get && !d.set) {\n                    if (d.enumerable) {\n                        Object.defineProperty(globalThis, n, { value: d.value, writable: d.writable, enumerable: false, configurable: true });\n                    }\n                    if (typeof d.value === 'function' && !__kyStubMask.has(d.value)) __kyMaskCand.push(d.value);\n                }";
    if !out.contains(old_else) {
        return None;
    }
    out = out.replacen(old_else, new_else, 1);
    let new_second = "        for (let i = 0; i < __kyMaskCand.length; i++) {\n            try {\n                const f = __kyMaskCand[i];\n                if (__kyStubMask.has(f)) continue;\n                const src = Function.prototype.toString.call(f);\n                if (src.indexOf('class ') === 0) __kyStubMask.add(f);\n            } catch (_) {}\n        }";
    out = out.replacen(old_second, new_second, 1);
    Some(out)
}

fn trim_stub_globals(seg: &str) -> Option<String> {
    let old = "        const mkStub = (name, baseName, constructible) => {\n            if (typeof G[name] !== \"undefined\") return;\n            const B = baseName && typeof G[baseName] === \"function\" ? G[baseName] : null;\n            let C;\n            if (constructible) { C = B ? class extends B {} : class {}; }\n            else { C = B ? class extends B { constructor() { throw new G.TypeError(\"Illegal constructor\"); } } : class { constructor() { throw new G.TypeError(\"Illegal constructor\"); } }; }\n            Object.defineProperty(C, \"name\", { value: name, configurable: true });\n            Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });\n            Object.defineProperty(C.prototype, \"constructor\", { value: C, writable: true, configurable: true });\n            Object.defineProperty(G, name, { value: C, writable: true, enumerable: false, configurable: true });\n            __kyStubMask.add(C);\n        };";
    // Keep the real `class` constructors (a plain function + Reflect.construct
    // measured slower in QuickJS and changes the callable-without-new shape).
    // Drop only the redundant `prototype.constructor` defineProperty: a class
    // expression already has the non-enumerable own constructor property
    // pointing at itself with exactly these attributes.
    let new = "        const mkStub = (name, baseName, constructible) => {\n            if (typeof G[name] !== \"undefined\") return;\n            const B = baseName && typeof G[baseName] === \"function\" ? G[baseName] : null;\n            let C;\n            if (constructible) { C = B ? class extends B {} : class {}; }\n            else { C = B ? class extends B { constructor() { throw new G.TypeError(\"Illegal constructor\"); } } : class { constructor() { throw new G.TypeError(\"Illegal constructor\"); } }; }\n            Object.defineProperty(C, \"name\", { value: name, configurable: true });\n            Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });\n            Object.defineProperty(G, name, { value: C, writable: true, enumerable: false, configurable: true });\n            __kyStubMask.add(C);\n        };";
    if !seg.contains(old) {
        return None;
    }
    Some(seg.replacen(old, new, 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> String {
        format!(
            "'use strict';\n\
             const __kyInt = globalThis[Symbol.for('kyvelix.internal')] = Object.create(null);\n\
             globalThis.Event = (function () {{\n\
               const __kyEncSingle = {{ 'A': '41' }};\n\
               const __kyEncDouble = {{ 'B': '4142' }};\n\
               const __kyIdnaMapStr = '41-5a:m+20';\n\
               const __kyIdnaBidiStr = '41-5a:L';\n\
               const __kyIdnaMarkStr = '300-36f';\n\
               const __kyIdnaViramaStr = '94d-94d';\n\
               const __kyIdnaJoinStr = 'ad-ad:T';\n\
               let __kyIdnaMapT = null;\n\
               function f(enc, cp) {{\n\
               const wide = Object.prototype.hasOwnProperty.call(__kyEncDouble, enc);\n\
               const src = wide ? __kyEncDouble[enc] : __kyEncSingle[enc];\n\
               if (!__kyIdnaMapT) __kyIdnaMapT = __kyIdnaRanges(__kyIdnaMapStr);\n\
               if (!__kyIdnaBidiT) __kyIdnaBidiT = __kyIdnaRanges(__kyIdnaBidiStr);\n\
               if (!__kyIdnaMarkT) __kyIdnaMarkT = __kyIdnaRanges(__kyIdnaMarkStr);\n\
               if (!__kyIdnaViramaT) __kyIdnaViramaT = __kyIdnaRanges(__kyIdnaViramaStr);\n\
               if (!__kyIdnaJoinT) __kyIdnaJoinT = __kyIdnaRanges(__kyIdnaJoinStr);\n\
               if (semi && has.call(NAMED_ENTITIES, body)) return NAMED_ENTITIES[body];\n\
               return src;\n\
               }}\n\
               const NAMED_ENTITIES = {{ 'amp': '&' }};\n\
               return globalThis.Event;\n\
             }})();\n"
        )
    }

    #[test]
    fn split_lifts_all_eight_tables_and_rewrites_readers() {
        let src = fixture();
        let split = split(&src).expect("fixture is a split shape");
        assert!(split.lazy_tables.contains("__kyEncSingle:"));
        assert!(split.lazy_tables.contains("NAMED_ENTITIES:"));
        assert!(!split.source.contains("const __kyEncDouble ="));
        assert!(!split.source.contains("const NAMED_ENTITIES ="));
        assert!(split.source.contains("__kyLazyTables().__kyIdnaMapStr"));
        assert!(split.source.contains("__kyT.__kyEncDouble[enc]"));
        assert!(split.source.contains("const __kyLazyTables = function ()"));
        assert!(split.source.contains("let __kyEncSingle = null;"));
        assert!(split.table_bytes > 0);
    }

    #[test]
    fn split_fails_closed_on_partial_shape() {
        let src = "'use strict';\nconst __kyEncSingle = {};\n";
        assert!(split(src).is_none());
    }

    #[test]
    fn split_real_dom_prelude_when_available() {
        let Ok(src) = std::fs::read_to_string("../cdp/src/prelude.js") else {
            return;
        };
        let split = split(&src).expect("real dom prelude must be a split shape");
        assert!(split.lazy_tables.contains("__kyEncDouble:"), "tables lifted");
        assert!(split.lazy_tables.contains("NAMED_ENTITIES:"), "entities lifted");
        assert_eq!(TABLE_NAMES.len(), 8);
        eprintln!(
            "W385A split: main={} B (was {}), tables={} B, chunk={} B, compat_trimmed={}",
            split.source.len(),
            src.len(),
            split.table_bytes,
            split.lazy_tables.len(),
            split.compat_trimmed
        );
    }

    #[test]
    fn split_is_idempotent_in_the_sense_that_a_split_source_has_no_tables() {
        let src = fixture();
        let once = split(&src).expect("split");
        assert!(split(&once.source).is_none(), "already split source must not split again");
    }

    fn fp_trim_fixture() -> String {
        format!(
            "'use strict';\n\
             function __kyLazyProp(obj, name, unit, installer, enumerable) {{\n\
             {FP_LAZY_PROP_FAIL_OLD}\n\
             return true;\n\
             }}\n\
             {FP_AFTER_INSTALL_OLD}\n\
             function toString() {{\n\
             {FP_TOSTRING_SURFACE_OLD}\
             return 1;\n\
             }}\n\
             {surface_block}\n",
            surface_block = concat!(
                "    function __kyShapeFixSurface() {\n",
                "        function __kyRegister(fn, name, kind) {}\n",
                "        function __kyFixMember(container, key, desc, allowWrap) {}\n",
                "        const seen = new Set();\n",
                "        __kyInt.__kyShapeFix = function(roots, allowWrapDefault) {\n",
                "            function walk(container, allowWrap, depth) {}\n",
                "        };\n",
                "    }\n",
            )
        )
    }

    #[test]
    fn w412a_fp_extraction_trim_removes_all_surface_scan_triggers() {
        let src = fp_trim_fixture();
        let rewritten = trim_fp_extraction(&src).expect("fp shape must be rewritten");
        assert!(!rewritten.contains("__kyEnsure(unit, installer);\n            return false;"));
        assert!(rewritten.contains("non-configurable host property"));
        // W420A: subsystem installs shape only their own roots via the
        // standalone incremental pass; the unbounded full scan is never
        // forced from a subsystem install or Function.prototype.toString.
        assert!(rewritten.contains("function __kyShapeFixLite(targets, allowWrap)"));
        assert!(rewritten.contains("__kyShapeFixLite(targets, allowWrap === true)"));
        assert!(rewritten.contains("function __kyFixMember(container, key, desc, allowWrap)"));
        assert!(rewritten.contains("function walk(container, allowWrap, depth)"));
        assert!(!rewritten.contains("if (!wasDone) return;"));
        assert!(!rewritten.contains("__kyEnsure('surface', __kyShapeFixSurface);"));
        // Already-trimmed source fails closed (no re-split).
        assert!(trim_fp_extraction(&rewritten).is_none());
        // Partial shape (only one block) fails closed.
        let partial = format!("'use strict';\n{FP_LAZY_PROP_FAIL_OLD}\n");
        assert!(trim_fp_extraction(&partial).is_none());
        // Missing incremental shape-fix anchors fails closed (drift).
        let drifted = src.replace(
            "__kyInt.__kyShapeFix = function(roots, allowWrapDefault) {",
            "const drifted = 1;",
        );
        assert!(trim_fp_extraction(&drifted).is_none());
    }

    #[test]
    fn w412a_fp_trim_is_gated_to_extraction_mode() {
        // Default (no extraction env in tests, no explicit override): the
        // fp prelude must compile byte-identically to before.
        if std::env::var_os("KYVELIX_EXTRACTION_MODE").is_none()
            && std::env::var_os("KYVELIX_PRELUDE_TRIM_FP_LAZY").is_none()
        {
            assert_eq!(fp_lazy_trim_flag(), 0);
        }
    }

    #[test]
    fn w432a_fp_lazy_prop_failure_fix_is_always_on_and_fail_closed() {
        // fp shape: the eager `__kyEnsure(unit, installer)` in the failed
        // defineProp branch is removed; the non-configurable host property is
        // left intact and the rest stays lazy (no re-wrap after the unit is
        // already done).
        let src = fp_trim_fixture();
        let fixed = fix_fp_lazy_prop_source(&src).expect("fp lazy-prop anchor must rewrite");
        assert!(!fixed.contains("__kyEnsure(unit, installer);\n            return false;"));
        assert!(fixed.contains("non-configurable host property"));
        assert_eq!(fixed.matches(FP_LAZY_PROP_FAIL_NEW).count(), 1);
        // Idempotent: the anchor is gone, so a second pass is a no-op.
        assert!(fix_fp_lazy_prop_source(&fixed).is_none());
        // Non-fp sources pass through untouched (None = use source as-is).
        assert!(fix_fp_lazy_prop_source("'use strict'; var x = 1;").is_none());
        // Fail closed on a duplicated anchor (drift).
        let dup = format!("{src}{src}");
        assert!(fix_fp_lazy_prop_source(&dup).is_none());
        // The real dom prelude has no fp anchor and is never rewritten.
        if let Ok(dom) = std::fs::read_to_string("../cdp/src/prelude.js") {
            assert!(fix_fp_lazy_prop_source(&dom).is_none());
        }
        // Full_compat (trim off) still gets the fix through split_inner.
        let split = split(&src).expect("fp prelude split");
        assert!(split.source.contains("non-configurable host property"));
        assert!(!split.source.contains("__kyEnsure(unit, installer);\n            return false;"));
    }

    #[test]
    fn w412a_dom_prelude_is_not_fp_trimmed() {
        let Ok(src) = std::fs::read_to_string("../cdp/src/prelude.js") else {
            return;
        };
        let split = split(&src).expect("real dom prelude must be a split shape");
        assert!(!split.fp_lazy_trimmed, "dom prelude must be untouched by the fp trim");
        assert!(!split.source.contains("KYVELIX-W412A"));
    }

    /// KYVELIX-W634A: the JSC-side trim must be **self-contained** (tables stay
    /// inline, no lazy-table host fn) and fail closed on any other source.
    #[test]
    fn w634a_compat_trim_is_self_contained_and_fail_closed() {
        if !compat_trim_enabled() {
            return;
        }
        // Fail closed: no compatibility anchors → compile the source as-is.
        assert!(compat_trim("'use strict'; var x = 1;").is_none());
        let Ok(src) = std::fs::read_to_string("../cdp/src/prelude.js") else {
            return;
        };
        let trimmed = compat_trim(&src).expect("real dom prelude must carry the compat anchors");
        assert_ne!(trimmed, src, "the trim must rewrite the compatibility tail");
        // Self-contained: the eight tables stay inline and nothing references
        // the QuickJS lazy-table host fn (JSC never registers it).
        for name in TABLE_NAMES {
            assert!(
                trimmed.contains(&format!("const {name} =")),
                "{name} must stay inline in the JSC variant"
            );
        }
        assert!(!trimmed.contains(LAZY_TABLE_HOST));
        assert!(!trimmed.contains("__kyLazyTables"));
        // The enum pass keeps its class-mask candidate pass: JSC keeps function
        // source text visible, so the strip-only deletion must not have run.
        assert!(trimmed.contains("__kyMaskCand"));
        // Idempotent: a second pass finds the anchors gone and fails closed.
        assert!(compat_trim(&trimmed).is_none());
    }
}