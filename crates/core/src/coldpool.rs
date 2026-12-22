use std::sync::Arc;
use std::collections::VecDeque;
use parking_lot::Mutex;
use tracing::{info, debug};

use crate::tab::{Tab, TabImpl, TabId, TabOpts, CoreError};
use crate::scheduler::Scheduler;
use crate::event_bus::EventBus;

#[async_trait::async_trait]
pub trait ColdPool: Send + Sync {
    async fn acquire(&self, opts: TabOpts) -> Result<Arc<dyn Tab>, CoreError>;
    async fn release(&self, tab: Arc<TabImpl>) -> anyhow::Result<()>;
    fn size(&self) -> usize;
    fn available(&self) -> usize;
}

pub struct ColdPoolImpl {
    pool: Arc<Mutex<VecDeque<Arc<TabImpl>>>>,
    max_size: usize,
    scheduler: Arc<Scheduler>,
    event_bus: Arc<EventBus>,
}

impl ColdPoolImpl {
    pub fn new(max_size: usize) -> anyhow::Result<Self> {
        Ok(Self {
            pool: Arc::new(Mutex::new(VecDeque::new())),
            max_size,
            scheduler: Arc::new(Scheduler::new()?),
            event_bus: Arc::new(EventBus::new()),
        })
    }

    pub async fn warm(&self) -> anyhow::Result<()> {
        for _ in 0..self.max_size {
            let tab = TabImpl::new(
                TabId::new(),
                TabOpts::default(),
                self.scheduler.clone(),
                self.event_bus.clone(),
            ).await.map_err(|e| anyhow::anyhow!("{}", e))?;
            self.pool.lock().push_back(Arc::new(tab));
        }
        info!("Cold pool warmed with {} tabs", self.max_size);
        Ok(())
    }
}

#[async_trait::async_trait]
impl ColdPool for ColdPoolImpl {
    async fn acquire(&self, opts: TabOpts) -> Result<Arc<dyn Tab>, CoreError> {
        // KYVELIX-W379A: pop under the lock, then release it before building a
        // tab. `TabImpl::new` awaits navigation when `opts.url` is set, and
        // the previous code held the pool mutex across that await, serializing
        // every concurrent `new_tab()` on one lock.
        // KYVELIX-W465A: parking_lot::Mutex (no await inside the critical
        // section) instead of tokio::sync::Mutex — acquire/release are pure
        // lock+pop/push, so the async lock's state machine was pure overhead.
        let pooled = {
            let mut pool = self.pool.lock();
            pool.pop_front()
        };
        if let Some(tab) = pooled {
            debug!("Acquired tab from cold pool: {:?}", tab.id());
            Ok(tab)
        } else {
            debug!("Cold pool empty, creating new tab");
            let tab = TabImpl::new(
                TabId::new(),
                opts,
                self.scheduler.clone(),
                self.event_bus.clone(),
            ).await?;
            Ok(Arc::new(tab))
        }
    }

    async fn release(&self, tab: Arc<TabImpl>) -> anyhow::Result<()> {
        let mut pool = self.pool.lock();
        if pool.len() < self.max_size {
            pool.push_back(tab);
            debug!("Released tab to cold pool");
        }
        Ok(())
    }

    fn size(&self) -> usize {
        self.pool.lock().len()
    }

    fn available(&self) -> usize {
        self.size()
    }
}

impl Default for ColdPoolImpl {
    fn default() -> Self {
        Self::new(2).expect("cold pool init")
    }
}