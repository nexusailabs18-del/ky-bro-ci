//! Scanner: analyzes probe response to detect structure, format, and pagination hints.

use crate::blueprint::{BoundaryPattern, PaginationHints, PayloadMode};
use crate::probe::ProbeResult;
use thiserror::Error;

/// Configuration for the scanner.
#[derive(Debug, Clone)]
pub struct ScannerConfig {
    /// Maximum bytes to scan for format detection.
    pub max_scan_bytes: usize,
    /// Minimum repetition count to consider a pattern.
    pub min_repetitions: usize,
    /// Confidence threshold for blueprint (0.0-1.0).
    pub confidence_threshold: f32,
}

impl Default for ScannerConfig {
    fn default() -> Self {
        Self {
            max_scan_bytes: 512,
            min_repetitions: 2,
            confidence_threshold: 0.7,
        }
    }
}

/// Result of scanning a probe response.
#[derive(Debug, Clone)]
pub struct ScanResult {
    /// Detected content format.
    pub format: ContentFormat,
    /// Detected pagination hints.
    pub pagination: PaginationHints,
    /// Item count estimate.
    pub item_count: usize,
    /// Item byte length distribution (mean, stddev).
    pub item_length_stats: (f64, f64),
    /// Container selector hypothesis (CSS-like).
    pub container_selector: Option<String>,
    /// Boundary pattern for slicing.
    pub boundaries: BoundaryPattern,
    /// Confidence score (0.0-1.0).
    pub confidence: f32,
    /// Recommended payload mode.
    pub mode_hint: PayloadMode,
}

/// Detected content format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentFormat {
    Json,
    Html,
    Xml,
    Csv,
    Binary,
    Unknown,
}

/// Errors that can occur during scanning.
#[derive(Debug, Error)]
pub enum ScannerError {
    #[error("insufficient data: need at least {min} bytes, got {got}")]
    InsufficientData { min: usize, got: usize },
    #[error("format detection failed: {0}")]
    FormatDetection(String),
    #[error("boundary detection failed: {0}")]
    BoundaryDetection(String),
}

/// Scanner for analyzing response structure.
pub struct Scanner {
    config: ScannerConfig,
}

impl Scanner {
    /// Creates a new scanner with the given configuration.
    pub fn new(config: ScannerConfig) -> Self {
        Self { config }
    }

    /// Scans a probe result and returns analysis.
    pub fn scan(&mut self, result: &ProbeResult) -> Result<ScanResult, ScannerError> {
        if result.body.is_empty() {
            return Err(ScannerError::InsufficientData {
                min: 1,
                got: 0,
            });
        }

        // Detect format from Content-Type and content sniffing
        let format = self.detect_format(result);

        // Scan for structure based on format
        let (item_count, item_length_stats, container_selector, boundaries) =
            self.scan_structure(&result.body, format)?;

        // Detect pagination hints
        let pagination = self.detect_pagination(result, format);

        // Calculate confidence
        let confidence = self.calculate_confidence(item_count, &boundaries, &pagination);

        // Determine recommended mode
        let mode_hint = if confidence >= self.config.confidence_threshold {
            match format {
                ContentFormat::Json => PayloadMode::M1,
                ContentFormat::Html => PayloadMode::M1,
                _ => PayloadMode::M0,
            }
        } else {
            PayloadMode::M2
        };

        Ok(ScanResult {
            format,
            pagination,
            item_count,
            item_length_stats,
            container_selector,
            boundaries,
            confidence,
            mode_hint,
        })
    }

    /// Detects content format from headers and content sniffing.
    fn detect_format(&self, result: &ProbeResult) -> ContentFormat {
        // First check Content-Type header
        if let Some(ct) = &result.content_type {
            let ct_lower = ct.to_lowercase();
            if ct_lower.contains("json") {
                return ContentFormat::Json;
            }
            if ct_lower.contains("html") {
                return ContentFormat::Html;
            }
            if ct_lower.contains("xml") {
                return ContentFormat::Xml;
            }
            if ct_lower.contains("csv") {
                return ContentFormat::Csv;
            }
        }

        // Sniff first 512 bytes
        let sniff_len = result.body.len().min(self.config.max_scan_bytes);
        let sample = &result.body[..sniff_len];

        // JSON detection: starts with { or [ after whitespace
        let trimmed: Vec<u8> = sample.iter().skip_while(|b| b.is_ascii_whitespace()).copied().collect();
        if trimmed.starts_with(&[b'{']) || trimmed.starts_with(&[b'[']) {
            // Verify it's valid JSON structure
            if self.looks_like_json(sample) {
                return ContentFormat::Json;
            }
        }

        // HTML detection: contains <html>, <body>, <div>, etc.
        if self.looks_like_html(sample) {
            return ContentFormat::Html;
        }

        // XML detection: starts with <?xml or <root>
        if self.looks_like_xml(sample) {
            return ContentFormat::Xml;
        }

        // CSV detection: lines with consistent comma-separated values
        if self.looks_like_csv(sample) {
            return ContentFormat::Csv;
        }

        ContentFormat::Unknown
    }

    fn looks_like_json(&self, sample: &[u8]) -> bool {
        // Simple heuristic: balanced braces/brackets, colons, commas
        let mut brace_depth = 0;
        let mut bracket_depth = 0;
        let mut in_string = false;
        let mut escape = false;

        for &b in sample {
            if escape {
                escape = false;
                continue;
            }
            if b == b'\\' && in_string {
                escape = true;
                continue;
            }
            if b == b'"' && !escape {
                in_string = !in_string;
                continue;
            }
            if in_string {
                continue;
            }
            match b {
                b'{' => brace_depth += 1,
                b'}' => {
                    if brace_depth == 0 {
                        return false;
                    }
                    brace_depth -= 1;
                }
                b'[' => bracket_depth += 1,
                b']' => {
                    if bracket_depth == 0 {
                        return false;
                    }
                    bracket_depth -= 1;
                }
                _ => {}
            }
        }
        brace_depth == 0 && bracket_depth == 0
    }

    fn looks_like_html(&self, sample: &[u8]) -> bool {
        let sample_lower: Vec<u8> = sample.iter().map(|b| b.to_ascii_lowercase()).collect();
        let tags = [
            b"<html".as_slice(),
            b"<body".as_slice(),
            b"<div".as_slice(),
            b"<span".as_slice(),
            b"<article".as_slice(),
            b"<section".as_slice(),
            b"<li".as_slice(),
            b"<tr".as_slice(),
            b"<td".as_slice(),
        ];
        for tag in tags {
            if sample_lower.windows(tag.len()).any(|w| w == tag) {
                return true;
            }
        }
        false
    }

    fn looks_like_xml(&self, sample: &[u8]) -> bool {
        let trimmed: Vec<u8> = sample.iter().skip_while(|b| b.is_ascii_whitespace()).copied().collect();
        trimmed.starts_with(b"<?xml") || (trimmed.starts_with(b"<") && !self.looks_like_html(sample))
    }

    fn looks_like_csv(&self, sample: &[u8]) -> bool {
        let lines: Vec<&[u8]> = sample.split(|b| *b == b'\n').collect();
        if lines.len() < 2 {
            return false;
        }
        let first_commas = lines[0].iter().filter(|b| **b == b',').count();
        if first_commas == 0 {
            return false;
        }
        lines[1..].iter().all(|line| {
            let commas = line.iter().filter(|b| **b == b',').count();
            commas == first_commas
        })
    }

    /// Scans the body for repeated structure (items).
    fn scan_structure(
        &self,
        body: &[u8],
        format: ContentFormat,
    ) -> Result<(usize, (f64, f64), Option<String>, BoundaryPattern), ScannerError> {
        match format {
            ContentFormat::Json => self.scan_json(body),
            ContentFormat::Html => self.scan_html(body),
            ContentFormat::Xml => self.scan_xml(body),
            ContentFormat::Csv => self.scan_csv(body),
            _ => self.scan_generic(body),
        }
    }

    fn scan_json(&self, body: &[u8]) -> Result<(usize, (f64, f64), Option<String>, BoundaryPattern), ScannerError> {
        // Find top-level array or object with repeated keys
        // Look for patterns like "data":[...], "items":[...], "results":[...]
        let envelope_keys = ["data", "items", "results", "records", "entries", "list"];
        let body_str = std::str::from_utf8(body).unwrap_or("");

        // Try to find array in common envelope keys
        for key in envelope_keys {
            let pattern = format!("\"{}\":", key);
            if let Some(pos) = body_str.find(&pattern) {
                // Found potential array start, scan for items
                if let Some((count, stats, boundaries)) = self.scan_json_array(&body[pos..], key) {
                    return Ok((count, stats, Some(key.to_string()), boundaries));
                }
            }
        }

        // Fallback: scan for any top-level array
        if let Some((count, stats, boundaries)) = self.scan_json_array(body, "") {
            return Ok((count, stats, None, boundaries));
        }

        // Single object - treat as 1 item
        Ok((
            1,
            (body.len() as f64, 0.0),
            None,
            BoundaryPattern {
                start_marker: String::new(),
                start_offset: 0,
                end_marker: String::new(),
                tail_bytes: body.len(),
                delimiter_regex: None,
            },
        ))
    }

    fn scan_json_array(&self, body: &[u8], key: &str) -> Option<(usize, (f64, f64), BoundaryPattern)> {
        let body_str = std::str::from_utf8(body).ok()?;

        // Find the opening bracket of the array
        let array_start = if key.is_empty() {
            body_str.find('[')?
        } else {
            body_str[key.len()..].find('[')? + key.len()
        };

        // Simple array item scanner - count objects in array
        let array_content = &body_str[array_start + 1..];
        let mut item_starts = Vec::new();
        let mut brace_depth = 0;
        let mut bracket_depth = 0;
        let mut in_string = false;
        let mut escape = false;

        for (i, ch) in array_content.char_indices() {
            if escape {
                escape = false;
                continue;
            }
            if ch == '\\' && in_string {
                escape = true;
                continue;
            }
            if ch == '"' && !escape {
                in_string = !in_string;
                continue;
            }
            if in_string {
                continue;
            }
            match ch {
                '{' => {
                    if brace_depth == 0 && bracket_depth == 0 {
                        item_starts.push(i);
                    }
                    brace_depth += 1;
                }
                '}' => {
                    if brace_depth > 0 {
                        brace_depth -= 1;
                    }
                }
                '[' => bracket_depth += 1,
                ']' => {
                    if bracket_depth > 0 {
                        bracket_depth -= 1;
                    } else {
                        // End of array
                        break;
                    }
                }
                _ => {}
            }
        }

        if item_starts.len() < self.config.min_repetitions {
            return None;
        }

        // Calculate item lengths
        let mut lengths = Vec::new();
        for i in 0..item_starts.len() {
            let start = item_starts[i];
            let end = if i + 1 < item_starts.len() {
                item_starts[i + 1]
            } else {
                array_content.len()
            };
            lengths.push(end - start);
        }

        let count = lengths.len();
        let mean = lengths.iter().sum::<usize>() as f64 / count as f64;
        let variance = lengths.iter().map(|l| (*l as f64 - mean).powi(2)).sum::<f64>() / count as f64;
        let stddev = variance.sqrt();

        // Build boundary pattern from first item
        let first_item = &array_content[item_starts[0]..];
        let end_pos = first_item.find('}').unwrap_or(first_item.len());
        let _item_str = &first_item[..=end_pos];

        Some((
            count,
            (mean, stddev),
            BoundaryPattern {
                start_marker: if key.is_empty() { "[".to_string() } else { format!("\"{}\":[", key) },
                start_offset: 0,
                end_marker: "}".to_string(),
                tail_bytes: 0,
                delimiter_regex: None,
            },
        ))
    }

    fn scan_html(&self, body: &[u8]) -> Result<(usize, (f64, f64), Option<String>, BoundaryPattern), ScannerError> {
        // Look for repeated tag patterns like <article>, <li>, <tr>, <div class="item">
        let body_str = std::str::from_utf8(body).unwrap_or("");

        // Common container tags
        let container_tags = ["article", "li", "tr", "div.item", "div.product", "div.card", "section.item"];

        for tag in container_tags {
            let open_tag = format!("<{}", tag);
            let close_tag = format!("</{}>", tag.split('.').next().unwrap_or(tag));

            let mut positions = Vec::new();
            let mut search_start = 0;
            while let Some(pos) = body_str[search_start..].find(&open_tag) {
                positions.push(search_start + pos);
                search_start += pos + open_tag.len();
            }

            if positions.len() >= self.config.min_repetitions {
                // Calculate lengths between consecutive items
                let mut lengths = Vec::new();
                for i in 0..positions.len() {
                    let start = positions[i];
                    let end = if i + 1 < positions.len() {
                        positions[i + 1]
                    } else {
                        // Find closing tag
                        body_str[start..].find(&close_tag).map(|p| start + p + close_tag.len()).unwrap_or(body_str.len())
                    };
                    lengths.push(end - start);
                }

                let count = lengths.len();
                let mean = lengths.iter().sum::<usize>() as f64 / count as f64;
                let variance = lengths.iter().map(|l| (*l as f64 - mean).powi(2)).sum::<f64>() / count as f64;
                let stddev = variance.sqrt();

                return Ok((
                    count,
                    (mean, stddev),
                    Some(tag.to_string()),
                    BoundaryPattern {
                        start_marker: open_tag,
                        start_offset: 0,
                        end_marker: close_tag,
                        tail_bytes: 0,
                        delimiter_regex: None,
                    },
                ));
            }
        }

        // Fallback: single item
        Ok((
            1,
            (body.len() as f64, 0.0),
            None,
            BoundaryPattern {
                start_marker: String::new(),
                start_offset: 0,
                end_marker: String::new(),
                tail_bytes: body.len(),
                delimiter_regex: None,
            },
        ))
    }

    fn scan_xml(&self, body: &[u8]) -> Result<(usize, (f64, f64), Option<String>, BoundaryPattern), ScannerError> {
        // Similar to HTML but for XML
        self.scan_html(body) // Reuse HTML logic for now
    }

    fn scan_csv(&self, body: &[u8]) -> Result<(usize, (f64, f64), Option<String>, BoundaryPattern), ScannerError> {
        let body_str = std::str::from_utf8(body).unwrap_or("");
        let lines: Vec<&str> = body_str.lines().collect();
        if lines.len() < 2 {
            return Ok((
                1,
                (body.len() as f64, 0.0),
                None,
                BoundaryPattern {
                    start_marker: String::new(),
                    start_offset: 0,
                    end_marker: "\n".to_string(),
                    tail_bytes: 0,
                    delimiter_regex: None,
                },
            ));
        }

        // First line is header, rest are data rows
        let count = lines.len() - 1;
        let lengths: Vec<usize> = lines[1..].iter().map(|l| l.len() + 1).collect(); // +1 for newline
        let mean = lengths.iter().sum::<usize>() as f64 / count as f64;
        let variance = lengths.iter().map(|l| (*l as f64 - mean).powi(2)).sum::<f64>() / count as f64;
        let stddev = variance.sqrt();

        Ok((
            count,
            (mean, stddev),
            Some("csv-row".to_string()),
            BoundaryPattern {
                start_marker: String::new(),
                start_offset: lines[0].len() + 1, // Skip header
                end_marker: "\n".to_string(),
                tail_bytes: 0,
                delimiter_regex: None,
            },
        ))
    }

    fn scan_generic(&self, body: &[u8]) -> Result<(usize, (f64, f64), Option<String>, BoundaryPattern), ScannerError> {
        // No structure detected - treat as single blob
        Ok((
            1,
            (body.len() as f64, 0.0),
            None,
            BoundaryPattern {
                start_marker: String::new(),
                start_offset: 0,
                end_marker: String::new(),
                tail_bytes: body.len(),
                delimiter_regex: None,
            },
        ))
    }

    fn detect_pagination(&self, result: &ProbeResult, format: ContentFormat) -> PaginationHints {
        let mut hints = PaginationHints::default();

        // Check Link header
        if let Some(link) = result.headers.get("link") {
            hints.link_header = Some(link.clone());
        }

        // Check JSON envelope for pagination keys
        if format == ContentFormat::Json {
            let body_str = std::str::from_utf8(&result.body).unwrap_or("");
            let pagination_keys = ["next", "cursor", "offset", "page", "after", "before", "has_more", "has_next"];
            for key in pagination_keys {
                if body_str.contains(&format!("\"{}\"", key)) {
                    hints.json_envelope_keys.push(key.to_string());
                }
            }
        }

        hints
    }

    fn calculate_confidence(&self, item_count: usize, boundaries: &BoundaryPattern, pagination: &PaginationHints) -> f32 {
        let mut confidence: f32 = 0.0;

        // Base confidence from item count
        if item_count >= 10 {
            confidence += 0.4;
        } else if item_count >= 3 {
            confidence += 0.4;
        }

        // Confidence from boundary detection
        if !boundaries.start_marker.is_empty() && !boundaries.end_marker.is_empty() {
            confidence += 0.3;
        }

        // Confidence from pagination hints
        if pagination.link_header.is_some() {
            confidence += 0.2;
        }
        if !pagination.json_envelope_keys.is_empty() {
            confidence += 0.2;
        }

        confidence.min(1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::ProbeResult;
    use std::collections::HashMap;
    use std::time::Duration;

    fn make_probe_result(body: &[u8], content_type: &str) -> ProbeResult {
        ProbeResult {
            status: 200,
            headers: HashMap::new(),
            body: body.to_vec(),
            truncated: false,
            elapsed: Duration::from_millis(10),
            range_honored: false,
            content_type: Some(content_type.to_string()),
            content_length: Some(body.len() as u64),
            etag: None,
            last_modified: None,
            accept_ranges: None,
        }
    }

    #[test]
    fn scanner_json_array() {
        let body = br#"{"data":[{"id":1,"name":"a"},{"id":2,"name":"b"},{"id":3,"name":"c"}]}"#;
        let result = make_probe_result(body, "application/json");

        let mut scanner = Scanner::new(ScannerConfig::default());
        let scan = scanner.scan(&result).unwrap();

        assert_eq!(scan.format, ContentFormat::Json);
        assert_eq!(scan.item_count, 3);
        assert!(scan.confidence > 0.5);
        assert_eq!(scan.mode_hint, PayloadMode::M1);
    }

    #[test]
    fn scanner_json_items_key() {
        let body = br#"{"items":[{"x":1},{"x":2},{"x":3},{"x":4}]}"#;
        let result = make_probe_result(body, "application/json");

        let mut scanner = Scanner::new(ScannerConfig::default());
        let scan = scanner.scan(&result).unwrap();

        assert_eq!(scan.item_count, 4);
        assert_eq!(scan.container_selector, Some("items".to_string()));
    }

    #[test]
    fn scanner_html_articles() {
        let body = b"<html><body><article class=\"item\">A</article><article class=\"item\">B</article><article class=\"item\">C</article></body></html>";
        let result = make_probe_result(body, "text/html");

        let mut scanner = Scanner::new(ScannerConfig::default());
        let scan = scanner.scan(&result).unwrap();

        assert_eq!(scan.format, ContentFormat::Html);
        assert_eq!(scan.item_count, 3);
        assert!(scan.container_selector.is_some());
    }

    #[test]
    fn scanner_csv() {
        let body = b"id,name\n1,foo\n2,bar\n3,baz\n";
        let result = make_probe_result(body, "text/csv");

        let mut scanner = Scanner::new(ScannerConfig::default());
        let scan = scanner.scan(&result).unwrap();

        assert_eq!(scan.format, ContentFormat::Csv);
        assert_eq!(scan.item_count, 3);
    }

    #[test]
    fn scanner_pagination_link_header() {
        let mut headers = HashMap::new();
        headers.insert("link".to_string(), "<https://api.example.com/page=2>; rel=\"next\"".to_string());
        let body = br#"{"data":[{"id":1}]}"#;
        let result = ProbeResult {
            status: 200,
            headers,
            body: body.to_vec(),
            truncated: false,
            elapsed: Duration::from_millis(10),
            range_honored: false,
            content_type: Some("application/json".to_string()),
            content_length: Some(body.len() as u64),
            etag: None,
            last_modified: None,
            accept_ranges: None,
        };

        let mut scanner = Scanner::new(ScannerConfig::default());
        let scan = scanner.scan(&result).unwrap();

        assert!(scan.pagination.link_header.is_some());
    }

    #[test]
    fn scanner_pagination_json_keys() {
        let body = br#"{"data":[{"id":1}],"next":"cursor123","has_more":true}"#;
        let result = make_probe_result(body, "application/json");

        let mut scanner = Scanner::new(ScannerConfig::default());
        let scan = scanner.scan(&result).unwrap();

        assert!(scan.pagination.json_envelope_keys.contains(&"next".to_string()));
        assert!(scan.pagination.json_envelope_keys.contains(&"has_more".to_string()));
    }

    #[test]
    fn scanner_low_confidence_fallbacks_to_m2() {
        let body = b"just some random text without structure";
        let result = make_probe_result(body, "text/plain");

        let mut scanner = Scanner::new(ScannerConfig::default());
        let scan = scanner.scan(&result).unwrap();

        assert_eq!(scan.format, ContentFormat::Unknown);
        assert_eq!(scan.mode_hint, PayloadMode::M2);
    }
}