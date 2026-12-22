//! Lazy-loading and srcset support (M10).
//!
//! Implements `loading=lazy|eager` parsing, viewport intersection checks,
//! and `srcset` candidate parsing/selection per HTML spec.

/// Loading attribute values for img/iframe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoadingMode {
    #[default]
    Eager,
    Lazy,
}

impl LoadingMode {
    /// Parse loading attribute value.
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "lazy" => Self::Lazy,
            "eager" => Self::Eager,
            _ => Self::Eager, // Default to eager for invalid values
        }
    }

    /// Check if this mode defers loading.
    pub fn is_deferred(&self) -> bool {
        matches!(self, Self::Lazy)
    }
}

/// Viewport rectangle for intersection checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ViewportRect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    pub fn contains(&self, rect: &ElementRect) -> bool {
        rect.x >= self.x &&
        rect.y >= self.y &&
        rect.x + rect.width as i32 <= self.x + self.width as i32 &&
        rect.y + rect.height as i32 <= self.y + self.height as i32
    }

    pub fn intersects(&self, rect: &ElementRect) -> bool {
        rect.x < self.x + self.width as i32 &&
        rect.x + rect.width as i32 > self.x &&
        rect.y < self.y + self.height as i32 &&
        rect.y + rect.height as i32 > self.y
    }

    /// Check if element is near viewport (within threshold for lazy loading).
    pub fn is_near(&self, rect: &ElementRect, threshold_px: u32) -> bool {
        let expanded = ViewportRect {
            x: self.x - threshold_px as i32,
            y: self.y - threshold_px as i32,
            width: self.width + 2 * threshold_px,
            height: self.height + 2 * threshold_px,
        };
        expanded.intersects(rect)
    }
}

/// Element rectangle for layout calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElementRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ElementRect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    pub fn from_bounds(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            x: left,
            y: top,
            width: (right - left).max(0) as u32,
            height: (bottom - top).max(0) as u32,
        }
    }
}

/// Check if a lazy-loaded element should be deferred based on viewport position.
/// Returns true if loading should be deferred (element not near viewport).
pub fn is_deferred(rect: &ElementRect, viewport: &ViewportRect, threshold_px: u32) -> bool {
    !viewport.is_near(rect, threshold_px)
}

/// Default lazy-load threshold (Chrome uses ~3000px).
pub const DEFAULT_LAZY_THRESHOLD_PX: u32 = 3000;

/// Srcset candidate with descriptor.
#[derive(Debug, Clone, PartialEq)]
pub struct SrcsetCandidate {
    pub url: String,
    pub width: Option<u32>,      // w descriptor
    pub density: Option<f32>,    // x descriptor
}

impl SrcsetCandidate {
    /// Create a candidate with width descriptor.
    pub fn with_width(url: String, width: u32) -> Self {
        Self { url, width: Some(width), density: None }
    }

    /// Create a candidate with density descriptor.
    pub fn with_density(url: String, density: f32) -> Self {
        Self { url, width: None, density: Some(density) }
    }

    /// Create a candidate with no descriptor (defaults to 1x).
    pub fn plain(url: String) -> Self {
        Self { url, width: None, density: None }
    }

    /// Check if candidate has a valid descriptor.
    pub fn has_descriptor(&self) -> bool {
        self.width.is_some() || self.density.is_some()
    }
}

/// Parse srcset attribute into candidates.
/// Per HTML spec: comma-separated, each entry = URL + optional descriptor (w or x).
pub fn parse_srcset(srcset: &str) -> Vec<SrcsetCandidate> {
    let mut candidates = Vec::new();
    let mut pos = 0;
    let bytes = srcset.as_bytes();

    while pos < bytes.len() {
        // Skip whitespace and commas
        while pos < bytes.len() && (bytes[pos].is_ascii_whitespace() || bytes[pos] == b',') {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }

        // Parse URL (may be quoted)
        let url = parse_srcset_url(bytes, &mut pos);
        if url.is_empty() {
            break;
        }

        // Skip whitespace
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }

        // Parse descriptor
        let (width, density) = if pos < bytes.len() {
            parse_srcset_descriptor(bytes, &mut pos)
        } else {
            (None, None)
        };

        candidates.push(SrcsetCandidate { url, width, density });

        // Skip trailing whitespace
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
    }

    candidates
}

fn parse_srcset_url(bytes: &[u8], pos: &mut usize) -> String {
    let mut in_quotes = false;
    let mut quote_char = 0u8;

    // Skip leading whitespace
    while *pos < bytes.len() && bytes[*pos].is_ascii_whitespace() {
        *pos += 1;
    }

    if *pos < bytes.len() && (bytes[*pos] == b'"' || bytes[*pos] == b'\'') {
        in_quotes = true;
        quote_char = bytes[*pos];
        *pos += 1;
    }

    let start = *pos;

    while *pos < bytes.len() {
        let c = bytes[*pos];
        if in_quotes {
            if c == quote_char {
                // Found closing quote, don't include it
                *pos += 1;
                break;
            }
        } else {
            if c.is_ascii_whitespace() || c == b',' {
                break;
            }
        }
        *pos += 1;
    }

    let end = *pos;
    if in_quotes && end > start && bytes[end - 1] == quote_char {
        // Exclude the closing quote
        String::from_utf8_lossy(&bytes[start..end - 1]).trim().to_string()
    } else {
        String::from_utf8_lossy(&bytes[start..end]).trim().to_string()
}
    }

fn parse_srcset_descriptor(bytes: &[u8], pos: &mut usize) -> (Option<u32>, Option<f32>) {
    let _start = *pos;

    // Parse number
    let mut num_str = String::new();
    while *pos < bytes.len() && (bytes[*pos].is_ascii_digit() || bytes[*pos] == b'.') {
        num_str.push(bytes[*pos] as char);
        *pos += 1;
    }

    if num_str.is_empty() {
        return (None, None);
    }

    // Check descriptor unit
    if *pos < bytes.len() {
        match bytes[*pos] {
            b'w' | b'W' => {
                *pos += 1;
                if let Ok(w) = num_str.parse::<u32>() {
                    return (Some(w), None);
                }
            }
            b'x' | b'X' => {
                *pos += 1;
                if let Ok(d) = num_str.parse::<f32>() {
                    return (None, Some(d));
                }
            }
            _ => {}
        }
    }

    (None, None)
}

/// Pick the best srcset candidate for given viewport width and device pixel ratio.
/// Implements the HTML spec algorithm for srcset selection.
pub fn pick_srcset(candidates: &[SrcsetCandidate], viewport_width: u32, dpr: f32) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }

    // Filter candidates with valid descriptors
    let valid_candidates: Vec<&SrcsetCandidate> = candidates.iter()
        .filter(|c| c.has_descriptor())
        .collect();

    if valid_candidates.is_empty() {
        // No descriptors - return first candidate
        return Some(candidates[0].url.clone());
    }

    // Find the candidate with density closest to the DPR
    // Per HTML spec: candidate density = width / viewport_width (for w descriptors) or explicit density (for x descriptors)
    // Target density = DPR
    // Pick the candidate with density closest to DPR
    let mut best = &valid_candidates[0];
    let mut best_diff = (best.effective_density(viewport_width, dpr) - dpr).abs();

    for candidate in &valid_candidates[1..] {
        let density = candidate.effective_density(viewport_width, dpr);
        let diff = (density - dpr).abs();
        if diff < best_diff || (diff == best_diff && density > best.effective_density(viewport_width, dpr)) {
            best = candidate;
            best_diff = diff;
        }
    }

    Some(best.url.clone())
}

impl SrcsetCandidate {
    fn effective_density(&self, viewport_width: u32, _dpr: f32) -> f32 {
        if let Some(d) = self.density {
            d
        } else if let Some(w) = self.width {
            if viewport_width > 0 {
                w as f32 / viewport_width as f32
            } else {
                1.0
            }
        } else {
            1.0
        }
    }
}

/// Parse sizes attribute (simplified - returns effective viewport width for each media condition).
/// Full implementation would parse media queries.
pub fn parse_sizes(_sizes: &str, viewport_width: u32) -> u32 {
    // Simplified: just return viewport width
    // Real implementation would parse media conditions like "(max-width: 600px) 100vw, 50vw"
    viewport_width
}

/// Lazy loading configuration.
#[derive(Debug, Clone)]
pub struct LazyLoadConfig {
    pub threshold_px: u32,
    pub root_margin: String, // CSS margin string for IntersectionObserver
}

impl Default for LazyLoadConfig {
    fn default() -> Self {
        Self {
            threshold_px: DEFAULT_LAZY_THRESHOLD_PX,
            root_margin: "0px".to_string(),
        }
    }
}

/// Determine if an image/iframe should lazy-load based on config and position.
pub fn should_lazy_load(
    loading: LoadingMode,
    rect: &ElementRect,
    viewport: &ViewportRect,
    config: &LazyLoadConfig,
) -> bool {
    if loading != LoadingMode::Lazy {
        return false;
    }
    is_deferred(rect, viewport, config.threshold_px)
}

/// HTMLImageElement lazy loading state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageLoadState {
    /// Not yet started (waiting for intersection)
    Deferred,
    /// Loading in progress
    Loading,
    /// Loaded successfully
    Loaded,
    /// Load failed
    Error,
}

/// Track lazy loading state for elements.
#[derive(Debug, Default)]
pub struct LazyLoadTracker {
    states: std::collections::HashMap<u32, ImageLoadState>, // NodeId -> state
}

impl LazyLoadTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_state(&mut self, node_id: u32, state: ImageLoadState) {
        self.states.insert(node_id, state);
    }

    pub fn get_state(&self, node_id: u32) -> ImageLoadState {
        self.states.get(&node_id).copied().unwrap_or(ImageLoadState::Deferred)
    }

    pub fn is_deferred(&self, node_id: u32) -> bool {
        matches!(self.get_state(node_id), ImageLoadState::Deferred)
    }

    pub fn mark_loading(&mut self, node_id: u32) {
        self.set_state(node_id, ImageLoadState::Loading);
    }

    pub fn mark_loaded(&mut self, node_id: u32) {
        self.set_state(node_id, ImageLoadState::Loaded);
    }

    pub fn mark_error(&mut self, node_id: u32) {
        self.set_state(node_id, ImageLoadState::Error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loading_mode_parse() {
        assert_eq!(LoadingMode::parse("lazy"), LoadingMode::Lazy);
        assert_eq!(LoadingMode::parse("eager"), LoadingMode::Eager);
        assert_eq!(LoadingMode::parse("LAZY"), LoadingMode::Lazy);
        assert_eq!(LoadingMode::parse("invalid"), LoadingMode::Eager);
        assert_eq!(LoadingMode::parse(""), LoadingMode::Eager);
    }

    #[test]
    fn viewport_intersects() {
        let viewport = ViewportRect::new(0, 0, 800, 600);
        let rect = ElementRect::new(100, 100, 200, 150);
        assert!(viewport.intersects(&rect));

        let rect2 = ElementRect::new(1000, 100, 200, 150);
        assert!(!viewport.intersects(&rect2));
    }

    #[test]
    fn viewport_contains() {
        let viewport = ViewportRect::new(0, 0, 800, 600);
        let rect = ElementRect::new(100, 100, 200, 150);
        assert!(viewport.contains(&rect));

        let rect2 = ElementRect::new(-10, 100, 200, 150);
        assert!(!viewport.contains(&rect2));
    }

    #[test]
    fn is_deferred_near_viewport() {
        let viewport = ViewportRect::new(0, 0, 800, 600);
        let rect = ElementRect::new(100, 100, 200, 150);
        assert!(!is_deferred(&rect, &viewport, DEFAULT_LAZY_THRESHOLD_PX));

        let rect2 = ElementRect::new(5000, 100, 200, 150);
        assert!(is_deferred(&rect2, &viewport, DEFAULT_LAZY_THRESHOLD_PX));
    }

    #[test]
    fn parse_srcset_simple() {
        let srcset = "image-1x.jpg 1x, image-2x.jpg 2x";
        let candidates = parse_srcset(srcset);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].url, "image-1x.jpg");
        assert_eq!(candidates[0].density, Some(1.0));
        assert_eq!(candidates[1].url, "image-2x.jpg");
        assert_eq!(candidates[1].density, Some(2.0));
    }

    #[test]
    fn parse_srcset_width() {
        let srcset = "image-400.jpg 400w, image-800.jpg 800w, image-1200.jpg 1200w";
        let candidates = parse_srcset(srcset);
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0].width, Some(400));
        assert_eq!(candidates[1].width, Some(800));
        assert_eq!(candidates[2].width, Some(1200));
    }

    #[test]
    fn parse_srcset_mixed() {
        let srcset = "image.jpg, image-2x.jpg 2x, image-400.jpg 400w";
        let candidates = parse_srcset(srcset);
        assert_eq!(candidates.len(), 3);
        assert!(!candidates[0].has_descriptor());
        assert_eq!(candidates[1].density, Some(2.0));
        assert_eq!(candidates[2].width, Some(400));
    }

    #[test]
    fn parse_srcset_quoted() {
        let srcset = "\"image with spaces.jpg\" 1x, 'another.jpg' 2x";
        let candidates = parse_srcset(srcset);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].url, "image with spaces.jpg");
        assert_eq!(candidates[1].url, "another.jpg");
    }

    #[test]
    fn pick_srcset_density() {
        let candidates = vec![
            SrcsetCandidate::with_density("1x.jpg".into(), 1.0),
            SrcsetCandidate::with_density("2x.jpg".into(), 2.0),
            SrcsetCandidate::with_density("3x.jpg".into(), 3.0),
        ];

        // DPR 1.0 -> pick 1x
        assert_eq!(pick_srcset(&candidates, 800, 1.0), Some("1x.jpg".into()));

        // DPR 2.0 -> pick 2x
        assert_eq!(pick_srcset(&candidates, 800, 2.0), Some("2x.jpg".into()));

        // DPR 1.5 -> pick 2x (closest >= 1)
        assert_eq!(pick_srcset(&candidates, 800, 1.5), Some("2x.jpg".into()));
    }

    #[test]
    fn pick_srcset_width() {
        let candidates = vec![
            SrcsetCandidate::with_width("400.jpg".into(), 400),
            SrcsetCandidate::with_width("800.jpg".into(), 800),
            SrcsetCandidate::with_width("1200.jpg".into(), 1200),
        ];

        // Viewport 800px, DPR 1.0 -> 800w (1.0 density)
        assert_eq!(pick_srcset(&candidates, 800, 1.0), Some("800.jpg".into()));

        // Viewport 800px, DPR 2.0 -> 1200w (1.5 density, closest to 2.0)
        assert_eq!(pick_srcset(&candidates, 800, 2.0), Some("1200.jpg".into()));

        // Viewport 400px, DPR 1.0 -> 400w
        assert_eq!(pick_srcset(&candidates, 400, 1.0), Some("400.jpg".into()));
    }

    #[test]
    fn pick_srcset_no_descriptors() {
        let candidates = vec![
            SrcsetCandidate::plain("first.jpg".into()),
            SrcsetCandidate::plain("second.jpg".into()),
        ];
        assert_eq!(pick_srcset(&candidates, 800, 1.0), Some("first.jpg".into()));
    }

    #[test]
    fn lazy_load_tracker() {
        let mut tracker = LazyLoadTracker::new();
        assert!(tracker.is_deferred(1));
        tracker.mark_loading(1);
        assert!(!tracker.is_deferred(1));
        tracker.mark_loaded(1);
        assert_eq!(tracker.get_state(1), ImageLoadState::Loaded);
    }

    #[test]
    fn test_should_lazy_load() {
        let viewport = ViewportRect::new(0, 0, 800, 600);
        let rect = ElementRect::new(5000, 100, 200, 150);
        let config = LazyLoadConfig::default();

        assert!(should_lazy_load(LoadingMode::Lazy, &rect, &viewport, &config));
        assert!(!should_lazy_load(LoadingMode::Eager, &rect, &viewport, &config));

        let rect2 = ElementRect::new(100, 100, 200, 150);
        assert!(!should_lazy_load(LoadingMode::Lazy, &rect2, &viewport, &config));
    }
}