//! CookieStore: persistent cookie jar using kyvelix-net's Cookie types.
//! Supports JSON and Netscape format load/save.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use kyvelix_net::cookies::{Cookie, CookieJar, SameSite};
use serde::{Deserialize, Serialize};

use crate::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerializableCookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    http_only: bool,
    expires: Option<i64>,
    same_site: Option<String>,
}

impl From<&Cookie> for SerializableCookie {
    fn from(c: &Cookie) -> Self {
        Self {
            name: c.name.clone(),
            value: c.value.clone(),
            domain: c.domain.clone(),
            host_only: c.host_only,
            path: c.path.clone(),
            secure: c.secure,
            http_only: c.http_only,
            expires: c.expires,
            same_site: c.same_site.map(|s| match s {
                SameSite::Lax => "Lax".to_string(),
                SameSite::Strict => "Strict".to_string(),
                SameSite::None => "None".to_string(),
            }),
        }
    }
}

impl From<SerializableCookie> for Cookie {
    fn from(s: SerializableCookie) -> Self {
        let same_site = s.same_site.and_then(|v| match v.as_str() {
            "Lax" => Some(SameSite::Lax),
            "Strict" => Some(SameSite::Strict),
            "None" => Some(SameSite::None),
            _ => None,
        });
        Cookie {
            name: s.name,
            value: s.value,
            domain: s.domain,
            host_only: s.host_only,
            path: s.path,
            secure: s.secure,
            http_only: s.http_only,
            expires: s.expires,
            same_site,
        }
    }
}

/// Persistent cookie store with JSON and Netscape format support.
pub struct CookieStore {
    jar: Arc<Mutex<CookieJar>>,
    file_path: PathBuf,
}

impl CookieStore {
    pub fn new(file_path: impl AsRef<Path>) -> Result<Self> {
        let file_path = file_path.as_ref().to_path_buf();
        let jar = if file_path.exists() {
            Self::read_jar(&file_path)
        } else {
            CookieJar::new()
        };

        Ok(Self { jar: Arc::new(Mutex::new(jar)), file_path })
    }

    /// Read the JSON cookie file into a jar.
    ///
    /// A missing, unreadable, or corrupt file yields an empty jar:
    /// `StorageContext::new` runs at engine boot, and one bad byte in
    /// `cookies.json` must not take the whole engine down (nor may a
    /// hand-edited domain panic the `Url::parse`).
    fn read_jar(file_path: &Path) -> CookieJar {
        let mut jar = CookieJar::new();
        let Ok(data) = std::fs::read_to_string(file_path) else { return jar };
        let Ok(cookies) = serde_json::from_str::<Vec<SerializableCookie>>(&data) else { return jar };
        let now = now_epoch();
        for sc in cookies {
            let cookie: Cookie = sc.into();
            if cookie.expires.is_none_or(|e| e > now) {
                if let Some(url) = cookie_url(&cookie) {
                    jar.set_from_header(&url, &format_cookie(&cookie));
                }
            }
        }
        jar
    }

    pub fn jar(&self) -> Arc<Mutex<CookieJar>> {
        self.jar.clone()
    }

    /// Save cookies to JSON file (atomic write).
    ///
    /// W559A: snapshot the jar under the lock, then serialize + write outside
    /// the lock so a slow disk fsync never blocks concurrent fetches.
    pub fn save(&self) -> Result<()> {
        let cookies: Vec<SerializableCookie> = {
            let jar = self.jar.lock().unwrap();
            jar.iter().map(SerializableCookie::from).collect()
        };
        let json = serde_json::to_string_pretty(&cookies)?;
        crate::atomic_write(&self.file_path, json.as_bytes())?;
        Ok(())
    }

    /// W559A: CDP `Storage.clearCookies` backing. Any filter left `None` or
    /// empty matches all cookies; returns the number removed.
    pub fn clear_matching(
        &self,
        name: Option<&str>,
        url: Option<&str>,
        domain: Option<&str>,
        path: Option<&str>,
    ) -> usize {
        let name_f = name.filter(|s| !s.is_empty());
        let url_parsed = url.filter(|s| !s.is_empty()).and_then(|u| url::Url::parse(u).ok());
        let domain_f = domain
            .map(|d| d.trim_start_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty());
        let path_f = path.filter(|s| !s.is_empty());
        let host_f = url_parsed.as_ref().and_then(|u| u.host_str()).map(|h| h.to_ascii_lowercase());

        let mut jar = self.jar.lock().unwrap();
        let before = jar.len();
        let keep: Vec<Cookie> = jar
            .iter()
            .filter(|c| {
                let name_hit = name_f.is_none_or(|n| c.name.eq_ignore_ascii_case(n));
                let domain_hit = match (&domain_f, &host_f) {
                    (Some(d), _) => c.domain.eq_ignore_ascii_case(d),
                    (None, Some(h)) => kyvelix_net::cookies::domain_match(h, &c.domain, c.host_only),
                    (None, None) => true,
                };
                let path_hit = path_f.is_none_or(|p| c.path == p);
                !(name_hit && domain_hit && path_hit)
            })
            .cloned()
            .collect();
        let removed = before - keep.len();
        if removed > 0 {
            let mut next = CookieJar::new();
            for c in keep {
                if let Some(u) = cookie_url(&c) {
                    next.set_from_header(&u, &format_cookie(&c));
                }
            }
            *jar = next;
        }
        removed
    }

    /// Load cookies from JSON file.
    ///
    /// Tolerates a corrupt/unreadable file by keeping the current jar (same
    /// boot-robustness rule as `new`).
    pub fn load(&self) -> Result<()> {
        if !self.file_path.exists() {
            return Ok(());
        }
        let Ok(data) = std::fs::read_to_string(&self.file_path) else { return Ok(()) };
        let Ok(cookies) = serde_json::from_str::<Vec<SerializableCookie>>(&data) else { return Ok(()) };
        let mut jar = self.jar.lock().unwrap();
        let now = now_epoch();
        // Clear and re-add
        *jar = CookieJar::new();
        for sc in cookies {
            let cookie: Cookie = sc.into();
            if cookie.expires.is_none_or(|e| e > now) {
                if let Some(url) = cookie_url(&cookie) {
                    jar.set_from_header(&url, &format_cookie(&cookie));
                }
            }
        }
        Ok(())
    }

    /// Export cookies in Netscape format (for curl/wget compatibility).
    pub fn export_netscape(&self, path: impl AsRef<Path>) -> Result<()> {
        let jar = self.jar.lock().unwrap();
        let mut lines = vec!["# Netscape HTTP Cookie File".to_string()];
        let now = now_epoch();

        for cookie in jar.iter() {
            if cookie.expires.is_some_and(|e| e <= now) {
                continue;
            }
            // curl/wget mark HttpOnly cookies with a `#HttpOnly_` prefix on
            // the domain field; without it the flag is lost on round-trip.
            let prefix = if cookie.http_only { "#HttpOnly_" } else { "" };
            let domain = format!("{}{}{}", prefix, if cookie.host_only { "" } else { "." }, cookie.domain);
            let expires = cookie.expires.unwrap_or(0).to_string();
            let secure = if cookie.secure { "TRUE" } else { "FALSE" };
            lines.push(format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                domain,
                if cookie.host_only { "FALSE" } else { "TRUE" },
                cookie.path,
                secure,
                expires,
                cookie.name,
                cookie.value
            ));
        }

        std::fs::write(path, lines.join("\n"))?;
        Ok(())
    }

    /// Import cookies from Netscape format.
    pub fn import_netscape(&self, path: impl AsRef<Path>) -> Result<()> {
        let data = std::fs::read_to_string(path)?;
        let mut jar = self.jar.lock().unwrap();
        let now = now_epoch();

        for line in data.lines() {
            // `str::lines` leaves the `\r` of CRLF files (Windows curl/wget
            // output) on the line, which would corrupt the value field.
            let line = line.trim_end_matches('\r');
            if line.trim().is_empty() {
                continue;
            }
            // `#HttpOnly_`-prefixed rows are cookie data (curl's convention),
            // not comments — skipping every `#` line dropped every HttpOnly
            // cookie on import.
            let (line, http_only) = match line.strip_prefix("#HttpOnly_") {
                Some(rest) => (rest, true),
                None => {
                    if line.starts_with('#') {
                        continue;
                    }
                    (line, false)
                }
            };
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() != 7 {
                continue;
            }
            let domain = parts[0].trim_start_matches('.');
            let host_only = parts[1] == "FALSE";
            let path = parts[2];
            let secure = parts[3] == "TRUE";
            let expires = parts[4].parse::<i64>().unwrap_or(0);
            let name = parts[5];
            let value = parts[6];

            if expires > 0 && expires <= now {
                continue;
            }

            let cookie = Cookie {
                name: name.to_string(),
                value: value.to_string(),
                domain: domain.to_string(),
                host_only,
                path: path.to_string(),
                secure,
                http_only,
                expires: if expires > 0 { Some(expires) } else { None },
                same_site: None,
            };
            if let Some(url) = cookie_url(&cookie) {
                jar.set_from_header(&url, &format_cookie(&cookie));
            }
        }
        Ok(())
    }

    pub fn clear(&self) {
        let mut jar = self.jar.lock().unwrap();
        *jar = CookieJar::new();
    }

    pub fn len(&self) -> usize {
        self.jar.lock().unwrap().len()
    }
}

/// Synthetic origin URL used to re-seat a persisted cookie in the jar.
/// `CookieJar::set_from_header` needs a URL to derive the host, and the
/// cookie's own domain is that host. Returns None for domains that cannot
/// form a URL (corrupt/hand-edited files) instead of panicking.
fn cookie_url(cookie: &Cookie) -> Option<url::Url> {
    url::Url::parse(&format!(
        "{}://{}",
        if cookie.secure { "https" } else { "http" },
        cookie.domain
    ))
    .ok()
}

fn format_cookie(cookie: &Cookie) -> String {
    // RFC 6265 §5.3: a host-only cookie carries NO Domain attribute; a domain
    // cookie is written with a leading dot. Emitting a bare `Domain=host` for
    // every cookie re-seated host-only cookies as domain cookies on reload
    // (silently widening them to all subdomains).
    let mut s = format!("{}={}; ", cookie.name, cookie.value);
    if !cookie.host_only {
        s.push_str(&format!("Domain=.{}; ", cookie.domain));
    }
    s.push_str(&format!("Path={}", cookie.path));
    if cookie.secure { s.push_str("; Secure"); }
    if cookie.http_only { s.push_str("; HttpOnly"); }
    if let Some(exp) = cookie.expires {
        s.push_str(&format!("; Expires={}", httpdate::fmt_http_date(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(exp as u64))));
    }
    if let Some(ss) = cookie.same_site {
        s.push_str(&format!("; SameSite={}", match ss {
            SameSite::Lax => "Lax",
            SameSite::Strict => "Strict",
            SameSite::None => "None",
        }));
    }
    s
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    use url::Url;

    #[test]
    fn cookie_store_json_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cookies.json");

        {
            let store = CookieStore::new(&path).unwrap();
            let jar_arc = store.jar();
            let mut jar = jar_arc.lock().unwrap();
            let url = Url::parse("https://example.com/").unwrap();
            jar.set_from_header(&url, "session=abc123; Secure; HttpOnly; SameSite=Lax");
            jar.set_from_header(&url, "pref=dark; Path=/settings");
            drop(jar); // release lock before save() re-acquires it
            store.save().unwrap();
        }

        let store2 = CookieStore::new(&path).unwrap();
        let jar_arc2 = store2.jar();
        let jar = jar_arc2.lock().unwrap();
        assert_eq!(jar.len(), 2);
        // `session` has no Path (defaults to `/`); `pref` is scoped to
        // `/settings`, so `header_for` only returns it on that path.
        let header = jar.header_for(&Url::parse("https://example.com/").unwrap()).unwrap();
        assert!(header.contains("session=abc123"));
        assert!(!header.contains("pref=dark"));
        let header = jar
            .header_for(&Url::parse("https://example.com/settings").unwrap())
            .unwrap();
        assert!(header.contains("session=abc123"));
        assert!(header.contains("pref=dark"));
    }

    #[test]
    fn cookie_store_netscape_export() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        let export_path = dir.path().join("cookies.txt");

        let store = CookieStore::new(&path).unwrap();
        let jar_arc = store.jar();
        let mut jar = jar_arc.lock().unwrap();
        let url = Url::parse("https://example.com/").unwrap();
        jar.set_from_header(&url, "session=abc123; Secure; HttpOnly; SameSite=Lax");
        drop(jar); // release lock before save() re-acquires it
        store.save().unwrap();

        store.export_netscape(&export_path).unwrap();
        let content = std::fs::read_to_string(&export_path).unwrap();
        assert!(content.contains("session"));
        assert!(content.contains("abc123"));
        assert!(content.contains("example.com"));
    }

    #[test]
    fn cookie_store_expired_filtered() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cookies.json");

        {
            let store = CookieStore::new(&path).unwrap();
            let jar_arc = store.jar();
            let mut jar = jar_arc.lock().unwrap();
            let url = Url::parse("https://example.com/").unwrap();
            jar.set_from_header(&url, "expired=1; Max-Age=0");
            jar.set_from_header(&url, "valid=1; Max-Age=3600");
            drop(jar); // release lock before save() re-acquires it
            store.save().unwrap();
        }

        let store2 = CookieStore::new(&path).unwrap();
        let jar_arc2 = store2.jar();
        let jar = jar_arc2.lock().unwrap();
        assert_eq!(jar.len(), 1);
        let header = jar.header_for(&Url::parse("https://example.com/").unwrap()).unwrap();
        assert!(header.contains("valid=1"));
        assert!(!header.contains("expired"));
    }

    // KYVELIX-W106A: a corrupt `cookies.json` hard-failed `CookieStore::new`
    // (serde error propagated) → `StorageContext::new` failed → the engine
    // refused to boot.
    #[test]
    fn cookie_store_corrupt_file_tolerated() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        std::fs::write(&path, "{ this is not json").unwrap();

        let store = CookieStore::new(&path).unwrap();
        assert_eq!(store.len(), 0);
        // `load` must also tolerate it and keep the jar usable.
        store.load().unwrap();
        assert_eq!(store.len(), 0);
    }

    // KYVELIX-W106A: `format_cookie` always emitted `Domain=<host>`, so on
    // reload a host-only cookie was re-parsed WITH a Domain attribute and
    // became a domain cookie — silently widening it to every subdomain.
    #[test]
    fn cookie_store_host_only_stays_host_only_across_reload() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cookies.json");

        {
            let store = CookieStore::new(&path).unwrap();
            let jar_arc = store.jar();
            let mut jar = jar_arc.lock().unwrap();
            jar.set_from_header(&Url::parse("https://example.com/").unwrap(), "ho=1");
            drop(jar); // release lock before save() re-acquires it
            store.save().unwrap();
        }

        let store2 = CookieStore::new(&path).unwrap();
        let jar_arc2 = store2.jar();
        let jar = jar_arc2.lock().unwrap();
        assert_eq!(jar.len(), 1);
        // Host-only: exact host only.
        assert!(jar.header_for(&Url::parse("https://example.com/").unwrap()).is_some());
        assert!(jar.header_for(&Url::parse("https://sub.example.com/").unwrap()).is_none());
    }

    #[test]
    fn cookie_store_domain_cookie_keeps_subdomain_scope() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cookies.json");

        {
            let store = CookieStore::new(&path).unwrap();
            let jar_arc = store.jar();
            let mut jar = jar_arc.lock().unwrap();
            jar.set_from_header(&Url::parse("https://example.com/").unwrap(), "dc=1; Domain=example.com");
            drop(jar); // release lock before save() re-acquires it
            store.save().unwrap();
        }

        let store2 = CookieStore::new(&path).unwrap();
        let jar_arc2 = store2.jar();
        let jar = jar_arc2.lock().unwrap();
        assert_eq!(jar.len(), 1);
        // Domain cookie: host AND subdomains.
        assert!(jar.header_for(&Url::parse("https://example.com/").unwrap()).is_some());
        assert!(jar.header_for(&Url::parse("https://sub.example.com/").unwrap()).is_some());
    }

    // KYVELIX-W106A: `import_netscape` skipped every `#`-prefixed line, so
    // curl's `#HttpOnly_` rows were dropped, and `export_netscape` never
    // wrote the prefix — HttpOnly never survived a Netscape round-trip.
    #[test]
    fn cookie_store_netscape_httponly_roundtrip() {
        let dir = tempdir().unwrap();
        let json_path = dir.path().join("cookies.json");
        let netscape_path = dir.path().join("cookies.txt");

        {
            let store = CookieStore::new(&json_path).unwrap();
            let jar_arc = store.jar();
            let mut jar = jar_arc.lock().unwrap();
            jar.set_from_header(&Url::parse("https://example.com/").unwrap(), "secret=xyz; HttpOnly");
            drop(jar); // release lock before save() re-acquires it
            store.save().unwrap();
            store.export_netscape(&netscape_path).unwrap();
        }

        let content = std::fs::read_to_string(&netscape_path).unwrap();
        assert!(content.contains("#HttpOnly_example.com"), "export must mark HttpOnly rows, got:\n{content}");

        // Import into a fresh store: the HttpOnly cookie must survive.
        let store2 = CookieStore::new(dir.path().join("other.json")).unwrap();
        store2.import_netscape(&netscape_path).unwrap();
        let jar_arc2 = store2.jar();
        let jar = jar_arc2.lock().unwrap();
        assert_eq!(jar.len(), 1);
        let cookie = jar.iter().next().unwrap();
        assert_eq!(cookie.name, "secret");
        assert!(cookie.http_only, "HttpOnly flag lost in Netscape import");
        assert!(cookie.host_only, "host-only flag lost in Netscape import");
    }

    #[test]
    fn cookie_store_netscape_import_crlf() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cookies.txt");
        // CRLF line endings (Windows curl/wget output).
        std::fs::write(
            &path,
            "# Netscape HTTP Cookie File\r\n.example.com\tTRUE\t/\tFALSE\t0\tcrlf\tvalue\r\n",
        )
        .unwrap();

        let store = CookieStore::new(dir.path().join("cookies.json")).unwrap();
        store.import_netscape(&path).unwrap();
        let jar_arc = store.jar();
        let jar = jar_arc.lock().unwrap();
        assert_eq!(jar.len(), 1);
        let cookie = jar.iter().next().unwrap();
        assert_eq!(cookie.name, "crlf");
        assert_eq!(cookie.value, "value", "trailing \\r corrupted the value");
        assert!(!cookie.host_only);
    }
}