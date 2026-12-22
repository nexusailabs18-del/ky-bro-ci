use crate::arena::{Attr, ElementData};
use crate::inline_str::InlineStr;
use crate::name_str::{NameStr, StrInterner};
use smallvec::SmallVec;
use std::sync::atomic::{AtomicU64, Ordering};

/// KYVELIX-W410A/W440A: sentinel for an unpopulated inline-visibility cache
/// slot. A real entry has `INLINE_VIS_CACHE_VALID` (bit 63) set and the
/// `FLAG_*` bits in the low byte; 0 (and any value without bit 63) is invalid.
pub(crate) const INLINE_VIS_CACHE_INVALID: u64 = 0;
pub(crate) const INLINE_VIS_CACHE_VALID: u64 = 1 << 63;

/// KYVELIX-W460A: process-wide counter bumped by direct `ElementData`
/// attribute setters (which have no `Document`/`DomStore` reference). The
/// scan cache keys on this so even a raw `element_array` edit invalidates
/// cached queries/text/attr scans. Document-routed mutations use the
/// `*_no_global` variants and rely on the per-document epoch instead.
static ELEMENT_MUTATION_SEQ: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(crate) fn element_mutation_seq() -> u64 {
    ELEMENT_MUTATION_SEQ.load(Ordering::Relaxed)
}

#[inline]
fn bump_element_mutation_seq() {
    ELEMENT_MUTATION_SEQ.fetch_add(1, Ordering::Relaxed);
}

impl ElementData {
    pub fn new(tag: &str) -> Self {
        Self::from_tag_str_lower(tag)
    }

    /// KYVELIX-W410A: build an element payload from an already-owned tag
    /// name (used by the tokenizer path and shadow-root creation).
    pub(crate) fn from_tag_name(tag_name: String) -> Self {
        Self::from_tag_inline(NameStr::from_string(tag_name))
    }

    /// KYVELIX-W447A: build from a borrowed, already-lowercased tag name
    /// without allocating for <=8 byte names.
    pub(crate) fn from_tag_str_lower(tag_name: &str) -> Self {
        Self::from_tag_inline(NameStr::from_str_lower(tag_name))
    }

    /// KYVELIX-W471A: document-interned lowercase tag name (parser path).
    pub(crate) fn from_tag_str_lower_interned(tag_name: &str, interner: &mut StrInterner) -> Self {
        Self::from_tag_inline(NameStr::from_str_lower_interned(tag_name, interner))
    }

    /// KYVELIX-W471A: build from an already-interned/static name.
    pub(crate) fn from_tag_name_str(tag_name: NameStr) -> Self {
        Self::from_tag_inline(tag_name)
    }

    #[inline]
    pub(crate) fn from_tag_inline(tag_name: NameStr) -> Self {
        Self {
            tag_name,
            attrs: SmallVec::new(),
            namespace: None,
            inline_vis_cache: AtomicU64::new(INLINE_VIS_CACHE_INVALID),
        }
    }

    pub fn get_attr(&self, name: &str) -> Option<&str> {
        self.attrs.iter().find(|a| a.name == name).map(|a| a.value.as_str())
    }

    pub fn set_attr(&mut self, name: &str, value: &str) {
        self.set_attr_inner(name, value);
        bump_element_mutation_seq();
    }

    /// KYVELIX-W460A: Document-routed attribute write (the caller already
    /// bumps `Document::mutation_epoch`; skip the process-wide counter so
    /// other documents' scan caches are not invalidated).
    pub(crate) fn set_attr_no_global(&mut self, name: &str, value: &str) {
        self.set_attr_inner(name, value);
    }

    fn set_attr_inner(&mut self, name: &str, value: &str) {
        if let Some(attr) = self.attrs.iter_mut().find(|a| a.name == name) {
            attr.value.clear();
            attr.value.push_str(value);
        } else {
            self.attrs.push(Attr {
                name: NameStr::from_str(name),
                value: InlineStr::from_str(value),
            });
        }
        // KYVELIX-W410A: any attribute write may change `style`/`hidden`;
        // invalidate the cached inline-visibility flags (O(1), no parse).
        self.bump_attr_epoch();
    }

    /// KYVELIX-W422A: set an attribute moving an already-owned value String
    /// into the payload (no second allocation/copy for the value).
    pub fn set_attr_owned(&mut self, name: &str, value: String) {
        if let Some(attr) = self.attrs.iter_mut().find(|a| a.name == name) {
            attr.value = InlineStr::from_string(value);
        } else {
            self.attrs.push(Attr { name: NameStr::from_str(name), value: InlineStr::from_string(value) });
        }
        self.bump_attr_epoch();
        bump_element_mutation_seq();
    }

    /// KYVELIX-W422A: parser start-tag path — first occurrence wins (html
    /// spec duplicate-attribute rule), moving the owned value into the DOM
    /// without a copy. Returns true when inserted.
    pub(crate) fn add_attr_if_absent_owned(&mut self, name: &str, value: InlineStr) -> bool {
        if self.attrs.iter().any(|a| a.name == name) {
            return false;
        }
        self.attrs.push(Attr { name: NameStr::from_str(name), value });
        self.bump_attr_epoch();
        bump_element_mutation_seq();
        true
    }

    pub fn remove_attr(&mut self, name: &str) {
        self.remove_attr_inner(name);
        bump_element_mutation_seq();
    }

    pub(crate) fn remove_attr_no_global(&mut self, name: &str) {
        self.remove_attr_inner(name);
    }

    fn remove_attr_inner(&mut self, name: &str) {
        self.attrs.retain(|a| a.name != name);
        self.bump_attr_epoch();
    }

    pub(crate) fn bump_attr_epoch(&mut self) {
        // KYVELIX-W440A: invalidating the valid bit alone is sufficient (the
        // cache is only read through `&self`, mutated through `&mut self`).
        self.inline_vis_cache
            .store(INLINE_VIS_CACHE_INVALID, Ordering::Relaxed);
    }

    /// Drop the cached inline-visibility flags without touching the attribute
    /// epoch (called by `DomStore::bump_style_version`).
    pub(crate) fn invalidate_inline_vis(&mut self) {
        self.inline_vis_cache
            .store(INLINE_VIS_CACHE_INVALID, Ordering::Relaxed);
    }

    pub fn has_attr(&self, name: &str) -> bool {
        self.get_attr(name).is_some()
    }

    pub fn id(&self) -> Option<&str> {
        self.get_attr("id")
    }

    pub fn class_list(&self) -> Vec<&str> {
        match self.get_attr("class") {
            Some(s) => {
                let n = s.split_whitespace().count();
                let mut out = Vec::with_capacity(n);
                out.extend(s.split_whitespace());
                out
            }
            None => Vec::new(),
        }
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.get_attr("class")
            .map(|s| s.split_whitespace().any(|c| c == class))
            .unwrap_or(false)
    }
}
