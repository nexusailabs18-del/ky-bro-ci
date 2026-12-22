//! KYVELIX-W343A + W351A: the HN resource critical path, live, BEFORE and
//! AFTER the concurrent-issue fix.
//!
//! Drives the SAME navigation twice through the REAL `net::Client` path against
//! the live origin and prints, for each driver,
//!
//!  1. the per-request timeline table (issue order, t_start, t_first_byte,
//!     t_done, and what each request blocked),
//!  2. the W339A phase split per request,
//!  3. the derived blocking-dependency log with the DCL / `load` gates, and
//!  4. the OVERLAP summary: the spread between the first and the last
//!     subresource's t_start, and the wall clock.
//!
//! The two drivers differ ONLY in how the discovered subresources are issued
//! (`net::hn_timeline::trace_navigation_serialized` vs
//! `net::hn_timeline::trace_navigation`, which since W351A issues one
//! concurrent group):
//!
//!  * SERIALIZED (the pre-W351A shape) — one `Client::fetch_once` per
//!    subresource, each awaiting the previous response. On HN that put the
//!    icon at 1005ms, the stylesheet at 1250, the image at 1495 and the script
//!    at 1741: each member starts only when its predecessor finished.
//!  * CONCURRENT (a browser's loader) — everything the parser has reached is
//!    in flight at once: one h2 connection carries the whole same-origin group
//!    as concurrent streams, so the members start ~simultaneously and only
//!    their completions are ordered.
//!
//! Usage (from the workspace root):
//!   cargo run --release -p net --example w343a_hn                 # news.ycombinator.com
//!   cargo run --release -p net --example w343a_hn -- --url https://example.com/
//!   cargo run --release -p net --example w343a_hn -- --serial     # BEFORE only
//!   cargo run --release -p net --example w343a_hn -- --concurrent # AFTER only

use std::time::Instant;

use net::hn_timeline::{trace_navigation, trace_navigation_serialized, BlockingRole};
use net::{Client, ClientConfig};
use url::Url;

fn main() {
    let url = std::env::args()
        .nth(1)
        .filter(|a| a != "--url")
        .or_else(|| {
            // Accept both a bare URL and `--url <url>`.
            let mut args = std::env::args();
            while let Some(a) = args.next() {
                if a == "--url" {
                    return args.next();
                }
            }
            None
        })
        .unwrap_or_else(|| "https://news.ycombinator.com/".to_string());
    let url = Url::parse(&url).expect("url parses");
    // Which drivers to run: both by default (the A/B), or one explicitly.
    let (mut want_serial, mut want_concurrent) = (true, true);
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--serial" => {
                want_serial = true;
                want_concurrent = false;
            }
            "--concurrent" => {
                want_serial = false;
                want_concurrent = true;
            }
            _ => {}
        }
    }

    // BEFORE and AFTER share the origin but NOT the client: the serialized run
    // warms no pool the concurrent run would ride, and each pays its own
    // connect+TLS honestly.
    let mut cfg = ClientConfig::default();
    // Force the TCP paths (h2 by ALPN) for a reproducible request graph: the
    // QUIC upgrade is advisory and its connection phase reads as 0.
    cfg.h3_enabled = false;

    let mut serial_summary: Option<(f64, f64)> = None;
    if want_serial {
        let mut client = Client::new(cfg.clone()).expect("client");
        let started = Instant::now();
        let timeline = trace_navigation_serialized(&mut client, &url).expect("navigation trace");
        let wall_ms = started.elapsed().as_secs_f64() * 1e3;
        report(
            "BEFORE (serialized: one fetch_once per subresource)",
            &url,
            &timeline,
            wall_ms,
        );
        serial_summary = Some((issue_spread_ms(&timeline), wall_ms));
    }
    let mut concurrent_summary: Option<(f64, f64)> = None;
    if want_concurrent {
        let mut client = Client::new(cfg.clone()).expect("client");
        let started = Instant::now();
        let timeline = trace_navigation(&mut client, &url).expect("navigation trace");
        let wall_ms = started.elapsed().as_secs_f64() * 1e3;
        report(
            "AFTER (concurrent: one multiplexed group, W351A)",
            &url,
            &timeline,
            wall_ms,
        );
        concurrent_summary = Some((issue_spread_ms(&timeline), wall_ms));
    }
    if let (Some((serial_spread, serial_wall)), Some((concurrent_spread, concurrent_wall))) =
        (serial_summary, concurrent_summary)
    {
        println!(
            "\nKYVELIX-W351A SUMMARY: subresource issue spread {serial_spread:.1}ms → {concurrent_spread:.1}ms, navigation wall {serial_wall:.1}ms → {concurrent_wall:.1}ms"
        );
        println!(
            "  BEFORE: each subresource started only after the previous one finished (icon → css → image → script)."
        );
        println!(
            "  AFTER: the whole same-origin group is issued at once over the h2 connection; only completions are ordered."
        );
    }
}

/// Wall-clock spread between the FIRST and the LAST subresource's issue
/// instant — zero when the group is issued as one unit, one serialized round
/// trip per member otherwise.
fn issue_spread_ms(timeline: &net::Timeline) -> f64 {
    let starts: Vec<f64> = timeline.records.iter().skip(1).map(|r| r.t_start_ms).collect();
    let first = starts.iter().cloned().fold(f64::INFINITY, f64::min);
    let last = starts.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    last - first
}

/// Print one navigation's timeline, phase split, blocking log and gates.
fn report(label: &str, url: &Url, timeline: &net::Timeline, wall_ms: f64) {
    println!("=== {label} ===");
    println!("origin: {url}   requests issued: {}   cached: {}",
        timeline.records.len(),
        timeline.cache_hits.len()
    );
    println!(
        "{:>3} {:<9} {:<28} {:>9} {:>11} {:>9} {:>9} {:>7} {:>6} {:>8}",
        "ord", "role", "url", "t_start", "t_firstbyte", "t_done", "body", "pooled", "hops", "blocked_what"
    );
    for rec in &timeline.records {
        let path = rec.url.trim_start_matches("https://").trim_start_matches("http://");
        println!(
            "{:>3} {:<9} {:<28} {:>8.1}ms {:>10.1}ms {:>8.1}ms {:>8}B {:>7} {:>6} {:>8}",
            rec.order,
            rec.role.label(),
            shorten(path, 28),
            rec.t_start_ms,
            rec.t_first_byte_ms,
            rec.t_done_ms,
            rec.bytes,
            rec.pooled,
            rec.hops,
            blocked_what_short(rec.role, timeline, rec.order),
        );
    }
    for (key, role) in &timeline.cache_hits {
        let path = key.trim_start_matches("https://").trim_start_matches("http://");
        println!(
            "{:>3} {:<9} {:<28} {:>9} {:>11} {:>9} {:>8} {:>7} {:>6} {:>8}",
            "-",
            role.label(),
            shorten(path, 28),
            "(cache)", "-", "-", "-", "-", "-", "-" // served from the in-tab cache
        );
    }

    println!("\nW339A phase split (ms) — {:<28} {:>8} {:>8} {:>7} {:>10} {:>8}", "url", "queued", "connect", "tls", "firstbyte", "rest");
    for rec in &timeline.records {
        println!(
            "W339A {:<34} {:>8.2} {:>8.2} {:>7.2} {:>10.2} {:>8.2}   status={}",
            shorten(rec.url.trim_start_matches("https://"), 34),
            rec.t_queued_ms,
            rec.t_connect_ms,
            rec.t_tls_ms,
            rec.t_first_byte_hop_ms,
            rec.t_rest_ms,
            rec.status
        );
    }

    println!("\nblocking dependencies (issue order):");
    for line in timeline.blocking_log() {
        println!("  {line}");
    }

    if let Some(dcl) = timeline.dcl_gate_ms() {
        let (doc, others): (Vec<_>, Vec<_>) = timeline
            .blocking_deps()
            .into_iter()
            .partition(|d| d.role == BlockingRole::Document);
        println!("\nDCL blockers (network side, {:.1}ms gate):", dcl);
        println!("  document        {:>7.1}ms  {}",
            doc.first().map(|d| d.t_done_ms).unwrap_or(0.0),
            doc.first().map(|d| d.explanation.clone()).unwrap_or_default());
        for dep in others.iter().filter(|d| d.gates_dcl) {
            println!("  {:<15} {:>7.1}ms  {}", dep.role.label(), dep.t_done_ms, dep.explanation);
        }
        for dep in others.iter().filter(|d| !d.gates_dcl) {
            println!("  (non-blocking) {:<15} {}  {}", dep.role.label(), dep.url, dep.explanation);
        }
    }
    println!(
        "\nwall clock of the traced navigation: {wall_ms:.1}ms"
    );
    println!(
        "KYVELIX-W351A issue spread: {:.1}ms (first subresource → last subresource)",
        issue_spread_ms(timeline)
    );
}

/// Compact `blocked_what` for the table column.
fn blocked_what_short(role: BlockingRole, timeline: &net::Timeline, order: usize) -> &'static str {
    let later_parser_block = timeline
        .records
        .iter()
        .any(|r| r.order > order && r.role.blocks_parser());
    match role {
        BlockingRole::Document => "parse/DCL+load",
        BlockingRole::RenderBlockingStylesheet if later_parser_block => "paint+script→DCL",
        BlockingRole::RenderBlockingStylesheet => "paint",
        BlockingRole::ParserBlockingScript => "parser/DCL",
        BlockingRole::Icon | BlockingRole::Image | BlockingRole::Other => "load-only",
    }
}

fn shorten(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let keep = max.saturating_sub(1);
        let mut out: String = s.chars().take(keep).collect();
        out.push('…');
        out
    }
}