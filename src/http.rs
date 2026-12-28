//! Lightweight `ureq`-based HTTP wrapper for telemetry- and agent-install
//! HTTP calls.
//!
//! All GitHub-facing network calls route through here rather than shelling
//! out to `curl` — see `release.rs` for the release callers.

use std::io::Read as _;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::tls;

#[derive(Debug)]
pub enum HttpError {
    Network(Box<ureq::Error>),
    Status(u16, String),
    /// GitHub's API limit, with the time it lifts when GitHub gives one.
    RateLimited(Option<DateTime<Local>>),
    Io(std::io::Error),
    Json(serde_json::Error),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Network(e) => {
                write!(f, "network error: {e}")?;
                match tls::untrusted_help(e) {
                    Some(help) => write!(f, "\n{help}"),
                    None => Ok(()),
                }
            }
            HttpError::Status(code, body) => write!(f, "HTTP {code}: {body}"),
            HttpError::RateLimited(until) => {
                f.write_str(
                    "GitHub is limiting requests from this network.\n\
                     Without signing in it allows 60 an hour, shared by everyone here.\n",
                )?;
                match until {
                    Some(until) => write!(f, "Try again after {}.", until.format("%H:%M")),
                    None => f.write_str("Try again later."),
                }
            }
            HttpError::Io(e) => write!(f, "io error: {e}"),
            HttpError::Json(e) => write!(f, "json error: {e}"),
        }
    }
}

impl std::error::Error for HttpError {}

impl HttpError {
    pub fn is_refused_certificate(&self) -> bool {
        matches!(self, HttpError::Network(e) if tls::rejection(e).is_some())
    }
}

impl From<ureq::Error> for HttpError {
    fn from(e: ureq::Error) -> Self {
        match e {
            ureq::Error::Status(code, resp) => {
                let body = resp.into_string().unwrap_or_default();
                HttpError::Status(code, body)
            }
            other => HttpError::Network(Box::new(other)),
        }
    }
}

impl From<std::io::Error> for HttpError {
    fn from(e: std::io::Error) -> Self {
        HttpError::Io(e)
    }
}

impl From<serde_json::Error> for HttpError {
    fn from(e: serde_json::Error) -> Self {
        HttpError::Json(e)
    }
}

fn agent(url: &str, timeout: Duration) -> ureq::Agent {
    build_agent(url, timeout, true)
}

fn build_agent(url: &str, timeout: Duration, follow_redirects: bool) -> ureq::Agent {
    let mut b = ureq::AgentBuilder::new()
        .timeout(timeout)
        .user_agent(concat!("hyprlayer-cli/", env!("CARGO_PKG_VERSION")))
        .tls_connector(Arc::new(tls::Connector));
    if !follow_redirects {
        b = b.redirects(0);
    }
    if let Some(proxy) = proxy_for(url) {
        b = b.proxy(proxy);
    }
    b.build()
}

/// Chosen here because ureq's own lookup ignores NO_PROXY and would proxy loopback too.
fn proxy_for(url: &str) -> Option<ureq::Proxy> {
    let url = ureq::get(url).request_url().ok()?;
    let host = url.host().trim_matches(['[', ']']);
    let loopback = host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if loopback || host == "localhost" || skips_proxy(host) {
        return None;
    }
    let named = match url.scheme() {
        "https" => env_either_case("HTTPS_PROXY"),
        _ => env_either_case("HTTP_PROXY"),
    };
    let proxy = named.or_else(|| env_either_case("ALL_PROXY"))?;
    // ureq always leaves the lookup to a SOCKS5 proxy, which is what the `h` asks for.
    ureq::Proxy::new(proxy.replacen("socks5h://", "socks5://", 1)).ok()
}

fn skips_proxy(host: &str) -> bool {
    let list = env_either_case("NO_PROXY").unwrap_or_default();
    list.split(',').map(str::trim).any(|entry| {
        let domain = entry.trim_start_matches('.').to_ascii_lowercase();
        entry == "*"
            || host == domain
            || (!domain.is_empty() && host.ends_with(&format!(".{domain}")))
    })
}

fn env_either_case(name: &str) -> Option<String> {
    [name.to_string(), name.to_lowercase()]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
}

#[allow(dead_code)]
pub fn get_json<T: DeserializeOwned>(url: &str, timeout: Duration) -> Result<T, HttpError> {
    let body = get_text(url, timeout)?;
    Ok(serde_json::from_str(&body)?)
}

pub fn get_text(url: &str, timeout: Duration) -> Result<String, HttpError> {
    let resp = agent(url, timeout).get(url).call()?;
    Ok(resp.into_string()?)
}

/// Like `get_text` but refuses to buffer more than `max_bytes` into memory.
/// Use this for any endpoint whose response size isn't intrinsically bounded
/// by our own infrastructure (e.g. the GitHub releases API), so a hostile or
/// misconfigured source can't stream gigabytes into a `String`.
pub fn get_text_capped(url: &str, timeout: Duration, max_bytes: u64) -> Result<String, HttpError> {
    read_capped(agent(url, timeout).get(url).call()?, max_bytes)
}

/// `get_text_capped` for api.github.com, telling its limit apart from other refusals.
pub fn get_github_api(url: &str, timeout: Duration, max_bytes: u64) -> Result<String, HttpError> {
    match agent(url, timeout).get(url).call() {
        Err(ureq::Error::Status(code @ (403 | 429), resp)) => Err(github_refusal(code, resp)),
        other => read_capped(other?, max_bytes),
    }
}

fn github_refusal(code: u16, resp: ureq::Response) -> HttpError {
    let number = |name| resp.header(name).and_then(|v| v.trim().parse::<i64>().ok());
    let retry_after = number("retry-after");
    let spent = number("x-ratelimit-remaining") == Some(0);
    let hourly_reset = number("x-ratelimit-reset");
    let body = resp.into_string().unwrap_or_default();

    // `remaining: 0` alone proves nothing: the refused call may be the hour's last.
    let limited =
        code == 429 || retry_after.is_some() || body.to_lowercase().contains("rate limit");
    if !limited {
        return HttpError::Status(code, body);
    }
    let now = Utc::now().timestamp();
    let until = retry_after
        .map(|seconds| now.saturating_add(seconds))
        .or(hourly_reset.filter(|_| spent))
        // GitHub's windows last an hour, so a time beyond a day is a bad header or clock.
        .filter(|until| (now..now + 24 * 60 * 60).contains(until))
        .and_then(|until| DateTime::from_timestamp(until, 0))
        .map(|until| until.with_timezone(&Local));
    HttpError::RateLimited(until)
}

/// Where `url` redirects, without going there. `None` when it doesn't.
pub fn redirect_target(url: &str, timeout: Duration) -> Result<Option<String>, HttpError> {
    let resp = build_agent(url, timeout, false).head(url).call()?;
    let redirected = (300..400).contains(&resp.status());
    Ok(resp
        .header("location")
        .filter(|_| redirected)
        .map(str::to_string))
}

fn read_capped(resp: ureq::Response, max_bytes: u64) -> Result<String, HttpError> {
    let mut reader = resp.into_reader().take(max_bytes + 1);
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(HttpError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("response exceeded {max_bytes}-byte cap"),
        )));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[allow(dead_code)]
pub fn post_json<T: Serialize, R: DeserializeOwned>(
    url: &str,
    body: &T,
    timeout: Duration,
) -> Result<R, HttpError> {
    let resp = agent(url, timeout).post(url).send_json(body)?;
    let text = resp.into_string()?;
    Ok(serde_json::from_str(&text)?)
}

/// POST a JSON body and return only the HTTP status code. Redirects are
/// disabled — a 30x on a POST would otherwise replay the API key and
/// event batch to whatever URL the response named. The response body is
/// read to completion and discarded; PostHog Capture replies with a short
/// ack we don't need to parse.
pub fn post_json_no_response<T: Serialize>(
    url: &str,
    body: &T,
    timeout: Duration,
) -> Result<u16, HttpError> {
    let resp = build_agent(url, timeout, false).post(url).send_json(body)?;
    let status = resp.status();
    let _ = resp.into_string();
    Ok(status)
}

#[allow(dead_code)]
pub fn download_file(url: &str, dest: &Path, timeout: Duration) -> Result<(), HttpError> {
    download_file_capped(url, dest, timeout, None)
}

/// Streaming download with an optional byte cap. Once `max_bytes` is reached
/// the connection is aborted and the partial file deleted so we never end up
/// hashing/swapping an over-sized artifact.
pub fn download_file_capped(
    url: &str,
    dest: &Path,
    timeout: Duration,
    max_bytes: Option<u64>,
) -> Result<(), HttpError> {
    let resp = agent(url, timeout).get(url).call()?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::File::create(dest)?;
    let copy_result = match max_bytes {
        Some(cap) => {
            let mut reader = resp.into_reader().take(cap + 1);
            let copied = std::io::copy(&mut reader, &mut file)?;
            if copied > cap {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("download exceeded {cap}-byte cap"),
                ))
            } else {
                Ok(())
            }
        }
        None => {
            let mut reader = resp.into_reader();
            std::io::copy(&mut reader, &mut file).map(|_| ())
        }
    };
    if let Err(e) = copy_result {
        let _ = std::fs::remove_file(dest);
        return Err(e.into());
    }
    Ok(())
}
