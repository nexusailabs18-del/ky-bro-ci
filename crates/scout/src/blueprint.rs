//! Blueprint: the output of Scout analysis, used by Fan-Out for extraction.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use url::Url;

/// Payload extraction mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PayloadMode {
    /// Raw mode: byte ranges only, no parsing.
    M0,
    /// Micro-DOM mode: parse slices to micro-DOM, extract fields.
    M1,
    /// Full render mode: full DOM + JS execution.
    M2,
}

impl Default for PayloadMode {
    fn default() -> Self {
        PayloadMode::M1
    }
}

/// Boundary pattern for slicing payload into records.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoundaryPattern {
    /// Start marker (e.g., "<article", "{\"id\"").
    pub start_marker: String,
    /// Offset from start marker to actual record start.
    pub start_offset: usize,
    /// End marker (e.g., "</article>", "}").
    pub end_marker: String,
    /// Tail bytes to include after end marker.
    pub tail_bytes: usize,
    /// Optional delimiter regex for splitting.
    pub delimiter_regex: Option<String>,
}

impl Default for BoundaryPattern {
    fn default() -> Self {
        Self {
            start_marker: String::new(),
            start_offset: 0,
            end_marker: String::new(),
            tail_bytes: 0,
            delimiter_regex: None,
        }
    }
}

/// Key for blueprint cache: (origin, path-template, etag/last-modified).
#[derive(Debug, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlueprintKey {
    pub origin: String,
    pub path_template: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl BlueprintKey {
    /// Creates a key from a URL and optional validators.
    pub fn from_url(url: &Url, etag: Option<String>, last_modified: Option<String>) -> Self {
        let origin = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));
        let path = url.path().to_string();
        // Simplify path to template (replace numeric IDs with *)
        let path_template = path
            .split('/')
            .map(|seg| {
                if seg.parse::<u64>().is_ok() {
                    "*"
                } else {
                    seg
                }
            })
            .collect::<Vec<_>>()
            .join("/");

        Self {
            origin,
            path_template,
            etag,
            last_modified,
        }
    }
}

/// Blueprint: structural analysis result for a target URL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blueprint {
    /// Estimated number of items.
    pub item_count: usize,
    /// CSS-like container selector hypothesis.
    pub container_selector: Option<String>,
    /// Boundary pattern for slicing.
    pub boundaries: BoundaryPattern,
    /// Predicted total payload size in bytes.
    pub predicted_bytes: u64,
    /// Content-Length from probe response (if available).
    pub content_length: Option<u64>,
    /// Confidence score (0.0-1.0).
    pub confidence: f32,
    /// ETag from probe response.
    pub etag: Option<String>,
    /// Last-Modified from probe response.
    pub last_modified: Option<String>,
    /// Recommended payload mode.
    pub mode_hint: PayloadMode,
    /// Content-Type from probe.
    pub content_type: Option<String>,
    /// Whether server supports Range requests.
    pub range_supported: bool,
    /// Pagination hints.
    pub pagination: PaginationHints,
    /// Cache metadata.
    pub created_at: u64,
    pub ttl_sec: u64,
}

/// Pagination hints for Delta-Crawl and multi-page extraction.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PaginationHints {
    /// Link header value.
    pub link_header: Option<String>,
    /// JSON envelope keys suggesting pagination.
    pub json_envelope_keys: Vec<String>,
    /// Cursor/offset/next token patterns.
    pub cursor_patterns: Vec<String>,
    /// Detected pagination type.
    pub pagination_type: PaginationType,
}

/// Type of pagination detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PaginationType {
    #[default]
    None,
    LinkHeader,
    Cursor,
    Offset,
    PageNumber,
    InfiniteScroll,
}

impl Blueprint {
    /// Creates a new blueprint with current timestamp.
    pub fn new(
        item_count: usize,
        container_selector: Option<String>,
        boundaries: BoundaryPattern,
        predicted_bytes: u64,
        content_length: Option<u64>,
        confidence: f32,
        etag: Option<String>,
        last_modified: Option<String>,
        mode_hint: PayloadMode,
        content_type: Option<String>,
        range_supported: bool,
        pagination: PaginationHints,
        ttl_sec: u64,
    ) -> Self {
        let created_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        Self {
            item_count,
            container_selector,
            boundaries,
            predicted_bytes,
            content_length,
            confidence,
            etag,
            last_modified,
            mode_hint,
            content_type,
            range_supported,
            pagination,
            created_at,
            ttl_sec,
        }
    }

    /// Checks if the blueprint is still valid (not expired).
    pub fn is_valid(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        now < self.created_at + self.ttl_sec
    }

    /// Checks if the blueprint has drifted significantly from a new probe.
    pub fn has_drifted(&self, new_item_count: usize) -> bool {
        if self.item_count == 0 {
            return true;
        }
        let drift = (self.item_count as f64 - new_item_count as f64).abs() / self.item_count as f64;
        drift > 0.05 // 5% drift threshold
    }

    /// Returns the cache key for this blueprint.
    pub fn cache_key(&self, url: &Url) -> BlueprintKey {
        BlueprintKey::from_url(url, self.etag.clone(), self.last_modified.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blueprint_key_from_url() {
        let url = Url::parse("https://example.com/api/items/123").unwrap();
        let key = BlueprintKey::from_url(&url, Some("\"abc\"".into()), None);

        assert_eq!(key.origin, "https://example.com");
        assert_eq!(key.path_template, "/api/items/*");
        assert_eq!(key.etag, Some("\"abc\"".to_string()));
    }

    #[test]
    fn blueprint_validity() {
        let bp = Blueprint::new(
            10,
            None,
            BoundaryPattern::default(),
            1000,
            None, // content_length
            0.9,
            None,
            None,
            PayloadMode::M1,
            None,
            false,
            PaginationHints::default(),
            3600,
        );

        assert!(bp.is_valid());
    }

    #[test]
    fn blueprint_drift_detection() {
        let bp = Blueprint::new(
            100,
            None,
            BoundaryPattern::default(),
            10000,
            None, // content_length
            0.9,
            None,
            None,
            PayloadMode::M1,
            None,
            false,
            PaginationHints::default(),
            3600,
        );

        assert!(!bp.has_drifted(102)); // 2% drift - OK
        assert!(!bp.has_drifted(95));  // 5% drift - OK
        assert!(bp.has_drifted(106));  // 6% drift - DRIFTED
        assert!(bp.has_drifted(94));   // 6% drift - DRIFTED
    }
}