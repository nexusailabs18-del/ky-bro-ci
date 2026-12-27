//! kyvelix-fp-lint — the SHIPPED fingerprint-report linter (WKA56).
//!
//! Usage: `kyvelix-fp-lint <report.json>` (or `-` for stdin).
//!
//! Why this exists: the M6 fingerprint gate (`tests/fingerprint/fp-gate.js`)
//! collects `window.__fpReport` from `tests/fingerprint/probe.html` and lints
//! it. Until WKA56 the linter was only an *example* inside the fp crate, so the
//! gate could not run from a release artifact — it needed
//! `cargo build -p fp --examples` first (WKA50 §3: "fp-gate 52/0 not
//! artifact-executable (no fp_lint shipped)"). Shipping this bin next to the
//! engine removes the build step; the gate looks for `kyvelix-fp-lint` in the
//! artifact directory first and only falls back to the cargo target tree.
//!
//! All of the work lives in `fp::report` so the example and this bin can never
//! drift apart.

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(fp::report::run_cli(&args));
}
