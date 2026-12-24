//! KYVELIX-W471A: compact 16-byte name string for DOM tag names, attribute
//! names and namespaces.
//!
//! Three representations share the same 16 bytes:
//! - inline: up to 8 bytes stored in `a`, length+1 in `b` (1..=9);
//! - static: `&'static str` (known HTML/SVG/MathML names from the tokenizer
//!   tables) — pointer in `a`, length | STATIC_BIT in `b`;
//! - shared: `Arc<str>` from the document interner — pointer in `a`,
//!   length | ARC_BIT in `b`.
//!
//! `b` is a `NonZeroU64` so `Option<NameStr>` is also 16 bytes (niche
//! optimization), which lets `ElementData.namespace` shrink from 24 to 16
//! bytes. The API mirrors `InlineStr` (`Deref<Target=str>`, comparisons,
//! `Display`, `Hash`, `Borrow<str>`, inherent `clone() -> String`).

use std::borrow::Borrow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::num::NonZeroU64;
use std::ops::Deref;
use std::sync::Arc;

const INLINE_MAX: usize = 8;
const STATIC_BIT: u64 = 1 << 63;
const ARC_BIT: u64 = 1 << 62;
const LEN_MASK: u64 = (1 << 62) - 1;

/// KYVELIX-W739A: hard bounds for the per-document interner. Interning only
/// pays off when values repeat (class/rel/typeof/datetime/style); pages that
/// generate *unique* long values (CSS-in-JS class names, per-element `style`)
/// would otherwise grow the table without limit. Past the cap a value is
/// still shared through `Arc` (one allocation for the payload) but the table
/// stops growing, so the worst case per document is bounded. Interning is a
/// memory optimisation only — nothing compares names by pointer — so this
/// changes no semantics.
pub const INTERNER_MAX_ENTRIES: usize = 4096;
/// Payload-byte bound for the interner (distinct long values).
pub const INTERNER_MAX_BYTES: usize = 512 * 1024;

/// Bounded per-document interner for long tag/attr names, namespaces and
/// attribute values. Entries are `Arc<str>` so DOM payloads share one
/// allocation; the table is cleared with the document (no global leak) and
/// stops admitting new entries at `INTERNER_MAX_ENTRIES` / `INTERNER_MAX_BYTES`
/// so a page with unbounded unique values cannot grow it forever.
#[derive(Debug, Default)]
pub struct StrInterner {
    set: std::collections::HashSet<Arc<str>>,
    /// Sum of interned payload lengths (excludes per-entry table overhead).
    bytes: usize,
}

impl StrInterner {
    #[inline]
    pub fn intern(&mut self, s: &str) -> Arc<str> {
        if let Some(a) = self.set.get(s) {
            return a.clone();
        }
        let a: Arc<str> = Arc::from(s);
        if self.set.len() < INTERNER_MAX_ENTRIES && self.bytes + s.len() <= INTERNER_MAX_BYTES {
            self.bytes += s.len();
            self.set.insert(a.clone());
        }
        a
    }

    #[inline]
    pub fn get(&self, s: &str) -> Option<Arc<str>> {
        self.set.get(s).cloned()
    }

    pub fn clear(&mut self) {
        self.set.clear();
        self.bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// Interned payload bytes (bounded by `INTERNER_MAX_BYTES`).
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

#[repr(C)]
pub struct NameStr {
    a: u64,
    b: NonZeroU64,
}

impl NameStr {
    #[inline]
    pub fn new() -> Self {
        Self { a: 0, b: NonZeroU64::new(1).unwrap() }
    }

    #[inline]
    fn inline_from_bytes(bytes: &[u8]) -> Self {
        debug_assert!(bytes.len() <= INLINE_MAX);
        let mut a = 0u64;
        // SAFETY: writing at most 8 bytes into the 8-byte `a` field.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), &mut a as *mut u64 as *mut u8, bytes.len());
        }
        Self { a, b: NonZeroU64::new(bytes.len() as u64 + 1).unwrap() }
    }

    #[inline]
    fn from_arc(arc: Arc<str>) -> Self {
        let len = arc.len();
        let ptr = Arc::as_ptr(&arc) as *const u8 as u64;
        std::mem::forget(arc);
        Self {
            a: ptr,
            b: NonZeroU64::new(len as u64 | ARC_BIT).unwrap(),
        }
    }

    #[inline]
    pub fn from_static(s: &'static str) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_MAX {
            Self::inline_from_bytes(bytes)
        } else {
            Self {
                a: bytes.as_ptr() as u64,
                b: NonZeroU64::new(bytes.len() as u64 | STATIC_BIT).unwrap(),
            }
        }
    }

    #[inline]
    pub fn from_str(s: &str) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_MAX {
            Self::inline_from_bytes(bytes)
        } else {
            Self::from_arc(Arc::from(s))
        }
    }

    #[inline]
    pub fn from_str_interned(s: &str, interner: &mut StrInterner) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_MAX {
            Self::inline_from_bytes(bytes)
        } else {
            Self::from_arc(interner.intern(s))
        }
    }

    #[inline]
    pub fn from_string(s: String) -> Self {
        if s.len() <= INLINE_MAX {
            Self::inline_from_bytes(s.as_bytes())
        } else {
            Self::from_arc(Arc::from(s))
        }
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
            Self::from_str(&s.to_ascii_lowercase())
        }
    }

    #[inline]
    pub fn from_str_lower_interned(s: &str, interner: &mut StrInterner) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() <= INLINE_MAX {
            let mut buf = [0u8; INLINE_MAX];
            for (i, &b) in bytes.iter().enumerate() {
                buf[i] = b.to_ascii_lowercase();
            }
            Self::inline_from_bytes(&buf[..bytes.len()])
        } else if bytes.iter().any(|b| b.is_ascii_uppercase()) {
            let lower = s.to_ascii_lowercase();
            Self::from_str_interned(&lower, interner)
        } else {
            Self::from_str_interned(s, interner)
        }
    }

    #[inline]
    fn is_static(&self) -> bool {
        self.b.get() & STATIC_BIT != 0
    }

    #[inline]
    fn is_arc(&self) -> bool {
        self.b.get() & ARC_BIT != 0
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        let b = self.b.get();
        if b <= INLINE_MAX as u64 + 1 {
            let len = (b - 1) as usize;
            // SAFETY: inline bytes live at offset 0 (`a`) and len <= 8.
            unsafe {
                std::str::from_utf8_unchecked(std::slice::from_raw_parts(
                    &self.a as *const u64 as *const u8,
                    len,
                ))
            }
        } else {
            let len = (b & LEN_MASK) as usize;
            let ptr = self.a as usize as *const u8;
            // SAFETY: static/arc representations point at a live UTF-8 slice
            // of length `len`.
            unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(ptr, len)) }
        }
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.as_str().as_bytes()
    }

    #[inline]
    pub fn len(&self) -> usize {
        let b = self.b.get();
        if b <= INLINE_MAX as u64 + 1 {
            (b - 1) as usize
        } else {
            (b & LEN_MASK) as usize
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Heap bytes owned by this name (0 for inline/static; length for the
    /// shared Arc representation).
    #[inline]
    pub fn capacity(&self) -> usize {
        if self.is_arc() {
            self.len()
        } else {
            0
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        *self = Self::new();
    }

    #[inline]
    pub fn push_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let mut tmp = String::with_capacity(self.len() + s.len());
        tmp.push_str(self.as_str());
        tmp.push_str(s);
        *self = Self::from_string(tmp);
    }

    #[inline]
    pub fn push(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.push_str(c.encode_utf8(&mut buf));
    }

    #[inline]
    pub fn duplicate(&self) -> Self {
        if self.is_arc() {
            let ptr = self.a as usize as *const u8;
            let len = self.len();
            // SAFETY: arc representation owns one strong reference.
            unsafe {
                Arc::increment_strong_count(std::ptr::slice_from_raw_parts(ptr, len) as *const str);
            }
            Self { a: self.a, b: self.b }
        } else if self.is_static() {
            Self { a: self.a, b: self.b }
        } else {
            Self { a: self.a, b: self.b }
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

impl Default for NameStr {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for NameStr {
    fn drop(&mut self) {
        if self.is_arc() {
            let ptr = self.a as usize as *const u8;
            let len = self.len();
            // SAFETY: arc representation owns one strong reference created
            // by `from_arc` / `duplicate`.
            unsafe {
                drop(Arc::from_raw(std::ptr::slice_from_raw_parts(ptr, len) as *const str));
            }
        }
    }
}

impl Clone for NameStr {
    fn clone(&self) -> Self {
        self.duplicate()
    }
}

impl Deref for NameStr {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for NameStr {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for NameStr {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for NameStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for NameStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq for NameStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for NameStr {}

impl PartialEq<str> for NameStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for NameStr {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for NameStr {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<NameStr> for str {
    #[inline]
    fn eq(&self, other: &NameStr) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<NameStr> for &str {
    #[inline]
    fn eq(&self, other: &NameStr) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<NameStr> for String {
    #[inline]
    fn eq(&self, other: &NameStr) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<str> for &NameStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl Hash for NameStr {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl From<&str> for NameStr {
    #[inline]
    fn from(s: &str) -> Self {
        Self::from_str(s)
    }
}

impl From<String> for NameStr {
    #[inline]
    fn from(s: String) -> Self {
        Self::from_string(s)
    }
}

impl From<NameStr> for String {
    #[inline]
    fn from(s: NameStr) -> Self {
        s.as_str().to_string()
    }
}

const _: () = assert!(std::mem::size_of::<NameStr>() == 16);
const _: () = assert!(std::mem::size_of::<Option<NameStr>>() == 16);
const _: () = assert!(std::mem::align_of::<NameStr>() == 8);
