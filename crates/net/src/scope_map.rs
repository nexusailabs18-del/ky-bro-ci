//! KYVELIX-W502A: bounded LRU map for process-global per-identity scopes.
//!
//! The DNS cache, shared h2 pool, Alt-Svc cache and H3 pool each keep one
//! scope per `(persona_profile, identity)`. Before W502A those maps grew
//! without bound: a long scraping session that rotated identities leaked one
//! scope (and its sockets/entries/threads) per identity forever. This map
//! caps the number of live scopes and evicts the least-recently-used one when
//! a new scope is inserted at capacity. Eviction only drops the map's `Arc`;
//! a scope still held by an active `Client` stays alive until that client
//! drops it, and a later lookup for the same key creates a fresh scope (no
//! cross-identity sharing is introduced).
//!
//! KYVELIX-W519A: the LRU is an intrusive doubly-linked list over a slab
//! (`nodes` + free list) with a `HashMap<Arc<str>, usize>` index, so touch
//! and eviction are O(1) instead of scanning all `cap` entries on every
//! insert at capacity.

use std::collections::HashMap;
use std::sync::Arc;

struct Node<V> {
    key: Arc<str>,
    val: V,
    prev: Option<usize>,
    next: Option<usize>,
}

pub(crate) struct ScopeMap<V> {
    map: HashMap<Arc<str>, usize>,
    nodes: Vec<Option<Node<V>>>,
    free: Vec<usize>,
    /// Most-recently-used end.
    head: Option<usize>,
    /// Least-recently-used end (eviction victim).
    tail: Option<usize>,
    cap: usize,
}

impl<V: Clone> ScopeMap<V> {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            cap: cap.max(1),
        }
    }

    fn unlink(&mut self, idx: usize) {
        let (prev, next) = match self.nodes[idx].as_ref() {
            Some(n) => (n.prev, n.next),
            None => return,
        };
        match prev {
            Some(p) => {
                if let Some(n) = self.nodes[p].as_mut() {
                    n.next = next;
                }
            }
            None => self.head = next,
        }
        match next {
            Some(n) => {
                if let Some(node) = self.nodes[n].as_mut() {
                    node.prev = prev;
                }
            }
            None => self.tail = prev,
        }
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = None;
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(node) = self.nodes[h].as_mut() {
                node.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    fn alloc_node(&mut self, node: Node<V>) -> usize {
        if let Some(idx) = self.free.pop() {
            self.nodes[idx] = Some(node);
            idx
        } else {
            self.nodes.push(Some(node));
            self.nodes.len() - 1
        }
    }

    fn evict_lru(&mut self) {
        let Some(idx) = self.tail else { return };
        self.unlink(idx);
        if let Some(node) = self.nodes[idx].take() {
            self.map.remove(&node.key);
        }
        self.free.push(idx);
    }

    fn insert_node(&mut self, key: Arc<str>, val: V) -> usize {
        let idx = self.alloc_node(Node {
            key: key.clone(),
            val,
            prev: None,
            next: None,
        });
        self.push_front(idx);
        self.map.insert(key, idx);
        idx
    }

    pub(crate) fn get_or_insert_with(&mut self, key: String, f: impl FnOnce() -> V) -> V {
        if let Some(&idx) = self.map.get(key.as_str()) {
            self.move_to_front(idx);
            return self.nodes[idx].as_ref().unwrap().val.clone();
        }
        if self.map.len() >= self.cap {
            self.evict_lru();
        }
        let v = f();
        let key: Arc<str> = Arc::from(key);
        self.insert_node(key, v.clone());
        v
    }

    pub(crate) fn insert(&mut self, key: String, v: V) {
        if let Some(&idx) = self.map.get(key.as_str()) {
            if let Some(node) = self.nodes[idx].as_mut() {
                node.val = v;
            }
            self.move_to_front(idx);
            return;
        }
        if self.map.len() >= self.cap {
            self.evict_lru();
        }
        let key: Arc<str> = Arc::from(key);
        self.insert_node(key, v);
    }

    pub(crate) fn get(&self, key: &str) -> Option<&V> {
        self.map
            .get(key)
            .and_then(|&idx| self.nodes[idx].as_ref().map(|n| &n.val))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w502a_scope_map_bounds_and_evicts_lru() {
        let mut m: ScopeMap<Arc<usize>> = ScopeMap::new(3);
        let a = m.get_or_insert_with("a".into(), || Arc::new(1));
        let b = m.get_or_insert_with("b".into(), || Arc::new(2));
        let c = m.get_or_insert_with("c".into(), || Arc::new(3));
        assert_eq!(m.len(), 3);
        // Touch "a" so "b" becomes the least-recently-used.
        let a2 = m.get_or_insert_with("a".into(), || Arc::new(99));
        assert!(Arc::ptr_eq(&a, &a2));
        let d = m.get_or_insert_with("d".into(), || Arc::new(4));
        assert_eq!(*d, 4);
        assert_eq!(m.len(), 3);
        assert!(m.get("b").is_none(), "LRU entry evicted");
        assert!(m.get("a").is_some());
        assert!(m.get("c").is_some());
        assert!(m.get("d").is_some());
        // Same key still returns the same Arc while resident.
        let c2 = m.get_or_insert_with("c".into(), || Arc::new(99));
        assert!(Arc::ptr_eq(&c, &c2));
        let _ = b;
    }

    #[test]
    fn w519a_scope_map_lru_order_and_reuse() {
        let mut m: ScopeMap<usize> = ScopeMap::new(4);
        for i in 0..4 {
            m.insert(format!("k{i}"), i);
        }
        // Touch k1 and k3; LRU order is now k0, k2, k1, k3.
        assert_eq!(m.get_or_insert_with("k1".into(), || 99), 1);
        assert_eq!(m.get_or_insert_with("k3".into(), || 99), 3);
        m.insert("k4".into(), 4); // evicts k0
        assert!(m.get("k0").is_none());
        assert!(m.get("k1").is_some());
        m.insert("k5".into(), 5); // evicts k2
        assert!(m.get("k2").is_none());
        assert!(m.get("k1").is_some());
        assert!(m.get("k3").is_some());
        assert!(m.get("k4").is_some());
        assert!(m.get("k5").is_some());
        // Updating an existing key does not evict and refreshes recency.
        m.insert("k1".into(), 11);
        assert_eq!(m.len(), 4);
        assert_eq!(m.get("k1"), Some(&11));
        m.insert("k6".into(), 6); // evicts k3 (oldest after k1 refresh)
        assert!(m.get("k3").is_none());
        assert!(m.get("k1").is_some());
        // Free-list reuse keeps the slab bounded.
        for i in 0..1000 {
            m.insert(format!("n{i}"), i);
        }
        assert_eq!(m.len(), 4);
        assert!(m.nodes.len() <= 8, "slab reuses freed slots: {}", m.nodes.len());
    }

    #[test]
    fn w519a_scope_map_evict_cost_at_cap() {
        let mut m: ScopeMap<Arc<usize>> = ScopeMap::new(256);
        for i in 0..256 {
            m.insert(format!("k{i}"), Arc::new(i));
        }
        let n = 20_000usize;
        let t0 = std::time::Instant::now();
        for i in 0..n {
            m.insert(format!("n{i}"), Arc::new(i));
        }
        let ns = t0.elapsed().as_secs_f64() * 1e9 / n as f64;
        assert_eq!(m.len(), 256);
        println!("SCOPE_MAP_EVICT cap=256 inserts={n} ns_per_insert={ns:.1}");
    }
}
