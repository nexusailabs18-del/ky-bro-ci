//! KYVELIX-W354A: the HN resource critical path, live, with the preload
//! scanner switched on.
//!
//! Drives the SAME navigation twice through the REAL `net::Client` path against
//! the live origin and prints, for each driver,
//!
//!  1. the per-request timeline table (issue order, t_start, t_first_byte,
//!     t_done, and what each request blocked),
//!  2. the W339A phase split per request,
//!  3. the derived blocking-dependency log with the DCL / `load` gates, and
//!  4. the SPECULATIVE summary: how many subresources started before the
//!     document finished, and by how much.
//!
//! The two drivers differ ONLY in when the subresources are issued:
//!
//!  * BEFORE (`trace_navigation` — W351A) — one CONCURRENT group issued after
//!    the document completed. Everything starts at `doc t_done`; the group is
//!    one round trip instead of one per member, but the critical path still
//!    pays document + group.
//!  * AFTER (`trace_navigation_speculative` — W354A) — the document is
//!    streamed, the preload scanner recognizes each tag as its bytes arrive,
//!    and the speculative prefetcher issues them on its own thread. The head's
//!    `<link>`/`<script>`/`<img>` are on the wire while the document's body is
//!    still transferring; only the tail's discoveries must wait.
//!
//! Usage (from the workspace root):
//!   cargo run --release -p net --example w354a_speculative               # news.ycombinator.com
//!   cargo run --release -p net --example w354a_speculative -- --url https://example.com/
//!   cargo run --release -p net --example w354a_speculative -- --speculative # AFTER only
//!   cargo run --release -p net --example w354a_speculative -- --concurrent  # BEFORE only

use std::time::Instant;

use net::hn_timeline::{trace_navigation, trace_navigation_speculative, BlockingRole};
use net::{Client, ClientConfig};
use url::Url;

fn main() {
    let url = std::env::args()
        .nth(1)
        .filter(|a| a != "--url" && !a.starts_with("--"))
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
    let (mut want_before, mut want_after) = (true, true);
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--concurrent" => {
                want_before = true;
                want_after = false;
            }
            "--speculative" => {
                want_before = false;
                want_after = true;
            }
            _ => {}
        }
    }

    let mut cfg = ClientConfig::default();
    // Force the TCP paths (h2 by ALPN) for a reproducible request graph: the
    // QUIC upgrade is advisory and its connection phase reads as 0.
    cfg.h3_enabled = false;

    // BEFORE and AFTER share the origin but NOT the client: each pays its own
    // connect+TLS honestly.
    let mut before: Option<(f64, f64, usize)> = None;
    if want_before {
        let mut client = Client::new(cfg.clone()).expect("client");
        let started = Instant::now();
        let timeline = trace_navigation(&mut client, &url).expect("navigation trace");
        let wall_ms = started.elapsed().as_secs_f64() * 1e3;
        report("BEFORE (W351A: one concurrent group AFTER the document)", &timeline, wall_ms);
        before = Some((issue_spread_ms(&timeline), wall_ms, speculation(&timeline)));
    }
    let mut after: Option<(f64, f64, usize)> = None;
    if want_after {
        let mut client = Client::new(cfg.clone()).expect("client");
        let started = Instant::now();
        let timeline = trace_navigation_speculative(&mut client, &url).expect("navigation trace");
        let wall_ms = started.elapsed().as_secs_f64() * 1e3;
        report("AFTER (W354A: preload scanner, issued DURING the document)", &timeline, wall_ms);
        after = Some((issue_spread_ms(&timeline), wall_ms, speculation(&timeline)));
    }
    if let (Some((spread_b, wall_b, spec_b)), Some((spread_a, wall_a, spec_a))) = (before, after) {
        println!();
        println!(
            "KYVELIX-W354A SUMMARY: subresource issue spread {spread_b:.1}ms → {spread_a:.1}ms, \
             speculative starts {spec_b} → {spec_a}, navigation wall {wall_b:.1}ms → {wall_a:.1}ms"
        );
        println!("  BEFORE: every subresource starts at the document's t_done.");
        println!("  AFTER:  the head's subresources start while the document is downloading.");
    }
}

/// Wall-clock spread between the FIRST and the LAST subresource's issue
/// instant — zero when the group is issued as one unit.
fn issue_spread_ms(timeline: &net::Timeline) -> f64 {
    let starts: Vec<f64> = timeline.records.iter().skip(1).map(|r| r.t_start_ms).collect();
    let first = starts.iter().cloned().fold(f64::INFINITY, f64::min);
    let last = starts.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    last - first
}

/// How many subresources started before the document finished.
fn speculation(timeline: &net::Timeline) -> usize {
    timeline.speculation().started_before_doc
}

/// Print one navigation's timeline, phase split, blocking log and gates.
fn report(label: &str, timeline: &net::Timeline, wall_ms: f64) {
    println!("=== {label} ===");
    println!(
        "origin: {}   requests issued: {}   cached: {}",
        timeline.base,
        timeline.records.len(),
        timeline.cache_hits.len()
    );
    println!(
        "{:>3} {:<9} {:<28} {:>9} {:>11} {:>9} {:>8} {:>7} {:>6} {:>10}",
        "ord", "role", "url", "t_start", "t_firstbyte", "t_done", "body", "pooled", "hops", "issued"
    );
    for rec in &timeline.records {
        let path = rec.url.trim_start_matches("https://").trim_start_matches("http://");
        println!(
            "{:>3} {:<9} {:<28} {:>8.1}ms {:>10.1}ms {:>8.1}ms {:>7}B {:>7} {:>6} {:>10}",
            rec.order,
            rec.role.label(),
            shorten(path, 28),
            rec.t_start_ms,
            rec.t_first_byte_ms,
            rec.t_done_ms,
            rec.bytes,
            rec.pooled,
            rec.hops,
            if rec.speculative {
                format!("spec@{}", rec.discovered_at_offset)
            } else if rec.order == 0 {
                "document".to_string()
            } else {
                "post-doc".to_string()
            }
        );
    }
    for (key, role) in &timeline.cache_hits {
        let path = key.trim_start_matches("https://").trim_start_matches("http://");
        println!(
            "{:>3} {:<9} {:<28} {:>9} {:>11} {:>9} {:>8} {:>7} {:>6} {:>10}",
            "-",
            role.label(),
            shorten(path, 28),
            "(cache)", "-", "-", "-", "-", "-", "-"
        );
    }

    println!("\nW339A phase split (ms) — {:<34} {:>8} {:>8} {:>7} {:>10} {:>8}", "url", "queued", "connect", "tls", "firstbyte", "rest");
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
        println!("\nDCL blockers (network side, {dcl:.1}ms gate):");
        println!(
            "  document        {:>7.1}ms  {}",
            doc.first().map(|d| d.t_done_ms).unwrap_or(0.0),
            doc.first().map(|d| d.explanation.clone()).unwrap_or_default()
        );
        for dep in others.iter().filter(|d| d.gates_dcl) {
            println!("  {:<15} {:>7.1}ms  {}", dep.role.label(), dep.t_done_ms, dep.explanation);
        }
        for dep in others.iter().filter(|d| !d.gates_dcl) {
            println!("  (non-blocking) {:<15} {}  {}", dep.role.label(), dep.url, dep.explanation);
        }
    }

    // KYVELIX-W354A: the overlap the preload scanner bought.
    println!("\n{}", timeline.speculation_summary());
    let spec = timeline.speculation();
    println!(
        "  document t_done {:.1}ms, earliest speculative t_start {:.1}ms",
        spec.doc_t_done_ms,
        spec.earliest_t_start_ms.unwrap_or(0.0)
    );
    println!("\nwall clock of the traced navigation: {wall_ms:.1}ms");
    println!(
        "KYVELIX-W351A issue spread: {:.1}ms (first subresource → last subresource)",
        issue_spread_ms(timeline)
    );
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