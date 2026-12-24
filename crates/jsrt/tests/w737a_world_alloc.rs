//! KYVELIX-W737A — a QuickJS world owns its pages and returns them wholesale.
//!
//! W695A/W697A measured the closed-tab retention P0: 200 sequential
//! create → navigate → close cycles climbed linearly (~1.2 MB/cycle,
//! 261.1 MB at 200) with no plateau, because every world allocated through the
//! process-wide glibc allocator and a freed non-main arena never gives its
//! space back (`malloc_trim(0)` returned 0.07 MB of a 117 MB gap).
//!
//! `src/world_alloc.rs` routes a world's whole JS heap through
//! `JS_NewRuntime2(JSMallocFunctions)` over private `mmap` slabs, unmapped in
//! one pass when the runtime dies. This test proves the wiring and the
//! release — the properties that make the JS half of the retention
//! deterministic:
//!
//! 1. while a world is alive its allocator has real pages mapped;
//! 2. dropping the world returns the process-wide mapped counter to exactly
//!    its pre-world value, cycle after cycle.
//!
//! The allocator is **opt-in** (`KYVELIX_QJS_WORLD_ALLOC=1`) because W737A
//! measured that the residual closed-tab retention is host-side, not JS-side
//! (see the module docs in `world_alloc.rs`). This test enables it for its own
//! process, so the path stays covered by CI either way. It is the only test in
//! this binary, so setting the variable before the first runtime is race-free.
#![cfg(unix)]

use jsrt::world_alloc::{enabled, live_bytes_total};

const CYCLES: usize = 20;

#[test]
fn w737a_world_pages_are_returned_each_cycle() {
    // `enabled()` caches on first call; set the switch before anything reads
    // it (this binary has a single test, so no other thread races here).
    std::env::set_var("KYVELIX_QJS_WORLD_ALLOC", "1");
    assert!(enabled(), "W737A: per-world allocator did not enable");

    let base = live_bytes_total();
    let mut peaks = Vec::with_capacity(CYCLES);
    for cycle in 0..CYCLES {
        let rt = jsrt::Runtime::new().expect("runtime");
        let mut ctx = rt.new_context().expect("context");
        let out = ctx.eval(
            "var a=[];for(var i=0;i<2000;i++){a.push({i:i,s:'x'+i});}a.length",
            "w737a-world.js",
        );
        assert!(out.result.is_ok(), "cycle {cycle}: eval failed");

        let mapped = rt.world_alloc_bytes();
        assert!(
            mapped > 0,
            "cycle {cycle}: world allocator not wired (0 bytes mapped)"
        );
        assert!(
            mapped >= 64 * 1024 && mapped <= 16 * 1024 * 1024,
            "cycle {cycle}: implausible world footprint {mapped} B"
        );
        peaks.push(mapped);

        drop(ctx);
        drop(rt);
        assert_eq!(
            live_bytes_total(),
            base,
            "cycle {cycle}: world pages were not returned at teardown"
        );
    }
    // Every world released in full ⇒ the footprint is flat across cycles
    // instead of accumulating (the W695A/W697A linear-growth signature).
    let first = peaks.first().copied().unwrap_or(0);
    let last = peaks.last().copied().unwrap_or(0);
    assert_eq!(
        live_bytes_total(),
        base,
        "mapped bytes leaked across {CYCLES} cycles"
    );
    eprintln!(
        "w737a: {CYCLES} worlds, first {first} B / last {last} B, mapped total back to {base} B"
    );
}
