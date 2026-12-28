//! Installs and updates verify against a release's `SHA256SUMS`, not GitHub's rate-limited API.
//! Each run leaves a transcript in `target/e2e/release-checksums/`.

// The loopback override these need is compiled out of release builds.
#![cfg(debug_assertions)]

mod common;
use common::*;

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "BrightBlock/hyprlayer-cli";
const NEW_BINARY: &[u8] = b"the next hyprlayer binary";
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn reply(status: u16, body: impl Into<Vec<u8>>) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: body.into(),
    }
}

impl Reply {
    fn header(mut self, name: &str, value: impl ToString) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

/// Stands in for github.com, and for api.github.com under `/api`. Anything unrouted is a 404.
struct GitHub {
    port: u16,
    routes: Arc<Mutex<HashMap<String, Reply>>>,
    seen: Arc<Mutex<Vec<String>>>,
    stopping: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
}

impl Drop for GitHub {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        // Wakes the blocked accept; without that, joining would hang.
        let woken = TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), SOCKET_TIMEOUT);
        if let (Ok(_), Some(server)) = (woken, self.server.take()) {
            let _ = server.join();
        }
    }
}

impl GitHub {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes = Arc::new(Mutex::new(HashMap::new()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (served, log) = (Arc::clone(&routes), Arc::clone(&seen));
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let _ = answer(stream, &served, &log);
            }
        });
        Self {
            port,
            routes,
            seen,
            stopping,
            server: Some(server),
        }
    }

    fn route(&self, path: String, reply: Reply) {
        self.routes.lock().unwrap().insert(path, reply);
    }

    fn asset(&self, version: &str, name: &str, reply: Reply) {
        self.route(
            format!("/{REPO}/releases/download/v{version}/{name}"),
            reply,
        );
    }

    fn latest(&self, reply: Reply) {
        self.route(format!("/{REPO}/releases/latest"), reply);
    }

    fn latest_is(&self, version: &str) {
        let tag = format!(
            "http://127.0.0.1:{}/{REPO}/releases/tag/v{version}",
            self.port
        );
        self.latest(reply(302, "").header("Location", tag));
    }

    fn api_release(&self, version: &str, reply: Reply) {
        self.route(format!("/api/repos/{REPO}/releases/tags/v{version}"), reply);
    }

    /// Both bundles, downloadable, with no checksums published yet.
    fn bundles(&self) {
        for (name, bytes) in bundles() {
            self.asset(VERSION, name, reply(200, bytes.clone()));
        }
    }

    /// Last path segment of each request, API calls marked, in order.
    fn requests(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|path| {
                let name = path.rsplit('/').next().unwrap();
                match path.starts_with("/api/") {
                    true => format!("API {name}"),
                    false => name.to_string(),
                }
            })
            .collect()
    }
}

fn answer(
    mut stream: TcpStream,
    routes: &Mutex<HashMap<String, Reply>>,
    seen: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    // A stalled client must not hold up the drop.
    stream.set_read_timeout(Some(SOCKET_TIMEOUT))?;
    stream.set_write_timeout(Some(SOCKET_TIMEOUT))?;
    let mut lines = BufReader::new(stream.try_clone()?).lines();
    let request = lines.next().unwrap_or(Ok(String::new()))?;
    for line in lines {
        if line?.is_empty() {
            break;
        }
    }
    let mut words = request.split(' ');
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    seen.lock().unwrap().push(path.to_string());
    let found = routes.lock().unwrap().get(path).cloned();
    let reply = found.unwrap_or_else(|| reply(404, r#"{"message":"Not Found"}"#));
    let mut head = format!(
        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.body.len()
    );
    for (name, value) in &reply.headers {
        head += &format!("{name}: {value}\r\n");
    }
    stream.write_all(format!("{head}\r\n").as_bytes())?;
    if method != "HEAD" {
        stream.write_all(&reply.body)?;
    }
    Ok(())
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn sums<'a>(assets: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> String {
    assets
        .into_iter()
        .map(|(name, bytes)| format!("{}  {name}\n", sha256(bytes)))
        .collect()
}

fn bundle_sums() -> String {
    sums(bundles().iter().map(|(n, b)| (n.as_str(), b.as_slice())))
}

fn api_body<'a>(assets: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> String {
    let assets: Vec<_> = assets
        .into_iter()
        .map(|(name, bytes)| {
            serde_json::json!({ "name": name, "digest": format!("sha256:{}", sha256(bytes)) })
        })
        .collect();
    serde_json::json!({ "assets": assets }).to_string()
}

/// The live `assets/` tree, packed the way `scripts/build-asset-bundles.sh` does.
fn bundles() -> &'static [(String, Vec<u8>); 2] {
    static BUNDLES: OnceLock<[(String, Vec<u8>); 2]> = OnceLock::new();
    BUNDLES.get_or_init(|| ["claude", "codex"].map(|h| (bundle_name(h), pack(h))))
}

fn bundle_name(harness: &str) -> String {
    format!("hyprlayer-assets-{harness}-{VERSION}.tar.gz")
}

fn pack(harness: &str) -> Vec<u8> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join(harness);
    let mut files = Vec::new();
    collect(&root, &root, &mut files);
    let listed: Vec<_> = files
        .iter()
        .map(|(path, bytes)| serde_json::json!({ "path": path, "sha256": sha256(bytes) }))
        .collect();
    let manifest = serde_json::json!({
        "version": VERSION,
        "harness": harness,
        "min_cli_version": "1.6.0",
        "files": listed,
    });
    files.push(("manifest.json".into(), manifest.to_string().into_bytes()));

    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for (path, bytes) in &files {
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, path, bytes.as_slice())
            .unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, Vec<u8>)>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, files);
        } else if entry.file_name() != ".DS_Store" {
            let key = path.strip_prefix(root).unwrap().to_str().unwrap();
            files.push((key.replace('\\', "/"), std::fs::read(&path).unwrap()));
        }
    }
}

const PROXY_VARS: [&str; 4] = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "NO_PROXY"];

struct Run {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs `exe` against `github` in a throwaway home and records what happened.
fn run_against(github: &GitHub, case: &str, exe: &Path, home: &Path, args: &[&str]) -> Run {
    run_with(github, case, exe, home, args, |_| {})
}

fn run_with(
    github: &GitHub,
    case: &str,
    exe: &Path,
    home: &Path,
    args: &[&str],
    set_up: impl FnOnce(&mut Command),
) -> Run {
    let config = home.join("config.json");
    if !config.exists() {
        // No startup check of its own, so every request belongs to the command.
        let settings = serde_json::json!({
            "version": 4,
            "disableUpdateCheck": true,
            "telemetry": {
                "mode": "off",
                "installationId": "deadbeef-dead-beef-dead-beefdeadbeef",
                "deviceSalt": "00000000000000000000000000000000",
                "apiKeySource": "default",
                "lastFlush": 0,
                "lastConfigRefresh": 0,
                "lastEnrollmentCheck": 9_999_999_999u64,
            }
        });
        std::fs::write(&config, settings.to_string()).unwrap();
    }
    let mut cmd = Command::new(exe);
    isolate(&mut cmd, home)
        .args(args)
        .env("HYPRLAYER_TEST_GITHUB_PORT", github.port.to_string())
        .env("HYPRLAYER_DISABLE_BACKGROUND_FLUSH", "1")
        .env_remove("HYPRLAYER_INSTALL_METHOD");
    if args[0] == "ai" {
        cmd.arg("--config-file").arg(&config);
    }
    for var in PROXY_VARS {
        cmd.env_remove(var).env_remove(var.to_lowercase());
    }
    set_up(&mut cmd);
    let Output {
        status,
        stdout,
        stderr,
    } = cmd.output().unwrap();
    let run = Run {
        ok: status.success(),
        code: status.code(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    };

    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/e2e/release-checksums");
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = format!(
        "$ hyprlayer {}\n{status}\n\n-- requests\n{}\n\n-- stdout\n{}\n-- stderr\n{}",
        args.join(" "),
        github.requests().join("\n"),
        run.stdout,
        run.stderr
    );
    let file = dir.join(format!("{}.txt", case.replace(' ', "-")));
    std::fs::write(file, transcript).unwrap();
    run
}

fn reinstall(github: &GitHub, case: &str) -> (tempfile::TempDir, Run) {
    let (dir, home) = isolated_dirs();
    let exe = Path::new(hyprlayer_bin());
    let run = run_against(github, case, exe, &home, &["ai", "reinstall"]);
    (dir, run)
}

#[track_caller]
fn assert_installed(home: &Path, run: &Run) {
    assert!(run.ok, "{}\n{}", run.stdout, run.stderr);
    assert!(home.join(".claude/skills/code_review/SKILL.md").is_file());
    assert!(home.join(".codex/agents/codebase-locator.toml").is_file());
}

/// Failed cleanly, saying `why`, with neither harness folder created.
#[track_caller]
fn assert_refused(home: &Path, run: &Run, why: &str) {
    assert!(!run.ok, "installed anyway: {}", run.stdout);
    assert!(run.stderr.contains(why), "wanted {why:?}: {}", run.stderr);
    assert!(!run.stderr.contains("panicked"), "{}", run.stderr);
    for folder in [".claude", ".codex", ".agents"] {
        assert!(!home.join(folder).exists(), "{folder} was created");
    }
}

// --- agent files -----------------------------------------------------------

#[test]
fn agent_files_install_from_the_checksum_file_without_the_api() {
    let github = GitHub::start();
    github.bundles();
    github.asset(VERSION, "SHA256SUMS", reply(200, bundle_sums()));

    let (home, run) = reinstall(&github, "agents installed");

    assert_installed(home.path(), &run);
    assert_eq!(
        github.requests(),
        [
            "SHA256SUMS".to_string(),
            bundle_name("claude"),
            bundle_name("codex")
        ]
    );
}

#[test]
fn every_usual_sha256sum_spelling_is_read() {
    let upper: String = bundle_sums()
        .lines()
        .map(|line| format!("{}{}\n", line[..64].to_uppercase(), &line[64..]))
        .collect();
    for (case, body) in [
        ("uppercase", upper),
        ("crlf", bundle_sums().replace('\n', "\r\n")),
        ("binary marker", bundle_sums().replace("  ", " *")),
        ("no final newline", bundle_sums().trim_end().to_string()),
    ] {
        let github = GitHub::start();
        github.bundles();
        github.asset(VERSION, "SHA256SUMS", reply(200, body));
        let (home, run) = reinstall(&github, &format!("agents {case}"));
        assert_installed(home.path(), &run);
    }
}

#[test]
fn an_unusable_checksum_file_stops_before_any_download_and_never_asks_the_api() {
    let good = bundle_sums();
    let first = good.lines().next().unwrap();
    let malformed = "not a valid checksum file";
    let cases = [
        ("empty", String::new(), malformed),
        (
            "html",
            "<!DOCTYPE html>\n<title>Sign in</title>\n".into(),
            malformed,
        ),
        ("one bad line", format!("{good}oops\n"), malformed),
        ("short hash", good[1..].to_string(), malformed),
        ("not hex", good.replacen(&good[..1], "g", 1), malformed),
        ("single space", good.replace("  ", " "), malformed),
        ("no name", format!("{good}{}  \n", &good[..64]), malformed),
        (
            "listed twice",
            format!("{good}{}{}\n", "0".repeat(64), &first[64..]),
            malformed,
        ),
        (
            "too big",
            good.repeat(1 + 64 * 1024 / good.len()),
            "exceeded",
        ),
        (
            "one bundle",
            format!("{first}\n"),
            "complete Claude + Codex",
        ),
        (
            "no bundles",
            sums([("hyprlayer-aarch64-apple-darwin", NEW_BINARY)]),
            "complete Claude + Codex",
        ),
    ];
    for (case, body, why) in cases {
        let github = GitHub::start();
        github.bundles();
        github.asset(VERSION, "SHA256SUMS", reply(200, body));
        let (home, run) = reinstall(&github, &format!("agents {case}"));
        assert_refused(home.path(), &run, why);
        assert_eq!(github.requests(), ["SHA256SUMS"], "{case}");
    }
}

#[test]
fn only_a_404_for_the_checksum_file_falls_back() {
    for status in [403, 429, 500, 503] {
        let github = GitHub::start();
        github.bundles();
        github.asset(VERSION, "SHA256SUMS", reply(status, "no"));
        let (home, run) = reinstall(&github, &format!("agents checksum file {status}"));
        assert_refused(home.path(), &run, &format!("HTTP {status}"));
        assert_eq!(github.requests(), ["SHA256SUMS"], "{status}");
    }
}

#[test]
fn a_bundle_that_does_not_match_is_not_installed() {
    let github = GitHub::start();
    github.bundles();
    let (_, claude) = &bundles()[0];
    let body = sums([
        (bundle_name("claude").as_str(), claude.as_slice()),
        (bundle_name("codex").as_str(), b"something else"),
    ]);
    github.asset(VERSION, "SHA256SUMS", reply(200, body));

    let (home, run) = reinstall(&github, "agents wrong checksum");

    assert_refused(home.path(), &run, "SHA256 mismatch");
    assert!(!github.requests().iter().any(|r| r.starts_with("API")));
}

#[test]
fn a_release_without_a_checksum_file_uses_the_api() {
    let github = GitHub::start();
    github.bundles();
    let body = api_body(bundles().iter().map(|(n, b)| (n.as_str(), b.as_slice())));
    github.api_release(VERSION, reply(200, body));

    let (home, run) = reinstall(&github, "agents older release");

    assert_installed(home.path(), &run);
    assert_eq!(
        github.requests()[..2],
        ["SHA256SUMS".to_string(), format!("API v{VERSION}")]
    );
}

// --- GitHub's limit --------------------------------------------------------

const LIMITED: &str = r#"{"message":"API rate limit exceeded for 203.0.113.7.","documentation_url":"https://docs.github.com/rest"}"#;

fn epoch_in(seconds: i64) -> i64 {
    chrono::Utc::now().timestamp() + seconds
}

fn local_time(epoch: i64) -> String {
    use chrono::TimeZone;
    let time = chrono::Local.timestamp_opt(epoch, 0).unwrap();
    time.format("%H:%M").to_string()
}

#[test]
fn the_limit_is_explained_with_its_local_reset_time() {
    let reset = epoch_in(30 * 60);
    let far = epoch_in(400 * 24 * 60 * 60);
    let until = format!("Try again after {}.", local_time(reset));
    let later = "Try again later.".to_string();
    let primary = |code| reply(code, LIMITED).header("x-ratelimit-remaining", 0);
    let secondary = r#"{"message":"You have exceeded a secondary rate limit."}"#;
    let cases = [
        (
            "403",
            primary(403).header("x-ratelimit-reset", reset),
            &until,
        ),
        (
            "429",
            primary(429).header("x-ratelimit-reset", reset),
            &until,
        ),
        ("no reset time", primary(403), &later),
        (
            "nonsense reset time",
            primary(403).header("x-ratelimit-reset", "soon"),
            &later,
        ),
        (
            "absurd reset time",
            primary(403).header("x-ratelimit-reset", far),
            &later,
        ),
        // The hourly reset isn't when a secondary limit lifts.
        (
            "secondary",
            reply(403, secondary)
                .header("x-ratelimit-remaining", 12)
                .header("x-ratelimit-reset", reset),
            &later,
        ),
    ];
    for (case, refusal, when) in cases {
        let github = GitHub::start();
        github.bundles();
        github.api_release(VERSION, refusal.clone());
        github.route(
            format!("/api/repos/{REPO}/releases?per_page=10"),
            refusal.clone(),
        );

        let (home, run) = reinstall(&github, &format!("limit agents {case}"));
        assert_refused(home.path(), &run, "60 an hour");
        assert!(run.stderr.contains(when.as_str()), "{case}: {}", run.stderr);
        assert!(!run.stderr.contains("docs.github.com"), "{}", run.stderr);

        let (dir, home) = isolated_dirs();
        let exe = Path::new(hyprlayer_bin());
        let args = ["ai", "versions", "--json", "--limit", "10"];
        let run = run_against(
            &github,
            &format!("limit versions {case}"),
            exe,
            &home,
            &args,
        );
        assert!(!run.ok && run.stdout.is_empty(), "{}", run.stdout);
        assert!(run.stderr.contains("60 an hour"), "{}", run.stderr);
        assert!(run.stderr.contains(when.as_str()), "{case}: {}", run.stderr);
        drop(dir);
    }
}

#[test]
fn a_retry_after_header_sets_the_time() {
    let github = GitHub::start();
    let refusal = reply(429, "").header("Retry-After", 30 * 60);
    github.api_release(VERSION, refusal);
    let earliest = epoch_in(30 * 60);
    let (home, run) = reinstall(&github, "limit retry after");
    let latest = epoch_in(30 * 60);
    assert_refused(home.path(), &run, "60 an hour");
    // The minute may turn over while the command runs.
    let told = |epoch| {
        run.stderr
            .contains(&format!("Try again after {}.", local_time(epoch)))
    };
    assert!(told(earliest) || told(latest), "{}", run.stderr);
}

#[test]
fn a_403_that_is_not_the_limit_keeps_its_own_message() {
    let github = GitHub::start();
    let refusal = reply(403, r#"{"message":"Repository access blocked"}"#)
        // The refused call can also be the hour's last.
        .header("x-ratelimit-remaining", 0)
        .header("x-ratelimit-reset", epoch_in(600));
    github.api_release(VERSION, refusal);
    let (home, run) = reinstall(&github, "blocked");
    assert_refused(home.path(), &run, "HTTP 403: Repository access blocked");
    assert!(!run.stderr.contains("60 an hour"), "{}", run.stderr);
}

// --- the binary ------------------------------------------------------------

fn binary_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("hyprlayer-x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Some("hyprlayer-aarch64-unknown-linux-gnu"),
        ("macos", "aarch64") => Some("hyprlayer-aarch64-apple-darwin"),
        ("windows", "x86_64") => Some("hyprlayer-x86_64-pc-windows-msvc.exe"),
        _ => None,
    }
}

/// A new binary that starts, which an update checks first, and differs from the old one.
fn next_binary() -> Vec<u8> {
    if cfg!(unix) {
        return b"#!/bin/sh\nexit 0\n".to_vec();
    }
    let mut binary = std::fs::read(hyprlayer_bin()).unwrap();
    binary.extend(b"next");
    binary
}

/// Updates a throwaway copy of the CLI, because a successful run replaces its own file.
fn self_update(github: &GitHub, case: &str, args: &[&str]) -> (tempfile::TempDir, PathBuf, Run) {
    let (dir, home) = isolated_dirs();
    let exe = home.join(format!("hyprlayer{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(hyprlayer_bin(), &exe).unwrap();
    let args: Vec<&str> = std::iter::once("self-update")
        .chain(args.iter().copied())
        .collect();
    let run = run_against(github, case, &exe, &home, &args);
    (dir, exe, run)
}

#[test]
fn self_update_installs_the_listed_binary_without_the_api() {
    let Some(name) = binary_name() else { return };
    let binary = next_binary();
    let github = GitHub::start();
    github.latest_is("99.0.0");
    github.asset("99.0.0", name, reply(200, binary.clone()));
    github.asset(
        "99.0.0",
        "SHA256SUMS",
        reply(200, sums([(name, binary.as_slice())])),
    );

    let (_dir, exe, run) = self_update(&github, "update installed", &[]);

    assert!(run.ok, "{}", run.stderr);
    assert_eq!(std::fs::read(exe).unwrap(), binary);
    assert_eq!(github.requests(), ["latest", "SHA256SUMS", name]);
}

#[test]
fn self_update_keeps_the_old_binary_when_the_new_one_cannot_be_verified() {
    let Some(name) = binary_name() else { return };
    for (case, body, why, downloads) in [
        (
            "wrong checksum",
            sums([(name, b"other".as_slice())]),
            "SHA256 mismatch",
            true,
        ),
        (
            "not listed",
            bundle_sums(),
            "exposes no SHA256 digest",
            false,
        ),
        ("html", "<html>".into(), "not a valid checksum file", false),
        ("empty", String::new(), "not a valid checksum file", false),
    ] {
        let github = GitHub::start();
        github.latest_is("99.0.0");
        github.asset("99.0.0", name, reply(200, NEW_BINARY));
        github.asset("99.0.0", "SHA256SUMS", reply(200, body));

        let (_dir, exe, run) = self_update(&github, &format!("update {case}"), &[]);

        assert!(!run.ok, "{case}: {}", run.stdout);
        assert!(run.stderr.contains(why), "{case}: {}", run.stderr);
        assert!(std::fs::read(exe).unwrap() == std::fs::read(hyprlayer_bin()).unwrap());
        let mut expected = vec!["latest", "SHA256SUMS"];
        expected.extend(downloads.then_some(name));
        assert_eq!(github.requests(), expected, "{case}");
    }
}

#[test]
fn self_update_to_a_release_without_a_checksum_file_uses_the_api() {
    let Some(name) = binary_name() else { return };
    let binary = next_binary();
    let github = GitHub::start();
    github.latest_is("99.0.0");
    github.asset("99.0.0", name, reply(200, binary.clone()));
    github.api_release("99.0.0", reply(200, api_body([(name, binary.as_slice())])));

    let (_dir, exe, run) = self_update(&github, "update older release", &[]);

    assert!(run.ok, "{}", run.stderr);
    assert_eq!(std::fs::read(exe).unwrap(), binary);
}

#[test]
fn self_update_explains_the_limit() {
    if binary_name().is_none() {
        return;
    }
    let github = GitHub::start();
    github.latest_is("99.0.0");
    let refusal = reply(403, LIMITED).header("x-ratelimit-remaining", 0);
    github.api_release("99.0.0", refusal);
    let (_dir, _exe, run) = self_update(&github, "limit update", &[]);
    assert!(!run.ok);
    assert!(run.stderr.contains("60 an hour"), "{}", run.stderr);
}

// --- updating at startup ----------------------------------------------------

/// A copy of the CLI in a Windows installer's folder, due to update itself at startup.
struct Installed {
    _dir: tempfile::TempDir,
    home: PathBuf,
    exe: PathBuf,
    config: String,
}

impl Installed {
    fn new() -> Self {
        let (dir, home) = isolated_dirs();
        let bin = home.join(".hyprlayer").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(format!("hyprlayer{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(hyprlayer_bin(), &exe).unwrap();
        std::fs::write(bin.join("hyprlayer.install-method"), "windows-installer").unwrap();
        let settings = home.join("my settings");
        std::fs::create_dir(&settings).unwrap();
        let config = settings.join("config.json");
        let contents = serde_json::json!({
            "version": 4,
            "autoUpdate": true,
            "telemetry": {
                "mode": "off",
                "installationId": "deadbeef-dead-beef-dead-beefdeadbeef",
                "deviceSalt": "00000000000000000000000000000000",
                "apiKeySource": "default",
                "lastFlush": 0,
                "lastConfigRefresh": 0,
                "lastEnrollmentCheck": chrono::Utc::now().timestamp(),
            }
        });
        std::fs::write(&config, contents.to_string()).unwrap();
        Self {
            config: config.to_str().unwrap().to_string(),
            _dir: dir,
            home,
            exe,
        }
    }

    /// `telemetry hook status`, which provisions no agent files of its own.
    fn hook_status(&self, github: &GitHub, case: &str, set_up: impl FnOnce(&mut Command)) -> Run {
        let args = ["telemetry", "hook", "status", "--config-file", &self.config];
        run_with(github, case, &self.exe, &self.home, &args, set_up)
    }
}

/// Release builds ignore this and go by a flag set when they were compiled.
fn as_released(cmd: &mut Command) {
    cmd.env("HYPRLAYER_TEST_RELEASE_BUILD", "1");
}

fn serve_update(binary: &[u8]) -> Option<GitHub> {
    let name = binary_name()?;
    let github = GitHub::start();
    github.latest_is("99.0.0");
    github.asset("99.0.0", name, reply(200, binary));
    github.asset("99.0.0", "SHA256SUMS", reply(200, sums([(name, binary)])));
    Some(github)
}

const RERUN_LINE: &str = "please re-run your command";

#[cfg(unix)]
#[test]
fn a_startup_update_runs_the_command_with_the_new_binary() {
    // The check before the swap must stay silent, take no input and run beside the old binary.
    let script = b"#!/bin/sh\nif [ \"$1\" = --version ]; then echo noise; echo noise >&2; cat\n\
        case $0 in */.hyprlayer/bin/*) ;; *) exit 1;; esac\n\
        [ \"$HYPRLAYER_JUST_UPDATED\" = 1 ]; exit; fi\nprintf '%s|' \"$@\"\necho\npwd -P\ncat\necho warned >&2\nexit 7\n";
    let Some(github) = serve_update(script) else {
        return;
    };
    let installed = Installed::new();
    let folder = tempfile::tempdir().unwrap();
    let input = folder.path().join("input");
    std::fs::write(&input, "typed input").unwrap();

    let run = installed.hook_status(&github, "startup reruns", |cmd| {
        as_released(cmd);
        cmd.current_dir(folder.path())
            .stdin(std::fs::File::open(&input).unwrap());
    });

    let args = format!("telemetry|hook|status|--config-file|{}|", installed.config);
    let cwd = folder.path().canonicalize().unwrap();
    let expected = format!("{args}\n{}\ntyped input", cwd.display());
    assert_eq!(run.stdout, expected, "{}", run.stderr);
    assert!(run.stderr.contains("warned"), "{}", run.stderr);
    assert!(!run.stderr.contains("noise"), "{}", run.stderr);
    assert_eq!(run.code, Some(7));
}

#[test]
fn a_startup_update_prints_only_what_the_command_prints() {
    let binary = std::fs::read(hyprlayer_bin()).unwrap();
    let Some(github) = serve_update(&binary) else {
        return;
    };
    let installed = Installed::new();
    // Copies from before the installer wrote a marker must keep updating.
    std::fs::remove_file(installed.exe.with_file_name("hyprlayer.install-method")).unwrap();
    let updated = installed.hook_status(&github, "startup updated", as_released);
    assert_eq!(github.requests().len(), 3, "{:?}", github.requests());
    let settled = installed.hook_status(&github, "startup settled", as_released);
    assert_eq!(github.requests().len(), 3, "{:?}", github.requests());

    assert!(!updated.stdout.is_empty() && !updated.stdout.contains(RERUN_LINE));
    assert_eq!(updated.stdout, settled.stdout);
    assert_eq!(updated.code, settled.code);
}

/// The new binary here still calls itself older than the release, and can't save that it checked.
#[cfg(unix)]
#[test]
fn a_startup_update_never_repeats_itself() {
    use std::os::unix::fs::PermissionsExt;
    let binary = std::fs::read(hyprlayer_bin()).unwrap();
    let Some(github) = serve_update(&binary) else {
        return;
    };
    let installed = Installed::new();
    let config = Path::new(&installed.config);
    let lock = |file, folder| {
        let set = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        set(config, file);
        set(config.parent().unwrap(), folder);
    };
    lock(0o444, 0o555);
    let run = installed.hook_status(&github, "startup no loop", as_released);
    lock(0o644, 0o755);

    assert!(run.ok && !run.stdout.contains(RERUN_LINE), "{}", run.stdout);
    assert_eq!(github.requests().len(), 3, "{:?}", github.requests());
}

#[cfg(unix)]
#[test]
fn a_new_binary_that_cannot_start_fails_the_command() {
    let installed = Installed::new();
    let shell = installed.home.join("sh");
    std::os::unix::fs::symlink("/bin/sh", &shell).unwrap();
    // Starts once, for the check, and never again.
    let script = format!("#!{0}\nrm '{0}'\n", shell.display());
    let Some(github) = serve_update(script.as_bytes()) else {
        return;
    };
    let run = installed.hook_status(&github, "startup cannot start", as_released);
    assert!(!run.ok && run.stdout.is_empty(), "{}", run.stdout);
    assert!(run.stderr.contains("99.0.0"), "{}", run.stderr);
}

/// The old binary and its marker, with nothing staged beside them.
#[track_caller]
fn assert_kept(installed: &Installed) {
    assert!(std::fs::read(&installed.exe).unwrap() == std::fs::read(hyprlayer_bin()).unwrap());
    let names = std::fs::read_dir(installed.exe.parent().unwrap()).unwrap();
    assert_eq!(names.count(), 2, "only the binary and its marker remain");
}

#[test]
fn a_new_binary_that_does_not_start_is_never_swapped_in() {
    let mut cases = vec![("garbage", NEW_BINARY)];
    if cfg!(unix) {
        cases.push(("no loader", b"#!/no/such/interpreter\n"));
        cases.push(("fails", b"#!/bin/sh\nexit 3\n"));
        cases.push(("crashes", b"#!/bin/sh\nkill -9 $$\n"));
    }
    for (case, binary) in cases {
        let Some(github) = serve_update(binary) else {
            return;
        };
        let installed = Installed::new();
        let case = format!("does not start {case}");
        let first = installed.hook_status(&github, &case, as_released);
        assert_eq!(github.requests().len(), 3, "{:?}", github.requests());
        assert!(first.stderr.contains("99.0.0"), "{}", first.stderr);
        assert_kept(&installed);

        // The same day, neither the check nor the download is repeated.
        let second = installed.hook_status(&github, &format!("{case} again"), as_released);
        assert_eq!(github.requests().len(), 3, "{:?}", github.requests());
        assert!(first.ok && !first.stdout.is_empty(), "{}", first.stderr);
        assert_eq!((first.stdout, first.code), (second.stdout, second.code));

        let (exe, home) = (&installed.exe, &installed.home);
        let asked = run_against(
            &github,
            &format!("{case} asked"),
            exe,
            home,
            &["self-update"],
        );
        assert!(!asked.ok && asked.stdout.is_empty(), "{}", asked.stdout);
        assert_kept(&installed);
    }
}

#[test]
fn a_self_built_binary_in_the_installer_folder_is_not_replaced_at_startup() {
    let Some(github) = serve_update(NEW_BINARY) else {
        return;
    };
    let installed = Installed::new();
    let run = installed.hook_status(&github, "startup self built", |cmd| {
        // Counts only when compiling.
        cmd.env("HYPRLAYER_RELEASE_BUILD", "1");
    });
    assert!(run.ok, "{}", run.stderr);
    assert_eq!(github.requests(), ["latest"]);
    assert!(std::fs::read(&installed.exe).unwrap() != NEW_BINARY);
}

#[test]
fn an_update_clears_what_earlier_ones_left_behind() {
    let Some(github) = serve_update(&next_binary()) else {
        return;
    };
    let installed = Installed::new();
    let bin = installed.exe.parent().unwrap().to_path_buf();
    let temp = installed.home.join("temp");
    std::fs::create_dir(&temp).unwrap();
    let (letters, id) = (
        "abcdefghijklmnopqrstuvwxyzabcdef",
        "0123456789abcdef".repeat(2),
    );
    let write = |folder: &Path, name: String| {
        let path = folder.join(name);
        std::fs::write(&path, "x").unwrap();
        path
    };
    let new = write(&bin, format!(".hyprlayer-{id}-new.exe"));
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    let file = std::fs::File::options().write(true).open(&new).unwrap();
    file.set_modified(long_ago).unwrap();
    drop(file);
    let ours = [
        write(&temp, format!(".hyprlayer.{letters}.__relocated__.exe")),
        write(&temp, format!(".hyprlayer.{letters}.__selfdelete__.exe")),
        write(&bin, format!(".hyprlayer.{letters}.__selfdelete__.exe")),
        write(&bin, format!(".hyprlayer-{id}-old.exe")),
        new,
    ];
    let others = [
        write(&temp, format!(".rustup.{letters}.__relocated__.exe")),
        write(
            &temp,
            format!(".hyprlayer.{}.__relocated__.exe", &letters[1..]),
        ),
        write(
            &temp,
            format!(".hyprlayer.{}.__relocated__.exe", "1".repeat(32)),
        ),
        write(&temp, format!(".hyprlayer.{letters}.__relocated__.exe.txt")),
        write(&temp, format!(".hyprlayer-{id}-old.exe")),
        write(&bin, "hyprlayer-old.exe".into()),
        write(&bin, format!(".hyprlayer-{}-old.exe", "z".repeat(32))),
        // Fresh, so another update may be about to move it into place.
        write(&bin, format!(".hyprlayer-{}-new.exe", "f".repeat(32))),
    ];

    let run = run_with(
        &github,
        "update clears leftovers",
        &installed.exe,
        &installed.home,
        &["self-update"],
        |cmd| {
            for var in ["TMPDIR", "TMP", "TEMP"] {
                cmd.env(var, &temp);
            }
        },
    );

    assert!(run.ok, "{}", run.stderr);
    for path in ours {
        assert!(!path.exists(), "left {}", path.display());
    }
    for path in others {
        assert!(path.exists(), "removed {}", path.display());
    }
}

// --- the swap on Windows ----------------------------------------------------

#[cfg(windows)]
#[test]
fn a_binary_held_open_is_left_alone() {
    use std::os::windows::fs::OpenOptionsExt;
    let github = serve_update(&next_binary()).unwrap();
    let installed = Installed::new();
    const FILE_SHARE_READ: u32 = 1;
    let held = std::fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&installed.exe)
        .unwrap();
    let args = ["self-update"];
    let run = run_against(
        &github,
        "update held open",
        &installed.exe,
        &installed.home,
        &args,
    );
    drop(held);
    assert!(!run.ok, "{}", run.stdout);
    assert_kept(&installed);
}

/// Something like a virus scanner holds the new binary in a way that forbids renaming it.
#[cfg(windows)]
#[test]
fn a_new_binary_that_stays_locked_leaves_the_old_one_in_place() {
    use std::os::windows::fs::OpenOptionsExt;
    const SHARE_ALL_BUT_DELETE: u32 = 3;
    let github = serve_update(&next_binary()).unwrap();
    let installed = Installed::new();
    let bin = installed.exe.parent().unwrap();
    let done = AtomicBool::new(false);
    let (run, held) = std::thread::scope(|scope| {
        let holder = scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                for path in std::fs::read_dir(bin).unwrap().flatten().map(|e| e.path()) {
                    let mut options = std::fs::File::options();
                    options.read(true).share_mode(SHARE_ALL_BUT_DELETE);
                    if path.to_string_lossy().ends_with("-new.exe")
                        && let Ok(file) = options.open(path)
                    {
                        return Some(file);
                    }
                }
            }
            None
        });
        let (exe, home) = (&installed.exe, &installed.home);
        let run = run_against(
            &github,
            "update new one locked",
            exe,
            home,
            &["self-update"],
        );
        done.store(true, Ordering::SeqCst);
        (run, holder.join().unwrap())
    });
    assert!(held.is_some(), "never held the new binary");
    assert!(!run.ok, "{}", run.stdout);
    assert!(std::fs::read(&installed.exe).unwrap() == std::fs::read(hyprlayer_bin()).unwrap());
}

/// A stand-in `scoop.cmd`, the only form Scoop has that Windows can start.
#[cfg(windows)]
#[test]
fn scoop_is_started_for_the_check_and_the_update() {
    let github = GitHub::start();
    let installed = Installed::new();
    let shims = installed.home.join("shims & more");
    std::fs::create_dir(&shims).unwrap();
    let script = "@if \"%1\"==\"cat\" (echo { \"version\": \"99.0.0\" }) else (echo ran %*)\r\n";
    std::fs::write(shims.join("scoop.cmd"), script).unwrap();
    let scoop = |args: &[&str]| {
        let run = run_with(
            &github,
            "scoop",
            &installed.exe,
            &installed.home,
            args,
            |cmd| {
                let old = std::env::var_os("PATH").unwrap_or_default();
                let path = std::iter::once(shims.clone()).chain(std::env::split_paths(&old));
                cmd.env("PATH", std::env::join_paths(path).unwrap())
                    .env("HYPRLAYER_INSTALL_METHOD", "scoop");
            },
        );
        assert!(run.ok, "{}", run.stderr);
        run.stdout
    };
    assert!(scoop(&["self-update", "--check"]).contains("99.0.0"));
    assert!(scoop(&["self-update"]).contains("ran update hyprlayer"));
}

// --- proxies ----------------------------------------------------------------

fn check_through(github: &GitHub, case: &str, set_up: impl FnOnce(&mut Command)) -> Run {
    let (_dir, home) = isolated_dirs();
    let args = ["self-update", "--check"];
    run_with(
        github,
        case,
        Path::new(hyprlayer_bin()),
        &home,
        &args,
        |cmd| {
            cmd.env("HYPRLAYER_INSTALL_METHOD", "windows-installer");
            set_up(cmd);
        },
    )
}

#[test]
fn github_is_reached_through_the_proxy_the_environment_names() {
    for var in ["HTTPS_PROXY", "ALL_PROXY", "https_proxy"] {
        // Answers 404 to the tunnel, so nothing reaches GitHub.
        let proxy = GitHub::start();
        let run = check_through(&proxy, &format!("proxy {var}"), |cmd| {
            cmd.env_remove("HYPRLAYER_TEST_GITHUB_PORT")
                .env(var, here(&proxy));
        });
        assert!(!run.ok, "{var}: {}", run.stdout);
        assert_eq!(proxy.requests(), ["github.com:443"], "{var}");
    }
}

#[test]
fn a_socks_proxy_is_used() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let greeting = std::thread::spawn(move || {
        use std::io::Read;
        let mut first = [0];
        listener.accept().unwrap().0.read_exact(&mut first).unwrap();
        first[0]
    });
    let github = GitHub::start();
    check_through(&github, "proxy socks", |cmd| {
        cmd.env_remove("HYPRLAYER_TEST_GITHUB_PORT")
            .env("ALL_PROXY", format!("socks5h://127.0.0.1:{port}"));
    });
    // Unblocks the listener when the proxy was ignored.
    let _ = TcpStream::connect(("127.0.0.1", port)).map(|mut s| s.write_all(b"!"));
    assert_eq!(greeting.join().unwrap(), 5);
}

#[test]
fn no_proxy_and_loopback_go_direct() {
    let proxy = GitHub::start();
    for entry in ["github.com", "example.com, .github.com", "*"] {
        check_through(&proxy, "proxy bypassed", |cmd| {
            cmd.env_remove("HYPRLAYER_TEST_GITHUB_PORT")
                .env("HTTPS_PROXY", here(&proxy))
                .env("NO_PROXY", entry);
        });
        assert!(proxy.requests().is_empty(), "{entry}");
    }

    let github = GitHub::start();
    github.latest_is("99.0.0");
    let run = check_through(&github, "proxy loopback", |cmd| {
        for var in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
            cmd.env(var, here(&proxy));
        }
    });
    assert!(run.ok, "{}", run.stderr);
    assert!(proxy.requests().is_empty(), "{:?}", proxy.requests());
}

// --- the check for a new version -------------------------------------------

#[test]
fn the_version_check_reads_the_redirect() {
    let github = GitHub::start();
    github.latest_is("99.0.0");
    let (_dir, _exe, run) = self_update(&github, "check newer", &["--check"]);
    assert!(run.ok, "{}", run.stderr);
    assert!(run.stdout.contains("→ 99.0.0"), "{}", run.stdout);
    assert_eq!(github.requests(), ["latest"]);

    let github = GitHub::start();
    github.latest_is(VERSION);
    let (_dir, _exe, run) = self_update(&github, "check current", &["--check"]);
    assert!(run.stdout.contains("up to date"), "{}", run.stdout);
}

#[test]
fn a_redirect_to_an_unexpected_place_offers_no_version() {
    let tag = format!("{REPO}/releases/tag");
    for (case, there) in [
        (
            "other host",
            Some(format!("https://example.com/{tag}/v99.0.0")),
        ),
        ("no releases", Some(format!("{{here}}/{REPO}/releases"))),
        ("sign in", Some("{here}/login?return_to=x".into())),
        ("not a version", Some(format!("{{here}}/{tag}/nightly"))),
        (
            "extra path",
            Some(format!("{{here}}/{tag}/v99.0.0-x/../../evil")),
        ),
        ("no location", None),
    ] {
        let github = GitHub::start();
        let here = format!("http://127.0.0.1:{}", github.port);
        let mut redirect = reply(302, "");
        if let Some(there) = there {
            redirect = redirect.header("Location", there.replace("{here}", &here));
        }
        github.latest(redirect);
        let (_dir, _exe, run) = self_update(&github, &format!("check {case}"), &["--check"]);
        assert!(!run.ok, "{case}: {}", run.stdout);
        assert!(run.stderr.contains("Unable to determine"), "{}", run.stderr);
        assert_eq!(github.requests(), ["latest"], "{case}");
    }

    let github = GitHub::start();
    github.latest(reply(200, "<title>Sign in to the office Wi-Fi</title>"));
    let (_dir, _exe, run) = self_update(&github, "check portal", &["--check"]);
    assert!(!run.ok, "{}", run.stdout);
    assert_eq!(github.requests(), ["latest"]);
}

fn here(github: &GitHub) -> String {
    format!("http://127.0.0.1:{}", github.port)
}

/// What GitHub does with every path of a renamed repo.
fn rename(github: &GitHub, to: &str, path: &str) {
    let there = format!("{}/{to}/{path}", here(github));
    github.route(
        format!("/{REPO}/{path}"),
        reply(301, "").header("Location", there),
    );
}

fn latest_of(github: &GitHub, repo: &str, target: &str) {
    github.route(
        format!("/{repo}/releases/latest"),
        reply(302, "").header("Location", target),
    );
}

#[test]
fn a_renamed_repo_still_offers_updates() {
    for (case, to) in [
        ("renamed", "BrightBlock/hyprlayer-core"),
        ("moved", "another-org/hyprlayer.core_2"),
    ] {
        let github = GitHub::start();
        rename(&github, to, "releases/latest");
        let tag = format!("{}/{to}/releases/tag/v99.0.0", here(&github));
        latest_of(&github, to, &tag);
        let (_dir, _exe, run) = self_update(&github, &format!("check {case}"), &["--check"]);
        assert!(run.ok, "{case}: {}", run.stderr);
        assert!(run.stdout.contains("→ 99.0.0"), "{case}: {}", run.stdout);
        // The tag's page itself is never fetched.
        assert_eq!(github.requests(), ["latest", "latest"], "{case}");
    }
}

#[test]
fn a_renamed_repo_still_installs() {
    let Some(name) = binary_name() else { return };
    let binary = next_binary();
    let to = "BrightBlock/hyprlayer-core";
    let github = GitHub::start();
    let serve = |version: &str, name: &str, body: Vec<u8>| {
        let path = format!("releases/download/v{version}/{name}");
        rename(&github, to, &path);
        github.route(format!("/{to}/{path}"), reply(200, body));
    };
    rename(&github, to, "releases/latest");
    let tag = format!("{}/{to}/releases/tag/v99.0.0", here(&github));
    latest_of(&github, to, &tag);
    serve("99.0.0", name, binary.clone());
    serve(
        "99.0.0",
        "SHA256SUMS",
        sums([(name, binary.as_slice())]).into_bytes(),
    );
    for (name, bytes) in bundles() {
        serve(VERSION, name, bytes.clone());
    }
    // This release has no checksum file, so the API's own redirect is followed too.
    rename(
        &github,
        to,
        &format!("releases/download/v{VERSION}/SHA256SUMS"),
    );
    let by_id = "/api/repositories/1/releases/tags/v";
    let moved = format!("{}{by_id}{VERSION}", here(&github));
    github.api_release(VERSION, reply(301, "").header("Location", moved));
    let body = api_body(bundles().iter().map(|(n, b)| (n.as_str(), b.as_slice())));
    github.route(format!("{by_id}{VERSION}"), reply(200, body));

    let (home, run) = reinstall(&github, "agents renamed");
    assert_installed(home.path(), &run);

    let (_dir, exe, run) = self_update(&github, "update renamed", &[]);
    assert!(run.ok, "{}", run.stderr);
    assert_eq!(std::fs::read(exe).unwrap(), binary);
}

#[test]
fn a_redirect_loop_stops_and_offers_no_version() {
    let github = GitHub::start();
    let (a, b) = (REPO, "BrightBlock/hyprlayer-core");
    rename(&github, b, "releases/latest");
    let back = format!("{}/{a}/releases/latest", here(&github));
    latest_of(&github, b, &back);
    let (_dir, _exe, run) = self_update(&github, "check loop", &["--check"]);
    assert!(!run.ok, "{}", run.stdout);
    assert!(run.stderr.contains("Unable to determine"), "{}", run.stderr);
    assert_eq!(github.requests(), ["latest"; 3]);
}

#[test]
fn a_renamed_repo_cannot_lead_off_github() {
    let to = "BrightBlock/hyprlayer-core";
    let path = "new/repo/releases/latest";
    let tag = "new/repo/releases/tag/v99.0.0";
    let elsewhere = GitHub::start();
    elsewhere.route(
        format!("/{path}"),
        reply(302, "").header("Location", format!("{}/{tag}", here(&elsewhere))),
    );
    for (case, there) in [
        ("another host", format!("{}/{path}", here(&elsewhere))),
        ("another host tag", format!("{}/{tag}", here(&elsewhere))),
        ("plain http", format!("http://github.com/{tag}")),
        // The test server is http, so here the swapped scheme is https.
        ("other scheme", format!("https://127.0.0.1:{{port}}/{tag}")),
        ("suffix host", format!("{{here}}.example.com/{tag}")),
        ("userinfo host", format!("{{here}}@example.com/{tag}")),
        (
            "real suffix",
            format!("https://github.com.example.com/{tag}"),
        ),
        (
            "real userinfo",
            format!("https://github.com@example.com/{tag}"),
        ),
        ("no scheme", format!("//127.0.0.1:{{port}}/{tag}")),
        ("deeper path", format!("{{here}}/x/{tag}")),
        ("empty owner", "{here}//repo/releases/tag/v99.0.0".into()),
        ("dot repo", "{here}/new/../releases/tag/v99.0.0".into()),
        ("query", format!("{{here}}/{path}?next=x")),
        (
            "bad version",
            "{here}/new/repo/releases/tag/v99.0.0;id".into(),
        ),
    ] {
        let github = GitHub::start();
        rename(&github, to, "releases/latest");
        let there = there
            .replace("{here}", &here(&github))
            .replace("{port}", &github.port.to_string());
        latest_of(&github, to, &there);
        let (_dir, _exe, run) = self_update(&github, &format!("check hop {case}"), &["--check"]);
        assert!(!run.ok, "{case}: {}", run.stdout);
        assert!(run.stderr.contains("Unable to determine"), "{}", run.stderr);
        assert_eq!(github.requests(), ["latest", "latest"], "{case}");
    }
    assert!(elsewhere.requests().is_empty(), "went off GitHub");
}

// --- install.ps1 ------------------------------------------------------------

/// Runs install.ps1 against `github`, or `None` where there is no PowerShell.
fn install_script(github: &GitHub, case: &str) -> Option<(tempfile::TempDir, Run)> {
    let (dir, home) = isolated_dirs();
    install_script_in(github, case, &home, "").map(|run| (dir, run))
}

/// `answer` is what the person types at the reinstall prompt.
fn install_script_in(github: &GitHub, case: &str, home: &Path, answer: &str) -> Option<Run> {
    let shell = std::env::var("HYPRLAYER_TEST_POWERSHELL")
        .unwrap_or_else(|_| if cfg!(windows) { "powershell" } else { "pwsh" }.into());
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.ps1");
    let script = std::fs::read_to_string(script).unwrap();
    // What follows changes the real user's PATH, which no temporary home isolates.
    let (script, _) = script.split_once("$UserPath =").unwrap();
    let script = script
        .replace("https://api.github.com", &format!("{}/api", here(github)))
        .replace("https://github.com", &here(github));
    let path = home.join("install.ps1");
    let typed = home.join("typed");
    std::fs::write(&typed, format!("{answer}\n")).unwrap();
    std::fs::write(&path, script).unwrap();
    let mut cmd = Command::new(shell);
    isolate(&mut cmd, home);
    for var in PROXY_VARS {
        cmd.env_remove(var).env_remove(var.to_lowercase());
    }
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&path)
        .stdin(std::fs::File::open(&typed).unwrap());
    let Ok(out) = cmd.output() else {
        eprintln!("skipping: no PowerShell here");
        return None;
    };
    let run = Run {
        ok: out.status.success(),
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    };
    let dir_out = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/e2e/release-checksums");
    std::fs::create_dir_all(&dir_out).unwrap();
    let transcript = format!(
        "$ install.ps1\n{}\n\n-- requests\n{}\n\n-- stdout\n{}\n-- stderr\n{}",
        out.status,
        github.requests().join("\n"),
        run.stdout,
        run.stderr
    );
    std::fs::write(dir_out.join(format!("install-{case}.txt")), transcript).unwrap();
    Some(run)
}

const WINDOWS_BINARY: &str = "hyprlayer-x86_64-pc-windows-msvc.exe";

fn windows_release() -> GitHub {
    let github = GitHub::start();
    github.latest_is("99.0.0");
    github.route(format!("/{REPO}/releases/tag/v99.0.0"), reply(200, "page"));
    github.asset("99.0.0", WINDOWS_BINARY, reply(200, NEW_BINARY));
    github
}

#[test]
fn the_install_script_uses_the_checksum_file_and_not_the_api() {
    let github = windows_release();
    let body = format!("{}{}", bundle_sums(), sums([(WINDOWS_BINARY, NEW_BINARY)]));
    let body = reply(200, body).header("Content-Type", "application/octet-stream");
    github.asset("99.0.0", "SHA256SUMS", body);
    let Some((home, run)) = install_script(&github, "checksum-file") else {
        return;
    };
    assert!(run.ok, "{}\n{}", run.stdout, run.stderr);
    let bin = home.path().join(".hyprlayer").join("bin");
    assert_eq!(
        std::fs::read(bin.join("hyprlayer.exe")).unwrap(),
        NEW_BINARY
    );
    let marker = std::fs::read_to_string(bin.join("hyprlayer.install-method")).unwrap();
    assert_eq!(marker, "windows-installer");
    let requests = github.requests();
    assert!(
        !requests.iter().any(|r| r.starts_with("API")),
        "{requests:?}"
    );
}

#[test]
fn the_install_script_falls_back_to_the_api_only_on_a_404() {
    for (status, installs) in [(404, true), (403, false), (500, false)] {
        let github = windows_release();
        github.asset("99.0.0", "SHA256SUMS", reply(status, "no"));
        github.api_release(
            "99.0.0",
            reply(200, api_body([(WINDOWS_BINARY, NEW_BINARY)]))
                .header("Content-Type", "application/json"),
        );
        let Some((home, run)) = install_script(&github, &status.to_string()) else {
            return;
        };
        assert_eq!(run.ok, installs, "{status}: {}\n{}", run.stdout, run.stderr);
        assert_eq!(
            home.path().join(".hyprlayer").exists(),
            installs,
            "{status}"
        );
        let asked = github.requests().contains(&"API v99.0.0".to_string());
        assert_eq!(asked, installs, "{status}");
    }
}

#[test]
fn the_install_script_refuses_what_it_cannot_verify() {
    let listed = sums([(WINDOWS_BINARY, b"other".as_slice())]);
    for (case, body) in [
        ("mismatch", listed.clone()),
        (
            "twice",
            format!("{listed}{}", sums([(WINDOWS_BINARY, NEW_BINARY)])),
        ),
        ("not-listed", bundle_sums()),
        ("html", "<html>".into()),
        ("empty", String::new()),
    ] {
        let github = windows_release();
        github.asset("99.0.0", "SHA256SUMS", reply(200, body));
        let Some((home, run)) = install_script(&github, case) else {
            return;
        };
        assert!(!run.ok, "{case}: {}", run.stdout);
        assert!(!home.path().join(".hyprlayer").exists(), "{case}");
        let requests = github.requests();
        assert!(
            !requests.iter().any(|r| r.starts_with("API")),
            "{case}: {requests:?}"
        );
    }
}

/// An older install with a person's own files around it, and the paths and contents of them all.
fn older_install() -> (tempfile::TempDir, PathBuf, Vec<(PathBuf, &'static str)>) {
    let (dir, home) = isolated_dirs();
    let root = home.join(".hyprlayer");
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::create_dir(root.join("notes")).unwrap();
    let files = vec![
        (root.join("bin").join("hyprlayer.exe"), "old binary"),
        (
            root.join("bin").join("hyprlayer.install-method"),
            "windows-installer",
        ),
        (root.join("my-notes.txt"), "mine"),
        (root.join("notes").join("today.md"), "mine"),
        (root.join("bin").join("my-tool.cmd"), "mine"),
    ];
    for (path, contents) in &files {
        std::fs::write(path, contents).unwrap();
    }
    (dir, home, files)
}

/// Every one of `files` as it was, and nothing new in `bin`.
#[track_caller]
fn assert_untouched(home: &Path, files: &[(PathBuf, &str)], case: &str) {
    for (path, contents) in files {
        let now = std::fs::read_to_string(path).unwrap_or_default();
        assert_eq!(&now, contents, "{case}: {}", path.display());
    }
    let bin = std::fs::read_dir(home.join(".hyprlayer").join("bin")).unwrap();
    assert_eq!(bin.count(), 3, "{case}");
}

fn windows_release_with_checksums() -> GitHub {
    let github = windows_release();
    let body = sums([(WINDOWS_BINARY, NEW_BINARY)]);
    github.asset("99.0.0", "SHA256SUMS", reply(200, body));
    github
}

#[test]
fn the_install_script_keeps_a_persons_own_files_when_reinstalling() {
    let github = windows_release_with_checksums();
    let (_dir, home, files) = older_install();
    let Some(run) = install_script_in(&github, "again", &home, "y") else {
        return;
    };
    assert!(run.ok, "{}\n{}", run.stdout, run.stderr);
    assert_eq!(std::fs::read(&files[0].0).unwrap(), NEW_BINARY);
    std::fs::write(&files[0].0, files[0].1).unwrap();
    assert_untouched(&home, &files, "reinstalled");
}

#[test]
fn the_install_script_changes_nothing_when_it_does_not_finish() {
    for (case, answer, status, body) in [
        ("declined", "n", 200, sums([(WINDOWS_BINARY, NEW_BINARY)])),
        (
            "bad checksum",
            "y",
            200,
            sums([(WINDOWS_BINARY, b"other".as_slice())]),
        ),
        ("server error", "y", 500, String::new()),
    ] {
        let github = windows_release();
        github.asset("99.0.0", "SHA256SUMS", reply(status, body));
        let (_dir, home, files) = older_install();
        let Some(run) = install_script_in(&github, &format!("kept {case}"), &home, answer) else {
            return;
        };
        assert_eq!(run.ok, answer == "n", "{case}: {}", run.stdout);
        assert_untouched(&home, &files, case);
    }
}

#[cfg(windows)]
#[test]
fn the_install_script_keeps_a_binary_that_is_in_use() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    let github = windows_release_with_checksums();
    let (_dir, home, files) = older_install();
    let held = std::fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&files[0].0)
        .unwrap();
    let run = install_script_in(&github, "kept in use", &home, "y").unwrap();
    drop(held);
    assert!(!run.ok, "{}", run.stdout);
    assert_untouched(&home, &files, "in use");
}

// --- release.yml -----------------------------------------------------------

/// The shell of the named release.yml step, so the test runs what CI runs.
#[cfg(unix)]
fn release_step(name: &str) -> String {
    let yml = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/release.yml");
    let yml = std::fs::read_to_string(yml).unwrap();
    let (_, step) = yml
        .split_once(&format!("- name: {name}\n"))
        .expect("the step exists");
    let (_, script) = step.split_once("run: |\n").unwrap();
    script
        .lines()
        .take_while(|line| line.is_empty() || line.starts_with("          "))
        .map(|line| format!("{}\n", line.trim_start_matches("          ")))
        .collect()
}

/// Without the flag, installed copies would stop updating at startup and say nothing.
#[test]
fn every_release_build_is_marked_as_one() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let yml = std::fs::read_to_string(root.join(".github/workflows/release.yml")).unwrap();
    let steps: Vec<&str> = yml.split("\n      - ").collect();
    let builds: Vec<_> = steps
        .iter()
        .filter(|step| step.contains("build --release"))
        .collect();
    assert_eq!(builds.len(), 2, "native and cross");
    for step in builds {
        let env = "\n        env:\n          HYPRLAYER_RELEASE_BUILD: \"1\"\n";
        assert!(step.contains(env), "{step}");
    }
    let cross = std::fs::read_to_string(root.join("Cross.toml")).unwrap();
    let cross: toml::Table = cross.parse().unwrap();
    let passed = cross["build"]["env"]["passthrough"].as_array().unwrap();
    assert!(passed.contains(&"HYPRLAYER_RELEASE_BUILD".into()));
}

#[cfg(unix)]
fn write_checksums(dir: &Path) -> Output {
    Command::new("bash")
        .args(["-e", "-c", &release_step("Write checksums")])
        .current_dir(dir)
        .env("GITHUB_REF_NAME", format!("v{VERSION}"))
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn the_release_step_writes_a_file_the_cli_installs_from() {
    if Command::new("sha256sum").arg("--version").output().is_err() {
        eprintln!("skipping: no sha256sum here, which the release runner has");
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let artifacts = work.path().join("artifacts");
    std::fs::create_dir(&artifacts).unwrap();
    let binaries = [
        "hyprlayer-aarch64-apple-darwin",
        "hyprlayer-aarch64-unknown-linux-gnu",
        "hyprlayer-x86_64-pc-windows-msvc.exe",
        "hyprlayer-x86_64-unknown-linux-gnu",
    ];
    for name in binaries {
        std::fs::write(artifacts.join(name), name).unwrap();
    }
    for (name, bytes) in bundles() {
        std::fs::write(artifacts.join(name), bytes).unwrap();
    }

    let out = write_checksums(work.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let written = std::fs::read_to_string(artifacts.join("SHA256SUMS")).unwrap();
    let mut listed: Vec<&str> = written.lines().map(|line| &line[66..]).collect();
    listed.sort();
    let mut expected: Vec<String> = binaries.map(String::from).to_vec();
    expected.extend(bundles().iter().map(|(name, _)| name.clone()));
    expected.sort();
    assert_eq!(listed, expected);

    let github = GitHub::start();
    github.bundles();
    github.asset(VERSION, "SHA256SUMS", reply(200, written));
    let (home, run) = reinstall(&github, "agents from release step");
    assert_installed(home.path(), &run);

    // A release short of an asset must fail before it is published.
    std::fs::remove_file(artifacts.join("SHA256SUMS")).unwrap();
    std::fs::remove_file(artifacts.join(bundle_name("codex"))).unwrap();
    assert!(!write_checksums(work.path()).status.success());
}
