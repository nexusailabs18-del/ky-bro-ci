//! Node.js-compatible API surface running on QuickJS internally.
//!
//! This backend provides `require()` / `module.exports`, `package.json`
//! resolution with `node_modules` lookup, and the core `node:*` built-ins
//! (fs, path, url, buffer, events, process, os, util, stream, assert,
//! querystring, timers) — implemented in pure Rust (host functions) + JS
//! (the prelude in `node_prelude.js`). It is NOT a real Node.js runtime and
//! has no V8 dependency.
//!
//! Layout:
//! - [`NodeEngine`] — the `JsEngine` impl (delegates to QuickJS).
//! - [`NodeWebApiRegistry`] — installs the host functions and the JS prelude.
//! - Host functions (`__kyvelix_node_*`) do real file-system / OS work;
//!   everything else (Buffer, path, url, events, util, assert, ...) is pure
//!   JS in the prelude.
//!
//! The backend is only compiled with the `backend-node` feature and is only
//! handed out by the selector when explicitly selected (`force_backend`,
//! `--backend-map`, or a `node_api_origins` match). The default build does
//! not include it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::backends::quickjs::{QuickJsEngine, QuickJsEventLoop};
use crate::engine::{
    EngineFeature, InstallMode, JsContextHandle, JsEngine, JsError, JsEventLoop, JsRuntimeHandle,
    JsValueHandle, PreludeBytecode, PreludeCacheStats, RuntimeOptions, WebApiRegistry,
};
use crate::snapshot::{InstallMode as SnapshotInstallMode, PreludeBytecode as QuickJsPreludeBytecode};

const NODE_PRELUDE: &str = include_str!("node_prelude.js");
const NODE_VERSION: &str = "v20.11.1";

fn platform() -> &'static str {
    if cfg!(target_os = "linux") { "linux" } else if cfg!(target_os = "macos") { "darwin" } else if cfg!(target_os = "windows") { "win32" } else { "unknown" }
}
fn arch() -> &'static str {
    if cfg!(target_arch = "x86_64") { "x64" } else if cfg!(target_arch = "aarch64") { "arm64" } else if cfg!(target_arch = "x86") { "ia32" } else { "unknown" }
}
fn os_type() -> &'static str {
    if cfg!(target_os = "linux") { "Linux" } else if cfg!(target_os = "macos") { "Darwin" } else if cfg!(target_os = "windows") { "Windows_NT" } else { "Unknown" }
}
fn endianness() -> &'static str {
    if cfg!(target_endian = "little") { "LE" } else { "BE" }
}

/// Wrapper to make Arc<QuickJsPreludeBytecode> implement the engine-agnostic PreludeBytecode trait.
struct PreludeBytecodeWrapper(Arc<QuickJsPreludeBytecode>);

impl PreludeBytecode for PreludeBytecodeWrapper {
    fn key(&self) -> crate::engine::PreludeKey {
        let k = self.0.key();
        crate::engine::PreludeKey {
            hash: k.hash(),
            source_len: k.source_len(),
        }
    }
    fn bytecode_len(&self) -> usize {
        self.0.bytecode_len()
    }
    fn filename(&self) -> &str {
        self.0.filename()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn convert_install_mode(mode: SnapshotInstallMode) -> InstallMode {
    match mode {
        SnapshotInstallMode::Bytecode => InstallMode::Bytecode,
        SnapshotInstallMode::Fallback => InstallMode::Fallback,
        SnapshotInstallMode::Direct => InstallMode::Direct,
    }
}

/// Node.js engine implementation wrapping QuickJS.
#[derive(Debug, Default)]
pub struct NodeEngine {
    quickjs: QuickJsEngine,
}

impl NodeEngine {
    /// Create a new NodeEngine.
    pub fn new() -> Result<Self, JsError> {
        Ok(Self {
            quickjs: QuickJsEngine,
        })
    }
}

impl JsEngine for NodeEngine {
    fn name(&self) -> &'static str {
        "node"
    }

    fn new_runtime(&self, options: RuntimeOptions) -> Result<Box<dyn JsRuntimeHandle>, JsError> {
        let rt = self.quickjs.new_runtime(options)?;
        Ok(Box::new(NodeRuntime { inner: rt }))
    }

    fn supports(&self, feature: EngineFeature) -> bool {
        match feature {
            EngineFeature::Wasm => false,
            EngineFeature::NodeApi => true,
            EngineFeature::Inspector => false,
            EngineFeature::SharedArrayBuffer => false,
            EngineFeature::BigInt => true,
            EngineFeature::TopLevelAwait => true,
        }
    }

    fn create_event_loop(&self) -> Box<dyn JsEventLoop> {
        Box::new(QuickJsEventLoop::new())
    }

    fn create_web_api_registry(&self) -> Box<dyn WebApiRegistry> {
        Box::new(NodeWebApiRegistry::new())
    }

    fn compile_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Option<Box<dyn PreludeBytecode>> {
        crate::snapshot::compile_cached(ctx, source, filename)
            .map(|arc| Box::new(PreludeBytecodeWrapper(arc)) as Box<dyn PreludeBytecode>)
    }

    fn install_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        bytecode: &dyn PreludeBytecode,
        source: &str,
    ) -> Result<InstallMode, String> {
        let wrapper = bytecode
            .as_any()
            .downcast_ref::<PreludeBytecodeWrapper>()
            .ok_or_else(|| "PreludeBytecode is not from QuickJS backend".to_string())?;
        let mode = crate::snapshot::install_for_handle(ctx, &wrapper.0, source)?;
        Ok(convert_install_mode(mode))
    }

    fn prelude_cache_enabled(&self) -> bool {
        crate::snapshot::cache_enabled()
    }

    fn prelude_cache_stats(&self) -> Option<PreludeCacheStats> {
        let s = crate::snapshot::PreludeCache::shared().stats();
        Some(PreludeCacheStats {
            entries: s.entries,
            bytes: s.bytes,
            memory_hits: s.memory_hits,
            disk_hits: s.disk_hits,
            baked_hits: 0,
            compiles: s.compiles,
        })
    }
}

/// Node.js runtime wrapper.
pub struct NodeRuntime {
    inner: Box<dyn JsRuntimeHandle>,
}

impl JsRuntimeHandle for NodeRuntime {
    fn new_context(&self) -> Result<Box<dyn JsContextHandle>, JsError> {
        let ctx = self.inner.new_context()?;
        Ok(Box::new(NodeContext { inner: ctx }))
    }

    fn set_interrupt_handler(&self, handler: Box<dyn Fn() -> bool + Send + Sync>) {
        self.inner.set_interrupt_handler(handler);
    }

    /// KYVELIX-W69-MEM: delegate heap introspection to the QuickJS inner
    /// runtime so the host's memory governor sees real numbers.
    fn heap_bytes(&self) -> Option<u64> {
        self.inner.heap_bytes()
    }
}

/// Node.js context. All Node-specific behavior lives in the prelude +
/// host functions; this is a thin delegation layer over the QuickJS context.
pub struct NodeContext {
    inner: Box<dyn JsContextHandle>,
}

impl JsContextHandle for NodeContext {
    fn eval(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.inner.eval(code, filename)
    }

    fn eval_and_run_jobs(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.inner.eval_and_run_jobs(code, filename)
    }

    fn eval_with_timeout(
        &mut self,
        code: &str,
        filename: &str,
        timeout: std::time::Duration,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.inner.eval_with_timeout(code, filename, timeout)
    }

    fn eval_bytecode(
        &mut self,
        bytecode: &[u8],
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.inner.eval_bytecode(bytecode, filename)
    }

    fn run_jobs(&mut self) -> Result<usize, JsError> {
        self.inner.run_jobs()
    }

    fn gc(&mut self) {
        self.inner.gc();
    }

    fn register_fn(
        &mut self,
        name: &str,
        length: i32,
        f: Box<dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<serde_json::Value, String> + Send + Sync + 'static>,
    ) -> Result<(), String> {
        self.inner.register_fn(name, length, f)
    }

    fn register_fn_js(
        &mut self,
        name: &str,
        length: i32,
        f: Box<dyn Fn(&mut dyn JsContextHandle, &[Box<dyn JsValueHandle>]) -> Result<Box<dyn JsValueHandle>, String> + Send + Sync + 'static>,
    ) -> Result<(), String> {
        self.inner.register_fn_js(name, length, f)
    }

    fn global(&self) -> Box<dyn JsValueHandle> {
        self.inner.global()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
// ============================================================================
// Host functions (`__kyvelix_node_*`) — real OS access for the JS prelude.
// All return JSON values; errors are reported as `{ ok: false, code, message }`
// so the JS side can raise proper Node-style errors with `.code`.
// ============================================================================

fn arg_str(args: &[Box<dyn JsValueHandle>], i: usize) -> Option<String> {
    args.get(i).and_then(|v| match v.to_json() {
        serde_json::Value::String(s) => Some(s),
        other => {
            if other.is_null() {
                None
            } else {
                Some(other.to_string())
            }
        }
    })
}

fn arg_bool(args: &[Box<dyn JsValueHandle>], i: usize, default: bool) -> bool {
    args.get(i)
        .map(|v| v.to_json().as_bool().unwrap_or(default))
        .unwrap_or(default)
}

fn arg_f64(args: &[Box<dyn JsValueHandle>], i: usize) -> Option<f64> {
    args.get(i).and_then(|v| v.to_json().as_f64())
}

fn io_err(e: &std::io::Error) -> serde_json::Value {
    use std::io::ErrorKind::*;
    let code = match e.kind() {
        NotFound => "ENOENT",
        PermissionDenied => "EACCES",
        AlreadyExists => "EEXIST",
        IsADirectory => "EISDIR",
        NotADirectory => "ENOTDIR",
        InvalidInput => "EINVAL",
        TimedOut => "ETIMEDOUT",
        WriteZero => "ENOSPC",
        _ => "EIO",
    };
    serde_json::json!({ "ok": false, "code": code, "message": e.to_string() })
}

fn ok_json() -> serde_json::Value {
    serde_json::json!({ "ok": true })
}

fn b64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn b64_decode(s: &str) -> Vec<u8> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a') as u32 + 26),
            b'0'..=b'9' => Some((c - b'0') as u32 + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for &c in s.as_bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let Some(v) = val(c) else { continue };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    out
}

fn stat_json(md: &std::fs::Metadata) -> serde_json::Value {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        serde_json::json!({
            "ok": true,
            "isFile": md.is_file(),
            "isDirectory": md.is_dir(),
            "isSymbolicLink": md.file_type().is_symlink(),
            "size": md.len(),
            "mode": md.mode(),
            "uid": md.uid(),
            "gid": md.gid(),
            "dev": md.dev(),
            "ino": md.ino(),
            "nlink": md.nlink(),
            "rdev": md.rdev(),
            "blksize": md.blksize(),
            "blocks": md.blocks(),
            "atimeMs": md.atime() as f64 * 1000.0 + md.atime_nsec() as f64 / 1e6,
            "mtimeMs": md.mtime() as f64 * 1000.0 + md.mtime_nsec() as f64 / 1e6,
            "ctimeMs": md.ctime() as f64 * 1000.0 + md.ctime_nsec() as f64 / 1e6,
            "birthtimeMs": md.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0),
        })
    }
    #[cfg(not(unix))]
    {
        let ms = |t: std::io::Result<std::time::SystemTime>| {
            t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
        };
        serde_json::json!({
            "ok": true,
            "isFile": md.is_file(),
            "isDirectory": md.is_dir(),
            "isSymbolicLink": md.file_type().is_symlink(),
            "size": md.len(),
            "mode": 0, "uid": 0, "gid": 0, "dev": 0, "ino": 0, "nlink": 1, "rdev": 0,
            "blksize": 4096, "blocks": 0,
            "atimeMs": ms(md.accessed()), "mtimeMs": ms(md.modified()),
            "ctimeMs": ms(md.created()), "birthtimeMs": ms(md.created()),
        })
    }
}

fn read_proc_file(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn proc_self_stat_fields() -> Option<Vec<String>> {
    let s = read_proc_file("/proc/self/stat")?;
    // comm may contain spaces/parens; fields after the last ')' start at field 3.
    let end = s.rfind(')')?;
    Some(s[end + 1..].split_whitespace().map(|s| s.to_string()).collect())
}

fn process_start() -> std::time::Instant {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    *START.get_or_init(std::time::Instant::now)
}
// ============================================================================
// CommonJS resolution (node_modules walk-up, package.json main/exports)
// ============================================================================

const BUILTIN_NAMES: &[&str] = &[
    "fs", "path", "url", "buffer", "events", "process", "os", "util", "util/types",
    "assert", "assert/strict", "querystring", "stream", "stream/promises",
    "timers", "timers/promises", "module",
];

fn is_builtin_name(name: &str) -> bool {
    BUILTIN_NAMES.contains(&name)
}

fn normalize_path(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::RootDir => out.push(Path::new("/")),
            Component::Prefix(_) => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn split_package_name(spec: &str) -> (&str, &str) {
    if let Some(rest) = spec.strip_prefix('@') {
        let mut parts = rest.splitn(3, '/');
        let scope = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        let sub = parts.next().unwrap_or("");
        let name_len = 1 + scope.len() + 1 + name.len();
        return (&spec[..name_len], sub);
    }
    match spec.find('/') {
        Some(i) => (&spec[..i], &spec[i + 1..]),
        None => (spec, ""),
    }
}

fn pick_export_value(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Object(m) => m
            .get("require")
            .or_else(|| m.get("node"))
            .or_else(|| m.get("default"))
            .and_then(pick_export_value),
        _ => None,
    }
}

fn exports_target(exports: &serde_json::Value, subpath: &str) -> Option<String> {
    // Normalize the subpath to an exports-map key: "" or "." is the package
    // root, anything else is "./<subpath>" (with or without the leading "./").
    let key = if subpath.is_empty() || subpath == "." {
        ".".to_string()
    } else if let Some(rest) = subpath.strip_prefix("./") {
        format!("./{rest}")
    } else {
        format!("./{subpath}")
    };
    match exports {
        serde_json::Value::String(s) => {
            if key == "." {
                Some(s.clone())
            } else {
                None
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(v) = map.get(&key) {
                return pick_export_value(v);
            }
            // Pattern exports: "./lib/*": "./lib/*.js"
            for (k, v) in map {
                if let Some(star) = k.find('*') {
                    let prefix = &k[..star];
                    let suffix = &k[star + 1..];
                    if key.starts_with(prefix) && key.ends_with(suffix) && key.len() >= prefix.len() + suffix.len() {
                        let captured = &key[prefix.len()..key.len() - suffix.len()];
                        if let Some(target) = pick_export_value(v) {
                            return Some(target.replace('*', captured));
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn resolve_file_or_dir(base: &Path) -> Result<PathBuf, String> {
    if base.is_file() {
        return Ok(canon(base));
    }
    // Append extensions (Node semantics: "foo" -> "foo.js", not replace).
    for ext in ["js", "json", "node"] {
        let mut s = base.as_os_str().to_os_string();
        s.push(".");
        s.push(ext);
        let p = PathBuf::from(s);
        if p.is_file() {
            return Ok(canon(&p));
        }
    }
    if base.is_dir() {
        // package.json: exports "." then main, then index.*
        if let Ok(text) = std::fs::read_to_string(base.join("package.json")) {
            if let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(exports) = pkg.get("exports") {
                    if let Some(target) = exports_target(exports, ".") {
                        if let Ok(p) = resolve_file_or_dir(&base.join(&target)) {
                            return Ok(p);
                        }
                    }
                }
                if let Some(main) = pkg.get("main").and_then(|v| v.as_str()) {
                    if let Ok(p) = resolve_file_or_dir(&base.join(main)) {
                        return Ok(p);
                    }
                }
            }
        }
        for ext in ["js", "json", "node"] {
            let idx = base.join(format!("index.{ext}"));
            if idx.is_file() {
                return Ok(canon(&idx));
            }
        }
    }
    Err(format!("Cannot find module '{}'", base.display()))
}

fn resolve_package(pkg_dir: &Path, subpath: &str) -> Option<PathBuf> {
    if subpath.is_empty() {
        return resolve_file_or_dir(pkg_dir).ok();
    }
    // Subpath: consult "exports" first, then fall back to direct file lookup.
    if let Ok(text) = std::fs::read_to_string(pkg_dir.join("package.json")) {
        if let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(exports) = pkg.get("exports") {
                if let Some(target) = exports_target(exports, subpath) {
                    if let Ok(p) = resolve_file_or_dir(&pkg_dir.join(&target)) {
                        return Some(p);
                    }
                }
            }
        }
    }
    resolve_file_or_dir(&pkg_dir.join(subpath)).ok()
}

// ============================================================================
// NodeWebApiRegistry — installs the host fns + the JS prelude into a context.
// ============================================================================

/// API names this registry can install (also the `register` dispatch table).
const NODE_API_NAMES: &[&str] = &[
    "node", "fs", "path", "url", "buffer", "events", "process", "os", "util", "assert",
    "querystring", "stream", "console", "timers",
];

/// Web API registry for the Node-compat backend.
///
/// `register_all` installs, in order:
/// 1. the base QuickJS host fns (`__kyvelix_console_log`, `__kyvelix_timer_now`,
///    `__kyvelix_pump_timers`) so the surface is complete even when the host
///    installs only this registry;
/// 2. the `__kyvelix_node_*` host fns (real fs / OS / process access);
/// 3. the JS prelude (`node_prelude.js`) with the platform placeholders
///    (`__KY_*__`) substituted.
#[derive(Debug, Default)]
pub struct NodeWebApiRegistry;

impl NodeWebApiRegistry {
    /// Create a new registry.
    pub fn new() -> Self {
        Self
    }
}

impl WebApiRegistry for NodeWebApiRegistry {
    fn register_all(&self, ctx: &mut dyn JsContextHandle) {
        crate::backends::quickjs::QuickJsWebApiRegistry.register_all(ctx);
        register_node_host_fns(ctx);
        install_node_prelude(ctx);
    }

    fn register(&self, ctx: &mut dyn JsContextHandle, api_name: &str) -> Result<(), String> {
        match api_name {
            // The base QuickJS APIs stay individually installable.
            "console" | "timers" => {
                crate::backends::quickjs::QuickJsWebApiRegistry.register(ctx, api_name)
            }
            // Everything Node-shaped ships as one prelude; install it whole.
            name if NODE_API_NAMES.contains(&name) => {
                register_node_host_fns(ctx);
                install_node_prelude(ctx);
                Ok(())
            }
            other => Err(format!("Unknown API: {other}")),
        }
    }

    fn api_names(&self) -> Vec<&'static str> {
        NODE_API_NAMES.to_vec()
    }
}

/// Substitute the platform placeholders and eval the prelude.
fn install_node_prelude(ctx: &mut dyn JsContextHandle) {
    let src = NODE_PRELUDE
        .replace("__KY_PLATFORM__", platform())
        .replace("__KY_ARCH__", arch())
        .replace("__KY_OS_TYPE__", os_type())
        .replace("__KY_ENDIANNESS__", endianness())
        .replace("__KY_NODE_VERSION__", NODE_VERSION);
    let _ = ctx.eval(&src, "kyvelix:node-prelude");
}

/// Convenience: build the Node engine behind the engine-agnostic trait object.
pub fn engine() -> Result<Arc<dyn JsEngine>, JsError> {
    Ok(Arc::new(NodeEngine::new()?))
}

// ============================================================================
// Host function registration.
// ============================================================================

fn page_size() -> u64 {
    #[cfg(unix)]
    {
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if ps > 0 {
            ps as u64
        } else {
            4096
        }
    }
    #[cfg(not(unix))]
    {
        4096
    }
}

fn clk_tck() -> f64 {
    #[cfg(unix)]
    {
        let t = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if t > 0 {
            t as f64
        } else {
            100.0
        }
    }
    #[cfg(not(unix))]
    {
        100.0
    }
}

fn rss_bytes() -> u64 {
    if let Some(s) = read_proc_file("/proc/self/statm") {
        let resident: u64 = s
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if resident > 0 {
            return resident * page_size();
        }
    }
    0
}

/// (utime_ticks, stime_ticks) from /proc/self/stat (fields 14/15).
fn cpu_ticks() -> (u64, u64) {
    let f = proc_self_stat_fields().unwrap_or_default();
    let ut = f.get(11).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let st = f.get(12).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    (ut, st)
}

/// Signal name ("SIGTERM", "TERM", "15") → signal number.
#[cfg(unix)]
fn signal_number(sig: &str) -> Option<i32> {
    let name = sig.strip_prefix("SIG").unwrap_or(sig);
    let n = match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "CHLD" => libc::SIGCHLD,
        "CONT" => libc::SIGCONT,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        _ => return name.parse::<i32>().ok(),
    };
    Some(n)
}

/// `os.cpus()` — count/model from /proc/cpuinfo, times from /proc/stat.
fn os_cpus_json() -> serde_json::Value {
    let mut model = String::from("unknown");
    let mut speed = 0.0f64;
    let mut count = 0usize;
    if let Some(text) = read_proc_file("/proc/cpuinfo") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("model name") {
                if let Some(v) = rest.split(':').nth(1) {
                    model = v.trim().to_string();
                }
            } else if let Some(rest) = line.strip_prefix("cpu MHz") {
                if let Some(v) = rest.split(':').nth(1) {
                    speed = v.trim().parse().unwrap_or(0.0);
                }
            } else if line.starts_with("processor") {
                count += 1;
            }
        }
    }
    if count == 0 {
        count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
    }
    let mut times = serde_json::json!({ "user": 0, "nice": 0, "sys": 0, "idle": 0, "irq": 0 });
    if let Some(stat) = read_proc_file("/proc/stat") {
        if let Some(line) = stat.lines().find(|l| l.starts_with("cpu ")) {
            let f: Vec<u64> = line
                .split_whitespace()
                .skip(1)
                .filter_map(|v| v.parse().ok())
                .collect();
            let tck = clk_tck();
            let ms = |i: usize| f.get(i).copied().unwrap_or(0) as f64 * 1000.0 / tck;
            times = serde_json::json!({
                "user": ms(0), "nice": ms(1), "sys": ms(2), "idle": ms(3), "irq": ms(4),
            });
        }
    }
    let mut arr = Vec::with_capacity(count);
    for _ in 0..count {
        arr.push(serde_json::json!({ "model": model, "speed": speed, "times": times.clone() }));
    }
    serde_json::Value::Array(arr)
}

/// Meminfo value in kB → bytes (`MemTotal:` / `MemAvailable:`).
fn meminfo_kb(key: &str) -> Option<u64> {
    let text = read_proc_file("/proc/meminfo")?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let kb: u64 = rest
                .split_whitespace()
                .find_map(|v| v.parse().ok())
                .unwrap_or(0);
            return Some(kb * 1024);
        }
    }
    None
}

/// Register every `__kyvelix_node_*` host function the prelude calls.
fn register_node_host_fns(ctx: &mut dyn JsContextHandle) {
    // ---------------- process ----------------
    let _ = ctx.register_fn("__kyvelix_node_env", 0, Box::new(|_ctx, _args| {
        let mut map = serde_json::Map::new();
        for (k, v) in std::env::vars_os() {
            map.insert(
                k.to_string_lossy().into_owned(),
                serde_json::Value::String(v.to_string_lossy().into_owned()),
            );
        }
        Ok(serde_json::Value::Object(map))
    }));

    let _ = ctx.register_fn("__kyvelix_node_pid", 0, Box::new(|_ctx, _args| {
        Ok(serde_json::json!(std::process::id()))
    }));

    let _ = ctx.register_fn("__kyvelix_node_ppid", 0, Box::new(|_ctx, _args| {
        // /proc/self/stat fields after the last ')': idx0=state(3), idx1=ppid(4).
        let ppid = proc_self_stat_fields()
            .and_then(|f| f.get(1).and_then(|s| s.parse::<i64>().ok()))
            .unwrap_or(0);
        Ok(serde_json::json!(ppid))
    }));

    let _ = ctx.register_fn("__kyvelix_node_exec_path", 0, Box::new(|_ctx, _args| {
        let p = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "kyvelix".to_string());
        Ok(serde_json::json!(p))
    }));

    let _ = ctx.register_fn("__kyvelix_node_cwd", 0, Box::new(|_ctx, _args| {
        let p = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".to_string());
        Ok(serde_json::json!(p))
    }));

    let _ = ctx.register_fn("__kyvelix_node_chdir", 1, Box::new(|_ctx, args| {
        let dir = arg_str(args, 0).unwrap_or_default();
        match std::env::set_current_dir(&dir) {
            Ok(()) => Ok(ok_json()),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_hrtime", 0, Box::new(|_ctx, _args| {
        let d = process_start().elapsed();
        Ok(serde_json::json!([d.as_secs(), d.subsec_nanos()]))
    }));

    let _ = ctx.register_fn("__kyvelix_node_uptime", 0, Box::new(|_ctx, _args| {
        Ok(serde_json::json!(process_start().elapsed().as_secs_f64()))
    }));

    let _ = ctx.register_fn("__kyvelix_node_memory_usage", 0, Box::new(|_ctx, _args| {
        let rss = rss_bytes();
        // QuickJS does not expose a V8-style heap split; report the process
        // RSS for rss and an rss-derived approximation for the heap fields.
        Ok(serde_json::json!({
            "rss": rss,
            "heapTotal": rss,
            "heapUsed": rss / 2,
            "external": 0,
            "arrayBuffers": 0,
        }))
    }));

    let _ = ctx.register_fn("__kyvelix_node_cpu_usage", 1, Box::new(|_ctx, args| {
        let tck = clk_tck();
        let (ut, st) = cpu_ticks();
        let mut user = ut as f64 * 1_000_000.0 / tck;
        let mut system = st as f64 * 1_000_000.0 / tck;
        if let Some(prev) = arg_str(args, 0) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&prev) {
                user -= v.get("user").and_then(|x| x.as_f64()).unwrap_or(0.0);
                system -= v.get("system").and_then(|x| x.as_f64()).unwrap_or(0.0);
            }
        }
        Ok(serde_json::json!({ "user": user.max(0.0), "system": system.max(0.0) }))
    }));

    let _ = ctx.register_fn("__kyvelix_node_kill", 2, Box::new(|_ctx, args| {
        let pid = arg_f64(args, 0).unwrap_or(0.0) as i32;
        let sig = arg_str(args, 1).unwrap_or_else(|| "SIGTERM".to_string());
        #[cfg(unix)]
        {
            let num = signal_number(&sig).unwrap_or(libc::SIGTERM);
            let r = unsafe { libc::kill(pid, num) };
            if r == 0 {
                return Ok(ok_json());
            }
            return Ok(io_err(&std::io::Error::last_os_error()));
        }
        #[cfg(not(unix))]
        {
            let _ = (pid, sig);
            Ok(serde_json::json!({ "ok": false, "code": "ENOSYS", "message": "kill is not supported on this platform" }))
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_stdout_write", 1, Box::new(|_ctx, args| {
        let s = arg_str(args, 0).unwrap_or_default();
        use std::io::Write;
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        let _ = lock.write_all(s.as_bytes());
        let _ = lock.flush();
        Ok(serde_json::json!(null))
    }));

    let _ = ctx.register_fn("__kyvelix_node_stderr_write", 1, Box::new(|_ctx, args| {
        let s = arg_str(args, 0).unwrap_or_default();
        use std::io::Write;
        let stderr = std::io::stderr();
        let mut lock = stderr.lock();
        let _ = lock.write_all(s.as_bytes());
        let _ = lock.flush();
        Ok(serde_json::json!(null))
    }));

    // ---------------- fs ----------------
    let _ = ctx.register_fn("__kyvelix_node_fs_read_file", 1, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        match std::fs::read(&path) {
            Ok(bytes) => Ok(serde_json::json!({ "ok": true, "size": bytes.len(), "b64": b64_encode(&bytes) })),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_write_file", 3, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        let data = arg_str(args, 1).unwrap_or_default();
        let append = arg_bool(args, 2, false);
        let bytes = b64_decode(&data);
        let r = if append {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut f| f.write_all(&bytes))
        } else {
            std::fs::write(&path, &bytes)
        };
        match r {
            Ok(()) => Ok(serde_json::json!({ "ok": true, "bytes": bytes.len() })),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_exists", 1, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        Ok(serde_json::json!(Path::new(&path).exists()))
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_stat", 2, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        let follow = arg_bool(args, 1, true);
        let md = if follow {
            std::fs::metadata(&path)
        } else {
            std::fs::symlink_metadata(&path)
        };
        match md {
            Ok(md) => Ok(stat_json(&md)),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_readdir", 1, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        match std::fs::read_dir(&path) {
            Ok(rd) => {
                let mut entries = Vec::new();
                for ent in rd.flatten() {
                    let ft = ent.file_type().ok();
                    entries.push(serde_json::json!({
                        "name": ent.file_name().to_string_lossy(),
                        "isFile": ft.as_ref().map(|t| t.is_file()).unwrap_or(false),
                        "isDirectory": ft.as_ref().map(|t| t.is_dir()).unwrap_or(false),
                        "isSymbolicLink": ft.as_ref().map(|t| t.is_symlink()).unwrap_or(false),
                    }));
                }
                Ok(serde_json::json!({ "ok": true, "entries": entries }))
            }
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_mkdir", 2, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        let recursive = arg_bool(args, 1, false);
        let r = if recursive {
            std::fs::create_dir_all(&path)
        } else {
            std::fs::create_dir(&path)
        };
        match r {
            // Node returns the first directory path created by the recursive
            // call; the requested path is the documented approximation.
            Ok(()) => Ok(serde_json::json!({ "ok": true, "path": path })),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_rm", 3, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        let recursive = arg_bool(args, 1, false);
        let force = arg_bool(args, 2, false);
        let is_dir = std::fs::symlink_metadata(&path)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        let r = if recursive {
            std::fs::remove_dir_all(&path)
        } else if is_dir {
            std::fs::remove_dir(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match r {
            Ok(()) => Ok(ok_json()),
            Err(e) => {
                if force && e.kind() == std::io::ErrorKind::NotFound {
                    Ok(ok_json())
                } else {
                    Ok(io_err(&e))
                }
            }
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_unlink", 1, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(ok_json()),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_rename", 2, Box::new(|_ctx, args| {
        let from = arg_str(args, 0).unwrap_or_default();
        let to = arg_str(args, 1).unwrap_or_default();
        match std::fs::rename(&from, &to) {
            Ok(()) => Ok(ok_json()),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_copy", 2, Box::new(|_ctx, args| {
        let from = arg_str(args, 0).unwrap_or_default();
        let to = arg_str(args, 1).unwrap_or_default();
        match std::fs::copy(&from, &to) {
            Ok(_) => Ok(ok_json()),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_realpath", 1, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        match std::fs::canonicalize(&path) {
            Ok(p) => Ok(serde_json::json!({ "ok": true, "path": p.to_string_lossy() })),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_access", 2, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        let mode = arg_f64(args, 1).unwrap_or(0.0) as u32;
        match std::fs::metadata(&path) {
            Err(e) => Ok(io_err(&e)),
            Ok(md) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let m = md.mode();
                    // F_OK(0): existence only. R_OK/W_OK/X_OK: any of the
                    // user/group/other bits (no euid matching in-process).
                    let need = |bit: u32| {
                        (m & bit) != 0 || (m & (bit << 3)) != 0 || (m & (bit << 6)) != 0
                    };
                    let ok = (mode & 4 == 0 || need(0o400))
                        && (mode & 2 == 0 || need(0o200))
                        && (mode & 1 == 0 || need(0o100));
                    if ok {
                        Ok(ok_json())
                    } else {
                        Ok(serde_json::json!({ "ok": false, "code": "EACCES", "message": "permission denied" }))
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = mode;
                    Ok(ok_json())
                }
            }
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_chmod", 2, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        let mode = arg_f64(args, 1).unwrap_or(0.0) as u32;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            match std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)) {
                Ok(()) => Ok(ok_json()),
                Err(e) => Ok(io_err(&e)),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (path, mode);
            Ok(serde_json::json!({ "ok": false, "code": "ENOSYS", "message": "chmod is not supported on this platform" }))
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_utimes", 3, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        let atime_ms = arg_f64(args, 1).unwrap_or(0.0);
        let mtime_ms = arg_f64(args, 2).unwrap_or(0.0);
        #[cfg(unix)]
        {
            let to_ts = |ms: f64| libc::timespec {
                tv_sec: (ms / 1000.0) as libc::time_t,
                tv_nsec: ((ms % 1000.0) * 1_000_000.0) as libc::c_long,
            };
            let times = [to_ts(atime_ms), to_ts(mtime_ms)];
            let c_path = match std::ffi::CString::new(path.as_str()) {
                Ok(c) => c,
                Err(_) => return Ok(serde_json::json!({ "ok": false, "code": "EINVAL", "message": "invalid path" })),
            };
            let r = unsafe {
                libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0)
            };
            if r == 0 {
                return Ok(ok_json());
            }
            return Ok(io_err(&std::io::Error::last_os_error()));
        }
        #[cfg(not(unix))]
        {
            let _ = (path, atime_ms, mtime_ms);
            Ok(serde_json::json!({ "ok": false, "code": "ENOSYS", "message": "utimes is not supported on this platform" }))
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_symlink", 2, Box::new(|_ctx, args| {
        let target = arg_str(args, 0).unwrap_or_default();
        let path = arg_str(args, 1).unwrap_or_default();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            match symlink(&target, &path) {
                Ok(()) => Ok(ok_json()),
                Err(e) => Ok(io_err(&e)),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (target, path);
            Ok(serde_json::json!({ "ok": false, "code": "ENOSYS", "message": "symlink is not supported on this platform" }))
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_readlink", 1, Box::new(|_ctx, args| {
        let path = arg_str(args, 0).unwrap_or_default();
        match std::fs::read_link(&path) {
            Ok(p) => Ok(serde_json::json!({ "ok": true, "path": p.to_string_lossy() })),
            Err(e) => Ok(io_err(&e)),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_fs_mkdtemp", 1, Box::new(|_ctx, args| {
        let prefix = arg_str(args, 0).unwrap_or_else(|| "kyv-".to_string());
        use std::sync::atomic::{AtomicU64, Ordering};
        static CTR: AtomicU64 = AtomicU64::new(0);
        let n = CTR.fetch_add(1, Ordering::Relaxed);
        for attempt in 0..10_000u64 {
            let cand = format!(
                "{}{:x}{:x}",
                prefix,
                std::process::id(),
                n.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(attempt)
            );
            match std::fs::create_dir(&cand) {
                Ok(()) => return Ok(serde_json::json!({ "ok": true, "path": cand })),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Ok(io_err(&e)),
            }
        }
        Ok(serde_json::json!({ "ok": false, "code": "EEXIST", "message": "mkdtemp: too many attempts" }))
    }));

    // ---------------- os ----------------
    let _ = ctx.register_fn("__kyvelix_node_os_hostname", 0, Box::new(|_ctx, _args| {
        let h = read_proc_file("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_string())
            .or_else(|| std::env::var("HOSTNAME").ok())
            .unwrap_or_else(|| "localhost".to_string());
        Ok(serde_json::json!(h))
    }));

    let _ = ctx.register_fn("__kyvelix_node_os_release", 0, Box::new(|_ctx, _args| {
        let r = read_proc_file("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        Ok(serde_json::json!(r))
    }));

    let _ = ctx.register_fn("__kyvelix_node_os_uptime", 0, Box::new(|_ctx, _args| {
        let up = read_proc_file("/proc/uptime")
            .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()))
            .unwrap_or(0.0);
        Ok(serde_json::json!(up))
    }));

    let _ = ctx.register_fn("__kyvelix_node_os_loadavg", 0, Box::new(|_ctx, _args| {
        let la: Vec<f64> = read_proc_file("/proc/loadavg")
            .map(|s| {
                s.split_whitespace()
                    .take(3)
                    .filter_map(|v| v.parse::<f64>().ok())
                    .collect()
            })
            .unwrap_or_default();
        let out = [
            la.first().copied().unwrap_or(0.0),
            la.get(1).copied().unwrap_or(0.0),
            la.get(2).copied().unwrap_or(0.0),
        ];
        Ok(serde_json::json!(out))
    }));

    let _ = ctx.register_fn("__kyvelix_node_os_totalmem", 0, Box::new(|_ctx, _args| {
        Ok(serde_json::json!(meminfo_kb("MemTotal:").unwrap_or(0)))
    }));

    let _ = ctx.register_fn("__kyvelix_node_os_freemem", 0, Box::new(|_ctx, _args| {
        let m = meminfo_kb("MemAvailable:").or_else(|| meminfo_kb("MemFree:")).unwrap_or(0);
        Ok(serde_json::json!(m))
    }));

    let _ = ctx.register_fn("__kyvelix_node_os_cpus", 0, Box::new(|_ctx, _args| {
        Ok(os_cpus_json())
    }));

    let _ = ctx.register_fn("__kyvelix_node_os_homedir", 0, Box::new(|_ctx, _args| {
        let h = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| "/".to_string());
        Ok(serde_json::json!(h))
    }));

    let _ = ctx.register_fn("__kyvelix_node_os_tmpdir", 0, Box::new(|_ctx, _args| {
        let t = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_string());
        Ok(serde_json::json!(t))
    }));

    // ---------------- CommonJS resolution ----------------
    let _ = ctx.register_fn("__kyvelix_node_resolve", 2, Box::new(|_ctx, args| {
        let id = arg_str(args, 0).unwrap_or_default();
        let dir = arg_str(args, 1).unwrap_or_default();
        match node_resolve(&id, &dir) {
            Ok(path) => Ok(serde_json::json!({ "ok": true, "path": path })),
            Err(error) => Ok(serde_json::json!({ "ok": false, "error": error })),
        }
    }));

    let _ = ctx.register_fn("__kyvelix_node_read_module", 1, Box::new(|_ctx, args| {
        let filename = arg_str(args, 0).unwrap_or_default();
        match std::fs::read_to_string(&filename) {
            Ok(source) => Ok(serde_json::json!({ "ok": true, "source": source })),
            Err(e) => Ok(serde_json::json!({ "ok": false, "error": e.to_string() })),
        }
    }));
}

fn node_resolve(specifier: &str, parent_dir: &str) -> Result<String, String> {
    let bare = specifier.strip_prefix("node:").unwrap_or(specifier);
    if is_builtin_name(bare) {
        return Ok(bare.to_string());
    }
    let parent = PathBuf::from(parent_dir);
    let parent = if parent.is_absolute() {
        parent
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(parent)
    };
    // Absolute path (POSIX or Windows drive).
    if specifier.starts_with('/') || (specifier.len() > 1 && specifier.as_bytes()[1] == b':') {
        return resolve_file_or_dir(&normalize_path(Path::new(specifier)))
            .map(|p| p.to_string_lossy().into_owned());
    }
    // Relative path.
    if specifier.starts_with("./")
        || specifier.starts_with("../")
        || specifier == "."
        || specifier == ".."
    {
        return resolve_file_or_dir(&normalize_path(&parent.join(specifier)))
            .map(|p| p.to_string_lossy().into_owned());
    }
    // Package lookup: walk up node_modules directories.
    let (name, subpath) = split_package_name(specifier);
    let mut dir: &Path = parent.as_path();
    loop {
        let pkg_dir = dir.join("node_modules").join(name);
        if pkg_dir.is_dir() {
            if let Some(p) = resolve_package(&pkg_dir, subpath) {
                return Ok(p.to_string_lossy().into_owned());
            }
        }
        match dir.parent() {
            Some(p) => dir = p,
            None => break,
        }
    }
    Err(format!("Cannot find module '{specifier}'"))
}
