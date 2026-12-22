use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleTier {
    Foreground,
    Background,
    Hidden,
    Frozen,
}

#[derive(Debug, Clone)]
pub struct ThrottlePolicy {
    pub timer_slack: Duration,
    pub max_timer_rate: u32,
    pub cpu_quota: f32,
    pub network_priority: i32,
}

impl ThrottlePolicy {
    pub fn for_tier(tier: ThrottleTier) -> Self {
        match tier {
            ThrottleTier::Foreground => Self {
                timer_slack: Duration::from_millis(1),
                max_timer_rate: 1000,
                cpu_quota: 1.0,
                network_priority: 0,
            },
            ThrottleTier::Background => Self {
                timer_slack: Duration::from_millis(10),
                max_timer_rate: 100,
                cpu_quota: 0.5,
                network_priority: -1,
            },
            ThrottleTier::Hidden => Self {
                timer_slack: Duration::from_millis(100),
                max_timer_rate: 10,
                cpu_quota: 0.1,
                network_priority: -2,
            },
            ThrottleTier::Frozen => Self {
                timer_slack: Duration::from_secs(1),
                max_timer_rate: 1,
                cpu_quota: 0.0,
                network_priority: -3,
            },
        }
    }
}

pub struct ThrottleManager {
    policies: Arc<RwLock<HashMap<crate::tab::TabId, ThrottleTier>>>,
    global_budget: Arc<AtomicU64>,
}

impl ThrottleManager {
    pub fn new() -> Self {
        Self {
            policies: Arc::new(RwLock::new(HashMap::new())),
            global_budget: Arc::new(AtomicU64::new(10000)),
        }
    }

    pub async fn set_tier(&self, tab_id: crate::tab::TabId, tier: ThrottleTier) {
        self.policies.write().await.insert(tab_id, tier);
    }

    pub async fn get_tier(&self, tab_id: crate::tab::TabId) -> ThrottleTier {
        self.policies.read().await.get(&tab_id).copied().unwrap_or(ThrottleTier::Foreground)
    }

    pub async fn get_policy(&self, tab_id: crate::tab::TabId) -> ThrottlePolicy {
        let tier = self.get_tier(tab_id).await;
        ThrottlePolicy::for_tier(tier)
    }

    /// Drop a tab's throttle entry. Call this on tab close: the map is keyed
    /// by `TabId` and nothing else ever removes entries, so without this a
    /// long-lived browser with tab churn grows it without bound (KYVELIX-W164A).
    pub async fn remove(&self, tab_id: crate::tab::TabId) -> bool {
        self.policies.write().await.remove(&tab_id).is_some()
    }

    /// Number of tabs currently tracked (soak observability).
    #[must_use]
    pub async fn tracked_tabs(&self) -> usize {
        self.policies.read().await.len()
    }

    pub fn consume_budget(&self, amount: u64) -> bool {
        let current = self.global_budget.load(Ordering::Relaxed);
        if current >= amount {
            self.global_budget.fetch_sub(amount, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn add_budget(&self, amount: u64) {
        self.global_budget.fetch_add(amount, Ordering::Relaxed);
    }
}

use std::collections::HashMap;
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn set_get_remove_roundtrip() {
        let manager = ThrottleManager::new();
        let tab = crate::tab::TabId::new();
        assert_eq!(manager.get_tier(tab).await, ThrottleTier::Foreground);
        assert_eq!(manager.tracked_tabs().await, 0);

        manager.set_tier(tab, ThrottleTier::Hidden).await;
        assert_eq!(manager.get_tier(tab).await, ThrottleTier::Hidden);
        assert_eq!(manager.tracked_tabs().await, 1);

        assert!(manager.remove(tab).await, "remove must report a tracked tab");
        assert_eq!(manager.tracked_tabs().await, 0, "a closed tab must not be retained");
        assert!(!manager.remove(tab).await, "removing twice must report false");
        assert_eq!(manager.get_tier(tab).await, ThrottleTier::Foreground);
    }

    #[tokio::test]
    async fn closed_tabs_do_not_accumulate() {
        let manager = ThrottleManager::new();
        for _ in 0..1000 {
            let tab = crate::tab::TabId::new();
            manager.set_tier(tab, ThrottleTier::Background).await;
            assert!(manager.remove(tab).await);
        }
        assert_eq!(manager.tracked_tabs().await, 0, "1000 open/close cycles must leave no entries");
    }
}
