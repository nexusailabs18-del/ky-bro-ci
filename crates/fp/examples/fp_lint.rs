//! fp_lint — lint a fingerprint report (JSON) against the fp crate's linter rules.
//!
//! Usage: `cargo run --release -p fp --example fp_lint -- <report.json>`
//!
//! The report is the `window.__fpReport` JSON written by
//! `tests/fingerprint/probe.html` (the M6 fingerprint gate collects it and
//! shells out to this binary).
//!
//! KYVELIX-WKA56: the report model + Persona reconstruction live in the
//! library (`fp::report`), so the SAME code is available from the shipped bin
//! `kyvelix-fp-lint` — that is what makes the gate artifact-executable
//! (WKA50: "no fp_lint shipped"). This example stays for `make fp-gate`,
//! which builds it from source.

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(fp::report::run_cli(&args));
}
