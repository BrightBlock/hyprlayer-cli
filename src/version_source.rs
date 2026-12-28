//! Per-install-method version sources. Returns whatever the user's channel
//! actually has — notifying a Winget user about an unmerged tag points them
//! at a version they can't install. `None` means "no usable answer, or PM
//! hasn't caught up"; an error means GitHub couldn't be reached.

use crate::agents;
use crate::http::{self, HttpError};
use crate::release;
use crate::version::InstallMethod;
use serde::Deserialize;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

const VERSION_SOURCE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RELEASE_HOPS: usize = 3;
/// Per-PM probe cap. Wide enough for a warm `brew outdated` / `winget upgrade`,
/// tight enough that a hung child can't extend startup beyond ~10s.
const PACKAGE_MANAGER_TIMEOUT: Duration = Duration::from_secs(10);

/// Scoop installs only scripts, and Windows finds those by their full name alone.
pub const SCOOP: &str = if cfg!(windows) { "scoop.cmd" } else { "scoop" };

pub fn latest_available_for(method: &InstallMethod) -> Result<Option<String>, HttpError> {
    Ok(match method {
        InstallMethod::Homebrew => homebrew_cli_version(),
        InstallMethod::Scoop => scoop_cli_version(),
        InstallMethod::Aur => aur_helper_version(),
        InstallMethod::Winget => winget_cli_version(),
        InstallMethod::Cargo | InstallMethod::WindowsInstaller | InstallMethod::Unknown => {
            return github_release_version();
        }
    })
}

/// Bounded by `PACKAGE_MANAGER_TIMEOUT` — a hung `brew` / `winget` can't
/// stall startup. stderr/stdin are detached so misbehaving PMs can't write
/// to the user's terminal mid-startup.
fn package_manager_stdout(program: &str, args: &[&str], envs: &[(&str, &str)]) -> Option<String> {
    let mut stdout_file = tempfile::tempfile().ok()?;
    let stdout_for_child = stdout_file.try_clone().ok()?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdout(Stdio::from(stdout_for_child))
        .stderr(Stdio::null())
        .stdin(Stdio::null());
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().ok()?;

    let status = match child.wait_timeout(PACKAGE_MANAGER_TIMEOUT).ok()? {
        Some(s) => s,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    };

    let mut stdout_bytes = Vec::new();
    stdout_file.seek(SeekFrom::Start(0)).ok()?;
    stdout_file.read_to_end(&mut stdout_bytes).ok()?;
    if !status.success() && stdout_bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&stdout_bytes).to_string())
}

fn homebrew_cli_version() -> Option<String> {
    let body = package_manager_stdout(
        "brew",
        &["outdated", "--json=v2", "hyprlayer"],
        &[("HOMEBREW_NO_AUTO_UPDATE", "1")],
    )?;
    parse_homebrew_outdated(&body)
        .map(|v| v.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()))
}

#[derive(Deserialize)]
struct HomebrewOutdated {
    #[serde(default)]
    formulae: Vec<HomebrewFormula>,
}

#[derive(Deserialize)]
struct HomebrewFormula {
    name: String,
    current_version: Option<String>,
}

fn parse_homebrew_outdated(body: &str) -> Option<Option<String>> {
    let outdated: HomebrewOutdated = serde_json::from_str(body).ok()?;
    let latest = outdated
        .formulae
        .into_iter()
        .find(|f| f.name == "hyprlayer" || f.name.ends_with("/hyprlayer"))
        .and_then(|f| f.current_version);
    match latest {
        Some(v) if is_semverish(&v) => Some(Some(v)),
        Some(_) => None,
        None => Some(None),
    }
}

fn scoop_cli_version() -> Option<String> {
    let body = package_manager_stdout(SCOOP, &["cat", "hyprlayer"], &[])?;
    parse_scoop_manifest(&body)
}

#[derive(Deserialize)]
struct ScoopManifest {
    version: String,
}

fn parse_scoop_manifest(body: &str) -> Option<String> {
    let manifest: ScoopManifest = serde_json::from_str(body).ok()?;
    if is_semverish(&manifest.version) {
        Some(manifest.version)
    } else {
        None
    }
}

fn aur_helper_version() -> Option<String> {
    // Probe only the first helper actually on PATH. Falling through to a
    // second `package_manager_stdout` call could double the worst-case
    // 10 s timeout if both helpers are installed and the first one hangs.
    let helper = ["paru", "yay"].into_iter().find(|h| path_has(h))?;
    let body = package_manager_stdout(helper, &["-Qua", "hyprlayer-bin"], &[])?;
    Some(parse_aur_helper_outdated(&body).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()))
}

fn path_has(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| dir.join(program).is_file())
}

fn parse_aur_helper_outdated(body: &str) -> Option<String> {
    body.lines()
        .filter(|line| line.contains("hyprlayer-bin"))
        .find_map(|line| line.split_once("->").map(|(_, after)| after.trim()))
        .and_then(|after| after.split_whitespace().next())
        .and_then(strip_aur_pkgrel)
}

fn strip_aur_pkgrel(raw: &str) -> Option<String> {
    let base = match raw.rsplit_once('-') {
        Some((v, _)) => v,
        None => raw,
    };
    if is_semverish(base) {
        Some(base.to_string())
    } else {
        None
    }
}

enum Hop<'a> {
    Latest,
    Tag(&'a str),
}

/// The web page redirects to the latest full release's tag, at no API cost.
/// A renamed repo adds a hop to its new address first.
fn github_release_version() -> Result<Option<String>, HttpError> {
    let deadline = Instant::now() + VERSION_SOURCE_TIMEOUT;
    let mut url = format!("{}/{}/releases/latest", release::web_base(), agents::REPO);
    for _ in 0..MAX_RELEASE_HOPS {
        // One budget for every hop, since this can run at startup.
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let target = match http::redirect_target(&url, left) {
            Ok(Some(target)) => target,
            Err(e @ HttpError::Network(_)) => return Err(e),
            Ok(None) | Err(_) => break,
        };
        match release_hop(&target) {
            Some(Hop::Tag(version)) => return Ok(Some(version.to_string())),
            Some(Hop::Latest) => url = target,
            None => break,
        }
    }
    Ok(None)
}

/// A redirect within GitHub's release pages, for any repo; `None` for anywhere else.
fn release_hop(target: &str) -> Option<Hop<'_>> {
    // The slash ends the host, so `github.com.example.com` and `github.com@…` don't pass.
    let path = target
        .strip_prefix(&release::web_base())?
        .strip_prefix('/')?;
    let parts: Vec<&str> = path.split('/').collect();
    let (owner, repo, hop) = match parts[..] {
        [owner, repo, "releases", "latest"] => (owner, repo, Hop::Latest),
        [owner, repo, "releases", "tag", tag] => {
            let version = tag.trim_start_matches('v');
            // It goes into download URLs and a `cargo install` command.
            if !is_plain(version, ".-") || !is_semverish(version) {
                return None;
            }
            (owner, repo, Hop::Tag(version))
        }
        _ => return None,
    };
    let named = |s: &str| is_plain(s, ".-_") && !matches!(s, "." | "..");
    (named(owner) && named(repo)).then_some(hop)
}

/// Non-empty ASCII letters and digits, plus `extra`.
fn is_plain(s: &str, extra: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

fn winget_cli_version() -> Option<String> {
    let body = package_manager_stdout(
        "winget",
        &[
            "upgrade",
            "--id",
            "BrightBlock.Hyprlayer",
            "--exact",
            "--disable-interactivity",
            "--accept-source-agreements",
        ],
        &[],
    )?;
    Some(parse_winget_upgrade(&body).unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string()))
}

fn parse_winget_upgrade(body: &str) -> Option<String> {
    body.lines()
        .find(|line| line.contains("BrightBlock.Hyprlayer"))
        .and_then(|line| line.split_whitespace().rfind(|token| is_semverish(token)))
        .map(str::to_string)
}

/// Two-or-more dot-separated all-digit segments, optional `-suffix`.
fn is_semverish(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let base = s.split('-').next().unwrap_or(s);
    let parts: Vec<&str> = base.split('.').collect();
    if parts.len() < 2 {
        return false;
    }
    parts
        .iter()
        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_homebrew_outdated_json() {
        let body = r#"{
            "formulae": [
                { "name": "hyprlayer", "installed_versions": ["1.5.5"], "current_version": "1.6.0" }
            ],
            "casks": []
        }"#;
        assert_eq!(
            parse_homebrew_outdated(body),
            Some(Some("1.6.0".to_string()))
        );
    }

    #[test]
    fn homebrew_empty_outdated_json_means_no_update() {
        assert_eq!(
            parse_homebrew_outdated(r#"{ "formulae": [], "casks": [] }"#),
            Some(None)
        );
    }

    #[test]
    fn homebrew_malformed_outdated_json_returns_none() {
        assert_eq!(parse_homebrew_outdated(""), None);
        assert_eq!(parse_homebrew_outdated("not json"), None);
    }

    #[test]
    fn parses_scoop_manifest() {
        let body = r#"{ "version": "1.6.0", "url": "https://example.com/hyprlayer.zip" }"#;
        assert_eq!(parse_scoop_manifest(body), Some("1.6.0".to_string()));
    }

    #[test]
    fn scoop_malformed_input_returns_none() {
        assert_eq!(parse_scoop_manifest(""), None);
        assert_eq!(parse_scoop_manifest("not json"), None);
        assert_eq!(parse_scoop_manifest(r#"{ "url": "x" }"#), None);
        assert_eq!(parse_scoop_manifest(r#"{ "version": "HEAD" }"#), None);
    }

    #[test]
    fn parses_aur_helper_outdated_output() {
        let body = "aur/hyprlayer-bin 1.5.5-1 -> 1.6.0-1\n";
        assert_eq!(parse_aur_helper_outdated(body), Some("1.6.0".to_string()));
    }

    #[test]
    fn aur_strips_only_trailing_pkgrel() {
        assert_eq!(
            strip_aur_pkgrel("1.6.0-rc1-2"),
            Some("1.6.0-rc1".to_string())
        );
    }

    #[test]
    fn aur_helper_empty_or_malformed_output_returns_none() {
        assert_eq!(parse_aur_helper_outdated(""), None);
        assert_eq!(parse_aur_helper_outdated("other-package 1 -> 2"), None);
        assert_eq!(parse_aur_helper_outdated("hyprlayer-bin garbage"), None);
    }

    #[test]
    fn parses_winget_upgrade_table() {
        let body = r#"
Name      Id                    Version Available Source
--------------------------------------------------------
Hyprlayer BrightBlock.Hyprlayer 1.5.5   1.6.0     winget
"#;
        assert_eq!(parse_winget_upgrade(body), Some("1.6.0".to_string()));
    }

    #[test]
    fn winget_no_update_output_returns_none() {
        assert_eq!(parse_winget_upgrade("No available upgrade found."), None);
        assert_eq!(
            parse_winget_upgrade("Other App Other.App 1.0.0 2.0.0 winget"),
            None
        );
    }

    #[test]
    fn is_semverish_truth_table() {
        assert!(is_semverish("1.6.0"));
        assert!(is_semverish("1.6"));
        assert!(is_semverish("10.20.30"));
        assert!(is_semverish("1.6.0-rc1"));
        assert!(!is_semverish(""));
        assert!(!is_semverish("HEAD"));
        assert!(!is_semverish("1"));
        assert!(!is_semverish("1."));
        assert!(!is_semverish(".1"));
        assert!(!is_semverish("1.x"));
        assert!(!is_semverish("v1.6.0"));
    }

    #[cfg(unix)]
    #[test]
    fn package_manager_stdout_handles_large_output_without_pipe_deadlock() {
        let body = package_manager_stdout(
            "sh",
            &[
                "-c",
                "i=0; while [ \"$i\" -lt 30000 ]; do printf xxxxxxxxxx; i=$((i + 1)); done",
            ],
            &[],
        )
        .unwrap();
        assert_eq!(body.len(), 300_000);
    }
}
