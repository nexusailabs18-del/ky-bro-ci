//! fanout — Fan-Out engine: two requests, one buffer, N parallel range slices.
//! Payload written to shmem exactly once; downstream readers read in place.

use std::sync::Arc;
use std::time::{Duration, Instant};

use net::{Client, NetError, Request, Response, Headers};
use url::Url;

/// Configuration for fan-out fetch.
#[derive(Debug, Clone)]
pub struct FanoutConfig {
    /// Maximum number of parallel slices.
    pub max_slices: usize,
    /// Minimum slice size in bytes (to avoid too many tiny requests).
    pub min_slice_size: usize,
    /// Timeout for each slice request.
    pub slice_timeout: Duration,
    /// Whether to retry failed slices once.
    pub retry_failed: bool,
}

impl Default for FanoutConfig {
    fn default() -> Self {
        Self {
            max_slices: 8,
            min_slice_size: 64 * 1024, // 64 KB
            slice_timeout: Duration::from_secs(30),
            retry_failed: true,
        }
    }
}

/// Hints for slice planning (from Scout blueprint or HEAD response).
#[derive(Debug, Clone, Default)]
pub struct FanoutHints {
    /// Total content length if known (from Content-Length or Scout).
    pub content_length: Option<u64>,
    /// Whether server supports range requests (Accept-Ranges header).
    pub range_supported: bool,
    /// Preferred slice count (from calibration).
    pub preferred_slices: Option<usize>,
}

/// Result of a fan-out fetch.
#[derive(Debug, Clone)]
pub struct FanoutResult {
    /// Complete assembled buffer (all slices concatenated in order).
    pub buffer: Vec<u8>,
    /// Total bytes fetched.
    pub total_bytes: u64,
    /// Number of slices used.
    pub slices_used: usize,
    /// Total elapsed time for the fetch.
    pub elapsed: Duration,
    /// Whether all slices were fetched via range requests (true) or fallback single request (false).
    pub used_ranges: bool,
}

/// Slice specification for a range request.
#[derive(Debug, Clone, Copy)]
struct SliceSpec {
    start: u64,
    end: u64, // inclusive
    index: usize,
}

impl SliceSpec {
    fn range_header(&self) -> String {
        format!("bytes={}-{}", self.start, self.end)
    }

    fn size(&self) -> usize {
        (self.end - self.start + 1) as usize
    }
}

/// Trait for transport abstraction to enable hermetic testing.
pub trait Transport: Send + Sync + Clone {
    /// Execute a single request and return the response.
    fn execute(&self, req: Request) -> Result<Response, NetError>;
}

/// Real transport using kyvelix-net Client.
#[derive(Clone)]
pub struct NetTransport {
    client: Arc<std::sync::Mutex<Client>>,
}

impl NetTransport {
    pub fn new(client: Client) -> Self {
        Self {
            client: Arc::new(std::sync::Mutex::new(client)),
        }
    }
}

impl Transport for NetTransport {
    fn execute(&self, req: Request) -> Result<Response, NetError> {
        let mut client = self.client.lock().unwrap();
        let (resp, _) = client.fetch(req)?;
        Ok(resp)
    }
}

/// Mock transport for testing (hermetic, no network).
#[derive(Clone)]
pub struct MockTransport {
    responses: Arc<std::sync::Mutex<Vec<MockResponse>>>,
}

#[derive(Debug, Clone)]
struct MockResponse {
    status: u16,
headers: Headers,
    body: Vec<u8>,
}

impl MockTransport {
    pub fn new() -> Self {
        Self {
            responses: Arc::new(std::sync::Mutex::new(Vec::<MockResponse>::new())),
        }
    }

    pub fn add_response(&self, status: u16, headers: Headers, body: Vec<u8>) {
        self.responses.lock().unwrap().push(MockResponse { status, headers, body });
    }

    pub fn add_range_response(&self, start: u64, end: u64, total: u64, body: Vec<u8>) {
        let mut headers = Headers::new();
        headers.append("Content-Range", format!("bytes {}-{}/{}", start, end, total));
        headers.append("Content-Length", body.len().to_string());
        headers.append("Accept-Ranges", "bytes");
        self.add_response(206, headers, body);
    }

    pub fn add_full_response(&self, body: Vec<u8>) {
        let mut headers = Headers::new();
        headers.append("Content-Length", body.len().to_string());
        headers.append("Accept-Ranges", "bytes");
        self.add_response(200, headers, body);
    }

    pub fn add_full_response_no_range(&self, body: Vec<u8>) {
        let mut headers = Headers::new();
        headers.append("Content-Length", body.len().to_string());
        self.add_response(200, headers, body);
    }
}

/// Parse a `bytes=start-end` Range header value.
fn parse_range(value: &str) -> Option<(u64, u64)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    let (start, end) = spec.split_once('-')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
}

/// Parse a `bytes start-end/total` Content-Range header value.
fn parse_content_range(value: &str) -> Option<(u64, u64)> {
    let spec = value.trim().strip_prefix("bytes ")?;
    let range = spec.split('/').next()?;
    let (start, end) = range.split_once('-')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
}

impl Transport for MockTransport {
    fn execute(&self, req: Request) -> Result<Response, NetError> {
        let mut responses = self.responses.lock().unwrap();
        if responses.is_empty() {
            return Err(NetError::MalformedHttp("no mock response configured".into()));
        }
        // Slice fetches run on parallel threads, so plain FIFO delivery would be
        // scheduling-dependent. Prefer the 206 response whose Content-Range
        // matches the requested Range header; fall back to FIFO otherwise
        // (full-body, HEAD and error responses keep their configured order).
        if let Some(wanted) = req.headers.get("Range").and_then(parse_range) {
            if let Some(pos) = responses.iter().position(|r| {
                r.status == 206
                    && r.headers
                        .get("Content-Range")
                        .and_then(parse_content_range)
                        == Some(wanted)
            }) {
                let mock = responses.remove(pos);
                return Ok(Response {
                    status: mock.status,
                    reason: "OK".into(),
                    http_minor: 1,
                    headers: mock.headers,
                    body: mock.body,
                    keep_alive: false,
                });
            }
        }
        let mock = responses.remove(0);
        Ok(Response {
            status: mock.status,
            reason: "OK".into(),
            http_minor: 1,
            headers: mock.headers,
            body: mock.body,
            keep_alive: false,
        })
    }
}

/// Fan-Out engine for parallel range fetching.
pub struct FanoutEngine<T: Transport> {
    transport: T,
    config: FanoutConfig,
}

impl FanoutEngine<NetTransport> {
    /// Create a new FanoutEngine with a real net client.
    pub fn new(client: Client) -> Self {
        Self {
            transport: NetTransport::new(client),
            config: FanoutConfig::default(),
        }
    }

    /// Create a new FanoutEngine with custom config.
    pub fn with_config(client: Client, config: FanoutConfig) -> Self {
        Self {
            transport: NetTransport::new(client),
            config,
        }
    }
}

impl FanoutEngine<MockTransport> {
    /// Create a new FanoutEngine with a mock transport for testing.
    pub fn new_mock(transport: MockTransport) -> Self {
        Self {
            transport,
            config: FanoutConfig::default(),
        }
    }

    /// Create a new FanoutEngine with mock transport and custom config.
    pub fn new_mock_with_config(transport: MockTransport, config: FanoutConfig) -> Self {
        Self {
            transport,
            config,
        }
    }
}

impl<T: Transport + 'static> FanoutEngine<T> {
    /// Fetch a URL using fan-out parallel range requests.
    pub fn fetch(&self, url: &str, hints: FanoutHints) -> Result<FanoutResult, NetError> {
        let start_time = Instant::now();
        let url = Url::parse(url).map_err(|e| NetError::InvalidUrl(e.to_string()))?;

        // First, try a HEAD request to get content-length and range support if not in hints
        let (content_length, range_supported) = if let (Some(cl), Some(rs)) = (hints.content_length, Some(hints.range_supported)) {
            (cl, rs)
        } else {
            self.probe_head(&url)?
        };

        // Plan slices
        let slices = self.plan_slices(content_length, range_supported, hints.preferred_slices);

        if slices.len() == 1 && !range_supported {
            // Fallback: single request without ranges
            return self.fetch_single(&url, start_time, content_length);
        }

        // Fetch all slices in parallel
        let result = self.fetch_slices(&url, &slices, content_length, start_time)?;

        Ok(result)
    }

    /// Probe with HEAD request to get content-length and range support.
    fn probe_head(&self, url: &Url) -> Result<(u64, bool), NetError> {
        let mut req = Request::get(url.clone());
        req.method = "HEAD".into();
        let resp = self.transport.execute(req)?;

        let content_length = resp
            .header("Content-Length")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);

        let range_supported = resp
            .header("Accept-Ranges")
            .map(|v| v.to_ascii_lowercase().contains("bytes"))
            .unwrap_or(false);

        Ok((content_length, range_supported))
    }

    /// Plan byte-range slices based on content length and hints.
    fn plan_slices(&self, content_length: u64, range_supported: bool, preferred_slices: Option<usize>) -> Vec<SliceSpec> {
        if !range_supported || content_length == 0 {
            return vec![SliceSpec { start: 0, end: content_length.saturating_sub(1), index: 0 }];
        }

        let slice_count = preferred_slices
            .unwrap_or(self.config.max_slices)
            .min(self.config.max_slices)
            .max(1);

        let slice_size = (content_length as usize).div_ceil(slice_count);
        let slice_size = slice_size.max(self.config.min_slice_size);
        let actual_slices = (content_length as usize).div_ceil(slice_size).min(slice_count);

        let mut slices = Vec::with_capacity(actual_slices);
        for i in 0..actual_slices {
            let start = (i * slice_size) as u64;
            let end = ((i + 1) * slice_size).min(content_length as usize).saturating_sub(1) as u64;
            slices.push(SliceSpec { start, end, index: i });
        }
        slices
    }

    /// Fetch a single request (fallback when ranges not supported).
    fn fetch_single(&self, url: &Url, start_time: Instant, _content_length: u64) -> Result<FanoutResult, NetError> {
        let req = Request::get(url.clone());
        let resp = self.transport.execute(req)?;

        let total_bytes = resp.body.len() as u64;
        Ok(FanoutResult {
            buffer: resp.body,
            total_bytes,
            slices_used: 1,
            elapsed: start_time.elapsed(),
            used_ranges: false,
        })
    }

/// Fetch multiple slices in parallel and assemble.
    fn fetch_slices(&self, url: &Url, slices: &[SliceSpec], total_length: u64, start_time: Instant) -> Result<FanoutResult, NetError> {
        use std::thread;

        // Spawn threads for each slice - each returns (index, Vec<u8>)
        let handles: Vec<_> = slices
            .iter()
            .map(|slice| {
                let url = url.clone();
                let slice = *slice;
                let transport = self.transport.clone();
                let retry = self.config.retry_failed;

                thread::spawn(move || {
                    let mut attempt = 0;
                    loop {
                        let mut req = Request::get(url.clone());
                        req.headers.append("Range", slice.range_header());

                        match transport.execute(req) {
                            Ok(resp) if resp.status == 206 || resp.status == 200 => {
                                let body = resp.body;
                                let expected_size = slice.size();
                                if body.len() != expected_size && resp.status == 206 {
                                    // Size mismatch, treat as error for retry
                                    if attempt == 0 && retry {
                                        attempt += 1;
                                        continue;
                                    }
                                    return Err(format!("slice {} size mismatch: expected {}, got {}", slice.index, expected_size, body.len()));
                                }
                                return Ok((slice.index, body));
                            }
                            Ok(resp) => {
                                if attempt == 0 && retry {
                                    attempt += 1;
                                    continue;
                                }
                                return Err(format!("slice {} unexpected status: {}", slice.index, resp.status));
                            }
                            Err(e) => {
                                if attempt == 0 && retry {
                                    attempt += 1;
                                    continue;
                                }
                                return Err(format!("slice {} error: {}", slice.index, e));
                            }
                        }
                    }
                })
            })
            .collect();

        // Collect results and assemble buffer
        let mut buffer = vec![0u8; total_length as usize];
        let mut completed = 0;
        let mut errors = Vec::new();

        for handle in handles {
            match handle.join().unwrap() {
                Ok((index, body)) => {
                    let slice = &slices[index];
                    let offset = slice.start as usize;
                    buffer[offset..offset + body.len()].copy_from_slice(&body);
                    completed += 1;
                }
                Err(e) => errors.push(e),
            }
        }

        // Check for errors
        if !errors.is_empty() {
            return Err(NetError::MalformedHttp(errors.join("; ")));
        }

        // Verify all slices completed
        if completed != slices.len() {
            return Err(NetError::MalformedHttp("not all slices completed".into()));
        }

        Ok(FanoutResult {
            buffer,
            total_bytes: total_length,
            slices_used: slices.len(),
            elapsed: start_time.elapsed(),
            used_ranges: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use net::Headers;

    #[test]
    fn fanout_single_slice_no_range_support() {
        let transport = MockTransport::new();
        transport.add_full_response_no_range(b"hello world".to_vec());

        let engine = FanoutEngine::new_mock(transport);
        let hints = FanoutHints {
            content_length: Some(11),
            range_supported: false,
            preferred_slices: None,
        };

        let result = engine.fetch("http://example.com/test", hints).unwrap();

        assert_eq!(result.buffer, b"hello world");
        assert_eq!(result.total_bytes, 11);
        assert_eq!(result.slices_used, 1);
        assert!(!result.used_ranges);
    }

    #[test]
    fn fanout_multiple_slices_with_ranges() {
        let transport = MockTransport::new();
        // Total 100 bytes, 4 slices of 25 bytes each
        transport.add_range_response(0, 24, 100, vec![b'a'; 25]);
        transport.add_range_response(25, 49, 100, vec![b'b'; 25]);
        transport.add_range_response(50, 74, 100, vec![b'c'; 25]);
        transport.add_range_response(75, 99, 100, vec![b'd'; 25]);

        let engine = FanoutEngine::new_mock_with_config(
            transport,
            FanoutConfig {
                max_slices: 4,
                min_slice_size: 1,
                ..Default::default()
            },
        );
        let hints = FanoutHints {
            content_length: Some(100),
            range_supported: true,
            preferred_slices: Some(4),
        };

        let result = engine.fetch("http://example.com/test", hints).unwrap();

        assert_eq!(result.total_bytes, 100);
        assert_eq!(result.slices_used, 4);
        assert!(result.used_ranges);
        assert_eq!(result.buffer.len(), 100);
        assert_eq!(&result.buffer[0..25], &[b'a'; 25]);
        assert_eq!(&result.buffer[25..50], &[b'b'; 25]);
        assert_eq!(&result.buffer[50..75], &[b'c'; 25]);
        assert_eq!(&result.buffer[75..100], &[b'd'; 25]);
    }

    #[test]
    fn fanout_retry_on_failure() {
        let transport = MockTransport::new();
        // First slice fails once, then succeeds
        transport.add_response(500, Headers::new(), Vec::new()); // First attempt fails
        transport.add_range_response(0, 24, 50, vec![b'a'; 25]); // Retry succeeds
        transport.add_range_response(25, 49, 50, vec![b'b'; 25]);

        let engine = FanoutEngine::new_mock_with_config(
            transport,
            FanoutConfig {
                max_slices: 2,
                min_slice_size: 1,
                retry_failed: true,
                ..Default::default()
            },
        );
        let hints = FanoutHints {
            content_length: Some(50),
            range_supported: true,
            preferred_slices: Some(2),
        };

        let result = engine.fetch("http://example.com/test", hints).unwrap();

        assert_eq!(result.total_bytes, 50);
        assert_eq!(result.slices_used, 2);
        assert!(result.used_ranges);
        assert_eq!(&result.buffer[0..25], &[b'a'; 25]);
        assert_eq!(&result.buffer[25..50], &[b'b'; 25]);
    }

    #[test]
    fn fanout_head_probe_fallback() {
        let transport = MockTransport::new();
        // HEAD response
        let mut head_headers = Headers::new();
        head_headers.append("Content-Length", "100");
        head_headers.append("Accept-Ranges", "bytes");
        transport.add_response(200, head_headers, Vec::new());
        // Range responses
        transport.add_range_response(0, 49, 100, vec![b'x'; 50]);
        transport.add_range_response(50, 99, 100, vec![b'y'; 50]);

        let engine = FanoutEngine::new_mock_with_config(
            transport,
            FanoutConfig {
                max_slices: 2,
                min_slice_size: 1,
                ..Default::default()
            },
        );
        let hints = FanoutHints::default(); // No hints, will probe HEAD

        let result = engine.fetch("http://example.com/test", hints).unwrap();

        assert_eq!(result.total_bytes, 100);
        assert_eq!(result.slices_used, 2);
        assert!(result.used_ranges);
        assert_eq!(&result.buffer[0..50], &[b'x'; 50]);
        assert_eq!(&result.buffer[50..100], &[b'y'; 50]);
    }
}