//! KYVELIX-W447A/W471A: compact 16-byte string for DOM attribute values and
//! text/comment payloads.
//!
//! Layout (`#[repr(C)]`, 16 bytes, align 8):
//! - inline: up to 12 bytes stored at offsets 0..12 (`a` + `b`), `tag` holds
//!   the length (0..=12);
//! - heap Vec: `a` = pointer, `b` = length, `tag` = capacity (> 12);
//! - shared Arc: `a` = data pointer, `b` = length, `tag` = `ARC_TAG`
//!   (document-interned long repeated values).
//!
//! API compatibility: the type derefs to `str` and implements the comparison,
//! formatting, hashing and borrowing traits callers used on the `String`
//! fields. `clone(&self) -> String` is provided as an inherent method so
//! existing `field.clone()` call sites that build `String` outputs keep
//! compiling; the `Clone` trait (used for structural copies inside the DOM)
//! returns `InlineStr`.

use std::borrow::Borrow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;

const INLINE_MAX: usize = 12;
/// `tag == ARC_TAG` marks a shared `Arc<str>` heap payload (a = data
/// pointer, b = length) produced by the document interner.
const ARC_TAG: u32 = u32::MAX;

#[repr(C)]
pub struct InlineStr {
    a: u64,
    b: u32,
    tag: u32,
}

impl InlineStr {
    #[inline]
    pub fn new() -> Self {
        Self { a: 0, b: 0, tag: 0 }
    }

    #[inline]
    fn inline_from_bytes(bytes: &[u8]) -> Self {
        debug_assert!(bytes.len() <= INLINE_MAX);
        let mut out = Self { a: 0, b: 0, tag: bytes.len() as u32 };
        // SAFETY: inline bytes live at offset 0 of `self` (a + b = 12 bytes)
        // and `tag` is at offset 12; copying at most 12 bytes stays within
        // the inline byte area.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                &mut out as *mut Self as *mut u8,
                bytes.len(),
            );
        }
        out
    }

    #[inline]
    pub fn from_str(s: &str) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_MAX {
            Self::inline_from_bytes(bytes)
        } else {
            let mut v = bytes.to_vec();
            let len = v.len();
            let cap = v.capacity();
            let ptr = v.as_mut_ptr();
            std::mem::forget(v);
            Self { a: ptr as usize as u64, b: len as u32, tag: cap as u32 }
        }
    }

    #[inline]
    pub fn from_string(s: String) -> Self {
        if s.len() <= INLINE_MAX {
            Self::inline_from_bytes(s.as_bytes())
        } else {
            let len = s.len();
            let mut v = s.into_bytes();
            let cap = v.capacity();
            let ptr = v.as_mut_ptr();
            std::mem::forget(v);
            Self { a: ptr as usize as u64, b: len as u32, tag: cap as u32 }
        }
    }

    /// KYVELIX-W471A: interned long string (shared `Arc<str>` from the
    /// document interner). Inline strings are unchanged.
    #[inline]
    pub fn from_str_interned(s: &str, interner: &mut crate::name_str::StrInterner) -> Self {
        if s.len() <= INLINE_MAX {
            Self::from_str(s)
        } else {
            Self::from_arc(interner.intern(s))
        }
    }

    #[inline]
    fn from_arc(arc: std::sync::Arc<str>) -> Self {
        let len = arc.len();
        let ptr = std::sync::Arc::as_ptr(&arc) as *const u8 as u64;
        std::mem::forget(arc);
        Self { a: ptr, b: len as u32, tag: ARC_TAG }
    }

    /// KYVELIX-W471A: owned buffer variant — reuses the Vec allocation when
    /// the string is new, shares the interned Arc when an equal long string
    /// already exists.
    #[inline]
    pub fn from_string_interned(s: String, interner: &crate::name_str::StrInterner) -> Self {
        if s.len() <= INLINE_MAX {
            Self::from_str(&s)
        } else if let Some(arc) = interner.get(&s) {
            Self::from_arc(arc)
        } else {
            Self::from_string(s)
        }
    }

    #[inline]
    fn is_arc(&self) -> bool {
        self.tag == ARC_TAG
    }

    #[inline]
    pub fn from_str_lower(s: &str) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_MAX {
            let mut buf = [0u8; INLINE_MAX];
            for (i, &b) in bytes.iter().enumerate() {
                buf[i] = b.to_ascii_lowercase();
            }
            Self::inline_from_bytes(&buf[..bytes.len()])
        } else {
            Self::from_string(s.to_ascii_lowercase())
        }
    }

    #[inline]
    fn is_heap(&self) -> bool {
        self.tag > INLINE_MAX as u32
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        if self.is_heap() {
            let ptr = self.a as usize as *const u8;
            let len = self.b as usize;
            // SAFETY: heap/arc representation always points at a live UTF-8
            // byte slice of length `len`.
            unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(ptr, len)) }
        } else {
            let len = self.tag as usize;
            // SAFETY: inline layout stores the bytes at the start of `self`
            // and `tag` is the length recorded by the constructors (<= 12).
            unsafe {
                std::str::from_utf8_unchecked(std::slice::from_raw_parts(
                    self as *const Self as *const u8,
                    len,
                ))
            }
        }
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.as_str().as_bytes()
    }

    #[inline]
    pub fn len(&self) -> usize {
        if self.is_heap() {
            self.b as usize
        } else {
            self.tag as usize
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Heap capacity (0 when inline: the inline bytes are part of the
    /// struct itself, not a separate allocation).
    #[inline]
    pub fn capacity(&self) -> usize {
        if self.is_arc() {
            self.b as usize
        } else if self.is_heap() {
            self.tag as usize
        } else {
            0
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        if self.is_heap() {
            self.drop_heap();
        }
        self.a = 0;
        self.b = 0;
        self.tag = 0;
    }

    #[inline]
    pub fn push_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let old_len = self.len();
        let new_len = old_len + s.len();
        if self.is_arc() {
            let mut tmp = String::with_capacity(new_len);
            tmp.push_str(self.as_str());
            tmp.push_str(s);
            *self = Self::from_string(tmp);
        } else if !self.is_heap() && new_len <= INLINE_MAX {
            let mut buf = [0u8; INLINE_MAX];
            buf[..old_len].copy_from_slice(self.as_str().as_bytes());
            buf[old_len..new_len].copy_from_slice(s.as_bytes());
            // SAFETY: writing the 12 inline bytes into a+b (offsets 0..12).
            unsafe {
                std::ptr::copy_nonoverlapping(buf.as_ptr(), self as *mut Self as *mut u8, INLINE_MAX);
            }
            self.tag = new_len as u32;
        } else if self.is_heap() {
            let ptr = self.a as usize as *mut u8;
            let len = self.b as usize;
            let cap = self.tag as usize;
            // SAFETY: heap layout owns exactly this Vec allocation.
            let mut v = unsafe { Vec::from_raw_parts(ptr, len, cap) };
            v.extend_from_slice(s.as_bytes());
            let ptr = v.as_mut_ptr();
            let len = v.len();
            let cap = v.capacity();
            std::mem::forget(v);
            self.a = ptr as usize as u64;
            self.b = len as u32;
            self.tag = cap as u32;
        } else {
            let mut tmp = String::with_capacity(new_len);
            tmp.push_str(self.as_str());
            tmp.push_str(s);
            *self = Self::from_string(tmp);
        }
    }

    #[inline]
    pub fn push(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.push_str(c.encode_utf8(&mut buf));
    }

    /// KYVELIX-W471A: trim over-capacity Vec buffers (text nodes built by
    /// entity decoding / rawtext accumulation). No-op for inline/Arc.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        if self.is_heap() && !self.is_arc() {
            let ptr = self.a as usize as *mut u8;
            let len = self.b as usize;
            let cap = self.tag as usize;
            if cap > len {
                // SAFETY: Vec heap layout owns exactly these raw parts.
                let mut v = unsafe { Vec::from_raw_parts(ptr, len, cap) };
                v.shrink_to_fit();
                let ptr = v.as_mut_ptr();
                let len = v.len();
                let cap = v.capacity();
                std::mem::forget(v);
                self.a = ptr as usize as u64;
                self.b = len as u32;
                self.tag = cap as u32;
            }
        }
    }

    /// KYVELIX-W471A: single-character string without a heap allocation for
    /// the common ASCII case (text-node fast path).
    #[inline]
    pub fn from_char(c: char) -> Self {
        let mut buf = [0u8; 4];
        Self::from_str(c.encode_utf8(&mut buf))
    }

    /// KYVELIX-W471A: insert at a byte offset (CharacterData::insert_data).
    #[inline]
    pub fn insert_str(&mut self, idx: usize, s: &str) {
        if s.is_empty() {
            return;
        }
        let mut tmp = String::with_capacity(self.len() + s.len());
        let cur = self.as_str();
        let idx = idx.min(cur.len());
        tmp.push_str(&cur[..idx]);
        tmp.push_str(s);
        tmp.push_str(&cur[idx..]);
        *self = Self::from_string(tmp);
    }

    /// KYVELIX-W471A: remove a byte range (CharacterData::delete_data).
    #[inline]
    pub fn drain(&mut self, range: std::ops::Range<usize>) {
        let cur = self.as_str();
        let start = range.start.min(cur.len());
        let end = range.end.min(cur.len()).max(start);
        if start == end {
            return;
        }
        let mut tmp = String::with_capacity(cur.len() - (end - start));
        tmp.push_str(&cur[..start]);
        tmp.push_str(&cur[end..]);
        *self = Self::from_string(tmp);
    }

    /// Copy the value (keeps inline/heap representation, allocates only for
    /// heap-backed strings). The inherent `clone` below returns `String` for
    /// call-site compatibility, so internal copies use this name.
    #[inline]
    pub fn duplicate(&self) -> Self {
        if self.is_arc() {
            let ptr = self.a as usize as *const u8;
            let len = self.b as usize;
            // SAFETY: arc layout owns one strong reference.
            unsafe {
                std::sync::Arc::increment_strong_count(
                    std::ptr::slice_from_raw_parts(ptr, len) as *const str,
                );
            }
            Self { a: self.a, b: self.b, tag: ARC_TAG }
        } else {
            Self::from_str(self.as_str())
        }
    }

    #[inline]
    fn drop_heap(&mut self) {
        if self.is_arc() {
            let ptr = self.a as usize as *const u8;
            let len = self.b as usize;
            // SAFETY: arc layout owns one strong reference.
            unsafe {
                drop(std::sync::Arc::from_raw(
                    std::ptr::slice_from_raw_parts(ptr, len) as *const str,
                ));
            }
            self.tag = 0;
        } else if self.is_heap() {
            let ptr = self.a as usize as *mut u8;
            let len = self.b as usize;
            let cap = self.tag as usize;
            // SAFETY: heap layout owns a `Vec<u8>` with exactly these raw
            // parts (created in from_str / from_string / push_str).
            unsafe {
                drop(Vec::from_raw_parts(ptr, len, cap));
            }
            self.tag = 0;
        }
    }

    /// Compatibility helper: existing callers use `.clone()` where a
    /// `String` is expected. Returns an owned `String`.
    #[inline]
    #[allow(clippy::should_implement_trait)]
    pub fn clone(&self) -> String {
        self.as_str().to_string()
    }
}

impl Default for InlineStr {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for InlineStr {
    fn drop(&mut self) {
        self.drop_heap();
    }
}

impl Clone for InlineStr {
    fn clone(&self) -> Self {
        self.duplicate()
    }
}

impl Deref for InlineStr {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for InlineStr {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for InlineStr {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for InlineStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for InlineStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq for InlineStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for InlineStr {}

impl PartialEq<str> for InlineStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for InlineStr {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for InlineStr {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<InlineStr> for str {
    #[inline]
    fn eq(&self, other: &InlineStr) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<InlineStr> for &str {
    #[inline]
    fn eq(&self, other: &InlineStr) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<InlineStr> for String {
    #[inline]
    fn eq(&self, other: &InlineStr) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<str> for &InlineStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl Hash for InlineStr {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl From<&str> for InlineStr {
    #[inline]
    fn from(s: &str) -> Self {
        Self::from_str(s)
    }
}

impl From<String> for InlineStr {
    #[inline]
    fn from(s: String) -> Self {
        Self::from_string(s)
    }
}

impl From<InlineStr> for String {
    #[inline]
    fn from(s: InlineStr) -> Self {
        s.as_str().to_string()
    }
}

const _: () = assert!(std::mem::size_of::<InlineStr>() == 16);
const _: () = assert!(std::mem::align_of::<InlineStr>() == 8);
