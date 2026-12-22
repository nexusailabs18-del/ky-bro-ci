//! Debug probe: fetch a URL through the pooled client and print the full error.
use net::{Client as NetClient, ClientConfig as NetClientConfig};
use net::h1::Request;

fn main() {
    let url = std::env::args().nth(1).unwrap_or_else(|| "https://www.google.com/".into());
    let mut client = NetClient::new(NetClientConfig::default()).expect("client");
    let mut req = Request::get(url::Url::parse(&url).unwrap());
    req.headers.append("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36");
    req.headers.append("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7");
    req.headers.append("Accept-Language", "en-US,en;q=0.9");
    req.headers.append("Cache-Control", "max-age=0");
    req.headers.append("Upgrade-Insecure-Requests", "1");
    req.headers.append("Sec-Fetch-Dest", "document");
    req.headers.append("Sec-Fetch-Mode", "navigate");
    req.headers.append("Sec-Fetch-Site", "none");
    req.headers.append("Sec-Fetch-User", "?1");
    match client.fetch_once(&req) {
        Ok(r) => println!("OK status={} proto-headers={} body={}B", r.status, r.headers.len(), r.body.len()),
        Err(e) => println!("ERR {e:?}"),
    }
}
