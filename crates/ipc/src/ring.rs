//! SPSC (Single Producer Single Consumer) ring buffer.
//!
//! This implementation uses a cache-line padded atomic head/tail design
//! for lock-free operation. The buffer can be backed by:
//! - In-process `Vec<u8>` (default, for testing and single-process use)
//! - Shared memory via `memmap2` (for cross-process IPC)
//!
//! The trait `RingBuffer` abstracts over the backing storage so that
//! real shmem can slot in later without API changes.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Cache line size for padding (x86_64 = 64 bytes, ARM64 = 64 bytes).
const _CACHE_LINE_SIZE: usize = 64;

/// Pad a value to cache line boundary to avoid false sharing.
#[repr(align(64))]
struct CachePadded<T> {
    value: T,
}

impl<T> CachePadded<T> {
    fn new(value: T) -> Self {
        Self { value }
    }
}

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> std::ops::DerefMut for CachePadded<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

/// Errors that can occur during ring buffer operations.
#[derive(Debug, thiserror::Error)]
pub enum RingError {
    #[error("buffer full: capacity {capacity}, requested {requested}")]
    Full { capacity: usize, requested: usize },
    #[error("buffer empty")]
    Empty,
    #[error("invalid capacity: must be power of 2 and >= 64")]
    InvalidCapacity,
    #[error("shmem error: {0}")]
    Shmem(#[from] crate::shmem::ShmemError),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// Trait abstracting the backing storage for a ring buffer.
/// This allows swapping between in-process Vec and shared memory.
pub trait RingBuffer: Send + Sync {
    /// Returns the total capacity of the buffer.
    fn capacity(&self) -> usize;

    /// Returns a pointer to the underlying buffer.
    fn as_ptr(&self) -> *const u8;

    /// Returns a mutable pointer to the underlying buffer.
    fn as_mut_ptr(&mut self) -> *mut u8;

    /// Returns a slice to the underlying buffer.
    fn as_slice(&self) -> &[u8];

    /// Returns a mutable slice to the underlying buffer.
    fn as_mut_slice(&mut self) -> &mut [u8];
}

/// In-process ring buffer backed by a `Vec<u8>`.
/// Used for testing and single-process operation.
pub struct VecRingBuffer {
    buffer: Vec<u8>,
}

impl VecRingBuffer {
    /// Creates a new in-process ring buffer with the given capacity.
    /// Capacity must be a power of 2 and at least 64 bytes.
    pub fn new(capacity: usize) -> Result<Self, RingError> {
        if capacity < 64 || !capacity.is_power_of_two() {
            return Err(RingError::InvalidCapacity);
        }
        Ok(Self {
            buffer: vec![0u8; capacity],
        })
    }
}

impl RingBuffer for VecRingBuffer {
    fn capacity(&self) -> usize {
        self.buffer.len()
    }

    fn as_ptr(&self) -> *const u8 {
        self.buffer.as_ptr()
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.buffer.as_mut_ptr()
    }

    fn as_slice(&self) -> &[u8] {
        &self.buffer
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.buffer
    }
}

/// Shared memory ring buffer backed by `memmap2`.
/// Used for cross-process IPC.
#[cfg(feature = "shmem")]
pub struct ShmemRingBuffer {
    shmem: crate::shmem::Shmem,
}

#[cfg(feature = "shmem")]
impl ShmemRingBuffer {
    /// Creates a new shared memory ring buffer with the given capacity.
    pub fn new(capacity: usize) -> Result<Self, RingError> {
        if capacity < 64 || !capacity.is_power_of_two() {
            return Err(RingError::InvalidCapacity);
        }
        let shmem = crate::shmem::Shmem::new(capacity)?;
        Ok(Self { shmem })
    }

    /// Opens an existing shared memory ring buffer by name.
    pub fn open(name: &str) -> Result<Self, RingError> {
        let shmem = crate::shmem::Shmem::open(name)?;
        Ok(Self { shmem })
    }
}

#[cfg(feature = "shmem")]
impl RingBuffer for ShmemRingBuffer {
    fn capacity(&self) -> usize {
        self.shmem.len()
    }

    fn as_ptr(&self) -> *const u8 {
        self.shmem.as_ptr()
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.shmem.as_mut_ptr()
    }

    fn as_slice(&self) -> &[u8] {
        self.shmem.as_slice()
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        self.shmem.as_mut_slice()
    }
}

/// SPSC Ring buffer with atomic head/tail indices.
///
/// The buffer uses a power-of-2 capacity for efficient modulo via bitmask.
/// Head index tracks the write position (producer), tail index tracks
/// the read position (consumer). Both are cache-line padded to avoid
/// false sharing between producer and consumer threads.
pub struct Ring<B: RingBuffer> {
    buffer: B,
    mask: usize,
    head: CachePadded<AtomicUsize>, // Producer writes here
    tail: CachePadded<AtomicUsize>, // Consumer reads here
}

impl<B: RingBuffer> Ring<B> {
    /// Creates a new ring buffer with the given backing storage.
    pub fn new(buffer: B) -> Self {
        let capacity = buffer.capacity();
        assert!(capacity.is_power_of_two(), "capacity must be power of 2");
        Self {
            mask: capacity - 1,
            buffer,
            head: CachePadded::new(AtomicUsize::new(0)),
            tail: CachePadded::new(AtomicUsize::new(0)),
        }
    }

    /// Returns the total capacity of the ring buffer.
    pub fn capacity(&self) -> usize {
        self.buffer.capacity()
    }

    /// Returns the current number of bytes available to read.
    pub fn len(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        head.wrapping_sub(tail) & self.mask
    }

    /// Returns true if the buffer is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns true if the buffer is full.
    pub fn is_full(&self) -> bool {
        self.len() == self.mask // Leave one slot empty to distinguish full/empty
    }

    /// Returns the number of bytes that can be written without blocking.
    pub fn available_write(&self) -> usize {
        self.mask - self.len()
    }

    /// Returns the number of bytes available to read.
    pub fn available_read(&self) -> usize {
        self.len()
    }

    /// Writes data to the ring buffer (single producer).
    ///
    /// Returns the number of bytes written. If the buffer doesn't have
    /// enough space for the entire slice, returns `RingError::Full`.
    pub fn write(&mut self, data: &[u8]) -> Result<usize, RingError> {
        let len = data.len();
        if len > self.available_write() {
            return Err(RingError::Full {
                capacity: self.capacity(),
                requested: len,
            });
        }

        let head = self.head.load(Ordering::Relaxed);
        let mask = self.mask;
        let buf_ptr = self.buffer.as_mut_ptr();

        // Write in up to two chunks (wrap-around handling)
        let first_chunk = (mask + 1 - (head & mask)).min(len);
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), buf_ptr.add(head & mask), first_chunk);
        }

        if first_chunk < len {
            let second_chunk = len - first_chunk;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    data.as_ptr().add(first_chunk),
                    buf_ptr,
                    second_chunk,
                );
            }
        }

        // Publish the new head position
        self.head.store(head.wrapping_add(len), Ordering::Release);
        Ok(len)
    }

    /// Reads data from the ring buffer (single consumer).
    ///
    /// Returns the number of bytes read. If the buffer doesn't have
    /// enough data, returns the available bytes (may be 0).
    pub fn read(&mut self, dst: &mut [u8]) -> usize {
        let available = self.available_read();
        if available == 0 {
            return 0;
        }

        let len = dst.len().min(available);
        let tail = self.tail.load(Ordering::Relaxed);
        let mask = self.mask;
        let buf_ptr = self.buffer.as_ptr();

        // Read in up to two chunks (wrap-around handling)
        let first_chunk = (mask + 1 - (tail & mask)).min(len);
        unsafe {
            std::ptr::copy_nonoverlapping(buf_ptr.add(tail & mask), dst.as_mut_ptr(), first_chunk);
        }

        if first_chunk < len {
            let second_chunk = len - first_chunk;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    buf_ptr,
                    dst.as_mut_ptr().add(first_chunk),
                    second_chunk,
                );
            }
        }

        // Publish the new tail position
        self.tail.store(tail.wrapping_add(len), Ordering::Release);
        len
    }

    /// Reads exactly `len` bytes or returns an error if not enough data.
    pub fn read_exact(&mut self, dst: &mut [u8]) -> Result<(), RingError> {
        let read = self.read(dst);
        if read == dst.len() {
            Ok(())
        } else {
            Err(RingError::Empty)
        }
    }

    /// Peeks at the next `len` bytes without consuming them.
    pub fn peek(&self, dst: &mut [u8]) -> usize {
        let available = self.available_read();
        if available == 0 {
            return 0;
        }

        let len = dst.len().min(available);
        let tail = self.tail.load(Ordering::Acquire);
        let mask = self.mask;
        let buf_ptr = self.buffer.as_ptr();

        let first_chunk = (mask + 1 - (tail & mask)).min(len);
        unsafe {
            std::ptr::copy_nonoverlapping(buf_ptr.add(tail & mask), dst.as_mut_ptr(), first_chunk);
        }

        if first_chunk < len {
            let second_chunk = len - first_chunk;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    buf_ptr,
                    dst.as_mut_ptr().add(first_chunk),
                    second_chunk,
                );
            }
        }

        len
    }

    /// Advances the tail (consumer) position by `n` bytes without copying.
    /// Useful for skipping data.
    pub fn advance_tail(&mut self, n: usize) -> Result<(), RingError> {
        if n > self.available_read() {
            return Err(RingError::Empty);
        }
        let tail = self.tail.load(Ordering::Relaxed);
        self.tail.store(tail.wrapping_add(n), Ordering::Release);
        Ok(())
    }

    /// Returns a reference to the underlying buffer.
    pub fn buffer(&self) -> &B {
        &self.buffer
    }

    /// Returns a mutable reference to the underlying buffer.
    pub fn buffer_mut(&mut self) -> &mut B {
        &mut self.buffer
    }
}

/// Convenience constructor for in-process ring buffer.
impl Ring<VecRingBuffer> {
    /// Creates a new in-process ring buffer with the given capacity.
    pub fn create(capacity: usize) -> Result<Self, RingError> {
        let buffer = VecRingBuffer::new(capacity)?;
        Ok(Self::new(buffer))
    }
}

#[cfg(feature = "shmem")]
impl Ring<ShmemRingBuffer> {
    /// Creates a new shared memory ring buffer with the given capacity.
    pub fn create_shmem(capacity: usize) -> Result<Self, RingError> {
        let buffer = ShmemRingBuffer::new(capacity)?;
        Ok(Self::new(buffer))
    }

    /// Opens an existing shared memory ring buffer by name.
    pub fn open_shmem(name: &str) -> Result<Self, RingError> {
        let buffer = ShmemRingBuffer::open(name)?;
        Ok(Self::new(buffer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_basic_write_read() {
        let mut ring = Ring::create(1024).unwrap();
        let data = b"hello world";
        assert_eq!(ring.write(data).unwrap(), 11);
        let mut buf = [0u8; 20];
        assert_eq!(ring.read(&mut buf), 11);
        assert_eq!(&buf[..11], data);
    }

    #[test]
    fn ring_wrap_around() {
        let mut ring = Ring::create(64).unwrap();
        // Fill almost the entire buffer
        let data1 = vec![1u8; 40];
        assert_eq!(ring.write(&data1).unwrap(), 40);
        // Read some
        let mut buf = [0u8; 20];
        assert_eq!(ring.read(&mut buf), 20);
        // Write more (should wrap)
        let data2 = vec![2u8; 30];
        assert_eq!(ring.write(&data2).unwrap(), 30);
        // Read all
        let mut buf = vec![0u8; 50];
        assert_eq!(ring.read(&mut buf), 50);
        assert_eq!(&buf[..20], &vec![1u8; 20][..]);
        assert_eq!(&buf[20..], &vec![2u8; 30][..]);
    }

    #[test]
    fn ring_full_empty() {
        let mut ring = Ring::create(64).unwrap();
        assert!(ring.is_empty());
        assert!(!ring.is_full());

        // Fill to capacity - 1 (one slot reserved for full/empty distinction)
        let data = vec![1u8; 63];
        assert_eq!(ring.write(&data).unwrap(), 63);
        assert!(ring.is_full());
        assert!(!ring.is_empty());

        // Try to write more - should fail
        assert!(ring.write(b"x").is_err());

        // Read all
        let mut buf = vec![0u8; 63];
        assert_eq!(ring.read(&mut buf), 63);
        assert!(ring.is_empty());
        assert!(!ring.is_full());
    }

    #[test]
    fn ring_large_payload_streaming() {
        let mut ring = Ring::create(4096).unwrap();
        let payload = vec![42u8; 10000]; // Larger than buffer
        let mut written = 0;
        let mut read_during_write = 0;
        let mut read_buf = vec![0u8; 1000];

        // Stream write in chunks, reading to make room
        for chunk in payload.chunks(500) {
            while ring.available_write() < chunk.len() {
                // Drain some to make room
                read_during_write += ring.read(&mut read_buf);
            }
            written += ring.write(chunk).unwrap();
        }
        assert_eq!(written, 10000);

        // Read remaining bytes in buffer
        let mut remaining = 0;
        while remaining < written - read_during_write {
            let n = ring.read(&mut read_buf);
            if n == 0 {
                break;
            }
            remaining += n;
        }
        // Total bytes processed = read during write + remaining in buffer
        assert_eq!(read_during_write + remaining, 10000);
    }

    #[test]
    fn ring_peek() {
        let mut ring = Ring::create(128).unwrap();
        ring.write(b"abcdef").unwrap();
        let mut buf = [0u8; 10];
        assert_eq!(ring.peek(&mut buf), 6);
        assert_eq!(&buf[..6], b"abcdef");
        // Peek again - should still be there
        assert_eq!(ring.peek(&mut buf), 6);
        // Now read
        assert_eq!(ring.read(&mut buf), 6);
        assert_eq!(&buf[..6], b"abcdef");
        // Peek after read - empty
        assert_eq!(ring.peek(&mut buf), 0);
    }

    #[test]
    fn ring_advance_tail() {
        let mut ring = Ring::create(128).unwrap();
        ring.write(b"hello world").unwrap();
        ring.advance_tail(6).unwrap(); // Skip "hello "
        let mut buf = [0u8; 10];
        assert_eq!(ring.read(&mut buf), 5);
        assert_eq!(&buf[..5], b"world");
    }

    #[test]
    fn ring_read_exact() {
        let mut ring = Ring::create(128).unwrap();
        ring.write(b"hello").unwrap();
        let mut buf = [0u8; 5];
        ring.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");

        // Not enough data
        let mut buf = [0u8; 10];
        assert!(ring.read_exact(&mut buf).is_err());
    }

    #[test]
    fn ring_capacity_power_of_two() {
        assert!(Ring::create(64).is_ok());
        assert!(Ring::create(128).is_ok());
        assert!(Ring::create(1024).is_ok());
        assert!(Ring::create(63).is_err());
        assert!(Ring::create(65).is_err());
        assert!(Ring::create(100).is_err());
    }
}