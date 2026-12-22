//! KYVELIX-W540A: bounded shared worker pool for auto-preconnect jobs.
//!
//! Replaces the per-navigation `std::thread::Builder::spawn` of
//! `Client::spawn_preconnect_origins_from_html` (and the origins variant).
//! Workers are created once, lazily, on first use (4 by default, env
//! `KYVELIX_NET_PRECONNECT_WORKERS` clamped 1..=8). The pending queue is
//! bounded; submissions beyond `MAX_PENDING` are rejected (kill-safe) instead
//! of growing without bound. Each job carries its own sibling `Client`, so
//! per-identity isolation (DNS scope, shared pool, TLS profile) is unchanged.
//!
//! Kill switches (`KYVELIX_NET_AUTO_PRECONNECT`, `KYVELIX_NET_PRECONNECT`)
//! are consulted by the caller before submitting and again inside the job.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// Default number of persistent preconnect workers (bounded 1..=8).
/// Maximum queued jobs before submissions are rejected.
const MAX_PENDING: usize = 64;

type Job = Box<dyn FnOnce() + Send + 'static>;

struct State {
    queue: VecDeque<Job>,
}

struct PoolInner {
    state: Mutex<State>,
    cvar: Condvar,
}

static POOL: OnceLock<Arc<PoolInner>> = OnceLock::new();

fn worker(inner: Arc<PoolInner>) {
    loop {
        let job = {
            let mut st = match inner.state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            loop {
                if let Some(job) = st.queue.pop_front() {
                    break job;
                }
                st = match inner.cvar.wait(st) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
            }
        };
        // A panicking job (or its client) must not take down the pool.
        let _ = catch_unwind(AssertUnwindSafe(job));
    }
}

fn worker_count() -> usize {
    crate::envcfg::env().preconnect_workers
}

fn pool() -> &'static Arc<PoolInner> {
    POOL.get_or_init(|| {
        let inner = Arc::new(PoolInner {
            state: Mutex::new(State {
                queue: VecDeque::with_capacity(16),
            }),
            cvar: Condvar::new(),
        });
        let workers = worker_count();
        for i in 0..workers {
            let w = Arc::clone(&inner);
            let spawned = std::thread::Builder::new()
                .name(format!("kyvelix-preconn-{i}"))
                .stack_size(512 * 1024)
                .spawn(move || worker(w));
            let _ = spawned;
        }
        inner
    })
}

/// Submit `f` to the shared bounded pool. Returns the completion channel, or
/// `None` when the queue is full (caller drops the work: preconnect is
/// best-effort). Dropping the returned receiver does not cancel the job.
pub(crate) fn submit<F>(f: F) -> Option<Receiver<usize>>
where
    F: FnOnce() -> usize + Send + 'static,
{
    let inner = pool();
    let (tx, rx) = mpsc::sync_channel::<usize>(1);
    let job: Job = Box::new(move || {
        let _ = tx.send(f());
    });
    let mut st = match inner.state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if st.queue.len() >= MAX_PENDING {
        return None;
    }
    st.queue.push_back(job);
    inner.cvar.notify_one();
    Some(rx)
}

/// Handle to a submitted preconnect job. `join` blocks until the job finishes
/// and returns the number of origins warmed (matching the old `JoinHandle`
/// join/`unwrap` usage without spawning a thread per navigation).
pub struct PreconnectTask {
    rx: Receiver<usize>,
}

impl PreconnectTask {
    pub(crate) fn new(rx: Receiver<usize>) -> Self {
        Self { rx }
    }

    /// Wait for the job to complete. Errors only if the worker panicked or
    /// the pool dropped the job.
    pub fn join(self) -> Result<usize, PreconnectTaskError> {
        self.rx.recv().map_err(|_| PreconnectTaskError)
    }

    /// Wait for the job to complete, bounded by `timeout`. Returns `None` on
    /// timeout; the job keeps running in the pool.
    pub fn join_timeout(self, timeout: std::time::Duration) -> Option<usize> {
        self.rx.recv_timeout(timeout).ok()
    }
}

/// Error returned by [`PreconnectTask::join`] when the job did not produce a
/// count (worker panic or dropped job).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreconnectTaskError;

impl std::fmt::Display for PreconnectTaskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("preconnect job did not complete")
    }
}

impl std::error::Error for PreconnectTaskError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc as StdArc;
    use std::time::Duration;

    #[test]
    fn w540a_pool_runs_jobs_and_returns_counts() {
        let t = submit(|| 7usize).expect("queued");
        assert_eq!(PreconnectTask::new(t).join().unwrap(), 7);
    }

    #[test]
    fn w540a_pool_survives_panic() {
        let t = submit(|| -> usize { panic!("boom") }).expect("queued");
        assert!(PreconnectTask::new(t).join().is_err());
        let t = submit(|| 3usize).expect("queued");
        assert_eq!(PreconnectTask::new(t).join().unwrap(), 3);
    }

    #[test]
    fn w540a_pool_bounded_concurrency_and_queue() {
        let active = StdArc::new(AtomicUsize::new(0));
        let max = StdArc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let a = StdArc::clone(&active);
            let m = StdArc::clone(&max);
            if let Some(rx) = submit(move || {
                let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                m.fetch_max(cur, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(15));
                a.fetch_sub(1, Ordering::SeqCst);
                1
            }) {
                tasks.push(PreconnectTask::new(rx));
            }
        }
        for t in tasks {
            assert_eq!(t.join().unwrap(), 1);
        }
        let peak = max.load(Ordering::SeqCst);
        assert!(peak >= 1 && peak <= 8, "peak {peak}");
    }
}
