//! Shared memory segment management using `memmap2`.
//!
//! Provides cross-platform shared memory via memory-mapped files.
//! On Unix: uses `memfd_create` (Linux) or `shm_open` (macOS/BSD).
//! On Windows: uses a named mapping in the process temp directory — the
//! file-mapping fallback for `CreateFileMapping`/`MapViewOfFile` (a
//! `windows-sys` binding for the native pagefile-backed section object is not
//! vendored yet). The mapping itself is created through `memmap2`, so every
//! platform shares one code path once the backing file/handle exists.

use std::cell::UnsafeCell;
use std::fs::File;
#[cfg(unix)]
use std::os::fd::FromRawFd;
use std::sync::Arc;

use memmap2::{MmapMut, MmapOptions};
use thiserror::Error;

/// Errors that can occur during shared memory operations.
#[derive(Debug, Error)]
pub enum ShmemError {
    #[error("failed to create shared memory: {0}")]
    Create(String),
    #[error("failed to open shared memory: {0}")]
    Open(String),
    #[error("failed to map memory: {0}")]
    Map(String),
    #[error("failed to set size: {0}")]
    SetSize(String),
    #[error("invalid size: {0}")]
    InvalidSize(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// A shared memory segment backed by a memory-mapped file.
///
/// The segment is reference-counted; when the last handle is dropped,
/// the mapping is unmapped. On Unix, the underlying file is unlinked
/// immediately after creation (so it doesn't persist in the filesystem),
/// but remains accessible via the file descriptor.
pub struct Shmem {
    mmap: Arc<UnsafeCell<MmapMut>>,
    len: usize,
    #[allow(dead_code)]
    name: Option<String>,
}

impl Shmem {
    /// Creates a new anonymous shared memory segment of the given size.
    ///
    /// On Linux, uses `memfd_create` with `MFD_CLOEXEC` and `MFD_ALLOW_SEALING`.
    /// On other Unix, uses `shm_open` with a generated name (requires "shmem" feature).
    /// On Windows, uses a named mapping in the temp directory (file-mapping
    /// fallback for `CreateFileMapping`/`MapViewOfFile`; always available, no
    /// feature needed — the same mapping primitive the Linux path uses).
    /// Fallback: regular file in the system temp directory.
    pub fn new(size: usize) -> Result<Self, ShmemError> {
        if size == 0 {
            return Err(ShmemError::InvalidSize("size must be > 0".into()));
        }

        #[cfg(target_os = "linux")]
        {
            Self::new_linux(size)
        }
        #[cfg(all(target_os = "macos", feature = "shmem"))]
        {
            Self::new_macos(size)
        }
        #[cfg(target_os = "windows")]
        {
            Self::new_windows(size)
        }
        #[cfg(not(any(
            target_os = "linux",
            all(target_os = "macos", feature = "shmem"),
            target_os = "windows"
        )))]
        {
            // Fallback: regular file in /tmp
            Self::new_fallback(size)
        }
    }

    #[cfg(target_os = "linux")]
    fn new_linux(size: usize) -> Result<Self, ShmemError> {
        // Use memfd_create for anonymous shared memory
        let fd = unsafe {
            libc::memfd_create(
                b"kyvelix-shmem\0".as_ptr() as *const libc::c_char,
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if fd < 0 {
            return Err(ShmemError::Create(format!(
                "memfd_create failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        // Set the size
        if unsafe { libc::ftruncate(fd, size as libc::off_t) } != 0 {
            unsafe { libc::close(fd) };
            return Err(ShmemError::SetSize(format!(
                "ftruncate failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        // Seal the file (prevent further size changes)
        unsafe {
            libc::fcntl(fd, libc::F_ADD_SEALS, libc::F_SEAL_SHRINK | libc::F_SEAL_GROW);
        }

        let file = unsafe { File::from_raw_fd(fd) };
        let mmap = unsafe {
            MmapOptions::new()
                .len(size)
                .map_mut(&file)
                .map_err(|e| ShmemError::Map(e.to_string()))?
        };

        Ok(Self {
            mmap: Arc::new(UnsafeCell::new(mmap)),
            len: size,
            name: None,
        })
    }

    #[cfg(all(target_os = "macos", feature = "shmem"))]
    fn new_macos(size: usize) -> Result<Self, ShmemError> {
        let name = format!("/kyvelix-shmem-{}", uuid::Uuid::new_v4());
        let cname = std::ffi::CString::new(name.as_bytes()).unwrap();

        let fd = unsafe {
            libc::shm_open(
                cname.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
        };
        if fd < 0 {
            return Err(ShmemError::Create(format!(
                "shm_open failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        if unsafe { libc::ftruncate(fd, size as libc::off_t) } != 0 {
            unsafe { libc::close(fd) };
            let _ = unsafe { libc::shm_unlink(cname.as_ptr()) };
            return Err(ShmemError::SetSize(format!(
                "ftruncate failed: {}",
                std::io::Error::last_os_error()
            )));
        }

        let file = unsafe { File::from_raw_fd(fd) };
        let mmap = unsafe {
            MmapOptions::new()
                .len(size)
                .map_mut(&file)
                .map_err(|e| ShmemError::Map(e.to_string()))?
        };

        // Unlink immediately - the fd keeps it alive
        unsafe { libc::shm_unlink(cname.as_ptr()) };

        Ok(Self {
            mmap: Arc::new(UnsafeCell::new(mmap)),
            len: size,
            name: Some(name),
        })
    }

    #[cfg(target_os = "windows")]
    fn new_windows(size: usize) -> Result<Self, ShmemError> {
        // Named shared memory on Windows. A native implementation would call
        // `CreateFileMappingW(INVALID_HANDLE_VALUE, ..)` + `MapViewOfFile` to get
        // a pagefile-backed section object; that needs a `windows-sys` binding
        // which is not vendored, so this is the documented file-mapping
        // fallback: a uniquely named file in the process temp directory, mapped
        // through the same `memmap2` call the Unix paths use. The base name is
        // retained so the segment can be re-opened with `Shmem::open`.
        let name = format!("kyvelix-shmem-{}", uuid::Uuid::new_v4());
        let mut path = std::env::temp_dir();
        path.push(&name);
        let file = File::create(&path).map_err(|e| ShmemError::Create(e.to_string()))?;
        file.set_len(size as u64)
            .map_err(|e| ShmemError::SetSize(e.to_string()))?;

        let mmap = unsafe {
            MmapOptions::new()
                .len(size)
                .map_mut(&file)
                .map_err(|e| ShmemError::Map(e.to_string()))?
        };

        // Windows refuses to unlink a file that still has an active mapped view,
        // so the backing file is left in the temp directory and reclaimed by the
        // OS temp cleanup (identical to the generic fallback path).

        Ok(Self {
            mmap: Arc::new(UnsafeCell::new(mmap)),
            len: size,
            name: Some(name),
        })
    }

    #[allow(dead_code)]
    fn new_fallback(size: usize) -> Result<Self, ShmemError> {
        let mut path = std::env::temp_dir();
        path.push(format!("kyvelix-shmem-{}", uuid::Uuid::new_v4()));
        let file = File::create(&path).map_err(|e| ShmemError::Create(e.to_string()))?;
        file.set_len(size as u64)
            .map_err(|e| ShmemError::SetSize(e.to_string()))?;

        let mmap = unsafe {
            MmapOptions::new()
                .len(size)
                .map_mut(&file)
                .map_err(|e| ShmemError::Map(e.to_string()))?
        };

        // Delete the file immediately (Unix) or on drop (Windows)
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&path);
        }

        Ok(Self {
            mmap: Arc::new(UnsafeCell::new(mmap)),
            len: size,
            name: Some(path.to_string_lossy().to_string()),
        })
    }

    /// Opens an existing shared memory segment by name.
    ///
    /// On Linux/macOS: opens the `/dev/shm/` or `/tmp/` path.
    /// On Windows: opens the named mapping created by `Shmem::new` from the
    /// process temp directory.
    pub fn open(name: &str) -> Result<Self, ShmemError> {
        #[cfg(all(target_os = "linux", feature = "shmem"))]
        {
            let path = format!("/dev/shm/{}", name);
            Self::open_path(&path)
        }
        #[cfg(all(target_os = "macos", feature = "shmem"))]
        {
            let path = format!("/tmp/{}", name);
            Self::open_path(&path)
        }
        #[cfg(target_os = "windows")]
        {
            Self::open_windows(name)
        }
        #[cfg(not(any(
            all(target_os = "linux", feature = "shmem"),
            all(target_os = "macos", feature = "shmem"),
            target_os = "windows"
        )))]
        {
            Self::open_path(name)
        }
    }

    fn open_path(path: &str) -> Result<Self, ShmemError> {
        let file = File::open(path).map_err(|e| ShmemError::Open(e.to_string()))?;
        let metadata = file.metadata().map_err(|e| ShmemError::Open(e.to_string()))?;
        let size = metadata.len() as usize;

        let mmap = unsafe {
            MmapOptions::new()
                .len(size)
                .map_mut(&file)
                .map_err(|e| ShmemError::Map(e.to_string()))?
        };

        Ok(Self {
            mmap: Arc::new(UnsafeCell::new(mmap)),
            len: size,
            name: Some(path.to_string()),
        })
    }

    #[cfg(target_os = "windows")]
    fn open_windows(name: &str) -> Result<Self, ShmemError> {
        // The named mapping created by `new_windows` lives at
        // `<temp_dir>/<name>`; re-open it by name while any handle is alive.
        let path = std::env::temp_dir().join(name);
        let path = path.to_string_lossy();
        Self::open_path(&path)
    }

    /// Returns the size of the shared memory segment.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns true if the segment is empty (size == 0).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns a raw pointer to the shared memory.
    pub fn as_ptr(&self) -> *const u8 {
        unsafe { (*self.mmap.get()).as_ptr() }
    }

    /// Returns a mutable raw pointer to the shared memory.
    pub fn as_mut_ptr(&self) -> *mut u8 {
        unsafe { (*self.mmap.get()).as_mut_ptr() }
    }

    /// Returns a slice to the shared memory.
    pub fn as_slice(&self) -> &[u8] {
        let mmap = unsafe { &*self.mmap.get() };
        &mmap[..]
    }

    /// Returns a mutable slice to the shared memory.
    pub fn as_mut_slice(&self) -> &mut [u8] {
        let mmap = unsafe { &mut *self.mmap.get() };
        &mut mmap[..]
    }

    /// Flushes changes to the underlying file (if file-backed).
    pub fn flush(&self) -> Result<(), ShmemError> {
        unsafe { (*self.mmap.get()).flush() }.map_err(|e| ShmemError::Io(e))?;
        Ok(())
    }

    /// Returns the name/path of the shared memory segment, if any.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}

impl Clone for Shmem {
    fn clone(&self) -> Self {
        Self {
            mmap: Arc::clone(&self.mmap),
            len: self.len,
            name: self.name.clone(),
        }
    }
}

unsafe impl Send for Shmem {}
unsafe impl Sync for Shmem {}

#[cfg(test)]
mod tests {
    use super::*;

#[test]
    fn shmem_create_and_write() {
        let shmem = Shmem::new(4096).unwrap();
        assert_eq!(shmem.len(), 4096);

        let slice = shmem.as_mut_slice();
        slice[..11].copy_from_slice(b"hello world");
        assert_eq!(&slice[..11], b"hello world");
    }

    #[test]
    fn shmem_clone_shares_memory() {
        let shmem1 = Shmem::new(1024).unwrap();
        let shmem2 = shmem1.clone();

        shmem1.as_mut_slice()[0] = 42;
        assert_eq!(shmem2.as_slice()[0], 42);

        shmem2.as_mut_slice()[1] = 24;
        assert_eq!(shmem1.as_slice()[1], 24);
    }

    #[test]
    fn shmem_zero_size_fails() {
        assert!(Shmem::new(0).is_err());
    }

    #[test]
    fn shmem_flush() {
        let shmem = Shmem::new(1024).unwrap();
        shmem.as_mut_slice()[0] = 1;
        shmem.flush().unwrap();
    }
}