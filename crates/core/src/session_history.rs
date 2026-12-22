use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;
use tokio::sync::RwLock;
use url::Url;

// KYVELIX-W379A: `SessionHistory` is owned by value by its tab (it is never
// cloned or shared across tabs), so the three per-instance `Arc` wrappers it
// carried (`entries`, `current_index`, plus `TabImpl`'s `Arc<SessionHistory>`)
// were pure per-tab heap allocations on the create/close hot path. `RwLock`
// and `AtomicUsize` are inline; drop the wrappers.
pub struct SessionHistory {
    entries: RwLock<VecDeque<HistoryEntry>>,
    current_index: AtomicUsize,
    max_entries: usize,
}

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub url: Url,
    pub title: String,
    pub state: Option<serde_json::Value>,
    pub timestamp: std::time::SystemTime,
    pub scroll_position: Option<(f64, f64)>,
}

impl SessionHistory {
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(VecDeque::new()),
            current_index: AtomicUsize::new(0),
            max_entries: 50,
        }
    }

    pub async fn push(&self, entry: HistoryEntry) {
        let mut entries = self.entries.write().await;
        let current = self.current_index.load(std::sync::atomic::Ordering::SeqCst);

        entries.truncate(current + 1);
        entries.push_back(entry);

        if entries.len() > self.max_entries {
            entries.pop_front();
        } else {
            self.current_index.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub async fn back(&self) -> Option<HistoryEntry> {
        let current = self.current_index.load(std::sync::atomic::Ordering::SeqCst);
        if current > 0 {
            self.current_index.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            let entries = self.entries.read().await;
            entries.get(current - 1).cloned()
        } else {
            None
        }
    }

    pub async fn forward(&self) -> Option<HistoryEntry> {
        let current = self.current_index.load(std::sync::atomic::Ordering::SeqCst);
        let entries = self.entries.read().await;
        if current + 1 < entries.len() {
            self.current_index.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            entries.get(current + 1).cloned()
        } else {
            None
        }
    }

    pub async fn go(&self, delta: i32) -> Option<HistoryEntry> {
        let current = self.current_index.load(std::sync::atomic::Ordering::SeqCst) as i32;
        let target = current + delta;
        let entries = self.entries.read().await;

        if target >= 0 && target < entries.len() as i32 {
            self.current_index.store(target as usize, std::sync::atomic::Ordering::SeqCst);
            entries.get(target as usize).cloned()
        } else {
            None
        }
    }

    pub async fn current(&self) -> Option<HistoryEntry> {
        let current = self.current_index.load(std::sync::atomic::Ordering::SeqCst);
        let entries = self.entries.read().await;
        entries.get(current).cloned()
    }

    pub async fn length(&self) -> usize {
        self.entries.read().await.len()
    }
}

impl Default for SessionHistory {
    fn default() -> Self {
        Self::new()
    }
}