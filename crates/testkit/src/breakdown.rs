//! KYVELIX-W342A: decomposition of the js-labelled interval.
//!
//! The W338A time-vs-CPU attribution (`crates/testkit/src/harness.rs`,
//! `kyvelix-phases --traffic`) answers "of this page's wall time, how much
//! was the engine's own CPU?" and tiles the whole timeline into six
//! non-overlapping classes (network wait / Rust CPU / JS-engine CPU /
//! lifecycle wait / harness settle / harness protocol). That partition is
//! the right first cut, but a single number like "2452 ms js" still hides
//! five very different things a reader has to separate before acting on it:
//!
//! 1. **actual JS CPU** — the engine burning utime/stime inside script
//!    compile/eval/DCL pump;
//! 2. **Rust callback CPU** — the Rust side of the same interval (the
//!    load-event tail, commit tail, iframe registration) firing host fns the
//!    scripts call back into;
//! 3. **network blocking** — fetches the page's scripts issued (and waited
//!    on) inside that interval;
//! 4. **timer waiting** — the clock-driven waits the interval is full of
//!    (the prelude's two-timer DCL chain, the frame-wait poll);
//! 5. **lock contention** — everything else the engine sat on: idle inside a
//!    JS-labelled window with no fetch and no timer to explain it, i.e. the
//!    engine parked on a lock or a not-yet-signalled condition.
//!
//! This module turns the W338A evidence — the [`CpuTracer`] series, the
//! `[perf]` commit marks, the `[net]` per-fetch lines and the `Network.*`
//! CDP events — into exactly that five-way partition of the JS-labelled
//! window, so the number can be acted on instead of argued about.
//!
//! ## What is measured and what is inferred
//!
//! | bucket | evidence | status |
//! |---|---|---|
//! | actual JS CPU | tracer utime+stime deltas inside the `js:*` spans | measured |
//! | Rust callback CPU | tracer utime+stime deltas inside the `rust:*` spans overlapping the window | measured |
//! | network blocking | `[net]` per-fetch durations + the commit line's `net=Nfetches/Xms` | measured |
//! | timer waiting | the `js:dclPump` / `rust:loadEventTail` / `rust:firstPaint` spans' non-CPU wall inside the window, each naming the timer it is | measured residual, named |
//! | lock contention | the window's leftover wall after the four above | **inferred** (idle, unexplained) |
//!
//! The last row is the honest limit of a `/proc`-based measurement: it
//! names the unexplained idle rather than claiming to have observed a mutex.
//! Every bucket carries its own evidence line so a reader can disagree with
//! an attribution instead of re-running the wave.

use serde_json::{json, Value};

use crate::harness::{median_f64, OverheadClass, PerfCommit};

/// One attributed timeline slice with its wall window, so spans can be
/// intersected (the W338A [`TrafficRow`] carries the deltas but not the
/// bounds, and an intersection needs the bounds).
#[derive(Debug, Clone, PartialEq)]
pub struct LayerSpan {
    /// The stable layer name (`js:inlineScriptLoad`, `rust:loadEventTail`, …).
    pub layer: &'static str,
    /// Window start in harness-relative ms (spawn = 0).
    pub from_ms: f64,
    /// Window end in harness-relative ms.
    pub to_ms: f64,
    /// Engine user+system CPU inside the window; `None` when no tracer
    /// sample covers it (never a guessed 0).
    pub cpu_ms: Option<f64>,
    pub class: OverheadClass,
}

impl LayerSpan {
    /// The window's width in ms.
    pub fn width_ms(&self) -> f64 {
        (self.to_ms - self.from_ms).max(0.0)
    }

    /// The overlap of this span with `[from, to]`, in ms (0 when disjoint).
    pub fn overlap_ms(&self, from_ms: f64, to_ms: f64) -> f64 {
        let lo = self.from_ms.max(from_ms);
        let hi = self.to_ms.min(to_ms);
        (hi - lo).max(0.0)
    }
}

/// One bucket of the js-labelled window's decomposition.
#[derive(Debug, Clone, PartialEq)]
pub struct BreakdownBucket {
    /// `js-cpu`, `rust-callback-cpu`, `network-blocking`, `timer-wait` or
    /// `lock-contention` — the five requested categories.
    pub name: &'static str,
    /// Milliseconds of the window this bucket accounts for.
    pub ms: f64,
    /// The bucket's share of the window (0–1).
    pub fraction: f64,
    /// `true` when the number came from a tracer/`[perf]`/`[net]`
    /// measurement; `false` for the inferred residual.
    pub measured: bool,
    /// What the number was derived from, so the attribution is auditable.
    pub evidence: String,
}

/// The five-way decomposition of one run's js-labelled interval.
#[derive(Debug, Clone, PartialEq)]
pub struct JsBreakdown {
    /// The window the decomposition covers (harness-relative ms).
    pub from_ms: f64,
    pub to_ms: f64,
    /// The window's total wall width (`to_ms − from_ms`).
    pub window_ms: f64,
    /// The five buckets, in reporting order; they tile the window.
    pub buckets: Vec<BreakdownBucket>,
    /// The tracer's sample interval in ms — the error bound of every CPU
    /// number in `buckets`.
    pub sample_interval_ms: f64,
    /// The `[net]` fetch total (ms) attributed to the window.
    pub net_fetch_ms: f64,
    /// The CDP `Network.*` request count seen in the same navigation.
    pub net_requests: usize,
}

impl JsBreakdown {
    /// The JS-engine-labelled wall total this run attributed (the number the
    /// decomposition explains).
    pub fn total_ms(&self) -> f64 {
        self.window_ms
    }

    /// Look a bucket up by name (`None` for an unknown name).
    pub fn bucket(&self, name: &str) -> Option<&BreakdownBucket> {
        self.buckets.iter().find(|b| b.name == name)
    }

    /// The share of the window that was engine CPU (JS + Rust callback).
    pub fn cpu_fraction(&self) -> f64 {
        self.bucket("js-cpu").map(|b| b.ms).unwrap_or(0.0)
            + self.bucket("rust-callback-cpu").map(|b| b.ms).unwrap_or(0.0)
    }
}

/// The union span of every JS-engine-labelled slice, or `None` when the run
/// attributed no JS-engine time at all.
///
/// The union (not the sum) is the window: the `js:*` layers are already
/// non-overlapping, so the sum is the window's width, and taking the outer
/// bounds makes the intersection with the `rust:*` and `net:*` spans
/// unambiguous.
pub fn js_window(spans: &[LayerSpan]) -> Option<(f64, f64)> {
    let js: Vec<&LayerSpan> = spans
        .iter()
        .filter(|s| s.class == OverheadClass::JsEngineCpu)
        .collect();
    if js.is_empty() {
        return None;
    }
    let from = js.iter().map(|s| s.from_ms).fold(f64::INFINITY, f64::min);
    let to = js.iter().map(|s| s.to_ms).fold(f64::NEG_INFINITY, f64::max);
    Some((from, to))
}

/// Sum the engine CPU burned inside `[from, to]` for the spans of one class.
///
/// A span's CPU is pro-rated by its overlap with the window, because the
/// tracer's delta covers the span, not the intersection.
fn cpu_in_window(spans: &[LayerSpan], from: f64, to: f64, class: OverheadClass) -> f64 {
    spans
        .iter()
        .filter(|s| s.class == class)
        .map(|s| {
            let overlap = s.overlap_ms(from, to);
            if overlap <= 0.0 {
                return 0.0;
            }
            match s.cpu_ms {
                Some(cpu) => cpu * (overlap / s.width_ms().max(f64::EPSILON)),
                None => 0.0,
            }
        })
        .sum()
}

/// Wall time inside `[from, to]` for the spans of one class.
fn wall_in_window(spans: &[LayerSpan], from: f64, to: f64, class: OverheadClass) -> f64 {
    spans
        .iter()
        .filter(|s| s.class == class)
        .map(|s| s.overlap_ms(from, to))
        .sum()
}

/// Decompose the js-labelled window into the five requested buckets.
///
/// Pure: every input is a parameter, so the arithmetic and the tiling
/// invariant are unit-testable from synthetic spans.
///
/// The partition is over the window's WALL time, so the five buckets tile it
/// exactly by construction (the table prints `GAP` if they ever stop doing
/// so):
///
/// * **network blocking** — the subresource fetches the page's scripts issued
///   and waited on. The evidence is the engine's own `[perf] commit …
///   net=Nfetches/Xms` accounting plus the `[net]` per-fetch lines. W338A
///   MEASURED that the engine folds them into the js-labelled layer: the
///   `net:subresourceFetch` span is zero-width (`fetched == js_load`) while
///   the commit line still accounts the fetches, so a `NetworkWait`-span-only
///   reading reports 0 ms of network inside a window that is 80% network.
///   The commit's own figure is therefore the primary source, and it is only
///   used when the spans could not separate the fetches out;
/// * **actual JS CPU** / **Rust callback CPU** — the tracer's utime+stime
///   inside the `js:*` / overlapping `rust:*` spans;
/// * **timer waiting** — the non-CPU wall of the named timer/poll layers;
/// * **lock contention** — whatever wall is left once those are removed.
///
/// A fetch blocks the tab's thread, so network wall and engine CPU do not
/// overlap inside the window; that is the assumption the residual rests on.
pub fn breakdown_js_window(
    spans: &[LayerSpan],
    net_fetches: &[f64],
    net_requests: usize,
    commit: Option<&PerfCommit>,
    window: Option<(f64, f64)>,
    sample_interval_ms: f64,
) -> JsBreakdown {
    let Some((from, to)) = window else {
        return JsBreakdown {
            from_ms: 0.0,
            to_ms: 0.0,
            window_ms: 0.0,
            buckets: Vec::new(),
            sample_interval_ms,
            net_fetch_ms: 0.0,
            net_requests,
        };
    };
    let window_ms = (to - from).max(0.0);

    // 1. actual JS CPU — engine CPU inside the js:* spans themselves.
    let js_cpu = cpu_in_window(spans, from, to, OverheadClass::JsEngineCpu);
    // 2. Rust callback CPU — engine CPU in the Rust layers that overlap the
    //    same window (the load-event tail / commit tail host-fn calls).
    let rust_cpu = cpu_in_window(spans, from, to, OverheadClass::RustCpu);

    // 3. network blocking — fetch wall INSIDE the window.
    //    (a) A NetworkWait span the timeline managed to segment out.
    let span_network = wall_in_window(spans, from, to, OverheadClass::NetworkWait);
    //    (b) The engine's own commit accounting, used when the fetch span is
    //        degenerate (the fetches were folded into the js layer).
    let (fetch_span_wall, fetch_span_cpu) =
        windowed_layer_ms(spans, "net:subresourceFetch", from, to);
    let commit_net_ms = commit.map(|c| c.net_ms as f64).unwrap_or(0.0);
    let commit_net_fetches = commit.map(|c| c.net_fetches).unwrap_or(0);
    let fetches_folded = commit_net_ms > 0.0 && fetch_span_wall <= 0.001;
    let network_measured = if span_network > 0.001 {
        span_network.max(if fetches_folded { commit_net_ms } else { 0.0 })
    } else if fetches_folded {
        commit_net_ms
    } else {
        0.0
    };
    let _ = fetch_span_cpu;

    // 4. timer waiting — the named clock waits inside the window. Each is a
    //    poll or a timer chain, and its non-CPU wall is the wait; the layer
    //    name IS the evidence.
    const TIMER_LAYERS: [&str; 3] = ["js:dclPump", "rust:loadEventTail", "rust:firstPaint"];
    let mut timer_wait = 0.0f64;
    let mut timer_layers: Vec<String> = Vec::new();
    for layer in TIMER_LAYERS {
        let (wall, cpu) = windowed_layer_ms(spans, layer, from, to);
        let wait = (wall - cpu).max(0.0);
        if wait > 0.0 {
            timer_wait += wait;
            timer_layers.push(format!("{}={:.1}ms(idle of {:.1}ms wall)", layer, wait, wall));
        }
    }
    // The lifecycle-wait spans inside the window that are NOT one of the
    // named timer layers are still clock waits (the iframe frame-wait poll),
    // so they count here rather than being silently dropped into the residual.
    let (other_wall, other_cpu) = windowed_class_ms(spans, from, to, OverheadClass::LifecycleWait);
    let named_wall: f64 = TIMER_LAYERS
        .iter()
        .map(|l| windowed_layer_ms(spans, l, from, to).0)
        .sum();
    let other_wait = (other_wall - other_cpu - named_wall).max(0.0);
    if other_wait > 0.0 {
        timer_wait += other_wait;
        timer_layers.push(format!("lifecycle-wait(frame poll)={:.1}ms", other_wait));
    }

    // The network bucket cannot exceed the wall the CPU and timer buckets
    // leave behind: a fetch blocks the thread, so CPU and fetch wall are
    // disjoint inside the window.
    let network_ms = network_measured.min((window_ms - js_cpu - rust_cpu - timer_wait).max(0.0));

    // 5. lock contention — the residual: the engine was idle inside a
    //    JS-labelled window with no fetch and no timer to explain it.
    let attributed = js_cpu + rust_cpu + network_ms + timer_wait;
    let residual = (window_ms - attributed).max(0.0);

    let net_fetch_ms: f64 = net_fetches.iter().filter(|ms| **ms > 0.0).sum();

    let buckets = vec![
        BreakdownBucket {
            name: "js-cpu",
            ms: js_cpu,
            fraction: pct(js_cpu, window_ms),
            measured: true,
            evidence: format!(
                "CpuTracer utime+stime inside {} js:* span(s) (sample interval {:.3} ms)",
                spans
                    .iter()
                    .filter(|s| s.class == OverheadClass::JsEngineCpu)
                    .count(),
                sample_interval_ms
            ),
        },
        BreakdownBucket {
            name: "rust-callback-cpu",
            ms: rust_cpu,
            fraction: pct(rust_cpu, window_ms),
            measured: true,
            evidence: "CpuTracer utime+stime in rust:* span(s) overlapping the window (host-fn callbacks)"
                .to_string(),
        },
        BreakdownBucket {
            name: "network-blocking",
            ms: network_ms,
            fraction: pct(network_ms, window_ms),
            measured: true,
            evidence: format!(
                "engine [perf] commit net={}fetches/{}ms{} + {} [net] line(s) totalling {:.1} ms, {} Network.* request(s)",
                commit_net_fetches,
                commit_net_ms as u64,
                if fetches_folded {
                    " (fetched==js_load, so the fetch wall is inside the js-labelled layer)"
                } else {
                    ""
                },
                net_fetches.len(),
                net_fetch_ms,
                net_requests
            ),
        },
        BreakdownBucket {
            name: "timer-wait",
            ms: timer_wait,
            fraction: pct(timer_wait, window_ms),
            measured: true,
            evidence: if timer_layers.is_empty() {
                "no timer/poll layer overlapped the window".to_string()
            } else {
                format!("non-CPU wall of {}", timer_layers.join(", "))
            },
        },
        BreakdownBucket {
            name: "lock-contention",
            ms: residual,
            fraction: pct(residual, window_ms),
            measured: false,
            evidence: "INFERRED: engine idle inside a JS-labelled window after the [perf]/[net] fetches and the timer/poll layers are removed — unexplained wait (a /proc-only measurement cannot attribute it further)"
                .to_string(),
        },
    ];

    JsBreakdown {
        from_ms: from,
        to_ms: to,
        window_ms,
        buckets,
        sample_interval_ms,
        net_fetch_ms,
        net_requests,
    }
}

/// `(wall, cpu)` of one named layer inside `[from, to]`, both prorated by the
/// layer's overlap with the window.
fn windowed_layer_ms(
    spans: &[LayerSpan],
    layer: &str,
    from: f64,
    to: f64,
) -> (f64, f64) {
    let mut wall = 0.0f64;
    let mut cpu = 0.0f64;
    for s in spans.iter().filter(|s| s.layer == layer) {
        let overlap = s.overlap_ms(from, to);
        if overlap <= 0.0 {
            continue;
        }
        wall += overlap;
        cpu += match s.cpu_ms {
            Some(c) => c * (overlap / s.width_ms().max(f64::EPSILON)),
            None => 0.0,
        };
    }
    (wall, cpu)
}

/// `(wall, cpu)` of one class inside `[from, to]`.
fn windowed_class_ms(
    spans: &[LayerSpan],
    from: f64,
    to: f64,
    class: OverheadClass,
) -> (f64, f64) {
    let mut wall = 0.0f64;
    let mut cpu = 0.0f64;
    for s in spans.iter().filter(|s| s.class == class) {
        let overlap = s.overlap_ms(from, to);
        if overlap <= 0.0 {
            continue;
        }
        wall += overlap;
        cpu += match s.cpu_ms {
            Some(c) => c * (overlap / s.width_ms().max(f64::EPSILON)),
            None => 0.0,
        };
    }
    (wall, cpu)
}

fn pct(ms: f64, total: f64) -> f64 {
    if total > 0.0 {
        ms / total
    } else {
        0.0
    }
}

/// Render the five-way breakdown table: one row per bucket, its share of the
/// window, whether it was measured or inferred, and its evidence.
pub fn render_breakdown_table(b: &JsBreakdown) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "js-labelled window {:.1} .. {:.1} ms = {:.1} ms (tracer sample interval {:.3} ms)\n",
        b.from_ms, b.to_ms, b.window_ms, b.sample_interval_ms
    ));
    out.push_str(
        "bucket              |       ms |    share | basis    | evidence\n",
    );
    out.push_str(
        "--------------------+----------+----------+----------+---------------------------------------------\n",
    );
    for bucket in &b.buckets {
        out.push_str(&format!(
            "{:<19} | {:>8.1} | {:>7.1}% | {:<8} | {}\n",
            bucket.name,
            bucket.ms,
            bucket.fraction * 100.0,
            if bucket.measured { "measured" } else { "inferred" },
            bucket.evidence,
        ));
    }
    let tiled: f64 = b.buckets.iter().map(|x| x.ms).sum();
    out.push_str(&format!(
        "{:<19} | {:>8.1} | {:>7.1}% | {:<8} | {}\n",
        "TOTAL",
        tiled,
        pct(tiled, b.window_ms) * 100.0,
        if (tiled - b.window_ms).abs() < 0.05 {
            "tiled"
        } else {
            "GAP"
        },
        format!(
            "window {:.1} ms; JS CPU {:.1} ms ({:.1}%)",
            b.window_ms,
            b.cpu_fraction(),
            pct(b.cpu_fraction(), b.window_ms) * 100.0
        )
    ));
    out
}

/// Median breakdown across several runs of the same page (the single-run
/// numbers move by tens of ms on a live network, so the report leads with
/// the median and keeps the per-run table beside it).
pub fn median_breakdown(runs: &[JsBreakdown]) -> Option<JsBreakdown> {
    if runs.is_empty() {
        return None;
    }
    let names: [&str; 5] = [
        "js-cpu",
        "rust-callback-cpu",
        "network-blocking",
        "timer-wait",
        "lock-contention",
    ];
    let mut out = runs[0].clone();
    out.buckets = names
        .iter()
        .map(|name| {
            let mut values: Vec<f64> = runs
                .iter()
                .filter_map(|r| r.bucket(name).map(|b| b.ms))
                .collect();
            let measured = runs
                .iter()
                .find_map(|r| r.bucket(name).map(|b| b.measured))
                .unwrap_or(false);
            // The evidence must describe the MEDIAN, not quote one run's
            // numbers next to a median that differs from them.
            let n_with = runs
                .iter()
                .filter(|r| r.bucket(name).map(|b| b.ms > 0.0).unwrap_or(false))
                .count();
            let evidence = format!(
                "median of {} run(s) ({} of {} non-zero), each from its own [perf]/[net]/CpuTracer evidence",
                values.len(),
                n_with,
                runs.len()
            );
            BreakdownBucket {
                name,
                ms: {
                    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    median_f64(&values)
                },
                fraction: 0.0,
                measured,
                evidence,
            }
        })
        .collect();
    out.window_ms = {
        let mut v: Vec<f64> = runs.iter().map(|r| r.window_ms).collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        median_f64(&v)
    };
    out.net_fetch_ms = {
        let mut v: Vec<f64> = runs.iter().map(|r| r.net_fetch_ms).collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        median_f64(&v)
    };
    for bucket in &mut out.buckets {
        bucket.fraction = pct(bucket.ms, out.window_ms);
    }
    // The buckets are medianed independently, so the four measured ones can
    // sum past the median window (a median-of-sums is not a sum-of-medians).
    // Re-apply the same per-run caps in the same order, so the reported
    // median row tiles exactly like every individual run does.
    let med = |name: &str| out.bucket(name).map(|b| b.ms).unwrap_or(0.0);
    let budget_for_network = (out.window_ms - med("js-cpu") - med("rust-callback-cpu")).max(0.0);
    let network_med = med("network-blocking");
    if let Some(net) = out.buckets.iter_mut().find(|b| b.name == "network-blocking") {
        net.ms = net.ms.min(budget_for_network);
        net.fraction = pct(net.ms, out.window_ms);
    }
    let budget_for_timer = (budget_for_network - network_med).max(0.0);
    if let Some(timer) = out.buckets.iter_mut().find(|b| b.name == "timer-wait") {
        timer.ms = timer.ms.min(budget_for_timer);
        timer.fraction = pct(timer.ms, out.window_ms);
    }
    let others: f64 = out
        .buckets
        .iter()
        .filter(|b| b.name != "lock-contention")
        .map(|b| b.ms)
        .sum();
    if let Some(residual) = out.buckets.iter_mut().find(|b| b.name == "lock-contention") {
        residual.ms = (out.window_ms - others).max(0.0);
        residual.fraction = pct(residual.ms, out.window_ms);
        residual.evidence = format!(
            "INFERRED: median-window residual after {:.1} ms of measured buckets (the [perf]/[net] fetches and the timer/poll layers) is removed",
            others
        );
    }
    Some(out)
}

/// JSON view of one breakdown, for the wave-over-wave record.
pub fn breakdown_json(b: &JsBreakdown) -> Value {
    json!({
        "wave": "KYVELIX-W342A",
        "kind": "kyvelix-js-window-breakdown",
        "window": {
            "from_ms": b.from_ms,
            "to_ms": b.to_ms,
            "wall_ms": b.window_ms,
            "tracer_sample_interval_ms": b.sample_interval_ms,
        },
        "net_fetch_ms": b.net_fetch_ms,
        "net_requests": b.net_requests,
        "buckets": b.buckets.iter().map(|x| json!({
            "name": x.name,
            "ms": x.ms,
            "fraction": x.fraction,
            "measured": x.measured,
            "evidence": x.evidence,
        })).collect::<Vec<_>>(),
    })
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn span(layer: &'static str, from: f64, to: f64, cpu: Option<f64>, class: OverheadClass) -> LayerSpan {
        LayerSpan {
            layer,
            from_ms: from,
            to_ms: to,
            cpu_ms: cpu,
            class,
        }
    }

    /// The HN shape W338A actually MEASURED (run 1: window 2361.1 ms): the
    /// js-labelled interval is 2159.5 ms of `js:inlineScriptLoad` + 201.3 ms
    /// of `js:dclPump` + 0.2 ms of script exec, of which only 325.4 ms is
    /// tracer CPU — the two subresource fetches (1949 ms) are FOLDED into the
    /// js layer by the engine's own commit accounting (its
    /// `net:subresourceFetch` span is zero-width while the commit line still
    /// accounts 2 fetches / 1949 ms).
    fn hn_like() -> Vec<LayerSpan> {
        vec![
            span(
                "net:documentFetch",
                50.0,
                1084.3,
                Some(270.0),
                OverheadClass::NetworkWait,
            ),
            span(
                "js:inlineScriptLoad",
                1084.4,
                3243.9,
                Some(70.0),
                OverheadClass::JsEngineCpu,
            ),
            span(
                "js:scriptExec",
                3243.9,
                3244.1,
                Some(0.0),
                OverheadClass::JsEngineCpu,
            ),
            span(
                "js:dclPump",
                3244.1,
                3445.4,
                Some(255.4),
                OverheadClass::JsEngineCpu,
            ),
            span(
                "rust:iframeRegister",
                3445.4,
                3452.2,
                Some(14.6),
                OverheadClass::LifecycleWait,
            ),
            span(
                "rust:loadEventTail",
                3452.2,
                3452.4,
                Some(0.0),
                OverheadClass::LifecycleWait,
            ),
            span(
                "rust:commitTail",
                3452.4,
                3452.5,
                Some(0.1),
                OverheadClass::RustCpu,
            ),
            span(
                "engineBoot",
                0.0,
                50.0,
                Some(0.0),
                OverheadClass::RustCpu,
            ),
        ]
    }

    /// The `[perf] commit` line for the same run: 2 fetches / 1949 ms.
    fn hn_commit() -> PerfCommit {
        PerfCommit {
            url: "https://news.ycombinator.com/".to_string(),
            html_bytes: 32_623,
            total_ms: 2370.3,
            marks: vec![
                ("parse".to_string(), 2.0, 100.0),
                ("prejs".to_string(), 2.6, 100.0),
                ("js_load".to_string(), 400.0, 100.0),
                ("fetched".to_string(), 400.0, 100.0),
                ("scripts".to_string(), 3244.1, 100.0),
                ("dcl".to_string(), 3445.4, 100.0),
            ],
            net_fetches: 2,
            net_ms: 1949,
        }
    }

    #[test]
    fn js_window_is_the_union_of_js_labelled_spans() {
        let (from, to) = js_window(&hn_like()).expect("a js window");
        // js spans: 1084.4–3243.9, 3243.9–3244.1 and 3244.1–3445.4, so the
        // union is 1084.4–3445.4 = 2361.0 ms.
        assert_eq!(from, 1084.4);
        assert_eq!(to, 3445.4);
        // A run with no JS-engine layer has no window at all.
        let no_js = vec![span(
            "net:documentFetch",
            0.0,
            10.0,
            Some(1.0),
            OverheadClass::NetworkWait,
        )];
        assert!(js_window(&no_js).is_none());
    }

    #[test]
    fn overlap_and_width_are_symmetric_and_clamped() {
        let s = span("js:dclPump", 10.0, 30.0, None, OverheadClass::JsEngineCpu);
        assert_eq!(s.width_ms(), 20.0);
        assert_eq!(s.overlap_ms(0.0, 15.0), 5.0);
        assert_eq!(s.overlap_ms(25.0, 40.0), 5.0);
        assert_eq!(s.overlap_ms(0.0, 10.0), 0.0);
        assert_eq!(s.overlap_ms(40.0, 50.0), 0.0);
        // A backwards window is clamped, not negative.
        assert_eq!(s.overlap_ms(50.0, 40.0), 0.0);
    }

    #[test]
    fn breakdown_partitions_the_window_without_double_counting() {
        let spans = hn_like();
        let commit = hn_commit();
        let breakdown = breakdown_js_window(
            &spans,
            &[1037.0, 1030.0],
            1,
            Some(&commit),
            js_window(&spans),
            0.0005,
        );
        // The window is 2361.0 ms (1084.4–3445.4) — the measured HN interval.
        assert!((breakdown.window_ms - 2361.0).abs() < 0.05);
        // JS CPU: the tracer delta of the three js spans (70 + 0 + 255.4).
        assert!((breakdown.bucket("js-cpu").unwrap().ms - 325.4).abs() < 1e-9);
        // Network blocking: the commit's own 2 fetches / 1949 ms, which the
        // zero-width `net:subresourceFetch` span proves is inside the window.
        assert_eq!(breakdown.bucket("network-blocking").unwrap().ms, 1949.0);
        // Timer wait: dclPump's CPU (255.4) already exceeds its wall (201.3),
        // so its idle wall clamps to 0; nothing else overlaps.
        assert_eq!(breakdown.bucket("timer-wait").unwrap().ms, 0.0);
        // Residual (lock contention) is what the others leave:
        // 2361.0 − 325.4 − 1949 = 86.6 ms.
        assert!(
            (breakdown.bucket("lock-contention").unwrap().ms - 86.6).abs() < 0.05,
            "{}",
            breakdown.bucket("lock-contention").unwrap().ms
        );
        // The buckets must tile the window exactly.
        let tiled: f64 = breakdown.buckets.iter().map(|b| b.ms).sum();
        assert!(
            (tiled - breakdown.window_ms).abs() < 0.05,
            "buckets must tile the window: {:.3} vs {:.3}",
            tiled,
            breakdown.window_ms
        );
        // Only the residual is inferred.
        assert!(breakdown.bucket("js-cpu").unwrap().measured);
        assert!(!breakdown.bucket("lock-contention").unwrap().measured);
        // The `[net]` durations are corroboration, not arithmetic input.
        assert_eq!(breakdown.net_fetch_ms, 2067.0);
    }

    #[test]
    fn a_zero_fetch_window_has_no_network_bucket() {
        // When the commit accounts no fetch time and no NetworkWait span
        // overlaps, the window is CPU + timers + residual only.
        let spans = hn_like();
        let mut commit = hn_commit();
        commit.net_ms = 0;
        commit.net_fetches = 0;
        let b = breakdown_js_window(&spans, &[], 0, Some(&commit), js_window(&spans), 0.0005);
        assert_eq!(b.bucket("network-blocking").unwrap().ms, 0.0);
        // 2361.0 = 325.4 cpu + 2035.6 residual.
        assert!(
            (b.bucket("lock-contention").unwrap().ms - 2035.6).abs() < 0.05,
            "{}",
            b.bucket("lock-contention").unwrap().ms
        );
    }

    #[test]
    fn a_segmented_fetch_span_is_used_over_the_commit_total() {
        // When the engine DID segment the fetch out (a real
        // `net:subresourceFetch` span), that wall is the network figure and
        // the commit total is not added on top of it.
        let mut spans = hn_like();
        spans.push(span(
            "net:subresourceFetch",
            1200.0,
            3000.0,
            Some(0.0),
            OverheadClass::NetworkWait,
        ));
        // The zero-width fixture span is replaced by the segmented one.
        spans.retain(|s| !(s.layer == "net:subresourceFetch" && s.to_ms <= 0.0));
        let commit = hn_commit();
        let b = breakdown_js_window(&spans, &[1000.0], 1, Some(&commit), js_window(&spans), 0.0005);
        // 1800 ms of fetch wall inside the window (1200–3000 ∩ 1084.4–3445.4).
        assert!((b.bucket("network-blocking").unwrap().ms - 1800.0).abs() < 0.05);
    }

    #[test]
    fn breakdown_of_an_all_cpu_window_has_no_residual() {
        let spans = vec![span(
            "js:scriptExec",
            10.0,
            20.0,
            Some(10.0),
            OverheadClass::JsEngineCpu,
        )];
        let b = breakdown_js_window(&spans, &[], 0, None, js_window(&spans), 0.0005);
        assert_eq!(b.bucket("js-cpu").unwrap().ms, 10.0);
        assert_eq!(b.bucket("lock-contention").unwrap().ms, 0.0);
        assert_eq!(b.bucket("network-blocking").unwrap().ms, 0.0);
    }

    #[test]
    fn breakdown_without_a_js_window_is_empty_not_zeroed() {
        let b = breakdown_js_window(&[], &[], 0, None, None, 0.0005);
        assert_eq!(b.window_ms, 0.0);
        assert!(b.buckets.is_empty());
        assert!(b.bucket("js-cpu").is_none());
    }

    #[test]
    fn an_unmeasurable_cpu_window_never_invents_cpu() {
        // `cpu_ms: None` = no tracer sample covers the span (the W338A rule:
        // never a guessed 0 CPU).
        let spans = vec![span(
            "js:scriptExec",
            10.0,
            30.0,
            None,
            OverheadClass::JsEngineCpu,
        )];
        let b = breakdown_js_window(&spans, &[], 0, None, js_window(&spans), 0.0005);
        assert_eq!(b.bucket("js-cpu").unwrap().ms, 0.0);
        // The whole window is unexplained idle, which is honest.
        assert_eq!(b.bucket("lock-contention").unwrap().ms, 20.0);
        assert!(b.bucket("js-cpu").unwrap().measured);
    }

    #[test]
    fn prorating_a_rust_span_by_its_overlap() {
        // rust:hostCallback is 100–120 with 20 ms of CPU; the window
        // [110, 130] overlaps 10 ms of it, so the tracer CPU attributed is
        // prorated: 20 × (10/20) = 10 ms.
        let spans = vec![
            span("rust:hostCallback", 100.0, 120.0, Some(20.0), OverheadClass::RustCpu),
            span("engineBoot", 0.0, 100.0, Some(5.0), OverheadClass::RustCpu),
        ];
        let cpu = cpu_in_window(&spans, 110.0, 130.0, OverheadClass::RustCpu);
        assert!((cpu - 10.0).abs() < 1e-9, "{}", cpu);
        // A disjoint window contributes nothing rather than a negative.
        assert_eq!(cpu_in_window(&spans, 200.0, 300.0, OverheadClass::RustCpu), 0.0);
    }

    #[test]
    fn table_reports_share_and_basis_per_bucket() {
        let spans = hn_like();
        let b = breakdown_js_window(&spans, &[50.0], 1, None, js_window(&spans), 0.0005);
        let table = render_breakdown_table(&b);
        assert!(table.contains("js-cpu"), "{}", table);
        assert!(table.contains("lock-contention"), "{}", table);
        assert!(table.contains("inferred"), "{}", table);
        assert!(table.contains("measured"), "{}", table);
        assert!(table.contains("TOTAL"), "{}", table);
        assert!(table.contains("tiled"), "{}", table);
    }

    #[test]
    fn median_breakdown_keeps_every_bucket_and_takes_the_median() {
        let mut runs = Vec::new();
        for cpu in [10.0, 20.0, 100.0] {
            let spans = vec![span(
                "js:scriptExec",
                0.0,
                20.0,
                Some(cpu),
                OverheadClass::JsEngineCpu,
            )];
            runs.push(breakdown_js_window(&spans, &[], 0, None, Some((0.0, 20.0)), 0.0005));
        }
        let med = median_breakdown(&runs).expect("median");
        assert_eq!(med.bucket("js-cpu").unwrap().ms, 20.0);
        assert_eq!(med.buckets.len(), 5);
        assert_eq!(med.window_ms, 20.0);
        assert!(median_breakdown(&[]).is_none());
    }

    #[test]
    fn json_keeps_the_five_buckets_with_their_basis() {
        let spans = hn_like();
        let b = breakdown_js_window(&spans, &[10.0], 2, None, js_window(&spans), 0.0005);
        let doc = breakdown_json(&b);
        let buckets = doc["buckets"].as_array().expect("buckets");
        assert_eq!(buckets.len(), 5);
        assert_eq!(doc["wave"], "KYVELIX-W342A");
        assert!(buckets
            .iter()
            .any(|x| x["name"] == "lock-contention" && x["measured"] == false));
    }
}