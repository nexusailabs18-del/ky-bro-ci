//! Debug: fetch a blocked site through the real client path and print the full error.
use net::{Client, ClientConfig};

fn main() {
    let url = std::env::args().nth(1).unwrap_or_else(|| "https://www.w3.org/".to_string());
    let mut client = Client::new(ClientConfig::default()).expect("client");
    let req = net::h1::Request::get(url::Url::parse(&url).unwrap());
    match client.fetch_once(&req) {
        Ok(r) => println!("OK status={} http_minor={} len={}", r.status, r.http_minor, r.body.len()),
        Err(e) => println!("ERR {e:?}"),
    }
}
