//! sync_read — synchronous reads of tokio locks without the
//! `futures::executor::block_on` livelock (KYVELIX-W302A).
//!
//! Several `core` traits expose **sync** accessors over **tokio** locks:
//! `Tab::frames`, `BrowserContext::tabs`, `Browser::contexts` and
//! `ColdPool::size`. They took their guard with
//! `futures::executor::block_on`, which is correct exactly once — and then
//! livelocks.
//!
//! The mechanism: `block_on` drives the lock future with the futures
//! `ThreadNotify` waker. tokio's cooperative budget (`coop::poll_proceed`,
//! 128 polls per task) is shared by every future polled inside the
//! enclosing tokio task, so each sync accessor spends one poll of it. Once
//! the budget is exhausted, `poll_proceed` returns `Pending` and *defers a
//! wake to the waker in `cx`* — the `ThreadNotify` — which re-polls
//! immediately. Nothing resets the budget (the reset lives in tokio's
//! task-poll path, which is not the executor driving this future), so the
//! call spins at 100% CPU forever. Reproduced on tokio 1.53.2: a loop of
//! `block_on(rwlock.read())` inside `Runtime::block_on` hangs at call 128.
//!
//! The fix is the uncontended fast path: `try_read`/`try_lock` never touch
//! the coop budget. A genuinely contended lock falls back to the blocking
//! wait — the pre-W302A behaviour — so semantics are unchanged.

use tokio::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard};

/// Read a tokio `RwLock` from sync code.
#[inline]
pub(crate) fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    match lock.try_read() {
        Ok(guard) => guard,
        Err(_) => futures::executor::block_on(lock.read()),
    }
}

/// Lock a tokio `Mutex` from sync code.
#[allow(dead_code)]
#[inline]
pub(crate) fn lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    match lock.try_lock() {
        Ok(guard) => guard,
        Err(_) => futures::executor::block_on(lock.lock()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// The fast path must hand back the same contents the blocking wait
    /// would — and must not consume the tokio coop budget (the W302A
    /// livelock): 600 successive reads inside one `Runtime::block_on` task
    /// complete, where the `block_on`-only form hung at call 128.
    #[tokio::test]
    async fn sync_read_survives_many_calls_inside_a_task() {
        let lock = RwLock::new(vec![1u32, 2, 3]);
        for _ in 0..600 {
            assert_eq!(*read(&lock), vec![1, 2, 3]);
        }
    }

    #[tokio::test]
    async fn sync_lock_survives_many_calls_inside_a_task() {
        let m = Mutex::new(7u32);
        for _ in 0..600 {
            assert_eq!(*lock(&m), 7);
        }
    }

    /// A held write guard makes `try_read` fail; the fallback must still
    /// return the guard once the writer is gone (semantics preserved).
    #[tokio::test]
    async fn sync_read_falls_back_under_contention() {
        let lock = Arc::new(RwLock::new(5u32));
        let write = lock.write().await;
        let reader = {
            let lock = lock.clone();
            tokio::task::spawn_blocking(move || *read(&lock))
        };
        // The reader cannot proceed while the write guard is held.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(write);
        assert_eq!(reader.await.unwrap(), 5);
    }
}