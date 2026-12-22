//! KYVELIX-W62-BC: drift guard for the pre-compiled dom prelude.
//!
//! qjsc-lite output is deterministic for a given (source, filename) pair,
//! so recompiling `prelude.js` must reproduce `prelude_bc.rs` byte for
//! byte. A stale blob (prelude.js edited without regenerating) fails here
//! instead of silently installing an outdated prelude at runtime.
//!
//! This lives in `tests/` rather than `src/dispatch.rs` because it is a
//! QuickJS-backend test: it needs the concrete QuickJS runtime to compile,
//! and the §5.0 seam check only permits engine-agnostic types under
//! `crates/cdp/src/`. The other cdp integration tests (`e2e.rs`,
//! `realm_diff.rs`, `virtual_viewport.rs`) use the QuickJS backend the
//! same way.

use jsrt::Runtime;

/// Dom prelude source — must stay in sync with `src/dispatch.rs`'s copy.
const PRELUDE_SRC: &str = include_str!("../src/prelude.js");

/// Filename qjsc-lite baked into the blob at generation time (the path the
/// regeneration command below passes). Must match, or stack traces lose
/// their `<anonymous>` mapping.
const PRELUDE_BC_FILENAME: &str = "src/prelude.js";

// The dom prelude pre-compiled to QuickJS bytecode (qjsc-lite output).
include!("../src/prelude_bc.rs");

#[test]
fn embedded_prelude_bytecode_is_current() {
    let rt = Runtime::new().expect("quickjs runtime");
    let mut ctx = rt.new_context().expect("quickjs context");
    let fresh = ctx
        .compile_bytecode(PRELUDE_SRC, PRELUDE_BC_FILENAME)
        .expect("prelude.js compiles");
    assert_eq!(
        fresh.len(),
        PRELUDE_BC.len(),
        "prelude_bc.rs is stale — regenerate: cd crates/cdp && \
         cargo run --release -p jsrt --bin qjsc_lite -- src/prelude.js -o src/prelude_bc.rs"
    );
    assert_eq!(
        fresh.as_slice(),
        PRELUDE_BC,
        "prelude_bc.rs does not match prelude.js — regenerate with qjsc_lite"
    );
}
