//! testkit — WPT runner, Test262 runner, bench harness, fixtures.

pub mod wpt;
pub mod wpt_server;
pub mod wpt_dat;
/// KYVELIX-WKA105: the WPT corpus root is the only anchor for WPT paths.
/// `--wpt-root` → runner-binary ascent → build tree → named setup error;
/// **never the process CWD** (WKA92: a CWD-relative META-dep lookup silently
/// dropped every support script and produced 138 fake Pass→fail flips). Also
/// hosts the startup preflight and the META-dependency validator that make an
/// unresolvable corpus a loud non-zero setup error.
pub mod wpt_paths;
pub mod test262;
/// KYVELIX-WKA62: CDP / fixture **port lifecycle** — reuse-aware bind probe,
/// bounded wait for a previous engine's release, deterministic process-group
/// reap, own-process self-heal and foreign-holder diagnosis. Fixes the WKA47
/// "port is already bound" abort that made the `dom` / `html/dom` subsets
/// unrunnable (`TIME_WAIT` on the listening port vs a plain `std` bind).
pub mod port_guard;
/// KYVELIX-W117A: shared engine-binary resolution (env pin → fallback
/// search) with provenance + staleness signals, used by the WPT runner,
/// the .dat corpus runner and the bench gate alike.
pub mod engine_resolve;
/// Shared final-verification machinery: engine spawn + readiness handshake,
/// the minimal id-matched CDP client, `/proc` RSS sampling, the soak corpus
/// and the soak verdict. Used by the `kyvelix-soak` and
/// `kyvelix-gate-runner` binaries.
pub mod harness;
/// KYVELIX-W284A: cross-target verification — per-crate `cargo check` for the
/// port triples (`x86_64-pc-windows-gnu`, `aarch64-unknown-linux-gnu`) with a
/// mockable executor seam, so "which workspace crates compile for windows-gnu
/// today?" is a measured question instead of a hand-run one. Used by the
/// `kyvelix-cross-check` bin.
pub mod cross_check;
/// KYVELIX-W342A: harness-independent page-readiness measurement (no fixed
/// settle window, no DOM paint poll, lifecycle events + CDP `Performance`
/// timing only) and the KYVELIX-vs-native-Chrome comparison it exists for.
pub mod readiness;
/// KYVELIX-W342A: the five-way decomposition of a page's js-labelled interval
/// (actual JS CPU / Rust callback CPU / network blocking / timer waiting /
/// lock contention) from the W338A CpuTracer, `[net]` and `[perf]` evidence.
pub mod breakdown;
/// KYVELIX-W375A: scraping performance sprint — event-driven
/// time-to-correct-extraction (returns when the requested data is present,
/// no paint poll, no fixed settle window) with the legacy waits behind
/// `--legacy-waits`, plus the QuickJS-vs-JSC live corpus comparison.
pub mod scrape;
/// KYVELIX-WKA43: per-vendor WAF/anti-bot signature table (Cloudflare,
/// DataDome, PerimeterX, Akamai, AWS WAF, Imperva) with evidence-class
/// classification, so a `200`-with-challenge-shell block is named instead of
/// silently producing 0 text.
pub mod waf;
/// KYVELIX-W384A: sprint acceptance — structured extraction parity
/// (title / link count / text hash) across JSC, QuickJS and native Chrome,
/// plus tree RSS/PSS/CPU and concurrent-tab throughput.
pub mod acceptance;
/// KYVELIX-W405A: deterministic 3-mode local replay harness (extraction /
/// extraction+visual-block / full_compat) over saved loopback fixtures.
pub mod replay;
/// KYVELIX-W419A: per-tab memory ledger + duplicate-representation profiling
/// (Rust DOM/CSS structural bytes, JS/QuickJS heap via `[MEMDBG]`, JS wrapper
/// probe, loopback fixture server with precompressed bodies, post-close
/// retention).
pub mod w419_ledger;
/// KYVELIX-W425A: global bottleneck sweep A–Z — deterministic fixture corpus,
/// concurrent loopback server with exact request accounting, run records and
/// aggregate/render helpers (testkit-only).
pub mod w425;
/// KYVELIX-W434A: extraction-mode synchronous resource-loading diagnosis —
/// timed loopback fixture server with per-type response delay (RTT
/// discriminator), derived fixtures (ecom-no-img / ecom64 / large-no-img),
/// `[perf] parseFragment spans` attribution and per-request-type rollups.
pub mod w434;
/// KYVELIX-WKA15: artifact-runnable W434 extraction-resource-policy gate —
/// `kyvelix-gate-runner w434` (alias `policy`). Embeds its own clean /
/// external-resource fixture corpus, drives the shipped engine over CDP in
/// extraction, extraction+visual-block and full-render (negative control)
/// modes, and reuses the [`w434`] policy predicates so "0 violations" can be
/// re-derived from a release artifact instead of a source build.
pub mod policy_gate;
/// KYVELIX-WKA18: artifact-runnable **hydration gate** + **API-surface gate**
/// (`kyvelix-gate-runner hydration`, alias `wka18`). Embeds the WKA11
/// React-19-shaped and Next-App-Router-shaped hydration fixtures plus a
/// curated Chrome-131 API name table, drives the shipped engine over CDP on
/// **both** DOM models (native arena / prelude JS DOM) and fails when a page's
/// hydration breaks - the "silently 0-70 chars" class neither the fingerprint
/// nor the frame gate can see.
pub mod hydration_gate;
/// KYVELIX-WKA88: artifact-runnable **`kyvelix scrape` durability gate**
/// (`kyvelix-gate-runner durability`, alias `wka88`). Embeds the eight WKA54
/// page shapes on an in-process loopback corpus, drives the shipped engine's
/// own `scrape` subcommand over N URLs at a chosen concurrency, samples the
/// parent process tree every N results and decides PASS/FAIL from a printed
/// per-check table (exact block/redirect/payload classification, per-engine
/// RSS plateau slope, fd/thread slope, orphan children, text-sha stability,
/// wall budget, optional session reset-vs-persist arm). Turns the WKA54
/// one-off measurement into a repeatable gate.
pub mod durability_gate;
/// KYVELIX-W453A: async content readiness contract (visible-text predicate +
/// timer/task/DOM quiescence, bounded grace) and deterministic async fixtures.
pub mod async_ready;
/// KYVELIX-W458A: deterministic jobs/sec benchmark (tab pool / single
/// connection / new-tab / soak) with per-job breakdown, PSS/CPU and
/// first-job vs steady-state attribution.
pub mod w458;
pub mod w464;
/// KYVELIX-W469A: native readiness + native extraction default path —
/// parity (native vs JS-shim extraction) and default-wiring harness.
pub mod w469;
/// KYVELIX-W753A: one-command release verification (`kyvelix-gate-runner
/// verify`) — startup, auto engine selection, TTE med/p95, sequential
/// retention and the 100-tab soak, reproduced from prebuilt artifact bins
/// (no cargo, no Node, no corpus). Also fixes the W740A `readyTimeouts`
/// counter semantics: `ready_polls` / `ready_timeout` / `nav_failures` /
/// `extract_empty` are separate counters.
pub mod verify;
/// KYVELIX-W763A: the offline loopback fixture corpus (probe page, same-origin
/// child realm, dedicated worker, 20-iframe and plain fixtures) served from the
/// gate-runner binary itself, plus the two regression gates built on it:
/// [`verify_fp`] (fingerprint contract: canvas/WebGL stability, realm parity,
/// persona distinctness, `__ky*` leak scan, `document.all`, `timeOrigin`,
/// Worker round trip, UA-stylesheet margin) and [`verify_frame`] (frame-realm
/// install cost, so the W759A-class 690 ms-per-realm regression fails CI).
pub mod verify_probe;
pub mod verify_fp;
pub mod verify_frame;

