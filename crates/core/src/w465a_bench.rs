//! KYVELIX-W465A — core primitive benchmarks at 100-tab scraping scale.
//!
//! Run with:
//!   cargo test -p core w465a -- --ignored --nocapture --test-threads=1
//!
//! Measures TimerWheel (100k timers across 100 tabs), EventBus (100k events),
//! tab create/close cycles and per-tab broadcast channel sends. Reports wall
//! ns/op and process CPU ms (CLOCK_PROCESS_CPUTIME_ID, all threads).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::browser::ContextOpts;
use crate::coldpool::{ColdPool, ColdPoolImpl};
use crate::context::{BrowserContextImpl, BrowserCtx, ContextId};
use crate::event_bus::{EventBus, Subscription, TabEvent as BusTabEvent, Topic};
use crate::scheduler::Scheduler;
use crate::tab::{TabId, TabImpl, TabOpts};
use crate::timer_wheel::TimerWheel;

fn cpu_ms() -> f64 {
    let ts = nix::time::clock_gettime(nix::time::ClockId::CLOCK_PROCESS_CPUTIME_ID)
        .expect("clock_gettime");
    ts.tv_sec() as f64 * 1000.0 + ts.tv_nsec() as f64 / 1_000_000.0
}

fn thread_cpu_ms() -> f64 {
    let ts = nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID)
        .expect("clock_gettime");
    ts.tv_sec() as f64 * 1000.0 + ts.tv_nsec() as f64 / 1_000_000.0
}

fn ns_per(total_ns: u128, count: usize) -> f64 {
    total_ns as f64 / count as f64
}

struct TabEvents;
impl Topic for TabEvents {
    type Event = BusTabEvent;
}

fn context() -> BrowserContextImpl {
    let scheduler = Arc::new(Scheduler::new().unwrap());
    let event_bus = Arc::new(EventBus::new());
    let cold_pool: Arc<dyn ColdPool> = Arc::new(ColdPoolImpl::new(0).unwrap());
    futures::executor::block_on(BrowserContextImpl::new(
        ContextId::new(),
        ContextOpts {
            proxy: None,
            persona: None,
            storage_dir: None,
            offline: false,
            java_script_enabled: true,
            accept_insecure_certs: false,
        },
        scheduler,
        event_bus,
        cold_pool,
    ))
    .unwrap()
}

/// 100k timers spread across 100 per-tab wheels (1000 each): schedule, cancel,
/// and fire (all due on one tick). Reports wall ns/op and CPU ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "W465A benchmark (run with --ignored --nocapture)"]
async fn w465a_timer_wheel_100k_across_100_tabs() {
    const TABS: usize = 100;
    const PER_TAB: usize = 1_000;
    const N: usize = TABS * PER_TAB;

    // --- schedule + cancel (far future, no firing) ---
    let wheels: Vec<TimerWheel> = (0..TABS).map(|_| TimerWheel::new()).collect();
    let mut handles = Vec::with_capacity(N);
    let c0 = cpu_ms();
    let tc0 = thread_cpu_ms();
    let t0 = Instant::now();
    for w in &wheels {
        for _ in 0..PER_TAB {
            handles.push(w.schedule(Duration::from_secs(3600), Box::new(|| {})));
        }
    }
    let sched_ns = t0.elapsed().as_nanos();
    let sched_cpu = cpu_ms() - c0;
    let sched_tcpu = thread_cpu_ms() - tc0;

    let c0 = cpu_ms();
    let tc0 = thread_cpu_ms();
    let t0 = Instant::now();
    let mut idx = 0usize;
    for w in &wheels {
        for _ in 0..PER_TAB {
            assert!(w.cancel(handles[idx]).await);
            idx += 1;
        }
    }
    let cancel_ns = t0.elapsed().as_nanos();
    let cancel_cpu = cpu_ms() - c0;
    let cancel_tcpu = thread_cpu_ms() - tc0;
    assert!(wheels.iter().all(|w| w.is_empty()));

    // --- fire: 100k timers all due on one tick ---
    let wheels: Vec<Arc<TimerWheel>> = (0..TABS).map(|_| Arc::new(TimerWheel::new())).collect();
    let fired = Arc::new(AtomicUsize::new(0));
    let first = Arc::new(AtomicU64::new(u64::MAX));
    let last = Arc::new(AtomicU64::new(0));
    let t_base = Instant::now();
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for w in &wheels {
        for _ in 0..PER_TAB {
            let fired = fired.clone();
            let first = first.clone();
            let last = last.clone();
            w.schedule(Duration::from_millis(500), Box::new(move || {
                fired.fetch_add(1, Ordering::Relaxed);
                let e = t_base.elapsed().as_nanos() as u64;
                first.fetch_min(e, Ordering::Relaxed);
                last.fetch_max(e, Ordering::Relaxed);
            }));
        }
    }
    let fire_sched_ns = t0.elapsed().as_nanos();
    let fire_sched_cpu = cpu_ms() - c0;
    let wait0 = Instant::now();
    while fired.load(Ordering::Relaxed) < N {
        assert!(wait0.elapsed() < Duration::from_secs(20), "all timers must fire");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let fire_wait_ns = wait0.elapsed().as_nanos();
    let fire_cpu = cpu_ms() - c0;
    let fire_only_cpu = fire_cpu - fire_sched_cpu;
    let spread = last.load(Ordering::Relaxed).saturating_sub(first.load(Ordering::Relaxed));
    assert!(wheels.iter().all(|w| w.is_empty()));

    println!(
        "w465a timer_wheel 100k/100tabs: schedule={:.1}ns/op ({:.1}ms cpu/{:.1}ms thr) cancel={:.1}ns/op ({:.1}ms cpu/{:.1}ms thr) \
         fire_sched={:.1}ns/op ({:.1}ms cpu) fire_wait={:.1}ms fire_only={:.1}ms cpu ({:.1}ns/timer) spread={:.2}ms",
        ns_per(sched_ns, N),
        sched_cpu,
        sched_tcpu,
        ns_per(cancel_ns, N),
        cancel_cpu,
        cancel_tcpu,
        ns_per(fire_sched_ns, N),
        fire_sched_cpu,
        fire_wait_ns as f64 / 1e6,
        fire_only_cpu,
        fire_only_cpu * 1e6 / N as f64,
        spread as f64 / 1e6,
    );
}

/// Worst-case shard contention: 100k timers on a single wheel.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "W465A benchmark (run with --ignored --nocapture)"]
async fn w465a_timer_wheel_single_wheel_100k() {
    const N: usize = 100_000;
    let wheel = TimerWheel::new();
    let mut handles = Vec::with_capacity(N);
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for _ in 0..N {
        handles.push(wheel.schedule(Duration::from_secs(3600), Box::new(|| {})));
    }
    let sched_ns = t0.elapsed().as_nanos();
    let sched_cpu = cpu_ms() - c0;

    let c0 = cpu_ms();
    let t0 = Instant::now();
    for h in handles {
        assert!(wheel.cancel(h).await);
    }
    let cancel_ns = t0.elapsed().as_nanos();
    let cancel_cpu = cpu_ms() - c0;
    assert!(wheel.is_empty());

    // Fire 100k on one wheel.
    let wheel = Arc::new(TimerWheel::new());
    let fired = Arc::new(AtomicUsize::new(0));
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for _ in 0..N {
        let fired = fired.clone();
        wheel.schedule(Duration::from_millis(500), Box::new(move || {
            fired.fetch_add(1, Ordering::Relaxed);
        }));
    }
    let fire_sched_ns = t0.elapsed().as_nanos();
    let fire_sched_cpu = cpu_ms() - c0;
    let wait0 = Instant::now();
    while fired.load(Ordering::Relaxed) < N {
        assert!(wait0.elapsed() < Duration::from_secs(20), "all timers must fire");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let fire_wait_ns = wait0.elapsed().as_nanos();
    let fire_cpu = cpu_ms() - c0;
    let fire_only_cpu = fire_cpu - fire_sched_cpu;
    assert!(wheel.is_empty());

    println!(
        "w465a timer_wheel single 100k: schedule={:.1}ns/op ({:.1}ms cpu) cancel={:.1}ns/op ({:.1}ms cpu) \
         fire_sched={:.1}ns/op ({:.1}ms cpu) fire_wait={:.1}ms fire_only={:.1}ms cpu ({:.1}ns/timer)",
        ns_per(sched_ns, N),
        sched_cpu,
        ns_per(cancel_ns, N),
        cancel_cpu,
        ns_per(fire_sched_ns, N),
        fire_sched_cpu,
        fire_wait_ns as f64 / 1e6,
        fire_only_cpu,
        fire_only_cpu * 1e6 / N as f64,
    );
}

/// EventBus: 100k publishes in the shapes a 100-tab scrape produces.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "W465A benchmark (run with --ignored --nocapture)"]
async fn w465a_event_bus_100k() {
    const N: usize = 100_000;

    // (a) no subscribers (topic absent)
    let idle = EventBus::new();
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for _ in 0..N {
        idle.publish::<TabEvents>(BusTabEvent::Crashed(TabId::new()));
    }
    let idle_ns = t0.elapsed().as_nanos();
    let idle_cpu = cpu_ms() - c0;

    // (b) one subscriber, drained every event
    let one = EventBus::new();
    let mut one_sub = one.subscribe::<TabEvents>();
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for _ in 0..N {
        one.publish::<TabEvents>(BusTabEvent::Crashed(TabId::new()));
        assert!(one_sub.next().is_some());
    }
    let one_ns = t0.elapsed().as_nanos();
    let one_cpu = cpu_ms() - c0;
    drop(one_sub);

    // (c) 100 subscribers, every event delivered to all 100 (10M deliveries)
    let fleet = EventBus::new();
    let mut subs: Vec<Subscription<BusTabEvent>> =
        (0..100).map(|_| fleet.subscribe::<TabEvents>()).collect();
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for _ in 0..N {
        fleet.publish::<TabEvents>(BusTabEvent::Crashed(TabId::new()));
        for s in subs.iter_mut() {
            assert!(s.next().is_some());
        }
    }
    let fleet_ns = t0.elapsed().as_nanos();
    let fleet_cpu = cpu_ms() - c0;
    drop(subs);

    // (d) subscribe/unsubscribe churn (tab open/close)
    let churn = EventBus::new();
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for _ in 0..N {
        let sub = churn.subscribe::<TabEvents>();
        drop(sub);
    }
    let churn_ns = t0.elapsed().as_nanos();
    let churn_cpu = cpu_ms() - c0;

    // (e) 8-task concurrent publish, 1 subscriber (contention shape)
    let conc = Arc::new(EventBus::new());
    let _conc_sub = conc.subscribe::<TabEvents>();
    let c0 = cpu_ms();
    let t0 = Instant::now();
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let bus = conc.clone();
        tasks.push(tokio::spawn(async move {
            for _ in 0..N / 8 {
                bus.publish::<TabEvents>(BusTabEvent::Crashed(TabId::new()));
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let conc_ns = t0.elapsed().as_nanos();
    let conc_cpu = cpu_ms() - c0;

    println!(
        "w465a event_bus 100k: no_sub={:.1}ns/pub ({:.1}ms cpu) one_sub={:.1}ns/pub ({:.1}ms cpu) \
         fleet100={:.1}ns/pub ({:.1}ms cpu, {:.1}ns/delivery) churn={:.1}ns/cycle ({:.1}ms cpu) \
         conc8={:.1}ns/pub ({:.1}ms cpu)",
        ns_per(idle_ns, N),
        idle_cpu,
        ns_per(one_ns, N),
        one_cpu,
        ns_per(fleet_ns, N),
        fleet_cpu,
        ns_per(fleet_ns, N * 100),
        ns_per(churn_ns, N),
        churn_cpu,
        ns_per(conc_ns, N),
        conc_cpu,
    );
}

/// Tab create/close cycles (100 tabs) and cold-pool acquire/release.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "W465A benchmark (run with --ignored --nocapture)"]
async fn w465a_tab_create_close_cycles() {
    const TABS: usize = 100;
    const ROUNDS: usize = 100;
    let ctx = context();
    // warmup
    for _ in 0..TABS {
        let id = ctx.new_tab(TabOpts::default()).await.unwrap();
        assert!(ctx.close_tab(id).await);
    }
    let c0 = cpu_ms();
    let t0 = Instant::now();
    let mut cycles = 0usize;
    for _ in 0..ROUNDS {
        let mut ids = Vec::with_capacity(TABS);
        for _ in 0..TABS {
            ids.push(ctx.new_tab(TabOpts::default()).await.unwrap());
        }
        for id in ids {
            assert!(ctx.close_tab(id).await);
            cycles += 1;
        }
    }
    let ns = t0.elapsed().as_nanos();
    let cpu = cpu_ms() - c0;
    assert_eq!(ctx.tab_count().await, 0);

    // Cold pool release/acquire: build 10k tabs outside timing, then time
    // releasing all into the pool and acquiring all back out.
    const POOL_CYCLES: usize = 10_000;
    let pool = ColdPoolImpl::new(POOL_CYCLES).unwrap();
    let sched = Arc::new(Scheduler::new().unwrap());
    let bus = Arc::new(EventBus::new());
    let mut tabs = Vec::with_capacity(POOL_CYCLES);
    for _ in 0..POOL_CYCLES {
        tabs.push(Arc::new(
            TabImpl::new(TabId::new(), TabOpts::default(), sched.clone(), bus.clone())
                .await
                .unwrap(),
        ));
    }
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for tab in tabs {
        pool.release(tab).await.unwrap();
    }
    let rel_ns = t0.elapsed().as_nanos();
    let rel_cpu = cpu_ms() - c0;
    assert_eq!(pool.available(), POOL_CYCLES);

    let c0 = cpu_ms();
    let t0 = Instant::now();
    let mut acquired = Vec::with_capacity(POOL_CYCLES);
    for _ in 0..POOL_CYCLES {
        acquired.push(pool.acquire(TabOpts::default()).await.unwrap());
    }
    let acq_ns = t0.elapsed().as_nanos();
    let acq_cpu = cpu_ms() - c0;
    assert_eq!(pool.available(), 0);
    drop(acquired);

    println!(
        "w465a tab cycles: n={cycles} create_close={:.1}ns/cycle ({:.1}ms cpu) \
         coldpool_release={:.1}ns/op ({:.1}ms cpu) coldpool_acquire={:.1}ns/op ({:.1}ms cpu)",
        ns_per(ns, cycles),
        cpu,
        ns_per(rel_ns, POOL_CYCLES),
        rel_cpu,
        ns_per(acq_ns, POOL_CYCLES),
        acq_cpu,
    );
}

/// Per-tab broadcast channel sends (100 channels x 1000 sends = 100k).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "W465A benchmark (run with --ignored --nocapture)"]
async fn w465a_channel_sends_100k() {
    const CHANS: usize = 100;
    const PER_CHAN: usize = 1_000;
    const N: usize = CHANS * PER_CHAN;

    let mut txs = Vec::with_capacity(CHANS);
    let mut rxs = Vec::with_capacity(CHANS);
    for _ in 0..CHANS {
        let (tx, rx) = tokio::sync::broadcast::channel::<BusTabEvent>(64);
        txs.push(tx);
        rxs.push(rx);
    }
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for i in 0..CHANS {
        for _ in 0..PER_CHAN {
            let _ = txs[i].send(BusTabEvent::Crashed(TabId::new()));
            assert!(rxs[i].try_recv().is_ok());
        }
    }
    let send_ns = t0.elapsed().as_nanos();
    let send_cpu = cpu_ms() - c0;

    // send with no receivers (closed/dropped subscriber)
    let mut dead_txs = Vec::with_capacity(CHANS);
    for _ in 0..CHANS {
        let (tx, rx) = tokio::sync::broadcast::channel::<BusTabEvent>(64);
        drop(rx);
        dead_txs.push(tx);
    }
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for i in 0..CHANS {
        for _ in 0..PER_CHAN {
            let _ = dead_txs[i].send(BusTabEvent::Crashed(TabId::new()));
        }
    }
    let dead_ns = t0.elapsed().as_nanos();
    let dead_cpu = cpu_ms() - c0;

    println!(
        "w465a channel sends 100k/100ch: send+recv={:.1}ns/op ({:.1}ms cpu) no_receiver={:.1}ns/op ({:.1}ms cpu)",
        ns_per(send_ns, N),
        send_cpu,
        ns_per(dead_ns, N),
        dead_cpu,
    );
}

/// Component micro-costs for the timer schedule path (ns/op, CPU ms).
#[test]
#[ignore = "W465A benchmark (run with --ignored --nocapture)"]
fn w465a_component_costs() {
    use std::collections::{BinaryHeap, HashMap};
    use std::cmp::Reverse;
    use std::hash::{BuildHasherDefault, Hasher};

    #[derive(Default)]
    struct Fx(u64);
    impl Hasher for Fx {
        fn write(&mut self, bytes: &[u8]) {
            for &b in bytes { self.write_u8(b); }
        }
        fn write_u8(&mut self, i: u8) {
            self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
        fn write_u64(&mut self, i: u64) {
            self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
        fn finish(&self) -> u64 { self.0 }
    }
    type FxMap = HashMap<u64, u64, BuildHasherDefault<Fx>>;

    const N: usize = 1_000_000;
    let epoch = Instant::now();

    let c0 = cpu_ms();
    let t0 = Instant::now();
    for _ in 0..N {
        std::hint::black_box(Instant::now());
    }
    let now_ns = t0.elapsed().as_nanos();
    let now_cpu = cpu_ms() - c0;

    let c0 = cpu_ms();
    let t0 = Instant::now();
    let mut acc = 0u64;
    for _ in 0..N {
        let d = Instant::now();
        acc = acc.wrapping_add(d.saturating_duration_since(epoch).as_nanos() as u64);
    }
    let dur_ns = t0.elapsed().as_nanos();
    let dur_cpu = cpu_ms() - c0;
    std::hint::black_box(acc);

    let a = AtomicU64::new(u64::MAX);
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for i in 0..N {
        a.fetch_min(i as u64, Ordering::AcqRel);
    }
    let fmin_ns = t0.elapsed().as_nanos();
    let fmin_cpu = cpu_ms() - c0;

    let m = parking_lot::Mutex::new(0u64);
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for i in 0..N {
        let mut g = m.lock();
        *g = i as u64;
    }
    let lock_ns = t0.elapsed().as_nanos();
    let lock_cpu = cpu_ms() - c0;

    // HashMap insert/remove at 62 entries per shard (100 wheels x 1000 / 16).
    let mut map: FxMap = HashMap::with_hasher(BuildHasherDefault::default());
    for i in 0..62u64 { map.insert(i, i); }
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for i in 0..N as u64 {
        map.insert(i + 1000, i);
        map.remove(&(i + 1000));
    }
    let map_ns = t0.elapsed().as_nanos();
    let map_cpu = cpu_ms() - c0;

    // BinaryHeap push/pop at 62 entries.
    let mut heap: BinaryHeap<Reverse<(Instant, u64)>> = BinaryHeap::new();
    for i in 0..62u64 { heap.push(Reverse((epoch, i))); }
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for i in 0..N as u64 {
        heap.push(Reverse((epoch, i + 1000)));
        heap.pop();
    }
    let heap_ns = t0.elapsed().as_nanos();
    let heap_cpu = cpu_ms() - c0;

    // Box<dyn FnOnce> coercion + drop.
    let c0 = cpu_ms();
    let t0 = Instant::now();
    for _ in 0..N {
        let b: Box<dyn FnOnce() + Send + Sync> = Box::new(|| {});
        std::hint::black_box(&b);
        drop(b);
    }
    let box_ns = t0.elapsed().as_nanos();
    let box_cpu = cpu_ms() - c0;

    println!(
        "w465a components n={N}: instant_now={:.1}ns ({:.1}ms cpu) dur_since={:.1}ns ({:.1}ms cpu) \
         fetch_min={:.1}ns ({:.1}ms cpu) mutex={:.1}ns ({:.1}ms cpu) map_ins_rem={:.1}ns ({:.1}ms cpu) \
         heap_push_pop={:.1}ns ({:.1}ms cpu) box_fn={:.1}ns ({:.1}ms cpu)",
        ns_per(now_ns, N), now_cpu,
        ns_per(dur_ns, N), dur_cpu,
        ns_per(fmin_ns, N), fmin_cpu,
        ns_per(lock_ns, N), lock_cpu,
        ns_per(map_ns, N), map_cpu,
        ns_per(heap_ns, N), heap_cpu,
        ns_per(box_ns, N), box_cpu,
    );
}
