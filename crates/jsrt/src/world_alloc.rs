//! KYVELIX-W737A — per-world QuickJS allocator (`JS_NewRuntime2`).
//!
//! ## Why
//!
//! W695A/W697A measured the closed-tab retention P0: 200 sequential
//! create → navigate → close cycles climb **linearly** (~1.2 MB/cycle,
//! 261.1 MB at 200) with no plateau, while 200 navigations inside ONE target
//! plateau at 37.5 MB and `about:blank` cycles stay at 26.9 MB. Live-gdb
//! `malloc_info` on the leaking engine showed the process holding
//! 11.6–13.7 MB *in use* while RSS was 146 MB, with 64 MB-aligned regions
//! that begin with a glibc `heap_info` record: the missing 117 MB is **free
//! space in non-main glibc arenas**, and `malloc_trim(0)` returns 0.07 MB of
//! it. `MALLOC_ARENA_MAX=1`, `MALLOC_MMAP_THRESHOLD_`, `MALLOC_TRIM_THRESHOLD_`
//! and `mallopt()` all left the slope unchanged (1.07 → 1.21 MB/cycle).
//!
//! Root cause: every world is a fresh `JSRuntime` + `JSContext` built and
//! destroyed on a tokio worker thread, allocating through the process-wide
//! glibc allocator. A freed world leaves its arena space behind; glibc cannot
//! hand a non-main arena back to the OS, so each closed tab keeps its
//! high-water mark.
//!
//! ## What
//!
//! QuickJS-NG lets a host supply the allocator:
//! `JS_NewRuntime2(const JSMallocFunctions *mf, void *opaque)`
//! (`csrc/quickjs.h`). This module hands every world its **own** allocator —
//! bump/slab allocation over private `mmap` regions plus size-class free
//! lists — so `JS_FreeRuntime` + [`release`] unmaps the whole world in one
//! pass. Nothing a world allocates ever reaches glibc, and closing a world
//! returns its pages to the OS deterministically (no arena, no `malloc_trim`
//! dependency).
//!
//! Opt-in today (`KYVELIX_QJS_WORLD_ALLOC=1`): it fixes the *JS half* of the
//! retention problem completely, but W737A measured that the JS half is not
//! the retainer — read the measurement table below before turning it on.
//!
//! Layout of one block (`ALIGN` = 16 = `max_align_t` on x86_64):
//!
//! ```text
//!   base          payload (= base + HDR, 16-byte aligned)
//!   |             |
//!   v             v
//!   +-------------+-----------------------------+
//!   | size | magic|  user bytes                 |
//!   +-------------+-----------------------------+
//!    \___ Hdr ____/
//! ```
//!
//! `size` is the **usable** size of the block (never less than the request),
//! which is exactly what `js_malloc_usable_size` must report: QuickJS adds it
//! to `malloc_state.malloc_size` on allocation and subtracts the same value on
//! free (`js_malloc_rt` / `js_free_rt` / `js_realloc_rt` in `csrc/quickjs.c`),
//! so it must be stable for a given live block and may change only when the
//! block is moved. `magic` makes a foreign/corrupt pointer a no-op leak
//! instead of a crash.
//!
//! - Requests ≤ `SMALL_MAX` (8 KiB) are class-rounded to 16 bytes and bump
//!   allocated from 256 KiB slabs; freed blocks go on the class's free list
//!   and are reused (first-fit, O(1)).
//! - Larger requests get their own page-rounded `mmap` region and are
//!   `munmap`ed on free, except for a small bounded cache
//!   (`LARGE_RETAIN_MAX` / `LARGE_CACHE_MAX`) that absorbs the
//!   alloc/free pairs of large transient buffers (bytecode blobs, JSON
//!   payloads) without a syscall round trip each time.
//! - [`release`] unmaps every slab and cached large block after
//!   `JS_FreeRuntime`, then frees the allocator state itself (which lives in
//!   the **system** allocator, not in the slabs).
//!
//! ## Kill switch (default OFF — measured, see below)
//!
//! `KYVELIX_QJS_WORLD_ALLOC=1` enables the per-world allocator;
//! unset/`0` keeps the stock QuickJS allocator (`JS_NewRuntime`). The switch
//! is read once per process (cold path).
//!
//! ## Measured on the W737A pin (`5d369cee…`, artifact-only runs)
//!
//! | run | allocator ON | allocator OFF |
//! |---|---|---|
//! | 200 create/nav/close cycles (QJS, 5-page corpus) | 311.0 MB, +102 MB tail | 264.7 MB, +84.9 MB tail |
//! | 40 cycles, `about:blank` | **20.1 MB, flat from cycle 10** | (W695A: 26.9 MB / 100 cyc) |
//! | 100-tab soak (QJS, data corpus) | 1386.3 MB / 14,086 kB·tab⁻¹ | 1112.7 MB / 11,280 kB·tab⁻¹ |
//! | TTE example / HN / wiki | 130.8 / 622.1 / 786.8 ms | (W730A refreeze: 46.6 / 672.9 / 846.4) |
//!
//! The allocator does exactly what it was built to do — the JS heap leaves
//! glibc entirely and a closed world returns every page (the blank control is
//! the proof: 20.1 MB flat, slab count back to 0 after every close) — but the
//! **closed-tab retention is not the JS heap**: with the JS heap fully off
//! glibc the corpus slope is unchanged (1.45 vs 1.20 MB/cycle), so the
//! retainer is *host-side* per-world allocation (the DOM/native-adapter
//! bridge's Rust-side buffers) fragmenting glibc's non-main arenas, which a
//! QuickJS allocator cannot reach. It also costs +25% on the 100-tab soak,
//! because a per-world arena cannot share the prelude-install transient
//! across tabs the way one shared glibc heap does.
//!
//! So the default stays OFF: this path is correct, tested, and the right
//! foundation for the real fix (route the host-side per-world allocations
//! through the same arena, or give worlds an arena that purges emptied slabs
//! mid-life), but it is not a net win on its own.
//!
//! Non-unix targets have no `mmap` here and always use the stock allocator.

use core::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

/// `KYVELIX_QJS_WORLD_ALLOC=1` — per-world allocator on? Default **off**
/// (see the module docs for the W737A measurements that decided it); `1`
/// enables it. Read once per process (cold path).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var_os("KYVELIX_QJS_WORLD_ALLOC") {
        Some(value) => {
            let text = value.to_string_lossy();
            let trimmed = text.trim();
            !trimmed.is_empty() && trimmed != "0"
        }
        None => false,
    })
}

/// Bytes currently mapped by **all** world allocators in the process.
///
/// Diagnostics: it proves a dropped world returns its slabs (the counter goes
/// back down) rather than parking them in a glibc arena — the W695A/W697A
/// closed-tab retention signature.
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Process-wide live mapped bytes of every world allocator.
///
/// Zero on a build/host where the per-world allocator is off (kill switch or
/// non-unix target). A create → use → drop world must leave this at its
/// pre-world value.
pub fn live_bytes_total() -> usize {
    LIVE_BYTES.load(Ordering::Relaxed)
}

#[cfg(unix)]
pub(crate) use unix_impl::{begin, live_bytes, new_runtime, release, WorldAlloc};

#[cfg(not(unix))]
pub(crate) use stub_impl::{begin, live_bytes, new_runtime, release, WorldAlloc};

// ---------------------------------------------------------------------------
// unix: mmap slab allocator
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod unix_impl {
    use super::{c_void, AtomicUsize, NonNull, Ordering, LIVE_BYTES};
    use crate::ffi;

    /// Block alignment: `max_align_t` on every 64-bit unix target.
    const ALIGN: usize = 16;
    /// Per-block header: `size` (usable bytes) + `magic`.
    const HDR: usize = 16;
    /// Header magic ("KYVLXWOR"); a mismatch means "not ours".
    const MAGIC: u64 = 0x4b59_564c_5857_4f52;
    /// Largest request served from the size-class slabs (8 KiB).
    const SMALL_MAX: usize = 8 * 1024;
    /// Number of 16-byte size classes (`SMALL_MAX / ALIGN`).
    const NCLASS: usize = SMALL_MAX / ALIGN;
    /// Bump-slab size (256 KiB): big enough that slab churn is amortised,
    /// small enough that one world's fragmentation tail stays bounded.
    const SLAB: usize = 256 * 1024;
    /// Page size used for the large-block rounding (mmap rounds up anyway;
    /// rounding here keeps `usable + HDR` == the mapped length, which is what
    /// `munmap` needs).
    const PAGE: usize = 4096;
    /// Freed large blocks are kept for reuse up to this many bytes per world
    /// (beyond that they are `munmap`ed immediately). Kept small on purpose:
    /// 100 live tabs pay this per world, and the point of the allocator is a
    /// bounded footprint, not a big buffer cache.
    const LARGE_RETAIN_MAX: usize = 1024 * 1024;
    /// ... and up to this many cached blocks.
    const LARGE_CACHE_MAX: usize = 8;
    /// Reject absurd requests before the size arithmetic (QuickJS treats a
    /// null return as `InternalError: out of memory`).
    const MAX_ALLOC: usize = isize::MAX as usize - 2 * PAGE;

    #[inline]
    fn round_up(value: usize, align: usize) -> usize {
        // `align` is always a power of two here.
        (value + align - 1) & !(align - 1)
    }

    #[repr(C)]
    struct Hdr {
        size: u64,
        magic: u64,
    }

    /// Usable size recorded in `ptr`'s header, or `0` when the block is not
    /// one of ours (foreign pointer / corrupted header).
    ///
    /// # Safety
    /// `ptr` must be null or point at (at least) the 16 bytes preceding a
    /// live payload from this allocator. Reading a foreign pointer's
    /// preceding bytes is the documented risk of QuickJS's opaque-free
    /// `js_malloc_usable_size` hook; nothing in the engine passes foreign
    /// pointers to it.
    #[inline]
    unsafe fn usable_of(ptr: *const u8) -> usize {
        if ptr.is_null() {
            return 0;
        }
        let hdr = ptr.sub(HDR) as *const Hdr;
        if (*hdr).magic != MAGIC {
            return 0;
        }
        (*hdr).size as usize
    }

    #[inline]
    unsafe fn write_hdr(base: *mut u8, usable: usize) {
        let hdr = base as *mut Hdr;
        (*hdr).size = usable as u64;
        (*hdr).magic = MAGIC;
    }

    /// One world's allocator state.
    ///
    /// Not `Sync`-shared: a QuickJS runtime is single-threaded by contract
    /// (jsrt's W140A affinity guard), so every call into these methods comes
    /// from the thread that owns the runtime. The state itself is boxed with
    /// the **system** allocator so [`release`] can free it after unmapping
    /// the slabs.
    pub(crate) struct WorldAlloc {
        /// `(base, len)` of every live bump slab, unmapped by `release`.
        slabs: Vec<(*mut u8, usize)>,
        /// Bump cursor inside the newest slab.
        cur: *mut u8,
        /// Bytes left in the newest slab.
        cur_left: usize,
        /// Free lists per 16-byte size class (index `class - 1`); each freed
        /// block's first 8 payload bytes hold the next pointer.
        small: [*mut u8; NCLASS],
        /// Cached freed large blocks: `(base, usable)`.
        large: Vec<(*mut u8, usize)>,
        /// Bytes held by `large`.
        large_retained: usize,
        /// Total bytes this world has mapped (live slabs + live large
        /// blocks).
        total: usize,
    }

    impl WorldAlloc {
        fn new() -> Self {
            Self {
                slabs: Vec::new(),
                cur: std::ptr::null_mut(),
                cur_left: 0,
                small: [std::ptr::null_mut(); NCLASS],
                large: Vec::new(),
                large_retained: 0,
                total: 0,
            }
        }

        unsafe fn map(len: usize) -> *mut u8 {
            let p = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            );
            if p == libc::MAP_FAILED {
                std::ptr::null_mut()
            } else {
                LIVE_BYTES.fetch_add(len, Ordering::Relaxed);
                p as *mut u8
            }
        }

        unsafe fn unmap(base: *mut u8, len: usize) {
            if base.is_null() {
                return;
            }
            if libc::munmap(base as *mut c_void, len) == 0 {
                LIVE_BYTES.fetch_sub(len, Ordering::Relaxed);
            }
        }

        /// Bump `total` bytes (16-byte multiple) out of a slab, mapping a new
        /// slab when the current one is exhausted. Returns the block base
        /// (header address, 16-byte aligned).
        unsafe fn bump(&mut self, total: usize) -> *mut u8 {
            if self.cur_left >= total {
                let p = self.cur;
                self.cur = p.add(total);
                self.cur_left -= total;
                return p;
            }
            let want = if total > SLAB { total } else { SLAB };
            let len = round_up(want, PAGE);
            let base = Self::map(len);
            if base.is_null() {
                return std::ptr::null_mut();
            }
            self.total += len;
            self.slabs.push((base, len));
            self.cur = base.add(total);
            self.cur_left = len - total;
            base
        }

        /// Allocate `size` bytes; `zero` gives `calloc` semantics.
        unsafe fn alloc(&mut self, size: usize, zero: bool) -> *mut u8 {
            if size == 0 || size > MAX_ALLOC {
                return std::ptr::null_mut();
            }
            if size <= SMALL_MAX {
                let class = (size + ALIGN - 1) / ALIGN;
                let idx = class - 1;
                let head = self.small[idx];
                if !head.is_null() {
                    self.small[idx] = *(head as *const *mut u8);
                    if zero {
                        std::ptr::write_bytes(head, 0, class * ALIGN);
                    }
                    return head;
                }
                let usable = class * ALIGN;
                let base = self.bump(usable + HDR);
                if base.is_null() {
                    return std::ptr::null_mut();
                }
                write_hdr(base, usable);
                let payload = base.add(HDR);
                if zero {
                    std::ptr::write_bytes(payload, 0, usable);
                }
                return payload;
            }
            // Large: smallest cached block that fits.
            let mut best: Option<usize> = None;
            for (i, (_, cap)) in self.large.iter().enumerate() {
                if *cap >= size && best.map_or(true, |b| *cap < self.large[b].1) {
                    best = Some(i);
                }
            }
            if let Some(i) = best {
                let (base, cap) = self.large.swap_remove(i);
                self.large_retained -= cap;
                write_hdr(base, cap);
                let payload = base.add(HDR);
                if zero {
                    std::ptr::write_bytes(payload, 0, size);
                }
                return payload;
            }
            let len = round_up(HDR + size, PAGE);
            let base = Self::map(len);
            if base.is_null() {
                return std::ptr::null_mut();
            }
            self.total += len;
            write_hdr(base, len - HDR);
            let payload = base.add(HDR);
            if zero {
                std::ptr::write_bytes(payload, 0, size);
            }
            payload
        }

        unsafe fn free(&mut self, ptr: *mut u8) {
            if ptr.is_null() {
                return;
            }
            let usable = usable_of(ptr);
            if usable == 0 {
                // Not ours (or a corrupted header): leak it rather than
                // corrupt the free lists / unmap a foreign region.
                return;
            }
            if usable <= SMALL_MAX && usable % ALIGN == 0 {
                let idx = usable / ALIGN - 1;
                *(ptr as *mut *mut u8) = self.small[idx];
                self.small[idx] = ptr;
                return;
            }
            let base = ptr.sub(HDR);
            let len = usable + HDR;
            if self.large_retained + usable <= LARGE_RETAIN_MAX
                && self.large.len() < LARGE_CACHE_MAX
            {
                self.large.push((base, usable));
                self.large_retained += usable;
            } else {
                self.total -= len;
                Self::unmap(base, len);
            }
        }

        unsafe fn realloc(&mut self, ptr: *mut u8, size: usize) -> *mut u8 {
            if ptr.is_null() {
                return self.alloc(size, false);
            }
            if size == 0 {
                self.free(ptr);
                return std::ptr::null_mut();
            }
            let old = usable_of(ptr);
            if old == 0 {
                // Foreign pointer: hand back a fresh block (cannot copy).
                return self.alloc(size, false);
            }
            if size <= old {
                // Shrink (or exact) in place: the header keeps the OLD usable
                // size, so QuickJS's `malloc_size` accounting (old_size read
                // before the call, usable_size(new) after) stays consistent.
                return ptr;
            }
            let newp = self.alloc(size, false);
            if newp.is_null() {
                return std::ptr::null_mut();
            }
            std::ptr::copy_nonoverlapping(ptr, newp, old);
            self.free(ptr);
            newp
        }
    }

    unsafe extern "C" fn wa_calloc(opaque: *mut c_void, count: usize, size: usize) -> *mut c_void {
        let state = opaque as *mut WorldAlloc;
        if state.is_null() {
            return std::ptr::null_mut();
        }
        let total = match count.checked_mul(size) {
            Some(total) => total,
            None => return std::ptr::null_mut(),
        };
        if total == 0 {
            return std::ptr::null_mut();
        }
        (*state).alloc(total, true).cast()
    }

    unsafe extern "C" fn wa_malloc(opaque: *mut c_void, size: usize) -> *mut c_void {
        let state = opaque as *mut WorldAlloc;
        if state.is_null() {
            return std::ptr::null_mut();
        }
        (*state).alloc(size, false).cast()
    }

    unsafe extern "C" fn wa_free(opaque: *mut c_void, ptr: *mut c_void) {
        let state = opaque as *mut WorldAlloc;
        if state.is_null() || ptr.is_null() {
            return;
        }
        (*state).free(ptr as *mut u8);
    }

    unsafe extern "C" fn wa_realloc(
        opaque: *mut c_void,
        ptr: *mut c_void,
        size: usize,
    ) -> *mut c_void {
        let state = opaque as *mut WorldAlloc;
        if state.is_null() {
            return std::ptr::null_mut();
        }
        (*state).realloc(ptr as *mut u8, size).cast()
    }

    unsafe extern "C" fn wa_usable_size(ptr: *const c_void) -> usize {
        usable_of(ptr as *const u8)
    }

    /// `JSMallocFunctions` (verbatim order from `csrc/quickjs.h`).
    #[repr(C)]
    struct JSMallocFunctions {
        js_calloc: unsafe extern "C" fn(*mut c_void, usize, usize) -> *mut c_void,
        js_malloc: unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void,
        js_free: unsafe extern "C" fn(*mut c_void, *mut c_void),
        js_realloc: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void,
        js_malloc_usable_size: unsafe extern "C" fn(*const c_void) -> usize,
    }

    static MF: JSMallocFunctions = JSMallocFunctions {
        js_calloc: wa_calloc,
        js_malloc: wa_malloc,
        js_free: wa_free,
        js_realloc: wa_realloc,
        js_malloc_usable_size: wa_usable_size,
    };

    // `JS_NewRuntime2` is `JS_EXTERN` in the vendored header but not yet
    // declared by the `quickjs-ng` Rust bindings; declared here so the change
    // stays inside jsrt (same pattern as `gc.rs` / `runtime.rs`).
    extern "C" {
        fn JS_NewRuntime2(mf: *const JSMallocFunctions, opaque: *mut c_void)
            -> *mut ffi::JSRuntime;
    }

    /// Allocate a fresh allocator state, or `None` when the kill switch is
    /// off.
    pub(crate) fn begin() -> Option<NonNull<WorldAlloc>> {
        if !super::enabled() {
            return None;
        }
        NonNull::new(Box::into_raw(Box::new(WorldAlloc::new())))
    }

    /// Create a runtime whose whole heap lives in `state`'s slabs.
    ///
    /// # Safety
    /// `state` must be a live [`begin`] result that is not passed to this
    /// function twice, and the returned runtime must be freed with
    /// `JS_FreeRuntime` before [`release`].
    pub(crate) unsafe fn new_runtime(state: NonNull<WorldAlloc>) -> *mut ffi::JSRuntime {
        JS_NewRuntime2(&MF, state.as_ptr().cast())
    }

    /// Mapped bytes of one world allocator (diagnostics/tests).
    pub(crate) fn live_bytes(state: NonNull<WorldAlloc>) -> usize {
        // SAFETY: the caller holds the world (single-threaded runtime
        // contract); this only reads a plain field.
        unsafe { (*state.as_ptr()).total }
    }

    /// Unmap every slab and cached large block of a finished world, then free
    /// the state itself. Returns the bytes returned to the OS.
    ///
    /// # Safety
    /// `state` must be a [`begin`] result whose runtime has already been
    /// freed (`JS_FreeRuntime`) and must not be used afterwards.
    pub(crate) unsafe fn release(state: Option<NonNull<WorldAlloc>>) -> usize {
        let state = match state {
            Some(state) => state.as_ptr(),
            None => return 0,
        };
        let mut boxed = Box::from_raw(state);
        let mut freed = 0usize;
        for (base, len) in boxed.slabs.drain(..) {
            if libc::munmap(base as *mut c_void, len) == 0 {
                LIVE_BYTES.fetch_sub(len, Ordering::Relaxed);
                freed += len;
            }
        }
        for (base, usable) in boxed.large.drain(..) {
            let len = usable + HDR;
            if libc::munmap(base as *mut c_void, len) == 0 {
                LIVE_BYTES.fetch_sub(len, Ordering::Relaxed);
                freed += len;
            }
        }
        freed
    }

    /// Size-class count (test surface).
    #[cfg(test)]
    pub(super) const TEST_ALIGN: usize = ALIGN;
    /// Small/large boundary (test surface).
    #[cfg(test)]
    pub(super) const TEST_SMALL_MAX: usize = SMALL_MAX;

    /// Run one allocator operation directly through the C trampolines (test
    /// surface: exercises exactly the functions QuickJS calls).
    #[cfg(test)]
    pub(super) mod test_api {
        use super::*;

        pub(crate) fn t_malloc(state: *mut WorldAlloc, size: usize) -> *mut u8 {
            unsafe { wa_malloc(state.cast(), size) as *mut u8 }
        }
        pub(crate) fn t_calloc(state: *mut WorldAlloc, count: usize, size: usize) -> *mut u8 {
            unsafe { wa_calloc(state.cast(), count, size) as *mut u8 }
        }
        pub(crate) fn t_free(state: *mut WorldAlloc, ptr: *mut u8) {
            unsafe { wa_free(state.cast(), ptr.cast()) }
        }
        pub(crate) fn t_realloc(state: *mut WorldAlloc, ptr: *mut u8, size: usize) -> *mut u8 {
            unsafe { wa_realloc(state.cast(), ptr.cast(), size) as *mut u8 }
        }
        pub(crate) fn t_usable(ptr: *const u8) -> usize {
            unsafe { wa_usable_size(ptr.cast()) }
        }
        pub(crate) fn t_begin() -> Option<NonNull<WorldAlloc>> {
            NonNull::new(unsafe { Box::into_raw(Box::new(WorldAlloc::new())) })
        }
    }
}

// ---------------------------------------------------------------------------
// non-unix: no mmap slab allocator, always the stock QuickJS heap
// ---------------------------------------------------------------------------

#[cfg(not(unix))]
mod stub_impl {
    use super::NonNull;
    use crate::ffi;

    /// Placeholder so `RuntimeInner` has one field type on every target.
    pub(crate) struct WorldAlloc {
        _unused: (),
    }

    pub(crate) fn begin() -> Option<NonNull<WorldAlloc>> {
        None
    }

    pub(crate) unsafe fn new_runtime(_state: NonNull<WorldAlloc>) -> *mut ffi::JSRuntime {
        std::ptr::null_mut()
    }

    pub(crate) fn live_bytes(_state: NonNull<WorldAlloc>) -> usize {
        0
    }

    pub(crate) unsafe fn release(_state: Option<NonNull<WorldAlloc>>) -> usize {
        0
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::unix_impl::{test_api as api, TEST_ALIGN, TEST_SMALL_MAX};
    use super::{live_bytes, new_runtime, release};
    use std::ffi::CString;

    /// Every pointer the allocator hands out is 16-byte aligned and reports a
    /// usable size that covers the request without wild over-allocation.
    #[test]
    fn w737a_alignment_and_usable_size() {
        let state = api::t_begin().expect("state");
        let raw = state.as_ptr();
        for size in [1usize, 7, 15, 16, 17, 100, 4096, 8191, 8192, 8193, 70_000] {
            let p = api::t_malloc(raw, size);
            assert!(!p.is_null(), "alloc {size} failed");
            assert_eq!(
                p as usize % TEST_ALIGN,
                0,
                "alloc {size} not {TEST_ALIGN}-aligned"
            );
            let usable = api::t_usable(p);
            assert!(usable >= size, "usable {usable} < requested {size}");
            assert!(
                usable <= size.max(TEST_SMALL_MAX) + 4 * TEST_ALIGN + 4096,
                "usable {usable} wildly over-sized for {size}"
            );
            api::t_free(raw, p);
        }
        unsafe { release(Some(state)) };
    }

    /// `calloc` zeroes, and a freed block is reused (same address) by the
    /// next same-class request.
    #[test]
    fn w737a_calloc_zeroes_and_free_list_reuse() {
        let state = api::t_begin().expect("state");
        let raw = state.as_ptr();
        let p = api::t_calloc(raw, 4, 64);
        assert!(!p.is_null());
        let bytes = unsafe { std::slice::from_raw_parts(p, 256) };
        assert!(bytes.iter().all(|b| *b == 0), "calloc did not zero");
        api::t_free(raw, p);
        let again = api::t_malloc(raw, 256);
        assert_eq!(again, p, "free list did not reuse the freed block");
        api::t_free(raw, again);
        // A larger class must not reuse the 256-byte block.
        let big = api::t_malloc(raw, 512);
        assert!(!big.is_null());
        assert_ne!(big, p);
        api::t_free(raw, big);
        unsafe { release(Some(state)) };
    }

    /// `realloc` grows (copying the old bytes), shrinks in place, and treats
    /// `size == 0` as free.
    #[test]
    fn w737a_realloc_contract() {
        let state = api::t_begin().expect("state");
        let raw = state.as_ptr();
        let p = api::t_malloc(raw, 32);
        assert!(!p.is_null());
        unsafe { std::ptr::write_bytes(p, 0xAB, 32) };
        let grew = api::t_realloc(raw, p, 40_000);
        assert!(!grew.is_null(), "realloc grow failed");
        assert_eq!(grew as usize % TEST_ALIGN, 0);
        let head = unsafe { std::slice::from_raw_parts(grew, 32) };
        assert!(
            head.iter().all(|b| *b == 0xAB),
            "realloc lost the old bytes"
        );
        let shrunk = api::t_realloc(raw, grew, 16);
        assert_eq!(shrunk, grew, "shrink should stay in place");
        let gone = api::t_realloc(raw, shrunk, 0);
        assert!(gone.is_null(), "realloc(p, 0) must free");
        // NULL realloc behaves like malloc.
        let fresh = api::t_realloc(raw, std::ptr::null_mut(), 64);
        assert!(!fresh.is_null());
        api::t_free(raw, fresh);
        unsafe { release(Some(state)) };
    }

    /// The whole world is unmapped in one pass: `release` returns exactly the
    /// bytes the state had mapped, so nothing is parked in a process arena.
    #[test]
    fn w737a_release_unmaps_wholesale() {
        let state = api::t_begin().expect("state");
        let raw = state.as_ptr();
        let mut blocks = Vec::new();
        for size in [16usize, 300, 5000, 8192, 20_000, 300_000] {
            let p = api::t_malloc(raw, size);
            assert!(!p.is_null());
            blocks.push(p);
        }
        let mapped = live_bytes(state);
        assert!(mapped >= 300_000, "allocator mapped only {mapped} bytes");
        // Free everything first: every large block then sits in the reuse
        // cache, so `release` is the only thing that can return the pages.
        for p in blocks {
            api::t_free(raw, p);
        }
        let freed = unsafe { release(Some(state)) };
        assert_eq!(freed, mapped, "release must unmap every slab");
    }

    /// A real QuickJS runtime allocated entirely out of the world allocator:
    /// JS evaluates correctly, `JS_ComputeMemoryUsage` sees the allocations,
    /// and freeing the runtime + releasing the world returns every page.
    #[test]
    fn w737a_runtime_runs_and_releases() {
        let state = api::t_begin().expect("state");
        unsafe {
            let rt = new_runtime(state);
            assert!(!rt.is_null(), "JS_NewRuntime2 failed");
            let ctx = crate::ffi::JS_NewContext(rt);
            assert!(!ctx.is_null(), "JS_NewContext failed");
            let code =
                CString::new("var a=[];for(var i=0;i<2000;i++){a.push({i:i,s:'x'+i});}a.length")
                    .unwrap();
            let name = CString::new("w737a.js").unwrap();
            let value = crate::ffi::JS_Eval(
                ctx,
                code.as_ptr(),
                code.as_bytes().len(),
                name.as_ptr(),
                crate::ffi::JS_EVAL_TYPE_GLOBAL,
            );
            assert_eq!(
                crate::ffi::js_value_get_tag(value),
                crate::ffi::JS_TAG_INT as i32,
                "eval did not return an int"
            );
            assert_eq!(value.u.int32, 2000);
            crate::ffi::JS_FreeValue(ctx, value);
            let mut usage = crate::ffi::JSMemoryUsage::default();
            crate::ffi::JS_ComputeMemoryUsage(rt, &mut usage);
            assert!(usage.malloc_size > 0, "allocator accounting is empty");
            assert!(usage.malloc_count > 0, "no live allocations");
            crate::ffi::JS_FreeContext(ctx);
            crate::ffi::JS_FreeRuntime(rt);
            // After the runtime is gone every block it allocated is back on
            // the slabs / reuse cache: `release` returns all of it.
            let mapped = live_bytes(state);
            assert!(mapped > 0, "nothing was mapped for the world");
            let freed = release(Some(state));
            assert_eq!(freed, mapped, "world pages were not all returned");
        }
    }

    /// A 100-byte request lands in the 112-byte class (16-byte rounding), and
    /// a freed pointer is never handed out twice without being re-allocated.
    #[test]
    fn w737a_size_classes() {
        let state = api::t_begin().expect("state");
        let raw = state.as_ptr();
        let p = api::t_malloc(raw, 100);
        assert!(!p.is_null());
        assert_eq!(api::t_usable(p), 112, "100 bytes must round to 112");
        let q = api::t_malloc(raw, 100);
        assert!(!q.is_null());
        assert_ne!(p, q, "two live blocks must not share an address");
        api::t_free(raw, p);
        api::t_free(raw, q);
        unsafe { release(Some(state)) };
    }
}
