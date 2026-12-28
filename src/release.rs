//! Where releases live on GitHub, and the SHA256 digests each one publishes.

use anyhow::{Result, anyhow};
use std::collections::HashMap;
use std::time::Duration;

use crate::agents;
use crate::http::{self, HttpError};
use crate::integrity;

/// Written by release.yml beside the assets it covers.
const CHECKSUM_FILE: &str = "SHA256SUMS";
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CHECKSUM_BYTES: u64 = 64 * 1024;
const MAX_API_BYTES: u64 = 1024 * 1024;

/// Lowercase SHA256 by asset name.
pub(crate) type Digests = HashMap<String, String>;

/// The digests in a release's checksum file, or `None` for a release without one.
/// Only a 404 means that: any other failure must not weaken into a fallback.
pub(crate) fn checksum_file_digests(tag: &str) -> Result<Option<Digests>> {
    let url = format!(
        "{}/{tag}/{CHECKSUM_FILE}",
        agents::github_release_download_base()
    );
    let body = match http::get_text_capped(&url, TIMEOUT, MAX_CHECKSUM_BYTES) {
        Ok(body) => body,
        Err(HttpError::Status(404, _)) => return Ok(None),
        // The body is a web page, not a message worth showing.
        Err(HttpError::Status(code, _)) => {
            return Err(anyhow!(
                "GitHub could not provide {CHECKSUM_FILE} for {tag} (HTTP {code})"
            ));
        }
        Err(error) => {
            return Err(anyhow!(
                "Could not check {CHECKSUM_FILE} for {tag}: {error}"
            ));
        }
    };
    integrity::parse_checksum_file(&body)
        .map(Some)
        .ok_or_else(|| {
            anyhow!(
                "{CHECKSUM_FILE} for {tag} is not a valid checksum file.\n\
             A proxy or sign-in page may have answered instead of GitHub."
            )
        })
}

/// The digests GitHub's API reports, for releases older than the checksum file.
pub(crate) fn api_digests(tag: &str) -> Result<Digests, HttpError> {
    let url = format!("{}/releases/tags/{tag}", agents::github_api_repo_url());
    let body = http::get_github_api(&url, TIMEOUT, MAX_API_BYTES)?;
    Ok(integrity::digests_from_release_json(&body))
}

pub(crate) fn web_base() -> String {
    test_base().unwrap_or_else(|| "https://github.com".to_string())
}

pub(crate) fn api_base() -> String {
    test_base().map_or_else(
        || "https://api.github.com".to_string(),
        |base| format!("{base}/api"),
    )
}

/// Loopback only and absent from release builds, so it can't redirect a real download.
#[cfg(debug_assertions)]
fn test_base() -> Option<String> {
    let port: u16 = std::env::var("HYPRLAYER_TEST_GITHUB_PORT")
        .ok()?
        .parse()
        .ok()?;
    Some(format!("http://127.0.0.1:{port}"))
}

#[cfg(not(debug_assertions))]
fn test_base() -> Option<String> {
    None
}
