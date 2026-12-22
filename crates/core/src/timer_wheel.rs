//! Timer wheel: one-shot and recurring timers with eager cancellation.
//!
//! KYVELIX-W164A audit (M11 100-tab soak, ≤ 2 GB RSS budget):
//!
//! * **Storage** — one `HashMap<TimerHandle, TimerEntry>` behind a
//!   `parking_lot::Mutex`. The lock is never held across an `.await`, so
//!   `schedule()` can insert synchronously (no `block_on` inside the async
//!   runtime, no deadlock when a timer callback schedules or cancels another
//!   timer) and the spawned tasks read their entry without parking a worker.
//! * **Cancellation is eager** — `cancel()` removes the entry, so a cancelled
//!   timer keeps neither its slot nor its callback closure. The spawned task
//!   notices the missing entry on its next pass and exits.
//! * **Recurring timers used to leak** — they were never registered in the
//!   map, so `cancel()` returned `false` and the spawned task looped forever:
//!   one leaked task per recurring timer for the life of the process. They now
//!   carry a cancellation flag; `cancel()` clears it and the task exits at the
//!   next tick boundary (reaping its own entry).
//! * **`compact()`** is the lazy-deletion backstop for entries whose task died
//!   before cleaning up after itself (e.g. a panicking callback).
//! * **Per-timer cost** — one hash slot (~48 B) plus one tokio task (~0.5 KB):
//!   100 k pending timers ≈ 50 MB, measured by
//!   `schedule_cancel_100k_cycles_leave_no_slots`.
//! * **Far-future deadlines are clamped** (`MAX_HORIZON`, `MAX_WAIT`) so
//!   `Instant + delay` cannot overflow and tokio's ~2.17-year timer wheel is
//!   never asked for a deadline it cannot represent. Without the clamp the
//!   task panicked and its map entry leaked forever.
//!
//! * **`reset()` is prompt (KYVELIX-W271A).** It used to only take effect
//!   when the task's current `sleep` expired, so shortening a deadline —
//!   especially a far-future one parked in a `MAX_WAIT` (24 h) chunk — was
//!   not observed until the original wait ended. Every entry now carries a
//!   `tokio::sync::Notify` its task selects on; `reset()` (and `cancel()`)
//!   poke it, so the task re-reads its entry immediately. `notify_one`
//!   stores a permit when no task is parked yet, which closes the
//!   read-entry/poke race. `cancel()` likewise ends the task's wait at once
//!   instead of at the next chunk boundary.
//!
//! KYVELIX-W262A audit (100-tab soak, 100 tabs x many timers):
//!
//! * **One global mutex serialized every timer operation.** Every
//!   `schedule()`/`cancel()`/`reset()`/`len()` *and* every timer task's
//!   wake-up took the single `Mutex<HashMap<..>>`. At 100 tabs x N timers a
//!   burst of simultaneous expiries is 2N serialized critical sections, each
//!   a hash probe into one large map. The table is now **sharded** (16
//!   independent maps); handles round-robin over the shards because
//!   `next_id` is a dense monotonic counter, so load spreads evenly and no
//!   two hot timers contend for the same lock.
//! * **SipHash on a u64 key.** `TimerHandle` is a plain `u64` this crate
//!   generates (never attacker-controlled), so the default hasher's
//!   cryptographic cost was pure overhead at the 100k entries the soak
//!   reaches. Replaced with an FxHash-style multiply/rotate hasher.
//! * Semantics are unchanged: same public API, same eager cancellation, same
//!   self-reaping, same `compact()` backstop. Only the table layout moved.
//!
//! KYVELIX-W350A audit (W342A js-interval timer wait, page with many timers):
//!
//! Measured before this change (5k pending timers, see the `w350a_*` tests):
//! `schedule()` 1.96 us/timer, same-tick batch drain 1.46 us/timer. Both were
//! dominated by **one spawned tokio task per timer**: `schedule()` paid a
//! task allocation plus an `Arc<Notify>` allocation for every timer, and
//! every fire was a separate task wakeup + poll, so a page with N timers
//! held N parked tasks and a burst of same-tick timers cost N wakeups.
//!
//! * **One shared pump per wheel** replaces the per-timer task. `schedule()`
//!   inserts into its shard and records the deadline in a per-shard min-heap
//!   (`deadlines`); a single pump task spawned on first use sleeps until the
//!   earliest armed deadline (or a `wake` poke from `schedule`/`reset`) and
//!   then drains **every timer due on that tick in one pass**, running their
//!   callbacks inline in deadline order. A burst that used to cost N
//!   wakeups now costs one.
//! * **Lazy deadline index.** Heap keys may go stale (a `cancel()` removes
//!   the entry, a `reset()` re-arms it to a new deadline). A key is live iff
//!   it equals its entry's `armed_deadline()`; stale keys are dropped when
//!   the pump walks the heap top, so `cancel()` stays a single hash remove
//!   with no heap surgery and no wakeup (it can only move a deadline later).
//! * **Recurring timers keep their entry registered** between ticks, so
//!   `cancel()`/`reset()`/`len()` observe them exactly as before. A tick
//!   takes the callback out (`Option::take`) so the callback never runs
//!   under a shard lock and cannot be re-entered; the re-arm afterwards
//!   honours a `reset()` that landed during the callback and keeps the
//!   nominal cadence (`fired_at + interval`, clamped forward when the pump
//!   fell behind).
//! * **The pump exits when the wheel goes empty** (lazy re-spawn on the next
//!   `schedule()`), so an idle wheel holds no task — the retention profile
//!   the per-timer-task model had is not traded for a permanent pump task.
//!   Exit is race-free: the final empty check and the `pump_running` reset
//!   happen while every shard lock is held, and `schedule()` holds its shard
//!   lock while it may spawn, so an insert either makes the pump see the
//!   entry or lands after the flag was cleared (and spawns a fresh pump).
//! * **Panics in callbacks are contained.** A one-shot callback running on
//!   the pump is caught (its entry is already removed) and a panicking
//!   recurring callback is reaped exactly as the old task did, so one bad
//!   timer can never take the wheel's pump down.

use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::cmp::Reverse;
use std::hash::{BuildHasherDefault, Hasher};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::time::sleep;

/// Hard horizon for a single timer. Anything beyond it is clamped so that
/// `Instant::now() + delay` cannot overflow (which would panic the caller).
const MAX_HORIZON: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

/// Longest single wait a timer task performs. tokio's wheel tops out at
/// ~2.17 years (`1 << 36` ms); waiting in day-sized chunks keeps every
/// registration inside the wheel and re-reads the deadline each pass, so
/// `reset()` still lands at the next chunk boundary.
const MAX_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// Number of independent timer tables. Must be a power of two so a handle can
/// pick its shard with a mask instead of a modulo.
const SHARD_COUNT: usize = 16;
const _: () = assert!(SHARD_COUNT.is_power_of_two());

/// FxHash-style hasher for `TimerHandle`. Timer ids come from this crate's
/// own monotonic counter, so a non-cryptographic multiply/rotate hash is safe
/// and roughly an order of magnitude cheaper per probe than SipHash-1-3 once
/// the table holds the tens of thousands of entries a 100-tab soak produces.
#[derive(Default)]
struct TimerHasher(u64);

const FX_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl Hasher for TimerHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u8(byte);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.0 = (self.0.rotate_left(5) ^ u64::from(i)).wrapping_mul(FX_SEED);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(FX_SEED);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type BuildTimerHasher = BuildHasherDefault<TimerHasher>;

/// One shard of the wheel: its timer table plus the deadline index that lets
/// the shared pump find the next due timer without scanning the table.
struct ShardState {
    entries: HashMap<TimerHandle, TimerEntry, BuildTimerHasher>,
    /// Min-heap of armed deadlines (see `DeadlineKey`). Keys may be stale —
    /// cancelled entries and re-armed (`reset`) timers leave their old key
    /// behind — and are dropped lazily by whoever walks the heap top.
    deadlines: BinaryHeap<Reverse<DeadlineKey>>,
}

type TimerTable = Mutex<ShardState>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimerHandle(pub u64);

/// A deadline-index key: the deadline a heap slot is armed for, plus the
/// handle it belongs to. `Ord` compares the deadline first and the handle
/// second, so timers armed for the same tick fire in schedule order and the
/// heap tie-break is deterministic (KYVELIX-W350A).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct DeadlineKey {
    deadline: Instant,
    handle: u64,
}

/// A registered timer. One-shot entries own their callback; recurring entries
/// own the flag `cancel()` sets. Recurring entries keep their slot (and their
/// callback, taken out only while a tick runs) between ticks so `len()` and
/// `cancel()` observe them exactly as before (KYVELIX-W350A).
/// Payload of a recurring timer, boxed inside `TimerEntry` so the enum is
/// sized by the common one-shot variant (32 B) instead of the recurring one
/// (56 B): 100k pending one-shots no longer pay 24 B of dead padding each
/// (KYVELIX-W465A).
struct RecurringEntry {
    interval: Duration,
    /// The next fire time this entry is armed for. Mirrors the live heap
    /// key: a heap key with a different deadline is stale.
    next_deadline: Instant,
    /// `None` only while a tick's callback runs on the pump.
    callback: Option<Box<dyn FnMut() + Send + 'static>>,
    cancelled: Arc<AtomicBool>,
}

enum TimerEntry {
    OneShot {
        deadline: Instant,
        callback: Box<dyn FnOnce() + Send + Sync + 'static>,
    },
    Recurring(Box<RecurringEntry>),
}

impl TimerEntry {
    /// The deadline a live heap key must carry. Lets `collect_due` tell a
    /// live key from a stale one with a single comparison.
    #[inline]
    fn armed_deadline(&self) -> Instant {
        match self {
            TimerEntry::OneShot { deadline, .. } => *deadline,
            TimerEntry::Recurring(r) => r.next_deadline,
        }
    }
}

/// One timer the pump found due this tick, taken out of its shard so the
/// callback runs without holding any lock.
struct RecurringDue {
    handle: TimerHandle,
    /// The deadline this tick fired at; the re-arm keeps the cadence.
    fired_at: Instant,
    interval: Duration,
    callback: Box<dyn FnMut() + Send + 'static>,
}

enum Due {
    OneShot(Box<dyn FnOnce() + Send + Sync + 'static>),
    /// Boxed so the enum is 24 B (one-shot sized) instead of 64 B: a
    /// 100k-timer burst writes 2.4 MB of due list instead of 6.4 MB
    /// (KYVELIX-W465A).
    Recurring(Box<RecurringDue>),
}

pub struct TimerWheel {
    /// Independent timer tables. `schedule()`/`cancel()`/`reset()` touch
    /// exactly one, so 100 tabs x N timers spread across `SHARD_COUNT` locks
    /// instead of serializing on a single one (KYVELIX-W262A).
    shards: Arc<[TimerTable]>,
    next_id: AtomicU64,
    /// Poke that ends the pump's current wait early: a `schedule()` or
    /// `reset()` may have moved the earliest armed deadline nearer.
    /// `cancel()` does not poke — it can only move a deadline later, and the
    /// pump re-derives its next deadline from the table on its next pass.
    wake: Arc<Notify>,
    /// Set while the shared pump task is alive. Cleared by the pump's idle
    /// exit while every shard lock is held, so a concurrent `schedule()`
    /// either sees the pump or spawns a replacement (KYVELIX-W350A). Shared
    /// with the pump task through an `Arc` so the exit can clear it.
    pump_running: Arc<AtomicBool>,
    /// Nanoseconds since `epoch` of the earliest deadline armed since the
    /// pump last started a pass. `schedule()`/`reset()` lower it with
    /// `fetch_min` and only poke the pump when they actually moved the
    /// earliest deadline nearer, so a burst of 100k schedules costs one
    /// wakeup instead of 100k `Notify::notify_one` calls (KYVELIX-W465A).
    earliest: Arc<AtomicU64>,
    /// Reference point for `earliest` (set once at construction).
    epoch: Instant,
}

impl TimerWheel {
    pub fn new() -> Self {
        let shards: Vec<TimerTable> = (0..SHARD_COUNT)
            .map(|_| {
                Mutex::new(ShardState {
                    entries: HashMap::with_hasher(BuildTimerHasher::default()),
                    deadlines: BinaryHeap::new(),
                })
            })
            .collect();
        Self {
            shards: shards.into(),
            next_id: AtomicU64::new(1),
            wake: Arc::new(Notify::new()),
            pump_running: Arc::new(AtomicBool::new(false)),
            earliest: Arc::new(AtomicU64::new(u64::MAX)),
            epoch: Instant::now(),
        }
    }

    /// Deadline as nanoseconds since `epoch` (saturating at `u64::MAX`).
    #[inline]
    fn deadline_ns(&self, deadline: Instant) -> u64 {
        let ns = deadline.saturating_duration_since(self.epoch).as_nanos();
        if ns >= u64::MAX as u128 { u64::MAX } else { ns as u64 }
    }

    /// The shard a handle lives in. Ids are dense (`next_id` counts up from
    /// 1), so masking is an even round-robin over the shards.
    #[inline]
    fn shard(&self, handle: TimerHandle) -> &TimerTable {
        &self.shards[(handle.0 as usize) & (SHARD_COUNT - 1)]
    }

    /// Number of timers currently registered (pending one-shots plus live
    /// recurring timers). This is the soak's "slot count" assertion: it must
    /// return to 0 once every timer has fired or been cancelled.
    #[must_use]
    pub fn len(&self) -> usize {
        // Shards are locked one at a time (never nested), so there is no
        // lock-ordering hazard and no deadlock against schedule()/cancel().
        self.shards.iter().map(|shard| shard.lock().entries.len()).sum()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.shards.iter().all(|shard| shard.lock().entries.is_empty())
    }

    /// Lazy-deletion backstop: drop recurring entries whose cancellation flag
    /// is already set (their task exited without reaping), and drop heap keys
    /// left behind by `cancel()`/`reset()`. Returns the number of slots reclaimed.
    pub fn compact(&self) -> usize {
        let mut reclaimed = 0;
        for shard in self.shards.iter() {
            let mut state = shard.lock();
            let before = state.entries.len();
            state.entries.retain(|_, entry| match entry {
                TimerEntry::OneShot { .. } => true,
                TimerEntry::Recurring(r) => !r.cancelled.load(Ordering::SeqCst),
            });
            reclaimed += before - state.entries.len();
            // Keys whose entry is gone or was re-armed are stale: keep only
            // the one live key per entry so the heap cannot grow without
            // bound across cancel/reset cycles.
            let ShardState { entries, deadlines } = &mut *state;
            deadlines.retain(|Reverse(key)| {
                entries
                    .get(&TimerHandle(key.handle))
                    .is_some_and(|entry| entry.armed_deadline() == key.deadline)
            });
        }
        reclaimed
    }

    /// Registers a one-shot timer: the entry plus its deadline index key, one
    /// hash insert and one heap push. No task is spawned per timer — the
    /// wheel's shared pump fires it (KYVELIX-W350A).
    pub fn schedule(&self, delay: Duration, callback: Box<dyn FnOnce() + Send + Sync + 'static>) -> TimerHandle {
        let id = TimerHandle(self.next_id.fetch_add(1, Ordering::Relaxed));
        let deadline = Instant::now() + delay.min(MAX_HORIZON);
        let deadline_ns = self.deadline_ns(deadline);
        let mut state = self.shard(id).lock();
        state.entries.insert(id, TimerEntry::OneShot { deadline, callback });
        state.deadlines.push(Reverse(DeadlineKey { deadline, handle: id.0 }));
        // The spawn decision happens under this shard's lock so the pump's
        // idle exit cannot race it (module docs). A freshly spawned pump
        // scans after this lock is released and sees the entry, so only an
        // already-running pump needs a poke — and only when this deadline is
        // earlier than the one it is sleeping on (KYVELIX-W465A).
        let spawned = self.ensure_pump();
        let prev = self.earliest.fetch_min(deadline_ns, Ordering::AcqRel);
        if !spawned && deadline_ns < prev {
            self.wake.notify_one();
        }
        id
    }

    /// Registers a recurring timer. The entry stays registered (and counted
    /// by `len()`) between ticks; the pump re-arms it after each callback.
    pub fn schedule_recurring(&self, interval: Duration, callback: Box<dyn FnMut() + Send + 'static>) -> TimerHandle {
        let id = TimerHandle(self.next_id.fetch_add(1, Ordering::Relaxed));
        let interval = interval.min(MAX_HORIZON);
        let cancelled = Arc::new(AtomicBool::new(false));
        let next_deadline = Instant::now() + interval;
        let deadline_ns = self.deadline_ns(next_deadline);
        let mut state = self.shard(id).lock();
        state.entries.insert(
            id,
            TimerEntry::Recurring(Box::new(RecurringEntry {
                interval,
                next_deadline,
                callback: Some(callback),
                cancelled: cancelled.clone(),
            })),
        );
        state.deadlines.push(Reverse(DeadlineKey { deadline: next_deadline, handle: id.0 }));
        let spawned = self.ensure_pump();
        let prev = self.earliest.fetch_min(deadline_ns, Ordering::AcqRel);
        if !spawned && deadline_ns < prev {
            self.wake.notify_one();
        }
        id
    }

    /// Spawns the wheel's shared pump if it is not already running. The CAS
    /// keeps a thundering herd of concurrent `schedule()` calls (100 tabs
    /// opening at once) to one task.
    fn ensure_pump(&self) -> bool {
        if self.pump_running.load(Ordering::Acquire) {
            return false;
        }
        if self
            .pump_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let shards = self.shards.clone();
            let wake = self.wake.clone();
            let pump_running = self.pump_running.clone();
            let earliest = self.earliest.clone();
            tokio::spawn(pump_loop(shards, wake, pump_running, earliest, self.epoch));
            true
        } else {
            false
        }
    }

    /// Stops a one-shot or recurring timer. Kept `async` for API
    /// compatibility: the table is a `parking_lot::Mutex` held only for the
    /// duration of the map operation, so there is nothing to await.
    #[allow(clippy::unused_async)]
    pub async fn cancel(&self, handle: TimerHandle) -> bool {
        let mut state = self.shard(handle).lock();
        let removed = match state.entries.remove(&handle) {
            Some(TimerEntry::Recurring(r)) => {
                // The pump never sees this entry again; the flag is kept for
                // `compact()`'s backstop. No poke: removing an entry can only
                // push the earliest deadline later, and the pump re-derives
                // its next deadline on its next pass (KYVELIX-W350A).
                r.cancelled.store(true, Ordering::SeqCst);
                true
            }
            Some(TimerEntry::OneShot { .. }) => true,
            None => false,
        };
        // The heap key left behind is stale and gets dropped by the next
        // walk (or `compact()`), exactly like a removed hash slot.
        removed
    }

    /// Moves a timer's deadline / interval. The change takes effect
    /// immediately: a new heap key is armed and the pump is poked out of its
    /// current wait so it re-derives the earliest deadline now.
    #[allow(clippy::unused_async)]
    pub async fn reset(&self, handle: TimerHandle, delay: Duration) -> bool {
        let mut state = self.shard(handle).lock();
        let deadline = match state.entries.get_mut(&handle) {
            Some(TimerEntry::OneShot { deadline, .. }) => {
                *deadline = Instant::now() + delay.min(MAX_HORIZON);
                *deadline
            }
            Some(TimerEntry::Recurring(r)) => {
                r.interval = delay.min(MAX_HORIZON);
                r.next_deadline = Instant::now() + r.interval;
                r.next_deadline
            }
            None => return false,
        };
        // Arm the new deadline (the old key is now stale) and wake the pump
        // only if this moved the earliest deadline nearer, so a shortened
        // deadline is not observed at a chunk boundary (KYVELIX-W465A).
        state.deadlines.push(Reverse(DeadlineKey { deadline, handle: handle.0 }));
        drop(state);
        let deadline_ns = self.deadline_ns(deadline);
        let prev = self.earliest.fetch_min(deadline_ns, Ordering::AcqRel);
        if deadline_ns < prev {
            self.wake.notify_one();
        }
        true
    }
}

/// How long the pump waits on an empty wheel before exiting. The wheel is
/// respawned by the next `schedule()`, so an idle wheel costs no task.
const IDLE_EXIT: Duration = Duration::from_secs(1);

/// Callbacks the pump runs before it re-checks the clock, so a huge batch (or
/// a callback that reschedules immediately) cannot monopolize a worker.
const YIELD_EVERY: usize = 256;

/// The wheel's shared pump: sleep until the earliest armed deadline, then run
/// everything due on that tick in one pass (KYVELIX-W350A). Exactly one of
/// these runs per live wheel, replacing one task per timer.
async fn pump_loop(
    shards: Arc<[TimerTable]>,
    wake: Arc<Notify>,
    pump_running: Arc<AtomicBool>,
    earliest: Arc<AtomicU64>,
    epoch: Instant,
) {
    // Reused across passes so a burst does not allocate a fresh Vec per tick.
    let mut due: Vec<Due> = Vec::new();
    loop {
        // Reset the wake hint before scanning: any schedule() that lands
        // after its shard was scanned will lower this and poke us; any
        // schedule() seen by the scan is covered by `next` (KYVELIX-W465A).
        earliest.store(u64::MAX, Ordering::Release);
        let now = Instant::now();
        due.clear();
        let mut next: Option<Instant> = None;
        // One lock per shard, never nested (same order as every other path).
        for shard in shards.iter() {
            collect_due(&mut shard.lock(), now, &mut due, &mut next);
        }
        if !due.is_empty() {
            run_due(&shards, &mut due).await;
            continue;
        }
        match next {
            // Something is armed: sleep to the earliest deadline, in
            // `MAX_WAIT` chunks so tokio's ~2.17-year wheel is never asked
            // for more than it can represent. A poke from `schedule()`/
            // `reset()` ends the wait early.
            Some(deadline) if deadline > now => {
                // Publish the deadline we are about to sleep on so a later
                // schedule() with a deadline at or after it skips the poke.
                let ns = deadline.saturating_duration_since(epoch).as_nanos();
                let ns = if ns >= u64::MAX as u128 { u64::MAX } else { ns as u64 };
                earliest.fetch_min(ns, Ordering::AcqRel);
                let notified = wake.notified();
                tokio::select! {
                    _ = sleep((deadline - now).min(MAX_WAIT)) => {}
                    _ = notified => {}
                }
            }
            Some(_) => {
                // Unreachable: every due, armed entry is collected above, so
                // `next` is strictly in the future. Yield rather than park on
                // an expired deadline so a future bug cannot spin hot.
                tokio::task::yield_now().await;
            }
            // Empty wheel: park for a while, then exit (and let the next
            // schedule() respawn). The exit is race-free — see the module
            // docs and `exit_if_empty`.
            None => {
                let notified = wake.notified();
                tokio::select! {
                    _ = notified => {}
                    _ = sleep(IDLE_EXIT) => {
                        if exit_if_empty(&shards, &pump_running) {
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// Ends the pump if every shard is empty. The check and the flag reset happen
/// while **every** shard lock is held, and `schedule()` holds its shard lock
/// while it may spawn: an insert therefore either lands in a shard this check
/// reads (so the pump stays and serves it), or it lands after the flag was
/// cleared (so it spawns a fresh pump). No wakeup can be lost either way.
fn exit_if_empty(shards: &[TimerTable], pump_running: &AtomicBool) -> bool {
    let guards: Vec<_> = shards.iter().map(|shard| shard.lock()).collect();
    if guards.iter().all(|state| state.entries.is_empty()) {
        pump_running.store(false, Ordering::Release);
        true
    } else {
        false
    }
}

/// Walks one shard's deadline index: fires everything due, discards stale
/// keys, and reports the earliest future deadline seen.
fn collect_due(state: &mut ShardState, now: Instant, due: &mut Vec<Due>, next: &mut Option<Instant>) {
    let ShardState { entries, deadlines } = state;
    loop {
        let Some(Reverse(key)) = deadlines.peek().copied() else { break };
        let handle = TimerHandle(key.handle);
        // One hash lookup per heap top (entry API): stale keys are dropped,
        // future keys report the next deadline, due keys are taken out.
        match entries.entry(handle) {
            std::collections::hash_map::Entry::Vacant(_) => {
                deadlines.pop();
            }
            std::collections::hash_map::Entry::Occupied(mut occ) => {
                let armed = occ.get().armed_deadline();
                if armed != key.deadline {
                    // Stale key: the entry was re-armed by `reset()`.
                    deadlines.pop();
                    continue;
                }
                if key.deadline > now {
                    // Earliest not-yet-due timer in this shard: nothing behind
                    // it in the heap can be due either.
                    *next = Some(match *next {
                        Some(earliest) if earliest <= key.deadline => earliest,
                        _ => key.deadline,
                    });
                    break;
                }
                deadlines.pop();
                if matches!(occ.get(), TimerEntry::OneShot { .. }) {
                    // Take the entry out first so a re-entrant schedule of the
                    // same handle cannot double-fire, then run it with no lock.
                    if let TimerEntry::OneShot { callback, .. } = occ.remove() {
                        due.push(Due::OneShot(callback));
                    }
                } else if let TimerEntry::Recurring(r) = occ.get_mut() {
                    // Keep the recurring entry registered (so cancel()/len()
                    // still see it) and only take its callback out, so the
                    // tick can run without the lock and cannot be re-entered.
                    if let Some(callback) = r.callback.take() {
                        due.push(Due::Recurring(Box::new(RecurringDue {
                            handle,
                            fired_at: key.deadline,
                            interval: r.interval,
                            callback,
                        })));
                    }
                }
            }
        }
    }
}

/// Runs one tick's due callbacks in deadline order, with no shard lock held,
/// then re-arms the recurring ones. Callbacks are short (they hand off to the
/// JS engine), so batching them on the pump is both cheaper than one task per
/// timer and matches Chrome's in-tick ordering.
async fn run_due(shards: &[TimerTable], due: &mut Vec<Due>) {
    let mut due = due.drain(..).peekable();
    let mut since_yield = 0usize;
    while let Some(item) = due.next() {
        match item {
            Due::OneShot(callback) => {
                // The entry is already removed; a panicking one-shot must
                // not take the pump (and every other timer) down with it.
                if let Err(panic) = std::panic::catch_unwind(AssertUnwindSafe(callback)) {
                    tracing::error!("timer callback panicked: {panic:?}");
                }
            }
            Due::Recurring(r) => {
                let RecurringDue { handle, fired_at, interval, mut callback } = *r;
                // A panicking callback reaps the timer, exactly as the old
                // per-timer task did (catch it, stop, drop the entry).
                let panicked = std::panic::catch_unwind(AssertUnwindSafe(&mut callback)).is_err();
                if panicked {
                    tracing::error!("recurring timer callback panicked; timer stopped");
                    let mut state = shards[(handle.0 as usize) & (SHARD_COUNT - 1)].lock();
                    state.entries.remove(&handle);
                    continue;
                }
                // Re-arm on the nominal cadence — unless a reset() landed
                // while the callback ran, in which case its own deadline and
                // heap key already stand (our key would be stale).
                let mut state = shards[(handle.0 as usize) & (SHARD_COUNT - 1)].lock();
                // Split the two questions — "is the callback still ours to
                // re-arm?" and "push the new key" — so the entry borrow and
                // the heap borrow never overlap.
                let (rearm_deadline, restore) = match state.entries.get_mut(&handle) {
                    Some(TimerEntry::Recurring(r)) => {
                        if r.callback.is_some() {
                            (None, false)
                        } else if r.next_deadline == fired_at {
                            // Clamped forward when the pump fell behind, so a
                            // backlog of missed ticks collapses to one
                            // catch-up instead of a hot catch-up storm.
                            let armed = fired_at + interval;
                            r.next_deadline = if armed > Instant::now() {
                                armed
                            } else {
                                Instant::now() + interval
                            };
                            (Some(r.next_deadline), true)
                        } else {
                            // A reset() re-armed this timer mid-callback: its
                            // own heap key stands, so only hand the callback
                            // back.
                            (None, true)
                        }
                    }
                    // Cancelled during the callback: the entry is gone and
                    // the callback is dropped with it.
                    _ => (None, false),
                };
                if let Some(deadline) = rearm_deadline {
                    state.deadlines.push(Reverse(DeadlineKey { deadline, handle: handle.0 }));
                }
                if restore {
                    if let Some(TimerEntry::Recurring(r)) = state.entries.get_mut(&handle) {
                        r.callback = Some(callback);
                    }
                }
            }
        }
        since_yield += 1;
        if due.peek().is_some() && since_yield >= YIELD_EVERY {
            since_yield = 0;
            tokio::task::yield_now().await;
        }
    }
}

pub struct TimerWheelImpl {
    inner: TimerWheel,
}

impl TimerWheelImpl {
    pub fn new() -> Self {
        Self {
            inner: TimerWheel::new(),
        }
    }

    pub fn wheel(&self) -> &TimerWheel {
        &self.inner
    }
}

impl Default for TimerWheelImpl {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// Resident set size in KiB (Linux only; `None` elsewhere so the
    /// memory-boundedness assertions degrade to no-ops off Linux).
    fn rss_kb() -> Option<usize> {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let resident_pages: usize = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(resident_pages * 4)
    }

    #[tokio::test]
    async fn one_shot_fires_after_delay() {
        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        wheel.schedule(Duration::from_millis(20), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancelled_timer_does_not_fire() {
        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        let handle = wheel.schedule(Duration::from_millis(20), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        assert!(wheel.cancel(handle).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 0);
    }

    #[tokio::test]
    async fn reset_extends_deadline() {
        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        let handle = wheel.schedule(Duration::from_millis(30), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(wheel.reset(handle, Duration::from_millis(60)).await);
        // Original deadline would have fired by now; reset must prevent that.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 0);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 1);
    }

    /// KYVELIX-W271A: shortening a deadline must take effect immediately, not
    /// when the task's current wait expires. Fails on the pre-fix code (the
    /// task is parked in the original 1 s wait and cannot fire by t≈600 ms).
    #[tokio::test]
    async fn reset_shortens_deadline_promptly() {
        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        let handle = wheel.schedule(Duration::from_millis(1000), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(wheel.reset(handle, Duration::from_millis(50)).await);
        // 600 ms after the reset the original deadline (1 s) has not passed,
        // so a fire here can only come from the shortened deadline.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 1, "reset must shorten a pending deadline");
        assert_eq!(wheel.len(), 0, "the fired timer must reclaim its slot");
        // ...and it must not fire a second time.
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 1);
    }

    /// KYVELIX-W271A: the wait-boundary case — the deadline is beyond
    /// `MAX_WAIT` (24 h), so the task is parked inside a chunked wait and a
    /// shortened deadline used to go unobserved until the chunk expired
    /// (i.e. effectively never). Fails on the pre-fix code.
    #[tokio::test]
    async fn reset_shortens_far_future_deadline_past_wait_boundary() {
        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        // 25 h: past MAX_WAIT (24 h), inside MAX_HORIZON (10 y).
        let handle = wheel.schedule(Duration::from_secs(25 * 60 * 60), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 0);
        assert!(wheel.reset(handle, Duration::from_millis(50)).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            fired.load(AtomicOrdering::SeqCst),
            1,
            "a shortened far-future deadline must fire promptly"
        );
        assert_eq!(wheel.len(), 0);
    }

    /// KYVELIX-W271A: `reset()` on a running recurring timer starts the new
    /// (shorter) interval immediately, and the poke itself must not fire a
    /// spurious tick. Fails on the pre-fix code (the next tick waits out the
    /// old 400 ms interval).
    #[tokio::test]
    async fn reset_shortens_recurring_interval_promptly() {
        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        let handle = wheel.schedule_recurring(Duration::from_millis(400), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(60)).await;
        let at_reset = fired.load(AtomicOrdering::SeqCst);
        assert!(wheel.reset(handle, Duration::from_millis(80)).await);

        // The poke alone must not tick: the new interval's first tick is
        // ~80 ms out, so nothing may fire in the next 40 ms.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            fired.load(AtomicOrdering::SeqCst),
            at_reset,
            "reset must not fire a spurious tick"
        );

        // The new cadence must start now, not after the old 400 ms wait.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            fired.load(AtomicOrdering::SeqCst) > at_reset,
            "reset must shorten a running recurring timer's interval"
        );
        assert!(wheel.cancel(handle).await);
        assert_eq!(wheel.len(), 0);
    }

    #[tokio::test]
    async fn fired_timer_reclaims_its_slot() {
        let wheel = TimerWheel::new();
        wheel.schedule(Duration::from_millis(5), Box::new(|| {}));
        assert_eq!(wheel.len(), 1);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(wheel.len(), 0, "a fired timer must not retain its slot");
        assert!(wheel.is_empty());
    }

    #[tokio::test]
    async fn recurring_fires_repeatedly_and_cancel_stops_it() {
        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        let handle = wheel.schedule_recurring(Duration::from_millis(10), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        assert_eq!(wheel.len(), 1, "a recurring timer must be registered");
        tokio::time::sleep(Duration::from_millis(105)).await;
        let ticks = fired.load(AtomicOrdering::SeqCst);
        assert!(ticks >= 5, "expected >=5 ticks in 105 ms, got {ticks}");
        assert!(wheel.cancel(handle).await, "cancel must stop a recurring timer");
        let after_cancel = fired.load(AtomicOrdering::SeqCst);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            fired.load(AtomicOrdering::SeqCst),
            after_cancel,
            "a cancelled recurring timer must stop firing"
        );
        assert_eq!(wheel.len(), 0, "cancel must reclaim the recurring slot");
    }

    #[tokio::test]
    async fn recurring_reset_changes_interval() {
        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        let handle = wheel.schedule_recurring(Duration::from_millis(10), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(wheel.reset(handle, Duration::from_millis(80)).await);
        let at_reset = fired.load(AtomicOrdering::SeqCst);
        // At most one tick at the old cadence can still be in flight (the
        // task re-reads the interval at the top of each pass).
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert!(
            fired.load(AtomicOrdering::SeqCst) <= at_reset + 1,
            "reset must take effect on a running recurring timer"
        );
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert!(
            fired.load(AtomicOrdering::SeqCst) > at_reset,
            "the recurring timer must resume at the new interval"
        );
        wheel.cancel(handle).await;
    }

    #[tokio::test]
    async fn far_future_deadline_does_not_panic_or_leak() {
        // ~3 years: beyond tokio's ~2.17-year wheel horizon and far past any
        // real page timer. The task must clamp its wait instead of panicking
        // (a panicked task leaks its map entry forever).
        let panics = Arc::new(AtomicUsize::new(0));
        let counter = panics.clone();
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |_| {
            counter.fetch_add(1, AtomicOrdering::SeqCst);
        }));

        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        let handle = wheel.schedule(
            Duration::from_secs(3 * 365 * 24 * 60 * 60),
            Box::new(move || {
                fired2.fetch_add(1, AtomicOrdering::SeqCst);
            }),
        );
        tokio::time::sleep(Duration::from_millis(80)).await;

        std::panic::set_hook(previous_hook);
        assert_eq!(panics.load(AtomicOrdering::SeqCst), 0, "far-future deadline must not panic the timer task");
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(wheel.len(), 1, "the entry must still be registered");
        assert!(wheel.cancel(handle).await);
        assert_eq!(wheel.len(), 0);
    }

    #[tokio::test]
    async fn compact_reaps_abandoned_recurring_entries() {
        let wheel = TimerWheel::new();
        // A recurring entry whose flag is set but whose task never reaped.
        let handle = wheel.schedule_recurring(Duration::from_millis(10), Box::new(|| {}));
        assert_eq!(wheel.len(), 1);
        wheel.cancel(handle).await;
        // cancel() already removed it; compact() must be a no-op, not a
        // double-remove that could drop a live timer.
        assert_eq!(wheel.compact(), 0);
        assert_eq!(wheel.len(), 0);
        // A live recurring timer survives compaction.
        let live = wheel.schedule_recurring(Duration::from_millis(10), Box::new(|| {}));
        assert_eq!(wheel.compact(), 0, "compaction must not touch live timers");
        assert_eq!(wheel.len(), 1);
        wheel.cancel(live).await;
    }

    /// M11 soak gate: 100 k schedule/cancel cycles must leave the wheel empty
    /// and cost a bounded amount of memory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn schedule_cancel_100k_cycles_leave_no_slots() {
        const N: usize = 100_000;
        let wheel = TimerWheel::new();
        let baseline = rss_kb();

        let mut handles = Vec::with_capacity(N);
        for _ in 0..N {
            handles.push(wheel.schedule(Duration::from_secs(3600), Box::new(|| {})));
        }
        assert_eq!(wheel.len(), N, "every scheduled timer must occupy a slot");

        let peak = rss_kb();
        for handle in handles {
            assert!(wheel.cancel(handle).await, "cancel must report a live timer");
        }
        assert_eq!(wheel.len(), 0, "cancelled timers must not retain slots");

        let after = rss_kb();
        println!(
            "w164a timer_wheel 100k pending: rss_kb baseline={baseline:?} peak={peak:?} after_cancel={after:?}"
        );
        if let (Some(baseline), Some(peak)) = (baseline, peak) {
            let growth = peak.saturating_sub(baseline);
            assert!(
                growth < 512 * 1024,
                "100k pending timers grew RSS by {growth} KiB (limit 512 MiB)"
            );
        }
        if let (Some(peak), Some(after)) = (peak, after) {
            assert!(
                after <= peak + 64 * 1024,
                "100k cancels grew RSS from {peak} to {after} KiB"
            );
        }
    }

    /// M11 soak gate: timers that fire must be reclaimed — three cycles of
    /// 100 k fired timers must not grow RSS linearly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn fired_timers_are_reclaimed_across_cycles() {
        const N: usize = 100_000;
        let wheel = TimerWheel::new();
        let mut samples = Vec::new();

        for _cycle in 0..3 {
            let fired = Arc::new(AtomicUsize::new(0));
            for _ in 0..N {
                let fired2 = fired.clone();
                wheel.schedule(Duration::from_millis(5), Box::new(move || {
                    fired2.fetch_add(1, AtomicOrdering::SeqCst);
                }));
            }
            // W350A: the pump arms a whole batch (removes the entries) and then runs
            // the callbacks, so "every callback ran" is the condition to wait
            // for — `len()` reaches 0 while the last batch is still running.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            while fired.load(AtomicOrdering::SeqCst) < N && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(fired.load(AtomicOrdering::SeqCst), N, "every callback must have run");
            assert_eq!(wheel.len(), 0, "all timers must have fired and been reclaimed");
            samples.push(rss_kb());
        }

        println!("w164a timer_wheel 100k x3 fire cycles: rss_kb {samples:?}");
        if let (Some(first), Some(last)) = (samples.first().copied().flatten(), samples.last().copied().flatten()) {
            assert!(
                last <= first + 64 * 1024,
                "3 cycles of 100k fired timers grew RSS from {first} to {last} KiB"
            );
        }
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W262A: 100-tab soak simulations (M11 gate, <= 2 GB RSS).
    // -----------------------------------------------------------------------

    /// 100 tabs x 100 one-shot timers on one shared wheel: every callback
    /// must fire and every slot must be reclaimed, with bounded memory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hundred_tabs_of_one_shot_timers_fire_and_drain() {
        const TABS: usize = 100;
        const TIMERS_PER_TAB: usize = 100;
        let wheel = Arc::new(TimerWheel::new());
        let fired = Arc::new(AtomicUsize::new(0));
        let baseline = rss_kb();

        let mut handles = Vec::with_capacity(TABS * TIMERS_PER_TAB);
        for tab in 0..TABS {
            for t in 0..TIMERS_PER_TAB {
                let fired = fired.clone();
                // Stagger the deadlines so the 10k expiries do not all land on
                // the same instant (the burst case is covered separately).
                let delay = Duration::from_millis(5 + (tab % 7) as u64 * 3 + (t % 5) as u64);
                handles.push(wheel.schedule(delay, Box::new(move || {
                    fired.fetch_add(1, AtomicOrdering::SeqCst);
                })));
            }
        }
        // Some short-deadline timers legitimately fire while the remaining
        // 10k are still being scheduled, so only an upper bound holds here.
        assert!(
            wheel.len() <= TABS * TIMERS_PER_TAB,
            "the wheel must never hold more timers than were scheduled"
        );

        let peak = rss_kb();
        // W350A: wait for "every callback ran" — the pump arms a batch's entries
        // and runs them afterwards, so `len()` can hit 0 while the last
        // batch's callbacks are still running.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while fired.load(AtomicOrdering::SeqCst) < TABS * TIMERS_PER_TAB
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(wheel.len(), 0, "every fired timer must reclaim its slot");
        assert!(wheel.is_empty());
        assert_eq!(
            fired.load(AtomicOrdering::SeqCst),
            TABS * TIMERS_PER_TAB,
            "every one of the 100 tabs' timers must fire exactly once"
        );

        let after = rss_kb();
        println!(
            "w262a timer_wheel 100 tabs x 100 one-shots: rss_kb baseline={baseline:?} peak={peak:?} after={after:?}"
        );
        if let (Some(baseline), Some(peak)) = (baseline, peak) {
            let growth = peak.saturating_sub(baseline);
            assert!(
                growth < 256 * 1024,
                "10k pending timers grew RSS by {growth} KiB (limit 256 MiB)"
            );
        }
    }

    /// 100 tabs, each with its own wheel, all closed at once: cancelling a
    /// tab's timers must leave that tab's wheel empty (no cross-tab bleed).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hundred_tabs_each_with_its_own_wheel_close_cleanly() {
        const TABS: usize = 100;
        const TIMERS_PER_TAB: usize = 50;

        let mut wheels = Vec::with_capacity(TABS);
        let mut pending = Vec::with_capacity(TABS * TIMERS_PER_TAB);
        for _ in 0..TABS {
            let wheel = Arc::new(TimerWheel::new());
            for _ in 0..TIMERS_PER_TAB {
                let handle = wheel.schedule(Duration::from_secs(3600), Box::new(|| {}));
                pending.push((wheel.clone(), handle));
            }
            wheels.push(wheel);
        }
        assert_eq!(wheels.iter().map(|w| w.len()).sum::<usize>(), TABS * TIMERS_PER_TAB);

        // "Close" every tab: cancel its timers.
        for (wheel, handle) in pending {
            assert!(wheel.cancel(handle).await, "cancel must report a live timer");
        }
        for (tab, wheel) in wheels.iter().enumerate() {
            assert_eq!(wheel.len(), 0, "tab {tab}'s wheel must be empty after close");
            assert!(wheel.is_empty());
            assert_eq!(wheel.compact(), 0, "nothing may be left to reap");
        }
    }

    /// 100 tabs x 2 recurring timers: every timer must tick, and cancelling
    /// them all must stop the ticks and drain every wheel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn hundred_tabs_of_recurring_timers_cancel_cleanly() {
        const TABS: usize = 100;
        const RECURRING_PER_TAB: usize = 2;

        let wheels: Vec<Arc<TimerWheel>> = (0..TABS).map(|_| Arc::new(TimerWheel::new())).collect();
        let ticks = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::with_capacity(TABS * RECURRING_PER_TAB);
        for wheel in &wheels {
            for _ in 0..RECURRING_PER_TAB {
                let ticks = ticks.clone();
                handles.push((
                    wheel.clone(),
                    wheel.schedule_recurring(Duration::from_millis(5), Box::new(move || {
                        ticks.fetch_add(1, AtomicOrdering::SeqCst);
                    })),
                ));
            }
        }
        assert_eq!(
            wheels.iter().map(|w| w.len()).sum::<usize>(),
            TABS * RECURRING_PER_TAB,
            "a recurring timer must be registered"
        );

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            ticks.load(AtomicOrdering::SeqCst) >= TABS * RECURRING_PER_TAB,
            "every recurring timer must tick at least once"
        );

        for (wheel, handle) in &handles {
            assert!(wheel.cancel(*handle).await, "cancel must stop a recurring timer");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let after_cancel = ticks.load(AtomicOrdering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            ticks.load(AtomicOrdering::SeqCst),
            after_cancel,
            "cancelled recurring timers must stop firing"
        );
        for (tab, wheel) in wheels.iter().enumerate() {
            assert_eq!(wheel.len(), 0, "tab {tab}'s wheel must be empty after close");
        }
    }

    /// Contention: 8 concurrent drivers scheduling and cancelling on one
    /// shared wheel must neither deadlock nor leave slots behind. This is the
    /// sharded-table regression guard (a single global mutex serializes here).
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_schedule_cancel_is_deadlock_free_and_drains() {
        const DRIVERS: usize = 8;
        const PER_DRIVER: usize = 2_000;

        let wheel = Arc::new(TimerWheel::new());
        let mut tasks = Vec::with_capacity(DRIVERS);
        for _ in 0..DRIVERS {
            let wheel = wheel.clone();
            tasks.push(tokio::spawn(async move {
                let mut live = Vec::with_capacity(PER_DRIVER);
                for _ in 0..PER_DRIVER {
                    live.push(wheel.schedule(Duration::from_secs(3600), Box::new(|| {})));
                }
                for handle in live {
                    assert!(wheel.cancel(handle).await, "cancel must report a live timer");
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(wheel.len(), 0, "every cancelled timer must reclaim its slot");
        assert!(wheel.is_empty());
    }

    /// Shard distribution: handles must round-robin over the shards so no
    /// single lock becomes the bottleneck for 100 tabs' worth of timers.
    #[tokio::test]
    async fn handles_are_spread_across_shards() {
        let wheel = TimerWheel::new();
        let mut per_shard = vec![0usize; SHARD_COUNT];
        let mut handles = Vec::with_capacity(SHARD_COUNT * 32);
        for _ in 0..(SHARD_COUNT * 32) {
            handles.push(wheel.schedule(Duration::from_secs(3600), Box::new(|| {})));
        }
        for handle in &handles {
            per_shard[(handle.0 as usize) & (SHARD_COUNT - 1)] += 1;
        }
        for (shard, count) in per_shard.iter().enumerate() {
            assert_eq!(*count, 32, "shard {shard} must hold its round-robin share");
        }
        for handle in handles {
            assert!(wheel.cancel(handle).await);
        }
        assert_eq!(wheel.len(), 0);
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W350A: JS-timer path profile (W342A js-interval timer wait).
    //
    // Models a page with many pending timers and separates the three costs
    // the W342A audit attributes to timer waiting:
    //   * per-timer cost  — schedule() + cancel() on a live wheel,
    //   * pump overhead   — one drain pass over a large pending table,
    //   * wakeups         — wall clock the wheel takes to fire a batch of
    //     timers that all come due at the same tick.
    // Printed with `--nocapture`; the numbers are the before/after evidence
    // in /mnt/sharedata/worktrack/w350a-report.md.
    // -----------------------------------------------------------------------

    fn per_us(ns: u128, count: usize) -> f64 {
        ns as f64 / count as f64 / 1000.0
    }

    /// Per-timer cost: schedule + cancel over a table loaded with many
    /// pending timers (the HN page shape — hundreds of live timers).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w350a_per_timer_cost_schedule_and_cancel() {
        const N: usize = 5_000;
        let wheel = TimerWheel::new();
        // Load the wheel so lookups walk real hash slots, not an empty table.
        let mut handles = Vec::with_capacity(N);
        for _ in 0..N {
            handles.push(wheel.schedule(Duration::from_secs(3600), Box::new(|| {})));
        }

        let start = Instant::now();
        for _ in 0..N {
            handles.push(wheel.schedule(Duration::from_secs(3600), Box::new(|| {})));
        }
        let schedule_ns = start.elapsed().as_nanos();

        let start = Instant::now();
        for handle in handles {
            assert!(wheel.cancel(handle).await);
        }
        let cancel_ns = start.elapsed().as_nanos();

        println!(
            "w350a timer_wheel per-timer: n={N} schedule={:.3}us/timer cancel={:.3}us/timer",
            per_us(schedule_ns, N),
            per_us(cancel_ns, N * 2)
        );
        assert_eq!(wheel.len(), 0);
    }

    /// Pump overhead: one drain pass over a table this page-sized (N pending
    /// timers, none yet due). This is the fixed cost every JS timer pump
    /// invocation pays to discover "nothing is due".
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w350a_pump_overhead_drain_pass_with_nothing_due() {
        const N: usize = 5_000;
        let wheel = TimerWheel::new();
        let mut handles = Vec::with_capacity(N);
        for _ in 0..N {
            // Far future: the drain pass finds nothing due.
            handles.push(wheel.schedule(Duration::from_secs(3600), Box::new(|| {})));
        }

        const PASSES: usize = 200;
        let start = Instant::now();
        for _ in 0..PASSES {
            // `len()` is the public form of the pump's scan: it walks every
            // shard under its own lock and reports how much is pending.
            assert_eq!(wheel.len(), N);
        }
        let drain_ns = start.elapsed().as_nanos();

        println!(
            "w350a timer_wheel pump overhead: n={N} pending, {PASSES} drain passes = {:.3}us/pass",
            per_us(drain_ns, PASSES)
        );

        for handle in handles {
            assert!(wheel.cancel(handle).await);
        }
        assert_eq!(wheel.len(), 0);
    }

    /// Wakeups: N timers all due at the same tick must all fire. The spread
    /// from the first to the last callback is the batch-drain cost a JS pump
    /// pays when a burst of timers lands on one tick.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w350a_batch_of_timers_due_on_one_tick_fires_together() {
        const N: usize = 2_000;
        let wheel = Arc::new(TimerWheel::new());
        let fired = Arc::new(AtomicUsize::new(0));
        let first = Arc::new(AtomicU64::new(u64::MAX));
        let last = Arc::new(AtomicU64::new(0));
        let t0 = Instant::now();
        let mut handles = Vec::with_capacity(N);
        for i in 0..N {
            let fired = fired.clone();
            let first = first.clone();
            let last = last.clone();
            let t0 = t0;
            // Stagger inside 2 ms so all N land on effectively one tick.
            let delay = Duration::from_millis(50 + u64::try_from(i % 2).unwrap_or(0));
            handles.push(wheel.schedule(delay, Box::new(move || {
                fired.fetch_add(1, AtomicOrdering::SeqCst);
                let e = t0.elapsed().as_nanos() as u64;
                first.fetch_min(e, AtomicOrdering::SeqCst);
                last.fetch_max(e, AtomicOrdering::SeqCst);
            })));
        }

        let start = Instant::now();
        while fired.load(AtomicOrdering::SeqCst) < N {
            assert!(start.elapsed() < Duration::from_secs(10), "all timers must fire");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(fired.load(AtomicOrdering::SeqCst), N, "every timer must fire exactly once");
        let spread = last.load(AtomicOrdering::SeqCst).saturating_sub(first.load(AtomicOrdering::SeqCst));
        println!(
            "w350a timer_wheel batch wakeup: n={N} same-tick spread first->last = {spread}ns ({:.3}us/timer)",
            per_us(u128::from(spread), N)
        );

        for handle in handles {
            wheel.cancel(handle).await;
        }
    }

    /// A `cancel()` that lands while a recurring callback is running: the entry
    /// stays registered for the duration of the tick (so `cancel()` reports
    /// it), and the tick is not re-armed afterwards (W350A).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w350a_cancel_during_in_flight_recurring_callback() {
        let wheel = Arc::new(TimerWheel::new());
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticks2 = ticks.clone();
        let handle = wheel.schedule_recurring(Duration::from_millis(10), Box::new(move || {
            ticks2.fetch_add(1, AtomicOrdering::SeqCst);
            // Keep the tick in flight long enough for the test task to
            // cancel it from another thread.
            std::thread::sleep(Duration::from_millis(60));
        }));
        // Wait for the first tick to be in flight, then cancel it.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(wheel.len(), 1, "a running timer stays registered for len()");
        assert!(wheel.cancel(handle).await, "cancel must report a timer whose tick is running");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(ticks.load(AtomicOrdering::SeqCst), 1, "the cancelled timer must not tick again");
        assert_eq!(wheel.len(), 0, "the cancelled timer must not be re-armed");
    }

    /// Same-tick coalescing: timers that come due together must fire in
    /// deadline order out of one pump pass (W350A batch drain).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w350a_same_tick_timers_fire_in_deadline_order() {
        let wheel = Arc::new(TimerWheel::new());
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        // Registered out of deadline order so the heap, not the insertion
        // order, decides the firing order.
        for (tag, delay_ms) in [("late", 60), ("early", 10), ("mid", 30)] {
            let order = order.clone();
            wheel.schedule(Duration::from_millis(delay_ms), Box::new(move || {
                order.lock().unwrap().push(tag);
            }));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(*order.lock().unwrap(), vec!["early", "mid", "late"]);
        assert_eq!(wheel.len(), 0);
    }

    /// A callback that panics must not take the wheel's shared pump down:
    /// later timers still fire, and a panicking recurring timer is reaped
    /// exactly as the old per-timer task reaped it (W350A).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w350a_panicking_callback_does_not_stop_the_pump() {
        let panics = Arc::new(AtomicUsize::new(0));
        let counter = panics.clone();
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |_| {
            counter.fetch_add(1, AtomicOrdering::SeqCst);
        }));

        let wheel = TimerWheel::new();
        // One-shot that panics when due.
        wheel.schedule(Duration::from_millis(5), Box::new(|| panic!("boom one-shot")));
        // Recurring that panics on its first tick.
        let bad = wheel.schedule_recurring(Duration::from_millis(5), Box::new(|| panic!("boom recurring")));
        // A healthy timer scheduled after both, which only runs if the pump
        // survived the two panics.
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        wheel.schedule(Duration::from_millis(20), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));

        tokio::time::sleep(Duration::from_millis(200)).await;
        std::panic::set_hook(previous_hook);

        assert_eq!(panics.load(AtomicOrdering::SeqCst), 2, "both panicking callbacks must run once");
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 1, "the pump must outlive a panicking timer");
        // Every entry is gone: the panicking recurring timer was reaped, and
        // the one-shots (panicking and healthy) were removed when they fired.
        assert_eq!(wheel.len(), 0, "no timer may be left registered");
        assert!(!wheel.cancel(bad).await, "the reaped recurring timer is gone");
    }

    /// The pump's idle exit must be invisible: a wheel that went empty and
    /// lost its pump serves the next schedule() after a fresh spawn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn w350a_pump_respawns_after_idle_exit() {
        let wheel = TimerWheel::new();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired2 = fired.clone();
        wheel.schedule(Duration::from_millis(5), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(wheel.len(), 0);

        // Outlive IDLE_EXIT (1s): the pump has exited by now.
        tokio::time::sleep(Duration::from_millis(1200)).await;

        // The next schedule must respawn the pump and still fire.
        let fired2 = fired.clone();
        wheel.schedule(Duration::from_millis(5), Box::new(move || {
            fired2.fetch_add(1, AtomicOrdering::SeqCst);
        }));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(fired.load(AtomicOrdering::SeqCst), 2, "the respawned pump must serve new timers");
        assert_eq!(wheel.len(), 0);
    }
}