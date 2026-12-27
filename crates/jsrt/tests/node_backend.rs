//! `backend-node` integration tests (feature-gated).
//!
//! These exercise the Node-compatible surface end to end through the
//! engine-agnostic seam (`JsEngine` → `JsRuntimeHandle` → `JsContextHandle`),
//! exactly the way the CDP dispatcher drives it: build the engine, create a
//! runtime + context, install the Web API registry, then eval page scripts.
//!
//! The whole file is compiled out unless `backend-node` is enabled, so
//! `cargo test -p jsrt` (default features) never builds or runs it.
#![cfg(feature = "backend-node")]

use jsrt::engine::{JsContextHandle, JsEngine, RuntimeOptions};
use jsrt::selector::{BackendKind, BackendSelector, SelectorConfigBuilder};

/// Build a fresh Node context with the registry installed (CDP call order).
fn mk() -> Box<dyn JsContextHandle> {
    let engine = jsrt::backends::node::NodeEngine::new().expect("NodeEngine::new");
    let rt = engine
        .new_runtime(RuntimeOptions::default())
        .expect("new_runtime");
    let mut ctx = rt.new_context().expect("new_context");
    engine.create_web_api_registry().register_all(&mut *ctx);
    ctx
}

/// Eval `JSON.stringify(expr)` and return the parsed JSON value.
fn eval_json(ctx: &mut dyn JsContextHandle, expr: &str) -> serde_json::Value {
    let code = format!("JSON.stringify({expr})");
    let v = ctx
        .eval_and_run_jobs(&code, "t.js")
        .unwrap_or_else(|e| panic!("eval failed for `{expr}`: {e}"));
    let raw = v.to_json();
    let s = match raw.as_str() {
        Some(s) => s,
        None => panic!("no JSON result for `{expr}`: {raw}"),
    };
    serde_json::from_str(s).unwrap_or_else(|e| panic!("bad JSON for `{expr}`: {s} ({e})"))
}

/// Eval `expr` and require a string result.
fn eval_str(ctx: &mut dyn JsContextHandle, expr: &str) -> String {
    match eval_json(ctx, expr) {
        serde_json::Value::String(s) => s,
        other => panic!("expected string for `{expr}`: {other}"),
    }
}

/// Eval code that must throw; return the error string.
fn eval_throws(ctx: &mut dyn JsContextHandle, code: &str) -> String {
    match ctx.eval_and_run_jobs(code, "t.js") {
        Ok(v) => panic!("expected throw, got: {}", v.to_json()),
        Err(e) => e.to_string(),
    }
}

/// A unique temp directory for this process (tests run single-threaded).
fn tmp_base(tag: &str) -> std::path::PathBuf {
    let base = std::env::temp_dir().join(format!("kyvelix-node-w246a-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("create tmp base");
    base
}

// ---------------------------------------------------------------------------
// engine identity
// ---------------------------------------------------------------------------

#[test]
fn engine_identity_and_features() {
    let engine = jsrt::backends::node::NodeEngine::new().unwrap();
    assert_eq!(engine.name(), "node");
    assert!(engine.supports(jsrt::engine::EngineFeature::NodeApi));
    assert!(engine.supports(jsrt::engine::EngineFeature::BigInt));
    // Node-compat on QuickJS: no real WASM / inspector / SAB.
    assert!(!engine.supports(jsrt::engine::EngineFeature::Wasm));
    assert!(!engine.supports(jsrt::engine::EngineFeature::Inspector));
    assert!(!engine.supports(jsrt::engine::EngineFeature::SharedArrayBuffer));
    assert_eq!(
        engine.prelude_cache_enabled(),
        jsrt::snapshot::cache_enabled()
    );
    // The convenience constructor returns the same engine through the seam.
    let arc = jsrt::backends::node::engine().expect("node::engine");
    assert_eq!(arc.name(), "node");
}

#[test]
fn globals_installed() {
    let mut ctx = mk();
    for global in [
        "Buffer",
        "require",
        "URL",
        "URLSearchParams",
        "EventEmitter",
        "TextEncoder",
        "TextDecoder",
        "atob",
        "btoa",
        "setTimeout",
        "clearTimeout",
        "setInterval",
        "setImmediate",
    ] {
        assert_eq!(
            eval_str(&mut ctx, &format!("typeof {global}")),
            "function",
            "global {global} missing"
        );
    }
    // `console` and `process` are objects, not functions.
    assert_eq!(eval_str(&mut ctx, "typeof console"), "object");
    assert_eq!(eval_str(&mut ctx, "typeof process"), "object");
    assert_eq!(eval_str(&mut ctx, "typeof global"), "object");
}

// ---------------------------------------------------------------------------
// process
// ---------------------------------------------------------------------------

#[test]
fn process_surface() {
    std::env::set_var("KYVELIX_NODE_TEST_ENV", "w246a");
    let mut ctx = mk();
    assert_eq!(
        eval_str(&mut ctx, "process.env.KYVELIX_NODE_TEST_ENV"),
        "w246a"
    );
    assert_eq!(eval_str(&mut ctx, "typeof process.cwd()"), "string");
    assert!(eval_json(&mut ctx, "process.pid").as_f64().unwrap_or(0.0) > 0.0);
    assert_eq!(eval_str(&mut ctx, "typeof process.platform"), "string");
    assert_eq!(eval_str(&mut ctx, "typeof process.arch"), "string");
    assert!(
        eval_str(&mut ctx, "process.version")
            .starts_with('v')
    );
    assert_eq!(eval_json(&mut ctx, "process.versions.node").is_string(), true);
    // hrtime: [seconds, nanoseconds] monotonic pair.
    let t = eval_json(&mut ctx, "process.hrtime()");
    let arr = t.as_array().expect("hrtime array");
    assert_eq!(arr.len(), 2);
    assert!(arr[0].as_f64().unwrap_or(-1.0) >= 0.0);
    // memoryUsage.rss is a real number on this platform.
    assert!(
        eval_json(&mut ctx, "process.memoryUsage().rss")
            .as_f64()
            .unwrap_or(0.0)
            > 0.0
    );
    // cpuUsage() with and without a previous reading.
    assert_eq!(
        eval_str(&mut ctx, "typeof process.cpuUsage().user"),
        "number"
    );
    assert_eq!(
        eval_str(&mut ctx, "typeof process.cpuUsage(process.cpuUsage()).system"),
        "number"
    );
    // hrtime.bigint is a bigint.
    assert_eq!(eval_str(&mut ctx, "typeof process.hrtime.bigint()"), "bigint");
    // stdout/stderr are writable sinks (write returns true).
    assert_eq!(eval_str(&mut ctx, "String(process.stdout.write(''))"), "true");
    assert_eq!(eval_str(&mut ctx, "String(process.stderr.write(''))"), "true");
}

#[test]
fn process_exit_throws() {
    let mut ctx = mk();
    let msg = eval_throws(&mut ctx, "process.exit(3)");
    assert!(msg.contains("process.exit(3)"), "unexpected: {msg}");
}

// ---------------------------------------------------------------------------
// path / url / querystring
// ---------------------------------------------------------------------------

#[test]
fn path_module() {
    let mut ctx = mk();
    assert_eq!(eval_str(&mut ctx, "require('path').join('/a', 'b', 'c')"), "/a/b/c");
    assert_eq!(eval_str(&mut ctx, "require('path').join('/a', '../b')"), "/b");
    assert_eq!(eval_str(&mut ctx, "require('path').basename('/x/y.js')"), "y.js");
    assert_eq!(eval_str(&mut ctx, "require('path').basename('/x/y.js', '.js')"), "y");
    assert_eq!(eval_str(&mut ctx, "require('path').dirname('/x/y.js')"), "/x");
    assert_eq!(eval_str(&mut ctx, "require('path').extname('/x/y.tar.gz')"), ".gz");
    assert_eq!(eval_str(&mut ctx, "require('path').normalize('/a/./b/../c')"), "/a/c");
    assert_eq!(eval_str(&mut ctx, "String(require('path').isAbsolute('/a'))"), "true");
    assert_eq!(eval_str(&mut ctx, "String(require('path').isAbsolute('a'))"), "false");
    assert_eq!(eval_str(&mut ctx, "require('path').resolve('/a', 'b', 'c')"), "/a/b/c");
    assert_eq!(eval_str(&mut ctx, "require('path').sep"), "/");
    assert_eq!(eval_str(&mut ctx, "require('path').delimiter"), ":");
    assert_eq!(
        eval_json(&mut ctx, "require('path').parse('/x/y.js').base"),
        serde_json::json!("y.js")
    );
    assert_eq!(
        eval_str(&mut ctx, "require('path').format({ dir: '/x', base: 'y.js' })"),
        "/x/y.js"
    );
    // node: prefix resolves to the same builtin.
    assert_eq!(
        eval_str(&mut ctx, "String(require('path') === require('node:path'))"),
        "true"
    );
}

#[test]
fn url_module() {
    let mut ctx = mk();
    assert_eq!(
        eval_str(&mut ctx, "new URL('https://example.test/a/b?q=1&r=2#frag').pathname"),
        "/a/b"
    );
    assert_eq!(
        eval_str(&mut ctx, "new URL('https://example.test/a?q=1&r=2').searchParams.get('r')"),
        "2"
    );
    assert_eq!(
        eval_str(&mut ctx, "String(new URL('https://example.test/a?q=1').searchParams.has('q'))"),
        "true"
    );
    assert_eq!(
        eval_str(&mut ctx, "new URL('https://example.test/').searchParams.toString()"),
        ""
    );
    let sp = eval_str(
        &mut ctx,
        "(function () { var p = new URLSearchParams(); p.set('a', 'b c'); p.append('a', 'd'); return p.toString(); })()",
    );
    assert_eq!(sp, "a=b+c&a=d");
    assert_eq!(
        eval_str(&mut ctx, "require('url').fileURLToPath('file:///tmp/x%20y.js')"),
        "/tmp/x y.js"
    );
    assert_eq!(
        eval_str(&mut ctx, "require('url').pathToFileURL('/tmp/x y.js').href"),
        "file:///tmp/x%20y.js"
    );
    // URL / URLSearchParams are also exposed as globals.
    assert_eq!(
        eval_str(&mut ctx, "new URL('https://a.test/').hostname"),
        "a.test"
    );
}

#[test]
fn querystring_module() {
    let mut ctx = mk();
    assert_eq!(
        eval_json(&mut ctx, "require('querystring').parse('a=1&b=2&b=3').b"),
        serde_json::json!(["2", "3"])
    );
    assert_eq!(
        eval_str(&mut ctx, "require('querystring').stringify({ a: 1, b: 'x y' })"),
        "a=1&b=x%20y"
    );
    assert_eq!(
        eval_str(&mut ctx, "require('querystring').escape('a b&c')"),
        "a%20b%26c"
    );
    assert_eq!(
        eval_str(&mut ctx, "require('querystring').unescape('a%20b%26c')"),
        "a b&c"
    );
}

// ---------------------------------------------------------------------------
// buffer / events / util / assert / os
// ---------------------------------------------------------------------------

#[test]
fn buffer_module() {
    let mut ctx = mk();
    assert_eq!(eval_str(&mut ctx, "Buffer.from('hello').toString('hex')"), "68656c6c6f");
    assert_eq!(
        eval_str(&mut ctx, "Buffer.from('aGVsbG8=', 'base64').toString('utf8')"),
        "hello"
    );
    assert_eq!(eval_str(&mut ctx, "Buffer.from('hi').toString('base64')"), "aGk=");
    assert_eq!(eval_json(&mut ctx, "Buffer.alloc(4).length"), serde_json::json!(4));
    assert_eq!(eval_json(&mut ctx, "Buffer.byteLength('hello')"), serde_json::json!(5));
    assert_eq!(
        eval_str(&mut ctx, "Buffer.concat([Buffer.from('ab'), Buffer.from('cd')]).toString('utf8')"),
        "abcd"
    );
    assert_eq!(eval_str(&mut ctx, "String(Buffer.isBuffer(Buffer.alloc(1)))"), "true");
    assert_eq!(eval_str(&mut ctx, "String(Buffer.isBuffer([1]))"), "false");
    assert_eq!(
        eval_str(&mut ctx, "String(Buffer.from('abc').equals(Buffer.from('abc')))"),
        "true"
    );
    assert_eq!(eval_json(&mut ctx, "Buffer.compare(Buffer.from('a'), Buffer.from('b'))"), serde_json::json!(-1));
    assert_eq!(eval_str(&mut ctx, "Buffer.from('hello').slice(0, 2).toString('utf8')"), "he");
    // numeric read/write helpers
    let b = eval_json(
        &mut ctx,
        "(function () { var x = Buffer.alloc(4); x.writeUInt32BE(0x01020304, 0); return x.readUInt32BE(0); })()",
    );
    assert_eq!(b, serde_json::json!(0x01020304));
    // Buffer is a Uint8Array subclass
    assert_eq!(eval_str(&mut ctx, "String(Buffer.from('x') instanceof Uint8Array)"), "true");
    // global Buffer + toJSON
    assert_eq!(
        eval_json(&mut ctx, "Buffer.from('hi').toJSON().type"),
        serde_json::json!("Buffer")
    );
}

#[test]
fn events_module() {
    let mut ctx = mk();
    let got = eval_json(
        &mut ctx,
        r#"
        (function () {
          var EventEmitter = require('events').EventEmitter;
          var ee = new EventEmitter();
          var seen = [];
          ee.on('x', function (a) { seen.push('on:' + a); });
          ee.once('y', function () { seen.push('once'); });
          ee.emit('x', 1);
          ee.emit('x', 2);
          ee.emit('y');
          ee.emit('y'); // once: must not fire again
          return { seen: seen, count: ee.listenerCount('x') };
        })()
        "#,
    );
    assert_eq!(got["seen"], serde_json::json!(["on:1", "on:2", "once"]));
    assert_eq!(got["count"], serde_json::json!(1));
    // removeListener stops delivery
    let after = eval_json(
        &mut ctx,
        r#"
        (function () {
          var EventEmitter = require('events').EventEmitter;
          var ee = new EventEmitter();
          var n = 0;
          function h() { n++; }
          ee.on('e', h);
          ee.removeListener('e', h);
          ee.emit('e');
          return n;
        })()
        "#,
    );
    assert_eq!(after, serde_json::json!(0));
}

#[test]
fn util_module() {
    let mut ctx = mk();
    assert_eq!(eval_str(&mut ctx, "require('util').format('%s-%d', 'a', 1)"), "a-1");
    assert_eq!(eval_str(&mut ctx, "typeof require('util').inspect({ a: 1 })"), "string");
    assert_eq!(eval_str(&mut ctx, "String(require('util').types.isDate(new Date()))"), "true");
    assert_eq!(eval_str(&mut ctx, "String(require('util').types.isDate({}))"), "false");
    assert_eq!(eval_str(&mut ctx, "String(require('util').isBuffer(Buffer.alloc(1)))"), "true");
    assert_eq!(eval_str(&mut ctx, "String(require('util').isString('x'))"), "true");
    // promisify over a callback-style function
    let v = eval_json(
        &mut ctx,
        r#"
        (function () {
          var util = require('util');
          var fn = function (a, cb) { cb(null, a * 2); };
          var p = util.promisify(fn);
          return { isFn: typeof p };
        })()
        "#,
    );
    assert_eq!(v["isFn"], serde_json::json!("function"));
    // util/types is its own builtin
    assert_eq!(eval_str(&mut ctx, "String(require('util/types') === require('util').types)"), "true");
}

#[test]
fn assert_module() {
    let mut ctx = mk();
    assert_eq!(eval_str(&mut ctx, "(require('assert').ok(1), 'ok')"), "ok");
    assert_eq!(eval_str(&mut ctx, "(require('assert').strictEqual(1, 1), 'ok')"), "ok");
    assert_eq!(
        eval_str(&mut ctx, "(require('assert').deepEqual({ a: [1] }, { a: [1] }), 'ok')"),
        "ok"
    );
    let code = eval_str(
        &mut ctx,
        r#"(function () { try { require('assert').strictEqual(1, 2); return 'no'; } catch (e) { return e.name; } })()"#,
    );
    assert_eq!(code, "AssertionError");
    let code2 = eval_str(
        &mut ctx,
        r#"(function () { try { require('assert').throws(function () {}); return 'no'; } catch (e) { return e.name; } })()"#,
    );
    assert_eq!(code2, "AssertionError");
    // assert/strict is a separate builtin
    assert_eq!(
        eval_str(&mut ctx, "typeof require('assert/strict').strictEqual"),
        "function"
    );
}

#[test]
fn os_module() {
    let mut ctx = mk();
    assert_eq!(eval_str(&mut ctx, "require('os').platform()"), eval_str(&mut ctx, "process.platform"));
    assert_eq!(eval_str(&mut ctx, "typeof require('os').type()"), "string");
    assert_eq!(eval_str(&mut ctx, "typeof require('os').arch()"), "string");
    assert_eq!(eval_str(&mut ctx, "typeof require('os').tmpdir()"), "string");
    assert_eq!(eval_str(&mut ctx, "typeof require('os').homedir()"), "string");
    assert_eq!(eval_str(&mut ctx, "typeof require('os').hostname()"), "string");
    assert_eq!(eval_str(&mut ctx, "typeof require('os').release()"), "string");
    assert_eq!(eval_str(&mut ctx, "require('os').EOL"), "\n");
    assert_eq!(eval_str(&mut ctx, "require('os').endianness()"), "LE");
    assert!(eval_json(&mut ctx, "require('os').cpus().length").as_f64().unwrap_or(0.0) >= 1.0);
    assert!(eval_json(&mut ctx, "require('os').totalmem()").as_f64().unwrap_or(0.0) > 0.0);
    assert_eq!(eval_json(&mut ctx, "require('os').loadavg().length"), serde_json::json!(3));
    assert!(eval_json(&mut ctx, "require('os').availableParallelism()").as_f64().unwrap_or(0.0) >= 1.0);
}

// ---------------------------------------------------------------------------
// fs (real filesystem through the host fns)
// ---------------------------------------------------------------------------

#[test]
fn fs_roundtrip() {
    let base = tmp_base("fs");
    let file = base.join("hello.txt");
    let file2 = base.join("hello2.txt");
    let file3 = base.join("hello3.txt");
    let dir = base.join("adir");
    let mut ctx = mk();
    let f = file.to_string_lossy();
    let f2 = file2.to_string_lossy();
    let f3 = file3.to_string_lossy();
    let d = dir.to_string_lossy();

    // write + read (utf8)
    assert_eq!(eval_str(&mut ctx, &format!("(require('fs').writeFileSync({f:?}, 'hello'), 'ok')")), "ok");
    assert_eq!(eval_str(&mut ctx, &format!("require('fs').readFileSync({f:?}, 'utf8')")), "hello");
    // exists + stat
    assert_eq!(eval_str(&mut ctx, &format!("String(require('fs').existsSync({f:?}))")), "true");
    assert_eq!(eval_str(&mut ctx, &format!("String(require('fs').existsSync({f:?} + '.nope'))")), "false");
    let st = eval_json(&mut ctx, &format!("require('fs').statSync({f:?})"));
    assert_eq!(st["size"], serde_json::json!(5));
    // Node's Stats exposes isFile()/isDirectory() as methods.
    assert_eq!(
        eval_str(&mut ctx, &format!("String(require('fs').statSync({f:?}).isFile())")),
        "true"
    );
    assert_eq!(
        eval_str(&mut ctx, &format!("String(require('fs').statSync({f:?}).isDirectory())")),
        "false"
    );
    // append
    assert_eq!(
        eval_str(&mut ctx, &format!("(require('fs').appendFileSync({f:?}, ' world'), require('fs').readFileSync({f:?}, 'utf8'))")),
        "hello world"
    );
    // Buffer write + read back as a Buffer
    assert_eq!(
        eval_str(
            &mut ctx,
            &format!("(require('fs').writeFileSync({f2:?}, Buffer.from('abc')), String(Buffer.isBuffer(require('fs').readFileSync({f2:?}))))")
        ),
        "true"
    );
    assert_eq!(
        eval_str(&mut ctx, &format!("require('fs').readFileSync({f2:?}, 'utf8')")),
        "abc"
    );
    // mkdir (recursive) + readdir
    assert_eq!(
        eval_str(&mut ctx, &format!("(require('fs').mkdirSync({d:?} + '/x/y', {{ recursive: true }}), 'ok')")),
        "ok"
    );
    assert_eq!(eval_str(&mut ctx, &format!("String(require('fs').existsSync({d:?} + '/x/y'))")), "true");
    // WKA13: `readdirSync` order is filesystem-dependent (the CI runner
    // returned the directory at index 2, the local ext4 at 0). Assert
    // membership, not position — the old `.indexOf('adir') == 0` was a
    // directory-order assumption, not a contract.
    assert_eq!(
        eval_json(&mut ctx, &format!("require('fs').readdirSync({base_dir:?}).indexOf('adir') >= 0", base_dir = base.to_string_lossy())),
        serde_json::json!(true)
    );
    // readdir withFileTypes (same ordering caveat: find the entry by name)
    assert_eq!(
        eval_str(&mut ctx, &format!("String(require('fs').readdirSync({base_dir:?}, {{ withFileTypes: true }}).filter(function(e){{ return e.name === 'adir'; }})[0].isDirectory())", base_dir = base.to_string_lossy())),
        "true"
    );
    // copy + rename
    assert_eq!(
        eval_str(&mut ctx, &format!("(require('fs').copyFileSync({f:?}, {f2:?}), require('fs').readFileSync({f2:?}, 'utf8'))")),
        "hello world"
    );
    assert_eq!(
        eval_str(&mut ctx, &format!("(require('fs').renameSync({f2:?}, {f3:?}), String(require('fs').existsSync({f3:?})))")),
        "true"
    );
    assert_eq!(eval_str(&mut ctx, &format!("String(require('fs').existsSync({f2:?}))")), "false");
    // realpath
    assert_eq!(
        eval_str(&mut ctx, &format!("require('fs').realpathSync({d:?}).charAt(0)")),
        "/"
    );
    // mkdtemp
    let mkdir = eval_str(&mut ctx, &format!("require('fs').mkdtempSync({base_dir:?} + '/tmp-')", base_dir = base.to_string_lossy()));
    assert!(mkdir.starts_with(base.to_string_lossy().as_ref()), "mkdtemp: {mkdir}");
    // unlink + rm
    assert_eq!(eval_str(&mut ctx, &format!("(require('fs').unlinkSync({f:?}), String(require('fs').existsSync({f:?})))")), "false");
    assert_eq!(
        eval_str(&mut ctx, &format!("(require('fs').rmSync({d:?}, {{ recursive: true, force: true }}), String(require('fs').existsSync({d:?})))")),
        "false"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn fs_errors_and_promises() {
    let base = tmp_base("fserr");
    let missing = base.join("missing.txt");
    let file = base.join("p.txt");
    let mut ctx = mk();
    let m = missing.to_string_lossy();
    let f = file.to_string_lossy();

    // ENOENT carries a Node-style code
    let code = eval_str(
        &mut ctx,
        &format!(r#"(function () {{ try {{ require('fs').readFileSync({m:?}); return 'no'; }} catch (e) {{ return e.code; }} }})()"#),
    );
    assert_eq!(code, "ENOENT");
    // force:true tolerates missing paths
    assert_eq!(
        eval_str(&mut ctx, &format!("(require('fs').rmSync({m:?}, {{ force: true }}), 'ok')")),
        "ok"
    );
    // fs.promises resolves through the microtask queue
    let v = eval_json(
        &mut ctx,
        &format!(
            r#"
            (function () {{
              globalThis.__kyT = undefined;
              var fs = require('fs');
              fs.writeFileSync({f:?}, 'promised');
              fs.promises.readFile({f:?}, 'utf8').then(function (t) {{ globalThis.__kyT = t; }});
              return 'started';
            }})()
            "#,
        ),
    );
    assert_eq!(v, serde_json::json!("started"));
    // let the microtask queue settle (nextTick -> promise -> then)
    for _ in 0..8 {
        let _ = ctx.eval_and_run_jobs("globalThis.__kyT", "t.js");
    }
    assert_eq!(eval_str(&mut ctx, "globalThis.__kyT"), "promised");
    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------------------
// require(): CommonJS resolution
// ---------------------------------------------------------------------------

#[test]
fn require_commonjs() {
    let base = tmp_base("require");
    let app = base.join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        app.join("mod.js"),
        "module.exports = { hello: function () { return 'world'; }, n: 7 };",
    )
    .unwrap();
    std::fs::write(app.join("data.json"), r#"{"a": 1, "b": [2, 3]}"#).unwrap();
    let pkg = app.join("node_modules").join("leftpad");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(
        pkg.join("package.json"),
        r#"{"name": "leftpad", "version": "1.0.0", "main": "index.js"}"#,
    )
    .unwrap();
    std::fs::write(
        pkg.join("index.js"),
        "module.exports = function (s, n, ch) { s = String(s); ch = ch || ' '; while (s.length < n) s = ch + s; return s; };",
    )
    .unwrap();
    // scoped package with an "exports" map
    let scoped = app.join("node_modules").join("@scope").join("tool");
    std::fs::create_dir_all(scoped.join("lib")).unwrap();
    std::fs::write(
        scoped.join("package.json"),
        r#"{"name": "@scope/tool", "exports": {".": "./lib/main.js", "./extra": "./lib/extra.js"}}"#,
    )
    .unwrap();
    std::fs::write(scoped.join("lib").join("main.js"), "module.exports = 'tool-main';").unwrap();
    std::fs::write(scoped.join("lib").join("extra.js"), "module.exports = 'tool-extra';").unwrap();

    let entry = app.join("entry.js");
    let mut ctx = mk();
    let e = entry.to_string_lossy();

    let v = eval_json(
        &mut ctx,
        &format!(
            r#"
            (function () {{
              var createRequire = require('module').createRequire;
              var req = createRequire({e:?});
              var mod = req('./mod.js');
              var data = req('./data.json');
              var lp = req('leftpad');
              var tool = req('@scope/tool');
              var extra = req('@scope/tool/extra');
              return {{
                hello: mod.hello(),
                n: mod.n,
                a: data.a,
                b: data.b,
                padded: lp('x', 3),
                tool: tool,
                extra: extra,
                cached: req('./mod.js') === mod,
                resolved: req.resolve('leftpad').slice(-8),
                fsIsFn: typeof req('fs').readFileSync,
                nodePrefixSame: req('fs') === req('node:fs'),
                builtinListed: require('module').builtinModules.indexOf('path') >= 0,
                isBuiltin: require('module').isBuiltin('node:fs')
              }};
            }})()
            "#,
        ),
    );
    assert_eq!(v["hello"], serde_json::json!("world"));
    assert_eq!(v["n"], serde_json::json!(7));
    assert_eq!(v["a"], serde_json::json!(1));
    assert_eq!(v["b"], serde_json::json!([2, 3]));
    assert_eq!(v["padded"], serde_json::json!("  x"));
    assert_eq!(v["tool"], serde_json::json!("tool-main"));
    assert_eq!(v["extra"], serde_json::json!("tool-extra"));
    assert_eq!(v["cached"], serde_json::json!(true));
    assert_eq!(v["resolved"], serde_json::json!("index.js"));
    assert_eq!(v["fsIsFn"], serde_json::json!("function"));
    assert_eq!(v["nodePrefixSame"], serde_json::json!(true));
    assert_eq!(v["builtinListed"], serde_json::json!(true));
    assert_eq!(v["isBuiltin"], serde_json::json!(true));

    // MODULE_NOT_FOUND for an unresolvable bare specifier
    let code = eval_str(
        &mut ctx,
        &format!(
            r#"(function () {{ try {{ require('module').createRequire({e:?})('no-such-pkg-w246a'); return 'no'; }} catch (e) {{ return e.code; }} }})()"#,
        ),
    );
    assert_eq!(code, "MODULE_NOT_FOUND");

    // A module that throws propagates and is not cached
    std::fs::write(app.join("boom.js"), "throw new Error('boom');").unwrap();
    let msg = eval_str(
        &mut ctx,
        &format!(r#"(function () {{ try {{ require('module').createRequire({e:?})('./boom.js'); return 'no'; }} catch (e) {{ return e.message; }} }})()"#),
    );
    assert_eq!(msg, "boom");

    // require.resolve.paths walks up node_modules
    let paths = eval_json(
        &mut ctx,
        &format!("require('module').createRequire({e:?}).resolve.paths('leftpad')"),
    );
    assert!(paths.as_array().map(|a| !a.is_empty()).unwrap_or(false));

    let _ = std::fs::remove_dir_all(&base);
}

// ---------------------------------------------------------------------------
// timers / nextTick
// ---------------------------------------------------------------------------

#[test]
fn timers_and_next_tick() {
    let mut ctx = mk();
    // delay-0 timers + nextTick + setImmediate all drain on the microtask queue.
    eval_json(
        &mut ctx,
        r#"
        (function () {
          globalThis.__order = [];
          process.nextTick(function () { globalThis.__order.push('tick'); });
          setImmediate(function () { globalThis.__order.push('immediate'); });
          setTimeout(function () { globalThis.__order.push('timeout'); }, 0);
          return 'scheduled';
        })()
        "#,
    );
    let order = eval_json(&mut ctx, "globalThis.__order");
    let arr = order.as_array().expect("order array");
    assert!(arr.contains(&serde_json::json!("tick")), "order: {order}");
    assert!(arr.contains(&serde_json::json!("immediate")), "order: {order}");
    assert!(arr.contains(&serde_json::json!("timeout")), "order: {order}");

    // clearTimeout cancels before it fires
    eval_json(
        &mut ctx,
        r#"
        (function () {
          globalThis.__fired = false;
          var t = setTimeout(function () { globalThis.__fired = true; }, 0);
          clearTimeout(t);
          return 'ok';
        })()
        "#,
    );
    assert_eq!(eval_str(&mut ctx, "String(globalThis.__fired)"), "false");

    // process.nextTick passes arguments through
    assert_eq!(
        eval_json(&mut ctx, "(function () { globalThis.__t = null; process.nextTick(function (a) { globalThis.__t = a; }, 42); return 1; })()"),
        serde_json::json!(1)
    );
    assert_eq!(eval_json(&mut ctx, "globalThis.__t"), serde_json::json!(42));

    // the host pump hook exists for delayed timers
    assert_eq!(
        eval_str(&mut ctx, "typeof globalThis.__kyvelix_node_pump_timers"),
        "function"
    );
}

// ---------------------------------------------------------------------------
// selector integration
// ---------------------------------------------------------------------------

#[test]
fn selector_selects_node_when_forced() {
    let cfg = SelectorConfigBuilder::new()
        .force_backend(BackendKind::Node)
        .build();
    let sel = BackendSelector::new(cfg).expect("selector");
    assert!(sel.available(BackendKind::Node));
    assert_eq!(sel.for_url("https://example.test/"), BackendKind::Node);
    let (decision, engine) = sel.select_for_url("https://example.test/app.js");
    assert_eq!(decision.backend, BackendKind::Node);
    assert_eq!(engine.name(), "node");
    // The engine hands out a working Node context.
    let rt = engine
        .new_runtime(RuntimeOptions::default())
        .expect("new_runtime");
    let mut ctx = rt.new_context().expect("new_context");
    engine.create_web_api_registry().register_all(&mut *ctx);
    assert_eq!(eval_str(&mut ctx, "typeof require"), "function");
}

#[test]
fn selector_defaults_to_the_build_default() {
    // Even with the feature compiled in, the default decision is the build
    // default (KYVELIX-W295A: JSC on a `backend-jsc` build, QuickJS
    // otherwise) — the Node feature alone does not change it.
    let cfg = SelectorConfigBuilder::new().build();
    let sel = BackendSelector::new(cfg).expect("selector");
    assert_eq!(sel.for_url("https://example.test/"), sel.default_backend());
    let (_d, engine) = sel.select_for_url("https://example.test/");
    assert_eq!(engine.name(), sel.default_backend().as_str());
}