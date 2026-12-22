//! KYVELIX-W470A — opt-in QuickJS per-job CPU attribution.
//!
//! Diagnostic only: enabled by `KYVELIX_QJS_PROFILE=1`. When off every hook
//! is a single `OnceLock` bool load (no allocation, no clock read). When on,
//! a background thread prints cumulative counters every 500 ms to stderr
//! with the `[W470A-QJS]` prefix. Never changes engine behavior.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

static ENABLED: OnceLock<bool> = OnceLock::new();

pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| {
        let on = match std::env::var_os("KYVELIX_QJS_PROFILE") {
            Some(v) => {
                let s = v.to_string_lossy();
                !(s.is_empty() || s == "0" || s.eq_ignore_ascii_case("false"))
            }
            None => false,
        };
        if on {
            let _ = std::thread::Builder::new()
                .name("qjs-profile".into())
                .spawn(|| loop {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    print_line();
                });
        }
        on
    })
}

pub fn start() -> Option<Instant> {
    if enabled() {
        Some(Instant::now())
    } else {
        None
    }
}

pub fn add(counter: &AtomicU64, t: Option<Instant>) {
    if let Some(t) = t {
        counter.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

pub fn inc(counter: &AtomicU64) {
    if enabled() {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn add_n(counter: &AtomicU64, n: u64) {
    if enabled() {
        counter.fetch_add(n, Ordering::Relaxed);
    }
}

pub static HOST_CALLS: AtomicU64 = AtomicU64::new(0);
pub static HOST_NS: AtomicU64 = AtomicU64::new(0);
pub static HOST_JSON_NS: AtomicU64 = AtomicU64::new(0);
pub static HOST_ARGS_NS: AtomicU64 = AtomicU64::new(0);
pub static EVAL_CALLS: AtomicU64 = AtomicU64::new(0);
pub static EVAL_NS: AtomicU64 = AtomicU64::new(0);
pub static EVAL_ENTRY_NS: AtomicU64 = AtomicU64::new(0);
pub static EVAL_BYTES: AtomicU64 = AtomicU64::new(0);
pub static EVAL_CACHED_CALLS: AtomicU64 = AtomicU64::new(0);
pub static EVAL_CACHED_NS: AtomicU64 = AtomicU64::new(0);
pub static EVAL_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
pub static EVAL_CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
pub static JOBS_CALLS: AtomicU64 = AtomicU64::new(0);
pub static JOBS_NS: AtomicU64 = AtomicU64::new(0);
pub static JOBS_EXECUTED: AtomicU64 = AtomicU64::new(0);
pub static GC_CALLS: AtomicU64 = AtomicU64::new(0);
pub static GC_NS: AtomicU64 = AtomicU64::new(0);
pub static DROP_GC_CALLS: AtomicU64 = AtomicU64::new(0);
pub static DROP_GC_NS: AtomicU64 = AtomicU64::new(0);
pub static PRELUDE_CALLS: AtomicU64 = AtomicU64::new(0);
pub static PRELUDE_NS: AtomicU64 = AtomicU64::new(0);
pub static TO_JSON_CALLS: AtomicU64 = AtomicU64::new(0);
pub static TO_JSON_NS: AtomicU64 = AtomicU64::new(0);
pub static REMOTE_CALLS: AtomicU64 = AtomicU64::new(0);
pub static REMOTE_NS: AtomicU64 = AtomicU64::new(0);
pub static REGISTER_CALLS: AtomicU64 = AtomicU64::new(0);
pub static REGISTER_NS: AtomicU64 = AtomicU64::new(0);
pub static CTX_NEW_CALLS: AtomicU64 = AtomicU64::new(0);
pub static CTX_NEW_NS: AtomicU64 = AtomicU64::new(0);
pub static EXC_CALLS: AtomicU64 = AtomicU64::new(0);
pub static EXC_NS: AtomicU64 = AtomicU64::new(0);
pub static GC_BEFORE_BYTES: AtomicU64 = AtomicU64::new(0);
pub static GC_AFTER_BYTES: AtomicU64 = AtomicU64::new(0);
pub static GC_SKIPS: AtomicU64 = AtomicU64::new(0);

use std::collections::HashMap;
use std::sync::Mutex;

fn host_stats() -> &'static Mutex<HashMap<String, (u64, u64)>> {
    static S: OnceLock<Mutex<HashMap<String, (u64, u64)>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn eval_stats() -> &'static Mutex<HashMap<String, (u64, u64, u64)>> {
    static S: OnceLock<Mutex<HashMap<String, (u64, u64, u64)>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// KYVELIX-W495A: per-filename eval attribution (count, ns, bytes).
pub fn eval_record(filename: &str, ns: u64, bytes: u64) {
    if !enabled() {
        return;
    }
    if let Ok(mut g) = eval_stats().lock() {
        let e = g.entry(filename.to_string()).or_insert((0, 0, 0));
        e.0 += 1;
        e.1 += ns;
        e.2 += bytes;
    }
}

pub fn host_record(name: &str, ns: u64) {
    if !enabled() {
        return;
    }
    if let Ok(mut g) = host_stats().lock() {
        let e = g.entry(name.to_string()).or_insert((0, 0));
        e.0 += 1;
        e.1 += ns;
    }
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

fn print_line() {
    let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
    let line = format!(
        "[W470A-QJS] host calls={} ms={:.1} json={:.1} args={:.1} | eval calls={} ms={:.1} entry={:.1} bytes={} | cached calls={} ms={:.1} hits={} misses={} | jobs calls={} ms={:.1} executed={} | gc calls={} ms={:.1} drop calls={} ms={:.1} | prelude calls={} ms={:.1} | to_json calls={} ms={:.1} | remote calls={} ms={:.1} | reg calls={} ms={:.1} | ctxnew calls={} ms={:.1} | exc calls={} ms={:.1}",
        g(&HOST_CALLS), ms(g(&HOST_NS)), ms(g(&HOST_JSON_NS)), ms(g(&HOST_ARGS_NS)),
        g(&EVAL_CALLS), ms(g(&EVAL_NS)), ms(g(&EVAL_ENTRY_NS)), g(&EVAL_BYTES),
        g(&EVAL_CACHED_CALLS), ms(g(&EVAL_CACHED_NS)),
        g(&EVAL_CACHE_HITS), g(&EVAL_CACHE_MISSES),
        g(&JOBS_CALLS), ms(g(&JOBS_NS)), g(&JOBS_EXECUTED),
        g(&GC_CALLS), ms(g(&GC_NS)), g(&DROP_GC_CALLS), ms(g(&DROP_GC_NS)),
        g(&PRELUDE_CALLS), ms(g(&PRELUDE_NS)),
        g(&TO_JSON_CALLS), ms(g(&TO_JSON_NS)),
        g(&REMOTE_CALLS), ms(g(&REMOTE_NS)),
        g(&REGISTER_CALLS), ms(g(&REGISTER_NS)),
        g(&CTX_NEW_CALLS), ms(g(&CTX_NEW_NS)),
        g(&EXC_CALLS), ms(g(&EXC_NS)),
    );
    let line = format!(
        "{line} | gcbytes before={} after={} freed={} skips={}",
        g(&GC_BEFORE_BYTES),
        g(&GC_AFTER_BYTES),
        g(&GC_BEFORE_BYTES).saturating_sub(g(&GC_AFTER_BYTES)),
        g(&GC_SKIPS),
    );
    let mut top = String::new();
    if let Ok(guard) = host_stats().lock() {
        let mut v: Vec<(&String, &(u64, u64))> = guard.iter().collect();
        v.sort_by(|a, b| b.1 .1.cmp(&a.1 .1));
        for (name, (calls, ns)) in v.into_iter().take(8) {
            top.push_str(&format!(" {}={}c/{:.1}ms", name, calls, ms(*ns)));
        }
    }
    let line = format!("{line} | top:{top}");
    let mut etop = String::new();
    if let Ok(guard) = eval_stats().lock() {
        let mut v: Vec<(&String, &(u64, u64, u64))> = guard.iter().collect();
        v.sort_by(|a, b| b.1 .1.cmp(&a.1 .1));
        for (name, (calls, ns, bytes)) in v.into_iter().take(12) {
            etop.push_str(&format!(" {}={}c/{:.1}ms/{}B", name, calls, ms(*ns), bytes));
        }
    }
    let line = format!("{line} | evaltop:{etop}");
    eprintln!("{line}");
    if let Some(path) = std::env::var_os("KYVELIX_QJS_PROFILE_OUT") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
    }
}
