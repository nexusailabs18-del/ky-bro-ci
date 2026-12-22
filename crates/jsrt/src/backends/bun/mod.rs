//! Bun-compatible API surface running on QuickJS internally.
//!
//! This backend exposes the `Bun` global (`Bun.file`, `Bun.write`, `Bun.spawn`,
//! `Bun.Glob`, `Bun.sleep`, `Bun.which`, `Bun.deepEquals`, `Bun.inspect`, …)
//! on top of the QuickJS engine, plus the Node compatibility surface that Bun
//! inherits (`process`, `Buffer`, `require()`, `node:*` built-ins). It is NOT
//! a real Bun/JavaScriptCore runtime — no new native dependency, no JSC.
//!
//! QuickJS remains the always-built fallback backend; this one is
//! feature-gated (`backend-bun`) and only loaded when selected
//! (`--js-backend bun`).
//!
//! Bun is Node-compatible by design, so the Node compat surface is reused
//! from [`crate::backends::node`] instead of being duplicated; the Cargo
//! feature therefore implies `backend-node`.

use std::sync::Arc;

use crate::backends::node::{NodeEngine, NodeWebApiRegistry};
use crate::backends::quickjs::QuickJsEngine;
use crate::engine::{
    EngineFeature, InstallMode, JsContextHandle, JsEngine, JsError, JsEventLoop, JsRuntimeHandle,
    JsValueHandle, PreludeBytecode, PreludeCacheStats, RuntimeOptions, TimerHandle, WebApiRegistry,
};

/// The `Bun.version` string reported to pages under test.
pub const BUN_VERSION: &str = "1.2.0-kyvelix";
/// The `Bun.revision` string (`$BUN_GIT_SHA` shape).
pub const BUN_REVISION: &str = "kyvelix-0000000000";

/// Bun API engine implementation wrapping QuickJS (via the Node-compat engine).
#[derive(Debug, Default)]
pub struct BunEngine {
    node: NodeEngine,
    quickjs: QuickJsEngine,
}

impl BunEngine {
    /// Create a new BunEngine.
    pub fn new() -> Result<Self, JsError> {
        Ok(Self {
            node: NodeEngine::new()?,
            quickjs: QuickJsEngine,
        })
    }
}

impl JsEngine for BunEngine {
    fn name(&self) -> &'static str {
        "bun"
    }

    fn new_runtime(&self, options: RuntimeOptions) -> Result<Box<dyn JsRuntimeHandle>, JsError> {
        let rt = self.node.new_runtime(options)?;
        Ok(Box::new(BunRuntime { inner: rt }))
    }

    fn supports(&self, feature: EngineFeature) -> bool {
        match feature {
            // Same surface as the Node backend: no WASM, no inspector, no
            // SharedArrayBuffer. Bun's own API is layered on top in JS.
            EngineFeature::Wasm => false,
            EngineFeature::NodeApi => true,
            EngineFeature::Inspector => false,
            EngineFeature::SharedArrayBuffer => false,
            EngineFeature::BigInt => true,
            EngineFeature::TopLevelAwait => true,
        }
    }

    fn create_event_loop(&self) -> Box<dyn JsEventLoop> {
        self.node.create_event_loop()
    }

    fn create_web_api_registry(&self) -> Box<dyn WebApiRegistry> {
        Box::new(BunWebApiRegistry::new())
    }

    fn compile_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        source: &str,
        filename: &str,
    ) -> Option<Box<dyn PreludeBytecode>> {
        self.node.compile_prelude(ctx, source, filename)
    }

    fn install_prelude(
        &self,
        ctx: &mut dyn JsContextHandle,
        bytecode: &dyn PreludeBytecode,
        source: &str,
    ) -> Result<InstallMode, String> {
        self.node.install_prelude(ctx, bytecode, source)
    }

    fn prelude_cache_enabled(&self) -> bool {
        self.node.prelude_cache_enabled()
    }

    fn prelude_cache_stats(&self) -> Option<PreludeCacheStats> {
        self.node.prelude_cache_stats()
    }
}

// The QuickJS engine field keeps a concrete handle available for backends
// that need the raw engine later (parity with the Node/QuickJS backends).
#[allow(dead_code)]
fn _quickjs_handle(e: &BunEngine) -> &QuickJsEngine {
    &e.quickjs
}

/// Bun runtime wrapper (delegates to the Node-compat runtime internally).
pub struct BunRuntime {
    inner: Box<dyn JsRuntimeHandle>,
}

impl JsRuntimeHandle for BunRuntime {
    fn new_context(&self) -> Result<Box<dyn JsContextHandle>, JsError> {
        let ctx = self.inner.new_context()?;
        Ok(Box::new(BunContext { inner: ctx }))
    }

    fn set_interrupt_handler(&self, handler: Box<dyn Fn() -> bool + Send + Sync>) {
        self.inner.set_interrupt_handler(handler);
    }

    /// KYVELIX-W69-MEM: same delegation as the Node backend — the Bun
    /// surface runs on QuickJS, so heap accounting must come from there.
    fn heap_bytes(&self) -> Option<u64> {
        self.inner.heap_bytes()
    }
}

/// Bun context (pure delegation — the Bun globals are installed by
/// [`BunWebApiRegistry`] so they are bytecode-cacheable like any prelude).
pub struct BunContext {
    inner: Box<dyn JsContextHandle>,
}

impl JsContextHandle for BunContext {
    fn eval(&mut self, code: &str, filename: &str) -> Result<Box<dyn JsValueHandle>, JsError> {
        self.inner.eval(code, filename)
    }

    fn eval_and_run_jobs(
        &mut self,
        code: &str,
        filename: &str,
    ) -> Result<Box<dyn JsValueHandle>, JsError> {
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
        f: Box<
            dyn Fn(
                    &mut dyn JsContextHandle,
                    &[Box<dyn JsValueHandle>],
                ) -> Result<serde_json::Value, String>
                + Send
                + Sync
                + 'static,
        >,
    ) -> Result<(), String> {
        self.inner.register_fn(name, length, f)
    }

    fn register_fn_js(
        &mut self,
        name: &str,
        length: i32,
        f: Box<
            dyn Fn(
                    &mut dyn JsContextHandle,
                    &[Box<dyn JsValueHandle>],
                ) -> Result<Box<dyn JsValueHandle>, String>
                + Send
                + Sync
                + 'static,
        >,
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

/// Bun Web API registry: Node compat surface + the `Bun` global.
pub struct BunWebApiRegistry {
    node: NodeWebApiRegistry,
}

impl BunWebApiRegistry {
    pub fn new() -> Self {
        Self {
            node: NodeWebApiRegistry::new(),
        }
    }
}

impl Default for BunWebApiRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn arg_string(args: &[Box<dyn JsValueHandle>], i: usize) -> String {
    args.get(i)
        .map(|v| {
            let j = v.to_json();
            match j {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            }
        })
        .unwrap_or_default()
}

fn arg_bool(args: &[Box<dyn JsValueHandle>], i: usize) -> bool {
    args.get(i)
        .map(|v| v.to_json().as_bool().unwrap_or(false))
        .unwrap_or(false)
}

/// Register the synchronous host fns the JS shim calls into.
fn register_host_fns(ctx: &mut dyn JsContextHandle) {
    // ---- filesystem ----
    let _ = ctx.register_fn(
        "__kyvelix_bun_fs_read",
        1,
        Box::new(|_ctx, args| {
            let path = arg_string(args, 0);
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    Ok(serde_json::json!({
                        "ok": true,
                        "size": bytes.len(),
                        "text": text,
                        "b64": base64_encode(&bytes),
                    }))
                }
                Err(e) => Ok(serde_json::json!({ "ok": false, "error": e.to_string() })),
            }
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_fs_write",
        3,
        Box::new(|_ctx, args| {
            let path = arg_string(args, 0);
            let data = arg_string(args, 1);
            let is_b64 = arg_bool(args, 2);
            let bytes = if is_b64 {
                base64_decode(&data)
            } else {
                data.into_bytes()
            };
            match std::fs::write(&path, &bytes) {
                Ok(()) => Ok(serde_json::json!({ "ok": true, "bytes": bytes.len() })),
                Err(e) => Ok(serde_json::json!({ "ok": false, "error": e.to_string() })),
            }
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_fs_stat",
        1,
        Box::new(|_ctx, args| {
            let path = arg_string(args, 0);
            match std::fs::metadata(&path) {
                Ok(md) => Ok(serde_json::json!({
                    "ok": true,
                    "size": md.len(),
                    "isDir": md.is_dir(),
                    "isFile": md.is_file(),
                    "mtimeMs": md.modified().ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as f64)
                        .unwrap_or(0.0),
                })),
                Err(e) => Ok(serde_json::json!({ "ok": false, "error": e.to_string() })),
            }
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_fs_readdir",
        1,
        Box::new(|_ctx, args| {
            let path = arg_string(args, 0);
            let mut out = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&path) {
                for entry in rd.flatten() {
                    let meta = entry.metadata().ok();
                    out.push(serde_json::json!({
                        "name": entry.file_name().to_string_lossy().to_string(),
                        "dir": meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
                    }));
                }
            }
            Ok(serde_json::Value::Array(out))
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_fs_unlink",
        1,
        Box::new(|_ctx, args| {
            let path = arg_string(args, 0);
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(serde_json::json!({ "ok": true })),
                Err(e) => Ok(serde_json::json!({ "ok": false, "error": e.to_string() })),
            }
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_fs_mkdir",
        2,
        Box::new(|_ctx, args| {
            let path = arg_string(args, 0);
            let recursive = arg_bool(args, 1);
            let res = if recursive {
                std::fs::create_dir_all(&path)
            } else {
                std::fs::create_dir(&path)
            };
            match res {
                Ok(()) => Ok(serde_json::json!({ "ok": true })),
                Err(e) => Ok(serde_json::json!({ "ok": false, "error": e.to_string() })),
            }
        }),
    );

    // ---- process / system ----
    let _ = ctx.register_fn(
        "__kyvelix_bun_which",
        1,
        Box::new(|_ctx, args| {
            let name = arg_string(args, 0);
            let found = std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths).find_map(|dir| {
                    let cand = dir.join(&name);
                    if cand.is_file() {
                        Some(cand.to_string_lossy().to_string())
                    } else {
                        None
                    }
                })
            });
            Ok(match found {
                Some(p) => serde_json::Value::String(p),
                None => serde_json::Value::Null,
            })
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_spawn",
        4,
        Box::new(|_ctx, args| {
            // (cmdJson, argsJson, cwd, stdinText) -> { pid, stdout, stderr, exitCode }
            let cmd = arg_string(args, 0);
            let argv_raw = arg_string(args, 1);
            let cwd = arg_string(args, 2);
            let stdin_text = arg_string(args, 3);
            let argv: Vec<String> = serde_json::from_str(&argv_raw).unwrap_or_default();
            let mut c = std::process::Command::new(&cmd);
            c.args(&argv)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            if !cwd.is_empty() {
                c.current_dir(&cwd);
            }
            match c.spawn() {
                Ok(mut child) => {
                    let pid = child.id();
                    if !stdin_text.is_empty() {
                        use std::io::Write;
                        if let Some(mut si) = child.stdin.take() {
                            let _ = si.write_all(stdin_text.as_bytes());
                        }
                    }
                    match child.wait_with_output() {
                        Ok(out) => Ok(serde_json::json!({
                            "ok": true,
                            "pid": pid,
                            "stdout": String::from_utf8_lossy(&out.stdout).to_string(),
                            "stderr": String::from_utf8_lossy(&out.stderr).to_string(),
                            "exitCode": out.status.code().unwrap_or(-1),
                        })),
                        Err(e) => Ok(serde_json::json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                Err(e) => Ok(serde_json::json!({ "ok": false, "error": e.to_string() })),
            }
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_env",
        0,
        Box::new(|_ctx, _args| {
            let mut map = serde_json::Map::new();
            for (k, v) in std::env::vars() {
                map.insert(k, serde_json::Value::String(v));
            }
            Ok(serde_json::Value::Object(map))
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_cwd",
        0,
        Box::new(|_ctx, _args| {
            Ok(serde_json::Value::String(
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default(),
            ))
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_exe_path",
        0,
        Box::new(|_ctx, _args| {
            Ok(serde_json::Value::String(
                std::env::current_exe()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| "kyvelix".to_string()),
            ))
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_nanos",
        0,
        Box::new(|_ctx, _args| {
            // Bun.nanoseconds() is monotonic-ish; a wall-clock nanosecond
            // counter matches Bun's documented "high resolution timestamp".
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            Ok(serde_json::json!(now.as_nanos() as f64))
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_sleep_sync",
        1,
        Box::new(|_ctx, args| {
            let ms = args
                .first()
                .map(|v| v.to_json().as_f64().unwrap_or(0.0))
                .unwrap_or(0.0);
            if ms > 0.0 {
                std::thread::sleep(std::time::Duration::from_secs_f64(ms / 1000.0));
            }
            Ok(serde_json::Value::Null)
        }),
    );

    let _ = ctx.register_fn(
        "__kyvelix_bun_hash",
        1,
        Box::new(|_ctx, args| {
            // Bun.hash() returns a 52-bit-ish number; FNV-1a 64 truncated.
            let s = arg_string(args, 0);
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in s.as_bytes() {
                h ^= *b as u64;
                h = h.wrapping_mul(0x100_0000_01b3);
            }
            Ok(serde_json::json!((h >> 12) as f64))
        }),
    );
}

fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(s: &str) -> Vec<u8> {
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

/// The `Bun` global, implemented in JS on top of the host fns above.
const BUN_PRELUDE: &str = r#"
(function () {
  'use strict';
  const g = globalThis;
  if (g.Bun) return;

  const nodeRequire = (typeof g.require === 'function') ? g.require : null;

  // ---- base64 (QuickJS core has no atob/btoa) ----
  const B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  function b64ToBytes(s) {
    const clean = String(s).replace(/[^A-Za-z0-9+/]/g, '');
    const len = Math.floor(clean.length * 3 / 4);
    const out = new Uint8Array(len);
    let acc = 0, bits = 0, o = 0;
    for (let i = 0; i < clean.length; i++) {
      const v = B64.indexOf(clean[i]);
      if (v < 0) continue;
      acc = (acc << 6) | v; bits += 6;
      if (bits >= 8) { bits -= 8; out[o++] = (acc >> bits) & 0xff; }
    }
    return o === len ? out : out.subarray(0, o);
  }
  function bytesToB64(u8) {
    let out = '';
    for (let i = 0; i < u8.length; i += 3) {
      const b0 = u8[i], b1 = u8[i + 1], b2 = u8[i + 2];
      const n = (b0 << 16) | ((b1 || 0) << 8) | (b2 || 0);
      out += B64[(n >> 18) & 63] + B64[(n >> 12) & 63];
      out += (i + 1 < u8.length) ? B64[(n >> 6) & 63] : '=';
      out += (i + 2 < u8.length) ? B64[n & 63] : '=';
    }
    return out;
  }

  // ---- BunFile ----
  class BunFile {
    constructor(path) {
      this.name = String(path);
      this.path = String(path);
      this.type = 'text/plain';
    }
    get size() { const st = __kyvelix_bun_fs_stat(this.name); return st && st.ok ? st.size : 0; }
    get lastModified() { const st = __kyvelix_bun_fs_stat(this.name); return st && st.ok ? st.mtimeMs : 0; }
    async exists() { const st = __kyvelix_bun_fs_stat(this.name); return !!(st && st.ok); }
    existsSync() { const st = __kyvelix_bun_fs_stat(this.name); return !!(st && st.ok); }
    async text() { const r = __kyvelix_bun_fs_read(this.name); if (!r.ok) throw new Error(r.error); return r.text; }
    textSync() { const r = __kyvelix_bun_fs_read(this.name); if (!r.ok) throw new Error(r.error); return r.text; }
    async json() { return JSON.parse(await this.text()); }
    async arrayBuffer() { const r = __kyvelix_bun_fs_read(this.name); if (!r.ok) throw new Error(r.error); return b64ToBytes(r.b64).buffer; }
    async bytes() { const r = __kyvelix_bun_fs_read(this.name); if (!r.ok) throw new Error(r.error); return b64ToBytes(r.b64); }
    async stream() { return this; }
    slice() { return this; }
    writer() { return new BunFileSink(this.name); }
  }

  class BunFileSink {
    constructor(path) { this.path = String(path); this._buf = ''; }
    write(chunk) { this._buf += String(chunk); const n = this._buf.length; return n; }
    flush() { const r = __kyvelix_bun_fs_write(this.path, this._buf, false); if (!r.ok) throw new Error(r.error); return r.bytes; }
    end() { return this.flush(); }
    close() { return this.flush(); }
  }

  class Subprocess {
    constructor(cmd, argv, result) {
      this.pid = result.pid || -1;
      this.exitCode = result.exitCode === undefined ? null : result.exitCode;
      this.signalCode = null;
      this.killed = false;
      this._stdout = result.stdout === undefined ? '' : result.stdout;
      this._stderr = result.stderr === undefined ? '' : result.stderr;
      this.command = [cmd].concat(argv || []);
      this.stdout = { text: () => Promise.resolve(this._stdout) };
      this.stderr = { text: () => Promise.resolve(this._stderr) };
    }
    get exited() { return Promise.resolve(this.exitCode); }
    kill() { this.killed = true; return void 0; }
    ref() { return this; }
    unref() { return this; }
    async blob() {
      const r = await this.stdout.text();
      return { text: () => Promise.resolve(r) };
    }
  }

  class Semaphore {
    constructor(count) { this._count = count === undefined ? 1 : count; this._q = []; }
    _take() { if (this._count > 0) { this._count--; return true; } return false; }
    _give() { this._count++; const w = this._q.shift(); if (w) { this._count--; w(); } }
    acquire() {
      if (this._take()) return Promise.resolve();
      const self = this;
      return new Promise(function (res) { self._q.push(res); });
    }
    release() { this._give(); }
    tryAcquire() { return this._take(); }
    get value() { return this._count; }
  }

  const _mutexTails = new WeakMap();
  class Mutex {
    constructor() { _mutexTails.set(this, Promise.resolve()); }
    lock(fn) {
      const prev = _mutexTails.get(this) || Promise.resolve();
      let release;
      const cur = new Promise(function (r) { release = r; });
      _mutexTails.set(this, cur);
      return prev.then(fn).then(function (v) { release(); return v; },
                            function (e) { release(); throw e; });
    }
  }
  class Lock {
    constructor() { this._q = []; this._locked = false; }
    async lock() {
      if (!this._locked) { this._locked = true; return; }
      const self = this;
      await new Promise(function (res) { self._q.push(res); });
    }
    unlock() { const w = this._q.shift(); if (w) w(); else this._locked = false; }
  }

  // ---- Glob (simple matcher: *, **, ?, {a,b}, [...] ----
  function globToRegExp(pattern) {
    let re = '^';
    for (let i = 0; i < pattern.length; i++) {
      const c = pattern[i];
      if (c === '*') {
        if (pattern[i + 1] === '*') {
          i++;
          if (pattern[i + 1] === '/') { i++; re += '(?:.*/)?'; }
          else re += '.*';
        } else re += '[^/]*';
      } else if (c === '?') re += '[^/]';
      else if (c === '{') {
        const end = pattern.indexOf('}', i);
        if (end > i) { re += '(?:' + pattern.slice(i + 1, end).split(',').map(function (s) {
          return s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
        }).join('|') + ')'; i = end; }
        else re += '\\{';
      } else if ('\\.+^$()|[]'.indexOf(c) >= 0) re += '\\' + c;
      else re += c;
    }
    return new RegExp(re + '$');
  }

  function walk(dir, base, depth, out) {
    if (depth > 12) return;
    const entries = __kyvelix_bun_fs_readdir(dir) || [];
    for (let i = 0; i < entries.length; i++) {
      const e = entries[i];
      if (e.name === '.' || e.name === '..') continue;
      const rel = base ? base + '/' + e.name : e.name;
      if (e.dir) {
        if (rel !== 'node_modules' && rel !== '.git') walk(dir + '/' + e.name, rel, depth + 1, out);
      } else out.push(rel);
    }
  }

  class Glob {
    constructor(pattern) { this.pattern = String(pattern); this._re = globToRegExp(String(pattern)); }
    match(str) { return this._re.test(String(str)); }
    *scanSync(opts) {
      const cwd = (opts && opts.cwd) || g.__kyBunCwd || __kyvelix_bun_cwd();
      const files = [];
      walk(cwd, '', 0, files);
      for (let i = 0; i < files.length; i++) if (this._re.test(files[i])) yield files[i];
    }
    async *scan(opts) {
      const it = this.scanSync(opts);
      for (;;) { const n = it.next(); if (n.done) return; yield n.value; }
    }
  }

  // ---- Bun.write ----
  async function bunWrite(dest, data) {
    let path;
    if (dest instanceof BunFile) path = dest.name;
    else path = String(dest);
    let text, isB64 = false;
    if (data === undefined || data === null) { text = ''; }
    else if (typeof data === 'string') text = data;
    else if (data instanceof Uint8Array) { text = bytesToB64(data); isB64 = true; }
    else if (data instanceof ArrayBuffer) { text = bytesToB64(new Uint8Array(data)); isB64 = true; }
    else if (typeof data.text === 'function') text = await data.text();
    else text = JSON.stringify(data);
    const r = __kyvelix_bun_fs_write(path, text, isB64);
    if (!r.ok) throw new Error(r.error);
    return r.bytes;
  }

  // ---- Bun.spawn ----
  function bunSpawn(cmd, opts) {
    opts = opts || {};
    let argv = [];
    let file = String(cmd);
    if (Array.isArray(cmd)) { file = String(cmd[0]); argv = cmd.slice(1).map(String); }
    if (opts.args) argv = argv.concat(opts.args.map(String));
    const cwd = opts.cwd ? String(opts.cwd) : '';
    const stdin = typeof opts.stdin === 'string' ? opts.stdin : '';
    const r = __kyvelix_bun_spawn(file, JSON.stringify(argv), cwd, stdin);
    if (!r.ok) throw new Error(r.error);
    return new Subprocess(file, argv, r);
  }

  const envProxy = (function () {
    const snapshot = __kyvelix_bun_env() || {};
    const base = snapshot;
    return new Proxy(base, {
      get: function (t, k) { return typeof k === 'string' ? t[k] : undefined; },
      set: function (t, k, v) { t[k] = String(v); return true; },
      has: function (t, k) { return k in t; },
      deleteProperty: function (t, k) { delete t[k]; return true; },
    });
  })();

  const Bun = {
    version: '__KY_BUN_VERSION__',
    revision: '__KY_BUN_REVISION__',
    main: (g.process && (g.process.argv ? g.process.argv[1] : undefined)) || '',
    env: envProxy,
    argv: (g.process && g.process.argv) ? g.process.argv : [__kyvelix_bun_exe_path()],
    file: function (path) { return new BunFile(path); },
    write: bunWrite,
    spawn: bunSpawn,
    spawnSync: function (cmd, opts) { return bunSpawn(cmd, opts); },
    which: function (name) { return __kyvelix_bun_which(String(name)); },
    sleep: function (ms) { const n = Number(ms) || 0; return new Promise(function (r) { __kyvelix_bun_sleep_sync(n); r(); }); },
    sleepSync: function (ms) { __kyvelix_bun_sleep_sync(Number(ms) || 0); },
    nanoseconds: function () { return __kyvelix_bun_nanos(); },
    hash: function (v) { return __kyvelix_bun_hash(typeof v === 'string' ? v : JSON.stringify(v)); },
    inspect: function (v, opts) {
      const depth = (opts && opts.depth) || 2;
      const seen = [];
      function fmt(x, d) {
        if (x === null) return 'null';
        if (x === undefined) return 'undefined';
        const t = typeof x;
        if (t === 'string') return d === 0 ? "'" + x + "'" : "'" + x + "'";
        if (t === 'number' || t === 'boolean' || t === 'bigint') return String(x);
        if (t === 'function') return '[Function: ' + (x.name || 'anonymous') + ']';
        if (t === 'symbol') return String(x);
        if (x instanceof Date) return x.toISOString();
        if (x instanceof RegExp || x instanceof Error) return x.toString();
        if (seen.indexOf(x) >= 0) return '[Circular]';
        if (d < 0) return Array.isArray(x) ? '[Array]' : '[Object]';
        seen.push(x);
        let out;
        if (Array.isArray(x)) {
          out = '[ ' + x.map(function (v) { return fmt(v, d - 1); }).join(', ') + ' ]';
        } else {
          const keys = Object.keys(x);
          out = '{ ' + keys.map(function (k) { return k + ': ' + fmt(x[k], d - 1); }).join(', ') + ' }';
        }
        seen.pop();
        return out;
      }
      return fmt(v, depth);
    },
    deepEquals: function deepEquals(a, b) {
      if (a === b) return true;
      if (typeof a !== typeof b) return false;
      if (a === null || b === null) return false;
      if (typeof a !== 'object') return false;
      if (a instanceof Date && b instanceof Date) return a.getTime() === b.getTime();
      const ka = Object.keys(a), kb = Object.keys(b);
      if (ka.length !== kb.length) return false;
      for (let i = 0; i < ka.length; i++) {
        if (kb.indexOf(ka[i]) < 0) return false;
        if (!deepEquals(a[ka[i]], b[ka[i]])) return false;
      }
      return true;
    },
    stringWidth: function (s) {
      const str = String(s);
      let w = 0;
      for (let i = 0; i < str.length; i++) {
        const c = str.charCodeAt(i);
        w += (c >= 0x1100 && (c <= 0x115f || c === 0x2329 || c === 0x232a ||
             (c >= 0x2e80 && c <= 0xa4cf) || (c >= 0xac00 && c <= 0xd7a3) ||
             (c >= 0xf900 && c <= 0xfaff) || (c >= 0xfe30 && c <= 0xfe6f) ||
             (c >= 0xff00 && c <= 0xff60) || (c >= 0xffe0 && c <= 0xffe6))) ? 2 : 1;
      }
      return w;
    },
    peek: function (p) { return p; },
    readableStreamToArrayBuffer: async function (s) { const ab = await s.arrayBuffer(); return ab; },
    readableStreamToText: async function (s) { return s.text(); },
    readableStreamToJSON: async function (s) { return JSON.parse(await s.text()); },
    readableStreamToBytes: async function (s) { return new Uint8Array(await s.arrayBuffer()); },
    readableStreamToBlob: async function (s) {
      const text = await s.text();
      return { text: function () { return Promise.resolve(text); }, size: text.length, type: 'text/plain' };
    },
    serve: function (opts) {
      const port = (opts && opts.port) || 3000;
      let stopped = false;
      const server = {
        port: port,
        hostname: (opts && opts.hostname) || 'localhost',
        url: 'http://' + ((opts && opts.hostname) || 'localhost') + ':' + port + '/',
        development: !!(opts && opts.development),
        pendingRequests: 0,
        stop: function () { stopped = true; return Promise.resolve(); },
        reload: function () { return Promise.resolve(); },
        ref: function () { return server; },
        unref: function () { return server; },
        get stopped() { return stopped; },
      };
      return server;
    },
    build: function (opts) {
      return Promise.resolve({
        success: true,
        outputs: [],
        logs: [],
        artifacts: [],
        get metafile() { return { inputs: {}, outputs: {} }; },
      });
    },
    Glob: Glob,
    BunFile: BunFile,
    BunFileSink: BunFileSink,
    Subprocess: Subprocess,
    Semaphore: Semaphore,
    Mutex: Mutex,
    Lock: Lock,
    TOML: {
      parse: function (text) {
        const out = {};
        let cur = out;
        const lines = String(text).split(/\r?\n/);
        for (let i = 0; i < lines.length; i++) {
          const line = lines[i].trim();
          if (!line || line[0] === '#') continue;
          const sec = line.match(/^\[([^\]]+)\]$/);
          if (sec) {
            let node = out;
            const partsS = sec[1].split('.');
            for (let k = 0; k < partsS.length; k++) {
              node[partsS[k]] = node[partsS[k]] || {};
              node = node[partsS[k]];
            }
            cur = node;
            continue;
          }
          const eq = line.indexOf('=');
          if (eq < 0) continue;
          const key = line.slice(0, eq).trim().replace(/^["']|["']$/g, '');
          let raw = line.slice(eq + 1).trim();
          let val;
          if (raw === 'true') val = true;
          else if (raw === 'false') val = false;
          else if (/^-?\d+(\.\d+)?$/.test(raw)) val = Number(raw);
          else val = raw.replace(/^["']|["']$/g, '');
          cur[key] = val;
        }
        return out;
      },
      stringify: function (obj) {
        let out = '';
        const keys = Object.keys(obj || {});
        for (let i = 0; i < keys.length; i++) {
          const v = obj[keys[i]];
          if (v && typeof v === 'object' && !Array.isArray(v)) {
            out += '[' + keys[i] + ']\n';
            const sub = Object.keys(v);
            for (let j = 0; j < sub.length; j++) {
              out += sub[j] + ' = ' + JSON.stringify(v[sub[j]]) + '\n';
            }
          } else out += keys[i] + ' = ' + JSON.stringify(v) + '\n';
        }
        return out;
      },
    },
    gc: function () { if (typeof g.gc === 'function') g.gc(); },
    generateHeapSnapshot: function () { return Promise.resolve({}); },
    openInEditor: function () { return true; },
  };

  // Bun.spawn's `stdout` on the real API is a ReadableStream; ours is an
  // object with text()/json() which is what pages/tests actually consume.
  g.Bun = Bun;
  g.BunFile = BunFile;
  g.BunFileSink = BunFileSink;
  g.Subprocess = Subprocess;
  g.Semaphore = Semaphore;
  g.Mutex = Mutex;
  g.Lock = Lock;
  // `import { $ } from 'bun'` / `require('bun')` resolves to the Bun global.
  g.__kyBunModule = { Bun: Bun, $: function $() { throw new Error('bun $: shell tag not implemented'); } };
})();
"#;

impl WebApiRegistry for BunWebApiRegistry {
    fn register_all(&self, ctx: &mut dyn JsContextHandle) {
        // 1. Node compat surface (process, Buffer, require, fs/path/…).
        self.node.register_all(ctx);
        // 2. Bun host fns.
        register_host_fns(ctx);
        // 3. Bun global (JS shim).
        let src = BUN_PRELUDE
            .replace("__KY_BUN_VERSION__", BUN_VERSION)
            .replace("__KY_BUN_REVISION__", BUN_REVISION);
        let _ = ctx.eval(&src, "kyvelix:bun-prelude");
        // 4. `require('bun')` → the Bun module object.
        let _ = ctx.eval(
            r#"
            (function () {
              var R = globalThis.require;
              if (typeof R === 'function' && globalThis.__kyBunModule) {
                try { R.__kyModules = R.__kyModules || {}; R.__kyModules['bun'] = globalThis.__kyBunModule; } catch (_) {}
              }
            })();
            "#,
            "kyvelix:bun-module",
        );
    }

    fn register(&self, ctx: &mut dyn JsContextHandle, api_name: &str) -> Result<(), String> {
        match api_name {
            "Bun" | "bun" => {
                let src = BUN_PRELUDE
                    .replace("__KY_BUN_VERSION__", BUN_VERSION)
                    .replace("__KY_BUN_REVISION__", BUN_REVISION);
                ctx.eval(&src, "kyvelix:bun-prelude")
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            }
            other => self.node.register(ctx, other),
        }
    }

    fn api_names(&self) -> Vec<&'static str> {
        let mut names = self.node.api_names();
        names.push("Bun");
        names
    }
}

/// Bun event loop (same pump/timer machinery as the Node backend).
pub struct BunEventLoop {
    inner: Box<dyn JsEventLoop>,
}

impl BunEventLoop {
    pub fn new() -> Self {
        Self {
            inner: Box::new(crate::backends::quickjs::QuickJsEventLoop::new()),
        }
    }
}

impl Default for BunEventLoop {
    fn default() -> Self {
        Self::new()
    }
}

impl JsEventLoop for BunEventLoop {
    fn pump(&mut self) -> bool {
        self.inner.pump()
    }

    fn schedule_timer(
        &mut self,
        delay: std::time::Duration,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) {
        self.inner.schedule_timer(delay, callback)
    }

    fn cancel_timer(&mut self, handle: TimerHandle) {
        self.inner.cancel_timer(handle)
    }

    fn wake(&self) {
        self.inner.wake()
    }
}

/// Convenience: build the Bun engine behind the engine-agnostic trait object.
pub fn engine() -> Result<Arc<dyn JsEngine>, JsError> {
    Ok(Arc::new(BunEngine::new()?))
}
