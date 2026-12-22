// KYVELIX-W432A — end-to-end anti-detection parity probe (crates/jsrt only).
//
// Drives the REAL release `kyvelix` binary over the POSIX FD 3/4 CDP pipe
// (`--remote-debugging-pipe`) and evaluates the W432A page probe in a live
// target realm, once per (engine, mode, persona) cell:
//
//   engine  : quickjs (default) | jsc (`--js-backend jsc`)
//   mode    : extraction (`KYVELIX_EXTRACTION_MODE=1`, stub geometry + lazy
//             CSS + inline visibility + persona viewport) | full_compat
//             (`KYVELIX_EXTRACTION_MODE=0`, every scrape flag off)
//   persona : chrome131-win11 | chrome131-macos | chrome131-android |
//             chrome131-linux
//
// It emits (a) the raw per-cell probe JSON, (b) an identity diff table
// (`id.*` + the W396A identity probe: MUST be DIFF 0 between modes),
// (c) the extraction-mode self-consistency table, (d) the intentional
// geometry diff counts. No engine/browser state is shared: every cell is a
// fresh child process, killed by exact PID at the end.
//
// Unix only (FD 3/4 pipe). Usage:
//   cargo run -p jsrt --example w432a_e2e_probe -- \
//       --bin <kyvelix> [--engines quickjs,jsc] [--modes extraction,full] \
//       [--personas chrome131-win11,chrome131-macos,chrome131-android] \
//       [--out /tmp/opencode/w432a-matrix.json] [--world-init]
//
// The example is excluded from `cargo check --workspace` on non-unix targets.

#[cfg(unix)]
fn main() {
    imp::run();
}

#[cfg(not(unix))]
fn main() {
    eprintln!("w432a_e2e_probe: POSIX FD 3/4 pipe transport only (unix)");
}

#[cfg(unix)]
mod imp {
    use std::io::{Read, Write};
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const PROBE_JS: &str = include_str!("../tests/assets/w432a_e2e_probe.js");
    const W396_PROBE_JS: &str = include_str!("../tests/assets/w420a_w396a_probe.js");

    const FIXTURE_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>W432A</title><style>\
.cls-hidden { display: none; }\
.vis-hidden-cls { visibility: hidden; }\
@media (max-width: 1px) { .media-hidden { display: none; } }\
</style><link id=\"lazy-link\" rel=\"stylesheet\" href=\"data:text/css,.lazy-hidden%7Bdisplay%3Anone%7D\"></head><body>\
<div id=\"visible-block\" style=\"width:300px;height:120px\">VISIBLE_TOKEN</div>\
<span id=\"visible-inline\">INLINE_VISIBLE</span>\
<div id=\"hidden-inline\" style=\"display:none\">INLINE_TOKEN</div>\
<div id=\"hidden-attr\" hidden>ATTR_TOKEN</div>\
<div id=\"hidden-parent\" style=\"display:none\"><div id=\"hidden-ancestor\" style=\"width:200px;height:40px\">ANCESTOR_TOKEN</div></div>\
<div id=\"vis-hidden\" style=\"visibility:hidden;width:120px;height:30px\">VIS_TOKEN</div>\
<div id=\"class-hidden\" class=\"cls-hidden\">CLASS_TOKEN</div>\
<div id=\"class-hidden-child\" class=\"cls-hidden\"><span>CHILD_TOKEN</span></div>\
<div id=\"honeypot\" style=\"position:absolute;left:-9999px;top:-9999px;width:200px;height:40px\">HONEY_TOKEN</div>\
<div id=\"override\" class=\"cls-hidden\" style=\"display:block\">OVERRIDE_TOKEN</div>\
<div id=\"media\" class=\"media-hidden\">MEDIA_TOKEN</div>\
<div id=\"lazy-hidden\" class=\"lazy-hidden\">LAZY_TOKEN</div>\
<img id=\"img1\" src=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==\" width=\"40\" height=\"20\" alt=\"px\">\
</body></html>";

    fn data_url() -> String {
        let mut out = String::from("data:text/html;charset=utf-8,");
        for b in FIXTURE_HTML.bytes() {
            let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
            if keep {
                out.push(b as char);
            } else {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
        out
    }

    // ---- FD 3/4 pipe transport -------------------------------------

    fn make_pipe() -> (i32, i32) {
        let mut fds = [0i32; 2];
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "pipe(2) failed");
        (fds[0], fds[1])
    }

    struct Engine {
        child: Child,
        tx: std::fs::File,
        rx: std::fs::File,
        next_id: i64,
        pub spawned: Instant,
        log_path: String,
        /// Bytes read from the pipe that have not formed a complete frame yet.
        buf: Vec<u8>,
    }

    impl Engine {
        fn spawn(bin: &str, engine: &str, persona: &str, real_env: &[(String, String)], profile_dir: &str, log: &str) -> Engine {
            let (child_read, parent_write) = make_pipe();
            let (parent_read, child_write) = make_pipe();
            let stderr = std::fs::File::create(log).expect("log file");
            let mut cmd = Command::new(bin);
            cmd.args([
                "--headless",
                "--remote-debugging-port",
                "0",
                "--remote-debugging-pipe",
                "/dev/fd/3",
                "--log-level",
                "info",
                "--js-backend",
                engine,
                "--profile",
                persona,
                "--profile-dir",
                profile_dir,
            ]);
            for (k, v) in real_env {
                cmd.env(k, v);
            }
            cmd.env("KYVELIX_PRELUDE_DISK_CACHE", "0");
            unsafe {
                cmd.pre_exec(move || {
                    if libc::dup2(child_read, 3) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::dup2(child_write, 4) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if child_read != 3 && child_read != 4 {
                        libc::close(child_read);
                    }
                    if child_write != 3 && child_write != 4 {
                        libc::close(child_write);
                    }
                    Ok(())
                });
            }
            cmd.stdin(Stdio::null());
            cmd.stdout(Stdio::null());
            cmd.stderr(stderr);
            let child = cmd.spawn().expect("spawn kyvelix");
            let spawned = Instant::now();
            let engine = Engine {
                child,
                tx: unsafe { std::fs::File::from_raw_fd(parent_write) },
                rx: unsafe { std::fs::File::from_raw_fd(parent_read) },
                next_id: 1,
                spawned,
                log_path: log.to_string(),
                buf: Vec::with_capacity(8192),
            };
            engine
        }

        fn send(&mut self, v: &serde_json::Value) {
            let mut buf = serde_json::to_vec(v).expect("json");
            buf.push(0);
            self.tx.write_all(&buf).expect("pipe write");
            self.tx.flush().ok();
        }

        fn read_frame(&mut self, timeout: Duration) -> Option<serde_json::Value> {
            let fd = std::os::unix::io::AsRawFd::as_raw_fd(&self.rx);
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(pos) = self.buf.iter().position(|&b| b == 0) {
                    let frame: Vec<u8> = self.buf.drain(..=pos).collect();
                    let text = String::from_utf8_lossy(&frame[..frame.len() - 1]).into_owned();
                    return serde_json::from_str(&text).ok();
                }
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                let ms = (deadline - now).as_millis().min(50) as i32;
                let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
                let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
                if rc == 0 {
                    continue;
                }
                if rc < 0 {
                    return None;
                }
                let mut chunk = [0u8; 65536];
                match self.rx.read(&mut chunk) {
                    Ok(0) => return None,
                    Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                    Err(_) => return None,
                }
            }
        }

        fn call(
            &mut self,
            method: &str,
            params: serde_json::Value,
            session: Option<&str>,
        ) -> Result<serde_json::Value, String> {
            let id = self.next_id;
            self.next_id += 1;
            let mut req = serde_json::json!({ "id": id, "method": method, "params": params });
            if let Some(s) = session {
                req["sessionId"] = serde_json::Value::String(s.to_string());
            }
            self.send(&req);
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                if Instant::now() >= deadline {
                    return Err(format!("{method}: timeout"));
                }
                let v = match self.read_frame(Duration::from_secs(30)) {
                    Some(v) => v,
                    None => return Err(format!("{method}: pipe closed (log {})", self.log_path)),
                };
                if v.get("id").and_then(|x| x.as_i64()) != Some(id) {
                    continue; // event
                }
                if let Some(err) = v.get("error") {
                    return Err(format!("{method}: {err}"));
                }
                return Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null));
            }
        }

        fn evaluate(&mut self, session: &str, expr: &str) -> Result<serde_json::Value, String> {
            let r = self.call(
                "Runtime.evaluate",
                serde_json::json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
                Some(session),
            )?;
            if let Some(ex) = r.get("exceptionDetails") {
                return Err(format!("evaluate exception: {ex}"));
            }
            Ok(r.get("result").and_then(|v| v.get("value")).cloned().unwrap_or(serde_json::Value::Null))
        }

        fn kill(mut self) {
            let pid = self.child.id() as i32;
            // Best-effort clean close, then exact-PID SIGTERM/SIGKILL.
            let _ = self.child.kill();
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let _ = self.child.wait();
        }
    }

    // ---- one cell ---------------------------------------------------

    struct Cell {
        engine: String,
        mode: String,
        persona: String,
        probe: serde_json::Value,
        w396: serde_json::Value,
        handshake_ms: f64,
        nav_ms: f64,
        probe_ms: f64,
    }

    fn run_cell(
        bin: &str,
        engine: &str,
        mode: &str,
        persona: &str,
        run_id: usize,
    ) -> Result<Cell, String> {
        let mut env: Vec<(String, String)> = Vec::new();
        env.push(("KYVELIX_EXTRACTION_MODE".into(), if mode == "extraction" { "1".into() } else { "0".into() }));
        env.push(("KYVELIX_SCRAPE_STUB_GEOMETRY".into(), if mode == "extraction" { "1".into() } else { "0".into() }));
        env.push(("KYVELIX_SCRAPE_LAZY_CSS".into(), if mode == "extraction" { "1".into() } else { "0".into() }));
        env.push(("KYVELIX_SCRAPE_INLINE_VIS".into(), if mode == "extraction" { "1".into() } else { "0".into() }));
        env.push(("KYVELIX_SCRAPE_PERSONA_VIEWPORT".into(), if mode == "extraction" { "1".into() } else { "0".into() }));
        env.push(("KYVELIX_EXTRACTION_JSC".into(), if mode == "extraction" && engine == "jsc" { "1".into() } else { "0".into() }));
        env.push(("KYVELIX_LOG_FORMAT".into(), "compact".into()));

        let profile_dir = format!("/tmp/opencode/w432a-prof-{}-{run_id}", std::process::id());
        std::fs::create_dir_all(&profile_dir).ok();
        let log = format!("/tmp/opencode/w432a-engine-{engine}-{mode}-{persona}-{run_id}.log");

        let mut e = Engine::spawn(bin, engine, persona, &env, &profile_dir, &log);
        let spawned = e.spawned;

        // Handshake: Browser.getVersion retried until the pipe task is up.
        let mut hs = 0.0f64;
        loop {
            match e.call("Browser.getVersion", serde_json::json!({}), None) {
                Ok(_) => {
                    hs = spawned.elapsed().as_secs_f64() * 1000.0;
                    break;
                }
                Err(_) => {
                    if spawned.elapsed() > Duration::from_secs(20) {
                        let tail = std::fs::read_to_string(&log).unwrap_or_default();
                        e.kill();
                        return Err(format!("{engine}/{mode}/{persona}: handshake timeout\n{tail}"));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }

        let res = (|| -> Result<Cell, String> {
            let t = e.call("Target.createTarget", serde_json::json!({ "url": "about:blank" }), None)?;
            let tid = t.get("targetId").and_then(|v| v.as_str()).ok_or("no targetId")?.to_string();
            let a = e.call(
                "Target.attachToTarget",
                serde_json::json!({ "targetId": tid, "flatten": true }),
                None,
            )?;
            let sid = a.get("sessionId").and_then(|v| v.as_str()).ok_or("no sessionId")?.to_string();
            e.call("Page.enable", serde_json::json!({}), Some(&sid))?;
            e.call("Runtime.enable", serde_json::json!({}), Some(&sid))?;
            // Engine selection sanity: the booted backend is reported by the
            // target's user agent only indirectly; record it from the log.
            let nav0 = Instant::now();
            e.call("Page.navigate", serde_json::json!({ "url": data_url() }), Some(&sid))?;
            let mut ready = String::new();
            for _ in 0..250 {
                ready = e
                    .evaluate(&sid, "String(document.readyState)")
                    .unwrap_or_default()
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                if ready == "complete" {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if ready != "complete" {
                return Err(format!("{engine}/{mode}/{persona}: readyState={ready}"));
            }
            let nav_ms = nav0.elapsed().as_secs_f64() * 1000.0;
            let p0 = Instant::now();
            e.evaluate(&sid, PROBE_JS)?;
            let raw = e.evaluate(&sid, "JSON.stringify(__ky432probe())")?;
            let probe: serde_json::Value = serde_json::from_str(raw.as_str().unwrap_or("null"))
                .map_err(|x| format!("probe json: {x}: {raw}"))?;
            let probe_ms = p0.elapsed().as_secs_f64() * 1000.0;
            let _async = e.evaluate(&sid, "__ky432probeAsync().then(function(v){return JSON.stringify(v);})").ok();
            e.evaluate(&sid, W396_PROBE_JS)?;
            let w396_raw = e.evaluate(&sid, "JSON.stringify(globalThis.__w396_probe_out)")?;
            let w396: serde_json::Value = serde_json::from_str(w396_raw.as_str().unwrap_or("null"))
                .map_err(|x| format!("w396 json: {x}"))?;
            Ok(Cell {
                engine: engine.into(),
                mode: mode.into(),
                persona: persona.into(),
                probe,
                w396,
                handshake_ms: hs,
                nav_ms,
                probe_ms,
            })
        })();

        let _ = e.call("Target.closeTarget", serde_json::json!({ "targetId": "" }), None);
        e.kill();
        std::fs::remove_dir_all(&profile_dir).ok();
        res
    }

    // ---- diff helpers ----------------------------------------------

    /// KYVELIX-W432A: JS stack-trace frames embed prelude source line numbers,
    /// which differ between the trimmed extraction fp prelude and full_compat
    /// even when the thrown error and surface are identical. Compare error
    /// strings by their first line (the error itself) only.
    fn same_surface(a: &serde_json::Value, b: &serde_json::Value) -> bool {
        if a == b {
            return true;
        }
        if let (Some(x), Some(y)) = (a.as_str(), b.as_str()) {
            if x.contains("\n    at ") || y.contains("\n    at ") {
                return x.split("\n    at ").next() == y.split("\n    at ").next();
            }
        }
        false
    }

    fn diff_json(prefix: &str, a: &serde_json::Value, b: &serde_json::Value, out: &mut Vec<String>) {
        use serde_json::Value;
        if same_surface(a, b) {
            return;
        }
        match (a, b) {
            (Value::Object(ma), Value::Object(mb)) => {
                let mut keys: Vec<&String> = ma.keys().chain(mb.keys()).collect();
                keys.sort();
                keys.dedup();
                for k in keys {
                    let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                    match (ma.get(k), mb.get(k)) {
                        (Some(x), Some(y)) => diff_json(&p, x, y, out),
                        (Some(x), None) => out.push(format!("{p}: extraction={} | full=<absent>", trunc(x))),
                        (None, Some(y)) => out.push(format!("{p}: extraction=<absent> | full={}", trunc(y))),
                        (None, None) => {}
                    }
                }
            }
            (Value::Array(ma), Value::Array(mb)) => {
                if ma.len() != mb.len() {
                    out.push(format!("{prefix}: extraction_len={} | full_len={}", ma.len(), mb.len()));
                    return;
                }
                for (i, (x, y)) in ma.iter().zip(mb.iter()).enumerate() {
                    diff_json(&format!("{prefix}[{i}]"), x, y, out);
                }
            }
            _ => out.push(format!("{prefix}: extraction={} | full={}", trunc(a), trunc(b))),
        }
    }

    fn trunc(v: &serde_json::Value) -> String {
        let s = v.to_string();
        if s.len() > 140 {
            format!("{}…", &s[..140])
        } else {
            s
        }
    }

    fn collect_self_failures(cell: &Cell) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(selfv) = cell.probe.get("self").and_then(|v| v.as_object()) {
            for (k, v) in selfv {
                let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                if !ok {
                    out.push(format!(
                        "{k} ({})",
                        v.get("detail").map(|d| d.to_string()).unwrap_or_default()
                    ));
                }
            }
        } else {
            out.push("<no self block>".into());
        }
        out
    }

    // ---- args -------------------------------------------------------

    struct Args {
        bin: String,
        engines: Vec<String>,
        modes: Vec<String>,
        personas: Vec<String>,
        out: String,
        world_init: bool,
    }

    fn parse_args() -> Args {
        let mut a = Args {
            bin: String::new(),
            engines: vec![],
            modes: vec!["extraction".into(), "full".into()],
            personas: vec![
                "chrome131-win11".into(),
                "chrome131-macos".into(),
                "chrome131-android".into(),
            ],
            out: "/tmp/opencode/w432a-matrix.json".into(),
            world_init: false,
        };
        let argv: Vec<String> = std::env::args().skip(1).collect();
        let mut i = 0;
        while i < argv.len() {
            let k = &argv[i];
            let mut val = || -> String {
                i += 1;
                argv.get(i).cloned().unwrap_or_default()
            };
            match k.as_str() {
                "--bin" => a.bin = val(),
                "--engines" => a.engines = val().split(',').map(str::to_string).filter(|s| !s.is_empty()).collect(),
                "--modes" => a.modes = val().split(',').map(str::to_string).filter(|s| !s.is_empty()).collect(),
                "--personas" => a.personas = val().split(',').map(str::to_string).filter(|s| !s.is_empty()).collect(),
                "--out" => a.out = val(),
                "--world-init" => a.world_init = true,
                other => {
                    eprintln!("unknown arg {other}");
                    std::process::exit(2);
                }
            }
            i += 1;
        }
        if a.engines.is_empty() {
            a.engines = vec!["quickjs".into(), "jsc".into()];
        }
        if a.bin.is_empty() && !a.world_init {
            eprintln!("usage: --bin <kyvelix release binary> [--engines q,j] [--modes extraction,full] [--personas p1,p2]");
            std::process::exit(2);
        }
        a
    }

    // ---- world-init timing (in-process, W420A/W427A comparable) ------

    fn persona_seed(profile: fp::persona::PersonaProfile) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in profile.name().as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }

    fn new_ctx(engine: &str) -> (Box<dyn jsrt::engine::JsContextHandle>, Box<dyn jsrt::engine::JsEngine>) {
        use jsrt::engine::{JsEngine, JsRuntimeHandle, RuntimeOptions};
        match engine {
            "quickjs" => {
                let e = jsrt::backends::quickjs::QuickJsEngine;
                let rt = e.new_runtime(RuntimeOptions::default()).expect("qjs runtime");
                let ctx = rt.new_context().expect("qjs context");
                (ctx, Box::new(e))
            }
            "jsc" => {
                #[cfg(feature = "backend-jsc")]
                {
                    let e = jsrt::backends::jsc::JscEngine::new().expect("jsc engine");
                    let rt = e.new_runtime(RuntimeOptions::default()).expect("jsc runtime");
                    let ctx = rt.new_context().expect("jsc context");
                    (ctx, Box::new(e))
                }
                #[cfg(not(feature = "backend-jsc"))]
                {
                    panic!("jsc world-init requires --features backend-jsc");
                }
            }
            other => panic!("unknown engine {other}"),
        }
    }

    fn world_init(engines: &[String]) {
        use fp::persona::{Persona, PersonaProfile};
        let profile = PersonaProfile::Chrome131Win11;
        let persona = Persona::from_profile(profile, persona_seed(profile));
        let source = fp::prelude::fingerprint_prelude(&persona);
        eprintln!(
            "WORLD-INIT | extraction={} trim_flag={} source={}B",
            std::env::var("KYVELIX_EXTRACTION_MODE").unwrap_or_default(),
            std::env::var("KYVELIX_PRELUDE_TRIM_FP_LAZY").unwrap_or_default(),
            source.len()
        );
        for engine in engines {
            for warm in 0..3 {
                let (mut ctx, eng) = new_ctx(engine);
                let t0 = Instant::now();
                let bc = eng
                    .compile_prelude(ctx.as_mut(), &source, "fingerprint-prelude.js")
                    .expect("compile prelude");
                let tc = t0.elapsed().as_secs_f64() * 1000.0;
                let t1 = Instant::now();
                eng.install_prelude(ctx.as_mut(), bc.as_ref(), &source)
                    .expect("install prelude");
                let ti = t1.elapsed().as_secs_f64() * 1000.0;
                eprintln!(
                    "WORLD-INIT | {engine:<7} | run{warm} | compile {tc:6.2} ms | install {ti:6.2} ms | total {:6.2} ms",
                    tc + ti
                );
                drop(ctx);
            }
        }
    }

    pub fn run() {
        let args = parse_args();
        if args.world_init {
            world_init(&args.engines);
            return;
        }
        let bin = &args.bin;
        let mut cells: Vec<Cell> = Vec::new();
        let mut missing_engines: Vec<String> = Vec::new();

        for engine in &args.engines {
            for persona in &args.personas {
                for mode in &args.modes {
                    let run_id = cells.len();
                    match run_cell(bin, engine, mode, persona, run_id) {
                        Ok(c) => {
                            eprintln!(
                                "CELL | {engine:<7} | {mode:<10} | {persona:<18} | handshake {:6.1} ms | nav {:6.1} ms | probe {:6.2} ms",
                                c.handshake_ms, c.nav_ms, c.probe_ms
                            );
                            cells.push(c);
                        }
                        Err(e) => {
                            missing_engines.push(format!("{engine}/{mode}/{persona}: {e}"));
                            eprintln!("CELL FAIL | {engine} | {mode} | {persona} | {e}");
                        }
                    }
                }
            }
        }

        // Per (engine, persona): extraction vs full identity diff.
        let mut report = serde_json::Map::new();
        let mut must_diffs = 0usize;
        for engine in &args.engines {
            for persona in &args.personas {
                let get = |mode: &str| cells.iter().find(|c| &c.engine == engine && &c.mode == mode && &c.persona == persona);
                let (ext, full) = match (get("extraction"), get("full")) {
                    (Some(a), Some(b)) => (a, b),
                    _ => continue,
                };
                let mut d = Vec::new();
                let ext_id = serde_json::json!({ "id": ext.probe.get("id"), "w396": ext.w396 });
                let full_id = serde_json::json!({ "id": full.probe.get("id"), "w396": full.w396 });
                diff_json("", &ext_id, &full_id, &mut d);
                must_diffs += d.len();
                eprintln!("IDENTITY | {engine:<7} | {persona:<18} | DIFF={}", d.len());
                for line in d.iter().take(60) {
                    eprintln!("  ID-DIFF | {line}");
                }
                let ext_self = collect_self_failures(ext);
                let full_self = collect_self_failures(full);
                for f in &ext_self {
                    eprintln!("  EXT-SELF-FAIL | {engine} | {persona} | {f}");
                }
                for f in &full_self {
                    eprintln!("  FULL-SELF-FAIL | {engine} | {persona} | {f}");
                }
                let mut gd = Vec::new();
                let ext_geo = serde_json::json!({ "geo": ext.probe.get("geo"), "computed": ext.probe.get("computed"), "geo2": ext.probe.get("geo2") });
                let full_geo = serde_json::json!({ "geo": full.probe.get("geo"), "computed": full.probe.get("computed"), "geo2": full.probe.get("geo2") });
                diff_json("", &ext_geo, &full_geo, &mut gd);
                eprintln!("GEOMETRY | {engine:<7} | {persona:<18} | INTENTIONAL-DIFF={}", gd.len());
                report.insert(
                    format!("{engine}/{persona}"),
                    serde_json::json!({
                        "identity_diffs": d.len(),
                        "identity_samples": d.iter().take(120).collect::<Vec<_>>(),
                        "geometry_intentional_diffs": gd.len(),
                        "geometry_samples": gd.iter().take(80).collect::<Vec<_>>(),
                        "extraction_self_failures": ext_self,
                        "full_compat_self_failures": full_self,
                        "extraction": { "handshake_ms": ext.handshake_ms, "nav_ms": ext.nav_ms, "probe_ms": ext.probe_ms },
                        "full_compat": { "handshake_ms": full.handshake_ms, "nav_ms": full.nav_ms, "probe_ms": full.probe_ms },
                    }),
                );
            }
        }

        // Raw cells for the on-disk matrix.
        let raw: Vec<serde_json::Value> = cells
            .iter()
            .map(|c| {
                serde_json::json!({
                    "engine": c.engine, "mode": c.mode, "persona": c.persona,
                    "handshake_ms": c.handshake_ms, "nav_ms": c.nav_ms, "probe_ms": c.probe_ms,
                    "probe": c.probe, "w396": c.w396,
                })
            })
            .collect();
        let doc = serde_json::json!({
            "wave": "W432A",
            "bin": bin,
            "cells": raw,
            "report": report,
            "cell_failures": missing_engines,
        });
        std::fs::write(&args.out, serde_json::to_string_pretty(&doc).unwrap()).ok();
        eprintln!("MATRIX | written {} | cells={} | identity_diff_total={}", args.out, cells.len(), must_diffs);
        if must_diffs > 0 || !missing_engines.is_empty() {
            eprintln!(
                "VERDICT | FAIL — identity_diff_total={} cell_failures={}",
                must_diffs,
                missing_engines.len()
            );
            std::process::exit(1);
        }
        eprintln!("VERDICT | PASS — identity DIFF 0 (see self/geometry tables above)");
    }
}