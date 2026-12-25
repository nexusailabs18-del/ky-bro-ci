//! Cookie sessions for `kyvelix scrape`.
//!
//! Each spawned engine is a fresh browser, so cross-run continuity has to be
//! carried by the CLI: cookies are read out of the engine's jar with
//! `Network.getAllCookies`, merged into `<session-dir>/<host>.cookies.json`,
//! and replayed with `Network.setCookies` before the next navigation. The
//! engine's `--profile-dir` is also pointed at the per-host directory so any
//! engine-side profile state lands in the same place.
//!
//! Files are written atomically (tmp + rename) and per host, so one host's
//! session can never leak into another's.

use std::path::Path;

use serde_json::{json, Value};

use super::sanitize_component;

fn session_path(dir: &Path, host: &str) -> std::path::PathBuf {
    dir.join(format!("{}.cookies.json", sanitize_component(host)))
}

/// Load the persisted cookie array for `host`, if any.
pub fn load_cookies(dir: &Path, host: &str) -> Option<Vec<Value>> {
    let text = std::fs::read_to_string(session_path(dir, host)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    v.get("cookies").and_then(Value::as_array).cloned()
}

/// Merge `cookies` into the host's session file (last write wins per
/// name+domain+path). Best-effort: session persistence never fails a scrape.
pub fn save_cookies(dir: &Path, host: &str, cookies: &[Value]) {
    if cookies.is_empty() {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let mut merged = load_cookies(dir, host).unwrap_or_default();
    for cookie in cookies {
        let key = cookie_key(cookie);
        match merged.iter().position(|m| cookie_key(m) == key) {
            Some(pos) => merged[pos] = cookie.clone(),
            None => merged.push(cookie.clone()),
        }
    }
    let doc = json!({ "host": host, "cookies": merged });
    let Ok(bytes) = serde_json::to_vec_pretty(&doc) else {
        return;
    };
    let path = session_path(dir, host);
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn cookie_key(c: &Value) -> String {
    let part = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    format!(
        "{}\u{1}{}\u{1}{}",
        part("name"),
        part("domain"),
        part("path")
    )
}

/// Peak RSS (`VmHWM`) of this process, in KiB.
pub fn self_vm_hwm_kb() -> Option<u64> {
    super::engine::vm_hwm_kb(std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_round_trip_merges_by_identity() {
        let dir = std::env::temp_dir().join(format!("kyv-wka39-sess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        save_cookies(
            &dir,
            "example.com",
            &[json!({"name":"a","value":"1","domain":"example.com","path":"/"})],
        );
        save_cookies(
            &dir,
            "example.com",
            &[
                json!({"name":"a","value":"2","domain":"example.com","path":"/"}),
                json!({"name":"b","value":"3","domain":"example.com","path":"/"}),
            ],
        );
        let got = load_cookies(&dir, "example.com").expect("cookies");
        assert_eq!(got.len(), 2);
        let a = got
            .iter()
            .find(|c| c.get("name").and_then(Value::as_str) == Some("a"))
            .expect("cookie a");
        assert_eq!(a.get("value").and_then(Value::as_str), Some("2"));
        assert!(load_cookies(&dir, "other.test").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_paths_are_sanitized() {
        assert_eq!(sanitize_component("a:b/c"), "a_b_c");
        assert_eq!(sanitize_component("sub.example.com"), "sub.example.com");
    }
}
