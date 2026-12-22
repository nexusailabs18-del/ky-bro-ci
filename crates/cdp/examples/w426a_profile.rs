//! KYVELIX-W426A — per-tab CDP attach/enable profile (cdp example).
//!
//! Spawns a release engine and measures, per tab:
//!   Target.createTarget(about:blank) -> Target.attachToTarget ->
//!   Runtime.enable -> Page.enable -> DOM.enable -> Page.navigate(url) ->
//!   document.readyState == "complete".
//!
//! Modes:
//!   seq   — one connection, tabs one at a time (tabs stay open)
//!   burst — one connection per tab, all tabs run concurrently
//!
//! Usage:
//!   w426a_profile --engine PATH [--tabs 20] [--url https://example.com/]
//!                 [--mode seq|burst] [--runs 1] [--port 9581]
//!                 [--json PATH] [--env K=V]...

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

struct Config {
    engine: String,
    tabs: usize,
    url: String,
    mode: String,
    runs: usize,
    port: u16,
    json_out: Option<String>,
    envs: Vec<(String, String)>,
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config {
        engine: String::new(),
        tabs: 20,
        url: "https://example.com/".to_string(),
        mode: "seq".to_string(),
        runs: 1,
        port: 9581,
        json_out: None,
        envs: Vec::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--engine" => cfg.engine = args.next().context("--engine needs a path")?,
            "--tabs" => cfg.tabs = args.next().context("--tabs")?.parse()?,
            "--url" => cfg.url = args.next().context("--url")?,
            "--mode" => cfg.mode = args.next().context("--mode")?,
            "--runs" => cfg.runs = args.next().context("--runs")?.parse()?,
            "--port" => cfg.port = args.next().context("--port")?.parse()?,
            "--json" => cfg.json_out = Some(args.next().context("--json")?),
            "--env" => {
                let kv = args.next().context("--env K=V")?;
                let (k, v) = kv.split_once('=').context("--env K=V")?;
                cfg.envs.push((k.to_string(), v.to_string()));
            }
            other => anyhow::bail!("unknown arg {other}"),
        }
    }
    if cfg.engine.is_empty() {
        anyhow::bail!("--engine PATH required");
    }
    Ok(cfg)
}

struct Engine {
    child: std::process::Child,
    ws_url: String,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_engine(cfg: &Config) -> Result<Engine> {
    let mut cmd = Command::new(&cfg.engine);
    cmd.arg("--remote-debugging-port").arg(cfg.port.to_string());
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in &cfg.envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().context("spawn engine")?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let lines2 = lines.clone();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
            let mut g = lines2.lock().unwrap();
            if g.len() < 20000 {
                g.push(line);
            }
        }
    });
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
            if let Some(pos) = line.find("ws://") {
                let _ = tx.send(line[pos..].trim().to_string());
                break;
            }
        }
    });
    let ws_url = rx
        .recv_timeout(Duration::from_secs(20))
        .context("engine did not print DevTools ws url")?;
    Ok(Engine { child, ws_url, lines })
}

type Ws = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

struct Client {
    ws: Ws,
    next_id: u64,
}

impl Client {
    async fn connect(url: &str) -> Result<Self> {
        let (ws, _) = tokio_tungstenite::connect_async(url)
            .await
            .context("ws connect")?;
        Ok(Self { ws, next_id: 1 })
    }

    async fn call(&mut self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        self.ws
            .send(Message::Text(msg.to_string()))
            .await
            .context("ws send")?;
        loop {
            let m = tokio::time::timeout(Duration::from_secs(60), self.ws.next())
                .await
                .context("cdp response timeout")?
                .context("ws closed")?
                .context("ws error")?;
            if let Message::Text(t) = m {
                let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    if let Some(err) = v.get("error") {
                        anyhow::bail!("{method} error: {err}");
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        }
    }
}

#[derive(Default, Clone)]
struct TabTimes {
    create_ms: f64,
    attach_ms: f64,
    runtime_ms: f64,
    page_ms: f64,
    dom_ms: f64,
    nav_ms: f64,
    ready_ms: f64,
    total_ms: f64,
}

async fn run_tab(c: &mut Client, url: &str) -> Result<TabTimes> {
    let t0 = Instant::now();
    let t = Instant::now();
    let created = c
        .call("Target.createTarget", json!({ "url": "about:blank" }), None)
        .await?;
    let create_ms = t.elapsed().as_secs_f64() * 1000.0;
    let target = created
        .get("targetId")
        .and_then(Value::as_str)
        .context("no targetId")?
        .to_string();

    let t = Instant::now();
    let attached = c
        .call(
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
            None,
        )
        .await?;
    let attach_ms = t.elapsed().as_secs_f64() * 1000.0;
    let session = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .context("no sessionId")?
        .to_string();

    let t = Instant::now();
    c.call("Runtime.enable", json!({}), Some(&session)).await?;
    let runtime_ms = t.elapsed().as_secs_f64() * 1000.0;

    let t = Instant::now();
    c.call("Page.enable", json!({}), Some(&session)).await?;
    let page_ms = t.elapsed().as_secs_f64() * 1000.0;

    let t = Instant::now();
    c.call("DOM.enable", json!({}), Some(&session)).await?;
    let dom_ms = t.elapsed().as_secs_f64() * 1000.0;

    let t = Instant::now();
    c.call("Page.navigate", json!({ "url": url }), Some(&session))
        .await?;
    let nav_ms = t.elapsed().as_secs_f64() * 1000.0;

    // Poll readyState until complete.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let r = c
            .call(
                "Runtime.evaluate",
                json!({ "expression": "document.readyState", "returnByValue": true }),
                Some(&session),
            )
            .await?;
        let rs = r
            .get("result")
            .and_then(|x| x.get("value"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if rs == "complete" || Instant::now() > deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let ready_ms = t.elapsed().as_secs_f64() * 1000.0;
    Ok(TabTimes {
        create_ms,
        attach_ms,
        runtime_ms,
        page_ms,
        dom_ms,
        nav_ms,
        ready_ms,
        total_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn fmt_row(label: &str, rows: &[TabTimes]) -> String {
    let m = |f: fn(&TabTimes) -> f64| median(rows.iter().map(f).collect());
    format!(
        "{label:<10} n={:<3} create={:6.2} attach={:5.2} runtime={:7.2} page={:5.2} dom={:5.2} nav={:7.2} ready={:7.2} total={:7.2}",
        rows.len(),
        m(|x| x.create_ms),
        m(|x| x.attach_ms),
        m(|x| x.runtime_ms),
        m(|x| x.page_ms),
        m(|x| x.dom_ms),
        m(|x| x.nav_ms),
        m(|x| x.ready_ms),
        m(|x| x.total_ms),
    )
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = parse_args()?;
    let mut all_runs: Vec<Value> = Vec::new();
    for run in 0..cfg.runs {
        let port = cfg.port + run as u16;
        let mut c2 = Config {
            engine: cfg.engine.clone(),
            tabs: cfg.tabs,
            url: cfg.url.clone(),
            mode: cfg.mode.clone(),
            runs: cfg.runs,
            port,
            json_out: cfg.json_out.clone(),
            envs: cfg.envs.clone(),
        };
        c2.port = port;
        let engine = spawn_engine(&c2)?;
        let ws_url = engine.ws_url.clone();
        let wall = Instant::now();
        let mut tabs: Vec<TabTimes> = Vec::new();
        if cfg.mode == "burst" {
            // One connection per tab, all concurrent.
            let mut handles = Vec::new();
            for _ in 0..cfg.tabs {
                let url = ws_url.clone();
                let page = cfg.url.clone();
                handles.push(tokio::spawn(async move {
                    let mut c = Client::connect(&url).await?;
                    for m in ["Runtime.enable", "Page.enable", "Log.enable"] {
                        c.call(m, json!({}), None).await?;
                    }
                    run_tab(&mut c, &page).await
                }));
            }
            for h in handles {
                tabs.push(h.await??);
            }
        } else {
            let mut c = Client::connect(&ws_url).await?;
            for m in ["Runtime.enable", "Page.enable", "Log.enable"] {
                c.call(m, json!({}), None).await?;
            }
            for _ in 0..cfg.tabs {
                tabs.push(run_tab(&mut c, &cfg.url).await?);
            }
        }
        let wall_ms = wall.elapsed().as_secs_f64() * 1000.0;
        let first = &tabs[..1.min(tabs.len())];
        let later = if tabs.len() > 1 { &tabs[1..] } else { &tabs[..0] };
        println!("== run {run} mode={} tabs={} url={} wall={:.1}ms", cfg.mode, cfg.tabs, cfg.url, wall_ms);
        println!("{}", fmt_row("first", first));
        println!("{}", fmt_row("later", later));
        println!("{}", fmt_row("all", &tabs));
        // Per-tab rows for the first 20.
        for (i, t) in tabs.iter().enumerate().take(20) {
            println!(
                "  tab{:02} create={:6.2} attach={:5.2} runtime={:7.2} page={:5.2} dom={:5.2} nav={:7.2} ready={:7.2} total={:7.2}",
                i + 1, t.create_ms, t.attach_ms, t.runtime_ms, t.page_ms, t.dom_ms, t.nav_ms, t.ready_ms, t.total_ms
            );
        }
        {
            let lines = engine.lines.lock().unwrap();
            for l in lines.iter() {
                if l.starts_with("[phase4]") || l.starts_with("[perf]") {
                    println!("  {l}");
                }
            }
        }
        all_runs.push(json!({
            "run": run,
            "mode": cfg.mode,
            "tabs": cfg.tabs,
            "url": cfg.url,
            "wall_ms": wall_ms,
            "first": first.iter().map(|t| json!({"create":t.create_ms,"attach":t.attach_ms,"runtime":t.runtime_ms,"page":t.page_ms,"dom":t.dom_ms,"nav":t.nav_ms,"ready":t.ready_ms,"total":t.total_ms})).collect::<Vec<_>>(),
            "later": later.iter().map(|t| json!({"create":t.create_ms,"attach":t.attach_ms,"runtime":t.runtime_ms,"page":t.page_ms,"dom":t.dom_ms,"nav":t.nav_ms,"ready":t.ready_ms,"total":t.total_ms})).collect::<Vec<_>>(),
        }));
        drop(engine);
    }
    if let Some(p) = &cfg.json_out {
        std::fs::write(p, serde_json::to_string_pretty(&all_runs)?)?;
    }
    Ok(())
}
