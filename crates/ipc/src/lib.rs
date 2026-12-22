//! ipc — Shared-memory IPC: rings, channels, process management.

pub mod ring;
pub mod shmem;

pub use ring::{Ring, RingBuffer, RingError};
pub use shmem::{Shmem, ShmemError};