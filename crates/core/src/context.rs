use std::sync::Arc;
use std::collections::HashMap;
use async_trait::async_trait;
use tokio::sync::RwLock;
use ulid::Ulid;

use crate::tab::{Tab, TabId, TabOpts, CoreError};
use crate::scheduler::Scheduler;
use crate::event_bus::EventBus;
use crate::coldpool::ColdPool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ContextId(pub Ulid);

impl ContextId {
    pub fn new() -> Self {
        Self(Ulid::new())
    }
}

impl Default for ContextId {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
pub trait BrowserCtx: Send + Sync {
    fn id(&self) -> ContextId;
    async fn new_tab(&self, opts: TabOpts) -> Result<TabId, CoreError>;
    fn tabs(&self) -> Vec<TabId>;
}

pub struct BrowserContextImpl {
    id: ContextId,
    tabs: Arc<RwLock<HashMap<TabId, Arc<dyn Tab>>>>,
    // TODO(M3+): wired when context schedules work / emits events
    #[allow(dead_code)]
    scheduler: Arc<Scheduler>,
    #[allow(dead_code)]
    event_bus: Arc<EventBus>,
    cold_pool: Arc<dyn ColdPool>,
}

impl BrowserContextImpl {
    pub async fn new(
        id: ContextId,
        _opts: crate::browser::ContextOpts,
        scheduler: Arc<Scheduler>,
        event_bus: Arc<EventBus>,
        cold_pool: Arc<dyn ColdPool>,
    ) -> Result<Self, CoreError> {
        Ok(Self {
            id,
            tabs: Arc::new(RwLock::new(HashMap::new())),
            scheduler,
            event_bus,
            cold_pool,
        })
    }

    /// Drop a closed tab from the context's tab map.
    ///
    /// `new_tab()` is the only insertion path and nothing else removes
    /// entries, so without this a long-lived browser with tab churn grows the
    /// map — and pins every closed `Arc<dyn Tab>` (tab + frame + renderer +
    /// navigation + session history + broadcast ring) — without bound. The
    /// 100-tab soak's create/close cycles depend on it (KYVELIX-W262A).
    ///
    /// **Intended call site (KYVELIX-W271A): the tab-close path.** Whoever
    /// owns the context must call this once a tab's `close()` has completed —
    /// the owner side, because `Tab::close(self: Arc<Self>)` takes the tab by
    /// `Arc` and carries no back-reference to its context, so the tab cannot
    /// unregister itself. Today that owner is `BrowserImpl` (it holds
    /// `Arc<BrowserContextImpl>` per context); once the CDP layer drives
    /// contexts, the `Target.closeTarget` handler is the call site — after it
    /// has dropped the target's per-tab state (runtime, net/page/stor state,
    /// pinned identity) and alongside the `Target.targetDestroyed` event it
    /// already emits. Calling it twice is harmless: the second call returns
    /// `false`. Returns `true` iff an entry was actually removed.
    pub async fn close_tab(&self, id: TabId) -> bool {
        // KYVELIX-W379A: drop the removed `Arc<dyn Tab>` (and all of its
        // frame/renderer/channel teardown) only after the map write guard is
        // released, so concurrent context callers do not wait on destructors.
        let removed = {
            let mut tabs = self.tabs.write().await;
            tabs.remove(&id)
        };
        removed.is_some()
    }

    /// Number of tabs currently held by this context (soak observability).
    pub async fn tab_count(&self) -> usize {
        self.tabs.read().await.len()
    }
}

#[async_trait]
impl BrowserCtx for BrowserContextImpl {
    fn id(&self) -> ContextId {
        self.id
    }

    async fn new_tab(&self, opts: TabOpts) -> Result<TabId, CoreError> {
        let tab = self.cold_pool.acquire(opts).await?;
        let id = tab.id();
        self.tabs.write().await.insert(id, tab);
        Ok(id)
    }

    fn tabs(&self) -> Vec<TabId> {
        crate::sync_read::read(&self.tabs).keys().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coldpool::ColdPoolImpl;

    fn context() -> BrowserContextImpl {
        let scheduler = Arc::new(Scheduler::new().unwrap());
        let event_bus = Arc::new(EventBus::new());
        // Pool size 0: every acquire() creates a fresh tab, which is what the
        // soak's create/close churn looks like.
        let cold_pool: Arc<dyn ColdPool> = Arc::new(ColdPoolImpl::new(0).unwrap());
        futures::executor::block_on(BrowserContextImpl::new(
            ContextId::new(),
            crate::browser::ContextOpts {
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

    /// KYVELIX-W262A: 100 tabs created and closed must leave the context's
    /// tab map empty (it used to grow without bound).
    #[tokio::test]
    async fn hundred_tab_create_close_cycles_leave_no_entries() {
        const TABS: usize = 100;
        let ctx = context();

        let mut ids = Vec::with_capacity(TABS);
        for _ in 0..TABS {
            let id = ctx.new_tab(TabOpts::default()).await.unwrap();
            ids.push(id);
        }
        assert_eq!(ctx.tab_count().await, TABS);
        assert_eq!(ctx.tabs().len(), TABS);

        for id in ids {
            assert!(ctx.close_tab(id).await, "close_tab must report a live tab");
            assert!(!ctx.close_tab(id).await, "closing twice must report false");
        }
        assert_eq!(ctx.tab_count().await, 0, "closed tabs must not be retained");
        assert!(ctx.tabs().is_empty());
    }

    /// Resident set size in KiB (Linux only; degrades to a no-op elsewhere).
    fn rss_kb() -> Option<usize> {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let resident_pages: usize = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(resident_pages * 4)
    }

    /// KYVELIX-W316A: measure per-tab overhead of 100-tab create/destroy.
    /// Reports baseline/peak/after RSS and per-tab KiB.
    #[tokio::test]
    async fn hundred_tab_create_destroy_per_tab_overhead() {
        const TABS: usize = 100;
        let ctx = context();

        let baseline = rss_kb();

        let mut ids = Vec::with_capacity(TABS);
        for _ in 0..TABS {
            let id = ctx.new_tab(TabOpts::default()).await.unwrap();
            ids.push(id);
        }
        assert_eq!(ctx.tab_count().await, TABS);

        let peak = rss_kb();

        for id in ids {
            assert!(ctx.close_tab(id).await, "close_tab must report a live tab");
        }
        assert_eq!(ctx.tab_count().await, 0, "closed tabs must not be retained");

        let after = rss_kb();

        if let (Some(b), Some(p), Some(a)) = (baseline, peak, after) {
            let total_growth = p.saturating_sub(b);
            let per_tab = total_growth / TABS;
            let retained = a.saturating_sub(b);
            println!(
                "w316a per-tab overhead: baseline={b} KiB peak={p} KiB after={a} KiB \
                 total_growth={total_growth} KiB per_tab={per_tab} KiB retained={retained} KiB"
            );
        }

        assert!(ctx.tabs().is_empty());
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W379A: sustained create -> eval -> close throughput.
    //
    // These are measurements, not gates, so they are `#[ignore]`d and the
    // normal suite still runs the regular contract tests above.
    //   cargo test -p core w379a -- --ignored --nocapture --test-threads=1
    // -----------------------------------------------------------------------

    use crate::frame::EvalOpts;

    /// One scraping cycle: create a tab, evaluate a trivial script on its main
    /// frame, close it, and drop it from the context map. Phase nanos are
    /// accumulated into `phases` (`create`, `eval`, `close`).
    async fn one_cycle(ctx: &BrowserContextImpl, phases: &mut [u128; 3]) {
        let t = std::time::Instant::now();
        let id = ctx.new_tab(TabOpts::default()).await.unwrap();
        phases[0] += t.elapsed().as_nanos();

        let tab = crate::sync_read::read(&ctx.tabs)
            .get(&id)
            .cloned()
            .expect("new_tab must insert the tab");
        let frame = tab.main_frame();
        let t = std::time::Instant::now();
        // The core frame evaluate path is a stub (`Err(NotImplemented)`), but
        // the call still exercises the trait-object dispatch a scraping
        // driver pays per evaluation.
        let _ = frame.evaluate("1+1", EvalOpts::default()).await;
        phases[1] += t.elapsed().as_nanos();

        let t = std::time::Instant::now();
        tab.close().await.unwrap();
        assert!(ctx.close_tab(id).await, "close_tab must remove the tab");
        phases[2] += t.elapsed().as_nanos();
    }

    async fn measure_cycles(
        ctx: &BrowserContextImpl,
        tabs: usize,
        rounds: usize,
    ) -> (f64, f64, f64, f64) {
        for _ in 0..tabs {
            one_cycle(ctx, &mut [0u128; 3]).await;
        }
        let mut phases = [0u128; 3];
        let start = std::time::Instant::now();
        let mut cycles = 0usize;
        for _ in 0..rounds {
            for _ in 0..tabs {
                one_cycle(ctx, &mut phases).await;
                cycles += 1;
            }
        }
        let total = start.elapsed().as_nanos();
        let per_us = |ns: u128| ns as f64 / cycles as f64 / 1_000.0;
        (per_us(total), per_us(phases[0]), per_us(phases[1]), per_us(phases[2]))
    }

    #[tokio::test]
    #[ignore = "W379A throughput measurement (run with --ignored --nocapture)"]
    async fn w379a_tab_create_eval_close_cycles() {
        for &(tabs, rounds) in &[(1usize, 200usize), (10usize, 100usize), (100usize, 30usize)] {
            let ctx = context();
            let (total, create, eval, close) = measure_cycles(&ctx, tabs, rounds).await;
            println!(
                "w379a tabs={tabs} rounds={rounds} per_cycle_us={total:.2} \
                 create_us={create:.2} eval_us={eval:.2} close_us={close:.2}"
            );
            assert_eq!(ctx.tab_count().await, 0, "a cycle must leave no tab behind");
        }
    }

    #[tokio::test]
    #[ignore = "W379A per-tab component costs (run with --ignored --nocapture)"]
    async fn w379a_component_costs() {
        use crate::tab::TabEvent;
        use std::hint::black_box;

        const N: usize = 100_000;

        let t = std::time::Instant::now();
        for _ in 0..N {
            black_box(ulid::Ulid::new());
        }
        let ulid_ns = t.elapsed().as_nanos() as f64 / N as f64;

        let t = std::time::Instant::now();
        for _ in 0..N {
            black_box(url::Url::parse("about:blank").unwrap());
        }
        let url_ns = t.elapsed().as_nanos() as f64 / N as f64;

        let t = std::time::Instant::now();
        for _ in 0..N {
            let (tx, rx) = tokio::sync::broadcast::channel::<TabEvent>(64);
            black_box(&tx);
            black_box(&rx);
        }
        let chan_ns = t.elapsed().as_nanos() as f64 / N as f64;

        let t = std::time::Instant::now();
        for _ in 0..N {
            black_box(std::sync::Arc::new(()));
        }
        let arc_ns = t.elapsed().as_nanos() as f64 / N as f64;

        println!(
            "w379a components ns/op: ulid={ulid_ns:.1} url_about_blank={url_ns:.1} \
             broadcast64_create_drop={chan_ns:.1} arc_alloc_free={arc_ns:.1}"
        );
    }

    /// KYVELIX-W271A: the minimal contract — one `close_tab` removes the
    /// entry and decrements `tab_count`, and the id disappears from `tabs()`.
    #[tokio::test]
    async fn close_tab_removes_entry_and_decrements_tab_count() {
        let ctx = context();

        let a = ctx.new_tab(TabOpts::default()).await.unwrap();
        let b = ctx.new_tab(TabOpts::default()).await.unwrap();
        assert_eq!(ctx.tab_count().await, 2);
        // `tabs()` walks a HashMap, so compare as a set, not a sequence.
        let live = ctx.tabs();
        assert_eq!(live.len(), 2);
        assert!(live.contains(&a) && live.contains(&b));

        assert!(ctx.close_tab(a).await);
        assert_eq!(ctx.tab_count().await, 1, "close_tab must decrement tab_count");
        assert_eq!(ctx.tabs(), vec![b], "the closed id must leave tabs()");

        assert!(!ctx.close_tab(a).await, "an already-removed id reports false");
        assert_eq!(ctx.tab_count().await, 1);
        assert_eq!(ctx.tabs(), vec![b]);
    }
}