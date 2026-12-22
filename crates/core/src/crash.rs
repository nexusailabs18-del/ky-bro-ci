use std::sync::Arc;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use parking_lot::Mutex;
use tracing::{error, info};

pub struct CrashHandler {
    forensics_ring: Arc<ForensicsRing>,
    panic_hook_installed: std::sync::atomic::AtomicBool,
}

impl CrashHandler {
    pub fn new() -> Self {
        Self {
            forensics_ring: Arc::new(ForensicsRing::new(1000)),
            panic_hook_installed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn install_panic_hook(&self) {
        if self.panic_hook_installed.swap(true, Ordering::SeqCst) {
            return;
        }

        let ring = self.forensics_ring.clone();
        std::panic::set_hook(Box::new(move |panic_info| {
            let payload = panic_info.payload();
            let message = if let Some(s) = payload.downcast_ref::<&str>() {
                *s
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.as_str()
            } else {
                "Unknown panic"
            };

            let location = panic_info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_default();

            let entry = ForensicsEntry {
                timestamp: std::time::SystemTime::now(),
                event_type: ForensicsEventType::Panic,
                message: format!("Panic at {}: {}", location, message),
                thread_name: std::thread::current().name().unwrap_or("unknown").to_string(),
                backtrace: std::backtrace::Backtrace::capture().to_string(),
            };

            ring.push(entry);
            error!("Panic caught: {} at {}", message, location);
        }));

        info!("Crash handler panic hook installed");
    }

    pub fn record_event(&self, event_type: ForensicsEventType, message: String) {
        let entry = ForensicsEntry {
            timestamp: std::time::SystemTime::now(),
            event_type,
            message,
            thread_name: std::thread::current().name().unwrap_or("unknown").to_string(),
            backtrace: String::new(),
        };
        self.forensics_ring.push(entry);
    }

    pub fn get_recent_events(&self, count: usize) -> Vec<ForensicsEntry> {
        self.forensics_ring.get_recent(count)
    }
}

#[derive(Debug, Clone)]
pub struct ForensicsEntry {
    pub timestamp: std::time::SystemTime,
    pub event_type: ForensicsEventType,
    pub message: String,
    pub thread_name: String,
    pub backtrace: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForensicsEventType {
    Panic,
    TabCrash,
    Oom,
    AssertionFailure,
    Custom,
}

pub struct ForensicsRing {
    // KYVELIX-W271A: a plain `parking_lot::Mutex`, NOT a `tokio::sync::RwLock`.
    // `push()` runs inside the panic hook installed by `CrashHandler`, and a
    // panic on a tokio worker thread used to make that hook call
    // `futures::executor::block_on` on an async lock — a panic-in-panic
    // (process abort) or a deadlock against a task holding the write lock,
    // i.e. the crash handler itself could turn one panic into a hang. A sync
    // mutex is safe to take from any thread, including inside a hook, and the
    // critical section is a `VecDeque` push/pop — never held across an await.
    buffer: Arc<Mutex<VecDeque<ForensicsEntry>>>,
    capacity: usize,
    head: AtomicUsize,
}

impl ForensicsRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            buffer: Arc::new(Mutex::new(VecDeque::with_capacity(capacity))),
            capacity,
            head: AtomicUsize::new(0),
        }
    }

    pub fn push(&self, entry: ForensicsEntry) {
        let mut buffer = self.buffer.lock();
        if buffer.len() >= self.capacity {
            buffer.pop_front();
        }
        buffer.push_back(entry);
        self.head.fetch_add(1, Ordering::SeqCst);
    }

    pub fn get_recent(&self, count: usize) -> Vec<ForensicsEntry> {
        let buffer = self.buffer.lock();
        buffer.iter().rev().take(count).cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.buffer.lock().len()
    }
}

#[derive(Debug, Clone)]
pub struct CrashInfo {
    pub tab_id: crate::tab::TabId,
    pub timestamp: std::time::SystemTime,
    pub reason: String,
    pub forensics: Vec<ForensicsEntry>,
}

impl Default for CrashHandler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KYVELIX-W271A: the panic hook must record a panic that happens **inside
    /// a tokio runtime**. `ForensicsRing` used to be a `tokio::sync::RwLock`
    /// driven with `futures::executor::block_on`, so a panic on a worker
    /// thread re-entered async-lock machinery from the hook — a panic-in-panic
    /// (abort) or a deadlock. The sync `parking_lot::Mutex` makes the hook
    /// safe from any thread; this test fails (hangs/aborts) if that regresses.
    #[tokio::test]
    async fn panic_hook_records_panic_inside_runtime() {
        let handler = CrashHandler::new();
        // Take the previous hook FIRST, then install ours, so the restore
        // below puts back the real previous hook (not the one just installed).
        let previous_hook = std::panic::take_hook();
        handler.install_panic_hook();

        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panic!("deliberate w271a panic");
        }));
        std::panic::set_hook(previous_hook);

        assert!(caught.is_err(), "catch_unwind must observe the deliberate panic");

        let events = handler.get_recent_events(4);
        assert_eq!(events.len(), 1, "the hook must record exactly the one panic");
        assert_eq!(events[0].event_type, ForensicsEventType::Panic);
        assert!(
            events[0].message.contains("deliberate w271a panic"),
            "recorded message was: {}",
            events[0].message
        );
        assert_eq!(handler.forensics_ring.len(), 1);
    }

    #[test]
    fn ring_is_bounded_and_newest_first() {
        let ring = ForensicsRing::new(2);
        let mut push = |event_type, message: &str| {
            ring.push(ForensicsEntry {
                timestamp: std::time::SystemTime::now(),
                event_type,
                message: message.to_string(),
                thread_name: "test".to_string(),
                backtrace: String::new(),
            });
        };
        push(ForensicsEventType::Custom, "first");
        push(ForensicsEventType::Custom, "second");
        push(ForensicsEventType::TabCrash, "third");

        assert_eq!(ring.len(), 2, "capacity must evict the oldest entry");
        let recent = ring.get_recent(10);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].message, "third", "get_recent returns newest first");
        assert_eq!(recent[1].message, "second");
        assert_eq!(ring.head.load(Ordering::SeqCst), 3, "head counts every push");
    }
}